//! The Rust side of the `clap` package (`packages/clap`): the host classes of a CLAP plugin
//! written in Colibri.
//!
//! **Two lives.** In the interpreter (the plugin's main-thread Vm, and `colibri test`) these are
//! ordinary host classes over owned buffers, so `@realtime` code runs there for tests: `AudioIO`
//! and `Events` hold their channels and events themselves, and `clap.test_io(..)` makes them.
//! In compiled code (a plugin's audio path) the values of `AudioIO` and `Events` are the hidden
//! `IoBlock` pointer and every accessor is a load from the block (real-time design 3.6, core
//! row 21: the `@io` classes), so none of this code runs on the audio thread; the host crate
//! (`colibri-clap-host`) fills the block and provides the shims of the realtime methods that are
//! not accessors (`set_param`, the gestures).
//!
//! **Transport** is not a class of its own: compiled code cannot store an io value, so there is
//! no `io.transport()` object to hold. Its accessors are methods of `AudioIO`
//! (`io.tempo()`, `io.beat_position()`, ...), documented there.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use colibri::{Atomic, BufferSlot, Bytes, NumBuffer, ParamValues, Ring, Slice, SliceMut};
use colibri_runtime as colibri;

use channels::{CONSUMER, PRODUCER};

pub mod channels;
pub mod ends;
pub mod state;

pub use ends::{
    ConsumerBool, ConsumerFloat, ConsumerInt, ProducerBool, ProducerFloat, ProducerInt,
    SlotWriterF32, SlotWriterFloat, SlotWriterI32, SlotWriterInt, SlotWriterU8,
};

/// Bits of `AudioIO::transport_flags`: what the host told us of the transport for this block.
pub mod transport {
    /// The transport is playing.
    pub const PLAYING: i64 = 1;
    /// `tempo` is valid.
    pub const TEMPO: i64 = 2;
    /// `beat_position` is valid.
    pub const BEAT_POSITION: i64 = 4;
    /// `bar_start` is valid.
    pub const BAR_START: i64 = 8;
    /// `sig_num` and `sig_den` are valid.
    pub const SIGNATURE: i64 = 16;
    /// The host is recording.
    pub const RECORDING: i64 = 32;
}

/// What an `AudioIO` of the interpreter keeps of one `set_param`, `set_param_at` or gesture call
/// (the compiled shims append to the block's out-event buffer instead).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutRecord {
    /// 1 value, 2 gesture begin, 3 gesture end (the numbers of `OutEvent::kind` in the host).
    pub kind: u8,
    pub id: i64,
    pub value: f64,
    pub frame: i64,
}

fn out_of_range(what: &str, i: i64, n: usize) -> ! {
    panic!("{what}: index {i} is out of bounds (length {n})")
}

fn channels(n: i64, frames: i64) -> Vec<NumBuffer<f32>> {
    (0..n.max(0))
        .map(|_| NumBuffer::new(frames.max(0) as usize).expect("a buffer of this size"))
        .collect()
}

/// The audio, the transport and the parameter output of one call of `process`.
///
/// In compiled code this class is the hidden `io` pointer: nothing here is stored or run on the
/// audio thread. The frames, channels, `input`/`output`/`sidechain` and `is_constant` are loads
/// from the block; so are the transport accessors. `set_param`, `set_param_at`, `begin_gesture`
/// and `end_gesture` are shims of the host that append to the block's out-event buffer (the rules
/// are the host's: see its `outevents` module).
#[colibri::export(io)]
pub struct AudioIO {
    frames: i64,
    inputs: Vec<NumBuffer<f32>>,
    outputs: Vec<NumBuffer<f32>>,
    side: Vec<NumBuffer<f32>>,
    constant: u64,
    flags: i64,
    tempo: f64,
    beat: f64,
    bar: f64,
    sig: (i64, i64),
    out: RefCell<Vec<OutRecord>>,
    params: Option<ParamValues>,
}

impl AudioIO {
    /// What `set_param` and the gestures recorded since the last [`AudioIO::take_out_events`].
    pub fn take_out_events(&self) -> Vec<OutRecord> {
        std::mem::take(&mut self.out.borrow_mut())
    }
}

#[colibri::export]
impl AudioIO {
    /// A block of `frames` frames with `in_channels` input channels, `out_channels` output
    /// channels and `side_channels` sidechain channels, all zero (for tests).
    pub fn make(frames: i64, in_channels: i64, out_channels: i64, side_channels: i64) -> AudioIO {
        AudioIO {
            frames,
            inputs: channels(in_channels, frames),
            outputs: channels(out_channels, frames),
            side: channels(side_channels, frames),
            constant: 0,
            flags: 0,
            tempo: 0.0,
            beat: 0.0,
            bar: 0.0,
            sig: (0, 0),
            out: RefCell::new(Vec::new()),
            params: None,
        }
    }

    // ---- what `process` reads and writes: loads from the block when compiled ----

    /// The number of frames of this call (it may be 0: a part with events only).
    #[colibri(io = "frames")]
    pub fn frames(&self) -> i64 {
        self.frames
    }

    /// The channels of the main input port.
    #[colibri(io = "in_channels")]
    pub fn in_channels(&self) -> i64 {
        self.inputs.len() as i64
    }

    /// The channels of the main output port.
    #[colibri(io = "out_channels")]
    pub fn out_channels(&self) -> i64 {
        self.outputs.len() as i64
    }

    /// The channels of the sidechain input: 0 when the plugin has none, so
    /// `io.side_channels() > 0` is "has a sidechain".
    #[colibri(io = "side_channels")]
    pub fn side_channels(&self) -> i64 {
        self.side.len() as i64
    }

    /// Channel `c` of the main input, `frames()` long. An index outside the channels is a fault.
    #[colibri(io = "input")]
    pub fn input(&self, c: i64) -> Slice<f32> {
        match usize::try_from(c).ok().and_then(|c| self.inputs.get(c)) {
            Some(b) => b.slice(),
            None => out_of_range("input", c, self.inputs.len()),
        }
    }

    /// Channel `c` of the main output, `frames()` long. It may be the same memory as the input
    /// of that channel (the host processes in place).
    #[colibri(io = "output")]
    pub fn output(&self, c: i64) -> SliceMut<f32> {
        match usize::try_from(c).ok().and_then(|c| self.outputs.get(c)) {
            Some(b) => b.slice_mut(),
            None => out_of_range("output", c, self.outputs.len()),
        }
    }

    /// Channel `c` of the sidechain input.
    #[colibri(io = "sidechain")]
    pub fn sidechain(&self, c: i64) -> Slice<f32> {
        match usize::try_from(c).ok().and_then(|c| self.side.get(c)) {
            Some(b) => b.slice(),
            None => out_of_range("sidechain", c, self.side.len()),
        }
    }

    /// Whether the host says input channel `c` is constant for this whole block (CLAP's
    /// `constant_mask`; only the first 64 channels can be).
    #[colibri(io = "is_constant")]
    pub fn is_constant(&self, c: i64) -> bool {
        if c < 0 || c as usize >= self.inputs.len() {
            out_of_range("is_constant", c, self.inputs.len());
        }
        c < 64 && self.constant >> c & 1 == 1
    }

    // ---- the transport ----

    /// Which transport values are valid, a sum of `clap.TRANSPORT_*` flags.
    #[colibri(io = "transport_valid")]
    pub fn transport_flags(&self) -> i64 {
        self.flags
    }

    /// The tempo in beats per minute (valid when `TRANSPORT_TEMPO` is set).
    #[colibri(io = "tempo")]
    pub fn tempo(&self) -> f64 {
        self.tempo
    }

    /// The position at the start of this call, in beats.
    #[colibri(io = "beat_position")]
    pub fn beat_position(&self) -> f64 {
        self.beat
    }

    /// The position of the start of the current bar, in beats.
    #[colibri(io = "bar_start")]
    pub fn bar_start(&self) -> f64 {
        self.bar
    }

    /// The numerator of the time signature.
    #[colibri(io = "sig_num")]
    pub fn sig_num(&self) -> i64 {
        self.sig.0
    }

    /// The denominator of the time signature.
    #[colibri(io = "sig_den")]
    pub fn sig_den(&self) -> i64 {
        self.sig.1
    }

    // ---- parameter output: shims (the host appends to the block's out-event buffer) ----

    /// Tells the host that parameter `id` (its dense index) now has value `v`, at the start of
    /// this call (frame 0). Also stores it as the parameter's current value. An `id` outside the
    /// parameters is a fault.
    #[colibri(realtime)]
    pub fn set_param(&mut self, id: i64, v: f64) {
        self.set_param_at(id, v, 0);
    }

    /// `set_param` at frame `frame` of this call; `frame >= frames()` is a fault (CLAP output
    /// events lie inside the block, so a part with no frames uses `set_param`).
    #[colibri(realtime)]
    pub fn set_param_at(&mut self, id: i64, v: f64, frame: i64) {
        self.check_param(id);
        if frame < 0 || (frame >= self.frames && !(frame == 0 && self.frames == 0)) {
            out_of_range("set_param_at", frame, self.frames.max(0) as usize);
        }
        if let Some(p) = &self.params {
            p.set(id as usize, v);
        }
        self.out.borrow_mut().push(OutRecord {
            kind: 1,
            id,
            value: v,
            frame,
        });
    }

    /// Tells the host that the user began changing parameter `id` (a gesture): every
    /// `begin_gesture` should be followed by an `end_gesture`.
    #[colibri(realtime)]
    pub fn begin_gesture(&mut self, id: i64) {
        self.check_param(id);
        self.out.borrow_mut().push(OutRecord {
            kind: 2,
            id,
            value: 0.0,
            frame: 0,
        });
    }

    /// Ends the gesture on parameter `id`.
    #[colibri(realtime)]
    pub fn end_gesture(&mut self, id: i64) {
        self.check_param(id);
        self.out.borrow_mut().push(OutRecord {
            kind: 3,
            id,
            value: 0.0,
            frame: 0,
        });
    }

    // ---- for tests, in the interpreter only (not realtime) ----

    /// Sets input channel `c`, frame `i`.
    pub fn test_set_input(&mut self, c: i64, i: i64, v: f64) {
        let b = self.inputs.get(c as usize).expect("an input channel");
        assert!(
            b.set(i as usize, v as f32),
            "frame {i} is outside the block"
        );
    }

    /// Output channel `c`, frame `i`.
    pub fn test_output(&self, c: i64, i: i64) -> f64 {
        let b = self.outputs.get(c as usize).expect("an output channel");
        f64::from(b.get(i as usize).expect("a frame of the block"))
    }

    /// Marks the input channels in `mask` constant (bit `c` for channel `c`).
    pub fn test_set_constant(&mut self, mask: i64) {
        self.constant = mask as u64;
    }

    /// Sets the transport values.
    pub fn test_set_transport(
        &mut self,
        flags: i64,
        tempo: f64,
        beat: f64,
        bar: f64,
        sig_num: i64,
        sig_den: i64,
    ) {
        self.flags = flags;
        self.tempo = tempo;
        self.beat = beat;
        self.bar = bar;
        self.sig = (sig_num, sig_den);
    }

    /// Makes `set_param` store into `params` as well and check ids against it.
    pub fn test_attach(&mut self, params: &Link) {
        self.params = Some(params.params.clone());
    }

    /// How many parameter output calls (values and gestures) were recorded.
    pub fn test_out_count(&self) -> i64 {
        self.out.borrow().len() as i64
    }

    /// The kind of recorded output call `i`: 1 value, 2 begin, 3 end.
    pub fn test_out_kind(&self, i: i64) -> i64 {
        self.recorded(i).kind.into()
    }

    /// The parameter of recorded output call `i`.
    pub fn test_out_id(&self, i: i64) -> i64 {
        self.recorded(i).id
    }

    /// The value of recorded output call `i`.
    pub fn test_out_value(&self, i: i64) -> f64 {
        self.recorded(i).value
    }

    /// The frame of recorded output call `i`.
    pub fn test_out_frame(&self, i: i64) -> i64 {
        self.recorded(i).frame
    }
}

impl AudioIO {
    fn check_param(&self, id: i64) {
        if let Some(p) = &self.params
            && (id < 0 || id as usize >= p.len())
        {
            out_of_range("parameter", id, p.len());
        }
    }

    fn recorded(&self, i: i64) -> OutRecord {
        let out = self.out.borrow();
        match usize::try_from(i).ok().and_then(|i| out.get(i)) {
            Some(r) => *r,
            None => out_of_range("recorded output call", i, out.len()),
        }
    }
}

/// The events of one call, in time order: notes, parameter changes, MIDI controllers, pitch
/// bend and pressure. Every accessor takes the index of an event below `count()`; any other
/// index is a fault. An accessor that does not fit the event's kind reads the field the kind
/// does not use as it is (0 when the host sent none), so check `kind(i)` first.
#[colibri::export(io)]
pub struct Events {
    kind: Vec<i64>,
    time: Vec<i64>,
    id: Vec<i64>,
    chan: Vec<i64>,
    value: Vec<f64>,
}

#[colibri::export]
impl Events {
    /// An empty list of events (for tests).
    pub fn make() -> Events {
        Events {
            kind: Vec::new(),
            time: Vec::new(),
            id: Vec::new(),
            chan: Vec::new(),
            value: Vec::new(),
        }
    }

    /// Appends an event (for tests): its kind, frame, id (key, parameter or controller), channel
    /// and value (velocity, parameter value, controller value, bend or pressure).
    pub fn test_push(&mut self, kind: i64, time: i64, id: i64, chan: i64, value: f64) {
        self.kind.push(kind);
        self.time.push(time);
        self.id.push(id);
        self.chan.push(chan);
        self.value.push(value);
    }

    /// How many events this call has.
    #[colibri(io = "event_count")]
    pub fn count(&self) -> i64 {
        self.kind.len() as i64
    }

    /// The kind of event `i`: one of `clap.NOTE_ON`, `NOTE_OFF`, `PARAM`, `CC`, `BEND`,
    /// `PRESSURE`.
    #[colibri(io = "event_kind")]
    pub fn kind(&self, i: i64) -> i64 {
        self.kind[self.at(i)]
    }

    /// The frame of event `i`, from the start of this call.
    #[colibri(io = "event_time")]
    pub fn time(&self, i: i64) -> i64 {
        self.time[self.at(i)]
    }

    /// The key of a note event. A `NOTE_OFF` with key `-1` means every note of its channel
    /// (every channel if `channel(i)` is `-1` too): an "all notes off", or a note ended by its
    /// id alone (the note id is not carried yet, so that off releases every voice). A `NOTE_ON`
    /// always has a key. Indexing an array by the key or the channel of a `NOTE_OFF` faults when
    /// it is `-1`: check first.
    #[colibri(io = "event_id")]
    pub fn key(&self, i: i64) -> i64 {
        self.id[self.at(i)]
    }

    /// The MIDI channel of event `i`; `-1` for a `NOTE_OFF` that is for every channel (check
    /// before indexing an array by it).
    #[colibri(io = "event_chan")]
    pub fn channel(&self, i: i64) -> i64 {
        self.chan[self.at(i)]
    }

    /// The velocity of a note event, 0 to 1.
    #[colibri(io = "event_value")]
    pub fn velocity(&self, i: i64) -> f64 {
        self.value[self.at(i)]
    }

    /// The dense index of the parameter a `PARAM` event changes.
    #[colibri(io = "event_id")]
    pub fn param_id(&self, i: i64) -> i64 {
        self.id[self.at(i)]
    }

    /// The new value of a `PARAM` event.
    #[colibri(io = "event_value")]
    pub fn param_value(&self, i: i64) -> f64 {
        self.value[self.at(i)]
    }

    /// The controller number of a `CC` event.
    #[colibri(io = "event_id")]
    pub fn cc(&self, i: i64) -> i64 {
        self.id[self.at(i)]
    }

    /// The value of a `CC` event, 0 to 1.
    #[colibri(io = "event_value")]
    pub fn cc_value(&self, i: i64) -> f64 {
        self.value[self.at(i)]
    }

    /// The pitch bend of a `BEND` event, -1 to 1.
    #[colibri(io = "event_value")]
    pub fn bend(&self, i: i64) -> f64 {
        self.value[self.at(i)]
    }

    /// The pressure of a `PRESSURE` event, 0 to 1.
    #[colibri(io = "event_value")]
    pub fn pressure(&self, i: i64) -> f64 {
        self.value[self.at(i)]
    }
}

impl Events {
    fn at(&self, i: i64) -> usize {
        match usize::try_from(i) {
            Ok(u) if u < self.kind.len() => u,
            _ => out_of_range("event", i, self.kind.len()),
        }
    }
}

/// What a [`Link`] says to the host and what it keeps for it: the log lines, the request to
/// restart and the timer, kept for the host layer to take after every call into the Vm (so the
/// link needs no host handle, which would tie its lifetime to the host's), and the rings and
/// buffer slots the link made ([`channels`]).
#[derive(Default)]
pub struct LinkShared {
    log: RefCell<Vec<String>>,
    restart: Cell<bool>,
    timer_ms: Cell<Option<u32>>,
    hosted: Cell<bool>,
    pub(crate) channels: channels::Channels,
}

impl LinkShared {
    /// The link belongs to a plugin instance of the host layer (`Program::new` says so). Its
    /// `test_*` methods are then refused: they act as the host does (latch the slots the
    /// processor reads, claim ring ends as the processor), and run by plugin code on the main
    /// thread while the audio runs they would free a buffer the compiled code reads.
    pub fn set_hosted(&self) {
        self.hosted.set(true);
    }

    /// Whether [`LinkShared::set_hosted`] was called.
    pub fn is_hosted(&self) -> bool {
        self.hosted.get()
    }

    fn require_test_link(&self, what: &str) {
        if self.hosted.get() {
            panic!(
                "`link.{what}` is for tests: this link belongs to a running plugin, whose host makes the processor and latches its slots"
            );
        }
    }

    /// The log lines since the last call.
    pub fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.borrow_mut())
    }

    /// Whether `request_restart` was called since the last call.
    pub fn take_restart(&self) -> bool {
        self.restart.replace(false)
    }

    /// The period of the timer the plugin asked for (`Link::start_timer`, or the default one
    /// that a buffer slot asks for), if it did. The host layer registers one timer with it.
    pub fn timer_ms(&self) -> Option<u32> {
        self.timer_ms.get().or_else(|| {
            self.channels
                .wants_timer()
                .then_some(channels::DEFAULT_COLLECT_MS)
        })
    }

    /// The processor's constructor is about to run: the rings and slots it asks the link for are
    /// the audio side's. Forgets what an earlier activation's constructor took.
    pub fn begin_make(&self) {
        self.channels.begin_make();
    }

    /// The constructor has returned: the checks of [`channels`] (a ring end taken by the
    /// processor needs the other end on the main side). Always ends the audio side.
    pub fn end_make(&self) -> Result<(), String> {
        self.channels.end_make()
    }

    /// The processor that `begin_make` started will not be activated: forgets what its
    /// constructor asked for (a failed `make` or a failed check).
    pub fn abort_make(&self) {
        self.channels.abort_make();
    }

    /// Holds the processor's end of every ring it took (see [`channels`]): the guards go in the
    /// host's activation state and drop after the audio side stopped.
    pub fn hold_audio_ends(&self) -> Result<Vec<colibri_runtime::RingEndHold>, String> {
        self.channels.hold_audio_ends()
    }

    /// Holds both ends of every ring of an activation that the link did not make (see
    /// [`channels`]); `count` and `hold` are `Activation::ring_count` and
    /// `Activation::hold_ring_end`. Call it before [`LinkShared::hold_audio_ends`].
    pub fn hold_made_rings(
        &self,
        count: usize,
        hold: &dyn Fn(
            usize,
            colibri_runtime::RingEnd,
        )
            -> Option<Result<colibri_runtime::RingEndHold, colibri_runtime::RingBusy>>,
    ) -> Result<Vec<colibri_runtime::RingEndHold>, String> {
        self.channels.hold_made_rings(count, hold)
    }

    /// The buffer slots the processor asked for: what a link with no activation (a `test_link`)
    /// latches. A running plugin's slots are latched by the activation.
    pub fn audio_slots(&self) -> Vec<Arc<dyn channels::ErasedSlot>> {
        self.channels.audio_slots()
    }

    /// Frees the buffers the audio side gave back, in every slot of the link (main thread).
    pub fn collect(&self) {
        self.channels.collect();
    }
}

/// The plugin instance's side of the channels between the main-thread Vm and the audio code:
/// named atomic cells, the parameter values, the log and the restart request. It is made once
/// per instance when the plugin is created and handed to `Plugin.on_main` and to the processor's
/// constructor, so a cell obtained in either is the same cell, and parameter values survive a
/// re-activation. It lives on the main thread: it is not stored in the processor.
#[colibri::export]
pub struct Link {
    params: ParamValues,
    floats: RefCell<HashMap<String, Atomic<f64>>>,
    ints: RefCell<HashMap<String, Atomic<i64>>>,
    shared: Rc<LinkShared>,
}

impl Link {
    /// A link over `params`.
    pub fn new(params: ParamValues) -> Link {
        Link {
            params,
            floats: RefCell::default(),
            ints: RefCell::default(),
            shared: Rc::default(),
        }
    }

    /// What the link says to the host (the host layer keeps this and drains it).
    pub fn shared(&self) -> Rc<LinkShared> {
        Rc::clone(&self.shared)
    }
}

#[colibri::export]
impl Link {
    /// Starts the processor's constructor, for tests: the rings and slots asked for until
    /// `test_end_make` are the processor's (the host does this around `make`). A link of a
    /// running plugin refuses it.
    pub fn test_begin_make(&self) {
        self.shared.require_test_link("test_begin_make");
        self.shared.begin_make();
    }

    /// Ends the processor's constructor, for tests: the host's checks of the ends the processor
    /// holds. A link of a running plugin refuses it.
    pub fn test_end_make(&self) -> Result<(), String> {
        self.shared.require_test_link("test_end_make");
        self.shared.end_make()
    }

    /// Latches every buffer slot the processor asked for, as the host does before each block
    /// (for tests), and collects what was given back. A link of a running plugin refuses it.
    pub fn test_latch(&self) {
        self.shared.require_test_link("test_latch");
        for s in self.shared.audio_slots() {
            s.latch();
        }
        self.shared.collect();
    }

    /// The shared atomic float called `name`; the same cell for every call with that name.
    pub fn atomic_float(&self, name: &str) -> Atomic<f64> {
        self.floats
            .borrow_mut()
            .entry(name.to_string())
            .or_insert_with(|| Atomic::new(0.0))
            .clone()
    }

    /// The shared atomic int called `name`.
    pub fn atomic_int(&self, name: &str) -> Atomic<i64> {
        self.ints
            .borrow_mut()
            .entry(name.to_string())
            .or_insert_with(|| Atomic::new(0))
            .clone()
    }

    /// The parameter values of this instance: the table the host's parameter changes land in,
    /// and the one `process` reads with `params.get(id)`. The same table every time.
    pub fn params(&self) -> ParamValues {
        self.params.clone()
    }

    /// Writes a line to the host's log.
    pub fn log(&self, message: &str) {
        self.shared.log.borrow_mut().push(message.to_string());
    }

    /// Asks the host to deactivate and activate the plugin again (after a change of latency, for
    /// instance).
    pub fn request_restart(&self) {
        self.shared.restart.set(true);
    }

    /// Asks the host for a timer of `period_ms` milliseconds (at least 10): `Plugin.tick` runs
    /// on the main thread at every tick, and the buffer slots of the link are collected. The
    /// first request of an instance is the one that counts. A buffer slot asks for a default
    /// timer of 100 ms; a request made after the host registered that one replaces it (the host
    /// layer registers the timer again with the requested period). A host without the timer
    /// extension (or that refuses the period) has no timer: `tick` does not run then.
    pub fn start_timer(&self, period_ms: i64) {
        let ms = u32::try_from(period_ms.clamp(10, 60_000)).unwrap_or(10);
        if self.shared.timer_ms.get().is_none() {
            self.shared.timer_ms.set(Some(ms));
        }
    }

    /// The processor's end of the ring called `name` of floats, made with room for `capacity`
    /// elements (a power of two) the first time and the same ring every time after. Only in the
    /// processor's constructor (`make`), which keeps the `Ring[float]` in a field: `end` is the
    /// end the processor holds, `clap.PRODUCER` (it pushes) or `clap.CONSUMER` (it pops). The
    /// main-thread code (`on_main`, `tick`) takes the other end with `producer_float` or
    /// `consumer_float`, which give it a handle that can only do that end's operations. Taking an
    /// end twice, one end on both sides, a different capacity or type, and a processor end with
    /// no main-thread end are errors.
    pub fn ring_float(&self, name: &str, capacity: i64, end: i64) -> Ring<f64> {
        self.shared.channels.ring(name, capacity, end)
    }

    /// As `ring_float`, for ints.
    pub fn ring_int(&self, name: &str, capacity: i64, end: i64) -> Ring<i64> {
        self.shared.channels.ring(name, capacity, end)
    }

    /// As `ring_float`, for bools.
    pub fn ring_bool(&self, name: &str, capacity: i64, end: i64) -> Ring<bool> {
        self.shared.channels.ring(name, capacity, end)
    }

    /// The main thread's producer end of the ring `name` of floats (made with room for
    /// `capacity` elements, a power of two, the first time): it pushes, the processor's
    /// constructor takes the consumer end with `ring_float(name, capacity, clap.CONSUMER)`. Not
    /// in the processor's constructor.
    pub fn producer_float(&self, name: &str, capacity: i64) -> ProducerFloat {
        ProducerFloat::new(self.shared.channels.main_ring(name, capacity, PRODUCER))
    }

    /// As `producer_float`, for ints.
    pub fn producer_int(&self, name: &str, capacity: i64) -> ProducerInt {
        ProducerInt::new(self.shared.channels.main_ring(name, capacity, PRODUCER))
    }

    /// As `producer_float`, for bools.
    pub fn producer_bool(&self, name: &str, capacity: i64) -> ProducerBool {
        ProducerBool::new(self.shared.channels.main_ring(name, capacity, PRODUCER))
    }

    /// The main thread's consumer end of the ring `name` of floats: it pops, the processor's
    /// constructor takes the producer end with `ring_float(name, capacity, clap.PRODUCER)`. Not
    /// in the processor's constructor.
    pub fn consumer_float(&self, name: &str, capacity: i64) -> ConsumerFloat {
        ConsumerFloat::new(self.shared.channels.main_ring(name, capacity, CONSUMER))
    }

    /// As `consumer_float`, for ints.
    pub fn consumer_int(&self, name: &str, capacity: i64) -> ConsumerInt {
        ConsumerInt::new(self.shared.channels.main_ring(name, capacity, CONSUMER))
    }

    /// As `consumer_float`, for bools.
    pub fn consumer_bool(&self, name: &str, capacity: i64) -> ConsumerBool {
        ConsumerBool::new(self.shared.channels.main_ring(name, capacity, CONSUMER))
    }

    /// The processor's handle of the buffer slot called `name` for `f32` buffers: the same slot
    /// for every call with that name. Only in the processor's constructor (`make`), which keeps
    /// the `BufferSlot[f32]` in a field and reads `current()` and `swapped()` in `process`. The
    /// host latches the slot once before each block and collects the buffers it gave back on the
    /// timer. The main thread publishes through `slot_writer_f32` (a slot the processor asks
    /// for needs the main side to have asked for it too).
    pub fn slot_f32(&self, name: &str) -> BufferSlot<f32> {
        self.shared.channels.slot(name)
    }

    /// As `slot_f32`, for `float` (`f64`) buffers.
    pub fn slot_f64(&self, name: &str) -> BufferSlot<f64> {
        self.shared.channels.slot(name)
    }

    /// As `slot_f32`, for `i32` buffers.
    pub fn slot_i32(&self, name: &str) -> BufferSlot<i32> {
        self.shared.channels.slot(name)
    }

    /// As `slot_f32`, for `int` (`i64`) buffers.
    pub fn slot_i64(&self, name: &str) -> BufferSlot<i64> {
        self.shared.channels.slot(name)
    }

    /// As `slot_f32`, for `u8` buffers.
    pub fn slot_u8(&self, name: &str) -> BufferSlot<u8> {
        self.shared.channels.slot(name)
    }

    /// The main thread's end of the buffer slot called `name` for `f32` buffers: it publishes
    /// (a `List[f32]`, copied) and collects, and cannot latch or read. The first call makes the
    /// slot, and the host asks for a timer to collect on. Not in the processor's constructor.
    pub fn slot_writer_f32(&self, name: &str) -> SlotWriterF32 {
        SlotWriterF32::new(self.shared.channels.main_slot(name))
    }

    /// As `slot_writer_f32`, for `float` (`f64`) buffers.
    pub fn slot_writer_float(&self, name: &str) -> SlotWriterFloat {
        SlotWriterFloat::new(self.shared.channels.main_slot(name))
    }

    /// As `slot_writer_f32`, for `i32` buffers.
    pub fn slot_writer_i32(&self, name: &str) -> SlotWriterI32 {
        SlotWriterI32::new(self.shared.channels.main_slot(name))
    }

    /// As `slot_writer_f32`, for `int` (`i64`) buffers.
    pub fn slot_writer_int(&self, name: &str) -> SlotWriterInt {
        SlotWriterInt::new(self.shared.channels.main_slot(name))
    }

    /// As `slot_writer_f32`, for `u8` buffers.
    pub fn slot_writer_u8(&self, name: &str) -> SlotWriterU8 {
        SlotWriterU8::new(self.shared.channels.main_slot(name))
    }
}

/// A link with `n` parameters (all 0.0) that logs nowhere, for tests.
#[colibri::export]
pub fn test_link(n: i64) -> Link {
    Link::new(ParamValues::new(n.max(0) as usize))
}

/// The parameter values a plugin saves its state from.
#[colibri::export]
pub struct ParamReader {
    params: ParamValues,
}

impl ParamReader {
    pub fn new(params: ParamValues) -> ParamReader {
        ParamReader { params }
    }
}

#[colibri::export]
impl ParamReader {
    /// How many parameters there are.
    pub fn count(&self) -> i64 {
        self.params.len() as i64
    }

    /// The current value of parameter `id`; an id outside the parameters is an error.
    pub fn get(&self, id: i64) -> Result<f64, String> {
        usize::try_from(id)
            .ok()
            .and_then(|i| self.params.get(i))
            .ok_or_else(|| format!("no parameter {id}"))
    }
}

/// The parameter values a plugin restores its state into.
#[colibri::export]
pub struct ParamWriter {
    params: ParamValues,
}

impl ParamWriter {
    pub fn new(params: ParamValues) -> ParamWriter {
        ParamWriter { params }
    }
}

#[colibri::export]
impl ParamWriter {
    /// How many parameters there are.
    pub fn count(&self) -> i64 {
        self.params.len() as i64
    }

    /// Sets parameter `id`; an id outside the parameters is an error.
    pub fn set(&self, id: i64, value: f64) -> Result<(), String> {
        let ok = usize::try_from(id).is_ok_and(|i| self.params.set(i, value));
        if ok {
            Ok(())
        } else {
            Err(format!("no parameter {id}"))
        }
    }
}

/// A reader and a writer over `n` fresh parameters, all 0.0, and the table behind them (for
/// tests of state code).
#[colibri::export]
pub fn test_params(n: i64) -> Link {
    test_link(n)
}

/// The parameter reader of a link (the values `Plugin.save` gets).
#[colibri::export]
pub fn reader_of(link: &Link) -> ParamReader {
    ParamReader::new(link.params.clone())
}

/// The parameter writer of a link (what `Plugin.load` gets).
#[colibri::export]
pub fn writer_of(link: &Link) -> ParamWriter {
    ParamWriter::new(link.params.clone())
}

/// The default state: a magic, a format version, and the values of all the parameters.
#[colibri::export]
pub fn state_from_params(p: &ParamReader) -> Bytes {
    let values: Vec<f64> = (0..p.params.len())
        .map(|i| p.params.get(i).unwrap_or(0.0))
        .collect();
    Bytes(state::encode(&values))
}

/// Restores a state written by `state_from_params` into the parameters. A state that is not
/// one, of another format or for another number of parameters, is an error and changes nothing.
#[colibri::export]
pub fn state_to_params(data: Bytes, w: &ParamWriter) -> Result<(), String> {
    let values = state::decode(&data)?;
    if values.len() != w.params.len() {
        return Err(format!(
            "the state holds {} parameters, this plugin has {}",
            values.len(),
            w.params.len()
        ));
    }
    for (i, v) in values.into_iter().enumerate() {
        w.params.set(i, v);
    }
    Ok(())
}

#[colibri::module]
fn clap_native(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> {
    m.add_class::<AudioIO>()?;
    m.add_class::<Events>()?;
    m.add_class::<Link>()?;
    m.add_class::<ProducerFloat>()?;
    m.add_class::<ProducerInt>()?;
    m.add_class::<ProducerBool>()?;
    m.add_class::<ConsumerFloat>()?;
    m.add_class::<ConsumerInt>()?;
    m.add_class::<ConsumerBool>()?;
    m.add_class::<SlotWriterF32>()?;
    m.add_class::<SlotWriterFloat>()?;
    m.add_class::<SlotWriterI32>()?;
    m.add_class::<SlotWriterInt>()?;
    m.add_class::<SlotWriterU8>()?;
    m.add_class::<ParamReader>()?;
    m.add_class::<ParamWriter>()?;
    m.add_fn(test_link::export)?;
    m.add_fn(test_params::export)?;
    m.add_fn(reader_of::export)?;
    m.add_fn(writer_of::export)?;
    m.add_fn(state_from_params::export)?;
    m.add_fn(state_to_params::export)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panic_text(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let e = std::panic::catch_unwind(f).expect_err("it should refuse");
        e.downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
    }

    #[test]
    fn a_hosted_link_refuses_the_test_helpers_and_a_test_link_does_not() {
        let link = test_link(1);
        link.test_begin_make();
        link.test_end_make().unwrap();
        link.test_latch();
        let hosted = test_link(1);
        hosted.shared().set_hosted();
        assert!(hosted.shared().is_hosted());
        let link = std::panic::AssertUnwindSafe(&hosted);
        for (what, run) in [
            (
                "test_begin_make",
                (|l: &Link| l.test_begin_make()) as fn(&Link),
            ),
            ("test_end_make", |l| {
                let _ = l.test_end_make();
            }),
            ("test_latch", |l| l.test_latch()),
        ] {
            let t = panic_text(|| run(&link));
            assert!(
                t.contains(what) && t.contains("belongs to a running plugin"),
                "{what}: {t}"
            );
        }
        // nothing of the processor's side was started by the refused calls
        assert_eq!(hosted.shared().audio_slots().len(), 0);
    }

    #[test]
    fn the_main_side_wrappers_do_one_end_each_and_share_the_ring_and_the_slot() {
        let link = test_link(1);
        let tx = link.producer_float("q", 4);
        let slot = link.slot_writer_f32("wave");
        link.test_begin_make();
        let rx = link.ring_float("q", 4, CONSUMER);
        let audio = link.slot_f32("wave");
        link.test_end_make().unwrap();
        assert!(tx.try_push_from(0.5));
        assert_eq!((tx.len(), tx.capacity()), (1, 4));
        assert_eq!(rx.try_pop(), Ok(Some(0.5)));
        assert_eq!(slot.publish(vec![1.0, 2.0]), Ok(false));
        link.test_latch();
        assert_eq!(audio.current(), Ok(vec![1.0, 2.0]));
        assert_eq!(slot.collect(), Ok(0));
        // the main side cannot ask for the other end of its own ring
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            link.consumer_float("q", 4);
        }));
        assert!(t.contains("holds the producer end already"), "{t}");
    }
}
