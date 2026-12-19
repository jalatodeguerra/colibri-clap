//! Cutting a host block into the parts one call of compiled code can take (real-time design
//! 3.6, "Block splitting").
//!
//! The event arrays of the `IoBlock` have a fixed capacity. A host block with more events than
//! that is run in several calls over the same buffers, each with the host's channel pointers
//! advanced by the part's offset. Events keep their time: the cut falls on a frame where it
//! can, and only when more events than the capacity share one frame is there a run of
//! *event-only parts* (`frames == 0`, events at time 0) after the frames before that time.

/// One part of a host block: it covers the frames from where the previous part ended up to
/// `end`, and delivers the first `take` events of what is left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    /// How many events of the front of the list this part delivers.
    pub take: usize,
    /// The frame (from the start of the host block) where the part ends. It may equal the frame
    /// it starts at: an event-only part.
    pub end: u32,
}

/// Plans the next part. `times` are the frames (from the start of the host block, in order, none
/// below `start`, all below `frames` unless the block has no frames) of the events not yet
/// delivered, at most `cap + 1` of them: the one past `cap` tells whether the next event shares
/// the time of the last one that fits. `start` is where the part begins.
///
/// The part delivers events at `time - start`, all below its frames, or at 0 when it has none.
/// It always makes progress: it ends later than `start` or delivers at least one event.
///
/// # Panics
///
/// If `cap` is 0.
pub fn plan_part(times: &[u32], cap: usize, start: u32, frames: u32) -> Part {
    assert!(cap > 0, "the event capacity is at least 1");
    if times.len() <= cap {
        return Part {
            take: times.len(),
            end: frames,
        };
    }
    let (last, next) = (times[cap - 1], times[cap]);
    if next > last {
        return Part {
            take: cap,
            end: next,
        };
    }
    // More events than fit share the time `last`: find where its group starts among the ones
    // that fit.
    let group = times[..cap].iter().position(|t| *t == last).unwrap_or(0);
    if group > 0 {
        // The events before the group, and the frames up to it.
        return Part {
            take: group,
            end: last,
        };
    }
    if last > start {
        // The frames before the group, with no event.
        return Part { take: 0, end: last };
    }
    // The group starts here: `cap` of its events, with no frames.
    Part {
        take: cap,
        end: start,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a whole block the way the layer does and checks what the design promises of it:
    /// every event is delivered once, in order, at its time; parts follow each other without a
    /// gap; none has more than `cap` events; the frames add up. Returns the parts as
    /// `(start, frames, event times relative to the start)`.
    fn run(times: &[u32], cap: usize, frames: u32) -> Vec<(u32, u32, Vec<u32>)> {
        let mut parts = Vec::new();
        let (mut start, mut next) = (0u32, 0usize);
        for _ in 0..10_000 {
            let window = &times[next..times.len().min(next + cap + 1)];
            let p = plan_part(window, cap, start, frames);
            assert!(p.take <= cap, "{times:?}: too many events in a part");
            assert!(
                p.end >= start && p.end <= frames.max(start),
                "{times:?}: bad end"
            );
            assert!(
                p.take > 0 || p.end > start || (window.is_empty() && p.end == frames),
                "{times:?}: no progress at {start}"
            );
            let rel: Vec<u32> = window[..p.take].iter().map(|t| t - start).collect();
            let len = p.end - start;
            for r in &rel {
                assert!(
                    *r < len || (*r == 0 && len == 0),
                    "{times:?}: event outside part"
                );
            }
            parts.push((start, len, rel));
            next += p.take;
            start = p.end;
            if next == times.len() && start == frames {
                break;
            }
        }
        assert_eq!(next, times.len(), "{times:?}: events left over");
        assert_eq!(start, frames, "{times:?}: frames left over");
        // Event-only parts only where more than `cap` events share a time.
        let mut seen = Vec::new();
        for (s, _, rel) in &parts {
            seen.extend(rel.iter().map(|r| r + s));
        }
        assert_eq!(seen, times, "{times:?}: events changed");
        parts
    }

    #[test]
    fn a_block_that_fits_is_one_part() {
        let parts = run(&[0, 5, 5, 9], 8, 64);
        assert_eq!(parts, vec![(0, 64, vec![0, 5, 5, 9])]);
        assert_eq!(run(&[], 8, 64), vec![(0, 64, vec![])]);
        assert_eq!(run(&[], 8, 0), vec![(0, 0, vec![])]);
    }

    #[test]
    fn exactly_the_capacity_is_one_part() {
        let parts = run(&[1, 2, 3, 4], 4, 16);
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn a_cut_falls_where_the_time_changes() {
        let parts = run(&[1, 2, 3, 4, 5, 6], 4, 16);
        assert_eq!(parts, vec![(0, 5, vec![1, 2, 3, 4]), (5, 11, vec![0, 1])]);
    }

    #[test]
    fn a_group_that_straddles_the_capacity_moves_to_the_next_part() {
        // 3, 7, 7, 7 with a capacity of 3: the 7s are cut at their start.
        let parts = run(&[3, 7, 7, 7], 3, 16);
        assert_eq!(parts, vec![(0, 7, vec![3]), (7, 9, vec![0, 0, 0])]);
    }

    #[test]
    fn more_events_than_the_capacity_at_one_time_make_event_only_parts() {
        let times = [10u32; 7];
        let parts = run(&times, 3, 32);
        assert_eq!(
            parts,
            vec![
                (0, 10, vec![]),
                (10, 0, vec![0, 0, 0]),
                (10, 0, vec![0, 0, 0]),
                (10, 22, vec![0]),
            ]
        );
    }

    #[test]
    fn a_group_at_frame_zero_starts_with_event_only_parts() {
        let parts = run(&[0, 0, 0, 0, 0], 2, 8);
        assert_eq!(
            parts,
            vec![(0, 0, vec![0, 0]), (0, 0, vec![0, 0]), (0, 8, vec![0])]
        );
    }

    #[test]
    fn a_block_with_no_frames_and_many_events() {
        let parts = run(&[0, 0, 0, 0, 0], 2, 0);
        assert_eq!(parts.iter().map(|p| p.2.len()).sum::<usize>(), 5);
        assert!(parts.iter().all(|p| p.1 == 0));
    }

    #[test]
    fn full_capacity_at_one_time() {
        // 1024 events at one frame: the case the design's test names.
        let times = vec![100u32; 1024];
        let parts = run(&times, 1024, 512);
        assert_eq!(parts.len(), 1);
        let times = vec![100u32; 1025];
        let parts = run(&times, 1024, 512);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1].1, 0);
    }

    #[test]
    fn every_small_shape_keeps_the_rules() {
        // All blocks of up to 7 events over 5 frames, capacities 1 to 4.
        for cap in 1..=4usize {
            for n in 0..=7usize {
                let mut times = vec![0u32; n];
                loop {
                    run(&times, cap, 5);
                    // the next non-decreasing sequence over 0..5
                    let Some(i) = (0..n).rev().find(|i| times[*i] < 4) else {
                        break;
                    };
                    let v = times[i] + 1;
                    for t in &mut times[i..] {
                        *t = v;
                    }
                }
            }
        }
    }
}
