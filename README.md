# QUACK

QUACK (QUIC Unikernel Application) is a Rust unikernel that boots directly on AWS Graviton (aarch64, Nitro) EC2 instances and serves HTTP/3, with optional HTTP/1.1 and HTTP/2 over TCP. There is no operating system, filesystem, or user/kernel split: one image holds the kernel runtime, an ENA network driver, an IPv4 UDP and TCP stack, a QUIC and HTTP/3 server, an optional TLS server for HTTP/1.1 and HTTP/2, and the web service modules linked in at build time.

Services are ordinary [axum](https://github.com/tokio-rs/axum) routers running on [tokio](https://tokio.rs). QUIC and HTTP/3 come from [quiche](https://github.com/cloudflare/quiche), and the network stack is [smoltcp](https://github.com/smoltcp-rs/smoltcp). The default image serves the documentation site at `/` and mounts the counters module at `/_quack`. The static content module remains available for other configs; it embeds a content directory in the image and serves those files from memory.

## Status

Prototype. It boots on `t4g` and `c7g` instances, gets an address over DHCP, and passes `scripts/graviton-validate.sh`: 64 of 64 HTTP/3 requests return 200, and every receive queue carries traffic. On `c7g.xlarge`, every core runs in interrupt mode (see [Network interrupts](#network-interrupts)).

Known limits:

- IPv4 only. TCP, with HTTP/1.1 and HTTP/2 over TLS, is opt-in through the `[tcp]` section. There is no cleartext HTTP, `h2c`, or port-80 redirect.
- The ENA low-latency queue (LLQ) transmit path has run on c7g hardware, including the recorded c7g.xlarge benchmark where each console shows tx LLQ. The user reports that the path has run many times. `t4g` instances do not offer LLQ, so those instances transmit with host-memory queues.

## How it works

```
UEFI firmware
  └─ quack-boot        UEFI stub: memory map, ACPI, RNG seed, ExitBootServices
       └─ quack-kernel  MMU, GICv3 and ITS, timer, PSCI, ACPI/PCI, console, per-core executors
            ├─ quack-ena     ENA driver (admin queue, I/O queues, RSS, MSI-X)
            ├─ quack-net     smoltcp: Ethernet, ARP, IPv4, ICMP echo, UDP, TCP, DHCP
            ├─ quack-http3   quiche QUIC server and HTTP/3 to axum bridge
            ├─ quack-https   TLS over TCP: HTTP/1.1 and HTTP/2 to axum, Alt-Svc (optional)
            └─ modules       axum routers (quack-docs, quack-static, quack-stats, ...)
```

- The kernel and application are one statically linked `aarch64-unknown-linux-musl` program. Syscalls go to `quack-shim` instead of a kernel, so `std`, tokio, and BoringSSL (used by quiche) work unchanged.
- Each core runs its own tokio `current_thread` runtime and owns one ENA queue pair, its network stack, and its QUIC connections. ENA RSS steers each flow to one queue, so the packet path has no cross-core locks. The cores share only the DHCP lease and ARP replies.
- Each queue pair has its own MSI-X vector and LPI. An idle core spins briefly, then sleeps in `wfi` until its queue's interrupt or a timer wakes it. Without a usable interrupt path the core polls instead.
- For established QUIC connections, quiche can decrypt validated short-header packets directly in completed RX slots. Only connection IDs are queued for the Tokio task; the driver reposts each slot before HTTP/3 handlers run. Unknown connections, handshakes and packets arriving while the task is busy use smoltcp's UDP queue.
- On TX, quiche writes into a reserved NIC slot after 42 bytes of Ethernet/IPv4/UDP headroom. The stack fills headers and checksums in place. ENA LLQ still copies the inline prefix. smoltcp handles ARP discovery, DHCP, ICMP and TCP. Direct UDP uses a small mirror of local ARP mappings and the lease's default gateway. Missing neighbors, TX stalls and path changes fall back to buffered sends.
- Static content is compiled into the image as byte arrays, along with a path table. HTTP/3 shares response `Bytes` with quiche's stream send queue. QUIC packet assembly, encryption and stream reassembly still move data.

The design and requirements are in [`.kiro/specs/quack-unikernel`](.kiro/specs/quack-unikernel).

### Crates

| Crate | Purpose |
|---|---|
| `quack-boot` | UEFI stub that loads the embedded kernel ELF and calls `ExitBootServices` |
| `quack-kernel` | Kernel runtime: entry, exceptions, MMU, GICv3, ITS and IORT, timer, PSCI, ACPI, PCI, console, executor glue |
| `quack-shim` | Replacement for the musl syscall layer |
| `quack-mem` | Page tables, physical page allocator, DMA allocator |
| `quack-ena` | ENA driver over a `Hal` trait, with a software device model for host tests |
| `quack-net` | smoltcp wrapper, async UDP socket, and TCP listener and stream |
| `quack-http3` | QUIC server and HTTP/3 to axum bridge |
| `quack-https` | TCP server: TLS (BoringSSL), HTTP/1.1 and HTTP/2 to axum through hyper, and the `Alt-Svc` header |
| `quack-service` | `ServiceModule` trait, `ModuleContext`, and mount validation |
| `quack-static` | Static content module |
| `quack-docs` | Example module that serves the documentation site in `docs/site` |
| `quack-stats` | Counters module (`/_quack/stats`) |
| `quack-counters` | Named atomic counter registry |
| `quack-log` | Leveled, rate-limited logger |
| `quack-config` | `quack.toml` parsing and validation |
| `quack-app` | The generated main: links the configured modules and embeds the content |
| `quack-virtio-net` | Dev-only virtio-net device for QEMU |
| `xtask` | `build`, `package`, `ami`, and `qemu` commands |

## Prerequisites

- [rustup](https://rustup.rs). `rust-toolchain.toml` pins the nightly, its components, and the `aarch64-unknown-linux-musl` and `aarch64-unknown-uefi` targets. They install on first use.
- `cmake`, to build the BoringSSL that quiche vendors.
- An aarch64 musl C toolchain. On a host without one (macOS, for example), install [zig](https://ziglang.org) and source `scripts/cross-env.sh` before building. It sets up zig as the C/C++ compiler and the matching headers and libraries.
- For EC2: the AWS CLI with credentials, and [coldsnap](https://github.com/awslabs/coldsnap) (`cargo install --locked coldsnap`).
- For local runs: `qemu-system-aarch64` and the edk2 aarch64 firmware (`brew install qemu` includes it).

## Build

```sh
. scripts/cross-env.sh            # only on hosts without an aarch64 musl toolchain
cargo xtask build
cargo xtask package
```

`build` validates the config and the module mounts, embeds the content directory and TLS credentials, builds the kernel, embeds it in the UEFI stub, and writes `target/quack/BOOTAA64.EFI`. It also prints a size report. `package` wraps that file in a GPT disk image with an EFI System Partition: `target/quack/quack.img`. When `--config` is omitted, `build` reads the root `quack.toml`.

Builds are reproducible. Directory walks are sorted, timestamps are fixed through `SOURCE_DATE_EPOCH`, paths are remapped, and the GPT and FAT writer is deterministic.

The default config listens on UDP 443 and, with `[tcp]` enabled, TCP 443. It mounts `quack-docs` at `/`, so `GET /` returns the documentation site's `index.html`, and `/styles.css` and `/app.js` return those files. It also mounts `quack-stats` at `/_quack`. `xtask/smoke/quack.toml` is the QEMU smoke config: it listens on 8443 and serves its `site/` directory under `/site`. Pass `--config` to use that file or your own `quack.toml` (see [Configuration](#configuration)).

## Run locally in QEMU

QEMU has no ENA device, so local images are built with the `qemu` feature, which uses virtio-net instead:

```sh
QUACK_KERNEL_FEATURES=qemu cargo xtask build --config xtask/smoke/quack.toml
cargo xtask package
cargo xtask qemu --port 8443 --cores 2
```

QEMU forwards UDP and TCP `--port` from the host to the guest. From another terminal, run:

```sh
curl --http3-only -k https://localhost:8443/site/
curl --http2 -k -i https://localhost:8443/site/     # TCP; the response carries Alt-Svc
curl --http1.1 -k -i https://localhost:8443/site/
```

`cargo xtask qemu --gdb 1234` starts QEMU halted with a gdb stub on that port. See `xtask/src/qemu.rs` for LLDB and GDB instructions.

## Deploy to EC2

```sh
cargo xtask build --config path/to/quack.toml   # without the qemu feature
cargo xtask package
cargo xtask ami --name quack-$(date +%s) --region us-west-2
```

`ami` uploads the disk image straight into an EBS snapshot with coldsnap, which takes about 10 seconds, then registers an arm64 UEFI AMI with ENA support and prints its id. The AMI name must be unique within the region. To use an S3 upload and `ec2 import-snapshot` instead, which takes several minutes and needs the `vmimport` service role, pass `--bucket <bucket>` or `--via s3`.

Launch the AMI on a Graviton instance type. The instance's security group must allow inbound **UDP** on the configured port for HTTP/3. When `[tcp]` is enabled, it must also allow inbound **TCP** on the TCP port (`[tcp] port`, which defaults to `server.port`). For example:

```sh
aws ec2 authorize-security-group-ingress --group-id sg-... --protocol udp --port 443 --cidr 0.0.0.0/0
aws ec2 authorize-security-group-ingress --group-id sg-... --protocol tcp --port 443 --cidr 0.0.0.0/0
```

Without the TCP rule, browsers cannot reach the first HTTP/1.1 or HTTP/2 response that tells them about HTTP/3. ICMP is not needed, but `ping` only gets an answer if the group allows it.

Boot progress and logs go to the serial console:

```sh
aws ec2 get-console-output --instance-id i-... --latest --output text
```

## Configuration

`cargo xtask build` reads the root `quack.toml`. `cargo xtask build --config <file>` reads another file. The default config is:

```toml
[server]
port = 443                 # UDP port
max_connections = 10000    # split evenly across cores
idle_timeout_secs = 30
retry = true               # QUIC Retry (address validation); default false

[tls]
dev_self_signed = true     # development only; or set cert and key to PEM files

[tcp]                      # optional; without it, no TCP port is opened
enabled = true             # default false

[content]
dir = "docs/site"          # embedded into the image; relative to the config file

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

Errors name the offending field, for example `tcp.backlog`. Module mounts must not overlap. The root `/` may sit beside a more specific mount such as `/_quack`; two modules may not share `/`, and `/site` still overlaps `/site/stats`.

The other `[tcp]` fields keep their documented defaults: `port` is `server.port`, `max_connections` is 1024, `backlog` is 16, `rx_buffer_bytes` and `tx_buffer_bytes` are 65536, `handshake_timeout_secs` is 10, `idle_timeout_secs` is `server.idle_timeout_secs`, `alt_svc` is true, and `alt_svc_max_age_secs` is 86400. A PEM certificate chain and key look like this:

```toml
[tls]
cert = "certs/server.pem"  # PEM certificate chain
key = "certs/server.key"   # PEM private key
```

### TCP, HTTP/1.1, HTTP/2, and Alt-Svc

With `[tcp] enabled = true`, each core also listens on the TCP port. It completes TLS (1.2 or 1.3, with the same certificate as QUIC), negotiates `h2` or `http/1.1` through ALPN, and passes requests to the same router as HTTP/3. A client that offers no ALPN gets HTTP/1.1. There is no cleartext HTTP.

Each TCP response carries `Alt-Svc: h3=":<server.port>"; ma=<alt_svc_max_age_secs>`, so a browser that arrived over TCP switches to HTTP/3 on later requests. A module that sets its own `Alt-Svc` header keeps it. HTTP/3 responses never carry the header. Set `alt_svc = false` to turn it off. The advertised port is the QUIC port (`server.port`), not the TCP port.

Without a `[tcp]` section the image opens no TCP port and behaves as before.

#### TCP memory budget

TCP buffers are allocated per connection, and each core also holds `backlog` listening sockets up front. The memory the TCP path needs is about:

```
budget = (rx_buffer_bytes + tx_buffer_bytes + 48 KiB) * (max_connections + backlog * cores)
```

The 48 KiB term estimates BoringSSL record buffers plus hyper's read and write buffers per connection. With the defaults on 2 cores, that is (64 + 64 + 48) KiB * (1024 + 16 * 2), about 181.5 MiB. The defaults suit instances with 2 GiB of memory or more. On a smaller instance, lower `max_connections` or the buffer sizes.

`cargo xtask build` prints the budget in its report when TCP is enabled. It does not know the core count of the instance, so it assumes 2. Pass `--cores N` for the instance type you will launch:

```sh
cargo xtask build --config path/to/quack.toml --cores 4
```

### Network interrupts

Each core wakes from its ENA queue's MSI-X interrupt, delivered through the GICv3 Interrupt Translation Service (ITS) as an LPI. An idle core spins for 10 to 50 µs, then sleeps in `wfi` until a packet arrives, so a packet after an idle period is handled at once. A safety timer still wakes the core every 10 ms (1 ms while it has open connections). Under sustained load the core keeps polling and does not sleep.

```toml
[net]
interrupts = "auto"   # default: use interrupts when every prerequisite holds, otherwise poll
# interrupts = "off"  # always poll
```

Any other value is a configuration error. `auto` never breaks networking: when a prerequisite is missing, the core polls and the console prints the reason. In poll mode an idle core sleeps on a timer that backs off from 50 µs to 1 ms.

Each core decides separately. At boot, every core that owns a queue pair raises a test LPI through the ITS and stays in interrupt mode only if it receives it. At run time, a core that repeatedly finds completions without an interrupt goes back to polling.

Fallback reasons, as printed on the console:

| Reason | Meaning |
| --- | --- |
| `disabled by config` | `[net] interrupts = "off"` |
| `nic has no interrupts` | The device is polled only. This is the virtio path on QEMU. |
| `no ITS in MADT` | The ACPI MADT lists no GIC ITS |
| `no LPI support` | The GIC does not support LPIs |
| `LPIs enabled by firmware` | `GICR_CTLR.EnableLPIs` was already set |
| `no IORT` / `no IORT mapping` | The ACPI IORT is absent, or has no mapping for the ENA requester ID |
| `ITS init failed` | ITS table setup or the device mapping failed |
| `too few MSI-X vectors` | The ENA exposes fewer MSI-X vectors than queue pairs plus one |
| `device rejected routing` | The ENA driver could not route the MSI-X vectors |
| `attach failed` / `self-test failed` | One core failed to attach or did not receive its test LPI. Only that core polls. |
| `lost interrupts` | A core in interrupt mode saw 16 consecutive timer wake-ups with completions and no interrupt, and went back to polling |

Console lines:

- `irq: mode interrupt` or `irq: mode poll (<reason>)` once, after the global checks.
- `its: self-test ok (core N, test lpi L, T us)` or `its: self-test failed (...)` for each core's test LPI.
- `irq: core N interrupt (lpi L, event E, self-test T us)` or `irq: core N poll (<reason>)` when a core attaches. A core that goes back to polling at run time prints `irq: core N poll (<reason>)` again.
- Other `irq:` lines report the ITS, IORT, and redistributor values found during setup.
- Each core's heartbeat line ends with `; irq <mode> wakes W spurious S rearms R/RACES spin HITS/MISSES sleeps Z wd D`.

Per-core counters in the stats registry: `irq_wakes`, `irq_spurious`, `irq_rearms`, `irq_rearm_races`, `irq_watchdog_hits`, `spin_turns`, `spin_hits`, `spin_misses`, `parks`, `sleeps`, and `timer_wakes`.

QEMU has no ENA, so its NIC is always polled, but the ITS setup and the self-test still run. `cargo xtask qemu --its on|off` (default `on`) sets `its=` on the `virt` machine. With `on`, the console shows `irq: mode poll (nic has no interrupts)`. With `off`, it shows `irq: mode poll (no ITS in MADT)`.

To compare the two modes, build two images that differ only in `[net] interrupts` and pass them to `scripts/irq-compare.sh` as `AMI_INTERRUPT` and `AMI_POLL`. For each instance type in `INSTANCE_TYPES`, it reports idle wake-ups per second, ICMP and HTTP/3 latency after an idle gap (p50 and p99), and HTTP/3 latency under concurrent clients. The header of the script lists its environment variables.

## Adding a service module

A module is a crate that implements `quack_service::ServiceModule` and exposes it through a `module()` function:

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

To include it in an image:

1. Add the crate to the workspace and as a dependency of `quack-app` in `quack-app/Cargo.toml`.
2. Add a `[[module]]` entry to `quack.toml`. The `mount` there overrides `mount_path()`.

`ModuleContext` provides the clock, the logger, a tokio spawner, and the counter registry.

## Testing

```sh
cargo test --workspace                          # host tests, including the ENA device model
cargo test --release -p quack-net --test packet_path  # steady-state UDP allocation check with fixed NIC slots
cargo test --release -p quack-net --test packet_path compare_udp_paths -- --ignored --nocapture
. scripts/cross-env.sh && scripts/ci-checks.sh all   # dependency, ELF, clippy, and cargo-deny checks
cargo test -p xtask --test qemu_smoke -- --nocapture
```

`ci-checks.sh elf` needs a built image, and the target clippy step needs the cross environment. CI (`.github/workflows/ci.yml`) runs these checks on Linux in that order.

`compare_udp_paths` times 1,350-byte unicast datagrams through two host stacks using preallocated slots, without encryption or NIC hardware. For an on-device comparison build the same config with and without `QUACK_KERNEL_FEATURES=buffered-quic`. The default enables direct UDP; `net_udp_rx_direct` and `net_udp_tx_direct` count datagrams that bypassed socket buffering and are subsets of `net_rx_accepted` and `net_tx_frames`. `net_udp_{rx,tx}_direct_bytes` and `net_udp_{rx,tx}_buffered_bytes` count UDP payload bytes on each path. The buffered path copies each payload byte twice per direction and the direct path copies none, so the stack's copies per payload byte are `2 * buffered / (direct + buffered)`.

`bench/` holds on-device benchmark runs: the config, the driver script, the raw [oha](https://github.com/hatoo/oha) reports and stats snapshots, and a summary of each run.

The QEMU smoke test boots the image with 1 and 4 cores. It checks the boot line, the DHCP lease, an HTTP/3 request (through a host `quiche-client` when one is available), and shutdown. It skips with a message when QEMU, the firmware, or zig is missing.

`scripts/graviton-validate.sh` tests a real instance. It launches an AMI and checks the boot line and ENA bring-up. It then sends HTTP/3 requests from a client host in the same VPC, checks that more than one receive queue carried traffic, and terminates the instance. When the image enables `[tcp]`, it also sends HTTP/2 and HTTP/1.1 requests over TCP and checks the protocol version, the status, and the `Alt-Svc` header (`TCP_CHECKS=0` skips this). `EXPECT_IRQ_MODE=interrupt` (or `poll`) also requires every core to attach in that mode and, for `interrupt`, every queue that received frames to report interrupts. The instance's security group must allow inbound TCP on the TCP port from the client. The header of the script lists its environment variables. For an image built from the smoke config:

```sh
AMI_ID=ami-... SUBNET_ID=subnet-... SECURITY_GROUP=sg-... CLIENT_HOST=user@client \
INSTANCE_TYPE=c7g.xlarge QUACK_PORT=8443 REQUEST_PATH=/site/ EXPECT_IRQ_MODE=interrupt \
scripts/graviton-validate.sh
```

## Debugging on hardware

The console carries everything needed to diagnose a failed boot:

- The PCI functions and ECAM windows found.
- Each ENA initialization step, with the values read and the choices made. On failure it adds the register and admin completion state, then a BAR0 register dump.
- A heartbeat from each core every 10 seconds, with its poll count, frames received and sent, receive ring state, and interrupt counters.
- The interrupt mode of each core and, when a core polls, the reason.
- Fault reports with `ESR_EL1`, `FAR_EL1`, and `ELR_EL1`.

To map an `ELR_EL1` value to code, disassemble the kernel ELF from the same build. The pinned toolchain's `llvm-tools` component includes `llvm-objdump`. It is not on `PATH`:

```sh
OBJDUMP="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/llvm-objdump"
"$OBJDUMP" -d -C -l --start-address=<ELR-0x40> --stop-address=<ELR+0x20> \
  target/aarch64-unknown-linux-musl/release/quack-kernel
```

The ELF must come from the build that produced the image. `BOOTAA64.EFI` embeds it, so a later rebuild gives different addresses.

Counters are served at `/_quack/stats` when the stats module is mounted there.

Two debug-only kernel features help when interrupts do not come up. Build with `QUACK_KERNEL_FEATURES=irq-selftest-advisory` to keep a core in interrupt mode after a failed self-test and log every ITS command and the GIC state. Add `irq-selftest-skip` to skip the self-test entirely. Do not ship images built with either.

## License

Licensed under either of MIT or Apache-2.0, at your option (as declared in `Cargo.toml`).
