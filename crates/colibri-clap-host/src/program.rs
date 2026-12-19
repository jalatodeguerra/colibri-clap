//! The main-thread side of one plugin instance: the Vm that holds the program, the calls into
//! it (descriptor, parameters, text, state), and the activation sequence that hands a processor
//! to compiled code (real-time design 9.2).
//!
//! One `Program` is one Vm; it lives and is used on the main thread only. The audio thread never
//! touches it: it gets an [`Instance`] and the root address of an activated graph.

use std::rc::Rc;

use colibri_clap_native::{Handoff, Link, LinkShared, ParamReader, ParamWriter};
use colibri_pack::Pack;
use colibri_rt_abi::object::{Entry as ObjEntry, ObjectView};
use colibri_rt_abi::rt::RtTableBuilder;
use colibri_rt_abi::{FAULT_ASSERT, FAULT_BOUNDS, FAULT_PANIC, Fault, fault_name};
use colibri_runtime::{Activation, Bytes, Entry, Fn, Handle, ParamValues, Vm, program_id};

use crate::instance::{Entries, Instance, ProcessFn, ResetFn, shim_of};
use crate::params::{Descriptor, ParamTable};

/// The roles of an object's entries (the compiler's numbers for `process` and `reset`).
pub const ROLE_PROCESS: u32 = 1;
pub const ROLE_RESET: u32 = 2;

/// What `activate` is given by the host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActivateCfg {
    pub sample_rate: f64,
    pub min_frames: u32,
    pub max_frames: u32,
    pub in_channels: u32,
    pub out_channels: u32,
}

/// What the plugin said through its link since the last call: log lines and a restart request.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Effects {
    pub log: Vec<String>,
    pub restart: bool,
}

/// `host_make`: sample rate, min and max frames, channels in and out, the link.
type MakeArgs = (f64, i64, i64, i64, i64, Handle<Link>);

struct Fns {
    text: Fn<(i64, f64), String>,
    parse: Fn<(i64, String), Option<f64>>,
    on_main: Fn<(Handle<Link>,), ()>,
    tick: Fn<(), ()>,
    latency: Fn<(), i64>,
    tail: Fn<(), i64>,
    sidechain: Fn<(), bool>,
    notes: Fn<(), bool>,
    split: Fn<(), i64>,
    save: Fn<(Handle<ParamReader>,), Bytes>,
    load: Fn<(Bytes, Handle<ParamWriter>), Result<(), String>>,
    make: Fn<MakeArgs, ()>,
}

/// The Vm of one plugin instance and what was read from it when it loaded.
pub struct Program {
    vm: Vm,
    f: Fns,
    link: Handle<Link>,
    shared: Rc<LinkShared>,
    program_bytes: Vec<u8>,
    pub descriptor: Descriptor,
    pub table: ParamTable,
    pub params: ParamValues,
    pub sidechain: bool,
    pub notes: bool,
    /// `Plugin.split_blocks_at_params`: 0 is off.
    pub min_chunk: u32,
}

fn err(what: &str, e: impl std::fmt::Display) -> String {
    format!("{what}: {e}")
}

/// A Vm with the standard library and the package's native module, with no program yet.
pub fn new_vm(cfg: colibri_runtime::BuildCfg) -> Result<Vm, String> {
    let mut vm = Vm::builder().thread_free().build_cfg(cfg).build();
    colibri_std::install(&mut vm).map_err(|e| err("installing the standard library", e))?;
    colibri_clap_native::__colibri_binding::register(&mut vm, "clap_native")
        .map_err(|e| err("registering the clap package's native module", e))?;
    Ok(vm)
}

/// The Vm of a pack that was linked into a plugin: loads its files and runs `main`.
pub fn vm_of_pack(pack: &Pack) -> Result<Vm, String> {
    let mut vm = new_vm(pack.cfg.clone())?;
    let (fs, start) = pack.file_system();
    match &start {
        colibri_pack::Start::File(file) => {
            vm.load_from(&fs, Entry::File(std::path::Path::new(file)))
        }
        colibri_pack::Start::Package(dir) => {
            vm.load_from(&fs, Entry::Package(std::path::Path::new(dir)))
        }
    }
    .map_err(|e| err("loading the plugin's program", e))?;
    vm.run_main()
        .map_err(|e| err("running the plugin's main", e))?;
    Ok(vm)
}

impl Program {
    /// Reads what the host needs from a Vm whose `main` has run: the descriptor and the
    /// parameters; makes the link and runs `Plugin.on_main`.
    pub fn new(mut vm: Vm, program_bytes: Vec<u8>) -> Result<Program, String> {
        macro_rules! f {
            ($name:literal) => {
                vm.get_fn(concat!("clap.", $name))
                    .map_err(|e| err(concat!("the clap package's ", $name), e))?
            };
        }
        let descriptor_fn: Fn<(), Vec<String>> = f!("host_descriptor");
        let numbers_fn: Fn<(), Vec<f64>> = f!("host_param_numbers");
        let names_fn: Fn<(), Vec<String>> = f!("host_param_names");
        let f = Fns {
            text: f!("host_param_text"),
            parse: f!("host_text_to_param"),
            on_main: f!("host_on_main"),
            tick: f!("host_tick"),
            latency: f!("host_latency"),
            tail: f!("host_tail"),
            sidechain: f!("host_sidechain"),
            notes: f!("host_notes"),
            split: f!("host_split_blocks_at_params"),
            save: f!("host_save"),
            load: f!("host_load"),
            make: f!("host_make"),
        };
        let call = |e: colibri_runtime::Error| e.to_string();
        let descriptor = Descriptor::from_list(&descriptor_fn.call(&mut vm, ()).map_err(call)?)?;
        let numbers = numbers_fn.call(&mut vm, ()).map_err(call)?;
        let names = names_fn.call(&mut vm, ()).map_err(call)?;
        let table = ParamTable::from_lists(&numbers, &names)?;
        let params = ParamValues::from_values(&table.defaults());
        let link = Link::new(params.clone());
        let shared = link.shared();
        let link = vm.insert(link);
        let sidechain = f.sidechain.call(&mut vm, ()).map_err(call)?;
        let notes = f.notes.call(&mut vm, ()).map_err(call)?;
        let split = f.split.call(&mut vm, ()).map_err(call)?;
        let min_chunk = u32::try_from(split.max(0)).unwrap_or(u32::MAX);
        let mut program = Program {
            vm,
            f,
            link,
            shared,
            program_bytes,
            descriptor,
            table,
            params,
            sidechain,
            notes,
            min_chunk,
        };
        let l = program.link;
        program
            .f
            .on_main
            .call(&mut program.vm, (l,))
            .map_err(|e| err("Plugin.on_main", e))?;
        Ok(program)
    }

    /// The period of the timer the plugin wants (`Link::start_timer`, or the default one for a
    /// plugin with buffer slots), if any.
    pub fn timer_ms(&self) -> Option<u32> {
        self.shared.timer_ms()
    }

    /// Frees the buffers the audio side gave back, in every slot of the link.
    pub fn collect(&self) {
        self.shared.collect();
    }

    /// What the plugin said through its link since the last call.
    pub fn take_effects(&self) -> Effects {
        Effects {
            log: self.shared.take_log(),
            restart: self.shared.take_restart(),
        }
    }

    /// `Plugin.param_text`: the text of a value, or `None` if the call failed.
    pub fn value_to_text(&mut self, index: usize, value: f64) -> Option<String> {
        let f = self.f.text;
        f.call(&mut self.vm, (index as i64, value)).ok()
    }

    /// `Plugin.text_to_param`.
    pub fn text_to_value(&mut self, index: usize, text: &str) -> Option<f64> {
        let f = self.f.parse;
        f.call(&mut self.vm, (index as i64, text.to_string()))
            .ok()
            .flatten()
    }

    /// `Plugin.tick`.
    pub fn tick(&mut self) -> Result<(), String> {
        let f = self.f.tick;
        f.call(&mut self.vm, ()).map_err(|e| err("Plugin.tick", e))
    }

    pub fn latency(&mut self) -> u32 {
        let f = self.f.latency;
        f.call(&mut self.vm, ())
            .map_or(0, |v| u32::try_from(v.max(0)).unwrap_or(u32::MAX))
    }

    /// `Plugin.tail`: frames, `None` for no tail, `Some(None)` is not used: a negative value is
    /// infinite and returned as `u32::MAX`.
    pub fn tail(&mut self) -> u32 {
        let f = self.f.tail;
        match f.call(&mut self.vm, ()) {
            Ok(v) if v < 0 => u32::MAX,
            Ok(v) => u32::try_from(v).unwrap_or(u32::MAX - 1),
            Err(_) => 0,
        }
    }

    /// `Plugin.save`: the bytes of the state.
    pub fn save(&mut self) -> Result<Vec<u8>, String> {
        let reader = self.vm.insert(ParamReader::new(self.params.clone()));
        let f = self.f.save;
        let out = f.call(&mut self.vm, (reader,));
        let _ = self.vm.remove(reader);
        out.map(|b| b.0).map_err(|e| err("Plugin.save", e))
    }

    /// `Plugin.load`: restores a state; an error leaves the parameters as the plugin left them.
    pub fn load(&mut self, data: Vec<u8>) -> Result<(), String> {
        let writer = self.vm.insert(ParamWriter::new(self.params.clone()));
        let f = self.f.load;
        let out = f.call(&mut self.vm, (Bytes(data), writer));
        let _ = self.vm.remove(writer);
        match out {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(message),
            Err(e) => Err(err("Plugin.load", e)),
        }
    }

    /// The activation sequence: builds the processor in the Vm, quiesces, hands the graph to the
    /// compiled code of `object` and builds the instance the audio thread runs.
    ///
    /// # Safety
    /// `object` is the address of the linked `colibri_object` record.
    pub unsafe fn activate(
        &mut self,
        cfg: &ActivateCfg,
        object: *const u8,
    ) -> Result<(Box<Instance>, Activation), String> {
        // SAFETY: the caller promises the record.
        let view = unsafe { ObjectView::from_ptr(object) }
            .map_err(|e| format!("the plugin's compiled code is damaged: {e}"))?;
        let l = self.link;
        let make = self.f.make;
        // What the constructor asks of the link is the processor's: its ring ends and slots.
        self.shared.begin_make();
        let made = make.call(
            &mut self.vm,
            (
                cfg.sample_rate,
                i64::from(cfg.min_frames),
                i64::from(cfg.max_frames),
                i64::from(cfg.in_channels),
                i64::from(cfg.out_channels),
                l,
            ),
        );
        let checked = self.shared.end_make();
        made.map_err(|e| err("the plugin's make", e))?;
        checked?;
        let Some(colibri_clap_native::Handoff(Some(root))) = self.vm.remove_state::<Handoff>()
        else {
            return Err("the plugin's make did not return a processor".to_string());
        };
        self.vm.quiesce().map_err(|e| err("quiescing the Vm", e))?;
        let id = program_id(&self.program_bytes).map_err(|e| err("the program id", e))?;
        let activation = self
            .vm
            .activate_object_with_shims(root, view.as_bytes(), &id, &|n| shim_of(n))
            .map_err(|e| format!("the processor cannot be handed to compiled code: {e}"))?;
        let built = build_instance(
            &view,
            &activation,
            self.params.clone(),
            cfg.sample_rate,
            self.min_chunk,
        );
        match built {
            Ok(mut instance) => {
                instance.set_latch(self.shared.audio_slots());
                Ok((instance, activation))
            }
            Err(message) => {
                self.vm.deactivate(activation);
                Err(message)
            }
        }
    }

    /// Takes the graph back.
    pub fn deactivate(&mut self, activation: Activation) {
        self.vm.deactivate(activation);
    }
}

/// The `process` and the `reset` of the class whose entries have `key` (the activation's
/// `entry_key`). A class with no `process` entry is an error: another class's `process` is never
/// taken in its place.
fn select_entries(view: &ObjectView<'_>, key: u64) -> Result<(ObjEntry, Option<ObjEntry>), String> {
    let process = view.entry(key, ROLE_PROCESS).ok_or_else(|| {
        format!("the compiled code has no `process` for the processor class that `make` returned (entry key {key})")
    })?;
    Ok((process, view.entry(key, ROLE_RESET)))
}

/// Selects the entries of the root's class and builds the table and the instance.
fn build_instance(
    view: &ObjectView<'_>,
    activation: &Activation,
    params: ParamValues,
    sample_rate: f64,
    min_chunk: u32,
) -> Result<Box<Instance>, String> {
    let root = activation
        .root_addr()
        .ok_or_else(|| "the activated graph has no root".to_string())?;
    // The entries of the class `make` returned: the object holds those of every class that
    // implements the interface, each under the class's key, and the activation says which key
    // is its root's.
    let key = activation.entry_key();
    let (process_entry, reset_entry) = select_entries(view, key)?;
    let code = |e: ObjEntry| -> Result<(usize, colibri_rt_abi::BudgetHint), String> {
        let f = view
            .function(e.fn_id)
            .ok_or_else(|| format!("the object has no function {}", e.fn_id))?;
        if f.code == 0 {
            return Err(format!(
                "the object is not linked: {} has no address",
                f.name
            ));
        }
        Ok((f.code as usize, e.budget))
    };
    let (process, process_budget) = code(process_entry)?;
    let reset = reset_entry.map(code).transpose()?;
    let mut table = RtTableBuilder::new();
    table.with_math().with_buffers();
    table
        .with_object_shims(view, &|n| shim_of(n))
        .map_err(|e| format!("the table of runtime functions: {e}"))?;
    let rt = table.finish();
    let entries = Entries {
        // SAFETY: the object's `process` is `extern "C" fn(io, root) -> i64` (design 3.6).
        process: unsafe { std::mem::transmute::<usize, ProcessFn>(process) },
        process_budget,
        reset: reset.map(|(a, b)| {
            // SAFETY: as above, `reset` returns nothing.
            (unsafe { std::mem::transmute::<usize, ResetFn>(a) }, b)
        }),
        root,
    };
    let consts = activation.const_entries().to_vec();
    Ok(Instance::new(
        entries,
        rt,
        consts,
        params,
        sample_rate,
        min_chunk,
    ))
}

/// A fault as a line for the log: the code, the function and the line, and what the code adds.
pub fn describe_fault(view: Option<&ObjectView<'_>>, f: &Fault) -> String {
    let mut text = format!("the audio code faulted: {}", fault_name(f.code));
    if let Some(v) = view {
        if let Some(func) = v.function(f.fn_id) {
            text.push_str(&format!(" in {}", func.name));
            if f.line > 0 {
                text.push_str(&format!(" at line {}", f.line));
            }
        }
        if (f.code == FAULT_PANIC || f.code == FAULT_ASSERT)
            && let Some(lit) = usize::try_from(f.aux).ok().and_then(|i| v.literal(i))
        {
            text.push_str(&format!(": {lit}"));
        }
    }
    if f.code == FAULT_BOUNDS {
        let (len, idx) = ((f.aux as u64) >> 32, f.aux as u32 as i32);
        text.push_str(&format!(" (index {idx}, length {len})"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fault_reads_as_a_line() {
        let f = Fault {
            code: FAULT_BOUNDS,
            fn_id: 0,
            line: 12,
            aux: (4 << 32) | 9,
        };
        assert_eq!(
            describe_fault(None, &f),
            "the audio code faulted: bounds (index 9, length 4)"
        );
    }

    /// An object record whose entries are those of two processor classes (keys 7 and 9): the
    /// first has only `process`, the second `process` and `reset`.
    fn two_classes() -> Vec<u8> {
        use colibri_rt_abi::BudgetHint;
        use colibri_rt_abi::hash::{BuildOptions, OPTIONS_LEN};
        use colibri_rt_abi::object::{BlobFn, BlobParts, build_blob, encode_shim_table};
        let fns: Vec<BlobFn> = (1..=4)
            .map(|fn_id| BlobFn {
                fn_id,
                name: format!("f{fn_id}"),
                lines: vec![],
                frame: 16,
            })
            .collect();
        let entry = |key, role, fn_id| ObjEntry {
            key,
            role,
            fn_id,
            budget: BudgetHint::UNLIMITED,
        };
        let entries = [
            entry(7, ROLE_PROCESS, 1),
            entry(9, ROLE_PROCESS, 2),
            entry(9, ROLE_RESET, 3),
        ];
        let options: [u8; OPTIONS_LEN] = BuildOptions {
            budget: false,
            vectorize: false,
            inline: 0,
            promote: false,
            tsan: false,
            rt_audit: false,
            runtime_stack: 0,
            policy: [0; 32],
        }
        .encode();
        build_blob(&BlobParts {
            layout_hash: 1,
            layout: b"x",
            program_hash: &[1; 32],
            entries: &entries,
            fns: &fns,
            stack_bound: 0,
            largest_frame: 16,
            options: &options,
            literals: &[],
            plan: &[],
            shims: &encode_shim_table(&[]).unwrap(),
        })
        .unwrap()
        .0
    }

    #[test]
    fn the_entries_are_those_of_the_class_make_returned() {
        let blob = two_classes();
        let view = ObjectView::parse(&blob).unwrap();
        let (p, r) = select_entries(&view, 9).unwrap();
        assert_eq!((p.fn_id, r.map(|e| e.fn_id)), (2, Some(3)));
        let (p, r) = select_entries(&view, 7).unwrap();
        assert_eq!((p.fn_id, r.map(|e| e.fn_id)), (1, None));
        let e = select_entries(&view, 8).unwrap_err();
        assert!(e.contains("entry key 8"), "{e}");
    }
}
