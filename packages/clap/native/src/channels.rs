//! The rings and buffer slots a `Link` makes (real-time design 8.4 and its implementation notes).
//!
//! **Ring ends.** The core `Ring[T]` has no end-tagged types: compiled code takes no per-end
//! lock, so a plugin that pushes from the main thread *and* the audio thread would tear
//! elements, with nothing to stop it. The link therefore makes each side say which end it holds:
//! `link.ring_float(name, capacity, clap.PRODUCER)`. It records the claim of the main side (any
//! call outside the processor's constructor) and the claim of the audio side (calls made while
//! `make` runs, [`Channels::begin_make`] to [`Channels::end_make`]) and refuses a pair that is
//! not one producer and one consumer.
//!
//! **Handles.** Only the processor gets the core `Ring[T]` and `BufferSlot[T]`, and only inside
//! `make` ([`Channels::ring`], [`Channels::slot`]). The main side gets wrappers (`ProducerFloat`,
//! `ConsumerInt`, `SlotWriterF32`, ... in the crate root) that hold the same ring or slot and
//! offer only the operations of the end it claimed ([`Channels::main_ring`],
//! [`Channels::main_slot`]). The core's own checks keep a `latch` out of `@realtime` code but not
//! out of main-thread code, and compiled code takes no per-end lock: a `latch` or a `pop` run
//! by the main thread on a handle the processor also uses would race the audio thread (free the
//! buffer the compiled code reads, tear a ring's element). A wrapper cannot be stored in the
//! processor either: the activation walk refuses every host object.
//!
//! **Slots.** The link keeps every `BufferSlot` it made, to collect the buffers the audio side
//! gave back from the main thread's timer. It does not latch them for the audio side: the host
//! latches through the core's `Activation::latch_slots` (every slot of the activated graph,
//! whoever made it), and the activation holds the audio side of each slot for as long as it is
//! active, so a copy of a handle that the plugin kept outside the graph (a module global) cannot
//! `latch` or read it from the main thread: it fails "busy".
//!
//! **Holds.** The same goes for the ring ends the processor took: the host holds each of them
//! with `Ring::hold_end` for the life of the activation ([`Channels::hold_audio_ends`]), so a
//! `try_pop_or` or `try_push_from` of a stashed copy on the main thread fails "busy" too. A ring
//! the processor created itself (not through the link) has no main side at all, so both of its
//! ends are held ([`Channels::hold_activation_rings`]).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::Arc;

use colibri_runtime::{AtomicScalar, BufferSlot, Ring, RingBusy, RingEnd, RingEndHold, Sample};

/// `clap.PRODUCER`: the holder pushes.
pub const PRODUCER: i64 = 1;
/// `clap.CONSUMER`: the holder pops.
pub const CONSUMER: i64 = 2;

/// A period for the timer when the plugin made a buffer slot and asked for no timer.
pub const DEFAULT_COLLECT_MS: u32 = 100;

fn end_name(end: i64) -> &'static str {
    if end == PRODUCER {
        "producer"
    } else {
        "consumer"
    }
}

/// What the link does with a slot whatever its element type: the main thread's collect, and the
/// latch of a link that no activation holds (a `test_link`; a running plugin's slots are latched
/// through the core's `Activation::latch_slots`).
pub trait ErasedSlot: Send + Sync {
    /// The audio side, for a link with no activation: takes the newest published buffer. Busy
    /// (an activation holds the side) is not an error here, it does nothing.
    fn latch(&self);
    /// The main side: frees what the audio side gave back.
    fn collect(&self);
}

impl<T: Sample + Send + Sync> ErasedSlot for BufferSlot<T> {
    fn latch(&self) {
        let _ = BufferSlot::latch(self);
    }

    fn collect(&self) {
        let _ = BufferSlot::collect(self);
    }
}

/// Which side asked for a thing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Side {
    Main,
    Audio,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Main => "main-thread",
            Side::Audio => "processor",
        }
    }
}

struct RingEntry {
    /// The ring, of the kind `kind` names (a `Ring<T>` is made over it by `Ring::from_ring`).
    ring: Box<dyn Any>,
    kind: String,
    capacity: usize,
    main: Option<i64>,
    audio: Option<i64>,
    /// `Ring::hold_end` of the ring, whatever its element type.
    hold: Box<dyn Fn(RingEnd) -> Result<RingEndHold, RingBusy>>,
}

struct SlotEntry {
    slot: Box<dyn Any>,
    erased: Arc<dyn ErasedSlot>,
    kind: &'static str,
    main: bool,
    audio: bool,
}

/// The rings and slots of one link.
#[derive(Default)]
pub struct Channels {
    /// Sorted by name: the checks of the ends visit the rings in a fixed order, so the same
    /// plugin always reports the same ring first.
    rings: RefCell<BTreeMap<String, RingEntry>>,
    slots: RefCell<Vec<(String, SlotEntry)>>,
    in_make: Cell<bool>,
    /// The first slot asks the host for a timer so that what the audio side gives back is freed.
    wants_timer: Cell<bool>,
}

fn fail(message: String) -> ! {
    panic!("{message}")
}

impl Channels {
    fn side(&self) -> Side {
        if self.in_make.get() {
            Side::Audio
        } else {
            Side::Main
        }
    }

    pub(crate) fn begin_make(&self) {
        for e in self.rings.borrow_mut().values_mut() {
            e.audio = None;
        }
        for (_, e) in self.slots.borrow_mut().iter_mut() {
            e.audio = false;
        }
        self.in_make.set(true);
    }

    /// Ends the processor's constructor and checks what it took. A failed check forgets the
    /// processor's claims ([`Channels::abort_make`]), so that the main side can ask for its ends.
    pub(crate) fn end_make(&self) -> Result<(), String> {
        self.in_make.set(false);
        let checked = self.check_ends();
        if checked.is_err() {
            self.abort_make();
        }
        checked
    }

    fn check_ends(&self) -> Result<(), String> {
        for (name, e) in self.rings.borrow().iter() {
            if e.audio.is_some() && e.main.is_none() {
                return Err(format!(
                    "the ring `{name}` is used by the processor only: ask for its other end with `link.producer_*` or `link.consumer_*` in `on_main`"
                ));
            }
        }
        for (name, e) in self.slots.borrow().iter() {
            if e.audio && !e.main {
                return Err(format!(
                    "the buffer slot `{name}` is used by the processor only: ask for it with `link.slot_writer_*` in `on_main` too, to publish into it"
                ));
            }
        }
        Ok(())
    }

    /// The processor that asked for these ends will not be activated (its constructor failed, or
    /// a check did): forgets every claim of the audio side, ends the constructor's window.
    pub(crate) fn abort_make(&self) {
        self.in_make.set(false);
        for e in self.rings.borrow_mut().values_mut() {
            e.audio = None;
        }
        for (_, e) in self.slots.borrow_mut().iter_mut() {
            e.audio = false;
        }
    }

    /// Holds the processor's end of every ring it took, for the life of the guards (the host
    /// keeps them until the audio thread has stopped): the checked use of that end from any copy
    /// of the ring outside the graph fails "busy". The main side's end is not held: it is the
    /// main thread's.
    pub(crate) fn hold_audio_ends(&self) -> Result<Vec<RingEndHold>, String> {
        let mut holds = Vec::new();
        for (name, e) in self.rings.borrow().iter() {
            let Some(end) = e.audio else { continue };
            let which = if end == PRODUCER {
                RingEnd::Producer
            } else {
                RingEnd::Consumer
            };
            match (e.hold)(which) {
                Ok(h) => holds.push(h),
                Err(_) => {
                    return Err(format!(
                        "the {} end of the ring `{name}` cannot be held for the processor: it is held or in use already",
                        end_name(end)
                    ));
                }
            }
        }
        Ok(holds)
    }

    /// Holds the rings of an activation, for the life of the guards (the host keeps them until the
    /// audio thread has stopped): both ends of every ring the link did not make, then the
    /// processor's end of every ring it took through the link ([`Channels::hold_audio_ends`]).
    ///
    /// The rings the processor created itself (`Ring[T](capacity: n)` in `make`) are held at both
    /// ends: the host cannot know which end compiled code uses, and the main thread never
    /// legitimately holds a handle to such a ring. Compiled code takes no flag, so the
    /// processor's own use is unaffected; a stashed copy used from the main thread fails "busy".
    ///
    /// `count` is `Activation::ring_count` and `hold(index, end)` is `Activation::hold_ring_end`.
    /// The core hands out no identity for its rings, so the link's rings are recognised by
    /// probing: both ends of each ring the processor took through the link (and only those) are
    /// held for the duration of the call, and a ring of the activation whose two ends are then both
    /// busy is one of them (its audio end is held for good, its main end is the main thread's).
    /// Call it on the main thread, while no processor runs.
    ///
    /// # Errors
    ///
    /// A link ring end that is busy, a ring of the processor's own with one end busy, or more
    /// rings of the graph with both ends busy than the processor took through the link (something
    /// else holds them).
    pub(crate) fn hold_activation_rings(
        &self,
        count: usize,
        hold: &dyn Fn(usize, RingEnd) -> Option<Result<RingEndHold, RingBusy>>,
    ) -> Result<Vec<RingEndHold>, String> {
        let mut probe = Vec::new();
        let mut probed = 0usize;
        for (name, e) in self.rings.borrow().iter() {
            if e.audio.is_none() {
                continue;
            }
            probed += 1;
            for which in [RingEnd::Producer, RingEnd::Consumer] {
                match (e.hold)(which) {
                    Ok(h) => probe.push(h),
                    Err(_) => {
                        return Err(format!(
                            "an end of the ring `{name}` is held or in use already"
                        ));
                    }
                }
            }
        }
        let mut holds = Vec::new();
        let mut linked = 0usize;
        for index in 0..count {
            let producer = hold(index, RingEnd::Producer);
            let consumer = hold(index, RingEnd::Consumer);
            match (producer, consumer) {
                (Some(Ok(p)), Some(Ok(c))) => {
                    holds.push(p);
                    holds.push(c);
                }
                // a link ring: both its ends are the probe's
                (Some(Err(_)), Some(Err(_))) => linked += 1,
                _ => {
                    return Err(
                        "a ring the processor made is held or in use already (one end of it is)"
                            .to_string(),
                    );
                }
            }
        }
        if linked > probed {
            return Err(format!(
                "{} rings of the processor have both ends held or in use already, but it took only {probed} through the link",
                linked
            ));
        }
        drop(probe);
        holds.extend(self.hold_audio_ends()?);
        Ok(holds)
    }

    pub(crate) fn audio_slots(&self) -> Vec<Arc<dyn ErasedSlot>> {
        self.slots
            .borrow()
            .iter()
            .filter(|(_, e)| e.audio)
            .map(|(_, e)| Arc::clone(&e.erased))
            .collect()
    }

    pub(crate) fn collect(&self) {
        for (_, e) in self.slots.borrow().iter() {
            e.erased.collect();
        }
    }

    /// Whether a slot was made (the host then wants a timer to collect on).
    pub fn wants_timer(&self) -> bool {
        self.wants_timer.get()
    }

    /// `Link::ring_*`: the processor's end, inside `make` only.
    pub(crate) fn ring<T: AtomicScalar>(&self, name: &str, capacity: i64, end: i64) -> Ring<T> {
        if self.side() != Side::Audio {
            fail(format!(
                "ring `{name}`: `link.ring_*` gives the processor its end of a ring, in the processor's constructor; the main thread asks for its end with `link.producer_*` or `link.consumer_*`"
            ));
        }
        self.claim_ring(name, capacity, end)
    }

    /// `Link::producer_*` and `consumer_*`: the main side's end, outside `make`.
    pub(crate) fn main_ring<T: AtomicScalar>(
        &self,
        name: &str,
        capacity: i64,
        end: i64,
    ) -> Ring<T> {
        if self.side() != Side::Main {
            fail(format!(
                "ring `{name}`: `link.producer_*` and `link.consumer_*` are the main thread's ends (`on_main`, `tick`); the processor's constructor asks for its end with `link.ring_*`"
            ));
        }
        self.claim_ring(name, capacity, end)
    }

    fn claim_ring<T: AtomicScalar>(&self, name: &str, capacity: i64, end: i64) -> Ring<T> {
        if end != PRODUCER && end != CONSUMER {
            fail(format!(
                "ring `{name}`: the end is `clap.PRODUCER` or `clap.CONSUMER`, found {end}"
            ));
        }
        let side = self.side();
        let kind = T::desc().to_string();
        let mut rings = self.rings.borrow_mut();
        if !rings.contains_key(name) {
            let Ok(cap) = usize::try_from(capacity) else {
                fail(format!("ring `{name}`: the capacity {capacity} is no size"));
            };
            let ring = Ring::<T>::new(cap).unwrap_or_else(|e| fail(format!("ring `{name}`: {e}")));
            let for_hold = ring.clone();
            rings.insert(
                name.to_string(),
                RingEntry {
                    hold: Box::new(move |end| for_hold.hold_end(end)),
                    ring: Box::new(ring),
                    kind: kind.clone(),
                    capacity: cap,
                    main: None,
                    audio: None,
                },
            );
        }
        let e = rings.get_mut(name).expect("just made");
        if e.kind != kind {
            fail(format!(
                "ring `{name}` is a `Ring[{}]`, asked for as `Ring[{kind}]`",
                e.kind
            ));
        }
        if usize::try_from(capacity).ok() != Some(e.capacity) {
            fail(format!(
                "ring `{name}` has the capacity {}, asked for with {capacity}",
                e.capacity
            ));
        }
        let (mine, theirs) = match side {
            Side::Main => (&mut e.main, e.audio),
            Side::Audio => (&mut e.audio, e.main),
        };
        if let Some(held) = *mine
            && held != end
        {
            fail(format!(
                "ring `{name}`: the {} side holds the {} end already, it cannot take the {} end too",
                side.name(),
                end_name(held),
                end_name(end)
            ));
        }
        if theirs == Some(end) {
            let other = if side == Side::Main {
                Side::Audio
            } else {
                Side::Main
            };
            fail(format!(
                "ring `{name}`: the {} side holds the {} end already: a ring has one producer and one consumer, on different threads",
                other.name(),
                end_name(end)
            ));
        }
        *mine = Some(end);
        e.ring
            .downcast_ref::<Ring<T>>()
            .expect("the kind was checked")
            .clone()
    }

    /// `Link::slot_*`: the processor's slot, inside `make` only.
    pub(crate) fn slot<T: Sample + Send + Sync>(&self, name: &str) -> BufferSlot<T> {
        if self.side() != Side::Audio {
            fail(format!(
                "buffer slot `{name}`: `link.slot_*` gives the processor the slot, in the processor's constructor; the main thread publishes through `link.slot_writer_*`"
            ));
        }
        self.claim_slot(name)
    }

    /// `Link::slot_writer_*`: the main side's slot, outside `make`.
    pub(crate) fn main_slot<T: Sample + Send + Sync>(&self, name: &str) -> BufferSlot<T> {
        if self.side() != Side::Main {
            fail(format!(
                "buffer slot `{name}`: `link.slot_writer_*` is the main thread's (`on_main`, `tick`); the processor's constructor asks for the slot with `link.slot_*`"
            ));
        }
        self.claim_slot(name)
    }

    fn claim_slot<T: Sample + Send + Sync>(&self, name: &str) -> BufferSlot<T> {
        let side = self.side();
        let kind: &'static str = std::any::type_name::<T>();
        let mut slots = self.slots.borrow_mut();
        let at = match slots.iter().position(|(n, _)| n == name) {
            Some(i) => i,
            None => {
                let slot = BufferSlot::<T>::new();
                slots.push((
                    name.to_string(),
                    SlotEntry {
                        erased: Arc::new(slot.clone()),
                        slot: Box::new(slot),
                        kind,
                        main: false,
                        audio: false,
                    },
                ));
                self.wants_timer.set(true);
                slots.len() - 1
            }
        };
        let e = &mut slots[at].1;
        if e.kind != kind {
            fail(format!(
                "buffer slot `{name}` holds `{}` buffers, asked for as `{kind}`",
                e.kind
            ));
        }
        match side {
            Side::Main => e.main = true,
            Side::Audio => e.audio = true,
        }
        e.slot
            .downcast_ref::<BufferSlot<T>>()
            .expect("the kind was checked")
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panic_text(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let e = std::panic::catch_unwind(f).expect_err("it should refuse");
        e.downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
    }

    #[test]
    fn the_same_name_is_the_same_ring_with_the_ends_on_two_sides() {
        let c = Channels::default();
        let tx = c.main_ring::<f64>("q", 4, PRODUCER);
        c.begin_make();
        let rx = c.ring::<f64>("q", 4, CONSUMER);
        assert_eq!(c.end_make(), Ok(()));
        assert_eq!(tx.try_push(1.5), Ok(true));
        assert_eq!(rx.try_pop(), Ok(Some(1.5)));
        // the main side asks again, for the same end
        let again = c.main_ring::<f64>("q", 4, PRODUCER);
        assert_eq!(again.try_push(2.5), Ok(true));
        assert_eq!(rx.try_pop(), Ok(Some(2.5)));
    }

    #[test]
    fn an_end_on_both_sides_a_second_end_and_other_shapes_are_refused() {
        let c = Channels::default();
        c.main_ring::<i64>("q", 4, PRODUCER);
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.main_ring::<i64>("q", 4, CONSUMER);
        }));
        assert!(t.contains("holds the producer end already"), "{t}");
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.main_ring::<f64>("q", 4, PRODUCER);
        }));
        assert!(t.contains("Ring[int]"), "{t}");
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.main_ring::<i64>("q", 8, PRODUCER);
        }));
        assert!(t.contains("capacity 4"), "{t}");
        c.begin_make();
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.ring::<i64>("q", 4, PRODUCER);
        }));
        assert!(t.contains("producer end already"), "{t}");
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.ring::<i64>("other", 3, PRODUCER);
        }));
        assert!(t.contains("power of two"), "{t}");
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.ring::<i64>("q", 4, 9);
        }));
        assert!(t.contains("PRODUCER"), "{t}");
        // the processor's side cannot take both ends
        c.ring::<i64>("q", 4, CONSUMER);
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.ring::<i64>("q", 4, PRODUCER);
        }));
        assert!(t.contains("holds the consumer end already"), "{t}");
    }

    #[test]
    fn each_side_asks_in_its_own_place_with_its_own_call() {
        let c = Channels::default();
        // the core handle is the processor's: not outside `make`
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.ring::<f64>("q", 4, PRODUCER);
        }));
        assert!(t.contains("producer_*"), "{t}");
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.slot::<f32>("s");
        }));
        assert!(t.contains("slot_writer_*"), "{t}");
        // and the main side's call is not the processor's
        c.begin_make();
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.main_ring::<f64>("q", 4, PRODUCER);
        }));
        assert!(t.contains("link.ring_*"), "{t}");
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.main_slot::<f32>("s");
        }));
        assert!(t.contains("link.slot_*"), "{t}");
    }

    #[test]
    fn a_processor_end_with_no_main_end_is_an_error_at_the_end_of_make() {
        let c = Channels::default();
        c.begin_make();
        c.ring::<bool>("lonely", 2, CONSUMER);
        let e = c.end_make().unwrap_err();
        assert!(e.contains("`lonely`"), "{e}");
        // a main end with no processor end is fine
        let c = Channels::default();
        c.main_ring::<bool>("main_only", 2, PRODUCER);
        c.begin_make();
        assert_eq!(c.end_make(), Ok(()));
    }

    #[test]
    fn a_failed_end_make_forgets_the_processors_claims() {
        let c = Channels::default();
        c.begin_make();
        c.ring::<bool>("lonely", 2, CONSUMER);
        assert!(c.end_make().is_err());
        // the main side can ask for either end of it now, and a later make starts clean
        c.main_ring::<bool>("lonely", 2, CONSUMER);
        c.abort_make();
        c.main_ring::<bool>("lonely", 2, CONSUMER);
        assert!(c.hold_audio_ends().unwrap().is_empty());
    }

    #[test]
    fn the_processors_ends_are_held_and_the_main_ends_are_not() {
        let c = Channels::default();
        let tx = c.main_ring::<f64>("q", 4, PRODUCER);
        c.begin_make();
        let rx = c.ring::<f64>("q", 4, CONSUMER);
        assert_eq!(c.end_make(), Ok(()));
        let holds = c.hold_audio_ends().expect("free");
        assert_eq!(holds.len(), 1);
        assert_eq!(tx.try_push(1.5), Ok(true), "the main side's end works");
        assert!(
            rx.try_pop().is_err(),
            "a copy of the processor's end is busy"
        );
        assert!(c.hold_audio_ends().is_err(), "held already");
        drop(holds);
        assert_eq!(rx.try_pop(), Ok(Some(1.5)));
    }

    #[test]
    fn both_ends_of_a_ring_the_processor_made_are_held_and_the_links_rings_keep_their_main_end() {
        let c = Channels::default();
        let tx = c.main_ring::<f64>("q", 4, PRODUCER);
        c.begin_make();
        let rx = c.ring::<f64>("q", 4, CONSUMER);
        assert_eq!(c.end_make(), Ok(()));
        // the activation's rings: the link's, and one the processor made itself
        let own = Ring::<f64>::new(4).unwrap();
        let graph = [rx.clone(), own.clone()];
        let hold = |i: usize, end| graph.get(i).map(|r| r.hold_end(end));
        let made = c.hold_activation_rings(graph.len(), &hold).expect("free");
        assert_eq!(
            made.len(),
            3,
            "both ends of the own ring, the link ring's audio end"
        );
        assert!(own.try_push(1.0).is_err(), "producer end held");
        assert!(own.try_pop().is_err(), "consumer end held");
        // the link's ring: its main end works, its audio end is held, the probe is gone
        assert_eq!(tx.try_push(2.5), Ok(true));
        assert!(rx.try_pop().is_err(), "the processor's end is held");
        assert!(c.hold_audio_ends().is_err(), "held once already");
        drop(made);
        assert_eq!(own.try_push(1.0), Ok(true), "released with the activation");
        assert_eq!(rx.try_pop(), Ok(Some(2.5)));
    }

    #[test]
    fn a_link_ring_the_processor_did_not_take_is_not_probed_and_is_held_at_both_ends() {
        let c = Channels::default();
        let tx = c.main_ring::<f64>("main_only", 4, PRODUCER);
        c.begin_make();
        assert_eq!(c.end_make(), Ok(()));
        let graph = [tx.clone()];
        let hold = |i: usize, end| graph.get(i).map(|r| r.hold_end(end));
        let made = c.hold_activation_rings(1, &hold).expect("free");
        assert_eq!(made.len(), 2, "no claim: it is held like a ring of its own");
        assert!(tx.try_push(1.0).is_err());
    }

    #[test]
    fn more_rings_with_both_ends_busy_than_the_processor_took_refuse_the_activation() {
        let c = Channels::default();
        let other = Ring::<f64>::new(4).unwrap();
        let _p = other.hold_end(RingEnd::Producer).unwrap();
        let _q = other.hold_end(RingEnd::Consumer).unwrap();
        let graph = [other.clone()];
        let hold = |i: usize, end| graph.get(i).map(|r| r.hold_end(end));
        assert!(c.hold_activation_rings(1, &hold).is_err());
    }

    #[test]
    fn a_ring_the_processor_made_with_an_end_in_use_refuses_the_activation() {
        let c = Channels::default();
        let own = Ring::<f64>::new(4).unwrap();
        let _taken = own.hold_end(RingEnd::Consumer).unwrap();
        let graph = [own.clone()];
        let hold = |i: usize, end| graph.get(i).map(|r| r.hold_end(end));
        assert!(c.hold_activation_rings(1, &hold).is_err());
        assert_eq!(
            own.try_push(1.0),
            Ok(true),
            "the end that was taken is released again"
        );
    }

    #[test]
    fn the_first_unmatched_end_reported_is_the_first_by_name() {
        for _ in 0..8 {
            let c = Channels::default();
            c.begin_make();
            for name in ["m", "z", "b", "k", "a"] {
                c.ring::<bool>(name, 2, CONSUMER);
            }
            let e = c.end_make().unwrap_err();
            assert!(e.contains("`a`"), "{e}");
        }
    }

    #[test]
    fn a_new_make_forgets_the_processors_ends() {
        let c = Channels::default();
        c.main_ring::<f64>("q", 4, PRODUCER);
        for _ in 0..2 {
            c.begin_make();
            c.ring::<f64>("q", 4, CONSUMER);
            assert_eq!(c.end_make(), Ok(()));
        }
    }

    #[test]
    fn slots_are_shared_by_name_latched_when_the_processor_asked_and_collected() {
        let c = Channels::default();
        let main = c.main_slot::<f32>("wave");
        assert!(c.wants_timer());
        assert_eq!(c.audio_slots().len(), 0);
        c.begin_make();
        let audio = c.slot::<f32>("wave");
        assert_eq!(c.end_make(), Ok(()));
        let latch = c.audio_slots();
        assert_eq!(latch.len(), 1);
        main.publish(&[0.5, 0.25]).unwrap();
        assert_eq!(audio.current(), Ok(vec![]), "before the latch");
        latch[0].latch();
        assert_eq!(audio.current(), Ok(vec![0.5, 0.25]));
        main.publish(&[1.0]).unwrap();
        latch[0].latch();
        assert_eq!(audio.current(), Ok(vec![1.0]));
        c.collect();
        let t = panic_text(std::panic::AssertUnwindSafe(|| {
            c.main_slot::<f64>("wave");
        }));
        assert!(t.contains("buffers"), "{t}");
    }

    #[test]
    fn a_slot_only_the_processor_asked_for_is_an_error() {
        let c = Channels::default();
        c.begin_make();
        c.slot::<u8>("t");
        assert!(c.end_make().unwrap_err().contains("`t`"));
    }
}
