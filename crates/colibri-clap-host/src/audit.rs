//! The allocation audit of the audio thread (real-time design 6.4), for tests: a plugin library
//! built with the cargo feature `alloc-audit` counts the allocations its own allocator serves to
//! a thread while that thread is *armed*.
//!
//! A plugin library has a global allocator of its own, separate from the host's and from a test
//! host's, so only an allocator inside the library can see what the plugin allocates. With the
//! feature, this module installs one: it forwards to the system allocator and, for a thread that
//! holds an [`Armed`] guard, counts every allocation, free and reallocation in one process-wide
//! counter. `process` and `reset` arm their thread for their whole body. The count is read
//! through a private CLAP extension, [`EXT_ID`], which a test host asks the plugin for (the
//! library exports no symbol for it: the build's gate on exports still holds).
//!
//! What it covers: everything the plugin's own code does inside `process` and `reset`: the
//! wrapper, the event normalisation, the out-event drain, the call into compiled code, the
//! host calls (`request_callback`) and the fault path. What it does not: the thin frame of clack
//! around `process` (it is entered before the guard is armed and left after it is dropped; with
//! an `Err` from `process` it would log through the host, which is why `process` never returns
//! one), and the host's own allocations.
//!
//! Without the feature the guard is a type with nothing in it and no allocator is installed.

#[cfg(not(feature = "alloc-audit"))]
pub use off::Armed;
#[cfg(feature = "alloc-audit")]
pub use on::{Armed, EXT_ID, count};

#[cfg(not(feature = "alloc-audit"))]
mod off {
    /// Does nothing (the feature `alloc-audit` is off).
    pub struct Armed;

    impl Armed {
        #[inline]
        pub fn new() -> Armed {
            Armed
        }
    }

    impl Default for Armed {
        fn default() -> Self {
            Armed::new()
        }
    }

    impl Drop for Armed {
        #[inline]
        fn drop(&mut self) {}
    }
}

#[cfg(feature = "alloc-audit")]
mod on {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::ffi::CStr;
    use std::sync::atomic::{AtomicU64, Ordering};

    use clack_plugin::extensions::prelude::*;

    /// The identifier of the private extension that reports the count.
    pub const EXT_ID: &CStr = c"colibri-clap.alloc-audit/1";

    static COUNT: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        // `const` and with no destructor: reading it never allocates (it is read by the
        // allocator itself).
        static ARMED: Cell<bool> = const { Cell::new(false) };
    }

    /// The allocations, frees and reallocations counted so far.
    pub fn count() -> u64 {
        COUNT.load(Ordering::Relaxed)
    }

    /// Arms the calling thread until dropped (and puts the state it found back).
    pub struct Armed {
        was: bool,
    }

    impl Armed {
        pub fn new() -> Armed {
            Armed {
                was: ARMED.with(|a| a.replace(true)),
            }
        }
    }

    impl Default for Armed {
        fn default() -> Self {
            Armed::new()
        }
    }

    impl Drop for Armed {
        fn drop(&mut self) {
            ARMED.with(|a| a.set(self.was));
        }
    }

    struct Counting;

    fn note() {
        if ARMED.with(Cell::get) {
            COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }

    // SAFETY: forwards every call to the system allocator, counting.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            note();
            // SAFETY: as the caller's.
            unsafe { System.alloc(l) }
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            note();
            // SAFETY: as the caller's.
            unsafe { System.alloc_zeroed(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            note();
            // SAFETY: as the caller's.
            unsafe { System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            note();
            // SAFETY: as the caller's.
            unsafe { System.realloc(p, l, n) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    /// The extension's table: the one function a test host calls.
    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct AuditVTable {
        /// The allocations counted so far.
        pub count: unsafe extern "C" fn(*const clap_plugin) -> u64,
    }

    unsafe extern "C" fn count_c(_plugin: *const clap_plugin) -> u64 {
        count()
    }

    static VTABLE: AuditVTable = AuditVTable { count: count_c };

    /// The extension, for `PluginExtensions::register`.
    #[derive(Copy, Clone)]
    pub struct AllocAudit(#[allow(dead_code)] RawExtension<PluginExtensionSide, AuditVTable>);

    // SAFETY: `AuditVTable` is the table of the extension `EXT_ID` names, on the plugin side.
    unsafe impl Extension for AllocAudit {
        const IDENTIFIERS: &[&CStr] = &[EXT_ID];
        type ExtensionSide = PluginExtensionSide;

        unsafe fn from_raw(raw: RawExtension<Self::ExtensionSide>) -> Self {
            // SAFETY: the caller promises the extension is this one.
            Self(unsafe { raw.cast() })
        }
    }

    // SAFETY: `VTABLE` is the extension's table.
    unsafe impl<P: Plugin> ExtensionImplementation<P> for AllocAudit {
        const IMPLEMENTATION: RawExtensionImplementation = RawExtensionImplementation::new(&VTABLE);
    }
}

#[cfg(feature = "alloc-audit")]
pub use on::AllocAudit;

#[cfg(all(test, feature = "alloc-audit"))]
mod tests {
    use super::*;

    fn allocate() {
        let v: Vec<u8> = Vec::with_capacity(4096);
        std::hint::black_box(&v);
    }

    // The counter is process-wide, so the cases run in one test: parallel tests that arm their
    // threads would otherwise add to it.
    #[test]
    fn only_an_armed_thread_is_counted() {
        // positive control: an unarmed allocation is not counted (other threads are unarmed too)
        let before = count();
        allocate();
        assert_eq!(count(), before, "unarmed");
        let before = count();
        {
            let _armed = Armed::new();
            allocate();
        }
        assert!(count() > before, "armed");
        let before = count();
        allocate();
        assert_eq!(count(), before, "unarmed again after the guard");
    }
}
