# 2026-11-28 Linux mm invariants and tenant page tables

- Status: Draft
- Author(s): Plucky923
- Discussion: First-principles analysis of Linux 6.12 (`x86_64`) user-space virtual memory and physical-page invariants, with an in-tree design for tenant page tables and frame metadata.
- Affected chapters: [Carrier hooks and patch overview](../carrier-hooks.md), [Carriers](../carriers.md), [Two stacks](../two-stacks.md), [Into user mode and back](../into-user-mode-and-back.md), [Stopping a kernelet](../stopping-a-kernelet.md), [Tenant memory on Linux's page tables](../tenant-memory-on-linux-page-tables.md), and [What vOSTD adds on top](../what-vostd-adds-on-top.md) (related proposal: 2026-11-16 Principles of API virtualization).
- Implementation or experiments: The Linux v6.12 x86-64 source audit covers VMA access, direct page-table walks, exported APIs, `struct page`/`struct ptdesc` layouts, lockless PFN walkers, and `CONFIG_PAGE_TABLE_CHECK`. Direct leaf updates and reuse of Linux page descriptors in a `0`-VMA address space remain a proposal. Implementation and benchmarks are pending.

## Summary

We propose **one Linux `mm_struct` with no VMAs per tenant `VmSpace`**. Asterinas chooses the mappings. vOSTD links page tables, edits ordinary 4 KiB leaf PTEs and detaches L1 tables under its node locks. Linux supplies and accounts for one table page per [`vm_alloc_table` call](#allocating-page-table-pages), invalidates cached translations (`vm_flush_tlb`) and manages the table pool. A detached table can be reused only after [both vOSTD and Linux readers have finished](#node-locking-and-table-reuse).

vOSTD stores its fixed metadata in Linux's existing page descriptors. Data frames account for about 99.8% of memory in dense 4 KiB mappings. [Reusing 32 bytes in each data frame's `struct page`](#data-frame-metadata) avoids a duplicate 16 MiB array per GiB of data. Each page table needs [one 8-byte word in `struct ptdesc`](#page-table-metadata). Linux uses different fields in the root and its descendants, so vOSTD selects the word by the table's role.

## Problem and motivation

Hardware virtualization separates two operating systems through virtual CPUs, two-dimensional page tables, and an isolated guest physical address space. Kernelet runs a second kernel inside Linux's kernel address space without those boundaries. Both kernels share hardware address translation, physical RAM, and host threads. Linux assumes it alone manages these resources.

The guest kernel sets its own virtual-memory policy. It relies on OSTD for a non-sleeping page-table cursor (`CursorMut`), TLB flushes, and bounded physical frame allocation. Kernelet must meet three goals when implementing this interface on Linux:

- **Isolation:** confine each tenant strictly to its assigned physical memory and execution domain.
- **Host invariant safety across Linux LTS releases:** preserve Linux's internal kernel invariants with minimal host kernel changes so the host remains sound across kernel versions.
- **Near-native performance:** keep frequent memory operations competitive with hardware virtualization, which justifies forgoing it.

Two tightly coupled problems arise whenever vOSTD steps beneath Linux's exported user-mapping APIs:

1. **Per-mapping VMA and PTE update cost.** In the baseline endovisor design, each service call to map or protect a single 4 KiB page traverses a Linux VMA under `mmap_lock` and can block; [write-protecting 2 MiB](../what-it-costs.md#memory) took a median of **111 µs** across 512 `vm_protect` calls plus one TLB flush. Moving leaf PTE edits directly into vOSTD eliminates those host calls, but requires matching Linux's PTE encoding, concurrent RCU readers, and out-of-band checks such as `CONFIG_PAGE_TABLE_CHECK`.
2. **Coexistence of OSTD frame/table metadata with Linux `struct page` and `struct ptdesc`.** Asterinas attaches open polymorphic `Frame<M>` metadata (including 16–32 byte types and reference counts) to data frames and per-table metadata (`PageTablePageMeta`: node lock, child count, stray bit, level) to page-table pages. Linux already tracks every 4 KiB physical page with a 64-byte `struct page` (or overlaid `struct ptdesc`). Allocating a separate 64-byte `MetaSlot` array for all sandbox frames wastes 16 MiB/GiB and forfeits `vmemmap` pointer arithmetic, yet arbitrarily overwriting fields inside `struct page` or `struct ptdesc` collides with Linux's lockless PFN walkers, page-table teardown, and allocator integrity checks.

Four factors make Linux's invariants difficult to identify and keep intact across the whole kernel:

- **Reachability:** Linux has no central internal gatekeeper; unrelated subsystems across the kernel can reach shared page tables and physical frames independently of the kernelet's call graph.
- **Implicitness:** Hardware validity does not imply Linux software validity; undocumented conventions are layered onto hardware bits, frame metadata, and kernel accounting.
- **Concurrency:** Synchronization goes far beyond ordinary locks, spanning lockless and NMI readers, cross-CPU TLB caching, RCU grace periods, asynchronous teardown, and atomic-context rules.
- **Drift:** Linux offers no internal stability guarantee across `.config` options or LTS releases, so paths and internal assumptions shift silently without compile-time errors.

Routine tests and isolated source checks can miss access paths and changes between releases. The next three chapters therefore analyze **4 KiB user mappings and physical pages in Linux v6.12 on x86-64** (kernel mappings and global reclaim policies are outside scope), combining kernel documentation with whole-tree static source audits before deriving Kernelet's design. Throughout these chapters:

- **Linux** boxes explain how Linux works.
- **Linux Invariant** boxes state the rules Linux relies on for correctness.
- **Observations** summarize findings from our audit of the Linux v6.12 source code.

## How Linux manages user-space page tables

Linux manages user-space virtual memory through three closely related structures: virtual memory areas (VMAs) describe which address ranges a process may access and with what permissions, page tables record the active translations, and physical-page metadata tracks references and reclaim state for each mapped frame.

### Address spaces and the three access layers

<div class="background">

**Linux Invariant 1: Every task executing in user mode must have a valid `struct mm_struct` describing its address space.**

The same virtual address can map to different physical pages in different address spaces. Linux represents each user address space with a [`struct mm_struct`](https://docs.kernel.org/mm/process_addrs.html), commonly called an `mm`. Each user task refers to its address space through [`task->mm`](https://elixir.bootlin.com/linux/v6.12/source/Documentation/mm/active_mm.rst#L44). Tasks that share an address space [share the same `mm`](https://elixir.bootlin.com/linux/v6.12/source/kernel/fork.c#L1720).

</div>

<div class="background">

**Linux: user address spaces.** Linux uses `mm_struct` to manage four aspects of a user address space:

- **Virtual memory areas.** `mm_mt` indexes VMAs by virtual address. `map_count` counts the VMAs, and `mmap_lock` protects the address-space layout.
- **Page tables.** `pgd` points to the page-table root. Linux protects updates with `page_table_lock` or finer-grained page-table locks.
- **Address-space lifetime.** `mm_users` tracks users of the address space. `mm_count` tracks references to the `mm_struct` itself.
- **TLB management.** CPUs cache address translations in translation lookaside buffers (TLBs). On x86-64, [`context`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/mmu.h#L24) and [`cpu_bitmap`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm_types.h#L1056) help Linux [determine which CPUs need to discard stale translations](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/tlb.c#L1023).

*Selected fields of `struct mm_struct`, grouped by role and adapted from Linux v6.12 [`include/linux/mm_types.h`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm_types.h#L790).*

```c
struct mm_struct {
	// 1. Virtual memory areas
	struct maple_tree mm_mt;
	int map_count;
	struct rw_semaphore mmap_lock;

	// 2. Page tables
	pgd_t *pgd;
	spinlock_t page_table_lock;

	// 3. Address-space lifetime
	atomic_t mm_users;
	atomic_t mm_count;

	// 4. TLB management
	mm_context_t context;
	unsigned long cpu_bitmap[];
};
```

</div>

On x86-64, the `CR3` register tells the CPU which page tables to use. Linux records the active address space of each CPU in `cpu_tlbstate.loaded_mm`. [Both must identify the same address space](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/tlbflush.h#L74) whenever interrupts are enabled.

When switching to a different user address space, Linux [adds the CPU to the new address space's CPU mask](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/tlb.c#L621) and [loads `CR3` using `mm->pgd`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/tlb.c#L635). When mappings change, Linux uses this mask to [determine which CPUs may need to invalidate cached translations](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/tlb.c#L1023).

![Linux can find a VMA by address or through reverse mapping. Direct page-table walkers skip the VMA lookup. The scheduler manages TLB state, and the CPU uses CR3 for hardware page walks.](2026-11-28-linux-mm-invariants-mm-overview.png)

Both the CPU and Linux software access the same user page tables. As illustrated above, there are three layers of access:

- **Layer 3 — Virtual memory areas.** Linux relies on a [VMA](https://docs.kernel.org/mm/process_addrs.html) to identify the address range or determine which accesses are permitted before accessing the page tables.
- **Layer 2 — Page tables.** Linux can walk the page tables directly without consulting a VMA, as in [`gup_fast()`](https://docs.kernel.org/mm/process_addrs.html#page-tables) and [`ptdump`](https://docs.kernel.org/mm/process_addrs.html#traversing-non-vma-page-tables).
- **Layer 1 — CPU hardware.** The CPU uses `CR3` to locate the page-table root and [walks the page tables](https://docs.kernel.org/6.12/mm/page_tables.html) when it cannot use a cached translation.

### Accessing PTEs through VMAs (Layer 3)

<div class="background">

**Linux Invariant 2: VMAs and their underlying page tables must be managed consistently.**

A [VMA](https://docs.kernel.org/mm/process_addrs.html#vma-fields) describes what a process may do within a virtual address range. The [page tables](https://docs.kernel.org/mm/process_addrs.html#page-tables) describe which pages are currently mapped there.

In an ordinary process, Linux expects each persistent user mapping to have a covering VMA and to follow its rules. A VMA, however, can exist before any pages are mapped. For example, Linux can [allocate a physical page](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L4784) and [install a writable PTE](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L4835) on the first write to a private anonymous mapping.

</div>

Linux can find VMAs in two common ways, depending on what information it already has:

- **Forward lookup.** Given a virtual address in a process, Linux [searches `mm->mm_mt`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L3437) for the VMA covering that address.
- **[Reverse mapping](https://docs.kernel.org/mm/process_addrs.html#terminology) (rmap).** Given a physical page, Linux uses [`i_mmap`](https://elixir.bootlin.com/linux/v6.12/source/mm/rmap.c#L2686) for file-backed pages or [`anon_vma`](https://elixir.bootlin.com/linux/v6.12/source/mm/rmap.c#L2623) for ordinary anonymous pages to find VMAs that might map it, potentially across several processes. Linux then [checks the corresponding page tables](https://elixir.bootlin.com/linux/v6.12/source/mm/page_vma_mapped.c#L150) to confirm which mappings exist.

![Linux can find a VMA by virtual address or by reverse mapping. An operation can read the VMA alone, skip the range or walk its page tables.](2026-11-28-linux-mm-invariants-vma-paths.png)

**Observation 1. What Linux does with a VMA depends on the operation.**

After finding a VMA, Linux may take one of several actions:

- **Read its metadata.** Inspect the [address range, permissions or backing memory](https://elixir.bootlin.com/linux/v6.12/source/fs/proc/task_mmu.c#L325) without accessing the page tables.
- **Skip the range.** [Check the VMA's flags](https://elixir.bootlin.com/linux/v6.12/source/mm/pagewalk.c#L405) and move on to the next VMA.
- **[Walk the page tables](https://elixir.bootlin.com/linux/v6.12/source/mm/pagewalk.c#L565).** Inspect, install, modify or remove mappings within the range.

A VMA flag that makes one operation skip a range may still allow other operations to read or modify its PTEs. For example, [`VM_PFNMAP`](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L2655) marks a VMA where a driver maps memory by raw physical page frame number (PFN). Linux v6.12 treats that same VMA differently depending on the operation: [`clear_refs`](https://elixir.bootlin.com/linux/v6.12/source/fs/proc/task_mmu.c#L1514) skips the range, [`smaps`](https://elixir.bootlin.com/linux/v6.12/source/fs/proc/task_mmu.c#L1089) still [reads its PTEs](https://elixir.bootlin.com/linux/v6.12/source/fs/proc/task_mmu.c#L800), and [`zap_vma_ptes()`](https://docs.kernel.org/6.12/core-api/mm-api.html#c.zap_vma_ptes) can clear its PTEs while [explicitly requiring `VM_PFNMAP`](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L1955).

**Observation 2. Linux may undo a PTE change that conflicts with the VMA.** The [PTE lock](https://docs.kernel.org/mm/process_addrs.html#locking-rules) serializes updates, yet a later operation can still apply the VMA's permissions to the mapping. For instance, if an ordinary 4 KiB page has an executable PTE inside a non-executable VMA, Linux's [page migration path](https://docs.kernel.org/6.12/mm/page_migration.html) [consults the VMA's permissions](https://elixir.bootlin.com/linux/v6.12/source/mm/migrate.c#L280) when installing the replacement mapping, turning subsequent code execution at that address into a page fault on x86-64 with [execute protection enabled](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L203).

**Observation 3. Linux's standard operations for modifying user mappings depend on a VMA.**

Linux [requires a stable VMA](https://docs.kernel.org/mm/process_addrs.html#page-tables) to install, replace or clear a user mapping. Writers also need the [page-table lock](https://docs.kernel.org/mm/process_addrs.html#locking-rules) unless they can exclude concurrent access. Both [x86 fault paths](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/fault.c#L1329-L1389) need a VMA to reach [`__handle_mm_fault()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L5816-L5909), which allocates intermediate tables and handles leaf faults.

```c
vma = lock_mm_and_find_vma(mm, address, regs);
if (unlikely(!vma)) {
    bad_area_nosemaphore(regs, error_code, address);
    return;
}
```

*Linux v6.12 [`do_user_addr_fault()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/fault.c#L1361-L1365), fallback lookup.*

Kernelet's `kernelet_mm_alloc()` calls `lru_gen_add_mm(mm)` (`linux/patches/0001-carrier-hooks.patch`). The multi-generation LRU can [clear a non-leaf PMD's Accessed bit](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L570-L580) with [`pmdp_test_and_clear_young(vma, addr, pmd + i)`](https://github.com/torvalds/linux/blob/v6.12/mm/vmscan.c#L3486-L3491). Its [`walk_mm()`](https://github.com/torvalds/linux/blob/v6.12/mm/vmscan.c#L3639-L3674) sets no `pte_hole` callback, so [`walk_page_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/pagewalk.c#L444-L475) skips the entire range when `find_vma()` returns `NULL`.

[`mprotect()`](https://github.com/torvalds/linux/blob/v6.12/mm/mprotect.c#L511-L537), [`mremap()`](https://github.com/torvalds/linux/blob/v6.12/mm/mremap.c#L551-L615), [`collapse_pte_mapped_thp()`](https://github.com/torvalds/linux/blob/v6.12/mm/khugepaged.c#L1491-L1515) and [`retract_page_tables()`](https://github.com/torvalds/linux/blob/v6.12/mm/khugepaged.c#L1696-L1725) also require a VMA.

**An `mm` that has never contained a VMA excludes all Layer 3 readers and writers.** An empty `mm->mm_mt` alone is insufficient. Reverse mappings can still reach a VMA during [`munmap()`](#removing-mappings-and-reclaiming-page-tables), and a BPF arena can [save a VMA pointer](https://elixir.bootlin.com/linux/v6.12/source/kernel/bpf/arena.c#L218) and [use it later](https://elixir.bootlin.com/linux/v6.12/source/kernel/bpf/arena.c#L490).

### Accessing PTEs directly (Layer 2)

A **direct walk (Layer 2)** uses [virtual address bits](https://elixir.bootlin.com/linux/v6.12/source/include/linux/pgtable.h#L67) to descend from [`mm->pgd`](https://elixir.bootlin.com/linux/v6.12/source/Documentation/mm/page_tables.rst#L116) to a leaf [without consulting a VMA](https://docs.kernel.org/mm/process_addrs.html#page-tables). How could a writer using this path avoid racing with page-table teardown?

During [`munmap()`](https://github.com/torvalds/linux/blob/v6.12/mm/vma.c#L1087-L1102), Linux clears leaf mappings and prevents new ones. [`free_pgtables()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L382-L415) then removes the VMAs from reverse mappings before [`free_pte_range()` clears the parent PMD without taking page-table locks](#removing-mappings-and-reclaiming-page-tables).

<div class="background">

**Linux Invariant 3: Software writers must exclude concurrent page-table teardown.**

A [page-table lock](https://docs.kernel.org/mm/process_addrs.html#locking-rules) alone cannot protect a writer against [`free_pgtables()`](https://github.com/torvalds/linux/blob/v6.12/mm/pgtable-generic.c#L359-L363), which skips that lock when unlinking tables. A writer that bypasses the [VMA protections in Observation 3](#accessing-ptes-through-vmas-layer-3) must exclude teardown by other means.

</div>

This rule governs teardown of empty tables. To see what happens when valid mappings remain, consider how `perf` determines the [page size](https://elixir.bootlin.com/linux/v6.12/source/kernel/events/core.c#L7748).

```c
pgd = READ_ONCE(*pgdp);
p4d = READ_ONCE(*p4dp);
pud = READ_ONCE(*pudp);
pmd = pmdp_get_lockless(pmdp);
ptep = pte_offset_map(&pmd, addr);
pte = ptep_get_lockless(ptep);
```

*Selected reads from Linux v6.12 [`perf_get_pgtable_size()`](https://github.com/torvalds/linux/blob/v6.12/kernel/events/core.c#L7700-L7755) for a 4 KiB mapping. Four-level builds [fold P4D into PGD](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/pgtable-nop4d.h#L35-L38).*

[`pte_offset_map()`](https://github.com/torvalds/linux/blob/v6.12/mm/pgtable-generic.c#L294-L302) can call `pmd_clear_bad(pmd)` on a malformed PMD. Here `&pmd` points to a local copy.

| Linux v6.12 path | Effect on user page tables |
|---|---|
| [`perf`](https://elixir.bootlin.com/linux/v6.12/source/kernel/events/core.c#L7766) and [`gup_fast()`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L3221-L3323) | `pmd_clear_bad()` can clear [only the local copy](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2887-L2900). |
| [GUP fallback](https://elixir.bootlin.com/linux/v6.12/source/mm/gup.c#L3418) | Requires [a VMA](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L1453-L1485) to [allocate a PTE page](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L984-L989). |
| [`ptdump`](https://docs.kernel.org/mm/process_addrs.html#traversing-non-vma-page-tables), when enabled | [Reads entry attributes](https://github.com/torvalds/linux/blob/v6.12/mm/ptdump.c#L29-L131) using the [live PMD pointer](https://github.com/torvalds/linux/blob/v6.12/mm/pagewalk.c#L50-L65). Clearing a [malformed PMD](#pte-encoding-and-atomic-updates) disconnects its PTE page. |
| x86 [`dump_pagetable()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/fault.c#L352-L403) | Reads from `CR3` down to the leaf via `pte_offset_kernel()`. |

The exported [`apply_to_page_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2942-L2988) can [allocate tables and invoke a PTE callback](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2798-L2828) without a VMA. [Neither audited kernel](#validation-and-evidence) calls it directly. Modules require separate review.

**Observation 4. For an `mm` that has never contained a VMA, [our audit of two Linux v6.12 builds](#validation-and-evidence) found no independent software writer of valid user page-table entries at any level.** [Concurrent readers](#protecting-lockless-page-table-walks) and [hardware updates to accessed and dirty bits](https://docs.kernel.org/mm/process_addrs.html#atomicity) still require [atomic updates](https://docs.kernel.org/mm/process_addrs.html#atomicity).

<a id="pte-encoding-atomic-updates-and-page-table-check"></a>

### PTE encoding and atomic updates

<div class="background">

**Linux Invariant 4: Page-table entries must preserve both hardware and Linux software semantics.**

On x86-64, the CPU faults on access when it encounters a PTE with `Present=0`. Linux must still distinguish an empty slot from a [`PROT_NONE` mapping](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L45), a [swap entry](https://github.com/torvalds/linux/blob/v6.12/include/linux/swapops.h#L124-L127) or a [migration entry](https://docs.kernel.org/6.12/mm/page_migration.html).

</div>

For example, [`insert_page_into_pte_locked()`](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L2050) uses [`pte_none()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L991) to test whether the slot is empty. It returns `-EBUSY` for an occupied slot even when `Present=0`.

```c
if (!pte_none(ptep_get(pte)))
    return -EBUSY;
```

*Linux v6.12 [`insert_page_into_pte_locked()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2044-L2054).*

Two present x86-64 PTEs can map the same frame with identical hardware permissions yet differ in how Linux handles the page. The CPU ignores [`_PAGE_DEVMAP` and `_PAGE_SPECIAL`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable_types.h#L20-L36) during translation. After checking access permissions, [`gup_fast_pte_range()`](https://elixir.bootlin.com/linux/v6.12/source/mm/gup.c#L2916) tests these bits in order.

| PTE flags | Linux v6.12 fast path |
|---|---|
| `_PAGE_DEVMAP` set | [Handles device memory first](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2916-L2924), skipping the `pte_special()` test. |
| `_PAGE_DEVMAP` clear, `_PAGE_SPECIAL` set | [Stops at `pte_special(pte)`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2925-L2926) before taking a reference or pin. |
| Both clear | Calls [`try_grab_folio_fast()`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2928-L2933) to acquire a [reference or pin](#page-references-pins-and-driver-mappings). |

<details>
<summary>Which bits do the CPU and Linux use on x86-64?</summary>

The table shows [selected fields](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L10) of a 64-bit PTE for a present 4 KiB page:

| Fields (bit numbers) | CPU | Linux |
| --- | --- | --- |
| [Frame number](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L285) (12–51 on systems with [52-bit physical addresses](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/page_64_types.h#L54)), Write (1), User (2), No Execute (63) | Translates addresses and checks permissions. | Selects the frame and sets permissions. |
| Accessed (5), Dirty (6) | Sets Accessed on access and Dirty on writes. | Tests and clears these bits to track page use. |
| [Special (9), Devmap (57), Saved Dirty (58)](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L32) | Ignores these bits. | Records the mapping type and preserves dirty state on read-only mappings. |

</details>

**Bit 6 in a non-leaf PMD.** When a PMD points to a PTE page, [the CPU ignores bit 6](https://www.intel.la/content/dam/www/public/us/en/documents/manuals/64-ia-32-architectures-software-developer-vol-3a-part-1-manual.pdf#page=130) (Intel SDM, Vol. 3A, Table 4-18). Linux [sets this bit (`_PAGE_DIRTY`)](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L221) and checks it against [`_KERNPG_TABLE`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable_types.h#L218-L221).

```c
static inline int pmd_bad(pmd_t pmd)
{
	return (pmd_flags(pmd) & ~(_PAGE_USER | _PAGE_ACCESSED)) !=
	       (_KERNPG_TABLE & ~_PAGE_ACCESSED);
}
```

*Linux v6.12, x86-64 [`pmd_bad()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L1099).*

If bit 6 is clear, `pmd_bad()` rejects the entry. When enabled, a [`ptdump` walk of user addresses](https://elixir.bootlin.com/linux/v6.12/source/mm/pagewalk.c#L60) can then [clear the live PMD](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L298), disconnecting up to 512 mappings across 2 MiB. This is why [Observation 4](#accessing-ptes-directly-layer-2) applies only to entries that Linux considers valid.

**The PTE lock does not stop hardware updates.** The CPU can still [set `Accessed` (bit 5) and `Dirty` (bit 6)](https://docs.kernel.org/mm/process_addrs.html#atomicity). Suppose Linux reads a writable PTE with `Dirty=0` to write-protect it. Another CPU then writes to the page, setting `Dirty=1`. Storing a write-protected copy of the old PTE would lose that update, even if the load and store were individually atomic.

```c
old_pte = READ_ONCE(*ptep);
do {
    new_pte = pte_wrprotect(old_pte);
} while (!try_cmpxchg((long *)&ptep->pte,
                      (long *)&old_pte,
                      *(long *)&new_pte));
```

*Linux v6.12, x86-64 [`ptep_set_wrprotect()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable.h#L1345-L1359).*

If the PTE has changed, [`try_cmpxchg()`](https://docs.kernel.org/6.12/core-api/wrappers/atomic_t.html) updates `old_pte` with the value it observed and returns false. Linux then recomputes the write-protected entry and retries.

Other [page-table helpers](https://docs.kernel.org/6.12/mm/arch_pgtable_helpers.html) prevent lost updates in different ways. For example, `mprotect()` can temporarily clear a PTE so the hardware cannot change it while Linux computes the new permissions.

| Operation | 4 KiB mapping on native x86-64 SMP | Other effects |
| --- | --- | --- |
| [Install a mapping](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L4827) | [`set_ptes()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/pgtable.h#L264-L277) writes the new entry into an empty slot with [`WRITE_ONCE()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable_64.h#L65-L68). | Linux sets up the required page references and accounting before installation. |
| [Change permissions with `mprotect()`](https://github.com/torvalds/linux/blob/v6.12/mm/mprotect.c#L169-L197) | [`ptep_modify_prot_start()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/pgtable.h#L1288-L1298) atomically reads and clears the PTE. [`ptep_modify_prot_commit()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/pgtable.h#L1300-L1309) installs the [updated entry](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L822). | Linux preserves the [frame, mapping type and access history](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L148) and [invalidates cached translations](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/tlbflush.h#L349) when revoking access. |
| [Clear Accessed](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/pgtable.c#L557) | `test_and_clear_bit()` atomically clears only bit 5. | The mapping and its accounting stay the same. |
| [Unmap a page in a live address space](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L1507) | [`ptep_get_and_clear()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable.h#L1316-L1342) uses [`xchg()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable_64.h#L91-L102) to replace the entry with zero and return its old value. | Linux updates accounting and [flushes stale translations](https://elixir.bootlin.com/linux/v6.12/source/mm/mmu_gather.c#L370) before dropping the mapping's page reference, if any. |

**Permission changes affect software bits.** On x86-64, clearing only `Write` on an ordinary dirty PTE leaves `Write=0, Dirty=1`. When `X86_FEATURE_SHSTK` is enabled, [`pte_shstk()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L160) recognizes this combination as a shadow stack mapping.

| PTE state | Write (1) | Dirty (6) | Saved Dirty (58) |
| --- | ---: | ---: | ---: |
| Original writable, dirty mapping | 1 | 1 | 0 |
| If only `Write` were cleared | 0 | 1 | 0 |
| After Linux calls [`pte_wrprotect()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L440) | 0 | 0 | 1 |

Linux [moves the dirty state](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable.h#L404-L412) to `_PAGE_SAVED_DIRTY`. [`pte_dirty()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L155) still reports the mapping as dirty because it checks [both bits](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L138).

## Synchronizing access to VMAs and page tables

### Keeping VMAs stable

Linux can [keep a VMA stable](https://docs.kernel.org/mm/process_addrs.html#locking) with the mmap lock, the per-VMA lock or the relevant reverse-mapping lock.

While a reader holds the appropriate lock, the VMA stays alive and its address range stays fixed. Which other fields can change depends on the lock. **The underlying page-table entries can still change.**

<div class="background">

**Linux: locks for VMA metadata.** The following table from the kernel's [*Process Addresses* guide](https://docs.kernel.org/mm/process_addrs.html#lock-usage) summarizes the locking rules with per-VMA locking enabled. Each row shows which locks a caller holds together and what those locks allow it to do with the VMA.

| mmap lock | VMA lock | rmap lock | Stable? | Read? | Write most? | Write all? |
|---|---|---|---|---|---|---|
| - | - | - | N | N | N | N |
| - | R | - | Y | Y | N | N |
| - | - | R/W | Y | Y | N | N |
| R/W | -/R | -/R/W | Y | Y | N | N |
| W | W | -/R | Y | Y | Y | N |
| W | W | W | Y | Y | Y | Y |

A dash means no lock. `R` and `W` mean read and write. A slash separates alternatives. `Y` and `N` mean yes and no. For example, [changing a VMA's permissions in place](https://docs.kernel.org/mm/process_addrs.html#vma-fields) requires both the mmap and per-VMA write locks, while changing its address range additionally requires the relevant rmap write locks.

</div>

**By address.** Linux can look up a VMA either by taking the [address-space mmap read lock](https://elixir.bootlin.com/linux/v6.12/source/mm/migrate.c#L2399) before searching, or via the per-VMA lock: the reader first [finds the VMA under RCU](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L6231), tries to take its read lock, and verifies that the VMA is still attached and covers the address before leaving RCU. Either lock keeps the VMA's [address range and permissions](https://docs.kernel.org/mm/process_addrs.html#vma-fields) stable.

**By reverse mapping.** The reader takes the read lock on the reverse-mapping index for [file-backed pages](https://elixir.bootlin.com/linux/v6.12/source/mm/rmap.c#L2683) or [anonymous pages](https://elixir.bootlin.com/linux/v6.12/source/mm/rmap.c#L2616). This keeps the VMA's address range and page offset fixed so the reader can [calculate which virtual address to check](https://elixir.bootlin.com/linux/v6.12/source/mm/internal.h#L962), though **permissions can still change** in place without the rmap write lock.

**Changing a VMA.** A writer changing permissions, range, or page offset first [takes the mmap write lock](https://elixir.bootlin.com/linux/v6.12/source/mm/mprotect.c#L740), then [locks each affected VMA for writing](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L750), and for range or offset edits also [takes the write lock on each containing reverse-mapping index](https://elixir.bootlin.com/linux/v6.12/source/mm/vma.c#L158). [Other fields](https://docs.kernel.org/mm/process_addrs.html#vma-fields), such as driver private data, can have their own locking rules.

![Readers can hold the mmap lock or the per-VMA lock. A writer takes the mmap write lock first, then locks each affected VMA for writing.](2026-11-28-linux-mm-invariants-vma-locks.png)

### Synchronizing page-table updates

Two threads can fault on their first write to the same address in a private anonymous VMA while both hold a [read lock on that VMA](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/fault.c#L1329-L1340). Each may allocate its own 4 KiB data page. In [`do_anonymous_page()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L4779-L4845), each thread takes the PTE lock and rechecks the entry. If one thread has already installed a mapping, the other releases its unused page.

Linux uses [**page-table locks**](https://docs.kernel.org/mm/process_addrs.html#locking-rules) to serialize updates at each level.

- **PMD lock.** Protects updates to the PMD entry pointing to a PTE page.
- **PTE lock.** Protects updates to the individual PTEs within that PTE page.

**Reading.** Even with the mmap read lock held, another CPU can [remove an empty PTE page](https://elixir.bootlin.com/linux/v6.12/source/mm/khugepaged.c#L1761). Both [lookup helpers](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L320) [enter RCU before reading the PMD](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L287) to [keep the page alive](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L247). With [`pte_offset_map()`](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L341), entries can still change or belong to an [already-replaced page](https://docs.kernel.org/mm/process_addrs.html#locking-rules). [`pte_offset_map_lock()`](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L364) also takes the PTE lock and retries if the PMD changed. [`smaps`](https://elixir.bootlin.com/linux/v6.12/source/fs/proc/task_mmu.c#L895) uses this helper to [read PTEs](https://elixir.bootlin.com/linux/v6.12/source/fs/proc/task_mmu.c#L800).

**Writing.** Each operation below requires a lock that keeps the VMA stable and a lock that serializes changes to the target entry.

| Operation | Lock keeping the VMA stable (read mode suffices) | Page-table lock |
|---|---|---|
| [Link a new PTE page](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L420) | mmap or per-VMA lock | PMD lock |
| [Install a mapping in an empty PTE](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L4805) | mmap or per-VMA lock | PTE lock |
| [Clear an existing PTE](https://elixir.bootlin.com/linux/v6.12/source/mm/rmap.c#L1782) | mmap, per-VMA or relevant rmap lock | PTE lock |

During `munmap()`, Linux [clears the PTEs](https://elixir.bootlin.com/linux/v6.12/source/mm/vma.c#L1095) before [removing the VMA from the reverse-mapping indexes](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L382). Because a reverse lookup can still reach the VMA in between, clearing mappings can rely on an rmap lock, whereas installing a new mapping requires the mmap or per-VMA lock so [the range stays empty until page tables are freed](https://docs.kernel.org/mm/process_addrs.html#page-table-freeing).

### Page-table page lifecycle and locks

On x86-64, a 4 KiB PTE page holds [512 entries](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_64_types.h#L97) covering 2 MiB of virtual address space. As soon as another CPU sees the parent PMD point to this page, it can walk any of those entries.

Linux must therefore make both the zeroed entries and the initialized metadata visible before publishing the PMD. The metadata lives in [`struct ptdesc`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm_types.h#L438), which [overlays the page's `struct page`](#how-struct-ptdesc-overlays-struct-page).

```c
smp_wmb();
pmd_populate(mm, pmd, *pte);
```

*Linux v6.12 [`pmd_install()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L420-L443), publishing a new PTE page.*

The [write barrier](https://docs.kernel.org/6.12/core-api/wrappers/memory-barriers.html) [`smp_wmb()`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/barrier.h#L106-L108) orders the initialization stores before `pmd_populate()` writes the PMD. Since x86-64 preserves this order for ordinary stores to write-back memory, [`__smp_wmb()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/barrier.h#L56) needs only a [compiler barrier](https://github.com/torvalds/linux/blob/v6.12/include/linux/compiler.h#L82-L86) and emits no hardware fence.

User PTE, PMD and PUD pages go through three stages.

1. **Prepare before publishing.**
   - **Hardware entries.** Linux [allocates a 4 KiB page](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/pgtable.c#L31) with [`__GFP_ZERO`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/pgalloc.h#L7-L8) so every entry starts empty.
   - **Software metadata.** The [`pagetable_pte_ctor()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2981), [`pagetable_pmd_ctor()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L3096) and [`pagetable_pud_ctor()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L3135) constructors mark the page as a page table and increment `NR_PAGETABLE`. For levels with [split locking](https://docs.kernel.org/6.12/mm/split_page_table_lock.html), the constructor also initializes the per-table lock.
2. **Link once under lock.** Two threads can allocate separate PTE pages for the same PMD entry. Linux [locks the shared parent and rechecks the entry](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L420) to avoid overwriting a concurrent installation. If the entry is still empty, Linux [adds 4 KiB to `mm->pgtables_bytes`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2807) and installs the page. Otherwise, [`pte_free()`](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L446) [runs the destructor and frees the unused page](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/pgalloc.h#L108-L114).
3. **Unlink first, reuse later.** [Clearing the parent PMD](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L189) detaches the PTE page from its parent. [Reclamation](#removing-mappings-and-reclaiming-page-tables) must also account for stale translations and [walks already in progress](#protecting-lockless-page-table-walks).

<div class="background">

**Linux: split page-table locks.** With one `mm->page_table_lock`, threads updating unrelated PTE pages contend for the same lock. To reduce contention, Linux can [give each PTE or PMD table page its own spinlock](https://elixir.bootlin.com/linux/v6.12/source/Documentation/mm/split_page_table_lock.rst#L86). Entries at the [PUD level](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L3122-L3125) and above still use `mm->page_table_lock`.

- If `spinlock_t` fits in `unsigned long` (`ALLOC_SPLIT_PTLOCKS == 0`, as in standard non-debug, non-`PREEMPT_RT` 64-bit kernels where `qspinlock` is 4 bytes), Linux stores the spinlock inline inside `ptdesc->ptl`.
- If `spinlock_t` exceeds `unsigned long` (`ALLOC_SPLIT_PTLOCKS == 1`, e.g., when debug lock checks or `CONFIG_PREEMPT_RT` enlarge `spinlock_t`), [`ptlock_init()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2948) calls [`ptlock_alloc()`](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L6914) to allocate a `spinlock_t` dynamically from the `page->ptl` slab cache with `GFP_KERNEL`.

</div>

<details>
<summary>How does x86-64 initialize, lock and account for each page-table level?</summary>

Allocation requests a zeroed page with [memory cgroup accounting](https://elixir.bootlin.com/linux/v6.12/source/include/linux/gfp_types.h#L145) ([`pgalloc.h`](https://elixir.bootlin.com/linux/v6.12/source/include/asm-generic/pgalloc.h#L7)). On x86-64, Linux v6.12 includes PTE, PMD and PUD pages in both `NR_PAGETABLE` (updated on initialization and [teardown](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/pgtable.c#L53)) and [`mm->pgtables_bytes`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2753) (updated on link and unlink); both counters exclude P4D and PGD pages.

| Level | Initialization | Lock for user entries |
| --- | --- | --- |
| PTE | [`pagetable_pte_ctor()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2981) | Split lock in `ptdesc->ptl` if enabled, otherwise `mm->page_table_lock` |
| PMD | [`pagetable_pmd_ctor()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L3096) | Split lock in `ptdesc->ptl` if enabled, otherwise `mm->page_table_lock` |
| PUD | [`pagetable_pud_ctor()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L3135) | `mm->page_table_lock` |
| P4D | [Zeroed page](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgalloc.h#L150) with five-level paging only | `mm->page_table_lock` |
| PGD | [`pgd_ctor()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/pgtable.c#L126) copies the kernel entries into the root | `mm->page_table_lock` |

With page-table isolation (PTI) compiled in, x86-64 [allocates two adjacent 4 KiB roots](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgalloc.h#L37) for the kernel and user views of the address space. When PTI is active, Linux [propagates top-level user entries to the user root](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/pti.c#L124).

</details>

**Observation 5. Initializing a page-table page can sleep even after the physical page has been allocated.** When a split lock [requires separate storage](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm_types_task.h#L19), the PTE or PMD constructor calls [`ptlock_alloc()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L6914-L6923) to allocate a `spinlock_t` with [`GFP_KERNEL`](https://docs.kernel.org/6.12/core-api/memory-allocation.html).

### Protecting lockless page-table walks

A [direct reader](#accessing-ptes-directly-layer-2) can follow a copy of the PMD it read before another CPU cleared the entry. Linux must [delay reuse](https://github.com/torvalds/linux/blob/v6.12/mm/mmu_gather.c#L239-L254) until all such readers finish. The [detached PTE page](https://github.com/torvalds/linux/blob/v6.12/mm/pgtable-generic.c#L341-L348) stays alive during the walk, but its entries can still change.

- **[`perf`](https://elixir.bootlin.com/linux/v6.12/source/kernel/events/core.c#L7766) and [`gup_fast()`](https://elixir.bootlin.com/linux/v6.12/source/mm/gup.c#L3359).** Both disable local interrupts throughout the walk. This [delays RCU reclamation](https://docs.kernel.org/6.12/core-api/kernel-api.html#c.rcu_read_lock) and prevents the CPU from [acknowledging a TLB-flush interrupt](https://elixir.bootlin.com/linux/v6.12/source/mm/mmu_gather.c#L239) until the walk finishes.
- **[`ptdump`](https://elixir.bootlin.com/linux/v6.12/source/mm/ptdump.c#L156).** Linux uses two protections together: holding **`mmap_lock` for writing** prevents concurrent teardown by `munmap()` (a [read lock would be insufficient](https://elixir.bootlin.com/linux/v6.12/source/mm/pagewalk.c#L518) because `munmap()` can [remove page tables while holding the lock for reading](https://elixir.bootlin.com/linux/v6.12/source/mm/vma.c#L1138)), and **[RCU protects the PTE page](https://elixir.bootlin.com/linux/v6.12/source/mm/pagewalk.c#L57)** when another path such as file-backed huge-page collapse [detaches an empty PTE page without taking `mmap_lock`](https://elixir.bootlin.com/linux/v6.12/source/mm/khugepaged.c#L1744) and [defers reclamation through RCU](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L247).

### Removing mappings and reclaiming page tables

During [`munmap()`](https://github.com/torvalds/linux/blob/v6.12/mm/vma.c#L1087-L1102), Linux first clears the leaf mappings and then unlinks the page tables that are no longer needed.

1. **Clear the mappings.** After removing the VMA from `mm->mm_mt`, Linux [keeps `mmap_lock` for reading](https://elixir.bootlin.com/linux/v6.12/source/mm/vma.c#L1138) to prevent a new VMA from occupying the range, and [takes the PTE lock](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L1600) while clearing PTEs against concurrent rmap walks.
2. **Exclude remaining VMA-dependent writers.** [`free_pgtables()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L382-L415) takes the relevant reverse-mapping write locks, waits for existing rmap walks to finish and removes the VMAs from those indexes.

**Observation 6. During `munmap()`, Linux excludes VMA-dependent writers by removing the VMAs from both the address-space and reverse-mapping indexes.** Once the mappings are gone, [no other VMA needs the table](https://elixir.bootlin.com/linux/v6.12/source/mm/memory.c#L329) and all competing updates are excluded, Linux can [unlink the empty PTE page](https://docs.kernel.org/mm/process_addrs.html#page-table-freeing) without taking the PMD or PTE lock. [Writers that bypass VMAs](#accessing-ptes-directly-layer-2) must synchronize with teardown separately.

```c
pgtable_t token = pmd_pgtable(*pmd);
pmd_clear(pmd);
pte_free_tlb(tlb, token, addr);
mm_dec_nr_ptes(tlb->mm);
```

*Linux v6.12 [`free_pte_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L189-L196), [unlinking a PTE page without either lock](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L359).*

**Observation 7. Excluding writers does not exclude lockless readers.** A [reader](#protecting-lockless-page-table-walks) may still hold a pointer to the detached table. Linux must [invalidate stale translations](https://elixir.bootlin.com/linux/v6.12/source/mm/mmu_gather.c#L370) and [wait for outstanding walks](https://elixir.bootlin.com/linux/v6.12/source/mm/mmu_gather.c#L239) before reusing the page. The timing of the destructor depends on the path.

- **Ordinary unmap on native x86-64.** [`___pte_free_tlb()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L53-L58) runs `pagetable_pte_dtor()` before queuing the page. [`tlb_flush_mmu()`](https://github.com/torvalds/linux/blob/v6.12/mm/mmu_gather.c#L370-L374) flushes the TLB before freeing queued pages. Setting [`freed_tables`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L918-L932) extends the flush to CPUs in lazy TLB mode.
- **Huge-page collapse.** [`retract_page_tables()`](https://github.com/torvalds/linux/blob/v6.12/mm/khugepaged.c#L1761-L1775) uses [`pte_free_defer()`](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L247) to defer [destruction and freeing](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/pgalloc.h#L108-L114) through `call_rcu()`.

## How Linux manages physical pages

Linux divides physical memory into pages. On x86-64, a base page occupies 4 KiB. A page that once held application data can later hold 512 page-table entries after Linux frees and reallocates it.

Linux maintains a separate [`struct page`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L35-L54) for each ordinary physical page. This descriptor records the page's state, reference count and metadata specific to its current use.

### Locating physical page metadata

<div class="background">

**Linux: `vmemmap` and physical page frame numbers.** A physical page frame number (PFN) identifies a base page. For 4 KiB pages, dividing the page's starting physical address by 4096 gives its PFN. With `CONFIG_SPARSEMEM_VMEMMAP`, Linux uses the PFN as an index into [`vmemmap`](https://docs.kernel.org/6.12/mm/memory-model.html#sparsemem), a virtually contiguous array of page descriptors.

```c
#define __pfn_to_page(pfn)	(vmemmap + (pfn))
#define __page_to_pfn(page)	(unsigned long)((page) - vmemmap)
```

*Linux v6.12 [`include/asm-generic/memory_model.h`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/memory_model.h#L34-L38).*

For example, assume the following addresses refer to ordinary RAM and each descriptor occupies 64 bytes.

| Physical address | PFN | Page descriptor | Byte offset in `vmemmap` |
| --- | ---: | --- | ---: |
| `0x00100000` | 256 | `vmemmap[256]` | `0x4000` |
| `0x00101000` | 257 | `vmemmap[257]` | `0x4040` |
| `0x00102000` | 258 | `vmemmap[258]` | `0x4080` |
| `0x00103000` | 259 | `vmemmap[259]` | `0x40C0` |

</div>

**Any kernel subsystem that knows a page's PFN can locate its descriptor without consulting the page owner.**

### The 64-byte `struct page`

Linux needs to track a page's state and reference count regardless of its use. Other metadata depends on the page's role. A file-backed page needs a file mapping and an offset, a slab page needs a free-object list and counters, and a page-table page may need its own lock. Since a page serves only one of these roles at a time, Linux can store their metadata in the same bytes using a C `union`.

On x86-64, the main `union` occupies five 8-byte words (40 B). The `flags` field takes 8 B, `_mapcount` and `page_type` share 4 B, and `_refcount` takes 4 B. With `CONFIG_MEMCG=y`, Linux adds 8 B for `memcg_data`. These fields total **64 B** in Linux v6.12 when [no additional fields follow `memcg_data`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L183-L219).

*Selected fields adapted from Linux v6.12 [`include/linux/mm_types.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L72-L187).*

```c
struct page {
	unsigned long flags;
	union {
		struct {
			struct list_head lru;          // Words 0 and 1
			struct address_space *mapping; // Word 2
			pgoff_t index;                 // Word 3
			unsigned long private;         // Word 4
		};
		unsigned long compound_head;           // Word 0
		struct rcu_head rcu_head;              // Words 0 and 1
	};
	union {
		unsigned int page_type;
		atomic_t _mapcount;
	};
	atomic_t _refcount;
	unsigned long memcg_data;
};
```

| Byte offset | Size | Field | Purpose |
| --- | ---: | --- | --- |
| `+0` | 8 B | `flags` | Page state and memory topology |
| `+8` | **40 B** | **Main `union`** | **Five 8-byte words whose meaning depends on the page's role** |
| `+48` | 4 B | `_mapcount` or `page_type` | Mapping count or page type in the same four bytes |
| `+52` | 4 B | `_refcount` | Linux page references |
| `+56` | 8 B | `memcg_data` | Memory cgroup accounting |
| | **64 B** | **Total** | |

At offset `+48`, an ordinary anonymous page uses `_mapcount`, while the head of a free buddy block carries the [`PGTY_buddy` tag](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L935-L952) in `page_type`.

In the page-cache layout, `lru` spans Words 0 and 1, followed by `mapping`, `index` and `private`.

### How page owners reuse the same metadata

Some subsystems define fields directly in the `struct page` union. Others define a separate C structure, or *overlay*, that interprets the same bytes. The SLUB allocator uses [`struct slab`](https://github.com/torvalds/linux/blob/v6.12/mm/slab.h#L51-L106) and the page-table subsystem uses [`struct ptdesc`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L457-L505).

Each row below shows the same byte offset across four representative layouts. The active fields depend on the page's role, the page-table level and the kernel configuration.

| Offset | Word | [Page cache](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L81-L116) | [Network `page_pool`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L117-L127) | SLUB | Page table |
| --- | --- | --- | --- | --- | --- |
| `+0` | | `flags` | `flags` | `__page_flags` | `__page_flags` |
| `+8` | 0 | `lru.next` | `pp_magic` | `slab_cache` | `_pt_pad_1` / `pt_list.next` |
| `+16` | 1 | `lru.prev` | `pp` | `slab_list.next` | `pmd_huge_pte` / `pt_list.prev` |
| `+24` | 2 | `mapping` | `_pp_mapping_pad` | `slab_list.prev` | `__page_mapping` |
| `+32` | 3 | `index` | `dma_addr` | `freelist` | `pt_mm` / `pt_index` |
| `+40` | 4 | `private` | `pp_ref_count` | `counters` | `ptl` |
| `+48` | | `_mapcount` | `_mapcount` | `__page_type` | `__page_type` |
| `+52` | | `_refcount` | `_refcount` | `__page_refcount` | `__page_refcount` |
| `+56` | | `memcg_data` | `memcg_data` | `obj_exts` | `pt_memcg_data` |

**One descriptor, two pointer types.** When Linux knows a page holds a page table, it can use `page_ptdesc()` to cast the page's `struct page *` to a `struct ptdesc *`. Both pointers address the same descriptor. The cast allocates no memory and copies no fields.

```c
#define page_ptdesc(p)			(_Generic((p),			\
	const struct page *:		(const struct ptdesc *)(p),	\
	struct page *:			(struct ptdesc *)(p)))
```

*Linux v6.12 [`page_ptdesc()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L515-L517).*

`_Generic` selects the cast from the pointer's C type and preserves `const`. The caller must establish the page's role because the macro never reads `page_type`.

**Finding the PTE lock.** With [split PTE locks](https://docs.kernel.org/6.12/mm/split_page_table_lock.html) enabled, Linux uses this conversion to find the lock for a PTE table.

```c
static inline spinlock_t *pte_lockptr(struct mm_struct *mm, pmd_t *pmd)
{
	return ptlock_ptr(page_ptdesc(pmd_page(*pmd)));
}
```

*Linux v6.12 [`pte_lockptr()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2936-L2939) with `CONFIG_SPLIT_PTE_PTLOCKS`.*

For a PMD pointing to a PTE table, `pmd_page(*pmd)` returns the table's `struct page *`. After the cast, [`ptlock_ptr()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2906-L2934) uses `ptdesc->ptl` at offset `+40` (Word 4). It returns the address of the embedded lock or the stored pointer to a separately allocated lock. The same bytes hold the [block order](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L109-L115) in `page->private` when the page heads a free buddy block.

**Checking the layout.** Both views must reach the same Linux reference count. For example, `TABLE_MATCH(_refcount, __page_refcount)` checks at compile time that the two fields have the same offset (`+52` here). The final assertion checks that the entire overlay fits inside `struct page`.

```c
#define TABLE_MATCH(pg, pt) \
    static_assert(offsetof(struct page, pg) == offsetof(struct ptdesc, pt))

TABLE_MATCH(flags, __page_flags);
TABLE_MATCH(mapping, __page_mapping);
TABLE_MATCH(index, pt_index);
TABLE_MATCH(page_type, __page_type);
TABLE_MATCH(_refcount, __page_refcount);

static_assert(sizeof(struct ptdesc) <= sizeof(struct page));
```

*Selected assertions from Linux v6.12 [`include/linux/mm_types.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L491-L505).*

### What can an `alloc_pages()` caller reuse?

<div class="background">

**Linux: allocating physical pages.** Kernel subsystems can request pages directly from the [page allocator](https://docs.kernel.org/6.12/core-api/memory-allocation.html). On success, [`alloc_pages(gfp, order)`](https://github.com/torvalds/linux/blob/v6.12/mm/mempolicy.c#L2320-L2334) allocates `1 << order` physically contiguous base pages and returns a pointer to the first page's `struct page`. The `gfp` flags specify allocation constraints. [`alloc_page(gfp)`](https://github.com/torvalds/linux/blob/v6.12/include/linux/gfp.h#L339) is shorthand for `alloc_pages(gfp, 0)`.

</div>

The caller decides how to use the memory. [Pipes](https://github.com/torvalds/linux/blob/v6.12/fs/pipe.c#L508-L517) use individual pages to buffer data. [SLUB](https://github.com/torvalds/linux/blob/v6.12/mm/slub.c#L2404-L2416) divides its allocations into [fixed-size objects](https://github.com/torvalds/linux/blob/v6.12/mm/slub.c#L2606-L2619).

**How much of the 64-byte `struct page` can the caller reuse?** Consider a private 4 KiB page returned by `alloc_page()`. It has no special page type, stays off the LRU lists and has no migration callbacks.

Linux still manages the page while the caller owns its contents. We therefore set aside **24 B** for four fields in this layout.

| Field | Size | Why Linux needs it |
| --- | ---: | --- |
| `flags` | 8 B | Tracks [page state](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L81-L110) and identifies the [zone](https://github.com/torvalds/linux/blob/v6.12/include/linux/mmzone.h#L1120-L1124) to which the [allocator returns the page](https://github.com/torvalds/linux/blob/v6.12/mm/page_alloc.c#L2676-L2684). |
| `_mapcount` / `page_type` | 4 B | Counts [user PTEs tracked by reverse mapping](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L168-L177). The [head of a typed folio](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L151-L166) stores its type here. |
| `_refcount` | 4 B | Keeps the page alive while [Linux references](https://github.com/torvalds/linux/blob/v6.12/include/linux/page_ref.h#L65-L90) remain. [Another CPU can hold the last reference](#page-references-pins-and-driver-mappings). |
| `memcg_data` | 8 B | With `CONFIG_MEMCG`, identifies the [memory cgroup charged for the page](https://github.com/torvalds/linux/blob/v6.12/include/linux/memcontrol.h#L476-L489). Zero means no charge. |

**Why can't the caller borrow these fields and restore them before freeing the page?** With [`CONFIG_PROC_PAGE_MONITOR`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/Makefile#L35), Linux can [read them by PFN](https://docs.kernel.org/6.12/admin-guide/mm/pagemap.html) at any time. For example, replacing [`_mapcount == -1`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L1239-L1248) with a private counter initialized to zero would make `/proc/kpagecount` report one mapping on an unmapped page.

```c
// /proc/kpagecount
int mapcount = atomic_read(&page->_mapcount) + 1;

// /proc/kpagecgroup (CONFIG_MEMCG)
unsigned long memcg_data = READ_ONCE(folio->memcg_data);
```

*Linux v6.12 excerpts. [`/proc/kpagecount`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/page.c#L61-L74) reads the [mapping count](https://github.com/torvalds/linux/blob/v6.12/fs/proc/internal.h#L147-L175). [`/proc/kpagecgroup`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/page.c#L291-L303) reads the [accounting field](https://github.com/torvalds/linux/blob/v6.12/include/linux/memcontrol.h#L514-L533) [without taking a page reference](https://github.com/torvalds/linux/blob/v6.12/mm/memcontrol.c#L247-L274).*

Linux [allows the caller to reuse the remaining 40 B](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L42-L54) and states two rules for the union.

- **Word 0.** Always keep bit 0 clear for [`PageTail()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L279-L282).
- **Word 2.** Restore `mapping` to `NULL` before freeing the page.

Are these two rules enough?

### Global PFN walkers and union constraints

During memory compaction, Linux scans physical memory for pages it can migrate. It uses each page's PFN to find its `struct page`, even when the page has no user mapping.

```c
page = pfn_to_page(low_pfn);
```

*Linux v6.12 [`mm/compaction.c`](https://github.com/torvalds/linux/blob/v6.12/mm/compaction.c#L961-L964).*

**Word 0 (`+8`). Keep bit 0 clear.** In a compound page, each tail [stores the head descriptor's address plus one](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L846-L849). [`_compound_head()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L240-L247) subtracts one to recover the address. An odd counter value would make [`PageTail()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L279-L288) mistake an ordinary page for a tail.

**Word 2 (`+24`).** Linux uses the [low two bits of `page->mapping`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L666-L669) to interpret this word.

| Low bits | What Linux sees |
| --- | --- |
| `10` | [Compaction](https://github.com/torvalds/linux/blob/v6.12/mm/compaction.c#L1077-L1095) sees a candidate for [non-LRU page migration](https://docs.kernel.org/6.12/mm/page_migration.html#non-lru-page-migration). |
| `01` or `11` | [`folio_test_anon()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L687-L690) identifies an anonymous page. [`/proc/kpageflags`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/page.c#L241-L249) [reports `KPF_ANON`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/page.c#L125-L135). |
| `00` | [`folio_mapping()`](https://github.com/torvalds/linux/blob/v6.12/mm/util.c#L844-L860) returns `NULL` for zero or a `struct address_space *` otherwise. |

```c
static __always_inline bool __PageMovable(const struct page *page)
{
	return ((unsigned long)page->mapping & PAGE_MAPPING_FLAGS) ==
				PAGE_MAPPING_MOVABLE;
}
```

*Linux v6.12 [`__PageMovable()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L703-L707) checks only the tag on a [migration callback table pointer](https://github.com/torvalds/linux/blob/v6.12/mm/compaction.c#L131-L137).*

A private counter at `6` (`0b110`) passes this test. If [`isolate_movable_page()`](https://github.com/torvalds/linux/blob/v6.12/mm/migrate.c#L54-L108) still sees `6` [under the page lock](https://github.com/torvalds/linux/blob/v6.12/mm/compaction.c#L116-L129) and the other checks pass, Linux [subtracts the tag](https://github.com/torvalds/linux/blob/v6.12/include/linux/migrate.h#L126-L133) and treats `4` as the callback table address.

Even with both bits clear, [`__dump_folio()`](https://github.com/torvalds/linux/blob/v6.12/mm/debug.c#L70-L99) can pass a private pointer to [`dump_mapping()`](https://github.com/torvalds/linux/blob/v6.12/fs/inode.c#L606-L624), which probes it as an `address_space`.

**Two Linux subsystems leave Word 2 unused.** [Page-table descriptors](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L437-L445) reserve it as `__page_mapping`. The network page pool uses the other four words and leaves padding at `+24`.

```c
unsigned long pp_magic;
struct page_pool *pp;
unsigned long _pp_mapping_pad; // Word 2 overlaps `page->mapping`
unsigned long dma_addr;
atomic_long_t pp_ref_count;
```

*Linux v6.12 [`page_pool` fields in `struct page`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L117-L127).*

In a [23 May 2025 netdev reply](https://lore-kernel.gnuweeb.org/lkml/87bjrjn1ki.fsf@toke.dk/), Toke Høiland-Jørgensen explained that the padding deliberately covers `page->mapping` and that “trying to use that field for the DMA index broke things”.

<div class="background">

**Linux Invariant 5: PFN walkers can interpret Words 0 and 2 while the owner holds the page.**

</div>

**Observation 8. Words 0–1 and 3–4 provide 32 B with one reserved bit.** [Bit 0 of Word 0 must stay clear](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L75-L80). Words 0–1 are available only while [`rcu_head`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L147-L149) is inactive. We keep Word 2 `NULL` because reusing it requires a separate safety argument for concurrent Linux readers.

<details>
<summary>Per-word invariants of a 64-byte Linux <code>struct page</code> for an exclusive kernel owner</summary>

| Offset | Field(s) in `struct page` | Size | Owner-usable? | Linux invariant and failure mode |
| --- | --- | --- | --- | --- |
| `+0` | `flags` | 8 B | Designated bits only | Use `PG_owner_priv_1` and `PG_owner_2` only when their [other meanings](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L133-L177) do not apply. |
| `+8` | Word 0 (`lru.next` / `pp_magic` / `compound_head`) | 8 B | Constrained | [Keep bit 0 clear](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L75-L80). With `CONFIG_PAGE_POOL`, avoid a [`PP_SIGNATURE` match at free time](https://github.com/torvalds/linux/blob/v6.12/mm/page_alloc.c#L875-L877). |
| `+16` | Word 1 (`lru.prev` / `pp`) | 8 B | Yes | Freely usable while `rcu_head` is inactive. |
| `+24` | Word 2 (`mapping`) | 8 B | Constrained | Linux [requires `NULL` before free](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L46-L47). We keep it `NULL` throughout ownership. |
| `+32` | Word 3 (`index`) | 8 B | Yes | 8 B freely usable on `!PageLRU && !PageCompound` pages. |
| `+40` | Word 4 (`private`) | 8 B | Yes | 8 B contiguous with Word 3; freely usable while `PG_private`, `PG_private_2`, `PG_swapcache`, `PG_hwpoison`, and `PGTY_buddy` remain unset. |
| `+48` | `_mapcount` / `page_type` | 4 B | No | [Leave `_mapcount` to Linux](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L49). It is `-1` before the [first tracked mapping](https://github.com/torvalds/linux/blob/v6.12/mm/rmap.c#L1162-L1167) and after [removal of the last](https://github.com/torvalds/linux/blob/v6.12/mm/rmap.c#L1533-L1538). |
| `+52` | `_refcount` | 4 B | No | [Direct writes](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L180-L181) can lose [concurrent reference updates](https://github.com/torvalds/linux/blob/v6.12/mm/filemap.c#L1814-L1819). |
| `+56` | `memcg_data` | 8 B | No | With `CONFIG_MEMCG`, Linux [records a kernel memory charge](https://github.com/torvalds/linux/blob/v6.12/mm/memcontrol.c#L2647-L2663) as a tagged `obj_cgroup` pointer and [clears it on uncharge](https://github.com/torvalds/linux/blob/v6.12/mm/memcontrol.c#L2670-L2683). |

**Word 2.** With both low bits clear, `folio_mapping()` returns the entire word unchanged.

```c
	mapping = folio->mapping;
	if ((unsigned long)mapping & PAGE_MAPPING_FLAGS)
		return NULL;

	return mapping;
```

*Linux v6.12 [`folio_mapping()`](https://github.com/torvalds/linux/blob/v6.12/mm/util.c#L844-L860), after the slab and swap-cache checks.*

For typed folio heads, Linux v6.12 comments describe different limits on reusing the low bits of `page_type` ([16 bits in `mm_types.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L151-L166), [24 in `page-flags.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L934-L939)). Neither applies to this untyped page.

</details>

### How `struct ptdesc` overlays `struct page`

Linux [casts a `struct page *`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2884-L2889) to a `struct ptdesc *`. On x86-64 with `CONFIG_MEMCG`, both point to the same 64-byte descriptor.

```c
struct ptdesc {
	unsigned long __page_flags;

	union {
		struct rcu_head pt_rcu_head;
		struct list_head pt_list;
		struct {
			unsigned long _pt_pad_1;
			pgtable_t pmd_huge_pte;
		};
	};
	unsigned long __page_mapping;

	union {
		pgoff_t pt_index;
		struct mm_struct *pt_mm;
		atomic_t pt_frag_refcount;
	};

	union {
		unsigned long _pt_pad_2;
#if ALLOC_SPLIT_PTLOCKS
		spinlock_t *ptl;
#else
		spinlock_t ptl;
#endif
	};
	unsigned int __page_type;
	atomic_t __page_refcount;
#ifdef CONFIG_MEMCG
	unsigned long pt_memcg_data;
#endif
};
```

*Complete definition from Linux v6.12 [`include/linux/mm_types.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L457-L489).*

The [40-byte union in `struct page`](#what-can-an-alloc_pages-caller-reuse) starts just after `__page_flags`. In `struct ptdesc`, `pt_list` spans Words 0–1, [`__page_mapping`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L444) occupies Word 2, `pt_mm` occupies Word 3, and the union containing [`ptl`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types_task.h#L19) occupies Word 4.

**Can each table spare 8 B if the offset depends on whether it is the root?** The key is which table needs `pt_mm` and which needs `ptl`.

**PGD roots use Words 0, 1 and 3.** On [x86-64](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable_64_types.h#L49), Linux [registers each new PGD](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L139-L144) using [`pt_list`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L96-L101) (Words 0–1). To synchronize kernel mappings, Linux follows the same links through `page->lru` and reads `pt_mm` (Word 3) to find the lock, even if the `mm` has no user VMAs.

```c
struct mm_struct *pgd_page_get_mm(struct page *page)
{
    return page_ptdesc(page)->pt_mm;
}

list_for_each_entry(page, &pgd_list, lru) {
    ...
    pgt_lock = &pgd_page_get_mm(page)->page_table_lock;
    spin_lock(pgt_lock);
    ...
    spin_unlock(pgt_lock);
}
```

*Linux v6.12 [`pgd_page_get_mm()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L121-L124) and selected lines from [`sync_global_pgds_l4()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/init_64.c#L189-L210). The [five-level path](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/init_64.c#L145-L165) uses the same fields.*

**Only PTE and PMD tables use Word 4 for a [split lock](https://docs.kernel.org/6.12/mm/split_page_table_lock.html).** For example, a [locking PTE walk](https://github.com/torvalds/linux/blob/v6.12/mm/pagewalk.c#L66-L71) finds the lock through [`ptdesc->ptl`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2912-L2939) when split locks are enabled. Otherwise it uses [`mm->page_table_lock`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2964-L2971).

```c
ptl = pte_lockptr(mm, &pmdval);
spin_lock(ptl);
```

*Linux v6.12 [`__pte_offset_map_lock()`](https://github.com/torvalds/linux/blob/v6.12/mm/pgtable-generic.c#L364-L382).*

**Observation 9. For each ordinary user page table, we found one 8-byte descriptor word whose value the [audited Linux v6.12 x86-64 paths](#validation-and-evidence) neither change nor depend on while the table is in use. Its offset depends on whether the page is the root.**

| Table | Word available during use | Why |
| --- | --- | --- |
| PGD root (`mm->pgd`) | Word 4 (`+40`, `page->private`) | The [root constructor](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L126-L154) records the list links and `pt_mm`. The root uses `mm->page_table_lock`, so it needs no `ptl`. |
| P4D (five levels only), PUD, PMD, PTE | Word 3 (`+32`, `page->index`) | [Only the PGD uses `pt_mm` on x86](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L116-L144). The [other members of this union](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L445-L447) serve s390 and PowerPC. |

With four levels, [`p4d_offset()` returns the PGD pointer](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable.h#L1201-L1207). Treating this folded P4D as a separate page would overwrite `pt_mm` at `+32` in the root descriptor.

This conclusion applies only while the page serves as a table. Initialize the word after construction, [wait for outstanding users](#removing-mappings-and-reclaiming-page-tables) and clear it before returning the page. Keep [Word 2 `NULL`](#global-pfn-walkers-and-union-constraints) at every level. A change in kernel version or configuration requires checking how Linux uses these words again, even if their offsets stay the same.

<details>
<summary>Which Linux paths limit reuse?</summary>

- **Root.** With [page-table isolation](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgalloc.h#L37-L46), the slot belongs to the descriptor of the first page of the PGD pair. [Xen PV](https://github.com/torvalds/linux/blob/v6.12/arch/x86/xen/mmu_pv.c#L1401-L1413) stores its user PGD pointer in Word 4 and is excluded.
- **Non-root tables.** The [P4D](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgalloc.h#L150-L166), [PUD](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L3135-L3149), [PMD](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L3052-L3073) and [PTE](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2981-L2999) setup and [teardown paths](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L53-L91) leave Word 3 alone. [Deferred PTE freeing](https://github.com/torvalds/linux/blob/v6.12/mm/pgtable-generic.c#L237-L254) uses Words 0–1 for `rcu_head`.
- **Other readers.** [Page diagnostics](https://github.com/torvalds/linux/blob/v6.12/mm/debug.c#L70-L80) can print Word 3 as a numeric index from a [snapshot of the descriptor](https://github.com/torvalds/linux/blob/v6.12/mm/debug.c#L123-L143). The x86 [memory hot-remove path](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/init_64.c#L988-L1004) interprets that index only for reserved pages. This analysis covers ordinary, non-reserved user tables.

</details>

### Page references, pins, and driver mappings

**Can a subsystem use `page->_refcount` to tell when its last user releases a page?** Even on a private page, [other CPUs can temporarily raise the count](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L42-L54).

<div class="background">

**Linux Invariant 6: A Linux reader can hold the last reference to a private page.**

| Event | Subsystem users | `_refcount` |
| --- | ---: | ---: |
| The subsystem allocates an ordinary 4 KiB page. | 1 | 1 |
| A Linux reader takes a temporary reference. | 1 | 2 |
| The last subsystem user [drops its reference](https://github.com/torvalds/linux/blob/v6.12/mm/page_alloc.c#L4821-L4843) with [`__free_page()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/gfp.h#L396). | **0** | **1** |
| The reader calls [`folio_put()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L1475-L1479). | 0 | 0 |

</div>

When the last subsystem user leaves, `_refcount` is still 1. When it reaches zero, the reader's [`__folio_put()`](https://github.com/torvalds/linux/blob/v6.12/mm/swap.c#L97-L113) returns the page to Linux without calling the subsystem's destructor.

The networking [page pool](https://docs.kernel.org/6.12/networking/page_pool.html) uses [`pp_ref_count`](https://github.com/torvalds/linux/blob/v6.12/include/net/page_pool/helpers.h#L223-L230) to detect when the [last fragment returns](https://github.com/torvalds/linux/blob/v6.12/include/net/page_pool/helpers.h#L305-L324). Only then does it check [`page_ref_count()`](https://github.com/torvalds/linux/blob/v6.12/net/core/page_pool.c#L736-L748) to decide whether it can recycle the page.

**Observation 10. If the last subsystem user must destroy metadata or recycle the page, the subsystem must track its users separately.** Keep a Linux reference until cleanup is complete and [borrowed fields are restored](https://github.com/torvalds/linux/blob/v6.12/mm/page_alloc.c#L864-L882).

<details>
<summary>How can a page-cache reader acquire a reference to a private page?</summary>

A [page-cache lookup](https://github.com/torvalds/linux/blob/v6.12/mm/filemap.c#L1802-L1819) can read a [folio](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L288-L316) pointer before eviction. Linux may reallocate the page before `folio_try_get()` runs. The reader takes a reference first, then discovers that the cache entry changed and drops the reference.

```c
	if (!folio_try_get(folio))
		goto repeat;

	if (unlikely(folio != xas_reload(&xas))) {
		folio_put(folio);
		goto repeat;
	}
```

*Linux v6.12 [`filemap_get_entry()`](https://github.com/torvalds/linux/blob/v6.12/mm/filemap.c#L1839-L1858).*

Even the page owner must [use Linux reference operations](https://github.com/torvalds/linux/blob/v6.12/mm/page_alloc.c#L4926-L4929) to preserve concurrent updates.

</details>

<details>
<summary>How user mappings and DMA pins affect page references on x86-64</summary>

A [`get_user_pages()`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L1381-L1397) reference keeps a page alive after its last tracked mapping disappears (`_mapcount == -1`) until the caller releases it with [`put_page()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L1540-L1551). On an ordinary 4 KiB page, each [DMA pin](https://docs.kernel.org/6.12/core-api/pin_user_pages.html) adds a [bias to `_refcount`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L1553-L1575).

| Driver operation | Effect on an ordinary 4 KiB page |
| --- | --- |
| [`vm_insert_page()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2219-L2231) | Except for the shared zero page, Linux [takes a reference and records the PTE in reverse mapping](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2053-L2061). Both `_refcount` and `_mapcount` increase by one. |
| [`remap_pfn_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2552-L2567) | The special PFN PTE adds no reverse mapping and [holds no page reference](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2703-L2708). Neither count increases. The owner must keep the frame valid while the mapping can be used. |

[`gup_fast()`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2899-L2939) rechecks the PMD and PTE after taking a reference or pin and releases it on a mismatch. A [special PFN PTE](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2925-L2926) stops this path before it acquires either.

</details>

## Proposed change

For ordinary 4 KiB user mappings, we propose allocating [one Linux `mm_struct` per `VmSpace`](#address-spaces-and-the-three-access-layers) and keeping its VMA tree empty throughout its lifetime ([Path A](#alternatives-and-tradeoffs)). Asterinas already manages virtual address ranges and permissions through `Vmar` and `VmMapping`. Based on [our analysis of Linux v6.12](#accessing-ptes-directly-layer-2), [removing the VMA layer](#accessing-ptes-through-vmas-layer-3) allows vOSTD to manage the user page tables directly as their sole software writer during normal operation. We assume [no host kernel or module path independently modifies valid tenant entries](#validation-and-evidence).

Linux can still [walk the user page tables concurrently](#protecting-lockless-page-table-walks). Sharing these tables therefore imposes two requirements on vOSTD.

- **Concurrency safety.** Preserve the [atomicity](#pte-encoding-and-atomic-updates), [memory ordering](#page-table-page-lifecycle-and-locks) and [page-table lifetimes](#removing-mappings-and-reclaiming-page-tables) that Linux readers rely on.
- **Semantic consistency.** Interpret and construct page-table entries according to [Linux's encoding rules](#pte-encoding-and-atomic-updates) and keep the associated metadata consistent.

Linux imposes different requirements on data pages and page-table pages. We therefore manage them separately.

- **Data pages.** Linux keeps the sandbox's physical memory grant allocated, so vOSTD can allocate and recycle individual frames within that grant. vOSTD reuses the [32 bytes available to the page owner](#global-pfn-walkers-and-union-constraints) in `struct page`, avoiding a separate metadata array for data frames.
- **Page-table pages.** Linux handles allocation and final reclamation because it [accounts for tables](#page-table-page-lifecycle-and-locks) and [waits for outstanding walks](#removing-mappings-and-reclaiming-page-tables). vOSTD reuses [one word of `struct ptdesc`](#how-struct-ptdesc-overlays-struct-page) per node. Using Word 4 in the root preserves `pt_mm`. Using Word 3 in every child preserves Linux's split locks.

Native OSTD reserves a 64-byte `MetaSlot` for each physical page. vOSTD retains all four fields for [data frames](#data-frame-metadata) and only the node-specific metadata for [page tables](#page-table-metadata).

| `MetaSlot` field | Native OSTD (x86-64) | vOSTD data frame (`struct page`) | vOSTD page table (`struct ptdesc`) |
| --- | ---: | --- | --- |
| `storage` | 40 B | Word 4, inline metadata or a pointer | Word 4 for the root, Word 3 for each non-root table |
| `ref_count` | 8 B | Word 1 | Omitted |
| `vtable_ptr` | 8 B | Word 0 | Omitted |
| `in_list` | 8 B | Word 3 | Omitted |
| **Fixed storage** | **64 B** | **32 B reused** | **8 B reused** |

Most frame metadata types in Asterinas's native memory allocators and page cache are empty or smaller than 8 bytes. Anonymous pages use `()`, and vOSTD stores `CachePageMeta` directly in Word 4.

Only two kinds of pages in these paths need more than 8 bytes. Slab pages use `Link<SlabMeta>`, and the first page of each free buddy block uses `Link<FreeHeadMeta>`. The two list pointers in `Link` alone occupy 16 bytes on x86-64. For both types, Word 4 holds a pointer to the [full metadata value stored separately](#data-frame-metadata).

Linux allocates and reclaims page-table pages, so vOSTD borrows them outside its generic `Frame<M>` ownership model. Every node has the same metadata type, `PageTablePageMeta`, and [dedicated cleanup paths](#page-table-metadata) release its children. vOSTD therefore needs no `vtable_ptr` to identify the metadata type or select a destructor.

*Native OSTD's `PageTablePageMeta` in `../ostd/src/mm/page_table/node/mod.rs`, with comments shortened.*

```rust
pub(crate) struct PageTablePageMeta<C: PageTableConfig> {
    nr_children: SyncUnsafeCell<u16>, // Occupied entries in this table.
    stray: SyncUnsafeCell<bool>,      // Detached from its parent.
    level: PagingLevel,               // L1 holds leaf PTEs.
    lock: AtomicU8,                   // Protects this node.
    _phantom: PhantomData<C>,
}
```

`nr_children` counts entries in this table alone. For example, if an L2 table points to one L1 table containing three 4 KiB mappings, the L2 count is 1 and the L1 count is 3. A zero count lets [`find_next()`](#reading-and-updating-entries) skip an empty table without scanning its entries.

`PhantomData<C>` takes no space. vOSTD stores the four remaining fields (5 bytes) and 3 reserved bytes in [one 8-byte word](#page-table-metadata).

vOSTD uses these node locks to [lock a virtual address range](#node-locking-and-table-reuse) for a cursor. Within that range, vOSTD reads and updates mappings directly in Linux's page tables. Linux allocates and reclaims page-table pages and coordinates TLB invalidation across CPUs.

| Component | Responsibility |
| --- | --- |
| Asterinas | Decide which addresses to map and with what permissions through `Vmar` and `VmMapping`. |
| vOSTD | Lock ranges, link tables, edit leaf PTEs directly and detach L1 tables. Track [data-frame references](#data-frame-metadata) and [per-table state](#page-table-metadata). |
| Endovisor | Connect each `VmSpace` to its Linux `mm`, validate service requests and route tenant faults. |
| Linux | Supply physical pages, create the roots, invalidate translations across CPUs and handle final teardown. Retain control of kernel mappings and global memory management. |

### 1. Address spaces and cursors

vOSTD preserves the semantics of OSTD's `VmSpace`, `Cursor` and `CursorMut` interfaces for ordinary 4 KiB user mappings. Each `VmSpace` corresponds to [one Linux `mm_struct` with no VMAs](#creating-and-activating-an-address-space).

#### Cursor operations

`VmSpace::cursor()` and `VmSpace::cursor_mut()` [lock a virtual address range](#node-locking-and-table-reuse) for the lifetime of the returned cursor. Both cursor types can inspect and traverse mappings within that range. `CursorMut` additionally supports mapping frames, changing permissions and removing mappings.

vOSTD can reuse OSTD's traversal and range-locking algorithms. Four parts of the cursor implementation depend on how Linux represents and manages page tables.

| Area | What changes in vOSTD |
| --- | --- |
| Page-table nodes | Find each node's [metadata in `struct ptdesc`](#page-table-metadata). During cursor creation or `map()`, [obtain missing tables from Linux](#allocating-page-table-pages) and link them locally. |
| Entry format | Implement [Linux's encoding rules](#reading-and-updating-entries) in `PteTrait::to_repr()` for reads and `PteTrait::from_repr()` for writes. |
| TLB invalidation | Send each [`TlbFlusher` batch](#flushing-the-tlb) to Linux synchronously. `unmap()` waits for invalidation to complete before returning. |
| Table reclamation | `unmap()` removes all mappings in the requested range but can detach only L1 tables. [Keeping upper levels linked](#node-locking-and-table-reuse) avoids taking `mmap_lock`. |

<details>
<summary>How Asterinas replaces a mapping on a copy-on-write fault</summary>

The Asterinas fault handler keeps the same sequence of cursor operations under one range lock. The L1 table stays linked, so the only host call for these edits is the TLB flush inside `unmap()`. The subsequent `sync_tlb_flush()` has no outstanding flush to wait for.

*Adapted from `VmMapping::handle_single_page_fault` in Asterinas (`kernel/core/src/vm/vmar/vm_mapping.rs`).*

```rust
let new_frame = duplicate_frame(&frame)?;
prop.flags |= PageFlags::W | PageFlags::ACCESSED | PageFlags::DIRTY;
cursor.unmap(PAGE_SIZE);
cursor.jump(va.start).unwrap();
cursor.map(new_frame.into(), prop);
cursor.flusher().sync_tlb_flush();
```

</details>

### 2. Page-table updates and reclamation

vOSTD walks Linux's page tables directly and protects updates with its own node locks. Three endovisor services let vOSTD request page-table pages, invalidate translations across CPUs and return detached tables to Linux.

| Proposed interface | Purpose |
| --- | --- |
| `vm_alloc_table(space, level)` | When a child table is missing, Linux [returns the physical address of one zeroed table](#allocating-page-table-pages) at the requested level. vOSTD links it to its parent. |
| `vm_flush_tlb(space, start, end, detached_l1)` | Linux [invalidates cached translations](#flushing-the-tlb) for the range and waits for completion. vOSTD passes `None` for ordinary updates or `Some(paddr)` when it detaches an L1 table. |
| `vm_free_table(paddr)` | After a vOSTD RCU grace period, vOSTD notifies Linux that its readers have finished using the detached L1 table. Linux [returns it to the pool](#returning-an-l1-table-to-the-pool) after its own RCU grace period. |

The first two calls run under node locks and must not sleep. The endovisor resolves `space` to a live Linux `mm` for both. The nonblocking `vm_free_table()` notification needs only the table's physical address because the original `VmSpace` may already be gone.

#### Node locking and table reuse

vOSTD retains OSTD's range-locking algorithm. Both `Cursor` and `CursorMut` lock the subtree covering the requested range using the node locks in [`PageTablePageMeta`](#page-table-metadata). These locks are independent of Linux's page-table locks.

vOSTD retains OSTD's RCU mechanism to protect cursors during lockless page-table traversal. After acquiring the node lock, a cursor checks the [`stray` flag](#page-table-metadata) and retries from the root if the table has been detached.

[Linux readers](#protecting-lockless-page-table-walks) do not participate in vOSTD RCU. A detached L1 table can therefore [return to the pool](#returning-an-l1-table-to-the-pool) only after [TLB invalidation](#removing-mappings-and-reclaiming-page-tables) and two RCU grace periods, first for vOSTD readers and then for Linux readers.

**Why keep empty upper-level tables?** Native OSTD can detach an entire subtree when `unmap()` covers its range. On Linux, readers such as [`ptdump`](#protecting-lockless-page-table-walks) rely on `mmap_lock` to keep upper-level tables stable. Acquiring [`mmap_lock`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mmap_lock.h#L141-L146) [can sleep](https://github.com/torvalds/linux/blob/v6.12/kernel/locking/rwsem.c#L1521-L1527), and a cursor must not sleep while holding node locks. vOSTD therefore keeps L2 and higher tables linked until [Linux takes `mmap_write_lock(mm)` during teardown](#releasing-an-address-space).

For example, suppose 4 KiB mappings fill an aligned 1 GiB range. With the L2 and L1 tables locked, `unmap()` can remove every mapping by detaching all 512 L1 tables. The empty L2 table stays linked with `nr_children == 0` so a later `map()` can reuse it.

#### Allocating page-table pages

vOSTD retains OSTD's page-table allocation strategy. Even a read-only cursor may allocate an empty L1 table to narrow the locked range from 1 GiB to 2 MiB. This does not create any user mappings.

Cursor creation and `map()` follow OSTD's traversal and locking rules. For each missing child table, vOSTD performs two steps under the parent node lock.

1. **Allocate the table.** vOSTD calls `vm_alloc_table(space, level)`. Linux takes a zeroed table from the [sandbox pool](#page-table-pool), updates the `mm` accounting as required for that level and returns the table's physical address.
2. **Link the table.** vOSTD initializes the child's [`PageTablePageMeta`](#page-table-metadata) and acquires the child's node lock. It then installs the parent entry following Linux's encoding and memory-ordering rules.

<details>
<summary>Entry format, accounting and allocation failures</summary>

vOSTD combines the child's physical address with Linux's [`_PAGE_TABLE`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L221) flags and publishes each entry with a Release store. With PTI enabled, vOSTD installs a top-level link in both roots under the same node lock. It [writes the user root first](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/pti.c#L124), then writes the kernel root with Linux's NX mask. Both entries point to the same child table and count as one link.

When allocating an L1, L2 or L3 table, `vm_alloc_table()` uses Linux's existing [`mm_inc_nr_*()` helpers](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2753) to update `mm->pgtables_bytes`. Linux excludes P4D and PGD pages from this count.

A level outside `1 <= level < paging_depth` returns `-EINVAL`. An empty pool for that level returns `-ENOMEM`. A failed call adds no page or charge. Tables linked by earlier calls remain available for reuse and stay charged to the same `mm`.

Each missing table requires one `vm_alloc_table()` call. With four-level paging and only the root present, mapping 512 pages of 4 KiB each into one aligned 2 MiB virtual range requires three calls. Spreading the same pages across 512 distinct 2 MiB ranges within one aligned 1 GiB region requires 514 calls. Both counts assume successful allocation and no intervening reclamation.

</details>

#### Reading and updating entries

vOSTD retains OSTD's atomic loads and stores for individual entries and adapts `PteTrait` to [Linux's page-table format](#pte-encoding-and-atomic-updates). `to_repr()` decodes a Linux entry into OSTD's `PteScalar` representation. `from_repr()` encodes a `PteScalar` as a Linux entry.

**Walking the tree.** `query()` needs no further locks, allocation or host calls. For ordinary 4 KiB mappings, `PteTrait::to_repr()` treats valid entries above L1 as links to child tables. At L1 a mapped entry identifies a frame even when bit 7 is clear. Native OSTD uses that bit to identify a leaf. Linux uses it for [cache policy](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L18). `find_next()` uses the same walk and skips absent entries and subtrees with [`nr_children == 0`](#page-table-metadata).

**Installing a mapping.** `map()` checks that the L1 slot is empty, transfers the frame reference to the mapping and increments `nr_children`. `PteTrait::from_repr()` encodes the frame address and `PageProperty` with [`_PAGE_SPECIAL`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L532) set and `_PAGE_DEVMAP` clear. vOSTD installs the encoded PTE atomically. With both bits clear, [`gup_fast()` could try to pin the frame](https://elixir.bootlin.com/linux/v6.12/source/mm/gup.c#L2916). Linux would track that pin independently of vOSTD's reference count. We found no such caller while [`current->mm`](https://elixir.bootlin.com/linux/v6.12/source/mm/gup.c#L3308) points to a tenant space.

**Changing permissions.** If `op` changes the flags or cache policy, `protect_next()` follows OSTD's `Entry::protect()` and replaces the PTE in one atomic store, preserving the frame and mapping type. Write-protecting a dirty page moves its dirty state from `_PAGE_DIRTY` to `_PAGE_SAVED_DIRTY`. Restoring write access reverses the change. Simply clearing `RW` would leave [the shadow stack encoding `RW=0, Dirty=1`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L160), which [`pte_write()` treats as writable](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L212) with `X86_FEATURE_SHSTK` enabled.

This store can overwrite `Accessed` or `Dirty` bits that the CPU sets after vOSTD reads the PTE. We accept this loss without a `cmpxchg` retry. Current Asterinas callers make no decisions based on these bits. For example, the page cache marks a shared file page dirty in `CachePage` before granting write access and checks that state for writeback. The [audited Linux readers](#accessing-ptes-directly-layer-2) need no exact access history for these mappings. With `_PAGE_DEVMAP` clear, [fast GUP stops at `_PAGE_SPECIAL`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2913-L2946) before it reaches `pte_write()`.

**Removing mappings.** Linux reclaims L2 and higher tables only when it [tears down the address space](#releasing-an-address-space). To [avoid taking `mmap_lock`](#node-locking-and-table-reuse), `unmap()` keeps these tables linked even when it removes every mapping in a `VmSpace`.

- **Detaching an L1 table.** The request must cover the L1 table's entire aligned 2 MiB range, and the cursor must already hold both locks (L2 first, then L1). vOSTD atomically clears the PMD entry that points to the L1 table. This detaches the L1 table without scanning its 512 PTEs. The L2 table stays linked even if it is now empty.
- **Clearing individual PTEs.** Otherwise, vOSTD holds the L1 lock and atomically clears each mapped PTE in the requested part of the 2 MiB range. It batches the removals for that range and keeps the L1 table linked even if empty.

In both cases, vOSTD retains the frame references until Linux [completes the TLB flush](#flushing-the-tlb). Linux [reclaims detached L1 tables](#returning-an-l1-table-to-the-pool) after both vOSTD and Linux readers have finished.

#### Flushing the TLB

vOSTD retains OSTD's `TlbFlusher` interface and batches invalidation requests locally. Linux already [tracks which CPUs use each address space](#address-spaces-and-the-three-access-layers) and maintains their TLB state. We therefore delegate cross-CPU TLB invalidation and synchronization to Linux.

Each `CursorMut` owns a `TlbFlusher`. Like Linux's [`mmu_gather`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/tlb.h#L362-L368), `issue_tlb_flush()` merges pending requests into the smallest range covering all affected addresses. This allows one call to Linux per batch at the cost of potentially invalidating translations for unchanged pages. Linux uses the range size to choose between per-page and full invalidation. `fork()` explicitly requests a full flush with `for_all()`.

Like OSTD, vOSTD uses `issue_tlb_flush_with()` to retain frame references until TLB invalidation completes, preventing premature frame reuse. When `unmap()` clears individual PTEs, each batch covers at most one aligned 2 MiB range. At 4 KiB per page, a preallocated buffer of 512 frame references suffices.

Before releasing the node locks, vOSTD calls `dispatch_tlb_flush()` to submit each nonempty batch through `vm_flush_tlb()`. With host interrupts enabled, the endovisor calls Linux's [`flush_tlb_mm_range()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L995-L1034), which [waits for the target CPUs to complete the flush](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L918-L932). On success, vOSTD releases the retained frame references and resets the batch. Since dispatch is synchronous, `sync_tlb_flush()` is a no-op.

#### Returning an L1 table to the pool

When vOSTD detaches an L1 table, CPUs may still [cache pointers to it](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L774-L786). vOSTD requests a separate flush for the table's 2 MiB range. Linux sets [`freed_tables = true`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L918-L932) to include CPUs in lazy TLB mode, which an ordinary flush can skip.

`unmap()` waits for the flush to complete. Two successive RCU callbacks then reclaim the detached table.

1. **vOSTD RCU.** Once existing vOSTD page-table walks have finished, the callback scans all 512 PTEs, atomically clears each mapped entry and releases its frame reference. It then calls `vm_free_table(paddr)` exactly once.
2. **Linux RCU.** Linux queues its own callback through [`call_rcu()`](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L247). Once existing Linux readers have finished, the callback resets the table and returns it to the [sandbox's pool](#page-table-pool).

<details>
<summary>Table accounting and callback requirements</summary>

vOSTD reserves an RCU callback record for each L1 table before the [pool](#page-table-pool) makes it available. Its embedded queue link lets `unmap()` enqueue the callback without allocating memory.

Before requesting the flush, `unmap()` dispatches any pending batch, marks the L1 table `stray`, atomically clears the parent PMD and decrements the parent's `nr_children`. It passes the table's physical address to `vm_flush_tlb(space, start, end, Some(paddr))`. Linux verifies ownership and the charge to this `mm`, marks the table pending and calls [`mm_dec_nr_ptes()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2812) once.

Any destructor triggered by the last frame reference must be safe to run in the vOSTD callback. The original `mm` may already be gone when vOSTD calls `vm_free_table(paddr)`. Linux rejects invalid addresses and tables that are not awaiting notification. It atomically changes the pool record from pending to queued before calling `call_rcu()`.

The Linux callback zeroes the page and Word 3 of its descriptor, preserves the Linux lock in Word 4 and returns the page to the L1 free list. The next owner initializes Word 3 before publishing the link.

</details>

### 3. Linux support for tenant address spaces

Each `VmSpace` corresponds to a Linux `mm_struct` with no VMAs. Linux remains responsible for [switching address spaces](#creating-and-activating-an-address-space) and tracking TLB state. Removing VMAs requires dedicated hooks to [handle page faults](#handling-page-faults) and [reclaim the remaining page tables during address-space teardown](#releasing-an-address-space).

#### Creating and activating an address space

**Creation.** `VmSpace::new()` calls `vm_create()` to allocate a fresh Linux `mm_struct`. Linux's [`mm_alloc()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/fork.c#L1327) initializes the empty VMA tree, CPU mask and TLB state. On x86-64, [`pgd_ctor()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/pgtable.c#L126) copies the kernel entries into the new root and leaves the user entries empty.

The endovisor skips `klet_space_make_area()` and sets `MMF_KERNELET` so Linux can identify the address space during [teardown](#releasing-an-address-space). VMA insertion and secondary MMUs remain excluded.

*Proposed pseudocode for the successful path through `klet_do_vm_create()` in `endovisor/space.c`.*

```c
sp = reserve_space(inst);
mm = kernelet_mm_alloc(inst->owner);
require(mm && mm->map_count == 0);

set_bit(MMF_KERNELET, &mm->flags);
bind_page_table_pool(mm, inst->page_table_pool);

sp->mm = mm;
sp->rec->root_paddr = __pa(mm->pgd);
publish_space(sp);
return sp->id;
```

vOSTD uses the returned space ID to read `root_paddr` from the shared record. Before the first page-table walk, it initializes `PageTablePageMeta` in [Word 4 of the root descriptor](#page-table-metadata).

*Proposed pseudocode for the successful path through `VmSpace::new()` in `vostd/src/mm/vm_space.rs`.*

```rust
fn new() -> VmSpace {
    let id = vm_create();
    let root = space_rec(id).root_paddr;

    init_root_meta(root, paging_depth);
    let user_root = pti_enabled.then(|| root + PAGE_SIZE);

    VmSpace { id, root, user_root }
}
```

With PTI active, the user root occupies the [next 4 KiB page](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgalloc.h#L37-L46). Both roots point to the same user-space subtrees, so vOSTD uses the first root's node lock and child count for both.

**Activation.** vOSTD may [access user memory directly](#handling-page-faults) before returning to user mode. The carrier must therefore be running in the target address space when `VmSpace::activate()` returns. If the carrier's current `mm` differs from the target, the endovisor calls [`kernelet_switch_mm()`](../tenant-memory-on-linux-page-tables.md#the-address-space-switch) synchronously inside `vm_activate()`.

*Proposed pseudocode for the successful path through `klet_do_vm_activate()` in `endovisor/space.c` with a nonzero space ID.*

```c
sp = klet_space_get(c->inst, id);
require(sp);

if (current->mm != sp->mm) {
    mmget(sp->mm);
    old = kernelet_switch_mm(sp->mm);
    c->cur_mm = sp->mm;
    mmput_async(old);

    blank = xchg(&c->blank_mm, NULL);
    if (blank)
        mmput_async(blank);
}

WRITE_ONCE(c->vrec.space, id);
klet_space_put(sp);
return 0;
```

<details>
<summary>How the carrier switches address spaces and releases its old references</summary>

If the requested `VmSpace` is already active on this vCPU, `activate()` returns immediately. Otherwise, with virtual interrupts masked, vOSTD takes an `Arc` reference to the new space and releases the previous one only after `vm_activate()` succeeds.

The carrier enters `vm_activate()` with host interrupts enabled. `kernelet_switch_mm()` consumes the reference acquired by `mmget()` and returns the carrier's reference to the old `mm`. On the first switch, `blank_mm` holds a second reference to that same empty address space. The endovisor drops each reference with [`mmput_async()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/fork.c#L1383) so activation never waits for teardown.

Linux switches the hardware page tables and updates its CPU mask and TLB state. Writing `CR3` alone would leave the mask out of date. A subsequent unmap in the new address space could [miss the carrier's CPU during the flush](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/tlb.c#L1023).

</details>

#### Handling page faults

Without VMAs, Linux can no longer dispatch tenant page faults through the prototype's [`vm_ops` callbacks](../tenant-memory-on-linux-page-tables.md#faults). We introduce two hooks in [`do_user_addr_fault()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/fault.c#L1272). One handles faults from tenant user code. The other handles faults when vOSTD accesses user memory directly in kernel mode.

**User-mode faults.** [Before Linux looks up a VMA](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/fault.c#L1326-L1329), `on_exception()` records the fault address and error code on the carrier. The existing [`on_resume()` hook](../into-user-mode-and-back.md#coming-back-by-an-exception) delivers the exception to vOSTD. Asterinas resolves the fault through the current `Vmar` and retries the instruction on success. Otherwise, it sends `SIGSEGV` to the faulting thread.

**Direct user copies.** Since [`VmSpace::activate()` switches address spaces synchronously](#creating-and-activating-an-address-space), `VmReader` and `VmWriter` can access user virtual addresses directly, just as in native OSTD. Hardware performs address translation and permission checks. vOSTD must also handle page faults raised by these accesses in kernel mode.

<div class="background">

**x86-64: SMAP and exception tables.** With Supervisor Mode Access Prevention (SMAP) enabled, kernel code uses `stac` to set `RFLAGS.AC` and temporarily permit access to user memory. It clears the flag with `clac` afterward. An exception table pairs each listed instruction with the address where execution can resume if it faults. Linux [searches several exception tables](https://github.com/torvalds/linux/blob/v6.12/kernel/extable.c#L49-L59), including those of the kernel and loaded modules. A kernelet image has a separate `.ex_table` that Linux does not search.

</div>

**Kernel-mode faults.** When a user copy faults, `on_kernel_fault()` looks up the faulting instruction in the kernelet's exception table. If no entry matches, Linux handles the fault as usual. Otherwise, the hook records the fault, clears the saved `RFLAGS.AC` bit and redirects execution to the recovery address. Back in normal context, vOSTD invokes Asterinas's page fault handler. If the handler resolves the fault, vOSTD resumes the copy where it stopped. Otherwise, vOSTD returns an error and the number of bytes already copied.

<details>
<summary>Recovery during user copies and hook placement in <code>do_user_addr_fault()</code></summary>

At image load, the endovisor verifies that every recovery address in the kernelet's `.ex_table` lies in its `.text` section. vOSTD brackets `rep movsb`, `memset` and atomic user accesses with `stac` and `clac`. It defers virtual interrupts while `RFLAGS.AC` is set or a recorded fault is still unread. On a matching fault, `on_kernel_fault()` updates the saved flags and `regs->ip` [before Linux re-enables interrupts](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/fault.c#L1257-L1283).

*Proposed early fault hooks in `arch/x86/mm/fault.c` (`do_user_addr_fault()`).*

```c
	// 1. Kernel-mode copy fault (`!user_mode(regs)`), after SMAP checks and before `faulthandler_disabled()`:
	if (!user_mode(regs) && current->carrier_hooks &&
	    current->carrier_hooks->on_kernel_fault(regs, error_code, address))
		return; // Saves fault, clears `X86_EFLAGS_AC`, redirects `regs->ip` to validated `.ex_table` recovery

	if (unlikely(faulthandler_disabled() || !mm)) { ... }
	local_irq_enable();
	...
	if (!(flags & FAULT_FLAG_USER))
		goto lock_mmap;

	// 2. Tenant user-mode fault (`FAULT_FLAG_USER`), before `lock_vma_under_rcu()`:
	if (current->carrier_hooks &&
	    current->carrier_hooks->on_exception(regs, X86_TRAP_PF, error_code, address))
		return; // The resume hook will deliver the pending exception.

	vma = lock_vma_under_rcu(mm, address);
```

</details>

#### Releasing an address space

Asterinas normally removes all user mappings through `Vmar::clear()` when it drops the last `VmarHandle`. When the last reference to the `VmSpace` is released, `VmSpace::drop()` uses a `CursorMut` to [remove any remaining mappings](#cursor-operations) and [complete the corresponding TLB invalidations](#flushing-the-tlb). It then drops the cursor and calls `vm_destroy()` to let Linux reclaim the address space.

**No sleeping during drop.** [`VmSpace::activate()`](#creating-and-activating-an-address-space) may release the last reference to the previous address space while virtual interrupts are disabled. Therefore, `VmSpace::drop()` must not sleep. During `unmap()`, vOSTD uses a [preallocated buffer for frame references](#flushing-the-tlb) and [preallocated RCU callback records for L1 tables](#returning-an-l1-table-to-the-pool). Any frame destructors that run during `drop()` must also be nonblocking. Linux completes address-space teardown asynchronously.

**Releasing the Linux address space.** `vm_destroy()` tells the endovisor that vOSTD has finished using the address space. The endovisor uses [`mmput_async()`](https://github.com/torvalds/linux/blob/v6.12/kernel/fork.c#L1375-L1389) so `vm_destroy()` can return without waiting for Linux to reclaim the remaining page tables.

<details>
<summary>How the endovisor handles calls still using the address space</summary>

Under a spinlock, `vm_destroy()` closes the address-space slot to new service calls and drops the endovisor's reference to the slot. Calls already in progress keep their references until they finish.

The last holder of a slot reference detaches the `mm` under the same lock, making the slot available for reuse. After releasing the lock, it calls `mmput_async()` to drop the endovisor's reference to the `mm`. If this brings `mm_users` to zero, Linux [queues `mmput_async_fn()`](https://github.com/torvalds/linux/blob/v6.12/kernel/fork.c#L1375-L1389) on a workqueue. The worker calls [`__mmput()`, which invokes `exit_mmap()`](https://github.com/torvalds/linux/blob/v6.12/kernel/fork.c#L1340-L1348). Otherwise, teardown waits until the last user releases the `mm`.

</details>

**Reclaiming page tables.** vOSTD [keeps upper-level page tables linked](#node-locking-and-table-reuse) even after it removes all user mappings. When Linux's `exit_mmap()` finds no VMAs, it [skips `free_pgtables()`](https://github.com/torvalds/linux/blob/v6.12/mm/mmap.c#L1910-L1936). We therefore add a `kernelet_exit_mmap()` hook to this branch to reclaim the remaining tables while Linux already holds `mmap_lock` for writing.

<details>
<summary>Teardown in the empty-VMA branch of <code>exit_mmap()</code></summary>

Once no vOSTD walker can access the address space, `kernelet_exit_mmap()` walks the tenant page tables. With PTI enabled, it follows links from either root and visits each shared subtree only once. It atomically clears remaining leaf PTEs without invoking Page Table Check hooks, clears the tenant entries in each root and flushes the address space with `freed_tables = true`. It then queues Linux RCU callbacks for the tables it detached. Tables already pending reclamation follow their existing callback path.

Linux must deduct all outstanding page-table charges from `mm->pgtables_bytes` before [freeing the `mm`](https://github.com/torvalds/linux/blob/v6.12/kernel/fork.c#L818-L836). This includes any charge for a page that vOSTD had no time to link before a forced shutdown. Linux reclaims that page when it [destroys the pool](#sandbox-shutdown).

Linux clears the borrowed Word 4 of `mm->pgd` once vOSTD has stopped using the root. It leaves `pt_list` and `pt_mm` intact for Linux until [`pgd_free()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L487-L493). For non-root tables, the Linux RCU callback clears Word 3 before returning each page to the pool.

*Proposed in-tree teardown hook in `mm/mmap.c` (`exit_mmap()`).*

```c
	vma = vma_next(&vmi);
	if (!vma || unlikely(xa_is_zero(vma))) {
		mmap_read_unlock(mm);
		mmap_write_lock(mm);
		if (kernelet_mm_is_active(mm))
			kernelet_exit_mmap(mm);
		goto destroy;
	}
```

</details>

#### Sandbox shutdown

A forced shutdown (`KLET_KILL`) may prevent vOSTD from completing its cleanup. Once all vCPUs have stopped, Linux takes responsibility for reclaiming the sandbox's entire memory grant. It releases the [page-table pool](#page-table-pool) only after every address space in the sandbox has completed [`exit_mmap()`](#releasing-an-address-space) and all pending Linux RCU callbacks for the pool have finished.

<details>
<summary>How Linux finishes cleanup after a forced shutdown</summary>

A shutdown can interrupt the [vOSTD callback](#returning-an-l1-table-to-the-pool) before it calls `vm_free_table()` for a detached L1 table. The endovisor finishes any notifications already in progress. Linux then queues an RCU callback for each detached table still awaiting notification.

Once all address spaces have completed `exit_mmap()`, Linux calls [`rcu_barrier()`](https://docs.kernel.org/6.12/RCU/rcubarrier.html) to wait for callbacks queued during teardown and earlier unmaps. Linux then visits every page in the pool, including pages that vOSTD never linked. It clears any remaining borrowed descriptor words, runs the matching table destructors, returns the pages to the allocator and frees the pool records.

Linux reclaims the entire data grant without repeating individual vOSTD frame drops. It frees external data-frame metadata, zeroes the [borrowed words](#data-frame-metadata) on data pages and returns the pages via `__free_page()`.

</details>

### 4. Physical pages and metadata

At sandbox creation, the endovisor gives vOSTD a fixed set of [data frames](#data-frame-metadata) to allocate and recycle. It also creates a separate [pool for non-root page tables](#page-table-pool) managed by Linux. Both kinds of pages retain stable physical addresses, which vOSTD uses to locate their metadata in Linux's page descriptors.

**Locating page metadata.** With `CONFIG_SPARSEMEM_VMEMMAP=y`, the endovisor gives vOSTD the base address of [`vmemmap`](#locating-physical-page-metadata) (`vmemmap_base`) and the size of `struct page` in bytes (`page_stride`) at sandbox creation. For any 4 KiB page in the sandbox, vOSTD computes the descriptor address as `vmemmap_base + (paddr >> 12) * page_stride`. The same calculation applies to data frames and page-table pages.

<details>
<summary>Layout information supplied at sandbox creation</summary>

This calculation requires [`vmemmap` to support direct indexing by PFN](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/memory_model.h#L34-L38). With [classic SPARSEMEM](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/memory_model.h#L40-L55), Linux must first look up the memory section, so a single base address and stride are insufficient.

Along with the [runtime base address](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable_64.h#L258) and stride, the endovisor supplies the checked field offsets for data frames, roots and non-root tables. It also supplies the paging depth, `_PAGE_TABLE` including encryption bits, active PTI state and kernel-root NX mask.

</details>

#### Data-frame metadata

For each ordinary 4 KiB data frame, vOSTD reuses [Words 0, 1, 3 and 4](#global-pfn-walkers-and-union-constraints) of `struct page` to retain all four fields of OSTD's `MetaSlot`. The vtable pointer, reference count and list ID each occupy 8 bytes, leaving **8 bytes for metadata storage**. Word 4 holds either the metadata itself or a pointer to separately allocated storage.

| Offset | Size | Field | Purpose |
| --- | --- | --- | --- |
| `+0` | 8 B | Linux `flags` | Linux manages page and allocator state. |
| `+8` (Word 0) | 8 B | Tagged `vtable_ptr` | Bit 0 stays clear for `PageTail()`. Bit 1 selects inline (0) or external (1) storage. |
| `+16` (Word 1) | 8 B | `ref_count: AtomicU64` | Tracks vOSTD ownership independently of [temporary Linux references](#page-references-pins-and-driver-mappings). |
| `+24` (Word 2) | 8 B | Linux `mapping` | vOSTD keeps this field `NULL` throughout ownership to [preserve all three Linux checks](#global-pfn-walkers-and-union-constraints). |
| `+32` (Word 3) | 8 B | `in_list: AtomicU64` | Stores the ID of the frame's list, or zero if the frame belongs to no list. |
| `+40` (Word 4) | 8 B | Inline `M` or a pointer to `M` | Stores `M` directly if its size and alignment are both at most 8 bytes. Otherwise it stores the pointer from a `Box<M>`. |
| `+48..+64` | 16 B | Linux `_mapcount`, `_refcount` and `memcg_data` | Linux retains control of these fields. |

**Distinguishing inline and external storage.** Before tagging `vtable_ptr` in Word 0, vOSTD verifies that the vtable address is 8-byte aligned, so its three lowest bits are zero. vOSTD leaves bit 0 clear for [`PageTail()`](#global-pfn-walkers-and-union-constraints) and uses bit 1 to indicate whether Word 4 holds the metadata itself (0) or a pointer to external storage (1). It clears bit 1 before using the vtable pointer. With `CONFIG_PAGE_POOL` enabled, Word 0 must also pass [Linux's `PP_SIGNATURE` check](https://github.com/torvalds/linux/blob/v6.12/mm/page_alloc.c#L875-L877) when the page is freed.

**External metadata.** Native OSTD derives a frame's physical address from the address of its `Link<M>` because the link starts at the beginning of the frame's `MetaSlot`. When vOSTD stores the link separately, it adds a non-owning pointer to the frame's `struct page` so a list cursor can find the frame. This adds one 8-byte pointer per external link on x86-64.

<details>
<summary>How vOSTD maintains the owner pointer in <code>Link&lt;M&gt;</code></summary>

The private field `owner: Option<NonNull<StructPage>>` lives in the external link. The 32-byte layout above stays unchanged. Word 3 still lets vOSTD check list membership given the frame address.

- **Insertion.** `Link::new()` initializes `owner` to `None`. Once the frame is known, `insert_before()` sets `owner` to the frame's `struct page`, records the list ID in Word 3 and transfers ownership of the `UniqueFrame` to the list via `into_raw()`.
- **Traversal.** The link and its `struct page` stay at stable addresses while linked. `current_meta()` exposes only `&mut M`, so callers cannot replace the link or change `owner`.
- **Removal.** `take_current()` takes and clears `owner`, derives the original physical address from the `struct page` pointer and calls `UniqueFrame::from_raw()` exactly once. It unlinks the node and clears Word 3 before returning the frame. Dropping the list uses the same removal path.

</details>

#### Page-table metadata

vOSTD stores `PageTablePageMeta` in [one 8-byte word of `struct ptdesc`](#how-struct-ptdesc-overlays-struct-page). It uses Word 4 (`+40`) for the root and Word 3 (`+32`) for every non-root table. The walk starts at `mm->pgd` and follows links to child tables, so vOSTD knows which word to use before reading `level`.

With PTI enabled, [both roots share the metadata](#creating-and-activating-an-address-space) in the first root page's descriptor. A folded P4D still refers to the root and uses Word 4. A separately allocated P4D uses Word 3, like PUD, PMD and PTE tables.

vOSTD accesses only the selected 8-byte word. It never takes an exclusive reference to the whole Linux descriptor.

vOSTD gives `PageTablePageMeta` a size and alignment of 8 bytes. The four fields it retains from OSTD occupy 5 bytes, leaving 3 reserved bytes.

| Field | Size | Purpose |
| --- | --- | --- |
| `nr_children: u16` | 2 B | Count user mappings at L1 or links to user page tables at higher levels. |
| `stray: bool` | 1 B | Indicate whether the table has been detached from its parent. |
| `level: u8` | 1 B | Identify the paging level when interpreting entries. |
| `lock: AtomicU8` | 1 B | Serialize cursor access to this node during range locking. |
| Reserved | 3 B | Keep these bytes zero. |

**Initialization.** Like native OSTD, vOSTD initializes all fields of `PageTablePageMeta` to zero except `level`. The root's level equals the active paging depth. Each child's level is one less than its parent's. vOSTD acquires the new child's node lock before [linking it to its parent](#allocating-page-table-pages).

<details>
<summary>Why a table needs fewer fields than a data frame</summary>

- **`ref_count`.** Linux manages table lifetimes, while vOSTD protects concurrent access with [node locks and RCU](#node-locking-and-table-reuse).
- **`vtable_ptr`.** All page tables share one metadata type and use dedicated cleanup paths for [detached L1 tables](#returning-an-l1-table-to-the-pool) and [address-space teardown](#releasing-an-address-space).
- **`in_list`.** Linux manages the [page-table pool](#page-table-pool), so vOSTD does not track table pages in its frame lists.

</details>

#### Page-table pool

vOSTD [requests a missing child table](#allocating-page-table-pages) while holding the parent node lock, so `vm_alloc_table()` must not sleep. Since [initializing a page-table lock can sleep](#page-table-page-lifecycle-and-locks), Linux prepares page-table pages in advance. Each sandbox has a dedicated pool shared by all its address spaces, with a separate free list for each non-root paging level.

**Tracking ownership.** The sandbox owns every page in the pool. When [a `VmSpace` is destroyed](#releasing-an-address-space), Linux walks its page tables to return the remaining non-root tables to the pool. At [sandbox shutdown](#sandbox-shutdown), Linux releases the entire pool, including any pages that vOSTD never linked.

**Preparing page-table pages.** Linux [initializes each page for its paging level](#page-table-page-lifecycle-and-locks) when it creates the pool. Reusing a page in another address space preserves its `ptdesc` and any per-table lock. Linux charges L1–L3 pages to `mm->pgtables_bytes` [on allocation](#allocating-page-table-pages) and removes the charge [when vOSTD reports a detached L1 table](#returning-an-l1-table-to-the-pool) or [at address-space teardown](#releasing-an-address-space). These pages count toward [`NR_PAGETABLE`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2981-L3149) even while idle. Linux runs their destructors only when it [destroys the pool](#sandbox-shutdown).

### 5. Side effects of removing VMAs

| Host feature | Compatibility limit or requirement |
| --- | --- |
| Inspection and debugging | [`/proc/<pid>/maps`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/task_mmu.c#L130-L143) omits tenant mappings. Host debuggers that rely on VMA lookups cannot read tenant memory. |
| Memory accounting | Carrier RSS excludes tenant data frames, so the [host OOM score](https://github.com/torvalds/linux/blob/v6.12/mm/oom_kill.c#L227-L232) understates their cost. Use endovisor statistics for usage and the sandbox's `memory.max` for limits. |
| Secondary MMUs | Direct PTE updates omit `mmu_notifier` callbacks. KVM and IOMMU SVA clients cannot share the tenant `mm`. |
| 32-bit system calls | The tenant `mm` has no Linux vDSO. Both Kernelet host configurations disable `CONFIG_IA32_EMULATION`. Hosts built with it must boot with `ia32_emulation=0` or intercept 32-bit entry. |
| Linux 6.12 compatibility | Use a kernel with the [`migrate_to_node()` fix](https://cdn.kernel.org/pub/linux/kernel/v6.x/ChangeLog-6.12.5) for empty VMA trees (CVE-2024-56611), included in 6.12.5. Recheck empty-VMA assumptions on upgrade. |

## Alternatives and tradeoffs

**PTE update approaches.**

| Approach | Where the work runs | Main tradeoff |
| --- | --- | --- |
| Self-managed `CR3` (rejected) | Kernelet activates a separate page-table root. | Linux would fail to track that root for scheduling, faults, and cross-CPU TLB shootdowns. |
| Existing services (baseline) | The endovisor uses a static `VM_PFNMAP` VMA and Linux helpers. | Reuses the VMA lifecycle, but every mapping or protection change pays a host service call under `mmap_lock`. |
| Linux writes all leaves without VMAs | vOSTD batches mapping edits to Linux. | Keeps PTE encoding in Linux, but commits pay a host boundary crossing per batch. |
| One static VMA (Path B) | Linux applies batches under a `VM_PFNMAP` VMA. | Retains Linux fault, teardown, and `smaps` VMA paths, but leaves Layer 3 walkers and VMA locking on the mapping path. |
| Direct entry updates without VMAs (Path A, proposed) | vOSTD links tables and edits leaf PTEs. Linux supplies and accounts for table pages and performs TLB shootdowns. | Local updates depend on Linux entry encodings, PTI rules and the Model B trust assumptions. |

**Metadata placement alternatives.** A GiB of contiguous, 2 MiB-aligned memory mapped with 4 KiB pages needs 512 L1 tables. These estimates cover additional fixed storage for vOSTD metadata only. They exclude [L1 callback records](#returning-an-l1-table-to-the-pool), upper levels, spare pool capacity, kernel mappings for metadata, host pool records and external data-frame metadata.

| Metadata option | Extra memory per GiB | Main tradeoff |
| --- | --- | --- |
| Duplicate 64 B `MetaSlot` array for all pages | `16 MiB` (`1.56%`) | Zero `struct page` layout coupling, but duplicates metadata alongside Linux `vmemmap` and requires a `paddr -> slot` lookup directory. |
| Reuse 32 B per data frame and allocate a separate 8 B slot per table | `4 KiB` (512 × 8 B) | Independent of `ptdesc` field usage. Requires a separate way to find each table's slot. |
| Add `PGTY_kernelet` to Linux `enum pagetype` | `0 B` | Adds an explicit page-type tag and 24 low bits in `page_type`, but requires intrusive host patches in `include/linux/page-flags.h` and `mm/debug.c`. |
| Reuse [32 B per data frame](#data-frame-metadata) and [one word per table](#page-table-metadata) (proposed) | `0 B` | Needs no separate array. Requires checking both descriptor layouts and how Linux uses each borrowed word on every supported host. |

## Implementation and integration

Incorporating this proposal requires coordinated updates across Linux host patches, the endovisor, vOSTD, and the Kernelet Book:

- **Linux in-tree host changes:**
  - Enable `CONFIG_SPARSEMEM_VMEMMAP=y` in both host configuration fragments and require it at build time for [direct descriptor lookup](#4-physical-pages-and-metadata).
  - In the proposed `mm/kernelet_mm.c`, manage each sandbox's [page-table pool](#page-table-pool) by PFN and implement `vm_alloc_table()`, `vm_flush_tlb()` and `vm_free_table()`.
  - In the same file, export the startup layout and clear borrowed descriptor words on teardown. Use `static_assert` to check `sizeof(struct page)` and the byte offsets of `flags`, `lru`, `mapping`, `index`, `private`, `_mapcount`, `_refcount` and `memcg_data`.
  - Check the [`struct ptdesc` layout](#how-struct-ptdesc-overlays-struct-page) at build time. Verify that `pt_mm` and `pt_index` overlap `page->index` at `+32`, and `ptl` and `_pt_pad_2` overlap `page->private` at `+40`. Both words must hold 8 bytes aligned to 8 bytes. Enable reuse only for audited host configurations.
  - `mm/mmap.c` (proposed): invoke `kernelet_exit_mmap()` from the empty-VMA path of `exit_mmap()` for active `MMF_KERNELET` address spaces.
  - `arch/x86/mm/fault.c` (proposed): install `on_kernel_fault` (before `faulthandler_disabled()`) and `on_exception` (before `lock_vma_under_rcu()`) in `do_user_addr_fault()`.
- **Endovisor and vOSTD:**
  - Export `vm_alloc_table`, `vm_flush_tlb` and the startup descriptor with the `vmemmap` layout, root and non-root offsets and PTE format. Validate `.ex_table` recovery targets in `.text` at image registration.
  - Forward the vOSTD callback's nonblocking `vm_free_table(paddr)` notification and track detached tables in the host pool through notification or forced shutdown.
  - Implement `Frame<M>` over the exported `vmemmap_base` and `page_stride`. Use bit 1 of Word 0 to interpret Word 4. Keep `ref_count` and `in_list` in Words 1 and 3. Maintain `Link<M>::owner` only while the frame belongs to a list.
  - Locate `PageTablePageMeta` by PFN and [root or child role](#page-table-metadata). Assert that its size and alignment are both 8 bytes. Initialize it before publication and clear the borrowed word only after the last user has finished.
  - Implement local table linking, PTI root updates, L1 detachment, atomic leaf PTE updates, `TlbFlusher` batching and `stac`/`clac`-guarded user copies.
- **Book chapters and component specifications:**
  - Update the design chapters listed in the header ([Carrier hooks and patch overview](../carrier-hooks.md), [Tenant memory on Linux's page tables](../tenant-memory-on-linux-page-tables.md), [What vOSTD adds on top](../what-vostd-adds-on-top.md), and [Into user mode and back](../into-user-mode-and-back.md)) once accepted.
  - Specify the startup parameters, allocation request and result, detached-table report, reclamation notification, errors and caller invariants in the [Endovisor specifications](../../endovisor/README.md) and [vOSTD API specifications](../../vostd/README.md).

## Validation and evidence

- **[Observation 9](#how-struct-ptdesc-overlays-struct-page).** With GCC 13.3 we checked both four-level configurations below and a variant of `linux/config.fragment` with five-level paging and PTI enabled. Compile-time assertions confirmed that `page->index` at `+32` and `page->private` at `+40` each occupy 8 aligned bytes in a 64-byte descriptor. In all three builds, disassembly of `arch/x86/mm/pgtable.o` showed `pgd_alloc()` storing `pt_mm` at `+32` and `pte_alloc_one()` accessing the split lock or its pointer at `+40`. These checks establish layout and access offsets only.
- **Static audit.** We checked preprocessed code, disassembly and relocations for two patched [Linux v6.12](https://github.com/torvalds/linux/tree/adc218676eef25575469234709c2d87185ca223a) builds (`linux/config.fragment` and `linux/runkl.config.fragment`, x86-64, GCC 11.4). Both used four levels and included `perf`, GUP-fast and multi-generation LRU. Both omitted [`ptdump`](https://github.com/torvalds/linux/blob/v6.12/mm/Makefile#L140).
- **Descriptor lookup.** Both four-level builds used classic SPARSEMEM with `CONFIG_SPARSEMEM_VMEMMAP` disabled. We rebuilt the layout checks with that option enabled in each fragment. In both variants and a five-level PTI build with `CONFIG_DEBUG_SPINLOCK=y`, compiled `pfn_to_page()` probes used `vmemmap_base + PFN * 64`, then added 40 bytes for the root or 32 bytes for a child. These probes do not exercise concurrent reuse.
- **Writer scope.** We examined built-in paths that can reach user page tables without a VMA. Neither `vmlinux` contained a direct call to `apply_to_page_range()`. The audit excludes loadable modules and raw physical-memory copies.
- **Scope.** The proposal covers ordinary 4 KiB sandbox RAM on native Linux v6.12 x86-64 with four or five paging levels and `CONFIG_SPARSEMEM_VMEMMAP=y`. Reuse assumes that no host extension writes or depends on the borrowed words during the table's lifetime. Huge mappings, secondary MMUs and paravirtualized page-table operations such as Xen PV remain outside this design.
- **TLB batching tests pending.** Check that sparse requests produce one covering range, `for_all()` covers the entire address space, and neither `sync_tlb_flush()` nor an empty dispatch enters Linux. Verify that a remote CPU loses write access by the time dispatch returns and that each detached L1 table gets a separate flush.
- **Descriptor tests pending.** Compare each descriptor address with Linux's `pfn_to_page()`. Exercise a folded P4D and a separately allocated P4D, with PTI on and off. Check that both PTI roots use one node lock. Verify that vOSTD updates preserve the PGD's `pt_mm` and list links, the Linux PTE and PMD locks, and `__page_mapping` at every level.
- **Pool tests pending.** Use noncontiguous PFNs in two sandboxes. Reject a foreign table address on flush and reclamation. Destroy one sandbox and verify that the other's tables remain usable. Check that the borrowed word is zero before each table destructor and before `pgd_free()`.
- **Address-space teardown tests pending.** Drop a populated `VmSpace` and one already cleared by `Vmar::clear()`. Release the last reference during `activate()` with virtual interrupts masked. Check that teardown neither sleeps nor allocates callback storage, each mapping releases one frame reference and the slot stays unavailable until the last service call finishes.
- **L1 accounting tests pending.** Destroy the original `mm` before the vOSTD callback runs. Repeat the notification while the Linux callback is queued and verify that Linux rejects it. Reuse the page in another `VmSpace` and verify zeroed entries, fresh metadata and correct per-`mm` charges with no change to `NR_PAGETABLE` from reuse.
- **Table allocation tests pending.** Race two cursors on one missing path and check for a single charge per L1–L3 page. Exhaust the L1 pool after linking L2 and verify that retrying reuses L2 without charging it again. Force exit before publication and between PTI root stores. Check that teardown recovers every page once and `mm->pgtables_bytes` returns to zero.
- **Correctness tests pending.** Exercise mapping with and without a missing table, permission changes, copy-on-write, and repeated unmap/remap with `CONFIG_PAGE_TABLE_CHECK=y`, `CONFIG_PAGE_POOL=y`, and PTI both enabled and disabled (verifying `__page_table_check_zero()` passes when returning grants). Run `kcompactd` and `/proc/kpageflags` scans across active grants and verify `KLET_KILL` cleanup of borrowed words and overflow metadata. Check that clearing one PTE leaves neighboring mappings intact. Also test concurrent user copies, `perf`, `gup_fast()`, `ptdump`, and pool exhaustion.
- **Table reuse tests pending.** Pause a cursor between reading the PMD and taking the node lock. Detach a populated L1 table and verify that the cursor retries on `stray`. Hold a Linux RCU reader across the vOSTD callback. Verify that the callback releases one reference per mapping, including aliases of the same frame, and that Word 3 retains `stray` until the Linux callback clears it and returns the page. Force shutdown before and after notification and check that each table is reclaimed exactly once.
- **External link tests pending.** Remove a frame and reinsert it into another list. Check that each removal returns the original frame with `owner` cleared and `in_list` zero. Drop a nonempty list and verify that each frame is released exactly once.
- **Measurements pending.** Compare the [current services](../what-it-costs.md#memory), both VMA designs, and Linux batch updates without VMAs, reporting host calls, flushes, and elapsed time separately for a populated table, a missing table, and an unmap with and without table reclamation.

## Open questions

1. How should vOSTD handle table-pool exhaustion when `CursorMut::map()` cannot return an allocation error?
2. How much pool capacity is needed for empty tables retained after small unmaps and detached tables awaiting both grace periods?
3. How much does direct leaf access save once table allocation (`vm_alloc_table`) and cross-CPU invalidation (`vm_flush_tlb`) are included?
4. How should `vm_alloc_table()` avoid sleeping on `CONFIG_PREEMPT_RT` kernels, where Linux `spinlock_t` can sleep?

## Decision and follow-up

Pending review.
