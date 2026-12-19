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
    // destroying the instance unregisters the timer
    drop(inst);
    assert_eq!(
        timers.0.lock().unwrap().len(),
        0,
        "the timer is still registered after destroy"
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
    // the table is 0.1 and the processor reads the level once per part. Part 1 is frames 0..100
    // at the level before any event (1.0), part 2 is 100..150 at 0.5, and the events at 105 and
    // 110 (0.25, 2.0) lie inside it, which does not look at them: a cut at either would show as
    // 0.025 or 0.2 in the frames after it. Part 3 is 150.. at 0.75.
    for i in 0..100 {
        assert!(near(v(i), 0.1), "frame {i}: {} wanted 0.1", v(i));
    }
    for i in 100..150 {
        assert!(
            near(v(i), 0.05),
            "frame {i}: {} wanted 0.05 (one part from 100 to 150, no cut at 105 or 110)",
            v(i)
        );
    }
    for i in 150..BLOCK {
        assert!(near(v(i), 0.075), "frame {i}: {} wanted 0.075", v(i));
    }
}

#[test]
fn a_main_thread_that_publishes_and_sends_while_the_audio_runs_never_breaks_the_audio() {
    let Some(path) = wavetable_clap() else { return };
    let (entry, id) = load(&path, ID);
    let (mut inst, timers) = instance_with_timers(&entry, &id);
    let timer = timers.0.lock().unwrap()[0].0;
    // The audio thread runs `CHUNK` blocks at a time, all of them in one go (nothing paces it
    // inside a chunk), and the main thread ticks without a pause for as long as a chunk runs:
    // it publishes a table and sends a value at every tick, so they overlap with the audio
    // thread's latches and pops. Each chunk is ticked at least once after it was allowed.
    const CHUNK: usize = 100;
    const CHUNKS: usize = 24;
    const BLOCKS: usize = CHUNK * CHUNKS;
    let mut ticks = 0usize;
    // the ticks that began while the chunk's blocks were still being run: the ones that overlap
    // the audio thread's latches and pops
    let mut overlapped = 0usize;
    let r = run_with_main(&mut inst, BLOCKS, &|_| vec![], true, &mut |inst, gate| {
        tick(inst, timer); // a first table before the first block
        ticks += 1;
        for c in 1..=CHUNKS {
            gate.allow(c * CHUNK);
            loop {
                let in_flight = gate.done() < c * CHUNK;
                tick(inst, timer);
                ticks += 1;
                overlapped += usize::from(in_flight);
                if gate.done() >= c * CHUNK {
                    break;
                }
            }
        }
    });
    assert!(ticks > CHUNKS, "{ticks} ticks");
    assert!(
        overlapped > 0,
        "no tick ran while audio blocks were in flight: the test did not race anything ({ticks} ticks)"
    );
    let mut last = 0.0f32;
    let mut last_r = 0.0f32;
    let mut tables = std::collections::BTreeSet::new();
    for b in 0..BLOCKS {
        let blk = &r.out[b * BLOCK..(b + 1) * BLOCK];
        // a table is installed between blocks: one value in the whole block, a multiple of 0.1
        assert!(blk.iter().all(|x| near(*x, blk[0])), "block {b} is torn");
        let k = (blk[0] / 0.1).round();
        // an f32 holds a table of many ticks to about 1e-7 of its size
        assert!(
            (blk[0] - k * 0.1).abs() < 1e-5 + 4e-7 * blk[0].abs(),
            "block {b}: {}",
            blk[0]
        );
        assert!(blk[0] + 1e-5 >= last, "the tables only get newer");
        last = blk[0];
        tables.insert(k as u32);
        let rr = r.out_right[b * BLOCK];
        assert!(
            r.out_right[b * BLOCK..(b + 1) * BLOCK]
                .iter()
                .all(|x| *x == rr)
        );
        assert!(rr + 1e-6 >= last_r, "the ticks only get newer");
        last_r = rr;
    }
    // the audio thread saw tables change while it ran (there were more ticks than chunks, each
    // chunk was ticked after it was allowed, and a table published in a chunk is latched by a
    // later one at the latest)
    assert!(
        tables.len() >= 2,
        "one table in {BLOCKS} blocks: {tables:?}"
    );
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
