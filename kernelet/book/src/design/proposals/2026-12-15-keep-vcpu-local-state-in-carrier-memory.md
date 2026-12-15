# 2026-12-15 Keep vCPU-local state in carrier memory

- Status: Under review
- Author(s): Jianfeng Jiang
- Related work: [PR #45, the whole-window GS implementation](https://github.com/asterinas/kernelet-prototype/pull/45).
- Affected chapters: [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md), [Virtual interrupts](../virtual-interrupts.md), [Sharing a processor politely](../sharing-a-processor-politely.md), and [The kernelet ABI](../the-kernelet-abi.md).
- Implementation or experiments: [x86-64 prototype measurements](#validation-and-evidence).

## Summary

Keep the vCPU record and ordinary CPU-local variables at stable addresses in carrier-owned memory. Give each host CPU three GS-relative slots for the running carrier's vCPU-local base address, preemption state, and virtual interrupt state. Linux switches carriers by updating the pointer slot and saving or restoring the two control words as a single `u64`.

## Problem and motivation

Linux schedules carriers, one per guest vCPU. Each carrier in turn runs tasks selected by the guest scheduler. The array-based implementation finds a vCPU ID before it can access that vCPU's copy of a variable. [PR #45](https://github.com/asterinas/kernelet-prototype/pull/45) gives the current carrier a fixed GS-relative virtual address window, so an ordinary scalar load or store can use one instruction. Every carrier handoff then changes page-table entries and invalidates cached address translations. On the measured host, the whole-window prototype took 2.029 µs per handoff with 64 runnable carriers on one host CPU, even when the carriers omitted their working-set accesses.

Preemption and virtual interrupt state merit direct access because the operations that establish or release a guard need those states themselves. Ordinary variables can use a pointer to carrier-owned memory. This makes the handoff cost independent of the size of the CPU-local data region.

<div class="background">

**x86-64: GS-relative addressing.** In Linux kernel mode, the GS base selects the current host CPU's per-CPU area. An instruction such as `mov eax, gs:[offset]` uses that base plus a fixed displacement. Each host CPU can therefore use identical guest instructions while its slots hold the state of its own running carrier.

</div>

## Proposed change

### Storage and ownership

The endovisor allocates and initializes one vCPU-local region per carrier. The vCPU record starts at the base, and the initialized copy of the image's ordinary CPU-local template starts one page later. The region stays at the same virtual address until the carrier and its remaining users release it. The endovisor reaches it through the carrier object, including when the carrier is off-CPU. Remote operations such as raising a virtual interrupt continue to use the target record's atomic `pending` field.

The table shows the displacements used by the prototype. The Linux build and the paired endovisor and image ABI must agree on the slot positions and encodings.

| Location | Contents | Owner |
|---|---|---|
| `GS.base + 4096` | Pointer to the current vCPU-local region | Current host CPU |
| `GS.base + 4104` | Live `preempt_info` | Running carrier |
| `GS.base + 4108` | Live virtual interrupt state word | Running carrier |
| vCPU-local base | vCPU record | Carrier |
| vCPU-local base + one page | Ordinary CPU-local variables | Carrier |

Keep the three host slots within a single aligned cache line. Reserve a separate cache line in the carrier's record page for its saved control word, away from `pending` and other fields written by remote CPUs. The prototype staggers that line's page offset across carriers to spread the save and restore traffic across L1 cache sets.

### Activation and migration

Before first guest entry, the endovisor installs the pointer and the initial control state. On schedule-out it saves the two adjacent `u32` words as one aligned `u64` and clears the pointer slot. On schedule-in it restores the arriving carrier's control state and publishes its pointer before guest execution or virtual interrupt delivery can resume. The schedule callbacks protect the multi-step update against host interrupt reentry. Detach clears the publication before teardown frees the region.

A host migration saves the words on the outgoing CPU and restores them on the destination CPU. An address taken from the pointer slot still names the same carrier on either host CPU. A guest task migration changes carriers, so the task must resolve ordinary CPU-local addresses again on the destination vCPU.

### Ordinary CPU-local access

An unguarded scalar access loads the current vCPU-local base address and then accesses the variable at its fixed offset. The prototype briefly masks local host hardware interrupts across these two instructions. Otherwise a host interrupt could deliver a virtual interrupt that moves the guest task to another vCPU between loading the base and using it. The guest restores the prior interrupt state before calling code that may yield or deliver pending interrupts.

A caller that already holds the appropriate guest guard can resolve the address once and reuse it for that guard's lifetime. The vOSTD API still distinguishes scalar operations from borrowed or multiword access, which needs protection against a local virtual interrupt handler touching the same value. Existing indexed and remote access contracts stay on their existing APIs.

### Preemption and virtual interrupt state

The low 31 bits of `preempt_info` keep the preemption guard depth. Its high bit retains the inverted need-preempt flag. In the virtual interrupt word, the low 31 bits count live `disable_local()` guards. The high bit covers explicit masking during startup, virtual interrupt entry, and internal scopes that directly mask delivery. The host may deliver a virtual interrupt when the IRQ word is zero and the other delivery conditions hold.

Guest guard acquisition and release adjust the IRQ word through GS-relative read-modify-write instructions. The state word replaces the separately indexed `MASK_STATE` array and its vCPU ID lookups. Explicit-mask paths update only the high bit and clear it only when they own the mask. For example, an interrupt handler can acquire and release a nested guard while the high bit remains set. The handler's exit then clears the explicit mask. Two ordinary guards can also be released in either order because each releases one count.

The state layout supplies the same critical-section predicate to the host regardless of the policy used to act on it. The prototype still uses the existing Linux preemption-count mirror, which adds a host preemption hold on entry to a guest critical section and removes it on exit. The choice of host scheduling policy is outside this proposal.

## Alternatives and tradeoffs

| Design | Ordinary access | Carrier handoff work for CPU-local state |
|---|---|---|
| Per-variable array | Read the vCPU ID and index the array | None |
| Carrier-owned region via Linux's current task | Follow the task's carrier reference and load the region base | None |
| GS pointer slot | Load the region base with one GS-relative instruction | Clear and publish the pointer |
| Whole GS window | Address the variable directly through GS | Update mappings and invalidate translations |
| GS pointer and two control words | Load the base for ordinary cells and address the control words directly | Clear and publish the pointer, and save and restore one control word |

The pointer layout spends a dependent load on ordinary access and retains the short interrupt-masked interval for unguarded accesses. The two fixed control words give guards a direct path. In a separate handoff microbenchmark with 64 carrier regions, changing one hot-page mapping and locally invalidating its translation took 31.75 ns, and saving and restoring one packed `u64` took 0.98 ns. These results measure the slot or mapping operations in isolation. The end-to-end measurements below include Linux scheduling and the endovisor callbacks.

## Implementation and integration

Update the Linux slot reservation, endovisor publication callbacks, and image ABI together. Reject a mismatched image before guest entry so the whole-window and pointer layouts cannot be confused. The prototype uses the existing Linux GS reservation and packs the live state into its first cache line. A production patch can size the reservation to that line after checking the layout and alignment for each supported host build.

Document the slot layout, initialization and publication order, and ABI checks in the [kernelet ABI](../the-kernelet-abi.md). Update the [vOSTD API](../../vostd/README.md) specification with the guard and borrowing requirements when the change lands. The design chapters can then explain how carrier ownership, guest preemption, and interrupt delivery interact with the new layout.

## Validation and evidence

The x86-64 prototype was built on PR #45's `7b0b919de` and measured on an AMD EPYC 9335 with Linux 6.12 and KVM. Each row reports the median of three boots. The access benchmark uses naturally aligned `u32` values. The guard columns include acquisition and release. The handoff benchmark uses 64 equal-priority runnable carriers on a single Linux CPU, each explicitly yielding to the next. The table uses the empty working set, which skips the synthetic page reads between handoffs.

| Design | Read / write (ns) | Guest preemption guard (ns) | Guest IRQ guard (ns) | 64-carrier handoff (µs) |
|---|---:|---:|---:|---:|
| Per-variable array | 8.054 / 8.840 | 7.816 | 13.196 | 0.305 |
| Carrier-owned region via Linux's current task | 3.430 / 3.690 | 12.978 | 21.175 | 0.309 |
| GS pointer slot | 3.692 / 3.681 | 8.195 | 18.456 | 0.316 |
| Whole GS window with a full local TLB flush | 0.226 / 0.226 | 3.188 | 12.072 | 2.029 |
| GS pointer and two control words | 3.693 / 3.685 | 3.187 | 3.431 | 0.322 |

Packing the IRQ guard count into the GS word reduced guard acquisition and release from 15.481 ns to 3.431 ns compared with the earlier two-control-word prototype. Six alternating before/after pairs measured 0.321/0.316 µs per handoff with an empty working set. With one byte read from each of 64 pages per carrier between handoffs, the respective medians were 0.664 and 0.660 µs. The median paired difference for that case was +0.018 µs, and the per-boot ranges were 0.613–0.768 and 0.606–0.775 µs.

Each of three correctness runs passed 134 UAPI checks and five injected host migrations while a guard was live. The tests also exercised virtual interrupt reentry, releasing the outer guard first, and preserving the explicit mask when a nested guard was released. A production implementation should repeat these checks and compare loaded carrier handoffs on the supported host configurations.

## Open questions

Recheck the interrupt-masked scalar path once the host scheduling policy changes. In particular, confirm which paths can move a guest task to a different vCPU between loading its CPU-local base and accessing the cell. That determines when a lighter access path can reuse the scheduler's existing guarantees.

## Decision and follow-up

Pending review.
