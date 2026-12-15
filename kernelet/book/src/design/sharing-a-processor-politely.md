# Sharing a processor politely

Suppose task A on vCPU 0 takes a spin lock. Task B is runnable on the same vCPU. A timer interrupt arrives just as a Linux process on the same physical CPU wakes up. Which of the three can run?

The timer handler can run because the lock disables guest preemption and leaves virtual interrupts enabled. The handler can request a switch to B, but B must wait until A releases the lock and the guest scheduler checks the request. Linux can run its own process at any point that host preemption is allowed, even halfway through the timer handler. When Linux schedules the carrier again, the same vCPU continues where it stopped.

## What each scheduler owns

Linux schedules one carrier per vCPU. The guest scheduler chooses which guest task runs on that vCPU. Keeping a task on a vCPU is enough to protect a guest CPU-local reference against task migration. It does not require keeping that vCPU on a physical CPU.

| Guest state | Can a virtual IRQ handler run? | Can the guest scheduler switch tasks? | Can Linux preempt the carrier? |
|---|---|---|---|
| Ordinary guest kernel code | Yes | Yes | Yes |
| Guest preemption guard, including an ordinary spin lock | Yes | No | Yes |
| Local virtual IRQs masked, with or without a preemption guard | No | No | Yes |
| Inside a virtual IRQ handler | No nested handler | No | Yes |

The table assumes a valid guest stack and a host context where Linux permits preemption. A host service follows Linux's own locking and interrupt rules. A guest lock shared with an interrupt handler must mask local virtual IRQs, or the handler could spin waiting for the interrupted task to release the lock.

This division gives the guest the same scheduling boundary as a virtual machine. Entering and leaving a guest critical section changes only guest state. The guest neither updates a Linux preemption counter nor calls a host service on unlock. Even an indefinitely long guest critical section cannot claim a physical CPU by keeping a guard alive. The tradeoff is that the guest cannot bound lock hold time or interrupt latency in wall-clock time.

## Why the host needs full preemption

A carrier is a Linux task. A tenant application runs in user mode. When it makes a system call, Linux enters kernel mode and the carrier hook switches to a kernelet stack to run the guest kernel. Changing the stack leaves the processor in kernel mode. Linux sees the same task executing kernel code until the return to user mode, even if the guest changes tasks many times in between.

<div class="background">

**Linux: preemption models.** A scheduler tick or a wake-up can set Linux's reschedule flag. On the project's Linux 6.12 kernel, `preempt=full` lets Linux act on that flag on return from an interrupt that interrupted preemptible kernel code. Under `none` and `voluntary`, kernel code can keep running until it blocks, reaches a suitable scheduling point or returns to user mode. The voluntary model adds scheduling points in Linux code. A kernel built with `CONFIG_PREEMPT_DYNAMIC` can select its model at boot.

</div>

Consider a guest system call that loops forever, calls no host service and never returns to user mode. A Linux timer interrupt still runs under all three models. With `none` or `voluntary`, interrupt return can take the processor straight back to the same loop indefinitely. Switching between two guest tasks would still leave the carrier running. Full kernel preemption lets Linux switch the carrier out on interrupt return.

The endovisor checks `preempt_model_full()` at module initialization and refuses to load with `EOPNOTSUPP` if the check fails. The supplied Linux configuration defaults to full preemption. Keep that model active for the lifetime of the module. The check runs at load time and cannot prevent an administrator from changing the model later on a kernel that allows runtime changes.

## When the lock holder is off CPU

Now suppose a task on **another** vCPU tries to take A's lock while Linux has scheduled A's carrier out. Every failed spin consumes processor time without bringing the unlock any closer. The same delay can affect work waiting for an interrupted virtual IRQ handler. A guard guarantees guest scheduling semantics, not a deadline for either operation.

The spin lock has a slow path for this case. After 1,000 unsuccessful spin iterations, vOSTD calls `vcpu_on_spin`. At most once per Linux jiffy per calling vCPU, the endovisor looks for a runnable sibling carrier that is off CPU and calls Linux's `yield_to()` for it. The candidate might hold the lock. The endovisor does not track ownership, Linux may decline the hint, and the lock must work in either case. No part of the host's preemption decision depends on the guest's guard count.

The carrier's Linux preemption notifier accounts for time spent off CPU while running guest kernel code in `stolen_ns`. On switch-in it also arms the watch timer on the destination processor. This lets the guest measure an interruption and receive future ticks even after migration. It gives the carrier no scheduling preference.

## Checking the boundary

- `make -C poc sched-preempt` queues a peer on the lock holder's vCPU and runs Linux competitors. It checks that Linux takes the carrier off CPU both with virtual IRQs masked and with only the lock held. Timer callbacks wait for unmasking, then run inside the lock. A deliberately long callback checks that Linux can also preempt the handler. The peer runs at a guest scheduling point after unlock.
- `make -C poc yield` boots the same host kernel with each preemption model. It checks rejection of `none` and `voluntary`. Under `full`, a long computation under a guest guard shares a CPU with a Linux process that computes the same checksum. The test checks progress, off-CPU time and the result of the computation.
