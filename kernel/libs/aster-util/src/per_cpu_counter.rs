// SPDX-License-Identifier: MPL-2.0

//! A fast and scalable per-CPU counter.

use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicIsize, Ordering};

#[cfg(feature = "kernelet")]
use kernelet_allocators::{CpuLocalBox, alloc_cpu_local};
#[cfg(feature = "native")]
use osdk_heap_allocator::{CpuLocalBox, alloc_cpu_local};
use ostd::{
    Error, Result,
    cpu::{self, CpuId},
    util::id_set::Id,
};

/// A fast, SMP-friendly, dynamically allocated, per-CPU counter.
///
/// Updating it is fast and scalable, but reading is slow and inaccurate.
///
// TODO: Reuse the code from [`osdk_frame_allocator::fast_smp_counter`],
// which may need to extract that code into a separate crate that needs
// to be published. Do that after we somehow stabilize the per-CPU counter.
pub struct PerCpuCounter {
    storage: Storage,
}

enum Storage {
    Paged(CpuLocalBox<AtomicIsize>),
    Compact(Box<[AtomicIsize]>),
}

impl PerCpuCounter {
    /// Creates a new, zero-valued per-CPU counter.
    pub fn new() -> Self {
        Self::try_new().expect("failed to allocate per-CPU counter")
    }

    /// Creates a zero-valued counter, falling back to adjacent atomics
    /// if the allocator cannot grow a CPU-local chunk.
    ///
    /// Returns [`Error::NoMemory`] if both allocations fail.
    pub fn try_new() -> Result<Self> {
        Self::from_allocation(alloc_cpu_local(|_| AtomicIsize::new(0)))
    }

    /// Adds `increment` to the counter on the given CPU.
    pub fn add_on_cpu(&self, on_cpu: CpuId, increment: isize) {
        self.slot(on_cpu).fetch_add(increment, Ordering::Relaxed);
    }

    /// Gets the total counter value.
    ///
    /// This function may be inaccurate since other CPUs may be
    /// updating the counter.
    pub fn sum_all_cpus(&self) -> usize {
        let mut total: isize = 0;
        for cpu in cpu::all_cpus() {
            total = total.wrapping_add(self.slot(cpu).load(Ordering::Relaxed));
        }
        if total < 0 {
            // The counter is unsigned. But an observer may see a negative
            // value due to race conditions. We return zero if it happens.
            0
        } else {
            total as usize
        }
    }

    /// Gets the counter value on a specific CPU.
    pub fn get_on_cpu(&self, cpu: CpuId) -> usize {
        let val = self.slot(cpu).load(Ordering::Relaxed);
        if val < 0 {
            // See explanation in `sum_all_cpus`.
            0
        } else {
            val as usize
        }
    }

    fn from_allocation(allocation: Result<CpuLocalBox<AtomicIsize>>) -> Result<Self> {
        let storage = match allocation {
            Ok(slots) => Storage::Paged(slots),
            // A new chunk needs one contiguous page per CPU.
            // A small heap allocation can still succeed on fragmented memory.
            Err(Error::NoMemory) => {
                let mut slots = Vec::new();
                slots
                    .try_reserve_exact(cpu::num_cpus())
                    .map_err(|_| Error::NoMemory)?;
                slots.resize_with(cpu::num_cpus(), AtomicIsize::default);
                Storage::Compact(slots.into_boxed_slice())
            }
            Err(err) => return Err(err),
        };
        Ok(Self { storage })
    }

    fn slot(&self, cpu: CpuId) -> &AtomicIsize {
        match &self.storage {
            Storage::Paged(slots) => slots.get_on_cpu(cpu),
            Storage::Compact(slots) => &slots[cpu.as_usize()],
        }
    }
}

impl Default for PerCpuCounter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(ktest)]
mod test {
    use ostd::prelude::*;

    use super::*;

    #[ktest]
    fn compact_counter_after_allocation_failure() {
        let counter = PerCpuCounter::from_allocation(Err(Error::NoMemory)).unwrap();
        let mut total = 0;
        for cpu in cpu::all_cpus() {
            assert_eq!(counter.get_on_cpu(cpu), 0);
            let value = cpu.as_usize() + 1;
            counter.add_on_cpu(cpu, value as isize + 1);
            counter.add_on_cpu(cpu, -1);
            total += value;
        }
        for cpu in cpu::all_cpus() {
            assert_eq!(counter.get_on_cpu(cpu), cpu.as_usize() + 1);
        }
        assert_eq!(counter.sum_all_cpus(), total);
        assert!(matches!(
            PerCpuCounter::from_allocation(Err(Error::InvalidArgs)),
            Err(Error::InvalidArgs)
        ));
    }
}
