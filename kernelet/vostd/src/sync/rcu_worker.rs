// SPDX-License-Identifier: MPL-2.0

//! Executes completed RCU batches outside scheduler and idle contexts.

use alloc::collections::VecDeque;

use super::{rcu::Callbacks, LocalIrqDisabled, SpinLock, WaitQueue};
use crate::{
    prelude::*,
    task::{Task, TaskOptions},
    utils::Once,
};

static PENDING: SpinLock<VecDeque<Callbacks>, LocalIrqDisabled> = SpinLock::new(VecDeque::new());
static READY: WaitQueue = WaitQueue::new();
static WORKER: Once<Arc<Task>> = Once::new();
static DEFAULT_TASK: SpinLock<Option<Arc<Task>>, LocalIrqDisabled> = SpinLock::new(None);

/// Prepares the default worker before allocation pressure or lazy FIFO setup.
pub(crate) fn prepare_default() {
    let task = Arc::new(
        TaskOptions::new(|| run())
            .build()
            .expect("cannot allocate RCU worker stack"),
    );
    *DEFAULT_TASK.lock() = Some(task);
}

/// Takes the prebuilt worker for a scheduler that accepts plain tasks.
pub(crate) fn take_default() -> Arc<Task> {
    DEFAULT_TASK
        .lock()
        .take()
        .expect("missing default RCU task")
}

/// Publishes a worker after its scheduler is installed, then wakes queued work.
pub(crate) fn install(task: Arc<Task>) {
    let mut installed = false;
    WORKER.call_once(|| {
        installed = true;
        task
    });
    assert!(installed, "RCU worker already installed");
    // A custom scheduler replaces the default task. Release its unused stack
    // after dropping the queue-independent setup lock.
    let unused_default = DEFAULT_TASK.lock().take();
    drop(unused_default);
    let pending = !PENDING.lock().is_empty();
    if pending {
        wake_worker();
    }
}

/// Queues a completed batch without executing a destructor on the caller's stack.
pub(crate) fn submit(callbacks: Callbacks) {
    if callbacks.is_empty() {
        return;
    }
    PENDING.lock().push_back(callbacks);
    wake_worker();
}

fn wake_worker() {
    if let Some(worker) = WORKER.get() {
        // Starting is idempotent; install also checks work queued before it.
        worker.start();
        READY.wake_one();
    }
}

/// Processes batches with no queue lock or IRQ guard held during callbacks.
///
/// The scheduler must run this entry as an ordinary task. Individual callbacks
/// may sleep; progress of later callbacks requires earlier callbacks to return.
pub(crate) fn run() -> ! {
    // An upper-kernel oops catcher must not silently terminate the executor
    // while completed callbacks remain queued forever.
    let _abort_on_unwind = crate::panic::PanicGuard::new();
    loop {
        let callbacks = READY.wait_until(|| PENDING.lock().pop_front());
        for callback in callbacks {
            callback();
        }
    }
}
