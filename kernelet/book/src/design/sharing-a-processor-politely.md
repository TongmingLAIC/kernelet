# Sharing a processor politely

Linux schedules each carrier as an ordinary Linux task. The guest schedules its own tasks on the virtual CPUs those carriers represent. This branch separates those decisions: a guest preemption guard prevents a guest task switch, while Linux remains free to suspend or migrate the carrier. A guest IRQ guard controls ordinary virtual interrupt delivery and does not change Linux's scheduling eligibility.

This chapter describes the integrated benchmark branch, whose image ABI is 65558. It replaces the earlier experiment that mirrored guest critical sections into Linux's preemption count. The parameter `klet_mirror=1` is rejected by this ABI.

## Problem 1: a Linux that does not preempt kernel code

<div class="background">

**Linux: kernel preemption models.** With full kernel preemption, Linux can schedule another task when returning from an interrupt that interrupted preemptible kernel code. With the `none` model, kernel code must reach a scheduling point. Linux's own locks and interrupt handling can temporarily prohibit scheduling in either model. The runtime model matters because a carrier executes guest kernel instructions at kernel privilege.

</div>

The normal benchmark configuration uses Linux's full preemption model. A timer interrupt can interrupt guest code and Linux can schedule a competing task before returning to that code. Guest guard depth does not raise Linux's preemption count. The endovisor retains protection for its own page-table updates, notifier operations and other real Linux critical sections.

The legacy PoC `yield` test deliberately selects `preempt=none`. In that mode the watch timer honors Linux's `need_resched()` request by redirecting to the existing yield stub before entering a guest IRQ handler. The stub runs the scheduling service on the carrier's Linux stack, preserves the interrupted registers, and returns to the interrupted guest instruction. The pending guest IRQ remains available for later delivery. This compatibility path depends on Linux requesting a reschedule; it does not inspect guest guard depth to decide whether Linux may run another task.

The `yield` test compares checksums with and without the watch and checks that a competing Linux process makes progress. It exercises the compatibility path; it is not a performance measurement of full preemption.

## Problem 2: a lock holder loses its processor

Linux may preempt a carrier while its guest task holds a lock. The guest lock remains held, other guest tasks must continue to obey it, and another vCPU may have to wait for the holder to run again. The endovisor does not prevent that host scheduling decision.

The identity and storage of a guest vCPU must survive this pause. Each carrier owns stable backing containing its vCPU record and CPU-local cell template. The endovisor maps that backing into a reserved Linux GS window when the carrier runs and removes the alias when it leaves. The scheduler notifier reinstalls the correct mapping on the destination processor before guest code resumes. GS-relative integer operations therefore refer to the same guest vCPU even after host migration. Borrowed pointers name the stable backing rather than the temporary alias.

These mappings require TLB invalidation and backing-lifetime rules. The implementation in `endovisor/local.c` flushes local translations during alias installation and removal, and synchronously invalidates remote translations before freeing the backing. It rejects kmemleak and `/proc/kcore` configurations, whose remote inspection is outside the supported alias-access protocol.

A preemption guard does not serialize a multi-instruction update against an interrupt handler. Integer CPU-local load, store and wrapping arithmetic use single instructions. Wider copies briefly mask guest IRQs. Checked read-modify-write operations that allow handlers to update the same value must revalidate after interruption, rather than assuming that the guard prevented the handler.

`make -C poc sched-coop` now tests ordinary contention and a task holding a guest guard for 10 ms. It requires an actual host switch-out while guest protection is active, progress by the competing host process, correct guest completion and clean resource teardown. It no longer treats lock-holder preemption as an error or compares mirror-on with mirror-off execution.

## Problem 3: a critical section that never ends

An indefinitely held guest guard can prevent guest task scheduling or RCU progress. It cannot reserve a Linux processor indefinitely on a full-preemption host. This distinction preserves the host/guest scheduling boundary, but it does not make a stuck guest kernel healthy.

The host retains its sandbox termination and eviction mechanisms. The guest retains guard-depth checks, overflow rejection, IRQ state and execution-boundary checks. User entry, idle and scheduling must not publish quiescence while an incompatible guest guard is alive. Removing the host mirror is not permission to remove these guest-side obligations.

Guest kernel interrupt return may schedule at zero guard depth. Scheduling decisions exclude ordinary guest IRQ reentry while manipulating run queues and transferring stack ownership. Each guest task has a separate IRQ stack so an interrupted task can remain suspended across a switch and later resume, including on another guest vCPU. The implementation excludes redirects into a stack whose previous return frame is still live.

These mechanisms do not establish a wall-clock response bound. Long guest IRQ masking, host descheduling and blocking services can all delay guest work. The allocator's independent maintenance entry has its own exclusion and completion protocol; it is not an ordinary device or timer handler and must never borrow live cache state.

## The backstop: do not spin on an absent lock holder

The lock acquisition fast path performs the normal atomic acquisition. Contention uses a separate cold function that periodically calls `vcpu_on_spin`, allowing Linux to run another carrier that may hold the lock. Correctness still comes from the lock's acquire/release operations, not from the host choosing a particular task after this hint.

This approach trades the former host scheduling suppression for possible lock-holder preemption. Uncontended hot loops and heavily contended workloads can therefore move in different directions. CI benchmarks must include SMP contention and scheduling workloads as well as simple lock and CPU-local loops.
