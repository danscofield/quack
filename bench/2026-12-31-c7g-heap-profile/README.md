# Heap allocation profile on c7g.xlarge (2026-12-31)

Allocations and frees by block order, and allocations by raw size, for the global heap (`quack-mem` `Heap`), read per core through `/_quack/stats`. The profile decides the cached orders, the watermarks and the small size classes of the per-core cache (`.kiro/specs/heap-pcp`, requirements 1 and 11).

- Server: branch `perf/rss-hash-input` (uncommitted work included) with `QUACK_KERNEL_FEATURES=heap-stats`, AMI `ami-02e93668ad7e181ba`, c7g.xlarge (4 cores), config [`../2026-12-31-c7g-zero-copy/quack.toml`](../2026-12-31-c7g-zero-copy/quack.toml). The kernel at this point has no cache, so every allocation goes to the buddy.
- Load: HTTP/3 GET of `/site/1k.bin`, 30 s per step, from one (16 and 128 flows) or two (512 and 768 flows) c7g.xlarge clients running `oha`. Same steps as [`../2026-12-31-c7g-per-core`](../2026-12-31-c7g-per-core/README.md). [`bench.sh`](bench.sh) runs it, [`analyze_profile.py`](analyze_profile.py) prints the tables (saved in [`results/analysis.txt`](results/analysis.txt), with per core tables for every step).
- Counters are read before and after each step (about 40 s window including the time between the two reads), so the tables are deltas. Raw stats are in `results/f<flows>-stats-{before,after}.json`. `results/net-live.txt` has allocations minus frees.
- Counting the profile slows the allocator down. The offered rate was about 15k requests/s at every step (oha), and the 4 cores served about 11k requests/s in the window. The counts per request do not depend on the rate.

## Results (all cores, per request)

Block size is `64 << order` bytes. Order 4 and above never exceed 1 KiB in this workload (orders 5 and up: 0.01 per request at 512 and 768 flows, none below).

| Order | Block | Allocs/req (16 flows) | (128) | (512) | (768) | Frees/req (768) | Share (768) | Cumulative (768) |
|---|---|---|---|---|---|---|---|---|
| 0 | 64 B | 68.11 | 68.12 | 68.28 | 68.49 | 68.47 | 78.8% | 78.8% |
| 1 | 128 B | 6.00 | 6.01 | 6.03 | 6.05 | 6.04 | 7.0% | 85.7% |
| 2 | 256 B | 3.02 | 3.02 | 3.03 | 3.05 | 3.04 | 3.5% | 89.3% |
| 3 | 512 B | 5.00 | 5.19 | 5.26 | 5.30 | 5.29 | 6.1% | 95.4% |
| 4 | 1 KiB | 4.00 | 4.00 | 4.01 | 4.02 | 4.02 | 4.6% | 100.0% |
| total | | 86.1 | 86.4 | 86.6 | 86.9 | 86.9 | | |

The 768-flow step has 455,412 requests. The cumulative column is the same at every step to within 0.1 point (95.4% at 16, 128, 512 and 768 flows). On each core it is 95.3% to 95.4% through order 3 at 768 flows, and 89.2% to 89.3% through order 2.

Per core at 768 flows (allocs per request, orders 0 to 4): core 0: 68.46, 6.05, 3.05, 5.30, 4.02 (113,581 requests); core 1: 68.62, 6.05, 3.06, 5.32, 4.02 (112,998); core 2: 68.54, 6.05, 3.05, 5.31, 4.02 (112,399); core 3: 68.34, 6.04, 3.04, 5.26, 4.02 (116,434). The cores do the same work. The other steps are in `results/analysis.txt`.

### Order 0 by raw size (768 flows, all cores)

| Size | Allocs/req | Share of all allocations | Share of order 0 |
|---|---|---|---|
| 1 to 8 B | 19.06 | 21.9% | 27.8% |
| 9 to 16 B | 18.23 | 21.0% | 26.6% |
| 17 to 32 B | 24.18 | 27.8% | 35.3% |
| 33 to 64 B | 7.02 | 8.1% | 10.2% |

Allocations of 32 bytes or less: 70.7% of all (70.9%, 70.8%, 70.7% at 16, 128, 512 flows).

### Net live blocks (allocations minus frees)

Since boot, per core, at the end of the step. Order 0 / order 1 / order 2 / order 3 at 768 flows: 1211 to 2653, 635 to 1447, 696 to 1554, 537 to 1177. At 16 flows: 146 to 250, 11 to 22, 13 to 23, 7 to 16.

## Decisions

- **Cached orders: 0 to 3** (64 B to 512 B). Orders 0 to 2 cover 89.3%, below 95%. Adding order 3 reaches 95.4%, so the smallest set is 0 to 3. It is also within the page order (order 6). Order 4 (1 KiB, 4.6%) stays on the buddy, which is 4 allocations and 4 frees per request.
- **Watermarks: unchanged** from the starting assumption, `high = 2 * low`, a 4 KiB chunk per order (chunk order 6). At 768 flows the net live count of every cached order on every core is above `low` (order 0: at least 1211 against 64; order 1: 635 against 32; order 2: 696 against 16; order 3: 537 against 8), so no order needs smaller values at this load. At 16 flows the net live counts of orders 1 to 3 (7 to 23) are at or below `low`. Those caches then rest at `low` blocks of 4 KiB per order, at most 8 KiB per order per core, 32 KiB per core.

  | Order | `low` | `high` | Chunk |
  |---|---|---|---|
  | 0 | 64 | 128 | 4 KiB |
  | 1 | 32 | 64 | 4 KiB |
  | 2 | 16 | 32 | 4 KiB |
  | 3 | 8 | 16 | 4 KiB |

- **Small_Class: yes.** Allocations of 32 bytes or less are 70.7% of all, against the 25% threshold. Tasks 8.1 to 8.3 stay in the plan.

## Caveats

- One workload: 1 KiB responses over HTTP/3. Other response sizes or protocols may shift the mix.
- The net live counts come from counters at the end of each step (since boot) and from deltas inside it, not from a peak. They are an upper-level check of the `low` values, not a measured peak. Per-core counts include blocks freed on a different core than they were allocated on, which show as negative or positive net on single cores. The totals over cores are the reliable figure.
- The ~15k requests/s offered is well below the 36k requests/s of a build without `heap-stats` (see [`../2026-12-31-c7g-heap-lock`](../2026-12-31-c7g-heap-lock/README.md)), because counting slows every allocation. Counts per request are not affected.
- oha success rate was 100% at 16 and 128 flows and 99.995% at 512 and 768 flows.
