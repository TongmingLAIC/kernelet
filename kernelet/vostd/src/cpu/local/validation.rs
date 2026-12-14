// SPDX-License-Identifier: MPL-2.0

//! Optional boot validation of CPU-local interrupt and lock contracts.

#[cfg(feature = "cpu-local-bench")]
use core::hint;
#[cfg(feature = "cpu-local-test")]
use core::sync::atomic::{AtomicU32, Ordering};

use crate::{cpu::CpuId, sync::SpinLock, task};

crate::cpu_local_cell! {
    static DEPTH: u32 = 10;
    static INITIAL: u64 = 0x1357_2468_9abc_def0;
    static WIDE: [u64; 32] = [7; 32];
    static REFERENCE: Option<&'static u64> = Some(&TARGET);
}
static TARGET: u64 = 0x2468;
#[cfg(feature = "cpu-local-test")]
static PHASE: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "cpu-local-test")]
static IRQ_COUNT: AtomicU32 = AtomicU32::new(0);

pub(crate) fn run() {
    assert_eq!(DEPTH.load(), 10);
    assert_eq!(INITIAL.load(), 0x1357_2468_9abc_def0);
    assert!(core::ptr::eq(REFERENCE.load().unwrap(), &TARGET));
    assert_eq!(WIDE.load(), [7; 32]);
    INITIAL.store(u32::from(CpuId::current_racy()) as u64);
    if CpuId::current_racy() != CpuId::bsp() {
        crate::early_println!("CPU-LOCAL-CHECK AP fresh-template relocated-reference");
        return;
    }
    #[cfg(feature = "cpu-local-test")]
    check();
    #[cfg(feature = "cpu-local-bench")]
    bench();
}

#[cfg(feature = "cpu-local-test")]
fn check() {
    crate::timer::register_callback_on_cpu(|| {
        IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
        let wide = WIDE.load();
        assert!(wide.iter().all(|v| *v == wide[0]));
        if PHASE
            .compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            assert!(crate::task::preempt::cpu_local::get_guard_count() > 0);
            crate::early_println!("CPU-LOCAL-MIGRATION-PROBE guarded IRQ");
            let guard = crate::irq::disable_local();
            assert_eq!(DEPTH.checked_add_with(&guard, 3), Some(10));
            PHASE.store(3, Ordering::Release);
        }
    });
    let guard = task::disable_preempt();
    let attempts = core::cell::Cell::new(0);
    assert_eq!(
        DEPTH.fetch_update_with(&guard, |old| {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                assert!(!crate::task::preempt::cpu_local::irq_is_off());
                PHASE.store(1, Ordering::Release);
                let deadline = crate::time::now_ns() + 200_000_000;
                while PHASE.load(Ordering::Acquire) != 3 {
                    assert!(
                        crate::time::now_ns() < deadline,
                        "IRQ deferred under preempt guard"
                    );
                    core::hint::spin_loop();
                }
            }
            old.checked_add(1)
        }),
        Some(13)
    );
    assert!(attempts.get() >= 2);
    assert_eq!(DEPTH.load(), 14);
    DEPTH.store(u32::MAX);
    assert_eq!(DEPTH.checked_add_with(&guard, 1), None);
    assert_eq!(DEPTH.load(), u32::MAX);
    DEPTH.store(0);
    DEPTH.saturating_sub_with(&guard, 1);
    assert_eq!(DEPTH.load(), 0);
    drop(guard);
    let before = crate::task::preempt::cpu_local::get_guard_count();
    let first: SpinLock<u64> = SpinLock::new(1u64);
    let second: SpinLock<u64> = SpinLock::new(2u64);
    let lock = first.lock();
    assert_eq!(
        crate::task::preempt::cpu_local::get_guard_count(),
        before + 1
    );
    assert!(first.try_lock().is_none());
    assert_eq!(
        crate::task::preempt::cpu_local::get_guard_count(),
        before + 1
    );
    let nested = second.try_lock().unwrap();
    assert_eq!(
        crate::task::preempt::cpu_local::get_guard_count(),
        before + 2
    );
    drop(nested);
    drop(lock);
    assert_eq!(crate::task::preempt::cpu_local::get_guard_count(), before);
    let interrupts = IRQ_COUNT.load(Ordering::Relaxed);
    let deadline = crate::time::now_ns() + 20_000_000;
    let mut value = 0u64;
    while crate::time::now_ns() < deadline {
        value = value.wrapping_add(1);
        WIDE.store([value; 32]);
        assert_eq!(WIDE.load(), [value; 32]);
    }
    assert!(IRQ_COUNT.load(Ordering::Relaxed) > interrupts);
    crate::early_println!("CPU-LOCAL-CHECK PASS irq-retry={} irq-count={} overflow saturation guard-accounting wide-cell", attempts.get(), IRQ_COUNT.load(Ordering::Relaxed));
}

#[cfg(feature = "cpu-local-bench")]
fn bench() {
    fn measure(name: &str, mut op_fn: impl FnMut()) {
        for _ in 0..10_000 {
            op_fn();
        }
        for round in 0..5 {
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
            let start = crate::time::read_tsc();
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
            for _ in 0..200_000 {
                op_fn();
            }
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
            let cycles = crate::time::read_tsc() - start;
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
            crate::early_println!(
                "CPU-LOCAL-BENCH {} round={} cycles={} iterations=200000 khz={}",
                name,
                round,
                cycles,
                crate::time::tsc_khz()
            );
        }
    }
    let lock: SpinLock<u64> = SpinLock::new(0u64);
    measure("spin", || {
        hint::black_box(&*lock.lock());
    });
    let irq_storage: SpinLock<u64> = SpinLock::new(0u64);
    let irq_lock = irq_storage.disable_irq();
    measure("spin_irq", || {
        hint::black_box(&*irq_lock.lock());
    });
    measure("preempt", || {
        hint::black_box(task::disable_preempt());
    });
    measure("irq", || {
        hint::black_box(crate::irq::disable_local());
    });
    measure("cell_load_store", || {
        INITIAL.store(hint::black_box(INITIAL.load()));
    });
    measure("cell_add_sub", || {
        INITIAL.add_assign(1);
        INITIAL.sub_assign(1);
    });
}
