# Per-core counters with padded per-core arrays (2026-12-31)

Same run as [`../2026-12-31-c7g-per-core`](../2026-12-31-c7g-per-core/README.md), with `IDLE` (`CoreIdle`), `KernelSections`, and `ARP_INBOX` padded to 128 bytes per core. AMI `ami-0f09fb20b51eb4754`.

| Flows | Requests/s (server) | Awake µs per request, cores 0 / 1 / 2 / 3 |
|---|---|---|
| 128 | 27,312 | 177 / 124 / 123 / 68 |
| 512 | 27,279 | 162 / 118 / 119 / 75 |
| 768 | 27,204 | 158 / 118 / 118 / 77 |

Padding moved the split between cores but did not change the total, so false sharing in those arrays is not the limit.

A third run published the per-core counters to the shared registry only every 50 ms, instead of on every poll (AMI `ami-0a67f1a4a64e5d277`, results in [`../2026-12-31-c7g-publish-50ms`](../2026-12-31-c7g-publish-50ms/)). oha's throughput fell slightly (32.9k against 36.2k requests/s at 128 flows), and the change was reverted. With 16 flows, core 1 received none, and the other three cores served 38.4k requests/s at 71 to 86 µs each, against 95 to 160 µs at 128 flows and more.
