// SPDX-License-Identifier: MPL-2.0

//! Guest preemption depth and virtual interrupt state.
//!
//! Interrupt return may schedule guest kernel tasks only at zero guard depth.
//! Interrupts may run under a preemption guard without switching tasks.
//! Linux may preempt the carrier without changing its vCPU.
//! A guard records atomic-mode ownership; it does not mask interrupts or raise
//! Linux's preemption count. GS-relative RMW instructions select the running
//! vCPU and update its depth without an intermediate pointer.

use core::arch::asm;

use crate::vcpu;

// Bit 0 is !need_preempt; bits 1..30 count completed guard acquisitions.
// Bit 31 is a nonzero overflow reserve until a rejected increment rolls back.
const NEED_PREEMPT_MASK: u32 = 1;
const GUARD_UNIT: u32 = 2;
#[cfg(feature = "cpu-local-test")]
const MAX_GUARD_COUNT: u32 = (1 << 30) - 1;

#[inline(always)]
fn load() -> u32 {
    let value: u32;
    // SAFETY: The GS alias selects this carrier's initialized vCPU record.
    unsafe {
        asm!(
            "mov {value:e}, gs:[{offset} + {gs_window}]",
            value = out(reg) value,
            offset = const core::mem::offset_of!(crate::abi::VcpuRec, preempt_info),
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            options(nostack, readonly, preserves_flags),
        );
    }
    value
}

macro_rules! one_instruction_rmw {
    ($name:ident, $op:literal) => {
        #[inline(always)]
        fn $name(value: u32) {
            // SAFETY: one aligned read-modify-write of this vCPU's own word.
            unsafe {
                asm!(
                    concat!($op, " dword ptr gs:[{offset} + {gs_window}], {v:e}"),
                    offset = const core::mem::offset_of!(crate::abi::VcpuRec, preempt_info),
                    gs_window = const crate::abi::LOCAL_GS_OFFSET,
                    v = in(reg) value,
                    options(nostack),
                );
            }
        }
    };
}

one_instruction_rmw!(sub_assign, "sub");
one_instruction_rmw!(bitand_assign, "and");
one_instruction_rmw!(bitor_assign, "or");

/// Returns whether this vCPU's interrupts are masked.
#[inline(always)]
pub(crate) fn irq_is_off() -> bool {
    let value: u32;
    // SAFETY: The GS alias selects this carrier's initialized record.
    unsafe {
        asm!(
            "mov {value:e}, gs:[{offset} + {gs_window}]",
            value = out(reg) value,
            offset = const core::mem::offset_of!(crate::abi::VcpuRec, irq_off),
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            options(nostack, readonly, preserves_flags),
        );
    }
    value != 0
}

/// Sets or clears the virtual interrupt flag.
// A plain aligned store suffices: the host only writes 1 while the flag is 0.
#[inline(always)]
pub(crate) fn set_irq_off(off: bool) {
    // SAFETY: only the running carrier and its host interrupt write this flag.
    unsafe {
        asm!(
            "mov dword ptr gs:[{offset} + {gs_window}], {value:e}",
            offset = const core::mem::offset_of!(crate::abi::VcpuRec, irq_off),
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            value = in(reg) u32::from(off),
            options(nostack, preserves_flags),
        );
    }
}

/// Returns whether the current task _should_ be preempted or not.
pub(crate) fn should_preempt() -> bool {
    load() == 0 && !irq_is_off()
}

pub(crate) fn need_preempt() -> bool {
    load() & NEED_PREEMPT_MASK == 0
}

pub(crate) fn set_need_preempt() {
    bitand_assign(!NEED_PREEMPT_MASK);
}

pub(crate) fn clear_need_preempt() {
    bitor_assign(NEED_PREEMPT_MASK);
}

pub(crate) fn get_guard_count() -> u32 {
    load() >> 1
}

/// Takes a preemption guard.
#[inline(always)]
pub(crate) fn inc_guard_count() {
    increment_guard_count::<true>();
}

#[inline(always)]
fn increment_guard_count<const PANIC_ON_OVERFLOW: bool>() -> bool {
    // SAFETY: adding two preserves the request bit. Every successful guard
    // has a count below bit 31. An increment at the limit sets that bit, so
    // handlers still see a nonzero depth until the cold path rolls it back.
    // A nested constructor also sees the sign bit and rejects its increment;
    // it cannot return a guard or run arbitrary caller code in the reserve.
    unsafe {
        asm!(
            "add dword ptr gs:[{offset} + {gs_window}], 2",
            "js {overflow}",
            offset = const core::mem::offset_of!(crate::abi::VcpuRec, preempt_info),
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            overflow = label {
                return guard_count_overflow::<PANIC_ON_OVERFLOW>();
            },
            options(nostack),
        );
    }
    true
}

#[cold]
#[inline(never)]
fn guard_count_overflow<const PANIC_ON_OVERFLOW: bool>() -> bool {
    #[cfg(feature = "cpu-local-test")]
    if !PANIC_ON_OVERFLOW {
        let depth = get_guard_count();
        assert!(
            depth > MAX_GUARD_COUNT,
            "overflow exposed an unguarded state"
        );
        if depth == MAX_GUARD_COUNT + 1 {
            // Model a nested constructor before the outer rejection rolls back.
            // It must also reject, leaving the outer transient depth intact.
            assert!(!increment_guard_count::<false>());
            assert_eq!(get_guard_count(), depth);
        }
    }
    // Undo only this failed acquisition, preserving both existing guards and
    // any request set by an intervening handler. Do this before calling panic
    // so a caught panic cannot leave a fictitious guard in the count.
    sub_assign(GUARD_UNIT);
    set_need_preempt();
    if PANIC_ON_OVERFLOW {
        panic!("guest preemption guard depth overflow");
    }
    false
}

/// Drops a guest preemption guard without dispatching interrupt handlers.
#[inline(always)]
pub(crate) fn dec_guard_count() {
    debug_assert!(get_guard_count() > 0);
    sub_assign(GUARD_UNIT);
}

/// Masks this vCPU's interrupts. Called only when they were unmasked.
#[inline(always)]
pub(crate) fn irq_mask() {
    set_irq_off(true);
}

/// Unmasks virtual interrupts and synchronously drains pending events.
/// A later asynchronous interrupt return may schedule at zero guard depth.
#[inline(always)]
pub(crate) fn irq_unmask() {
    set_irq_off(false);
    vcpu::deliver_if_pending();
}

/// Exercises both request-bit states without manufacturing billions of guards.
#[cfg(feature = "cpu-local-test")]
pub(crate) fn test_depth_limits() {
    assert_eq!(get_guard_count(), 0);
    let _irq = crate::irq::disable_local();
    let original = load();
    for request_bit in [0, NEED_PREEMPT_MASK] {
        // SAFETY: no real preemption guards exist, local handlers are masked,
        // and the original state is restored before the test returns.
        unsafe { set_test_depth(request_bit | ((MAX_GUARD_COUNT - 1) * GUARD_UNIT)) };
        assert!(increment_guard_count::<false>());
        assert_eq!(get_guard_count(), MAX_GUARD_COUNT);
        assert!(!increment_guard_count::<false>());
        assert_eq!(get_guard_count(), MAX_GUARD_COUNT);
        assert!(need_preempt());
    }
    // SAFETY: restore the state whose ownership the test temporarily borrowed.
    unsafe { set_test_depth(original) };
}

/// Overwrites guard state for the isolated depth-limit test.
///
/// # Safety
///
/// The caller must exclude virtual interrupts, have no live preemption guards,
/// and restore the original state before ordinary execution resumes.
#[cfg(feature = "cpu-local-test")]
unsafe fn set_test_depth(value: u32) {
    // SAFETY: the test caller excludes handlers and owns all counter state.
    unsafe {
        asm!(
            "mov dword ptr gs:[{offset} + {gs_window}], {value:e}",
            offset = const core::mem::offset_of!(crate::abi::VcpuRec, preempt_info),
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            value = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}
