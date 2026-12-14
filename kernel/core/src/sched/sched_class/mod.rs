// SPDX-License-Identifier: MPL-2.0

//! Completely Fair Scheduler (CFS).

#![warn(unused)]

use alloc::{boxed::Box, sync::Arc};
use core::{fmt, ops::Bound, sync::atomic::Ordering};

use ostd::{
    arch::read_tsc as sched_clock,
    cpu::{CpuId, CpuSet, PinCurrentCpu, all_cpus},
    irq::disable_local,
    sync::{LocalIrqDisabled, SpinLock},
    task::{
        AtomicCpuId, Task,
        scheduler::{
            EnqueueFlags, LocalRunQueue, Scheduler, UpdateFlags, enable_preemption_on_cpu,
            info::CommonSchedInfo,
        },
    },
    util::id_set::Id,
};

use super::{
    nice::Nice,
    stats::{SchedulerStats, set_stats_from_scheduler},
};
use crate::thread::{AsThread, Thread};

mod policy;
mod time;

mod fair;
mod idle;
mod real_time;
mod stop;

use self::policy::{SchedPolicyKind, SchedPolicyState};
pub(crate) use self::{
    policy::{LinuxSchedPolicy, SchedPolicy},
    real_time::{RealTimePolicy, RealTimePriority},
};

type SchedEntity = (Arc<Task>, Arc<Thread>);

const IDLE_BALANCE_CPU_BUDGET: usize = 8;
const IDLE_BALANCE_BUSY_CHARGE_FACTOR: u64 = 2;

fn idle_balance_credit_limit_clocks() -> u64 {
    // Preserve locality through two base slices of transient idleness.
    time::base_slice_clocks().saturating_mul(2)
}

pub(crate) fn init() {
    let scheduler = Box::leak(Box::new(ClassScheduler::new()));

    // Inject the scheduler into the ostd for actual scheduling work.
    #[cfg(not(feature = "kernelet"))]
    ostd::task::scheduler::inject_scheduler(scheduler);
    #[cfg(feature = "kernelet")]
    ostd::task::scheduler::inject_scheduler_with_rcu_factory(scheduler, |entry_fn| {
        crate::thread::kernel_thread::ThreadOptions::new(move || entry_fn()).build()
    });

    // Set the scheduler into the system for statistics.
    // We set this after injecting the scheduler into ostd,
    // so that the loadavg statistics are updated after the scheduler is used.
    set_stats_from_scheduler(scheduler);
}

pub(crate) fn init_on_each_cpu() {
    enable_preemption_on_cpu();
}

/// Represents the middle layer between scheduling classes and generic scheduler
/// traits. It consists of all the sets of run queues for CPU cores. Other global
/// information may also be stored here.
pub(crate) struct ClassScheduler {
    /// The per-CPU runqueues.
    ///
    /// We use the `LocalIrqDisabled` marker for this spinlock to ensure local IRQs are always disabled,
    /// preventing potential deadlocks due to the fact that
    /// the runqueues may be accessed in both the task and interrupt context (L1 and L2).
    rqs: Box<[SpinLock<PerCpuClassRqSet, LocalIrqDisabled>]>,
    last_chosen_cpu: AtomicCpuId,
}

/// Represents the run queue for each CPU core. It stores a list of run queues for
/// scheduling classes in its corresponding CPU core. The current task of this CPU
/// core is also stored in this structure.
struct PerCpuClassRqSet {
    stop: stop::StopClassRq,
    real_time: real_time::RealTimeClassRq,
    fair: fair::FairClassRq,
    idle: idle::IdleClassRq,
    current: Option<(SchedEntity, CurrentRuntime)>,
    /// Idle time credit, reduced twice as fast by active execution.
    idle_balance_credit_clocks: u64,
    balance_accounted_at_clocks: u64,
    last_balance_cpu: CpuId,
    next_balance_at_clocks: u64,
    balance_interval_clocks: u64,
}

/// Stores the runtime information of the current task.
///
/// This is used to calculate the time slice of the current task.
///
/// This struct is independent of the current `Arc<Task>` instead encapsulating the
/// task, because the scheduling class implementations use `CurrentRuntime` and
/// `SchedAttr` only.
struct CurrentRuntime {
    start: u64,
    delta: u64,
    period_delta: u64,
}

impl CurrentRuntime {
    fn new() -> Self {
        CurrentRuntime {
            start: sched_clock(),
            delta: 0,
            period_delta: 0,
        }
    }

    fn update(&mut self) {
        let now = sched_clock();
        self.delta = now - core::mem::replace(&mut self.start, now);
        self.period_delta += self.delta;
    }
}

/// The run queue for scheduling classes (the main trait). Scheduling classes
/// should implement this trait to function as expected.
trait SchedClassRq: Send + fmt::Debug {
    /// Enqueues a task into the run queue.
    fn enqueue(&mut self, task: Arc<Task>, flags: Option<EnqueueFlags>);

    /// Returns the number of threads in the run queue.
    fn len(&self) -> usize;

    /// Checks if the run queue is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Picks the next task for running.
    fn pick_next(&mut self) -> Option<Arc<Task>>;

    /// Update the information of the current task.
    ///
    /// The return value of this method indicates whether there is another task
    /// **in this run queue** to replace the current one.
    fn update_current(&mut self, rt: &CurrentRuntime, attr: &SchedAttr, flags: UpdateFlags)
    -> bool;
}

/// The scheduling attribute for a thread.
///
/// This is used to store the scheduling policy and runtime parameters for each
/// scheduling class.
#[derive(Debug)]
pub(crate) struct SchedAttr {
    policy: SchedPolicyState,
    last_cpu: AtomicCpuId,
    real_time: real_time::RealTimeAttr,
    fair: fair::FairAttr,
}

impl SchedAttr {
    /// Constructs a new `SchedAttr` with the given scheduling policy.
    pub(crate) fn new(policy: SchedPolicy) -> Self {
        Self {
            policy: SchedPolicyState::new(policy),
            last_cpu: AtomicCpuId::default(),
            real_time: {
                let (prio, policy) = match policy {
                    SchedPolicy::RealTime { rt_prio, rt_policy } => (rt_prio.get(), rt_policy),
                    _ => (RealTimePriority::MAX.get(), Default::default()),
                };
                real_time::RealTimeAttr::new(prio, policy)
            },
            fair: fair::FairAttr::new(match policy {
                SchedPolicy::Fair(nice) => nice,
                _ => Nice::default(),
            }),
        }
    }

    /// Retrieves the current scheduling policy of the thread.
    pub(crate) fn policy(&self) -> SchedPolicy {
        self.policy.get()
    }

    fn policy_kind(&self) -> SchedPolicyKind {
        self.policy.kind()
    }

    /// Updates the scheduling policy of the thread.
    ///
    /// Specifically for real-time policies, if the new policy doesn't
    /// specify a base slice factor for RR, the old one will be kept.
    pub(crate) fn set_policy(&self, policy: SchedPolicy) {
        self.policy.set(policy, |policy| match policy {
            SchedPolicy::RealTime { rt_prio, rt_policy } => {
                self.real_time.update(rt_prio.get(), rt_policy);
            }
            SchedPolicy::Fair(nice) => self.fair.update(nice),
            _ => {}
        });
    }

    pub(crate) fn update_policy<T>(&self, f: impl FnOnce(&mut SchedPolicy) -> T) -> T {
        self.policy.update(|policy| {
            let ret = f(policy);
            match *policy {
                SchedPolicy::RealTime { rt_prio, rt_policy } => {
                    self.real_time.update(rt_prio.get(), rt_policy);
                }
                SchedPolicy::Fair(nice) => self.fair.update(nice),
                _ => {}
            }
            ret
        })
    }

    pub(crate) fn last_cpu(&self) -> Option<CpuId> {
        self.last_cpu.get()
    }

    fn set_last_cpu(&self, cpu_id: CpuId) {
        self.last_cpu.set_anyway(cpu_id);
    }
}

impl Scheduler for ClassScheduler {
    fn enqueue(&self, task: Arc<Task>, flags: EnqueueFlags) -> Option<CpuId> {
        let thread = task.as_thread()?.clone();

        let (still_in_rq, cpu) = {
            let selected_cpu_id = self.select_cpu(&thread, flags);

            if let Err(task_cpu_id) = task.cpu().set_if_is_none(selected_cpu_id) {
                debug_assert!(flags != EnqueueFlags::Spawn);
                (true, task_cpu_id)
            } else {
                (false, selected_cpu_id)
            }
        };

        let mut rq = self.rqs[cpu.as_usize()].lock();

        // Note: call set_if_is_none again to prevent a race condition.
        if still_in_rq && task.cpu().set_if_is_none(cpu).is_err() {
            return None;
        }

        // Preempt if the new task has a higher priority.
        let should_preempt = rq
            .current
            .as_ref()
            .is_none_or(|((_, rq_current_thread), _)| {
                thread.sched_attr().policy() < rq_current_thread.sched_attr().policy()
            });

        thread.sched_attr().set_last_cpu(cpu);
        rq.enqueue_entity((task, thread), Some(flags));

        should_preempt.then_some(cpu)
    }

    fn mut_local_rq_with(&self, f: &mut dyn FnMut(&mut dyn LocalRunQueue)) {
        let guard = disable_local();
        let mut lock = self.rqs[guard.current_cpu().as_usize()].lock();
        f(&mut BalancingRunQueue {
            scheduler: self,
            cpu: guard.current_cpu(),
            rq: &mut lock,
        })
    }

    fn local_rq_with(&self, f: &mut dyn FnMut(&dyn LocalRunQueue)) {
        let guard = disable_local();
        f(&*self.rqs[guard.current_cpu().as_usize()].lock())
    }
}

/// Keeps each OSTD scheduling transaction under the local runqueue lock.
struct BalancingRunQueue<'a> {
    scheduler: &'a ClassScheduler,
    cpu: CpuId,
    rq: &'a mut PerCpuClassRqSet,
}

impl LocalRunQueue for BalancingRunQueue<'_> {
    fn current(&self) -> Option<&Arc<Task>> {
        self.rq.current()
    }

    fn update_current(&mut self, flags: UpdateFlags) -> bool {
        if self.rq.load_stats().is_idle {
            self.scheduler.pull_fair_task(self.cpu, self.rq);
        }
        self.rq.update_current(flags)
    }

    fn try_pick_next(&mut self) -> Option<&Arc<Task>> {
        if self.rq.load_stats().is_idle {
            self.scheduler.pull_fair_task(self.cpu, self.rq);
        }
        self.rq.try_pick_next()
    }

    fn dequeue_current(&mut self) -> Option<Arc<Task>> {
        self.rq.dequeue_current()
    }
}

impl ClassScheduler {
    pub(crate) fn new() -> Self {
        let class_rq = |cpu| {
            SpinLock::new(PerCpuClassRqSet {
                stop: stop::StopClassRq::new(),
                real_time: real_time::RealTimeClassRq::new(cpu),
                fair: fair::FairClassRq::new(cpu),
                idle: idle::IdleClassRq::new(),
                current: None,
                idle_balance_credit_clocks: 0,
                balance_accounted_at_clocks: sched_clock(),
                last_balance_cpu: cpu,
                next_balance_at_clocks: 0,
                balance_interval_clocks: idle_balance_credit_limit_clocks(),
            })
        };
        ClassScheduler {
            rqs: all_cpus().map(class_rq).collect(),
            last_chosen_cpu: AtomicCpuId::default(),
        }
    }

    /// Pulls one queued fair task before this CPU becomes idle.
    fn pull_fair_task(&self, cpu: CpuId, local: &mut PerCpuClassRqSet) {
        // Two base slices of idle credit absorb short timer sleeps. Charging
        // active time at twice its duration still lets a lightly loaded waker
        // accumulate credit even when its idle intervals are fragmented.
        if local.load_stats().queue_len != 0 {
            return;
        }
        let now_clocks = sched_clock();
        local.account_balance_load_at(now_clocks);
        if local.idle_balance_credit_clocks < idle_balance_credit_limit_clocks()
            || now_clocks < local.next_balance_at_clocks
        {
            return;
        }
        local.idle_balance_credit_clocks = 0;
        local.next_balance_at_clocks = now_clocks.saturating_add(local.balance_interval_clocks);
        local.balance_interval_clocks = local
            .balance_interval_clocks
            .saturating_mul(2)
            .min(time::min_period_clocks());
        let affinity = CpuSet::new_full();
        for candidate in Self::cycle_after(local.last_balance_cpu, &affinity)
            .filter(|candidate| *candidate != cpu)
            .take(IDLE_BALANCE_CPU_BUDGET)
        {
            local.last_balance_cpu = candidate;
            // The local lock is already held. Never wait for a remote lock:
            // another CPU can be trying the opposite pair at the same time.
            let Some(mut remote) = self.rqs[candidate.as_usize()].try_lock() else {
                continue;
            };
            let load = remote.load_stats();
            if load.queue_len + u32::from(!load.is_idle) < 2 {
                continue;
            }
            let Some(task) = remote.fair.take_for_migration(cpu, &local.fair) else {
                continue;
            };
            let thread = task.as_thread().unwrap();
            task.cpu().set_anyway(cpu);
            thread.sched_attr().set_last_cpu(cpu);
            local.fair.enqueue(task, Some(EnqueueFlags::Wake));
            local.balance_interval_clocks = idle_balance_credit_limit_clocks();
            local.next_balance_at_clocks = now_clocks.saturating_add(local.balance_interval_clocks);
            break;
        }
    }

    // TODO: Implement a better algorithm and replace the current naive implementation.
    fn select_cpu(&self, thread: &Thread, flags: EnqueueFlags) -> CpuId {
        if let Some(last_cpu) = thread.sched_attr().last_cpu() {
            return last_cpu;
        }
        debug_assert!(flags == EnqueueFlags::Spawn);

        let guard = disable_local();

        let mut selected = guard.current_cpu();
        let mut minimum_load = u32::MAX;

        // Set `selected` as `candidate` if the candidate's load is smaller.
        let test_candidate = |candidate: CpuId| {
            let PerCpuLoadStats { queue_len, .. } =
                self.rqs[candidate.as_usize()].lock().load_stats();
            let load = queue_len;
            if load < minimum_load {
                minimum_load = load;
                selected = candidate;
            }
        };

        let affinity = thread.atomic_cpu_affinity().load(Ordering::Relaxed);
        match self.last_chosen_cpu.get() {
            Some(cpu) => {
                // Perform a round-robin selection starting after the last chosen CPU.
                //
                // It still checks every CPU in the affinity set to find the one with the
                // minimum load, but avoids selecting the same CPU again in case of a tie.
                Self::cycle_after(cpu, &affinity).for_each(test_candidate)
            }
            None => affinity.iter().for_each(test_candidate),
        }

        self.last_chosen_cpu.set_anyway(selected);
        selected
    }

    /// Returns a cycling iterator over the CPUs in the [`CpuSet`], starting *after*
    /// the given [`CpuId`].
    ///
    /// The iteration order is ascending up to the wrapping point, after which it
    /// continues from the first CPU in the set in ascending order again.
    ///
    /// If the given [`CpuId`] is in the set, it will be the last element yielded.
    fn cycle_after(cpu: CpuId, cpu_set: &CpuSet) -> impl Iterator<Item = CpuId> + '_ {
        cpu_set
            .iter_in((Bound::Excluded(cpu), Bound::Unbounded))
            .chain(cpu_set.iter_in(..=cpu))
    }
}

impl PerCpuClassRqSet {
    fn account_balance_load_at(&mut self, now_clocks: u64) {
        let elapsed_clocks = now_clocks.saturating_sub(self.balance_accounted_at_clocks);
        self.balance_accounted_at_clocks = now_clocks;
        if self.load_stats().is_idle {
            self.idle_balance_credit_clocks = self
                .idle_balance_credit_clocks
                .saturating_add(elapsed_clocks)
                .min(idle_balance_credit_limit_clocks());
        } else {
            self.idle_balance_credit_clocks = self
                .idle_balance_credit_clocks
                .saturating_sub(elapsed_clocks.saturating_mul(IDLE_BALANCE_BUSY_CHARGE_FACTOR));
        }
    }

    fn pick_next_entity(&mut self) -> Option<SchedEntity> {
        (self.stop.pick_next())
            .or_else(|| self.real_time.pick_next())
            .or_else(|| self.fair.pick_next())
            .or_else(|| self.idle.pick_next())
            .and_then(|task| {
                let thread = task.as_thread()?.clone();
                Some((task, thread))
            })
    }

    fn enqueue_entity(&mut self, (task, thread): SchedEntity, flags: Option<EnqueueFlags>) {
        match thread.sched_attr().policy_kind() {
            SchedPolicyKind::Stop => self.stop.enqueue(task, flags),
            SchedPolicyKind::RealTime => self.real_time.enqueue(task, flags),
            SchedPolicyKind::Fair => self.fair.enqueue(task, flags),
            SchedPolicyKind::Idle => self.idle.enqueue(task, flags),
        }
    }

    fn load_stats(&self) -> PerCpuLoadStats {
        let queue_len = (self.stop.len() + self.real_time.len() + self.fair.len()) as u32;
        let is_idle = match &self.current {
            Some(((_, thread), _)) => thread.sched_attr().policy_kind() == SchedPolicyKind::Idle,
            None => true,
        };
        PerCpuLoadStats { queue_len, is_idle }
    }
}

impl LocalRunQueue for PerCpuClassRqSet {
    fn current(&self) -> Option<&Arc<Task>> {
        self.current.as_ref().map(|((task, _), _)| task)
    }

    fn try_pick_next(&mut self) -> Option<&Arc<Task>> {
        self.pick_next_entity().and_then(|next| {
            // We guarantee that a task can appear at once in a `PerCpuClassRqSet`. So, the `next` cannot be the same
            // as the current task here.
            let runtime = CurrentRuntime::new();
            self.account_balance_load_at(runtime.start);
            if let Some((old, _)) = self.current.replace((next, runtime)) {
                self.enqueue_entity(old, None);
            }
            self.current.as_ref().map(|((task, _), _)| task)
        })
    }

    fn update_current(&mut self, flags: UpdateFlags) -> bool {
        let (should_preempt, mut lookahead) = if let Some(((_, cur), rt)) = &mut self.current {
            rt.update();
            let attr = &cur.sched_attr();

            match attr.policy_kind() {
                SchedPolicyKind::Stop => (self.stop.update_current(rt, attr, flags), 0),
                SchedPolicyKind::RealTime => (self.real_time.update_current(rt, attr, flags), 1),
                SchedPolicyKind::Fair => (self.fair.update_current(rt, attr, flags), 2),
                SchedPolicyKind::Idle => (self.idle.update_current(rt, attr, flags), 3),
            }
        } else {
            (false, 4)
        };

        let accounted_at = self.current.as_ref().map(|(_, runtime)| runtime.start);
        if let Some(now) = accounted_at {
            self.account_balance_load_at(now);
        }

        if matches!(flags, UpdateFlags::Wait | UpdateFlags::Exit) {
            lookahead = 4;
        }

        should_preempt
            || (lookahead >= 1 && !self.stop.is_empty())
            || (lookahead >= 2 && !self.real_time.is_empty())
            || (lookahead >= 3 && !self.fair.is_empty())
            || (lookahead >= 4 && !self.idle.is_empty())
    }

    fn dequeue_current(&mut self) -> Option<Arc<Task>> {
        self.current.take().map(|((cur_task, _), _)| {
            cur_task.schedule_info().cpu.set_to_none();
            cur_task
        })
    }
}

/// Holds per-CPU load information.
struct PerCpuLoadStats {
    /// The length of the run queue (excluding the idle task).
    queue_len: u32,
    /// If the CPU is currently idle.
    ///
    /// A CPU is said to be idle when it is running the idle task, or it is not
    /// running any task at all. The latter case is very unlikely to happen
    /// (almost a bug if it happens) as the idle task should always be runnable.
    is_idle: bool,
}

impl SchedulerStats for ClassScheduler {
    fn nr_queued_and_running(&self) -> (u32, u32) {
        self.rqs.iter().fold((0, 0), |(queued, running), rq| {
            let PerCpuLoadStats { queue_len, is_idle } = rq.lock().load_stats();
            (queued + queue_len, running + u32::from(!is_idle))
        })
    }
}

impl Default for ClassScheduler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(ktest)]
mod balance_tests {
    use ostd::{cpu::num_cpus, prelude::ktest};

    use super::*;
    use crate::thread::kernel_thread::ThreadOptions;

    fn running_task(rq: &mut PerCpuClassRqSet) {
        let task = ThreadOptions::new(|| {}).build();
        let thread = task.as_thread().unwrap().clone();
        rq.current = Some(((task, thread), CurrentRuntime::new()));
    }

    #[ktest]
    fn short_idle_intervals_do_not_accumulate_during_sustained_execution() {
        let scheduler = ClassScheduler::new();
        let mut rq = scheduler.rqs[0].lock();
        let slice = time::base_slice_clocks();
        rq.balance_accounted_at_clocks = 0;
        rq.account_balance_load_at(slice * 3);
        assert_eq!(rq.idle_balance_credit_clocks, slice * 2);
        running_task(&mut rq);
        rq.account_balance_load_at(slice * 6);
        assert_eq!(rq.idle_balance_credit_clocks, 0);
    }

    #[ktest]
    fn idle_cpu_pulls_a_queued_worker() {
        if num_cpus() < 2 {
            return;
        }
        let scheduler = ClassScheduler::new();
        let (idle, busy) = (CpuId::new(0), CpuId::new(1));
        let task = ThreadOptions::new(|| {}).build();
        task.cpu().set_anyway(busy);
        {
            let mut donor = scheduler.rqs[busy.as_usize()].lock();
            running_task(&mut donor);
            donor.fair.enqueue(task.clone(), Some(EnqueueFlags::Spawn));
        }
        let mut local = scheduler.rqs[idle.as_usize()].lock();
        local.idle_balance_credit_clocks = idle_balance_credit_limit_clocks();
        scheduler.pull_fair_task(idle, &mut local);
        assert_eq!(local.fair.len(), 1);
        assert_eq!(scheduler.rqs[busy.as_usize()].lock().fair.len(), 0);
        assert_eq!(task.cpu().get(), Some(idle));
        assert_eq!(
            task.as_thread().unwrap().sched_attr().last_cpu(),
            Some(idle)
        );
    }

    #[ktest]
    fn idle_balance_waits_until_its_next_attempt() {
        if num_cpus() < 2 {
            return;
        }
        let scheduler = ClassScheduler::new();
        let (idle, busy) = (CpuId::new(0), CpuId::new(1));
        let task = ThreadOptions::new(|| {}).build();
        task.cpu().set_anyway(busy);
        {
            let mut donor = scheduler.rqs[busy.as_usize()].lock();
            running_task(&mut donor);
            donor.fair.enqueue(task.clone(), Some(EnqueueFlags::Spawn));
        }
        let mut local = scheduler.rqs[idle.as_usize()].lock();
        local.idle_balance_credit_clocks = idle_balance_credit_limit_clocks();
        local.next_balance_at_clocks = sched_clock().saturating_add(time::min_period_clocks());
        scheduler.pull_fair_task(idle, &mut local);
        assert_eq!(local.fair.len(), 0);
        assert_eq!(task.cpu().get(), Some(busy));
        local.next_balance_at_clocks = 0;
        scheduler.pull_fair_task(idle, &mut local);
        assert_eq!(local.fair.len(), 1);
        assert_eq!(task.cpu().get(), Some(idle));
    }

    #[ktest]
    fn idle_balance_keeps_affinity_restricted_tasks_on_their_cpu() {
        if num_cpus() < 2 {
            return;
        }
        let scheduler = ClassScheduler::new();
        let (idle, busy) = (CpuId::new(0), CpuId::new(1));
        let task = ThreadOptions::new(|| {}).cpu_affinity(busy.into()).build();
        task.cpu().set_anyway(busy);
        {
            let mut donor = scheduler.rqs[busy.as_usize()].lock();
            running_task(&mut donor);
            donor.fair.enqueue(task.clone(), Some(EnqueueFlags::Spawn));
        }
        let mut local = scheduler.rqs[idle.as_usize()].lock();
        local.idle_balance_credit_clocks = idle_balance_credit_limit_clocks();
        scheduler.pull_fair_task(idle, &mut local);
        assert_eq!(local.fair.len(), 0);
        assert_eq!(scheduler.rqs[busy.as_usize()].lock().fair.len(), 1);
        assert_eq!(task.cpu().get(), Some(busy));
    }
}
