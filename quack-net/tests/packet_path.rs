//! Count allocations on the test thread only. Use fixed NIC slots: `MemDevice`
//! intentionally allocates a `Vec` for each frame it records.
use quack_net::{Instant, NetDevice, NetStack, Receive, TxFull};
use smoltcp::wire::Ipv4Cidr;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{Ipv4Addr, SocketAddrV4};

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: allocations and frees are forwarded unchanged to System. The
// counter uses native thread-local storage and needs no allocation itself.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|n| n.set(n.get().wrapping_add(1)));
        // SAFETY: the caller provides a valid allocation layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        // SAFETY: p was allocated by System with this layout.
        unsafe { System.dealloc(p, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct Slots {
    id: u8,
    rx: Vec<u8>,
    tx: Vec<u8>,
}

impl NetDevice for Slots {
    fn mac(&self) -> [u8; 6] {
        [2, 0, 0, 0, 0, self.id]
    }

    fn mtu(&self) -> usize {
        1500
    }

    fn try_send_with(&mut self, len: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<(), TxFull> {
        assert!(self.tx.is_empty());
        self.tx.resize(len, 0xa5);
        fill(&mut self.tx);
        Ok(())
    }

    fn poll_rx_with_tx(&mut self, budget: usize, sink: &mut Receive<'_>) -> usize {
        if budget == 0 || self.rx.is_empty() {
            return 0;
        }
        sink(&self.rx, &mut |_, _| panic!("unexpected reply to UDP broadcast"));
        self.rx.clear();
        1
    }
}

fn stack(id: u8) -> NetStack<Slots> {
    let nic = Slots { id, rx: Vec::with_capacity(1514), tx: Vec::with_capacity(1514) };
    let mut stack = NetStack::new(nic, Instant::ZERO, 42);
    stack.set_static_ipv4(Ipv4Cidr::new(Ipv4Addr::new(10, 0, 0, id), 24), None);
    stack
}

#[test]
fn udp_frame_path_needs_no_heap_after_setup() {
    let (mut a, mut b) = (stack(1), stack(2));
    let src = a.udp_bind(4000).unwrap();
    let dst = b.udp_bind(8443).unwrap();
    let peer = SocketAddrV4::new(Ipv4Addr::BROADCAST, 8443);
    let payload = [0x52; 1350];
    let mut out = [0; 1350];
    let before = ALLOCS.get();
    for _ in 0..1024 {
        a.udp_send_to(src, &payload, peer).unwrap();
        a.poll(Instant::ZERO);
        std::mem::swap(&mut a.device_mut().tx, &mut b.device_mut().rx);
        b.poll(Instant::ZERO);
        let (n, _) = b.udp_recv_from(dst, &mut out).unwrap();
        assert_eq!(out[..n], payload);
    }
    assert_eq!(ALLOCS.get() - before, 0);
    assert_eq!(a.counters().tx_frames, 1024);
    assert_eq!(b.counters().rx_accepted, 1024);
}
