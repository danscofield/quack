# RSS hash input on c7g.xlarge (2026-12-31)

Rerun of [`../2026-12-31-c7g-client-scaling`](../2026-12-31-c7g-client-scaling/README.md) after the ENA driver started to set `RSS_HASH_INPUT` like Linux: TCP and UDP hash on source and destination address and port, other IP traffic on addresses, with L3 and L4 sorting. The Toeplitz `init_val` also changed from 0 to 0xFFFFFFFF, as Linux passes.

- Server: branch `perf/rss-hash-input` (based on `main` at `72262ab`), built from [`../2026-12-31-c7g-zero-copy/quack.toml`](../2026-12-31-c7g-zero-copy/quack.toml), AMI `ami-0e3c2c01b21756001`, c7g.xlarge.
- Clients, cells, and [`bench.sh`](bench.sh): the same two c7g.xlarge clients and the same script as the earlier run.

## Results

| Cell | Before: req/s, p50 ms, p99 ms | After: req/s, p50 ms, p99 ms | Change | Server sleeps/s |
|---|---|---|---|---|
| 16 conns, 1 client | 32,649, 0.30, 6.30 | 36,234, 0.35, 1.34 | +11% | 371 -> 3,696 |
| 16 conns, 2 clients | 34,148, 0.88, 12.00 | 36,235, 0.63, 2.78 | +6% | 447 -> 1,420 |
| 64 conns, 1 client | 34,132, 1.43, 28.34 | 36,619, 1.05, 5.51 | +7% | 246 -> 1,282 |
| 64 conns, 2 clients | 34,563, 3.31, 36.76 | 36,411, 2.52, 8.98 | +5% | 241 -> 1,385 |
| 128 conns, 1 client | 34,283, 2.88, 48.51 | 36,354, 2.88, 8.30 | +6% | 481 -> 2,206 |
| 128 conns, 2 clients | 34,955, 5.49, 86.30 | 36,145, 4.46, 24.39 | +3% | 736 -> 3,879 |

Every request succeeded, and the console shows no fault. Throughput rose 3 to 11%, and p99 latency dropped 3.5 to 5 times.

Received frames per core:

| | Core 0 | Core 1 | Core 2 | Core 3 |
|---|---|---|---|---|
| Before | 29.0% | 29.0% | 2.0% | 40.0% |
| After | 11.7% | 11.8% | 38.8% | 37.8% |

The hash input change took effect (the split moved), but the spread is still uneven: cores 2 and 3 now carry 77% of the traffic, and cores 0 and 1 sleep (server sleeps rose to 1,300-3,900/s). Throughput is still bound by the two busiest cores.

The boot lines that record the device's default hash fields and the new selection were lost: EC2 keeps only the last 64 KiB of console output, and `bench.sh` reads it at the end of the run.

## Files

`results/` has the same layout as the earlier run.
