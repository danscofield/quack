# Per-core counters on c7g.xlarge (2026-12-31)

First run with per-core counters in `/_quack/stats`: `core<N>_quic_requests`, `core<N>_rx_frames`, `core<N>_tx_frames`, `core<N>_sleep_us` (time in `wfi`), `core<N>_irq_wakes`, and `core<N>_spin_misses`.

- Server: branch `perf/rss-hash-input` with the counters, AMI `ami-016c0dacbb34697ef`, c7g.xlarge, built from [`../2026-12-31-c7g-zero-copy/quack.toml`](../2026-12-31-c7g-zero-copy/quack.toml).
- Clients: two c7g.xlarge with oha over HTTP/3 on `/site/1k.bin`, 30 s per step at 16, 128, 512 and 768 flows.
- `/_quack/stats` was read from a third host before and after each step, stamped with the local clock. The window is about 40 s, so 30 s of load is 75% of it.
- [`bench.sh`](bench.sh) runs it, and [`analyze.py`](analyze.py) prints the per-core table.

## Results (768 flows)

| Core | Requests/s | Share | Awake | Awake µs per request |
|---|---|---|---|---|
| 0 | 4,148 | 15.1% | 75.3% | 181.6 |
| 1 | 3,281 | 12.0% | 75.3% | 229.6 |
| 2 | 9,966 | 36.4% | 75.3% | 75.6 |
| 3 | 9,993 | 36.5% | 75.3% | 75.4 |

Every core was awake for the whole load window and took almost no interrupts. Cores 0 and 1 spent 2.5 to 3 times as much CPU per request as cores 2 and 3. The other steps show the same split (see `analyze.py` output from `results/`).
