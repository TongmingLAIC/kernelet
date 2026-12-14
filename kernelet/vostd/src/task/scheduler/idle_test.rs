// SPDX-License-Identifier: MPL-2.0

//! Real default-FIFO regression for waking a parked task onto another CPU.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::{
    cpu::{self, CpuId},
    power::{self, ExitCode},
    prelude::*,
    sync::{Mutex, RcuDrop, Waiter, Waker},
    task::{Task, TaskOptions},
    utils::Once,
};

static WAKE: Once<Arc<Waker>> = Once::new();
static ARMED: AtomicBool = AtomicBool::new(false);

/// Runs before the upper kernel installs its scheduler or task hooks.
pub(crate) fn run() -> ! {
    assert_eq!(cpu::num_cpus(), 3);
    if crate::boot::boot_info()
        .kernel_cmdline
        .contains("fifo-rcu-block-test")
    {
        run_blocking_destructor();
    }
    let parked = TaskOptions::new(|| {
        assert_eq!(CpuId::current_racy(), CpuId::new(0));
        let (waiter, waker) = Waiter::new_pair();
        WAKE.call_once(|| waker);
        waiter.wait();
        assert_eq!(CpuId::current_racy(), CpuId::new(1));
        crate::early_println!("FIFO-IDLE PASS resumed_on_cpu=1");
        crate::console::write_bytes(b"KLET-WORKLOAD-EXIT 0\n");
        power::poweroff(ExitCode::Success);
    })
    .spawn()
    .unwrap();
    let wake_task = parked.clone();
    TaskOptions::new(move || {
        assert_eq!(CpuId::current_racy(), CpuId::new(1));
        while WAKE.get().is_none() || wake_task.schedule_info().cpu.get().is_some() {
            core::hint::spin_loop();
        }
        // The first three spawns used FIFO selections 0, 1 and 2. An already
        // queued task consumes selection 3 without adding another runnable.
        super::unpark_target(Task::current().unwrap().cloned());
        assert!(WAKE.get().unwrap().wake_up());
        assert_eq!(wake_task.schedule_info().cpu.get(), Some(CpuId::new(1)));
        crate::early_println!("FIFO-IDLE ARMED dequeued_cpu=0 wake_cpu=1");
        ARMED.store(true, Ordering::Release);
        Task::yield_now();
        panic!("the resumed task must terminate the fixture");
    })
    .spawn()
    .unwrap();
    TaskOptions::new(move || {
        assert_eq!(CpuId::current_racy(), CpuId::new(2));
        let start = crate::time::now_ns();
        while crate::time::now_ns() - start < 2_000_000_000 {
            core::hint::spin_loop();
        }
        assert!(ARMED.load(Ordering::Acquire), "fixture did not reach wake");
        assert_eq!(parked.schedule_info().cpu.get(), Some(CpuId::new(1)));
        let owned = parked.switched_to_cpu.load(Ordering::Acquire);
        crate::early_println!("FIFO-IDLE FAIL stalled_after_wake owned={}", owned);
        crate::console::write_bytes(b"KLET-WORKLOAD-EXIT 1\n");
        power::poweroff(ExitCode::Failure);
    })
    .spawn()
    .unwrap();
    crate::boot::smp::register_ap_entry(|| {});
    super::vcpu_idle_loop()
}

static BLOCKING_MODE: AtomicBool = AtomicBool::new(false);
static PEERS_REPORTED: AtomicU32 = AtomicU32::new(0);
static RETIRED: AtomicBool = AtomicBool::new(false);
static DESTRUCTOR_ENTERED: AtomicBool = AtomicBool::new(false);
static DESTRUCTOR_TASK: Once<Arc<Task>> = Once::new();
static RELEASE_MUTEX: AtomicBool = AtomicBool::new(false);
static DESTRUCTOR_MUTEX: Mutex<()> = Mutex::new(());

/// Holds CPU 0's idle report until the other two CPUs have reported the new GP.
pub(super) fn before_idle_report() {
    if !BLOCKING_MODE.load(Ordering::Relaxed)
        || CpuId::current_racy() != CpuId::new(0)
        || Task::current().is_none()
    {
        return;
    }
    while PEERS_REPORTED.load(Ordering::Acquire) != 3 {
        core::hint::spin_loop();
    }
}

/// A retired value whose destructor must be able to block in task context.
struct BlockingDestructor;

impl Drop for BlockingDestructor {
    fn drop(&mut self) {
        assert_eq!(CpuId::current_racy(), CpuId::new(0));
        super::scheduler_singleton().local_rq_with(&mut |rq| {
            assert!(rq.current().is_some());
        });
        crate::early_println!("FIFO-RCU ENTER cpu=0 runqueue_current=some");
        DESTRUCTOR_TASK.call_once(|| Task::current().unwrap().cloned());
        DESTRUCTOR_ENTERED.store(true, Ordering::Release);
        let _guard = DESTRUCTOR_MUTEX.lock();
        crate::early_println!("FIFO-RCU PASS blocking_destructor_completed");
        crate::console::write_bytes(b"KLET-WORKLOAD-EXIT 0\n");
        power::poweroff(ExitCode::Success);
    }
}

/// Forces the grace-period completion onto CPU 0's unqueued idle task.
fn run_blocking_destructor() -> ! {
    BLOCKING_MODE.store(true, Ordering::Relaxed);
    let parked = TaskOptions::new(|| {
        let (waiter, waker) = Waiter::new_pair();
        WAKE.call_once(|| waker);
        waiter.wait();
        panic!("the parked fixture task is never woken");
    })
    .spawn()
    .unwrap();
    TaskOptions::new(move || {
        assert_eq!(CpuId::current_racy(), CpuId::new(1));
        while WAKE.get().is_none() || parked.schedule_info().cpu.get().is_some() {
            core::hint::spin_loop();
        }
        let guard = DESTRUCTOR_MUTEX.lock();
        drop(RcuDrop::new(BlockingDestructor));
        RETIRED.store(true, Ordering::Release);
        crate::task::atomic_mode::assert_quiescent();
        // SAFETY: no IRQ/preemption guard or RCU reader is live. The held
        // sleeping mutex does not pin a CPU or create an RCU read-side section.
        unsafe { crate::sync::finish_grace_period() };
        PEERS_REPORTED.fetch_or(1, Ordering::Release);
        while !RELEASE_MUTEX.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        drop(guard);
        loop {
            Task::yield_now();
        }
    })
    .spawn()
    .unwrap();
    TaskOptions::new(|| {
        assert_eq!(CpuId::current_racy(), CpuId::new(2));
        let start = crate::time::now_ns();
        while !RETIRED.load(Ordering::Acquire) {
            assert!(crate::time::now_ns() - start < 2_000_000_000);
            core::hint::spin_loop();
        }
        crate::task::atomic_mode::assert_quiescent();
        // SAFETY: this watchdog holds no guard or RCU reader.
        unsafe { crate::sync::finish_grace_period() };
        PEERS_REPORTED.fetch_or(2, Ordering::Release);
        while !DESTRUCTOR_ENTERED.load(Ordering::Acquire) {
            assert!(crate::time::now_ns() - start < 2_000_000_000);
            core::hint::spin_loop();
        }
        let callback_task = DESTRUCTOR_TASK.get().unwrap();
        while callback_task.schedule_info().cpu.get().is_some()
            || callback_task.switched_to_cpu.load(Ordering::Acquire)
        {
            assert!(crate::time::now_ns() - start < 2_000_000_000);
            core::hint::spin_loop();
        }
        crate::early_println!("FIFO-RCU BLOCKED dequeued=true running=false");
        RELEASE_MUTEX.store(true, Ordering::Release);
        while crate::time::now_ns() - start < 2_000_000_000 {
            core::hint::spin_loop();
        }
        panic!("blocking destructor did not complete after mutex release");
    })
    .spawn()
    .unwrap();
    crate::boot::smp::register_ap_entry(|| {});
    super::vcpu_idle_loop()
}
