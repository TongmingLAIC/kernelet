// SPDX-License-Identifier: GPL-2.0

// Maps stable vCPU backing into a fixed window in Linux's GS region.
// The alias never escapes as a pointer. Other CPUs use the original backing.

#include <linux/cpu.h>
#include <linux/mm.h>
#include <linux/slab.h>
#include <linux/vmalloc.h>

#include <asm/pgtable.h>
#include <asm/processor.h>
#include <asm/tlbflush.h>

#include "kernelet.h"

struct klet_local_cpu {
	pte_t *ptes[KLET_LOCAL_PAGES];
	pte_t original[KLET_LOCAL_PAGES];
	struct klet_carrier *owner;
	u64 maps, unmaps;
};

static struct klet_local_cpu *local_cpus;

// Resolves all PTEs before any scheduler callback can use the window.
int klet_local_init(void)
{
	unsigned int cpu, page, level;

	// Remote scanners can cache aliases on CPUs outside the local protocol.
	// Supporting them requires exclusion or global invalidation at retirement.
	if (IS_ENABLED(CONFIG_DEBUG_KMEMLEAK) ||
	    IS_ENABLED(CONFIG_PROC_KCORE)) {
		pr_err("kernelet: GS window does not support kmemleak or /proc/kcore\n");
		return -EOPNOTSUPP;
	}
	BUILD_BUG_ON(offsetof(struct fixed_percpu_data, kernelet_window) !=
		     KLET_LOCAL_GS_OFFSET);
	BUILD_BUG_ON(sizeof_field(struct fixed_percpu_data, kernelet_window) !=
		     KLET_LOCAL_PAGES * PAGE_SIZE);
	local_cpus = kvcalloc(nr_cpu_ids, sizeof(*local_cpus), GFP_KERNEL);
	if (!local_cpus)
		return -ENOMEM;
	for_each_possible_cpu(cpu)
	{
		struct klet_local_cpu *local = &local_cpus[cpu];
		unsigned long base =
			(unsigned long)per_cpu_ptr(&fixed_percpu_data, cpu) +
			KLET_LOCAL_GS_OFFSET;

		for (page = 0; page < KLET_LOCAL_PAGES; page++) {
			unsigned long addr = base + page * PAGE_SIZE;
			pte_t *pte = lookup_address(addr, &level);

			if (!is_vmalloc_addr((void *)addr) || !pte ||
			    level != PG_LEVEL_4K || !pte_present(*pte)) {
				pr_err("kernelet: GS window requires dedicated vmalloc PTEs\n");
				kvfree(local_cpus);
				local_cpus = NULL;
				return -EINVAL;
			}
			local->ptes[page] = pte;
			local->original[page] = *pte;
		}
	}
	pr_info("kernelet: GS window offset=%u capacity=%lu bytes per possible CPU, %u possible CPUs\n",
		KLET_LOCAL_GS_OFFSET, KLET_LOCAL_PAGES * PAGE_SIZE,
		num_possible_cpus());
	return 0;
}

// Prepares immutable PTE values while allocation and page lookup are allowed.
int klet_local_prepare(struct klet_carrier *c, size_t size)
{
	unsigned int page;

	if (!size || size > KLET_LOCAL_PAGES * PAGE_SIZE)
		return -EINVAL;
	c->local_pages = DIV_ROUND_UP(size, PAGE_SIZE);
	for (page = 0; page < c->local_pages; page++) {
		struct page *backing =
			vmalloc_to_page((char *)c->vrec + page * PAGE_SIZE);

		if (!backing)
			return -EINVAL;
		c->local_ptes[page] = mk_pte(backing, PAGE_KERNEL);
	}
	return 0;
}

// Publishes this carrier's alias with interrupts disabled on its current CPU.
// All local PCIDs, including global translations, are invalidated before use.
void klet_local_map(struct klet_carrier *c)
{
	struct klet_local_cpu *local;
	unsigned long seen;
	unsigned int page;

	BUG_ON(!irqs_disabled());
	local = &local_cpus[raw_smp_processor_id()];
	BUG_ON(local->owner);
	for (page = 0; page < c->local_pages; page++)
		set_pte(local->ptes[page], c->local_ptes[page]);
	__flush_tlb_all();
	local->owner = c;
	local->maps++;
	// Verify the actual GS translation, not just the newly written PTE.
	asm volatile("movq %%gs:%c1, %0"
		     : "=r"(seen)
		     : "i"(KLET_LOCAL_GS_OFFSET +
			   offsetof(struct klet_vcpu_rec, self_ptr))
		     : "memory");
	BUG_ON(seen != (unsigned long)c->vrec);
}

// Removes every alias before this carrier can run elsewhere or free backing.
void klet_local_unmap(struct klet_carrier *c)
{
	struct klet_local_cpu *local;
	unsigned int page;

	BUG_ON(!irqs_disabled());
	local = &local_cpus[raw_smp_processor_id()];
	BUG_ON(local->owner != c);
	for (page = 0; page < c->local_pages; page++)
		set_pte(local->ptes[page], local->original[page]);
	__flush_tlb_all();
	local->owner = NULL;
	local->unmaps++;
}

// Invalidates remote translations before the backing allocation can be freed.
// The alias is used only by its owning CPU, but privileged remote readers may
// have cached it. Local unmap alone cannot invalidate those translations.
static void klet_local_flush(void *unused)
{
	(void)unused;
	__flush_tlb_all();
}

void klet_local_free(struct klet_carrier *c)
{
	// Final references are dropped in process context after notifier detach.
	on_each_cpu(klet_local_flush, NULL, 1);
	vfree(c->vrec);
}

// Runs after the last carrier and its notifiers have gone away.
void klet_local_exit(void)
{
	u64 maps = 0, unmaps = 0;
	unsigned int cpu;

	for_each_possible_cpu(cpu)
	{
		struct klet_local_cpu *local = &local_cpus[cpu];

		BUG_ON(local->owner);
		maps += local->maps;
		unmaps += local->unmaps;
	}
	pr_info("kernelet: GS window maps=%llu unmaps=%llu live=0\n", maps,
		unmaps);
	BUG_ON(maps != unmaps);
	kvfree(local_cpus);
	local_cpus = NULL;
}
