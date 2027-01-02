# Per-core heap caches on c7g.xlarge (2026-12-31)

Effect of the per-core heap caches (spec `heap-pcp`) on the global heap, compared with `main` and with the pre-cache `heap-stats` run in [`../2026-12-31-c7g-heap-lock`](../2026-12-31-c7g-heap-lock/README.md).

## Setup

- Server: c7g.xlarge (4 cores), config [`../2026-12-31-c7g-zero-copy/quack.toml`](../2026-12-31-c7g-zero-copy/quack.toml). One server at a time, terminated after each run.
- Load, steps (16, 128, 512, 768 flows) and windows as in [`../2026-12-31-c7g-per-core`](../2026-12-31-c7g-per-core/README.md), from two c7g clients with `oha` over HTTP/3, 1 KiB responses. [`bench.sh`](bench.sh) runs one label, [`build.sh`](build.sh) builds the AMIs, [`analyze.py`](analyze.py) prints [`results/analysis.txt`](results/analysis.txt).
- Builds (AMI ids in [`amis.txt`](amis.txt)):

| Label | Source | `QUACK_KERNEL_FEATURES` | AMI |
|---|---|---|---|
| baseline | `main` at 72262ab (no caches) | none | `ami-0a34d0830eacbe985` |
| cache | branch `perf/rss-hash-input` (uncommitted heap-pcp work) | none | `ami-0b9fc50ed2e51d0f3` |
| cache-small | same | `small-classes` | `ami-06ecb14cea74243d9` |
| cache-stats | same | `heap-stats,small-classes` | `ami-080e4803096e63fb7` |

- One run per label. The consoles (`results/<label>/console-boot.txt`, `console-after.txt`) contain no `FATAL`, fault or panic lines.
- The baseline has no per-core counters, so only the `oha` columns exist for it.
- Without `heap-stats` the build publishes no `heap_acquires` or `heap_wait_ns`; the 0.00 and 0.00% in `analysis.txt` for `cache` and `cache-small` mean "not measured". Only `cache-stats` measures acquisitions, lock wait and remote frees.
- `cache-stats` counts every acquisition with clock reads, so it is slower than `cache-small` (see below). Its hit rate and refill counts match `cache-small` closely.

## Throughput (oha, both clients summed)

| Flows | baseline | cache | cache-small | cache-stats | heap-lock run (no caches, heap-stats) |
|---|---|---|---|---|---|
| 16 | 36,027 | 55,726 | 125,216 | 103,673 | 30,341 |
| 128 | 36,569 | 142,387 | 144,274 | 144,636 | 28,691 |
| 512 | 35,978 | 207,671 | 211,994 | 160,384 | 28,133 |
| 768 | 35,726 | 201,796 | 195,867 | 151,094 | 27,968 |

oha p50 / p99 latency in ms (worst client):

| Flows | baseline | cache | cache-small | cache-stats |
|---|---|---|---|---|
| 16 | 0.454 / 0.771 | 0.284 / 0.360 | 0.122 / 0.204 | 0.148 / 0.241 |
| 128 | 3.300 / 4.413 | 0.881 / 1.087 | 0.838 / 1.170 | 0.892 / 1.097 |
| 512 | 13.682 / 19.189 | 2.368 / 3.520 | 2.341 / 3.414 | 3.087 / 4.442 |
| 768 | 20.725 / 26.657 | 3.670 / 4.952 | 3.832 / 5.189 | 4.869 / 6.523 |

The caches raise throughput about 5.6 times at 512 flows (35,978 to 207,671 requests/s, `cache`) and cut p99 from 19.2 ms to 3.5 ms.

## Server counters (all cores, from `/_quack/stats`)

| Flows | Label | Server req/s | Awake µs/req | Acquisitions/req | Hit rate | Refills/req | Drains/req | Lock wait, share of awake | Remote frees |
|---|---|---|---|---|---|---|---|---|---|
| 16 | cache | 42,300 | 34.28 | n/m | 100.00% | 0.0000 | 0.0000 | n/m | n/m |
| 16 | cache-small | 94,593 | 26.66 | n/m | 100.00% | 0.0000 | 0.0000 | n/m | n/m |
| 16 | cache-stats | 77,962 | 32.99 | 8.00 | 100.00% | 0.0000 | 0.0000 | 4.38% | 515,427 |
| 128 | cache | 107,645 | 23.23 | n/m | 100.00% | 0.0031 | 0.0029 | n/m | n/m |
| 128 | cache-small | 109,273 | 21.84 | n/m | 99.99% | 0.0028 | 0.0024 | n/m | n/m |
| 128 | cache-stats | 109,236 | 24.91 | 8.01 | 99.99% | 0.0027 | 0.0024 | 6.70% | 13,834,468 |
| 512 | cache | 155,682 | 19.58 | n/m | 99.72% | 0.2348 | 0.2203 | n/m | n/m |
| 512 | cache-small | 160,152 | 19.09 | n/m | 99.44% | 0.1193 | 0.1070 | n/m | n/m |
| 512 | cache-stats | 121,348 | 25.38 | 8.23 | 99.44% | 0.1198 | 0.1075 | 7.43% | 26,593,541 |
| 768 | cache | 154,070 | 20.18 | n/m | 99.72% | 0.2345 | 0.2200 | n/m | n/m |
| 768 | cache-small | 148,581 | 20.65 | n/m | 99.45% | 0.1172 | 0.1051 | n/m | n/m |
| 768 | cache-stats | 114,609 | 26.85 | 8.24 | 99.43% | 0.1212 | 0.1088 | 6.94% | 44,698,803 |

n/m = not measured by that build. The server request rate is lower than the oha rate because the stats window (about 40 s) includes the 5 s before and after the load.

Comparison with the pre-cache heap-stats run (`../2026-12-31-c7g-heap-lock`, all cores):

| Flows | Acquisitions/req | Lock wait, share of awake | Awake µs/req |
|---|---|---|---|
| 16 | 172.2 → 8.00 | 73.8% → 4.4% | 97.1 → 33.0 |
| 128 | 172.6 → 8.01 | 82.0% → 6.7% | 137.5 → 24.9 |
| 512 | 173.0 → 8.23 | 79.5% → 7.4% | 141.3 → 25.4 |
| 768 | 173.3 → 8.24 | 78.9% → 6.9% | 142.3 → 26.9 |

(old → `cache-stats`). Buddy acquisitions per request fall by about 21 times. The remaining 8 per request stay constant even at 100% hit rate with no refills. The profile counters identify them (next section): they are the order-4 (1 KiB) allocations and frees, which the caches do not serve.

## Per-core spread (768 flows, server requests/s)

| Core | heap-lock run | cache | cache-small | cache-stats |
|---|---|---|---|---|
| 0 | 4,551 | 38,535 | 36,935 | 28,249 |
| 1 | 8,535 | 38,729 | 36,930 | 28,506 |
| 2 | 3,995 | 38,157 | 37,347 | 28,920 |
| 3 | 4,034 | 38,650 | 37,369 | 28,934 |

At 512 and 768 flows the uneven split is gone: the four cores are within 2% of each other in every cache build (before: one core at twice the rate of the others). At 16 and 128 flows the spread remains in the cache builds (for example `cache-small` at 16 flows: 11,784 to 39,180 requests/s; `cache` at 128 flows: 21,495 to 32,169). Likely cause: few flows land unevenly on the cores; this was not investigated. The lock is not the reason, since lock wait is 4 to 7% there. Per-core awake µs/request, refills, drains and remote frees for every core and step are in [`results/analysis.txt`](results/analysis.txt).

Remote frees (`cache-stats` only) are about 10 per request at 768 flows (44.7 million over roughly 4.5 million requests) and are spread evenly over the cores. The per-order free counters give the total (`heap_free_o*`), so the remote share can be computed (next section).

## Caveats

- Single run per label and step. The 16-flow step varies a lot between builds (oha 55.7k for `cache`, 125k for `cache-small`, 103.7k for `cache-stats`), probably from how 16 flows land on the 4 cores. Do not compare the builds at 16 flows.
- `cache` and `cache-small` differ by at most 6% at 128 to 768 flows, inside what single runs can show. `cache-small` halves refills and drains at 512 and 768 flows (0.12 against 0.23 per request).
- `heap-stats` costs 15 to 25% of throughput at 512 and 768 flows (oha 160k and 151k against 212k and 196k for `cache-small`). Its 8 acquisitions per request are timed with clock reads, so the 7% lock wait share is slightly inflated.
- Whether the two load clients limit the rate at 512 and 768 flows was not checked.

## Where the remaining acquisitions go (`cache-stats`, profile counters)
Counts per request, from `heap_alloc_o*`, `heap_free_o*` and `heap_direct_allocs` (after minus before, all cores, divided by `quic_requests`). Order 0 is 64 B, order 4 is 1 KiB.
| Flows | Order 0 (up to 64 B) | Order 1 | Order 2 | Order 3 | Order 4 | Order 5 and up | Direct allocs | Buddy acquisitions | Refills + drains |
|---|---|---|---|---|---|---|---|---|---|
| 16 | 68.22 | 6.00 | 3.02 | 5.00 | 4.00 | 0 | 4.00 | 8.00 | 0.0000 |
| 128 | 68.23 | 6.00 | 3.02 | 5.24 | 4.00 | 0 | 4.00 | 8.01 | 0.0051 |
| 512 | 68.12 | 6.00 | 3.02 | 5.25 | 4.00 | 0.001 | 4.00 | 8.23 | 0.2273 |
| 768 | 68.14 | 6.01 | 3.02 | 5.27 | 4.00 | 0.001 | 4.00 | 8.24 | 0.2300 |
- Allocations and frees match per order. Order 4 is exactly 4.00 allocations and 4.00 frees per request at every step, and every one goes straight to the buddy (`heap_direct_allocs` is 4.00 per request). That is 8 acquisitions, the whole constant part. The rest (0.23 per request at 512 and 768 flows) is refills plus drains, 0.12 + 0.11.
- Orders 5 and up are below 0.002 per request. The benchmark serves 1 KiB responses, so the four 1 KiB buffers per request are probably tied to the response size; other traffic may differ.
- Allocations of orders 0 to 3 are 82.4 per request, 95% of 86.5 in total. The reported hit rate counts order 0 for 33 to 64 B and orders 1 to 3 (21.3 per request); pieces of 32 B or less come from the small-class pools and are not counted as hits.
- Lock wait per request (`heap_wait_ns`): 1.45, 1.67, 1.88 and 1.86 µs at 16, 128, 512 and 768 flows, and lock hold 0.56, 0.65, 0.96 and 1.04 µs. Wait per acquisition is 181 to 229 ns. Refills and drains together take 0.16 µs per request at 768 flows (0.6% of awake time).
- Remote frees per request: 0.17, 3.19, 5.52 and 9.86 at 16, 128, 512 and 768 flows. Of all frees (86.4 per request at 768 flows) that is 0.2%, 3.7%, 6.4% and 11.4%; of frees into the caches (all frees minus the 4 direct ones) 0.2%, 3.9%, 6.7% and 12.0%. At 16 flows nearly all of them (515,423 of 515,427) land on core 1; at 128 flows and up they are spread over all cores.
- `drain_all_blocks` is 0 on every core at every step: `drain_all` never returned a block, so no allocation failed.

## Decision (requirement 13.4)
More locking work is not justified. Per-order locks, lock-free stacks and a different remote-free policy are not started.
- Hit rate is 99.43 to 100% in the three cache builds. The misses go to refills and drains that together cost 0.23 buddy acquisitions per request and 0.6% of awake time at 768 flows.
- Lock wait is 4.4 to 7.4% of awake time, in a build whose clock reads inflate it. About 97% of the acquisitions behind that share are the 4 allocations and 4 frees of order 4 per request, not cache traffic. Per-order locks or lock-free stacks inside the caches would not touch them, and the buddy lock's share bounds what any change to the buddy path can recover: at most about 7% of awake time.
- Throughput does not depend on the lock any more: `cache` and `cache-small` reach 202k to 212k requests/s at 512 and 768 flows, 5.6 times the baseline, and the four cores are within 2% of each other.
- The remote-free policy (H8) costs little now. Remote frees are 6 to 12% of cache frees at 512 and 768 flows, and the extra refills and drains they may cause are the 0.23 acquisitions per request above. They are not the source of the lock wait.

Caching order 4 (1 KiB) is the only follow-up the data points to. It would remove about 8 of the 8.2 acquisitions per request and most of the 4 to 7% wait. It is a change to `CACHED_ORDERS` and `PARAMS` in `quack-mem/src/cache.rs` and needs a new run to confirm, so it is not part of this spec. The expected gain is small (at most about 7% of awake time, less the lock and memory cost of the new cache), and it depends on the benchmark's 1 KiB response size. Whether it is worth doing is open. Decide it after the task 12 call-site data, which shows where the 1 KiB buffers come from.

### Answers to the open questions in `design.md`
- **Q1 (cost of the uncontended cache lock): not measured.** No build with the lock compiled out was run. The numbers only bound it: a request makes about 165 cached operations (82 allocations and 82 frees), so each nanosecond per operation costs 0.17 µs of the 19 µs awake per request, about 0.9%. The lock is not visible as a separate cost in these runs.
- **Q3 (exactness of remote-free counting): not verified.** There is no independent count to compare with, and the ARP and DHCP comparison was not made. The counts are not noise: they grow with the flow count (0.17 to 9.86 per request), are spread evenly over the cores at 128 flows and up, and are orders of magnitude above what ARP or DHCP could produce (millions, against a few packets). Tagging per chunk is not needed on this evidence.
- **Q5 (hot objects crossing cores): yes, at high flow counts.** 5.5 per request at 512 flows and 9.9 at 768 flows, 6 to 12% of cache frees, against 0.17 at 16 flows. The policy still costs little (see Decision), so H8 stands. Which objects cross was not identified; task 12 would show it.
- **Q6 (cost of the `online_core` hook): not measured.** The hit path was not profiled. The arithmetic of Q1 applies: an indirect call of a few nanoseconds per operation would cost about 1% of awake time per 6 ns. Nothing in the results shows it, so `Heap` stays non-generic.
- **Q7 (`DRAIN_SPIN_LIMIT = 65536`): not answered.** There is no counter for skipped caches, and `drain_all_blocks` is 0 everywhere, so `drain_all` never ran with anything to drain and the bound was never reached. The value stays as it is. A skip counter would be needed to answer this, and it only matters once memory runs short.

