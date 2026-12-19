//! Shared by the integration tests: building an example, loading it as a host does and running
//! blocks of audio through it on a thread of its own.
#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use clack_extensions::log::{HostLog, HostLogImpl, LogSeverity};
use clack_extensions::timer::{HostTimer, HostTimerImpl, PluginTimer, TimerId};
use clack_host::events::Match;
use clack_host::events::event_types::{
    MidiEvent, NoteChokeEvent, NoteOffEvent, NoteOnEvent, ParamValueEvent,
};
use clack_host::extensions::prelude::*;
use clack_host::prelude::*;

// ---- the allocation audit of the plugin library ----
//
// The plugin library has an allocator of its own, so a counter in this test binary sees nothing
// of what the plugin allocates. The plugins these tests build are built with `--alloc-audit`:
// the library then counts, inside its own allocator, what its audio thread allocates in
// `process` and `reset`, and answers for the count through a private extension (the table below
// is the one of `colibri-clap-host`'s `audit.rs`).

#[repr(C)]
#[derive(Clone, Copy)]
struct AuditVTable {
    count: unsafe extern "C" fn(*const c_void) -> u64,
}

#[derive(Clone, Copy)]
struct AllocAudit(RawExtension<PluginExtensionSide, AuditVTable>);

// SAFETY: `AuditVTable` is the table of the extension this name has, on the plugin's side.
unsafe impl Extension for AllocAudit {
    const IDENTIFIERS: &[&CStr] = &[c"colibri-clap.alloc-audit/1"];
    type ExtensionSide = PluginExtensionSide;

    unsafe fn from_raw(raw: RawExtension<Self::ExtensionSide>) -> Self {
        // SAFETY: the plugin answered for this name.
        Self(unsafe { raw.cast() })
    }
}

/// The allocations the plugin library has counted on armed threads so far.
pub fn audited_allocations(inst: &mut PluginInstance<Host>) -> u64 {
    let h = inst.plugin_handle();
    let ext = h
        .get_extension::<AllocAudit>()
        .expect("the plugin was not built with --alloc-audit");
    // SAFETY: the table is the plugin's, and lives as long as the instance.
    unsafe { (ext.0.as_ptr().as_ref().count)(ext.0.plugin_ptr().as_ptr().cast()) }
}

/// What the plugin logged through the host's log extension: `"Severity: message"`.
#[derive(Clone, Default)]
pub struct Logs(pub std::sync::Arc<Mutex<Vec<String>>>);

#[derive(Default)]
pub struct Shared(Logs);

impl HostLogImpl for Shared {
    fn log(&self, severity: LogSeverity, message: &str) {
        (self.0)
            .0
            .lock()
            .unwrap()
            .push(format!("{severity:?}: {message}"));
    }
}

impl<'a> SharedHandler<'a> for Shared {
    fn request_restart(&self) {}
    fn request_process(&self) {}
    fn request_callback(&self) {}
}

/// The timers the plugin registered with the test host: `(id, period in ms)`.
#[derive(Clone, Default)]
pub struct Timers(pub std::sync::Arc<Mutex<Vec<(u32, u32)>>>);

/// The host's main-thread handler: it has the timer extension and records what is registered.
pub struct HostMain(Timers);

impl<'a> MainThreadHandler<'a> for HostMain {}

impl HostTimerImpl for HostMain {
    fn register_timer(&self, period_ms: u32) -> Result<TimerId, HostError> {
        let mut t = (self.0).0.lock().unwrap();
        let id = t.len() as u32 + 1;
        t.push((id, period_ms));
        Ok(TimerId(id))
    }

    fn unregister_timer(&self, timer_id: TimerId) -> Result<(), HostError> {
        (self.0).0.lock().unwrap().retain(|t| t.0 != timer_id.0);
        Ok(())
    }
}

pub struct Host;
impl HostHandlers for Host {
    type Shared<'a> = Shared;
    type MainThread<'a> = HostMain;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Shared) {
        builder.register::<HostTimer>();
        builder.register::<HostLog>();
    }
}

/// Ticks the plugin's timer `timer` once, on this (the main) thread.
pub fn tick(inst: &mut PluginInstance<Host>, timer: u32) {
    let h = inst.plugin_handle();
    let ext = h.get_extension::<PluginTimer>().expect("timer support");
    ext.on_timer(&h, TimerId(timer));
}

fn colibri() -> Option<PathBuf> {
    std::env::var_os("COLIBRI")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Builds `examples/NAME` once for all the tests of the binary, to `NAME.clap`; `None` (with a
/// message) when there is no `colibri` to build with.
pub fn built(example: &str) -> Option<PathBuf> {
    static BUILT: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    let colibri = colibri().or_else(|| {
        eprintln!("COLIBRI is not set: skipping the tests that build {example}.clap");
        None
    })?;
    let mut built = BUILT.get_or_init(Mutex::default).lock().unwrap();
    if !built.contains_key(example) {
        let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let out = tmp.join(format!("{example}.clap"));
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_colibri-clap"))
            .arg("build")
            .arg(repo().join("examples").join(example))
            .arg("-o")
            .arg(&out)
            .arg("--alloc-audit")
            .arg("--colibri")
            .arg(&colibri)
            .arg("--work")
            .arg(tmp.join(format!("{example}-work")))
            .status()
            .expect("run colibri-clap");
        assert!(status.success(), "colibri-clap build failed");
        built.insert(example.to_string(), out);
    }
    built.get(example).cloned()
}

pub const SR: f64 = 48_000.0;
pub const BLOCK: usize = 512;

pub fn host_info() -> HostInfo {
    HostInfo::new("colibri-clap-test", "colibri", "", "0.1").unwrap()
}

pub fn load(path: &Path, id: &str) -> (PluginEntry, CString) {
    // SAFETY: loads the plugin this test just built.
    let entry = unsafe { PluginEntry::load(path.to_str().unwrap()) }.expect("load the plugin");
    (entry, CString::new(id).unwrap())
}

pub fn instance(entry: &PluginEntry, id: &CString) -> PluginInstance<Host> {
    instance_with_timers(entry, id).0
}

/// An instance and the timers it registers.
pub fn instance_with_timers(entry: &PluginEntry, id: &CString) -> (PluginInstance<Host>, Timers) {
    let (inst, timers, _) = instance_with_logs(entry, id);
    (inst, timers)
}

/// An instance, the timers it registers and what it logs.
pub fn instance_with_logs(
    entry: &PluginEntry,
    id: &CString,
) -> (PluginInstance<Host>, Timers, Logs) {
    let timers = Timers::default();
    let t = timers.clone();
    let logs = Logs::default();
    let l = logs.clone();
    let inst = PluginInstance::<Host>::new(
        move |_| Shared(l),
        move |_| HostMain(t),
        entry,
        id,
        &host_info(),
    )
    .expect("create");
    (inst, timers, logs)
}

pub fn input(block: usize, i: usize) -> f32 {
    let n = (block * BLOCK + i) as f32;
    (n * 0.05).sin() * 0.5 + 0.1
}

/// An output event of the plugin: `(kind, frame, parameter id, value)`, kind 1 value, 2 gesture
/// begin, 3 gesture end.
pub type Out = (u8, u32, u32, f64);

pub struct Run {
    /// The left output channel of every block, one after the other.
    pub out: Vec<f32>,
    /// The right output channel of every block.
    pub out_right: Vec<f32>,
    /// What each block returned. `process` must never return an error (clack would log it
    /// through the host on the audio thread), so a faulted block is a quiet status here.
    pub status: Vec<ProcessStatus>,
    /// The constant mask the plugin left on its output port, per block.
    pub masks: Vec<u64>,
    /// The output events of each block.
    pub events: Vec<Vec<Out>>,
    /// How many allocations the plugin's audio thread made in `process` and `reset` (counted by
    /// the allocator inside the plugin library, see above).
    pub allocs: u64,
}

/// What the host does besides processing.
#[derive(Default)]
pub struct Options {
    /// Blocks that the host `reset`s the plugin before.
    pub resets: Vec<usize>,
    /// Blocks that the host stops and starts processing before (a sleep and wake): no reset.
    pub restarts: Vec<usize>,
}

/// An input event the test host sends: the frame in the block and what happens there.
#[derive(Clone, Copy, Debug)]
pub enum In {
    /// A parameter value: CLAP id and value.
    Param(u32, u32, f64),
    /// A CLAP note on: key and velocity.
    NoteOn(u32, u16, f64),
    /// A CLAP note off: key and velocity.
    NoteOff(u32, u16, f64),
    /// A CLAP note on with a note id: key, note id and velocity.
    NoteOnId(u32, u16, u32, f64),
    /// A CLAP note off that carries only a note id (key and channel are wildcards).
    NoteOffId(u32, u32),
    /// A CLAP note choke that carries only a note id.
    NoteChokeId(u32, u32),
    /// A CLAP note off for every key, channel and note id (what a host's "all notes off" sends).
    NoteOffAll(u32),
    /// A CLAP note choke of every note.
    NoteChokeAll(u32),
    /// A MIDI message (the MIDI dialect).
    Midi(u32, [u8; 3]),
}

/// Runs `blocks` blocks (on another thread: the audio thread), with `events(b)` as the input
/// events of block `b` (`(frame, parameter id, value)`).
pub fn run(
    inst: &mut PluginInstance<Host>,
    blocks: usize,
    events: &(dyn Fn(usize) -> Vec<(u32, u32, f64)> + Sync),
) -> Run {
    run_with(inst, blocks, events, &Options::default())
}

pub fn run_with(
    inst: &mut PluginInstance<Host>,
    blocks: usize,
    events: &(dyn Fn(usize) -> Vec<(u32, u32, f64)> + Sync),
    options: &Options,
) -> Run {
    run_in_with(
        inst,
        blocks,
        &|b| {
            events(b)
                .into_iter()
                .map(|(t, id, v)| In::Param(t, id, v))
                .collect()
        },
        options,
    )
}

/// As `run`, with every kind of input event.
pub fn run_in(
    inst: &mut PluginInstance<Host>,
    blocks: usize,
    events: &(dyn Fn(usize) -> Vec<In> + Sync),
) -> Run {
    run_in_with(inst, blocks, events, &Options::default())
}

pub fn run_in_with(
    inst: &mut PluginInstance<Host>,
    blocks: usize,
    events: &(dyn Fn(usize) -> Vec<In> + Sync),
    options: &Options,
) -> Run {
    run_core(inst, blocks, events, options, None)
}

/// What the main thread does while the audio thread runs, and how the two keep step: the audio
/// thread waits before block `b` until the main thread has allowed it (`allow`), and counts the
/// blocks it has done. A main thread that never calls `allow` lets the audio run free.
pub struct Gate {
    allowed: std::sync::atomic::AtomicUsize,
    done: std::sync::atomic::AtomicUsize,
    gated: bool,
}

impl Gate {
    /// The audio thread may run blocks `0..n`.
    pub fn allow(&self, n: usize) {
        self.allowed.store(n, std::sync::atomic::Ordering::Release);
    }

    /// How many blocks the audio thread has finished.
    pub fn done(&self) -> usize {
        self.done.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Waits until the audio thread has finished `n` blocks.
    pub fn wait_done(&self, n: usize) {
        while self.done() < n {
            std::thread::yield_now();
        }
    }

    fn wait_allowed(&self, b: usize) {
        while self.gated && self.allowed.load(std::sync::atomic::Ordering::Acquire) <= b {
            std::thread::yield_now();
        }
    }
}

/// As `run_in`, while `main` runs on the calling thread (the plugin's main thread) next to the
/// audio thread: lockstep with `Gate::allow` and `wait_done`, or free-running when `gated` is
/// false (then `main` simply runs while the blocks go by, and the run ends when both are done).
pub fn run_with_main(
    inst: &mut PluginInstance<Host>,
    blocks: usize,
    events: &(dyn Fn(usize) -> Vec<In> + Sync),
    gated: bool,
    main: &mut dyn FnMut(&mut PluginInstance<Host>, &Gate),
) -> Run {
    run_core(
        inst,
        blocks,
        events,
        &Options::default(),
        Some((gated, main)),
    )
}

type MainWork<'a> = (bool, &'a mut dyn FnMut(&mut PluginInstance<Host>, &Gate));

fn run_core(
    inst: &mut PluginInstance<Host>,
    blocks: usize,
    events: &(dyn Fn(usize) -> Vec<In> + Sync),
    options: &Options,
    main: Option<MainWork<'_>>,
) -> Run {
    let (gated, mut main) = match main {
        Some((g, m)) => (g, Some(m)),
        None => (false, None),
    };
    let gate = Gate {
        allowed: std::sync::atomic::AtomicUsize::new(0),
        done: std::sync::atomic::AtomicUsize::new(0),
        gated,
    };
    let cfg = PluginAudioConfiguration {
        sample_rate: SR,
        min_frames_count: 1,
        max_frames_count: BLOCK as u32,
    };
    let before = audited_allocations(inst);
    let proc = inst.activate(|_, _| (), cfg).expect("activate");
    let mut result = Run {
        out: Vec::new(),
        out_right: Vec::new(),
        status: Vec::new(),
        masks: Vec::new(),
        events: Vec::new(),
        allocs: 0,
    };
    std::thread::scope(|s| {
        let h = s.spawn(|| {
            let mut proc = proc.start_processing().expect("start_processing");
            let mut in_l: Vec<f32> = vec![0.0; BLOCK];
            let mut in_r: Vec<f32> = vec![0.0; BLOCK];
            let mut out_l: Vec<f32> = vec![0.0; BLOCK];
            let mut out_r: Vec<f32> = vec![0.0; BLOCK];
            let mut in_ports = AudioPorts::with_capacity(2, 1);
            let mut out_ports = AudioPorts::with_capacity(2, 1);
            let mut ev_buf = EventBuffer::with_capacity(4096);
            let mut out_ev_buf = EventBuffer::with_capacity(64);
            for b in 0..blocks {
                gate.wait_allowed(b);
                if options.resets.contains(&b) {
                    proc.reset();
                }
                if options.restarts.contains(&b) {
                    proc = proc
                        .stop_processing()
                        .start_processing()
                        .expect("start_processing");
                }
                for i in 0..BLOCK {
                    in_l[i] = input(b, i);
                    in_r[i] = -input(b, i);
                    out_l[i] = 9.0;
                    out_r[i] = 9.0;
                }
                ev_buf.clear();
                for e in events(b) {
                    match e {
                        In::Param(t, id, v) => ev_buf.push(&ParamValueEvent::new(
                            t,
                            ClapId::new(id),
                            Pckn::match_all(),
                            v,
                        )),
                        In::NoteOn(t, key, v) => {
                            ev_buf.push(&NoteOnEvent::new(t, Pckn::new(0u16, 0u16, key, 0u32), v))
                        }
                        In::NoteOff(t, key, v) => {
                            ev_buf.push(&NoteOffEvent::new(t, Pckn::new(0u16, 0u16, key, 0u32), v))
                        }
                        In::NoteOnId(t, key, id, v) => {
                            ev_buf.push(&NoteOnEvent::new(t, Pckn::new(0u16, 0u16, key, id), v))
                        }
                        In::NoteOffId(t, id) => ev_buf.push(&NoteOffEvent::new(
                            t,
                            Pckn::new(0u16, Match::All, Match::All, id),
                            0.0,
                        )),
                        In::NoteChokeId(t, id) => ev_buf.push(&NoteChokeEvent::new(
                            t,
                            Pckn::new(0u16, Match::All, Match::All, id),
                        )),
                        In::NoteOffAll(t) => {
                            ev_buf.push(&NoteOffEvent::new(t, Pckn::match_all(), 0.0))
                        }
                        In::NoteChokeAll(t) => {
                            ev_buf.push(&NoteChokeEvent::new(t, Pckn::match_all()))
                        }
                        In::Midi(t, data) => ev_buf.push(&MidiEvent::new(t, 0, data)),
                    }
                }
                let in_events = InputEvents::from_buffer(&ev_buf);
                out_ev_buf.clear();
                let mut out_events = OutputEvents::from_buffer(&mut out_ev_buf);
                let input_audio = in_ports.with_input_buffers([AudioPortBuffer {
                    latency: 0,
                    channels: AudioPortBufferType::f32_input_only(
                        [&mut in_l, &mut in_r]
                            .into_iter()
                            .map(|c| InputChannel::variable(c.as_mut_slice())),
                    ),
                }]);
                let mut output_audio = out_ports.with_output_buffers([AudioPortBuffer {
                    latency: 0,
                    channels: AudioPortBufferType::f32_output_only(
                        [&mut out_l, &mut out_r]
                            .into_iter()
                            .map(|c| c.as_mut_slice()),
                    ),
                }]);
                let st = proc.process(
                    &input_audio,
                    &mut output_audio,
                    &in_events,
                    &mut out_events,
                    Some((b * BLOCK) as u64),
                    None,
                );
                result.status.push(
                    st.expect("process returned an error: clack logs those on the audio thread"),
                );
                result
                    .masks
                    .push(output_audio.as_raw_buffers()[0].constant_mask);
                result.out.extend_from_slice(&out_l);
                result.out_right.extend_from_slice(&out_r);
                result.events.push(read_events(&out_ev_buf));
                gate.done.store(b + 1, std::sync::atomic::Ordering::Release);
            }
            proc.stop_processing()
        });
        if let Some(main) = main.as_mut() {
            main(inst, &gate);
        }
        // whatever the main thread did, the audio thread may finish
        gate.allow(usize::MAX);
        let stopped = h.join().unwrap();
        inst.deactivate(stopped);
    });
    result.allocs = audited_allocations(inst) - before;
    result
}

fn read_events(buf: &EventBuffer) -> Vec<Out> {
    use clack_host::events::UnknownEvent;
    use clack_host::events::spaces::CoreEventSpace;
    buf.iter()
        .filter_map(|e: &UnknownEvent| {
            let t = e.header().time();
            match e.as_core_event()? {
                CoreEventSpace::ParamValue(p) => Some((1, t, p.param_id()?.get(), p.value())),
                CoreEventSpace::ParamGestureBegin(p) => Some((2, t, p.param_id()?.get(), 0.0)),
                CoreEventSpace::ParamGestureEnd(p) => Some((3, t, p.param_id()?.get(), 0.0)),
                _ => None,
            }
        })
        .collect()
}
