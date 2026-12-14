// SPDX-License-Identifier: MPL-2.0

//! Task scheduling.
//!
//! Ported from real OSTD's `task/scheduler/mod.rs` at `ab9a4cfdc`. The traits,
//! their method signatures, the four scheduling events and the contract between
//! OSTD and an injected scheduler are unchanged, so a kernel proper's scheduler
//! compiles against either. The differences, all in the parts OSTD does not show
//! its client:
//!
//! - **Cross-CPU preemption** is a KICK virtual interrupt through the endovisor's
//!   `vcpu_kick` service instead of an inter-processor call, because a virtual
//!   CPU is a host task and may not be on a processor at all.
//! - **Idling.** Real OSTD spins in `reschedule`'s retry loop until a task turns
//!   up, and expects the kernel proper to have injected a per-CPU idle task. A
//!   virtual CPU must not spin: it would burn the sandbox's share of a real
//!   processor for nothing. An empty queue switches to a private idle task,
//!   which calls `vcpu_idle` until work arrives. This releases the blocked
//!   task's running ownership so another vCPU can resume it.
//!
//! Kernel interrupts update accounting and scheduling requests, then may switch
//! at the return boundary after handler scopes end. One IRQ-protected transaction
//! covers request revalidation, runqueue selection and task-context transfer.
//!
//! # Scheduler injection
//!
//! To avoid code bloat and offer flexibility, OSTD does not include a
//! one-size-fits-all task scheduler. Instead the client kernel implements the
//! [`Scheduler`] trait in safe Rust and registers it with [`inject_scheduler`],
//! as early as possible during initialization, before any [`Task`]-related API is
//! used.
//!
//! # Safety impact
//!
//! While OSTD delegates scheduling decisions to the injected scheduler, it
//! enforces one invariant itself: a task must not be scheduled to run on more
//! than one CPU at a time. See [`super::processor::switch_to_task`].

mod fifo_scheduler;
#[cfg(feature = "cpu-local-test")]
pub(crate) mod idle_test;
pub mod info;

use crate::{
    cpu::{self, CpuId, PinCurrentCpu},
    prelude::*,
    task::{self, preempt::cpu_local, processor, Task, TaskOptions},
    timer,
    util::id_set::Id,
    utils::Once,
};

/// Private task contexts used when an injected scheduler has no runnable task.
/// They never enter its queues and each remains on its original vCPU.
static IDLE_TASKS: Once<Box<[Arc<Task>]>> = Once::new();

/// Allocates idle contexts before the upper kernel can exhaust the stack pool.
pub(crate) fn init_idle_tasks() {
    IDLE_TASKS.call_once(|| {
        (0..cpu::num_cpus())
            .map(|_| {
                let task = TaskOptions::new(|| vcpu_idle_loop())
                    .build()
                    .expect("cannot allocate vCPU idle stack");
                // The idle context runs only through the scheduler's fallback,
                // never by submitting it through Task::start.
                task.started
                    .store(true, core::sync::atomic::Ordering::Relaxed);
                Arc::new(task)
            })
            .collect()
    });
}

/// Injects a scheduler that accepts a plain task for its RCU callback worker.
///
/// Schedulers requiring task metadata must use [`inject_scheduler_with_rcu_factory`].
///
/// # Panics
///
/// Panics if a scheduler has already been injected, either explicitly or
/// implicitly via the lazy default FIFO scheduler.
pub fn inject_scheduler(scheduler: &'static dyn Scheduler<Task>) {
    install_scheduler(scheduler);
    let worker = crate::sync::rcu_worker::take_default();
    crate::sync::rcu_worker::install(worker);
}

/// Installs a scheduler with a factory for its RCU callback worker.
///
/// Call during initialization, before starting APs or submitting ordinary tasks.
/// The factory must build an unstarted task that runs the supplied entry and
/// carries any metadata required by this scheduler. Callbacks may block, so
/// the task must participate in normal enqueue, park and wake operations.
///
/// # Panics
///
/// Panics if a scheduler was already installed or the caller holds a guard.
pub fn inject_scheduler_with_rcu_factory(
    scheduler: &'static dyn Scheduler<Task>,
    create_task_fn: fn(fn() -> !) -> Arc<Task>,
) {
    super::atomic_mode::assert_quiescent();
    let worker = create_task_fn(crate::sync::rcu_worker::run);
    install_scheduler(scheduler);
    crate::sync::rcu_worker::install(worker);
}

fn install_scheduler(scheduler: &'static dyn Scheduler<Task>) {
    let mut is_new = false;
    SCHEDULER.call_once(|| {
        is_new = true;
        scheduler
    });
    assert!(is_new, "a scheduler has already been initialized");
}

/// Enables preemptive scheduling on the current CPU.
///
/// Should be called once on every CPU during initialization, after
/// [`inject_scheduler`].
pub fn enable_preemption_on_cpu() {
    timer::register_callback_on_cpu(|| {
        scheduler_singleton().mut_local_rq_with(&mut |local_rq| {
            let should_pick_next = local_rq.update_current(UpdateFlags::Tick);
            if should_pick_next {
                cpu_local::set_need_preempt();
            }
        })
    });
}

/// The global scheduler singleton.
static SCHEDULER: Once<&'static dyn Scheduler<Task>> = Once::new();

/// Returns the global scheduler, falling back to a default FIFO scheduler.
fn scheduler_singleton() -> &'static dyn Scheduler<Task> {
    let mut is_new = false;
    let scheduler = *SCHEDULER.call_once(|| {
        is_new = true;
        fifo_scheduler::new_instance()
    });
    if is_new {
        let worker = crate::sync::rcu_worker::take_default();
        crate::sync::rcu_worker::install(worker);
    }
    scheduler
}

/// An SMP-aware task scheduler.
pub trait Scheduler<T = Task>: Sync + Send {
    /// Enqueues a runnable task.
    ///
    /// The newly-enqueued task may have a higher priority than the currently
    /// running one on a CPU and thus should preempt the latter. In that case this
    /// method returns the ID of that CPU.
    fn enqueue(&self, runnable: Arc<T>, flags: EnqueueFlags) -> Option<CpuId>;

    /// Gets an immutable access to the local runqueue of the current CPU.
    fn local_rq_with(&self, visit_fn: &mut dyn FnMut(&dyn LocalRunQueue<T>));

    /// Gets a mutable access to the local runqueue of the current CPU.
    fn mut_local_rq_with(&self, visit_fn: &mut dyn FnMut(&mut dyn LocalRunQueue<T>));
}

/// A per-CPU, local runqueue.
///
/// A local runqueue is consulted by OSTD in response to one of four scheduling
/// events: **yielding**, **sleeping**, **ticking** and **exiting**. The general
/// workflow is: take exclusive access with [`Scheduler::mut_local_rq_with`], call
/// [`LocalRunQueue::update_current`], call [`LocalRunQueue::dequeue_current`] if
/// the task is about to sleep or exit, and call [`LocalRunQueue::pick_next`] if
/// `update_current` returned true.
pub trait LocalRunQueue<T = Task> {
    /// Gets the current runnable task.
    fn current(&self) -> Option<&Arc<T>>;

    /// Updates the current runnable task's scheduling statistics and potentially
    /// its position in the runqueue.
    ///
    /// The return value indicates whether `pick_next` should follow.
    #[must_use]
    fn update_current(&mut self, flags: UpdateFlags) -> bool;

    /// Picks the next runnable task.
    ///
    /// # Panics
    ///
    /// Only invoked by OSTD after `update_current` returned true; an implementer
    /// is free to panic if that contract is broken.
    fn pick_next(&mut self) -> &Arc<T> {
        self.try_pick_next().unwrap()
    }

    /// Tries to pick the next runnable task.
    fn try_pick_next(&mut self) -> Option<&Arc<T>>;

    /// Removes the current runnable task from the runqueue and returns it.
    fn dequeue_current(&mut self) -> Option<Arc<T>>;
}

/// Possible triggers of an `enqueue` action.
#[derive(Clone, Copy, PartialEq)]
pub enum EnqueueFlags {
    /// Spawn a new task.
    Spawn,
    /// Wake a sleeping task.
    Wake,
}

/// Possible triggers of an `update_current` action.
#[derive(Clone, Copy, PartialEq)]
pub enum UpdateFlags {
    /// Timer interrupt.
    Tick,
    /// Task waiting.
    Wait,
    /// Task yielding.
    Yield,
    /// Task exiting.
    Exit,
}

/// Consumes pending events before making a scheduling decision.
fn prepare_decision() -> bool {
    crate::vcpu::deliver_pending_no_switch();
    // Clear before inspecting the runqueue. A later request remains visible
    // to the next scheduling point and to the host's idle-entry check.
    let requested = cpu_local::need_preempt();
    cpu_local::clear_need_preempt();
    requested
}

/// Reschedules at an explicit point or interrupt return when a request is pending.
///
/// A call from an IRQ-masked or guarded context cannot switch tasks. Kernel
/// interrupt return invokes this after its handlers finish; guard drop does not.
#[track_caller]
pub fn might_preempt() {
    if !cpu_local::should_preempt() {
        return;
    }
    // Bootstrap initialization must reach its explicit first scheduling point.
    if processor::current_task().is_none() {
        return;
    }
    reschedule(RescheduleMode::IfRequested, |local_rq| {
        if let Some(next_task) = local_rq.try_pick_next() {
            ReschedAction::SwitchTo(next_task.clone())
        } else {
            ReschedAction::DoNothing
        }
    })
}

/// Blocks the current task unless `has_unparked_fn()` returns `true`.
#[track_caller]
pub(crate) fn park_current<F>(has_unparked_fn: F)
where
    F: Fn() -> bool,
{
    reschedule(
        RescheduleMode::Unconditional,
        |local_rq: &mut dyn LocalRunQueue| {
            if has_unparked_fn() {
                return ReschedAction::DoNothing;
            }
            let should_pick_next = local_rq.update_current(UpdateFlags::Wait);
            let current = local_rq
                .dequeue_current()
                .expect("cannot park without a runqueue current task");
            if !should_pick_next {
                return ReschedAction::Idle;
            }
            let next_task = local_rq.pick_next();
            if Arc::ptr_eq(&current, next_task) {
                return ReschedAction::DoNothing;
            }
            ReschedAction::SwitchTo(next_task.clone())
        },
    );
}

/// Unblocks a target task.
pub(crate) fn unpark_target(runnable: Arc<Task>) {
    let preempt_cpu = scheduler_singleton().enqueue(runnable, EnqueueFlags::Wake);
    if let Some(preempt_cpu_id) = preempt_cpu {
        set_need_preempt(preempt_cpu_id);
    }
}

/// Enqueues a newly built task.
#[track_caller]
pub(super) fn run_new_task(runnable: Arc<Task>) {
    let preempt_cpu = scheduler_singleton().enqueue(runnable, EnqueueFlags::Spawn);
    if let Some(preempt_cpu_id) = preempt_cpu {
        set_need_preempt(preempt_cpu_id);
    }

    might_preempt();
}

/// Where real OSTD would send a reschedule inter-processor call.
fn set_need_preempt(cpu_id: CpuId) {
    let preempt_guard = task::disable_preempt();

    if preempt_guard.current_cpu() == cpu_id {
        cpu_local::set_need_preempt();
    } else {
        // The endovisor raises a KICK on that vCPU, wakes its carrier if it is
        // asleep in `vcpu_idle`, and flags it if it is in user mode. The KICK
        // handler on the other side does `set_need_preempt` there, which is
        // exactly what the IPI callback does on bare metal.
        crate::vcpu::kick(cpu_id.into());
    }
}

/// Dequeues the current task from its runqueue, because it is exiting.
#[track_caller]
pub(super) fn exit_current() -> ! {
    reschedule(
        RescheduleMode::Unconditional,
        |local_rq: &mut dyn LocalRunQueue| {
            let should_pick_next = local_rq.update_current(UpdateFlags::Exit);
            let _current = local_rq.dequeue_current();
            if should_pick_next {
                ReschedAction::SwitchTo(local_rq.pick_next().clone())
            } else {
                ReschedAction::Idle
            }
        },
    );

    unreachable!()
}

/// Yields execution.
#[track_caller]
pub(super) fn yield_now() {
    reschedule(RescheduleMode::Unconditional, |local_rq| {
        let should_pick_next = local_rq.update_current(UpdateFlags::Yield);
        let next_task_opt = should_pick_next.then(|| local_rq.pick_next());
        if let Some(next_task) = next_task_opt {
            ReschedAction::SwitchTo(next_task.clone())
        } else {
            ReschedAction::DoNothing
        }
    })
}

/// Runs in a bootstrap context or the private idle task until work arrives.
///
/// Real OSTD expects the kernel proper to spawn an idle task per CPU and return
/// from its entry point. A vCPU carrier has to have something to run before that
/// happens, and it must not spin, so it sleeps in the host. Bootstrap uses its
/// original stack until the first switch. Later empty-queue entries use a
/// private task, allowing the blocked task to resume on any permitted vCPU.
pub(crate) fn vcpu_idle_loop() -> ! {
    loop {
        #[cfg(feature = "cpu-local-test")]
        idle_test::before_idle_report();
        report_quiescence();
        let irq_guard = crate::irq::disable_local();
        let mut next = None;
        prepare_decision();
        scheduler_singleton().mut_local_rq_with(&mut |rq| {
            next = rq.try_pick_next().cloned();
        });
        match next {
            Some(task) => processor::switch_to_task(task, irq_guard),
            None => {
                drop(irq_guard);
                crate::vcpu::idle(0);
            }
        }
    }
}

/// Whether a scheduling decision requires an outstanding request.
enum RescheduleMode {
    IfRequested,
    Unconditional,
}

/// Acts on the scheduling decision made by a caller-given closure.
#[track_caller]
fn reschedule<F>(mode: RescheduleMode, mut decide_fn: F)
where
    F: FnMut(&mut dyn LocalRunQueue) -> ReschedAction,
{
    // Reporting may start the callback worker and schedule. Do this before
    // the decision closure can dequeue the executing task.
    report_quiescence();
    let irq_guard = crate::irq::disable_local();
    let requested = prepare_decision();
    // An intervening interrupt or worker start may have consumed the request.
    // Revalidate inside the same transaction that selects the next task.
    if matches!(mode, RescheduleMode::IfRequested) && !requested {
        return;
    }
    let mut action = ReschedAction::DoNothing;
    scheduler_singleton().mut_local_rq_with(&mut |rq| {
        action = decide_fn(rq);
    });

    match action {
        ReschedAction::DoNothing => (),
        ReschedAction::Idle => {
            // The blocked task must actually leave its stack and release
            // running ownership before another vCPU can wake and run it.
            let idle_task = IDLE_TASKS.get().unwrap()[irq_guard.current_cpu().as_usize()].clone();
            processor::switch_to_task(idle_task, irq_guard);
        }
        ReschedAction::SwitchTo(next_task) => {
            // No interrupt can change the runqueue decision before its
            // context switch; the new task releases this same guard.
            processor::switch_to_task(next_task, irq_guard);
        }
    }
}

/// Reports quiescence before any runqueue decision changes the executing task.
///
/// Completed RCU batches are handed to a schedulable worker before the
/// transaction. Starting that worker may itself schedule; no runqueue
/// decision has yet removed this task.
fn report_quiescence() {
    super::atomic_mode::assert_quiescent();
    // SAFETY: No caller-owned preemption or IRQ guard (hence no RCU reader)
    // survives the check. Completed batches are transferred after monitor unlock.
    unsafe { crate::sync::finish_grace_period() };
    super::atomic_mode::assert_quiescent();
}

/// Possible actions of a rescheduling.
enum ReschedAction {
    /// Keep running the current task and do nothing.
    DoNothing,
    /// Switch to the private idle context until a task becomes runnable.
    Idle,
    /// Switch to the target task.
    SwitchTo(Arc<Task>),
}
