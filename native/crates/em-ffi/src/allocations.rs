//! The DLL and the replay executable must exercise the same allocator.
//! Allocation accounting is enabled only by the standalone diagnostic runner.
#[cfg(windows)]
use mimalloc::MiMalloc as Heap;
#[cfg(not(windows))]
use std::alloc::System as Heap;
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

#[global_allocator]
static ALLOCATOR: Counting = Counting;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
struct Counting;

fn record(size: usize) {
    if ACTIVE.load(Relaxed) {
        CALLS.fetch_add(1, Relaxed);
        BYTES.fetch_add(size as u64, Relaxed);
    }
}

// SAFETY: forward the unchanged pointer and layout to the selected heap. The counters
// allocate nothing and count requested bytes, not net live heap usage.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { Heap.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { Heap.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { Heap.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { Heap.dealloc(ptr, layout) }
    }
}

pub fn start() {
    ACTIVE.store(true, Relaxed);
}
pub fn report() {
    ACTIVE.store(false, Relaxed);
    eprintln!(
        "allocation_calls={} requested_bytes={}",
        CALLS.load(Relaxed),
        BYTES.load(Relaxed)
    );
}
