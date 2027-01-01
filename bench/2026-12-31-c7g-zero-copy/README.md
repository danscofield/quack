# Zero-copy network path on c7g.xlarge (2026-12-31)

HTTP/3 throughput and latency of three images under the same load.

| Label | Source | Build | AMI (us-west-2) |
|---|---|---|---|
| `main` | `main` at `a4e44e3` | default | `ami-0d6820b6b4af2f58a` |
| `buffered` | `perf/zero-copy-network` at `e9d4ca7` plus the UDP byte counters | `QUACK_KERNEL_FEATURES=buffered-quic` | `ami-0a053fd865bfe1e04` |
| `direct` | same as `buffered` | default | `ami-0003a587833c8621d` |

All three were built from [`quack.toml`](quack.toml) (UDP 8443, no TCP, `[net] interrupts = "auto"`) with the content from [`make-site.sh`](make-site.sh).

## Setup

- Server: c7g.xlarge (4 cores), one instance per image, subnet `subnet-aed872f3` (us-west-2c). Every core ran in interrupt mode, and TX used ENA LLQ.
- Client: c7g.xlarge in the same subnet, Ubuntu 24.04, [oha](https://github.com/hatoo/oha) 1.17.0 built with `--features http3`.
- Per cell: `oha --http-version 3 --insecure -z 20s -c <conns>` against `/site/<size>.bin`, after a 5 s warm-up at 16 connections on the 64 KiB file. Connections stay open for the whole run.
- `/_quack/stats` was read from a second client host before and after each file size.
- Each cell is a single run.

[`bench.sh`](bench.sh) `<label> <ami>` reproduces one image's runs. It hard-codes the client address, subnet, and security group of this run.

## Results

Requests per second / p99 latency in ms. Every request succeeded, and no console showed a fault.

| Size | Conns | `main` | `buffered` | `direct` |
|---|---|---|---|---|
| 1 KiB | 1 | 3,672 / 0.31 | 9,401 / 0.14 | 4,059 / 0.28 |
| 1 KiB | 16 | 30,478 / 0.96 | 31,324 / 0.98 | 33,673 / 0.73 |
| 1 KiB | 64 | 32,334 / 5.86 | 32,775 / 3.50 | 37,245 / 5.52 |
| 64 KiB | 1 | 2,016 / 0.54 | 3,114 / 0.47 | 2,383 / 0.47 |
| 64 KiB | 16 | 8,105 / 4.32 | 14,675 / 1.65 | 16,097 / 1.83 |
| 64 KiB | 64 | 8,098 / 49.2 | 14,913 / 36.2 | 16,840 / 6.45 |
| 1 MiB | 1 | 325 / 3.49 | 531 / 2.32 | 499 / 2.53 |
| 1 MiB | 16 | 642 / 157 | 1,360 / 25.1 | 1,364 / 29.0 |
| 1 MiB | 64 | 641 / 877 | 1,349 / 88.4 | 1,347 / 99.4 |

At 1 MiB, `buffered` and `direct` move about 1.35 GB/s (about 11 Gbit/s), close to the instance's network limit.

UDP payload bytes by path, from the stats deltas. The buffered smoltcp path copies each payload byte twice per direction, and the direct path copies none.

| Image | Size | RX bytes direct | TX bytes direct | Stack copies per payload byte | `net_tx_stalled` |
|---|---|---|---|---|---|
| `direct` | 1 KiB | 99.8% | 100% | 0.00 | 0 |
| `direct` | 64 KiB | 99.7% | 100% | 0.01 | 0 |
| `direct` | 1 MiB | 98.3% | 98.2% | 0.03 to 0.04 | 47,464 |
| `buffered` | all | 0% | 0% | 2.00 | up to 10,649 |

`main` has no byte counters.

## Files

`results/<label>/` holds, per image:

- `oha-<size>-c<conns>.json`: oha's JSON report for one cell.
- `stats-before-<size>.json`, `stats-after-<size>.json`: `/_quack/stats` around each file size.
- `console.txt`: the serial console at the end of the run.
- `instance`: the server instance id.
