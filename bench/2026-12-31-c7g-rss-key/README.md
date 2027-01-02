# RSS key and flow placement on c7g.xlarge (2026-12-31)

Checks how ENA places QUIC flows from one client on the four RX queues.

- Server: branch `perf/rss-hash-input` with the device key logged, AMI `ami-03a9f897eb74dd8e3`, c7g.xlarge. The boot console was read right after boot ([`results/console-boot.txt`](results/console-boot.txt)).
- Client: one c7g.xlarge (172.31.6.70), oha with 128 connections on `/site/1k.bin` for 20 s. Its UDP source ports were read with `ss` during the run ([`results/ports-c128.txt`](results/ports-c128.txt)).
- [`toeplitz.py`](toeplitz.py) predicts the queue of each recorded flow. It checks itself against the Microsoft RSS verification vectors first.

## Findings

- c7g.xlarge does not offer `RSS_HASH_INPUT` (`RSS: hash input not configurable; device default fields`). The driver cannot choose the hash fields there, so the per-core change between [`../2026-12-31-c7g-client-scaling`](../2026-12-31-c7g-client-scaling/README.md) and [`../2026-12-31-c7g-rss-hash-input`](../2026-12-31-c7g-rss-hash-input/README.md) was run-to-run variation, not the driver change.
- The device reports the Microsoft verification key (`6d5a56da...beac01fa`) with 10 parts.
- oha opens one UDP socket per connection: 16 sockets at `-c 16`, 128 at `-c 128`.

Predicted share of the 128 flows per queue, with the indirection table mapping entry `i` to queue `i % 4`, against the measured share of received frames:

| Model | q0 | q1 | q2 | q3 |
|---|---|---|---|---|
| Addresses and ports, low 7 bits | 28.1% | 20.3% | 28.1% | 23.4% |
| Addresses and ports, high 7 bits | 30.5% | 16.4% | 28.9% | 24.2% |
| Addresses and ports, sorted | 20.3% | 28.1% | 23.4% | 28.1% |
| Addresses only | 0% | 0% | 0% | 100% |
| Measured (received frames) | 20.5% | 19.9% | 25.8% | 33.8% |

The device hashes ports: an address-only hash would put every flow on one queue. No model matches the measurement exactly, and none has to: under load, flows on a busy core complete fewer requests and so send fewer frames. Hashing 128 flows into four queues leaves each queue with 16 to 30% of them by chance. In this run every queue carried 20 to 34% of the traffic.

## Measured placement on Linux (c7g.xlarge)

The model above assumes the Microsoft Toeplitz layout. To check it, one Linux client (Ubuntu 24.04, ENA driver) was given the same key with `ethtool -X ens5 hkey ...`, and the other sent 300 UDP datagrams to it from one source port at a time. The queue whose `queue_N_rx_cnt` grew, read 1.5 s later, is the queue of that port ([`linux-probe/`](linux-probe/)). Repeated probes agree. The key was restored afterwards.

- `ethtool -n ens5 rx-flow-hash udp4` is not supported on c7g, in line with quack's `RSS: hash input not configurable`. The key, the function, and the indirection table are configurable.
- Linux had set a random key, so the device does not replace the key buffer on `GET_FEATURE(RSS_HASH_FUNCTION)`. The key quack logs as the "device key" is the key quack put in the buffer.
- 64 consecutive source ports landed exactly 16 per queue, and the queue is GF(2)-linear in the source port bits, as a Toeplitz hash is. Per-bit queue vectors for source port bits 0 to 15: `2 3 1 2 1 0 2 3 1 0 0 2 1 2 1 0` (port 40000 is queue 0). This map reproduces every probe.
- No tried layout of the Microsoft formula (key as sent, byte-reversed, or word-swapped; four field orders; low or high 7 hash bits) reproduces the probes, so the device's input layout differs from the model. The model's predictions above do not apply.

Addresses only XOR a constant into the queue, which relabels queues without changing the spread. With the measured map, the share of one client's flows per queue in the recorded runs is:

| Port set | Flows | Sorted share per queue | max/min |
|---|---|---|---|
| This run | 128 | 22.7 / 25.0 / 25.8 / 26.6 | 1.17 |
| [flow-count](../2026-12-31-c7g-flow-count/README.md) 128, client a | 128 | 23.4 / 23.4 / 25.0 / 28.1 | 1.20 |
| flow-count 256, clients a, b | 128 each | 21.9-29.7 / 23.4-25.8 | 1.36, 1.10 |
| flow-count 512, clients a, b | 262, 256 | 22.1-30.2 / 22.7-30.1 | 1.36, 1.33 |
| flow-count 768, clients a, b | 408, 384 | 23.0-26.5 / 24.2-26.6 | 1.15, 1.10 |

RSS spread flows to within 1.1 to 1.4 times, as expected for a few hundred flows. The measured frame split in those runs was 2.0 to 2.7 times, so most of the imbalance comes from the cores, not from the hash.
