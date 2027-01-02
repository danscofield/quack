# Flow count and RSS spread on c7g.xlarge (2026-12-31)

Checks whether the uneven per-core split in the earlier runs is hashing variance that more flows would smooth out.

- Server: AMI `ami-03a9f897eb74dd8e3` (branch `perf/rss-hash-input` with the device key logged), c7g.xlarge. The bench config allows 1,024 QUIC connections, split 256 per core, so the largest step is 768 flows.
- Clients: two c7g.xlarge, oha with HTTP/3 on `/site/1k.bin`, 30 s per step. 128 flows used one client. The other steps split the flows evenly over both.
- Each client's UDP source ports were read with `ss` during the step. Per-core RX frames come from the console heartbeats before and after.
- [`bench.sh`](bench.sh) runs the sweep, and [`analyze.py`](analyze.py) prints the table below.

## Results

Predicted share of flows per queue: Toeplitz over addresses and ports with the key the device reports, indirection entry `i` to queue `i % 4`, for the ports actually used. Measured share: RX frames per core.

| Flows | Predicted q0 / q1 / q2 / q3 | max/min | Measured core 0 / 1 / 2 / 3 | max/min | Requests/s | p99 ms |
|---|---|---|---|---|---|---|
| 128 | 25.8 / 28.1 / 24.2 / 21.9 | 1.29 | 39.4 / 22.9 / 23.1 / 14.6 | 2.70 | 36,096 | 7.17 |
| 256 | 25.8 / 23.0 / 28.9 / 22.3 | 1.30 | 38.6 / 23.0 / 23.5 / 14.8 | 2.62 | 36,307 | 16.72 |
| 512 | 26.4 / 24.1 / 24.1 / 25.3 | 1.10 | 38.2 / 23.1 / 23.6 / 15.1 | 2.54 | 36,337 | 30.38 |
| 768 | 27.5 / 23.6 / 25.1 / 23.7 | 1.17 | 33.7 / 23.8 / 26.0 / 16.6 | 2.03 | 36,202 | 41.80 |

The flow counts are from `ss`, which also saw a few reconnects (518 and 792 sockets at the two largest steps). oha reported 6 request timeouts at 512 flows and 24 at 768. Every other request succeeded.

- More flows bring the predicted spread close to even, but the measured split stays about 2 to 2.7 times uneven, in the same order at every step. Hashing variance does not explain it.
- Throughput stays at about 36,000 requests/s from 128 to 768 flows. Extra flows only add latency.
- No core took interrupt wake-ups during the steps, so every core was busy, including core 3 with the fewest frames. That points at cores doing different amounts of work per frame, or at a device hash that differs from the model. This run cannot tell which.

## Limits

- Heartbeat lines are cut off after about 256 characters, so the per-core `sleeps` counter never reaches the console.
- Console heartbeats come every 10 s, and the before and after windows include idle time around each step. The per-core shares are reliable, but per-core rates are not.
- Which core got the least traffic changed between boots: core 2 in [`../2026-12-31-c7g-client-scaling`](../2026-12-31-c7g-client-scaling/README.md), core 3 here.
