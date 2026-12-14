// SPDX-License-Identifier: MPL-2.0

use ostd::{
    arch::cpu::context::UserContext,
    irq::DisabledLocalIrqGuard,
    mm::VmIo,
    sync::Waiter,
    task::{Task, TaskOptions},
    user::{ReturnReason, UserContextApi, UserMode, UserModeHooks},
};

use super::Thread;
use crate::{
    context::current_userspace,
    cpu::LinuxAbi,
    prelude::*,
    process::{
        posix_thread::{AsPosixThread, FIRST_POSIX_TID, ThreadLocal, ptrace::SyscallStopResult},
        signal::{
            HandlePendingSignal, PauseReason, handle_pending_signal,
            handle_pending_signal_after_syscall,
        },
    },
    syscall::handle_syscall,
    thread::{AsThread, exception::handle_exception},
    vm::vmar::is_userspace_vaddr,
};

/// create new task with userspace and parent process
#[cfg_attr(
    feature = "kernelet",
    expect(
        clippy::boxed_local,
        reason = "The shared constructor accepts a boxed native context; Kernelet transfers its snapshot."
    )
)]
pub(crate) fn create_new_user_task(
    user_ctx: Box<UserContext>,
    thread_ref: Arc<Thread>,
    thread_local: ThreadLocal,
) -> Task {
    #[cfg(feature = "kernelet")]
    let user_ctx = user_ctx.snapshot();

    let user_task_entry_fn = move |user_ctx: UserContext| {
        let current_task = Task::current().unwrap();
        let current_thread = current_task.as_thread().unwrap();
        let current_posix_thread = current_thread.as_posix_thread().unwrap();
        let current_thread_local = current_task.as_thread_local().unwrap();
        let current_process = current_posix_thread.process();

        #[cfg(feature = "kernelet")]
        let user_mode = UserMode::new(user_ctx);
        #[cfg(not(feature = "kernelet"))]
        let mut user_mode = UserMode::new(user_ctx);
        debug!(
            "task entry: rip = {:#x}, rsp = {:#x}, rax = {:#x}",
            user_mode.context().instruction_pointer(),
            user_mode.context().stack_pointer(),
            user_mode.context().syscall_ret(),
        );

        // The `clone` syscall may require the child process to write its thread TID to the
        // specified address. Make sure that the store operation completes before we return control
        // to user space in the child process.
        let child_tid_ptr = current_thread_local.set_child_tid().get();
        if is_userspace_vaddr(child_tid_ptr) {
            // At this point, we can do almost nothing if the address is not valid and the store
            // operation fails. So we ignore the error here.
            let _ = current_userspace!().write_val(child_tid_ptr, &current_posix_thread.tid());
        }

        let ctx = Context {
            process: current_process,
            thread_local: current_thread_local,
            posix_thread: current_posix_thread,
            thread: current_thread.as_ref(),
            task: &current_task,
        };

        // The startup method is only executed when the first user thread starts up.
        if ctx.posix_thread.tid() == FIRST_POSIX_TID {
            crate::init::on_first_process_startup(&ctx);
        }

        #[cfg(feature = "kernelet")]
        let _ = user_mode.run(&ctx);

        #[cfg(not(feature = "kernelet"))]
        while !current_thread.is_exited() {
            let reason = user_mode.execute(&ctx);
            if !handle_user_event(&ctx, user_mode.context_mut(), reason) {
                break;
            }
        }
    };

    #[cfg(not(feature = "kernelet"))]
    let user_task_fn = move || user_task_entry_fn(*user_ctx);
    #[cfg(feature = "kernelet")]
    let user_task_fn = move || user_task_entry_fn(UserContext::from_snapshot(user_ctx));

    TaskOptions::new(move || {
        // TODO: If a kernel "oops" is caught, we should kill the entire
        // process rather than just ending the thread.
        let _ = super::oops::catch_panics_as_oops(user_task_fn);
    })
    .data(thread_ref)
    .local_data(thread_local)
    .build()
    .expect("spawn task failed")
}

impl UserModeHooks for Context<'_> {
    // vOSTD invokes this hook on return from a virtual interrupt that interrupted userspace.
    #[cfg(feature = "kernelet")]
    fn on_user_interrupt(&self) {
        // A guest-user tick may wake a signal worker on this CPU. CpuSync's
        // schedule hooks preserve the interrupted thread's registers across the switch.
        ostd::task::scheduler::might_preempt();
    }

    fn has_kernel_event(&self) -> bool {
        self.has_pending()
    }

    fn pre_user_run(&self, guard: &DisabledLocalIrqGuard) {
        self.thread_local
            .supp_user_context()
            .before_user_exec(guard);
    }
}

/// Handles the syscall number and result across optional ptrace stops.
#[inline]
fn handle_user_syscall(ctx: &Context, user_ctx: &mut UserContext) -> Option<bool> {
    let number = user_ctx.syscall_num();
    ctx.thread_local
        .set_orig_syscall_ret(Some(user_ctx.syscall_ret()));
    let entry = ctx.posix_thread.ptrace_may_stop_on_syscall(ctx, user_ctx);
    if matches!(entry, SyscallStopResult::Interrupted) {
        return None;
    }
    let number = if matches!(entry, SyscallStopResult::NotStopped) {
        Some(number)
    } else {
        user_ctx.syscall_num_after_ptrace(ctx.thread_local.orig_syscall_ret())
    };
    let restart = number.and_then(|number| handle_syscall(ctx, user_ctx, number as u64));
    let exit = ctx.posix_thread.ptrace_may_stop_on_syscall(ctx, user_ctx);
    if matches!(exit, SyscallStopResult::NotStopped) {
        restart
    } else {
        None
    }
}

#[cfg(feature = "kernelet")]
impl ostd::user::UserModeEventHooks for Context<'_> {
    #[inline]
    fn handle_event(&self, reason: ReturnReason, user_ctx: &mut UserContext) -> bool {
        super::oops::catch_user_event(|| handle_user_event(self, user_ctx, reason)).unwrap_or(false)
    }

    #[inline(always)]
    fn handle_syscall(&self, user_ctx: &mut UserContext) -> bool {
        super::oops::catch_user_event(|| {
            let restart = handle_user_syscall(self, user_ctx);
            finish_user_event(self, user_ctx, restart)
        })
        .unwrap_or(false)
    }
}

#[inline]
fn handle_user_event(ctx: &Context, user_ctx: &mut UserContext, reason: ReturnReason) -> bool {
    let mut restart = None;
    match reason {
        ReturnReason::UserException => {
            ctx.thread_local.set_orig_syscall_ret(None);
            let exception = user_ctx.take_exception().unwrap();
            handle_exception(ctx, user_ctx, exception);
        }
        ReturnReason::UserSyscall => restart = handle_user_syscall(ctx, user_ctx),
        ReturnReason::KernelEvent => ctx.thread_local.set_orig_syscall_ret(None),
    }
    finish_user_event(ctx, user_ctx, restart)
}

#[inline]
fn finish_user_event(ctx: &Context, user_ctx: &mut UserContext, restart: Option<bool>) -> bool {
    if ctx.thread.is_exited() {
        return false;
    }
    handle_pending_signal_after_syscall(user_ctx, ctx, restart);
    if ctx.process.is_stopped() {
        handle_stopped_process(user_ctx, ctx);
    }
    !ctx.thread.is_exited()
}

#[cold]
#[inline(never)]
fn handle_stopped_process(user_ctx: &mut UserContext, ctx: &Context) {
    let (waiter, _) = Waiter::new_pair();
    while !ctx.thread.is_exited() && ctx.process.is_stopped() {
        let _ = waiter.pause_until_by(
            || (!ctx.process.is_stopped()).then_some(()),
            PauseReason::StopBySignal,
        );
        handle_pending_signal(user_ctx, ctx);
    }
}
