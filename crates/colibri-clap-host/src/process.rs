//! One host block through compiled code: the per-block wrapper of the real-time design (3.6).
//!
//! The wrapper is independent of the CLAP binding: it takes the host's buffers and event list as
//! [`BlockIo`] and a [`HostSide`], so that the rules (block splitting, parameter values at block
//! start, the out-event drain, faults, the status of several parts) are tested here with Rust
//! functions standing in for compiled code, which have the same C signature.

use colibri_rt_abi::{FAULT_SHIM_PANIC, Fault, TransportBlock};

use crate::blocks::{cut_at_params, plan_part};
use crate::events::{Norm, PARAM};
use crate::instance::{EVENT_CAP, Instance, MAX_CHANNELS, Transport};
use crate::outevents::{KIND_BEGIN, KIND_END, KIND_VALUE};
use crate::status::{Status, combine_all};

/// An output event for the host, with its frame in the host block and the dense parameter index.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HostOut {
    Value { time: u32, index: usize, value: f64 },
    Begin { time: u32, index: usize },
    End { time: u32, index: usize },
}

/// What the wrapper needs of the host's event lists.
pub trait HostSide {
    /// How many events the input list has.
    fn event_count(&self) -> u32;
    /// Event `i`, normalised, or `None` for one that is not passed on (an unknown parameter, an
    /// event kind the package does not have).
    fn event(&self, i: u32) -> Option<Norm>;
    /// Appends an event to the host's output list.
    fn push(&mut self, event: HostOut);
}

/// The host's buffers for one block.
pub struct BlockIo<'a> {
    pub frames: u32,
    pub inputs: &'a [*const f32],
    pub outputs: &'a [*mut f32],
    pub sidechain: &'a [*const f32],
    pub constant_mask: u64,
    pub transport: Option<Transport>,
}

/// How a block ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlockResult {
    Done(Status),
    /// Compiled code faulted (or `process` returned a value that is no status): the outputs are
    /// silent, the open gestures are ended, the instance is faulted.
    Fault(Fault),
    /// The instance faulted in an earlier block: the outputs are silent.
    AlreadyFaulted,
}

/// Sets flush-to-zero and denormals-are-zero for its lifetime (x86-64; flush-to-zero on
/// aarch64), and puts the mode back.
pub struct FlushDenormals {
    old: u64,
}

impl FlushDenormals {
    #[allow(deprecated)]
    pub fn new() -> FlushDenormals {
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: reading and writing MXCSR changes only the rounding and denormal modes of
            // this thread, which the guard puts back.
            unsafe {
                let old = std::arch::x86_64::_mm_getcsr();
                std::arch::x86_64::_mm_setcsr(old | 0x8040);
                FlushDenormals {
                    old: u64::from(old),
                }
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            let old: u64;
            // SAFETY: FPCR is this thread's floating-point control register; bit 24 is FZ.
            unsafe {
                std::arch::asm!("mrs {0}, fpcr", out(reg) old, options(nomem, nostack));
                std::arch::asm!("msr fpcr, {0}", in(reg) old | (1 << 24), options(nomem, nostack));
            }
            FlushDenormals { old }
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        FlushDenormals { old: 0 }
    }
}

impl Default for FlushDenormals {
    fn default() -> Self {
        FlushDenormals::new()
    }
}

impl Drop for FlushDenormals {
    #[allow(deprecated)]
    fn drop(&mut self) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: puts MXCSR back as `new` found it.
        unsafe {
            std::arch::x86_64::_mm_setcsr(self.old as u32);
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: puts FPCR back as `new` found it.
        unsafe {
            std::arch::asm!("msr fpcr, {0}", in(reg) self.old, options(nomem, nostack));
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let _ = self.old;
    }
}

impl Instance {
    /// Stores the value of a parameter event the host sent (the same store as the host's flush).
    pub fn store_param(&self, index: usize, value: f64) {
        self.params.set(index, value);
    }

    fn fill_window(&mut self, host: &dyn HostSide, cursor: &mut u32, frames: u32, last: &mut u32) {
        while self.window.len() < EVENT_CAP + 1 && *cursor < host.event_count() {
            let i = *cursor;
            *cursor += 1;
            // Each event of the host's list goes through here once, in order: an id-only note
            // off becomes one for its key and channel (or is dropped if the id is unknown).
            let Some(mut e) = host.event(i).and_then(|e| self.note_ids.resolve(e)) else {
                continue;
            };
            // The host sorts its events and keeps them below `frames`; if it does not, the
            // block's own rules (times in order, inside the part) still hold.
            e.time = e.time.min(frames.saturating_sub(1)).max(*last);
            *last = e.time;
            self.window.push(e);
            self.window_times.push(e.time);
            self.window_param.push(e.kind == PARAM);
        }
    }

    fn point_part(&mut self, block: &BlockIo<'_>, start: u32) {
        let (ni, no, ns) = (
            block.inputs.len(),
            block.outputs.len(),
            block.sidechain.len(),
        );
        for c in 0..ni {
            // SAFETY: the host's channel holds `frames` samples and `start <= frames`.
            self.part_in[c] = unsafe { block.inputs[c].add(start as usize) };
        }
        for c in 0..no {
            // SAFETY: as above.
            self.part_out[c] = unsafe { block.outputs[c].add(start as usize) };
        }
        for c in 0..ns {
            // SAFETY: as above.
            self.part_side[c] = unsafe { block.sidechain[c].add(start as usize) };
        }
    }

    /// Runs one host block: parts of at most [`EVENT_CAP`] events, each a call of compiled
    /// `process`, with the out events of each drained after it. `host` is the host's lists.
    ///
    /// Inputs and outputs of more than 64 channels are not passed (the caller refuses them).
    pub fn process_block(&mut self, block: &BlockIo<'_>, host: &mut dyn HostSide) -> BlockResult {
        if self.faulted {
            silence(block, 0);
            return BlockResult::AlreadyFaulted;
        }
        debug_assert!(block.inputs.len() <= MAX_CHANNELS && block.outputs.len() <= MAX_CHANNELS);
        let frames = block.frames;
        self.window.clear();
        self.window_times.clear();
        self.window_param.clear();
        let (mut cursor, mut last, mut start) = (0u32, 0u32, 0u32);
        let mut combined: Option<Status> = None;
        self.io.in_channels = block.inputs.len() as u32;
        self.io.out_channels = block.outputs.len() as u32;
        self.io.side_channels = block.sidechain.len() as u32;
        self.io.constant_in = block.constant_mask;
        loop {
            self.fill_window(&*host, &mut cursor, frames, &mut last);
            let part = plan_part(&self.window_times, EVENT_CAP, start, frames);
            // `split_blocks_at_params`: the part may end sooner, at a parameter event. The
            // values at its start are stored below, as for any part.
            let part = cut_at_params(
                part,
                &self.window_times,
                &self.window_param,
                start,
                frames,
                self.min_chunk,
            );
            self.point_part(block, start);
            self.events.fill(&self.window[..part.take], start);
            self.io.frames = part.end - start;
            self.io.events.count = part.take as u32;
            self.io.out_events.len = 0;
            match &block.transport {
                Some(t) => self.set_transport(t, start),
                // The host sent none: nothing is valid, whatever an earlier block had.
                None => self.io.transport = TransportBlock::default(),
            }
            // The values the host set at the start of the part are what `params.get` reads.
            for e in &self.window[..part.take] {
                if e.kind == PARAM && e.time == start {
                    self.params.set(e.id as usize, e.value);
                }
            }
            self.touched.fill(0);
            self.io.budget = self
                .entries
                .process_budget
                .for_call(self.io.frames, part.take as u32);
            self.io.fault = Fault::default();
            let result = self.call_process();
            let fault = match result {
                Ok(v) => match Status::from_value(v) {
                    Some(s) => {
                        combined = Some(combined.map_or(s, |c| c.combine(s)));
                        None
                    }
                    None => Some(Fault {
                        code: colibri_rt_abi::FAULT_ASSERT,
                        fn_id: 0,
                        line: 0,
                        aux: v,
                    }),
                },
                Err(f) => Some(f),
            };
            if self.io.fault.code != 0 {
                let f = self.io.fault;
                return self.fail(block, host, start, cursor, f);
            }
            if let Some(f) = fault {
                return self.fail(block, host, start, cursor, f);
            }
            self.drain(host, start);
            // The rest of the part's parameter events, unless compiled code set that parameter.
            for e in &self.window[..part.take] {
                if e.kind == PARAM && e.time != start && self.touched[e.id as usize] == 0 {
                    self.params.set(e.id as usize, e.value);
                }
            }
            self.window.drain(..part.take);
            self.window_times.drain(..part.take);
            self.window_param.drain(..part.take);
            start = part.end;
            if self.window.is_empty() && cursor >= host.event_count() && start >= frames {
                break;
            }
        }
        BlockResult::Done(combine_all(combined))
    }

    fn call_process(&mut self) -> Result<i64, Fault> {
        let (f, root) = (self.entries.process, self.entries.root);
        let io = self.io_ptr();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `f` is the compiled `process` of the activated root, `io` the instance's
            // block, which stays live for the call.
            unsafe { f(io, root) }
        }));
        r.map_err(|_| Fault {
            code: FAULT_SHIM_PANIC,
            fn_id: 0,
            line: 0,
            aux: 0,
        })
    }

    /// Forgets the note ids: a host reset ends the notes, whether or not the code has a reset to
    /// run, so no id is left to end. Allocation-free.
    pub fn forget_note_ids(&mut self) {
        self.note_ids.clear();
    }

    /// Calls the compiled `reset` (if the processor has one that the object holds).
    ///
    /// The parameter output of a reset is dropped (the calls are no-ops, see `in_reset`): the
    /// host can receive events only in a `process` or a `flush`, and a reset is neither. A
    /// gesture that was open stays open (a reset does not end it: the code ends it later).
    ///
    /// This does not touch the note ids: it also runs when processing starts (after a sleep, say),
    /// and that does not end the voices. A host reset forgets them with [`Instance::forget_note_ids`].
    pub fn reset(&mut self) -> Result<(), Fault> {
        let Some((f, hint)) = self.entries.reset else {
            return Ok(());
        };
        if self.faulted {
            return Ok(());
        }
        self.io.frames = 0;
        self.io.events.count = 0;
        self.io.out_events.len = 0;
        self.io.transport = TransportBlock::default();
        self.io.budget = hint.for_call(0, 0);
        self.io.fault = Fault::default();
        // A reset has no host block to put output in: `set_param`, `set_param_at`,
        // `begin_gesture` and `end_gesture` do nothing during it (the shims check this flag).
        self.in_reset = true;
        let (root, io) = (self.entries.root, self.io_ptr());
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: as in `call_process`.
            unsafe { f(io, root) }
        }));
        self.in_reset = false;
        let fault = match r {
            Ok(()) => self.io.fault,
            Err(_) => Fault {
                code: FAULT_SHIM_PANIC,
                ..Fault::default()
            },
        };
        if fault.code != 0 {
            self.faulted = true;
            return Err(fault);
        }
        Ok(())
    }

    /// Hands the out events of the part just run to the host, at `offset` frames into its block,
    /// in time order, and empties the buffer for the next part.
    fn drain(&mut self, host: &mut dyn HostSide, offset: u32) {
        let mut view = self.out_view();
        view.sort();
        for e in &view.items[..*view.len as usize] {
            let (time, index) = (e.time.saturating_add(offset), e.id as usize);
            host.push(match e.kind {
                KIND_VALUE => HostOut::Value {
                    time,
                    index,
                    value: e.value,
                },
                KIND_BEGIN => HostOut::Begin { time, index },
                KIND_END => HostOut::End { time, index },
                _ => continue,
            });
        }
        view.clear();
    }

    /// The block ends in a fault: silence for the whole host block, an end for every gesture
    /// still open, the instance marked. What the code asked of the host before the fault (the
    /// part's out events) is still passed on, so that every gesture the host heard begin is
    /// ended.
    fn fail(
        &mut self,
        block: &BlockIo<'_>,
        host: &mut dyn HostSide,
        start: u32,
        cursor: u32,
        fault: Fault,
    ) -> BlockResult {
        self.faulted = true;
        silence(block, 0);
        self.drain(host, start);
        // The host's parameter events of the parts that did not run (and of the part that
        // faulted) are still the host's values: store them, the last one of a parameter wins.
        for e in &self.window {
            if e.kind == PARAM {
                self.params.set(e.id as usize, e.value);
            }
        }
        for i in cursor..host.event_count() {
            if let Some(e) = host.event(i)
                && e.kind == PARAM
            {
                self.params.set(e.id as usize, e.value);
            }
        }
        let end = block.frames.saturating_sub(1);
        let mut view = self.out_view();
        for index in view.open_ids() {
            host.push(HostOut::End { time: end, index });
        }
        view.close_all();
        BlockResult::Fault(fault)
    }

    /// Forgets the gestures still open (at deactivate): the host can take no events then, so
    /// there is nothing to end them with, and the next activation builds a new instance anyway.
    pub fn forget_gestures(&mut self) {
        self.out_view().close_all();
    }

    /// Whether a fault ended this instance's processing.
    pub fn is_faulted(&self) -> bool {
        self.faulted
    }

    /// Stores the parameter events of a host list that arrives outside `process` (a flush).
    pub fn flush(&mut self, host: &dyn HostSide) {
        for i in 0..host.event_count() {
            if let Some(e) = host.event(i)
                && e.kind == PARAM
            {
                self.params.set(e.id as usize, e.value);
            }
        }
    }
}

/// Zeroes every output channel from frame `from` to the end of the block.
fn silence(block: &BlockIo<'_>, from: u32) {
    for ch in block.outputs {
        if ch.is_null() {
            continue;
        }
        // SAFETY: the host's channel holds `frames` samples; nothing else uses it during the call.
        unsafe {
            std::ptr::write_bytes(
                ch.add(from as usize),
                0,
                (block.frames - from.min(block.frames)) as usize,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{NOTE_OFF, NOTE_ON, Norm};
    use crate::instance::{
        Entries, shim_begin_gesture, shim_end_gesture, shim_set_param, shim_set_param_at,
    };
    use colibri_rt_abi::rt::RtTableBuilder;
    use colibri_rt_abi::{BudgetHint, FAULT_BOUNDS, FAULT_NONE, IoBlock};
    use colibri_runtime::ParamValues;
    use std::cell::RefCell;

    /// What the fake compiled `process` does, and what it saw.
    #[derive(Default)]
    struct Script {
        /// The status each call returns, in turn (the last one repeats).
        statuses: Vec<i64>,
        /// `(frames, event count, first event time, params[0] as read)` of each call.
        calls: RefCell<Vec<(u32, u32, u32, f64)>>,
        params: Option<ParamValues>,
        /// Out-event calls made on every call: `(kind, id, value, frame)`; kind 1 value, 2
        /// begin, 3 end.
        out: Vec<(u8, i64, f64, i64)>,
        /// The same, made by `reset`.
        reset_out: Vec<(u8, i64, f64, i64)>,
        /// `transport.valid` as each `process` call saw it.
        valid: RefCell<Vec<u32>>,
        /// Fault on the call with this index.
        fault_on: Option<usize>,
        /// Copy input to output times this.
        gain: f32,
    }

    unsafe extern "C" fn fake_process(io: *mut IoBlock, root: usize) -> i64 {
        // SAFETY: the tests pass the address of a live `Script`. `io` is the instance's block;
        // it is only read and written through the raw pointer, never kept as a reference across
        // a shim call (the shims make their own reference to the instance).
        let s = unsafe { &*(root as *const Script) };
        let n = s.calls.borrow().len();
        // SAFETY: `io` is live; `time` has `count` entries.
        let (frames, count, out_channels, in_channels) = unsafe {
            (
                (*io).frames,
                (*io).events.count,
                (*io).out_channels,
                (*io).in_channels,
            )
        };
        let first = if count > 0 {
            // SAFETY: `time` has `count` entries.
            unsafe { *(*io).events.time }
        } else {
            u32::MAX
        };
        let p = s.params.as_ref().and_then(|p| p.get(0)).unwrap_or(f64::NAN);
        s.calls.borrow_mut().push((frames, count, first, p));
        // SAFETY: as above.
        s.valid.borrow_mut().push(unsafe { (*io).transport.valid });
        for c in 0..out_channels as usize {
            for i in 0..frames as usize {
                // SAFETY: the pointers of the part hold `frames` samples.
                unsafe {
                    let x = if (c as u32) < in_channels {
                        *(*io).inputs.add(c).read().add(i)
                    } else {
                        0.0
                    };
                    *(*io).outputs.add(c).read().add(i) = x * s.gain;
                }
            }
        }
        for (kind, id, v, frame) in &s.out {
            // SAFETY: the shims take the block of this call.
            unsafe {
                match kind {
                    1 => shim_set_param_at(io, *id, *v, *frame),
                    2 => shim_begin_gesture(io, *id),
                    3 => shim_end_gesture(io, *id),
                    _ => shim_set_param(io, *id, *v),
                }
            }
        }
        if s.fault_on == Some(n) {
            // SAFETY: `io` is live and no reference to it exists.
            unsafe {
                (*io).fault.code = FAULT_BOUNDS;
                (*io).fault.aux = 7;
            }
            return 0;
        }
        *s.statuses.get(n).or(s.statuses.last()).unwrap_or(&0)
    }

    unsafe extern "C" fn fake_reset(io: *mut IoBlock, root: usize) {
        // SAFETY: as above.
        let s = unsafe { &*(root as *const Script) };
        // SAFETY: as above.
        let count = unsafe { (*io).events.count };
        s.calls.borrow_mut().push((u32::MAX, count, 0, 0.0));
        for (kind, id, v, frame) in &s.reset_out {
            // SAFETY: the shims take the block of this call.
            unsafe {
                match kind {
                    1 => shim_set_param_at(io, *id, *v, *frame),
                    2 => shim_begin_gesture(io, *id),
                    3 => shim_end_gesture(io, *id),
                    _ => shim_set_param(io, *id, *v),
                }
            }
        }
    }

    struct Rig {
        inst: Box<Instance>,
        script: Box<Script>,
    }

    fn rig(script: Script, params: usize) -> Rig {
        rig_split(script, params, 0)
    }

    fn rig_split(mut script: Script, params: usize, min_chunk: u32) -> Rig {
        let values = ParamValues::new(params);
        script.params = Some(values.clone());
        let script = Box::new(script);
        let entries = Entries {
            process: fake_process,
            process_budget: BudgetHint::UNLIMITED,
            reset: Some((fake_reset, BudgetHint::UNLIMITED)),
            root: &*script as *const Script as usize,
        };
        let rt = RtTableBuilder::new().finish();
        let inst = Instance::new(entries, rt, Vec::new(), values, 48_000.0, min_chunk);
        Rig { inst, script }
    }

    struct Lists {
        input: Vec<Norm>,
        out: Vec<HostOut>,
    }

    impl HostSide for Lists {
        fn event_count(&self) -> u32 {
            self.input.len() as u32
        }
        fn event(&self, i: u32) -> Option<Norm> {
            self.input.get(i as usize).copied()
        }
        fn push(&mut self, event: HostOut) {
            self.out.push(event);
        }
    }

    fn lists(input: Vec<Norm>) -> Lists {
        Lists {
            input,
            out: Vec::new(),
        }
    }

    fn note(time: u32) -> Norm {
        Norm {
            kind: NOTE_ON,
            time,
            id: 60,
            chan: 0,
            value: 1.0,
            note_id: -1,
        }
    }

    fn param(time: u32, id: i32, value: f64) -> Norm {
        Norm {
            kind: PARAM,
            time,
            id,
            chan: 0,
            value,
            note_id: -1,
        }
    }

    fn run(r: &mut Rig, frames: u32, host: &mut Lists) -> (BlockResult, Vec<f32>, Vec<f32>) {
        run_with(r, frames, host, None)
    }

    fn run_with(
        r: &mut Rig,
        frames: u32,
        host: &mut Lists,
        transport: Option<Transport>,
    ) -> (BlockResult, Vec<f32>, Vec<f32>) {
        let input: Vec<f32> = (0..frames).map(|i| i as f32 + 1.0).collect();
        let mut out = vec![9.0f32; frames as usize];
        let (ins, outs) = ([input.as_ptr()], [out.as_mut_ptr()]);
        let block = BlockIo {
            frames,
            inputs: &ins,
            outputs: &outs,
            sidechain: &[],
            constant_mask: 0,
            transport,
        };
        let res = r.inst.process_block(&block, host);
        (res, input, out)
    }

    #[test]
    fn a_block_with_no_events_is_one_call_over_the_host_buffers() {
        let mut r = rig(
            Script {
                gain: 2.0,
                ..Script::default()
            },
            1,
        );
        let mut h = lists(vec![]);
        let (res, input, out) = run(&mut r, 8, &mut h);
        assert_eq!(res, BlockResult::Done(Status::Continue));
        assert_eq!(r.script.calls.borrow().len(), 1);
        assert_eq!(r.script.calls.borrow()[0].0, 8);
        let want: Vec<f32> = input.iter().map(|x| x * 2.0).collect();
        assert_eq!(out, want);
    }

    #[test]
    fn more_events_than_the_capacity_are_run_in_parts_over_the_same_buffers() {
        let mut r = rig(
            Script {
                gain: 1.0,
                ..Script::default()
            },
            1,
        );
        // 1500 events, three per frame from frame 0
        let events: Vec<Norm> = (0..1500u32).map(|i| note(i / 3)).collect();
        let mut h = lists(events);
        let (res, input, out) = run(&mut r, 2000, &mut h);
        assert_eq!(res, BlockResult::Done(Status::Continue));
        let calls = r.script.calls.borrow();
        assert_eq!(calls.len(), 2, "{calls:?}");
        // the first part ends where the 1025th event's time begins: frame 341 (1023 events
        // below it ... the group of three at 341 straddles the capacity, so it moves)
        assert_eq!(calls[0].1 + calls[1].1, 1500);
        assert_eq!(calls[0].0 + calls[1].0, 2000);
        assert_eq!(out, input, "every frame processed once, in place of order");
    }

    #[test]
    fn more_than_the_capacity_at_one_frame_makes_event_only_parts() {
        let mut r = rig(Script::default(), 1);
        let mut h = lists(vec![note(5); 2500]);
        let (res, _, _) = run(&mut r, 64, &mut h);
        assert_eq!(res, BlockResult::Done(Status::Continue));
        let calls = r.script.calls.borrow();
        let shape: Vec<(u32, u32)> = calls.iter().map(|c| (c.0, c.1)).collect();
        assert_eq!(shape, vec![(5, 0), (0, 1024), (0, 1024), (59, 452)]);
    }

    #[test]
    fn the_status_of_the_block_is_the_highest_priority_of_its_parts() {
        let mut r = rig(
            Script {
                statuses: vec![3, 2, 3],
                ..Script::default()
            },
            1,
        );
        let mut h = lists(vec![note(1); 2049]);
        let (res, _, _) = run(&mut r, 16, &mut h);
        assert_eq!(r.script.calls.borrow().len(), 4);
        // statuses of the calls: 3 (sleep), 2 (tail), 3, 3 -> tail
        assert_eq!(res, BlockResult::Done(Status::Tail));
        let mut r = rig(
            Script {
                statuses: vec![3, 0, 3],
                ..Script::default()
            },
            1,
        );
        let mut h = lists(vec![note(1); 2049]);
        assert_eq!(
            run(&mut r, 16, &mut h).0,
            BlockResult::Done(Status::Continue)
        );
    }

    #[test]
    fn the_host_values_of_the_start_are_what_the_block_reads() {
        let mut r = rig(Script::default(), 2);
        let mut h = lists(vec![
            param(0, 0, 0.25),
            param(10, 0, 0.75),
            param(10, 1, 5.0),
        ]);
        run(&mut r, 32, &mut h);
        // read at the call: the value of frame 0
        assert_eq!(r.script.calls.borrow()[0].3, 0.25);
        // after the block both are stored
        assert_eq!(r.inst.params.get(0), Some(0.75));
        assert_eq!(r.inst.params.get(1), Some(5.0));
    }

    #[test]
    fn a_value_the_code_set_is_not_overwritten_by_the_hosts_later_event() {
        let mut r = rig(
            Script {
                out: vec![(1, 0, 0.5, 3)],
                ..Script::default()
            },
            1,
        );
        let mut h = lists(vec![param(10, 0, 0.9)]);
        run(&mut r, 32, &mut h);
        assert_eq!(r.inst.params.get(0), Some(0.5));
    }

    #[test]
    fn out_events_reach_the_host_with_the_frame_of_the_part() {
        let mut r = rig(
            Script {
                out: vec![(2, 0, 0.0, 0), (1, 0, 0.5, 2), (3, 0, 0.0, 0)],
                ..Script::default()
            },
            1,
        );
        // two parts: the cut falls at frame 7
        let mut events = vec![note(1); 1024];
        events.push(note(7));
        let mut h = lists(events);
        let (res, ..) = run(&mut r, 16, &mut h);
        assert_eq!(res, BlockResult::Done(Status::Continue));
        assert_eq!(r.script.calls.borrow().len(), 2);
        let want = |off: u32| {
            [
                HostOut::Begin {
                    time: off,
                    index: 0,
                },
                HostOut::Value {
                    time: off + 2,
                    index: 0,
                    value: 0.5,
                },
                HostOut::End {
                    time: off + 2,
                    index: 0,
                },
            ]
        };
        let mut all = Vec::new();
        all.extend(want(0));
        all.extend(want(7));
        assert_eq!(h.out, all);
    }

    #[test]
    fn an_index_outside_the_parameters_is_a_bounds_fault() {
        let mut r = rig(
            Script {
                out: vec![(1, 3, 0.5, 0)],
                ..Script::default()
            },
            2,
        );
        let mut h = lists(vec![]);
        let (res, _, out) = run(&mut r, 8, &mut h);
        let BlockResult::Fault(f) = res else {
            panic!("{res:?}")
        };
        assert_eq!(f.code, FAULT_BOUNDS);
        assert_eq!(f.aux, (2 << 32) | 3);
        assert!(out.iter().all(|x| *x == 0.0), "silence");
        assert!(r.inst.is_faulted());
    }

    #[test]
    fn a_frame_outside_the_part_is_a_bounds_fault() {
        let mut r = rig(
            Script {
                out: vec![(1, 0, 0.5, 8)],
                ..Script::default()
            },
            1,
        );
        let mut h = lists(vec![]);
        let BlockResult::Fault(f) = run(&mut r, 8, &mut h).0 else {
            panic!("a fault")
        };
        assert_eq!(f.aux, (8 << 32) | 8);
    }

    #[test]
    fn a_fault_gives_silence_ends_the_open_gestures_and_stops_the_instance() {
        let mut r = rig(
            Script {
                gain: 1.0,
                out: vec![(2, 0, 0.0, 0), (2, 1, 0.0, 0)],
                fault_on: Some(1),
                ..Script::default()
            },
            2,
        );
        // two parts: the second faults, after the first drained its begin events
        let mut events = vec![note(1); 1024];
        events.push(note(4));
        let mut h = lists(events);
        let (res, _, out) = run(&mut r, 16, &mut h);
        assert!(matches!(res, BlockResult::Fault(f) if f.code == FAULT_BOUNDS));
        assert!(
            out.iter().all(|x| *x == 0.0),
            "the whole block is silent: {out:?}"
        );
        let ends: Vec<&HostOut> = h
            .out
            .iter()
            .filter(|e| matches!(e, HostOut::End { .. }))
            .collect();
        assert_eq!(ends.len(), 2, "{:?}", h.out);
        assert!(r.inst.is_faulted());
        // the next block is silent and does not call the code
        let before = r.script.calls.borrow().len();
        let mut h2 = lists(vec![]);
        let (res, _, out) = run(&mut r, 8, &mut h2);
        assert_eq!(res, BlockResult::AlreadyFaulted);
        assert!(out.iter().all(|x| *x == 0.0));
        assert_eq!(r.script.calls.borrow().len(), before);
    }

    #[test]
    fn a_return_value_that_is_no_status_is_a_fault() {
        let mut r = rig(
            Script {
                statuses: vec![9],
                ..Script::default()
            },
            1,
        );
        let mut h = lists(vec![]);
        assert!(matches!(run(&mut r, 4, &mut h).0, BlockResult::Fault(_)));
    }

    #[test]
    fn a_part_with_no_frames_may_set_a_parameter_at_frame_zero() {
        let mut r = rig(
            Script {
                out: vec![(1, 0, 0.5, 0)],
                ..Script::default()
            },
            1,
        );
        let mut h = lists(vec![note(3); 1025]);
        let (res, ..) = run(&mut r, 16, &mut h);
        assert_eq!(res, BlockResult::Done(Status::Continue));
        let zero_frame_parts = r.script.calls.borrow().iter().filter(|c| c.0 == 0).count();
        assert_eq!(zero_frame_parts, 1);
    }

    #[test]
    fn reset_calls_the_compiled_reset_once_with_an_empty_block() {
        let mut r = rig(Script::default(), 1);
        r.inst.reset().unwrap();
        assert_eq!(r.script.calls.borrow().as_slice(), &[(u32::MAX, 0, 0, 0.0)]);
        assert_eq!(r.inst.fault().code, FAULT_NONE);
    }

    fn with_id(mut n: Norm, kind: u8, id: i32, key: i32, chan: i32) -> Norm {
        n.kind = kind;
        n.note_id = id;
        n.id = key;
        n.chan = chan;
        n
    }

    /// The event counts of the process calls so far.
    fn counts(r: &Rig) -> Vec<u32> {
        r.script.calls.borrow().iter().map(|c| c.1).collect()
    }

    #[test]
    fn a_host_reset_forgets_the_note_ids_with_or_without_a_compiled_reset() {
        for compiled in [true, false] {
            let mut r = rig(Script::default(), 1);
            if !compiled {
                r.inst.entries.reset = None;
            }
            let on = with_id(note(0), NOTE_ON, 5, 60, 0);
            run(&mut r, 8, &mut lists(vec![on]));
            // what `Plugin::reset` does
            r.inst.forget_note_ids();
            r.inst.reset().unwrap();
            let off = with_id(note(0), NOTE_OFF, 5, -1, -1);
            run(&mut r, 8, &mut lists(vec![off]));
            let seen = counts(&r);
            assert_eq!(
                seen.last(),
                Some(&0),
                "the id-only off after a reset is dropped (compiled reset: {compiled})"
            );
        }
        // and without a reset, a known id is resolved and reaches the code
        let mut r = rig(Script::default(), 1);
        run(
            &mut r,
            8,
            &mut lists(vec![with_id(note(0), NOTE_ON, 5, 60, 0)]),
        );
        run(
            &mut r,
            8,
            &mut lists(vec![with_id(note(0), NOTE_OFF, 5, -1, -1)]),
        );
        assert_eq!(counts(&r).last(), Some(&1));
    }

    #[test]
    fn the_reset_that_starting_processing_runs_keeps_the_note_ids() {
        for compiled in [true, false] {
            let mut r = rig(Script::default(), 1);
            if !compiled {
                r.inst.entries.reset = None;
            }
            run(
                &mut r,
                8,
                &mut lists(vec![with_id(note(0), NOTE_ON, 5, 60, 0)]),
            );
            // stop, then start: `start_processing` runs only `reset`
            r.inst.reset().unwrap();
            run(
                &mut r,
                8,
                &mut lists(vec![with_id(note(0), NOTE_OFF, 5, -1, -1)]),
            );
            assert_eq!(
                counts(&r).last(),
                Some(&1),
                "the id-only off still reaches the code (compiled reset: {compiled})"
            );
        }
    }

    #[test]
    fn a_flush_stores_the_parameter_events() {
        let mut r = rig(Script::default(), 2);
        let h = lists(vec![param(0, 1, 3.0), note(0), param(5, 0, 2.0)]);
        r.inst.flush(&h);
        assert_eq!(r.inst.params.get(0), Some(2.0));
        assert_eq!(r.inst.params.get(1), Some(3.0));
    }

    #[test]
    fn a_block_with_no_transport_has_none_valid() {
        let mut r = rig(Script::default(), 1);
        let t = Transport {
            flags: 0b1011,
            tempo: 120.0,
            beat_position: 4.0,
            bar_start: 4.0,
            sig_num: 4,
            sig_den: 4,
        };
        run_with(&mut r, 8, &mut lists(vec![]), Some(t));
        run_with(&mut r, 8, &mut lists(vec![]), None);
        assert_eq!(r.script.valid.borrow().as_slice(), &[0b1011, 0]);
    }

    #[test]
    fn the_parameter_output_of_a_reset_is_dropped_and_a_gesture_stays_as_it_was() {
        let mut r = rig(
            Script {
                // a gesture is opened by a block, before the reset
                out: vec![(2, 1, 0.0, 0)],
                // what the reset asks is dropped, an end for the open gesture too
                reset_out: vec![
                    (2, 0, 0.0, 0),
                    (1, 0, 0.5, 0),
                    (0, 1, 0.75, 0),
                    (3, 1, 0.0, 0),
                ],
                ..Script::default()
            },
            2,
        );
        run(&mut r, 8, &mut lists(vec![]));
        assert_eq!(r.inst.io.out_events.open, 1);
        r.inst.reset().unwrap();
        assert_eq!(r.inst.io.out_events.len, 0);
        assert_eq!(
            (r.inst.io.out_events.open, r.inst.io.out_events.dropped),
            (1, 0),
            "the open gesture stays open"
        );
        assert_eq!(r.inst.out_view().open_ids().collect::<Vec<_>>().len(), 1);
        assert_eq!(r.inst.params.get(0), Some(0.0), "the value was not stored");
        assert_eq!(r.inst.params.get(1), Some(0.0));
        assert!(!r.inst.is_faulted());
        // the next block carries nothing from it (its own begin is for a gesture already open)
        let mut h = lists(vec![]);
        run(&mut r, 8, &mut h);
        assert!(h.out.is_empty(), "{:?}", h.out);
        // a bad index in a reset is still a fault
        let mut r = rig(
            Script {
                reset_out: vec![(1, 5, 0.5, 0)],
                ..Script::default()
            },
            2,
        );
        assert!(r.inst.reset().is_err());
    }

    #[test]
    fn a_gesture_open_at_the_end_is_forgotten_on_request() {
        let mut r = rig(
            Script {
                out: vec![(2, 0, 0.0, 0)],
                ..Script::default()
            },
            1,
        );
        run(&mut r, 8, &mut lists(vec![]));
        assert_eq!(r.inst.io.out_events.open, 1);
        r.inst.forget_gestures();
        assert_eq!(r.inst.io.out_events.open, 0);
        assert_eq!(r.inst.out_view().open_ids().count(), 0);
    }

    #[test]
    fn the_host_values_of_the_parts_that_did_not_run_are_stored_when_a_part_faults() {
        let mut r = rig(
            Script {
                fault_on: Some(1),
                ..Script::default()
            },
            1,
        );
        // part 0 ends at frame 4; part 1 (events at 4 and one at 7) faults; the parameter events
        // at frames 9 and 12 are in the part's window or still in the host's list.
        let mut events = vec![note(1); 1024];
        events.extend(vec![note(4); 1024]);
        events.extend(vec![note(7); 1024]);
        events.push(param(9, 0, 0.7));
        events.push(param(12, 0, 0.9));
        let mut h = lists(events);
        let (res, ..) = run(&mut r, 16, &mut h);
        assert!(matches!(res, BlockResult::Fault(_)), "{res:?}");
        assert_eq!(r.script.calls.borrow().len(), 2);
        assert_eq!(
            r.inst.params.get(0),
            Some(0.9),
            "the last of the host's values"
        );
    }

    // ---- split_blocks_at_params ----

    #[test]
    fn with_the_option_on_a_parameter_event_cuts_the_block_and_the_part_reads_its_start_value() {
        let mut r = rig_split(Script::default(), 1, 32);
        let mut h = lists(vec![param(100, 0, 0.75)]);
        let (res, input, out) = run(&mut r, 256, &mut h);
        assert_eq!(res, BlockResult::Done(Status::Continue));
        let calls = r.script.calls.borrow().clone();
        // (frames, events, first event time, params[0] as read)
        assert_eq!(calls, vec![(100, 0, u32::MAX, 0.0), (156, 1, 0, 0.75)]);
        assert_eq!(out.len(), input.len());
        assert_eq!(r.inst.params.get(0), Some(0.75));
    }

    #[test]
    fn with_the_option_off_the_same_block_is_one_call_that_reads_the_old_value() {
        let mut r = rig_split(Script::default(), 1, 0);
        let mut h = lists(vec![param(100, 0, 0.75)]);
        run(&mut r, 256, &mut h);
        let calls = r.script.calls.borrow().clone();
        assert_eq!(calls, vec![(256, 1, 100, 0.0)]);
    }

    #[test]
    fn events_at_frame_zero_and_near_the_ends_are_not_cuts() {
        let mut r = rig_split(Script::default(), 1, 32);
        let mut h = lists(vec![
            param(0, 0, 0.5),
            param(10, 0, 0.6),
            param(250, 0, 0.9),
        ]);
        run(&mut r, 256, &mut h);
        let calls = r.script.calls.borrow().clone();
        assert_eq!(calls, vec![(256, 3, 0, 0.5)]);
        assert_eq!(r.inst.params.get(0), Some(0.9));
    }

    #[test]
    fn dense_events_are_covered_by_parts_of_at_least_min_chunk_and_each_reads_the_latest_value() {
        // an event every 8 frames, each a new value (frame/1000)
        let events: Vec<Norm> = (1..=30u32)
            .map(|i| param(i * 8, 0, f64::from(i * 8) / 1000.0))
            .collect();
        let mut r = rig_split(Script::default(), 1, 32);
        let mut h = lists(events);
        run(&mut r, 256, &mut h);
        let calls = r.script.calls.borrow().clone();
        assert!(calls.len() > 3 && calls.len() < 9, "{calls:?}");
        let mut start = 0u32;
        for (frames, _, _, read) in &calls {
            assert!(*frames >= 32, "a part of {frames} frames");
            // the value read is the latest event at or before the part's start
            let want = if start == 0 {
                0.0
            } else {
                f64::from(start) / 1000.0
            };
            assert_eq!(*read, want, "start {start}");
            start += frames;
        }
        assert_eq!(start, 256);
    }

    #[test]
    fn an_event_inside_a_part_sets_the_value_the_next_part_reads() {
        // 40 and 50 are 8 and 10 frames after 32 ... the cut falls at 40 (the first event 32
        // frames in), the event at 50 is inside the second part
        let mut r = rig_split(Script::default(), 1, 32);
        let mut h = lists(vec![
            param(40, 0, 0.1),
            param(50, 0, 0.2),
            param(120, 0, 0.3),
        ]);
        run(&mut r, 256, &mut h);
        let calls = r.script.calls.borrow().clone();
        assert_eq!(
            calls.iter().map(|c| (c.0, c.3)).collect::<Vec<_>>(),
            vec![(40, 0.0), (80, 0.1), (136, 0.3)]
        );
        assert_eq!(r.inst.params.get(0), Some(0.3));
    }

    #[test]
    fn parts_after_the_cut_keep_the_transport_and_the_output_frames_of_their_offset() {
        let mut r = rig_split(
            Script {
                out: vec![(1, 0, 0.5, 3)],
                gain: 1.0,
                ..Script::default()
            },
            1,
            32,
        );
        let mut h = lists(vec![param(100, 0, 0.75)]);
        let (_, input, out) = run(&mut r, 256, &mut h);
        // the value of each part's call lands at its frame + the part's offset
        let frames: Vec<u32> = h
            .out
            .iter()
            .map(|e| match e {
                HostOut::Value { time, .. } => *time,
                _ => 0,
            })
            .collect();
        assert_eq!(frames, vec![3, 103]);
        assert_eq!(out, input, "every frame processed once, in order");
    }

    #[test]
    fn the_cut_and_the_event_overflow_split_work_together() {
        // 1500 notes, three a frame from frame 0 to 499, and one parameter event at frame 300
        let mut events: Vec<Norm> = (0..1500u32).map(|i| note(i / 3)).collect();
        events.insert(900, param(300, 0, 0.8));
        let mut h = lists(events);
        let mut r = rig_split(Script::default(), 1, 32);
        let (res, input, out) = run(&mut r, 600, &mut h);
        assert_eq!(res, BlockResult::Done(Status::Continue));
        let calls = r.script.calls.borrow().clone();
        assert_eq!(
            calls.iter().map(|c| c.1).sum::<u32>(),
            1501,
            "every event once"
        );
        assert_eq!(
            calls.iter().map(|c| c.0).sum::<u32>(),
            600,
            "every frame once"
        );
        assert!(calls.iter().all(|c| c.1 <= 1024));
        // the part that starts at 300 reads the new value, and the ones before it the old
        let mut start = 0;
        let mut saw_new = false;
        for (frames, _, _, read) in &calls {
            if *frames > 0 || start > 0 {
                if start >= 300 {
                    assert_eq!(*read, 0.8, "start {start}");
                    saw_new = true;
                } else {
                    assert_eq!(*read, 0.0, "start {start}");
                }
            }
            start += frames;
        }
        assert!(saw_new);
        assert_eq!(out.len(), input.len());
    }
}
