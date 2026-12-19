//! The parameter output of compiled code: the rules of `set_param`, `set_param_at`,
//! `begin_gesture` and `end_gesture` (real-time design 9.2) over the block's out-event buffer.
//!
//! The buffer holds `cap` events. What the rules guarantee, whatever the code does:
//!
//! * a gesture that is open can always be closed: `begin_gesture` takes a slot only when there
//!   is room for its own end and for the ends of every gesture already open, and `end_gesture`
//!   always succeeds;
//! * a value event leaves that room alone; when the buffer has no more, it replaces the latest
//!   value of the same parameter that no gesture event of that parameter follows (the host sees
//!   the newest value, at the newest time), and otherwise it is dropped and counted;
//! * a gesture event is stamped with the latest time of the events before it, and a value event
//!   with its frame or the time of the latest gesture event of the same parameter, whichever is
//!   later, so that sorting the buffer by time (stably) keeps each of them between the events it
//!   was called between: a value set after `begin_gesture(p)` is never sorted before the begin,
//!   and one set after `end_gesture(p)` never before the end.

use colibri_rt_abi::{OutEvent, OutEventBlock};

/// `OutEvent::kind` of a value.
pub const KIND_VALUE: u8 = 1;
/// `OutEvent::kind` of the start of a gesture.
pub const KIND_BEGIN: u8 = 2;
/// `OutEvent::kind` of the end of a gesture.
pub const KIND_END: u8 = 3;

/// The out-event buffer of one block, as the shims see it.
pub struct OutView<'a> {
    pub len: &'a mut u32,
    pub dropped: &'a mut u32,
    /// How many gestures are open.
    pub open: &'a mut u32,
    /// One byte per parameter: 1 while its gesture is open.
    pub flags: &'a mut [u8],
    /// The whole buffer: `items.len()` is the capacity.
    pub items: &'a mut [OutEvent],
}

impl<'a> OutView<'a> {
    /// The view of a block's buffer, for a table of `params` parameters.
    ///
    /// # Safety
    /// `block.items` must point to `block.cap` events and `block.open_flags` to `params` bytes,
    /// both live and used by nothing else for `'a`.
    pub unsafe fn of_block(block: &'a mut OutEventBlock, params: usize) -> OutView<'a> {
        let (items, flags) = if block.items.is_null() || block.open_flags.is_null() {
            (&mut [][..], &mut [][..])
        } else {
            // SAFETY: the caller promises both ranges.
            unsafe {
                (
                    std::slice::from_raw_parts_mut(block.items, block.cap as usize),
                    std::slice::from_raw_parts_mut(block.open_flags, params),
                )
            }
        };
        OutView {
            len: &mut block.len,
            dropped: &mut block.dropped,
            open: &mut block.open,
            flags,
            items,
        }
    }

    fn free(&self) -> usize {
        self.items.len().saturating_sub(*self.len as usize)
    }

    fn latest_time(&self) -> u32 {
        self.items[..*self.len as usize]
            .iter()
            .map(|e| e.time)
            .max()
            .unwrap_or(0)
    }

    /// The time of the latest gesture event of `id` in the buffer (0 when there is none).
    fn last_gesture_time(&self, id: i32) -> u32 {
        self.items[..*self.len as usize]
            .iter()
            .rev()
            .find(|e| e.id == id && e.kind != KIND_VALUE)
            .map_or(0, |e| e.time)
    }

    fn push(&mut self, e: OutEvent) {
        self.items[*self.len as usize] = e;
        *self.len += 1;
    }

    fn drop_one(&mut self) {
        *self.dropped = self.dropped.saturating_add(1);
    }

    /// A value event for parameter `id` at `time` (a frame of the part). The caller checked `id`
    /// against the parameters.
    pub fn value(&mut self, id: usize, value: f64, time: u32) {
        let id32 = id as i32;
        // A value that follows a gesture event of its parameter is stamped no earlier than it.
        let time = time.max(self.last_gesture_time(id32));
        if self.free() > *self.open as usize {
            self.push(OutEvent {
                kind: KIND_VALUE,
                time,
                id: id32,
                value,
            });
            return;
        }
        // Full: the newest value replaces the latest one of this parameter, unless a gesture
        // event of it came after (the order against that event would change).
        let n = *self.len as usize;
        for e in self.items[..n].iter_mut().rev() {
            if e.id != id32 {
                continue;
            }
            if e.kind == KIND_VALUE {
                e.time = time;
                e.value = value;
                return;
            }
            break;
        }
        self.drop_one();
    }

    /// The start of a gesture on `id`. A gesture that is open stays open (no second event).
    pub fn begin(&mut self, id: usize) {
        if self.flags[id] != 0 {
            return;
        }
        // Room for this event, its end, and the ends of the gestures open.
        if self.free() < *self.open as usize + 2 {
            self.drop_one();
            return;
        }
        let time = self.latest_time();
        self.push(OutEvent {
            kind: KIND_BEGIN,
            time,
            id: id as i32,
            value: 0.0,
        });
        self.flags[id] = 1;
        *self.open += 1;
    }

    /// The end of the gesture on `id`; a gesture that is not open has nothing to end.
    pub fn end(&mut self, id: usize) {
        if self.flags[id] == 0 {
            return;
        }
        let time = self.latest_time();
        // `begin` and `value` kept the room.
        debug_assert!(self.free() > 0);
        if self.free() == 0 {
            return;
        }
        self.push(OutEvent {
            kind: KIND_END,
            time,
            id: id as i32,
            value: 0.0,
        });
        self.flags[id] = 0;
        *self.open -= 1;
    }

    /// Sorts the events by time, keeping the order of those at one time.
    pub fn sort(&mut self) {
        sort_by_time(&mut self.items[..*self.len as usize]);
    }

    /// Empties the buffer for the next part; the open gestures stay open.
    pub fn clear(&mut self) {
        *self.len = 0;
    }

    /// The ids whose gesture is open.
    pub fn open_ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.flags
            .iter()
            .enumerate()
            .filter(|(_, f)| **f != 0)
            .map(|(i, _)| i)
    }

    /// Marks every gesture closed (after the layer sent their ends itself).
    pub fn close_all(&mut self) {
        self.flags.fill(0);
        *self.open = 0;
    }
}

/// A stable sort by time that allocates nothing (insertion sort: the buffer holds a few hundred
/// events at most and is nearly sorted).
pub fn sort_by_time(items: &mut [OutEvent]) {
    for i in 1..items.len() {
        let mut j = i;
        while j > 0 && items[j - 1].time > items[j].time {
            items.swap(j - 1, j);
            j -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Buf {
        len: u32,
        dropped: u32,
        open: u32,
        flags: Vec<u8>,
        items: Vec<OutEvent>,
    }

    impl Buf {
        fn new(cap: usize, params: usize) -> Buf {
            Buf {
                len: 0,
                dropped: 0,
                open: 0,
                flags: vec![0; params],
                items: vec![
                    OutEvent {
                        kind: 0,
                        time: 0,
                        id: 0,
                        value: 0.0
                    };
                    cap
                ],
            }
        }

        fn view(&mut self) -> OutView<'_> {
            OutView {
                len: &mut self.len,
                dropped: &mut self.dropped,
                open: &mut self.open,
                flags: &mut self.flags,
                items: &mut self.items,
            }
        }

        fn events(&self) -> Vec<(u8, u32, i32, f64)> {
            self.items[..self.len as usize]
                .iter()
                .map(|e| (e.kind, e.time, e.id, e.value))
                .collect()
        }
    }

    #[test]
    fn values_and_a_gesture_are_recorded_in_order() {
        let mut b = Buf::new(8, 2);
        {
            let mut v = b.view();
            v.begin(1);
            v.value(1, 0.5, 3);
            v.value(0, 0.25, 7);
            v.end(1);
        }
        assert_eq!(
            b.events(),
            vec![
                (KIND_BEGIN, 0, 1, 0.0),
                (KIND_VALUE, 3, 1, 0.5),
                (KIND_VALUE, 7, 0, 0.25),
                (KIND_END, 7, 1, 0.0)
            ]
        );
        assert_eq!((b.open, b.dropped), (0, 0));
        assert_eq!(b.flags, vec![0, 0]);
    }

    #[test]
    fn a_second_begin_and_a_stray_end_do_nothing() {
        let mut b = Buf::new(8, 1);
        {
            let mut v = b.view();
            v.end(0);
            v.begin(0);
            v.begin(0);
        }
        assert_eq!(b.len, 1);
        assert_eq!(b.open, 1);
        assert_eq!(b.dropped, 0);
    }

    #[test]
    fn a_begin_needs_room_for_every_end() {
        // cap 4, one open: a second begin needs 1 + 2 = 3 free; after the first begin 3 are free.
        let mut b = Buf::new(4, 3);
        {
            let mut v = b.view();
            v.begin(0); // free 4 >= 2: taken, free 3
            v.begin(1); // free 3 >= 1 + 2: taken, free 2
            v.begin(2); // free 2 < 2 + 2: dropped
        }
        assert_eq!((b.len, b.open, b.dropped), (2, 2, 1));
        assert_eq!(b.flags, vec![1, 1, 0]);
        // both can be closed
        {
            let mut v = b.view();
            v.end(0);
            v.end(1);
        }
        assert_eq!((b.len, b.open), (4, 0));
    }

    #[test]
    fn values_leave_the_room_for_the_ends_of_open_gestures() {
        let mut b = Buf::new(4, 2);
        {
            let mut v = b.view();
            v.begin(0); // len 1, open 1
            v.value(0, 1.0, 1); // free 3 > 1: len 2
            v.value(0, 2.0, 2); // free 2 > 1: len 3
            v.value(0, 3.0, 3); // free 1 <= 1: no room; the latest value of 0 has no gesture event after: replaced
        }
        assert_eq!(b.len, 3);
        assert_eq!(b.dropped, 0);
        assert_eq!(b.events()[2], (KIND_VALUE, 3, 0, 3.0));
        {
            let mut v = b.view();
            v.end(0);
        }
        assert_eq!(b.len, 4);
        assert_eq!(b.open, 0);
    }

    #[test]
    fn a_value_does_not_replace_across_a_gesture_event_of_its_parameter() {
        let mut b = Buf::new(3, 1);
        {
            let mut v = b.view();
            v.value(0, 1.0, 0);
            v.begin(0); // free 2 >= 2: taken; free 1
            v.end(0); // taken; free 0
            v.value(0, 9.0, 5); // full; latest event of 0 is the end: dropped
        }
        assert_eq!((b.len, b.dropped), (3, 1));
        assert_eq!(b.events()[0], (KIND_VALUE, 0, 0, 1.0));
    }

    #[test]
    fn a_value_of_another_parameter_with_no_value_to_replace_is_dropped() {
        let mut b = Buf::new(2, 3);
        {
            let mut v = b.view();
            v.value(0, 1.0, 0);
            v.value(1, 2.0, 0);
            v.value(2, 3.0, 0);
        }
        assert_eq!((b.len, b.dropped), (2, 1));
    }

    #[test]
    fn a_gesture_event_takes_the_latest_time_so_far() {
        let mut b = Buf::new(8, 1);
        {
            let mut v = b.view();
            v.value(0, 1.0, 40);
            v.begin(0);
            v.value(0, 2.0, 10);
            v.end(0);
            v.sort();
        }
        // The begin takes the latest time so far, 40; the value set after it at frame 10 is
        // stamped 40 too (not earlier than the begin), and so is the end: in buffer order.
        let kinds: Vec<u8> = b.events().iter().map(|e| e.0).collect();
        assert_eq!(kinds, vec![KIND_VALUE, KIND_BEGIN, KIND_VALUE, KIND_END]);
        let times: Vec<u32> = b.events().iter().map(|e| e.1).collect();
        assert_eq!(times, vec![40, 40, 40, 40]);
    }

    #[test]
    fn a_value_after_a_begin_is_never_sorted_before_it() {
        let mut b = Buf::new(8, 2);
        {
            let mut v = b.view();
            v.value(1, 0.0, 30); // another parameter at 30: the begin takes 30
            v.begin(0);
            v.value(0, 0.5, 5); // set at frame 5, after the begin
            v.value(1, 0.25, 2); // another parameter: keeps its own frame
            v.end(0);
            v.value(0, 0.75, 1); // after the end: not before it either
            v.sort();
        }
        let ev = b.events();
        let pos = |kind, id| ev.iter().position(|e| e.0 == kind && e.2 == id).unwrap();
        let (begin, end) = (pos(KIND_BEGIN, 0), pos(KIND_END, 0));
        let values: Vec<usize> = (0..ev.len())
            .filter(|i| ev[*i].0 == KIND_VALUE && ev[*i].2 == 0)
            .collect();
        assert_eq!(values.len(), 2, "{ev:?}");
        assert!(begin < values[0] && values[0] < end, "inside: {ev:?}");
        assert!(end < values[1], "after the end: {ev:?}");
        assert_eq!(ev[values[0]].1, 30, "{ev:?}");
        // the other parameter's value keeps its frame (and sorts before the begin at 30)
        let other = ev
            .iter()
            .find(|e| e.0 == KIND_VALUE && e.2 == 1 && e.3 == 0.25);
        assert_eq!(other.unwrap().1, 2);
    }

    #[test]
    fn the_sort_is_stable() {
        let mk = |t, id| OutEvent {
            kind: KIND_VALUE,
            time: t,
            id,
            value: 0.0,
        };
        let mut items = vec![mk(5, 0), mk(2, 1), mk(5, 2), mk(2, 3), mk(1, 4)];
        sort_by_time(&mut items);
        let order: Vec<i32> = items.iter().map(|e| e.id).collect();
        assert_eq!(order, vec![4, 1, 3, 0, 2]);
    }

    #[test]
    fn open_gestures_survive_a_clear_and_can_be_listed() {
        let mut b = Buf::new(8, 3);
        let mut v = b.view();
        v.begin(2);
        v.value(2, 0.5, 4);
        v.clear();
        assert_eq!(*v.len, 0);
        assert_eq!(v.open_ids().collect::<Vec<_>>(), vec![2]);
        v.close_all();
        assert_eq!(*v.open, 0);
        assert_eq!(v.open_ids().count(), 0);
    }

    #[test]
    fn a_block_view_is_the_same_buffer() {
        let mut items = vec![
            OutEvent {
                kind: 0,
                time: 0,
                id: 0,
                value: 0.0
            };
            4
        ];
        let mut flags = vec![0u8; 2];
        let mut block = OutEventBlock {
            cap: 4,
            len: 0,
            dropped: 0,
            open: 0,
            open_flags: flags.as_mut_ptr(),
            items: items.as_mut_ptr(),
        };
        // SAFETY: the arrays are live and hold `cap` events and 2 flags.
        let mut v = unsafe { OutView::of_block(&mut block, 2) };
        v.value(1, 0.75, 2);
        v.begin(0);
        assert_eq!(block.len, 2);
        assert_eq!(block.open, 1);
        assert_eq!(items[0].value, 0.75);
        assert_eq!(flags, vec![1, 0]);
    }
}
