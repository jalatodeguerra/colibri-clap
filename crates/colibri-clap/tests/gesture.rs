//! Builds `examples/gesture` and checks the parameter output of compiled code: values and
//! gestures reach the host with their frames, and a fault silences the plugin.

#![cfg(target_os = "linux")]

mod common;

use clack_host::prelude::ProcessStatus;
use common::{BLOCK, input, instance, load, run};

const ID: &str = "dev.colibri.gesture";

#[test]
fn a_parameter_change_is_answered_with_a_gesture_and_a_value() {
    let Some(path) = common::built("gesture") else {
        return;
    };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run(&mut inst, 3, &|b| {
        if b == 1 {
            vec![(5, 0, 0.25), (300, 0, 0.5)]
        } else {
            vec![]
        }
    });
    assert!(r.status.iter().all(|s| *s == ProcessStatus::Continue));
    assert!(r.events[0].is_empty() && r.events[2].is_empty());
    // begin, value, end for each change, in time order; Mirror is parameter 1. A gesture event
    // has the time of the latest event before it (the first begin has none: frame 0).
    assert_eq!(
        r.events[1],
        vec![
            (2, 0, 1, 0.0),
            (1, 5, 1, 0.5),
            (3, 5, 1, 0.0),
            (2, 5, 1, 0.0),
            (1, 300, 1, 1.0),
            (3, 300, 1, 0.0),
        ]
    );
    // audio passes through
    for i in 0..BLOCK {
        assert_eq!(r.out[BLOCK + i], input(1, i));
    }
    assert_eq!(r.allocs, 0, "the audio thread allocated");
}

#[test]
fn a_fault_in_the_audio_code_silences_the_plugin_and_reactivation_recovers() {
    let Some(path) = common::built("gesture") else {
        return;
    };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run(&mut inst, 4, &|b| {
        if b == 1 { vec![(10, 0, 0.987)] } else { vec![] }
    });
    // block 0 is fine, block 1 faults (a parameter index outside the table), and so does every
    // block after it, silent, until the plugin is activated again. A faulted block is a quiet
    // status with its output marked constant (silence), never `CLAP_PROCESS_ERROR`: clack logs
    // an error of `process` through the host, on the audio thread, on every block.
    use ProcessStatus::{Continue, Sleep};
    assert_eq!(r.status, vec![Continue, Sleep, Sleep, Sleep]);
    assert_eq!(r.masks, vec![0, 0b11, 0b11, 0b11]);
    assert_eq!(r.allocs, 0, "the fault path allocated on the audio thread");
    for i in 0..BLOCK {
        assert_eq!(r.out[i], input(0, i));
        assert_eq!(r.out[BLOCK + i], 0.0, "block 1 is silent");
        assert_eq!(r.out[3 * BLOCK + i], 0.0, "block 3 is silent");
    }
    assert!(r.events[2].is_empty());
    // a new activation runs again
    let r = run(&mut inst, 2, &|_| vec![]);
    assert_eq!(r.status, vec![ProcessStatus::Continue; 2]);
    assert_eq!(r.masks, vec![0, 0]);
    assert_eq!(r.out[7], input(0, 7));
    assert_eq!(r.allocs, 0);
}

#[test]
fn the_gesture_that_was_open_when_the_code_faulted_is_ended() {
    let Some(path) = common::built("gesture") else {
        return;
    };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    // The code begins the gesture, then faults: the host heard the begin and must hear the end,
    // at the last frame of the block.
    let r = run(&mut inst, 2, &|b| {
        if b == 0 { vec![(10, 0, 0.987)] } else { vec![] }
    });
    assert_eq!(r.status, vec![ProcessStatus::Sleep; 2]);
    assert_eq!(r.allocs, 0, "the fault path allocated on the audio thread");
    assert_eq!(
        r.events[0],
        vec![(2, 0, 1, 0.0), (3, (BLOCK - 1) as u32, 1, 0.0)]
    );
    assert!(r.events[1].is_empty());
}
