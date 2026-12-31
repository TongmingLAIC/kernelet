// SPDX-License-Identifier: MPL-2.0

//! Dynamic CPU-local allocation by size class.
//!
//! Each `CpuLocalAllocator` locks its chunks only to reserve and release slots.
//! Initializers and destructors can reenter the allocator while the slot
//! remains occupied.
//! [`CpuLocalBox`] returns the slot on drop.

use alloc::vec::Vec;
use core::{alloc::Layout, ops::Deref};

use ostd::{
    Error,
    cpu::{
        CpuId,
        local::{DynCpuLocalChunk, DynCpuLocalSlot, DynamicCpuLocal},
    },
    prelude::*,
    sync::{LocalIrqDisabled, SpinLock},
};

use crate::allocator::CommonSizeClass;

/// Allocator for dynamically-allocated CPU-local objects.
struct CpuLocalAllocator<const ITEM_SIZE: usize> {
    chunks: SpinLock<Vec<DynCpuLocalChunk<ITEM_SIZE>>, LocalIrqDisabled>,
}

impl<const ITEM_SIZE: usize> CpuLocalAllocator<ITEM_SIZE> {
    /// Creates a new allocator for dynamically-allocated CPU-local objects.
    pub(self) const fn new() -> Self {
        Self {
            chunks: SpinLock::new(Vec::new()),
        }
    }

    /// Reserves a slot so the caller can initialize it outside the lock.
    fn reserve<T>(&self) -> Result<DynCpuLocalSlot<T>> {
        let mut chunks = self.chunks.lock();
        if let Some(slot) = chunks.iter_mut().find_map(DynCpuLocalChunk::reserve) {
            return Ok(slot);
        }

        let mut chunk = DynCpuLocalChunk::new()?;
        chunks.try_reserve(1).map_err(|_| Error::NoMemory)?;
        let slot = chunk.reserve().unwrap();
        chunks.push(chunk);
        Ok(slot)
    }

    /// Returns an uninitialized slot to its chunk.
    fn release<T>(&self, mut slot: DynCpuLocalSlot<T>) {
        let mut chunks = self.chunks.lock();

        let mut chunk_index = None;
        for (i, chunk) in chunks.iter_mut().enumerate() {
            match chunk.try_release(slot) {
                Ok(()) => {
                    chunk_index = Some(i);
                    break;
                }
                Err(returned) => slot = returned,
            }
        }
        let chunk_index = chunk_index.unwrap();
        if chunks[chunk_index].is_empty() && chunks.iter().filter(|c| c.is_empty()).count() > 1 {
            chunks.swap_remove(chunk_index);
        }
    }
}

/// A wrapper over [`DynamicCpuLocal<T>`] to deallocate CPU-local objects on
/// drop automatically.
pub struct CpuLocalBox<T>(Option<DynamicCpuLocal<T>>);

impl<T> Deref for CpuLocalBox<T> {
    type Target = DynamicCpuLocal<T>;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

impl<T> Drop for CpuLocalBox<T> {
    fn drop(&mut self) {
        let cpu_local = self.0.take().unwrap();
        cpu_local.drop_values(release_cpu_local);
    }
}

/// Global allocators for dynamically-allocated CPU-local objects.
static ALLOCATOR_8: CpuLocalAllocator<8> = CpuLocalAllocator::new();
static ALLOCATOR_16: CpuLocalAllocator<16> = CpuLocalAllocator::new();
static ALLOCATOR_32: CpuLocalAllocator<32> = CpuLocalAllocator::new();

/// Allocates a dynamically-allocated CPU-local object of type `T` and
/// initializes it with `init`.
///
/// Returns [`Error::InvalidArgs`] if the size or alignment of `T` exceeds 32 bytes.
/// Returns [`Error::NoMemory`] if the allocator cannot reserve storage or metadata.
/// The initializer runs once per CPU after reservation succeeds.
/// Both the initializer and the destructors run outside the allocator lock.
pub fn alloc_cpu_local<T>(mut init: impl FnMut(CpuId) -> T) -> Result<CpuLocalBox<T>> {
    let layout = Layout::new::<T>();
    let class = CommonSizeClass::from_layout(layout).ok_or(Error::InvalidArgs)?;
    let slot = match class {
        CommonSizeClass::Bytes8 => ALLOCATOR_8.reserve::<T>(),
        CommonSizeClass::Bytes16 => ALLOCATOR_16.reserve::<T>(),
        CommonSizeClass::Bytes32 => ALLOCATOR_32.reserve::<T>(),
        // TODO: Support contiguous allocations for larger sizes.
        // Since cache lines are normally 64 bytes, when allocating CPU-local
        // objects with larger sizes, we should allocate a `Vec` with size
        // `num_cpus()` instead.
        _ => Err(Error::InvalidArgs),
    }?;
    Ok(CpuLocalBox(Some(slot.init(&mut init, release_cpu_local))))
}

/// Returns a slot after destruction or a failed initialization.
fn release_cpu_local<T>(slot: DynCpuLocalSlot<T>) {
    let layout = Layout::new::<T>();
    let class = CommonSizeClass::from_layout(layout).unwrap();
    match class {
        CommonSizeClass::Bytes8 => ALLOCATOR_8.release(slot),
        CommonSizeClass::Bytes16 => ALLOCATOR_16.release(slot),
        CommonSizeClass::Bytes32 => ALLOCATOR_32.release(slot),
        _ => unreachable!("unsupported CPU-local size class"),
    }
}

#[cfg(ktest)]
mod test {
    use core::{cmp::PartialEq, fmt::Debug};

    use ostd::{cpu, mm, util::id_set::Id};

    use super::*;

    #[repr(align(2))]
    #[derive(Debug, PartialEq)]
    struct Aligned2(u8);
    #[repr(align(4))]
    #[derive(Debug, PartialEq)]
    struct Aligned4(u8);
    #[repr(align(8))]
    #[derive(Debug, PartialEq)]
    struct Aligned8(u8);
    #[repr(align(16))]
    #[derive(Debug, PartialEq)]
    struct Aligned16(u8);
    #[repr(align(32))]
    #[derive(Debug, PartialEq)]
    struct Aligned32(u8);

    #[track_caller]
    fn alloc_dealloc_cpu_local<T: 'static + Debug + PartialEq + Sync>(init_values: fn(CpuId) -> T) {
        let cpu_local = alloc_cpu_local(init_values).expect("Failed to allocate CPU-local object");
        for cpu in cpu::all_cpus() {
            assert_eq!(*cpu_local.get_on_cpu(cpu), init_values(cpu));
        }
        // Dropping `cpu_local` should deallocate the object.
    }

    #[ktest]
    fn alloc_dealloc_cpu_local_various_types() {
        alloc_dealloc_cpu_local(|cpu| cpu.as_usize() as u8);
        alloc_dealloc_cpu_local(|cpu| cpu.as_usize() as u16);
        alloc_dealloc_cpu_local(|cpu| cpu.as_usize() as u32);
        alloc_dealloc_cpu_local(|cpu| cpu.as_usize() as u64);
        alloc_dealloc_cpu_local(|cpu| cpu.as_usize());
        alloc_dealloc_cpu_local(|cpu| Aligned2(cpu.as_usize() as u8));
        alloc_dealloc_cpu_local(|cpu| Aligned4(cpu.as_usize() as u8));
        alloc_dealloc_cpu_local(|cpu| Aligned8(cpu.as_usize() as u8));
        alloc_dealloc_cpu_local(|cpu| Aligned16(cpu.as_usize() as u8));
        alloc_dealloc_cpu_local(|cpu| Aligned32(cpu.as_usize() as u8));
    }

    #[ktest]
    fn reenter_cpu_local_allocator() {
        struct Nested(usize);

        impl Drop for Nested {
            fn drop(&mut self) {
                let inner = alloc_cpu_local(|_| usize::MAX).unwrap();
                assert_ne!(self.0, *inner.get_on_cpu(CpuId::bsp()));
            }
        }

        let outer = alloc_cpu_local(|cpu| {
            let inner = alloc_cpu_local(|id| id.as_usize()).unwrap();
            Nested(*inner.get_on_cpu(cpu))
        })
        .unwrap();
        for cpu in cpu::all_cpus() {
            assert_eq!(outer.get_on_cpu(cpu).0, cpu.as_usize());
        }
        drop(outer);
    }

    #[ktest]
    fn reuse_cpu_local_slot_after_drop() {
        use core::sync::atomic::{AtomicUsize, Ordering};

        static DROPS: AtomicUsize = AtomicUsize::new(0);

        struct Value(usize);

        impl Drop for Value {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }

        // Keep the first chunk full so the last allocation needs a second one.
        let first = (0..mm::PAGE_SIZE / size_of::<Value>())
            .map(|_| alloc_cpu_local(|cpu| Value(cpu.as_usize())).unwrap())
            .collect::<Vec<_>>();
        let slot = alloc_cpu_local(|cpu| Value(cpu.as_usize())).unwrap();
        let addr = core::ptr::from_ref(slot.get_on_cpu(CpuId::bsp()));
        drop(slot);
        assert_eq!(DROPS.load(Ordering::Relaxed), cpu::num_cpus());

        let reused = alloc_cpu_local(|cpu| Value(cpu.as_usize() + 1)).unwrap();
        assert_eq!(core::ptr::from_ref(reused.get_on_cpu(CpuId::bsp())), addr);
        for cpu in cpu::all_cpus() {
            assert_eq!(first[0].get_on_cpu(cpu).0, cpu.as_usize());
            assert_eq!(reused.get_on_cpu(cpu).0, cpu.as_usize() + 1);
        }
        drop(reused);
        let count = first.len() + 2;
        drop(first);
        assert_eq!(DROPS.load(Ordering::Relaxed), count * cpu::num_cpus());
    }
}
