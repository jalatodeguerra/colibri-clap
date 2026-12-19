//! Builds `examples/gain` into `gain.clap` with `colibri-clap build`, loads it the way a host
//! does (dlopen, the CLAP entry) and runs audio through the compiled code.
//!
//! Needs Linux and a `colibri` built with `--features aot`: its path in `COLIBRI`. Without it the
//! tests say so and pass (CI's Linux job sets it).

#![cfg(target_os = "linux")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use clack_extensions::params::{ParamInfoBuffer, PluginParams};
use clack_extensions::state::PluginState;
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

struct Shared;
impl<'a> SharedHandler<'a> for Shared {
    fn request_restart(&self) {}
    fn request_process(&self) {}
    fn request_callback(&self) {}
}
struct Host;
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

/// Builds the example once for all the tests of this file.
fn gain_clap() -> Option<PathBuf> {
    static BUILT: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    let colibri = colibri().or_else(|| {
        eprintln!("COLIBRI is not set: skipping the tests that build gain.clap");
        None
    })?;
    let mut built = BUILT.get_or_init(|| Mutex::new(None)).lock().unwrap();
    if built.is_none() {
        let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let out = tmp.join("gain.clap");
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_colibri-clap"))
            .arg("build")
            .arg(repo().join("examples/gain"))
            .arg("-o")
            .arg(&out)
            .arg("--colibri")
            .arg(&colibri)
            .arg("--work")
            .arg(tmp.join("gain-work"))
            .status()
            .expect("run colibri-clap");
        assert!(status.success(), "colibri-clap build failed");
        *built = Some(out);
    }
    built.clone()
}

const SR: f64 = 48_000.0;
const BLOCK: usize = 512;

fn host_info() -> HostInfo {
    HostInfo::new("colibri-clap-test", "colibri", "", "0.1").unwrap()
}

fn load(path: &Path) -> (PluginEntry, CString) {
    // SAFETY: loads the plugin this test just built.
    let entry = unsafe { PluginEntry::load(path.to_str().unwrap()) }.expect("load gain.clap");
    (entry, CString::new("dev.colibri.gain").unwrap())
}

fn instance(entry: &PluginEntry, id: &CString) -> PluginInstance<Host> {
    PluginInstance::<Host>::new(|_| Shared, |_| (), entry, id, &host_info()).expect("create")
}

fn input(block: usize, i: usize) -> f32 {
    let n = (block * BLOCK + i) as f32;
    (n * 0.05).sin() * 0.5 + 0.1
}

struct Run {
    out: Vec<f32>,
    allocs: u64,
}

/// Runs `blocks` blocks (on another thread: the audio thread), with `events(b)` as the input
/// events of block `b` (`(frame, parameter id, value)`).
fn run(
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
    let mut out = Vec::new();
    let mut allocs = 0;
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
                allocs += ALLOCS.load(Ordering::Relaxed);
                st.expect("process");
                out.extend_from_slice(&out_l);
            }
            proc.stop_processing()
        });
        let stopped = h.join().unwrap();
        inst.deactivate(stopped);
    });
    Run { out, allocs }
}

fn db(x: f64) -> f64 {
    10f64.powf(x / 20.0)
}

#[test]
fn the_plugin_describes_itself_and_its_parameter() {
    let Some(path) = gain_clap() else { return };
    let (entry, id) = load(&path);
    let factory = entry.get_plugin_factory().expect("a factory");
    let d = factory.plugin_descriptor(0).expect("a descriptor");
    assert_eq!(d.id().unwrap().to_str().unwrap(), "dev.colibri.gain");
    assert_eq!(d.name().unwrap().to_str().unwrap(), "Colibri Gain");
    assert!(factory.plugin_descriptor(1).is_none());

    let mut inst = instance(&entry, &id);
    let mut h = inst.plugin_handle();
    let params = h.get_extension::<PluginParams>().expect("params");
    assert_eq!(params.count(&mut h), 1);
    let mut buf = ParamInfoBuffer::new();
    let info = params.get_info(&mut h, 0, &mut buf).expect("info");
    assert_eq!(info.name, b"Gain");
    assert_eq!(
        (info.min_value, info.max_value, info.default_value),
        (-60.0, 12.0, 0.0)
    );
    assert_eq!(params.get_value(&mut h, info.id), Some(0.0));
}

#[test]
fn audio_goes_through_the_compiled_code_at_unity_and_at_a_new_gain() {
    let Some(path) = gain_clap() else { return };
    let (entry, id) = load(&path);
    let mut inst = instance(&entry, &id);
    // 0 dB for 4 blocks, then -6.0206 dB from frame 100 of block 4, to block 30
    let target = -6.0206;
    let r = run(&mut inst, 30, &|b| {
        if b == 4 {
            vec![(100, 0, target)]
        } else {
            vec![]
        }
    });
    assert_eq!(r.out.len(), 30 * BLOCK);
    for (n, y) in r.out.iter().enumerate().take(4 * BLOCK) {
        let x = input(n / BLOCK, n % BLOCK);
        assert!((y - x).abs() < 1e-6, "unity at {n}: {y} vs {x}");
    }
    let n = 29 * BLOCK + 17;
    let (x, y) = (input(29, 17), r.out[n]);
    assert!(
        (f64::from(y) - f64::from(x) * db(target)).abs() < 1e-4,
        "settled gain: {y} vs {}",
        f64::from(x) * db(target)
    );
    assert_eq!(r.allocs, 0, "the audio thread allocated");
}

#[test]
fn more_events_than_one_call_takes_are_run_in_parts() {
    let Some(path) = gain_clap() else { return };
    let (entry, id) = load(&path);
    let mut inst = instance(&entry, &id);
    // 3000 events in a block of 512 frames: more than the 1024 one call holds, with many at one
    // frame; the last value wins.
    let r = run(&mut inst, 40, &|b| {
        if b == 1 {
            (0..3000u32)
                .map(|i| (i % 512, 0, -(f64::from(i % 7))))
                .chain(std::iter::once((511, 0, -12.0)))
                .collect()
        } else {
            vec![]
        }
    });
    assert!(r.out.iter().all(|y| y.is_finite()));
    let n = 39 * BLOCK + 3;
    let want = f64::from(input(39, 3)) * db(-12.0);
    assert!(
        (f64::from(r.out[n]) - want).abs() < 1e-4,
        "{} vs {want}",
        r.out[n]
    );
    assert_eq!(r.allocs, 0);
}

#[test]
fn the_state_round_trips_through_a_new_instance() {
    let Some(path) = gain_clap() else { return };
    let (entry, id) = load(&path);
    let mut a = instance(&entry, &id);
    {
        // set the value as a host does while the plugin is inactive: a flush
        let mut h = a.inactive_plugin_handle().expect("inactive");
        let params = h.get_extension::<PluginParams>().unwrap();
        let mut buf = EventBuffer::with_capacity(4);
        buf.push(&ParamValueEvent::new(
            0,
            ClapId::new(0),
            Pckn::match_all(),
            -18.5,
        ));
        let mut out = EventBuffer::with_capacity(4);
        params.flush(
            &mut h,
            &InputEvents::from_buffer(&buf),
            &mut OutputEvents::from_buffer(&mut out),
        );
    }
    {
        let mut h = a.plugin_handle();
        let params = h.get_extension::<PluginParams>().unwrap();
        assert_eq!(params.get_value(&mut h, ClapId::new(0)), Some(-18.5));
    }
    let mut state = Vec::new();
    {
        let mut h = a.plugin_handle();
        h.get_extension::<PluginState>()
            .unwrap()
            .save(&mut h, &mut state)
            .unwrap();
    }
    assert_eq!(&state[..4], b"CLBS");
    let mut b = instance(&entry, &id);
    let mut h = b.plugin_handle();
    h.get_extension::<PluginState>()
        .unwrap()
        .load(&mut h, &mut &state[..])
        .unwrap();
    let params = h.get_extension::<PluginParams>().unwrap();
    assert_eq!(params.get_value(&mut h, ClapId::new(0)), Some(-18.5));
    // an empty state is refused
    let r = h
        .get_extension::<PluginState>()
        .unwrap()
        .load(&mut h, &mut &[][..]);
    assert!(r.is_err());
}
