//! Builds `examples/wavetable` and tests what the main thread and the audio code share through
//! the link: a `BufferSlot` the main thread publishes into (the host latches it once per block),
//! a `Ring` of values, the timer that drives `tick`, and `split_blocks_at_params`. Needs Linux
//! and `COLIBRI` (see `gain.rs`).

#![cfg(target_os = "linux")]

mod common;

use common::{BLOCK, In, instance_with_timers, load, run_in, run_with_main, tick};

const ID: &str = "dev.colibri.wavetable";
const LEVEL: u32 = 0;

fn wavetable_clap() -> Option<std::path::PathBuf> {
    common::built("wavetable")
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-5
}

#[test]
fn the_plugin_asks_the_host_for_a_timer_and_a_tick_reaches_the_audio_thread() {
    let Some(path) = wavetable_clap() else { return };
    let (entry, id) = load(&path, ID);
    let (mut inst, timers) = instance_with_timers(&entry, &id);
    let registered = timers.0.lock().unwrap().clone();
    assert_eq!(registered.len(), 1, "one timer: {registered:?}");
    assert_eq!(registered[0].1, 20, "the period the plugin asked for");
    let timer = registered[0].0;
    // lockstep: a tick before block 3 (table 0.1, value 1) and two before block 6
    let r = run_with_main(&mut inst, 10, &|_| vec![], true, &mut |inst, gate| {
        for b in 0..10 {
            if b == 3 {
                tick(inst, timer);
            }
            if b == 6 {
                tick(inst, timer);
                tick(inst, timer);
            }
            gate.allow(b + 1);
            gate.wait_done(b + 1);
        }
    });
    let at = |v: &[f32], b: usize| v[b * BLOCK..(b + 1) * BLOCK].to_vec();
    for b in 0..10 {
        let (want_l, want_r) = match b {
            0..=2 => (0.0, 0.0),
            3..=5 => (0.1, 0.01),
            _ => (0.3, 0.03),
        };
        assert!(
            at(&r.out, b).iter().all(|x| near(*x, want_l)),
            "block {b}: left {} wanted {want_l}",
            r.out[b * BLOCK]
        );
        assert!(
            at(&r.out_right, b).iter().all(|x| near(*x, want_r)),
            "block {b}: right {} wanted {want_r}",
            r.out_right[b * BLOCK]
        );
    }
    assert_eq!(
        r.allocs, 0,
        "the audio thread allocated (latch, table, ring)"
    );
}

#[test]
fn a_parameter_event_cuts_the_block_and_the_new_value_holds_from_its_frame() {
    let Some(path) = wavetable_clap() else { return };
    let (entry, id) = load(&path, ID);
    let (mut inst, timers) = instance_with_timers(&entry, &id);
    let timer = timers.0.lock().unwrap()[0].0;
    let k = 100usize;
    let r = run_with_main(
        &mut inst,
        6,
        &|b| {
            if b == 4 {
                vec![In::Param(k as u32, LEVEL, 0.5)]
            } else {
                vec![]
            }
        },
        true,
        &mut |inst, gate| {
            tick(inst, timer); // the table 0.1, before the first block
            for b in 0..6 {
                gate.allow(b + 1);
                gate.wait_done(b + 1);
            }
        },
    );
    let base = 4 * BLOCK;
    for i in 0..BLOCK {
        let want = if i < k { 0.1 } else { 0.05 };
        assert!(
            near(r.out[base + i], want),
            "frame {i}: {} wanted {want}",
            r.out[base + i]
        );
    }
    assert!(near(r.out[5 * BLOCK], 0.05), "and it stays");
    assert_eq!(r.allocs, 0);
}

#[test]
fn events_closer_than_the_minimum_chunk_are_covered_by_one_part() {
    let Some(path) = wavetable_clap() else { return };
    let (entry, id) = load(&path, ID);
    let (mut inst, timers) = instance_with_timers(&entry, &id);
    let timer = timers.0.lock().unwrap()[0].0;
    // cuts at 100 (the first event far enough from the start) and at 150, not at 105 or 110
    let r = run_with_main(
        &mut inst,
        2,
        &|b| {
            if b == 1 {
                vec![
                    In::Param(100, LEVEL, 0.5),
                    In::Param(105, LEVEL, 0.25),
                    In::Param(110, LEVEL, 2.0),
                    In::Param(150, LEVEL, 0.75),
                ]
            } else {
                vec![]
            }
        },
        true,
        &mut |inst, gate| {
            tick(inst, timer);
            for b in 0..2 {
                gate.allow(b + 1);
                gate.wait_done(b + 1);
            }
        },
    );
    let v = |i: usize| r.out[BLOCK + i];
    assert!(near(v(99), 0.1) && near(v(0), 0.1));
    // the part from 100 reads the value at its start (0.5): the events at 105 and 110 are in
    // the part, which does not look at them
    assert!(near(v(100), 0.05) && near(v(149), 0.05), "{}", v(120));
    // the part from 150 starts with the last value before it (2.0 from frame 110 was stored when
    // the part before ended) ... and then 0.75 at frame 150
    assert!(near(v(150), 0.075) && near(v(BLOCK - 1), 0.075));
}

#[test]
fn a_main_thread_that_publishes_and_sends_while_the_audio_runs_never_breaks_the_audio() {
    let Some(path) = wavetable_clap() else { return };
    let (entry, id) = load(&path, ID);
    let (mut inst, timers) = instance_with_timers(&entry, &id);
    let timer = timers.0.lock().unwrap()[0].0;
    let ticks = 400u32;
    // free running: the main thread ticks as fast as it can, the audio thread processes blocks
    let r = run_with_main(&mut inst, 300, &|_| vec![], false, &mut |inst, gate| {
        for _ in 0..ticks {
            tick(inst, timer);
            std::thread::yield_now();
            if gate.done() >= 300 {
                break;
            }
        }
    });
    let mut last = 0.0f32;
    let mut last_r = 0.0f32;
    for b in 0..300 {
        let blk = &r.out[b * BLOCK..(b + 1) * BLOCK];
        // a table is installed between blocks: one value in the whole block, a multiple of 0.1
        assert!(blk.iter().all(|x| near(*x, blk[0])), "block {b} is torn");
        let k = (blk[0] / 0.1).round();
        assert!(near(blk[0], k * 0.1), "block {b}: {}", blk[0]);
        assert!(blk[0] + 1e-5 >= last, "the tables only get newer");
        last = blk[0];
        let rr = r.out_right[b * BLOCK];
        assert!(
            r.out_right[b * BLOCK..(b + 1) * BLOCK]
                .iter()
                .all(|x| *x == rr)
        );
        assert!(rr + 1e-6 >= last_r, "the ticks only get newer");
        last_r = rr;
    }
    assert_eq!(r.allocs, 0, "the audio thread allocated");
}

#[test]
fn a_second_activation_makes_the_processor_again_and_keeps_the_table() {
    let Some(path) = wavetable_clap() else { return };
    let (entry, id) = load(&path, ID);
    let (mut inst, timers) = instance_with_timers(&entry, &id);
    let timer = timers.0.lock().unwrap()[0].0;
    tick(&mut inst, timer);
    tick(&mut inst, timer);
    let first = run_in(&mut inst, 3, &|_| vec![]);
    assert!(near(first.out[0], 0.2), "{}", first.out[0]);
    // the activation walk runs again, with the ends of the rings and the slot asked for again
    tick(&mut inst, timer);
    let second = run_in(&mut inst, 3, &|_| vec![]);
    assert!(near(second.out[0], 0.3), "{}", second.out[0]);
    assert_eq!(second.allocs, 0);
}
