//! Builds `examples/stash`: a plugin whose `make` keeps copies of the processor's buffer slot and
//! of the processor's end of a ring (and a ring of its own) in module values, and whose `tick` (the main thread) uses
//! them. While the processor is active the core holds the slot's audio side and the host holds
//! the ring end, so each use must fail "in use" on the main thread and the audio must go on, with
//! no allocation. Needs Linux and `COLIBRI` (see `gain.rs`).

#![cfg(target_os = "linux")]

mod common;

use common::{BLOCK, instance_with_logs, load, run_with_main, tick};

const ID: &str = "dev.colibri.stash";

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-5
}

#[test]
fn the_main_thread_cannot_use_the_processors_slot_or_ring_end_while_it_is_active() {
    let Some(path) = common::built("stash") else {
        return;
    };
    let (entry, id) = load(&path, ID);
    let (mut inst, timers, logs) = instance_with_logs(&entry, &id);
    let timer = timers.0.lock().unwrap()[0].0;
    // one tick in each of five activations (the host logs a failing tick once per activation):
    // tick 1 `latch`es the stashed slot, tick 2 reads it, tick 3 pops the stashed ring end,
    // tick 4 pops and tick 5 pushes the ring the processor made itself (both ends are held)
    let wanted = [
        "audio side",
        "audio side",
        "consumer end",
        "consumer end",
        "producer end",
    ];
    for (k, what) in wanted.iter().enumerate() {
        let before = logs.0.lock().unwrap().len();
        let r = run_with_main(&mut inst, 6, &|_| vec![], true, &mut |inst, gate| {
            tick(inst, timer);
            for b in 0..6 {
                gate.allow(b + 1);
                gate.wait_done(b + 1);
            }
        });
        let lines = logs.0.lock().unwrap()[before..].to_vec();
        let failures: Vec<_> = lines.iter().filter(|l| l.contains("Plugin.tick")).collect();
        assert_eq!(failures.len(), 1, "activation {k}: {lines:?}");
        let f = failures[0];
        assert!(
            f.contains(what) && f.contains("in use"),
            "activation {k} wanted `{what}` and `in use`: {f}"
        );
        // a stashed use that had worked would show as `the stashed ...` from the asserts
        assert!(!f.contains("the stashed"), "activation {k}: {f}");
        // the audio went on: the table published (and the value sent) before the failure plays
        // from the first block it reaches, and nothing allocated
        let tick_no = (k + 1) as f32;
        for b in 1..6 {
            let at = b * BLOCK;
            assert!(
                near(r.out[at], 0.25),
                "activation {k}, block {b}: {}",
                r.out[at]
            );
            assert!(
                near(r.out_right[at], 0.01 * tick_no),
                "activation {k}, block {b}: {}",
                r.out_right[at]
            );
        }
        assert_eq!(r.allocs, 0, "activation {k}: the audio thread allocated");
    }
    // the holds went with the activations: tick 6, with nothing active, pushes to and pops from
    // the processor's own ring on the main thread, and then publishes a table of 0.5. A failing
    // tick is logged once per activation (and already was), so it is seen in a last activation:
    // the 0.5 table plays only if the push and the pop succeeded.
    tick(&mut inst, timer);
    let r = run_with_main(&mut inst, 3, &|_| vec![], true, &mut |_, gate| {
        for b in 0..3 {
            gate.allow(b + 1);
            gate.wait_done(b + 1);
        }
    });
    for b in 1..3 {
        assert!(
            near(r.out[b * BLOCK], 0.5),
            "block {b}: the table of tick 6 did not play: {}",
            r.out[b * BLOCK]
        );
    }
    let lines = logs.0.lock().unwrap().clone();
    assert!(
        !lines.iter().any(|l| l.contains("the stashed")),
        "a stashed handle was used: {lines:?}"
    );
}
