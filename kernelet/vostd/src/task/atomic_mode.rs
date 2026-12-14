// SPDX-License-Identifier: MPL-2.0

//! Atomic mode.
//!
//! Kernel code is in atomic mode when task preemption is disabled or local
//! interrupts are disabled. Both are facts in the vCPU record — a guard count and
//! a virtual interrupt flag — and both are conditions here, exactly as on bare
//! metal. While in atomic mode, switching tasks or switching to user space
//! panics.

/// Marks a function as one that might sleep.
///
/// Panics if executed in atomic mode.
#[track_caller]
pub fn might_sleep() {
    let guard_count = super::preempt::cpu_local::get_guard_count();
    let irq_off = super::preempt::cpu_local::irq_is_off();
    if guard_count != 0 || irq_off {
        panic!(
            "this function might break atomic mode (guards = {}, interrupts masked = {}; last masked at {:?})",
            guard_count, irq_off, crate::irq::last_mask()
        );
    }
}

/// Checks that the caller can sleep once this vCPU has a current task.
#[track_caller]
pub(crate) fn might_sleep_or_in_bootstrap() {
    if !crate::in_bootstrap_context() {
        might_sleep();
    }
}

/// A context switch or idle report ends an RCU read-side interval, even during boot.
#[track_caller]
pub(crate) fn assert_quiescent() {
    assert_eq!(super::preempt::cpu_local::get_guard_count(), 0);
    assert!(!crate::irq::has_local_guard());
    might_sleep_or_in_bootstrap();
}

/// Checks the single IRQ guard transferred by the scheduler's transaction.
///
/// The scheduler checked quiescence before acquiring this guard. Runqueue
/// callbacks must have dropped every other guard before transferring it.
#[track_caller]
pub(crate) fn assert_switch_entry() {
    assert_eq!(super::preempt::cpu_local::get_guard_count(), 0);
    assert!(crate::irq::has_single_enabled_guard());
}

/// User entry may carry only its own IRQ guard, never a caller's atomic guard.
#[track_caller]
#[inline(always)]
pub(crate) fn assert_user_entry() {
    assert!(
        can_enter_user(),
        "user entry with an outer atomic-mode guard"
    );
}

fn can_enter_user() -> bool {
    super::preempt::cpu_local::get_guard_count() == 0 && crate::irq::has_single_enabled_guard()
}

/// A marker trait for guard types that enforce the atomic mode.
///
/// # Safety
///
/// The implementer must ensure that the atomic mode is maintained while the
/// guard type is alive. The guard must contribute to the vCPU's preemption
/// depth or hold a counted local IRQ guard. Execution-boundary checks rely on
/// this recorded ownership, including for custom spin-lock guardians.
pub unsafe trait InAtomicMode: core::fmt::Debug {}

/// Abstracts any type from which one can obtain a reference to an atomic-mode
/// guard.
pub trait AsAtomicModeGuard {
    /// Returns a guard for the atomic mode.
    fn as_atomic_mode_guard(&self) -> &dyn InAtomicMode;
}

impl<G: InAtomicMode> AsAtomicModeGuard for G {
    fn as_atomic_mode_guard(&self) -> &dyn InAtomicMode {
        self
    }
}

impl AsAtomicModeGuard for dyn InAtomicMode + '_ {
    fn as_atomic_mode_guard(&self) -> &dyn InAtomicMode {
        self
    }
}

/// Exercises execution-boundary checks before the synchronization benchmark.
#[cfg(feature = "cpu-local-test")]
pub fn test_execution_boundaries() {
    use crate::{irq, sync::SpinLock, task};

    crate::cpu::local::test_cell_operations();
    assert_quiescent();
    assert!(!can_enter_user());
    let user_guard = irq::disable_local();
    assert_user_entry();
    let preempt = task::disable_preempt();
    assert!(!can_enter_user());
    drop(preempt);
    let extra_irq = irq::disable_local();
    assert!(!can_enter_user());
    drop(extra_irq);
    let lock = SpinLock::<u64>::new(0);
    let spin = lock.lock();
    assert!(!can_enter_user());
    drop(spin);
    let spin_irq = lock.disable_irq().lock();
    assert!(!can_enter_user());
    drop(spin_irq);
    assert_user_entry();
    drop(user_guard);
    assert_quiescent();

    // Dropping the oldest guard first must not prematurely enable interrupts.
    let first = irq::disable_local();
    let second = irq::disable_local();
    drop(first);
    assert!(super::preempt::cpu_local::irq_is_off());
    drop(second);
    assert_quiescent();
    super::preempt::cpu_local::test_depth_limits();
    crate::irq::test_depth_limits();
    crate::vcpu::test_delivered_idle_request();
    crate::mm::heap::test_cache_layouts();
    assert_quiescent();
    crate::early_println!("CPU-LOCAL-BOUNDARIES PASS");
}
