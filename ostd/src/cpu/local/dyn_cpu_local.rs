// SPDX-License-Identifier: MPL-2.0

//! Dynamically-allocated CPU-local objects.

use alloc::vec::Vec;
use core::{marker::PhantomData, mem::ManuallyDrop, ops::Range, ptr::NonNull};

use bitvec::prelude::BitVec;

use super::{AnyStorage, CpuLocal};
use crate::{
    Error, Result,
    cpu::{CpuId, PinCurrentCpu, all_cpus, num_cpus},
    irq::DisabledLocalIrqGuard,
    mm::{FrameAllocOptions, HasPaddr, PAGE_SIZE, Segment, Vaddr, paddr_to_vaddr},
    util::id_set::Id,
};

/// Storage for a dynamically allocated CPU-local variable of type `T`.
///
/// Return the handle to its owning [`DynCpuLocalChunk`] with
/// [`DynCpuLocalChunk::try_dealloc`].
/// Allocators that need to run destructors outside a lock can instead
/// call [`CpuLocal::drop_values`] and return the slot with
/// [`DynCpuLocalChunk::try_release`].
/// Dropping the handle directly panics because it cannot identify its owner.
pub struct DynamicStorage<T>(NonNull<T>);

// SAFETY: Each initialized slot has the same offset in every CPU's page.
// The owning chunk keeps the entire segment alive until deallocation.
unsafe impl<T> AnyStorage<T> for DynamicStorage<T> {
    fn get_ptr_on_current(&self, guard: &DisabledLocalIrqGuard) -> *const T {
        self.get_ptr_on_target(guard.current_cpu())
    }

    fn get_ptr_on_target(&self, cpu_id: CpuId) -> *const T {
        let bsp_va = self.0.as_ptr() as usize;
        let va = bsp_va + cpu_id.as_usize() * CHUNK_SIZE;
        va as *mut T
    }
}

impl<T> DynamicStorage<T> {
    /// Gets the `mut` pointer for the object on a target CPU.
    ///
    /// This method is intended for use when initializing or dropping the storage.
    fn get_mut_ptr_on_target(&mut self, cpu: CpuId) -> *mut T {
        self.get_ptr_on_target(cpu).cast_mut()
    }
}

impl<T> Drop for DynamicStorage<T> {
    fn drop(&mut self) {
        panic!(
            "Do not drop `DynamicStorage<T>` directly. \
            Use `DynCpuLocalChunk::try_dealloc<T>` instead."
        );
    }
}

impl<T: Sync + alloc::fmt::Debug + 'static> alloc::fmt::Debug for CpuLocal<T, DynamicStorage<T>> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut list = f.debug_list();
        for cpu in all_cpus() {
            let val = self.get_on_cpu(cpu);
            list.entry(&(&cpu, val));
        }
        list.finish()
    }
}

/// An exclusive reservation for one uninitialized value per CPU.
///
/// The chunk remains occupied until the reservation is returned.
/// This lets allocators release their lock while running user code.
#[must_use = "initialize the slot or return it to its chunk"]
pub struct DynCpuLocalSlot<T> {
    storage: ManuallyDrop<DynamicStorage<T>>,
}

// Keep the slot reserved until every initialized value has been dropped,
// even if an initializer or a destructor unwinds.
struct SlotGuard<T, F: FnMut(DynCpuLocalSlot<T>)> {
    slot: Option<DynCpuLocalSlot<T>>,
    live: Range<u32>,
    release: F,
}

impl<T, F: FnMut(DynCpuLocalSlot<T>)> SlotGuard<T, F> {
    fn drop_remaining(&mut self) {
        let storage = &mut self.slot.as_mut().unwrap().storage;
        // Advance before calling the destructor so unwinding skips this value.
        for id in self.live.by_ref() {
            // SAFETY: The guard exclusively owns the initialized range.
            // Each CPU leaves that range exactly once.
            unsafe {
                storage
                    .get_mut_ptr_on_target(CpuId::new(id))
                    .drop_in_place()
            };
        }
    }
}

impl<T, F: FnMut(DynCpuLocalSlot<T>)> Drop for SlotGuard<T, F> {
    fn drop(&mut self) {
        if self.slot.is_some() {
            self.drop_remaining();
            (self.release)(self.slot.take().unwrap());
        }
    }
}

impl<T> DynCpuLocalSlot<T> {
    /// Initializes the reserved slot on every CPU.
    ///
    /// If the initializer unwinds, drops the initialized prefix and calls
    /// `release` to return the slot to its owning chunk.
    pub fn init(
        self,
        init: &mut impl FnMut(CpuId) -> T,
        release: impl FnMut(Self),
    ) -> CpuLocal<T, DynamicStorage<T>> {
        let mut guard = SlotGuard {
            slot: Some(self),
            live: 0..0,
            release,
        };
        let storage = &mut guard.slot.as_mut().unwrap().storage;
        for cpu in all_cpus() {
            let ptr = storage.get_mut_ptr_on_target(cpu);
            // SAFETY: The reservation exclusively owns each slot.
            // The chunk checked the size and alignment of `T` before reserving it.
            unsafe { ptr.write(init(cpu)) };
            guard.live.end += 1;
        }

        CpuLocal {
            storage: ManuallyDrop::into_inner(guard.slot.take().unwrap().storage),
            phantom: PhantomData,
        }
    }
}

impl<T> CpuLocal<T, DynamicStorage<T>> {
    /// Drops all per-CPU values before calling `release` on the reserved slot.
    ///
    /// If a destructor unwinds, the guard drops the remaining values
    /// and still calls `release`.
    pub fn drop_values(self, release: impl FnMut(DynCpuLocalSlot<T>)) {
        let mut guard = SlotGuard {
            slot: Some(DynCpuLocalSlot {
                storage: ManuallyDrop::new(self.storage),
            }),
            live: 0..num_cpus() as u32,
            release,
        };
        guard.drop_remaining();
    }
}

const CHUNK_SIZE: usize = PAGE_SIZE;

/// Frame metadata for pages reserved for CPU-local slots.
#[derive(Clone, Copy, Debug)]
struct DynCpuLocalMeta;
crate::impl_frame_meta_for!(DynCpuLocalMeta);

/// Manages dynamically-allocated CPU-local chunks.
///
/// Each CPU owns a chunk of size `CHUNK_SIZE`, and the chunks are laid
/// out contiguously in the order of CPU IDs. Per-CPU variables lie within
/// the chunks.
pub struct DynCpuLocalChunk<const ITEM_SIZE: usize> {
    segment: ManuallyDrop<Segment<DynCpuLocalMeta>>,
    bitmap: BitVec,
}

impl<const ITEM_SIZE: usize> DynCpuLocalChunk<ITEM_SIZE> {
    /// Creates a new dynamically allocated CPU-local chunk.
    ///
    /// Returns [`Error::NoMemory`] if the pages or the bitmap cannot be allocated.
    pub fn new() -> Result<Self> {
        let total_chunk_size = CHUNK_SIZE * num_cpus();
        let segment = FrameAllocOptions::new()
            .zeroed(false)
            .alloc_segment_with(total_chunk_size.div_ceil(PAGE_SIZE), |_| DynCpuLocalMeta)?;

        let num_items = CHUNK_SIZE / ITEM_SIZE;
        const { assert!(CHUNK_SIZE.is_multiple_of(ITEM_SIZE)) };

        let num_words = num_items.div_ceil(usize::BITS as usize);
        let mut words = Vec::new();
        words
            .try_reserve_exact(num_words)
            .map_err(|_| Error::NoMemory)?;
        words.resize(num_words, 0);
        let mut bitmap = BitVec::from_vec(words);
        bitmap.truncate(num_items);

        Ok(Self {
            segment: ManuallyDrop::new(segment),
            bitmap,
        })
    }

    /// Returns a pointer to the local chunk owned by the BSP.
    fn start_vaddr(&self) -> Vaddr {
        paddr_to_vaddr(self.segment.paddr())
    }

    /// Allocates a CPU-local object from the chunk, and
    /// initializes it with `init`.
    ///
    /// Returns `None` if the chunk is full.
    pub fn alloc<T>(
        &mut self,
        init: &mut impl FnMut(CpuId) -> T,
    ) -> Option<CpuLocal<T, DynamicStorage<T>>> {
        let slot = self.reserve()?;
        Some(slot.init(init, |slot| assert!(self.try_release(slot).is_ok())))
    }

    /// Reserves a slot without invoking the initializer.
    ///
    /// Returns `None` if the chunk is full.
    pub fn reserve<T>(&mut self) -> Option<DynCpuLocalSlot<T>> {
        assert!(ITEM_SIZE.is_power_of_two());
        assert!(size_of::<T>() <= ITEM_SIZE);
        assert!(align_of::<T>() <= ITEM_SIZE);

        let index = self.bitmap.first_zero()?;
        self.bitmap.set(index, true);
        let vaddr = self.start_vaddr() + index * ITEM_SIZE;
        let storage = DynamicStorage(NonNull::new(vaddr as *mut T).unwrap());
        Some(DynCpuLocalSlot {
            storage: ManuallyDrop::new(storage),
        })
    }

    /// Gets the index of a dynamically-allocated CPU-local object
    /// within the chunk.
    ///
    /// Returns `None` if the object does not belong to the chunk.
    fn get_item_index(&self, vaddr: Vaddr) -> Option<usize> {
        let offset = vaddr.checked_sub(self.start_vaddr())?;
        if offset >= CHUNK_SIZE {
            return None;
        }

        debug_assert_eq!(offset % ITEM_SIZE, 0);

        Some(offset / ITEM_SIZE)
    }

    /// Attempts to deallocate a previously allocated CPU-local object.
    ///
    /// Returns `Err(cpu_local)` if the object does not belong to this chunk.
    pub fn try_dealloc<T>(
        &mut self,
        cpu_local: CpuLocal<T, DynamicStorage<T>>,
    ) -> Result<(), CpuLocal<T, DynamicStorage<T>>> {
        let vaddr = cpu_local.storage.0.as_ptr() as Vaddr;
        let Some(index) = self.get_item_index(vaddr) else {
            return Err(cpu_local);
        };

        cpu_local.drop_values(|_| self.bitmap.set(index, false));
        Ok(())
    }

    /// Returns an uninitialized slot to this chunk.
    ///
    /// Returns the reservation unchanged if it belongs to another chunk.
    pub fn try_release<T>(&mut self, slot: DynCpuLocalSlot<T>) -> Result<(), DynCpuLocalSlot<T>> {
        let Some(index) = self.get_item_index(slot.storage.0.as_ptr() as Vaddr) else {
            return Err(slot);
        };
        self.bitmap.set(index, false);
        Ok(())
    }

    /// Checks whether the chunk is full.
    pub fn is_full(&self) -> bool {
        self.bitmap.all()
    }

    /// Checks whether the chunk is empty.
    pub fn is_empty(&self) -> bool {
        self.bitmap.not_any()
    }
}

impl<const ITEM_SIZE: usize> Drop for DynCpuLocalChunk<ITEM_SIZE> {
    fn drop(&mut self) {
        if self.is_empty() {
            // SAFETY: The `segment` does not contain any CPU-local objects.
            // It is the last time the `segment` is accessed, and it will be
            // dropped only once.
            unsafe { ManuallyDrop::drop(&mut self.segment) }
        } else {
            // Leak the `segment` and panic.
            panic!("Dropping `DynCpuLocalChunk` while some CPU-local objects are still alive");
        }
    }
}

#[cfg(ktest)]
mod test {
    use ostd_macros::ktest;

    use super::*;

    #[ktest]
    fn release_slot_on_unwind() {
        use core::sync::atomic::{AtomicUsize, Ordering};

        static DROPS: AtomicUsize = AtomicUsize::new(0);

        #[derive(Debug)]
        struct Value(bool);

        impl Drop for Value {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
                assert!(!self.0, "destructor failed");
            }
        }

        let mut chunk = DynCpuLocalChunk::<8>::new().unwrap();
        let result = crate::panic::catch_unwind(|| {
            chunk
                .alloc(&mut |cpu| {
                    assert_ne!(cpu.as_usize(), num_cpus() - 1, "initializer failed");
                    Value(false)
                })
                .unwrap();
        });
        assert!(result.is_err());
        assert_eq!(DROPS.swap(0, Ordering::Relaxed), num_cpus() - 1);
        assert!(chunk.is_empty());

        let values = chunk.alloc(&mut |cpu| Value(cpu == CpuId::bsp())).unwrap();
        let result = crate::panic::catch_unwind(|| chunk.try_dealloc(values).unwrap());
        assert!(result.is_err());
        assert_eq!(DROPS.load(Ordering::Relaxed), num_cpus());
        assert!(chunk.is_empty());
    }

    #[ktest]
    fn chunk_excludes_next_page() {
        const ITEM_SIZE: usize = 8;
        let chunk = DynCpuLocalChunk::<ITEM_SIZE>::new().unwrap();
        let start = chunk.start_vaddr();
        assert_eq!(chunk.get_item_index(start), Some(0));
        assert_eq!(
            chunk.get_item_index(start + CHUNK_SIZE - ITEM_SIZE),
            Some(CHUNK_SIZE / ITEM_SIZE - 1)
        );
        assert_eq!(chunk.get_item_index(start + CHUNK_SIZE), None);
    }
}
