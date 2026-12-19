//! The binding to CLAP: the plugin type clack drives, its extensions, and the audio processor
//! that runs compiled code.
//!
//! Threads: the main-thread type owns the Vm (inside a `RefCell`: clack gives the extensions
//! `&self`); the shared type holds what both threads read (the parameter table and values, the
//! fault record); the processor owns the [`Instance`] and the activation of the graph it runs.

use std::cell::RefCell;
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
use clack_extensions::note_ports::{NotePortInfoWriter, PluginNotePorts, PluginNotePortsImpl};
use clack_extensions::params::{
    HostParams, ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, ParamRescanFlags,
    PluginAudioProcessorParams, PluginMainThreadParams, PluginParams,
};
use clack_extensions::state::{PluginState, PluginStateImpl};
use clack_extensions::tail::{PluginTail, PluginTailImpl, TailLength};
use clack_plugin::events::Pckn;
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

/// What both threads read.
pub struct Shared<'a> {
    host: HostSharedHandle<'a>,
    table: Arc<ParamTable>,
    params: ParamValues,
    fault: FaultCell,
    sidechain: bool,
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

impl PluginNotePortsImpl for Main<'_> {
    fn count(&self, _is_input: bool) -> u32 {
        0
    }

    fn get(&self, _index: u32, _is_input: bool, _writer: &mut NotePortInfoWriter) {}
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
            .register::<PluginTail>();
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
                    sidechain: program.sidechain,
                    object: S::object() as usize,
                };
                Ok((shared, move |shared: &'a Shared<'a>| {
                    let host_params = host.get_extension::<HostParams>();
                    let host_log = host.get_extension::<HostLog>();
                    let main = Main {
                        host,
                        shared,
                        program: RefCell::new(program),
                        host_params,
                        host_log,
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
    started: bool,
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
            started: false,
            _s: PhantomData,
        })
    }

    fn deactivate(mut self, main: &Main<'a>) {
        if let Some(activation) = self.activation.take() {
            if self.inst.is_faulted() {
                activation.restore_guards();
            }
            main.program.borrow_mut().deactivate(activation);
        }
        main.pump_program();
    }

    fn reset(&mut self) {
        self.run_reset();
    }

    fn start_processing(&mut self) -> Result<(), PluginError> {
        if self.started {
            self.run_reset();
        }
        self.started = true;
        Ok(())
    }

    fn stop_processing(&mut self) {}

    fn process(
        &mut self,
        process: Process,
        mut audio: Audio,
        events: Events,
    ) -> Result<ProcessStatus, PluginError> {
        let _ftz = FlushDenormals::new();
        let frames = audio.frames_count();
        let (ins, outs) = audio.raw_buffers();
        let mut in_ptrs = [std::ptr::null::<f32>(); MAX_CHANNELS];
        let mut out_ptrs = [std::ptr::null_mut::<f32>(); MAX_CHANNELS];
        let mut side_ptrs = [std::ptr::null::<f32>(); MAX_CHANNELS];
        let n_in = channels(ins.first(), &mut in_ptrs, |p| p.cast_const())?;
        let n_out = channels(outs.first(), &mut out_ptrs, |p| p)?;
        let n_side = if self.shared.sidechain {
            channels(ins.get(1), &mut side_ptrs, |p| p.cast_const())?
        } else {
            0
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
        let result = self.inst.process_block(&block, &mut side);
        self.finish(result)
    }
}

impl<S> Proc<'_, S> {
    fn run_reset(&mut self) {
        if let Err(f) = self.inst.reset() {
            self.fault(&f);
        }
    }

    fn fault(&mut self, f: &colibri_rt_abi::Fault) {
        self.shared.fault.record(f);
        if let Some(a) = &mut self.activation {
            a.mark_faulted();
        }
        self.shared.host.request_callback();
    }

    fn finish(&mut self, result: BlockResult) -> Result<ProcessStatus, PluginError> {
        match result {
            BlockResult::Done(s) => Ok(match s {
                Status::Continue => ProcessStatus::Continue,
                Status::ContinueIfNotQuiet => ProcessStatus::ContinueIfNotQuiet,
                Status::Tail => ProcessStatus::Tail,
                Status::Sleep => ProcessStatus::Sleep,
            }),
            BlockResult::Fault(f) => {
                self.fault(&f);
                Err(PluginError::Message("the audio code faulted"))
            }
            BlockResult::AlreadyFaulted => Err(PluginError::Message("the audio code faulted")),
        }
    }
}

/// The pointers of a port's channels (at most [`MAX_CHANNELS`]); a port with no 32-bit data is
/// an error, since the plugin declares 32-bit ports only.
fn channels<T: Copy>(
    buf: Option<&clap_sys::audio_buffer::clap_audio_buffer>,
    out: &mut [T; MAX_CHANNELS],
    cast: impl Fn(*mut f32) -> T,
) -> Result<usize, PluginError> {
    let Some(b) = buf else {
        return Ok(0);
    };
    let n = (b.channel_count as usize).min(MAX_CHANNELS);
    if n == 0 {
        return Ok(0);
    }
    if b.data32.is_null() {
        return Err(PluginError::Message("the host gave no 32-bit audio"));
    }
    for (c, slot) in out.iter_mut().enumerate().take(n) {
        // SAFETY: `data32` holds `channel_count` channel pointers.
        *slot = cast(unsafe { *b.data32.add(c) });
    }
    Ok(n)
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
        let e = self.input.get(i)?;
        let time = e.header().time();
        match e.as_core_event()? {
            CoreEventSpace::NoteOn(n) => {
                let p = n.pckn();
                events::note(NOTE_ON, time, p.raw_key(), p.raw_channel(), n.velocity())
            }
            CoreEventSpace::NoteOff(n) => {
                let p = n.pckn();
                events::note(NOTE_OFF, time, p.raw_key(), p.raw_channel(), n.velocity())
            }
            CoreEventSpace::NoteChoke(n) => {
                let p = n.pckn();
                events::note(NOTE_OFF, time, p.raw_key(), p.raw_channel(), 0.0)
            }
            CoreEventSpace::Midi(m) => events::midi(time, m.data()),
            CoreEventSpace::ParamValue(p) => {
                let index = self.table.index_of(p.param_id()?.get())?;
                Some(Norm {
                    kind: PARAM,
                    time,
                    id: index as i32,
                    chan: 0,
                    value: p.value(),
                })
            }
            _ => None,
        }
    }

    fn push(&mut self, event: HostOut) {
        let id = |index: usize| ClapId::new(self.table.params[index].clap_id);
        // A host whose output list is full drops the event: nothing to do about it here.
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
