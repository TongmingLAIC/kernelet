// SPDX-License-Identifier: MPL-2.0

//! A spin lock. Ported from real OSTD, with one addition: after a long spin the
//! slow path tells the endovisor, because on a virtual CPU the holder may be a
//! vCPU the host has descheduled and no amount of spinning will help.

use core::{
    cell::UnsafeCell,
    fmt,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, Ordering},
};

use super::{guard::SpinGuardian, LocalIrqDisabled, PreemptDisabled};
use crate::task::atomic_mode::AsAtomicModeGuard;

/// How many failed acquisitions make it worth asking the host to run whichever
/// sibling vCPU holds the lock.
const SPINS_BEFORE_ON_SPIN: u32 = 1000;

/// A spin lock.
///
/// # Guard behavior
///
/// The type `G` specifies the guard behavior of the spin lock. While holding the
/// lock,
/// - if `G` is [`PreemptDisabled`], preemption is disabled;
/// - if `G` is [`LocalIrqDisabled`], local (virtual) interrupts are disabled.
#[repr(transparent)]
pub struct SpinLock<T: ?Sized, G = PreemptDisabled> {
    phantom: PhantomData<G>,
    /// Only the last field of a struct may have a dynamically sized type.
    inner: SpinLockInner<T>,
}

struct SpinLockInner<T: ?Sized> {
    lock: AtomicBool,
    val: UnsafeCell<T>,
}

impl<T, G> SpinLock<T, G> {
    /// Creates a new spin lock.
    pub const fn new(val: T) -> Self {
        let lock_inner = SpinLockInner {
            lock: AtomicBool::new(false),
            val: UnsafeCell::new(val),
        };
        Self {
            phantom: PhantomData,
            inner: lock_inner,
        }
    }
}

impl<T: ?Sized> SpinLock<T, PreemptDisabled> {
    /// Converts the guard behavior from disabling preemption to disabling IRQs.
    pub fn disable_irq(&self) -> &SpinLock<T, LocalIrqDisabled> {
        let ptr = self as *const SpinLock<T, PreemptDisabled>;
        let ptr = ptr as *const SpinLock<T, LocalIrqDisabled>;
        // SAFETY: the two types have the same layout, guaranteed by
        // `#[repr(transparent)]`.
        unsafe { &*ptr }
    }
}

impl<T: ?Sized, G: SpinGuardian> SpinLock<T, G> {
    /// Acquires the spin lock.
    #[track_caller]
    pub fn lock(&self) -> SpinLockGuard<'_, T, G> {
        // Notice the guard must be created before acquiring the lock.
        let inner_guard = G::guard();
        self.acquire_lock();
        SpinLockGuard {
            guard: inner_guard,
            lock: self,
        }
    }

    /// Acquires the lock and publishes the first observed contention for a test.
    ///
    /// Publication follows a failed acquisition while the lock's guard is active.
    /// An uncontended acquisition leaves the observer unchanged.
    #[cfg(feature = "cpu-local-test")]
    pub fn lock_with_contention_observer(&self, observed: &AtomicBool) -> SpinLockGuard<'_, T, G> {
        let inner_guard = G::guard();
        if !self.try_acquire_lock() {
            observed.store(true, Ordering::Release);
            self.acquire_lock_slow();
        }
        SpinLockGuard {
            guard: inner_guard,
            lock: self,
        }
    }

    /// Tries acquiring the spin lock immediately.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T, G>> {
        let inner_guard = G::guard();
        if self.try_acquire_lock() {
            let lock_guard = SpinLockGuard {
                guard: inner_guard,
                lock: self,
            };
            return Some(lock_guard);
        }
        None
    }

    /// Returns a mutable reference to the underlying data.
    pub fn get_mut(&mut self) -> &mut T {
        self.inner.val.get_mut()
    }

    /// Acquires the spin lock, otherwise busy waiting.
    ///
    /// The one difference from real OSTD: a long spin on a virtual CPU means the
    /// holder may not be running at all, because the host descheduled its
    /// carrier. Spinning cannot fix that, so the endovisor is asked to run a
    /// sibling vCPU instead. Until it is, this is still an ordinary spin, so
    /// correctness does not depend on the service doing anything.
    #[inline(always)]
    fn acquire_lock(&self) {
        if !self.try_acquire_lock() {
            self.acquire_lock_slow();
        }
    }

    /// Waits for a contended lock and helps a descheduled holder make progress.
    #[cold]
    #[inline(never)]
    fn acquire_lock_slow(&self) {
        let mut spins: u32 = 0;
        while !self.try_acquire_lock() {
            core::hint::spin_loop();
            spins += 1;
            if spins == SPINS_BEFORE_ON_SPIN {
                spins = 0;
                crate::vcpu::on_spin();
            }
        }
    }

    fn try_acquire_lock(&self) -> bool {
        self.inner
            .lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    fn release_lock(&self) {
        self.inner.lock.store(false, Ordering::Release);
    }
}

impl<T: ?Sized + fmt::Debug, G> fmt::Debug for SpinLock<T, G> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(&self.inner.val, f)
    }
}

// SAFETY: only a single lock holder is permitted to access the inner data.
unsafe impl<T: ?Sized + Send, G> Send for SpinLock<T, G> {}
unsafe impl<T: ?Sized + Send, G> Sync for SpinLock<T, G> {}

impl<T: ?Sized + fmt::Debug> fmt::Debug for SpinLockInner<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("SpinLockInner")
    }
}

/// A guard that provides exclusive access to the data protected by a
/// [`SpinLock`].
#[clippy::has_significant_drop]
#[must_use]
pub struct SpinLockGuard<'a, T: ?Sized, G: SpinGuardian> {
    guard: G::Guard,
    lock: &'a SpinLock<T, G>,
}

impl<T: ?Sized, G: SpinGuardian> AsAtomicModeGuard for SpinLockGuard<'_, T, G> {
    fn as_atomic_mode_guard(&self) -> &dyn crate::task::atomic_mode::InAtomicMode {
        self.guard.as_atomic_mode_guard()
    }
}

impl<T: ?Sized, G: SpinGuardian> Deref for SpinLockGuard<'_, T, G> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the lock is held.
        unsafe { &*self.lock.inner.val.get() }
    }
}

impl<T: ?Sized, G: SpinGuardian> DerefMut for SpinLockGuard<'_, T, G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the lock is held.
        unsafe { &mut *self.lock.inner.val.get() }
    }
}

impl<T: ?Sized, G: SpinGuardian> Drop for SpinLockGuard<'_, T, G> {
    fn drop(&mut self) {
        self.lock.release_lock();
    }
}

impl<T: ?Sized + fmt::Debug, G: SpinGuardian> fmt::Debug for SpinLockGuard<'_, T, G> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized, G: SpinGuardian> !Send for SpinLockGuard<'_, T, G> {}

// SAFETY: `SpinLockGuard` can be shared between tasks on the same virtual CPU.
unsafe impl<T: ?Sized + Sync, G: SpinGuardian> Sync for SpinLockGuard<'_, T, G> where G::Guard: Sync {}

/// Checks execution requirements of sleeping host services.
pub(crate) mod execution_requirements {
    /// Sleeping memory services and idle require virtual interrupts enabled.
    #[inline]
    #[track_caller]
    pub(crate) fn assert_irqs_enabled(service: &str) {
        if crate::vcpu::is_up() && crate::task::preempt::cpu_local::irq_is_off() {
            panic!(
                "the sleeping service {} was called with interrupts off",
                service
            );
        }
    }
}
