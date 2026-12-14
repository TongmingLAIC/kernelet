// SPDX-License-Identifier: MPL-2.0

//! Local interrupt control, and where in the machine we are.
//!
//! A kernelet cannot disable the host processor's interrupts, and must not: the
//! host's timer, its IPIs and its device interrupts are none of the sandbox's
//! business.
//! A separate flag in the vCPU record masks virtual interrupt delivery.
//! An IRQ mask pins the guest task and prevents local handler reentry;
//! a preemption guard only prohibits guest task switching.

use core::mem::offset_of;

use crate::{abi::VcpuRec, sync::GuardTransfer, task::atomic_mode::InAtomicMode, vcpu};

/// Disables this virtual CPU's interrupts.
///
/// Returns a guard that re-enables them when dropped, correctly when nested.
#[inline(always)]
#[track_caller]
pub fn disable_local() -> DisabledLocalIrqGuard {
    DisabledLocalIrqGuard::new()
}

pub(crate) fn last_mask() -> Option<&'static core::panic::Location<'static>> {
    // SAFETY: this field holds only a null or static caller-location pointer.
    let ptr = unsafe { vcpu::local_read_u64::<{ offset_of!(VcpuRec, last_mask) }>() };
    // SAFETY: non-null values point to immutable static locations.
    unsafe { (ptr as *const core::panic::Location<'static>).as_ref() }
}

/// A guard for disabled virtual interrupts.
#[clippy::has_significant_drop]
#[must_use]
#[derive(Debug)]
pub struct DisabledLocalIrqGuard {
    _private: (),
}

impl !Send for DisabledLocalIrqGuard {}
impl !Sync for DisabledLocalIrqGuard {}

// The low bit records whether the outermost guard masked an enabled vCPU.
// The remaining bits count live guards, including guards transferred across a switch.
const RESTORE_ENABLED: u64 = 1;
const GUARD_HOLD: u64 = 1 << 1;
#[inline(always)]
fn mask_state() -> u64 {
    // SAFETY: the field is an aligned u64 owned by this vCPU.
    unsafe { vcpu::local_read_u64::<{ offset_of!(VcpuRec, mask_state) }>() }
}

#[inline(always)]
fn set_mask_state(state: u64) {
    // SAFETY: callers have already masked virtual interrupts.
    unsafe { vcpu::local_write_u64::<{ offset_of!(VcpuRec, mask_state) }>(state) }
}

pub(crate) fn has_local_guard() -> bool {
    mask_state() >= GUARD_HOLD
}

/// Whether exactly one IRQ guard remains from an initially unmasked context.
/// The saved enabled bit rejects a raw IRQ-masked entry without such ownership.
pub(crate) fn has_single_enabled_guard() -> bool {
    mask_state() == GUARD_HOLD | RESTORE_ENABLED && crate::task::preempt::cpu_local::irq_is_off()
}

// SAFETY: every live guard contributes a hold on this vCPU's interrupt mask.
unsafe impl InAtomicMode for DisabledLocalIrqGuard {}

impl DisabledLocalIrqGuard {
    #[inline(always)]
    #[track_caller]
    fn new() -> Self {
        Self::try_new().expect("guest IRQ guard depth overflow")
    }

    #[inline(always)]
    #[track_caller]
    fn try_new() -> Option<Self> {
        let enabled = crate::arch::irq::is_local_enabled();
        if enabled {
            crate::arch::irq::disable_local();
        }
        let next = mask_state().checked_add(GUARD_HOLD + u64::from(enabled))?;
        set_mask_state(next);
        if enabled {
            // SAFETY: virtual interrupts are masked; the pointer is static.
            unsafe {
                vcpu::local_write_u64::<{ offset_of!(VcpuRec, last_mask) }>(
                    core::panic::Location::caller() as *const _ as u64,
                );
            }
        }
        Some(Self { _private: () })
    }

    /// Takes ownership of the guard forgotten by the scheduler on this vCPU.
    ///
    /// # Safety
    ///
    /// Exactly one live guard must have been transferred through the context switch.
    pub(crate) unsafe fn from_switch() -> Self {
        Self { _private: () }
    }

    /// Reclaims the sole user-entry guard transferred through the host.
    ///
    /// # Safety
    ///
    /// The active user descriptor must own exactly one forgotten guard on this
    /// vCPU, and no other code may reconstruct that ownership.
    pub(crate) unsafe fn from_user_loop() -> Self {
        assert!(has_single_enabled_guard());
        Self { _private: () }
    }
}

impl GuardTransfer for DisabledLocalIrqGuard {
    fn transfer_to(&mut self) -> Self {
        Self::new()
    }
}

impl Drop for DisabledLocalIrqGuard {
    #[inline(always)]
    fn drop(&mut self) {
        let state = mask_state();
        debug_assert!(state >= GUARD_HOLD);
        set_mask_state(state - GUARD_HOLD);
        if state == GUARD_HOLD | RESTORE_ENABLED {
            set_mask_state(0);
            crate::arch::irq::enable_local();
        }
    }
}

mod level;
pub use level::InterruptLevel;

pub(crate) fn enter(handler_fn: impl FnOnce(), privilege: crate::cpu::PrivilegeLevel) {
    level::enter(handler_fn, privilege);
}

type BottomHalf = fn(DisabledLocalIrqGuard, u8) -> DisabledLocalIrqGuard;
static BOTTOM_HALF: spin::Once<BottomHalf> = spin::Once::new();

// The guest software interrupt dispatcher uses the x86 timer vector for ticks.
const TIMER_VECTOR: u8 = 0x20;

/// Installs the instance-wide timer bottom half for every vCPU.
/// The first registration supplies the handler for the lifetime of the instance.
pub fn register_bottom_half_handler_l1(handler_fn: BottomHalf) {
    BOTTOM_HALF.call_once(|| handler_fn);
}

/// Ignores the second-level bottom-half callback.
/// The endovisor serializes virtual interrupts on each vCPU.
pub fn register_bottom_half_handler_l2(_handler_fn: fn(u8)) {}

pub(crate) fn finish_tick() {
    if let Some(handler_fn) = BOTTOM_HALF.get() {
        drop(handler_fn(disable_local(), TIMER_VECTOR));
    }
}

/// Consumes the sole IRQ guard transferred to an ordinary user-loop entry.
///
/// # Safety
///
/// The current descriptor must own exactly one forgotten user-entry guard and
/// no other code may reconstruct it. IRQs stay masked until its counted hold
/// is removed, then pending work is delivered exactly as in the ordinary drop.
#[inline(always)]
pub(crate) unsafe fn consume_user_loop_guard() {
    // Every root/return performs the unconditional assert_user_entry before
    // transferring this guard. User execution cannot write the supervisor-only
    // record, and Host preserves its mask/count until this registered callback.
    // As with from_switch, the unsafe caller transfers proven ownership;
    // the check here diagnoses a violated internal contract in debug builds.
    debug_assert!(has_single_enabled_guard());
    set_mask_state(0);
    crate::arch::irq::enable_local();
}

/// Verifies that an exhausted depth cannot wrap into an enabled state.
#[cfg(feature = "cpu-local-test")]
pub(crate) fn test_depth_limits() {
    let _irq = disable_local();
    let original = mask_state();
    set_mask_state(u64::MAX - GUARD_HOLD);
    let last = DisabledLocalIrqGuard::try_new().unwrap();
    assert_eq!(mask_state(), u64::MAX);
    assert!(DisabledLocalIrqGuard::try_new().is_none());
    assert_eq!(mask_state(), u64::MAX);
    drop(last);
    assert!(crate::task::preempt::cpu_local::irq_is_off());
    assert_eq!(mask_state(), u64::MAX - GUARD_HOLD);
    set_mask_state(original);
}
