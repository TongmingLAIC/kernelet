// SPDX-License-Identifier: MPL-2.0

//! CPU execution context control.

use alloc::sync::Arc;

use spin::Mutex;

use crate::{
    abi::{KLET_RUN_EXCEPTION, KLET_RUN_KERNEL_EVENT, KLET_RUN_SYSCALL, KLET_RUN_USER_EVENT},
    arch::trap::RawUserContext,
    irq::DisabledLocalIrqGuard,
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
        *self = USER_FS.load();
    }
    pub fn load(&self) {
        USER_FS.store(*self);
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
    pub fn save(&mut self, _: &crate::irq::DisabledLocalIrqGuard) {
        *self = USER_GS.load();
    }
    pub fn load(&self, _: &crate::irq::DisabledLocalIrqGuard) {
        USER_GS.store(*self);
    }
}

/// Userspace CPU context, including general-purpose registers and exception
/// information.
#[derive(Default)]
pub struct UserContext {
    frame: Option<Arc<Mutex<SyscallFrame>>>,
    user_context: RawUserContext,
    exception: Option<CpuException>,
    return_reason: u64,
}

// The prefix of Linux x86-64 pt_regs through SP. carrier.c checks each offset.
// AX is private to the guest because Linux overwrites it on syscall entry.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct SyscallRegs {
    r15: usize,
    r14: usize,
    r13: usize,
    r12: usize,
    rbp: usize,
    rbx: usize,
    r11: usize,
    r10: usize,
    r9: usize,
    r8: usize,
    _rax: usize,
    rcx: usize,
    rdx: usize,
    rsi: usize,
    rdi: usize,
    _orig_ax: usize,
    rip: usize,
    _cs: usize,
    rflags: usize,
    rsp: usize,
}

impl SyscallRegs {
    fn copy_to(&self, dst: &mut GeneralRegs) {
        dst.r15 = self.r15;
        dst.r14 = self.r14;
        dst.r13 = self.r13;
        dst.r12 = self.r12;
        dst.rbp = self.rbp;
        dst.rbx = self.rbx;
        dst.r11 = self.r11;
        dst.r10 = self.r10;
        dst.r9 = self.r9;
        dst.r8 = self.r8;
        dst.rcx = self.rcx;
        dst.rdx = self.rdx;
        dst.rsi = self.rsi;
        dst.rdi = self.rdi;
        dst.rip = self.rip;
        dst.rsp = self.rsp;
        dst.rflags = self.rflags;
    }
}

#[derive(Debug)]
enum SyscallFrame {
    Live(usize),
    Saved(SyscallRegs),
}

impl SyscallFrame {
    fn regs(&self) -> &SyscallRegs {
        match self {
            // SAFETY: The carrier lends its frame until the next user entry.
            // A remote reader holds the same lock as the scheduler, which
            // replaces Live with Saved before reusing the carrier stack.
            Self::Live(addr) => unsafe { &*core::ptr::with_exposed_provenance(*addr) },
            Self::Saved(regs) => regs,
        }
    }
}

crate::cpu_local_cell! {
    // The slot owns one strong reference while this carrier lends its frame.
    // Never register a pointer to UserContext itself. Safe callers can move
    // it, replace it, clone it or send it to another task during a syscall.
    // Only the scheduler and user entry change it, with virtual IRQs masked.
    static ACTIVE_FRAME: usize = 0;
}

#[inline(never)]
fn take_active_frame(guard: &DisabledLocalIrqGuard) -> Option<Arc<Mutex<SyscallFrame>>> {
    let addr = ACTIVE_FRAME.load_with(guard);
    if addr == 0 {
        return None;
    }
    ACTIVE_FRAME.store_with(guard, 0);
    // SAFETY: bind_frame transferred a strong reference with Arc::into_raw.
    // Clearing the slot under the guard takes that reference exactly once.
    Some(unsafe { Arc::from_raw(core::ptr::with_exposed_provenance(addr)) })
}

/// Detaches the outgoing thread before another thread can reuse its carrier.
#[inline(never)]
pub(crate) fn release_syscall_frame(guard: &DisabledLocalIrqGuard) {
    if let Some(frame) = take_active_frame(guard) {
        let mut frame = frame.lock();
        *frame = SyscallFrame::Saved(*frame.regs());
    }
}

impl core::fmt::Debug for UserContext {
    fn fmt(&self, fmt: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        fmt.debug_struct("UserContext")
            .field("general", &self.general_regs())
            .field("exception", &self.exception)
            .field("return_reason", &self.return_reason)
            .finish()
    }
}

impl Clone for UserContext {
    fn clone(&self) -> Self {
        Self {
            user_context: self.as_trap_frame(),
            exception: self.exception,
            return_reason: self.return_reason,
            frame: None,
        }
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
    /// Returns the saved user RFLAGS register.
    pub fn rflags(&self) -> usize {
        self.general_regs().rflags
    }

    /// Replaces the user-modifiable RFLAGS bits in the saved context.
    pub fn set_rflags(&mut self, value: usize) {
        let regs = self.general_regs_mut();
        regs.rflags = (regs.rflags & !USER_MODIFIABLE_RFLAGS) | (value & USER_MODIFIABLE_RFLAGS);
    }

    /// Returns an independent snapshot, including any registers still in Linux.
    pub fn general_regs(&self) -> GeneralRegs {
        let mut regs = self.user_context.general;
        if let Some(frame) = self.borrowed_frame() {
            let _guard = crate::irq::disable_local();
            frame.lock().regs().copy_to(&mut regs);
        }
        regs
    }

    /// Detaches the context before exposing mutable registers.
    pub fn general_regs_mut(&mut self) -> &mut GeneralRegs {
        if self.borrowed_frame().is_some() {
            self.user_context.general = self.general_regs();
            self.user_context.syscall_frame = 0;
        }
        &mut self.user_context.general
    }

    fn borrowed_frame(&self) -> Option<&Arc<Mutex<SyscallFrame>>> {
        self.frame
            .as_ref()
            .filter(|_| self.user_context.syscall_frame != 0)
    }

    // A saved frame can have the same pt_regs address after migration.
    // Compare the live Arc identity, which the slot keeps allocated.
    #[inline(always)]
    fn is_current(&self) -> bool {
        self.borrowed_frame()
            .is_some_and(|frame| Arc::as_ptr(frame).addr() == ACTIVE_FRAME.load())
    }

    #[cold]
    fn bind_frame(&mut self, guard: &DisabledLocalIrqGuard) {
        // Reuse the allocation across blocking syscalls. A context moved
        // independently of its task can still have a remote carrier owner.
        let live = SyscallFrame::Live(self.user_context.syscall_frame);
        if let Some(frame) = self.frame.as_mut().and_then(Arc::get_mut) {
            *frame.get_mut() = live;
        } else {
            self.frame = Some(Arc::new(Mutex::new(live)));
        }
        debug_assert_eq!(ACTIVE_FRAME.load_with(guard), 0);
        let frame = self.frame.as_ref().unwrap().clone();
        ACTIVE_FRAME.store_with(guard, Arc::into_raw(frame).expose_provenance());
    }

    /// Takes the CPU exception out.
    pub fn take_exception(&mut self) -> Option<CpuException> {
        self.exception.take()
    }
}

impl UserContextApiInternal for UserContext {
    #[inline(always)]
    fn run(&mut self, guard: &DisabledLocalIrqGuard) {
        let owns_frame = self.is_current();
        let previous = self.user_context.syscall_frame;
        if !owns_frame {
            release_syscall_frame(guard);
            self.general_regs_mut().rflags |= RFLAGS_IF;
        }
        let fs = USER_FS.load_with(guard);
        let gs = USER_GS.load_with(guard);
        self.user_context.fs_base = fs.base;
        self.user_context.fsindex = fs.selector;
        self.user_context.gs_base = gs.base;
        self.user_context.gsindex = gs.selector;
        self.return_reason = self.user_context.run();
        if self.user_context.syscall_frame == 0 {
            take_active_frame(guard);
        } else if !owns_frame || previous != self.user_context.syscall_frame {
            drop(take_active_frame(guard));
            self.bind_frame(guard);
        }
        USER_FS.store_with(
            guard,
            FsBase {
                base: self.user_context.fs_base,
                selector: self.user_context.fsindex,
            },
        );
        USER_GS.store_with(
            guard,
            GsBase {
                base: self.user_context.gs_base,
                selector: self.user_context.gsindex,
            },
        );
    }

    #[inline(always)]
    fn handle_trap<H: UserModeHooks>(
        &mut self,
        hooks: &H,
        guard: DisabledLocalIrqGuard,
    ) -> Option<ReturnReason> {
        match self.return_reason {
            KLET_RUN_SYSCALL => Some(ReturnReason::UserSyscall),
            KLET_RUN_EXCEPTION => {
                let frame = self.as_trap_frame();
                self.exception =
                    CpuException::new(frame.trap_num, frame.error_code, frame.fault_addr);
                Some(ReturnReason::UserException)
            }
            KLET_RUN_USER_EVENT | KLET_RUN_KERNEL_EVENT => {
                // Attribute pending ticks before unmasking can drain them in kernel mode.
                let level = if self.return_reason == KLET_RUN_USER_EVENT {
                    crate::cpu::PrivilegeLevel::User
                } else {
                    crate::cpu::PrivilegeLevel::Kernel
                };
                crate::vcpu::deliver_no_switch(level);
                drop(guard);
                hooks
                    .has_kernel_event()
                    .then_some(ReturnReason::KernelEvent)
            }
            reason => panic!("unexpected user_run return value {reason}"),
        }
    }

    fn as_trap_frame(&self) -> RawUserContext {
        RawUserContext {
            general: self.general_regs(),
            syscall_frame: 0,
            ..self.user_context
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

macro_rules! read_reg {
    ($ctx:ident, private_regs, $field:ident) => {
        $ctx.private_regs().$field
    };
    ($ctx:ident, general_regs, $field:ident) => {{
        if $ctx.is_current() {
            // SAFETY: the local slot owns the frame. No scheduling
            // operation occurs before this scalar has been copied.
            let p =
                core::ptr::with_exposed_provenance::<SyscallRegs>($ctx.user_context.syscall_frame);
            return unsafe { (*p).$field };
        }
        $ctx.general_regs().$field
    }};
}

macro_rules! cpu_context_impl_getter_setter {
    ($read:ident, $write:ident, $( [ $field: ident, $setter_name: ident] ),*) => {
        impl UserContext {
            $(
                #[doc = concat!("Gets the value of `", stringify!($field), "`.")]
                #[inline(always)]
                pub fn $field(&self) -> usize {
                    read_reg!(self, $read, $field)
                }

                #[doc = concat!("Sets the value of `", stringify!($field), "`.")]
                #[inline(always)]
                pub fn $setter_name(&mut self, $field: usize) {
                    self.$write().$field = $field;
                }
            )*
        }
    };
}

impl UserContext {
    fn private_regs(&self) -> &GeneralRegs {
        &self.user_context.general
    }

    fn private_regs_mut(&mut self) -> &mut GeneralRegs {
        &mut self.user_context.general
    }
}

cpu_context_impl_getter_setter!(private_regs, private_regs_mut, [rax, set_rax]);

cpu_context_impl_getter_setter!(
    general_regs,
    general_regs_mut,
    [rsp, set_rsp],
    [rip, set_rip],
    [rbx, set_rbx],
    [rcx, set_rcx],
    [rdx, set_rdx],
    [rsi, set_rsi],
    [rdi, set_rdi],
    [rbp, set_rbp],
    [r8, set_r8],
    [r9, set_r9],
    [r10, set_r10],
    [r11, set_r11],
    [r12, set_r12],
    [r13, set_r13],
    [r14, set_r14],
    [r15, set_r15]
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
/// Real OSTD executes `XSAVE`/`XRSTOR` here. On a Linux host the registers may
/// not be live at all — the host defers loading a task's floating-point state
/// until it returns to user mode — so the two operations are the two services
/// `fpu_save` and `fpu_load`, which make the registers live first and then do
/// exactly the same instruction. The public API is real OSTD's, and the kernel
/// proper calls it in the same places: when it switches user threads, when it
/// builds a signal frame, and when it forks.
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
