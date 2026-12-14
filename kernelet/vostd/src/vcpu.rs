// SPDX-License-Identifier: MPL-2.0

//! The virtual CPU record, virtual-interrupt entry, and host services.
//!
//! A carrier carries a virtual CPU, not a task. Everything in this module is the
//! part of vOSTD that stands where hardware stands on bare metal: the local
//! interrupt-enable flag, the interrupt entry stub, the reschedule IPI and the
//! idle instruction.
//!
//! # Finding the record without a service call
//!
//! Experimental ABI 65558 maps stable carrier backing at a fixed offset in Linux
//! GS. Fixed fields use direct GS-relative operations; pointer users load the
//! original backing's self pointer, never an alias address. Linux sched-in
//! establishes the mapping before guest execution resumes, including migration.
//! Guest migration can change the record, so pointers still require a live pin.
//!
//! # Host scheduling
//!
//! This experimental variant leaves Linux preemption enabled throughout guest
//! critical sections. Guest guards still prevent guest task migration. Linux
//! may pause a carrier; the spin slow path can yield to a descheduled holder.
//! No guest guard writes Linux's per-CPU preemption count.

use core::{
    arch::{asm, global_asm},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::abi::{self, BootArgs, VcpuRec};

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static IMAGE_TEXT_LO: AtomicUsize = AtomicUsize::new(0);
static IMAGE_TEXT_HI: AtomicUsize = AtomicUsize::new(0);

/// Records runtime bounds after the host has mapped the GS window and service tables.
pub(crate) fn init_runtime_bounds(boot: &BootArgs) {
    assert_eq!(
        boot.mirror_preempt, 0,
        "this experiment requires host mirror off"
    );
    IMAGE_TEXT_LO.store(boot.image_text_lo as usize, Ordering::Relaxed);
    IMAGE_TEXT_HI.store(boot.image_text_hi as usize, Ordering::Relaxed);
    INITIALIZED.store(true, Ordering::Release);
}

/// Whether the record can be found yet.
#[inline]
pub(crate) fn is_up() -> bool {
    INITIALIZED.load(Ordering::Acquire)
}

/// This vCPU's record.
///
/// # Panics
///
/// Reads nonsense if called before `kernelet_entry`.
#[inline(always)]
pub(crate) fn vrec() -> &'static VcpuRec {
    let ptr: usize;
    // SAFETY: ABI 65558 maps the GS alias before guest execution on each host CPU.
    // The carrier owns its record until no guest code can resume.
    unsafe {
        asm!(
            "mov {ptr}, gs:[{offset} + {gs_window}]",
            ptr = out(reg) ptr,
            offset = const core::mem::offset_of!(VcpuRec, self_ptr),
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            options(nostack, readonly, preserves_flags),
        );
        &*(ptr as *const VcpuRec)
    }
}

/// Reads one 32-bit field of the current vCPU record.
///
/// # Safety
///
/// `OFFSET` must name an aligned initialized 32-bit field in the ABI record.
#[inline(always)]
pub(crate) unsafe fn local_read_u32<const OFFSET: usize>() -> u32 {
    let value: u32;
    // SAFETY: the caller identifies a valid field; one instruction selects its current vCPU.
    unsafe {
        asm!(
            "mov {value:e}, gs:[{offset} + {gs_window}]",
            value = out(reg) value,
            offset = const OFFSET,
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            options(nostack, readonly, preserves_flags),
        );
    }
    value
}

/// Reads one 64-bit field of the current vCPU record.
///
/// # Safety
///
/// `OFFSET` must name an aligned initialized 64-bit field in the ABI record.
#[inline(always)]
pub(crate) unsafe fn local_read_u64<const OFFSET: usize>() -> u64 {
    let value: u64;
    // SAFETY: the caller identifies a valid field; ABI 65558 maps the GS alias before guest execution.
    unsafe {
        asm!(
            "mov {value}, gs:[{offset} + {gs_window}]",
            value = out(reg) value,
            offset = const OFFSET,
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            options(nostack, readonly, preserves_flags),
        );
    }
    value
}

/// Writes one 64-bit field of the current vCPU record.
///
/// # Safety
///
/// `OFFSET` must name an aligned writable field, and the caller must exclude
/// other writers or hold the field's required local protection.
#[inline(always)]
pub(crate) unsafe fn local_write_u64<const OFFSET: usize>(value: u64) {
    // SAFETY: the caller identifies and protects the destination field.
    unsafe {
        asm!(
            "mov gs:[{offset} + {gs_window}], {value}",
            value = in(reg) value,
            offset = const OFFSET,
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            options(nostack, preserves_flags),
        );
    }
}

/// Publishes the current task's normal and interrupt stacks while IRQs are masked.
/// Both mappings stay alive with the Task until its last execution ends.
#[inline(always)]
pub(crate) fn publish_task_stacks(base: usize, irq_base: usize) {
    if !is_up() {
        return;
    }
    // SAFETY: the scheduler holds its IRQ guard across both stores and the switch.
    unsafe {
        local_write_u64::<{ core::mem::offset_of!(VcpuRec, stack_limit) }>(base as u64);
        local_write_u64::<{ core::mem::offset_of!(VcpuRec, irq_stack) }>(irq_base as u64);
    }
}

/// This vCPU's index.
#[inline(always)]
pub(crate) fn current_id() -> u32 {
    let id: u32;
    // SAFETY: The GS alias selects the initialized record before any guest code executes.
    unsafe {
        asm!(
            "mov {id:e}, gs:[{offset} + {gs_window}]",
            id = out(reg) id,
            offset = const core::mem::offset_of!(VcpuRec, vcpu_id),
            gs_window = const crate::abi::LOCAL_GS_OFFSET,
            options(nostack, readonly, preserves_flags),
        );
    }
    id
}

// ---------------------------------------------------------------------------
// Virtual interrupts
// ---------------------------------------------------------------------------

/// Whether any virtual interrupt is waiting for this vCPU.
#[inline(always)]
pub(crate) fn has_pending() -> bool {
    // SAFETY: pending is an aligned initialized u32. A later swap consumes events.
    is_up() && unsafe { local_read_u32::<{ core::mem::offset_of!(VcpuRec, pending) }>() } != 0
}

// The host supplies a five-word IRETQ frame on the interrupted task's own
// interrupt stack. Save every GPR before calling Rust; the original RFLAGS and
// SP are in that frame. Scheduling may move this frame to another guest vCPU.
// The host refuses another ordinary redirect while SP is in the current task's
// interrupt stack, including the restoration tail. Bootstrap uses the carrier's
// maintenance stack and cannot switch tasks from interrupt return.
global_asm!(
    // A dedicated section lets the PIE linker retain this entry stub with
    // the code that references it. The loader takes executable bounds from
    // the final `PT_LOAD` segment, which includes this section.
    ".pushsection .text.klet_virq_entry, \"ax\", @progbits",
    ".code64",
    ".global klet_virq_entry",
    ".type klet_virq_entry, @function",
    "klet_virq_entry:",
    // The interrupted instruction may be a backward string copy. Rust requires DF clear.
    "  cld",
    "  push rax",
    "  push rcx",
    "  push rdx",
    "  push rbx",
    "  push rbp",
    "  push rsi",
    "  push rdi",
    "  push r8",
    "  push r9",
    "  push r10",
    "  push r11",
    "  push r12",
    "  push r13",
    "  push r14",
    "  push r15",
    "  mov rbp, rsp",
    "  and rsp, -16",
    "  call klet_virq_body",
    "  mov rsp, rbp",
    "  pop r15",
    "  pop r14",
    "  pop r13",
    "  pop r12",
    "  pop r11",
    "  pop r10",
    "  pop r9",
    "  pop r8",
    "  pop rdi",
    "  pop rsi",
    "  pop rbp",
    "  pop rbx",
    "  pop rdx",
    "  pop rcx",
    "  pop rax",
    "  iretq",
    ".size klet_virq_entry, .-klet_virq_entry",
    ".popsection",
);

// The host supplies a five-word IRETQ frame on the private maintenance stack.
// Active state and the host SP-range gate exclude upcalls through the return tail.
global_asm!(
    // A dedicated section lets the PIE linker retain this entry stub with
    // the code that references it. The loader takes executable bounds from
    // the final `PT_LOAD` segment, which includes this section.
    ".pushsection .text.klet_reclaim_entry, \"ax\", @progbits",
    ".code64",
    ".global klet_reclaim_entry",
    ".type klet_reclaim_entry, @function",
    "klet_reclaim_entry:",
    // The interrupted instruction may be a backward string copy. Rust requires DF clear.
    "  cld",
    "  push rax",
    "  push rcx",
    "  push rdx",
    "  push rbx",
    "  push rbp",
    "  push rsi",
    "  push rdi",
    "  push r8",
    "  push r9",
    "  push r10",
    "  push r11",
    "  push r12",
    "  push r13",
    "  push r14",
    "  push r15",
    "  mov rbp, rsp",
    "  and rsp, -16",
    "  call klet_reclaim_body",
    "  mov rsp, rbp",
    "  pop r15",
    "  pop r14",
    "  pop r13",
    "  pop r12",
    "  pop r11",
    "  pop r10",
    "  pop r9",
    "  pop r8",
    "  pop rdi",
    "  pop rsi",
    "  pop rbp",
    "  pop rbx",
    "  pop rdx",
    "  pop rcx",
    "  pop rax",
    // IRETQ restores flags and atomically leaves the private stack, even at CPL 0.
    "  iretq",
    ".size klet_reclaim_entry, .-klet_reclaim_entry",
    ".popsection",
);

extern "C" {
    /// The address the endovisor redirects to. Never called as a function.
    pub(crate) fn klet_virq_entry();
    /// Independent cache-maintenance entry; never called as a function.
    pub(crate) fn klet_reclaim_entry();
}

/// Handles a virtual interrupt, then considers scheduling before task return.
///
/// The host masks virtual interrupts before redirecting here. End every record
/// borrow and handler-level scope before unmasking and possibly migrating.
/// The IRET frame and saved GPRs belong to the task's interrupt stack.
#[no_mangle]
extern "C" fn klet_virq_body() {
    {
        let rec = vrec();
        // SAFETY: the host wrote virq_ip before masking and redirecting here.
        let ip = unsafe { core::ptr::read_volatile(rec.virq_ip.get()) } as usize;
        let lo = IMAGE_TEXT_LO.load(Ordering::Relaxed);
        let hi = IMAGE_TEXT_HI.load(Ordering::Relaxed);
        if lo != 0 && (ip < lo || ip >= hi) {
            panic!("the host tried to resume kernelet code at {:#x}", ip);
        }
        run_handlers(rec, crate::cpu::PrivilegeLevel::Kernel);
    }
    crate::task::preempt::cpu_local::set_irq_off(false);
    #[cfg(feature = "cpu-local-test")]
    crate::task::irq_migration_test::on_irq_return();
    crate::task::scheduler::might_preempt();
}

/// Services only free-cache ownership, preserving the interrupted IRQ state.
///
/// The host verified cache_busy == 0 and set reclaim_active before redirection.
/// No cache borrow crosses the final active clear. The host rejects both upcall
/// types while SP is still on the private stack, including the restoration tail.
#[no_mangle]
extern "C" fn klet_reclaim_body() {
    let rec = vrec();
    crate::mm::heap::reclaim_if_requested();
    // SAFETY: all cache work and borrows ended. No IRQ mask, guard counter,
    // scheduler state, or ordinary handler is touched by this entry.
    unsafe { core::ptr::write_volatile(rec.reclaim_active.get(), 0) };
}

/// Takes every pending virtual interrupt of `rec` and runs what it means.
fn run_handlers(rec: &VcpuRec, interrupted: crate::cpu::PrivilegeLevel) {
    use crate::cpu::PrivilegeLevel;
    loop {
        let pending = rec.pending.swap(0, Ordering::AcqRel);
        if pending == 0 {
            break;
        }
        if pending & abi::VIRQ_TICK != 0 {
            let user = rec.user_ticks.swap(0, Ordering::AcqRel);
            let kernel = rec.kernel_ticks.swap(0, Ordering::AcqRel);
            let deliver_fn = |samples, privilege| {
                crate::irq::enter(
                    || {
                        crate::timer::call_timer_callback_functions(samples);
                        crate::irq::finish_tick();
                    },
                    privilege,
                );
            };
            if user != 0 {
                deliver_fn(user, PrivilegeLevel::User);
            }
            if kernel != 0 {
                deliver_fn(kernel, PrivilegeLevel::Kernel);
            }
            if user == 0 && kernel == 0 {
                // An idle wake services timer deadlines without charging CPU time.
                deliver_fn(0, interrupted);
            }
        }
        if pending & abi::VIRQ_CONSOLE != 0 {
            crate::irq::enter(crate::console::notify_input, interrupted);
        }
        if pending & (abi::VIRQ_KICK | abi::VIRQ_LINES) != 0 {
            // What a reschedule IPI means: look again at who should run.
            crate::task::preempt::cpu_local::set_need_preempt();
        }
    }
    // One bounded snapshot per handler invocation. Requests arriving while
    // freeing remain pending; do not chase refills or wait for another CPU.
    crate::mm::heap::reclaim_if_requested();
}

crate::cpu_local_cell! {
    /// Whether this vCPU is inside `handle_virq`. Stops the guard-drop delivery
    /// path from recursing into the handler it is running under.
    static IN_VIRQ: bool = false;
}

/// Delivers pending virtual interrupts from ordinary kernelet code, which is what
/// a guard drop does when it finds one that arrived while interrupts were masked.
pub(crate) fn handle_virq() {
    // Keep the recursion flag on one guest vCPU through the IRQ guard drop.
    let _preempt = crate::task::disable_preempt();
    if IN_VIRQ.load() {
        return;
    }
    IN_VIRQ.store(true);

    {
        // Match the asynchronous upcall's mask while handlers run.
        // The recursion flag prevents the guard drop from entering us again.
        let _guard = crate::irq::disable_local();
        run_handlers(vrec(), crate::cpu::PrivilegeLevel::Kernel);
    }

    IN_VIRQ.store(false);
}

/// Drains pending interrupts within the caller's scheduling or user-context
/// update. On return from guest userspace, the kernel's user-interrupt hook
/// can schedule after vOSTD has published the saved registers and unmasked.
pub(crate) fn deliver_no_switch(privilege: crate::cpu::PrivilegeLevel) {
    if !is_up() {
        return;
    }
    let _preempt = crate::task::disable_preempt();
    if IN_VIRQ.load() {
        return;
    }
    IN_VIRQ.store(true);
    {
        let _guard = crate::irq::disable_local();
        run_handlers(vrec(), privilege);
    }
    IN_VIRQ.store(false);
}

/// Runs the pending virtual interrupts, if there are any, without switching
/// tasks, before the scheduler inspects the runqueue.
#[inline]
pub(crate) fn deliver_pending_no_switch() {
    if has_pending() {
        deliver_no_switch(crate::cpu::PrivilegeLevel::Kernel);
    }
}

/// Whether this vCPU is synchronously draining virtual interrupts.
#[inline]
pub(crate) fn in_synchronous_virq_delivery() -> bool {
    is_up() && IN_VIRQ.load()
}

/// Called from a guard drop that has just brought the depth to zero.
#[inline]
pub(crate) fn deliver_if_pending() {
    if has_pending() {
        handle_virq();
    }
}

// ---------------------------------------------------------------------------
// Services
// ---------------------------------------------------------------------------

/// Makes virtual CPU `id` take a KICK as soon as it can. What a reschedule IPI
/// is on bare metal.
pub(crate) fn kick(id: u32) {
    // SAFETY: the service only touches the named vCPU's record and carrier.
    unsafe { (abi::svc().vcpu_kick)(id as u64) }
}

/// Starts virtual CPU `id`.
pub(crate) fn boot(id: u32) {
    // SAFETY: as above.
    unsafe { (abi::svc().vcpu_boot)(id as u64) }
}

/// Sleeps until something happens. OSTD's idle, for a virtual CPU.
pub(crate) fn idle(deadline_ns: u64) {
    if !is_up() {
        return;
    }
    // vcpu_idle counts as a sleeping service, and is a drain point for
    // dropped address spaces when the caller holds no guard.
    crate::task::atomic_mode::assert_quiescent();
    // Bootstrap can be quiescent with a raw IRQ mask, but idle still needs
    // delivery enabled so a pending interrupt can make progress.
    crate::sync::execution_requirements::assert_irqs_enabled("vcpu_idle");
    crate::mm::vm_space::retire::drain_if_safe();
    crate::mm::heap::reclaim_cached();
    // SAFETY: the service sleeps on the current kernelet stack and returns.
    unsafe { (abi::svc().vcpu_idle)(deadline_ns) }
    // An idle return raises a timer interrupt, including when a pending kick
    // prevented sleep. Service it before the idle task tests for preemption.
    deliver_pending_no_switch();
}

/// Tells the host that this vCPU has been spinning on a lock whose holder may
/// be a vCPU the host has descheduled.
pub(crate) fn on_spin() {
    if !is_up() {
        return;
    }
    // SAFETY: as above.
    unsafe { (abi::svc().vcpu_on_spin)() }
}

/// Simulates a KICK consumed between the idle decision and service entry.
#[cfg(feature = "cpu-local-test")]
pub(crate) fn test_delivered_idle_request() {
    for _ in 0..64 {
        deliver_pending_no_switch();
        // No pending bit is required once its handler has left a request.
        crate::task::preempt::cpu_local::set_need_preempt();
        // SAFETY: the counter is host-written only while this vCPU calls idle;
        // no other guest task can switch in during this test.
        let before = unsafe { local_read_u64::<{ core::mem::offset_of!(VcpuRec, idle_waits) }>() };
        idle(0);
        // SAFETY: as above; the service has returned before we inspect the counter.
        let after = unsafe { local_read_u64::<{ core::mem::offset_of!(VcpuRec, idle_waits) }>() };
        assert_eq!(
            before, after,
            "idle slept despite a delivered scheduling request"
        );
    }
    crate::early_println!("CPU-LOCAL-IDLE-REQUEST PASS");
}
