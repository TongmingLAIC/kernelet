# Syscall registers on the carrier stack

By the time the guest kernel handles `getppid()`, Linux has already saved the caller's registers.
The guest kernel reads the syscall number and writes the parent's PID into RAX.
**Can the guest leave the other registers where Linux put them?**

## The problem with copying every syscall frame

A [carrier](../design/carriers.md) is the Linux thread that runs one guest vCPU.
Each carrier can run many guest tasks.

<div class="background">

**Linux: the syscall frame.**
On x86-64, Linux saves the user registers in a `struct pt_regs` on the calling thread's kernel stack.
Linux records the syscall number in `orig_ax` and puts `-ENOSYS` in the return slot, `ax`.
The endovisor intercepts the syscall at this point.
When Linux returns to user mode, the program sees the value in `ax` as its result.

</div>

The simplest implementation gives each guest task a private copy of the registers.
On every syscall, the endovisor copies 15 general registers, RSP, RIP and RFLAGS into the task's `UserContext`.
On return it copies all 18 words back.
That moves 144 bytes in each direction even when the handler changes only RAX.

Now consider a blocking `read()`.
Task A enters the kernel on vCPU 0 and waits for data.
Task B runs on vCPU 0 and makes a syscall of its own.
By the time A wakes on vCPU 1, B has reused the very stack slots that held A's registers.
A pointer into the original stack would now give A someone else's register values.

## The key insight is who can reuse the stack

**The registers belong to A. The stack space belongs to the carrier.**
A needs a private copy when the carrier can reuse that space.

| What happens while A handles a syscall? | What happens to A's register frame? |
|---|---|
| Linux schedules another carrier on this physical CPU. | A's carrier keeps its Linux kernel stack. The frame survives even if Linux resumes the carrier on another CPU. |
| The guest scheduler switches from A to B on the same vCPU. | B can reuse the same carrier stack. vOSTD must save A's frame before the switch. |
| A finishes the syscall and returns directly to user mode. | Linux will restore the same frame. The guest can leave the result there. |

Waiting until A resumes would be too late.
Saving the frame at the guest switch also covers A resuming on a different vCPU.
The syscall handler never has to predict whether it will block.

## Save the registers just before the carrier needs its stack back

A `UserContext` can read its registers from two places.
Its `gp_regs` pointer selects either the carrier's live syscall frame or a saved frame owned by the context.
Both start with the same 15 general registers in Linux register order.
After this prefix Linux stores one word, `orig_ax`.
The saved trap frame stores two, the trap number and error code.
vOSTD accesses RIP, RSP and RFLAGS using the layout of the selected frame.
The endovisor and vOSTD agree on this layout when the host [registers the image](../design/the-kernelet-abi.md#the-three-tables).

### A syscall that returns directly

1. The endovisor restores the syscall number from `orig_ax` to `ax` and points `gp_regs` at the carrier's frame.
2. The guest reads the number through `rax()`. For `getppid()`, it writes the parent's PID through `set_rax()` into that same slot.
3. When the guest asks to enter user mode again, vOSTD sees that this context is still using the carrier frame and keeps its existing registration.
   The endovisor sees that the result is already in place and skips the copy back.

The endovisor still restricts RFLAGS, installs the user segment selectors and disables Linux syscall restart.
Exceptions and virtual interrupts that arrive from user mode still take a full snapshot.

The syscall path also leaves the previous trap number, error code and fault address untouched.
vOSTD checks the return reason before interpreting those fields as an exception.
When kernel code requests a snapshot after a syscall, vOSTD clears the three fields in the copy.
This keeps stale exception details out of the snapshot without writing three zeros on every syscall.

See [Into user mode and back](../design/into-user-mode-and-back.md#coming-back-by-a-system-call) for the handoff.

### A syscall that switches tasks

The scheduler test models a blocking syscall by writing 43 into A's R10 before A sleeps.
Where will A find 43 when it wakes?

```mermaid
sequenceDiagram
    participant A as Task A
    participant V as vOSTD on vCPU 0
    participant F as Carrier 0 frame
    participant S as A's saved frame
    participant B as Task B
    A->>F: Write R10 = 43
    A->>V: Block in the syscall
    V->>F: Read live registers
    V->>S: Save registers including R10 = 43
    Note over V,S: A now uses its saved frame
    V->>B: Switch to B
    Note over B,F: B can now reuse the carrier frame
    Note over A,S: A resumes on vCPU 1
    A->>S: Read R10
    S-->>A: 43
```

Before entering user mode with a saved context, vOSTD registers it in a [vCPU-local cell](vcpu-local-state.md) called `ACTIVE_FRAME`.
The scheduler can then find the one context that may still use this carrier's frame.
The cell points to the context's pinned `RawUserContext`.
The outer `UserContext` owns the allocation and can move within a task without changing that address.
The scheduler only needs to find the allocation, so it takes no reference count.

With virtual interrupts masked, `switch_to_task` clears the registration and saves the live registers into A's own frame.
It finishes redirecting `gp_regs` and copying the values before it releases A for execution on another vCPU.
When A next enters user mode, the endovisor installs A's saved registers on the destination carrier.

The carrier can also change contexts without switching tasks.
Entering user mode with a different context on the same task first saves the previously registered frame.
Dropping a context, for example during `execve`, clears the registration only if it belongs to that context.
A discarded context needs no copy.

## What the Rust interface guarantees

A callback receives `&mut UserContext` in both OSTD and vOSTD.
The difference is who can still access the frame after `run` returns.

In native x86 OSTD the entry assembly saves registers directly in the context's own trap frame.
Its access ends within the exclusive borrow taken by `run`.
By the time the callback starts, moving the context transfers the saved values with it.
Sharing a reference permits reads while Rust excludes a new mutable run.
There is no outstanding scheduler write to that frame.

In vOSTD the callback can still be using the carrier frame.
If A could send the context to another task, the recipient could drop it while A's vCPU still had its address in `ACTIVE_FRAME`.
If A could share a reference, a reader could load the live pointer just before A switched out and use it after B reused the frame.
Even an atomic pointer update would leave that reader holding the old address.

For this reason vOSTD keeps the live `UserContext` task-local with `!Send` and `!Sync`.
The task itself can migrate because the scheduler saves the frame first.
A design that always saved the frame before invoking the callback could retain OSTD's transfer rules, at the cost of copying on every syscall.

A single register access loads the pointer and uses it before the next guest scheduling point.
A [virtual interrupt](../design/virtual-interrupts.md) can request a reschedule in the middle of that access, but its handler resumes the interrupted kernel code.
A Rust reference can live much longer. For example, a caller can borrow the registers, sleep in `read()` and use the same reference after waking on another vCPU.
The API accounts for that difference.

| Operation | Contract |
|---|---|
| Read or write one register, such as `r10()` or `set_rax()` | The access finishes before any guest scheduling point. No reference to the carrier frame escapes. |
| Borrow through `general_regs()` or `general_regs_mut()` | vOSTD first saves a live frame. The reference points into context-owned storage and remains valid across a task switch. |
| Call `snapshot()` | vOSTD saves any live frame and returns an independent copy of the trap frame and stored exception state. This `SavedUserContext` implements `Send` and `Sync`. |
| Call `UserContext::from(saved)` | The receiving task gets a new context with its own pinned storage. |
| Call `ctx.restore(saved)` | vOSTD detaches any live frame and writes the snapshot into the existing pinned storage. |
| Clone a `UserContext` | The clone has independent storage and the same task-local type. |

Asterinas passes a snapshot by value to a new task, which constructs its own `UserContext`.
When a tracer edits a stopped task's registers, Asterinas restores the edited snapshot in place so that resuming the tracee requires no new allocation.
Callers must save and restore live FS, GS and floating-point state separately.

## How much faster is a short syscall?

We ran the repository's `lmbench/process_getppid_lat` workload (`lat_syscall -P 1 null`) on an Intel Xeon 6520P.
Each VM used one KVM vCPU pinned to the same logical CPU.
We rotated the order of the three systems over 12 rounds after a warm-up, booting a fresh VM for each measurement.

| System | Median time per `getppid()` |
|---|---:|
| Linux 6.16 | 87.90 ns |
| Kernelet copying on entry and return | 110.30 ns |
| Kernelet borrowing the carrier frame | 108.15 ns |

The difference between the Kernelet medians was **2.15 ns per call**.
The borrowing version was faster in all 12 rounds.
This measures the entire change, including the extra pointer loads and the two decisions about which frame to use.
The measurements used the benchmark configuration at `1d9024b3a`, before the host kernel debug settings changed.
Both measured Kernelet builds still cleared the three exception fields on syscall entry.
The figures therefore exclude any benefit from skipping those stores.

## How to check the switch path

Run `make -C kernelet/poc sched-migrate` from the repository root.
The test requires three syscalls in order.

1. A task changes a register in the handler on vCPU 0, blocks and resumes on vCPU 1.
   The handler checks the saved registers and returns a result to user mode.
2. The task passes that result back to the kernel.
   The handler checks the result and registers, takes a snapshot, edits a register and restores the snapshot in place.
3. The handler replaces the live context and checks that the old registration is gone before yielding.
   A lower-priority helper on vCPU 1 must run during the yield.
   This prevents an empty run queue from making the test pass without switching tasks.

Run `make -C kernelet/poc sched-fpu` to check general registers, syscall results, XMM registers and TLS across repeated yields on one vCPU.
