# Heap lock contention on c7g.xlarge (2026-12-31)

Per-core lock statistics for the global heap (`quack-mem` `Heap`, one buddy allocator behind one spin lock), built with the debug feature `heap-stats`.

- Server: branch `perf/rss-hash-input` with `QUACK_KERNEL_FEATURES=heap-stats`, AMI `ami-09ba608d16417ca0d`, c7g.xlarge, config [`../2026-12-31-c7g-zero-copy/quack.toml`](../2026-12-31-c7g-zero-copy/quack.toml).
- Load, windows, and [`bench.sh`](bench.sh) as in [`../2026-12-31-c7g-per-core`](../2026-12-31-c7g-per-core/README.md). [`analyze_heap.py`](analyze_heap.py) prints the table below.
- Each acquisition records its spins, the time waiting for the lock, and the time holding it, read with `cntvct_el0` (preceded by `isb`). Three clock reads per acquisition slow the allocator down, so this build served about 20% fewer requests than one without the feature (oha: 28.7k against 36.2k requests/s at 128 flows). The wait times below are inflated by that, but their shape is not.

## Results (768 flows)

| Core | Requests/s | Awake µs per request | Heap acquisitions per request | Contended | Waiting, share of awake time | Holding, share of awake time |
|---|---|---|---|---|---|---|
| 0 | 4,551 | 165.0 | 173.3 | 20.2% | 81.6% | 5.6% |
| 1 | 8,535 | 88.0 | 173.0 | 19.5% | 67.3% | 10.0% |
| 2 | 3,995 | 188.0 | 173.6 | 20.0% | 83.3% | 5.1% |
| 3 | 4,034 | 186.1 | 173.3 | 19.9% | 83.5% | 5.1% |

- Every request takes the heap lock about 173 times (allocations and frees), on every core and at every step.
- One acquisition in five finds the lock held.
- Cores spend 67 to 87% of their awake time waiting for the heap lock, at every flow count from 128 to 768. With 16 flows on three cores it is already 74%.
- The core that waits least serves the most requests: here core 1, at twice the rate of the others. Which core that is changes between runs, as the unfair spin lock favours one core.
