// SPDX-License-Identifier: MPL-2.0

//! Cross-CPU correctness checks, outside the benchmark's timed intervals.

use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ostd::{
    arch,
    cpu::{CpuId, CpuSet},
    sync::{LocalIrqDisabled, Rcu, SpinLock, WaitQueue},
};

use crate::thread::{Thread, kernel_thread::ThreadOptions};

pub(super) fn run() {
    assert!(ostd::cpu::num_cpus() >= 2);
    assert_eq!(CpuId::current_racy(), CpuId::bsp());
    rcu_reclamation();
    contended_locks();
    cross_cpu_heap();
    #[cfg(feature = "kernelet")]
    remote_heap_reclaim();
    ostd::early_println!("SYNC-CORRECTNESS PASS rcu_reclamation contended_locks");
}

#[repr(align(256))]
struct AlignedPayload([u8; 129]);

fn cross_cpu_heap() {
    let mut aligned = alloc::vec::Vec::new();
    let mut buffers = alloc::vec::Vec::new();
    for id in 0..80_u8 {
        aligned.push(Box::new(AlignedPayload([id; 129])));
        buffers.push(alloc::vec![id; 17 + id as usize % 27]);
    }
    let worker = ThreadOptions::new(move || {
        assert_eq!(CpuId::current_racy(), CpuId::new(1));
        for (id, payload) in aligned.into_iter().enumerate() {
            assert!(payload.0.iter().all(|byte| *byte == id as u8));
            drop(payload);
        }
        for (id, mut buffer) in buffers.into_iter().enumerate() {
            assert!(buffer.iter().all(|byte| *byte == id as u8));
            buffer.resize(129, id as u8);
            assert!(buffer.iter().all(|byte| *byte == id as u8));
            buffer.truncate(7);
            buffer.shrink_to_fit();
            assert_eq!(buffer.as_slice(), &[id as u8; 7]);
        }
    })
    .cpu_affinity(cpu_set(1))
    .spawn();
    worker.join();
    ostd::early_println!("SYNC-HEAP-CROSS-CPU PASS");
}

struct Tracked {
    generation: usize,
    dropped: Arc<AtomicUsize>,
    wait: Arc<WaitQueue>,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let bit = 1 << self.generation;
        let previous = self.dropped.fetch_or(bit, Ordering::Release);
        assert_eq!(previous & bit, 0, "RCU value reclaimed more than once");
        self.wait.wake_all();
    }
}

fn cpu_set(id: u32) -> CpuSet {
    let mut set = CpuSet::new_empty();
    set.add(CpuId::new(id));
    set
}

fn rcu_reclamation() {
    let dropped = Arc::new(AtomicUsize::new(0));
    let wait = Arc::new(WaitQueue::new());
    let value = Arc::new(Rcu::new(Box::new(Tracked {
        generation: 0,
        dropped: dropped.clone(),
        wait: wait.clone(),
    })));
    let reader_ready = Arc::new(AtomicBool::new(false));
    let writer_quiescent = Arc::new(AtomicBool::new(false));
    let reader_released = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(WaitQueue::new());
    let writer = {
        let value = value.clone();
        let dropped = dropped.clone();
        let wait = wait.clone();
        let reader_ready = reader_ready.clone();
        let reader_released = reader_released.clone();
        let writer_quiescent = writer_quiescent.clone();
        let gate = gate.clone();
        ThreadOptions::new(move || {
            gate.wait_until(|| reader_ready.load(Ordering::Acquire).then_some(()));
            value.update(Box::new(Tracked {
                generation: 1,
                dropped,
                wait,
            }));
            // This helper cannot run until CPU 1 switches after the update.
            // Its acknowledgement keeps CPU 0's reader alive across that
            // quiescent state even if the writer's wait later returns early.
            let witness = ThreadOptions::new(move || {
                assert_eq!(CpuId::current_racy(), CpuId::new(1));
                writer_quiescent.store(true, Ordering::Release);
            })
            .cpu_affinity(cpu_set(1))
            .spawn();
            gate.wait_until(|| reader_released.load(Ordering::Acquire).then_some(()));
            witness.join();
        })
        .cpu_affinity(cpu_set(1))
        .spawn()
    };
    let reader = value.read();
    reader_ready.store(true, Ordering::Release);
    gate.wake_all();
    let deadline = arch::read_tsc_ordered() + 5 * arch::tsc_freq();
    while !writer_quiescent.load(Ordering::Acquire) {
        assert!(
            arch::read_tsc_ordered() < deadline,
            "RCU writer failed to pass a quiescent state"
        );
        core::hint::spin_loop();
    }
    assert_eq!(reader.get().generation, 0);
    assert_eq!(dropped.load(Ordering::Acquire), 0);
    drop(reader);
    reader_released.store(true, Ordering::Release);
    gate.wake_all();
    // Blocking creates an actual switch, rather than assuming yield picks
    // another task when this is the only runnable task on the boot CPU.
    wait.wait_until(|| (dropped.load(Ordering::Acquire) & 1 != 0).then_some(()));
    assert_eq!(value.read().get().generation, 1);
    writer.join();
    ostd::early_println!("SYNC-RCU-QUIESCENCE PASS");
}

fn contended_locks() {
    const WORKERS: usize = 4;
    const ITERATIONS: usize = 10_000;
    let ordinary = Arc::new(SpinLock::<(usize, usize)>::new((0, 0)));
    let masked = Arc::new(SpinLock::<(usize, usize), LocalIrqDisabled>::new((0, 0)));
    let done = Arc::new(AtomicUsize::new(0));
    let wait = Arc::new(WaitQueue::new());
    let mut workers = alloc::vec::Vec::new();
    for id in 0..WORKERS {
        let ordinary = ordinary.clone();
        let masked = masked.clone();
        let done = done.clone();
        let wait = wait.clone();
        workers.push(
            ThreadOptions::new(move || {
                for round in 0..ITERATIONS {
                    {
                        let mut pair = ordinary.lock();
                        assert_eq!(pair.0, pair.1);
                        pair.0 += 1;
                        core::hint::spin_loop();
                        pair.1 += 1;
                    }
                    {
                        let mut pair = masked.lock();
                        assert_eq!(pair.0, pair.1);
                        pair.0 += 1;
                        core::hint::spin_loop();
                        pair.1 += 1;
                    }
                    if round % 64 == 0 {
                        Thread::yield_now();
                    }
                }
                done.fetch_add(1, Ordering::Release);
                wait.wake_all();
            })
            .cpu_affinity(cpu_set((id % 2) as u32))
            .spawn(),
        );
    }
    wait.wait_until(|| (done.load(Ordering::Acquire) == WORKERS).then_some(()));
    for worker in workers {
        worker.join();
    }
    assert_eq!(
        *ordinary.lock(),
        (WORKERS * ITERATIONS, WORKERS * ITERATIONS)
    );
    assert_eq!(*masked.lock(), (WORKERS * ITERATIONS, WORKERS * ITERATIONS));
}

/// A reclaim request must progress while its owner waits on the sender's lock.
#[cfg(feature = "kernelet")]
fn remote_heap_reclaim() {
    let start = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let lock = Arc::new(SpinLock::<()>::new(()));
    let worker = {
        let start = start.clone();
        let ready = ready.clone();
        let lock = lock.clone();
        ThreadOptions::new(move || {
            let deadline = arch::read_tsc_ordered() + 5 * arch::tsc_freq();
            while !start.load(Ordering::Acquire) {
                assert!(
                    arch::read_tsc_ordered() < deadline,
                    "reclaim sender did not start"
                );
                core::hint::spin_loop();
            }
            assert_eq!(CpuId::current_racy(), CpuId::new(1));
            ostd::mm::heap::test_remote_cache_owner(|| {
                // Publish only after a failed acquisition with preemption
                // disabled. The sender cannot release the lock before reclaim.
                let _guard = lock.lock_with_contention_observer(&ready);
            });
        })
        .cpu_affinity(cpu_set(1))
        .spawn()
    };
    let held = lock.lock();
    start.store(true, Ordering::Release);
    let deadline = arch::read_tsc_ordered() + 5 * arch::tsc_freq();
    while !ready.load(Ordering::Acquire) {
        assert!(
            arch::read_tsc_ordered() < deadline,
            "remote cache owner did not start"
        );
        core::hint::spin_loop();
    }
    ostd::mm::heap::test_remote_failure_notification();
    while ostd::mm::heap::test_remote_reclaimed(CpuId::new(1)) == 0 {
        assert!(
            arch::read_tsc_ordered() < deadline,
            "remote cache reclaim did not progress"
        );
        core::hint::spin_loop();
    }
    drop(held);
    worker.join();
    ostd::early_println!("SYNC-HEAP-REMOTE-RECLAIM PASS sender_lock busy_owner live_objects");
}
