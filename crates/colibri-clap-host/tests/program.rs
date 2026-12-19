//! The main-thread side of the gain example, run in the interpreter: what the host layer reads
//! from the program (descriptor, parameters, text, state). No compiled code is involved.

use std::path::Path;

use colibri_clap_host::program::{Program, new_vm};

fn gain() -> Program {
    let mut vm = new_vm(Default::default()).expect("a vm");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/gain");
    vm.load_package(&dir)
        .unwrap_or_else(|e| panic!("loading the gain example: {e}"));
    vm.run_main().expect("main");
    Program::new(vm, Vec::new()).expect("the program")
}

#[test]
fn the_descriptor_and_the_parameters_come_from_the_plugin() {
    let p = gain();
    assert_eq!(p.descriptor.id, "dev.colibri.gain");
    assert_eq!(p.descriptor.name, "Colibri Gain");
    assert!(p.descriptor.features.iter().any(|f| f == "audio-effect"));
    assert_eq!(p.table.len(), 1);
    let g = &p.table.params[0];
    assert_eq!(
        (g.name.as_str(), g.min, g.max, g.default),
        ("Gain", -60.0, 12.0, 0.0)
    );
    assert_eq!(p.params.get(0), Some(0.0));
    assert!(!p.sidechain);
}

#[test]
fn values_convert_to_text_and_back() {
    let mut p = gain();
    assert_eq!(p.value_to_text(0, -6.0).as_deref(), Some("-6.0 dB"));
    assert_eq!(p.text_to_value(0, "3.5 dB"), Some(3.5));
    assert_eq!(p.text_to_value(0, "-12"), Some(-12.0));
    assert_eq!(p.text_to_value(0, "loud"), None);
}

#[test]
fn state_round_trips_through_the_plugin() {
    let mut p = gain();
    p.params.set(0, -18.5);
    let bytes = p.save().expect("save");
    assert_eq!(&bytes[..4], b"CLBS");
    p.params.set(0, 0.0);
    p.load(bytes.clone()).expect("load");
    assert_eq!(p.params.get(0), Some(-18.5));
    // garbage is refused, and changes nothing
    assert!(p.load(vec![1, 2, 3]).is_err());
    assert_eq!(p.params.get(0), Some(-18.5));
    let mut other = bytes;
    other[4] = 99;
    assert!(p.load(other).is_err());
}

#[test]
fn the_plugin_has_no_latency_or_tail() {
    let mut p = gain();
    assert_eq!(p.latency(), 0);
    assert_eq!(p.tail(), 0);
    assert!(p.tick().is_ok());
    assert_eq!(p.take_effects(), Default::default());
}

fn example(name: &str) -> Program {
    let mut vm = new_vm(Default::default()).expect("a vm");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples")
        .join(name);
    vm.load_package(&dir)
        .unwrap_or_else(|e| panic!("loading the {name} example: {e}"));
    vm.run_main().expect("main");
    Program::new(vm, Vec::new()).expect("the program")
}

#[test]
fn the_synth_has_a_note_port_and_no_split_and_the_gain_neither() {
    let p = example("synth");
    assert_eq!(p.descriptor.id, "dev.colibri.synth");
    assert_eq!(p.table.len(), 3);
    assert!(p.notes);
    assert_eq!(p.min_chunk, 0);
    assert_eq!(p.timer_ms(), None);
    let g = gain();
    assert!(!g.notes);
    assert_eq!(g.min_chunk, 0);
}

#[test]
fn the_wavetable_asks_for_a_timer_splitting_and_makes_its_channels_on_main() {
    let mut p = example("wavetable");
    assert_eq!(p.min_chunk, 32);
    assert_eq!(p.timer_ms(), Some(20), "start_timer in on_main");
    // a tick publishes into the slot made in on_main; nothing is lost without a processor
    for _ in 0..30 {
        p.tick().expect("tick");
        p.collect();
    }
    assert_eq!(p.take_effects(), Default::default());
}
