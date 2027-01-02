# Implementation Plan: Per-Core Heap Caches (heap-pcp)

## Overview

Replace the single contended heap lock with per-core caches in front of the buddy allocator. The plan starts with a measurement: allocation profile counters in `heap-stats`, run on c7g.xlarge, whose results fix the cached orders, the watermarks and the decision on 16 B and 32 B size classes. It then replaces the buddy's spin lock with a ticket lock, builds the per-core cache (online-core gate, panic safety, checked IRQ rule, remote-free counting), adds drain-all-and-retry on every failure path, adds the per-core instrumentation and its publication, and builds the host model tests that compare the caches and the buddy against a reference allocator. It ends with the c7g measurement with and without `heap-stats`. The call-site profile that reduces allocations per request is later and optional.

All code is Rust. The unit of work follows `design.md`; requirement numbers refer to `requirements.md`.

## Tasks

- [x] 1. Allocation profile counters in `heap-stats`
  - [x] 1.1 Add per-order and per-size counters to `quack-mem`
    - Create `quack-mem/src/profile.rs` with `AllocProfile`: allocation and free counts by block order (orders 0 to 10 individually, 11 and above together) and allocation counts for 1 to 8, 9 to 16, 17 to 32 and 33 to 64 bytes, one instance per core, updated with relaxed loads and stores (single writer, no lock)
    - Call it from `GlobalAlloc::alloc` and `dealloc` (order from `PageAllocator::order_for`), only with the `heap-stats` feature; expose `Heap::profile(core)`
    - Declare `pub mod profile;` in `quack-mem/src/lib.rs`
    - _Requirements: 1.1, 1.2, 1.3_
  - [x] 1.2 Publish the profile counters through the stats path
    - In `quack-app/src/stats.rs` add `HEAP_PROFILE_NAMES` (`heap_alloc_o0` to `heap_alloc_o11`, `heap_free_o0` to `heap_free_o11`, `heap_alloc_sz8`, `heap_alloc_sz16`, `heap_alloc_sz32`, `heap_alloc_sz64`) and a values function; in `poller.rs` register a `MirrorSet::per_core` and sync it after each poll, compiled only with `heap-stats`
    - _Requirements: 1.4_
  - [ ]* 1.3 Write property test for the profile counters
    - **Property 9: Profile counters match the operations**
    - **Validates: Requirements 1.1, 1.2, 1.3**

- [x] 2. Record the allocation profile on c7g
  - [x] 2.1 Create the profile benchmark
    - Create `bench/2026-12-31-c7g-heap-profile/` with `bench.sh` following the `bench/2026-12-31-c7g-per-core/bench.sh` pattern (same instance type, load steps and flows, stats read before and after each step), built with `QUACK_KERNEL_FEATURES=heap-stats`, and `analyze_profile.py` that prints per core and per order: allocations per request, frees per request, share of all allocations, cumulative share, and the sub-64-byte buckets
    - _Requirements: 1.5_
  - [x] 2.2 Run the benchmark and record the decisions
    - Run `bench.sh` on c7g.xlarge, save the raw results under `results/`, and write `README.md` with the tables
    - Record the decisions: cached orders (smallest set of orders from 0 that covers at least 95% of allocations, at most the page order), `low` and `high` per order (default: a 4 KiB chunk and `high = 2 * low`, smaller where the net live count of the order stays below `low`), and the Small_Class decision (enable if allocations of 32 bytes or less are at least 25% of all)
    - Update the `PARAMS` table and the Watermarks table in `.kiro/specs/heap-pcp/design.md` with the recorded values
    - _Requirements: 1.5, 11.1_

- [x] 3. Ticket lock
  - [x] 3.1 Implement `TicketLock` and `CacheLock` and use the ticket lock for the buddy
    - Create `quack-mem/src/ticket.rs`: `TicketLock` (`next`, `serving`, wrapping arithmetic), `Ticket { id, ahead }`, `CacheLock` (`lock`, `try_lock_bounded`, `unlock`); declare the module
    - Replace the `AtomicBool` lock in `Heap` and `Heap::with`; with `heap-stats` record `ahead` as spins and count `ahead != 0` as contended; update the `Heap` documentation
    - _Requirements: 2.1, 2.2, 2.3, 2.4, 2.5_
  - [ ]* 3.2 Write property test for the ticket lock
    - **Property 8: Ticket lock grants in arrival order to one holder**
    - Model the counters as a pure state machine with an arbitrary start value near `u32::MAX`
    - **Validates: Requirements 2.1, 2.2, 2.3**
  - [ ]* 3.3 Write a threaded test for the ticket lock
    - Four threads increment a shared counter under the lock; check the total and that `ahead` is zero when the lock is uncontended
    - _Requirements: 2.2, 2.5_

- [x] 4. Per-core cache
  - [x] 4.1 Add `alloc_order` and `free_order` to `PageAllocator`
    - Factor `alloc` and `free` into `order_for` plus `alloc_order` and `free_order` (`pub(crate)`); behavior of `alloc` and `free` does not change
    - _Requirements: 3.4_
  - [x] 4.2 Create `quack-mem/src/cache.rs`
    - `CACHE_CORES` (192), `CACHED_ORDERS`, `DRAIN_SPIN_LIMIT`, `CacheParams`, the `PARAMS` table (from task 2.2) with the compile-time checks of Requirement 3.7, `FreeBlock`, `OrderList`, `CorePcp` (aligned to 128 bytes, at most 256 bytes without `heap-stats` data, asserted), push, pop, `push_chain`, `detach(k, n)`, `detach_all`, chunk splitting into an ascending chain
    - Deny `clippy::indexing_slicing`, `unwrap_used`, `expect_used`, `panic` and `arithmetic_side_effects` for the module
    - _Requirements: 3.7, 4.1, 4.3, 7.4, 9.1, 9.2_
  - [x] 4.3 Integrate the cache into `Heap`
    - Add `CoreHooks` and `Heap::set_core_hooks`; `cache_core()` (hooks present, `online_core()` returns `Some`, id below `CACHE_CORES`); `cache_alloc` with hit, miss, refill (`refill_chunk` with chunk halving, split outside the buddy lock) and `cache_free` with the drain above `high`; no nested locks; direct path for uncached orders and ineligible cores; `free_bytes()` including cached bytes; `cached_bytes()`; `cores_used` high-water mark
    - _Requirements: 3.1, 3.2, 3.3, 3.5, 3.6, 4.1, 4.2, 4.3, 4.4, 4.6, 5.1, 5.2, 5.3, 5.5, 6.1, 9.4_
  - [x] 4.4 Add panic safety and the checked IRQ rule
    - `in_alloc` depth on each `CorePcp`, updated on entry and exit of every Heap operation; `Heap::in_allocator(core)`; `enter` checks under `cfg(any(debug_assertions, feature = "heap-checks"))` (cache path inside `irq_entry`, reentry) that call `CoreHooks::fatal`; link validation of popped blocks under `heap-checks`; add the `heap-checks` feature to `quack-mem/Cargo.toml`
    - _Requirements: 7.2, 7.3, 7.5, 7.8_
  - [x] 4.5 Count remote frees with owner tags
    - Under `heap-stats`, reserve one byte per 4 KiB page after the meta table of each region, record the refilling core on each refill, compare on each cached free, and count remote frees per core; untagged pages count nothing
    - _Requirements: 8.1, 8.2, 8.3, 8.4_
  - [x] 4.6 Wire the kernel
    - `quack-kernel/src/arch.rs`: `online_core()` returning `Some(id)` only after `setup_core` has stored `TPIDR_EL1` and set `PerCpu::online`; `mm.rs`: install `CoreHooks` after `set_stats_hooks`, add the compile-time assertion `CACHE_CORES >= MAX_CORES`, and a `fatal` function that prints with `write_fmt_fault` and halts; `platform.rs`: per-core in-IRQ flag for the duration of `irq_entry` (only with `heap-checks`) and `irq::in_irq`; `runtime.rs`: the panic hook halts if `HEAP.in_allocator(core)`
    - Forward the `heap-checks` feature in `quack-kernel/Cargo.toml` and `quack-app/Cargo.toml`; make `xtask qemu` and the QEMU smoke build enable it
    - _Requirements: 5.4, 7.1, 7.2, 7.6, 9.3_
  - [ ]* 4.7 Write unit tests for the cache
    - Refill splits into `low` ascending, aligned blocks; `detach(k, n)` cuts exactly `n`; chunk halving on a fragmented buddy; order 4 and above goes direct; no hooks goes direct; `align` larger than `size` maps to the right order; remote free example (allocate on core 0, free on core 1); owner tag after refill; `fatal` is called when `in_irq` returns true and on reentry; a corrupted link is caught with `heap-checks`; size of `CorePcp` is at most 256 bytes
    - _Requirements: 3.7, 4.1, 4.2, 5.2, 7.2, 7.3, 7.5, 7.8, 8.2, 8.3, 8.4, 9.2_

- [x] 5. Checkpoint - Ticket lock and per-core cache build and pass host tests
  - Ensure all tests pass, ask the user if questions arise.

- [x] 6. Drain all and retry on every failure path
  - [x] 6.1 Implement `drain_all` and `alloc_direct`
    - `Heap::drain_all` (bounded-spin lock per cache, detach outside the buddy lock, free the chains under one buddy lock hold per cache, skip on timeout), the drain lock and `drains_started` sequence number (wait for a drain in progress and drain again if it started before the failure), and `alloc_direct` (buddy, failure path, one retry)
    - Route `GlobalAlloc::alloc` (uncached orders, ineligible cores, failed refill), `Heap::alloc_pages` and `DmaAllocator::alloc` through `alloc_direct`; `free_pages` and `DmaAllocator::free` stay direct
    - _Requirements: 6.2, 6.3, 6.4, 6.5, 6.6, 6.7, 6.8, 6.9, 6.10_
  - [x] 6.2 Check the alloc-error hook and the shim path
    - In `quack-kernel/src/mm.rs`, document that `alloc_error` must not allocate or take a Heap lock, and under `heap-checks` call `fatal` if `HEAP.in_allocator(core)` is true when the hook runs; confirm that `quack-shim/src/target.rs` reaches the Heap only through `alloc_pages` and `free_pages` (no shim change expected)
    - _Requirements: 6.9, 7.7_
  - [ ]* 6.3 Write unit tests for the failure paths
    - In `quack-mem/tests/drain_paths.rs`: `alloc_pages` succeeds after the last pages sit in a cache; the same for a DMA allocation; a held cache lock is skipped; genuine exhaustion returns none after one drain; `drain_all` on empty caches returns 0
    - _Requirements: 6.2, 6.3, 6.4, 6.6, 6.9_

- [x] 7. Instrumentation and publication
  - [x] 7.1 Add the per-core counters and the accessors
    - `CacheStats` counters in `CorePcp` (hits, misses, cached frees, refills, drains, blocks removed by `drain_all`, direct allocs, direct frees), single-writer relaxed updates, no RMW, fence or clock on the cached path; with `heap-stats` accumulate refill and drain ticks using the existing clock hook; `Heap::cache_stats(core)`
    - _Requirements: 10.1, 10.2, 10.3, 10.4, 10.8_
  - [x] 7.2 Publish the counters and extend the heartbeat
    - `quack-app/src/stats.rs`: `HEAP_NAMES` (`heap_hits`, `heap_misses`, `heap_refills`, `heap_drains`, `heap_drain_all_blocks`, `heap_direct_allocs`, `heap_remote_frees`, `heap_refill_ns`, `heap_drain_ns`) and a values function; `poller.rs`: a `MirrorSet::per_core` synced after each poll, and a heartbeat suffix with hit rate, cached KiB, refills and drains appended after the existing fields; keep the `core N: polls P ... qQ rx R` prefix and the existing `CORE_NAMES`
    - _Requirements: 10.5, 10.6, 10.7_
  - [ ]* 7.3 Write unit tests for the publication
    - `HEAP_NAMES` length and values order; mirror deltas; the heartbeat still matches `core [0-9]+: polls .* q([0-9]+) rx ([0-9]+)`; the clock hook is not called on a run of pure hits (with `heap-stats`)
    - _Requirements: 10.2, 10.4, 10.5, 10.6, 10.7_

- [x] 8. Small size classes (run only if the task 2.2 decision says yes)
  - [x] 8.1 Create `quack-mem/src/small.rs`
    - `SmallPool` for the 16 B and 32 B classes, class selection from the layout, carving of an order-0 block into 4 or 2 pieces, `SMALL_POOL_CAP`, and Regroup (copy piece addresses into a stack array, `sort_unstable`, return complete aligned groups to the order-0 cache); the same module lints as `cache.rs`
    - _Requirements: 11.2, 11.3, 11.4, 11.5_
  - [x] 8.2 Integrate the classes into `Heap`
    - Behind a `small-classes` feature of `quack-mem`: route layouts of 32 bytes or less through the pools on eligible cores, run Regroup above the cap and inside `drain_all`, count pooled bytes separately from `cached_bytes`
    - _Requirements: 11.2, 11.3, 11.4, 11.5, 11.6, 11.7_
  - [ ]* 8.3 Write property test for the small classes
    - **Property 10: Small classes return valid, recoverable pieces (conditional)**
    - **Validates: Requirements 11.2, 11.4, 11.5, 11.6, 11.7**

- [x] 9. Host model tests against a reference allocator
  - [x] 9.1 Build the test harness
    - In `quack-mem/tests/model/mod.rs`: a reference model of live blocks (address, size, align, fill byte) with overlap, alignment, range and content checks; simulated cores through `CoreHooks` with a thread-local core id; an operation generator (allocate on a core, free a random live block on a random core, `drain_all`, `alloc_pages`, DMA allocation, core online or offline change); a function that computes the canonical free decomposition of a region from the live set; small regions so that exhaustion and fragmentation occur
    - _Requirements: 12.1, 12.2_
  - [x] 9.2 Write property test for live block validity
    - **Property 1: Live blocks are valid and intact**
    - **Validates: Requirements 3.4, 3.5, 3.6, 5.5**
  - [x] 9.3 Write property test for drain recovery
    - **Property 2: Drain restores the canonical buddy state**
    - **Validates: Requirements 6.5, 6.8, 9.5**
  - [x] 9.4 Write property test for failure completeness
    - **Property 3: Allocation fails only when no aligned free block exists**
    - **Validates: Requirements 6.2, 6.3, 6.4, 6.10**
  - [x] 9.5 Write property test for the hysteresis bound
    - **Property 4: Watermark hysteresis bounds buddy lock takes**
    - **Validates: Requirements 3.1, 3.2, 4.5**
  - [ ]* 9.6 Write property test for bounds and accounting
    - **Property 5: Cache bounds and accounting**
    - **Validates: Requirements 4.3, 4.4, 6.1, 9.4, 9.6**
  - [ ]* 9.7 Write property test for bypass
    - **Property 6: Bypass leaves the caches unchanged**
    - **Validates: Requirements 3.3, 5.1, 5.2, 5.3**
  - [ ]* 9.8 Write property test for counter consistency
    - **Property 7: Counter consistency and free placement**
    - **Validates: Requirements 8.1, 10.1, 10.3**
  - [x] 9.9 Write the multi-threaded stress test
    - Four threads with distinct core ids, random allocations and frees including frees of blocks allocated by another thread, periodic `drain_all`, and the recovery check of Property 2 at the end; run with and without `heap-stats`
    - _Requirements: 12.9, 6.7, 4.6_

- [x] 10. Checkpoint - Host model tests pass
  - Ensure all tests pass, ask the user if questions arise.

- [x] 11. c7g measurement
  - [x] 11.1 Create the measurement benchmark
    - Create `bench/2026-12-31-c7g-heap-cache/` with `bench.sh` (the `c7g-per-core` pattern, same load steps and flows), `analyze.py` with columns requests per second, awake µs per request, buddy acquisitions per request, hit rate, refills and drains per request, lock wait share, remote frees, and a build matrix: baseline, caches without `heap-stats`, caches with `heap-stats`
    - _Requirements: 13.1, 13.2_
  - [x] 11.2 Run the builds and record the results
    - Build and run the three images on c7g.xlarge, store raw results under `results/`, and write the README tables with the numbers of Requirement 13.3, including the comparison with `bench/2026-12-31-c7g-heap-lock`
    - _Requirements: 13.2, 13.3_
  - [x] 11.3 Record the decision on a finer-grained design
    - In the README state whether the hit rate and the lock wait share justify more work (per-order locks, lock-free stacks, a different remote-free policy), and record the open-question answers for Q1, Q3, Q5, Q6 and Q7 of the design
    - _Requirements: 13.4_

- [ ] 12. Allocation-count reduction (later, optional)
  - [ ] 12.1 Add call-site sampling behind `heap-callsite`
    - Record the return addresses (frame-pointer walk, two or three frames) of one in every N allocations in a fixed per-core table of counts and bytes, without allocating; expose the table through the stats path as raw addresses; check first that the release build keeps frame pointers and line tables
    - _Requirements: 14.1, 14.2_
  - [ ] 12.2 Run and report
    - Run on c7g with the benchmark of task 11, symbolize the addresses from the kernel ELF, and write `bench/2026-12-31-c7g-heap-callsite/README.md` with the table ordered by allocations per request and the top three to five call sites
    - _Requirements: 14.3_

- [~] 13. Final checkpoint - Ensure all tests pass
  - Ensure all tests pass, ask the user if questions arise.

## Notes

- Tasks marked with `*` are optional. The property tests for Properties 1 to 4 (tasks 9.2 to 9.5) and the stress test (9.9) are not marked optional: the global allocator is the one component where an undetected overlap or lost block corrupts everything else, and the design's claims about drain-on-failure rest on them.
- Task 2.2 fixes the cache parameters. Task 4.2 starts from that table; the values in `design.md` are starting assumptions until then.
- Task 8 runs only if task 2.2 records a "yes" for the Small_Classes. If it records "no", mark tasks 8.1 to 8.3 as skipped and drop Property 10.
- Tasks 2.2, 11.2 and 12.2 need an AWS account and the c7g benchmark clients used by the existing `bench/` runs. They produce measurements, not code.
- The kernel image is always built with `--release`. The IRQ and reentrancy checks run only with the `heap-checks` feature (task 4.6 enables it for QEMU smoke builds).
- No finer-grained locking or lock-free design is started before task 11.3 records the measured hit rate and lock wait share.
- This workflow only creates the spec documents. Implementation starts by opening this file and choosing "Start task" on an item.

## Task Dependency Graph

```json
{
  "waves": [
    { "id": 0, "tasks": ["1.1", "2.1"] },
    { "id": 1, "tasks": ["1.2", "1.3", "3.1"] },
    { "id": 2, "tasks": ["2.2", "3.2", "3.3"] },
    { "id": 3, "tasks": ["4.1", "4.2"] },
    { "id": 4, "tasks": ["4.3"] },
    { "id": 5, "tasks": ["4.4"] },
    { "id": 6, "tasks": ["4.5", "4.6"] },
    { "id": 7, "tasks": ["4.7"] },
    { "id": 8, "tasks": ["5"] },
    { "id": 9, "tasks": ["6.1"] },
    { "id": 10, "tasks": ["6.2", "6.3", "7.1"] },
    { "id": 11, "tasks": ["7.2", "8.1"] },
    { "id": 12, "tasks": ["7.3", "8.2"] },
    { "id": 13, "tasks": ["8.3", "9.1"] },
    { "id": 14, "tasks": ["9.2", "9.3", "9.4", "9.5", "9.6", "9.7", "9.8", "9.9"] },
    { "id": 15, "tasks": ["10"] },
    { "id": 16, "tasks": ["11.1"] },
    { "id": 17, "tasks": ["11.2"] },
    { "id": 18, "tasks": ["11.3"] },
    { "id": 19, "tasks": ["12.1"] },
    { "id": 20, "tasks": ["12.2"] },
    { "id": 21, "tasks": ["13"] }
  ]
}
```
