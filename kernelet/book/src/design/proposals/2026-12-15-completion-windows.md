# 2026-12-15 Completion windows for lock holders and virtual interrupts

- Status: Under review
- Author(s): Jianfeng Jiang
- Discussion: See the pull request for this proposal.
- Affected chapters: [Sharing a processor politely](../sharing-a-processor-politely.md), [Virtual interrupts](../virtual-interrupts.md), [Carrier hooks and patch overview](../carrier-hooks.md), and [The kernelet ABI](../the-kernelet-abi.md).
- Implementation or experiments: [Prototype measurements](#validation-and-evidence) on the [experimental guest preemption implementation](https://github.com/asterinas/kernelet-prototype/blob/0d20b7b1c8426749b4aa9a0aedfd06651a6a2ea4/kernelet/vostd/src/task/preempt/cpu_local.rs). The prototype changes are separate from this proposal.

## Summary

Suppose vCPU 0 needs another 12 µs to release a spin lock. If Linux runs another task on its processor now, vCPU 1 may wait milliseconds for the lock. If Linux lets vCPU 0 finish, the other Linux task waits an extra 12 µs plus the cost of handing the processor back.

We propose letting Linux make that tradeoff when it is about to preempt a carrier. A **completion window** gives a running lock holder or virtual interrupt handler a short opportunity to finish. The guest gives up the window as soon as the work is done. The host sets the deadline and limits how much deferral all the carriers in a sandbox can request together.

## Problem and motivation

[Sharing a processor politely](../sharing-a-processor-politely.md) describes a *mirror*. When the guest enters its outermost critical section, vOSTD raises Linux's preemption count and lowers it again on exit. Every such section pays for updating host state, even if Linux never tries to preempt the carrier.

The [generic optimizations experiment](https://github.com/asterinas/kernelet-prototype/pull/50) removes that work. A guest preemption guard keeps the guest scheduler from switching tasks on the vCPU. Linux remains free to preempt the carrier, the Linux task running that vCPU. Both sides of the experiments below use this separation.

This leaves two gaps. A waiter on another processor can keep spinning while the lock holder is off its processor. A virtual interrupt can also stall after the endovisor redirects the carrier to the handler, even before the handler executes its first instruction. In both cases the carrier already has the processor and could make progress by continuing on its current stack. Once Linux has switched it out, a completion window cannot help.

## Proposed change

### Decide when Linux is about to preempt

<div class="background">

**Linux: rescheduling on interrupt return.** Linux sets `need_resched` when it wants the current task to reconsider who should run. On a fully preemptible kernel, returning from a hardware interrupt to preemptible kernel code is one place where Linux can act on that request. Linux normally schedules carriers and ordinary processes in its fair class. Real-time and deadline tasks have higher priority, as do the kernel's internal CPU stopper tasks. The CPU's run queue tracks runnable tasks. Its lock serializes a local scheduling decision with another CPU waking a task on this CPU.

</div>

The prototype handles that interrupt return on Linux 6.12 with `preempt=full`. Acquiring a lock never starts a timer or reserves a budget. The host takes the following steps only with a pending reschedule and a zero Linux preemption count.

1. **Check where execution will resume.** The endovisor checks that the current task is executing a kernelet, that the saved return address is in the guest kernel image and that no fatal signal is pending.
2. **Identify work that could finish.** The endovisor marks virtual interrupt delivery when it redirects the return address. This covers the gap before handler entry. For locks, it reads the guest guard depth in the per-vCPU record, `VcpuRec`. A waiter can hold a guard too. The prototype therefore restricts lock windows to the known owner in the test, vCPU 0. General lock ownership remains an open problem.
3. **Check competing work.** Under the run queue lock, Linux requires a carrier in the ordinary fair scheduling class and rejects deferral if a stop, deadline or real-time task is runnable. The prototype also rejects a carrier subject to a finite CPU quota at any level of its group hierarchy.
4. **Reserve time and resume.** If the sandbox has enough budget, the endovisor arms a high-resolution timer on this CPU at an absolute deadline. Linux leaves `need_resched` set and returns to the same carrier. If any check fails, Linux follows its usual scheduling path.

Hardware interrupts can still arrive. Each subsequent interrupt return rechecks eligibility against the original deadline. The carrier gets at most one window before it actually switches out. Without this rule, a guest that never leaves its critical section could request another window on the very interrupt that ended the first one.

### Give the processor back when the work finishes

Suppose the carrier unlocks 12 µs into a 50 µs window. If the timer alone ends the window, the carrier has another 38 µs in which it could take the next lock. The timer could then preempt it while holding that lock. In an early experiment that relied on the timer alone, all 22 windows observed during the 20 µs lock workload appeared to expire in a later lock acquisition. In each of those later rounds the owner spent at least 1 ms off its processor.

The prototype checks a local grant flag immediately after releasing the test lock and at the tail of a virtual interrupt. The check uses a local load and a branch. It adds no shared atomic read-modify-write to the lock path. Only an active grant calls the host to give up the window. The endovisor cancels the timer and rechecks the scheduling request. Linux may choose the same carrier again. Entering a host service or switching out also ends the window.

For general locks, the proposed place to check is where the outermost guest guard drops to zero and a host call is safe. One guard can span several locks, so this can be later than the unlock that unblocks a waiter. We need to measure that gap before adopting this boundary.

If the guest never cooperates, the host timer ends the window. Higher-priority work can end it sooner. A remote wakeup is subtle because Linux can see the pending `need_resched` and skip sending another interrupt. The prototype publishes the active flag under the run queue lock so a remote CPU waking a higher scheduling class can send a reschedule interrupt even then.

### Limit repeated deferrals across the sandbox

A 50 µs deadline limits one grant. Four vCPUs could each receive a grant in the same millisecond, allowing 200 µs of aggregate deferral across four processors. A carrier that switches out and runs again can also receive another grant. We want the sandbox's allowance to stay the same when it adds vCPUs.

<div class="background">

**Linux: CPU control groups.** The [CPU controller](https://docs.kernel.org/6.12/admin-guide/cgroup-v2.html#cpu) groups tasks for resource accounting and scheduling. Under contention, `cpu.weight` sets a group's relative share. A finite `cpu.max` limits how much CPU time the group may consume in a period. A group can respect both settings and still repeatedly delay another task just as it wakes up.

</div>

The prototype allows each sandbox to reserve **100 µs per fixed 1 ms period**. Before granting 50 µs, the host atomically updates the period number and the amount reserved together. After two such grants, all carriers in that sandbox must wait for the next period to obtain another. A request that observes a newer period during a retry must fail, since writing the old period back would lose reservations made by another CPU.

Returning after 12 µs still consumes the full 50 µs reservation. This keeps the completion path free of a second shared update. Linux charges the carrier for its actual execution as usual. The reservation controls how often Linux may defer a scheduling decision. It gives the sandbox no additional CPU entitlement.

## Alternatives and tradeoffs

**Keep the mirror or allow ordinary preemption.** The mirror protects a wider set of critical sections and already has a watch timer. Keeping it retains the host updates on every outermost entry and exit. Removing it without further changes avoids the window machinery and gives competing host tasks the earliest opportunity to run. That is the control in the measurements below.

**Help the owner after it loses the processor.** A spinning guest can use the existing `vcpu_on_spin` service. Similarly, [KVM can report that a vCPU was preempted](https://docs.kernel.org/6.12/virt/kvm/x86/msr.html), so a guest can adapt how it waits. In a separate prototype we tried preferring the owner when Linux selected a task within its CPU group. The owner still had to be [eligible for fair scheduling](https://docs.kernel.org/6.12/scheduler/sched-eevdf.html) and its group had to win the processor first. With two other carriers in the group and a competing sibling group, the hint changed 28 selections in 768 rounds. Lock acquisition P99 stayed near 31 ms. This approach also needs a waiter to identify the dependency. A virtual interrupt has no such waiter.

**Run interrupt work in a separate context.** A host could run a short callback inline and hand unfinished work to a worker when its budget expires. This requires a way to suspend the callback and resume it on the right stack, including any interrupted outer handler. Kernelet already has a schedulable carrier. On expiry Linux can switch it out and later resume the same stack through the ordinary scheduler. This also works for a lock holder outside an interrupt.

**Tell the host before it switches the vCPU out.** [Uhlig et al.](https://www.usenix.org/legacy/publications/library/proceedings/vm04/tech/full_papers/uhlig/uhlig_html/index.html) studied deferring preemption until the guest releases its last lock. [Enlightened critical sections](https://www.usenix.org/conference/atc18/presentation/kashyap) exchange scheduling hints between guest and hypervisor across several kinds of critical section. Kernelet can reuse its guest guard depth and the endovisor's interrupt redirection point. The main question is how selectively those signals can identify work worth delaying a Linux task for.

## Implementation and integration

The prototype's additional Linux patch changed six files on top of the carrier patches, with 83 lines added and 3 removed. The endovisor, vOSTD and benchmark changes are outside that count.

| Linux files | Added / removed | Responsibility |
|---|---:|---|
| `kernel/entry/common.c` | 24 / 2 | Consult the carrier on interrupt return and preserve Linux's interrupt-exit checks. |
| `kernel/sched/core.c` | 36 / 1 | Check competing tasks, publish active windows, notify remote CPUs of urgent wakeups and clear inherited state on fork. |
| `kernel/sched/fair.c` | 16 / 0 | Check for finite bandwidth along the carrier's group hierarchy. |
| `include/linux/kernelet.h`, `include/linux/sched.h`, `kernel/sched/sched.h` | 7 / 0 | Declare the hook, task flag and scheduling helpers. |

The endovisor owns the deadline, the reservation and revocation. Guest-writable flags can guide a decision but cannot authorize or extend a window. A production implementation should first tie interrupt eligibility to a host-recorded delivery and its lifetime. It should enable lock windows only after it can exclude known waiters and handle nested guards safely.

If accepted, update the scheduling and interrupt chapters and specify the shared record and completion call in [Endovisor interfaces](../../endovisor/README.md). Define who writes each field, when it becomes invalid, how a stale completion is ignored and how incompatible images are handled. The [vOSTD API](../../vostd/README.md) should document which guard exits may enter the host and reschedule. Check both sides against matching record layouts and exercise completion racing with timeout, migration and teardown.

## Validation and evidence

The prototype ran in QEMU/KVM with the same Linux 6.12 image and `preempt=full` in both configurations. The VM ran on four host CPUs. Inside the VM, the Linux kernel hosting the kernelet scheduled the carriers and their competitors. **Windows disabled** lets Linux preempt the carrier normally. **Windows enabled** allows up to 50 µs per grant with early return on completion. Each range spans the percentiles from two independent boots. These are synthetic contention experiments. They do not compare against the mirror.

### Two guest threads contending for one spin lock

In the `held-sibling` test, the owner runs on vCPU 0 and the waiter on vCPU 1, with their carriers pinned to different Linux CPUs. A Linux fair task in a sibling CPU group competes with the **owner** on its CPU. In each round the owner waits for a confirmed failed acquisition by the waiter, then performs the specified work while holding the lock. The benchmark estimates that work by subtracting time the owner spent off CPU in guest mode.

The table measures the **waiter's wall time from attempting to acquire the lock until it succeeds**, including any time lost to host scheduling. Each boot ran 2,048 rounds.

| Owner's work after contention | Waiter percentile | Windows disabled | 50 µs window, returned at unlock |
|---|---:|---:|---:|
| 20 µs | P99 | 23.20–25.48 µs | 20.43–21.07 µs |
| 20 µs | P99.9 | 9.64–10.90 ms | 24.47–26.09 µs |
| 50 µs | P99 | 3.16–5.34 ms | 50.47–51.98 µs |
| 200 µs | P99 | 9.60–9.94 ms | 9.03–9.18 ms |
| 1 ms | P99 | 11.66–12.45 ms | 11.69–12.46 ms |

With 20 µs of work, only 20 of 4,096 waits lasted at least 1 ms with windows disabled. P99 misses those stalls. With 50 µs of work, 51 waits reached 1 ms. Enabling windows eliminated waits of that length in these 8,192 short rounds. With 1 ms of work, about 94% of grants expired before unlock and P99 barely changed.

### A virtual interrupt and a host task woken by the same event

In the `irq-entry-fair` test, the endovisor redirects the carrier to a virtual timer interrupt and simultaneously wakes a Linux fair task in a sibling group on the same CPU. The guest callback does about 20 µs of work. Both measurements start at **redirection**. The guest timestamp marks the end of the simulated work. The host task reads the clock in user space immediately after `sigwaitinfo()` returns. Each boot ran 512 events.

| Time from interrupt redirection | Windows disabled | 50 µs window, returned at handler exit |
|---|---:|---:|
| Guest callback work complete, P99 | 87.40–88.03 µs | 23.73–27.01 µs |
| Host task back in user space, P50 | 4.42–4.49 µs | 26.88–27.15 µs |

The host task waited about 23 µs longer at the median. For a longer handler that cost can buy very little. In a separate run with two vCPUs each executing 200 µs callbacks, guest P99 stayed near 270 µs while host P50 rose from about 5 µs to 57 µs.

### Cost and limits

Granting a window took about 0.9 µs at the median. Revoking it early took another 1.0–1.1 µs on the host. Together these two measured intervals accounted for 0.014–0.017% of one CPU's elapsed time in the short lock tests and 0.165–0.172% with a competing wakeup on every short interrupt. These figures exclude rejected requests, stack switches, remote interrupts and scheduling. The uncontended test lock cost 15.47 timestamp-counter ticks per operation at the median with and without the local release check. This experiment cannot establish the cost of checking every outermost guard in a general workload.

The limits apply to **authorized deferral**. Adjacent fixed periods allowed reservations totaling 200 µs within a sliding 1 ms interval. In a separate KVM stress run a timer callback arrived 916.86 µs late. The measurement cannot distinguish a delay in the outer VM scheduler from late interrupt delivery inside the VM. A 50 µs grant therefore gives no hard bound on wall-clock latency.

## Open questions

- Can we identify short work without adding shared writes to every lock operation? Compare a general guard exit with the known-owner test under nested locks, spinning waiters and real workloads.
- How should vCPUs share the budget? With the allowance reduced to one grant per millisecond, a long handler took 987 grants while a short one received 37 in one run. The short handler's P99 rose from roughly 90 µs to 97 µs. Compare fair allocation and a rolling limit under sustained contention.
- How much host delay is acceptable? Before enabling windows by default, measure timer lateness on physical hosts and wake a remote real-time task after admission. Check that urgent work can revoke the window and that long handlers, uncooperative guests and quota changes cannot evade host policy.

## Decision and follow-up

Pending review. The measurements support further work on short, identifiable critical sections. The benefit for general locks and the acceptable cost to other Linux tasks remain open.
