//! The state of one activated plugin that compiled code reaches: the [`IoBlock`] it is handed
//! and the shims of the host functions it calls (`set_param`, `set_param_at`, `begin_gesture`,
//! `end_gesture`).
//!
//! The shims get only the `io` pointer, so everything they need lives behind it: [`Instance`]
//! is `repr(C)` with the block as its first field, and the pointer that is handed to compiled
//! code is the pointer to the whole instance, cast. Nothing here allocates after construction.

use colibri_clap_native::channels::ErasedSlot;
use colibri_clap_native::transport as tf;
use colibri_rt_abi::rt::{RtTableBuf, guard};
use colibri_rt_abi::{
    BudgetHint, ConstEntry, EventBlock, FAULT_BOUNDS, IoBlock, OutEvent, OutEventBlock, RtShim,
    ShimTy, TransportBlock,
};
use colibri_runtime::ParamValues;

use crate::events::{EventArrays, Norm};
use crate::outevents::OutView;

/// Events one call takes (the capacity of the event arrays; a host block with more is run in
/// several calls, [`crate::blocks`]).
pub const EVENT_CAP: usize = 1024;
/// Out events one part can hold.
pub const OUT_CAP: usize = 256;
/// Channels of a port (`constant_in` has one bit each).
pub const MAX_CHANNELS: usize = 64;

/// The compiled `process`: `extern "C" fn(io, root) -> int`.
pub type ProcessFn = unsafe extern "C" fn(*mut IoBlock, usize) -> i64;
/// The compiled `reset`.
pub type ResetFn = unsafe extern "C" fn(*mut IoBlock, usize);

/// What the activation hands the instance.
pub struct Entries {
    pub process: ProcessFn,
    pub process_budget: BudgetHint,
    pub reset: Option<(ResetFn, BudgetHint)>,
    /// The root object's address.
    pub root: usize,
}

/// The transport as the host gave it for the start of the block.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Transport {
    /// A sum of the `transport::*` bits of the package.
    pub flags: u32,
    pub tempo: f64,
    pub beat_position: f64,
    pub bar_start: f64,
    pub sig_num: u32,
    pub sig_den: u32,
}

/// An instance, boxed so that the addresses compiled code holds do not move.
#[repr(C)]
pub struct Instance {
    /// First: the pointer compiled code has is the pointer to the instance.
    pub(crate) io: IoBlock,
    pub(crate) params: ParamValues,
    pub(crate) nparams: usize,
    /// Parameters that compiled code set during the part, so that the host's value of the same
    /// block does not overwrite them.
    pub(crate) touched: Vec<u8>,
    pub(crate) entries: Entries,
    pub(crate) sample_rate: f64,

    // the pointers of the host's block, and the same advanced by the part's offset
    pub(crate) host_in: [*const f32; MAX_CHANNELS],
    pub(crate) host_out: [*mut f32; MAX_CHANNELS],
    pub(crate) host_side: [*const f32; MAX_CHANNELS],
    pub(crate) part_in: [*const f32; MAX_CHANNELS],
    pub(crate) part_out: [*mut f32; MAX_CHANNELS],
    pub(crate) part_side: [*const f32; MAX_CHANNELS],

    pub(crate) events: EventArrays,
    pub(crate) out_items: Vec<OutEvent>,
    pub(crate) out_flags: Vec<u8>,
    /// The events of the host block not yet delivered: `EVENT_CAP + 1` of them at most.
    pub(crate) window: Vec<Norm>,
    pub(crate) window_times: Vec<u32>,
    /// Whether each event of the window is a parameter event.
    pub(crate) window_param: Vec<bool>,
    /// `Plugin.split_blocks_at_params`: the shortest part a cut at a parameter event leaves; 0 is
    /// the option off.
    pub(crate) min_chunk: u32,
    /// The buffer slots the processor reads: latched once before each host block.
    pub(crate) latch: Vec<std::sync::Arc<dyn ErasedSlot>>,

    pub(crate) rt: RtTableBuf,
    /// A copy of the activation's const table (`io.consts` points here).
    pub(crate) consts: Vec<ConstEntry>,
    pub(crate) faulted: bool,
    /// Set while the compiled `reset` runs: the parameter output calls are no-ops then.
    pub(crate) in_reset: bool,
}

// SAFETY: the instance is built on the main thread and then used by one thread at a time (the
// audio thread, or the main thread while no audio call runs): the raw pointers in it point at
// its own boxed buffers, the root object's graph (which only compiled code touches while the
// instance is active), and the host's buffers of the call in progress.
unsafe impl Send for Instance {}

impl Instance {
    pub fn new(
        entries: Entries,
        rt: RtTableBuf,
        consts: Vec<ConstEntry>,
        params: ParamValues,
        sample_rate: f64,
        min_chunk: u32,
    ) -> Box<Instance> {
        let nparams = params.len();
        let mut inst = Box::new(Instance {
            io: IoBlock::empty(),
            params,
            nparams,
            touched: vec![0; nparams],
            entries,
            sample_rate,
            host_in: [std::ptr::null(); MAX_CHANNELS],
            host_out: [std::ptr::null_mut(); MAX_CHANNELS],
            host_side: [std::ptr::null(); MAX_CHANNELS],
            part_in: [std::ptr::null(); MAX_CHANNELS],
            part_out: [std::ptr::null_mut(); MAX_CHANNELS],
            part_side: [std::ptr::null(); MAX_CHANNELS],
            events: EventArrays::new(EVENT_CAP),
            out_items: vec![
                OutEvent {
                    kind: 0,
                    time: 0,
                    id: 0,
                    value: 0.0
                };
                OUT_CAP
            ],
            out_flags: vec![0; nparams],
            window: Vec::with_capacity(EVENT_CAP + 1),
            window_times: Vec::with_capacity(EVENT_CAP + 1),
            window_param: Vec::with_capacity(EVENT_CAP + 1),
            min_chunk,
            latch: Vec::new(),
            rt,
            consts,
            faulted: false,
            in_reset: false,
        });
        inst.wire();
        inst
    }

    /// The slots to latch before each host block (the buffer slots of the link that the
    /// processor asked for).
    pub fn set_latch(&mut self, slots: Vec<std::sync::Arc<dyn ErasedSlot>>) {
        self.latch = slots;
    }

    /// Points the block at the instance's own arrays. Called once, after the boxing.
    fn wire(&mut self) {
        let io = &mut self.io;
        io.inputs = self.part_in.as_ptr();
        io.outputs = self.part_out.as_ptr();
        io.sidechain = self.part_side.as_ptr();
        io.events = EventBlock {
            count: 0,
            kind: self.events.kind.as_ptr(),
            time: self.events.time.as_ptr(),
            id: self.events.id.as_ptr(),
            chan: self.events.chan.as_ptr(),
            value: self.events.value.as_ptr(),
        };
        io.out_events = OutEventBlock {
            cap: OUT_CAP as u32,
            len: 0,
            dropped: 0,
            open: 0,
            open_flags: self.out_flags.as_mut_ptr(),
            items: self.out_items.as_mut_ptr(),
        };
        io.consts = self.consts.as_ptr();
        io.rt = self.rt.as_ptr();
    }

    /// The pointer compiled code is given: the whole instance, as a pointer to its block.
    pub(crate) fn io_ptr(&mut self) -> *mut IoBlock {
        std::ptr::from_mut(self).cast::<IoBlock>()
    }

    /// The fault record of the last call, `code == 0` when there was none.
    pub fn fault(&self) -> colibri_rt_abi::Fault {
        self.io.fault
    }

    pub(crate) fn set_transport(&mut self, t: &Transport, part_start: u32) {
        let mut beat = t.beat_position;
        let has = |bit: i64| i64::from(t.flags) & bit != 0;
        if has(tf::PLAYING) && has(tf::TEMPO) && has(tf::BEAT_POSITION) && self.sample_rate > 0.0 {
            beat += f64::from(part_start) / self.sample_rate * t.tempo / 60.0;
        }
        self.io.transport = TransportBlock {
            valid: t.flags,
            tempo: t.tempo,
            beat_position: beat,
            bar_start: t.bar_start,
            sig_num: t.sig_num,
            sig_den: t.sig_den,
        };
    }

    /// The out-event buffer as the shims and the drain see it.
    pub(crate) fn out_view(&mut self) -> OutView<'_> {
        let n = self.nparams;
        // SAFETY: the block's pointers are this instance's own buffers (`wire`), `out_flags` has
        // `nparams` bytes, and the borrow of `self` is exclusive.
        unsafe { OutView::of_block(&mut self.io.out_events, n) }
    }
}

/// Writes the `BOUNDS` fault of an index outside a length (the packing of
/// `colibri_rt_abi::FAULT_BOUNDS`). The compiled caller adds the function and the line.
fn bounds_fault(io: &mut IoBlock, len: u64, index: i64) {
    let idx = index.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    io.fault.code = FAULT_BOUNDS;
    io.fault.aux = ((len.min(u64::from(u32::MAX)) << 32) | u64::from(idx as u32)) as i64;
}

/// `set_param_at` of the shims, over an instance.
fn set_param_at(inst: &mut Instance, id: i64, value: f64, frame: i64) {
    if id < 0 || id as usize >= inst.nparams {
        bounds_fault(&mut inst.io, inst.nparams as u64, id);
        return;
    }
    let frames = i64::from(inst.io.frames);
    if frame < 0 || (frame >= frames && !(frame == 0 && frames == 0)) {
        bounds_fault(&mut inst.io, frames as u64, frame);
        return;
    }
    if inst.in_reset {
        return;
    }
    let id = id as usize;
    inst.params.set(id, value);
    inst.touched[id] = 1;
    inst.out_view().value(id, value, frame as u32);
}

fn gesture(inst: &mut Instance, id: i64, begin: bool) {
    if id < 0 || id as usize >= inst.nparams {
        bounds_fault(&mut inst.io, inst.nparams as u64, id);
        return;
    }
    if inst.in_reset {
        return;
    }
    let mut v = inst.out_view();
    if begin {
        v.begin(id as usize);
    } else {
        v.end(id as usize);
    }
}

/// # Safety
/// `io` is the pointer of an [`Instance`] that compiled code was called with.
unsafe fn instance<'a>(io: *mut IoBlock) -> &'a mut Instance {
    // SAFETY: the caller's promise; the block is the first field of the `repr(C)` instance.
    unsafe { &mut *io.cast::<Instance>() }
}

/// The shim of `AudioIO.set_param`.
///
/// # Safety
/// `io` is the block compiled code was called with.
pub unsafe extern "C" fn shim_set_param(io: *mut IoBlock, id: i64, value: f64) {
    // SAFETY: the caller's promise; the guard stops a panic.
    unsafe { guard(io, (), || set_param_at(instance(io), id, value, 0)) }
}

/// The shim of `AudioIO.set_param_at`.
///
/// # Safety
/// As [`shim_set_param`].
pub unsafe extern "C" fn shim_set_param_at(io: *mut IoBlock, id: i64, value: f64, frame: i64) {
    // SAFETY: as above.
    unsafe { guard(io, (), || set_param_at(instance(io), id, value, frame)) }
}

/// The shim of `AudioIO.begin_gesture`.
///
/// # Safety
/// As [`shim_set_param`].
pub unsafe extern "C" fn shim_begin_gesture(io: *mut IoBlock, id: i64) {
    // SAFETY: as above.
    unsafe { guard(io, (), || gesture(instance(io), id, true)) }
}

/// The shim of `AudioIO.end_gesture`.
///
/// # Safety
/// As [`shim_set_param`].
pub unsafe extern "C" fn shim_end_gesture(io: *mut IoBlock, id: i64) {
    // SAFETY: as above.
    unsafe { guard(io, (), || gesture(instance(io), id, false)) }
}

/// The names the compiler gives the shims of the package's host class (`module.Class.method`).
pub const SHIM_SET_PARAM: &str = "clap_native.AudioIO.set_param";
pub const SHIM_SET_PARAM_AT: &str = "clap_native.AudioIO.set_param_at";
pub const SHIM_BEGIN_GESTURE: &str = "clap_native.AudioIO.begin_gesture";
pub const SHIM_END_GESTURE: &str = "clap_native.AudioIO.end_gesture";

/// The shim of a host function by its name, as `RtTableBuilder::with_object_shims` and
/// `Vm::activate_object_with_shims` ask for it.
pub fn shim_of(name: &str) -> Option<RtShim> {
    type OneInt = unsafe extern "C" fn(*mut IoBlock, i64);
    type IntFloat = unsafe extern "C" fn(*mut IoBlock, i64, f64);
    type IntFloatInt = unsafe extern "C" fn(*mut IoBlock, i64, f64, i64);
    use ShimTy::{Float, Int, Unit};
    Some(match name {
        SHIM_SET_PARAM => RtShim {
            ptr: shim_set_param as IntFloat as *const (),
            params: &[Int, Float],
            ret: Unit,
        },
        SHIM_SET_PARAM_AT => RtShim {
            ptr: shim_set_param_at as IntFloatInt as *const (),
            params: &[Int, Float, Int],
            ret: Unit,
        },
        SHIM_BEGIN_GESTURE => RtShim {
            ptr: shim_begin_gesture as OneInt as *const (),
            params: &[Int],
            ret: Unit,
        },
        SHIM_END_GESTURE => RtShim {
            ptr: shim_end_gesture as OneInt as *const (),
            params: &[Int],
            ret: Unit,
        },
        _ => return None,
    })
}
