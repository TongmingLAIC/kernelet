# Managing supplementary user CPU state

Linux sees a system call from a Linux thread.
Asterinas sees the same call from a guest thread.
Each kernel keeps a place to save the caller's registers.
**Must we copy the entire user CPU state between the two kernels on every syscall?**

## 1. The problem with keeping two copies up to date

### Why does Kernelet have two copies?

In a hardware virtual machine, a user program normally enters its guest kernel directly on a syscall.
The guest kernel saves the caller's registers in its own entry frame.
The host can stay out of the call entirely.

<div class="background">

**Intel hardware virtualization (VMX).**
VMX lets the guest run with its own syscall entry point.
When a VM exit does transfer control to the host, the processor saves selected guest state and loads selected host state using the [virtual-machine control structure (VMCS)](https://cdrdv2-public.intel.com/812396/326019-sdm-vol-3c.pdf#page=9).
These fields include the FS and GS bases.
Software still has to preserve other state, including most general-purpose registers and floating-point registers.

</div>

Kernelet runs the guest kernel inside Linux without VMX.
A guest user program executes `SYSCALL` and lands at **Linux's** entry point.
Linux has already saved the general-purpose registers by the time its [syscall hook](../design/into-user-mode-and-back.md) hands control to the endovisor.

Suppose guest thread A runs on virtual CPU 0.
Its [carrier](../design/carriers.md) C is the Linux thread that runs that virtual CPU (vCPU).
There are now two places to look for A's state.

- **Linux saves state for C.** The syscall entry frame (`pt_regs`) belongs to C's Linux stack.
  Linux also preserves other registers, including floating-point state, when it schedules C.
- **Asterinas saves state for A.** A has a user context that must follow it to any vCPU.
  If A blocks, C can return to userspace running guest thread B.
  A may later resume on a different carrier.

Why can't A simply keep using C's saved state?
As soon as C returns to B, C's entry frame must describe B.
A needs a copy it can take away before that happens.

### Why copy the general-purpose registers?

The syscall number and arguments are already in `pt_regs`.
The guest kernel consumes them immediately and puts the result in the returning thread's register context.
On x86-64 the [entry and return paths](https://github.com/TongmingLAIC/kernelet/blob/be482923fcbeac4168b0fd392c6059d2fff8d824/kernelet/endovisor/carrier.c#L841-L908) move a fixed set of 18 words each way, including the instruction pointer and flags.
The endovisor uses ordinary loads and stores between `pt_regs` and the guest thread's [raw user context](../design/into-user-mode-and-back.md).
Copying this small frame is relatively cheap and lets the guest scheduler switch threads without retaining a pointer into a Linux stack.

### Why does the same approach cost more for other registers?

The bases used for thread-local storage (FS and GS), protection-key permissions (PKRU) and floating-point unit (FPU) state are absent from `pt_regs`.
Copying more words from the entry frame cannot recover them.
The endovisor would have to read special registers or obtain an FPU image, then install the selected thread's values on return.

Even a small value can be costly to switch.
If a user thread changes its protection-key permissions once, restoring host permissions on entry and user permissions on return can require two special register writes on every subsequent syscall.
At the other extreme, an FPU image can span thousands of bytes.
[Earlier Kernelet measurements](../design/proposals/2026-11-09-fpu-state-management.md#problem-and-motivation) found that saving and loading the FPU on every syscall added about 330–340 ns per call compared with doing so on demand.
That figure includes the service and image handling costs in that experiment.

Asterinas calls the first group **essential state** (`UserContext`) and the second **supplementary state** (`SuppUserContext`).
Can we keep the simple copy for essential state and avoid paying the higher cost for supplementary state on every call?

## 2. Our insight — a syscall can leave the owner unchanged

Suppose A has just computed a vector result and makes a syscall.
The guest kernel leaves the vector registers alone and returns to A.
What would an eager save and restore accomplish?
It would copy the result out of the carrier, only to put the same result back on the same carrier.

**As long as the carrier can recover A's latest value, the copy in A's guest context can be stale.**
The important distinction is between Linux switching carriers and the guest switching threads.

```mermaid
flowchart TB
    A["A enters the guest kernel on carrier C<br/>C holds A's latest vector result"]
    A --> R["Guest returns directly to A"]
    A --> H["Linux switches C out<br/>and later resumes C"]
    A --> G["Guest switches from A to B<br/>on the same carrier C"]
    R --> K["A can reuse C's state"]
    H --> K
    G --> S["Save A's result with A<br/>before installing B's state"]
    style K fill:#dcecff,stroke:#2463a6,stroke-width:2px,color:#122b48
    style S fill:#fff1cc,stroke:#936800,stroke-width:2px,color:#332600
```

**Linux switches C out.** Linux may save the vector result in C's own FPU area and resume C on another physical processor.
The endovisor can still recover A's result through C.
Asterinas has no reason to make a second copy just because Linux moved C.

**The guest switches from A to B.** Linux may see C running continuously.
It has no way to know that B is about to use the same vector registers.
The guest must save A's result with A before B takes over.
A can then wake on vCPU 1 without consulting C.

A switch is only one reason to obtain a copy.
A fork may need A's current state for the child even if A keeps running.
Conversely, if `exec` replaces a component in full, saving the discarded value would be wasted work.

## 3. Our solution — save on demand and restore before use

### Track the current copy for each thread

Asterinas keeps a [`CpuSync` for each supplementary component](https://github.com/TongmingLAIC/kernelet/blob/be482923fcbeac4168b0fd392c6059d2fff8d824/kernel/core/src/process/posix_thread/thread_local.rs#L234-L269).
It records whether the latest value is on the vCPU, in the thread's saved context, or in both.
“On the vCPU” means that vOSTD can recover the value through the current carrier, even if Linux has temporarily saved it in memory.

| Guest operation | What [`CpuSync`](https://github.com/TongmingLAIC/kernelet/blob/be482923fcbeac4168b0fd392c6059d2fff8d824/kernel/core/src/process/posix_thread/cpu_sync.rs) does | Where the current value is afterwards |
|---|---|---|
| Read a value | Save it only if the thread's copy is stale. | The thread's copy is current. A current vCPU copy remains valid. |
| Replace a value | Update the thread's copy and discard any older vCPU value. | Thread only |
| Switch the thread out | Save it if the vCPU has the only current copy. | Thread only |
| Enter userspace | Load it only if the thread has the only current copy. The user can now modify it. | vCPU only |

On the common path A enters the kernel with its supplementary state on the vCPU and resumes with it still there.
Neither a guest save nor a guest load is required.
The guest excludes task switches while transferring a value and updating its location.
Linux can still preempt the carrier during that interval.

### Let the endovisor preserve each kind of state in its own way

The guest decides **when a thread needs its own copy**.
The endovisor decides **how to keep the value recoverable until then**.
A host operation may need to displace a register before the guest asks for it.
In that case the endovisor can save it privately without making the guest import it.

| State | What can displace it? | How does the guest obtain it? |
|---|---|---|
| [FS base, GS base and PKRU](#fs-gs-and-pkru) | A host service may need the carrier's own permissions. The carrier may also be scheduled out. | Import a single snapshot of three small values. |
| [Floating-point and vector state](#floating-point-and-vector-state) | Linux may save the carrier's FPU state and defer loading it again. | Request a separate memory image through the FPU services. |

The two groups follow the same ownership rule but have different transfer costs.
Reading a thread's FS base should never require saving its vector registers.
The following sections specify the two interfaces and the conditions under which each can skip a transfer.

## FS, GS and PKRU

On x86-64, the endovisor can leave the user FS and GS bases and the protection-key rights register (PKRU) on the carrier during a syscall.
If vOSTD needs one of these values, it imports all three before replacing any of them.

<div class="background">

**x86-64 user registers.** An instruction with an FS or GS override adds the corresponding base to its memory address.
User programs commonly use FS for thread-local storage (TLS).
The user GS base is distinct from the kernel GS base that Linux uses for per-CPU data.
The 32-bit PKRU controls data access to user pages by [protection key](https://docs.kernel.org/6.16/core-api/protection-keys.html).
With the corresponding CPU features enabled, userspace can execute `WRFSBASE`, `WRGSBASE` or `WRPKRU` immediately before `SYSCALL`.
The kernel's last saved values can therefore be stale.

</div>

### Who owns the current values?

On an [eligible syscall](#eligibility-and-compatibility), the endovisor sets `user_state_live` to 1 in the calling vCPU's record.
While it is set, the carrier owns the current values of all three registers.
The guest must ignore their fields in the raw user context.
The flag stays set after the endovisor has captured the values privately.
It applies only to this group and says nothing about the FPU.

| State during the syscall | Where the latest values live | What the endovisor does on return to userspace |
|---|---|---|
| Live | Hardware on the running carrier | Leave the registers untouched. |
| Captured | The carrier's private snapshot | Restore the three captured values. |
| Imported | Guest vCPU state or a saved thread context | Install the context selected by the guest. |

The first Linux switch-out or call through the host service dispatcher captures all three values and restores the carrier's own PKRU before running the service or switching out.
Subsequent services reuse that snapshot.
The ordinary `user_run` return bypasses the dispatcher.
A call that needs no snapshot can therefore finish without reading any of the three values.

The private snapshot is valid only during the current syscall hook.
Linux can deschedule the carrier or resume it on another processor without changing the guest thread's register values.
If the guest selects a different user thread, it must first take ownership as described below.
The endovisor restores the host's saved bases and PKRU on detach.

### Calling `snapshot_user_state`

The service takes no arguments and operates on the calling carrier's vCPU.
Its function pointer is at byte offset 216 in the x86-64 `klet_services` table.
It uses the C calling convention and returns a 16-byte structure by value.

*Service result and table member in [`endovisor/kernelet.h`](https://github.com/TongmingLAIC/kernelet/blob/be482923fcbeac4168b0fd392c6059d2fff8d824/kernelet/endovisor/kernelet.h#L225-L266), with unrelated members omitted.*

```c
struct klet_user_snapshot {
	u64 fs;
	u64 pkru;
};

struct klet_services {
	// Earlier fields omitted.
	struct klet_user_snapshot (*snapshot_user_state)(void);
};
```

| Value | Location | Meaning |
|---|---|---|
| `user_state_live` | 32 bits at byte offset 20 in `klet_vcpu_rec` | 1 while the carrier owns the group, 0 after import or on a full entry. |
| `fs` | Result offset 0, RAX | User FS base. |
| `pkru` | Result offset 8, RDX | Zero-extended PKRU, or zero when Linux has disabled protection keys. |
| `snapshot_gs` | 64 bits at byte offset 120 in `klet_vcpu_rec` | User GS base from the same snapshot, published before the service returns. |

The vCPU record is 128 bytes and aligned to 64 bytes.
Before reading or replacing any register in this group, vOSTD must follow this sequence on the owning vCPU.

1. Mask virtual interrupts and read `user_state_live`.
   If it is zero, use the guest's current state and skip the service.
2. If it is one, call `snapshot_user_state()` and read `snapshot_gs` from this vCPU's record.
3. Copy all three values into guest vCPU-local storage, then clear `user_state_live` to zero.
   Only now may the caller replace individual values or release the interrupt guard.

The service has no error return.
Zero is a valid register value.
Calling it outside the live interval or reading another vCPU's record provides no valid snapshot.
The caller must consume `snapshot_gs` during the import and cannot retain the record as a thread's saved context.

Masking virtual interrupts prevents a guest task switch during import.
It does not prevent Linux from descheduling the carrier.
The service does not wait for another guest thread, but callers must allow for a pause in host execution.
The endovisor keeps its own saved permissions private.
Clearing a guest-writable flag cannot establish that the host's PKRU has been restored.

### Updating one register

Suppose a thread writes its FS base and PKRU directly, then calls `arch_prctl(ARCH_SET_GS, new_gs)`.
The guest stages the new GS base in the thread's saved state.
Before loading it into the vCPU, vOSTD imports the snapshot.
It then replaces only GS.
On return the thread sees `new_gs` together with the FS base and permissions it set before the call.

Asterinas tracks the three values independently in `CpuSync<FsBase>`, `CpuSync<GsBase>` and `CpuSync<Pkru>`.
A child can inherit its parent's permissions while receiving a different FS base through `CLONE_SETTLS`.
An `exec` clears both bases and restores the guest's initial permissions.
The snapshot service does not define signal-frame contents.

### Eligibility and compatibility

The endovisor can defer this group only on a native 64-bit syscall with guest TLS already installed, FSGSBASE enabled, null host and user FS and GS selectors, an active switch-out notifier and no host tracing.
It still copies the general registers on entry.
Other syscall entries, faults and interrupts from userspace use full snapshots.
A guest must check `user_state_live` on each entry even when the image supports deferral.

While the registers are live, guest kernel code must tolerate arbitrary user bases and permissions.
Guest stacks and the [direct-map aliases used for guest memory copies](../design/what-vostd-adds-on-top.md) use supervisor mappings.
A guest must not assume that the carrier's original PKRU is active when accessing a user mapping.

The image declares support through `boot_requirements` in its [entry table](../design/the-kernelet-abi.md).

| Bit 5, `KLET_BOOT_DEFER_TLS` | Bit 7, `KLET_BOOT_DEFER_PKRU` | Endovisor behavior |
|---|---|---|
| Clear | Clear | Use full snapshots. |
| Set | Clear | Use full snapshots for the older TLS-only image. |
| Clear | Set | Reject image registration with `ENOEXEC`. |
| Set | Set | Allow the combined snapshot on eligible entries. |

An older endovisor rejects an image that requires the unknown bit 7.
This prevents the guest from interpreting an unspecified second return word from a TLS-only host as access permissions.

## Floating-point and vector state

<div class="background">

**x86-64 floating-point state.** The FPU context includes floating-point and vector registers and their control fields.
The size depends on the enabled processor features.
`XSAVE` and `XRSTOR` transfer selected components between registers and a memory image.
A malformed image can fault during restoration, so the contents of an image supplied by a guest matter as well as its size.

</div>

A guest thread can keep using the FPU across many syscalls without vOSTD saving an image.
Linux can save the carrier's FPU registers when scheduling it out and defer loading them when the carrier resumes.
Consequently, even while A owns the vCPU's FPU state, the physical registers may not contain A's values.
Before a guest save or restore, the endovisor must make the carrier's FPU state current under Linux's FPU protection.

Asterinas tracks the whole image with `CpuSync<FpuContext>`.
For example, building a signal frame reads the current image and can require a save even if A stays on the same vCPU.
Signal return can supply a replacement image.
The next user entry must install that image even though the thread has not changed.

### The FPU services

The x86-64 service table contains two C function pointers, `fpu_save` at byte offset 160 and `fpu_load` at byte offset 168.
Both operate on the calling carrier.

*FPU members of [`struct klet_services`](https://github.com/TongmingLAIC/kernelet/blob/be482923fcbeac4168b0fd392c6059d2fff8d824/kernelet/endovisor/kernelet.h#L256-L257).*

```c
void (*fpu_save)(void *area, u64 len);
void (*fpu_load)(const void *area, u64 len);
```

The caller supplies a valid buffer of `len` bytes for the duration of the call.
Use the size and alignment published in `fpu_area_size` and `fpu_area_align` at boot.
The endovisor accepts lengths from `fpu_area_size` through one page.
Neither service retains the pointer or returns a status code.
They complete synchronously, but Linux can deschedule the carrier.

- `fpu_save` requires exclusive write access to the output.
  It writes the current user FPU image and clears bytes that the hardware may leave unwritten.
  A null pointer or out-of-range length leaves the output untouched.
- `fpu_load` requires readable input.
  The endovisor copies it into a private staging page and validates that copy before restoring it.
  A null pointer, invalid length or rejected image causes the endovisor to install initial state.
  Leaving the previous thread's registers intact would expose them to the next thread.

The [current implementation](https://github.com/TongmingLAIC/kernelet/blob/be482923fcbeac4168b0fd392c6059d2fff8d824/kernelet/endovisor/carrier.c#L1889-L2052) uses the enabled x87, SSE, AVX and AVX-512 components that fit its supported layout.
It checks the floating-point control mask and, for XSAVE images, the feature bits, format and reserved header fields.
Its restore mask excludes PKRU, supervisor state and AMX.
This separation matters on signal return. Restoring an FPU image must not silently replace independently managed protection-key permissions.

The FPU services pass through the host dispatcher.
They can therefore cause the endovisor to capture FS, GS and PKRU, but the FPU image has its own lifetime and never travels in `snapshot_user_state()`.
The separate [FPU state management proposal](../design/proposals/2026-11-09-fpu-state-management.md) explores direct saves and restores in vOSTD.
Such a change would still have to preserve the latest carrier state, validate externally supplied images and prevent a failed restore from exposing another thread's registers.

## Extending the design

For each additional component, first identify every writer and the earliest point where the current value could be lost.
If entry code must use the register before it can preserve the user value, keep the eager handoff.
Otherwise, define how the guest can recover the value across host preemption and how it becomes independent of the carrier before a guest switch.

Group values only when they can share a capture point and lifetime at an acceptable cost.
A component with a large image, different validation requirements or a different host owner may need its own service.
Assign a single restore path to each component so that restoring one group cannot undo changes to another.

An extension must specify initial state, inheritance, reset, failure handling and how older images recognize the interface.
Test both a same-thread return that never needs a copy and a blocking call that resumes on another vCPU.
Also test an update to one component while another still has an older saved copy.
Measure the same-thread case to check whether deferral saves work.
In the other two cases, verify each thread's register values before and after the handoff.
