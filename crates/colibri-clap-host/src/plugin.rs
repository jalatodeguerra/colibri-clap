//! The binding to CLAP: the plugin type clack drives, its extensions, and the audio processor
//! that runs compiled code.
//!
//! Threads: the main-thread type owns the Vm (inside a `RefCell`: clack gives the extensions
//! `&self`); the shared type holds what both threads read (the parameter table and values, the
//! fault record); the processor owns the [`Instance`] and the activation of the graph it runs.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};

use clack_extensions::audio_ports::{
    AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts,
    PluginAudioPortsImpl,
};
use clack_extensions::latency::{PluginLatency, PluginLatencyImpl};
use clack_extensions::log::{HostLog, LogSeverity};
use clack_extensions::note_ports::{
    NoteDialect, NoteDialects, NotePortInfo, NotePortInfoWriter, PluginNotePorts,
    PluginNotePortsImpl,
};
use clack_extensions::params::{
    HostParams, ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, ParamRescanFlags,
    PluginAudioProcessorParams, PluginMainThreadParams, PluginParams,
};
use clack_extensions::state::{PluginState, PluginStateImpl};
use clack_extensions::tail::{PluginTail, PluginTailImpl, TailLength};
use clack_extensions::timer::{HostTimer, PluginTimer, PluginTimerImpl, TimerId};
use clack_plugin::events::Pckn;
use clack_plugin::events::event_types::NoteExpressionType;
use clack_plugin::events::event_types::{
    ParamGestureBeginEvent, ParamGestureEndEvent, ParamValueEvent,
};
use clack_plugin::events::spaces::CoreEventSpace;
use clack_plugin::host::HostInfo;
use clack_plugin::plugin::PluginInstance;
use clack_plugin::prelude::*;
use clack_plugin::stream::{InputStream, OutputStream};
use colibri_clap_native::transport as tf;
use colibri_rt_abi::object::ObjectView;
use colibri_runtime::{Activation, ParamValues};

use crate::events::{self, NOTE_OFF, NOTE_ON, Norm, PARAM};
use crate::instance::{Instance, MAX_CHANNELS, Transport};
use crate::params::{self, ParamTable};
use crate::process::{BlockIo, BlockResult, FlushDenormals, HostOut, HostSide};
use crate::program::{ActivateCfg, Effects, Program, describe_fault};
use crate::status::Status;

/// Where the compiled code of the plugin is: the address of the linked `colibri_object` record.
pub trait ObjectSource: 'static {
    fn object() -> *const u8;
}

/// A text as an error of the plugin.
#[derive(Debug)]
struct Message(String);

impl std::fmt::Display for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Message {}

fn failure(text: impl Into<String>) -> PluginError {
    PluginError::Error(Box::new(Message(text.into())))
}

/// The record of the last fault of compiled code, written by the audio thread (no allocation)
/// and read by the main thread.
#[derive(Default)]
pub struct FaultCell {
    set: AtomicBool,
    code: AtomicU32,
    fn_id: AtomicU32,
    line: AtomicU32,
    aux: AtomicI64,
}

impl FaultCell {
    fn record(&self, f: &colibri_rt_abi::Fault) {
        self.code.store(f.code, Ordering::Relaxed);
        self.fn_id.store(f.fn_id, Ordering::Relaxed);
        self.line.store(f.line, Ordering::Relaxed);
        self.aux.store(f.aux, Ordering::Relaxed);
        self.set.store(true, Ordering::Release);
    }

    fn take(&self) -> Option<colibri_rt_abi::Fault> {
        self.set
            .swap(false, Ordering::Acquire)
            .then(|| colibri_rt_abi::Fault {
                code: self.code.load(Ordering::Relaxed),
                fn_id: self.fn_id.load(Ordering::Relaxed),
                line: self.line.load(Ordering::Relaxed),
                aux: self.aux.load(Ordering::Relaxed),
            })
    }
}

/// The report of unusable host buffers: one per activation, however many blocks are bad.
struct BadBuffers(std::sync::atomic::AtomicU8);

impl BadBuffers {
    const NONE: u8 = 0;
    const PENDING: u8 = 1;
    const REPORTED: u8 = 2;

    const fn new() -> Self {
        Self(std::sync::atomic::AtomicU8::new(Self::NONE))
    }

    /// Audio thread: true only the first time since `reset`, when the main thread is to be asked
    /// for a callback.
    fn report(&self) -> bool {
        self.0
            .compare_exchange(
                Self::NONE,
                Self::PENDING,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// Main thread: true once for a report, until the next `reset`.
    fn take(&self) -> bool {
        self.0
            .compare_exchange(
                Self::PENDING,
                Self::REPORTED,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// Activation: the next occurrence is reported again.
    fn reset(&self) {
        self.0.store(Self::NONE, Ordering::Release);
    }
}

/// What both threads read.
pub struct Shared<'a> {
    host: HostSharedHandle<'a>,
    table: Arc<ParamTable>,
    params: ParamValues,
    fault: FaultCell,
    /// Set by the audio thread when the host's buffers are unusable (no allocation, no call into
    /// the host); the main thread logs it once for each activation.
    bad_buffers: BadBuffers,
    sidechain: bool,
    notes: bool,
    object: usize,
}

impl<'a> PluginShared<'a> for Shared<'a> {}

/// The main-thread type: the Vm of this instance.
pub struct Main<'a> {
    host: HostMainThreadHandle<'a>,
    shared: &'a Shared<'a>,
    program: RefCell<Program>,
    host_params: Option<HostParams>,
    host_log: Option<HostLog>,
    host_timer: Option<HostTimer>,
    /// The timer the plugin asked for, once the host has given one, and what the host refused.
    timer: RefCell<TimerState>,
    /// A failing `Plugin.tick` was logged since the last activation (later ones are not: a
    /// timer that ticks every 20 ms would fill the log).
    tick_failure_logged: Cell<bool>,
}

/// What the instance's timer is, and what the host refused: the data of [`TimerState::plan`].
#[derive(Default)]
struct TimerState {
    /// The timer the host gave: its id and its period.
    registered: Option<(TimerId, u32)>,
    /// A period the host refused. The same period is not asked for again (it would be refused
    /// again, and logged again, at every pump).
    refused: Option<u32>,
}

/// What `ensure_timer` does for the period the plugin wants now.
#[derive(Debug, PartialEq, Eq)]
enum TimerPlan {
    Nothing,
    /// Register a timer of this period.
    Register(u32),
    /// Unregister the timer and register one of this period (the plugin asked for another
    /// period than the one registered, say after the default for buffer slots).
    Replace(TimerId, u32),
}

impl TimerState {
    fn plan(&self, wanted: Option<u32>) -> TimerPlan {
        let Some(ms) = wanted else {
            return TimerPlan::Nothing;
        };
        match self.registered {
            Some((_, have)) if have == ms => TimerPlan::Nothing,
            // the host refused this period already: the timer it has stays
            Some(_) if self.refused == Some(ms) => TimerPlan::Nothing,
            Some((id, _)) => TimerPlan::Replace(id, ms),
            None if self.refused == Some(ms) => TimerPlan::Nothing,
            None => TimerPlan::Register(ms),
        }
    }
}

impl Main<'_> {
    fn log(&self, severity: LogSeverity, text: &str) {
        let text = CString::new(text.replace('\0', "?")).unwrap_or_default();
        match &self.host_log {
            Some(log) => log.log(&self.host, severity, &text),
            None => eprintln!("[{}] {}", self.shared.table_name(), text.to_string_lossy()),
        }
    }

    /// What the plugin said through its link: log lines and a request to restart.
    fn pump(&self, effects: Effects) {
        for line in effects.log {
            self.log(LogSeverity::Info, &line);
        }
        if effects.restart {
            self.host.request_restart();
        }
    }

    fn pump_program(&self) {
        let effects = self.program.borrow().take_effects();
        self.pump(effects);
        self.ensure_timer();
    }

    /// Registers the one timer of the instance when the plugin asked for it (`Link.start_timer`,
    /// or a buffer slot, which needs its returned buffers collected), and registers it again
    /// when the plugin then asks for another period. A host without the timer extension, or
    /// that refuses a period (once, in the log), leaves the plugin without `tick`; the buffers
    /// are then collected on the host's main-thread callbacks and at the next `publish`.
    fn ensure_timer(&self) {
        let Some(timer) = &self.host_timer else {
            return;
        };
        let wanted = self.program.borrow().timer_ms();
        let plan = self.timer.borrow().plan(wanted);
        // The period of the timer a replacement takes down, to put it back if the host refuses
        // the new one: the plugin keeps the timer it had.
        let mut had = None;
        let ms = match plan {
            TimerPlan::Nothing => return,
            TimerPlan::Register(ms) => ms,
            TimerPlan::Replace(old, ms) => {
                had = self.timer.borrow().registered.map(|(_, p)| p);
                let _ = timer.unregister_timer(&self.host, old);
                self.timer.borrow_mut().registered = None;
                ms
            }
        };
        match timer.register_timer(&self.host, ms) {
            Ok(id) => self.timer.borrow_mut().registered = Some((id, ms)),
            Err(e) => {
                self.timer.borrow_mut().refused = Some(ms);
                let kept = had.and_then(|old_ms| {
                    let id = timer.register_timer(&self.host, old_ms).ok()?;
                    self.timer.borrow_mut().registered = Some((id, old_ms));
                    Some(old_ms)
                });
                let what = match (kept, had) {
                    (Some(old_ms), _) => format!("the timer of {old_ms} ms stays"),
                    (None, Some(_)) => "the old timer could not be registered again either".into(),
                    (None, None) => "the plugin's tick will not run".into(),
                };
                self.log(
                    LogSeverity::Warning,
                    &format!("no timer of {ms} ms ({e}): {what}"),
                );
            }
        }
    }
}

impl Drop for Main<'_> {
    fn drop(&mut self) {
        let registered = self.timer.borrow_mut().registered.take();
        if let (Some(timer), Some((id, _))) = (&self.host_timer, registered) {
            let _ = timer.unregister_timer(&self.host, id);
        }
    }
}

/// The host's timer: the plugin's `tick`, and the buffers the audio side gave back are freed.
impl PluginTimerImpl for Main<'_> {
    fn on_timer(&self, timer_id: TimerId) {
        if self.timer.borrow().registered.map(|(id, _)| id) != Some(timer_id) {
            return;
        }
        let ticked = self.program.borrow_mut().tick();
        if let Err(e) = ticked
            && !self.tick_failure_logged.replace(true)
        {
            self.log(
                LogSeverity::PluginMisbehaving,
                &format!("{e} (further failures of tick are not logged until the plugin is activated again)"),
            );
        }
        self.program.borrow().collect();
        self.pump_program();
    }
}

impl Shared<'_> {
    fn table_name(&self) -> &str {
        "colibri-clap"
    }
}

impl<'a> PluginMainThread<'a, Shared<'a>> for Main<'a> {
    fn on_main_thread(&self) {
        if let Some(fault) = self.shared.fault.take() {
            // SAFETY: the address of the linked record, which lives as long as the library.
            let view = unsafe { ObjectView::from_ptr(self.shared.object as *const u8) }.ok();
            self.log(
                LogSeverity::PluginMisbehaving,
                &describe_fault(view.as_ref(), &fault),
            );
        }
        if self.shared.bad_buffers.take() {
            self.log(
                LogSeverity::PluginMisbehaving,
                "the host gave audio buffers the plugin cannot use (no 32-bit data, or over 64 channels): its output is silent",
            );
        }
        self.program.borrow().collect();
        self.pump_program();
    }
}

impl PluginAudioPortsImpl for Main<'_> {
    fn count(&self, is_input: bool) -> u32 {
        if is_input && self.shared.sidechain {
            2
        } else {
            1
        }
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut AudioPortInfoWriter) {
        let info = match (index, is_input) {
            (0, true) => AudioPortInfo {
                id: ClapId::new(0),
                name: b"Main In",
                channel_count: 2,
                flags: AudioPortFlags::IS_MAIN,
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: None,
            },
            (0, false) => AudioPortInfo {
                id: ClapId::new(0),
                name: b"Main Out",
                channel_count: 2,
                flags: AudioPortFlags::IS_MAIN,
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: None,
            },
            (1, true) if self.shared.sidechain => AudioPortInfo {
                id: ClapId::new(1),
                name: b"Sidechain",
                channel_count: 2,
                flags: AudioPortFlags::empty(),
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: None,
            },
            _ => return,
        };
        writer.set(&info);
    }
}

/// One note input port, in both dialects, CLAP preferred; no note output (note-end events and
/// MIDI out are phase 2). A plugin without `Ports.notes` declares none.
impl PluginNotePortsImpl for Main<'_> {
    fn count(&self, is_input: bool) -> u32 {
        u32::from(is_input && self.shared.notes)
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut NotePortInfoWriter) {
        if index == 0 && is_input && self.shared.notes {
            writer.set(&NotePortInfo {
                id: ClapId::new(0),
                name: b"Notes",
                supported_dialects: NoteDialects::CLAP | NoteDialects::MIDI,
                preferred_dialect: Some(NoteDialect::Clap),
            });
        }
    }
}

impl PluginLatencyImpl for Main<'_> {
    fn get(&self) -> u32 {
        let l = self.program.borrow_mut().latency();
        self.pump_program();
        l
    }
}

fn param_flags(flags: u32) -> ParamInfoFlags {
    let mut out = ParamInfoFlags::empty();
    if flags & params::AUTOMATABLE != 0 {
        out |= ParamInfoFlags::IS_AUTOMATABLE;
    }
    if flags & params::STEPPED != 0 {
        out |= ParamInfoFlags::IS_STEPPED;
    }
    if flags & params::HIDDEN != 0 {
        out |= ParamInfoFlags::IS_HIDDEN;
    }
    if flags & params::READONLY != 0 {
        out |= ParamInfoFlags::IS_READONLY;
    }
    out
}

impl PluginMainThreadParams for Main<'_> {
    fn count(&self) -> u32 {
        self.shared.table.len() as u32
    }

    fn get_info(&self, index: u32, writer: &mut ParamInfoWriter) {
        let Some(p) = self.shared.table.params.get(index as usize) else {
            return;
        };
        writer.set(&ParamInfo {
            id: ClapId::new(p.clap_id),
            flags: param_flags(p.flags),
            cookie: Default::default(),
            name: p.name.as_bytes(),
            module: p.module.as_bytes(),
            min_value: p.min,
            max_value: p.max,
            default_value: p.default,
        });
    }

    fn get_value(&self, param_id: ClapId) -> Option<f64> {
        let i = self.shared.table.index_of(param_id.get())?;
        self.shared.params.get(i)
    }

    fn value_to_text(
        &self,
        param_id: ClapId,
        value: f64,
        writer: &mut ParamDisplayWriter,
    ) -> std::fmt::Result {
        let Some(i) = self.shared.table.index_of(param_id.get()) else {
            return Err(std::fmt::Error);
        };
        let text = self.program.borrow_mut().value_to_text(i, value);
        self.pump_program();
        match text {
            Some(t) => writer.write_str(&t),
            None => write!(writer, "{value:.2}"),
        }
    }

    fn text_to_value(&self, param_id: ClapId, text: &CStr) -> Option<f64> {
        let i = self.shared.table.index_of(param_id.get())?;
        let v = self
            .program
            .borrow_mut()
            .text_to_value(i, text.to_str().ok()?);
        self.pump_program();
        v
    }

    fn flush(&self, input: &InputEvents, _output: &mut OutputEvents) {
        // The plugin is not active (the host calls this on the main thread only then): the
        // values are stored for the next activation and for the host to read.
        for e in input.iter() {
            if let Some(CoreEventSpace::ParamValue(p)) = e.as_core_event()
                && let Some(id) = p.param_id()
                && let Some(i) = self.shared.table.index_of(id.get())
            {
                self.shared.params.set(i, p.value());
            }
        }
    }
}

impl PluginStateImpl for Main<'_> {
    fn save(&self, output: &mut OutputStream) -> Result<(), PluginError> {
        let bytes = self.program.borrow_mut().save();
        self.pump_program();
        output.write_all(&bytes.map_err(failure)?)?;
        Ok(())
    }

    fn load(&self, input: &mut InputStream) -> Result<(), PluginError> {
        let mut data = Vec::new();
        input.read_to_end(&mut data)?;
        let result = self.program.borrow_mut().load(data);
        self.pump_program();
        result.map_err(failure)?;
        // The plugin changed values behind the host's back: it should read them again.
        if let Some(hp) = &self.host_params {
            hp.rescan(&self.host, ParamRescanFlags::VALUES);
        }
        Ok(())
    }
}

/// The plugin type clack drives; `S` says where the compiled code is.
pub struct ColibriPlugin<S>(PhantomData<fn() -> S>);

impl<S: ObjectSource> Plugin for ColibriPlugin<S> {
    type AudioProcessor<'a> = Proc<'a, S>;
    type Shared<'a> = Shared<'a>;
    type MainThread<'a> = Main<'a>;

    fn declare_extensions(builder: &mut PluginExtensions<Self>, _shared: Option<&Shared<'_>>) {
        builder
            .register::<PluginAudioPorts>()
            .register::<PluginNotePorts>()
            .register::<PluginParams>()
            .register::<PluginState>()
            .register::<PluginLatency>()
            .register::<PluginTail>()
            .register::<PluginTimer>();
        #[cfg(feature = "alloc-audit")]
        builder.register::<crate::audit::AllocAudit>();
    }
}

impl<S: ObjectSource> ColibriPlugin<S> {
    /// Builds the instance on the main thread: the Vm from the pack, the program's description,
    /// and the two halves clack wants.
    pub fn create<'a>(
        host_info: HostInfo<'a>,
        descriptor: &'a PluginDescriptor,
        pack: Arc<crate::entry::LoadedPack>,
    ) -> PluginInstance<'a> {
        PluginInstance::new_with_initializer::<Self, _>(
            host_info,
            descriptor,
            move |host: HostMainThreadHandle<'a>| {
                let vm = crate::program::vm_of_pack(&pack.pack).map_err(failure)?;
                let program = Program::new(vm, pack.program_bytes.clone()).map_err(failure)?;
                let shared = Shared {
                    host: HostSharedHandle::from(host),
                    table: Arc::new(program.table.clone()),
                    params: program.params.clone(),
                    fault: FaultCell::default(),
                    bad_buffers: BadBuffers::new(),
                    sidechain: program.sidechain,
                    notes: program.notes,
                    object: S::object() as usize,
                };
                Ok((shared, move |shared: &'a Shared<'a>| {
                    let host_params = host.get_extension::<HostParams>();
                    let host_log = host.get_extension::<HostLog>();
                    let host_timer = host.get_extension::<HostTimer>();
                    let main = Main {
                        host,
                        shared,
                        program: RefCell::new(program),
                        host_params,
                        host_log,
                        host_timer,
                        timer: RefCell::default(),
                        tick_failure_logged: Cell::new(false),
                    };
                    main.pump_program();
                    Ok(main)
                }))
            },
        )
    }
}

/// The audio processor: the instance compiled code runs on, and the activation of its graph.
pub struct Proc<'a, S> {
    shared: &'a Shared<'a>,
    inst: Box<Instance>,
    activation: Option<Activation>,
    tail: TailLength,
    _s: PhantomData<fn() -> S>,
}

// SAFETY: the activation's graph is touched only by the compiled code that this processor runs
// (one thread at a time), and is taken back on the main thread in `deactivate`.
unsafe impl<S> Send for Proc<'_, S> {}

impl<'a, S: ObjectSource> PluginAudioProcessor<'a, Shared<'a>, Main<'a>> for Proc<'a, S> {
    fn activate(
        _host: HostAudioProcessorHandle<'a>,
        main: &Main<'a>,
        shared: &'a Shared<'a>,
        cfg: PluginAudioConfiguration,
    ) -> Result<Self, PluginError> {
        if !(cfg.sample_rate.is_finite() && cfg.sample_rate > 0.0) {
            return Err(failure("the sample rate is not a positive number"));
        }
        let cfg = ActivateCfg {
            sample_rate: cfg.sample_rate,
            min_frames: cfg.min_frames_count,
            max_frames: cfg.max_frames_count,
            in_channels: 2,
            out_channels: 2,
        };
        // The ports are declared with 2 channels; a block of the compiled code has at most
        // `MAX_CHANNELS` per port and is never given a truncated one.
        if cfg.in_channels as usize > MAX_CHANNELS || cfg.out_channels as usize > MAX_CHANNELS {
            return Err(failure(format!(
                "the plugin's ports have more than {MAX_CHANNELS} channels"
            )));
        }
        shared.bad_buffers.reset();
        main.tick_failure_logged.set(false);
        let mut program = main.program.borrow_mut();
        // SAFETY: `S::object()` is the address of the linked record.
        let (inst, activation) = unsafe { program.activate(&cfg, S::object()) }.map_err(failure)?;
        let tail = TailLength::from_raw(program.tail());
        drop(program);
        main.pump_program();
        Ok(Proc {
            shared,
            inst,
            activation: Some(activation),
            tail,
            _s: PhantomData,
        })
    }

    fn deactivate(mut self, main: &Main<'a>) {
        // A gesture still open now stays unended: the host takes no events outside `process`
        // and `flush`, and the next activation builds a new instance. Forget it explicitly.
        self.inst.forget_gestures();
        if let Some(activation) = self.activation.take() {
            main.program.borrow_mut().deactivate(activation);
        }
        // What the audio side gave back is freed now: nothing latches any more.
        main.program.borrow().collect();
        main.pump_program();
    }

    fn reset(&mut self) {
        // only a host reset ends the notes: `start_processing` also runs the reset, and a wake
        // from sleep keeps its voices (and so their ids). Armed here too, so the clear is audited.
        let _audit = crate::audit::Armed::new();
        self.inst.forget_note_ids();
        self.run_reset();
    }

    fn start_processing(&mut self) -> Result<(), PluginError> {
        // `reset` runs before the first `process` after every activation (and after every stop),
        // as well as on a host reset (`Processor.reset`'s promise).
        self.run_reset();
        Ok(())
    }

    fn stop_processing(&mut self) {}

    fn process(
        &mut self,
        process: Process,
        mut audio: Audio,
        events: Events,
    ) -> Result<ProcessStatus, PluginError> {
        let _audit = crate::audit::Armed::new();
        let _ftz = FlushDenormals::new();
        let frames = audio.frames_count();
        let (ins, outs) = audio.raw_buffers();
        let mut in_ptrs = [std::ptr::null::<f32>(); MAX_CHANNELS];
        let mut out_ptrs = [std::ptr::null_mut::<f32>(); MAX_CHANNELS];
        let mut side_ptrs = [std::ptr::null::<f32>(); MAX_CHANNELS];
        let n_in = channels(ins.first(), &mut in_ptrs, |p| p.cast_const());
        let n_out = channels(outs.first(), &mut out_ptrs, |p| p);
        let n_side = if self.shared.sidechain {
            channels(ins.get(1), &mut side_ptrs, |p| p.cast_const())
        } else {
            Some(0)
        };
        let (Some(n_in), Some(n_out), Some(n_side)) = (n_in, n_out, n_side) else {
            // Buffers the plugin cannot use: silence what can be silenced, say so on the main
            // thread, and do not run the code.
            if let Some(out) = outs.first_mut() {
                silence_port(out, frames);
            }
            if self.shared.bad_buffers.report() {
                self.shared.host.request_callback();
            }
            return Ok(ProcessStatus::Sleep);
        };
        let block = BlockIo {
            frames,
            inputs: &in_ptrs[..n_in],
            outputs: &out_ptrs[..n_out],
            sidechain: &side_ptrs[..n_side],
            constant_mask: ins.first().map_or(0, |b| b.constant_mask),
            transport: process.transport.map(transport_of),
        };
        let mut side = ClapSide {
            input: events.input,
            output: events.output,
            table: &self.shared.table,
        };
        // The only place a buffer slot is latched (design 8.4): once per host block, before the
        // compiled code of any of its parts, never inside it. The activation latches every slot
        // of the graph, the ones the processor made itself included (it holds their audio sides,
        // so no other copy of a handle can). A slot another thread is on is skipped: the next
        // block latches.
        if !self.inst.is_faulted()
            && let Some(a) = &self.activation
        {
            // SAFETY: this is the audio side of the activation (the host's `process` call), and
            // no compiled code runs on the graph now: it runs only inside `process_block` below.
            unsafe { a.latch_slots() };
        }
        let result = self.inst.process_block(&block, &mut side);
        let status = self.finish(result);
        if let Some(out) = outs.first_mut() {
            // Real audio is not constant; the silence of a fault is, in every channel.
            out.constant_mask = match status {
                ProcessStatus::Sleep if self.inst.is_faulted() => all_channels(n_out),
                _ => 0,
            };
        }
        Ok(status)
    }
}

/// A mask with one bit for each of `n` channels.
fn all_channels(n: usize) -> u64 {
    if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
}

/// Zeroes a port's channels, as far as the host gave them (any channel count).
fn silence_port(buf: &mut clap_sys::audio_buffer::clap_audio_buffer, frames: u32) {
    if !buf.data32.is_null() {
        for c in 0..buf.channel_count as usize {
            // SAFETY: `data32` holds `channel_count` channel pointers of `frames` samples each.
            unsafe {
                let ch = *buf.data32.add(c);
                if !ch.is_null() {
                    std::ptr::write_bytes(ch, 0, frames as usize);
                }
            }
        }
    }
    buf.constant_mask = u64::MAX;
}

impl<S> Proc<'_, S> {
    fn run_reset(&mut self) {
        let _audit = crate::audit::Armed::new();
        if let Err(f) = self.inst.reset() {
            self.fault(&f);
        }
    }

    /// Records the fault for the main thread, which logs it once, and asks for a callback. Both
    /// are allocation-free and take no lock.
    fn fault(&mut self, f: &colibri_rt_abi::Fault) {
        self.shared.fault.record(f);
        if let Some(a) = &mut self.activation {
            a.mark_faulted();
        }
        self.shared.host.request_callback();
    }

    /// The status the host is given. A fault is never an `Err`: clack logs an error of `process`
    /// through the host (it allocates a message, or prints, on the audio thread, on every block
    /// that faults). The outputs are already silent; `Sleep` says the plugin has nothing more to
    /// give until it is activated again (it is dead until then), which lets the host stop calling
    /// it, and the fault is reported on the main thread instead.
    fn finish(&mut self, result: BlockResult) -> ProcessStatus {
        match result {
            BlockResult::Done(s) => match s {
                Status::Continue => ProcessStatus::Continue,
                Status::ContinueIfNotQuiet => ProcessStatus::ContinueIfNotQuiet,
                Status::Tail => ProcessStatus::Tail,
                Status::Sleep => ProcessStatus::Sleep,
            },
            BlockResult::Fault(f) => {
                self.fault(&f);
                ProcessStatus::Sleep
            }
            BlockResult::AlreadyFaulted => ProcessStatus::Sleep,
        }
    }
}

/// The pointers of a port's channels; `None` for a port the plugin cannot use: more than
/// [`MAX_CHANNELS`] channels (never truncated) or channels with no 32-bit data (the plugin
/// declares 32-bit ports only).
fn channels<T: Copy>(
    buf: Option<&clap_sys::audio_buffer::clap_audio_buffer>,
    out: &mut [T; MAX_CHANNELS],
    cast: impl Fn(*mut f32) -> T,
) -> Option<usize> {
    let Some(b) = buf else {
        return Some(0);
    };
    let n = b.channel_count as usize;
    if n == 0 {
        return Some(0);
    }
    if n > MAX_CHANNELS || b.data32.is_null() {
        return None;
    }
    for (c, slot) in out.iter_mut().enumerate().take(n) {
        // SAFETY: `data32` holds `channel_count` channel pointers.
        *slot = cast(unsafe { *b.data32.add(c) });
    }
    Some(n)
}

fn transport_of(t: &clack_plugin::events::event_types::TransportEvent) -> Transport {
    use clack_plugin::events::event_types::TransportFlags as F;
    let mut flags = 0i64;
    let mut set = |on: bool, bit: i64| {
        if on {
            flags |= bit;
        }
    };
    set(t.flags.contains(F::IS_PLAYING), tf::PLAYING);
    set(t.flags.contains(F::HAS_TEMPO), tf::TEMPO);
    set(
        t.flags.contains(F::HAS_BEATS_TIMELINE),
        tf::BEAT_POSITION | tf::BAR_START,
    );
    set(t.flags.contains(F::HAS_TIME_SIGNATURE), tf::SIGNATURE);
    set(t.flags.contains(F::IS_RECORDING), tf::RECORDING);
    Transport {
        flags: flags as u32,
        tempo: t.tempo,
        beat_position: t.song_pos_beats.to_float(),
        bar_start: t.bar_start.to_float(),
        sig_num: u32::from(t.time_signature_numerator),
        sig_den: u32::from(t.time_signature_denominator),
    }
}

impl<S: ObjectSource> PluginAudioProcessorParams for Proc<'_, S> {
    fn flush(&mut self, input: &InputEvents, output: &mut OutputEvents) {
        let side = ClapSide {
            input,
            output,
            table: &self.shared.table,
        };
        self.inst.flush(&side);
    }
}

impl<S: ObjectSource> PluginTailImpl for Proc<'_, S> {
    fn get(&self) -> TailLength {
        self.tail
    }
}

/// The host's event lists as the wrapper sees them.
struct ClapSide<'a, 'b, 'c> {
    input: &'a InputEvents<'b>,
    output: &'a mut OutputEvents<'c>,
    table: &'a ParamTable,
}

impl HostSide for ClapSide<'_, '_, '_> {
    fn event_count(&self) -> u32 {
        self.input.len()
    }

    fn event(&self, i: u32) -> Option<Norm> {
        normalise(self.input.get(i)?, self.table)
    }

    fn push(&mut self, event: HostOut) {
        let id = |index: usize| ClapId::new(self.table.params[index].clap_id);
        // A host whose output list is full drops the event: nothing to do about it here. That
        // includes the end of a gesture (the wrapper's own, after a fault too): the host that
        // refuses it leaves a gesture open on its side, which is the host's fault, not a state
        // the plugin can repair.
        let _ =
            match event {
                HostOut::Value { time, index, value } => self.output.try_push(
                    ParamValueEvent::new(time, id(index), Pckn::match_all(), value),
                ),
                HostOut::Begin { time, index } => self
                    .output
                    .try_push(ParamGestureBeginEvent::new(time, id(index))),
                HostOut::End { time, index } => self
                    .output
                    .try_push(ParamGestureEndEvent::new(time, id(index))),
            };
    }
}

/// One CLAP event as the package's `Events` has it (real-time design 9.2): CLAP note events and
/// MIDI (whichever dialect the host chose) become the same kinds. A note choke is a note off
/// (velocity 0); a note on of velocity 0 in MIDI is a note off; a note on for any key (`-1`) is
/// no note and is dropped, but a note off or choke for any key or channel (which is what an "all
/// notes off" looks like) stays a `NOTE_OFF` with key or channel `-1` (see `events::note`). One
/// addressed by its note id alone keeps the id here and is resolved to its key and channel (or
/// dropped) by `events::NoteIds` when the block takes it; the pressure note expression is a
/// `PRESSURE` of its key. Events the package has no kind for (other expressions, SysEx, MIDI 2,
/// transport) are not passed on, and neither is a parameter event for a CLAP id the plugin does
/// not have.
fn normalise(e: &clack_plugin::events::UnknownEvent, table: &ParamTable) -> Option<Norm> {
    let time = e.header().time();
    match e.as_core_event()? {
        CoreEventSpace::NoteOn(n) => {
            let p = n.pckn();
            events::note(
                NOTE_ON,
                time,
                p.raw_key(),
                p.raw_channel(),
                p.raw_note_id(),
                n.velocity(),
            )
        }
        CoreEventSpace::NoteOff(n) => {
            let p = n.pckn();
            events::note(
                NOTE_OFF,
                time,
                p.raw_key(),
                p.raw_channel(),
                p.raw_note_id(),
                n.velocity(),
            )
        }
        CoreEventSpace::NoteChoke(n) => {
            let p = n.pckn();
            events::note(
                NOTE_OFF,
                time,
                p.raw_key(),
                p.raw_channel(),
                p.raw_note_id(),
                0.0,
            )
        }
        CoreEventSpace::NoteExpression(x) => {
            if x.expression_type() != Some(NoteExpressionType::Pressure) {
                return None;
            }
            let p = x.pckn();
            events::key_pressure(
                time,
                p.raw_key(),
                p.raw_channel(),
                p.raw_note_id(),
                x.value(),
            )
        }
        CoreEventSpace::Midi(m) => events::midi(time, m.data()),
        CoreEventSpace::ParamValue(p) => {
            let index = table.index_of(p.param_id()?.get())?;
            Some(Norm {
                kind: PARAM,
                time,
                id: index as i32,
                chan: 0,
                value: p.value(),
                note_id: -1,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap_sys::audio_buffer::clap_audio_buffer;

    fn buffer(channels: &mut [Vec<f32>], count: u32) -> (clap_audio_buffer, Vec<*mut f32>) {
        let mut ptrs: Vec<*mut f32> = channels.iter_mut().map(|c| c.as_mut_ptr()).collect();
        let buf = clap_audio_buffer {
            data32: if ptrs.is_empty() {
                std::ptr::null_mut()
            } else {
                ptrs.as_mut_ptr()
            },
            data64: std::ptr::null_mut(),
            channel_count: count,
            latency: 0,
            constant_mask: 0,
        };
        (buf, ptrs)
    }

    #[test]
    fn the_timer_is_registered_once_replaced_for_another_period_and_a_refusal_is_remembered() {
        let mut t = TimerState::default();
        assert_eq!(t.plan(None), TimerPlan::Nothing);
        assert_eq!(t.plan(Some(100)), TimerPlan::Register(100));
        t.registered = Some((TimerId(7), 100));
        assert_eq!(t.plan(Some(100)), TimerPlan::Nothing, "nothing to do");
        assert_eq!(
            t.plan(Some(20)),
            TimerPlan::Replace(TimerId(7), 20),
            "the plugin asked for another period after the default one"
        );
        // a host that refuses a period is not asked for it again at every pump
        let r = TimerState {
            refused: Some(100),
            ..Default::default()
        };
        assert_eq!(r.plan(Some(100)), TimerPlan::Nothing);
        assert_eq!(
            r.plan(Some(20)),
            TimerPlan::Register(20),
            "another period is a new ask"
        );
        // a refused replacement leaves the old timer registered and is not tried again
        let kept = TimerState {
            registered: Some((TimerId(7), 100)),
            refused: Some(20),
        };
        assert_eq!(kept.plan(Some(20)), TimerPlan::Nothing);
        assert_eq!(kept.plan(Some(50)), TimerPlan::Replace(TimerId(7), 50));
    }

    #[test]
    fn a_note_off_or_choke_for_any_key_or_channel_is_a_wildcard_note_off() {
        use clack_plugin::events::event_types::{NoteChokeEvent, NoteOffEvent, NoteOnEvent};
        use clack_plugin::events::{Match, Pckn};
        let table = ParamTable::from_lists(&[], &[]).unwrap();
        let off = |p: Pckn| {
            let e = NoteOffEvent::new(5, p, 0.5);
            normalise(e.as_unknown(), &table).map(|n| (n.kind, n.id, n.chan, n.value))
        };
        assert_eq!(
            off(Pckn::new(0u16, 2u16, 60u16, 1u32)),
            Some((2, 60, 2, 0.5))
        );
        assert_eq!(off(Pckn::match_all()), Some((2, -1, -1, 0.5)), "all notes");
        assert_eq!(
            off(Pckn::new(0u16, 3u16, Match::All, Match::All)),
            Some((2, -1, 3, 0.5)),
            "all the notes of channel 3"
        );
        assert_eq!(
            off(Pckn::new(0u16, Match::All, 61u16, Match::All)),
            Some((2, 61, -1, 0.5)),
            "key 61 on every channel"
        );
        let choke = NoteChokeEvent::new(9, Pckn::match_all());
        let n = normalise(choke.as_unknown(), &table).expect("a choke of everything");
        assert_eq!((n.kind, n.id, n.chan, n.value), (2, -1, -1, 0.0));
        // a note on is for one key
        let on = NoteOnEvent::new(1, Pckn::match_all(), 1.0);
        assert!(normalise(on.as_unknown(), &table).is_none());
    }

    #[test]
    fn a_port_the_plugin_cannot_use_is_refused_not_truncated() {
        let mut out = [std::ptr::null_mut::<f32>(); MAX_CHANNELS];
        let mut data = vec![vec![0.0f32; 4]; 2];
        let (stereo, _keep) = buffer(&mut data, 2);
        assert_eq!(channels(Some(&stereo), &mut out, |p| p), Some(2));
        assert_eq!(channels(None, &mut out, |p| p), Some(0));
        // more channels than a block can carry
        let (many, _keep) = buffer(&mut data, MAX_CHANNELS as u32 + 1);
        assert_eq!(channels(Some(&many), &mut out, |p| p), None);
        // channels but no 32-bit data
        let (none, _keep) = buffer(&mut [], 2);
        assert_eq!(channels(Some(&none), &mut out, |p| p), None);
        // exactly the most
        let mut full = vec![vec![0.0f32; 1]; MAX_CHANNELS];
        let (max, _keep) = buffer(&mut full, MAX_CHANNELS as u32);
        assert_eq!(channels(Some(&max), &mut out, |p| p), Some(MAX_CHANNELS));
    }

    #[test]
    fn silence_zeroes_every_channel_and_marks_the_port_constant() {
        let mut data = vec![vec![1.0f32; 4]; 3];
        let (mut buf, _keep) = buffer(&mut data, 3);
        silence_port(&mut buf, 4);
        assert_eq!(buf.constant_mask, u64::MAX);
        assert!(data.iter().all(|c| c.iter().all(|x| *x == 0.0)));
        assert_eq!(all_channels(2), 0b11);
        assert_eq!(all_channels(64), u64::MAX);
    }

    #[test]
    fn unusable_buffers_are_reported_once_for_an_activation() {
        let b = BadBuffers::new();
        assert!(!b.take(), "nothing to report yet");
        assert!(b.report(), "the first bad block asks for a callback");
        assert!(!b.report(), "the next ones do not");
        assert!(b.take(), "the main thread logs once");
        assert!(!b.report() && !b.take(), "and not again while it persists");
        b.reset();
        assert!(b.report() && b.take(), "a new activation reports again");
    }

    fn table() -> ParamTable {
        ParamTable::from_lists(
            &[0.0, 0.0, 1.0, 0.0, 0.0, 77.0],
            &["P".to_string(), String::new()],
        )
        .unwrap()
    }

    fn norm(e: &impl AsRef<clack_plugin::events::UnknownEvent>) -> Option<Norm> {
        normalise(e.as_ref(), &table())
    }

    #[test]
    fn clap_note_events_become_notes() {
        use clack_plugin::events::event_types::{NoteChokeEvent, NoteOffEvent, NoteOnEvent};
        let on = norm(&NoteOnEvent::new(
            5,
            Pckn::new(0u16, 2u16, 60u16, 7u32),
            0.5,
        ))
        .unwrap();
        assert_eq!(
            (on.kind, on.time, on.id, on.chan, on.value),
            (NOTE_ON, 5, 60, 2, 0.5)
        );
        assert_eq!(on.note_id, 7, "the note id travels to the host layer");
        let off = norm(&NoteOffEvent::new(
            6,
            Pckn::new(0u16, 2u16, 60u16, 7u32),
            0.25,
        ))
        .unwrap();
        assert_eq!((off.kind, off.id, off.value), (NOTE_OFF, 60, 0.25));
        let choke = norm(&NoteChokeEvent::new(7, Pckn::new(0u16, 2u16, 60u16, 7u32))).unwrap();
        assert_eq!((choke.kind, choke.id, choke.value), (NOTE_OFF, 60, 0.0));
        // a wildcard key is no note on, but a note off or choke of every note stays one
        assert_eq!(norm(&NoteOnEvent::new(0, Pckn::match_all(), 1.0)), None);
        let all = norm(&NoteChokeEvent::new(0, Pckn::match_all())).unwrap();
        assert_eq!((all.kind, all.id, all.chan), (NOTE_OFF, -1, -1));
        assert_eq!(all.note_id, -1);
        // the same off by its note id alone keeps the id, for the table to resolve
        let by_id = norm(&NoteOffEvent::new(
            0,
            Pckn::new(0u16, 0u16, clack_plugin::events::Match::All, 7u32),
            0.0,
        ))
        .unwrap();
        assert_eq!((by_id.id, by_id.chan, by_id.note_id), (-1, 0, 7));
    }

    #[test]
    fn midi_events_become_notes_controllers_bend_and_pressure() {
        use clack_plugin::events::event_types::MidiEvent;
        let m = |t, d| norm(&MidiEvent::new(t, 0, d));
        assert_eq!(m(1, [0x90, 64, 100]).unwrap().kind, NOTE_ON);
        assert_eq!(m(1, [0x90, 64, 0]).unwrap().kind, NOTE_OFF);
        assert_eq!(m(1, [0x80, 64, 0]).unwrap().kind, NOTE_OFF);
        assert_eq!(m(2, [0xB0, 74, 127]).unwrap().kind, events::CC);
        assert_eq!(m(3, [0xE0, 0, 127]).unwrap().kind, events::BEND);
        assert_eq!(m(3, [0xD0, 9, 0]).unwrap().kind, events::PRESSURE);
        assert_eq!(m(3, [0xA0, 60, 9]).unwrap().id, 60);
        assert_eq!(m(3, [0xC0, 1, 0]), None, "program change");
    }

    #[test]
    fn pressure_expressions_and_parameter_events() {
        use clack_plugin::events::event_types::{NoteExpressionEvent, ParamValueEvent};
        let p = Pckn::new(0u16, 1u16, 62u16, 0u32);
        let pr = norm(&NoteExpressionEvent::new(
            9,
            p,
            NoteExpressionType::Pressure,
            0.75,
        ))
        .unwrap();
        assert_eq!(
            (pr.kind, pr.time, pr.id, pr.chan, pr.value),
            (events::PRESSURE, 9, 62, 1, 0.75)
        );
        let by_id = norm(&NoteExpressionEvent::new(
            9,
            Pckn::new(0u16, 0u16, clack_plugin::events::Match::All, 7u32),
            NoteExpressionType::Pressure,
            0.5,
        ))
        .expect("addressed by its id alone");
        assert_eq!((by_id.id, by_id.chan, by_id.note_id), (-1, 0, 7));
        let vol = NoteExpressionEvent::new(9, p, NoteExpressionType::Volume, 0.75);
        assert_eq!(norm(&vol), None, "other expressions are not passed on");
        let v = norm(&ParamValueEvent::new(
            4,
            ClapId::new(77),
            Pckn::match_all(),
            0.5,
        ))
        .unwrap();
        assert_eq!((v.kind, v.id, v.value), (PARAM, 0, 0.5));
        let unknown = ParamValueEvent::new(4, ClapId::new(5), Pckn::match_all(), 0.5);
        assert_eq!(norm(&unknown), None, "an unknown parameter is dropped");
    }
}
