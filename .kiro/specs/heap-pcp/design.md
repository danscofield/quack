# Design Document: Per-Core Heap Caches (heap-pcp)

## Overview

QUACK has one heap: a buddy allocator (`PageAllocator` in `quack-mem`) behind one spin lock (`Heap`). It backs the Rust global allocator, the shim's `mmap` and `brk` (`Heap::alloc_pages`), and the `DmaAllocator`. The measurements in `bench/2026-12-31-c7g-heap-lock/README.md` (c7g.xlarge, 4 cores, HTTP/3 with 1 KiB responses) show the cost:

- Every request takes the heap lock about 173 times (allocations and frees), on every core and at every flow count.
- About 20% of acquisitions find the lock held.
- Cores spend 67% to 87% of their awake time waiting for the lock, and 5% to 10% holding it.
- The lock is unfair. One core was served at twice the rate of the others, and the favoured core changes between boots.
- Throughput tops out at about 36k requests per second (28.7k with the `heap-stats` build, which reads the clock three times per acquisition).

Packet buffers are already off the heap (ENA DMA slots, zero-copy path). The hot allocations are general objects from quiche, HTTP/3, Axum and Tokio. Each core runs its own Tokio `LocalSet`, network stack, connections and handlers, so almost every block is freed on the core that allocated it. Cross-core objects are rare: the forwarded ARP `Arc<[u8]>`, the DHCP lease, and ENA setup. Graviton instances are single-socket, so there is no NUMA cost to model.

This feature puts a per-core cache in front of the buddy, in the style of the Linux per-CPU page lists. A core serves small allocations and frees from its own cache without touching the shared lock, and talks to the buddy only in batches. The design has these parts:

1. A per-core cache for a few low orders, with batched refill and drain and hysteresis between a low and a high watermark.
2. Delayed coalescing: cached blocks look allocated to the buddy. Any failed allocation on any path drains every core's cache and retries once.
3. Safety rules the cache depends on: no allocation in interrupt handlers, use of the cache only on online cores, and a halt (not an unwind) if anything goes wrong inside the allocator.
4. A ticket lock for the buddy, because refills, drains and large allocations still take it.
5. Per-core counters for hit rate, refills, drains and remote frees, published through the existing stats path.
6. An optional sub-64-byte size class layer, decided after profiling.

The first task is a measurement. The exact cached orders, the watermarks, and whether the size classes are needed come from an allocation profile recorded on c7g, not from guesses. Values in this document marked "starting assumption" are replaced by the profile results.

Scope: `quack-mem` (`Heap`, `PageAllocator`, new `ticket`, `cache`, `profile` modules), `quack-kernel` (core identity hook, IRQ guard, panic hook), and `quack-app` (stats publication). Out of scope: changes to the buddy algorithm, to DMA buffer management in the ENA driver, and to the shim's mapping tables. Reducing the number of allocations per request is a separate, later task (decision H12).

### Key Decisions

| # | Decision | Rationale | Alternatives considered |
|---|----------|-----------|--------------------------|
| H1 | Per-core caches in `quack-mem`, in front of the buddy, for orders 0 to 3 as a starting assumption (64 B to 512 B). Larger requests, DMA allocations, and shim `mmap`/`brk` go straight to the buddy. | Matches the allocation sizes that dominate general-purpose Rust code, and keeps the one code path that already works for large blocks. The cached orders and the watermarks come from the profile (task 1 and 2). | A full slab allocator (more code, more memory, no evidence that it is needed). Caching all orders (ties up memory in large blocks and delays coalescing). |
| H2 | Optional 16 B and 32 B size classes carved from order-0 blocks, enabled only if the profile shows many sub-64-byte allocations. The design covers both, and the second layer is conditional. | Sub-granule allocations waste up to 75% of a 64 B block, but the extra layer cannot return pieces to the buddy without a regroup pass. It has a cost that must be justified. | Lowering `GRANULE` (changes the buddy metadata and the node size, and affects DMA alignment). |
| H3 | Batched refill and drain with a per-order low and high watermark. A refill takes one block of order `k + log2(low)` from the buddy and splits it locally. A drain returns blocks down to `low`. Both leave the list at exactly `low`. | A core oscillating at a boundary needs at least `min(low, high - low)` operations between two lock takes, so the lock take rate is bounded. Splitting locally needs one lock hold for many blocks. | Refill one block at a time (a lock take per miss). A single watermark (oscillation at the boundary takes the lock on every operation). |
| H4 | Delayed coalescing. Cached blocks look allocated to the buddy. Every failed allocation (`GlobalAlloc::alloc`, `Heap::alloc_pages`, `DmaAllocator::alloc`) drains all caches and retries once. Draining another core's cache uses a per-cache lock that is uncontended in the normal case (decision H4a below). | Bounds the memory held by caches and restores large-block availability when it matters. No cache state needs the buddy's free lists to know about it. | Return blocks to the buddy eagerly (no speedup). Drain on a timer (no guarantee at the failure point). |
| H4a | Each cache has a small lock. The owner takes it on every cached allocation and free. A drainer takes it with a bounded spin and skips the cache if it cannot. No code path holds a cache lock and the buddy lock at the same time. | Works when the owner is asleep in `wfi` or halted. Needs no inter-core interrupt. The cost is one uncontended atomic swap and one release store per cached operation, on a cache line that only the owner writes. | A drain request flag that the owner services (does not make progress while the owner is idle or halted; needs a wake-up path; adds a load to every operation). Lock-free stacks with a steal protocol (much harder to verify, no measured need). |
| H5 | Interrupt handlers must not allocate. This is true today. It is enforced by a checked assertion that the cache path does not run inside `irq_entry`, not by masking interrupts. | Masking IRQs around every cached operation costs two system register writes per operation on the hot path, for a case that cannot happen. | `daif` masking (hot-path cost). Making the cache reentrant (more state per operation). |
| H6 | A core uses its cache only once it is online: after `setup_core` has written `TPIDR_EL1` and set `PerCpu::online`. Before that, and for core ids at or above `CACHE_CORES`, the core goes straight to the buddy. | `current_core()` returns 0 before `setup_core`. An early secondary core would otherwise share core 0's cache and break the single-owner rule. | Using `current_core()` directly (the bug above). Requiring no allocation before `setup_core` (not enforceable). |
| H7 | Cache code is panic-free by construction (lints deny panicking constructs). Any invariant failure calls a `fatal` hook that halts. The panic hook also halts, without unwinding, if the panicking core is inside the allocator. The alloc-error hook neither allocates nor locks. | A panic allocates its payload. Re-entering the allocator from a half-updated cache corrupts the lists. Tasks unwind today, so a panic inside the allocator would otherwise continue into the payload allocation. | `panic = "abort"` (tasks rely on unwinding). Catching panics inside the allocator (allocates). |
| H8 | A freed block goes into the freeing core's cache, whichever core allocated it. Remote frees are counted per core. | Simplest, and right for quack's per-core ownership. The counter shows when a future allocate-here, free-there pipeline makes the policy wrong. | Returning remote blocks to the owner (needs per-block owner and a queue per core). |
| H9 | The buddy lock becomes a ticket lock. | Cheap insurance against unfair service of the remaining lock takes (refills, drains, large allocations, `mmap`). A ticket lock serves waiters in arrival order. | Keeping the CAS spin lock. An MCS lock (no evidence that the cache line traffic of a ticket lock matters once the lock is taken a few times per request). |
| H10 | Per-core cache state is static, sized for `CACHE_CORES = 192` (equal to `MAX_CORES`), at most 256 bytes per core. `free_bytes()` includes cached blocks. | The allocator cannot allocate its own bookkeeping. Cost: 48 KiB of `.bss` for 192 cores, plus up to `sum(high * block size)` of cached memory per online core. | Allocating cache state at core bring-up (needs the heap). |
| H11 | Counters are single-writer integers updated with `Relaxed` loads and stores (no atomic read-modify-write, no fence, no clock read) on the cached path. Timing is read only on refill, drain, and lock paths, and only with `heap-stats`. Publication uses the existing `core<N>_...` mirrors. Hit rate and lock wait are measured before any finer-grained design is considered. | The fast path must not add cost that the measurement then has to subtract. | Per-operation timing (the existing `heap-stats` build shows what that costs: 20% throughput). |
| H12 | Reducing the allocations per request (about 173 today) is a separate, later task, driven by an allocation profile by call site. | The cache reduces the cost of each allocation. Fewer allocations reduce the count. The two are independent and the second needs its own evidence. | Doing both in one change (cannot tell which helped). |

## Architecture

```mermaid
graph TD
    subgraph Callers
        GA["Rust GlobalAlloc: quiche, HTTP/3, Axum, Tokio"]
        SH["Shim mmap, brk: Heap::alloc_pages, free_pages"]
        DMA["DmaAllocator: ENA rings, ITS tables"]
    end
    subgraph Heap["quack-mem Heap"]
        GATE{"order cached and core online?"}
        subgraph Cache["Per-core cache (core i, single owner)"]
            LIST["orders 0..3: free list, count, low, high"]
            SMALL["optional 16 B / 32 B pools"]
            CNT["counters"]
        end
        DIRECT["alloc_direct: buddy, on failure drain_all and retry once"]
        DRAIN["drain_all: every core's cache back to the buddy"]
        BUDDY["PageAllocator buddy, ticket lock"]
    end
    GA --> GATE
    GATE -->|yes| LIST
    GATE -->|no| DIRECT
    SH --> DIRECT
    DMA --> DIRECT
    LIST -->|"empty: refill, above high: drain"| BUDDY
    DIRECT --> BUDDY
    DIRECT -->|failure| DRAIN
    DRAIN --> LIST
    DRAIN --> BUDDY
    SMALL -->|"needs an order-0 block"| LIST
```

### Layering

| Layer | Crate and file | Contents | Host-testable |
|---|---|---|---|
| Ticket lock | `quack-mem/src/ticket.rs` | `TicketLock`, `Ticket`, `CacheLock` (per-cache lock) | Yes |
| Buddy | `quack-mem/src/lib.rs` | `PageAllocator` plus `alloc_order`, `free_order`, owner tags (`heap-stats`) | Yes |
| Cache | `quack-mem/src/cache.rs` | `CorePcp`, `OrderList`, `CacheParams`, `CacheStats`, refill and drain logic | Yes |
| Size classes (conditional) | `quack-mem/src/small.rs` | `SmallPool`, carving, regroup | Yes |
| Profile | `quack-mem/src/profile.rs` | `AllocProfile` (`heap-stats`) | Yes |
| Heap front end | `quack-mem/src/lib.rs` | `Heap`, `CoreHooks`, `GlobalAlloc`, `alloc_direct`, `drain_all`, `DmaAllocator` | Yes (hooks simulate cores) |
| Kernel glue | `quack-kernel/src/{arch,mm,platform,runtime}.rs` | `online_core`, hook install, IRQ guard, panic hook check | No (QEMU smoke and hardware) |
| Stats publication | `quack-app/src/{stats,poller}.rs` | `HEAP_NAMES`, profile names, heartbeat suffix | Partly |

## Sequence Diagrams

### Cached allocation and free

```mermaid
sequenceDiagram
    participant T as Task on core i
    participant H as Heap
    participant C as Cache i
    participant B as Buddy (ticket lock)

    T->>H: alloc(64 B)
    H->>H: order 0 is cached, core i is online
    H->>C: lock, pop order 0
    alt list not empty (hit)
        C-->>T: block (no buddy lock)
    else list empty (miss)
        H->>B: lock, take one block of order 6, unlock
        H->>H: split into 64 blocks of order 0, outside any lock
        H->>C: lock, push 63 blocks, unlock
        C-->>T: first block
    end
    T->>H: dealloc(64 B)
    H->>C: lock, push, count above high?
    alt count above high
        H->>C: detach (count - low) blocks, unlock
        H->>B: lock, free each block, unlock
    end
```

### Failure: drain all caches and retry

```mermaid
sequenceDiagram
    participant X as Core x (allocation fails)
    participant H as Heap
    participant B as Buddy
    participant Ci as Cache of core i (each i)

    X->>H: alloc_direct(size, align)
    H->>B: alloc
    B-->>H: none
    H->>H: take drain lock, or wait for the drain in progress
    loop every core i that used a cache
        H->>Ci: lock (bounded spin)
        alt lock taken
            Ci-->>H: detach every list, counts become 0
            H->>B: lock, free every detached block, unlock
        else bound exceeded
            H->>H: skip this cache
        end
    end
    H->>B: alloc (the one retry)
    B-->>X: block, or none (genuine out of memory)
```

## Components and Interfaces

### `ticket.rs`

```rust
/// FIFO lock. `next` is the next ticket to hand out, `serving` the ticket that may enter.
pub struct TicketLock { next: AtomicU32, serving: AtomicU32 }
pub struct Ticket { pub id: u32, pub ahead: u32 }   // `ahead`: tickets waiting or holding at arrival

impl TicketLock {
    pub const fn new() -> Self;
    /// `next.fetch_add(1, Relaxed)`, then spin on `serving.load(Acquire) == id`.
    pub fn lock(&self) -> Ticket;
    /// `serving.store(id.wrapping_add(1), Release)`. Only the holder writes `serving`.
    pub fn unlock(&self, t: Ticket);
}

/// Per-cache lock: one byte, owner takes it on every cached operation.
pub struct CacheLock(AtomicBool);
impl CacheLock {
    pub fn lock(&self);                              // swap(true, Acquire) loop
    pub fn try_lock_bounded(&self, spins: u32) -> bool; // drainers
    pub fn unlock(&self);                            // store(false, Release)
}
```

All counters and indices use wrapping arithmetic. Equality, not ordering, decides who is served, so wrap-around at `u32::MAX` needs no special case.

### `PageAllocator` additions

```rust
impl PageAllocator {
    /// Allocates one block of exactly `order`. The caller keeps `order` and passes it to `free_order`.
    pub(crate) fn alloc_order(&mut self, order: usize) -> Option<NonNull<u8>>;
    /// Returns a block of `order`, merging buddies. Same contract as `free`.
    pub(crate) unsafe fn free_order(&mut self, ptr: NonNull<u8>, order: usize);
    /// `order_for(size, align)`, already used by `alloc` and `free`; now also used by the front end.
    pub(crate) fn order_for(size: usize, align: usize) -> Option<usize>;
}
```

`alloc` and `free` become thin wrappers over these, so the order rule stays in one place.

### `cache.rs`

```rust
pub const CACHE_CORES: usize = 192;          // equals MAX_CORES, asserted in quack-kernel
pub const CACHED_ORDERS: usize = 4;          // orders 0..=3, recorded from the profile (task 2.2)
pub const DRAIN_SPIN_LIMIT: u32 = 1 << 16;

/// Watermarks of one cached order. `low` is the resting level: a refill fills to `low` and a
/// drain trims to `low`. `high` triggers a drain. A refill is triggered by an empty list.
pub struct CacheParams { pub low: u16, pub high: u16 }

/// Recorded from the profile (task 2.2, bench/2026-12-31-c7g-heap-profile): orders 0 to 3 cover 95.4%
/// of allocations, and net live counts stay above `low` at 768 flows, so the defaults stand.
pub const PARAMS: [CacheParams; CACHED_ORDERS] = [
    CacheParams { low: 64, high: 128 },   // 64 B,  chunk of 4 KiB (order 6)
    CacheParams { low: 32, high: 64 },    // 128 B, chunk of 4 KiB (order 6)
    CacheParams { low: 16, high: 32 },    // 256 B, chunk of 4 KiB (order 6)
    CacheParams { low: 8,  high: 16 },    // 512 B, chunk of 4 KiB (order 6)
];
// Compile-time checks: low is a power of two, 0 < low < high, order + log2(low) < ORDERS,
// high fits in u16, and CACHED_ORDERS is at most 6 (no cached block larger than a page).

#[repr(C)] struct FreeBlock { next: *mut FreeBlock }        // stored in the first 8 bytes of a cached block
struct OrderList { head: *mut FreeBlock, count: u32 }        // singly linked stack

#[repr(align(128))]
pub struct CorePcp {
    lock: CacheLock,
    in_alloc: AtomicU8,                  // nesting depth of Heap operations on this core (panic hook, heap-checks)
    lists: [OrderList; CACHED_ORDERS],
    cached_bytes: AtomicUsize,           // written under `lock`, read by anyone
    stats: CacheCounters,                // see Observability
}

pub struct CacheStats {
    pub hits: u64, pub misses: u64, pub cached_frees: u64,
    pub refills: u64, pub drains: u64, pub drain_all_blocks: u64,
    pub direct_allocs: u64, pub direct_frees: u64,
    pub remote_frees: u64,                        // zero without heap-stats
    pub refill_ticks: u64, pub drain_ticks: u64,  // zero without heap-stats
    pub cached_bytes: usize,
}
```

### `Heap` additions

```rust
/// Installed once by the boot core before any other core allocates.
pub struct CoreHooks {
    /// Dense id of the calling core once it is online, None before (and for non-cache cores).
    pub online_core: fn() -> Option<usize>,
    /// True while the calling core runs `irq_entry`. Read only with `heap-checks`.
    pub in_irq: fn() -> bool,
    /// Reports an invariant failure and halts the core. Never returns, never allocates.
    pub fatal: fn(&'static str) -> !,
}

impl Heap {
    pub fn set_core_hooks(&self, hooks: CoreHooks);

    /// Buddy allocation with the failure path: drain every cache and retry once.
    /// Used by `alloc_pages`, `DmaAllocator::alloc`, uncached orders, and offline cores.
    pub(crate) fn alloc_direct(&self, size: usize, align: usize) -> Option<NonNull<u8>>;

    /// Returns every cached block to the buddy. Returns the number of blocks returned.
    pub fn drain_all(&self) -> usize;

    /// True while `core` is inside a Heap operation. The kernel panic hook halts if it is.
    pub fn in_allocator(&self, core: usize) -> bool;

    pub fn cache_stats(&self, core: usize) -> CacheStats;
    pub fn cached_bytes(&self) -> usize;          // sum over cores (relaxed reads)
    pub fn free_bytes(&self) -> usize;            // buddy free bytes + cached_bytes()
}
```

`Heap::new` stays `const`. The cache array is `[CorePcp; CACHE_CORES]` initialized with an inline `const` block. The hooks live in an `UnsafeCell<Option<CoreHooks>>`, written once in `mm::init` on the boot core before any secondary core starts, the same way `set_stats_hooks` does it.

### Kernel glue

```rust
// quack-kernel/src/arch.rs
/// Some(id) once `setup_core` has stored TPIDR_EL1 and set PerCpu::online; None otherwise.
/// Unlike `current_core`, never returns 0 for an unprepared core.
pub(crate) fn online_core() -> Option<usize>;

// quack-kernel/src/mm.rs, in init(), after HEAP.init and set_stats_hooks:
HEAP.set_core_hooks(CoreHooks { online_core: arch::online_core, in_irq: irq::in_irq, fatal: fatal_halt });

// quack-kernel/src/platform.rs: irq_entry sets a per-core flag for the duration of the handler
// (only with `heap-checks`), read by `irq::in_irq`.

// quack-kernel/src/runtime.rs, install_panic_hook: halt if KERNEL.in_kernel(core) || HEAP.in_allocator(core).
```

### Stats publication (`quack-app`)

`HEAP_NAMES` (registered as `core<N>_<name>` with `MirrorSet::per_core`): `heap_hits`, `heap_misses`, `heap_refills`, `heap_drains`, `heap_drain_all_blocks`, `heap_direct_allocs`, `heap_remote_frees`, `heap_refill_ns`, `heap_drain_ns`. The last three are zero without `heap-stats`. The existing `heap_acquires`, `heap_contended`, `heap_spins`, `heap_wait_ns`, `heap_hold_ns` in `CORE_NAMES` keep their names and now describe the buddy lock. Cached bytes are a gauge, and the registry mirror only adds deltas, so the heartbeat carries the gauge instead.

## Data Models

### Cached order and block layout

Order `k` is `GRANULE << k` bytes (64 B, 128 B, 256 B, 512 B for `k = 0..3`). A cached block is free memory owned by a cache: its first 8 bytes hold the `next` link, the same trick the buddy uses for its `Node`. To the buddy's metadata the block is not a free head (meta byte 0), so the buddy treats it as allocated and never merges it. That is delayed coalescing.

The order of a request is the existing rule: `order_for(size, align)` is the smallest order whose block holds `max(size, align)` bytes. Allocation and free both call it, so a block returns to the list it came from. A block is naturally aligned to its own size, which satisfies any `align` up to its size.

### Watermarks

| Quantity | Meaning |
|---|---|
| empty (`count == 0`) | Triggers a refill to `low`. |
| `low` | Resting level. After a refill or a drain, `count == low` (when the buddy can supply the blocks). Power of two, so a refill is one buddy block of order `k + log2(low)` split into `low` blocks. |
| `high` | Triggers a drain when `count > high`. The drain removes `count - low` blocks. |

After any buddy interaction the list holds exactly `low` blocks. The next buddy interaction for that order needs `low` net allocations (back to empty) or `high - low + 1` net frees (above high). So at least `min(low, high - low)` operations of that order separate two lock takes. With `high = 2 * low` this is `low`.

Recorded from the allocation profile `bench/2026-12-31-c7g-heap-profile` (task 2.2). Orders 0 to 3 cover 95.4% of allocations, and every order's net live count per core is above `low` at 768 flows, so the defaults are kept. Small_Class decision: yes (70.7% of allocations are 32 bytes or less).

| Order | Block | `low` | `high` | Chunk taken from the buddy | Most resident per core |
|---|---|---|---|---|---|
| 0 | 64 B | 64 | 128 | 4 KiB | 8 KiB |
| 1 | 128 B | 32 | 64 | 4 KiB | 8 KiB |
| 2 | 256 B | 16 | 32 | 4 KiB | 8 KiB |
| 3 | 512 B | 8 | 16 | 4 KiB | 8 KiB |

So at most 32 KiB sits in one core's cache: 128 KiB on the 4-core c7g.xlarge, 6 MiB if all 192 cores were online and full.

### Static memory

One `CorePcp` holds a lock byte, a depth byte, four lists (16 bytes each), `cached_bytes`, and about ten 8-byte counters: under 200 bytes, padded to 256 bytes by the 128-byte alignment (two lines, the same alignment `CachePadded` uses in `percpu.rs`). For 192 cores that is 48 KiB of `.bss`. With `small-classes`, each `CorePcp` also holds two `SmallPool`s (16 bytes each) and a `pooled_bytes` counter (8 bytes): 40 more bytes, still inside the 256-byte bound (asserted at compile time), so the static cost stays 48 KiB. With `heap-stats`, each core also has an `AllocProfile` of about 700 bytes (128 KiB in total), only in that build. These arrays are part of the `HEAP` static, so the allocator never allocates its own state.

### Owner tags (`heap-stats` only)

One byte per 4 KiB page, stored after the buddy's meta table inside each managed region, holds the core id that last refilled a chunk covering that page (255 means untagged: the block came from the buddy directly). A free on core `c` of a cached-order block whose page tag is a different core counts as a remote free. The tag is per page, so it is approximate when a page is split among several chunks or when blocks were allocated directly. The counter exists to make a cross-core pattern visible, not to be exact.

### Small size classes (conditional, H2)

Two classes, 16 B and 32 B, for layouts with `size <= 32` and `align <= 32`: class 16 when `max(size, align) <= 16`, otherwise class 32. The layout at free time names the class, so no per-block header is needed.

```rust
struct SmallPool { head: *mut FreeBlock, count: u32 }   // per core, per class
```

A pool is refilled by taking an order-0 block through the normal order-0 cache path and carving it into 4 pieces (class 16) or 2 pieces (class 32). Pieces never merge back implicitly, so a pool cannot return memory to the buddy by itself. Two rules keep that bounded:

- When a pool holds more than `SMALL_POOL_CAP` pieces (starting assumption 1024), a regroup pass copies the piece addresses into a fixed array on the stack, sorts them (`sort_unstable`, no allocation), and returns every complete group of 4 or 2 aligned pieces to the order-0 cache. The pool keeps the incomplete groups.
- `drain_all` runs the same regroup on every pool, so memory held by pools comes back when it can.

Without the regroup pass, a block allocated on core A and freed on core B would make B's pool grow without bound while A keeps carving new order-0 blocks. With it, growth is bounded by the number of pieces whose siblings are still live.

Cores without a cache (hooks absent, core not online, id at `CACHE_CORES` or more) and the piece/block ambiguity. The free side cannot tell from the layout whether a 16 B or 32 B block is a carved piece or a whole order-0 block. Two wrong answers exist: freeing a piece to the buddy as an order-0 block returns its live siblings, and freeing a whole block as a piece leaks the other 48 bytes and breaks regrouping. The rule removes the ambiguity: with `small-classes`, every layout of 32 bytes or less is a piece, on every core. A core without a cache allocates and frees through one shared orphan pool (a `CorePcp` of its own in `Heap`, with its own `CacheLock`), serving and refilling it with an order-0 block taken straight from the buddy with no lock held. A free of a small layout never reaches the buddy as a block: an online core pushes into its own pool, any other core pushes into the orphan pool, whichever core allocated the piece. Regroup in the orphan pool hands each complete group to the buddy at once (the orphan pool serves no order-0 blocks), after its lock is released. The orphan path costs one extra lock per call on cores without a cache, which are rare; the online-core fast path is unchanged. Without `small-classes` none of this exists.
Stranding. A piece goes into the pool of the core that frees it, so the pieces of one 64 B group freed on different cores sit in different pools and cannot regroup until they meet in one pool. The number of stranded pieces is bounded by the number of remote frees, which `heap_remote_frees` measures under `heap-stats`. Each pool's own regroup still runs at the cap. `drain_all` recovers groups split across pools: under each pool's own cache lock it regroups, then moves the remaining pieces into local stack pools (no lock); after the loop it takes the orphan lock alone, pushes them into the orphan pool, regroups and sends the complete blocks to the buddy. At most one cache lock is held at a time, and never together with the buddy lock. Pieces that still lack siblings stay in the orphan pool, so a drain also relocates them there. The final regroup examines at most `REGROUP_MAX` pieces per pass, so on a very large stranded set one drain may leave some complete groups for the next.
Decision rule (starting assumption, for task 2.2): enable the classes if allocations of 32 bytes or less are at least 25% of all allocations in the profile. The classes save memory and cache density, not lock takes, because the order-0 cache already removes the lock.

## Algorithmic Pseudocode

### Allocation

```rust
unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    let (size, align) = (layout.size(), layout.align());
    let order = PageAllocator::order_for(size, align);
    self.profile_alloc(size, order);                       // heap-stats only
    if let Some(k) = order.filter(|&k| k < CACHED_ORDERS) {
        if let Some(core) = self.cache_core() {            // hook + CACHE_CORES bound, see below
            return self.cache_alloc(core, k, size, align).map_or(null_mut(), NonNull::as_ptr);
        }
    }
    self.alloc_direct(size, align).map_or(null_mut(), NonNull::as_ptr)
}

fn cache_core(&self) -> Option<usize> {
    let hooks = self.hooks()?;                  // None before set_core_hooks
    let core = (hooks.online_core)()?;          // None before the core is online
    (core < CACHE_CORES).then_some(core)
}

fn cache_alloc(&self, core: usize, k: usize, size: usize, align: usize) -> Option<NonNull<u8>> {
    let c = &self.caches[core];
    c.enter(self);                              // in_alloc += 1; heap-checks: IRQ and reentrancy checks
    c.lock.lock();
    if let Some(p) = c.pop(k) {                 // count -= 1, cached_bytes -= size_k, hits += 1
        c.lock.unlock(); c.exit();
        return Some(p);
    }
    c.misses += 1;
    c.lock.unlock();                            // no lock is held while the buddy is used

    let chain = self.refill_chunk(core, k);     // see below; takes and releases the buddy lock
    let Some((first, rest)) = chain else {
        c.exit();
        return self.alloc_direct(size, align);  // buddy again, then drain_all and retry
    };
    c.lock.lock();
    c.push_chain(k, rest);                      // O(1): the chain is linked outside the lock
    c.refills += 1;
    c.lock.unlock();
    c.exit();
    Some(first)
}
```

`refill_chunk` takes the largest chunk the buddy has, up to the target, and links it outside the buddy lock:

```rust
fn refill_chunk(&self, core: usize, k: usize) -> Option<(NonNull<u8>, Chain)> {
    let want = PARAMS[k].low.ilog2() as usize;
    let (chunk, s) = self.with_buddy(|a| {
        for s in (0..=want).rev() {             // halve the chunk under fragmentation, down to one block
            if let Some(p) = a.alloc_order(k + s) { return Some((p, s)); }
        }
        None
    })?;
    // heap-stats: tag the pages of the chunk with `core`.
    // Split outside the lock into 2^s blocks of order k, linked in ascending address order,
    // so successive pops walk the chunk sequentially.
    let first = chunk;
    let rest = link_blocks(chunk + size_k, (1 << s) - 1, k);   // writes one `next` per block
    Some((first, rest))
}
```

**Preconditions:** `core` is online and below `CACHE_CORES`; `k < CACHED_ORDERS`; the caller is not in an interrupt handler.
**Postconditions:** the returned block is a block of order `k`, aligned to its size, not overlapping any live block or any block in any cache or in the buddy. The cache of `core` holds the remaining blocks of the chunk. If the buddy had no block of order `k + s` for any `s`, the result is the failure path.
**Loop invariants (`for s`):** no buddy block has been taken yet.

### Free

```rust
unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
    let Some(nn) = NonNull::new(p) else { return };
    let order = PageAllocator::order_for(layout.size(), layout.align());
    if let Some(k) = order.filter(|&k| k < CACHED_ORDERS) {
        if let Some(core) = self.cache_core() {
            return self.cache_free(core, k, nn);
        }
    }
    self.with_buddy(|a| a.free(nn, layout.size(), layout.align()));   // direct; counts direct_frees
}

fn cache_free(&self, core: usize, k: usize, p: NonNull<u8>) {
    let c = &self.caches[core];
    c.enter(self);
    self.note_remote_free(core, p);             // heap-stats: owner tag compare
    c.lock.lock();
    c.push(k, p);                               // count += 1, cached_bytes += size_k
    let over = c.count(k) > PARAMS[k].high;
    let chain = if over { Some(c.detach(k, c.count(k) - PARAMS[k].low)) } else { None };
    c.lock.unlock();
    if let Some(chain) = chain {                // drain: the buddy lock is taken after the cache lock is released
        self.free_chain(chain, k);              // one buddy lock hold for the whole batch
        c.drains += 1;
    }
    c.exit();
}
```

`detach(k, n)` walks `n` links from the head of the list and cuts the list there. The walk happens under the cache lock and touches only blocks that belong to this cache.

### Drain all and retry

```rust
fn alloc_direct(&self, size: usize, align: usize) -> Option<NonNull<u8>> {
    if let Some(p) = self.with_buddy(|a| a.alloc(size, align)) { return Some(p); }
    let seen = self.drains_started.load(Acquire);        // read after the failure
    loop {
        if self.drain_lock.try_acquire() {
            self.drains_started.fetch_add(1, Release);
            self.drain_all();
            self.drain_lock.release();
            break;
        }
        while self.drain_lock.is_held() { spin_loop(); } // wait for the drain in progress
        // A drain that started after our failure has covered every block cached at its start.
        // A drain that was already running when we failed may have missed blocks cached later.
        if self.drains_started.load(Acquire) != seen { break; }
    }
    self.with_buddy(|a| a.alloc(size, align))            // the one retry
}

pub fn drain_all(&self) -> usize {
    let hi = self.cores_used.load(Relaxed);              // highest cache index used + 1
    let mut n = 0;
    for core in 0..hi {
        let c = &self.caches[core];
        if !c.lock.try_lock_bounded(DRAIN_SPIN_LIMIT) { continue; }   // skip, do not wait forever
        let chains = c.detach_all();                     // every list becomes empty, cached_bytes = 0
        c.drain_all_blocks += chains.total();
        c.lock.unlock();
        n += self.free_chains(chains);                   // one buddy lock hold per cache
        // regroup small pools here when they exist
    }
    n
}
```

**Preconditions:** the caller holds no cache lock and no buddy lock.
**Postconditions:** every block that was in a cache that could be locked is in the buddy's free lists, merged with its buddies where possible. After `drain_all` on a quiescent heap, the buddy's free lists equal those of a buddy that never had a cache and has the same set of live blocks.
**Loop invariants:** the blocks of caches `0..core` have been returned; no block is in two places.

Failure paths that use `alloc_direct`: `GlobalAlloc::alloc` for uncached orders, offline cores, and a failed refill; `Heap::alloc_pages` (the shim's `mmap` and `brk`); `DmaAllocator::alloc`. `brk` tries a large arena and halves it on failure, so each failed attempt runs `drain_all`. The first drain recovers the cached blocks, and later ones find empty caches and cost one pass over the cache locks.

### Reentrancy and panic checks

```rust
fn enter(&self, heap: &Heap) {
    self.in_alloc.store(self.in_alloc.load(Relaxed).wrapping_add(1), Relaxed);
    #[cfg(any(debug_assertions, feature = "heap-checks"))]
    {
        if (heap.hooks().in_irq)()       { (heap.hooks().fatal)("heap: cache path inside irq_entry"); }
        if self.in_alloc.load(Relaxed) > 1 { (heap.hooks().fatal)("heap: reentered allocator"); }
    }
}
```

The kernel image is always built with `--release`, so `debug_assertions` is off there. The `heap-checks` feature turns the checks on in release images. The QEMU smoke build enables it (open question Q2). `fatal` is never a `panic!`.

`in_alloc` is a plain counter on the owner's line. The panic hook reads it to decide whether the panic happened inside the allocator, in which case it halts before the panic machinery allocates the payload.

## Key Functions with Formal Specifications

### `Heap::alloc(layout)` (cached path)

**Preconditions:**
- `layout.size() > 0`.
- The caller is not an interrupt handler.

**Postconditions:**
- Returns null only if, after `drain_all`, no free aligned block of the required order exists.
- A non-null result is aligned to `layout.align()`, has at least `layout.size()` bytes, lies inside a managed region, and overlaps no other live block.
- For an online core with `k < CACHED_ORDERS`, exactly one of `hits` and `misses` increases by one.

### `Heap::dealloc(p, layout)`

**Preconditions:**
- `p` came from `alloc` with the same `layout` and is not freed twice (the same contract as today; double frees are not detected).

**Postconditions:**
- For an online core with `k < CACHED_ORDERS`: `count(k) <= high(k)` on return.
- The block is not returned to a live caller by any other allocation until it is allocated again.

### `Heap::drain_all()`

**Preconditions:** no cache lock or buddy lock held by the caller.
**Postconditions:** as in the pseudocode above. `cached_bytes()` is 0 for every cache that was locked.

### `Heap::free_bytes()`

**Postconditions:** on a quiescent heap, `free_bytes() + (bytes of live blocks, each rounded to its block size) == managed_bytes()`. Under concurrent use the value is approximate (the relaxed reads of other cores' counters can be stale by a few operations).

## Example Usage

```rust
// Kernel init, after HEAP.init and set_stats_hooks:
HEAP.set_core_hooks(CoreHooks { online_core, in_irq, fatal });

// Host test: two simulated cores share one heap.
let heap = Heap::new();
unsafe { heap.init(&[Region { start, len }]).unwrap() };
heap.set_core_hooks(CoreHooks { online_core: || Some(CURRENT.get()), in_irq: || false, fatal: test_fatal });
CURRENT.set(0);
let p = unsafe { heap.alloc(Layout::from_size_align(48, 8).unwrap()) };  // order 0, refill, then hit
CURRENT.set(1);
unsafe { heap.dealloc(p, Layout::from_size_align(48, 8).unwrap()) };      // lands in core 1's cache (a remote free)
assert_eq!(heap.cache_stats(1).cached_frees, 1);
let freed = heap.drain_all();                                             // both caches go back to the buddy
assert_eq!(heap.free_bytes(), heap.managed_bytes());
```

## Correctness Properties

*A property is a characteristic or behavior that should hold true across all valid executions of a system-essentially, a formal statement about what the system should do. Properties serve as the bridge between human-readable specifications and machine-verifiable correctness guarantees.*

### Property 1: Live blocks are valid and intact

*For any* sequence of allocations, frees on any simulated core, core hook changes (a core going from offline to online, or the reverse), `alloc_pages` calls and DMA allocations, every live block is aligned to its requested alignment, holds at least its requested size, lies inside a managed region, overlaps no other live block, and still holds the bytes written to it. A block freed with the layout it was allocated with goes back to the list that its order selects.

**Validates: Requirements 3.4, 3.5, 3.6, 5.5**

### Property 2: Drain restores the canonical buddy state

*For any* sequence of operations, after `drain_all` on a quiescent heap, the buddy's free lists are the same as those of a buddy that has no caches and the same set of live blocks, and every cache reports zero cached bytes. When the live set is empty, the free lists equal the initial free lists and `free_bytes()` equals `managed_bytes()`.

**Validates: Requirements 6.5, 6.8, 9.5**

### Property 3: Allocation fails only when no aligned free block exists

*For any* sequence of operations and any final request (global allocation, `alloc_pages`, or DMA allocation) that returns no block, the managed region contains no aligned, fully free block of the request's order, computed from the live set alone. Equivalently, the drain-and-retry path succeeds wherever a buddy without caches holding the same live set would succeed.

**Validates: Requirements 6.2, 6.3, 6.4, 6.10**

### Property 4: Watermark hysteresis bounds buddy lock takes

*For any* sequence of `n` allocations and frees of one cached order on one core, with enough free memory that every refill is fully satisfied, the number of buddy lock takes (refills plus drains) is at most `1 + n / min(low, high - low)`. An allocation that finds a non-empty list, and a free that leaves the count at or below `high`, take no buddy lock.

**Validates: Requirements 3.1, 3.2, 4.5**

### Property 5: Cache bounds and accounting

*For any* sequence of operations, after every operation each list count is at most `high` for its order, each core's cached bytes equal the sum over its lists of `count * block size` and do not exceed the sum of `high * block size`, and `free_bytes()` plus the bytes of live blocks (each rounded to its block size) equals `managed_bytes()`.

**Validates: Requirements 4.3, 4.4, 6.1, 9.4, 9.6**

### Property 6: Bypass leaves the caches unchanged

*For any* allocation or free whose order is above the largest cached order, or whose calling core is not online, or whose core id is at least `CACHE_CORES`, or that is made while no core hooks are installed, no cache list, cache counter or cached byte count changes. Only the buddy and the direct counters change.

**Validates: Requirements 3.3, 5.1, 5.2, 5.3**

### Property 7: Counter consistency and free placement

*For any* sequence of operations, for each core the hit count plus the miss count equals the number of cached-order allocations that the core made while online, and a cached-order free on a core increases that core's list count by one (before any drain) and changes no other core's list.

**Validates: Requirements 8.1, 10.1, 10.3**

### Property 8: Ticket lock grants in arrival order to one holder

*For any* interleaving of arrivals and releases, and any starting value of the ticket counters (including values within a few steps of `u32::MAX`), the lock has at most one holder at any time and grants the lock to waiters in the order in which they took their tickets.

**Validates: Requirements 2.1, 2.2, 2.3**

### Property 9: Profile counters match the operations

*For any* sequence of allocations and frees with the `heap-stats` feature, the per-order allocation and free counters of a core equal the counts of operations by order on that core (orders 11 and above counted together), and the four size bucket counts sum to the order-0 allocation count.

**Validates: Requirements 1.1, 1.2, 1.3**

### Property 10: Small classes return valid, recoverable pieces (conditional)

*For any* sequence of small allocations and frees with the Small_Classes enabled, each piece is aligned to its class size, disjoint from every other live block and inside a managed region, the class is chosen by the larger of size and alignment (16 B class for at most 16, 32 B class otherwise), and after Regroup or `drain_all` every complete aligned group of free pieces is back in the order-0 cache or the buddy.

**Validates: Requirements 11.2, 11.4, 11.5, 11.6, 11.7**

## Error Handling

### Out of memory with memory held in caches

**Condition:** the buddy cannot satisfy a request but caches hold blocks.
**Response:** `drain_all`, then one retry. The retry result is final.
**Recovery:** the drained blocks are in the buddy, merged, so large blocks are available again. Each core refills its cache on its next miss.

### Genuine out of memory

**Condition:** the retry after `drain_all` fails.
**Response:** `alloc` returns null. `std` calls the alloc-error hook, which logs size and alignment with `write_fmt_fault` and halts. The hook allocates nothing and takes no heap lock.
**Recovery:** none, as today.

### Cache lock not acquired during a drain

**Condition:** `try_lock_bounded` gives up (the owner halted inside a cache critical section, or is in a long one).
**Response:** the cache is skipped and the drain continues. The skipped blocks stay cached.
**Recovery:** the next drain tries again. If the core is halted, its cached blocks are lost, and so is the core.

### Allocation in an interrupt handler

**Condition:** the cache path runs inside `irq_entry` (a bug: no handler allocates today).
**Response:** with `heap-checks` or debug assertions, `fatal` halts with a message. Without them the result is undefined: a handler that preempts a cache operation on the same core can corrupt the list or spin forever on the cache lock.
**Recovery:** none. This is a programming error. The rule stays in the module documentation of `Heap`, and the QEMU smoke test runs with `heap-checks`.

### Panic inside the allocator

**Condition:** a panic while `in_alloc != 0` on the panicking core.
**Response:** the panic hook prints one line and halts before unwinding. The cache code itself has no panicking construct (decision H7), so this covers the buddy code and any future mistake.

### Reentry through the panic payload

**Condition:** a panic elsewhere allocates its payload while the same core is inside a cache operation.
**Response:** cannot happen when the panic is raised outside the allocator. A panic raised inside it halts first (above).

### Remote free

**Condition:** a block allocated on core A is freed on core B.
**Response:** the block goes into B's cache. With `heap-stats`, B's `remote_frees` counter increases if the page tag names another core.
**Recovery:** none needed. A high count with a growing B cache and a starved A cache would mean the pattern changed (decision H8).

### Core not online or above `CACHE_CORES`

**Condition:** `online_core()` returns `None`, or the id is at least `CACHE_CORES`.
**Response:** the allocation and the free go to the buddy directly and count as `direct_allocs` and `direct_frees`.

## Testing Strategy

### Unit testing

- `ticket.rs`: uncontended lock and unlock; `ahead` value for a second arrival; wrap-around at `u32::MAX`; two threads incrementing a shared counter under the lock.
- `PageAllocator`: `alloc_order` and `free_order` against `alloc` and `free` (same blocks, same free lists); owner tag storage and region sizing with `heap-stats`.
- `cache.rs`: the compile-time parameter checks (each rule has a `const` assertion; a test documents the rules by evaluating the same predicate on sample tables); `refill_chunk` splits into `2^s` blocks, ascending, aligned, disjoint; `detach(k, n)` cuts exactly `n` blocks; chunk halving when the buddy is fragmented.
- `Heap`: hooks absent (everything direct); offline core (direct); core id 192 (direct); `alloc` with `align` larger than `size` maps to the right order; order 4 and above is direct; `alloc_pages` after the cache holds the last free page (drain and retry); `DmaAllocator::alloc` under the same condition.
- Remote free example: allocate on core 0, free on core 1 with `heap-stats`, check `remote_frees` on core 1 only.
- Reentrancy (with `heap-checks`): a test `fatal` hook that panics, `in_irq` returning true, expecting the hook call; a second call of `enter` without `exit`.
- `quack-app`: `HEAP_NAMES` length, mirror deltas, heartbeat prefix unchanged.

### Property-based testing

**Property test library:** `proptest` (already a dev-dependency of `quack-mem`). Minimum 100 cases per property. Each test carries the tag `Feature: heap-pcp, Property N: <title>`.

The host harness is a reference model of a heap. It keeps the set of live blocks (address, size, align, fill byte) and simulates cores with a thread-local current-core variable behind the `online_core` hook. It generates sequences of operations (allocate with a size and align on a core, free a random live block on a random core, `drain_all`, `alloc_pages`, a DMA allocation). It checks:

- every live block is inside the managed region, aligned, and disjoint from all others, and its contents still hold the fill byte it was given (cache links never overwrite live memory);
- after freeing everything and `drain_all`, the buddy's free lists equal the initial free lists and `free_bytes() == managed_bytes()`;
- a request that returns `None` has no aligned, fully free block of its order anywhere in the region, computed from the live set alone;
- for one core and one order with ample memory, `refills + drains <= 1 + n / min(low, high - low)` for any sequence of `n` operations.

PBT does not apply to the kernel glue (`online_core`, IRQ guard, panic hook), MMIO-free hardware behavior, or the c7g measurements. Those use smoke tests and benchmarks. A multi-threaded stress test (4 threads, random operations including cross-thread frees and periodic `drain_all`, then the recovery check) complements the single-threaded model, because the model cannot show lock-ordering mistakes.

### Integration testing

- QEMU smoke with `heap-checks` enabled and 1 and 4 cores: the existing HTTP/3 request still passes, and the console shows no `heap:` fatal line.
- `cargo test -p quack-mem --features heap-stats` and without it.
- Lint run: `clippy` with the panic-freedom lints denied on `cache.rs`, `ticket.rs` and `small.rs`.

### Hardware validation

`bench/2026-12-31-c7g-heap-cache/` follows the pattern of `c7g-per-core` (same load steps, same flows, same `analyze.py` columns). Runs: baseline (current lock), ticket lock only, caches without `heap-stats`, caches with `heap-stats`. Each run records requests per second per core, awake microseconds per request, buddy lock acquisitions per request, hit rate, refills and drains per request, lock wait share, and `remote_frees`.

## Performance Considerations

- **Expected effect.** With `low = 64` for order 0, a buddy lock take happens at most once per 64 net operations of an order. If the 173 operations per request spread over orders 0 to 3 as assumed, the buddy is taken a handful of times per request instead of 173, and the cores stop waiting on each other. The c7g run records the real number; the design targets a lock wait share below 10% of awake time (from 67 to 87%), and a per-core throughput spread close to equal.
- **Fast-path cost.** A cached operation is: a hook call (`online_core`: one `mrs`, two loads), one atomic swap on the cache line of the core, a list pop or push, three plain counter writes, one release store. The swap is uncontended and on a line no other core writes. The `heap-stats` build adds no clock read to this path.
- **Hook call.** `online_core` is an indirect call. If the profile of the fast path shows it, `Heap` can become generic over a core-id type (open question Q6).
- **Lock hold time.** A drain frees up to `high - low` blocks in one hold (64 for order 0). Each free does the buddy merge loop, at most `log2(low)` steps. That is the price of taking the lock once.
- **Fairness.** The ticket lock serves refills, drains, large allocations and `mmap` in arrival order. A core cannot be skipped for many turns.
- **Memory held in caches.** At most `sum(high * block size)` per online core (32 KiB with the starting table). Blocks in caches cannot merge, so a cached block can keep a 4 KiB chunk split for as long as it stays cached. `drain_all` is the release valve.
- **Cost of the profile build.** The `heap-stats` counters for the profile are plain increments under no lock (single writer per core). The timing reads are only on refill, drain and lock paths.
- **`realloc`.** The default `GlobalAlloc::realloc` does allocate, copy and free, and now uses the caches for small blocks. An in-place `realloc` for blocks that already fit is not part of this spec.

## Security Considerations

- A cached block is free memory holding a `next` pointer in its first 8 bytes, as the buddy's `Node` does today. A use-after-free write can corrupt a link, and the next allocation from that list returns an attacker-chosen address. The buddy has the same weakness for its `prev`/`next` links. This spec does not add detection for double frees or use-after-free. With `heap-checks`, the cache validates the link before use (aligned to the block size and inside a managed region) and calls `fatal` on a mismatch. Production images do not pay for that check.
- Freed blocks keep their old contents, as today. Code that allocates secrets must clear them before freeing, unchanged.
- The cache and drain code runs no input-dependent parsing. Its only untrusted input is the layout, which is already checked by `order_for` (overflow returns `None`).

## Dependencies

- No new crates. `proptest` (dev) is already a dev-dependency of `quack-mem`.
- `quack-kernel` provides `online_core`, the IRQ guard, and the halt function. `quack-app` provides the stats names and the heartbeat suffix.
- Existing features: `heap-stats` (`quack-mem`, `quack-kernel`, `quack-app`). New feature: `heap-checks`, forwarded the same way: `quack-mem/heap-checks`, `quack-kernel/heap-checks`, `quack-app/heap-checks`.
- Reference: Linux `mm/page_alloc.c` per-CPU page lists (`free_unref_page`, `rmqueue_pcplist`, `drain_all_pages`), with `high` and `batch` fields. This design uses `low` as the resting level instead of a separate `batch`.
- Existing specs and measurements: `bench/2026-12-31-c7g-heap-lock`, `bench/2026-12-31-c7g-per-core`, `.kiro/specs/stack-guard-pages` (stack and per-core layout), `.kiro/specs/ena-interrupts` (interrupt handler rules: the LPI and timer branches set flags only).

## Observability

Counters per core, single-writer, updated with relaxed loads and stores:

| Counter | Counts |
|---|---|
| `heap_hits` | Cached-order allocations served from the list. |
| `heap_misses` | Cached-order allocations that found the list empty. |
| `heap_refills` | Refills that completed (each takes the buddy lock once). |
| `heap_drains` | Drains above the high watermark (each takes the buddy lock once). |
| `heap_drain_all_blocks` | Blocks removed from this core's cache by `drain_all`, by any core. |
| `heap_direct_allocs` | Allocations that bypassed the cache (large order, offline core, failed refill). |
| `heap_remote_frees` | Frees of blocks whose page tag names another core (`heap-stats`). |
| `heap_refill_ns`, `heap_drain_ns` | Time in refill and drain, including lock wait (`heap-stats`). |

The hit rate is `hits / (hits + misses)`, computed by the reader. `cached_frees` and `direct_frees` are kept in `CacheStats` for the tests and the heartbeat. With `heap-stats`, each core also counts allocations and frees by block order and allocations by raw size, for the profile:

- `heap_alloc_o0` to `heap_alloc_o11` (order 11 counts orders 11 and above) and `heap_free_o0` to `heap_free_o11`.
- `heap_alloc_sz8`, `heap_alloc_sz16`, `heap_alloc_sz32`, `heap_alloc_sz64`: allocations of 1 to 8, 9 to 16, 17 to 32, and 33 to 64 bytes. Their sum equals `heap_alloc_o0`.

The profile counters are registered only in `heap-stats` builds (a separate `HEAP_PROFILE_NAMES` mirror set), because 28 more names on 192 cores would be a large registry for a debug aid.

The heartbeat line keeps its prefix and the existing suffix from `ena-interrupts`. It appends `; heap hit <percent>% cached <KiB> KiB refills <R> drains <D>` after the existing fields.

## Open Questions

| # | Question | How the design copes | How it gets answered |
|---|----------|----------------------|----------------------|
| Q1 | What does the uncontended cache lock cost on Graviton 3 per operation, and is it visible in throughput? | Decision H4a. The lock is a swap and a store on an owner-only line. | Task 11 compares against a build where the lock is compiled out (single-core builds only, as a measurement aid). If the cost matters, revisit with the owner-flag scheme, accepting its idle-core problem. |
| Q2 | Should the QEMU smoke build enable `heap-checks`? The kernel image is always `--release`, so debug assertions do not run there. | `heap-checks` is a separate feature, off in production images. | Recommended: `xtask qemu` and the smoke test enable it. Decide in task 4.4. |
| Q3 | How exact must remote-free counting be? Tags are per 4 KiB page, and direct allocations have none. | The counter is documented as approximate. | Compare `heap_remote_frees` with expectations on c7g (ARP forwarding, DHCP). If it is noisy, tag per chunk instead. |
| Q4 | Threshold for the 16 B and 32 B classes. The design uses 25% of allocations at 32 bytes or less. | Decision H2 is conditional. | Task 2.2 records the profile and the decision. |
| Q5 | Do any hot objects cross cores more than rarely (Tokio, hyper, quiche under `LocalSet`)? | Decision H8, with the counter. | `heap_remote_frees` from the c7g run. |
| Q6 | Is the `online_core` hook call visible? | An indirect call per operation. | Measure the hit path. If needed, make `Heap` generic over a core-id provider. |
| Q7 | Is `DRAIN_SPIN_LIMIT = 65536` the right bound? | A skipped cache loses only an optimization. | Record skips in a counter during the c7g run (expected zero). |
| Q8 | Memory held by caches on machines with many cores (6 MiB worst case at 192 cores, 32 KiB each). | `PARAMS` can shrink per order after the profile. | Task 2.2 looks at peak net live blocks per order. |

**Answers (task 11.3).** The c7g run answers Q5 (remote frees are 6 to 12% of cache frees at 512 and 768 flows; H8 stands) and partly Q3 (counts are large and regular, exactness not verified). Q1 and Q6 were not measured, and Q7 was not exercised (no skip counter, `drain_all` never returned a block). Q2, Q4 and Q8 are not covered by that run. The numbers and the reasoning are in `bench/2026-12-31-c7g-heap-cache/README.md`, section "Decision (requirement 13.4)".

## Interaction with Existing Decisions

- **Per-core shards (`quack-unikernel` D4):** the caches follow the shard model: one owner per cache, no cross-core traffic on the hot path.
- **Zero-copy path (`c7g-zero-copy`):** packet buffers stay in ENA DMA slots. The caches affect only general objects.
- **`ena-interrupts`:** the rule "interrupt handlers do not allocate" is now checked. The LPI and timer branches set flags only, as that spec requires.
- **`stack-guard-pages`:** a fault on a core stack halts through the fault handler, not through the allocator. The panic hook change only adds a condition.
- **`heap-stats` (existing):** the feature keeps its meaning for the buddy lock (acquisitions, contention, spins, wait, hold) and gains the profile, timing of refills and drains, and owner tags.
