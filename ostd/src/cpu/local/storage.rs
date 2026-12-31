// SPDX-License-Identifier: MPL-2.0

//! Storage and shared access for CPU-local objects.
//!
//! [`CpuLocal`] uses [`AnyStorage`] to locate each CPU's value.
//! OSTD and vOSTD share the [`DynamicCpuLocal`] handle and remote access.
//! Each parent module implements local access with its own CPU pinning
//! and static storage rules.

use core::marker::PhantomData;

use super::dyn_cpu_local::DynamicStorage;
use crate::{cpu::CpuId, irq::DisabledLocalIrqGuard};

/// Dynamically-allocated CPU-local objects.
pub type DynamicCpuLocal<T> = CpuLocal<T, DynamicStorage<T>>;

/// A trait to abstract any type that can be used as a slot for a CPU-local
/// variable of type `T`.
///
/// Each slot provides the memory space for storing `num_cpus` instances
/// of type `T`.
///
/// # Safety
///
/// Each pointer must refer to a distinct, properly aligned slot for the requested CPU.
/// Once initialized, its value must remain valid for the lifetime of a shared borrow.
/// Concurrent lookups must be safe even when `T` is only `Send`.
pub unsafe trait AnyStorage<T> {
    /// Gets the `const` pointer for the object on the current CPU.
    fn get_ptr_on_current(&self, guard: &DisabledLocalIrqGuard) -> *const T;

    /// Gets the `const` pointer for the object on a target CPU.
    fn get_ptr_on_target(&self, cpu: CpuId) -> *const T;
}

/// A CPU-local variable for type `T`, backed by a storage of type `S`.
///
/// Each CPU has its own instance of `T`.
/// A reference continues to point to the original CPU's instance
/// even if the task migrates to another CPU.
pub struct CpuLocal<T, S: AnyStorage<T>> {
    pub(super) storage: S,
    pub(super) phantom: PhantomData<T>,
}

impl<T: 'static + Sync, S: AnyStorage<T>> CpuLocal<T, S> {
    /// Gets access to the CPU-local value on a specific CPU.
    ///
    /// This allows the caller to access CPU-local data from a remote CPU,
    /// so the data type must be `Sync`.
    pub fn get_on_cpu(&self, target_cpu_id: CpuId) -> &T {
        let ptr = self.storage.get_ptr_on_target(target_cpu_id);
        // SAFETY: `ptr` represents CPU-local data on a remote CPU. It
        // contains valid data, the type is `Sync`, and no one will mutably
        // borrow it, so creating an immutable borrow here is valid.
        unsafe { &*ptr }
    }
}

// SAFETY: Although multiple tasks may access the inner value `T` of a CPU-local
// variable at different times, a local borrow requires an IRQ guard for that CPU.
// Remote access requires `T: Sync`. A value shared between successive tasks
// on the same CPU must be `Send`.
unsafe impl<T: Send + 'static, S: AnyStorage<T>> Sync for CpuLocal<T, S> {}
// SAFETY: The handle exclusively owns its slots and can transfer each value.
unsafe impl<T: Send + 'static> Send for CpuLocal<T, DynamicStorage<T>> {}

// Implement `!Copy` and `!Clone` for `CpuLocal` to ensure memory safety:
// - Prevent valid instances of `CpuLocal<T, StaticStorage<T>>` from being copied
//   to any memory areas outside the `.cpu_local` section.
// - Prevent multiple valid instances of `CpuLocal<T, DynamicStorage<T>>` from
//   referring to the same CPU-local object, avoiding double deallocation.
impl<T: 'static, S: AnyStorage<T>> !Copy for CpuLocal<T, S> {}
impl<T: 'static, S: AnyStorage<T>> !Clone for CpuLocal<T, S> {}
