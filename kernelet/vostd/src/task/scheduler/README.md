# vOSTD task/scheduler

The scheduling interface and FIFO implementation select runnable guest tasks for the vCPUs.

`idle_test.rs` is a cpu-local-test fixture selected by `fifo-idle-test` on the boot command line, before upper-kernel initialization. It checks the real default FIFO with three vCPUs: cross-CPU wake of the only runnable task and an independent watchdog.

An empty queue uses a private idle task, preallocated before upper-kernel initialization. Its stack is 256 KiB per vCPU in the current build, plus task metadata. Switching to it releases the parked task for cross-CPU wakeup. The private task never enters the injected scheduler's runqueue.

The same test module also accepts `fifo-rcu-block-test`. A test-only barrier makes CPU 0 complete a grace period from its private idle task while another CPU holds a mutex needed by the retired value. A schedulable RCU worker executes the destructor. The observer requires its task to be dequeued and its running ownership cleared before allowing the mutex holder to unlock; the destructor must then complete.

Ordinary interrupt return may request a switch after handler scopes end. The scheduler protects request revalidation, runqueue selection and context transfer with one IRQ guard; explicit yield, park and exit retain their unconditional decisions. Low-stack and migrated-upcall coverage remains experimental.

ABI 65549 gives every Task, including private idle tasks, a second 256 KiB stack for interrupt frames. Both bases are published under the scheduler IRQ guard before unmasking. The task retains both mappings while suspended. The current host stack-pool allowance includes both task stacks and the extra private idle contexts.
