# QUACK

QUACK (QUIC Unikernel Application) is a Rust unikernel that boots directly on AWS Graviton (aarch64, Nitro) EC2 instances and serves HTTP/3, with optional HTTP/1.1 and HTTP/2 over TCP. There is no operating system underneath it: one image holds the kernel, a driver for the ENA network card, an IPv4 network stack, a QUIC and HTTP/3 server, an optional TLS server, and the web service modules linked in at build time.

Services are ordinary [axum](https://github.com/tokio-rs/axum) routers running on [tokio](https://tokio.rs). QUIC and HTTP/3 come from [quiche](https://github.com/cloudflare/quiche), and the network stack is [smoltcp](https://github.com/smoltcp-rs/smoltcp).

**Documentation:** the site in [`docs/site`](docs/site) covers the architecture component by component, performance, and guides. The default image serves it at `/`; you can also open [`docs/site/index.html`](docs/site/index.html) from disk.

## Features

- HTTP/3 over QUIC, with Retry, connection limits, idle timeouts and graceful drain.
- Optional HTTP/1.1 and HTTP/2 over TLS, with `Alt-Svc` so browsers move to HTTP/3.
- One tokio runtime, ENA queue pair, network stack and set of connections per core. ENA RSS steers each flow to one core, so the packet path takes no cross-core locks.
- Zero-copy UDP for established QUIC connections: quiche decrypts in the receive buffer and encrypts into the transmit buffer.
- MSI-X interrupts through the GICv3 ITS, so idle cores sleep in `wfi`; cores poll when interrupts are unavailable.
- Per-core heap caches in front of a buddy allocator.
- No filesystem, shell or file system calls. Content and TLS credentials are compiled in. W^X memory permissions.
- Reproducible builds, and an AMI in about 10 seconds.

On a c7g.xlarge, QUACK serves about 208k HTTP/3 requests per second with 1 KiB responses (p99 3.5 ms at 512 connections), and about 11 Gbit/s with 1 MiB responses. See [Performance](docs/site/performance.html) and the raw data in [`bench/`](bench).

**Scope:** EC2 Graviton instances with ENA (tested on `t4g`, `c6g` and `c7g`), plus QEMU for development. IPv4 with DHCP. HTTPS only, with no cleartext HTTP. Content and configuration are fixed at build time.

## Quick start (QEMU)

Prerequisites: [rustup](https://rustup.rs) (`rust-toolchain.toml` pins the toolchain and targets), `cmake`, an aarch64 musl C toolchain or [zig](https://ziglang.org) with `scripts/cross-env.sh`, and `qemu-system-aarch64` with the edk2 aarch64 firmware (`brew install qemu` includes it).

```sh
. scripts/cross-env.sh            # only on hosts without an aarch64 musl toolchain
QUACK_KERNEL_FEATURES=qemu,heap-checks cargo xtask build --config xtask/smoke/quack.toml
cargo xtask package
cargo xtask qemu --port 8443 --cores 2
```

From another terminal:

```sh
curl --http3-only -k https://localhost:8443/site/
curl --http2 -k -i https://localhost:8443/site/     # TCP; the response carries Alt-Svc
curl -k https://localhost:8443/_quack/stats
```

`cargo xtask qemu --gdb 1234` starts QEMU halted with a gdb stub; see `xtask/src/qemu.rs`. More in the [getting started guide](docs/site/guides/getting-started.html).

## Deploy to EC2

Also needs the AWS CLI with credentials and [coldsnap](https://github.com/awslabs/coldsnap) (`cargo install --locked coldsnap`).

```sh
cargo xtask build --config path/to/quack.toml --cores 4   # without the qemu feature
cargo xtask package
cargo xtask ami --name quack-$(date +%s) --region us-west-2
```

`build` validates the config and module mounts, embeds the content and TLS credentials, and writes `target/quack/BOOTAA64.EFI` with a size report. `package` writes the GPT disk image `target/quack/quack.img`. `ami` uploads it into an EBS snapshot with coldsnap and registers an arm64 UEFI AMI with ENA support (`--bucket <bucket>` or `--via s3` uses S3 and `ec2 import-snapshot` instead).

Launch the AMI on a Graviton instance. The security group must allow inbound UDP on `server.port`, and TCP on the TCP port when `[tcp]` is enabled. Logs go to the serial console:

```sh
aws ec2 get-console-output --instance-id i-... --latest --output text
```

See the [deploy guide](docs/site/guides/deploy.html) for certificates, launching and validation with `scripts/graviton-validate.sh`.

## Configuration

`cargo xtask build` reads the root `quack.toml`, or the file given with `--config`. The root config serves the documentation site at `/` and the counters at `/_quack`:

```toml
[server]
port = 443                 # UDP port
max_connections = 10000    # split evenly across cores
idle_timeout_secs = 30
retry = true               # QUIC Retry (address validation); default false

[tls]
dev_self_signed = true     # development only; or cert = "…pem" and key = "…key"

[tcp]                      # optional; without it, no TCP port is opened
enabled = true

[net]                      # optional
interrupts = "auto"        # default; "off" always polls

[content]
dir = "docs/site"          # served by quack-static; relative to the config file

[log]
lines_per_second = 200     # console rate limit for non-error lines

[[module]]
name = "docs"
crate = "quack-docs"
mount = "/"

[[module]]
name = "stats"
crate = "quack-stats"
mount = "/_quack"
```

Errors name the offending field, for example `tcp.backlog`. Module mounts must not overlap, except that one module at `/` may sit beside more specific mounts. The `[tcp]` fields and their defaults are `port` (`server.port`), `max_connections` (1024), `backlog` (16), `rx_buffer_bytes` and `tx_buffer_bytes` (65536), `handshake_timeout_secs` (10), `idle_timeout_secs` (`server.idle_timeout_secs`), `alt_svc` (true) and `alt_svc_max_age_secs` (86400). The [configuration reference](docs/site/guides/configuration.html) describes every field, the TCP memory budget, and the interrupt fallback reasons.

### Build features

Set with `QUACK_KERNEL_FEATURES` (comma-separated). Production images need none.

| Feature | Use |
|---|---|
| `qemu` | virtio-net instead of ENA, for QEMU |
| `heap-checks` | Run-time checks of the heap's interrupt, reentrancy and list-integrity rules; a violation prints `*** FATAL: heap: ...` and halts. On in the QEMU smoke test |
| `heap-stats` | Per-core heap lock and allocation profile counters; costs 15 to 25% of throughput |
| `small-classes` | 16 and 32 B heap size classes |
| `buffered-quic` | Route all QUIC traffic through smoltcp, to compare with the direct path |
| `irq-selftest-advisory`, `irq-selftest-skip` | Debug interrupt bring-up |
| `fault-inject` | Crash on purpose to test fault reporting |

## Adding a service module

A module is a crate that implements `quack_service::ServiceModule` and exposes it through `module()`:

```rust
use axum::{Router, routing::get};
use quack_service::{ModuleContext, ServiceModule};

pub struct Hello;

impl ServiceModule for Hello {
    fn name(&self) -> &'static str { "hello" }
    fn mount_path(&self) -> &'static str { "/hello" }
    fn router(&self, _ctx: &ModuleContext) -> Router {
        Router::new().route("/", get(|| async { "hello from quack\n" }))
    }
}

pub const fn module() -> Hello { Hello }
```

Add the crate to the workspace and as a dependency of `quack-app`, then add a `[[module]]` entry to `quack.toml`. `ModuleContext` provides the clock, the logger, a tokio spawner and the counter registry. See the [module guide](docs/site/guides/modules.html).

## Observability

- The serial console shows every boot step, the ENA bring-up, the interrupt mode of each core, and a heartbeat per core every 10 seconds.
- `GET /_quack/stats` returns every counter as JSON: ENA, network stack (including direct and buffered UDP bytes), QUIC, TCP, idle and interrupt counters, per-core counters (`core<N>_rx_frames`, `_sleep_us`, `_quic_requests`, heap cache hits, misses, refills and drains), and heap gauges (`heap_managed_bytes`, `heap_buddy_used_bytes`, `heap_peak_used_bytes`, `heap_cached_bytes`, `heap_pooled_bytes`).
- Faults print `ESR_EL1`, `FAR_EL1` and `ELR_EL1`. Map `ELR_EL1` to code with `llvm-objdump` on `target/aarch64-unknown-linux-musl/release/quack-kernel` from the same build.

See the [observability guide](docs/site/guides/observability.html).

## Crates

| Crate | Purpose |
|---|---|
| `quack-boot` | UEFI stub that loads the embedded kernel ELF and calls `ExitBootServices` |
| `quack-kernel` | Entry, exceptions, MMU, GICv3, ITS and IORT, timer, PSCI, ACPI, PCI, console, executors |
| `quack-shim` | Linux syscall layer for musl, `std` and BoringSSL |
| `quack-mem` | Page tables, buddy allocator, per-core caches, DMA allocator |
| `quack-ena` | ENA driver over a `Hal` trait, with a software device model for host tests |
| `quack-net` | smoltcp wrapper, async UDP and TCP sockets, direct UDP path |
| `quack-http3` | QUIC server and HTTP/3 to axum bridge |
| `quack-https` | TLS over TCP, HTTP/1.1 and HTTP/2 through hyper, `Alt-Svc` |
| `quack-service` | `ServiceModule` trait, `ModuleContext`, mount validation |
| `quack-static` | Static content module |
| `quack-docs` | Serves the documentation site in `docs/site` |
| `quack-stats` | Counters module (`/_quack/stats`) |
| `quack-counters` | Named atomic counter registry |
| `quack-log` | Leveled, rate-limited logger |
| `quack-config` | `quack.toml` parsing and validation |
| `quack-app` | Generated main: links the configured modules and brings up each core |
| `quack-virtio-net` | virtio-net device for QEMU, development only |
| `xtask` | `build`, `package`, `ami` and `qemu` commands |

## Testing

```sh
cargo test --workspace                                  # host tests, including the ENA and ITS models
cargo test --release -p quack-net --test packet_path    # steady-state UDP path makes no allocations
. scripts/cross-env.sh && scripts/ci-checks.sh all      # dependency, ELF, clippy and cargo-deny checks
cargo test -p xtask --test qemu_smoke -- --nocapture    # boots images in QEMU with 1 and 4 cores
```

`ci-checks.sh elf` needs a built image. CI (`.github/workflows/ci.yml`) runs these checks on Linux. The QEMU smoke test skips with a message when QEMU, the firmware or zig is missing. `scripts/graviton-validate.sh` tests an AMI on a real instance; its header lists the environment variables.

## License

Licensed under either of MIT or Apache-2.0, at your option (as declared in `Cargo.toml`).
