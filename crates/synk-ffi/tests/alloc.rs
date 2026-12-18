//! The pointer hot path must not allocate: not when recording latency, and not when sending a
//! packet over a live session. Allocations are counted per thread, so other threads (the engine
//! runtime, the host) cannot disturb the count.

#[expect(dead_code, reason = "this test uses only a few of the shared helpers")]
mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use common::{Mode, TestHost, TestPhone};
use synk_ffi::telemetry::{monotonic_nanos, Histogram};

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

fn count() {
    let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: every call is forwarded unchanged to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            count();
            System.alloc(layout)
        }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            System.dealloc(ptr, layout);
        }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            count();
            System.alloc_zeroed(layout)
        }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            count();
            System.realloc(ptr, layout, new_size)
        }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn the_counter_sees_allocations() {
    let before = allocations();
    let boxed = std::hint::black_box(Box::new(7u64));
    assert!(allocations() > before);
    drop(boxed);
}

#[test]
fn recording_latency_allocates_nothing() {
    let histogram = Histogram::new();
    let before = allocations();
    for micros in 0..10_000u64 {
        histogram.record_us(micros * 7);
    }
    let during = allocations() - before;
    assert_eq!(during, 0, "recording allocated {during} times");
    assert!(histogram.percentile_us(99) > 0);
}

#[test]
fn sending_pointer_packets_allocates_nothing_when_connected_or_not() {
    let engine_offline = {
        let phone = TestPhone::start("alloc-offline");
        let before = allocations();
        for _ in 0..100 {
            assert!(!phone.engine.send_pointer(1, 1, 0, 0, monotonic_nanos(), 0));
        }
        assert_eq!(allocations() - before, 0, "the rejected path allocated");
        phone
    };
    drop(engine_offline);

    let host = TestHost::start("alloc", Mode::Normal);
    let mut phone = TestPhone::start("alloc");
    phone.pair_and_connect(&host);
    let _session = host.accept_session();

    // Warm up anything lazily initialised (clock epoch, thread locals) before counting.
    assert!(phone.engine.send_pointer(1, 1, 0, 0, monotonic_nanos(), 0));
    let before = allocations();
    for i in 0..500i16 {
        assert!(phone
            .engine
            .send_pointer(i, -i, 0, 120, monotonic_nanos(), 0));
    }
    let during = allocations() - before;
    assert_eq!(
        during, 0,
        "send_pointer allocated {during} times in 500 sends"
    );
    assert!(phone.engine.snapshot().telemetry.packets_sent >= 501);
}
