//! What the main thread holds of a ring or a buffer slot: wrappers with the operations of one
//! end only.
//!
//! The core `Ring[T]` and `BufferSlot[T]` offer every operation of both ends, and compiled code
//! takes no per-end lock (it trusts the program to be one thread on each end), so a main-thread
//! `latch` or `pop` on a handle the processor also uses would race the audio thread: free the
//! buffer compiled code reads, tear an element. The core refuses `latch` in `@realtime` code but
//! has no way to refuse it on the main thread, so the `clap` package never gives the main thread
//! those types: it gets these host classes, which only the Vm sees (the activation walk refuses
//! every host object, so a processor cannot hold one either). The processor gets the core handle,
//! inside `make` only (see [`crate::channels`]).

use colibri_runtime as colibri;
use colibri_runtime::{BufferSlot, Ring};

macro_rules! producer {
    ($name:ident, $elem:ty, $doc:literal) => {
        #[doc = $doc]
        #[colibri::export]
        pub struct $name {
            ring: Ring<$elem>,
        }

        impl $name {
            pub(crate) fn new(ring: Ring<$elem>) -> Self {
                $name { ring }
            }
        }

        #[colibri::export]
        impl $name {
            /// Pushes `v`: `true`, or `false` when the ring is full (nothing is pushed).
            pub fn try_push_from(&self, v: $elem) -> bool {
                match self.ring.try_push(v) {
                    Ok(pushed) => pushed,
                    Err(busy) => panic!("the ring is busy: {busy:?} (one thread may push)"),
                }
            }

            /// How many elements wait (a snapshot: the consumer may change it at once).
            pub fn len(&self) -> i64 {
                self.ring.len() as i64
            }

            /// Whether no element waits (a snapshot).
            pub fn is_empty(&self) -> bool {
                self.ring.is_empty()
            }

            /// The ring's capacity.
            pub fn capacity(&self) -> i64 {
                self.ring.capacity() as i64
            }
        }
    };
}

macro_rules! consumer {
    ($name:ident, $elem:ty, $doc:literal) => {
        #[doc = $doc]
        #[colibri::export]
        pub struct $name {
            ring: Ring<$elem>,
        }

        impl $name {
            pub(crate) fn new(ring: Ring<$elem>) -> Self {
                $name { ring }
            }
        }

        #[colibri::export]
        impl $name {
            /// Pops the oldest element, or returns `default` when the ring is empty.
            pub fn try_pop_or(&self, default: $elem) -> $elem {
                match self.ring.try_pop() {
                    Ok(v) => v.unwrap_or(default),
                    Err(busy) => panic!("the ring is busy: {busy:?} (one thread may pop)"),
                }
            }

            /// How many elements wait (a snapshot: the producer may change it at once).
            pub fn len(&self) -> i64 {
                self.ring.len() as i64
            }

            /// Whether no element waits (a snapshot).
            pub fn is_empty(&self) -> bool {
                self.ring.is_empty()
            }

            /// The ring's capacity.
            pub fn capacity(&self) -> i64 {
                self.ring.capacity() as i64
            }
        }
    };
}

macro_rules! writer {
    ($name:ident, $elem:ty, $doc:literal) => {
        #[doc = $doc]
        #[colibri::export]
        pub struct $name {
            slot: BufferSlot<$elem>,
        }

        impl $name {
            pub(crate) fn new(slot: BufferSlot<$elem>) -> Self {
                $name { slot }
            }
        }

        #[colibri::export]
        impl $name {
            /// Hands a copy of `data` over as the newest buffer. `true` when it replaced a
            /// buffer the audio side had not taken (that one is freed). An error when the buffer
            /// is larger than a buffer may be, or another thread is publishing.
            pub fn publish(&self, data: Vec<$elem>) -> Result<bool, String> {
                self.slot.publish(&data).map_err(|e| e.to_string())
            }

            /// Frees the buffers the audio side gave back; how many. The host does this on the
            /// timer too.
            pub fn collect(&self) -> Result<i64, String> {
                self.slot
                    .collect()
                    .map(|n| n as i64)
                    .map_err(|_| "another thread is on the main side of the slot".to_string())
            }
        }
    };
}

producer!(
    ProducerFloat,
    f64,
    "The main thread's producer end of a `Ring[float]`, from `link.producer_float`: it pushes, and cannot pop. The processor holds the consumer end."
);
producer!(
    ProducerInt,
    i64,
    "The main thread's producer end of a `Ring[int]`, from `link.producer_int`: it pushes, and cannot pop. The processor holds the consumer end."
);
producer!(
    ProducerBool,
    bool,
    "The main thread's producer end of a `Ring[bool]`, from `link.producer_bool`: it pushes, and cannot pop. The processor holds the consumer end."
);
consumer!(
    ConsumerFloat,
    f64,
    "The main thread's consumer end of a `Ring[float]`, from `link.consumer_float`: it pops, and cannot push. The processor holds the producer end."
);
consumer!(
    ConsumerInt,
    i64,
    "The main thread's consumer end of a `Ring[int]`, from `link.consumer_int`: it pops, and cannot push. The processor holds the producer end."
);
consumer!(
    ConsumerBool,
    bool,
    "The main thread's consumer end of a `Ring[bool]`, from `link.consumer_bool`: it pops, and cannot push. The processor holds the producer end."
);
writer!(
    SlotWriterF32,
    f32,
    "The main thread's end of a `BufferSlot[f32]`, from `link.slot_writer_f32`: it publishes buffers and collects the ones the audio side gave back. It cannot latch or read: the processor has the slot's other end."
);
writer!(
    SlotWriterFloat,
    f64,
    "The main thread's end of a `BufferSlot[float]`, from `link.slot_writer_float`: it publishes buffers and collects the ones the audio side gave back. It cannot latch or read: the processor has the slot's other end."
);
writer!(
    SlotWriterI32,
    i32,
    "The main thread's end of a `BufferSlot[i32]`, from `link.slot_writer_i32`: it publishes buffers and collects the ones the audio side gave back. It cannot latch or read: the processor has the slot's other end."
);
writer!(
    SlotWriterInt,
    i64,
    "The main thread's end of a `BufferSlot[int]`, from `link.slot_writer_int`: it publishes buffers and collects the ones the audio side gave back. It cannot latch or read: the processor has the slot's other end."
);
writer!(
    SlotWriterU8,
    u8,
    "The main thread's end of a `BufferSlot[u8]`, from `link.slot_writer_u8`: it publishes buffers and collects the ones the audio side gave back. It cannot latch or read: the processor has the slot's other end."
);
