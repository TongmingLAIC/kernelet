// SPDX-License-Identifier: MPL-2.0

//! The architecture half of interrupt control.
//!
//! These operations change the current vCPU record's IRQ flag through GS.
//! They do not disable Linux hardware interrupts or host preemption.

use crate::task::preempt::cpu_local;

/// Masks this virtual CPU's interrupts.
#[inline(always)]
pub(crate) fn disable_local() {
    cpu_local::irq_mask();
}

/// Unmasks this virtual CPU's interrupts, delivering anything that arrived.
#[inline(always)]
pub(crate) fn enable_local() {
    cpu_local::irq_unmask();
}

/// Whether this virtual CPU's interrupts are unmasked.
#[inline(always)]
pub(crate) fn is_local_enabled() -> bool {
    !cpu_local::irq_is_off()
}
