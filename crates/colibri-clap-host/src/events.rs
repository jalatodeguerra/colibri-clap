//! The input events as compiled code sees them: normalised (real-time design 9.2) and kept as
//! structure of arrays in the block.
//!
//! `clap.NOTE_ON` and the other kinds are the numbers below; the accessors of `Events` read them
//! back as `kind`, `time`, `id` (key, parameter or controller), `chan` and `value`.

/// `clap.NOTE_ON`.
pub const NOTE_ON: u8 = 1;
/// `clap.NOTE_OFF` (a note choke is one too).
pub const NOTE_OFF: u8 = 2;
/// `clap.PARAM`: `id` is the dense parameter index.
pub const PARAM: u8 = 3;
/// `clap.CC`.
pub const CC: u8 = 4;
/// `clap.BEND`.
pub const BEND: u8 = 5;
/// `clap.PRESSURE`.
pub const PRESSURE: u8 = 6;

/// The `id` of a `PRESSURE` event that is not for one key (MIDI channel pressure).
pub const ANY_KEY: i32 = -1;

/// A pressure of one key: a CLAP pressure note expression (`value` 0 to 1, clamped).
pub fn key_pressure(time: u32, key: i16, channel: i16, value: f64) -> Option<Norm> {
    if key < 0 {
        return None;
    }
    Some(Norm {
        kind: PRESSURE,
        time,
        id: i32::from(key),
        chan: i32::from(channel.max(0)),
        value: value.clamp(0.0, 1.0),
    })
}

/// One normalised event.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Norm {
    pub kind: u8,
    pub time: u32,
    pub id: i32,
    pub chan: i32,
    pub value: f64,
}

impl Norm {
    pub const EMPTY: Norm = Norm {
        kind: 0,
        time: 0,
        id: 0,
        chan: 0,
        value: 0.0,
    };
}

/// A note event of CLAP: `key` and `channel` are `-1` for "any" (a wildcard).
///
/// A `NOTE_ON` is for one key: a wildcard key is no note and is dropped, and a wildcard channel
/// is channel 0. A `NOTE_OFF` (which a note choke also becomes) may be for every note: its key
/// stays `-1` for "all the keys" and its channel stays `-1` for "all the channels", so that a
/// host's "all notes off" (or a note ended by its id alone) is not lost and does not leave a
/// voice sounding.
pub fn note(kind: u8, time: u32, key: i16, channel: i16, velocity: f64) -> Option<Norm> {
    if key < 0 && kind != NOTE_OFF {
        return None;
    }
    let wildcard = |v: i16| if v < 0 { -1 } else { i32::from(v) };
    Some(Norm {
        kind,
        time,
        id: wildcard(key),
        chan: if kind == NOTE_OFF {
            wildcard(channel)
        } else {
            i32::from(channel.max(0))
        },
        value: velocity.clamp(0.0, 1.0),
    })
}

/// A three-byte MIDI message: note on and off, controllers, pitch bend and channel pressure.
/// Everything else is not passed on.
pub fn midi(time: u32, data: [u8; 3]) -> Option<Norm> {
    let [status, d1, d2] = data;
    let chan = i32::from(status & 0x0F);
    let unit = |v: u8| f64::from(v & 0x7F) / 127.0;
    let (kind, id, value) = match status & 0xF0 {
        0x90 if d2 & 0x7F > 0 => (NOTE_ON, i32::from(d1 & 0x7F), unit(d2)),
        0x90 | 0x80 => (NOTE_OFF, i32::from(d1 & 0x7F), unit(d2)),
        0xB0 => (CC, i32::from(d1 & 0x7F), unit(d2)),
        0xE0 => {
            let raw = (i32::from(d2 & 0x7F) << 7) | i32::from(d1 & 0x7F);
            (BEND, 0, f64::from(raw - 8192) / 8192.0)
        }
        // Polyphonic key pressure: the id is the key. Channel pressure: every key (-1).
        0xA0 => (PRESSURE, i32::from(d1 & 0x7F), unit(d2)),
        0xD0 => (PRESSURE, ANY_KEY, unit(d1)),
        _ => return None,
    };
    Some(Norm {
        kind,
        time,
        id,
        chan,
        value,
    })
}

/// The arrays of the block's `EventBlock`, with room for `cap` events.
pub struct EventArrays {
    pub kind: Vec<u8>,
    pub time: Vec<u32>,
    pub id: Vec<i32>,
    pub chan: Vec<i32>,
    pub value: Vec<f64>,
}

impl EventArrays {
    pub fn new(cap: usize) -> EventArrays {
        EventArrays {
            kind: vec![0; cap],
            time: vec![0; cap],
            id: vec![0; cap],
            chan: vec![0; cap],
            value: vec![0.0; cap],
        }
    }

    pub fn cap(&self) -> usize {
        self.kind.len()
    }

    /// Stores `events` (at most the capacity) with their times counted from `start`.
    pub fn fill(&mut self, events: &[Norm], start: u32) {
        for (i, e) in events.iter().enumerate() {
            self.kind[i] = e.kind;
            self.time[i] = e.time - start;
            self.id[i] = e.id;
            self.chan[i] = e.chan;
            self.value[i] = e.value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_keep_key_channel_and_velocity() {
        let n = note(NOTE_ON, 7, 60, 3, 0.5).unwrap();
        assert_eq!(
            (n.kind, n.time, n.id, n.chan, n.value),
            (NOTE_ON, 7, 60, 3, 0.5)
        );
        assert_eq!(
            note(NOTE_ON, 0, -1, 0, 1.0),
            None,
            "a wildcard key is no note"
        );
        assert_eq!(
            note(NOTE_ON, 0, 5, -1, 2.0).unwrap().chan,
            0,
            "a note on for any channel is channel 0"
        );
        // a note off keeps its wildcards: all the keys, all the channels
        let all = note(NOTE_OFF, 3, -1, -1, 0.0).unwrap();
        assert_eq!(
            (all.kind, all.time, all.id, all.chan),
            (NOTE_OFF, 3, -1, -1)
        );
        let one_channel = note(NOTE_OFF, 0, -1, 2, 0.0).unwrap();
        assert_eq!((one_channel.id, one_channel.chan), (-1, 2));
        let one_key = note(NOTE_OFF, 0, 60, -1, 0.5).unwrap();
        assert_eq!((one_key.id, one_key.chan), (60, -1));
        assert_eq!(
            note(NOTE_OFF, 0, 5, 0, 2.0).unwrap().value,
            1.0,
            "velocity is clamped"
        );
    }

    #[test]
    fn midi_notes_controllers_bend_and_pressure() {
        let on = midi(1, [0x93, 64, 127]).unwrap();
        assert_eq!((on.kind, on.id, on.chan, on.value), (NOTE_ON, 64, 3, 1.0));
        let off0 = midi(1, [0x90, 64, 0]).unwrap();
        assert_eq!(off0.kind, NOTE_OFF, "note on with velocity 0 is a note off");
        let off = midi(1, [0x81, 40, 64]).unwrap();
        assert_eq!((off.kind, off.chan), (NOTE_OFF, 1));
        let cc = midi(2, [0xB0, 1, 127]).unwrap();
        assert_eq!((cc.kind, cc.id, cc.value), (CC, 1, 1.0));
        let centre = midi(0, [0xE0, 0, 64]).unwrap();
        assert_eq!((centre.kind, centre.value), (BEND, 0.0));
        let low = midi(0, [0xE0, 0, 0]).unwrap();
        assert_eq!(low.value, -1.0);
        let pr = midi(0, [0xD2, 127, 0]).unwrap();
        assert_eq!(
            (pr.kind, pr.id, pr.chan, pr.value),
            (PRESSURE, ANY_KEY, 2, 1.0)
        );
        let poly = midi(0, [0xA1, 61, 127]).unwrap();
        assert_eq!(
            (poly.kind, poly.id, poly.chan, poly.value),
            (PRESSURE, 61, 1, 1.0)
        );
        let k = key_pressure(4, 60, -1, 1.5).unwrap();
        assert_eq!((k.kind, k.id, k.chan, k.value), (PRESSURE, 60, 0, 1.0));
        assert_eq!(key_pressure(4, -1, 0, 0.5), None);
        assert_eq!(
            midi(0, [0xC0, 5, 0]),
            None,
            "program changes are not passed on"
        );
        assert_eq!(midi(0, [0xF8, 0, 0]), None);
    }

    #[test]
    fn fill_makes_times_relative_to_the_part() {
        let mut a = EventArrays::new(4);
        let e = |t| Norm {
            kind: NOTE_ON,
            time: t,
            id: 60,
            chan: 0,
            value: 1.0,
        };
        a.fill(&[e(10), e(12)], 10);
        assert_eq!(&a.time[..2], &[0, 2]);
        assert_eq!(a.cap(), 4);
    }
}
