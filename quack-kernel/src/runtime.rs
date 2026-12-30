//! Per-core tokio `current_thread` executors, the idle park loop, secondary
//! core start, and panic policy. Bare-metal target only.
//!
//! Each core builds its own runtime. When a runtime runs out of work, tokio
//! calls the `on_thread_park` hook ([`park_once`]), which polls the network,
//! arms the architectural timer, and executes `wfi`. The hook then wakes the
//! core's tick task ([`Tick`]), so tokio's own park (a condvar wait, which would
//! block inside a `futex` syscall with interrupts masked) returns immediately and
//! only advances its timer wheel and polls tasks. An idle core therefore wakes at most every
//! [`MAX_INTERVAL_US`] and sooner when the network stack asks.
//!
//! Panic policy: the hook installed by [`install_panic_hook`] prints the
//! message and location. A panic inside a kernel section (network poll, park
//! hook, bring-up) halts the core. A panic in a task unwinds to tokio's task
//! boundary, which ends only that task.
use crate::arch::current_core;
use crate::console::CONSOLE;
use crate::executor::{IDLE, KERNEL, MAX_INTERVAL_US, secondary_targets, wake_deadline_us};
use crate::fault::halt;
use crate::percpu::PERCPU;
use crate::platform;
use crate::psci;
use crate::timer::micros_to_ticks;
use alloc::boxed::Box;
use core::arch::asm;
use core::future::Future;
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Network progress source, polled on every idle turn.
pub trait NetPoller: Sync {
    /// Handles device completions and the protocol stack on `core`. Returns
    /// true when anything happened (packets moved or sockets woke tasks).
    fn poll(&self, core: usize) -> bool;
    /// Microsecond time (see [`platform::now_micros`]) of the stack's next
    /// timer, if any.
    fn next_deadline_us(&self, core: usize) -> Option<u64>;
}

/// A [`NetPoller`] for images without a network device.
#[derive(Clone, Copy, Debug)]
pub struct NoNet;

impl NetPoller for NoNet {
    fn poll(&self, _core: usize) -> bool {
        false
    }
    fn next_deadline_us(&self, _core: usize) -> Option<u64> {
        None
    }
}

/// Root future of one core.
pub type RootFuture = Pin<Box<dyn Future<Output = ()> + 'static>>;

/// What the application plugs into the executor. Registered once with [`install`].
#[allow(missing_debug_implementations)]
pub struct Hooks {
    /// Network poller shared by all cores.
    pub net: &'static dyn NetPoller,
    /// Runs on each core before its first use of `std` (thread pointer and
    /// TLS setup, `quack_shim::target::enable_event_stream`).
    pub per_core_init: fn(core: usize),
    /// Builds the root future of a core. It runs inside that core's runtime.
    pub root: fn(core: usize) -> RootFuture,
}

static HOOKS: AtomicPtr<Hooks> = AtomicPtr::new(ptr::null_mut());

/// Registers the application hooks. Call on the boot core before [`run_boot_core`].
pub fn install(hooks: &'static Hooks) {
    HOOKS.store(ptr::from_ref(hooks).cast_mut(), Ordering::Release);
}

fn hooks() -> Option<&'static Hooks> {
    // SAFETY: only `install` writes, with a pointer to a `'static` `Hooks`.
    unsafe { HOOKS.load(Ordering::Acquire).as_ref() }
}

/// Marks the calling core as running kernel code until dropped.
struct KernelSection(usize);

impl KernelSection {
    fn enter(core: usize) -> Self {
        KERNEL.enter(core);
        Self(core)
    }
}

impl Drop for KernelSection {
    fn drop(&mut self) {
        KERNEL.exit(self.0);
    }
}

/// Prints panics. Halts when the panic is in a kernel section.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let core = current_core();
        let kernel = KERNEL.in_kernel(core);
        CONSOLE.write_fmt_fault(format_args!(
            "*** PANIC on core {core} ({}): {info}\n",
            if kernel { "kernel, halting" } else { "task terminated" }
        ));
        if kernel {
            halt();
        }
    }));
}

/// Per-core waker of the [`Tick`] task. Only the owning core touches its slot (the tick
/// task and the park hook both run on that core's `current_thread` runtime).
struct TickSlot(core::cell::UnsafeCell<Option<core::task::Waker>>);
// SAFETY: each slot is used by one core only, see above.
unsafe impl Sync for TickSlot {}
static TICKS: [TickSlot; crate::percpu::MAX_CORES] =
    [const { TickSlot(core::cell::UnsafeCell::new(None)) }; crate::percpu::MAX_CORES];

/// A task that never finishes and stores its waker on every poll. Waking it from the park
/// hook makes tokio's park return at once instead of blocking in its condvar.
struct Tick(usize);

impl Future for Tick {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut core::task::Context<'_>) -> core::task::Poll<()> {
        // SAFETY: only this core uses its slot, and not reentrantly.
        unsafe { *TICKS[self.0].0.get() = Some(cx.waker().clone()) };
        core::task::Poll::Pending
    }
}

/// One idle turn, called by tokio when the core has no runnable task.
fn park_once(core: usize, hooks: &Hooks) {
    {
        let _k = KernelSection::enter(core);
        platform::poll_shutdown();
        let idle = &IDLE[core.min(IDLE.len() - 1)];
        if hooks.net.poll(core) {
            idle.on_activity();
        } else {
            let now = platform::now_micros();
            let at = wake_deadline_us(now, idle.interval_us(), hooks.net.next_deadline_us(core));
            idle.on_idle();
            // `arm_timer` overwrites any earlier deadline, so this runs on every idle turn.
            platform::arm_timer(platform::now_ticks().saturating_add(micros_to_ticks(at.saturating_sub(now), platform::timer_freq())));
            // SAFETY: `wfi` waits for an interrupt; the timer or a device wakes it.
            unsafe { asm!("wfi", options(nomem, nostack)) };
        }
    }
    // Let tokio's own park return at once; it then runs due timers and tasks.
    // SAFETY: only this core uses its slot, and the tick task is not running now.
    if let Some(w) = unsafe { (*TICKS[core].0.get()).take() } {
        w.wake();
    }
}

/// Builds this core's runtime and runs the root future. Never returns.
fn run_runtime(core: usize, hooks: &'static Hooks) -> ! {
    platform::enable_irqs();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let rt = {
            let _k = KernelSection::enter(core);
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .on_thread_park(move || park_once(core, hooks))
                .build()
        };
        match rt {
            Ok(rt) => rt.block_on(async move {
                drop(tokio::spawn(Tick(core)));
                #[cfg(feature = "fault-inject")]
                if core == 0 {
                    crate::inject::fire_in_task().await;
                }
                (hooks.root)(core).await;
            }),
            Err(e) => {
                CONSOLE.write_fmt_fault(format_args!("*** core {core}: cannot build runtime: {e}\n"));
                halt();
            }
        }
    }));
    if result.is_err() {
        crate::kprintln!("core {core}: root task ended by panic; core idles");
    } else {
        crate::kprintln!("core {core}: root task finished; core idles");
    }
    platform::park()
}

/// Per-core entry after the core's hardware setup. Without hooks the core idles
/// with interrupts on, as before the executor existed.
pub fn run_core(core: usize) -> ! {
    let Some(h) = hooks() else { platform::park() };
    (h.per_core_init)(core);
    run_runtime(core, h)
}

/// Boot core entry: installs the panic hook, starts secondary cores, and runs core 0.
pub fn run_boot_core() -> ! {
    let Some(h) = hooks() else { platform::park() };
    (h.per_core_init)(0);
    install_panic_hook();
    let started = start_secondary_cores();
    crate::kprintln!("executor: {} core(s) running", started + 1);
    #[cfg(feature = "fault-inject")]
    {
        crate::inject::announce();
        crate::inject::fire_boot();
    }
    run_runtime(0, h)
}

unsafe extern "C" {
    /// Secondary entry stub in `arch.rs`.
    fn _secondary_start();
}

/// Starts every other core listed in MADT through PSCI `CPU_ON`, giving them
/// dense ids 1... Waits briefly for each to come online and returns how many did.
pub fn start_secondary_cores() -> usize {
    let (Some(acpi), Some(conduit)) = (platform::acpi_info(), platform::conduit()) else { return 0 };
    let Some(madt) = acpi.madt.as_ref() else { return 0 };
    let mut targets = [(0usize, 0u64); crate::percpu::MAX_CORES];
    let n = secondary_targets(madt.cores(), PERCPU[0].mpidr, &mut targets);
    // The kernel is identity mapped, so the entry's virtual address is physical.
    let entry = _secondary_start as *const () as usize as u64;
    let mut online = 0;
    for &(id, mpidr) in &targets[..n] {
        // SAFETY: CPU_ON with an affinity from MADT, the secondary entry, and the dense id as context.
        let ret = unsafe { psci::call(conduit, psci::CPU_ON, mpidr, entry, id as u64) };
        if let Err(e) = psci::decode(ret) {
            crate::kprintln!("warning: CPU_ON for core {id} (mpidr {mpidr:#x}) failed: {e:?}");
            continue;
        }
        // Wait up to 100 ms for the core to report in.
        let start = platform::now_micros();
        while !PERCPU[id].online.load(Ordering::Acquire) && platform::now_micros() - start < 100_000 {
            core::hint::spin_loop();
        }
        if PERCPU[id].online.load(Ordering::Acquire) {
            online += 1;
        } else {
            crate::kprintln!("warning: core {id} did not come online");
        }
    }
    online
}

const _: () = assert!(MAX_INTERVAL_US <= 1000);
