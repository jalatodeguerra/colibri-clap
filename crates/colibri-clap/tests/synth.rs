//! Builds `examples/synth` into `synth.clap` with `colibri-clap build`, loads it the way a host
//! does and plays notes through the compiled code: the envelope, sample accuracy of notes and
//! parameter events, the MIDI dialect, voice stealing, and that the audio thread allocates
//! nothing. Needs Linux and `COLIBRI` (see `gain.rs`).

#![cfg(target_os = "linux")]

mod common;

use clack_extensions::note_ports::{
    NoteDialect, NoteDialects, NotePortInfoBuffer, PluginNotePorts,
};
use clack_extensions::params::PluginParams;
use common::{BLOCK, In, Options, instance, load, run_in, run_in_with};

const ID: &str = "dev.colibri.synth";
const DECAY: u32 = 0;
const WAVE: u32 = 1;
const LEVEL: u32 = 2;

fn synth_clap() -> Option<std::path::PathBuf> {
    common::built("synth")
}

fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0, |m, v| m.max(v.abs()))
}

#[test]
fn the_synth_declares_a_note_input_port_for_both_dialects() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let h = inst.plugin_handle();
    let ports = h.get_extension::<PluginNotePorts>().expect("note ports");
    assert_eq!(ports.count(&h, true), 1);
    assert_eq!(ports.count(&h, false), 0);
    let mut buf = NotePortInfoBuffer::new();
    let info = ports.get(&h, 0, true, &mut buf).expect("the port");
    assert_eq!(
        info.supported_dialects,
        NoteDialects::CLAP | NoteDialects::MIDI
    );
    assert_eq!(info.preferred_dialect, Some(NoteDialect::Clap));
    let params = h.get_extension::<PluginParams>().expect("params");
    assert_eq!(params.count(&h), 3);
}

#[test]
fn a_note_sounds_while_held_and_dies_away_after_the_release() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    // note on in block 2, off in block 20, a decay of 0.1 s: gone about 10 blocks later
    let r = run_in(&mut inst, 60, &|b| match b {
        0 => vec![In::Param(0, DECAY, 0.1)],
        2 => vec![In::NoteOn(0, 69, 1.0)],
        20 => vec![In::NoteOff(0, 69, 0.0)],
        _ => vec![],
    });
    let block = |b: usize| &r.out[b * BLOCK..(b + 1) * BLOCK];
    assert_eq!(peak(block(0)), 0.0, "silence before the note");
    assert_eq!(peak(block(1)), 0.0);
    assert!(
        peak(block(10)) > 0.1,
        "the note sounds: {}",
        peak(block(10))
    );
    assert!(peak(block(19)) > 0.1, "and holds");
    // 0.1 s = 4800 frames of release: past ten blocks it has gone
    for b in 32..60 {
        assert_eq!(peak(block(b)), 0.0, "block {b} is silent after the release");
    }
    assert!(peak(block(24)) < peak(block(19)), "the release falls");
    assert_eq!(r.allocs, 0, "the audio thread allocated");
    assert!(r.out.iter().all(|x| x.is_finite()));
}

#[test]
fn a_note_off_or_choke_for_every_note_releases_every_voice() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    for choke in [false, true] {
        let mut inst = instance(&entry, &id);
        let r = run_in(&mut inst, 50, &|b| match b {
            0 => vec![In::Param(0, DECAY, 0.1)],
            2 => vec![
                In::NoteOn(0, 60, 1.0),
                In::NoteOn(0, 64, 1.0),
                In::NoteOn(0, 67, 1.0),
            ],
            20 if choke => vec![In::NoteChokeAll(0)],
            20 => vec![In::NoteOffAll(0)],
            _ => vec![],
        });
        let block = |b: usize| &r.out[b * BLOCK..(b + 1) * BLOCK];
        assert!(peak(block(19)) > 0.1, "the chord holds (choke: {choke})");
        for b in 32..50 {
            assert_eq!(
                peak(block(b)),
                0.0,
                "block {b}: a voice is stuck (choke: {choke})"
            );
        }
    }
}

/// Two held notes (ids 1 and 2); an off or a choke by one id alone must release that note only.
/// The reference plays the other note alone, so once the released one has died away the outputs
/// are equal sample for sample.
#[test]
fn a_note_off_or_choke_with_only_a_note_id_releases_exactly_that_note() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    for (choke, ended) in [(false, 1u32), (true, 1), (false, 2), (true, 2)] {
        let kept = if ended == 1 { 2 } else { 1 };
        let key_of = |n: u32| if n == 1 { 60 } else { 67 };
        let mut inst = instance(&entry, &id);
        let two = run_in(&mut inst, 50, &|b| match b {
            0 => vec![In::Param(0, DECAY, 0.1)],
            2 => vec![In::NoteOnId(0, 60, 1, 1.0), In::NoteOnId(0, 67, 2, 1.0)],
            20 if choke => vec![In::NoteChokeId(0, ended)],
            20 => vec![In::NoteOffId(0, ended)],
            _ => vec![],
        });
        let mut inst = instance(&entry, &id);
        let alone = run_in(&mut inst, 50, &|b| match b {
            0 => vec![In::Param(0, DECAY, 0.1)],
            2 => vec![In::NoteOnId(0, key_of(kept) as u16, kept, 1.0)],
            _ => vec![],
        });
        let at = |r: &common::Run, b: usize| r.out[b * BLOCK..(b + 1) * BLOCK].to_vec();
        let why = format!("(choke: {choke}, ended note {ended})");
        assert!(
            peak(&at(&two, 19)) > peak(&at(&alone, 19)),
            "two notes sound {why}"
        );
        // 0.1 s of release is over by block 32: what is left is the held note, and it holds
        for b in 32..50 {
            assert!(peak(&at(&alone, b)) > 0.1, "the reference holds {why}");
            let (x, y) = (at(&two, b), at(&alone, b));
            assert!(
                x.iter().zip(&y).all(|(p, q)| (p - q).abs() < 1e-5),
                "block {b}: not only the other note is left {why}"
            );
        }
    }
}

/// An off by a note id nobody started, or one already ended, releases nothing (it is no
/// "all notes").
#[test]
fn a_note_off_by_an_unknown_or_spent_note_id_is_dropped() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    // a new note starts on key 60 (id 3) after the first one ended: the second off for id 1 is for
    // a spent id and must not cut it
    let script = |spent_off: bool| {
        move |b: usize| match b {
            0 => vec![In::Param(0, DECAY, 0.1)],
            2 => vec![In::NoteOnId(0, 60, 1, 1.0), In::NoteOnId(0, 67, 2, 1.0)],
            10 => vec![In::NoteOffId(0, 99)],
            20 => vec![In::NoteOffId(0, 1)],
            22 => vec![In::NoteOnId(0, 60, 3, 1.0)],
            25 if spent_off => vec![In::NoteOffId(0, 1)],
            _ => vec![],
        }
    };
    let r = run_in(&mut inst, 50, &script(true));
    let mut inst = instance(&entry, &id);
    let reference = run_in(&mut inst, 50, &script(false));
    let block = |b: usize| &r.out[b * BLOCK..(b + 1) * BLOCK];
    assert!(peak(block(19)) > 0.1, "an unknown id released nothing");
    for b in 32..50 {
        assert!(peak(block(b)) > 0.1, "block {b}: the notes still hold");
        let want = &reference.out[b * BLOCK..(b + 1) * BLOCK];
        assert!(
            block(b).iter().zip(want).all(|(p, q)| (p - q).abs() < 1e-5),
            "block {b}: the off for the spent id changed the sound (it cut note 3)"
        );
    }
}

/// A host that reuses one note id (0) for every note: an off with a key must release that key,
/// whatever other keys hold the same id.
#[test]
fn a_host_that_reuses_a_note_id_across_keys_hangs_no_note() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run_in(&mut inst, 50, &|b| match b {
        0 => vec![In::Param(0, DECAY, 0.05)],
        2 => vec![In::NoteOnId(0, 60, 0, 1.0), In::NoteOnId(0, 64, 0, 1.0)],
        20 => vec![In::NoteOff(0, 60, 0.0)],
        30 => vec![In::NoteOff(0, 64, 0.0)],
        _ => vec![],
    });
    let block = |b: usize| &r.out[b * BLOCK..(b + 1) * BLOCK];
    assert!(peak(block(10)) > 0.1, "the notes sound");
    assert!(peak(block(25)) > 0.1, "key 64 holds after key 60 ended");
    assert_eq!(peak(&r.out[45 * BLOCK..]), 0.0, "nothing hangs");
}

/// A host that stops and starts processing (a sleep and wake) does not end the voices: a note
/// that began with an id is still ended by an off with only that id.
#[test]
fn a_restart_of_processing_keeps_the_note_ids_of_the_held_notes() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run_in_with(
        &mut inst,
        50,
        &|b| match b {
            0 => vec![In::Param(0, DECAY, 0.05)],
            2 => vec![In::NoteOnId(0, 60, 7, 1.0)],
            20 => vec![In::NoteOffId(0, 7)],
            _ => vec![],
        },
        &Options {
            restarts: vec![10],
            ..Options::default()
        },
    );
    assert!(r.out[15 * BLOCK..16 * BLOCK].iter().any(|x| x.abs() > 0.1));
    assert_eq!(peak(&r.out[45 * BLOCK..]), 0.0, "the note was released");
}

#[test]
fn a_note_on_at_a_frame_is_silent_before_it_and_sounds_from_it() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    for k in [0u32, 1, 100, 333, 511] {
        let r = run_in(&mut inst, 3, &|b| {
            if b == 1 {
                vec![In::NoteOn(k, 60, 1.0)]
            } else {
                vec![]
            }
        });
        let at = BLOCK + k as usize;
        assert!(
            r.out[..at].iter().all(|x| *x == 0.0),
            "k={k}: silence before frame {at}"
        );
        assert!(r.out[at] != 0.0, "k={k}: sound from frame {at}");
        assert!(peak(&r.out[at..]) > 0.0);
        assert_eq!(r.allocs, 0);
    }
}

#[test]
fn a_parameter_event_at_a_frame_changes_the_value_from_that_frame() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let k = 200u32;
    // a held note; the level goes to 0 at frame k of block 5 and back to 1 at frame 50 of block 7
    let r = run_in(&mut inst, 10, &|b| match b {
        0 => vec![In::NoteOn(0, 57, 1.0)],
        5 => vec![In::Param(k, LEVEL, 0.0)],
        7 => vec![In::Param(50, LEVEL, 1.0)],
        _ => vec![],
    });
    let from = 5 * BLOCK + k as usize;
    let back = 7 * BLOCK + 50;
    assert!(
        peak(&r.out[from - BLOCK..from]) > 0.01,
        "sound before the change"
    );
    assert!(
        r.out[from - 1] != 0.0 || r.out[from - 2] != 0.0,
        "the value before the frame is the old one"
    );
    assert!(
        r.out[from..back].iter().all(|x| *x == 0.0),
        "level 0 from frame {from} to {back}"
    );
    assert!(peak(&r.out[back..back + 200]) > 0.01, "sound again after");
    assert_eq!(r.out[back - 1], 0.0);
    assert!(r.out[back..back + 20].iter().any(|x| *x != 0.0));
    assert_eq!(r.allocs, 0);
}

#[test]
fn the_wave_parameter_switches_from_sine_to_saw_at_its_frame() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run_in(&mut inst, 4, &|b| match b {
        0 => vec![In::NoteOn(0, 45, 1.0)],
        2 => vec![In::Param(100, WAVE, 1.0)],
        _ => vec![],
    });
    // a low note (110 Hz at 48 kHz: 436 frames a period): the sine is smooth, the saw jumps once
    // a period by a full swing
    let jump = |x: &[f32]| {
        x.windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max)
    };
    let before = &r.out[BLOCK..2 * BLOCK + 99];
    let after = &r.out[2 * BLOCK + 101..];
    assert!(jump(before) < 0.05, "sine steps: {}", jump(before));
    assert!(jump(after) > 0.2, "the saw jumps: {}", jump(after));
}

#[test]
fn midi_notes_and_velocity_zero_note_ons_play_and_release() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run_in(&mut inst, 40, &|b| match b {
        0 => vec![In::Param(0, DECAY, 0.05), In::Midi(10, [0x90, 64, 100])],
        10 => vec![In::Midi(0, [0x90, 64, 0])],
        _ => vec![],
    });
    let block = |b: usize| &r.out[b * BLOCK..(b + 1) * BLOCK];
    assert!(r.out[..10].iter().all(|x| *x == 0.0));
    assert!(peak(block(5)) > 0.05, "the MIDI note sounds");
    assert_eq!(
        peak(block(39)),
        0.0,
        "and the velocity-0 note on released it"
    );
    // note off through the other message
    let r = run_in(&mut inst, 40, &|b| match b {
        0 => vec![In::Param(0, DECAY, 0.05), In::Midi(0, [0x93, 64, 100])],
        10 => vec![In::Midi(0, [0x83, 64, 0])],
        _ => vec![],
    });
    assert_eq!(peak(&r.out[39 * BLOCK..]), 0.0);
}

#[test]
fn more_notes_than_voices_steal_and_nothing_hangs() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run_in(&mut inst, 30, &|b| match b {
        0 => vec![In::Param(0, DECAY, 0.05)],
        1 => (0..20u32)
            .map(|i| In::NoteOn(i * 3, 40 + i as u16, 0.8))
            .collect(),
        10 => (0..20u32)
            .map(|i| In::NoteOff(i, 40 + i as u16, 0.0))
            .collect(),
        _ => vec![],
    });
    assert!(peak(&r.out[5 * BLOCK..6 * BLOCK]) > 0.05);
    assert!(r.out.iter().all(|x| x.is_finite() && x.abs() < 8.0));
    assert_eq!(peak(&r.out[29 * BLOCK..]), 0.0, "every note released");
    assert_eq!(r.allocs, 0);
}

#[test]
fn a_host_reset_forgets_the_note_ids() {
    let Some(path) = synth_clap() else { return };
    let (entry, id) = load(&path, ID);
    let mut inst = instance(&entry, &id);
    let r = run_in_with(
        &mut inst,
        50,
        &|b| match b {
            0 => vec![In::Param(0, DECAY, 0.05)],
            2 => vec![In::NoteOnId(0, 60, 7, 1.0)],
            12 => vec![In::NoteOn(0, 60, 1.0)],
            20 => vec![In::NoteOffId(0, 7)],
            _ => vec![],
        },
        &Options {
            resets: vec![10],
            ..Options::default()
        },
    );
    assert!(
        peak(&r.out[45 * BLOCK..]) > 0.1,
        "the off for an id from before the reset cut the new note on key 60"
    );
}
