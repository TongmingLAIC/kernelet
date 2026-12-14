// SPDX-License-Identifier: MPL-2.0

//! CPU execution context control.

use alloc::boxed::Box;
use core::{
    cell::UnsafeCell,
    ops::{Deref, DerefMut},
    sync::atomic::Ordering,
};

use crate::{
    abi,
    arch::trap::RawUserContext,
    mm::Vaddr,
    user::{ReturnReason, UserContextApi, UserContextApiInternal, UserModeHooks},
};

/// The interrupt flag, required to receive external interrupts in user mode.
const RFLAGS_IF: usize = 1 << 9;

/// Status flags the host can restore for an x86 user thread.
pub const USER_MODIFIABLE_RFLAGS: usize = (1 << 0)
    | (1 << 2)
    | (1 << 4)
    | (1 << 6)
    | (1 << 7)
    | (1 << 8)
    | (1 << 10)
    | (1 << 11)
    | (1 << 16) // RF
    | (1 << 18); // AC

// ID is captured and restored, while the public flags setter retains its value.
const USER_RESTORABLE_RFLAGS: usize = USER_MODIFIABLE_RFLAGS | (1 << 21);

/// Normalizes a newly imported or edited user flags word.
pub(crate) fn normalize_user_rflags(value: usize) -> usize {
    (value & USER_RESTORABLE_RFLAGS) | RFLAGS_IF | 2
}

crate::cpu_local_cell! {
    static USER_FS: FsBase = FsBase::new(0);
    static USER_GS: GsBase = GsBase::new(0);
}

/// User FS base of a guest thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct FsBase {
    base: usize,
    selector: u16,
}

impl FsBase {
    pub const fn new(addr: usize) -> Self {
        Self {
            base: addr,
            selector: 0,
        }
    }
    pub fn addr(&self) -> usize {
        self.base
    }
    pub fn save(&mut self) {
        let guard = crate::irq::disable_local();
        if crate::vcpu::vrec().user_aux_dirty.load(Ordering::Relaxed) & abi::USER_AUX_DIRTY_FS != 0
        {
            *self = USER_FS.load_with(&guard);
        } else {
            let words = snapshot_user_aux();
            *self = Self {
                base: words[0] as usize,
                selector: words[2] as u16,
            };
        }
    }
    pub fn load(&self) {
        let guard = crate::irq::disable_local();
        USER_FS.store_with(&guard, *self);
        mark_user_aux_dirty(abi::USER_AUX_DIRTY_FS);
    }
}

/// User GS base of a guest thread.
/// The host manages its own kernel GS.
#[derive(Clone, Copy, Debug, Default)]
pub struct GsBase {
    base: usize,
    selector: u16,
}

impl GsBase {
    pub const fn new(addr: usize) -> Self {
        Self {
            base: addr,
            selector: 0,
        }
    }
    pub fn addr(&self) -> usize {
        self.base
    }
    pub fn save(&mut self, guard: &crate::irq::DisabledLocalIrqGuard) {
        if crate::vcpu::vrec().user_aux_dirty.load(Ordering::Relaxed) & abi::USER_AUX_DIRTY_GS != 0
        {
            *self = USER_GS.load_with(guard);
        } else {
            let words = snapshot_user_aux();
            *self = Self {
                base: words[1] as usize,
                selector: (words[2] >> 16) as u16,
            };
        }
    }
    pub fn load(&self, guard: &crate::irq::DisabledLocalIrqGuard) {
        USER_GS.store_with(guard, *self);
        mark_user_aux_dirty(abi::USER_AUX_DIRTY_GS);
    }
}

// Callers mask guest IRQs across both the virtual value and its dirty bit.
fn mark_user_aux_dirty(bits: u32) {
    let dirty = &crate::vcpu::vrec().user_aux_dirty;
    dirty.store(dirty.load(Ordering::Relaxed) | bits, Ordering::Relaxed);
}

// Called only with guest IRQs masked, so the carrier's hardware and the
// current task remain associated until the synchronous snapshot returns.
fn snapshot_user_aux() -> [u64; 3] {
    let mut words = [0; 3];
    // SAFETY: the local array is writable for the full service call. IRQ
    // exclusion keeps the current guest task on its carrier throughout it.
    unsafe { (crate::abi::svc().user_aux_snapshot)(&mut words) };
    words
}

/// Userspace CPU context, including general-purpose registers and exception
/// information.
#[repr(C)]
#[derive(Debug)]
pub struct UserContext {
    user_context: Box<UnsafeCell<RawUserContext>>,
    exception: Option<CpuException>,
}

impl !Send for UserContext {}
impl !Sync for UserContext {}

/// Independent registers that can be transferred to a newly created task.
#[derive(Clone, Copy, Debug)]
pub struct UserContextSnapshot(RawUserContext, Option<CpuException>);

impl UserContextSnapshot {
    /// Borrows the snapshot's independent general registers.
    pub fn general_regs(&self) -> &GeneralRegs {
        &self.0.general
    }
    /// Mutably borrows the snapshot's independent general registers.
    pub fn general_regs_mut(&mut self) -> &mut GeneralRegs {
        &mut self.0.general
    }
    /// Returns the snapshot flags.
    pub fn rflags(&self) -> usize {
        self.0.general.rflags
    }
    /// Changes user-modifiable flags in the snapshot.
    pub fn set_rflags(&mut self, value: usize) {
        self.0.general.rflags = normalize_user_rflags(
            (self.0.general.rflags & !USER_MODIFIABLE_RFLAGS) | (value & USER_MODIFIABLE_RFLAGS),
        );
    }
}

impl Default for UserContext {
    fn default() -> Self {
        Self::from_snapshot(UserContextSnapshot(RawUserContext::default(), None))
    }
}

impl Clone for UserContext {
    fn clone(&self) -> Self {
        Self::from_snapshot(self.snapshot())
    }
}

impl Drop for UserContext {
    fn drop(&mut self) {
        let _guard = crate::irq::disable_local();
        if let Some(task) = crate::task::Task::current() {
            if task.user_context.load(Ordering::Relaxed) == self.user_context.get() as usize {
                task.user_context.store(0, Ordering::Relaxed);
            }
        }
    }
}

/// Saves a task before the scheduler releases its running ownership.
pub(crate) fn release_current_frame(guard: &crate::irq::DisabledLocalIrqGuard) {
    if let Some(task) = crate::task::Task::current() {
        let ptr = task.user_context.load(Ordering::Relaxed) as *mut RawUserContext;
        if !ptr.is_null() {
            // SAFETY: only the running task registers this pinned allocation;
            // its Drop clears registration before freeing it. IRQs exclude a
            // simultaneous guest switch. No inner borrow crosses suspension.
            unsafe { (*ptr).release_frame(guard) };
        }
    }
}

/// Binds a resumed task after acquiring exclusive running ownership.
pub(crate) fn bind_current_frame(guard: &crate::irq::DisabledLocalIrqGuard) {
    let task = crate::task::Task::current().unwrap();
    let ptr = task.user_context.load(Ordering::Relaxed) as *mut RawUserContext;
    if !ptr.is_null() {
        let frame = crate::vcpu::vrec().user_frame;
        // SAFETY: as above; the old carrier was released before the task became
        // eligible for migration. This vCPU's frame belongs to its carrier.
        unsafe { (*ptr).bind_frame(frame as usize, guard) };
    }
}

/// General registers.
///
/// The field order is the image ABI: the endovisor copies these eighteen words
/// to and from Linux's `struct pt_regs`.
#[allow(missing_docs)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GeneralRegs {
    pub rax: usize,
    pub rbx: usize,
    pub rcx: usize,
    pub rdx: usize,
    pub rsi: usize,
    pub rdi: usize,
    pub rbp: usize,
    pub rsp: usize,
    pub r8: usize,
    pub r9: usize,
    pub r10: usize,
    pub r11: usize,
    pub r12: usize,
    pub r13: usize,
    pub r14: usize,
    pub r15: usize,
    pub rip: usize,
    pub rflags: usize,
}

/// Architectural CPU exceptions.
///
/// The same shape as real OSTD's, with the variants vOSTD can
/// produce. `PageFault` carries [`RawPageFaultInfo`] exactly as it does there;
/// the one difference is where the address comes from. On bare metal OSTD reads
/// CR2 in its own trap handler; here the endovisor has the address from Linux's
/// `struct vm_fault` (or from the signal's `si_addr`) and passes it across the
/// image ABI in `RawUserContext::fault_addr`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuException {
    ///  0 - #DE  Divide-by-zero error.
    DivisionError,
    ///  1 - #DB  Debug.
    Debug,
    ///  3 - #BP  Breakpoint (INT3).
    BreakPoint,
    ///  4 - #OF  Overflow.
    Overflow,
    ///  5 - #BR  Bound-range exceeded.
    BoundRangeExceeded,
    ///  6 - #UD  Invalid or undefined opcode.
    InvalidOpcode,
    ///  7 - #NM  Device not available (FPU/MMX/SSE disabled).
    DeviceNotAvailable,
    /// 12 - #SS stack segment fault.
    StackSegmentFault(Option<SelectorErrorCode>),
    /// 13 - #GP  General protection fault.
    GeneralProtectionFault(Option<SelectorErrorCode>),
    /// 14 - #PF  Page fault.
    PageFault(RawPageFaultInfo),
    /// 16 - #MF  x87 floating-point exception.
    X87FloatingPointException,
    /// 17 - #AC  Alignment check.
    AlignmentCheck,
    /// 19 - #XM / #XF  SIMD/FPU floating-point exception.
    SIMDFloatingPointException,
    /// Catch-all for reserved or undefined vector numbers.
    Reserved,
}

impl CpuException {
    pub(crate) fn new(trap_num: usize, error_code: usize, fault_addr: Vaddr) -> Option<Self> {
        let exception = match trap_num {
            0 => Self::DivisionError,
            1 => Self::Debug,
            3 => Self::BreakPoint,
            4 => Self::Overflow,
            5 => Self::BoundRangeExceeded,
            6 => Self::InvalidOpcode,
            7 => Self::DeviceNotAvailable,
            12 => {
                Self::StackSegmentFault((error_code != 0).then_some(SelectorErrorCode(error_code)))
            }
            13 => {
                let error_code = if error_code == 0 {
                    None
                } else {
                    Some(SelectorErrorCode(error_code))
                };
                Self::GeneralProtectionFault(error_code)
            }
            14 => Self::PageFault(RawPageFaultInfo {
                error_code: PageFaultErrorCode::from_bits_truncate(error_code),
                addr: fault_addr,
            }),
            16 => Self::X87FloatingPointException,
            17 => Self::AlignmentCheck,
            19 => Self::SIMDFloatingPointException,
            2 | 8..=11 | 15 | 18 | 20..=31 => Self::Reserved,
            _ => return None,
        };

        Some(exception)
    }
}

/// Selector error code.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SelectorErrorCode(usize);

/// Architecture-specific data reported with a page-fault exception.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawPageFaultInfo {
    /// The error code for this page fault.
    pub error_code: PageFaultErrorCode,
    /// The linear (virtual) address that triggered the fault.
    pub addr: Vaddr,
}

/// Page fault error code, following the Intel manual.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageFaultErrorCode(usize);

#[allow(dead_code)]
impl PageFaultErrorCode {
    /// 0 if no translation for the linear address.
    pub const PRESENT: Self = Self(1 << 0);
    /// 1 if the access was a write.
    pub const WRITE: Self = Self(1 << 1);
    /// 1 if the access was a user-mode access.
    pub const USER: Self = Self(1 << 2);
    /// 1 if a reserved bit was set.
    pub const RESERVED: Self = Self(1 << 3);
    /// 1 if the access was an instruction fetch.
    pub const INSTRUCTION: Self = Self(1 << 4);
    /// 1 if a protection key disallowed the access.
    pub const PROTECTION: Self = Self(1 << 5);
    /// 1 if the access was a shadow-stack access.
    pub const SHADOW_STACK: Self = Self(1 << 6);

    /// The raw bits.
    pub const fn bits(&self) -> usize {
        self.0
    }

    /// Keeps only the bits this type defines.
    pub const fn from_bits_truncate(bits: usize) -> Self {
        Self(bits & 0x7f)
    }

    /// Whether all the flags in `other` are set.
    pub const fn contains(&self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for PageFaultErrorCode {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl UserContext {
    /// Reads the task-private canonical syscall/result register.
    #[inline(always)]
    pub fn rax(&self) -> usize {
        // SAFETY: the task exclusively owns this stable allocation. Scheduling
        // saves the other registers but preserves this canonical RAX word.
        unsafe { core::ptr::addr_of!((*self.user_context.get()).general.rax).read() }
    }

    /// Writes the task-private canonical syscall/result register.
    #[inline(always)]
    pub fn set_rax(&mut self, value: usize) {
        // SAFETY: as above. The host copies this word to pt_regs on user return.
        unsafe { core::ptr::addr_of_mut!((*self.user_context.get()).general.rax).write(value) };
    }

    /// Reads canonical user status flags.
    pub fn rflags(&self) -> usize {
        let _guard = crate::task::disable_preempt();
        // SAFETY: preemption exclusion keeps the current carrier frame owned.
        unsafe {
            let raw = &*self.user_context.get();
            if raw.frame == 0 {
                raw.general.rflags
            } else {
                (raw.frame as *const usize)
                    .add(crate::arch::trap::PT_REGS_FLAGS)
                    .read()
            }
        }
    }

    /// Updates editable flags while retaining unrelated captured status bits.
    pub fn set_rflags(&mut self, value: usize) {
        let _guard = crate::task::disable_preempt();
        // SAFETY: as for rflags; neither a borrow nor a frame pointer escapes.
        unsafe {
            let raw = &mut *self.user_context.get();
            let dst = if raw.frame == 0 {
                core::ptr::addr_of_mut!(raw.general.rflags)
            } else {
                (raw.frame as *mut usize).add(crate::arch::trap::PT_REGS_FLAGS)
            };
            dst.write(normalize_user_rflags(
                (dst.read() & !USER_MODIFIABLE_RFLAGS) | (value & USER_MODIFIABLE_RFLAGS),
            ));
        }
    }

    /// Takes an independent snapshot, including live general registers.
    pub fn snapshot(&self) -> UserContextSnapshot {
        let guard = crate::irq::disable_local();
        // SAFETY: IRQs exclude scheduler mutation of the inner cell.
        UserContextSnapshot(
            unsafe { (&*self.user_context.get()).snapshot(&guard) },
            self.exception,
        )
    }

    /// Creates an unregistered task-local handle from transferable registers.
    pub fn from_snapshot(mut snapshot: UserContextSnapshot) -> Self {
        snapshot.0.frame = 0;
        snapshot.0.general.rflags = normalize_user_rflags(snapshot.0.general.rflags);
        Self {
            user_context: Box::new(UnsafeCell::new(snapshot.0)),
            exception: snapshot.1,
        }
    }

    /// Returns an independent copy of the general registers.
    pub fn general_regs(&self) -> GeneralRegs {
        self.snapshot().0.general
    }

    /// Returns a private register copy written back when the guard is dropped.
    pub fn general_regs_mut(&mut self) -> GeneralRegsMut<'_> {
        GeneralRegsMut {
            regs: self.general_regs(),
            owner: self,
        }
    }

    /// Prepares task-owned state under the sole user-entry IRQ guard.
    #[inline(always)]
    pub(crate) fn prepare_for_user(
        &mut self,
        guard: &crate::irq::DisabledLocalIrqGuard,
    ) -> *mut RawUserContext {
        self.register_frame(guard);
        let raw = self.user_context.get();
        let dirty = crate::vcpu::vrec().user_aux_dirty.load(Ordering::Relaxed);
        if dirty & abi::USER_AUX_DIRTY_FS != 0 {
            let fs = USER_FS.load_with(guard);
            // SAFETY: the current task owns its cell and IRQs are masked.
            unsafe {
                (*raw).fs_base = fs.base;
                (*raw).fsindex = fs.selector;
            }
        }
        if dirty & abi::USER_AUX_DIRTY_GS != 0 {
            let gs = USER_GS.load_with(guard);
            // SAFETY: as for the FS write.
            unsafe {
                (*raw).gs_base = gs.base;
                (*raw).gsindex = gs.selector;
            }
        }
        raw
    }

    /// Records exception metadata already captured by the host for this task.
    pub(crate) fn capture_exception(&mut self) {
        let raw = self.user_context.get();
        // SAFETY: the current task exclusively owns its metadata cell. No host
        // user boundary can overwrite it while this kernel callback executes.
        self.exception =
            unsafe { CpuException::new((*raw).trap_num, (*raw).error_code, (*raw).fault_addr) };
    }

    fn register_frame(&mut self, guard: &crate::irq::DisabledLocalIrqGuard) {
        let raw = self.user_context.get();
        // SAFETY: IRQs exclude a switch; the heap allocation remains pinned.
        if unsafe { (*raw).frame } != 0 {
            return;
        }
        self.register_frame_slow(guard);
    }

    #[cold]
    #[inline(never)]
    fn register_frame_slow(&mut self, guard: &crate::irq::DisabledLocalIrqGuard) {
        let raw = self.user_context.get();
        let task = crate::task::Task::current().expect("user entry outside task context");
        release_current_frame(guard);
        task.user_context.store(raw as usize, Ordering::Relaxed);
        bind_current_frame(guard);
    }

    /// Takes the CPU exception out.
    pub fn take_exception(&mut self) -> Option<CpuException> {
        self.exception.take()
    }
}

/// A general-register edit that follows its task across carrier migration.
pub struct GeneralRegsMut<'a> {
    owner: &'a mut UserContext,
    regs: GeneralRegs,
}

impl Deref for GeneralRegsMut<'_> {
    type Target = GeneralRegs;
    fn deref(&self) -> &GeneralRegs {
        &self.regs
    }
}

impl DerefMut for GeneralRegsMut<'_> {
    fn deref_mut(&mut self) -> &mut GeneralRegs {
        &mut self.regs
    }
}

impl Drop for GeneralRegsMut<'_> {
    fn drop(&mut self) {
        let guard = crate::irq::disable_local();
        // SAFETY: this task exclusively edits the context and IRQs exclude the
        // scheduler. Resolve the carrier again after any intervening switch.
        unsafe {
            let raw = &mut *self.owner.user_context.get();
            let frame = raw.frame;
            raw.frame = 0;
            raw.general = self.regs;
            raw.general.rflags = normalize_user_rflags(raw.general.rflags);
            if frame != 0 {
                raw.bind_frame(frame, &guard);
            }
        }
    }
}

impl UserContextApiInternal for UserContext {
    fn execute<T: UserModeHooks>(&mut self, hooks: &T) -> ReturnReason {
        let guard = crate::irq::disable_local();
        assert_eq!(
            crate::task::Task::current()
                .unwrap()
                .user_loop
                .load(Ordering::Relaxed),
            0,
            "nested execute inside an active user loop"
        );
        drop(guard);
        loop {
            let guard = crate::irq::disable_local();
            hooks.pre_user_run(&guard);
            let raw = self.prepare_for_user(&guard);
            crate::task::atomic_mode::assert_user_entry();
            // SAFETY: the pinned cell outlives this synchronous call. No Rust
            // reference into it crosses suspension; scheduling may materialize
            // its registers and rebind them to a different carrier.
            let reason = unsafe { (crate::abi::svc().user_run)(raw) };
            if reason == abi::KLET_RUN_USER_EVENT || reason == abi::KLET_RUN_KERNEL_EVENT {
                // Attribute pending ticks before unmasking can drain them in kernel mode.
                let level = if reason == abi::KLET_RUN_USER_EVENT {
                    crate::cpu::PrivilegeLevel::User
                } else {
                    crate::cpu::PrivilegeLevel::Kernel
                };
                crate::vcpu::deliver_no_switch(level);
            }
            drop(guard);
            match reason {
                abi::KLET_RUN_SYSCALL => return ReturnReason::UserSyscall,
                abi::KLET_RUN_EXCEPTION => {
                    self.exception = CpuException::new(
                        // SAFETY: only this task writes its exception metadata.
                        unsafe { (*raw).trap_num },
                        unsafe { (*raw).error_code },
                        unsafe { (*raw).fault_addr },
                    );
                    return ReturnReason::UserException;
                }
                abi::KLET_RUN_USER_EVENT | abi::KLET_RUN_KERNEL_EVENT => {
                    hooks.on_user_interrupt();
                    if hooks.has_kernel_event() {
                        return ReturnReason::KernelEvent;
                    }
                }
                _ => panic!("unexpected user_run return value {reason}"),
            }
        }
    }
}

impl UserContextApi for UserContext {
    fn set_instruction_pointer(&mut self, ip: usize) {
        self.set_rip(ip);
    }

    fn instruction_pointer(&self) -> usize {
        self.rip()
    }

    fn set_stack_pointer(&mut self, sp: usize) {
        self.set_rsp(sp)
    }

    fn stack_pointer(&self) -> usize {
        self.rsp()
    }
}

macro_rules! cpu_context_impl_getter_setter {
    ( $( [ $field: ident, $setter: ident] ),* ) => {
        impl UserContext {
            $(
                #[doc = concat!("Reads the canonical `", stringify!($field), "`.")]
                #[inline(always)]
                pub fn $field(&self) -> usize {
                    let _guard = crate::task::disable_preempt();
                    // SAFETY: Preemption exclusion pins the task to its carrier;
                    // snapshots and detached contexts have frame == 0.
                    unsafe {
                        let raw = self.user_context.get();
                        let frame = (*raw).frame;
                        if frame == 0 {
                            core::ptr::addr_of!((*raw).general.$field).read()
                        } else {
                            let register_index = core::mem::offset_of!(GeneralRegs, $field)
                                / core::mem::size_of::<usize>();
                            let frame_index = crate::arch::trap::PT_REGS_INDICES[register_index];
                            (frame as *const usize).add(frame_index).read()
                        }
                    }
                }
                #[doc = concat!("Writes the canonical `", stringify!($field), "`.")]
                #[inline(always)]
                pub fn $setter(&mut self, value: usize) {
                    let _guard = crate::task::disable_preempt();
                    // SAFETY: as for the getter; no live frame reference escapes.
                    unsafe {
                        let raw = self.user_context.get();
                        let frame = (*raw).frame;
                        if frame == 0 {
                            core::ptr::addr_of_mut!((*raw).general.$field).write(value);
                        } else {
                            let register_index = core::mem::offset_of!(GeneralRegs, $field)
                                / core::mem::size_of::<usize>();
                            let frame_index = crate::arch::trap::PT_REGS_INDICES[register_index];
                            (frame as *mut usize).add(frame_index).write(value);
                        }
                    }
                }
            )*
        }
    };
}

cpu_context_impl_getter_setter!(
    [rbx, set_rbx],
    [rcx, set_rcx],
    [rdx, set_rdx],
    [rsi, set_rsi],
    [rdi, set_rdi],
    [rbp, set_rbp],
    [rsp, set_rsp],
    [r8, set_r8],
    [r9, set_r9],
    [r10, set_r10],
    [r11, set_r11],
    [r12, set_r12],
    [r13, set_r13],
    [r14, set_r14],
    [r15, set_r15],
    [rip, set_rip]
);

// ---------------------------------------------------------------------------
// Floating-point state
// ---------------------------------------------------------------------------

/// The largest save area vOSTD will make room for.
const MAX_FPU_AREA_SIZE: usize = 4096;

static FPU_AREA_SIZE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(512);

/// Records the size of a floating-point save area. Called once, at entry.
pub(crate) fn init_fpu(size: usize) {
    let size = size.clamp(512, MAX_FPU_AREA_SIZE);
    FPU_AREA_SIZE.store(size, core::sync::atomic::Ordering::Relaxed);
}

/// A save area with the alignment `XSAVE` requires.
#[repr(C)]
#[repr(align(64))]
#[derive(Clone, Copy)]
struct XSaveArea([u8; MAX_FPU_AREA_SIZE]);

/// XSAVE state-component flags (`XSTATE_BV`).
///
/// Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/arch/x86/include/asm/fpu/types.h#L133-L134>.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct XStateFeatures(u64);

bitflags::bitflags! {
    impl XStateFeatures: u64 {
        /// x87 floating-point state.
        const X87 = 1 << 0;
        /// SSE state.
        const SSE = 1 << 1;

        // Preserve extended state-component bits when updating the legacy state.
        const _   = !0;
    }
}

/// The initial x87 FPU control word.
///
/// Refer to Intel SDM, Table 10-1:
/// "IA-32 and Intel® 64 Processor States Following Power-up, Reset, or INIT (Contd.)".
pub const X87_INITIAL_CONTROL_WORD: u16 = 0x037f;

/// The FPU context of a user task.
///
/// Owns a user task's FPU register image for task switching, signal frames,
/// and fork. Saving captures the current CPU state; loading restores this image.
pub struct FpuContext {
    xsave_area: alloc::boxed::Box<XSaveArea>,
    area_size: usize,
}

impl core::fmt::Debug for FpuContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FpuContext")
            .field("area_size", &self.area_size)
            .finish()
    }
}

impl FpuContext {
    /// Creates a new FPU context.
    pub fn new() -> Self {
        let area_size = FPU_AREA_SIZE.load(core::sync::atomic::Ordering::Relaxed);
        let mut xsave_area = alloc::boxed::Box::new(XSaveArea([0; MAX_FPU_AREA_SIZE]));
        // FXSAVE-format contexts have no XSAVE header to request initial state.
        xsave_area.0[..2].copy_from_slice(&X87_INITIAL_CONTROL_WORD.to_le_bytes());
        xsave_area.0[24..28].copy_from_slice(&0x1f80_u32.to_le_bytes());
        Self {
            xsave_area,
            area_size,
        }
    }

    /// Saves the CPU's current FPU context to this instance.
    pub fn save(&mut self) {
        let len = self.area_size as u64;
        let ptr = self.xsave_area.0.as_mut_ptr();
        // SAFETY: the area is `area_size` bytes long and 64-byte aligned, which
        // is what the host promised to write into.
        unsafe { (crate::abi::svc().fpu_save)(ptr, len) };
    }

    /// Loads the CPU's FPU context from this instance.
    pub fn load(&self) {
        let len = self.area_size as u64;
        let ptr = self.xsave_area.0.as_ptr();
        // SAFETY: as above, read-only.
        unsafe { (crate::abi::svc().fpu_load)(ptr, len) };
    }

    pub fn fxsave_area(&self) -> &[u8; 512] {
        self.xsave_area.0[..512].try_into().unwrap()
    }

    pub fn fxsave_area_mut(&mut self) -> &mut [u8; 512] {
        (&mut self.xsave_area.0[..512]).try_into().unwrap()
    }

    pub fn features(&self) -> Option<XStateFeatures> {
        (self.area_size >= 576).then(|| {
            XStateFeatures::from_bits_retain(u64::from_ne_bytes(
                self.xsave_area.0[512..520].try_into().unwrap(),
            ))
        })
    }

    pub fn features_mut(&mut self) -> Option<&mut XStateFeatures> {
        if self.area_size < 576 {
            return None;
        }
        // SAFETY: XSAVE offset 512 is naturally aligned. All bit patterns are
        // valid for the transparent flags, and this borrow is exclusive.
        Some(unsafe { &mut *self.xsave_area.0.as_mut_ptr().add(512).cast() })
    }

    /// Returns the FPU context as a byte slice.
    pub fn as_bytes(&self) -> &[u8] {
        &self.xsave_area.0[..self.area_size]
    }

    /// Returns the FPU context as a mutable byte slice.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.xsave_area.0[..self.area_size]
    }
}

impl Default for FpuContext {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for FpuContext {
    fn clone(&self) -> Self {
        let mut area = alloc::boxed::Box::new(XSaveArea([0; MAX_FPU_AREA_SIZE]));
        area.0.copy_from_slice(&self.xsave_area.0);
        Self {
            xsave_area: area,
            area_size: self.area_size,
        }
    }
}
