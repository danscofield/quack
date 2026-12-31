# QUACK

QUACK (QUIC Unikernel Application) is a Rust unikernel that boots directly on AWS Graviton (aarch64, Nitro) EC2 instances and serves HTTP/3. There is no operating system, filesystem, or user/kernel split: one image holds the kernel runtime, an ENA network driver, an IPv4/UDP stack, a QUIC and HTTP/3 server, and the web service modules linked in at build time.

Services are ordinary [axum](https://github.com/tokio-rs/axum) routers running on [tokio](https://tokio.rs). QUIC and HTTP/3 come from [quiche](https://github.com/cloudflare/quiche), and the network stack is [smoltcp](https://github.com/smoltcp-rs/smoltcp). The prototype ships a static content module (files embedded in the image and served from memory) and a counters module.

## Status

Prototype. It boots on a `t4g.small`, gets an address over DHCP, and passes `scripts/graviton-validate.sh`: 64 of 64 HTTP/3 requests return 200, and both receive queues carry traffic.

Known limits:

- IPv4 only. No TCP, so no HTTP/1.1 or HTTP/2 fallback.
- ENA is polled, not interrupt driven. An idle core sleeps in `wfi` and wakes every 50 µs to 1 ms.
- The ENA low-latency queue (LLQ) path is implemented but has not run on hardware yet. `t4g` instances do not offer LLQ, so transmit uses host-memory queues.
- Not benchmarked yet.

## How it works

```
UEFI firmware
  └─ quack-boot        UEFI stub: memory map, ACPI, RNG seed, ExitBootServices
       └─ quack-kernel  MMU, GICv3, timer, PSCI, ACPI/PCI, console, per-core executors
            ├─ quack-ena     ENA driver (admin queue, I/O queues, RSS)
            ├─ quack-net     smoltcp: Ethernet, ARP, IPv4, ICMP echo, UDP, DHCP
            ├─ quack-http3   quiche QUIC server and HTTP/3 to axum bridge
            └─ modules       axum routers (quack-static, quack-stats, ...)
```

- The kernel and application are one statically linked `aarch64-unknown-linux-musl` program. Syscalls go to `quack-shim` instead of a kernel, so `std`, tokio, and BoringSSL (used by quiche) work unchanged.
- Each core runs its own tokio `current_thread` runtime and owns one ENA queue pair, its network stack, and its QUIC connections. ENA RSS steers each flow to one queue, so the packet path has no cross-core locks. The cores share only the DHCP lease and ARP replies.
- Static content is compiled into the image as byte arrays, along with a path table.

The design and requirements are in [`.kiro/specs/quack-unikernel`](.kiro/specs/quack-unikernel).

### Crates

| Crate | Purpose |
|---|---|
| `quack-boot` | UEFI stub that loads the embedded kernel ELF and calls `ExitBootServices` |
| `quack-kernel` | Kernel runtime: entry, exceptions, MMU, GICv3, timer, PSCI, ACPI, PCI, console, executor glue |
| `quack-shim` | Replacement for the musl syscall layer |
| `quack-mem` | Page tables, physical page allocator, DMA allocator |
| `quack-ena` | ENA driver over a `Hal` trait, with a software device model for host tests |
| `quack-net` | smoltcp wrapper and async UDP socket |
| `quack-http3` | QUIC server and HTTP/3 to axum bridge |
| `quack-service` | `ServiceModule` trait, `ModuleContext`, and mount validation |
| `quack-static` | Static content module |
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
cargo xtask build --config xtask/smoke/quack.toml
cargo xtask package
```

`build` validates the config and the module mounts, embeds the content directory and TLS credentials, builds the kernel, embeds it in the UEFI stub, and writes `target/quack/BOOTAA64.EFI`. It also prints a size report. `package` wraps that file in a GPT disk image with an EFI System Partition: `target/quack/quack.img`.

Builds are reproducible. Directory walks are sorted, timestamps are fixed through `SOURCE_DATE_EPOCH`, paths are remapped, and the GPT and FAT writer is deterministic.

`xtask/smoke/quack.toml` is the only config in the repository. It listens on UDP 8443 and serves its `site/` directory under `/site`. Write your own `quack.toml` for anything else (see [Configuration](#configuration)).

## Run locally in QEMU

QEMU has no ENA device, so local images are built with the `qemu` feature, which uses virtio-net instead:

```sh
QUACK_KERNEL_FEATURES=qemu cargo xtask build --config xtask/smoke/quack.toml
cargo xtask package
cargo xtask qemu --port 8443 --cores 2
```

QEMU forwards UDP `--port` from the host to the guest. From another terminal, run:

```sh
curl --http3-only -k https://localhost:8443/site/
```

`cargo xtask qemu --gdb 1234` starts QEMU halted with a gdb stub on that port. See `xtask/src/qemu.rs` for LLDB and GDB instructions.

## Deploy to EC2

```sh
cargo xtask build --config path/to/quack.toml   # without the qemu feature
cargo xtask package
cargo xtask ami --name quack-$(date +%s) --region us-west-2
```

`ami` uploads the disk image straight into an EBS snapshot with coldsnap, which takes about 10 seconds, then registers an arm64 UEFI AMI with ENA support and prints its id. The AMI name must be unique within the region. To use an S3 upload and `ec2 import-snapshot` instead, which takes several minutes and needs the `vmimport` service role, pass `--bucket <bucket>` or `--via s3`.

Launch the AMI on a Graviton instance type. The instance's security group must allow inbound **UDP** on the configured port. HTTP/3 does not use TCP. ICMP is not needed, but `ping` only gets an answer if the group allows it.

Boot progress and logs go to the serial console:

```sh
aws ec2 get-console-output --instance-id i-... --latest --output text
```

## Configuration

`cargo xtask build --config <file>` reads a `quack.toml`:

```toml
[server]
port = 443                 # UDP port
max_connections = 10000    # split evenly across cores
idle_timeout_secs = 30
retry = true               # QUIC Retry (address validation); default false

[tls]
cert = "certs/server.pem"  # PEM certificate chain
key = "certs/server.key"   # PEM private key
# or, for development only:
# dev_self_signed = true

[content]
dir = "site/"              # embedded into the image; relative to the config file

[log]
lines_per_second = 200     # console rate limit for non-error lines

[[module]]
name = "static"
crate = "quack-static"
mount = "/"

[[module]]
name = "stats"
crate = "quack-stats"
mount = "/_quack"
```

Errors name the offending field. Module mounts must not overlap.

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
. scripts/cross-env.sh && scripts/ci-checks.sh all   # dependency, ELF, clippy, and cargo-deny checks
cargo test -p xtask --test qemu_smoke -- --nocapture
```

`ci-checks.sh elf` needs a built image, and the target clippy step needs the cross environment. CI (`.github/workflows/ci.yml`) runs these checks on Linux in that order.

The QEMU smoke test boots the image with 1 and 4 cores. It checks the boot line, the DHCP lease, an HTTP/3 request (through a host `quiche-client` when one is available), and shutdown. It skips with a message when QEMU, the firmware, or zig is missing.

`scripts/graviton-validate.sh` tests a real instance. It launches an AMI and checks the boot line and ENA bring-up. It then sends HTTP/3 requests from a client host in the same VPC, checks that more than one receive queue carried traffic, and terminates the instance. The header of the script lists its environment variables. For an image built from the smoke config:

```sh
AMI_ID=ami-... SUBNET_ID=subnet-... SECURITY_GROUP=sg-... CLIENT_HOST=user@client \
INSTANCE_TYPE=t4g.small QUACK_PORT=8443 REQUEST_PATH=/site/ \
scripts/graviton-validate.sh
```

## Debugging on hardware

The console carries everything needed to diagnose a failed boot:

- The PCI functions and ECAM windows found.
- Each ENA initialization step, with the values read and the choices made. On failure it adds the register and admin completion state, then a BAR0 register dump.
- A heartbeat from each core every 10 seconds, with its poll count, frames received and sent, and receive ring state.
- Fault reports with `ESR_EL1`, `FAR_EL1`, and `ELR_EL1`.

To map an `ELR_EL1` value to code, disassemble the kernel ELF from the same build. The pinned toolchain's `llvm-tools` component includes `llvm-objdump`. It is not on `PATH`:

```sh
OBJDUMP="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/llvm-objdump"
"$OBJDUMP" -d -C -l --start-address=<ELR-0x40> --stop-address=<ELR+0x20> \
  target/aarch64-unknown-linux-musl/release/quack-kernel
```

The ELF must come from the build that produced the image. `BOOTAA64.EFI` embeds it, so a later rebuild gives different addresses.

Counters are served at `/_quack/stats` when the stats module is mounted there.

## License

Licensed under either of MIT or Apache-2.0, at your option (as declared in `Cargo.toml`).
