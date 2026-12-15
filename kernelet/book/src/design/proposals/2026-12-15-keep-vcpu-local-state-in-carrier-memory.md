# 2026-12-15 Keep vCPU-local state in carrier memory

- Status: Under review
- Author(s): Jianfeng Jiang
- Discussion: [PR #55](https://github.com/asterinas/kernelet-prototype/pull/55)
- Affected chapters: [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md), [Virtual interrupts](../virtual-interrupts.md), [Sharing a processor politely](../sharing-a-processor-politely.md), [The kernelet ABI](../the-kernelet-abi.md)
- Experiments: [Five x86-64 prototypes](#what-the-prototypes-cost)

## Which task is current?

Suppose two sandboxes each have one vCPU. Linux runs their carriers, A and B, in turn on the same host CPU. Both guests call their processor vCPU 0. Both use `CURRENT_TASK_PTR.load()` in `vostd/src/task/processor.rs` to find the guest task running on it. When Linux switches from A to B, how does that same load find B's task?

Today, each sandbox has its own array for `CURRENT_TASK_PTR`. On every load, vOSTD temporarily prevents the guest scheduler from moving the caller, finds the current vCPU ID through the Linux task, and uses it as the array index. Even a sandbox with one vCPU pays for this lookup.

[PR #45](https://github.com/asterinas/kernelet-prototype/pull/45) moves the work to the Linux context switch. It gives each host CPU a fixed range of virtual addresses and maps the running carrier's variables there. A load takes one instruction. Changing carriers requires changing the mappings and invalidating cached translations. With 64 carriers taking turns on one CPU, the time per handoff grew from **0.305 µs to 2.029 µs** in the empty-workload test. Every handoff pays that cost, even if the guest never reads a CPU-local variable during its turn.

We propose keeping each carrier's variables at stable addresses for the carrier's lifetime and changing **one pointer and two 32-bit values** on the host CPU. The pointer selects the carrier's variables. The two values let vOSTD disable guest preemption or mask virtual interrupts without first looking up a CPU-local variable. In the same test, a handoff took **0.322 µs**. The price is an extra load and a short protected interval for an ordinary access.

## Where A's variables live

<div class="background">

**x86-64: GS-relative addressing.** Linux sets the kernel GS base to the start of the current host CPU's per-CPU area. An instruction that reads `gs:[4096]` reads memory 4096 bytes into that area. The same instruction on another host CPU reads that CPU's own copy. A GS slot is just a field at an agreed offset in this memory.

</div>

![Linux current_task leads through task_struct.carrier_hooks to the hooks embedded in klet_carrier. Its vrec and the GS pointer both point to A's vCPU-local memory. The two live GS words share one saved u64 in A's first page.](2026-12-15-keep-vcpu-local-state-in-carrier-memory.png)

Follow the top row. Linux's `current_task` points to the carrier's `task_struct`. Its `carrier_hooks` points into a `klet_carrier` object. The endovisor can recover that object from its embedded hooks. The object's `vrec` field points to a **separate allocation** owned by A. This is A's vCPU-local base address.

The first page starts with the vCPU record, `VcpuRec`. After that page, the endovisor copies the initial values of the guest's static `cpu_local_cell!` variables from the image's `.cpu_local` section. Each variable has the same offset within every copy of that image's template. The allocation stays in place until the carrier and all remaining users have released it.

The green arrows explain the shortcut. While A runs, the pointer at `GS.base + 4096` has exactly the value of A's `vrec`. If a variable starts 24 bytes into the template, the guest reads it as follows, with protection omitted for the moment.

```text
base  = load_pointer(GS.base + 4096)
value = load_u32(base + 4096 + 24)
```

The two occurrences of 4096 have different origins. The first locates a pointer on the host CPU. The second skips the record page in A's allocation. The second load reads the value itself. The guest can now load A's `CURRENT_TASK_PTR` without looking up the Linux task or reading a vCPU ID.

This change covers static copyable cells. The prototype keeps `cpu_local!` objects in arrays, including those that support `get_on_cpu(id)`. A remote CPU raising a virtual interrupt still updates the target vCPU record's atomic `pending` field. It never follows its own GS pointer to find the target.

## What changes on a switch?

Only the two orange fields in the figure need saving. The guest updates them in place while A runs, so A's saved copy can be stale. Once A leaves the CPU, its saved copy is authoritative.

| What Linux does | Base pointer on this host CPU | Where the latest control state lives |
|---|---|---|
| Runs A | A's base | A's two live GS fields |
| Switches A out | Cleared after saving A | A's record page |
| Switches B in | B's base, published after restoring B | B's two live GS fields |
| Later resumes A on another CPU | A's base on the new CPU | The new CPU's two live GS fields |

The endovisor saves and restores the adjacent fields as one aligned `u64`. It excludes local host hardware interrupts while it changes the fields and the pointer together. Otherwise an interrupt could observe A's pointer alongside B's control state. The first attachment installs the initial state before guest entry. Detachment clears the pointer before the allocation can be freed. When the pointer is null, the control fields have no owner and readers must ignore them.

Ordinary cells stay in A's allocation throughout. The handoff touches the same amount of state whether A has ten cells or ten thousand. It requires no page-table update and reserves no general-purpose register.

### Why an aligned load still needs protection

Moving **a carrier between host CPUs** preserves its vCPU-local base. Moving **a guest task between vCPUs** changes which base the task should use. Consider a guest with two vCPUs.

1. A task on vCPU 0 loads the base pointer for vCPU 0.
2. A host timer interrupt causes the endovisor to enter a guest interrupt handler. The guest scheduler switches tasks. The interrupted task eventually resumes on vCPU 1.
3. Its saved register still contains vCPU 0's base. A store through that pointer now writes the wrong vCPU's copy.

A naturally aligned 1-, 2-, 4- or 8-byte integer store on x86-64 completes without tearing. That guarantee covers step 3 alone. For a standalone integer access, the prototype saves the host interrupt-enable flag, masks local hardware interrupts across the pointer load and the memory operation, then restores the previous setting. The interval must contain no host service, yield or other scheduling point. Disabling Linux preemption alone would still allow the interrupt in step 2.

A **guest preemption guard** keeps the calling guest task on its vCPU. Its contract still allows a local interrupt handler to touch the same cell. A **guest IRQ guard**, returned by `irq::disable_local()`, also blocks local virtual interrupt delivery. Code borrowing a local value can keep the reference only for the lifetime of that IRQ guard. Multiword copies and updates that can race with a handler must exclude that handler for the entire operation. The standalone integer benchmark below assumes neither guard is already held.

## Why give two fields direct access?

The guest needs to change its preemption and interrupt state *to establish protection*. Making these operations go through the ordinary two-step lookup would make every guard pay for protecting that lookup. The endovisor also needs to inspect both fields before redirecting the running carrier to a guest interrupt handler.

| Live field in the prototype | Bit 31 | Bits 0–30 |
|---|---|---|
| `GS.base + 4104`, `preempt_info` | 0 if the guest has requested rescheduling | Number of live guest preemption guards |
| `GS.base + 4108`, virtual IRQ state | 1 while delivery is explicitly masked | Number of live guest IRQ guards |

Each count belongs to one vCPU. A GS-relative read-modify-write instruction updates a count without a local handler intervening between the read and write. This relies on a single running carrier owning those fields. Remote writers must use the separate pending-interrupt path.

The IRQ word replaces both the old Boolean `irq_off` and the nesting information in `MASK_STATE[vcpu_id]`. Two cases explain the encoding.

- **Two callers mask interrupts.** Taking an outer and then an inner guard changes the count from 0 to 1 to 2. Dropping the outer guard first leaves 1. Dropping the inner guard returns it to 0. Restoring the Boolean that the outer caller saw on entry would have enabled interrupts while the inner guard was still live.
- **An interrupt handler takes a guard.** The endovisor sets the explicit bit on entry. The word goes from `0x80000000` to `0x80000001` and back when the handler takes and drops its guard. Delivery stays masked until the entry path's matching exit clears the bit. Startup uses the same rule. Only the scope that set a previously clear bit may clear it.

The guest is in a critical section when the preemption count is nonzero or the entire IRQ word is nonzero. The pending reschedule bit alone does not make a section critical. The prototype defers guest interrupt delivery in a critical section. Releasing the last guard checks for pending work if the explicit mask is clear. How long Linux should let a carrier run when it sees this condition is a separate [scheduling decision](../sharing-a-processor-politely.md).

## What the prototypes cost

We tested five ways to find the current vCPU's copy. Each step below describes what a load does and what Linux must maintain for it.

1. **Array.** Pin the guest task, get its vCPU ID and index the variable's array. Linux performs its usual task switch.
2. **Via the Linux task.** Follow the top row of the figure to `vrec`, then add the variable's offset. Linux already maintains `current_task`.
3. **GS pointer.** Cache `vrec` in the host CPU's pointer slot on entry and clear it on exit. The guest follows this pointer for ordinary cells and control state.
4. **GS window.** Map the whole region at a fixed GS displacement. The guest directly addresses each cell. The measured version of PR #45 flushes the host CPU's entire translation lookaside buffer (TLB), its cache of address translations, on a change of mapping.
5. **GS pointer + two words.** Follow the pointer for ordinary cells and update the two control fields directly. Save and restore one additional `u64` per handoff.

### One guest operation

The measurements used an AMD EPYC 9335, KVM and Linux 6.12. The fixed-slot prototype builds on [PR #45](https://github.com/asterinas/kernelet-prototype/pull/45) at `7b0b919de`. Each entry is the median across three boots. Read and write each access one naturally aligned `u32`, including any protection internal to the operation. Each guard column measures acquisition and release together.

| Layout | Read (ns) | Write (ns) | Guest preemption guard (ns) | Guest IRQ guard (ns) |
|---|---:|---:|---:|---:|
| Array | 8.054 | 8.840 | 7.816 | 13.196 |
| Via the Linux task | 3.430 | 3.690 | 12.978 | 21.175 |
| GS pointer | 3.692 | 3.681 | 8.195 | 18.456 |
| GS window | 0.226 | 0.226 | 3.188 | 12.072 |
| **GS pointer + two words** | **3.693** | **3.685** | **3.187** | **3.431** |

Each boot runs seven rounds of 200,000 iterations per operation. An empty iteration also took 0.226 ns, so the window result is at the loop's measurement floor. These numbers describe throughput. They cannot establish the latency of a dependent load.

The task lookup and GS pointer give similar ordinary access times. In the proposed layout, masking and restoring host hardware interrupts alone took 3.679 ns. That leaves little room to improve the measured 3.693 ns read by shortening the pointer lookup. The operations were timed separately and their costs need not add up.

The IRQ column includes a second change. An earlier version already placed both fields at fixed offsets but still indexed `MASK_STATE`. Its IRQ guard took 15.481 ns. Folding the count into the IRQ word brought that down to 3.431 ns. The old GS window also used the separate array, so its IRQ result cannot be attributed to the choice of addressing alone.

### Many carriers sharing one Linux CPU

We pinned 64 equal-priority FIFO carriers to one Linux CPU. Each carrier yielded to the next after reading one byte from each of the indicated number of pages. Zero pages skips those reads. The times include the reads, Linux scheduling and the endovisor callbacks. Each column reports the median of three boots in microseconds per handoff.

| Layout | 0 pages | 16 pages | 64 pages |
|---|---:|---:|---:|
| Array | 0.305 | 0.363 | 0.738 |
| Via the Linux task | 0.309 | 0.368 | 0.696 |
| GS pointer | 0.316 | 0.366 | 0.759 |
| GS window | 2.029 | 2.151 | 2.475 |
| **GS pointer + two words** | **0.322** | **0.368** | **0.766** |

With 64 pages, the proposed layout took 0.028 µs more than the array and 1.709 µs less than the window. Small differences require caution. In six additional alternating pairs comparing the two IRQ encodings of layout 5, times with 64 pages ranged from 0.613 to 0.768 µs before packing and 0.606 to 0.775 µs after packing. The median within-pair change was +0.018 µs. Those pairs isolate the IRQ encoding change only. A yield loop also says little about how often a production workload accesses cells between handoffs.

### Would one hot page be simpler?

A single remapped page could give more cells direct addressing. We measured the switch work alone by rotating through 64 carrier regions with local hardware interrupts already masked. Replacing one page-table entry and invalidating just that translation with `INVLPG` took **31.75 ns**. Saving and restoring one `u64`, enough for both fields, took **0.98 ns**. Even 48 tightly packed words took 27.84 ns. These timings exclude scheduling and the first access after the switch.

The placement of the saved word matters. When every carrier saved it at the same offset within its page, the one-word test took about 13 ns. The prototype instead chooses one of 32 cache lines in the second half of the record page, using `(sandbox_slot + vcpu_id) % 32`. This spreads the lines over more L1 cache sets, reducing competition for the limited number of lines in each set. Separately, keeping the saved word off the line containing `pending` avoids false sharing with remote interrupt senders. The experiment had no concurrent remote writers, so it gives no estimate of the latter benefit.

For two control fields we would keep the fixed slots. A hot page becomes worth revisiting if profiles identify enough ordinary cells whose direct access would repay the mapping cost between switches.

## Integration and remaining checks

The Linux reservation, the endovisor and the guest image must agree on the offsets and bit encodings. The prototype uses ABI 16 and one aligned cache line inside the existing Linux reservation. It leaves the size of that reservation unchanged. The loader rejects a mismatched image with `-EPROTO` and malformed template bounds with `-ENOEXEC` before guest entry. Check the slot offsets and alignment at build time and test both rejection paths when updating the [ABI](../the-kernelet-abi.md). Document the static cell operations, borrowing lifetimes and indexed access separately in the [vOSTD API](../../vostd/README.md).

Three correctness boots each passed 134 UAPI checks and five forced host migrations with a live guard. Tests also exercised handler reentry, out-of-order guard release and explicit masking. The measured builds still reflected guest critical sections in Linux's preemption count. Two forced-migration boots each recorded one switch-out while that protection appeared active. The performance boots recorded none. These tests check state preservation under migration and leave the host scheduling policy open.

## Can we shorten the protected interval?

We could further reduce the cost of a scalar access by shortening the time it masks host hardware interrupts. A host policy that defers descheduling a carrier in a critical section does not by itself rule out step 2 of the [guest migration example](#why-an-aligned-load-still-needs-protection). Before removing the hardware interrupt mask, demonstrate how every guest scheduling path prevents or retries a stale-base access. Then repeat the migration tests and both cost measurements under the new policy.

## Decision and follow-up

Pending review.
