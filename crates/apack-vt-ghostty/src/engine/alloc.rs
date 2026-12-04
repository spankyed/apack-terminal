//! The allocator every engine terminal allocates through, byte-capped while a snapshot is decoded.
//!
//! Each terminal gets its own [`CappedAllocator`] backed by Rust's global allocator, with no
//! `resize` or `remap` (the library grows a block by allocating, copying and freeing), so the
//! memory a terminal frees is reused: with the library's default allocator, or with `remap` done by
//! `realloc`, the buffers of ended Kitty transfers (up to about 90 MB each) kept adding to the
//! process's resident memory, where this way it stays flat (`audit_h1_rss_of_an_endless_chunked_transfer`).
//!
//! A snapshot declares the sizes the decoder allocates for (records, pages, images) before their
//! bytes are read, so a few hostile bytes could ask for gigabytes. The decoder and the terminal it
//! returns allocate through an allocator that refuses any allocation that would take what is live
//! past its cap while the snapshot is decoded: the decode then fails with `OUT_OF_MEMORY` and the
//! restore falls back like any other bad snapshot. Once decoded, the cap is lifted (the terminal is
//! held to the engine's own limits like any other), and the allocator lives as long as the terminal.

use std::alloc::Layout;
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::NonNull;

use ghostty_vt_rs_sys as sys;

/// Most bytes a snapshot's decoder and the terminal it builds may hold while the snapshot is
/// decoded (`448 MiB`): the most a live session's terminal may hold, its scrollback
/// (`SCROLLBACK_MAX_BYTES`) and both screens' images (`SESSION_IMAGE_STORAGE_BYTES` each), plus
/// `64 MiB` for its screens and the decoder's own buffers.
pub(crate) const SNAPSHOT_DECODE_MAX_BYTES: usize =
    crate::SCROLLBACK_MAX_BYTES + 2 * (crate::SESSION_IMAGE_STORAGE_BYTES as usize) + (64 << 20);

/// Allocators not yet freed (their states, which each terminal's library side points to).
#[cfg(test)]
static LIVE_ALLOCATORS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Allocators created and not yet dropped, in this process.
#[cfg(test)]
pub(crate) fn live_allocators() -> usize {
    LIVE_ALLOCATORS.load(std::sync::atomic::Ordering::Relaxed)
}

struct CappedState {
    vtable: sys::AllocatorVtable,
    allocator: sys::Allocator,
    live: Cell<usize>,
    peak: Cell<usize>,
    cap: Cell<usize>,
    refused: Cell<u64>,
}

/// Owns a [`sys::Allocator`] whose state the library holds a pointer to: pinned behind a raw
/// [`NonNull`] (never `Box<T>` with `noalias`), freed only after every terminal using it is freed.
pub(crate) struct CappedAllocator(NonNull<CappedState>);

// SAFETY: the state is used by the one thread that owns the engine (and its terminal) at a time.
unsafe impl Send for CappedAllocator {}

impl CappedAllocator {
    /// An allocator refusing to hold more than `cap` bytes at once.
    pub(crate) fn new(cap: usize) -> Self {
        let state = NonNull::from(Box::leak(Box::new(CappedState {
            vtable: sys::AllocatorVtable {
                alloc: Some(capped_alloc),
                resize: None,
                remap: None,
                free: Some(capped_free),
                reserved: [std::ptr::null_mut(); 4],
            },
            allocator: sys::Allocator { ctx: std::ptr::null_mut(), vtable: std::ptr::null() },
            live: Cell::new(0),
            peak: Cell::new(0),
            cap: Cell::new(cap),
            refused: Cell::new(0),
        })));
        #[cfg(test)]
        LIVE_ALLOCATORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: `state` was just leaked and nothing else refers to it yet.
        unsafe {
            let raw = state.as_ptr();
            (*raw).allocator.ctx = raw.cast();
            (*raw).allocator.vtable = &raw const (*raw).vtable;
        }
        Self(state)
    }

    /// The allocator to pass to the library.
    pub(crate) fn as_ptr(&self) -> *const sys::Allocator {
        // SAFETY: `self.0` is live until `drop`; only the field's address is taken.
        unsafe { &raw const (*self.0.as_ptr()).allocator }
    }

    fn state(&self) -> &CappedState {
        // SAFETY: `self.0` is live until `drop`, and the state is only reached through `Cell`s.
        unsafe { self.0.as_ref() }
    }

    /// Lifts the cap: the decode is over and the terminal is held to the engine's own limits.
    pub(crate) fn uncap(&self) {
        self.state().cap.set(usize::MAX);
    }

    /// The most bytes held through this allocator at once, and the allocations refused for the cap.
    pub(crate) fn usage(&self) -> (usize, u64) {
        (self.state().peak.get(), self.state().refused.get())
    }
}

impl Drop for CappedAllocator {
    fn drop(&mut self) {
        // SAFETY: every terminal and decoder allocating through `self` is freed before `self` is
        // dropped (see `GhosttyEngine::drop` and `restore_snapshot`).
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
        #[cfg(test)]
        LIVE_ALLOCATORS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

// SAFETY: called by the library with the `ctx` of the `sys::Allocator` this vtable belongs to.
unsafe extern "C" fn capped_alloc(ctx: *mut c_void, len: usize, alignment: u8, _ret_addr: usize) -> *mut c_void {
    super::callbacks::ffi_guard(std::ptr::null_mut(), || {
        // SAFETY: `ctx` is the `CappedState` this vtable was installed with, live while in use.
        let state = unsafe { &*ctx.cast::<CappedState>() };
        let Some(layout) =
            1usize.checked_shl(u32::from(alignment)).and_then(|align| Layout::from_size_align(len.max(1), align).ok())
        else {
            return std::ptr::null_mut();
        };
        let alloc_bytes = layout.size();
        let Some(live) = state.live.get().checked_add(alloc_bytes).filter(|&live| live <= state.cap.get()) else {
            state.refused.set(state.refused.get().saturating_add(1));
            return std::ptr::null_mut();
        };
        // SAFETY: `layout` has a non-zero size.
        let ptr = unsafe { std::alloc::alloc(layout) };
        if !ptr.is_null() {
            state.live.set(live);
            state.peak.set(state.peak.get().max(live));
        }
        ptr.cast()
    })
}

// SAFETY: called by the library with the `ctx` of the `sys::Allocator` this vtable belongs to,
// for a block `capped_alloc` returned.
unsafe extern "C" fn capped_free(ctx: *mut c_void, memory: *mut c_void, len: usize, alignment: u8, _ret_addr: usize) {
    super::callbacks::ffi_guard((), || {
        if memory.is_null() {
            return;
        }
        // SAFETY: `ctx` is the `CappedState` this vtable was installed with, live while in use.
        let state = unsafe { &*ctx.cast::<CappedState>() };
        let Some(layout) =
            1usize.checked_shl(u32::from(alignment)).and_then(|align| Layout::from_size_align(len.max(1), align).ok())
        else {
            return;
        };
        // SAFETY: the library frees a block it got from `capped_alloc` with the same length and
        // alignment, so `layout` is the one it was allocated with.
        unsafe { std::alloc::dealloc(memory.cast(), layout) };
        state.live.set(state.live.get().saturating_sub(layout.size()));
    })
}
