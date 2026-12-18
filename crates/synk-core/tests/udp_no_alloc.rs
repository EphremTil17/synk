//! Proves the UDP input hot path never touches the heap: sending, opening valid datagrams, and
//! rejecting invalid ones all run with zero allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use synk_core::crypto::random_bytes;
use synk_core::protocol::{InputState, INPUT_STATE_WIRE_LEN};
use synk_core::transport::{UdpInputReceiver, UdpInputSender, UdpOpener, UdpReject};

struct CountingAlloc;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every method forwards its arguments unchanged to `System`, so it keeps the trait contract.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            ALLOCS.fetch_add(1, Ordering::SeqCst);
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
            ALLOCS.fetch_add(1, Ordering::SeqCst);
            System.alloc_zeroed(layout)
        }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            ALLOCS.fetch_add(1, Ordering::SeqCst);
            System.realloc(ptr, layout, new_size)
        }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

const N: usize = 10_000;

#[test]
fn send_open_and_reject_allocate_nothing() {
    let probe = ALLOCS.load(Ordering::SeqCst);
    drop(std::hint::black_box(Box::new(0u64)));
    assert!(
        ALLOCS.load(Ordering::SeqCst) > probe,
        "the counting allocator is not active"
    );

    let key = random_bytes::<32>();
    let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let tx = UdpInputSender::connect(rx.local_addr().unwrap(), &key).unwrap();
    let mut opener = UdpOpener::new(&key);
    let state = InputState {
        buttons: 1,
        press: [1, 0, 0],
        modifiers: 0,
        dx: 40,
        dy: -40,
        wheel_y: 120,
        wheel_x: 0,
    };
    let mut wires = Vec::with_capacity(N);
    let mut buf = [0u8; 64];

    // Sender: send in bursts small enough to stay inside the socket buffer, collecting the datagrams
    // (outside the measured sections) so the opener can be measured on real wire bytes.
    let mut send_allocs = 0;
    for _ in 0..N / 100 {
        let before = ALLOCS.load(Ordering::SeqCst);
        for _ in 0..100 {
            tx.send(&state).unwrap();
        }
        send_allocs += ALLOCS.load(Ordering::SeqCst) - before;
        for _ in 0..100 {
            let (len, _) = rx.recv_raw(&mut buf).unwrap();
            assert_eq!(len, INPUT_STATE_WIRE_LEN);
            wires.push(buf);
        }
    }
    assert_eq!(wires.len(), N);
    assert_eq!(send_allocs, 0, "UdpInputSender::send allocated");

    let before = ALLOCS.load(Ordering::SeqCst);
    for wire in &wires {
        assert!(opener.open(&wire[..INPUT_STATE_WIRE_LEN]).is_ok());
    }
    assert_eq!(
        ALLOCS.load(Ordering::SeqCst) - before,
        0,
        "opening valid datagrams allocated"
    );

    // Invalid: replays (every window slot is taken), tampered tags, wrong lengths.
    let mut tampered = wires.clone();
    for wire in &mut tampered {
        wire[INPUT_STATE_WIRE_LEN - 1] ^= 0xFF;
    }
    let mut fresh = UdpOpener::new(&key);
    let before = ALLOCS.load(Ordering::SeqCst);
    let (mut replay, mut auth, mut length) = (0, 0, 0);
    for i in 0..N {
        match opener.open(&wires[i][..INPUT_STATE_WIRE_LEN]) {
            Err(UdpReject::Replay) => replay += 1,
            other => panic!("expected replay, got {other:?}"),
        }
        match fresh.open(&tampered[i][..INPUT_STATE_WIRE_LEN]) {
            Err(UdpReject::Auth) => auth += 1,
            other => panic!("expected auth failure, got {other:?}"),
        }
        match fresh.open(&wires[i][..INPUT_STATE_WIRE_LEN - 1]) {
            Err(UdpReject::Length) => length += 1,
            other => panic!("expected length error, got {other:?}"),
        }
    }
    assert_eq!(
        ALLOCS.load(Ordering::SeqCst) - before,
        0,
        "rejecting datagrams allocated"
    );
    assert_eq!((replay, auth, length), (N, N, N));
}
