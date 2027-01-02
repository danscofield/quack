# Requirements Document

## Introduction

QUACK has one heap: a buddy allocator behind one spin lock. On c7g.xlarge with four cores, HTTP/3 requests for 1 KiB top out at about 36k requests per second. Each request takes the heap lock about 173 times, about 20% of acquisitions are contended, and cores spend 67% to 87% of their awake time waiting for it. The spin lock is unfair: one core is served at twice the rate of the others, and the favoured core changes between boots.

This feature adds per-core caches in front of the buddy allocator for a few low block orders, with batched refill and drain, delayed coalescing with a drain-all-and-retry on every allocation failure, a ticket lock for the buddy, rules that keep the caches safe (online cores only, no allocation in interrupt handlers, halt instead of unwind inside the allocator), and per-core instrumentation published through the existing stats path. It starts with an allocation profile that decides the cached orders, the watermarks and whether sub-64-byte size classes are needed. It follows the design in `design.md`.

Assumptions:

- Packet buffers are already off the heap. The hot allocations are general objects from quiche, HTTP/3, Axum and Tokio.
- Each core runs its own Tokio `LocalSet`, so blocks are freed on the core that allocated them. Cross-core objects are rare.
- The kernel image is built with `--release`, so debug assertions are off unless the `heap-checks` feature is enabled.
- Cache parameters named in this document (cached orders 0 to 3, `low` and `high` values, the 25% small-class threshold) are starting assumptions, replaced by the values recorded in Requirement 1 and task 2.2.

## Glossary

- **Heap**: The `Heap` type of `quack-mem`. It is the Rust global allocator, and it serves `alloc_pages`, `free_pages` and the DMA_Allocator.
- **Buddy_Allocator**: The `PageAllocator` of `quack-mem`. Blocks are `GRANULE << order` bytes (`GRANULE` is 64 bytes, 32 orders).
- **Ticket_Lock**: A lock that serves waiters in arrival order, built from a next-ticket counter and a now-serving counter.
- **Core_Cache**: The per-core state in the Heap that holds free blocks of the cached orders for one core.
- **Cached_Order**: A block order served through the Core_Cache. The starting assumption is orders 0 to 3 (64 B to 512 B).
- **Low_Watermark**: The resting level `low` of one Cached_Order. A refill fills the list to it and a drain trims the list to it.
- **High_Watermark**: The level `high` of one Cached_Order. A free that makes the count exceed it triggers a drain.
- **Refill**: The transfer of blocks from the Buddy_Allocator into a Core_Cache, as one block of order `k + log2(low)` split locally.
- **Drain**: The transfer of blocks from a Core_Cache back to the Buddy_Allocator.
- **Drain_All**: The operation that drains every Core_Cache.
- **Cache_Lock**: The per-cache lock that the owning core takes on each cached operation and that a draining core takes with a bounded spin.
- **Online_Core**: A core for which `setup_core` has stored `TPIDR_EL1` and set `PerCpu::online`.
- **Failure_Path**: The sequence of Drain_All followed by one retry of the buddy allocation, used after any failed allocation.
- **Remote_Free**: A free of a cached-order block whose owner tag names a core other than the freeing core.
- **Owner_Tag**: A byte per 4 KiB page that records the core that last refilled a chunk covering the page (`heap-stats` only).
- **Profile_Counters**: The per-core allocation and free counts by order, and the allocation counts by raw size bucket (`heap-stats` only).
- **Small_Class**: A 16 B or 32 B size class carved from order-0 blocks (conditional feature).
- **Regroup**: The pass that returns complete groups of small pieces to the order-0 cache.
- **Interrupt_Handler**: The `irq_entry` function in `quack-kernel/src/platform.rs` and everything it calls.
- **Panic_Hook**: The hook installed by `install_panic_hook` in `quack-kernel/src/runtime.rs`.
- **Alloc_Error_Hook**: The hook installed by `mm::init` through `std::alloc::set_alloc_error_hook`.
- **DMA_Allocator**: The `DmaAllocator` of `quack-mem`.
- **Shim_Memory**: The `mmap` and `brk` code in `quack-shim` that calls `Heap::alloc_pages` and `Heap::free_pages`.
- **Poller**: The per-core network poller in `quack-app/src/poller.rs`.
- **Stats_Registry**: The `StatsRegistry` of `quack-counters`.
- **Heartbeat**: The per-core log line the Poller writes every 10 seconds.
- **Test_Harness**: The host-side reference model and operation generators in `quack-mem/tests/`.
- **Bench_Record**: A directory under `bench/` with scripts, raw results and a README, in the style of `bench/2026-12-31-c7g-heap-lock`.

## Requirements

### Requirement 1: Allocation profile

**User Story:** As a performance engineer, I want per-order and per-size allocation counts from a real benchmark run, so that the cached orders, the watermarks and the need for small size classes come from evidence.

#### Acceptance Criteria

1. WHERE the `heap-stats` feature is enabled, THE Heap SHALL count each allocation by block order on the allocating core, with orders 0 to 10 counted individually and orders 11 and above counted together.
2. WHERE the `heap-stats` feature is enabled, THE Heap SHALL count each free by block order on the freeing core with the same order buckets.
3. WHERE the `heap-stats` feature is enabled, THE Heap SHALL count allocations of 1 to 8, 9 to 16, 17 to 32 and 33 to 64 bytes on the allocating core, so that the sum of the four counts equals the count of order-0 allocations.
4. WHERE the `heap-stats` feature is enabled, THE Poller SHALL publish the Profile_Counters as `core<N>_heap_alloc_o<k>`, `core<N>_heap_free_o<k>` and `core<N>_heap_alloc_sz<bucket>` counters.
5. THE Bench_Record `bench/2026-12-31-c7g-heap-profile` SHALL contain the script, the raw results, the per-order and per-size tables for each core, and the chosen Cached_Orders, watermarks and Small_Class decision.

### Requirement 2: Ticket lock

**User Story:** As a service owner, I want the buddy lock to serve cores in arrival order, so that one core is not favoured over the others.

#### Acceptance Criteria

1. THE Ticket_Lock SHALL grant the lock to waiting cores in the order in which they took their tickets.
2. THE Ticket_Lock SHALL allow at most one holder at a time.
3. WHEN the ticket counter passes `u32::MAX`, THE Ticket_Lock SHALL continue to grant the lock in arrival order.
4. THE Heap SHALL protect every access to the Buddy_Allocator with the Ticket_Lock.
5. WHERE the `heap-stats` feature is enabled, THE Heap SHALL record as spins the number of tickets ahead at arrival, and SHALL count an acquisition as contended when that number is not zero.

### Requirement 3: Per-core cache service

**User Story:** As a service owner, I want small allocations and frees served from the calling core's own cache, so that cores stop taking a shared lock for each of them.

#### Acceptance Criteria

1. WHEN an Online_Core allocates a block of a Cached_Order and its list is not empty, THE Heap SHALL return a block from that core's list without taking the buddy lock.
2. WHEN an Online_Core frees a block of a Cached_Order, THE Heap SHALL push the block onto that core's list without taking the buddy lock, unless the list count then exceeds the High_Watermark.
3. THE Heap SHALL serve allocations of an order above the largest Cached_Order, DMA_Allocator allocations, `alloc_pages` and `free_pages` directly from the Buddy_Allocator.
4. THE Heap SHALL compute the block order of a request from its size and alignment with one function, used by both allocation and free.
5. THE Heap SHALL return blocks that are aligned to the requested alignment, hold at least the requested size, lie inside a managed region, and overlap no other live block.
6. THE Heap SHALL keep the contents of every live block unmodified by cache operations.
7. THE Heap SHALL define the Cached_Orders and their watermarks in one table with compile-time checks that `low` is a power of two, that `low` is less than `high`, that the chunk order `k + log2(low)` is below the number of buddy orders, and that no Cached_Order exceeds the page order.

### Requirement 4: Batched refill and drain with watermarks

**User Story:** As a service owner, I want cores to take the shared lock in batches with hysteresis, so that a core that oscillates at a boundary does not take the lock on every operation.

#### Acceptance Criteria

1. WHEN an allocation of a Cached_Order finds the list empty, THE Heap SHALL refill the list by taking one block of order `k + log2(low)` from the Buddy_Allocator and splitting it into `low` blocks of order `k` outside the buddy lock.
2. IF the Buddy_Allocator has no block of order `k + log2(low)`, THEN THE Heap SHALL retry with successively halved chunks down to a single block of order `k`.
3. WHEN a free makes the list count exceed the High_Watermark, THE Heap SHALL detach blocks until the count equals the Low_Watermark and SHALL return them to the Buddy_Allocator under one buddy lock hold.
4. THE Heap SHALL keep the count of every list at or below the High_Watermark after each operation completes.
5. WHILE the Buddy_Allocator has enough free memory to satisfy every refill, THE Heap SHALL take the buddy lock for one core and one order at most `1 + n / min(low, high - low)` times during any sequence of `n` allocations and frees of that order.
6. THE Heap SHALL NOT hold a Cache_Lock while it takes the buddy lock, and SHALL NOT hold the buddy lock while it takes a Cache_Lock.

### Requirement 5: Core identity

**User Story:** As a kernel developer, I want a core to use its cache only once it is online, so that an early secondary core never shares core 0's cache.

#### Acceptance Criteria

1. WHILE a core is not an Online_Core, THE Heap SHALL serve that core's allocations and frees directly from the Buddy_Allocator.
2. WHILE no core hooks are installed, THE Heap SHALL serve every allocation and free directly from the Buddy_Allocator.
3. IF the id of an Online_Core is not below `CACHE_CORES`, THEN THE Heap SHALL serve that core's allocations and frees directly from the Buddy_Allocator.
4. THE Kernel_Runtime SHALL report a core as online to the Heap only after `setup_core` has stored `TPIDR_EL1` and set `PerCpu::online` for that core.
5. THE Heap SHALL accept a block of a Cached_Order into any Core_Cache regardless of whether the block came from a Core_Cache or directly from the Buddy_Allocator.

### Requirement 6: Delayed coalescing and drain on failure

**User Story:** As a service owner, I want cached blocks returned to the buddy whenever an allocation would otherwise fail, so that caching never causes an out-of-memory error that the plain buddy would not have.

#### Acceptance Criteria

1. THE Buddy_Allocator SHALL treat blocks held in a Core_Cache as allocated.
2. IF a buddy allocation fails in the global allocator path, THEN THE Heap SHALL perform the Failure_Path.
3. IF a buddy allocation fails in `alloc_pages`, THEN THE Heap SHALL perform the Failure_Path.
4. IF a buddy allocation fails in the DMA_Allocator, THEN THE Heap SHALL perform the Failure_Path.
5. WHEN the Heap performs Drain_All, THE Heap SHALL take each Core_Cache's lock with a bounded spin, detach every list, release the lock, and return the detached blocks to the Buddy_Allocator.
6. IF a Cache_Lock is not acquired within the spin bound, THEN THE Heap SHALL skip that Core_Cache and continue with the next.
7. WHILE a Drain_All started by another core is running, THE Heap SHALL wait for it to finish instead of starting a second one, and SHALL perform its own Drain_All when the drain it waited for had started before its allocation failed.
8. WHEN Drain_All completes on a quiescent Heap, THE Buddy_Allocator SHALL hold the same free lists as a Buddy_Allocator that has no caches and the same set of live blocks.
9. IF the retry after Drain_All fails, THEN THE Heap SHALL report the failure to the caller, and THE Alloc_Error_Hook SHALL log the size and alignment and halt the core.
10. WHEN a failed buddy allocation is followed by Drain_All, THE Heap SHALL fail the allocation only if the region holds no aligned, fully free block of the requested order.

### Requirement 7: Reentrancy and panic safety

**User Story:** As a kernel developer, I want the allocator to halt cleanly instead of corrupting itself when a rule is broken, so that a bug shows up as a message, not as memory corruption.

#### Acceptance Criteria

1. THE Interrupt_Handler SHALL complete without calling the Heap.
2. WHERE the `heap-checks` feature or debug assertions are enabled, IF the cache path runs while the core is inside the Interrupt_Handler, THEN THE Heap SHALL call the fatal hook, which halts the core.
3. WHERE the `heap-checks` feature or debug assertions are enabled, IF a Heap operation starts while the same core is already inside a Heap operation, THEN THE Heap SHALL call the fatal hook.
4. THE Core_Cache code SHALL contain no panicking construct, enforced by lints that deny indexing, unwrap, expect, panic and unchecked arithmetic in the cache, ticket lock and size class modules.
5. IF an invariant check in the cache code fails, THEN THE Heap SHALL call the fatal hook instead of panicking.
6. IF a panic is raised while the panicking core is inside a Heap operation, THEN THE Panic_Hook SHALL print one line and halt the core without unwinding.
7. THE Alloc_Error_Hook SHALL neither allocate nor take a Heap lock, and SHALL halt the core.
8. WHERE the `heap-checks` feature is enabled, THE Heap SHALL validate that the link of a popped block is aligned to the block size and inside a managed region, and SHALL call the fatal hook on a mismatch.

### Requirement 8: Remote frees

**User Story:** As a performance engineer, I want to see how often a block is freed on a different core than the one that got it, so that a future allocate-here, free-there pipeline is visible before it becomes a problem.

#### Acceptance Criteria

1. WHEN an Online_Core frees a block of a Cached_Order, THE Heap SHALL push the block onto the freeing core's list regardless of which core allocated it.
2. WHERE the `heap-stats` feature is enabled, WHEN a Refill takes a chunk for a core, THE Heap SHALL record that core as the Owner_Tag of every page the chunk covers.
3. WHERE the `heap-stats` feature is enabled, WHEN a core frees a block of a Cached_Order whose page has an Owner_Tag naming a different core, THE Heap SHALL increase that core's remote free counter by one.
4. WHERE the `heap-stats` feature is enabled, WHEN a block of a Cached_Order is freed on its tagged core or on a page without an Owner_Tag, THE Heap SHALL leave the remote free counter unchanged.

### Requirement 9: Static memory and accounting

**User Story:** As a kernel developer, I want a known, static memory cost for the caches and a free-bytes figure that includes cached blocks, so that nothing has to allocate for the allocator and the figure stays meaningful.

#### Acceptance Criteria

1. THE Heap SHALL hold all per-core cache state in static storage sized for `CACHE_CORES` cores.
2. THE Core_Cache state of one core SHALL occupy at most 256 bytes, excluding the `heap-stats` data.
3. THE Kernel_Runtime SHALL assert at compile time that `CACHE_CORES` is at least `MAX_CORES`.
4. THE Heap SHALL report `free_bytes` as the bytes free in the Buddy_Allocator plus the bytes of blocks held in Core_Caches.
5. WHEN all live blocks have been freed and Drain_All has completed, THE Heap SHALL report `free_bytes` equal to `managed_bytes`.
6. THE Core_Cache of one core SHALL hold at most the sum over Cached_Orders of `high * block size` bytes.
7. THE design document SHALL state the static cost (48 KiB for 192 cores) and the per-core cache bound.

### Requirement 10: Instrumentation and publication

**User Story:** As an operator, I want per-core hit, miss, refill, drain and remote-free counts in the normal stats output, so that I can check the hit rate and lock use before changing anything else.

#### Acceptance Criteria

1. THE Heap SHALL count per core the cache hits, misses, refills, drains, blocks removed by Drain_All, direct allocations and direct frees.
2. THE Heap SHALL update each counter with a relaxed load and a relaxed store by the single writing core, without an atomic read-modify-write, a fence or a clock read on the cached allocation and free path.
3. WHEN an Online_Core allocates a block of a Cached_Order, THE Heap SHALL count exactly one of a hit and a miss.
4. WHERE the `heap-stats` feature is enabled, THE Heap SHALL read the clock only in the refill, drain and lock paths, and SHALL accumulate refill and drain ticks.
5. THE Poller SHALL publish the counters in the Stats_Registry as `core<N>_heap_hits`, `core<N>_heap_misses`, `core<N>_heap_refills`, `core<N>_heap_drains`, `core<N>_heap_drain_all_blocks`, `core<N>_heap_direct_allocs`, `core<N>_heap_remote_frees`, `core<N>_heap_refill_ns` and `core<N>_heap_drain_ns`.
6. THE Poller SHALL keep the existing `core<N>_heap_acquires`, `core<N>_heap_contended`, `core<N>_heap_spins`, `core<N>_heap_wait_ns` and `core<N>_heap_hold_ns` counters, which describe the buddy lock.
7. THE Poller SHALL append the hit rate, the cached KiB, the refill count and the drain count to the end of the Heartbeat line, and SHALL keep the existing prefix unchanged.
8. THE Heap SHALL expose `cache_stats(core)` and `cached_bytes()` for the Poller and the tests.

### Requirement 11: Small size classes (conditional)

**User Story:** As a performance engineer, I want 16 B and 32 B classes only if the profile shows many such allocations, so that the extra layer is added only when it pays.

#### Acceptance Criteria

1. THE Bench_Record of Requirement 1 SHALL record whether allocations of 32 bytes or less are at least 25% of all allocations, and SHALL state the Small_Class decision.
2. WHERE the Small_Classes are enabled, WHEN an Online_Core allocates a layout with size and alignment of at most 32 bytes, THE Heap SHALL serve it from the 16 B class when the larger of size and alignment is at most 16 bytes and from the 32 B class otherwise.
3. WHERE the Small_Classes are enabled, WHEN a class list is empty, THE Heap SHALL obtain an order-0 block through the order-0 cache path and carve it into 4 pieces (16 B class) or 2 pieces (32 B class).
4. WHERE the Small_Classes are enabled, THE Heap SHALL determine the class of a freed piece from its layout, without a per-block header.
5. WHERE the Small_Classes are enabled, WHEN a class list holds more than `SMALL_POOL_CAP` pieces, THE Heap SHALL run Regroup, which returns every complete aligned group of pieces to the order-0 cache.
6. WHERE the Small_Classes are enabled, WHEN Drain_All runs, THE Heap SHALL run Regroup on every class list.
7. WHERE the Small_Classes are enabled, THE Heap SHALL return pieces that are aligned to their class size, disjoint from every other live block, and inside a managed region.

### Requirement 12: Host verification against a reference model

**User Story:** As a developer, I want the caches and the buddy checked against a reference allocator model on the host, so that allocator bugs are found before they reach hardware.

#### Acceptance Criteria

1. THE Test_Harness SHALL simulate multiple cores on the host through the core hooks and SHALL generate sequences of allocations, frees (on any core), Drain_All calls, `alloc_pages` calls and DMA_Allocator allocations.
2. THE Test_Harness SHALL check that live blocks never overlap, are aligned, lie inside the managed region, and keep the bytes written to them.
3. THE Test_Harness SHALL check that after all blocks are freed and Drain_All has run, the Buddy_Allocator free lists equal the initial free lists and `free_bytes` equals `managed_bytes`.
4. THE Test_Harness SHALL check that a request that fails after the Failure_Path has no aligned, fully free block of its order in the region, computed from the live set alone.
5. THE Test_Harness SHALL check the lock-take bound of Requirement 4.5 for single-core sequences of one order with ample memory.
6. THE Test_Harness SHALL check that `free_bytes` plus the bytes of live blocks equals `managed_bytes` after every operation of a single-threaded sequence.
7. THE Test_Harness SHALL check that allocations and frees by a core that is not online, or by a core id at or above `CACHE_CORES`, change no Core_Cache counter or list.
8. THE Test_Harness SHALL check that the hits plus the misses of each core equal its cached-order allocations, and that each list count stays at or below the High_Watermark.
9. THE Test_Harness SHALL include a multi-threaded stress test with cross-thread frees and periodic Drain_All that ends with the recovery check of criterion 3.

### Requirement 13: Hardware measurement

**User Story:** As a service owner, I want the effect measured on c7g.xlarge with and without `heap-stats`, so that I know what the change gained and what it still costs.

#### Acceptance Criteria

1. THE Bench_Record `bench/2026-12-31-c7g-heap-cache` SHALL contain a script that follows the `bench/2026-12-31-c7g-per-core/bench.sh` pattern (same instance type, load steps and flow counts) and an analysis script.
2. THE Bench_Record SHALL contain one run with the caches and without `heap-stats`, one run with the caches and with `heap-stats`, and one run of the baseline build for comparison.
3. THE README of the Bench_Record SHALL report per core the requests per second, the awake microseconds per request, the buddy lock acquisitions per request, the hit rate, the refills and drains per request, the lock wait share of awake time, and the remote frees.
4. THE README of the Bench_Record SHALL state whether the hit rate and the lock wait share justify a finer-grained design, and SHALL record that decision before any such design is started.

### Requirement 14: Allocation-count reduction (later, optional)

**User Story:** As a performance engineer, I want to know which call sites make the roughly 173 allocations per request, so that the count itself can be reduced.

#### Acceptance Criteria

1. WHERE the `heap-callsite` feature is enabled, THE Heap SHALL record the caller return addresses of one in every N allocations in a fixed per-core table of counts and bytes, without allocating.
2. WHERE the `heap-callsite` feature is enabled, THE Poller SHALL make the table available through the stats path as raw addresses with counts.
3. THE Bench_Record `bench/2026-12-31-c7g-heap-callsite` SHALL contain the symbolized table, ordered by allocations per request, and the three to five call sites with the highest counts.
