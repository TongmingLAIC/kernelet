// SPDX-License-Identifier: MPL-2.0

//! Supplementary user registers shared with the current task's scheduling hooks.

use core::{
    marker::PhantomData,
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(target_arch = "x86_64")]
use ostd::arch::cpu::context::{FsBase, GsBase};
use ostd::{
    arch::cpu::context::FpuContext,
    irq::DisabledLocalIrqGuard,
    sync::{LocalIrqDisabled, SpinLock},
};

use super::cpu_sync::{CpuSync, UserReg};

/// Lazy user-register caches protected as one context.
///
/// Scheduling hooks save or restore all caches under one IRQ lock. Individual
/// accessors use that same lock and return owned values, never live borrows.
/// Only the current task may access its CPU-backed values. The user-entry
/// caller keeps its outer IRQ guard until actual entry into userspace.
pub(crate) struct SuppUserContext {
    state: SpinLock<RegisterCaches, LocalIrqDisabled>,
    // Published under state after every cache is OnCpu. Before scheduling or
    // accessing a cache, invalidate it under that same lock. A user-entry
    // caller holds its outer IRQ guard, excluding a local scheduling hook.
    ready_for_user: AtomicBool,
}

struct RegisterCaches {
    fpu: CpuSync<FpuContext>,
    #[cfg(target_arch = "x86_64")]
    fs_base: CpuSync<FsBase>,
    #[cfg(target_arch = "x86_64")]
    gs_base: CpuSync<GsBase>,
}

impl SuppUserContext {
    /// Creates in-memory register values before the task becomes runnable.
    pub(crate) fn new() -> Self {
        Self {
            state: SpinLock::new(RegisterCaches {
                fpu: CpuSync::new(FpuContext::new()),
                #[cfg(target_arch = "x86_64")]
                fs_base: CpuSync::new(FsBase::default()),
                #[cfg(target_arch = "x86_64")]
                gs_base: CpuSync::new(GsBase::default()),
            }),
            ready_for_user: AtomicBool::new(false),
        }
    }

    /// Replaces the initial FPU value before sharing this context.
    pub(crate) fn with_fpu_context(mut self, context: FpuContext) -> Self {
        self.state.get_mut().fpu = CpuSync::new(context);
        self
    }

    /// Replaces the initial FS value before sharing this context.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn with_fs_base(mut self, fs_base: FsBase) -> Self {
        self.state.get_mut().fs_base = CpuSync::new(fs_base);
        self
    }

    /// Replaces the initial GS value before sharing this context.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn with_gs_base(mut self, gs_base: GsBase) -> Self {
        self.state.get_mut().gs_base = CpuSync::new(gs_base);
        self
    }

    /// Returns a synchronized accessor for the current task's FPU state.
    pub(crate) fn fpu(&self) -> UserRegAccessor<'_, FpuContext> {
        UserRegAccessor {
            context: self,
            select_fn: |state| &mut state.fpu,
            _not_send_sync: PhantomData,
        }
    }

    /// Returns a synchronized accessor for the current task's FS state.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn fs_base(&self) -> UserRegAccessor<'_, FsBase> {
        UserRegAccessor {
            context: self,
            select_fn: |state| &mut state.fs_base,
            _not_send_sync: PhantomData,
        }
    }

    /// Returns a synchronized accessor for the current task's GS state.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn gs_base(&self) -> UserRegAccessor<'_, GsBase> {
        UserRegAccessor {
            context: self,
            select_fn: |state| &mut state.gs_base,
            _not_send_sync: PhantomData,
        }
    }

    /// Saves the current task's CPU values before a context switch.
    pub(crate) fn before_schedule(&self, guard: &DisabledLocalIrqGuard) {
        let mut state = self.state.lock();
        self.ready_for_user.store(false, Ordering::Release);
        state.fpu.before_schedule(guard);
        #[cfg(target_arch = "x86_64")]
        {
            state.fs_base.before_schedule(guard);
            state.gs_base.before_schedule(guard);
        }
    }

    /// Restores the current task's CPU values before entering userspace.
    ///
    /// The caller must retain `guard` until actual user entry, even after this
    /// method releases its internal lock.
    pub(crate) fn before_user_exec(&self, guard: &DisabledLocalIrqGuard) {
        if self.ready_for_user.load(Ordering::Acquire) {
            return;
        }
        self.before_user_exec_slow(guard);
    }

    #[inline(never)]
    fn before_user_exec_slow(&self, guard: &DisabledLocalIrqGuard) {
        let mut state = self.state.lock();
        state.fpu.before_user_exec(guard);
        #[cfg(target_arch = "x86_64")]
        {
            state.fs_base.before_user_exec(guard);
            state.gs_base.before_user_exec(guard);
        }
        self.ready_for_user.store(true, Ordering::Release);
    }
}

/// An accessor that protects a register with its whole context's IRQ lock.
///
/// Constructed only by the current task's supplementary context. It does not
/// itself hold a lock; each operation acquires the same lock as both scheduling
/// hooks. It cannot be transferred to another task, and register values cannot
/// be borrowed through it.
pub(crate) struct UserRegAccessor<'a, R> {
    context: &'a SuppUserContext,
    select_fn: fn(&mut RegisterCaches) -> &mut CpuSync<R>,
    // Raw pointers are neither Send nor Sync; this marker stores no pointer.
    _not_send_sync: PhantomData<*mut ()>,
}

impl<R: UserReg> UserRegAccessor<'_, R> {
    /// Copies the canonical value into storage allocated before taking the lock.
    pub(crate) fn get(&self) -> R
    where
        R: Default,
    {
        let mut result = R::default();
        let mut state = self.context.state.lock();
        self.context.ready_for_user.store(false, Ordering::Release);
        (self.select_fn)(&mut state).copy_to(&mut result);
        result
    }

    /// Replaces the canonical value, dropping the old value after unlocking.
    pub(crate) fn set(&self, new_reg: R) {
        let old_reg = {
            let mut state = self.context.state.lock();
            self.context.ready_for_user.store(false, Ordering::Release);
            (self.select_fn)(&mut state).replace(new_reg)
        };
        drop(old_reg);
    }
}
