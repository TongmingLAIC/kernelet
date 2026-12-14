// SPDX-License-Identifier: MPL-2.0

//! Synchronization primitives.

mod guard;
mod mutex;
mod rcu;
pub(crate) mod rcu_worker;
mod rwarc;
mod rwlock;
mod rwmutex;
mod spin;
pub(crate) use self::spin::execution_requirements;
mod wait;

pub(crate) use rcu::finish_grace_period;

pub use self::{
    guard::{GuardTransfer, LocalIrqDisabled, PreemptDisabled, SpinGuardian, WriteIrqDisabled},
    mutex::{Mutex, MutexGuard},
    rcu::{non_null, Rcu, RcuDrop, RcuOption, RcuOptionReadGuard, RcuReadGuard},
    rwarc::{RoArc, RwArc},
    rwlock::{RwLock, RwLockReadGuard, RwLockUpgradeableGuard, RwLockWriteGuard},
    rwmutex::{RwMutex, RwMutexReadGuard, RwMutexUpgradeableGuard, RwMutexWriteGuard},
    spin::{SpinLock, SpinLockGuard},
    wait::{WaitQueue, Waiter, Waker},
};

pub(crate) fn init() {
    rcu::init();
}

/// Transfers completed callbacks to a task that may block or migrate.
fn dispatch_rcu_callbacks(callbacks: rcu::Callbacks) {
    rcu_worker::submit(callbacks);
}
