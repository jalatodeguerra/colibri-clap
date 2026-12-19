//! Builds `examples/probe` (two processor classes, and a `reset` the first block depends on) and
//! checks what the host layer owes the plugin: the entries of the class `make` returned are the
//! ones called, and `reset` runs before the first `process` after every activation and on a host
//! reset.

#![cfg(target_os = "linux")]

mod common;

use common::{BLOCK, Options, input, instance, load, run, run_with};

const ID: &str = "dev.colibri.probe";

fn probe() -> Option<std::path::PathBuf> {
    common::built("probe")
}

/// What the real processor outputs: `(2 * input + blocks) * armed`.
fn want(block: usize, i: usize, blocks_since_reset: f32) -> f32 {
    2.0 * input(block, i) + blocks_since_reset
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-5
}

#[test]
fn the_processor_make_returned_runs_and_not_the_other_class() {
    let Some(path) = probe() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run(&mut inst, 2, &|_| vec![]);
    // the decoy would give 100 * input
    for (i, y) in r.out[..BLOCK].iter().enumerate() {
        assert!(
            near(*y, want(0, i, 1.0)),
            "frame {i}: {y} vs {}",
            want(0, i, 1.0)
        );
    }
    assert_eq!(r.allocs, 0);
}

#[test]
fn reset_runs_before_the_first_block_of_every_activation() {
    let Some(path) = probe() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    // A processor that was not reset outputs silence (`armed` is 0).
    for round in 0..2 {
        let r = run(&mut inst, 3, &|_| vec![]);
        for b in 0..3 {
            let i = 5;
            assert!(
                near(r.out[b * BLOCK + i], want(b, i, (b + 1) as f32)),
                "activation {round}, block {b}: {}",
                r.out[b * BLOCK + i]
            );
        }
        assert_eq!(r.allocs, 0);
    }
}

#[test]
fn a_host_reset_runs_the_reset_again() {
    let Some(path) = probe() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run_with(
        &mut inst,
        5,
        &|_| vec![],
        &Options {
            resets: vec![3],
            ..Options::default()
        },
    );
    // blocks since the reset: 1, 2, 3, then the reset: 1, 2
    for (b, n) in [(0, 1.0), (1, 2.0), (2, 3.0), (3, 1.0), (4, 2.0)] {
        assert!(
            near(r.out[b * BLOCK + 9], want(b, 9, n)),
            "block {b}: {}",
            r.out[b * BLOCK + 9]
        );
    }
    assert_eq!(r.allocs, 0);
}
