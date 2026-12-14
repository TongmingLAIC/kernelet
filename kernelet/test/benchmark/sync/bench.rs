// SPDX-License-Identifier: MPL-2.0

//! Uncontended synchronization costs, shared by the two execution backends.

use alloc::boxed::Box;
use core::{
    hint::black_box,
    sync::atomic::{AtomicBool, Ordering},
};

use ostd::{
    arch, irq,
    sync::{Mutex, Rcu, RwLock, RwMutex, SpinLock},
    task,
};

#[path = "correctness.rs"]
mod correctness;

#[path = "scheduling.rs"]
mod scheduling;

const ROUNDS: usize = 15;
const PAIRS: usize = 100_000;
const SPLITS: usize = 10_000;
const CASES: usize = 23;

ostd::cpu_local_cell! {
    static LOCAL_VALUE: u64 = 0;
}

pub(crate) fn run() {
    #[cfg(feature = "kernelet")]
    task::atomic_mode::test_execution_boundaries();
    let spin = SpinLock::<u64>::new(42);
    let mutex = Mutex::new(42_u64);
    let rwlock = RwLock::<u64>::new(42);
    let rwmutex = RwMutex::new(42_u64);
    let rcu = Rcu::new(Box::new(42_u64));
    let atomic = AtomicBool::new(false);

    ostd::early_println!(
        "SYNC-BEGIN version=8 backend={} tsc_hz={} rounds={} pairs={} splits={}",
        if cfg!(feature = "kernelet") {
            "kernelet"
        } else {
            "asterinas"
        },
        arch::tsc_freq(),
        ROUNDS,
        PAIRS,
        SPLITS,
    );
    // Round zero warms every case. Rotation avoids always measuring one lock first.
    for round in 0..=ROUNDS {
        for offset in 0..CASES {
            let case = (offset + round) % CASES;
            let (name, result) = match case {
                0 => ("empty", measure(|| black_box(&42_u64))),
                1 => (
                    "atomic",
                    measure(|| {
                        assert!(
                            atomic
                                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                                .is_ok()
                        );
                        AtomicGuard(&atomic)
                    }),
                ),
                2 => ("preempt", measure(task::disable_preempt)),
                3 => ("irq", measure(irq::disable_local)),
                4 => ("spin", measure(|| black_box(&spin).lock())),
                5 => (
                    "spin_irq",
                    measure(|| black_box(&spin).disable_irq().lock()),
                ),
                6 => ("mutex", measure(|| black_box(&mutex).lock())),
                7 => ("rwlock_read", measure(|| black_box(&rwlock).read())),
                8 => ("rwlock_write", measure(|| black_box(&rwlock).write())),
                9 => ("rwmutex_read", measure(|| black_box(&rwmutex).read())),
                10 => ("rwmutex_write", measure(|| black_box(&rwmutex).write())),
                11 => ("rcu_read", measure(|| black_box(&rcu).read())),
                12 => {
                    let _outer = task::disable_preempt();
                    ("preempt_nested", measure(task::disable_preempt))
                }
                13 => {
                    let _outer = irq::disable_local();
                    ("irq_nested", measure(irq::disable_local))
                }
                14 => {
                    let _outer = task::disable_preempt();
                    ("spin_nested", measure(|| black_box(&spin).lock()))
                }
                15 => {
                    let _outer = task::disable_preempt();
                    ("rcu_nested", measure(|| black_box(&rcu).read()))
                }
                16 => {
                    let outer = task::disable_preempt();
                    (
                        "rcu_read_with",
                        measure(|| black_box(&rcu).read_with(&outer)),
                    )
                }
                17 => {
                    let _outer = irq::disable_local();
                    (
                        "spin_irq_nested",
                        measure(|| black_box(&spin).disable_irq().lock()),
                    )
                }
                18 => ("local_load", measure(|| LOCAL_VALUE.load())),
                19 => ("local_store", measure(|| LOCAL_VALUE.store(42))),
                20 => ("local_add", measure(|| LOCAL_VALUE.add_assign(1))),
                21 => ("cpu_id", measure(ostd::cpu::CpuId::current_racy)),
                22 => {
                    let _outer = irq::disable_local();
                    ("local_load_irq", measure(|| LOCAL_VALUE.load()))
                }
                _ => unreachable!(),
            };
            // All guards, including the outer diagnostic guards, are gone before I/O.
            if round != 0 {
                ostd::early_println!(
                    "SYNC case={} round={} pair_ticks={} acquire_ticks={} release_ticks={}",
                    name,
                    round,
                    result.pair_ticks,
                    result.acquire_ticks,
                    result.release_ticks,
                );
            }
        }
    }
    assert_eq!(*spin.lock(), 42);
    assert_eq!(*mutex.lock(), 42);
    assert_eq!(**rcu.read().get(), 42);
    ostd::early_println!("SYNC-END");
    correctness::run();
    scheduling::run();
    #[cfg(not(feature = "kernelet"))]
    ostd::power::poweroff(ostd::power::ExitCode::Success);
}

struct Sample {
    pair_ticks: u64,
    acquire_ticks: u64,
    release_ticks: u64,
}

#[inline(never)]
fn measure<G>(mut acquire_fn: impl FnMut() -> G) -> Sample {
    let start = arch::read_tsc_ordered();
    for _ in 0..PAIRS {
        let guard = acquire_fn();
        black_box(&guard);
        drop(guard);
    }
    let pair_ticks = arch::read_tsc_ordered() - start;

    let mut acquire_ticks = 0;
    let mut release_ticks = 0;
    for _ in 0..SPLITS {
        let start = arch::read_tsc_ordered();
        let guard = acquire_fn();
        black_box(&guard);
        let held = arch::read_tsc_ordered();
        drop(guard);
        let end = arch::read_tsc_ordered();
        acquire_ticks += held - start;
        release_ticks += end - held;
    }
    Sample {
        pair_ticks,
        acquire_ticks,
        release_ticks,
    }
}

struct AtomicGuard<'a>(&'a AtomicBool);

impl Drop for AtomicGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
