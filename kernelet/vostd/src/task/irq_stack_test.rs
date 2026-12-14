// SPDX-License-Identifier: MPL-2.0

//! Executes a bounded scheduling probe below the former upcall headroom.

use core::{
    arch::{asm, global_asm},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use super::Task;

struct Work<'a> {
    deadline_tsc: u64,
    started: &'a AtomicBool,
    observed: &'a AtomicU64,
    observed_sp: usize,
    woke_before_deadline: bool,
}

// RBX retains the original task SP across the bounded body and any preemption.
// The body follows the ordinary ABI and the upcall saves all GPRs.
global_asm!(
    ".pushsection .text.klet_test_low_stack, \"ax\", @progbits",
    ".code64",
    ".global klet_test_low_stack",
    ".type klet_test_low_stack, @function",
    "klet_test_low_stack:",
    "push rbx",
    "mov rbx, rsp",
    "mov rsp, rdi",
    "and rsp, -16",
    "mov rdi, rsi",
    "call klet_test_low_stack_body",
    "mov rsp, rbx",
    "pop rbx",
    "ret",
    ".size klet_test_low_stack, .-klet_test_low_stack",
    ".popsection",
);

extern "C" {
    fn klet_test_low_stack(sp: usize, work: *mut core::ffi::c_void);
}

/// Executes the fixed body on the temporary low stack.
///
/// # Safety
///
/// `work` must point to the live, exclusively borrowed Work passed by the wrapper.
#[no_mangle]
unsafe extern "C" fn klet_test_low_stack_body(work: *mut core::ffi::c_void) {
    // SAFETY: the assembly forwards the wrapper's live Work pointer unchanged.
    let work = unsafe { &mut *work.cast::<Work<'_>>() };
    // SAFETY: reading SP does not change memory or processor state.
    unsafe {
        asm!("mov {}, rsp", out(reg) work.observed_sp, options(nostack, nomem, preserves_flags))
    };
    work.started.store(true, Ordering::Release);
    while crate::arch::read_tsc_ordered() < work.deadline_tsc {
        core::hint::spin_loop();
    }
    let wake = work.observed.load(Ordering::Acquire);
    work.woke_before_deadline = wake != 0 && wake < work.deadline_tsc;
}

/// Runs a bounded busy loop with 24 KiB of normal-stack space remaining.
///
/// This test-only helper announces entry after moving SP. It performs no
/// allocation, blocking, callbacks or explicit scheduling on the low stack.
/// `deadline_tsc` is an absolute timestamp in the `read_tsc_ordered()` counter domain.
/// Returns the actual remaining stack bytes observed in the body.
///
/// # Panics
///
/// Panics outside ordinary task context, with a guard held, or when the current
/// frame is not far enough above the reserved probe area.
pub fn test_low_stack_busy(deadline_tsc: u64, started: &AtomicBool, observed: &AtomicU64) -> usize {
    super::atomic_mode::assert_quiescent();
    let task = Task::current().expect("low-stack probe requires a Task");
    let base = task.kstack.base_vaddr();
    let current_sp: usize;
    // SAFETY: read-only inspection of the current task's SP.
    unsafe { asm!("mov {}, rsp", out(reg) current_sp, options(nostack, nomem, preserves_flags)) };
    assert!(current_sp >= base + 64 * 1024 && current_sp < task.kstack.end_vaddr());
    let mut work = Work {
        deadline_tsc,
        started,
        observed,
        observed_sp: 0,
        woke_before_deadline: false,
    };
    // SAFETY: the 24 KiB probe area is mapped and separated from all live
    // frames above current_sp. The fixed body uses bounded stack space and
    // the helper restores SP/RBX before returning; work remains live above it.
    unsafe { klet_test_low_stack(base + 24 * 1024, (&mut work as *mut Work<'_>).cast()) };
    assert!(
        work.woke_before_deadline,
        "low-stack loop was not preempted"
    );
    let remaining = work.observed_sp.checked_sub(base).unwrap();
    assert!((16 * 1024..32 * 1024).contains(&remaining));
    remaining
}
