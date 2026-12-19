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
///
/// A key of `-1` with a `note_id` is a note addressed by its id alone: its key (and a channel of
/// `-1`) stay `-1` until [`NoteIds::resolve`] fills them from the note on, or drops it. With no
/// id, a key of `-1` is no note and is dropped.
pub fn key_pressure(time: u32, key: i16, channel: i16, note_id: i32, value: f64) -> Option<Norm> {
    let note_id = note_id.max(-1);
    if key < 0 && note_id < 0 {
        return None;
    }
    Some(Norm {
        kind: PRESSURE,
        time,
        id: if key < 0 { -1 } else { i32::from(key) },
        chan: if note_id >= 0 && channel < 0 {
            -1
        } else {
            i32::from(channel.max(0))
        },
        value: value.clamp(0.0, 1.0),
        note_id,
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
    /// The CLAP note id of a note event, `-1` for none (a wildcard, MIDI, or any other kind). It
    /// is not part of the block's `EventBlock`: the host layer resolves it (see [`NoteIds`]).
    pub note_id: i32,
}

impl Norm {
    pub const EMPTY: Norm = Norm {
        kind: 0,
        time: 0,
        id: 0,
        chan: 0,
        value: 0.0,
        note_id: -1,
    };
}

/// A note event of CLAP: `key` and `channel` are `-1` for "any" (a wildcard).
///
/// A `NOTE_ON` is for one key: a wildcard key is no note and is dropped, and a wildcard channel
/// is channel 0. A `NOTE_OFF` (which a note choke also becomes) may be for every note: its key
/// stays `-1` for "all the keys" and its channel stays `-1` for "all the channels", so that a
/// host's "all notes off" is not lost and does not leave a voice sounding. A note off that has a
/// `note_id` and no key is a note ended by its id alone: [`NoteIds`] turns it into one for the
/// key and channel of its note on, before it reaches compiled code.
pub fn note(
    kind: u8,
    time: u32,
    key: i16,
    channel: i16,
    note_id: i32,
    velocity: f64,
) -> Option<Norm> {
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
        note_id: note_id.max(-1),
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
        note_id: -1,
    })
}

/// How many note ids [`NoteIds`] remembers at once.
pub const NOTE_ID_CAP: usize = 256;

#[derive(Clone, Copy)]
struct IdSlot {
    /// The CLAP note id; `-1` is a free slot.
    id: i32,
    key: i32,
    chan: i32,
    /// When the note on arrived (a count): the smallest is the oldest.
    seq: u64,
}

const FREE: IdSlot = IdSlot {
    id: -1,
    key: 0,
    chan: 0,
    seq: 0,
};

/// The note ids of the notes that sound: entries (note id, key, channel), filled from the note ons.
///
/// The `EventBlock` has no note-id column, and a CLAP host may end a note by its id alone (key and
/// channel `-1`). A note off or choke like that is rewritten here to the key and channel of its
/// note on. CLAP matches an event to a note on every field it names, with `-1` as a wildcard, and
/// so does this table:
/// - A **note on** adds an entry keyed by (id, key, channel). A host may reuse an id on several
///   keys (many send id 0 for every note): each key gets its own entry, and only an exact repeat
///   of all three updates its entry in place.
/// - A **note off or choke with a key** is never dropped and passes as the host gave it: a `-1`
///   channel stays "that key on every channel" (CLAP matches on every field), since one id on one
///   key may sound on several channels. Then every entry on that key and channel is forgotten.
/// - A **note off or choke with no key but an id** is resolved to the newest entry with that id
///   (and that channel, if it names one). It is dropped only when no entry matches (an id this
///   plugin never heard begin, or one already ended): it must not become "every note". Only a true
///   wildcard (id and key `-1`) stays "all notes".
/// - A **pressure** note expression is resolved to the newest entry with its id (and key and
///   channel, where given), takes that entry's channel for a `-1` (it is for one voice), and does
///   not end the note or forget an entry.
///
/// Limits, all of them by design:
/// - Two notes on the same key and channel with different ids cannot be told apart by compiled
///   code: an off becomes one for that key and channel, so **an id-only off releases every voice
///   on that key**, and every table entry on it goes with it.
/// - An id-only off for an id that several keys share releases only the newest of them; the
///   others need an off with their key (a host that reuses an id sends one).
/// - A choke is an off with velocity 0; it is handled like any off.
/// - No `NOTE_END` is sent to the host when a note ends.
/// - The port index of a note event is ignored.
///
/// The table has a fixed capacity ([`NOTE_ID_CAP`]), allocated once with the instance at
/// activate; the audio thread never allocates. **When it is full, a new note on overwrites the
/// oldest entry** (the longest-held note): a later id-only off for *that* note is then dropped
/// and its voice is released only by an off with a key, an "all notes" off or the plugin's own
/// envelope, so the note can hang until an all-notes off. This needs more than [`NOTE_ID_CAP`]
/// notes with ids held at once.
pub struct NoteIds {
    slots: Box<[IdSlot]>,
    clock: u64,
}

impl Default for NoteIds {
    fn default() -> Self {
        NoteIds::new()
    }
}

impl NoteIds {
    pub fn new() -> NoteIds {
        NoteIds {
            slots: vec![FREE; NOTE_ID_CAP].into_boxed_slice(),
            clock: 0,
        }
    }

    /// Forgets every note (a host reset: the voices are gone).
    pub fn clear(&mut self) {
        self.slots.fill(FREE);
    }

    /// How many ids are remembered.
    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.id >= 0).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Notes one event: remembers a note on's id, and fills the key and channel of a note off,
    /// choke or pressure from the note on that its id names (see [`NoteIds`] for the rule). `None`
    /// drops the event: one with an id and no key that no entry matches. Events of every other
    /// kind, and notes with no id, pass unchanged. Allocation-free.
    pub fn resolve(&mut self, mut e: Norm) -> Option<Norm> {
        match e.kind {
            NOTE_ON => {
                if e.note_id >= 0 {
                    self.insert(e.note_id, e.id, e.chan);
                }
                Some(e)
            }
            PRESSURE | NOTE_OFF if e.note_id >= 0 => {
                match self.find(e.note_id, e.id, e.chan) {
                    Some(i) => {
                        let (key, chan) = (self.slots[i].key, self.slots[i].chan);
                        // only an event with no key is narrowed to its note's channel: a keyed
                        // one with channel -1 means that key on every channel (CLAP matches on
                        // every field, -1 is any), which may be more than one note with this id; a
                        // pressure is for one voice, so it takes its note's channel
                        if (e.id < 0 || e.kind == PRESSURE) && e.chan < 0 {
                            e.chan = chan;
                        }
                        e.id = key;
                    }
                    // an id with no key that matches no note is no note this plugin knows
                    None if e.id < 0 => return None,
                    None => {}
                }
                if e.kind == PRESSURE {
                    // by its id: the note stays; a pressure for any channel is channel 0
                    e.chan = e.chan.max(0);
                } else {
                    self.forget(e.id, e.chan);
                }
                Some(e)
            }
            NOTE_OFF => {
                self.forget(e.id, e.chan);
                Some(e)
            }
            _ => Some(e),
        }
    }

    /// An off ends the notes it names, by key and channel (`-1` is every one).
    fn forget(&mut self, key: i32, chan: i32) {
        for s in self.slots.iter_mut() {
            if s.id >= 0 && (key < 0 || s.key == key) && (chan < 0 || s.chan == chan) {
                *s = FREE;
            }
        }
    }

    fn insert(&mut self, id: i32, key: i32, chan: i32) {
        self.clock += 1;
        let seq = self.clock;
        // the same id, key and channel again is the same note: update it. Else a free slot. Else
        // the oldest.
        let mut pick = 0;
        let mut rank = (2u8, u64::MAX);
        for (i, s) in self.slots.iter().enumerate() {
            let r = if s.id == id && s.key == key && s.chan == chan {
                (0, 0)
            } else if s.id < 0 {
                (1, 0)
            } else {
                (2, s.seq)
            };
            if r < rank {
                rank = r;
                pick = i;
            }
        }
        self.slots[pick] = IdSlot { id, key, chan, seq };
    }

    /// The newest entry with this id whose key and channel match (`-1` matches any).
    fn find(&self, id: i32, key: i32, chan: i32) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (i, s) in self.slots.iter().enumerate() {
            if s.id == id
                && (key < 0 || s.key == key)
                && (chan < 0 || s.chan == chan)
                && best.is_none_or(|b| s.seq > self.slots[b].seq)
            {
                best = Some(i);
            }
        }
        best
    }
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
        let n = note(NOTE_ON, 7, 60, 3, -1, 0.5).unwrap();
        assert_eq!(
            (n.kind, n.time, n.id, n.chan, n.value),
            (NOTE_ON, 7, 60, 3, 0.5)
        );
        assert_eq!(
            note(NOTE_ON, 0, -1, 0, -1, 1.0),
            None,
            "a wildcard key is no note"
        );
        assert_eq!(
            note(NOTE_ON, 0, 5, -1, -1, 2.0).unwrap().chan,
            0,
            "a note on for any channel is channel 0"
        );
        // a note off keeps its wildcards: all the keys, all the channels
        let all = note(NOTE_OFF, 3, -1, -1, -1, 0.0).unwrap();
        assert_eq!(
            (all.kind, all.time, all.id, all.chan),
            (NOTE_OFF, 3, -1, -1)
        );
        let one_channel = note(NOTE_OFF, 0, -1, 2, -1, 0.0).unwrap();
        assert_eq!((one_channel.id, one_channel.chan), (-1, 2));
        let one_key = note(NOTE_OFF, 0, 60, -1, -1, 0.5).unwrap();
        assert_eq!((one_key.id, one_key.chan), (60, -1));
        assert_eq!(
            note(NOTE_OFF, 0, 5, 0, -1, 2.0).unwrap().value,
            1.0,
            "velocity is clamped"
        );
    }

    fn on(id: i32, key: i16, chan: i16) -> Norm {
        note(NOTE_ON, 0, key, chan, id, 1.0).unwrap()
    }

    fn off(id: i32, key: i16, chan: i16) -> Norm {
        note(NOTE_OFF, 0, key, chan, id, 0.0).unwrap()
    }

    #[test]
    fn an_id_only_off_becomes_the_key_and_channel_of_its_note_on() {
        let mut t = NoteIds::new();
        t.resolve(on(10, 60, 1));
        t.resolve(on(11, 64, 2));
        let r = t.resolve(off(11, -1, -1)).expect("known");
        assert_eq!((r.kind, r.id, r.chan, r.note_id), (NOTE_OFF, 64, 2, 11));
        assert_eq!(t.len(), 1, "its entry went");
        assert_eq!(t.resolve(off(11, -1, -1)), None, "ended already: dropped");
        assert_eq!(t.resolve(off(99, -1, -1)), None, "unknown: dropped");
        assert_eq!(
            t.resolve(off(10, -1, 5)),
            None,
            "a channel that conflicts with the note on's: dropped"
        );
        assert_eq!(t.len(), 1, "and the note is still there");
        let r = t
            .resolve(off(10, 61, -1))
            .expect("a key that is given is never dropped");
        assert_eq!((r.id, r.chan), (61, -1), "and passes unchanged");
        assert_eq!(t.len(), 1, "the note on key 60 is still there");
        let r = t.resolve(off(10, 60, -1)).expect("key given: passed on");
        assert_eq!(
            (r.id, r.chan),
            (60, -1),
            "the key on every channel, as the host said"
        );
        assert!(t.is_empty());
        t.resolve(on(20, 62, 3));
        let r = t
            .resolve(off(20, -1, 3))
            .expect("channel given, key filled");
        assert_eq!((r.id, r.chan), (62, 3));
        assert_eq!(t.resolve(off(21, -1, 3)), None, "unknown id, no key");
    }

    #[test]
    fn an_off_forgets_every_entry_on_its_key_and_an_off_with_another_id_leaks_none() {
        let mut t = NoteIds::new();
        t.resolve(on(1, 60, 0));
        t.resolve(on(2, 60, 0));
        t.resolve(off(1, -1, -1));
        assert!(t.is_empty(), "the off released every voice on the key");
        t.resolve(on(3, 60, 0));
        assert_eq!(
            t.resolve(off(2, -1, -1)),
            None,
            "the id 2 is spent: it must not cut note 3"
        );
        assert_eq!(t.len(), 1);
        // an off with a key and an id that its note on did not have still forgets the entry
        t.resolve(off(77, 60, 0)).expect("a key is given");
        assert!(t.is_empty());
    }

    #[test]
    fn a_pressure_by_id_is_resolved_and_leaves_the_note() {
        let mut t = NoteIds::new();
        t.resolve(on(4, 62, 1));
        let p = key_pressure(5, -1, -1, 4, 0.5).expect("addressed by id");
        let r = t.resolve(p).expect("known");
        assert_eq!((r.kind, r.id, r.chan, r.value), (PRESSURE, 62, 1, 0.5));
        assert_eq!(t.len(), 1, "a pressure does not end the note");
        assert_eq!(t.resolve(key_pressure(5, -1, -1, 9, 0.5).unwrap()), None);
        let k = t.resolve(key_pressure(5, 61, -1, 4, 0.5).unwrap()).unwrap();
        assert_eq!(
            (k.id, k.chan),
            (61, 0),
            "a key that is given passes as it is"
        );
        assert_eq!(t.resolve(key_pressure(5, -1, 0, 4, 0.5).unwrap()), None);
        assert_eq!(key_pressure(5, -1, 0, -1, 0.5), None, "no key, no id");
    }

    #[test]
    fn a_true_wildcard_and_notes_with_a_key_pass_unchanged() {
        let mut t = NoteIds::new();
        t.resolve(on(1, 60, 0));
        t.resolve(on(2, 61, 0));
        let all = t.resolve(off(-1, -1, -1)).expect("all notes");
        assert_eq!((all.id, all.chan), (-1, -1));
        assert!(t.is_empty(), "every note ended");
        t.resolve(on(3, 62, 0));
        let k = t.resolve(off(3, 62, 0)).unwrap();
        assert_eq!(
            (k.id, k.chan),
            (62, 0),
            "an off with a key is not rewritten"
        );
        assert!(t.is_empty(), "but its id is forgotten");
        let m = midi(0, [0x90, 5, 0]).unwrap();
        assert_eq!(t.resolve(m), Some(m), "MIDI has no ids");
    }

    #[test]
    fn an_off_by_key_forgets_the_ids_it_covers() {
        let mut t = NoteIds::new();
        t.resolve(on(1, 60, 0));
        t.resolve(on(2, 60, 1));
        t.resolve(on(3, 61, 0));
        t.resolve(off(-1, 60, 0));
        assert_eq!(t.len(), 2, "key 60 on channel 0 went");
        t.resolve(off(-1, -1, 1));
        assert_eq!(t.len(), 1, "channel 1 went");
        assert_eq!(t.resolve(off(1, -1, -1)), None);
    }

    #[test]
    fn a_full_table_overwrites_the_oldest_and_a_repeated_id_updates_in_place() {
        let mut t = NoteIds::new();
        for id in 0..NOTE_ID_CAP as i32 {
            t.resolve(on(id, 40, 0));
        }
        assert_eq!(t.len(), NOTE_ID_CAP);
        t.resolve(on(1000, 41, 0));
        assert_eq!(t.len(), NOTE_ID_CAP);
        assert_eq!(
            t.resolve(off(0, -1, -1)),
            None,
            "the oldest was overwritten"
        );
        let r = t.resolve(off(1000, -1, -1)).expect("the new one is there");
        assert_eq!(r.id, 41);
        assert_eq!(t.resolve(off(1, -1, -1)).expect("still there").id, 40);
        // the same id, key and channel again: one entry; another key is another entry
        let mut t = NoteIds::new();
        t.resolve(on(5, 60, 0));
        t.resolve(on(5, 60, 0));
        assert_eq!(t.len(), 1);
        t.resolve(on(5, 62, 0));
        assert_eq!(t.len(), 2);
        assert_eq!(t.resolve(off(5, -1, -1)).unwrap().id, 62, "the newest");
    }

    #[test]
    fn a_reused_id_keeps_an_entry_per_key_and_each_keyed_off_releases_its_own() {
        let mut t = NoteIds::new();
        t.resolve(on(0, 60, 0));
        t.resolve(on(0, 64, 0));
        assert_eq!(t.len(), 2);
        let r = t.resolve(off(0, 60, -1)).expect("never dropped");
        assert_eq!((r.id, r.chan), (60, -1), "its own key, every channel");
        assert_eq!(t.len(), 1);
        let r = t.resolve(off(0, 64, -1)).expect("never dropped");
        assert_eq!((r.id, r.chan), (64, -1));
        assert!(t.is_empty());
        // a keyed off for any channel stays for any channel: one id on one key on two channels
        // is two notes, and the off is for both
        t.resolve(on(0, 60, 0));
        t.resolve(on(0, 60, 1));
        let r = t.resolve(off(0, 60, -1)).expect("never dropped");
        assert_eq!(
            (r.id, r.chan),
            (60, -1),
            "not narrowed to the newest note's channel"
        );
        assert!(t.is_empty());
        // an id-only off for an id that two keys share releases the newest only
        t.resolve(on(0, 60, 0));
        t.resolve(on(0, 64, 0));
        assert_eq!(t.resolve(off(0, -1, -1)).unwrap().id, 64);
        assert_eq!(t.len(), 1);
        assert_eq!(t.resolve(off(0, -1, -1)).unwrap().id, 60);
        assert!(t.is_empty());
        // a keyed pressure resolves on its key and does not forget it
        t.resolve(on(0, 60, 2));
        t.resolve(on(0, 64, 3));
        let p = t.resolve(key_pressure(0, 60, -1, 0, 0.5).unwrap()).unwrap();
        assert_eq!((p.id, p.chan), (60, 2));
        assert_eq!(t.len(), 2);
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
        let k = key_pressure(4, 60, -1, -1, 1.5).unwrap();
        assert_eq!((k.kind, k.id, k.chan, k.value), (PRESSURE, 60, 0, 1.0));
        assert_eq!(key_pressure(4, -1, 0, -1, 0.5), None);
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
            note_id: -1,
        };
        a.fill(&[e(10), e(12)], 10);
        assert_eq!(&a.time[..2], &[0, 2]);
        assert_eq!(a.cap(), 4);
    }
}
