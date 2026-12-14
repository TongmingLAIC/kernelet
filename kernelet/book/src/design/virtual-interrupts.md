# Virtual interrupts

Linux owns physical interrupts. The guest kernel receives virtual timer, reschedule and console events through a pending word and controlled guest entry points. In this branch, delivering an interrupt and switching a guest task are separate decisions: a guest preemption guard permits ordinary interrupt handlers but prevents guest task switching. Only the guest IRQ mask defers ordinary handlers. Linux can independently schedule the carrier in either case.

This chapter describes the integrated ABI 65558 branch. Concrete structures and entry points are declared in `endovisor/kernelet.h` and `vostd/src/abi.rs`.

## Bits in a record

Each vCPU has stable backing for its shared record. The host atomically sets bits in `pending`; the owner consumes them and dispatches handlers. TICK denotes the watch period or an idle return, KICK asks the guest scheduler to reconsider runnable work, and CONSOLE reports queued serial input on vCPU 0. The LINES summary bit is reserved.

Pending bits coalesce events. Separate kernel and user sample counters retain timer accounting when multiple samples arrive before one TICK is dispatched. The guest drains those counters and charges the appropriate CPU clocks. An idle return checks deadlines without inventing CPU time. Deferred softirq work is woken by the first-level handler and runs through the existing guest daemon.

The guest derives jiffies from the timestamp counter. Counting only delivered ticks would lose elapsed time while Linux did not schedule the carrier. Interrupt handlers and CPU time accounting nevertheless distinguish elapsed time from actual watch samples.

## The watch timer

<div class="background">

**Linux: timers and preemption notifiers.** A hard pinned high-resolution timer runs its callback in interrupt context on its assigned CPU. Linux publishes interrupted registers to that callback. Changing the saved return state can redirect execution after Linux finishes handling the interrupt. A preemption notifier supplies task switch-in and switch-out callbacks; the endovisor uses them to install the correct GS alias and maintain its per-CPU watch state when carriers migrate.

</div>

The watch raises TICK at its one-millisecond period and then considers delivery. The notifier and guest-entry paths arm it while a carrier runs. Kicks can request an earlier firing without advancing the periodic accounting deadline.

A register snapshot is eligible for an ordinary kernel upcall only when it names a running carrier in guest image text, outside a host service, with ordinary guest IRQs unmasked. Guest preemption depth is not a delivery gate. Stack ownership and return-frame checks must also permit redirection. Otherwise the event stays pending.

On full-preemption Linux, host scheduling follows Linux's ordinary interrupt-return rules. The legacy PoC running with preempt=none instead uses a host-requested yield stub when Linux has need_resched set. That compatibility action preserves pending guest events and does not make a guest guard a Linux scheduling prohibition.

## The upcall

<div class="background">

**x86-64: interrupt return frames.** The legacy IDT return path restores RIP, CS, RFLAGS, RSP and SS using IRETQ. A redirected entry must preserve the interrupted registers and the exact frame until restoration completes. Restoring registers and then accepting another entry into the same frame would corrupt the interrupted computation. This branch supports the legacy frame protocol and rejects FRED; other entry architectures need a separate implementation.

</div>

Every guest task owns a normal stack and a separate 256 KiB interrupt stack. The guest publishes their bounds together. For an eligible upcall, the host places an interrupt return frame on that task's interrupt stack and redirects to the guest entry. The assembly saves the general registers, clears the direction flag before Rust executes, and restores the saved frame when the interrupted task resumes.

The normal stack still needs the Linux interrupt-entry reserve, currently 16 KiB. A separate guest interrupt stack does not make an exhausted normal stack safe. Before task initialization, bootstrap uses the carrier's maintenance stack and cannot schedule another guest task from that return path.

The host refuses ordinary redirection while SP remains on the published interrupt stack. This includes the restoration tail after handler state has been cleared but before IRETQ. If the guest scheduler suspends an interrupted task, its saved frame stays with that task's stack until the task resumes. On migration, the resumed task publishes its stacks on the destination vCPU before further delivery.

The allocator also has a separate maintenance entry for returning cached backing. It is not an ordinary guest timer/device handler. Cache-busy and maintenance-active state, stack exclusion and completion tickets keep it from borrowing cache storage owned by interrupted guest code. Both entry protocols must exclude a frame still being restored.

## Preemption inside a scheduling decision

A timer callback can request a guest reschedule while a guest task is protected. The request remains set until a legal scheduling decision handles it. Request publication is distinct from permission to switch tasks.

Runqueue selection, ownership transfer and context-switch preparation execute under the scheduler's guest IRQ transaction. A nested handler cannot observe a half-completed scheduling decision. User-register and VMAR scheduling state use shared synchronization rather than borrowing the interrupted task's ThreadLocal.

The guest may reschedule on interrupt return only at zero preemption depth and an appropriate IRQ state. RCU readers and ordinary spin locks contribute guest protection. Counter overflow is rejected while preserving a nonzero protected state; it cannot temporarily publish quiescence and then discover the overflow.

## Interrupts off, and guards

A preemption guard prevents switching the guest task on its vCPU. It does not defer ordinary interrupt handlers, and it does not raise Linux's preemption count. The host may pause or migrate its carrier while that guard remains alive.

An IRQ guard masks ordinary virtual interrupt delivery and also prevents guest task switching for the protected interval. It leaves physical Linux interrupt handling and host scheduling independent. Nested and non-stack-order guard releases restore the original enabled state only after the final owning guard is gone.

Consequently, a preemption guard is insufficient protection for a multi-instruction CPU-local update or a mutable borrow that a handler might access. The CPU-local implementation uses single-instruction integer operations, explicit short IRQ masks for multiword copies, or revalidation where a checked update spans instructions. A guard that pins a guest vCPU does not pin a particular physical Linux CPU.

## Delivery at the end of a critical section

Unmasking guest IRQs provides an opportunity to drain pending events. Dropping a guest preemption guard can make a retained scheduling request actionable, but must not be the only opportunity to run ordinary handlers: they were already eligible while that guard was held.

Internal CPU-local copies use a short mask whose restoration does not recursively dispatch pending callbacks. Those helpers are used within dispatch and guard code itself. Pending work remains for an outer unmask or a later host interrupt opportunity. Public execution boundaries preserve their own dispatch and scheduling obligations.

The guest verifies that user entry carries only its own expected IRQ guard. Idle and context-switch boundaries reject incompatible guard state rather than reporting a false RCU quiescent state. These checks replace the prototype's separate held-spin-lock counter.

## Delivery on the return from user mode

A pending event observed while the carrier executes guest userspace requests the Linux return hook. The hook enters guest event handling before returning to userspace. The publication and pending checks on both sides of user_run preserve notifications racing with that transition.

All syscalls use ordinary guest dispatch in this branch. There is no direct-result descriptor that lets the host answer getppid without entering the guest. TLS, address-space and FPU restoration must remain correct on ordinary returns, rejected returns, signals and termination paths.

## The kick's interrupt

A remote sender atomically publishes its request and then wakes or kicks the target carrier. A running carrier can receive an early watch firing; one blocked in idle must be woken. The request remains authoritative when delivery is temporarily unsafe.

The idle-entry handshake checks both pending bits and the guest scheduling-request state. A KICK already consumed by a handler can still have left runnable work, so an empty pending word alone does not authorize sleeping. The private idle task rechecks work after a service return.

## When a bit is delivered

An eligible kernel interruption enters through the task's interrupt stack. A pending event at a user transition enters through the Linux return hook. An IRQ unmask or idle return can drain retained work synchronously. Each route preserves the distinction between executing a handler and switching a guest task.

Delivery can be delayed by guest IRQ masking, an active return frame, a host service or Linux not scheduling the carrier. The implemented checks and targeted tests cover specific interleavings; they do not establish a wall-clock bound for arbitrary host load, stack exhaustion or allocation pressure.
