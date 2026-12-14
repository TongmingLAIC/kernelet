// SPDX-License-Identifier: MPL-2.0

//! User mode: real OSTD's `UserMode`, its hooks and the reasons it returns.
//! [`UserMode::execute`] uses the `user_run` service to suspend its caller
//! until a syscall, exception, or virtual interrupt returns control.
//! [`UserMode::run`] retains its root continuation and handles these events
//! through registered callbacks, resuming the root only when the loop ends.
//! Both enter the address space activated by their virtual CPU
//! (see [`crate::arch::cpu::context`]).

use alloc::boxed::Box;
use core::{arch::global_asm, cell::UnsafeCell, sync::atomic::Ordering};

use crate::{abi, arch::cpu::context::UserContext, irq::DisabledLocalIrqGuard, task::Task};

/// The internal interface that every CPU architecture-specific [`UserContext`]
/// implements.
pub(crate) trait UserContextApiInternal {
    /// Starts executing in the user mode.
    fn execute<T: UserModeHooks>(&mut self, hooks: &T) -> ReturnReason;
}

/// The common interface that every CPU architecture-specific [`UserContext`]
/// implements.
pub trait UserContextApi {
    /// Sets the instruction pointer.
    fn set_instruction_pointer(&mut self, ip: usize);

    /// Gets the instruction pointer.
    fn instruction_pointer(&self) -> usize;

    /// Sets the stack pointer.
    fn set_stack_pointer(&mut self, sp: usize);

    /// Gets the stack pointer.
    fn stack_pointer(&self) -> usize;
}

/// Code execution in the user mode.
pub struct UserMode {
    context: UserContext,
}

impl UserMode {
    /// Creates a new `UserMode`.
    pub fn new(context: UserContext) -> Self {
        Self { context }
    }

    /// Starts executing in the user mode.
    #[track_caller]
    pub fn execute<T: UserModeHooks>(&mut self, hooks: &T) -> ReturnReason {
        self.context.execute(hooks)
    }

    /// Handles user events directly until the hooks finish this task's loop.
    ///
    /// The root call remains suspended, retaining `hooks` and its owning stack.
    /// Ordinary callbacks use a separate area below that continuation.
    /// Completion resumes this call and returns the final context for normal destruction.
    /// Hooks may sleep and the guest task may migrate.
    /// Recoverable panics must be caught by the hook before returning through its C entry boundary.
    ///
    /// # Panics
    ///
    /// Panics in bootstrap context or if this task already has an active loop.
    /// Neither `run` nor `execute` may be nested inside an active loop.
    pub fn run<T: UserModeEventHooks>(self, hooks: &T) -> Self {
        let state = Box::new(UnsafeCell::new(LoopState {
            descriptor: abi::UserLoop {
                context: core::ptr::null_mut(),
                root_sp: 0,
                event_sp: 0,
                syscall_entry: loop_entry::<T, { abi::KLET_RUN_SYSCALL }>,
                exception_entry: loop_entry::<T, { abi::KLET_RUN_EXCEPTION }>,
                kernel_event_entry: loop_entry::<T, { abi::KLET_RUN_KERNEL_EVENT }>,
            },
            mode: self,
            hooks,
        }));
        let registration = LoopRegistration::new(&state);
        let descriptor = state.get().cast::<abi::UserLoop>();
        let guard = prepare_loop_return(state.get());
        crate::task::atomic_mode::assert_user_entry();
        // Transfer this one guard to the first callback. No inner reference
        // into the UnsafeCell may cross the suspended root service call.
        core::mem::forget(guard);
        // SAFETY: registration pins state until the root continuation resumes.
        // Only raw pointers cross; callback/scheduler mutation stays in its cell.
        unsafe { (abi::svc().user_loop_enter)(descriptor) };
        drop(registration);
        (*state).into_inner().mode
    }

    /// Returns an immutable reference to the user-mode CPU context.
    pub fn context(&self) -> &UserContext {
        &self.context
    }

    /// Returns a mutable reference to the user-mode CPU context.
    pub fn context_mut(&mut self) -> &mut UserContext {
        &mut self.context
    }
}

/// A reason as to why the control of the CPU is returned from the user space to
/// the kernel.
#[derive(Debug, Eq, PartialEq)]
pub enum ReturnReason {
    /// A system call is issued by the user space.
    UserSyscall,
    /// A CPU exception is triggered by the user space.
    UserException,
    /// A kernel event is pending.
    KernelEvent,
}

/// Hooks that will be called during [`UserMode::execute`].
pub trait UserModeHooks {
    /// Installs thread-local CPU state immediately before entering userspace.
    fn pre_user_run(&self, _guard: &crate::irq::DisabledLocalIrqGuard) {}

    /// Runs after a user interrupt has been accounted and interrupts are unmasked.
    /// A kernel that saves per-thread registers on switch can schedule here.
    fn on_user_interrupt(&self) {}

    /// Checks whether a kernel event is pending.
    fn has_kernel_event(&self) -> bool {
        false
    }
}

/// Kernel event handling for a retained user-loop root.
pub trait UserModeEventHooks: UserModeHooks {
    /// Handles an event and returns whether user execution should continue.
    /// The callback runs with ordinary virtual interrupts enabled.
    /// It may block and migrate; it must finish local borrows before returning.
    /// `false` resumes the root continuation instead of entering userspace again.
    fn handle_event(&self, reason: ReturnReason, context: &mut UserContext) -> bool;

    /// Handles the ordinary syscall entry without a runtime event discriminator.
    fn handle_syscall(&self, context: &mut UserContext) -> bool {
        self.handle_event(ReturnReason::UserSyscall, context)
    }
}

#[repr(C)]
struct LoopState<'a, T> {
    descriptor: abi::UserLoop,
    mode: UserMode,
    hooks: &'a T,
}

// This shared reference covers the UnsafeCell shell, not any mutable interior.
// It pins the box and clears publication before unwinding or freeing state.
struct LoopRegistration<'a, 'h, T> {
    state: &'a UnsafeCell<LoopState<'h, T>>,
}

impl<'a, 'h, T> LoopRegistration<'a, 'h, T> {
    fn new(state: &'a UnsafeCell<LoopState<'h, T>>) -> Self {
        let guard = crate::irq::disable_local();
        let task = Task::current().expect("user loop outside task context");
        assert_eq!(
            task.user_loop.load(Ordering::Relaxed),
            0,
            "nested user loop"
        );
        task.user_loop
            .store(state.get() as usize, Ordering::Relaxed);
        publish_current_loop(&guard);
        Self { state }
    }
}

impl<T> Drop for LoopRegistration<'_, '_, T> {
    fn drop(&mut self) {
        clear_current_loop(self.state.get().cast());
    }
}

/// Publishes only the running task's descriptor within the IRQ transaction.
pub(crate) fn publish_current_loop(_guard: &DisabledLocalIrqGuard) {
    let pointer = Task::current()
        .map(|task| task.user_loop.load(Ordering::Relaxed))
        .unwrap_or(0);
    // SAFETY: IRQ exclusion prevents changing guest task ownership. The stable
    // carrier backing survives Linux scheduling during this single-word write.
    unsafe { crate::vcpu::vrec().user_loop.get().write(pointer) };
}

fn clear_current_loop(descriptor: *mut abi::UserLoop) {
    let guard = crate::irq::disable_local();
    if let Some(task) = Task::current() {
        if task.user_loop.load(Ordering::Relaxed) == descriptor as usize {
            task.user_loop.store(0, Ordering::Relaxed);
            publish_current_loop(&guard);
        }
    }
}

#[inline(always)]
fn prepare_loop_return<T: UserModeEventHooks>(
    state: *mut LoopState<'_, T>,
) -> DisabledLocalIrqGuard {
    let guard = crate::irq::disable_local();
    // SAFETY: only this running logical task accesses state; its registration
    // keeps the cell pinned. No interior reference survives this function.
    unsafe {
        let hooks = (*state).hooks;
        hooks.pre_user_run(&guard);
        (*state).descriptor.context = (*state).mode.context.prepare_for_user(&guard);
    }
    // Registration and every guest switch publish the same stable descriptor.
    // The handler may migrate, but scheduling republishes it before resuming.
    guard
}

/// Handles one event on the registered task's callback stack.
///
/// # Safety
///
/// `descriptor` must be the first field of a live `LoopState<T>` registered by
/// the current task, whose root continuation remains suspended.
/// Only one callback may execute for this descriptor at a time.
/// The host must use the separate callback stack below that root and transfer
/// exactly one forgotten user-entry IRQ guard on the current vCPU.
unsafe extern "C" fn loop_entry<T: UserModeEventHooks, const EVENT: u64>(
    descriptor: *mut abi::UserLoop,
    reason: u64,
) -> ! {
    let state = descriptor.cast::<LoopState<'_, T>>();
    if EVENT == abi::KLET_RUN_SYSCALL {
        // SAFETY: the descriptor owns the same sole guard as other entries.
        // This exact-depth handoff need not perform the generic nested drop.
        unsafe { crate::irq::consume_user_loop_guard() };
    } else {
        // SAFETY: the host may enter only the registered descriptor after its
        // previous return transferred exactly one user-entry IRQ guard.
        let guard = unsafe { DisabledLocalIrqGuard::from_user_loop() };
        if EVENT == abi::KLET_RUN_EXCEPTION {
            // SAFETY: this entry owns the task's pinned cell and captured metadata.
            unsafe { (*state).mode.context.capture_exception() };
        } else if EVENT == abi::KLET_RUN_KERNEL_EVENT {
            let privilege = if reason == abi::KLET_RUN_USER_EVENT {
                crate::cpu::PrivilegeLevel::User
            } else {
                crate::cpu::PrivilegeLevel::Kernel
            };
            crate::vcpu::deliver_no_switch(privilege);
        }
        drop(guard);
    }

    let keep_running = {
        // SAFETY: all references end in this scope, before either stack jump.
        // Hooks can block and migrate but belong to this same logical task.
        unsafe {
            let hooks = (*state).hooks;
            if EVENT == abi::KLET_RUN_KERNEL_EVENT {
                hooks.on_user_interrupt();
                if hooks.has_kernel_event() {
                    hooks.handle_event(ReturnReason::KernelEvent, &mut (*state).mode.context)
                } else {
                    true
                }
            } else {
                if EVENT == abi::KLET_RUN_SYSCALL {
                    hooks.handle_syscall(&mut (*state).mode.context)
                } else {
                    hooks.handle_event(ReturnReason::UserException, &mut (*state).mode.context)
                }
            }
        }
    };
    if !keep_running {
        // The root remains live until resumed; clear its published pointer
        // before normal destruction can release the descriptor allocation.
        // SAFETY: the current task's registration retains this initialized
        // descriptor allocation until the root continuation resumes.
        let root = unsafe { (*descriptor).root_sp };
        clear_current_loop(descriptor);
        // SAFETY: Host saved this task-owned root with the same six-register
        // layout used below. No Rust resource in this callback needs dropping.
        unsafe { klet_user_loop_resume_root(root) };
    }
    let guard = prepare_loop_return(state);
    crate::task::atomic_mode::assert_user_entry();
    core::mem::forget(guard);
    // SAFETY: the prepared descriptor owns the transferred guard; all inner
    // borrows ended before this nonreturning handoff to the current carrier.
    unsafe {
        core::arch::asm!(
            "lea r11, [rip + 2f]",
            "push r11",
            "jmp rax",
            "2:",
            "ud2",
            in("rax") abi::svc().user_loop_return,
            in("rdi") descriptor,
            options(noreturn),
        )
    }
}

global_asm!(
    ".pushsection .text.klet_user_loop_resume_root,\"ax\", @progbits",
    ".code64",
    "",
    ".global klet_user_loop_resume_root",
    ".type klet_user_loop_resume_root,@function",
    "klet_user_loop_resume_root:",
    "mov rsp, rdi",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
    ".size klet_user_loop_resume_root, .-klet_user_loop_resume_root",
    ".popsection",
);

extern "C" {
    fn klet_user_loop_resume_root(root: usize) -> !;
}

/// A struct that provides dummy (no-op) user mode hooks.
pub struct DummyUserHooks;

impl UserModeHooks for DummyUserHooks {}
