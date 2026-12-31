//! Count allocations on the test thread only. Use fixed NIC slots: `MemDevice`
//! intentionally allocates a `Vec` for each frame it records.
use quack_net::{Instant, NetDevice, NetStack, Receive, TxFull, UdpSocket};
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    EthernetRepr, Ipv4Cidr,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::hint::black_box;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::rc::Rc;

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

    fn try_send_variable(
        &mut self,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> usize,
    ) -> Result<(), TxFull> {
        assert!(self.tx.is_empty());
        self.tx.resize(len, 0xa5);
        let used = fill(&mut self.tx);
        self.tx.truncate(if used <= len { used } else { 0 });
        Ok(())
    }

    fn poll_rx_with_tx(&mut self, budget: usize, sink: &mut Receive<'_>) -> usize {
        if budget == 0 || self.rx.is_empty() {
            return 0;
        }
        sink(&mut self.rx, &mut |_, _| {
            panic!("unexpected immediate reply")
        });
        self.rx.clear();
        1
    }
}

fn stack(id: u8) -> NetStack<Slots> {
    let nic = Slots {
        id,
        rx: Vec::with_capacity(1514),
        tx: Vec::with_capacity(1514),
    };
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

fn prime_arp(a: &mut NetStack<Slots>, b: &NetStack<Slots>) {
    let src = EthernetAddress(b.mac());
    let dst = EthernetAddress(a.mac());
    let reply = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Reply,
        source_hardware_addr: src,
        source_protocol_addr: b.ipv4_addr().unwrap(),
        target_hardware_addr: dst,
        target_protocol_addr: a.ipv4_addr().unwrap(),
    };
    let mut frame = [0; 42];
    EthernetRepr {
        src_addr: src,
        dst_addr: dst,
        ethertype: EthernetProtocol::Arp,
    }
    .emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
    reply.emit(&mut ArpPacket::new_unchecked(&mut frame[14..]));
    assert!(a.inject_arp(&frame));
    a.poll(Instant::ZERO);
}

/// Simulate the wire by swapping slots. The direct receiver must see the
/// exact payload address given to the generator, not a copy on either side.
fn unicast(direct: bool, count: u64) -> std::time::Duration {
    let a = Rc::new(RefCell::new(stack(1)));
    let b = Rc::new(RefCell::new(stack(2)));
    let src = UdpSocket::bind(&a, 4000).unwrap();
    let dst = UdpSocket::bind(&b, 8443).unwrap();
    let peer = SocketAddrV4::new(b.borrow().ipv4_addr().unwrap(), 8443);
    let generated = Rc::new(Cell::new(std::ptr::null::<u8>()));
    if direct {
        let address = Rc::clone(&generated);
        assert!(src.install_direct(|_, _, _| false));
        assert!(dst.install_direct(move |payload, _, _| {
            assert_eq!(address.get(), payload.as_ptr());
            assert_eq!(payload.len(), 1350);
            assert_eq!(black_box(payload)[0], 0x52);
            true
        }));
    }
    prime_arp(&mut a.borrow_mut(), &b.borrow());
    let mut buf = [0u8; 1350];
    let before = ALLOCS.get();
    let started = std::time::Instant::now();
    for _ in 0..count {
        if direct {
            assert!(src.try_send_direct(peer, 1350, &mut |payload| {
                generated.set(payload.as_ptr());
                payload.fill(0x52);
                payload.len()
            }));
        } else {
            buf.fill(0x52);
            a.borrow_mut()
                .udp_send_to(src.handle(), black_box(&buf), peer)
                .unwrap();
        }
        let (mut a, mut b) = (a.borrow_mut(), b.borrow_mut());
        a.poll(Instant::ZERO);
        std::mem::swap(&mut a.device_mut().tx, &mut b.device_mut().rx);
        b.poll(Instant::ZERO);
        if !direct {
            let (n, _) = b.udp_recv_from(dst.handle(), &mut buf).unwrap();
            assert_eq!(n, buf.len());
            assert_eq!(black_box(&buf)[0], 0x52);
        }
    }
    let elapsed = started.elapsed();
    assert_eq!(ALLOCS.get() - before, 0);
    let expected = if direct { count } else { 0 };
    assert_eq!(a.borrow().counters().udp_tx_direct, expected);
    assert_eq!(b.borrow().counters().udp_rx_direct, expected);
    elapsed
}

#[test]
fn direct_udp_uses_the_original_nic_slots_without_allocating() {
    unicast(true, 1024);
}

#[test]
#[ignore = "host microbenchmark; run in release mode with --ignored --nocapture"]
fn compare_udp_paths() {
    const N: u64 = 100_000;
    let mut samples = [Vec::with_capacity(7), Vec::with_capacity(7)];
    for i in 0..7 {
        for direct in [i % 2 == 0, i % 2 != 0] {
            samples[usize::from(direct)].push(unicast(direct, N).as_nanos() / u128::from(N));
        }
    }
    for (label, mut times) in ["buffered", "direct"].into_iter().zip(samples) {
        times.sort_unstable();
        println!(
            "{label}: median {} ns/datagram, samples {times:?}",
            times[3]
        );
    }
}
