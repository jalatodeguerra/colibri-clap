//! The status of a host block that was run in several parts (real-time design 3.6, item 7).

/// What `process` returned, as `clap.CONTINUE` and the other constants of the package number it.
pub const CONTINUE: i64 = 0;
/// `clap.CONTINUE_IF_NOT_QUIET`.
pub const CONTINUE_IF_NOT_QUIET: i64 = 1;
/// `clap.TAIL`.
pub const TAIL: i64 = 2;
/// `clap.SLEEP`.
pub const SLEEP: i64 = 3;

/// The status of a block as the layer reports it to the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Continue,
    ContinueIfNotQuiet,
    Tail,
    Sleep,
}

impl Status {
    /// The status a return value of `process` stands for; any other value is `None`, which the
    /// layer treats as a fault.
    pub fn from_value(v: i64) -> Option<Status> {
        match v {
            CONTINUE => Some(Status::Continue),
            CONTINUE_IF_NOT_QUIET => Some(Status::ContinueIfNotQuiet),
            TAIL => Some(Status::Tail),
            SLEEP => Some(Status::Sleep),
            _ => None,
        }
    }

    /// Where the status stands in the priority `CONTINUE` over `CONTINUE_IF_NOT_QUIET` over
    /// `TAIL` over `SLEEP` (higher wins).
    fn rank(self) -> u8 {
        match self {
            Status::Continue => 3,
            Status::ContinueIfNotQuiet => 2,
            Status::Tail => 1,
            Status::Sleep => 0,
        }
    }

    /// The status of two parts of one host block: the one of higher priority.
    pub fn combine(self, other: Status) -> Status {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }
}

/// The status of a whole block from the statuses of its parts (`Sleep` for no parts: a block
/// that ran nothing has nothing left to do).
pub fn combine_all(parts: impl IntoIterator<Item = Status>) -> Status {
    parts
        .into_iter()
        .reduce(Status::combine)
        .unwrap_or(Status::Sleep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_map_and_others_are_faults() {
        assert_eq!(Status::from_value(0), Some(Status::Continue));
        assert_eq!(Status::from_value(1), Some(Status::ContinueIfNotQuiet));
        assert_eq!(Status::from_value(2), Some(Status::Tail));
        assert_eq!(Status::from_value(3), Some(Status::Sleep));
        assert_eq!(Status::from_value(4), None);
        assert_eq!(Status::from_value(-1), None);
    }

    #[test]
    fn priority_is_continue_over_if_not_quiet_over_tail_over_sleep() {
        use Status::*;
        let all = [Continue, ContinueIfNotQuiet, Tail, Sleep];
        for (i, a) in all.iter().enumerate() {
            for (j, b) in all.iter().enumerate() {
                let want = all[i.min(j)];
                assert_eq!(a.combine(*b), want, "{a:?} with {b:?}");
            }
        }
    }

    #[test]
    fn a_quiet_part_after_a_busy_one_does_not_put_the_block_to_sleep() {
        use Status::*;
        assert_eq!(combine_all([Continue, Sleep, Sleep]), Continue);
        assert_eq!(combine_all([Sleep, Tail, Sleep]), Tail);
        assert_eq!(combine_all([Sleep]), Sleep);
        assert_eq!(combine_all([]), Sleep);
    }
}
