// SPDX-License-Identifier: MPL-2.0

//! A guest preemption guard whose depth lives in the vCPU record.
//! Linux may preempt the carrier; guest task switching remains prohibited.

use crate::{sync::GuardTransfer, task::atomic_mode::InAtomicMode};

/// A guard for disabled preemption.
#[clippy::has_significant_drop]
#[must_use]
#[derive(Debug)]
pub struct DisabledPreemptGuard {
    _private: (),
}

impl !Send for DisabledPreemptGuard {}
impl !Sync for DisabledPreemptGuard {}

// SAFETY: the guest scheduler refuses to switch tasks with a live guard.
// Interrupt return checks this depth before considering a task switch.
unsafe impl InAtomicMode for DisabledPreemptGuard {}

impl DisabledPreemptGuard {
    #[inline(always)]
    pub(crate) fn new() -> Self {
        super::cpu_local::inc_guard_count();
        Self { _private: () }
    }
}

impl GuardTransfer for DisabledPreemptGuard {
    fn transfer_to(&mut self) -> Self {
        disable_preempt()
    }
}

impl Drop for DisabledPreemptGuard {
    #[inline(always)]
    fn drop(&mut self) {
        super::cpu_local::dec_guard_count();
    }
}

/// Disables preemption.
#[inline(always)]
pub fn disable_preempt() -> DisabledPreemptGuard {
    DisabledPreemptGuard::new()
}
