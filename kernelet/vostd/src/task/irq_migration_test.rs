// SPDX-License-Identifier: MPL-2.0

//! Migrates a real interrupt-return frame after another task uses the old CPU.

use core::{
    arch::{asm, global_asm},
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use super::{Task, TaskOptions};
use crate::{
    cpu::{self, CpuId},
    power::{self, ExitCode},
    prelude::*,
    sync::{Waiter, Waker},
    utils::Once,
};

const CARRY_FLAG: u64 = 1 << 0;
const PARITY_FLAG: u64 = 1 << 2;
const AUXILIARY_CARRY_FLAG: u64 = 1 << 4;
const ZERO_FLAG: u64 = 1 << 6;
const SIGN_FLAG: u64 = 1 << 7;
const DIRECTION_FLAG: u64 = 1 << 10;
const OVERFLOW_FLAG: u64 = 1 << 11;
const ID_FLAG: u64 = 1 << 21;
const CHECKED_FLAGS: u64 = CARRY_FLAG
    | PARITY_FLAG
    | AUXILIARY_CARRY_FLAG
    | ZERO_FLAG
    | SIGN_FLAG
    | DIRECTION_FLAG
    | OVERFLOW_FLAG
    | ID_FLAG;
const EXPECTED_FLAGS: u64 = CARRY_FLAG | PARITY_FLAG | ZERO_FLAG | DIRECTION_FLAG | ID_FLAG;

/// Selects normal verification or a fault in the migrated IRET frame.
pub(crate) enum ProbeMode {
    Verify,
    CorruptSavedFlags,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static CORRUPT_FLAGS: AtomicBool = AtomicBool::new(false);
static TARGET: Once<Arc<Task>> = Once::new();
static REPLACEMENT: Once<Arc<Task>> = Once::new();
static WAKE: Once<Arc<Waker>> = Once::new();
static PARKED_ONCE: AtomicBool = AtomicBool::new(false);
static REPLACEMENT_IRQS: AtomicU32 = AtomicU32::new(0);

#[repr(C)]
struct Probe {
    saved_sp: AtomicUsize,
    armed: AtomicU32,
    done: AtomicU32,
    failures: AtomicU64,
}

static PROBE: Probe = Probe {
    saved_sp: AtomicUsize::new(0),
    armed: AtomicU32::new(0),
    done: AtomicU32::new(0),
    failures: AtomicU64::new(0),
};

// The loop uses RCX as its flag-free condition register. The remaining 14 GPRs,
// normal SP, and selected RFLAGS bits must survive the real upcall and migration.
// Saved callee registers and the caller's original flags are restored on exit.
global_asm!(
    ".pushsection .text.klet_test_irq_migration_registers, \"ax\", @progbits",
    ".code64",
    ".global klet_test_irq_migration_registers",
    ".type klet_test_irq_migration_registers, @function",
    "klet_test_irq_migration_registers:",
    "push rbx",
    "push rbp",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "pushfq",
    "lea r15, [rip + {probe}]",
    "mov [r15 + {saved_sp}], rsp",
    "mov rax, 0x1111",
    "mov rbx, 0x2222",
    "mov rdx, 0x3333",
    "mov rsi, 0x4444",
    "mov rdi, 0x5555",
    "mov rbp, 0x6666",
    "mov r8, 0x8888",
    "mov r9, 0x9999",
    "mov r10, 0xaaaa",
    "mov r11, 0xbbbb",
    "mov r12, 0xcccc",
    "mov r13, 0xdddd",
    "mov r14, 0xeeee",
    "pushfq",
    "or qword ptr [rsp], {id_flag}",
    "popfq",
    "cmp r8, r8",
    "stc",
    "std",
    "mov dword ptr [r15 + {armed}], 1",
    "2:",
    "pause",
    "mov ecx, [r15 + {done}]",
    "jrcxz 2b",
    "pushfq",
    "pop rcx",
    "cld",
    "and ecx, {checked_flags}",
    "cmp ecx, {expected_flags}",
    "jne 3f",
    "cmp rax, 0x1111",
    "jne 4f",
    "cmp rbx, 0x2222",
    "jne 4f",
    "cmp rdx, 0x3333",
    "jne 4f",
    "cmp rsi, 0x4444",
    "jne 4f",
    "cmp rdi, 0x5555",
    "jne 4f",
    "cmp rbp, 0x6666",
    "jne 4f",
    "cmp r8, 0x8888",
    "jne 4f",
    "cmp r9, 0x9999",
    "jne 4f",
    "cmp r10, 0xaaaa",
    "jne 4f",
    "cmp r11, 0xbbbb",
    "jne 4f",
    "cmp r12, 0xcccc",
    "jne 4f",
    "cmp r13, 0xdddd",
    "jne 4f",
    "cmp r14, 0xeeee",
    "jne 4f",
    "lea rcx, [rip + {probe}]",
    "cmp r15, rcx",
    "jne 4f",
    "cmp rsp, [r15 + {saved_sp}]",
    "jne 5f",
    "xor eax, eax",
    "jmp 6f",
    "3:",
    "mov eax, 1",
    "jmp 6f",
    "4:",
    "mov eax, 2",
    "jmp 6f",
    "5:",
    "mov eax, 3",
    "6:",
    "lea rcx, [rip + {probe}]",
    "mov [rcx + {failures}], rax",
    "popfq",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbp",
    "pop rbx",
    "ret",
    ".size klet_test_irq_migration_registers, .-klet_test_irq_migration_registers",
    ".popsection",
    id_flag = const ID_FLAG,
    checked_flags = const CHECKED_FLAGS,
    expected_flags = const EXPECTED_FLAGS,
    probe = sym PROBE,
    saved_sp = const core::mem::offset_of!(Probe, saved_sp),
    armed = const core::mem::offset_of!(Probe, armed),
    done = const core::mem::offset_of!(Probe, done),
    failures = const core::mem::offset_of!(Probe, failures),
);

extern "C" {
    fn klet_test_irq_migration_registers();
}

/// Runs a three-vCPU fixture before any upper-kernel scheduler is installed.
pub(crate) fn run(mode: ProbeMode) -> ! {
    assert_eq!(cpu::num_cpus(), 3);
    CORRUPT_FLAGS.store(
        matches!(mode, ProbeMode::CorruptSavedFlags),
        Ordering::Relaxed,
    );
    let target = TaskOptions::new(|| {
        assert_eq!(CpuId::current_racy(), CpuId::new(0));
        // SAFETY: the probe preserves the ABI and uses only this task's stack
        // and static atomic fields. The return hook eventually releases its loop.
        unsafe { klet_test_irq_migration_registers() };
        assert_eq!(CpuId::current_racy(), CpuId::new(1));
        let failures = PROBE.failures.load(Ordering::Acquire);
        if failures != 0 {
            crate::early_println!("IRQ-MIGRATE FAIL registers code={}", failures);
            crate::console::write_bytes(b"KLET-WORKLOAD-EXIT 1\n");
            power::poweroff(ExitCode::Failure);
        }
        assert!(REPLACEMENT_IRQS.load(Ordering::Acquire) >= 2);
        crate::early_println!("IRQ-MIGRATE PASS cpu=1 gprs=14 sp=restored flags=restored");
        crate::console::write_bytes(b"KLET-WORKLOAD-EXIT 0\n");
        power::poweroff(ExitCode::Success);
    })
    .spawn()
    .unwrap();
    TARGET.call_once(|| target.clone());
    TaskOptions::new(move || {
        assert_eq!(CpuId::current_racy(), CpuId::new(1));
        while WAKE.get().is_none()
            || target.schedule_info().cpu.get().is_some()
            || target.switched_to_cpu.load(Ordering::Acquire)
            || REPLACEMENT_IRQS.load(Ordering::Acquire) < 2
        {
            core::hint::spin_loop();
        }
        // Four initial spawns used selections 0, 1, 2, 0. The next wake picks CPU 1.
        crate::early_println!(
            "IRQ-MIGRATE WAKE cpu=1 dequeued=true running=false replacement_irqs={}",
            REPLACEMENT_IRQS.load(Ordering::Acquire)
        );
        assert!(WAKE.get().unwrap().wake_up());
        loop {
            Task::yield_now();
        }
    })
    .spawn()
    .unwrap();
    TaskOptions::new(|| {
        assert_eq!(CpuId::current_racy(), CpuId::new(2));
        let deadline = crate::arch::read_tsc_ordered() + crate::arch::tsc_freq() * 2;
        while crate::arch::read_tsc_ordered() < deadline {
            core::hint::spin_loop();
        }
        crate::early_println!(
            "IRQ-MIGRATE FAIL watchdog replacement_irqs={}",
            REPLACEMENT_IRQS.load(Ordering::Acquire)
        );
        crate::console::write_bytes(b"KLET-WORKLOAD-EXIT 1\n");
        power::poweroff(ExitCode::Failure);
    })
    .spawn()
    .unwrap();
    let replacement = TaskOptions::new(|| {
        assert_eq!(CpuId::current_racy(), CpuId::new(0));
        while PROBE.done.load(Ordering::Acquire) == 0 {
            // Do not strand A if an early request picked this task before A armed.
            if TARGET.get().unwrap().schedule_info().cpu.get() == Some(CpuId::new(0)) {
                Task::yield_now();
            }
            core::hint::spin_loop();
        }
        loop {
            core::hint::spin_loop();
        }
    })
    .spawn()
    .unwrap();
    REPLACEMENT.call_once(|| replacement);
    ENABLED.store(true, Ordering::Release);
    crate::boot::smp::register_ap_entry(|| {});
    super::scheduler::vcpu_idle_loop()
}

fn assert_on_task_irq_stack(task: &Task) {
    let sp: usize;
    // SAFETY: reading SP has no side effects.
    unsafe { asm!("mov {}, rsp", out(reg) sp, options(nostack, nomem, preserves_flags)) };
    assert!(sp >= task.irq_stack.base_vaddr() && sp < task.irq_stack.end_vaddr());
}

/// Injects one blocking handoff after real IRQ handling, before its IRET frame returns.
pub(crate) fn on_irq_return() {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    let Some(current) = Task::current() else {
        return;
    };
    if core::ptr::eq(&*current, REPLACEMENT.get().unwrap().as_ref()) {
        assert_eq!(CpuId::current_racy(), CpuId::new(0));
        assert_on_task_irq_stack(&current);
        if REPLACEMENT_IRQS.fetch_add(1, Ordering::AcqRel) == 0 {
            crate::early_println!("IRQ-MIGRATE OTHER cpu=0 on_task_irq_stack=true");
        }
        return;
    }
    if !core::ptr::eq(&*current, TARGET.get().unwrap().as_ref())
        || PROBE.armed.load(Ordering::Acquire) == 0
        || PARKED_ONCE.swap(true, Ordering::AcqRel)
    {
        return;
    }
    assert_eq!(CpuId::current_racy(), CpuId::new(0));
    assert_on_task_irq_stack(&current);
    // Count only replacement entries while this frame will be suspended.
    REPLACEMENT_IRQS.store(0, Ordering::Release);
    let (waiter, waker) = Waiter::new_pair();
    WAKE.call_once(|| waker);
    crate::early_println!("IRQ-MIGRATE PARK cpu=0 on_task_irq_stack=true");
    waiter.wait();
    assert_eq!(CpuId::current_racy(), CpuId::new(1));
    assert_on_task_irq_stack(&current);
    crate::early_println!("IRQ-MIGRATE RESUME cpu=1 on_task_irq_stack=true");
    if CORRUPT_FLAGS.load(Ordering::Relaxed) {
        // ABI 65549 places IP, CS, RFLAGS, SP, SS at the top of this stack.
        let flags = (current.irq_stack.end_vaddr() - 3 * size_of::<u64>()) as *mut u64;
        // SAFETY: this task owns the live frame and its mapped IRQ stack.
        // SP is still on that stack, so host redirection cannot overwrite it.
        // The frame is above the stub's saved registers and this Rust call's
        // locals. Toggle only CF; the same IRET remains valid and must fail
        // the assembly probe after it restores the deliberately damaged flags.
        unsafe { flags.write_volatile(flags.read_volatile() ^ CARRY_FLAG) };
        crate::early_println!("IRQ-MIGRATE INJECT cpu=1 saved_cf=toggled");
    }
    PROBE.done.store(1, Ordering::Release);
}
