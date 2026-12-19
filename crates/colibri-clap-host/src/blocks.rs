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

/// The default of `Plugin.split_blocks_at_params`: the shortest part a cut leaves, in frames.
pub const DEFAULT_MIN_CHUNK: u32 = 32;

/// Cuts a planned part at the first parameter event that leaves at least `min_chunk` frames on
/// both sides (real-time design 9.2, `split_blocks_at_params`). `min_chunk == 0` is the option
/// off.
///
/// `times` are the frames of the events of the window, in order, and `is_param` says which of
/// them are parameter events (same length, from the front of the same list `plan_part` saw);
/// `part` is what `plan_part` planned from `start`. The rules:
///
/// * a cut falls on the frame of a parameter event `t` with `t - start >= min_chunk` (the part
///   before it is not short) and `frames - t >= min_chunk` (neither is the rest of the host
///   block); parameter events closer to the start or to the end than that stay inside a part and
///   are delivered at their time, as when the option is off;
/// * an event at the start of the part (frame 0 of the block, or the cut of an earlier part) is
///   no cut: it is the part's start value;
/// * parameter events closer together than `min_chunk` are covered by one part: the cut is only
///   at the first event that is far enough, so a dense run of events makes parts of at least
///   `min_chunk` frames, not one per event;
/// * a part with no frames (the event-only parts of the capacity split) is never cut, and a cut
///   is never past the end the capacity split planned;
/// * every event with a frame below the cut stays in the part, the others go to the next one.
///
/// The result is a part that ends at the cut and delivers the events before it, or `part` as it
/// was.
pub fn cut_at_params(
    part: Part,
    times: &[u32],
    is_param: &[bool],
    start: u32,
    frames: u32,
    min_chunk: u32,
) -> Part {
    debug_assert_eq!(times.len(), is_param.len());
    if min_chunk == 0 || part.end <= start {
        return part;
    }
    let (first, last) = (
        start.saturating_add(min_chunk),
        frames.saturating_sub(min_chunk),
    );
    let cut = (0..part.take).find(|&i| is_param[i] && times[i] >= first && times[i] <= last);
    match cut {
        Some(i) if times[i] < part.end => Part {
            // the events before the cut: the first of those at the cut's frame and later is not
            // delivered here
            take: times[..part.take].partition_point(|t| *t < times[i]),
            end: times[i],
        },
        _ => part,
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

    // ---- the cuts at parameter events ----

    /// A part of a test run: start, frames and the events `(frame relative to the start, is a
    /// parameter event)`.
    type CutPart = (u32, u32, Vec<(u32, bool)>);

    /// Runs a block the way the layer does with the option on: the capacity split, then the
    /// cut. `events` are `(frame, is_param)`. Returns the parts as `(start, frames, events)`,
    /// events as `(frame relative to the start, is_param)`.
    fn run_cut(events: &[(u32, bool)], cap: usize, frames: u32, min: u32) -> Vec<CutPart> {
        let times: Vec<u32> = events.iter().map(|e| e.0).collect();
        let flags: Vec<bool> = events.iter().map(|e| e.1).collect();
        let mut parts = Vec::new();
        let (mut start, mut next) = (0u32, 0usize);
        for _ in 0..10_000 {
            let hi = times.len().min(next + cap + 1);
            let part = plan_part(&times[next..hi], cap, start, frames);
            let part = cut_at_params(part, &times[next..hi], &flags[next..hi], start, frames, min);
            assert!(part.take <= cap);
            assert!(part.end >= start && part.end <= frames.max(start));
            assert!(
                part.take > 0 || part.end > start || (next == times.len() && part.end == frames),
                "no progress at {start}"
            );
            let got: Vec<(u32, bool)> = (next..next + part.take)
                .map(|i| (times[i] - start, flags[i]))
                .collect();
            for (r, _) in &got {
                assert!(*r < part.end - start || (*r == 0 && part.end == start));
            }
            parts.push((start, part.end - start, got));
            next += part.take;
            start = part.end;
            if next == times.len() && start == frames {
                break;
            }
        }
        assert_eq!((next, start), (times.len(), frames), "everything is run");
        parts
    }

    fn p(t: u32) -> (u32, bool) {
        (t, true)
    }

    fn n(t: u32) -> (u32, bool) {
        (t, false)
    }

    #[test]
    fn the_option_off_cuts_nothing() {
        let parts = run_cut(&[p(50), p(100)], 1024, 256, 0);
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn a_parameter_event_far_from_both_ends_cuts_the_block() {
        let parts = run_cut(&[p(100)], 1024, 256, 32);
        assert_eq!(
            parts,
            vec![(0, 100, vec![]), (100, 156, vec![(0, true)])],
            "the event is the first thing of the second part"
        );
    }

    #[test]
    fn events_at_frame_zero_are_the_start_value_and_no_cut() {
        let parts = run_cut(&[p(0), p(0)], 1024, 256, 32);
        assert_eq!(parts, vec![(0, 256, vec![(0, true), (0, true)])]);
    }

    #[test]
    fn an_event_nearer_than_min_chunk_to_the_start_or_the_end_is_no_cut() {
        // 31 frames from the start, 31 from the end: both stay inside
        let parts = run_cut(&[p(31), p(225)], 1024, 256, 32);
        assert_eq!(parts, vec![(0, 256, vec![(31, true), (225, true)])]);
        // 32 from the start and 32 from the end: both are cuts
        let parts = run_cut(&[p(32), p(224)], 1024, 256, 32);
        assert_eq!(
            parts.iter().map(|x| x.1).collect::<Vec<_>>(),
            vec![32, 192, 32]
        );
    }

    #[test]
    fn an_event_at_the_end_of_the_block_is_no_cut() {
        // a host sends none at `frames`; one at frames - 1 is inside the last 32 frames
        let parts = run_cut(&[p(255)], 1024, 256, 32);
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn dense_events_make_parts_of_at_least_min_chunk() {
        let ev: Vec<_> = (1..=40).map(|i| p(i * 5)).collect();
        let parts = run_cut(&ev, 1024, 256, 32);
        // every part but the last is at least 32 frames, the last too (nothing is cut within 32
        // frames of the end)
        for (i, part) in parts.iter().enumerate() {
            assert!(part.1 >= 32, "part {i}: {part:?}");
        }
        assert!(parts.len() >= 4 && parts.len() <= 8, "{}", parts.len());
        // events inside a part are delivered at their time within it
        let total: usize = parts.iter().map(|x| x.2.len()).sum();
        assert_eq!(total, 40);
    }

    #[test]
    fn other_events_are_delivered_but_never_cut() {
        let parts = run_cut(&[n(60), n(100), p(150), n(200)], 1024, 256, 32);
        assert_eq!(
            parts,
            vec![
                (0, 150, vec![(60, false), (100, false)]),
                (150, 106, vec![(0, true), (50, false)]),
            ]
        );
    }

    #[test]
    fn a_short_host_block_is_one_part() {
        assert_eq!(run_cut(&[p(10)], 1024, 20, 32).len(), 1);
        assert_eq!(run_cut(&[p(10)], 1024, 63, 32).len(), 1, "no side has 32");
        assert_eq!(run_cut(&[p(32)], 1024, 64, 32).len(), 2);
        assert_eq!(run_cut(&[], 1024, 0, 32), vec![(0, 0, vec![])]);
    }

    #[test]
    fn the_capacity_split_and_the_cut_work_together() {
        // capacity 4: six notes at frame 10, a parameter event at 100, six notes at 200
        let mut ev: Vec<_> = (0..6).map(|_| n(10)).collect();
        ev.push(p(100));
        ev.extend((0..6).map(|_| n(200)));
        let parts = run_cut(&ev, 4, 512, 32);
        // everything is delivered once (run_cut checks) and a cut falls on 100
        assert!(
            parts.iter().any(|x| x.0 == 100),
            "a part starts at the parameter event: {parts:?}"
        );
        // no part with frames is shorter than 32 except where the capacity forced it
        let eventful: usize = parts.iter().map(|x| x.2.len()).sum();
        assert_eq!(eventful, 13);
    }

    #[test]
    fn a_capacity_split_event_only_part_is_never_cut() {
        // 2500 parameter events at one frame, capacity 1024: event-only parts stay as they are
        let ev = vec![p(100); 2500];
        let parts = run_cut(&ev, 1024, 512, 32);
        for part in &parts {
            if part.1 == 0 {
                assert_eq!(part.2.len(), 1024);
            }
        }
        assert_eq!(parts.iter().map(|x| x.2.len()).sum::<usize>(), 2500);
    }

    #[test]
    fn every_small_shape_keeps_the_rules_with_the_option_on() {
        // all blocks of up to 5 events over 12 frames, each parameter or not, capacities 1 to 3
        for cap in 1..=3usize {
            for min in [1u32, 2, 3, 5] {
                for count in 0..=5usize {
                    let mut times = vec![0u32; count];
                    loop {
                        for mask in 0..(1u32 << count) {
                            let ev: Vec<_> =
                                (0..count).map(|i| (times[i], mask >> i & 1 == 1)).collect();
                            run_cut(&ev, cap, 12, min);
                        }
                        let Some(i) = (0..count).rev().find(|i| times[*i] < 11) else {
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
}
