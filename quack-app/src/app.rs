//! Application bring-up: logger and stats, NIC, executor hooks, and the per-core server.
use crate::device::CoreNic;
use crate::generated::{config, content, modules, tls as creds};
use crate::poller::{self, Poller};
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt;
use core::future::pending;
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use core::time::Duration;
use quack_boot::BootInfo;
use quack_counters::StatsRegistry;
use quack_http3::{QuicConfig, QuicServer, TlsCredentials};
use quack_https::{AltSvc, TcpServer, TcpServerConfig};
use quack_kernel::console::CONSOLE;
use quack_kernel::executor::IDLE;
use quack_kernel::fault::halt;
use quack_kernel::irq;
use quack_kernel::percpu::MAX_CORES;
use quack_kernel::platform;
use quack_kernel::rng::KernelRng;
use quack_kernel::runtime::{self, Hooks, RootFuture};
use quack_log::{ConsoleSink, Level, LogClock, Logger};
use quack_net::{TcpBuffers, TcpListener, UdpSocket};
use quack_service::{Clock, ModuleContext, assemble};

/// Maximum concurrent bidirectional HTTP/3 streams per connection.
const MAX_STREAMS_BIDI: u64 = 100;
/// Largest accepted HTTP/1.1 and HTTP/2 request header block.
const TCP_MAX_HEADER_BYTES: usize = 16 * 1024;

struct UartSink;
impl ConsoleSink for UartSink {
    fn write_str(&self, line: &str) {
        CONSOLE.write_bytes(line.as_bytes());
    }
}
struct BootClock;
impl LogClock for BootClock {
    fn now_micros(&self) -> u64 {
        platform::now_micros()
    }
}
impl Clock for BootClock {
    fn now_micros(&self) -> u64 {
        platform::now_micros()
    }
}
/// [`fmt::Write`] onto the console, for the QUIC server's startup diagnostics.
struct ConsoleWriter;
impl fmt::Write for ConsoleWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        CONSOLE.write_bytes(s.as_bytes());
        Ok(())
    }
}

/// A value handed out once, to the core that will own it.
struct TakeOnce<T> {
    taken: AtomicBool,
    value: UnsafeCell<Option<T>>,
}
// SAFETY: the value moves to exactly one core, guarded by `taken`. `T` is a device that is only
// used on that core afterwards.
unsafe impl<T> Sync for TakeOnce<T> {}
impl<T> TakeOnce<T> {
    fn new(v: T) -> Self {
        Self { taken: AtomicBool::new(false), value: UnsafeCell::new(Some(v)) }
    }
    fn take(&self) -> Option<T> {
        if self.taken.swap(true, Ordering::AcqRel) {
            return None;
        }
        // SAFETY: the swap above succeeded once, so this is the only access.
        unsafe { (*self.value.get()).take() }
    }
}

struct Global {
    stats: StatsRegistry,
    log: &'static Logger,
    /// One device per core that has a queue pair.
    devices: Vec<TakeOnce<CoreNic>>,
}
static GLOBAL: AtomicPtr<Global> = AtomicPtr::new(core::ptr::null_mut());
static BOOT_INFO: AtomicPtr<BootInfo> = AtomicPtr::new(core::ptr::null_mut());
static TLS_DONE: [AtomicBool; MAX_CORES] = [const { AtomicBool::new(false) }; MAX_CORES];
static POLLER: Poller = Poller;
static HOOKS: Hooks = Hooks { net: &POLLER, per_core_init, root };

fn global() -> &'static Global {
    // SAFETY: set once in `quack_app_init`, before any core runs application code, and never freed.
    unsafe { GLOBAL.load(Ordering::Acquire).as_ref() }.unwrap_or_else(|| {
        CONSOLE.write_fmt_fault(format_args!("*** FATAL: application used before init\n"));
        halt()
    })
}
/// The shared logger.
#[must_use]
pub fn log() -> &'static Logger {
    global().log
}
/// The shared counter registry.
#[must_use]
pub fn stats() -> &'static StatsRegistry {
    &global().stats
}

/// Per-core setup that must precede any use of `std`: TLS, then (boot core) the shim clock,
/// then the timer event stream. Safe to call more than once per core.
fn core_setup(core: usize) {
    if TLS_DONE[core].swap(true, Ordering::AcqRel) {
        return;
    }
    if core == 0 {
        crate::tls::init_libc();
    }
    crate::tls::install_for_this_core();
    if core == 0 {
        // SAFETY: stored by `quack_app_init` from the kernel's `&'static BootInfo`.
        if let Some(bi) = unsafe { BOOT_INFO.load(Ordering::Acquire).as_ref() } {
            quack_shim::target::init(bi);
        }
    }
    quack_shim::target::enable_event_stream();
}

/// Executor hook: runs on every core before its runtime starts.
fn per_core_init(core: usize) {
    core_setup(core);
    let devices = &global().devices;
    if let Some(dev) = devices.get(core).and_then(TakeOnce::take) {
        poller::install(core, devices.len(), dev);
        // Only cores that own a queue pair attach an LPI; the rest stay in their default poll mode.
        // IRQs are still masked here, before the core's first idle turn.
        IDLE[core].set_mode(irq::attach_core(core));
    }
}

/// Executor hook: the root future of one core.
fn root(core: usize) -> RootFuture {
    Box::pin(serve(core))
}

#[cfg(not(feature = "qemu"))]
fn init_devices(cores: usize, log: &Logger) -> Vec<TakeOnce<CoreNic>> {
    use quack_kernel::nic::{SharedEna, target::init_device};
    let shared: &'static SharedEna<_> = Box::leak(Box::new(SharedEna::new(init_device(cores, config::NET_INTERRUPTS))));
    // One queue pair per core, and no more than the cores that can run.
    let n = shared.queue_count().min(cores);
    log.info("ena", format_args!("mac {:02x?}, {n} queue pair(s) in use", shared.mac()));
    (0..n)
        // SAFETY: each queue pair is taken once here and moves to one core.
        .map(|q| TakeOnce::new(CoreNic::new(unsafe { shared.queue(q) })))
        .collect()
}

#[cfg(feature = "qemu")]
fn init_devices(_cores: usize, log: &Logger) -> Vec<TakeOnce<CoreNic>> {
    // virtio-net has a single queue pair, so only core 0 serves.
    let nic = crate::virtio::init();
    log.info("virtio", format_args!("virtio-net up (single queue pair)"));
    alloc::vec![TakeOnce::new(CoreNic::new(nic))]
}

/// Called by the kernel on the boot core after console, memory, interrupts, and PCI are ready,
/// and before the boot banner.
///
/// Brings up logging and stats, the NIC, and registers the executor hooks. The per-core
/// network stacks (DHCP), module router, and QUIC servers start when the cores run.
// `extern "Rust"` matches the kernel's `unsafe extern "Rust"` declaration in `arch.rs`.
#[unsafe(no_mangle)]
pub extern "Rust" fn quack_app_init(boot_info: &'static BootInfo) {
    BOOT_INFO.store(core::ptr::from_ref(boot_info).cast_mut(), Ordering::Release);
    core_setup(0);
    let log: &'static Logger = Box::leak(Box::new(Logger::new(&UartSink, &BootClock, Level::Info, config::LOG_LINES_PER_SECOND)));
    let stats = StatsRegistry::new();
    let cores = platform::acpi_info()
        .and_then(|a| a.madt.as_ref())
        .map_or(1, |m| m.cores().len())
        .clamp(1, MAX_CORES);
    // NIC bring-up halts with a diagnostic when there is no usable device.
    let devices = init_devices(cores, log);
    GLOBAL.store(Box::leak(Box::new(Global { stats, log, devices })), Ordering::Release);
    runtime::install(&HOOKS);
    log.info("app", format_args!("{cores} core(s) present, port {}", config::PORT));
}

async fn idle_forever() {
    pending::<()>().await;
}

/// Runs one core's server: waits for an address, builds the router from the generated
/// modules, and serves QUIC until the socket closes.
async fn serve(core: usize) {
    let g = global();
    let Some(stack) = poller::stack(core) else {
        g.log.info("app", format_args!("core {core}: no queue pair, idle"));
        return idle_forever().await;
    };
    // DHCP: core 0 negotiates, the others adopt its lease.
    let mut waited_ms = 0u64;
    while stack.borrow().ipv4_addr().is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
        waited_ms += 1;
        if waited_ms % 5000 == 0 {
            g.log.warn("dhcp", format_args!("core {core}: still waiting for an address ({} failed attempts)", stack.borrow().dhcp_failures()));
        }
    }
    let addr = stack.borrow().ipv4_addr();
    g.log.info("net", format_args!("core {core}: address {addr:?}"));

    // Modules.
    quack_static::set_store(content::STORE);
    let ctx = ModuleContext {
        clock: Arc::new(BootClock),
        log: g.log,
        spawner: tokio::runtime::Handle::current(),
        stats: g.stats.clone(),
    };
    let router = match assemble(&modules::modules(), &ctx) {
        Ok(r) => r,
        Err(e) => {
            g.log.error("app", format_args!("core {core}: cannot build router: {e}"));
            return idle_forever().await;
        }
    };

    // QUIC_Server.
    let cfg = QuicConfig {
        port: config::PORT,
        max_connections: (config::MAX_CONNECTIONS / g.devices.len().max(1)).max(1),
        idle_timeout: Duration::from_secs(config::IDLE_TIMEOUT_SECS),
        retry: config::RETRY,
        max_streams_bidi: MAX_STREAMS_BIDI,
    };
    let credentials = (!creds::CERT_CHAIN_PEM.is_empty() || !creds::KEY_PEM.is_empty())
        .then(|| TlsCredentials::new(creds::CERT_CHAIN_PEM, creds::KEY_PEM));
    let mut server = match QuicServer::new(cfg, credentials.as_ref(), &mut ConsoleWriter, &mut KernelRng, &g.stats, g.log) {
        Ok(s) => s,
        Err(e) => {
            g.log.error("quic", format_args!("core {core}: server not started: {e}"));
            return idle_forever().await;
        }
    };
    server.set_direct_udp(!cfg!(feature = "buffered-quic"));
    server.set_core(&g.stats, core);
    poller::set_drain(core, server.drain_handle());
    let sock = match UdpSocket::bind(&stack, config::PORT) {
        Ok(s) => s,
        Err(e) => {
            g.log.error("quic", format_args!("core {core}: cannot bind UDP port {}: {e:?}", config::PORT));
            return idle_forever().await;
        }
    };
    g.log.info("quic", format_args!("core {core}: listening on udp/{}", config::PORT));
    let tcp = if config::TCP_ENABLED { start_tcp(core, &stack, credentials.as_ref(), router.clone()) } else { None };
    let quic = async {
        let err = server.run(sock, router).await;
        g.log.error("quic", format_args!("core {core}: server stopped: {err}"));
    };
    match tcp {
        Some(tcp) => {
            tokio::join!(quic, tcp);
        }
        None => quic.await,
    }
    idle_forever().await;
}

/// Binds the TCP listener and builds the `TcpServer`, registering its drain handle.
///
/// Returns the future that runs it, or `None` after logging why this core serves QUIC only.
fn start_tcp(
    core: usize,
    stack: &quack_net::SharedStack<CoreNic>,
    credentials: Option<&TlsCredentials>,
    router: axum::Router,
) -> Option<impl core::future::Future<Output = ()>> {
    let g = global();
    let Some(credentials) = credentials else {
        g.log.error("tcp", format_args!("core {core}: no TLS credentials, serving QUIC only"));
        return None;
    };
    let cfg = TcpServerConfig {
        port: config::TCP_PORT,
        max_connections: (config::TCP_MAX_CONNECTIONS / g.devices.len().max(1)).max(1),
        backlog: config::TCP_BACKLOG,
        buffers: TcpBuffers { rx: config::TCP_RX_BUFFER_BYTES, tx: config::TCP_TX_BUFFER_BYTES },
        handshake_timeout: Duration::from_secs(config::TCP_HANDSHAKE_TIMEOUT_SECS),
        idle_timeout: Duration::from_secs(config::TCP_IDLE_TIMEOUT_SECS),
        max_concurrent_streams: u32::try_from(MAX_STREAMS_BIDI).unwrap_or(u32::MAX),
        max_header_bytes: TCP_MAX_HEADER_BYTES,
        alt_svc: config::ALT_SVC.then_some(AltSvc { quic_port: config::PORT, max_age_secs: config::ALT_SVC_MAX_AGE_SECS }),
    };
    let buffers = cfg.buffers;
    let server = match TcpServer::new(cfg, credentials, &g.stats, g.log) {
        Ok(s) => s,
        Err(e) => {
            g.log.error("tcp", format_args!("core {core}: server not started, serving QUIC only: {e}"));
            return None;
        }
    };
    let listener = match TcpListener::bind(stack, config::TCP_PORT, config::TCP_BACKLOG, buffers) {
        Ok(l) => l,
        Err(e) => {
            g.log.error("tcp", format_args!("core {core}: cannot bind TCP port {}, serving QUIC only: {e:?}", config::TCP_PORT));
            return None;
        }
    };
    poller::set_drain(core, server.drain_handle());
    g.log.info("tcp", format_args!("core {core}: listening on tcp/{}", config::TCP_PORT));
    Some(async move {
        let end = server.run(listener, router).await;
        g.log.info("tcp", format_args!("core {core}: server stopped: {end:?}"));
    })
}
