// SPDX-License-Identifier: MPL-2.0

//! CPU-local storage for virtual CPUs.
//!
//! Copyable statics live in a template copied into every vCPU's local region.
//! The host maps that region into a reserved Linux GS window while the carrier
//! runs. Integer accesses use one GS-relative instruction; wider values
//! briefly mask virtual interrupts to exclude reentrant access. A preemption
//! guard alone does not exclude interrupt handlers.
//!
//! Constructible cells and borrowed values retain their array-backed storage.
//! Pointers obtained under a guard name stable vCPU storage, so host scheduling
//! and migration do not change their meaning.

use core::{arch::asm, cell::UnsafeCell};

use super::{CpuId, MAX_CPUS};
use crate::util::id_set::Id;

/// Masks virtual interrupts for a single slot access without recursive delivery.
struct SlotPin {
    restore_enabled: bool,
}

impl SlotPin {
    #[inline(always)]
    fn new() -> Self {
        let restore_enabled = !crate::task::preempt::cpu_local::irq_is_off();
        if restore_enabled {
            crate::task::preempt::cpu_local::set_irq_off(true);
        }
        Self { restore_enabled }
    }
}

impl Drop for SlotPin {
    #[inline(always)]
    fn drop(&mut self) {
        if self.restore_enabled {
            // Internal lookups also serve the IRQ dispatcher. Leave pending
            // events to an outer unmask or the next host interrupt opportunity.
            crate::task::preempt::cpu_local::set_irq_off(false);
        }
    }
}

/// One independently initialized value per virtual CPU.
/// A local IRQ guard permits borrowing the current slot. When `T: Sync`,
/// callers can also borrow another CPU's slot with [`Self::get_on_cpu`].
pub struct CpuLocal<T> {
    slots: UnsafeCell<[T; MAX_CPUS]>,
}

// SAFETY: each virtual CPU only ever touches its own slot, and a caller must
// hold a guard that pins it to that virtual CPU.
unsafe impl<T: Send> Sync for CpuLocal<T> {}

impl<T> CpuLocal<T> {
    /// Creates the variable from an array of per-vCPU initial values.
    pub const fn new(slots: [T; MAX_CPUS]) -> Self {
        Self {
            slots: UnsafeCell::new(slots),
        }
    }

    /// Returns this virtual CPU's copy.
    pub fn get_with<'a>(&'a self, guard: &'a crate::irq::DisabledLocalIrqGuard) -> &'a T {
        let index = super::PinCurrentCpu::current_cpu(guard).as_usize();
        // SAFETY: the guard pins the current task to this virtual CPU, so
        // nothing else touches this slot.
        unsafe { &(*self.slots.get())[index] }
    }
}

/// A statically allocated per-vCPU variable.
pub type StaticCpuLocal<T> = CpuLocal<T>;

impl<T: Sync> CpuLocal<T> {
    /// Borrows a slot that can safely be shared across CPUs.
    pub fn get_on_cpu(&self, cpu: CpuId) -> &T {
        // SAFETY: the CPU ID is in bounds and T permits shared access.
        unsafe { &(*self.slots.get())[cpu.as_usize()] }
    }
}

/// One copyable value per virtual CPU.
pub struct CpuLocalCell<T: Copy> {
    slots: UnsafeCell<[T; MAX_CPUS]>,
}

// SAFETY: as for `CpuLocal`.
unsafe impl<T: Copy + Send> Sync for CpuLocalCell<T> {}

impl<T: Copy> CpuLocalCell<T> {
    /// Creates the variable with `init` on every virtual CPU.
    pub const fn new(init: T) -> Self {
        Self {
            slots: UnsafeCell::new([init; MAX_CPUS]),
        }
    }

    #[inline(always)]
    fn with_slot<R>(&self, access_fn: impl FnOnce(*mut T) -> R) -> R {
        let _pin = SlotPin::new();
        let index = CpuId::current_racy().as_usize();
        // SAFETY: the guard pins the caller until the slot access completes.
        access_fn(unsafe { (self.slots.get() as *mut T).add(index) })
    }

    /// Reads this virtual CPU's copy.
    pub fn load(&self) -> T {
        // SAFETY: only the pinned caller can access this slot.
        self.with_slot(|slot| unsafe { slot.read() })
    }

    /// Writes this virtual CPU's copy.
    pub fn store(&self, value: T) {
        // SAFETY: only the pinned caller can access this slot.
        self.with_slot(|slot| unsafe { slot.write(value) });
    }

    fn update(&self, update_fn: impl FnOnce(T) -> T) {
        let _guard = crate::irq::disable_local();
        self.store(update_fn(self.load()));
    }

    /// Adds to the current vCPU's value.
    pub fn add_assign(&self, rhs: T)
    where
        T: core::ops::Add<Output = T>,
    {
        self.update(|value| value + rhs);
    }

    /// Subtracts from the current vCPU's value.
    pub fn sub_assign(&self, rhs: T)
    where
        T: core::ops::Sub<Output = T>,
    {
        self.update(|value| value - rhs);
    }

    /// Sets bits in the current vCPU's value.
    pub fn bitor_assign(&self, rhs: T)
    where
        T: core::ops::BitOr<Output = T>,
    {
        self.update(|value| value | rhs);
    }
}

// The first page contains the host-shared ABI record; cells follow it.
const CELL_REGION_OFFSET: usize = 4096;

extern "C" {
    pub(crate) static __cpu_local_start: u8;
    pub(crate) static __cpu_local_end: u8;
}

/// A template for one copyable value in every vCPU's local region.
/// Construct this object only through [`crate::cpu_local_cell!`].
#[repr(transparent)]
pub struct StaticCpuLocalCell<T: Copy + 'static>(UnsafeCell<T>);

// SAFETY: only the local vCPU accesses a copy, using a single instruction or
// masked interrupts. Values can pass between tasks, so they must be `Send`.
unsafe impl<T: Copy + Send> Sync for StaticCpuLocalCell<T> {}

impl<T: Copy> StaticCpuLocalCell<T> {
    /// Creates a template in the linker CPU-local section.
    ///
    /// # Safety
    ///
    /// The resulting object must be a static in `.cpu_local`; the host copies
    /// this section into each vCPU's page-aligned region before guest entry.
    #[doc(hidden)]
    pub const unsafe fn __new(value: T) -> Self {
        const { assert!(align_of::<T>() <= CELL_REGION_OFFSET) };
        Self(UnsafeCell::new(value))
    }

    #[inline(always)]
    fn offset(&'static self) -> usize {
        let offset = self as *const _ as usize - core::ptr::addr_of!(__cpu_local_start) as usize;
        debug_assert!(
            offset + size_of::<T>()
                <= core::ptr::addr_of!(__cpu_local_end) as usize
                    - core::ptr::addr_of!(__cpu_local_start) as usize
        );
        CELL_REGION_OFFSET + offset
    }

    /// Reads this vCPU's copy, excluding interrupt reentry for multiword values.
    #[inline(always)]
    pub fn load(&'static self) -> T {
        // SAFETY: the macro and loader establish the initialized local copy.
        unsafe { T::load(self.offset()) }
    }

    /// Writes this vCPU's copy, excluding interrupt reentry for multiword values.
    #[inline(always)]
    pub fn store(&'static self, value: T) {
        // SAFETY: the template offset selects this vCPU's unborrowed copy.
        unsafe { T::store(self.offset(), value) }
    }

    /// Reads the current cell while local interrupts are already disabled.
    pub(crate) fn load_with(&'static self, _guard: &crate::irq::DisabledLocalIrqGuard) -> T {
        // SAFETY: the guard excludes migration and local handler reentry.
        unsafe { cell_ptr::<T>(self.offset()).read() }
    }

    /// Writes the current cell while local interrupts are already disabled.
    pub(crate) fn store_with(&'static self, _guard: &crate::irq::DisabledLocalIrqGuard, value: T) {
        // SAFETY: the guard excludes migration and local handler reentry.
        unsafe { cell_ptr::<T>(self.offset()).write(value) }
    }

    /// Adds to the current cell. Integer arithmetic wraps on overflow.
    #[inline(always)]
    pub fn add_assign(&'static self, rhs: T)
    where
        T: CellAdd,
    {
        // SAFETY: this cell identifies a valid per-vCPU destination.
        unsafe { T::add(self.offset(), rhs) }
    }

    /// Subtracts from the current cell. Integer arithmetic wraps on overflow.
    #[inline(always)]
    pub fn sub_assign(&'static self, rhs: T)
    where
        T: CellSub,
    {
        // SAFETY: this cell identifies a valid per-vCPU destination.
        unsafe { T::sub(self.offset(), rhs) }
    }

    /// Sets bits in the current cell.
    #[inline(always)]
    pub fn bitor_assign(&'static self, rhs: T)
    where
        T: CellOr,
    {
        // SAFETY: this cell identifies a valid per-vCPU destination.
        unsafe { T::bitor(self.offset(), rhs) }
    }
}

/// Calculates a stable backing pointer while the caller pins this guest vCPU.
///
/// # Safety
///
/// The current carrier's GS window must be installed. `offset` must select
/// storage within its live backing allocation, suitably aligned for `T`.
/// The caller must pin the guest vCPU until the access completes and exclude
/// interrupt reentry for multiword accesses or non-atomic updates. Reads also
/// require an initialized `T`; this pointer must never outlive the carrier.
unsafe fn cell_ptr<T>(offset: usize) -> *mut T {
    // Recover the allocation's exposed address, rather than deriving a pointer
    // beyond the host record from a Rust reference covering only its header.
    let base: usize;
    // SAFETY: the host mapped the GS window before entry; this field is immutable.
    unsafe {
        asm!(
            "mov {base}, gs:[{offset} + {window}]",
            base = out(reg) base,
            offset = const core::mem::offset_of!(crate::abi::VcpuRec, self_ptr),
            window = const crate::abi::LOCAL_GS_OFFSET,
            options(nostack, readonly, preserves_flags),
        );
    }
    core::ptr::with_exposed_provenance_mut(base + offset)
}

/// Internal cell access operations, specialized for integer values.
#[doc(hidden)]
///
/// # Safety
///
/// Implementations must access only the initialized cell at the given offset,
/// and exclude interrupt reentry whenever an operation spans instructions.
pub unsafe trait CellAccess: Copy {
    /// Reads a cell.
    ///
    /// # Safety
    ///
    /// `offset` must select aligned, initialized storage for `Self` within
    /// the current vCPU's live region. The GS window must be installed.
    unsafe fn load(offset: usize) -> Self;
    /// Writes a cell.
    ///
    /// # Safety
    ///
    /// `offset` must select aligned, writable storage for `Self` within
    /// the current vCPU's live region. The GS window must be installed.
    unsafe fn store(offset: usize, value: Self);
}

// SAFETY: both operations mask virtual interrupts around the entire access.
unsafe impl<T: Copy> CellAccess for T {
    default unsafe fn load(offset: usize) -> Self {
        let _pin = SlotPin::new();
        // SAFETY: the caller supplies a valid cell, and handlers are excluded.
        unsafe { cell_ptr::<Self>(offset).read() }
    }

    default unsafe fn store(offset: usize, value: Self) {
        let _pin = SlotPin::new();
        // SAFETY: the caller supplies a valid cell, and handlers are excluded.
        unsafe { cell_ptr::<Self>(offset).write(value) }
    }
}

macro_rules! cell_update_trait {
    ($trait:ident, $method:ident, $op_trait:ident, $op:tt) => {
        /// Internal per-vCPU update, specialized for integer values.
        #[doc(hidden)]
        ///
        /// # Safety
        ///
        /// Implementations must update only the indicated cell and serialize
        /// the entire update with local interrupt handlers.
        pub unsafe trait $trait: Copy {
            /// Updates a cell.
            ///
            /// # Safety
            ///
            /// `offset` must select aligned, initialized, writable storage
            /// for `Self` within the current vCPU's live GS region.
            unsafe fn $method(offset: usize, value: Self);
        }

        // SAFETY: the full read-modify-write sequence excludes local interrupts.
        unsafe impl<T: Copy + core::ops::$op_trait<Output = T>> $trait for T {
            default unsafe fn $method(offset: usize, value: Self) {
                let _pin = SlotPin::new();
                // SAFETY: the caller supplies a valid cell; no handler can
                // interrupt this read-modify-write sequence.
                unsafe {
                    let ptr = cell_ptr::<Self>(offset);
                    ptr.write(ptr.read() $op value);
                }
            }
        }
    };
}

cell_update_trait!(CellAdd, add, Add, +);
cell_update_trait!(CellSub, sub, Sub, -);
cell_update_trait!(CellOr, bitor, BitOr, |);

macro_rules! integer_cell {
    ($ty:ty, $size:literal, $operand:literal, $reg:ident) => {
        // SAFETY: each aligned integer access is a single local instruction.
        unsafe impl CellAccess for $ty {
            #[inline(always)]
            unsafe fn load(offset: usize) -> Self {
                let value: Self;
                // SAFETY: the caller supplies an aligned initialized local cell.
                unsafe {
                    core::arch::asm!(
                        concat!("mov ", $operand, ", gs:[{offset} + {window}]"),
                        offset = in(reg) offset,
                        value = out($reg) value,
                        window = const crate::abi::LOCAL_GS_OFFSET,
                        options(nostack, readonly, preserves_flags),
                    );
                }
                value
            }

            #[inline(always)]
            unsafe fn store(offset: usize, value: Self) {
                // SAFETY: only this vCPU accesses the cell, in one instruction.
                unsafe {
                    core::arch::asm!(
                        concat!("mov gs:[{offset} + {window}], ", $operand),
                        offset = in(reg) offset,
                        value = in($reg) value,
                        window = const crate::abi::LOCAL_GS_OFFSET,
                        options(nostack, preserves_flags),
                    );
                }
            }
        }
        integer_update!($ty, $size, $operand, $reg, CellAdd, add, "add");
        integer_update!($ty, $size, $operand, $reg, CellSub, sub, "sub");
        integer_update!($ty, $size, $operand, $reg, CellOr, bitor, "or");
    };
}

macro_rules! integer_update {
    ($ty:ty, $size:literal, $operand:literal, $reg:ident, $trait:ident, $method:ident, $insn:literal) => {
        // SAFETY: the complete integer update is a single local instruction.
        unsafe impl $trait for $ty {
            #[inline(always)]
            unsafe fn $method(offset: usize, value: Self) {
                // SAFETY: one local RMW cannot be interrupted by a guest handler.
                unsafe {
                    core::arch::asm!(
                        concat!($insn, " ", $size, " ptr gs:[{offset} + {window}], ", $operand),
                        offset = in(reg) offset,
                        value = in($reg) value,
                        window = const crate::abi::LOCAL_GS_OFFSET,
                        options(nostack),
                    );
                }
            }
        }
    };
}

integer_cell!(u8, "byte", "{value}", reg_byte);
integer_cell!(i8, "byte", "{value}", reg_byte);
integer_cell!(u16, "word", "{value:x}", reg);
integer_cell!(i16, "word", "{value:x}", reg);
integer_cell!(u32, "dword", "{value:e}", reg);
integer_cell!(i32, "dword", "{value:e}", reg);
integer_cell!(u64, "qword", "{value}", reg);
integer_cell!(i64, "qword", "{value}", reg);
integer_cell!(usize, "qword", "{value}", reg);
integer_cell!(isize, "qword", "{value}", reg);

#[cfg(feature = "cpu-local-test")]
impl StaticCpuLocalCell<u32> {
    /// Adds to this vCPU's value under an existing pin, rejecting overflow.
    ///
    /// Local interrupt handlers may update the cell between instructions.
    /// The compare-and-exchange retries without losing those updates.
    pub(crate) fn checked_add_with(
        &'static self,
        guard: &impl crate::task::atomic_mode::AsAtomicModeGuard,
        value: u32,
    ) -> Option<u32> {
        self.fetch_update_with(guard, |old| old.checked_add(value))
    }

    /// Subtracts under an existing pin, saturating at zero.
    pub(crate) fn saturating_sub_with(
        &'static self,
        guard: &impl crate::task::atomic_mode::AsAtomicModeGuard,
        value: u32,
    ) {
        self.fetch_update_with(guard, |old| Some(old.saturating_sub(value)));
    }

    fn fetch_update_with(
        &'static self,
        _guard: &impl crate::task::atomic_mode::AsAtomicModeGuard,
        update_fn: impl Fn(u32) -> Option<u32>,
    ) -> Option<u32> {
        // SAFETY: the guard keeps execution on this guest vCPU. Each cell is
        // naturally aligned, and the backing array outlives this operation.
        let slot = unsafe { cell_ptr::<u32>(self.offset()) };
        // SAFETY: only this vCPU writes the slot. An aligned scalar read can
        // be interrupted before or after it; the CAS revalidates its result.
        let mut old = unsafe { slot.read_volatile() };
        loop {
            let new = update_fn(old)?;
            let actual: u32;
            // SAFETY: CMPXCHG cannot be split by a local interrupt. The slot
            // has one guest executor, so no LOCK prefix is needed. A host
            // pause or migration preserves its address and cannot introduce
            // a second writer. The asm's memory clobber orders compiler access.
            unsafe {
                asm!(
                    "cmpxchg dword ptr [{slot}], {new:e}",
                    slot = in(reg) slot,
                    new = in(reg) new,
                    inout("eax") old => actual,
                    options(nostack),
                );
            }
            if actual == old {
                return Some(old);
            }
            old = actual;
        }
    }
}

/// Declares CPU-local variables reached through a pinning guard.
///
/// Each vCPU gets an independent evaluation of the initializer.
#[macro_export]
macro_rules! cpu_local {
    ($( $(#[$attr:meta])* $vis:vis static $name:ident : $t:ty = $init:expr; )*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::cpu::local::CpuLocal<$t> =
                $crate::cpu::local::CpuLocal::new(
                    [const { $init }; $crate::cpu::MAX_CPUS]
                );
        )*
    };
}

/// Declares copyable CPU-local values.
#[macro_export]
macro_rules! cpu_local_cell {
    ($( $(#[$attr:meta])* $vis:vis static $name:ident : $t:ty = $init:expr; )*) => {
        $(
            $(#[$attr])*
            #[unsafe(link_section = ".cpu_local")]
            $vis static $name: $crate::cpu::local::StaticCpuLocalCell<$t> = {
                let initial = $init;
                // SAFETY: this static is part of the loader's cell template.
                unsafe { $crate::cpu::local::StaticCpuLocalCell::__new(initial) }
            };
        )*
    };
}

#[cfg(feature = "cpu-local-test")]
mod validation;

#[cfg(feature = "cpu-local-test")]
pub(crate) use validation::run;

#[cfg(feature = "cpu-local-test")]
crate::cpu_local_cell! {
    static TEST_INTEGER: u64 = 0x1234;
    static TEST_MULTIWORD: [u64; 3] = [11, 22, 33];
}

/// Checks template initialization independently on every vCPU before unmasking.
#[cfg(feature = "cpu-local-test")]
pub(crate) fn test_initial_cells() {
    assert_eq!(TEST_INTEGER.load(), 0x1234);
    assert_eq!(TEST_MULTIWORD.load(), [11, 22, 33]);
    let id = crate::vcpu::current_id() as u64;
    TEST_INTEGER.store(0x1234 + id);
    TEST_MULTIWORD.store([id, id + 1, id + 2]);
    assert_eq!(TEST_MULTIWORD.load(), [id, id + 1, id + 2]);
    assert!(crate::task::preempt::cpu_local::irq_is_off());
}

/// Checks that other vCPU initialization did not overwrite this vCPU's cells.
#[cfg(feature = "cpu-local-test")]
pub(crate) fn test_cell_operations() {
    let id = crate::vcpu::current_id() as u64;
    assert_eq!(TEST_INTEGER.load(), 0x1234 + id);
    assert_eq!(TEST_MULTIWORD.load(), [id, id + 1, id + 2]);
    TEST_INTEGER.store(u64::MAX);
    TEST_INTEGER.add_assign(1);
    assert_eq!(TEST_INTEGER.load(), 0);
    TEST_INTEGER.sub_assign(1);
    assert_eq!(TEST_INTEGER.load(), u64::MAX);
    TEST_INTEGER.store(0x10);
    TEST_INTEGER.bitor_assign(0x03);
    assert_eq!(TEST_INTEGER.load(), 0x13);
    TEST_INTEGER.store(0x1234 + id);
    crate::early_println!("CPU-LOCAL-CELLS PASS cpu={}", id);
}
