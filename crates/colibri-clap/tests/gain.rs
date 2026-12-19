//! Builds `examples/gain` into `gain.clap` with `colibri-clap build`, loads it the way a host
//! does (dlopen, the CLAP entry) and runs audio through the compiled code.
//!
//! Needs Linux and a `colibri` built with `--features aot`: its path in `COLIBRI`. Without it the
//! tests say so and pass (CI's Linux job sets it).

#![cfg(target_os = "linux")]

mod common;

use clack_extensions::params::{ParamInfoBuffer, PluginParams};
use clack_extensions::state::PluginState;
use clack_host::events::event_types::ParamValueEvent;
use clack_host::prelude::*;
use common::{BLOCK, input, instance, load, run};

const ID: &str = "dev.colibri.gain";

fn gain_clap() -> Option<std::path::PathBuf> {
    common::built("gain")
}

fn db(x: f64) -> f64 {
    10f64.powf(x / 20.0)
}

#[test]
fn the_plugin_describes_itself_and_its_parameter() {
    let Some(path) = gain_clap() else { return };
    let (entry, id) = load(&path, ID);
    let factory = entry.get_plugin_factory().expect("a factory");
    let d = factory.plugin_descriptor(0).expect("a descriptor");
    assert_eq!(d.id().unwrap().to_str().unwrap(), "dev.colibri.gain");
    assert_eq!(d.name().unwrap().to_str().unwrap(), "Colibri Gain");
    assert!(factory.plugin_descriptor(1).is_none());

    let mut inst = instance(&entry, &id);
    let h = inst.plugin_handle();
    let params = h.get_extension::<PluginParams>().expect("params");
    assert_eq!(params.count(&h), 1);
    let mut buf = ParamInfoBuffer::new();
    let info = params.get_info(&h, 0, &mut buf).expect("info");
    assert_eq!(info.name, b"Gain");
    assert_eq!(
        (info.min_value, info.max_value, info.default_value),
        (-60.0, 12.0, 0.0)
    );
    assert_eq!(params.get_value(&h, info.id), Some(0.0));
}

#[test]
fn audio_goes_through_the_compiled_code_at_unity_and_at_a_new_gain() {
    let Some(path) = gain_clap() else { return };
    let (entry, id) = load(&path, ID);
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
    let (entry, id) = load(&path, ID);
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
    let (entry, id) = load(&path, ID);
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
        let h = a.plugin_handle();
        let params = h.get_extension::<PluginParams>().unwrap();
        assert_eq!(params.get_value(&h, ClapId::new(0)), Some(-18.5));
    }
    let mut state = Vec::new();
    {
        let h = a.plugin_handle();
        h.get_extension::<PluginState>()
            .unwrap()
            .save(&h, &mut state)
            .unwrap();
    }
    assert_eq!(&state[..4], b"CLBS");
    let mut b = instance(&entry, &id);
    let h = b.plugin_handle();
    h.get_extension::<PluginState>()
        .unwrap()
        .load(&h, &mut &state[..])
        .unwrap();
    let params = h.get_extension::<PluginParams>().unwrap();
    assert_eq!(params.get_value(&h, ClapId::new(0)), Some(-18.5));
    // an empty state is refused
    let r = h
        .get_extension::<PluginState>()
        .unwrap()
        .load(&h, &mut &[][..]);
    assert!(r.is_err());
}
