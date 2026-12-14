// SPDX-License-Identifier: MPL-2.0

//! Wakeup latency and blocking handoffs on one guest CPU.

use alloc::sync::Arc;
use core::{
    hint::black_box,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use ostd::{
    arch,
    cpu::CpuId,
    sync::{WaitQueue, Waiter},
};

use crate::thread::{AsThread, Thread, kernel_thread::ThreadOptions};

const ROUNDS: usize = 9;
const PING_PONGS: usize = 5_000;
const BUSY_US: u64 = 20_000;
const SAFEPOINT_US: u64 = 1_000;

pub(super) fn run() {
    assert_eq!(CpuId::current_racy(), CpuId::bsp());
    ostd::early_println!(
        "SCHED-BEGIN version={} tsc_hz={} rounds={} ping_pongs={} busy_us={} safepoint_us={}",
        if cfg!(feature = "kernelet") { 5 } else { 2 },
        arch::tsc_freq(),
        ROUNDS,
        PING_PONGS,
        BUSY_US,
        SAFEPOINT_US,
    );
    for round in 0..=ROUNDS {
        // Alternate the long-loop cases to reduce order bias.
        for index in 0..2 {
            let interval = if (index + round) % 2 == 0 {
                None
            } else {
                Some(arch::tsc_freq() * SAFEPOINT_US / 1_000_000)
            };
            let sample = wake_during_work(interval, WorkStack::Normal);
            if round != 0 {
                ostd::early_println!(
                    "SCHED case={} round={} wake_ticks={} work_ticks={} yields={}",
                    if interval.is_some() {
                        "safepoint"
                    } else {
                        "no_safepoint"
                    },
                    round,
                    sample.wake_ticks,
                    sample.work_ticks,
                    sample.yields,
                );
            }
        }
        #[cfg(feature = "kernelet")]
        {
            let sample = wake_during_work(None, WorkStack::Low);
            if round != 0 {
                ostd::early_println!(
                    "SCHED case=low_stack round={} wake_ticks={} work_ticks={} yields={}",
                    round,
                    sample.wake_ticks,
                    sample.work_ticks,
                    sample.yields,
                );
            }
        }
        for (case, ticks) in [
            ("ping_pong", ping_pong::<false>()),
            ("ping_pong_reuse", ping_pong::<true>()),
            ("waiter_create", waiter_create()),
        ] {
            if round != 0 {
                ostd::early_println!("SCHED case={} round={} ticks={}", case, round, ticks);
            }
        }
    }
    ostd::early_println!("SCHED-END");
}

struct WakeSample {
    wake_ticks: u64,
    work_ticks: u64,
    yields: usize,
}

enum WorkStack {
    Normal,
    #[cfg(feature = "kernelet")]
    Low,
}

fn wake_during_work(interval: Option<u64>, stack: WorkStack) -> WakeSample {
    let ready = Arc::new(AtomicBool::new(false));
    let triggered = Arc::new(AtomicBool::new(false));
    let observed = Arc::new(AtomicU64::new(0));
    let gate = Arc::new(WaitQueue::new());
    let control = Arc::new(WaitQueue::new());
    let waiter_task = {
        let ready = ready.clone();
        let triggered = triggered.clone();
        let observed = observed.clone();
        let gate = gate.clone();
        let control = control.clone();
        ThreadOptions::new(move || {
            ready.store(true, Ordering::Release);
            control.wake_one();
            gate.wait_until(|| triggered.load(Ordering::Acquire).then_some(()));
            observed.store(arch::read_tsc_ordered(), Ordering::Release);
        })
        .cpu_affinity(CpuId::bsp().into())
        .build()
    };
    let waiter = waiter_task.as_thread().unwrap().clone();
    waiter.run();
    control.wait_until(|| ready.load(Ordering::Acquire).then_some(()));
    // With asynchronous scheduling, readiness can precede the actual park.
    // Both tasks are pinned to CPU 0, so observing dequeue from this task also
    // proves that the waiter has left its stack. No one wakes it yet.
    let park_deadline = arch::read_tsc_ordered() + arch::tsc_freq() * 2;
    while waiter_task.schedule_info().cpu.get().is_some() {
        assert!(
            arch::read_tsc_ordered() < park_deadline,
            "waiter did not park"
        );
        Thread::yield_now();
    }
    // Wake from CPU 1 only after CPU 0 has entered the timed busy loop.
    // A wake during queue cleanup before the loop cannot satisfy this test.
    let loop_started = Arc::new(AtomicBool::new(false));
    let waker_ready = Arc::new(AtomicBool::new(false));
    let waker_control = Arc::new(WaitQueue::new());
    let requested_at = Arc::new(AtomicU64::new(0));
    let waker = {
        let loop_started = loop_started.clone();
        let ready = waker_ready.clone();
        let control = waker_control.clone();
        let requested_at = requested_at.clone();
        let triggered = triggered.clone();
        let gate = gate.clone();
        ThreadOptions::new(move || {
            assert_eq!(CpuId::current_racy(), CpuId::new(1));
            ready.store(true, Ordering::Release);
            control.wake_one();
            let deadline = arch::read_tsc_ordered() + arch::tsc_freq() * 2;
            while !loop_started.load(Ordering::Acquire) {
                assert!(
                    arch::read_tsc_ordered() < deadline,
                    "busy loop did not start"
                );
                core::hint::spin_loop();
            }
            requested_at.store(arch::read_tsc_ordered(), Ordering::Relaxed);
            triggered.store(true, Ordering::Release);
            assert!(gate.wake_one());
        })
        .cpu_affinity(CpuId::new(1).into())
        .spawn()
    };
    waker_control.wait_until(|| waker_ready.load(Ordering::Acquire).then_some(()));
    let start = arch::read_tsc_ordered();
    let deadline = start + arch::tsc_freq() * BUSY_US / 1_000_000;
    let mut next_point = interval.map(|ticks| start + ticks);
    let mut yields = 0;
    let low_remaining = match stack {
        #[cfg(feature = "kernelet")]
        WorkStack::Low => {
            assert!(interval.is_none());
            Some(ostd::task::test_low_stack_busy(
                deadline,
                &loop_started,
                &observed,
            ))
        }
        WorkStack::Normal => {
            let mut announced = false;
            while arch::read_tsc_ordered() < deadline {
                if !announced {
                    loop_started.store(true, Ordering::Release);
                    announced = true;
                }
                core::hint::spin_loop();
                if let Some(next) = next_point {
                    let now = arch::read_tsc_ordered();
                    if now >= next {
                        // No guard or CPU-local borrow crosses this scheduling point.
                        Thread::yield_now();
                        yields += 1;
                        next_point = interval.map(|ticks| arch::read_tsc_ordered() + ticks);
                    }
                }
            }
            None::<usize>
        }
    };
    let end = arch::read_tsc_ordered();
    if interval.is_none() {
        let wake = observed.load(Ordering::Acquire);
        if cfg!(feature = "kernelet") {
            assert!(
                wake >= start && wake < deadline,
                "kernel loop was not preempted"
            );
        } else {
            assert_eq!(wake, 0, "implicit native kernel task switch");
        }
    }
    if let Some(remaining) = low_remaining {
        ostd::early_println!("SCHED-LOW-STACK remaining={}", remaining);
    }
    waker.join();
    waiter.join();
    let wake = observed.load(Ordering::Acquire);
    let request = requested_at.load(Ordering::Acquire);
    assert!(request >= start && request < end);
    assert!(wake >= request);
    WakeSample {
        wake_ticks: wake - start,
        work_ticks: end - start,
        yields,
    }
}

fn ping_pong<const REUSE: bool>() -> u64 {
    let local_waiter = REUSE.then(Waiter::new_pair).map(|(waiter, _)| waiter);
    let request = Arc::new(AtomicUsize::new(0));
    let reply = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(WaitQueue::new());
    let replies = Arc::new(WaitQueue::new());
    let peer = {
        let request = request.clone();
        let reply = reply.clone();
        let requests = requests.clone();
        let replies = replies.clone();
        ThreadOptions::new(move || {
            let local_waiter = REUSE.then(Waiter::new_pair).map(|(waiter, _)| waiter);
            for sequence in 1..=PING_PONGS {
                wait_for(&requests, local_waiter.as_ref(), || {
                    (request.load(Ordering::Acquire) == sequence).then_some(())
                });
                reply.store(sequence, Ordering::Release);
                replies.wake_one();
            }
        })
        .cpu_affinity(CpuId::bsp().into())
        .spawn()
    };
    let start = arch::read_tsc_ordered();
    for sequence in 1..=PING_PONGS {
        request.store(sequence, Ordering::Release);
        requests.wake_one();
        wait_for(&replies, local_waiter.as_ref(), || {
            (reply.load(Ordering::Acquire) == sequence).then_some(())
        });
    }
    let ticks = arch::read_tsc_ordered() - start;
    peer.join();
    assert_eq!(reply.load(Ordering::Acquire), PING_PONGS);
    // A round trip includes queue operations and two task switches; this is
    // deliberately not presented as the cost of the assembly switch alone.
    ticks
}

// The reuse probe retains one waiter per task, using the same queue operations
// and condition protocol. This is a benchmark-only lifetime: no cancellation
// or unrelated waits can leave old wakers associated with a different event.
fn wait_for(queue: &WaitQueue, waiter: Option<&Waiter>, mut condition: impl FnMut() -> Option<()>) {
    let Some(waiter) = waiter else {
        return queue.wait_until(condition);
    };
    if condition().is_some() {
        return;
    }
    waiter
        .wait_until_or_cancelled(
            || {
                queue.enqueue(waiter.waker());
                condition()
            },
            || Ok::<(), ()>(()),
        )
        .unwrap();
}

fn waiter_create() -> u64 {
    let start = arch::read_tsc_ordered();
    for _ in 0..PING_PONGS {
        let pair = Waiter::new_pair();
        black_box(&pair);
        drop(pair);
    }
    arch::read_tsc_ordered() - start
}
