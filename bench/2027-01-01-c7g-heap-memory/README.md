# Heap memory with and without small size classes (2027-01-01)

Measures heap memory use of the per-core caches with and without the 16/32 B classes (`small-classes`), to decide whether the classes should be on by default.

- Server: branch `perf/rss-hash-input` with 1 Hz heap gauges published by core 0 (`heap_managed_bytes`, `heap_buddy_used_bytes`, `heap_peak_used_bytes`, `heap_cached_bytes`, `heap_pooled_bytes`). No `heap-stats`. c7g.xlarge (8 GiB, 7,800 MiB managed by the heap), config [`../2026-12-31-c7g-zero-copy/quack.toml`](../2026-12-31-c7g-zero-copy/quack.toml).
  - `cache`: AMI `ami-0b058d109d4b695a6`.
  - `cache-small`: `QUACK_KERNEL_FEATURES=small-classes`, AMI `ami-0bf0e0a5a87d10ef6`.
- Clients: two c7g.xlarge with oha over HTTP/3.
- Phases, with `/_quack/stats` sampled every 10 s from a third host: `idle0` 60 s; `small` 768 flows of `/site/1k.bin` for 300 s; `idle1` 60 s; `large` 64 flows of `/site/1m.bin` for 60 s; `idle2` 60 s.
- [`build.sh`](build.sh) builds the AMIs, [`bench.sh`](bench.sh) `<label> <ami> <client-a> <client-b>` runs one build, and [`analyze.py`](analyze.py) prints the table below.

"Used" is memory the buddy has handed out, including blocks held in core caches and small-class pools. "Peak" is the high-water mark since boot.

## Results (MiB, except requests/s)

| Build | Phase | Used at end | Used max | Peak since boot | Cached | Pooled | Server requests/s |
|---|---|---|---|---|---|---|---|
| `cache` | idle0 | 49.8 | 49.8 | 49.9 | 0.05 | 0 | 0 |
| `cache` | small | 98.7 | 98.8 | 99.3 | 0.08 | 0 | 186,062 |
| `cache` | idle1 | 50.2 | 72.3 | 99.3 | 0.09 | 0 | 0 |
| `cache` | large | 73.5 | 73.5 | 99.3 | 0.07 | 0 | 1,311 |
| `cache` | idle2 | 50.2 | 50.2 | 99.3 | 0.09 | 0 | 0 |
| `cache-small` | idle0 | 50.0 | 50.0 | 50.0 | 0.05 | 0.01 | 0 |
| `cache-small` | small | 98.2 | 98.4 | 100.1 | 0.08 | 0.06 | 206,921 |
| `cache-small` | idle1 | 50.3 | 77.4 | 100.1 | 0.09 | 0.14 | 0 |
| `cache-small` | large | 72.6 | 72.6 | 100.1 | 0.07 | 0.10 | 1,303 |
| `cache-small` | idle2 | 50.3 | 50.3 | 100.1 | 0.10 | 0.14 | 0 |

oha: `small` 186.3k requests/s (`cache`) against 206.8k (`cache-small`), p99 5.5 ms against 4.9 ms; `large` about 1,290 requests/s for both. Success rate 100% except 1 to 2 failed requests in 30 million per build in `small`. No console showed a fault.

## Findings

- The small classes save no measurable memory. Peak use is 99.3 MiB without and 100.1 MiB with them, and use under load and at idle is the same within 0.6 MiB. The small allocations are short-lived (made and freed within a request), so few are live at once, and rounding them up to 64 B costs little.
- About 50 MiB is in use at idle in both builds. It is not small objects.
- Stranded pieces stay negligible. Pooled bytes stay between 0.04 and 0.06 MiB through the 300 s small phase, with no upward trend, and end at 0.14 MiB. Memory returns to the idle level after each phase in both builds.
- The caches hold at most 0.10 MiB.
- Throughput with the small classes was 11% higher in this run. In [`../2026-12-31-c7g-heap-cache`](../2026-12-31-c7g-heap-cache/README.md) the two builds differed by at most 6% in either direction at 128 to 768 flows. Single runs; the difference is not established.
