# Client scaling at 1 KiB on c7g.xlarge (2026-12-31)

Checks whether the 1 KiB plateau in [`../2026-12-31-c7g-zero-copy`](../2026-12-31-c7g-zero-copy/README.md) (about 37k requests/s from 16 to 64 connections) is a client limit or a server limit.

- Server: `main` at `72262ab` (direct UDP path), built from [`../2026-12-31-c7g-zero-copy/quack.toml`](../2026-12-31-c7g-zero-copy/quack.toml), AMI `ami-003012866028e1655`, c7g.xlarge (4 cores, interrupt mode, ENA LLQ).
- Clients: two c7g.xlarge in the same subnet, oha 1.17.0 with `--features http3`, `mpstat` sampling every second.
- Per cell: `oha --http-version 3 --insecure -z 20s -c <conns>` on `/site/1k.bin`, from one client (`x1`) or from both at once (`x2`, each with `<conns>` connections). `/_quack/stats` was read from a third host before and after each cell.
- [`bench.sh`](bench.sh) `<ami> <client-ip>...` reproduces the run.

## Results

| Cell | Requests/s total | Per client | p50 ms | p99 ms | Client CPU (avg / busiest core) | Server sleeps/s |
|---|---|---|---|---|---|---|
| 16 conns, 1 client | 32,649 | 32,649 | 0.30 | 6.30 | 42% / 45% | 371 |
| 16 conns, 2 clients | 34,148 | 16,136 + 18,011 | 0.88 | 12.00 | 22-26% / 25-28% | 447 |
| 64 conns, 1 client | 34,132 | 34,132 | 1.43 | 28.34 | 45% / 48% | 246 |
| 64 conns, 2 clients | 34,563 | 17,789 + 16,773 | 3.31 | 36.76 | 24-25% / 25-26% | 241 |
| 128 conns, 1 client | 34,283 | 34,283 | 2.88 | 48.51 | 45% / 48% | 481 |
| 128 conns, 2 clients | 34,955 | 17,980 + 16,975 | 5.49 | 86.30 | 25% / 25-26% | 736 |

Every request succeeded, no frames were dropped, `net_tx_stalled` stayed 0, and the console shows no fault.

The server is the limit. A second client halves each client's rate and CPU but leaves the total at 34-35k requests/s, and added connections only add latency. The clients never exceed half their CPU.

## Uneven RSS spreading

Received frames per core, from the 10 s heartbeats (the split was the same in every cell):

| Core | Share of RX frames | RX frames/s at full load |
|---|---|---|
| 0 | 29% | ~10,600 |
| 1 | 29% | ~10,700 |
| 2 | 2% | ~650 |
| 3 | 40% | ~14,900 |

Core 2 is nearly idle, and the other three do all the work. Core 3 carries 40% of the traffic, so 34k requests/s is about 13.5k requests/s per loaded core. An even split over four cores would be worth up to about a third more before the per-request cost becomes the limit.

The driver builds a round-robin indirection table and selects Toeplitz with the Microsoft verification key, but never sets `RSS_HASH_INPUT`, so the device default decides which header fields feed the hash. Linux (`ena_com_set_default_hash_ctrl`) sets IPv4 UDP and TCP to hash source and destination address and port.

## Files

`results/` holds `oha-<cell>-client<k>.json`, `mpstat-<cell>-client<k>.txt`, `stats-before-<cell>.json` and `stats-after-<cell>.json` per cell, the server `console.txt`, and its `instance` id.
