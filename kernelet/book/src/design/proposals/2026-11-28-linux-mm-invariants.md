# 2026-11-28 Managing tenant address spaces without VMAs

- Status: Draft
- Author(s): Plucky923
- Discussion: Can vOSTD update tenant mappings directly while Linux continues to switch address spaces and read their page tables?
- Affected chapters: [Carrier hooks and patch overview](../carrier-hooks.md), [Carriers](../carriers.md), [Two stacks](../two-stacks.md), [Into user mode and back](../into-user-mode-and-back.md), [Stopping a kernelet](../stopping-a-kernelet.md), [Tenant memory on Linux's page tables](../tenant-memory-on-linux-page-tables.md), and [What vOSTD adds on top](../what-vostd-adds-on-top.md).
- Implementation or experiments: [Linux v6.12 x86-64 source audit](#validation-and-evidence) and [baseline measurements](../what-it-costs.md#memory). Direct updates in a VMA-free address space remain unimplemented.

<a id="2026-11-28-linux-mm-invariants-and-tenant-page-tables"></a>

## Summary

We propose **one Linux `mm_struct` with no virtual memory areas (VMAs) per tenant `VmSpace`**. Asterinas chooses the mappings. vOSTD links page tables, edits leaf page-table entries (PTEs) for ordinary 4 KiB mappings and detaches leaf tables under its node locks. Linux supplies and accounts for table pages, invalidates cached translations across CPUs and handles final teardown.

## Problem and motivation

The [current endovisor](../tenant-memory-on-linux-page-tables.md) creates a static VMA for each tenant address space. Mapping a page or changing its permissions requires a service call that takes `mmap_lock` and can block. In the [2 MiB write-protection benchmark](../what-it-costs.md#memory), 512 `vm_protect` calls and one TLB flush took a median of **111 µs**.

Asterinas already tracks address ranges and permissions in `Vmar` and `VmMapping`. Its `CursorMut` can edit many pages under one range lock and must not sleep. Letting vOSTD edit existing page tables locally would remove per-page calls, but Linux can still inspect the same entries. The design must preserve tenant isolation, the meaning Linux assigns to each entry and the synchronization that its readers rely on.

We examine ordinary 4 KiB user mappings on Linux v6.12 x86-64. The next two sections trace which Linux paths reach the page tables and how they synchronize with writers. Kernel mappings and global reclaim policies are outside scope. Changes in kernel version or configuration require a fresh audit.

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
| Both clear | Calls [`try_grab_folio_fast()`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2928-L2933) to acquire a reference or pin on the mapped page. |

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

On x86-64, a 4 KiB PTE page (L1) holds [512 entries](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_64_types.h#L97) covering 2 MiB of virtual address space. As soon as another CPU sees the parent PMD entry in the L2 table point to this page, it can walk any of those entries.

Linux must therefore make both the zeroed entries and the initialized metadata visible before publishing the PMD. The metadata lives in [`struct ptdesc`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm_types.h#L438), which overlays the page's `struct page`.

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

## Proposed change

For ordinary 4 KiB user mappings, we propose allocating [one Linux `mm_struct` per `VmSpace`](#address-spaces-and-the-three-access-layers) and keeping its VMA tree empty throughout its lifetime ([Path A](#alternatives-and-tradeoffs)). Asterinas already manages virtual address ranges and permissions through `Vmar` and `VmMapping`. Based on [our analysis of Linux v6.12](#accessing-ptes-directly-layer-2), [removing the VMA layer](#accessing-ptes-through-vmas-layer-3) allows vOSTD to manage the user page tables directly as their sole software writer during normal operation. We assume [no host kernel or module path independently modifies valid tenant entries](#validation-and-evidence).

Linux can still [walk the user page tables concurrently](#protecting-lockless-page-table-walks). Sharing these tables therefore imposes two requirements on vOSTD.

- **Concurrency safety.** Preserve the [atomicity](#pte-encoding-and-atomic-updates), [memory ordering](#page-table-page-lifecycle-and-locks) and [page-table lifetimes](#removing-mappings-and-reclaiming-page-tables) that Linux readers rely on.
- **Semantic consistency.** Interpret and construct page-table entries according to [Linux's encoding rules](#pte-encoding-and-atomic-updates) and keep the associated metadata consistent.

| Component | Responsibility |
| --- | --- |
| Asterinas | Decide which addresses to map and with what permissions through `Vmar` and `VmMapping`. |
| vOSTD | Lock ranges, link tables, edit leaf PTEs directly and detach L1 tables. Track [data-frame references and per-table state](#requirements-for-frames-and-page-tables). |
| Endovisor | Connect each `VmSpace` to its Linux `mm`, validate service requests and route tenant faults. |
| Linux | Supply physical pages, create the roots, invalidate translations across CPUs and handle final teardown. Retain control of kernel mappings and global memory management. |

### Requirements for frames and page tables

**Data frames.** Each mapping holds a vOSTD frame reference. Asterinas identifies a frame by its sandbox physical address, while a leaf PTE contains its host physical address. vOSTD must translate between the two in either direction without sleeping while a cursor holds a node lock. After removing a mapping, vOSTD retains the reference at least until Linux invalidates the old translation. Before reusing the frame, vOSTD must also exclude any Linux reference or pin that could still give access to its contents.

**Page-table pages.** For each table, vOSTD's `PageTablePageMeta` records a node lock, the table level, a count of live entries in that table (`nr_children`) and a flag indicating detachment (`stray`). We assume Linux can reserve space for this state in each table's `struct ptdesc` without interfering with its own fields. Linux can [free a detached L1 table](#reclaiming-a-detached-l1-table) only after TLB invalidation and completion of outstanding walks by both vOSTD and Linux.

### 1. Address spaces and cursors

vOSTD preserves the semantics of OSTD's `VmSpace`, `Cursor` and `CursorMut` interfaces for ordinary 4 KiB user mappings. Each `VmSpace` corresponds to [one Linux `mm_struct` with no VMAs](#creating-and-activating-an-address-space).

#### Cursor operations

`VmSpace::cursor()` and `VmSpace::cursor_mut()` [lock a virtual address range](#node-locking-and-table-reuse) for the lifetime of the returned cursor. Both cursor types can inspect and traverse mappings within that range. `CursorMut` additionally supports mapping frames, changing permissions and removing mappings.

vOSTD can reuse OSTD's traversal and range-locking algorithms. Four parts of the cursor implementation depend on how Linux represents and manages page tables.

| Area | What changes in vOSTD |
| --- | --- |
| Page-table nodes | Find each node's [metadata in `struct ptdesc`](#requirements-for-frames-and-page-tables). During cursor creation or `map()`, [obtain missing tables from Linux](#allocating-page-table-pages) and link them locally. |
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

vOSTD walks Linux's page tables directly and protects updates with its own node locks. Three endovisor services let vOSTD request page-table pages, invalidate translations across CPUs and return detached tables to Linux. All table addresses, including `root_paddr` and the `paddr` arguments below, are host physical addresses. Only data frames use [sandbox physical addresses](#requirements-for-frames-and-page-tables) in Asterinas.

| Proposed interface | Purpose |
| --- | --- |
| `vm_alloc_table(space, level)` | When a child table is missing, Linux [returns the physical address of one zeroed table](#allocating-page-table-pages) at the requested level. vOSTD links it to its parent. |
| `vm_flush_tlb(space, start, end, detached_l1)` | Linux [invalidates cached translations](#flushing-the-tlb) for the range and waits for completion. vOSTD passes `None` for ordinary updates or `Some(paddr)` when it detaches an L1 table. |
| `vm_free_table(paddr)` | After a vOSTD RCU grace period, vOSTD notifies Linux that its readers have finished using the detached L1 table. Linux [frees the table](#reclaiming-a-detached-l1-table) after its own RCU grace period. |

The endovisor resolves `space` to a live Linux `mm` for the first two calls. Both must complete without sleeping while vOSTD holds node locks. The nonblocking `vm_free_table()` notification needs only the table's physical address because the original `VmSpace` may already be gone.

#### Node locking and table reuse

vOSTD retains OSTD's range-locking algorithm. Both `Cursor` and `CursorMut` lock the subtree covering the requested range using the node locks in [`PageTablePageMeta`](#requirements-for-frames-and-page-tables). These locks are independent of Linux's page-table locks.

**When can vOSTD omit Linux's page-table locks?** Among the [Linux v6.12 paths we audited](#validation-and-evidence), we found no reader that relies on a Linux page-table lock (PTL) to keep a tenant mapping stable while accessing the frame. Two guards limit how Linux can obtain a frame from a tenant PTE.

- **No VMAs.** The tenant `mm` never contains a VMA. This excludes [ordinary GUP](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L1453-L1485), including the fallback from GUP-fast, and [`follow_pfnmap_start()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L6406-L6424), which requires a `VM_IO` or `VM_PFNMAP` VMA.
- **Special PTEs.** `map()` sets `_PAGE_SPECIAL` and clears `_PAGE_DEVMAP` on every tenant data mapping. `protect_next()` preserves both bits. [GUP-fast](#pte-encoding-and-atomic-updates) therefore stops before taking a reference or pin.

These guards still allow [`perf` to read through a user virtual address](https://github.com/torvalds/linux/blob/v6.12/arch/x86/events/core.c#L2953-L2964). Such reads depend on the translation that [Linux invalidates before frame reuse](#flushing-the-tlb). A reader that extracts a PFN can instead access the frame independently of that translation. [`pte_pfn()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable.h#L263-L268) ignores `_PAGE_SPECIAL`, so [new readers require review](#open-questions).

vOSTD retains OSTD's RCU mechanism to protect cursors during lockless page-table traversal. After acquiring the node lock, a cursor checks the `stray` flag and retries from the root if the table has been detached.

[Linux readers](#protecting-lockless-page-table-walks) do not participate in vOSTD RCU. [Reclaiming a detached L1 table](#reclaiming-a-detached-l1-table) therefore requires [TLB invalidation](#removing-mappings-and-reclaiming-page-tables) and two RCU grace periods, first for vOSTD readers and then for Linux readers.

**Why keep empty upper-level tables?** Native OSTD can detach an entire subtree when `unmap()` covers its range. On Linux, readers such as [`ptdump`](#protecting-lockless-page-table-walks) rely on `mmap_lock` to keep upper-level tables stable. Acquiring [`mmap_lock`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mmap_lock.h#L141-L146) [can sleep](https://github.com/torvalds/linux/blob/v6.12/kernel/locking/rwsem.c#L1521-L1527), and a cursor must not sleep while holding node locks. vOSTD therefore keeps L2 and higher tables linked until [Linux takes `mmap_write_lock(mm)` during teardown](#releasing-an-address-space).

For example, suppose 4 KiB mappings fill an aligned 1 GiB range. With the L2 and L1 tables locked, `unmap()` can remove every mapping by detaching all 512 L1 tables. The empty L2 table stays linked with `nr_children == 0` so a later `map()` can reuse it.

#### Allocating page-table pages

vOSTD retains OSTD's page-table allocation strategy. Even a read-only cursor may allocate an empty L1 table to narrow the locked range from 1 GiB to 2 MiB. This does not create any user mappings.

When a child table is missing during cursor creation or `map()`, vOSTD calls `vm_alloc_table(space, level)` under the parent node lock. Linux supplies a zeroed table with an initialized descriptor. vOSTD initializes the child's `PageTablePageMeta`, acquires its node lock and publishes the parent entry.

Even [initializing a page-table lock can sleep](#page-table-page-lifecycle-and-locks). How to satisfy the cursor's nonblocking requirement remains [open](#open-questions).

<details>
<summary>Entry format, accounting and allocation failures</summary>

vOSTD combines the child's physical address with Linux's [`_PAGE_TABLE`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L221) flags and publishes each entry with a Release store. With PTI enabled, vOSTD installs a top-level link in both roots under the same node lock. It [writes the user root first](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/mm/pti.c#L124), then writes the kernel root with Linux's NX mask. Both entries point to the same child table and count as one link.

Linux records each allocation against its `mm` before returning the physical address so it can [recover tables that vOSTD never linked](#releasing-an-address-space). For L1–L3, the constructor increments `NR_PAGETABLE` and `vm_alloc_table()` charges `mm->pgtables_bytes` through the [`mm_inc_nr_*()` helpers](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2753). Both counters exclude P4D and PGD pages.

`vm_alloc_table()` returns `-EINVAL` for a level outside `1 <= level < paging_depth` and `-ENOMEM` if allocation fails. A failed call leaves no new page or charge. Earlier allocations remain valid.

Each missing table requires one `vm_alloc_table()` call. With four-level paging and only the root present, mapping 512 pages of 4 KiB each into one aligned 2 MiB virtual range requires three calls. Spreading the same pages across 512 distinct 2 MiB ranges within one aligned 1 GiB region requires 514 calls. Both counts assume successful allocation and no intervening reclamation.

</details>

#### Reading and updating entries

vOSTD retains OSTD's atomic loads and stores for individual entries and adapts `PteTrait` to [Linux's page-table format](#pte-encoding-and-atomic-updates). `to_repr()` decodes a Linux entry into OSTD's `PteScalar` representation. `from_repr()` encodes a `PteScalar` as a Linux entry.

**Walking the tree.** `query()` needs no further locks, allocation or host calls. For ordinary 4 KiB mappings, `PteTrait::to_repr()` treats valid entries above L1 as links to child tables. At L1 a mapped entry identifies a frame even when bit 7 is clear. Native OSTD uses that bit to identify a leaf. Linux uses it for [cache policy](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable_types.h#L18). When a cursor recovers a frame from a leaf, vOSTD looks up the host address in the grant to obtain the [sandbox address](#requirements-for-frames-and-page-tables). The same lookup applies when releasing a mapping's frame reference. `find_next()` uses the same walk and skips absent entries and subtrees with `nr_children == 0`.

**Installing a mapping.** `map()` checks that the L1 slot is empty, transfers the frame reference to the mapping and increments `nr_children`. vOSTD looks up the host address of the granted frame. `PteTrait::from_repr()` encodes that host address and `PageProperty` with [`_PAGE_SPECIAL`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L532) set and `_PAGE_DEVMAP` clear. vOSTD installs the encoded PTE atomically. With both bits clear, [`gup_fast()` could try to pin the frame](https://elixir.bootlin.com/linux/v6.12/source/mm/gup.c#L2916). Linux would track that pin independently of vOSTD's reference count. We found no such caller while [`current->mm`](https://elixir.bootlin.com/linux/v6.12/source/mm/gup.c#L3308) points to a tenant space.

**Changing permissions.** If `op` changes the flags or cache policy, `protect_next()` follows OSTD's `Entry::protect()` and replaces the PTE in one atomic store, preserving the frame and mapping type. Write-protecting a dirty page moves its dirty state from `_PAGE_DIRTY` to `_PAGE_SAVED_DIRTY`. Restoring write access reverses the change. Simply clearing `RW` would leave [the shadow stack encoding `RW=0, Dirty=1`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L160), which [`pte_write()` treats as writable](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/pgtable.h#L212) with `X86_FEATURE_SHSTK` enabled.

This store can overwrite `Accessed` or `Dirty` bits that the CPU sets after vOSTD reads the PTE. We accept this loss without a `cmpxchg` retry. Current Asterinas callers make no decisions based on these bits. For example, the page cache marks a shared file page dirty in `CachePage` before granting write access and checks that state for writeback. The [audited Linux readers](#accessing-ptes-directly-layer-2) need no exact access history for these mappings. With `_PAGE_DEVMAP` clear, [fast GUP stops at `_PAGE_SPECIAL`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2913-L2946) before it reaches `pte_write()`.

**Removing mappings.** Linux reclaims L2 and higher tables only when it [tears down the address space](#releasing-an-address-space). To [avoid taking `mmap_lock`](#node-locking-and-table-reuse), `unmap()` keeps these tables linked even when it removes every mapping in a `VmSpace`.

- **Detaching an L1 table.** The request must cover the L1 table's entire aligned 2 MiB range, and the cursor must already hold both locks (L2 first, then L1). vOSTD atomically clears the PMD entry that points to the L1 table. This detaches the L1 table without scanning its 512 PTEs. The L2 table stays linked even if it is now empty.
- **Clearing individual PTEs.** Otherwise, vOSTD holds the L1 lock and atomically clears each mapped PTE in the requested part of the 2 MiB range. It batches the removals for that range and keeps the L1 table linked even if empty.

In both cases, vOSTD retains each mapping's frame reference until Linux [invalidates the old translation](#flushing-the-tlb). A reader that saved the physical address can access the frame independently of that translation. Before recycling the frame, the design must exclude such access or wait for it to finish. [Freeing the L1 table itself](#reclaiming-a-detached-l1-table) also requires both vOSTD and Linux readers to finish walking it.

#### Flushing the TLB

vOSTD retains OSTD's `TlbFlusher` interface and batches invalidation requests locally. Linux already [tracks which CPUs use each address space](#address-spaces-and-the-three-access-layers) and maintains their TLB state. We therefore delegate cross-CPU TLB invalidation and synchronization to Linux.

Each `CursorMut` owns a `TlbFlusher`. Like Linux's [`mmu_gather`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/tlb.h#L362-L368), `issue_tlb_flush()` merges pending requests into the smallest range covering all affected addresses. This allows one call to Linux per batch at the cost of potentially invalidating translations for unchanged pages. Linux uses the range size to choose between per-page and full invalidation. `fork()` explicitly requests a full flush with `for_all()`.

Like OSTD, vOSTD uses `issue_tlb_flush_with()` to retain frame references until TLB invalidation completes, preventing reuse while old translations remain valid. When `unmap()` clears individual PTEs, each batch covers at most one aligned 2 MiB range. At 4 KiB per page, a preallocated buffer of 512 frame references suffices.

Before releasing the node locks, vOSTD calls `dispatch_tlb_flush()` to submit each nonempty batch through `vm_flush_tlb()`. With host interrupts enabled, the endovisor calls Linux's [`flush_tlb_mm_range()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L995-L1034), which [waits for the target CPUs to complete the flush](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L918-L932). On success, vOSTD releases the retained frame references and resets the batch. Since dispatch is synchronous, `sync_tlb_flush()` is a no-op.

#### Reclaiming a detached L1 table

When vOSTD detaches an L1 table, CPUs may still [cache pointers to it](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L774-L786). vOSTD requests a separate flush for the table's 2 MiB range. Linux sets [`freed_tables = true`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L918-L932) to include CPUs in lazy TLB mode, which an ordinary flush can skip.

`unmap()` waits for the flush to complete. Two successive RCU callbacks then reclaim the detached table.

1. **vOSTD RCU.** Once existing vOSTD page-table walks have finished, the callback scans all 512 PTEs, atomically clears each mapped entry and releases its frame reference. It then calls `vm_free_table(paddr)` exactly once.
2. **Linux RCU.** Linux queues its own callback through [`call_rcu()`](https://elixir.bootlin.com/linux/v6.12/source/mm/pgtable-generic.c#L247). Once existing Linux readers have finished, the callback clears vOSTD's node metadata, runs the PTE table destructor and frees the page.

<details>
<summary>Table accounting and callback requirements</summary>

vOSTD reserves an RCU callback record for each L1 table before linking it. Its embedded queue link lets `unmap()` enqueue the callback without allocating memory.

Before requesting the flush, `unmap()` dispatches any pending batch, marks the L1 table `stray`, atomically clears the parent PMD and decrements the parent's `nr_children`. It passes the table's physical address to `vm_flush_tlb(space, start, end, Some(paddr))`. Linux verifies ownership and the charge to this `mm`, marks the table pending and calls [`mm_dec_nr_ptes()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/mm.h#L2812) once.

Any destructor triggered by the last frame reference must be safe to run in the vOSTD callback. Linux tracks detached tables independently of the original `mm`, which may already be gone when vOSTD calls `vm_free_table(paddr)`. Linux rejects invalid addresses and queues a callback only if it atomically changes the table's state from pending to queued.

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

sp->mm = mm;
sp->rec->root_paddr = __pa(mm->pgd);
publish_space(sp);
return sp->id;
```

vOSTD uses the returned space ID to read `root_paddr` from the shared record. Before the first page-table walk, it initializes [the root's node metadata](#requirements-for-frames-and-page-tables).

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

**No sleeping during drop.** [`VmSpace::activate()`](#creating-and-activating-an-address-space) may release the last reference to the previous address space while virtual interrupts are disabled. Therefore, `VmSpace::drop()` must not sleep. During `unmap()`, vOSTD uses a [preallocated buffer for frame references](#flushing-the-tlb) and [preallocated RCU callback records for L1 tables](#reclaiming-a-detached-l1-table). Any frame destructors that run during `drop()` must also be nonblocking. Linux completes address-space teardown asynchronously.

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

Before [freeing the `mm`](https://github.com/torvalds/linux/blob/v6.12/kernel/fork.c#L818-L836), Linux must clear all outstanding charges from `mm->pgtables_bytes`. A forced shutdown can interrupt vOSTD between allocating a table and linking it, or between unlinking it and reporting the detachment. Linux uses its [allocation records](#allocating-page-table-pages) to include these unreachable tables in reclamation exactly once.

Linux clears vOSTD's metadata in the root descriptor once vOSTD has stopped using the root. It preserves `pt_list` and `pt_mm` until [`pgd_free()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L487-L493). For each non-root table, the Linux RCU callback clears vOSTD's metadata, runs the matching destructor if required and frees the page.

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

A forced shutdown (`KLET_KILL`) can interrupt the [vOSTD callback](#reclaiming-a-detached-l1-table) before it calls `vm_free_table()`. After all vCPUs stop, the endovisor finishes processing outstanding notifications. Linux then queues an RCU callback for each detached L1 table still awaiting notification.

After every address space has completed [`exit_mmap()`](#releasing-an-address-space), Linux calls [`rcu_barrier()`](https://docs.kernel.org/6.12/RCU/rcubarrier.html) to wait for callbacks queued during teardown and earlier unmaps. It can then release the sandbox's data grant.

<a id="5-side-effects-of-removing-vmas"></a>

### 4. Side effects of removing VMAs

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
| Direct entry updates without VMAs (Path A, proposed) | vOSTD links tables and edits leaf PTEs. Linux supplies and accounts for table pages and performs TLB shootdowns. | vOSTD must validate frame ownership and preserve Linux entry encodings, PTI rules and reader synchronization. |

## Implementation and integration

Linux would implement the [three page-table services](#2-page-table-updates-and-reclamation) in `mm/kernelet_mm.c` and hook [fault handling](#handling-page-faults) and [teardown](#releasing-an-address-space). The endovisor would supply the paging depth, `_PAGE_TABLE` flags including encryption bits, PTI state, kernel-root NX mask and descriptor layout. vOSTD would update mappings and batch TLB invalidations.

On acceptance, specify the service contracts in the [Endovisor specifications](../../endovisor/README.md) and the cursor guarantees in the [vOSTD API](../../vostd/README.md). Check both during allocation, unmap and forced shutdown.

## Validation and evidence

**Scope.** The design targets ordinary 4 KiB user mappings on native Linux v6.12 x86-64 with four or five paging levels and `CONFIG_SPARSEMEM_VMEMMAP=y`. Host extensions must neither write nor depend on the descriptor fields while vOSTD uses them. Huge mappings, secondary MMUs and paravirtualized page-table operations such as Xen PV are excluded.

**Static audit.** We examined preprocessed code, disassembly and relocations for two patched [Linux v6.12](https://github.com/torvalds/linux/tree/adc218676eef25575469234709c2d87185ca223a) builds (`linux/config.fragment` and `linux/runkl.config.fragment`, x86-64, GCC 11.4). Both used four levels and included `perf`, GUP-fast and multi-generation LRU. Neither included [`ptdump`](https://github.com/torvalds/linux/blob/v6.12/mm/Makefile#L140) or directly called `apply_to_page_range()`. The audit excluded modules and raw physical-memory copies.

**Pending.** Verify that permission changes take effect on all CPUs, detached tables outlive concurrent walks and forced shutdown releases each page exactly once. Compare host calls, TLB flushes and elapsed time across the [mapping strategies](#alternatives-and-tradeoffs), including allocation and reclamation costs.

## Open questions

1. **Can a new kernel or module bypass [both guards](#node-locking-and-table-reuse) and rely on a PTL to keep a tenant mapping stable?** For example, a [PTE callback](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2798-L2828) could use the PFN to read the frame under the PTE lock. To support such a reader, vOSTD must hold that same lock while changing the PTE or detaching the populated L1 table. If the reader retains access after unlocking, [frame reuse must also wait for that access to end](#requirements-for-frames-and-page-tables).
2. How can `vm_alloc_table()` supply an initialized table without sleeping, including on `CONFIG_PREEMPT_RT`?
3. How should vOSTD handle `-ENOMEM` when `CursorMut::map()` cannot report allocation failure?

## Decision and follow-up

Pending review.
