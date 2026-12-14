// SPDX-License-Identifier: MPL-2.0

//! POSIX task state needed by scheduling hooks without borrowing `ThreadLocal`.

use ostd::{irq::DisabledLocalIrqGuard, sync::LocalIrqDisabled};

use super::thread_local::SuppUserContext;
use crate::{
    prelude::*,
    vm::vmar::{Vmar, VmarHandle},
};

/// Scheduling state shared with the owning task's thread-local accessors.
///
/// Only the current task may change or activate this state. The VMAR reference
/// keeps the object alive without extending the lifetime of its mappings;
/// the thread-local `VmarHandle` remains their owner. VMAR replacement and
/// removal must update both representations with local IRQs disabled.
pub(super) struct ScheduleState {
    pub(super) user_context: SuppUserContext,
    vmar: SpinLock<Option<Arc<Vmar>>, LocalIrqDisabled>,
}

impl ScheduleState {
    /// Creates the scheduling state before its owning task becomes runnable.
    pub(super) fn new(user_context: SuppUserContext, vmar: &VmarHandle) -> Self {
        Self {
            user_context,
            vmar: SpinLock::new(Some(vmar.clone_arc())),
        }
    }

    /// Publishes a replacement VMAR and returns the previous object reference.
    ///
    /// The caller must retain the old owning handle until after this operation,
    /// and keep `guard` while updating the thread-local handle and activating
    /// the new VMAR. Returning the old reference avoids destruction under the lock.
    pub(super) fn replace_vmar(
        &self,
        vmar: Option<Arc<Vmar>>,
        _guard: &DisabledLocalIrqGuard,
    ) -> Option<Arc<Vmar>> {
        core::mem::replace(&mut *self.vmar.lock(), vmar)
    }

    /// Activates the current task's published VMAR after a context switch.
    pub(super) fn activate(&self, guard: &DisabledLocalIrqGuard) {
        let vmar = self.vmar.lock().clone();
        if let Some(vmar) = vmar {
            vmar.vm_space().activate(guard);
        }
    }
}
