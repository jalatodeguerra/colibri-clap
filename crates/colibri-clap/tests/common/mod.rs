//! Shared by the integration tests: building an example, loading it as a host does and running
//! blocks of audio through it on a thread of its own.
#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use clack_host::events::event_types::ParamValueEvent;
use clack_host::prelude::*;

// ---- counts the allocations of the thread that runs `process` ----
struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
thread_local! { static ARMED: Cell<bool> = const { Cell::new(false) }; }

// SAFETY: forwards to the system allocator, counting.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as the caller's.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if ARMED.with(Cell::get) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as the caller's.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as the caller's.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

pub struct Shared;
impl<'a> SharedHandler<'a> for Shared {
    fn request_restart(&self) {}
    fn request_process(&self) {}
    fn request_callback(&self) {}
}
pub struct Host;
impl HostHandlers for Host {
    type Shared<'a> = Shared;
    type MainThread<'a> = ();
    type AudioProcessor<'a> = ();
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
    PluginInstance::<Host>::new(|_| Shared, |_| (), entry, id, &host_info()).expect("create")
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
    /// What each block returned: `true` for a success.
    pub ok: Vec<bool>,
    /// The output events of each block.
    pub events: Vec<Vec<Out>>,
    /// How many allocations the audio thread made inside `process`.
    pub allocs: u64,
}

/// Runs `blocks` blocks (on another thread: the audio thread), with `events(b)` as the input
/// events of block `b` (`(frame, parameter id, value)`).
pub fn run(
    inst: &mut PluginInstance<Host>,
    blocks: usize,
    events: &(dyn Fn(usize) -> Vec<(u32, u32, f64)> + Sync),
) -> Run {
    let cfg = PluginAudioConfiguration {
        sample_rate: SR,
        min_frames_count: 1,
        max_frames_count: BLOCK as u32,
    };
    let proc = inst.activate(|_, _| (), cfg).expect("activate");
    let mut result = Run {
        out: Vec::new(),
        ok: Vec::new(),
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
                for i in 0..BLOCK {
                    in_l[i] = input(b, i);
                    in_r[i] = -input(b, i);
                    out_l[i] = 9.0;
                    out_r[i] = 9.0;
                }
                ev_buf.clear();
                for (t, id, v) in events(b) {
                    ev_buf.push(&ParamValueEvent::new(
                        t,
                        ClapId::new(id),
                        Pckn::match_all(),
                        v,
                    ));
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
                ALLOCS.store(0, Ordering::Relaxed);
                ARMED.with(|a| a.set(true));
                let st = proc.process(
                    &input_audio,
                    &mut output_audio,
                    &in_events,
                    &mut out_events,
                    Some((b * BLOCK) as u64),
                    None,
                );
                ARMED.with(|a| a.set(false));
                result.allocs += ALLOCS.load(Ordering::Relaxed);
                result.ok.push(st.is_ok());
                result.out.extend_from_slice(&out_l);
                result.events.push(read_events(&out_ev_buf));
            }
            proc.stop_processing()
        });
        let stopped = h.join().unwrap();
        inst.deactivate(stopped);
    });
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
