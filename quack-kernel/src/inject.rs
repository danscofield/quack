//! Debug-only fault injection (cargo feature `fault-inject`).
//!
//! The trigger is chosen at build time with the environment variable
//! [`ENV`] (`data-abort`, `alloc-failure`, `task-panic`, `kernel-panic`, or `stack-overflow`).
//! An unknown value fails the build. When the variable is unset, the feature
//! does nothing.
//!
//! The pure part ([`Trigger`], [`Expectation`]) runs on the host. It states what the
//! Console must show for each trigger and whether the core must halt, and the QEMU
//! test (`tests/fault_inject.rs`) checks captured serial output against it. The
//! parts that fire a fault compile for the bare-metal target only.
//!
//! Never enable this feature in a production image: it crashes the image on purpose.

/// Build-time environment variable naming the trigger.
pub const ENV: &str = "QUACK_FAULT_INJECT";
/// Address read by the data-abort trigger. It lies above the 1 GiB of RAM on the QEMU
/// `virt` machine and is not mapped by the kernel page tables.
pub const DATA_ABORT_ADDR: u64 = 0xdead_0000;
/// Size requested by the allocation-failure trigger (64 TiB), far beyond any heap.
pub const ALLOC_FAILURE_SIZE: usize = 1 << 46;
/// Alignment requested by the allocation-failure trigger.
pub const ALLOC_FAILURE_ALIGN: usize = 8;
/// Printed when the injection build starts, so a captured log shows what was armed.
pub const ARMED_PREFIX: &str = "inject: armed ";
/// Printed after an injected task panic ended only that task.
pub const TASK_SURVIVED: &str = "inject: task panic contained, executor still running";
/// Printed if a trigger that must halt returns. It must never appear.
pub const SURVIVED_HALT: &str = "inject: ERROR trigger returned";

/// A fault the image can inject into itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// Read from an unmapped address (Requirements 1.5, 3.5).
    DataAbort,
    /// Request an allocation no heap can satisfy (Requirement 3.4).
    AllocFailure,
    /// Panic inside a spawned task (Requirement 7.6).
    TaskPanic,
    /// Panic while the core is in a kernel section (Requirement 7.7).
    KernelPanic,
    /// Overflow the boot core's stack into its guard page (Requirement 6.3).
    StackOverflow,
}

impl Trigger {
    /// All triggers.
    pub const ALL: [Self; 5] = [Self::DataAbort, Self::AllocFailure, Self::TaskPanic, Self::KernelPanic, Self::StackOverflow];

    /// The name used in [`ENV`].
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::DataAbort => "data-abort",
            Self::AllocFailure => "alloc-failure",
            Self::TaskPanic => "task-panic",
            Self::KernelPanic => "kernel-panic",
            Self::StackOverflow => "stack-overflow",
        }
    }

    /// Parses a trigger name.
    #[must_use]
    pub const fn parse(s: &str) -> Option<Self> {
        match s.as_bytes() {
            b"data-abort" => Some(Self::DataAbort),
            b"alloc-failure" => Some(Self::AllocFailure),
            b"task-panic" => Some(Self::TaskPanic),
            b"kernel-panic" => Some(Self::KernelPanic),
            b"stack-overflow" => Some(Self::StackOverflow),
            _ => None,
        }
    }

    /// What the Console must show and whether the core must halt.
    #[must_use]
    pub const fn expectation(self) -> Expectation {
        match self {
            Self::DataAbort => Expectation {
                requirements: "1.5, 3.5",
                must_contain: &[
                    "*** FATAL: synchronous (current EL, SP_ELx) on core 0",
                    "data abort, translation fault on read",
                    "FAR_EL1 = 0x00000000dead0000",
                    "ELR_EL1 = 0x",
                    "halting core 0",
                ],
                must_not_contain: &[SURVIVED_HALT],
                halts: true,
            },
            Self::AllocFailure => Expectation {
                requirements: "3.4",
                must_contain: &["oom size=70368744177664 align=8"],
                must_not_contain: &[SURVIVED_HALT],
                halts: true,
            },
            Self::TaskPanic => Expectation {
                requirements: "7.6",
                must_contain: &["*** PANIC on core 0 (task terminated): ", "injected task panic", "inject.rs:", TASK_SURVIVED],
                must_not_contain: &["kernel, halting", "*** FATAL"],
                halts: false,
            },
            Self::KernelPanic => Expectation {
                requirements: "7.7",
                must_contain: &["*** PANIC on core 0 (kernel, halting): ", "injected kernel panic", "inject.rs:"],
                must_not_contain: &["task terminated", SURVIVED_HALT],
                halts: true,
            },
            Self::StackOverflow => Expectation {
                requirements: "6.3",
                must_contain: &["*** FATAL: stack overflow on core 0", "(guard page of core 0 hit)", "halting core 0"],
                must_not_contain: &[SURVIVED_HALT],
                halts: true,
            },
        }
    }
}

/// Console output a trigger must produce and the halting behavior that follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Expectation {
    /// Requirement numbers this trigger covers.
    pub requirements: &'static str,
    /// Substrings that must appear, in any order.
    pub must_contain: &'static [&'static str],
    /// Substrings that must not appear.
    pub must_not_contain: &'static [&'static str],
    /// True when the CPU must stop making progress (the guest stays up but silent).
    /// False when the executor must keep running.
    pub halts: bool,
}

impl Expectation {
    /// Checks captured Console output.
    ///
    /// # Errors
    /// Names the first missing or forbidden substring.
    pub fn check(&self, console: &str) -> Result<(), CheckError> {
        if let Some(m) = self.must_contain.iter().find(|m| !console.contains(**m)) {
            return Err(CheckError::Missing(m));
        }
        if let Some(m) = self.must_not_contain.iter().find(|m| console.contains(**m)) {
            return Err(CheckError::Forbidden(m));
        }
        Ok(())
    }
}

/// Why captured Console output failed an [`Expectation`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckError {
    /// A required substring is absent.
    Missing(&'static str),
    /// A forbidden substring is present.
    Forbidden(&'static str),
}

impl core::fmt::Display for CheckError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Missing(m) => write!(f, "Console output lacks `{m}`"),
            Self::Forbidden(m) => write!(f, "Console output has forbidden `{m}`"),
        }
    }
}

/// The trigger compiled into this image, if any. An invalid [`ENV`] value stops the build.
pub const CONFIGURED: Option<Trigger> = match option_env!("QUACK_FAULT_INJECT") {
    None => None,
    Some(s) => match Trigger::parse(s) {
        Some(t) => Some(t),
        None if s.is_empty() => None,
        None => panic!("QUACK_FAULT_INJECT must be data-abort, alloc-failure, task-panic, kernel-panic, or stack-overflow"),
    },
};

#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
mod target {
    use super::{ALLOC_FAILURE_ALIGN, ALLOC_FAILURE_SIZE, ARMED_PREFIX, CONFIGURED, DATA_ABORT_ADDR, SURVIVED_HALT, TASK_SURVIVED, Trigger};
    use crate::arch::current_core;
    use crate::executor::KERNEL;
    use core::alloc::Layout;

    /// Announces the armed trigger. Call once on the boot core before the executor starts.
    pub fn announce() {
        if let Some(t) = CONFIGURED {
            crate::kprintln!("{ARMED_PREFIX}{} (fault-inject build, not for production)", t.name());
        }
    }

    /// Fires the triggers that run on the boot core outside any task. Returns when the
    /// armed trigger is `TaskPanic` or nothing is armed.
    pub fn fire_boot() {
        match CONFIGURED {
            Some(Trigger::DataAbort) => {
                // SAFETY: deliberately unsound. The read faults and the vector handler halts the core.
                let v = unsafe { core::ptr::read_volatile(DATA_ABORT_ADDR as *const u64) };
                crate::kprintln!("{SURVIVED_HALT} (read {v:#x})");
            }
            Some(Trigger::AllocFailure) => {
                let layout = Layout::from_size_align(ALLOC_FAILURE_SIZE, ALLOC_FAILURE_ALIGN).unwrap_or(Layout::new::<u8>());
                // `black_box` keeps the optimizer from deleting the allocation as dead code.
                let layout = core::hint::black_box(layout);
                // SAFETY: the layout has a nonzero size. A null result goes to the error handler.
                let p = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
                if p.is_null() {
                    alloc::alloc::handle_alloc_error(layout);
                }
                crate::kprintln!("{SURVIVED_HALT} (allocation succeeded)");
            }
            Some(Trigger::KernelPanic) => {
                KERNEL.enter(current_core());
                panic!("injected kernel panic");
            }
            Some(Trigger::StackOverflow) => {
                let depth = recurse(0);
                crate::kprintln!("{SURVIVED_HALT} (recursed {depth} levels)");
            }
            Some(Trigger::TaskPanic) | None => {}
        }
    }

    /// Recurses with a large local array until the stack guard page faults.
    #[allow(unconditional_recursion, clippy::large_stack_arrays)]
    #[inline(never)]
    fn recurse(depth: usize) -> usize {
        let mut buf = [0u8; 4096];
        buf[depth % buf.len()] = 1;
        let buf = core::hint::black_box(buf);
        recurse(depth + 1) + usize::from(buf[0])
    }

    /// Runs inside the boot core's runtime before its root future. For `TaskPanic`, spawns a
    /// task that panics and checks that only that task ended.
    pub async fn fire_in_task() {
        if CONFIGURED == Some(Trigger::TaskPanic) {
            let r = tokio::spawn(async { panic!("injected task panic") }).await;
            if r.is_err_and(|e| e.is_panic()) {
                crate::kprintln!("{TASK_SURVIVED}");
            } else {
                crate::kprintln!("{SURVIVED_HALT} (task did not panic)");
            }
        }
    }
}
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
pub use target::{announce, fire_boot, fire_in_task};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for t in Trigger::ALL {
            assert_eq!(Trigger::parse(t.name()), Some(t));
        }
        assert_eq!(Trigger::parse("nope"), None);
        assert_eq!(Trigger::parse(""), None);
    }

    #[test]
    fn requirements_are_all_covered() {
        let all: String = Trigger::ALL.iter().map(|t| t.expectation().requirements).collect::<Vec<_>>().join(", ");
        for r in ["1.5", "3.4", "3.5", "7.6", "7.7"] {
            assert!(all.contains(r), "{r}");
        }
    }

    #[test]
    fn halting_policy_matches_the_requirements() {
        assert!(Trigger::DataAbort.expectation().halts);
        assert!(Trigger::AllocFailure.expectation().halts);
        assert!(Trigger::KernelPanic.expectation().halts);
        assert!(!Trigger::TaskPanic.expectation().halts);
    }

    #[test]
    fn alloc_expectation_matches_constants() {
        let s = format!("oom size={ALLOC_FAILURE_SIZE} align={ALLOC_FAILURE_ALIGN}");
        assert!(Trigger::AllocFailure.expectation().must_contain.contains(&s.as_str()));
    }

    #[test]
    fn data_abort_expectation_matches_address() {
        let s = format!("FAR_EL1 = {DATA_ABORT_ADDR:#018x}");
        assert!(Trigger::DataAbort.expectation().must_contain.contains(&s.as_str()));
    }

    /// The real data-abort report from `fault.rs` satisfies the data-abort expectation.
    #[test]
    fn data_abort_report_satisfies_expectation() {
        use crate::fault::{FaultInfo, VectorKind};
        let info = FaultInfo {
            kind: VectorKind(4),
            esr: (0x25 << 26) | (1 << 25) | 0x05,
            far: DATA_ABORT_ADDR,
            elr: 0x4020_0000,
            core: 0,
        };
        Trigger::DataAbort.expectation().check(&format!("{info}")).unwrap();
    }

    #[test]
    fn check_names_missing_and_forbidden_text() {
        let e = Trigger::KernelPanic.expectation();
        let good = "*** PANIC on core 0 (kernel, halting): panicked at quack-kernel/src/inject.rs:1:1:\ninjected kernel panic\n";
        assert_eq!(e.check(good), Ok(()));
        assert!(matches!(e.check("nothing"), Err(CheckError::Missing(_))));
        let bad = format!("{good}{SURVIVED_HALT}");
        assert!(matches!(e.check(&bad), Err(CheckError::Forbidden(_))));
        // A task panic report must not satisfy the kernel panic expectation.
        let task = "*** PANIC on core 0 (task terminated): injected kernel panic inject.rs:1";
        assert!(e.check(task).is_err());
    }

    #[test]
    fn task_panic_must_leave_the_executor_running() {
        let e = Trigger::TaskPanic.expectation();
        let ok = format!("*** PANIC on core 0 (task terminated): panicked at inject.rs:9:9:\ninjected task panic\n{TASK_SURVIVED}\n");
        assert_eq!(e.check(&ok), Ok(()));
        assert!(e.check(&ok.replace("terminated", "kernel, halting")).is_err());
        assert!(e.check(&ok.replace(TASK_SURVIVED, "")).is_err());
    }

    #[test]
    fn stack_overflow_expectation_text() {
        let e = Trigger::StackOverflow.expectation();
        assert_eq!(Trigger::StackOverflow.name(), "stack-overflow");
        assert!(e.halts);
        assert_eq!(e.requirements, "6.3");
        assert_eq!(e.must_contain, &["*** FATAL: stack overflow on core 0", "(guard page of core 0 hit)", "halting core 0"]);
        assert_eq!(e.must_not_contain, &[SURVIVED_HALT]);
        let ok = "*** FATAL: stack overflow on core 0\n(guard page of core 0 hit)\nhalting core 0\n";
        assert_eq!(e.check(ok), Ok(()));
        assert!(e.check(&format!("{ok}{SURVIVED_HALT}")).is_err());
    }

    #[test]
    fn unconfigured_build_arms_nothing() {
        // The test build runs without QUACK_FAULT_INJECT.
        if option_env!("QUACK_FAULT_INJECT").is_none() {
            assert_eq!(CONFIGURED, None);
        }
    }
}
