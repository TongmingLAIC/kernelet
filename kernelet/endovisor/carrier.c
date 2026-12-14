// SPDX-License-Identifier: GPL-2.0
/*
 * vCPU carriers, the coroutine, the carrier hooks, and the service table.
 *
 * The whole control flow of a carrier is here:
 *
 *   holder                vCPU 0 carrier            vCPU 1 carrier
 *   ------                --------------            --------------
 *   KLET_CREATE
 *   fork, fork ---------> execveat(exec fd 0)       execveat(exec fd 1)
 *                          load_binary(): arrive     load_binary(): arrive
 *                          resume hook:              resume hook:
 *                            wait for every vCPU       wait for vcpu_boot
 *                          klet_enter() -> coroutine
 *                            kernelet_entry()
 *                              __ostd_main() -> main()
 *                                inject_scheduler
 *                                register_ap_entry
 *                                  -> vcpu_boot(1) --> (was waiting) klet_enter()
 *                                                        vcpu_entry(1)
 *                                                          idle loop / tasks
 *                                Task::run, Task::yield_now
 *                                  -> OSTD's own scheduler, OSTD's own stacks
 *                                     user_run
 *                          <- Linux stack
 *                          vm_activate adopts mm before returning to the guest
 *                          resume hook: apply regs, return to userspace
 *                          syscall hook: -> coroutine
 *   read(sandbox_fd, &exit, sizeof(exit)) ...
 *
 * Three rules the code exists to keep:
 *
 *  - no kernelet code runs on a carrier's Linux stack;
 *  - no Linux function runs on a kernelet stack. What the endovisor runs there
 *    is the stub of each service: the C wrapper the service table points at
 *    (klet_svc_log_write, klet_svc_vm_map, ..., and klet_svc_enter or
 *    klet_svc_enter5 behind it), which finds the carrier through `current`,
 *    packs the arguments and calls klet_run_on_linux_stack, the few
 *    instructions that move to the Linux stack and call klet_svc_body there;
 *    on the way back, every stub looks at the carrier's `doomed` mark (a fatal
 *    signal the body found pending) and leaves the kernelet for good if it is
 *    set, and the wrappers of vm_wait, vcpu_yield and stop also leave for
 *    good if the sandbox is stopping or dying, or (stop) always; user_run and
 *    klet_leave, which take the mirror off Linux's
 *    preemption count and switch to the Linux stack; klet_yield_body and
 *    klet_evict_leave, the same for the yield and exit stubs; klet_coro_main,
 *    which calls the kernelet's entry point on a vCPU's first coroutine and
 *    leaves if it ever returns; and, once, on the first log line,
 *    klet_measure_switch's timing loop. None of it calls a function of the
 *    Linux kernel: what it uses of Linux are the header helpers compiled into
 *    the module itself (`current`, the preemption count, the interrupt flag,
 *    the time-stamp counter, the signal bits), and a warning it would print
 *    waits for the Linux stack (see mirror_fault_pc); and
 *  - nothing the kernelet writes decides how much the endovisor changes Linux's
 *    own state. The mirrored preemption count is un-mirrored by measuring
 *    Linux's count, not by believing the kernelet's `masked`.
 *
 * Also here, because they belong to the sandbox and end with its carriers: the
 * kernelet-stack pool, and the kernelet's heap, kmalloc with a table of every
 * block mem_alloc handed out and mem_free has not taken back. When the last
 * carrier's lifeline closes, klet_sandbox_gone() frees the sandbox's address
 * spaces, every block still in the table and the whole stack pool, so that
 * nothing the kernelet held outlives the sandbox's carriers.
 */

#include <linux/compat.h>
#include <linux/entry-common.h>
#include <linux/fdtable.h>
#include <linux/file.h>
#include <linux/kernel.h>
#include <linux/kernelet.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/preempt.h>
#include <linux/resume_user_mode.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/sched/task.h>
#include <linux/signal.h>
#include <linux/slab.h>
#include <linux/thread_info.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>
#include <linux/freezer.h>
#include <linux/hrtimer.h>

#include <asm/asm.h>
#include <asm/cpufeature.h>
#include <asm/fpu/api.h>
#include <asm/fpu/xstate.h>
#include <asm/fsgsbase.h>
#include <asm/gsseg.h>
#include <asm/msr.h>
#include <asm/pkru.h>
#include <asm/processor.h>
#include <asm/ptrace.h>
#include <asm/segment.h>
#include <asm/trapnr.h>

#include <linux/net.h>
#include "kernelet.h"

/* ------------------------------------------------------------------ */
/* Carrier records                                                    */
/* ------------------------------------------------------------------ */

struct klet_carrier *klet_carrier_get(struct klet_carrier *c)
{
	refcount_inc(&c->refs);
	return c;
}

/*
 * A carrier record has two references for as long as its carrier lives: the
 * carrier's own, taken by klet_carrier_new() and dropped by
 * klet_carrier_lifeline_closed(), and the lifeline file's, dropped when the
 * file is released. Anyone else who looks a carrier up (a kick) takes one of
 * its own under inst->lock.
 */
void klet_carrier_put(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;

	if (!refcount_dec_and_test(&c->refs))
		return;
	if (c->task)
		put_task_struct(c->task);
	klet_local_free(c);
	kfree(c);
	atomic_inc(&klet_totals.carriers_freed);
	klet_inst_put(inst);
}

/*
 * Builds the bootstrap coroutine stack so that the first klet_switch() into it
 * lands in klet_coro_trampoline with the carrier in %r12.
 */
static void klet_coro_prepare(struct klet_carrier *c)
{
	u64 *sp = (u64 *)((char *)c->stack + KLET_STACK_SIZE);

	*--sp = 0; /* fake return address */
	*--sp = (u64)klet_coro_trampoline; /* klet_switch's `ret` target */
	*--sp = 0; /* rbp */
	*--sp = 0; /* rbx */
	*--sp = (u64)c; /* r12: the carrier */
	*--sp = 0; /* r13 */
	*--sp = 0; /* r14 */
	*--sp = 0; /* r15 */
	c->coro_sp = sp;
	c->state = KLET_NEW;
}

struct klet_carrier *klet_carrier_new(struct klet_inst *inst, int vcpu)
{
	struct klet_carrier *c;

	c = kzalloc(sizeof(*c), GFP_KERNEL);
	if (!c)
		return NULL;

	BUILD_BUG_ON(sizeof(*c->vrec) > KLET_CPU_LOCAL_OFFSET);
	c->vrec = vzalloc(KLET_CPU_LOCAL_OFFSET + inst->kind->cpu_local_size);
	if (!c->vrec) {
		kfree(c);
		return NULL;
	}
	if (klet_local_prepare(c, KLET_CPU_LOCAL_OFFSET +
					  inst->kind->cpu_local_size)) {
		vfree(c->vrec);
		kfree(c);
		return NULL;
	}

	c->hooks = klet_carrier_hooks;
	c->inst = inst;
	c->vcpu = vcpu;
	c->mirror_fault_pc = -1;
	refcount_set(&c->refs, 1);
	INIT_LIST_HEAD(&c->link);
	init_waitqueue_head(&c->idle_wq);

	/* The kernelet's own view of this virtual CPU. */
	c->vrec->self_ptr = (u64)(unsigned long)c->vrec;
	c->vrec->vcpu_id = vcpu;
	c->vrec->nr_vcpus = inst->nr_vcpus;
	atomic_set(&c->vrec->pending, 0);
	/*
	 * Masked, as a processor comes out of reset with IF clear: vOSTD unmasks
	 * once it can take a virtual interrupt, vCPU 0 right after kernelet_entry
	 * has published the host offsets and the others first thing in
	 * vcpu_entry. Unmasked from the start, the watch timer could redirect a
	 * carrier preempted in the first instructions of kernelet_entry into the
	 * upcall stub before vOSTD can find its own record (the upcall then
	 * reads the per-processor area at offset 0): seen once, with two
	 * sandboxes booting at the same time.
	 */
	c->vrec->irq_off = 1;
	c->vrec->user_aux_dirty = 3;
	/* OSTD's preemption word starts at "no guards, no preemption wanted". */
	c->vrec->preempt_info = KLET_PREEMPT_NO_REQUEST;
	c->state = KLET_NEW;

	/*
	 * Counted under the lock, together with the test of `dying` that every
	 * end of the sandbox sets under it (klet_end), and before anything is
	 * taken from the sandbox: either this carrier is counted first, and the
	 * sandbox cannot have exited until it is gone, or the sandbox was marked
	 * dying first, and this carrier never starts. A carrier must not have
	 * taken a stack from the pool before it is counted: an exit decided
	 * without it would give that stack back to vmalloc under it.
	 */
	c->task = get_task_struct(current);
	spin_lock(&inst->lock);
	if (inst->dying) {
		spin_unlock(&inst->lock);
		put_task_struct(c->task);
		vfree(c->vrec);
		kfree(c);
		return NULL;
	}
	klet_inst_get(inst); /* the record's, dropped when it is freed */
	list_add_tail(&c->link, &inst->carriers);
	atomic_inc(&inst->nr_carriers);
	spin_unlock(&inst->lock);
	atomic_inc(&klet_totals.carriers_made);

	/*
	 * Counted, so the sandbox's stacks stay until this carrier is gone. A
	 * failure from here on is a carrier that dies before it starts: it goes
	 * through the death notice, which gives back what was taken, uncounts
	 * it, ends the sandbox if it is live, and frees the sandbox's holdings if
	 * this was its last carrier.
	 */
	c->stack = (void *)(unsigned long)klet_kstack_alloc(inst);
	if (c->stack)
		c->reclaim_stack =
			(void *)(unsigned long)klet_kstack_alloc(inst);
	if (c->reclaim_stack)
		c->fpu_stage = (void *)__get_free_page(GFP_KERNEL | __GFP_ZERO);
	if (!c->stack || !c->reclaim_stack || !c->fpu_stage) {
		pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d): no %s for it\n",
			inst->slot, vcpu, current->pid,
			!c->stack	  ? "kernelet stack" :
			!c->reclaim_stack ? "maintenance stack" :
					    "FPU staging page");
		klet_carrier_lifeline_closed(c);
		return NULL;
	}
	klet_coro_prepare(c);
	/* Until the kernelet runs its first task, the stack an upcall may be
	 * pushed onto is this vCPU's bootstrap stack. */
	c->vrec->stack_limit = (u64)(unsigned long)c->stack;
	return c;
}

/*
 * Attaches the carrier to the current task: this is what makes it a carrier.
 * Installs the carrier's lifeline too, an open file of the endovisor in the
 * carrier's own descriptor table whose ->release is Linux's notice that the
 * carrier has died, however it died.
 */
int klet_carrier_attach(struct klet_carrier *c)
{
	struct file *file;
	int fd;

	file = klet_lifeline_create(c);
	if (IS_ERR(file))
		return PTR_ERR(file);

	fd = get_unused_fd_flags(0);
	if (fd < 0) {
		/*
		 * The caller sends the death notice itself, so the file's release
		 * must not send a second one: it gives back only its reference.
		 */
		file->private_data = NULL;
		fput(file);
		klet_carrier_put(c);
		return fd;
	}
	fd_install(fd, file);

	c->vrec->user_frame = (u64)(unsigned long)task_pt_regs(current);
	current->carrier_hooks = &c->hooks;
	set_syscall_work(KERNELET);
	return 0;
}

// Take a hardware snapshot while the caller pins the carrier.
static struct klet_tls klet_read_tls(void)
{
	struct klet_tls tls;

	savesegment(fs, tls.fsindex);
	savesegment(gs, tls.gsindex);
	tls.fs = x86_fsbase_read_cpu();
	tls.gs = x86_gsbase_read_cpu_inactive();
	return tls;
}

// Install user TLS in hardware and in Linux's context-switch state.
// With null selectors on FSGSBASE machines only the bases can differ.
// Teardown passes no live snapshot and performs a full restore.
static void klet_set_tls(const struct klet_tls *from, const struct klet_tls *to)
{
	if (from && boot_cpu_has(X86_FEATURE_FSGSBASE) && !from->fsindex &&
	    !from->gsindex && !to->fsindex && !to->gsindex) {
		if (from->fs != to->fs)
			x86_fsbase_write_cpu(to->fs);
		if (from->gs != to->gs)
			x86_gsbase_write_cpu_inactive(to->gs);
	} else {
		loadsegment(fs, to->fsindex);
		load_gs_index(to->gsindex);
		x86_fsbase_write_cpu(to->fs);
		x86_gsbase_write_cpu_inactive(to->gs);
	}
	current->thread.fsindex = to->fsindex;
	current->thread.gsindex = to->gsindex;
	current->thread.fsbase = to->fs;
	current->thread.gsbase = to->gs;
}

static void klet_restore_host_tls(struct klet_carrier *c)
{
	if (!c->tls_installed)
		return;
	preempt_disable();
	klet_set_tls(NULL, &c->host_tls);
	write_pkru(c->host_pkru);
	preempt_enable();
	c->user_live = false;
	c->tls_installed = false;
	c->user_tls_snapshot_valid = false;
}

/*
 * Unbinds the carrier from its Linux task. The record itself lives until the
 * lifeline is closed.
 */
static void klet_detach(struct klet_carrier *c)
{
	if (c->tls_installed)
		klet_restore_host_tls(c);
	clear_syscall_work(KERNELET);
	current->carrier_hooks = NULL;

	klet_sched_detach(c);
	klet_leave_space(c);

	{
		void *stack = xchg(&c->stack, NULL);
		void *reclaim_stack = xchg(&c->reclaim_stack, NULL);
		void *stage = xchg(&c->fpu_stage, NULL);
		struct mm_struct *mm = xchg(&c->blank_mm, NULL);

		if (stack) {
			c->coro_sp = NULL;
			c->state = KLET_DEAD;
			klet_kstack_put(c->inst, (u64)(unsigned long)stack);
		}
		if (reclaim_stack)
			klet_kstack_put(c->inst,
					(u64)(unsigned long)reclaim_stack);
		if (stage)
			free_page((unsigned long)stage);
		if (mm)
			mmput(mm);
	}
}

/*
 * The sandbox's last carrier is gone: everything the kernelet held goes back to
 * Linux now. Its address spaces; whatever the kernelet still held on its heap,
 * which is all of it for a kernelet that was stopped or evicted in mid-flight;
 * and the whole kernelet-stack pool, the stacks of the tasks it never ended
 * included. No kernelet code can be running, since every carrier that could
 * run it has died, and nothing of the endovisor's still points into any of
 * it. The rest (the grant, the exec files, the console and log, the control
 * group) goes when the sandbox is destroyed (sandbox.c).
 */
void klet_sandbox_gone(struct klet_inst *inst)
{
	unsigned long blocks, bytes;
	unsigned int stacks, busy;

	klet_spaces_destroy(inst);
	blocks = klet_heap_destroy(inst, &bytes);
	stacks = klet_kstack_pool_destroy(inst, &busy);
	pr_info("kernelet: sandbox %d is gone: %lu heap block(s) the kernelet still held freed (%lu bytes), %u kernelet stack(s) returned to vmalloc (%u still in use)\n",
		inst->slot, blocks, bytes, stacks, busy);
}

/* The lifeline was closed: this is the death notice. */
void klet_carrier_lifeline_closed(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;
	struct klet_vcpu_slot *vs = &inst->vslot[c->vcpu];
	bool live, last, claim = false;

	/*
	 * A carrier killed from outside while in user mode dies in Linux's exit
	 * path without a hook ever running again, so klet_detach() never ran
	 * for it. Whatever detach did not release is released here, which runs
	 * however the carrier died (the lifeline's last fput() in exit_files()
	 * defers its release to task work, so it runs from exit_task_work(), in
	 * the dying task's context): the blank mm's reference, and with it the module
	 * reference its binfmt holds, the kernelet stack and the FPU staging page.
	 * Before the carrier is uncounted: once the count is 0, the sandbox may
	 * exit, and its exit gives the whole stack pool back.
	 */
	{
		struct mm_struct *mm = xchg(&c->blank_mm, NULL);
		void *stack = xchg(&c->stack, NULL);
		void *reclaim_stack = xchg(&c->reclaim_stack, NULL);
		void *stage = xchg(&c->fpu_stage, NULL);

		if (stack)
			klet_kstack_put(inst, (u64)(unsigned long)stack);
		if (reclaim_stack)
			klet_kstack_put(c->inst,
					(u64)(unsigned long)reclaim_stack);
		if (stage)
			free_page((unsigned long)stage);
		if (mm) {
			pr_info("kernelet: sandbox %d: vcpu %d carrier died without detaching; its records released\n",
				inst->slot, c->vcpu);
			mmput(mm);
		}
	}

	spin_lock(&inst->lock);
	list_del_init(&c->link);
	if (inst->vcpus[c->vcpu] == c)
		inst->vcpus[c->vcpu] = NULL;
	if (vs->pid == c->task->pid) {
		vs->state = KLET_VCPU_GONE;
		vs->run_ns = c->task->se.sum_exec_runtime;
#ifdef CONFIG_SCHED_INFO
		vs->stolen_ns = c->task->sched_info.run_delay;
#endif
	}
	live = !inst->dying;
	last = atomic_dec_and_test(&inst->nr_carriers);
	if (!live)
		klet_check_exited_locked(inst, &claim);
	spin_unlock(&inst->lock);

	pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) lifeline closed%s\n",
		inst->slot, c->vcpu, c->task ? c->task->pid : 0,
		last ? ", the last one" :
		live ? ", the sandbox is dying" :
		       "");

	/*
	 * A carrier's death while the sandbox is live is the sandbox's death:
	 * killed by the OOM killer or an operator, it takes its virtual CPU
	 * with it, and the others would spin for ever on whatever locks it
	 * held. klet_end() kills the rest, arms the eviction sweep, and, if this
	 * was the last carrier, has the sandbox exit; for a sandbox that was
	 * dying already, the last carrier's death is its exit.
	 */
	if (live)
		klet_end(inst, KLET_END_KILLED, 0, KLET_KILLED_CARRIER_LOST);
	else if (claim)
		klet_sandbox_exited(inst);

	/*
	 * The carrier's own reference, and with it, once the lifeline file has
	 * given back its own, the record and the task_struct reference it holds.
	 *
	 * Nothing may still reach the record through the task first. A carrier
	 * killed in user mode never ran klet_detach(): its task_struct still
	 * points at the hooks, and its preempt notifier is still registered, and
	 * both would be used after the free, by the watch timer's and the sweep's
	 * look at `current` in the rest of do_exit(), and by the final
	 * schedule()'s sched_out notifier. The lifeline is released in
	 * exit_task_work(), in the dying task's own context, before that final
	 * schedule(), so they are undone here. A notifier may only be
	 * unregistered by its own task: if the lifeline is released anywhere
	 * else (a copy of the descriptor taken with pidfd_getfd(), closed after
	 * the carrier died), a record still attached is kept rather than freed,
	 * and the unload counts it.
	 */
	if (c->task == current) {
		int sig = current->exit_code & 0x7f;

		/*
		 * Every carrier ends by a signal; SIGKILL is the endovisor's own
		 * and the operator's, anything else is Linux's verdict on the
		 * carrier (seccomp's SIGSYS, say), so it is worth saying.
		 */
		if ((current->flags & PF_EXITING) && sig && sig != SIGKILL)
			pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) ended by signal %d\n",
				inst->slot, c->vcpu, current->pid, sig);
		clear_syscall_work(KERNELET);
		WRITE_ONCE(current->carrier_hooks, NULL);
		barrier();
		klet_sched_detach(c);
	}
	if (!c->pnotifier_on &&
	    !(c->task && READ_ONCE(c->task->carrier_hooks) == &c->hooks))
		klet_carrier_put(c);
	else
		pr_warn("kernelet: sandbox %d: vcpu %d carrier record (pid %d) released away from its task; kept\n",
			inst->slot, c->vcpu, c->task ? c->task->pid : 0);
}

/*
 * The carrier gives up. Clears the hooks pointer, frees the coroutine and kills itself:
 * returning to user mode is not an option, because the registers on the way out
 * belong to the kernelet and may be nonsense by now.
 */
void klet_carrier_die(struct klet_carrier *c)
{
	pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) dying%s%s\n",
		c->inst->slot, c->vcpu, current->pid,
		c->killed_in ? ", killed in " :
		c->evicted   ? " (evicted)" :
			       "",
		c->killed_in ? c->killed_in : "");
	klet_detach(c);
	if (!fatal_signal_pending(current))
		force_sig(SIGKILL);
}

/* ------------------------------------------------------------------ */
/* The kernelet-stack pool                                            */
/* ------------------------------------------------------------------ */

/*
 * Every kernelet stack is KLET_STACK_SIZE and comes from a per-sandbox pool that
 * is not given back to vmalloc until the sandbox is destroyed, and then whole:
 * when its last carrier is gone (klet_sandbox_gone), the stacks the kernelet
 * still had in use with the rest.
 *
 * The reason is the host's, not the kernelet's: a kernel that forks and exits
 * churns task stacks, and every vfree() of a vmalloc area eventually costs the
 * whole machine a lazy-purge TLB shootdown. A pool costs the sandbox a few
 * megabytes of address space and the machine nothing, and it makes the cost of
 * creating a kernelet task a list operation.
 */
struct klet_kstack {
	struct list_head link;
	void *base;
	bool busy;
};

u64 klet_kstack_alloc(struct klet_inst *inst)
{
	struct klet_kstack *k;
	void *base;

	spin_lock(&inst->lock);
	list_for_each_entry(k, &inst->kstack_all, link)
	{
		if (!k->busy) {
			k->busy = true;
			spin_unlock(&inst->lock);
			return (u64)(unsigned long)k->base;
		}
	}
	/*
	 * A new stack: within the pool's bound, reserved before the allocation
	 * so that two vCPUs cannot both take the last one. Beyond the bound the
	 * answer is 0, which vOSTD turns into Error::NoMemory.
	 */
	if (inst->kstack_made >= inst->kstack_max) {
		spin_unlock(&inst->lock);
		return 0;
	}
	inst->kstack_made++;
	inst->kstack_total++;
	spin_unlock(&inst->lock);

	/*
	 * vmalloc's own guard page is the stack's guard page. The pages are
	 * charged to the memory cgroup of the carrier that asked, which is the
	 * sandbox's.
	 */
	base = __vmalloc(KLET_STACK_SIZE, GFP_KERNEL_ACCOUNT);
	k = base ? kzalloc(sizeof(*k), GFP_KERNEL) : NULL;
	if (!k) {
		vfree(base);
		spin_lock(&inst->lock);
		inst->kstack_made--;
		inst->kstack_total--;
		spin_unlock(&inst->lock);
		return 0;
	}
	k->base = base;
	k->busy = true;
	spin_lock(&inst->lock);
	list_add_tail(&k->link, &inst->kstack_all);
	spin_unlock(&inst->lock);
	return (u64)(unsigned long)base;
}

void klet_kstack_put(struct klet_inst *inst, u64 base)
{
	struct klet_kstack *k;

	if (!base)
		return;
	spin_lock(&inst->lock);
	list_for_each_entry(k, &inst->kstack_all, link)
	{
		if ((u64)(unsigned long)k->base == base) {
			k->busy = false;
			spin_unlock(&inst->lock);
			return;
		}
	}
	spin_unlock(&inst->lock);
	pr_warn("kernelet: kstack_free of %#llx, which is not ours\n", base);
}

/*
 * Gives the whole pool back to vmalloc, busy stacks too: called once no
 * carrier is left, when nothing can be running on any of them. Returns how
 * many stacks it freed, and in *busy how many of those the kernelet had not
 * given back. The pool is left empty and usable.
 */
unsigned int klet_kstack_pool_destroy(struct klet_inst *inst,
				      unsigned int *busy)
{
	struct klet_kstack *k, *tmp;
	unsigned int n = 0, in_use = 0;
	LIST_HEAD(dead);

	spin_lock(&inst->lock);
	list_splice_init(&inst->kstack_all, &dead);
	inst->kstack_made = 0;
	spin_unlock(&inst->lock);

	list_for_each_entry_safe(k, tmp, &dead, link)
	{
		list_del(&k->link);
		if (k->busy)
			in_use++;
		vfree(k->base);
		kfree(k);
		n++;
	}
	spin_lock(&inst->lock);
	inst->kstack_returned += n;
	spin_unlock(&inst->lock);
	if (busy)
		*busy = in_use;
	return n;
}

/* ------------------------------------------------------------------ */
/* The mirror                                                         */
/* ------------------------------------------------------------------ */

/*
 * On the way into kernelet code: remember what Linux's preemption count is now,
 * and put back whatever the kernelet had raised it by when it last left.
 */
static __always_inline void klet_mirror_in(struct klet_carrier *c)
{
	c->pc_base = preempt_count();
	if (c->excess > 0) {
		preempt_count_add(c->excess);
		c->excess = 0;
	}
}

/*
 * On the way out of kernelet code, in task context: whatever Linux's count is
 * above what it was on the way in is the kernelet's, so take it off. Remember it
 * unless the carrier is leaving the kernelet for good.
 *
 * Measuring Linux's count rather than reading the kernelet's `masked` is
 * deliberate: a kernelet that wrote a wrong depth could otherwise make the
 * endovisor corrupt Linux's per-processor state.
 */
static __always_inline void klet_mirror_out(struct klet_carrier *c,
					    bool forever)
{
	int now = preempt_count();
	int excess = now - c->pc_base;

	/*
	 * The mirror is boolean: the kernelet raises Linux's count by exactly one
	 * when it enters a critical section and lowers it when it leaves, however
	 * deeply its own guards nest, because Linux has only eight bits for the
	 * count and 256 nested guards would spill into its soft-interrupt field.
	 * So the only legal values here are 0 and 1, and anything else means the
	 * kernelet has corrupted host state: stop it rather than guess.
	 */
	if (excess < 0 || excess > 1) {
		/*
		 * Re-normalise rather than guess. Linux's count is the endovisor's
		 * business: whatever the kernelet did to it, what leaves here must be
		 * exactly what came in, or the next sleep in this service is a
		 * "scheduling while atomic" and the processor's count is wrong for
		 * every task that follows.
		 */
		atomic_inc(&c->inst->n.mirror_faults);
		c->mirror_fault_pc = now;
		preempt_count_set(c->pc_base);
		c->excess = 0;
		return;
	}
	if (excess > 0)
		preempt_count_sub(excess);
	c->excess = forever ? 0 : excess;
}

/* ------------------------------------------------------------------ */
/* The coroutine                                                      */
/* ------------------------------------------------------------------ */

// Six saved guest callee registers and their return address occupy seven words.
#define KLET_LOOP_ROOT_WORDS 7
// Keep one 64-byte gap below the root, with a 16-byte SysV-aligned call site.
#define KLET_LOOP_STACK_GAP 64UL
#define KLET_LOOP_STACK_ALIGN 16UL
// Root and callback entry must leave a second gap beyond the IRQ reserve.
#define KLET_LOOP_ENTRY_RESERVE (2 * KLET_LOOP_STACK_GAP)

// Checks the immutable callback roots once, before a task's first user entry.
// The callback stack grows below the suspended root, never through its frames.
static noinline bool klet_prepare_user_loop_slow(struct klet_carrier *c,
						 struct klet_user_loop *loop)
{
	unsigned long base = READ_ONCE(c->vrec->stack_limit);
	unsigned long root = (unsigned long)READ_ONCE(loop->root_sp);
	unsigned long sp;

	if (!base ||
	    root < base + KLET_HOST_IRQ_RESERVE + KLET_LOOP_ENTRY_RESERVE ||
	    root > base + KLET_STACK_SIZE -
			    KLET_LOOP_ROOT_WORDS * sizeof(u64) ||
	    !klet_in_image_text(c->inst, (unsigned long)loop->syscall_entry) ||
	    !klet_in_image_text(c->inst,
				(unsigned long)loop->exception_entry) ||
	    !klet_in_image_text(c->inst,
				(unsigned long)loop->kernel_event_entry))
		return false;
	sp = (root - KLET_LOOP_STACK_GAP) & ~(KLET_LOOP_STACK_ALIGN - 1);
	WRITE_ONCE(loop->event_sp, (void *)sp);
	return true;
}

// Cached callbacks need neither root-bound loads nor a C call.
static __always_inline bool klet_prepare_user_loop(struct klet_carrier *c,
						   struct klet_user_loop *loop)
{
	return likely(READ_ONCE(loop->event_sp)) ||
	       klet_prepare_user_loop_slow(c, loop);
}

// Tail jumps do not leave stale return-predictor entries behind the user loop.
static __always_inline void __noreturn klet_jump_user_loop(
	void *event_sp, void *entry, struct klet_user_loop *loop, u64 reason)
{
	asm volatile("jmp klet_enter_user_loop_direct"
		     :
		     : "D"(event_sp), "S"(entry), "d"(loop), "c"(reason)
		     : "memory");
	__builtin_unreachable();
}

static __always_inline void __noreturn klet_jump_user_return(
	struct pt_regs *regs, enum klet_user_return_protocol protocol)
{
	asm volatile("jmp kernelet_return_to_user"
		     :
		     : "D"(regs), "S"((unsigned long)protocol)
		     : "memory");
	__builtin_unreachable();
}

// Runs with the GS alias established by the current carrier's notifier.
// FS remains host or user TLS; callers manage TLS ownership and restore PKRU.
static __always_inline void klet_enter(struct klet_carrier *c, u64 run_ret)
{
	WRITE_ONCE(c->hooks.direct_syscall_ready, false);
	c->run_ret = run_ret;
	c->state = KLET_RUNNING;
	c->depth = 0;
	c->strike1_ns = 0;
	/*
	 * The invariant the whole mirror rests on: when a carrier passes from
	 * endovisor code into kernelet code, none of Linux's preemption count is the
	 * kernelet's.
	 */
	if (c->excess != 0)
		pr_warn_once(
			"kernelet: entering the kernelet with %d borrowed from Linux's preempt count\n",
			c->excess);
	klet_mirror_in(c);
	// An attached notifier arms the timer initially and on every CPU arrival.
#ifdef CONFIG_PREEMPT_NOTIFIERS
	if (!c->pnotifier_on)
#endif
		klet_watch_arm(c);
	struct klet_user_loop *loop = READ_ONCE(c->vrec->user_loop);
	if (loop) {
		void *entry;

		if (run_ret == KLET_RUN_SYSCALL)
			entry = loop->syscall_entry;
		else if (run_ret == KLET_RUN_EXCEPTION)
			entry = loop->exception_entry;
		else
			entry = loop->kernel_event_entry;
		// No C continuation is retained for a direct callback.
		// Services may use all Linux stack space below the live pt_regs.
		c->direct_entry = true;
		c->linux_sp = task_pt_regs(current);
		klet_jump_user_loop(READ_ONCE(loop->event_sp), entry, loop,
				    run_ret);
	} else {
		c->direct_entry = false;
		klet_switch(&c->linux_sp, c->coro_sp);
	}

	// Initial run may have registered a new task while the coroutine ran.
	loop = READ_ONCE(c->vrec->user_loop);
	if (loop && !klet_prepare_user_loop(c, loop)) {
		pr_err("kernelet: invalid user loop continuation or entry\n");
		klet_stop_instance(c->inst, 1);
		c->state = KLET_DEAD;
	}

	/* Back on the Linux stack, where a warning may be printed. */
	if (unlikely(c->mirror_fault_pc >= 0)) {
		pr_warn_once(
			"kernelet: Linux's preempt count was %d, expected %d or %d; re-normalised\n",
			c->mirror_fault_pc, c->pc_base, c->pc_base + 1);
		c->mirror_fault_pc = -1;
	}
}

/* Runs on a kernelet stack: gives control back to the Linux stack. */
static void klet_leave(struct klet_carrier *c, enum klet_cstate state)
{
	klet_mirror_out(c, state == KLET_DEAD);
	c->state = state;
	if (c->direct_entry)
		klet_return_on_linux_stack(c->linux_sp, c);
	klet_switch(&c->coro_sp, c->linux_sp);
}

/* The body of a vCPU's bootstrap coroutine. Entered from klet_coro_trampoline. */
void klet_coro_main(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;

	// The image is mapped only after carriers are created and the sandbox starts.
	// This carrier is counted, so teardown cannot unmap the template during copy.
	memcpy((u8 *)c->vrec + KLET_CPU_LOCAL_OFFSET,
	       inst->image_base + inst->kind->cpu_local_offset,
	       inst->kind->cpu_local_size);

	if (c->vcpu == 0)
		klet_call_guest(inst->entry->kernelet_entry,
				(unsigned long)&inst->boot,
				(unsigned long)&klet_services);
	else
		klet_call_guest(inst->entry->vcpu_entry, c->vcpu, 0);

	/* The kernelet came back out of its entry point. Abandon this stack. */
	for (;;)
		klet_leave(c, KLET_DEAD);
}

/*
 * Called from klet_yield_stub, on the current kernelet stack, with every register
 * of the interrupted kernelet code saved above us. All it does is leave the
 * kernelet stack, exactly as a service stub does, so that Linux's scheduler runs
 * where Linux expects to be.
 *
 * Returns the instruction pointer to go back to, or zero if the kernelet died
 * while we were away, in which case the stub must not resume it.
 */
unsigned long klet_yield_body(void)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_svc_args args = { .op = KLET_SVC_VCPU_YIELD };
	unsigned long ip = c->yield_ip;

	klet_run_on_linux_stack(c->linux_sp, &args);
	if (args.ret || READ_ONCE(c->doomed))
		return 0;
	return ip;
}

/*
 * Called from klet_exit_stub, on a kernelet stack, after the eviction sweep
 * pointed the interrupted instruction pointer at the stub. The only thing left to
 * do is the ordinary switch back, with a flag that says "do not come back".
 *
 * Note that the evicted kernelet may have been holding guards, so Linux's
 * preemption count may be above what it was when the carrier entered. klet_leave
 * takes the whole difference off and does not remember it, which is what makes
 * eviction safe from a critical section.
 */
void klet_evict_leave(void)
{
	struct klet_carrier *c = klet_current_carrier();

	c->evicted = true;
	for (;;)
		klet_leave(c, KLET_DEAD);
}

/* ------------------------------------------------------------------ */
/* Registers                                                          */
/* ------------------------------------------------------------------ */

/*
 * The RFLAGS bits a kernelet may ask for. IOPL, NT, VM, VIF and VIP are
 * dropped; IF is forced on so that the carrier stays interruptible in user mode,
 * and the always-one bit 1 is set.
 */
#define KLET_RFLAGS_USER                                                 \
	(X86_EFLAGS_CF | X86_EFLAGS_PF | X86_EFLAGS_AF | X86_EFLAGS_ZF | \
	 X86_EFLAGS_SF | X86_EFLAGS_TF | X86_EFLAGS_DF | X86_EFLAGS_OF | \
	 X86_EFLAGS_AC | X86_EFLAGS_RF | X86_EFLAGS_ID)

// Only guest-accessible, flat GDT descriptors can be loaded by the carrier.
// Mask only RPL: an LDT index or a host-only GDT selector must fail.
static bool klet_user_selector(u16 selector)
{
	switch (selector & ~SEGMENT_RPL_MASK) {
	case 0:
	case __USER_DS & ~SEGMENT_RPL_MASK:
	case __USER_CS & ~SEGMENT_RPL_MASK:
	case __USER32_CS & ~SEGMENT_RPL_MASK:
		return true;
	default:
		return false;
	}
}

static noinline bool klet_install_guest_tls_slow(struct klet_carrier *c)
{
	struct klet_user_ctx *x = c->ctx;
	u32 dirty = READ_ONCE(c->vrec->user_aux_dirty);
	struct klet_tls guest = {
		.fs = READ_ONCE(x->fs_base),
		.gs = READ_ONCE(x->gs_base),
		.fsindex = READ_ONCE(x->fsindex),
		.gsindex = READ_ONCE(x->gsindex),
	};
	struct klet_tls from;
	u8 bits = boot_cpu_has(X86_FEATURE_FSGSBASE) &&
				  boot_cpu_data.x86_vendor == X86_VENDOR_INTEL ?
			  boot_cpu_data.x86_virt_bits :
			  __VIRTUAL_MASK_SHIFT + 1;

	preempt_disable();
	from = klet_read_tls();
	if (!c->tls_installed) {
		c->host_tls = from;
		c->host_pkru = read_pkru();
	} else {
		if (!(dirty & KLET_USER_AUX_DIRTY_FS)) {
			guest.fs = from.fs;
			guest.fsindex = from.fsindex;
		}
		if (!(dirty & KLET_USER_AUX_DIRTY_GS)) {
			guest.gs = from.gs;
			guest.gsindex = from.gsindex;
		}
	}

	// Segment-base writes require canonical addresses. Without FSGSBASE,
	// Linux also identifies kernel GS in paranoid_entry() by its sign bit.
	if (!__is_canonical_address(guest.fs, bits) ||
	    !__is_canonical_address(guest.gs, bits) ||
	    !klet_user_selector(guest.fsindex) ||
	    !klet_user_selector(guest.gsindex) ||
	    (!boot_cpu_has(X86_FEATURE_FSGSBASE) &&
	     ((s64)guest.gs < 0 || (guest.fsindex > 3 && guest.fs) ||
	      (guest.gsindex > 3 && guest.gs)))) {
		c->exc_trap = X86_TRAP_GP;
		c->exc_error = 0;
		c->exc_addr = 0;
		c->exc_pending = true;
		set_thread_flag(TIF_NOTIFY_RESUME);
		preempt_enable();
		return false;
	}

	klet_set_tls(&from, &guest);
	c->tls_installed = true;
	c->user_tls_snapshot = guest;
	c->user_tls_snapshot_valid = true;
	WRITE_ONCE(c->vrec->user_aux_dirty, 0);
	write_pkru(READ_ONCE(x->pkru));
	preempt_enable();
	return true;
}

// Keep cold TLS validation and stack-local construction off continuous syscalls.
static __always_inline bool klet_install_guest_tls(struct klet_carrier *c)
{
	if (likely(c->tls_installed && !READ_ONCE(c->vrec->user_aux_dirty))) {
		write_pkru(READ_ONCE(c->ctx->pkru));
		return true;
	}
	return klet_install_guest_tls_slow(c);
}

static __always_inline bool klet_install_user_context(struct klet_carrier *c,
						      struct pt_regs *regs)
{
	struct klet_user_ctx *x = c->ctx;
	bool bound = READ_ONCE(x->frame) == (u64)(unsigned long)regs;

	if (!klet_install_guest_tls(c))
		return false;

	WRITE_ONCE(c->hooks.direct_syscall_ready, false);
	regs->ax = x->rax;
	if (!bound) {
		regs->bx = x->rbx;
		regs->cx = x->rcx;
		regs->dx = x->rdx;
		regs->si = x->rsi;
		regs->di = x->rdi;
		regs->bp = x->rbp;
		regs->sp = x->rsp;
		regs->r8 = x->r8;
		regs->r9 = x->r9;
		regs->r10 = x->r10;
		regs->r11 = x->r11;
		regs->r12 = x->r12;
		regs->r13 = x->r13;
		regs->r14 = x->r14;
		regs->r15 = x->r15;
		regs->ip = x->rip;
	}
	if (!bound) {
		// Legacy standalone contexts retain Host filtering. Bound contexts
		// are normalized on import, safe edits and non-syscall capture.
		regs->flags = (x->rflags & KLET_RFLAGS_USER) | X86_EFLAGS_IF |
			      X86_EFLAGS_FIXED;
		regs->cs = __USER_CS;
		regs->ss = __USER_DS;
	}
	/* Never let Linux's system-call restart logic fire on a carrier. */
	regs->orig_ax = -1;
	c->user_live = true;
	return true;
}

static __always_inline void klet_regs_to_ctx(struct klet_carrier *c,
					     struct pt_regs *regs, u64 number)
{
	struct klet_user_ctx *x = c->ctx;

	// Hardware owns user TLS until a cache accessor or task switch needs it.
	// Every user boundary invalidates the optional cold snapshot, including
	// WRFSBASE/WRGSBASE and segment changes made directly by userspace.
	c->user_tls_snapshot_valid = false;
#ifdef CONFIG_X86_INTEL_MEMORY_PROTECTION_KEYS
	preempt_disable();
	x->pkru = read_pkru();
	write_pkru(c->host_pkru);
	preempt_enable();
#else
	x->pkru = 0;
#endif

	// The syscall/result word is always canonical in task-private memory.
	x->rax = number;
	if (READ_ONCE(x->frame) != (u64)(unsigned long)regs) {
		x->rbx = regs->bx;
		x->rcx = regs->cx;
		x->rdx = regs->dx;
		x->rsi = regs->si;
		x->rdi = regs->di;
		x->rbp = regs->bp;
		x->rsp = regs->sp;
		x->r8 = regs->r8;
		x->r9 = regs->r9;
		x->r10 = regs->r10;
		x->r11 = regs->r11;
		x->r12 = regs->r12;
		x->r13 = regs->r13;
		x->r14 = regs->r14;
		x->r15 = regs->r15;
		x->rip = regs->ip;
		x->rflags = regs->flags;
	}
	x->trap_num = 0;
	x->error_code = 0;
	x->fault_addr = 0;
}

/* Copies the user's registers out without treating this as a system call. */
static void klet_regs_snapshot(struct klet_carrier *c, struct pt_regs *regs)
{
	u64 ax = regs->ax;
	klet_regs_to_ctx(c, regs, regs->orig_ax);
	regs->ax = ax;
	c->ctx->rax = ax;
	// An exception/IRQ may capture a compatibility selector. This backend
	// resumes 64-bit user contexts only, just as the standalone install path.
	// Ordinary SYSCALL frames already contain these fixed selectors and a
	// user-captured flags word; user-mode POPF cannot change privileged bits.
	regs->flags = (regs->flags & KLET_RFLAGS_USER) | X86_EFLAGS_IF |
		      X86_EFLAGS_FIXED;
	regs->cs = __USER_CS;
	regs->ss = __USER_DS;
}

static void klet_ctx_set_exception(struct klet_carrier *c)
{
	struct klet_user_ctx *x = c->ctx;

	x->trap_num = c->exc_trap;
	x->error_code = c->exc_error;
	x->fault_addr = c->exc_addr;
}

/* ------------------------------------------------------------------ */
/* Virtual interrupts                                                 */
/* ------------------------------------------------------------------ */

// Raises a virtual interrupt and requests Linux's exit-loop callback in every
// carrier state. Producers publish pending before setting TIF_NOTIFY_RESUME.
// user_run can check pending without a full memory barrier: if it misses a
// concurrent publication, Linux still processes the notification before user
// execution. The patched exit loop clears its flag BEFORE invoking on_resume,
// so a notification racing with that callback remains visible for another pass.
// Keep the producer barrier for the independent idle/wakeup protocol.

void klet_virq_raise(struct klet_carrier *c, u32 bit)
{
	atomic_or(bit, &c->vrec->pending);
	smp_mb();

	/* The idle protocol's other half: set the bit, then look at the mark. */
	if (READ_ONCE(c->idle) && c->task)
		wake_up_process(c->task);

	if (c->task)
		set_notify_resume(c->task);
}

/* ------------------------------------------------------------------ */
/* Signals                                                            */
/* ------------------------------------------------------------------ */

/*
 * Whether a signal is Linux's report of a fault of the tenant's own making,
 * which the kernelet must see as the CPU exception it was. Those are the
 * synchronous fault signals with a fault's si_code (0 < si_code < SI_KERNEL),
 * and four of them with SI_KERNEL too, which is what x86's do_trap(),
 * do_general_protection() and the XFD path send through force_sig() when
 * there is no finer code (arch/x86/kernel/traps.c): SIGSEGV for #GP, #TS, #OF
 * (the `into` instruction is gone in 64-bit mode, but `int $4` reaches the
 * DPL-3 gate), #BR (from a compatibility code segment), and an #NM whose
 * extended feature (XFD) could not be enabled; SIGBUS for #NP and #SS;
 * SIGTRAP for #BP (int3); SIGFPE for #MF on the legacy coprocessor vector.
 * Every one but the XFD #NM records its vector in thread.trap_nr first; that
 * one does not (handle_xfd_event()), so it reaches the kernelet with whatever
 * trap number the tenant's last fault left behind. A process cannot forge
 * SI_KERNEL: kill() and sigqueue() send SI_USER or a negative code. SIGILL is
 * a fault only with a fault code. Everything else is not a trap, and
 * thread.trap_nr is stale for it: SIGXCPU from RLIMIT_CPU and the other
 * SI_KERNEL signals, and seccomp's SIGSYS (SYS_SECCOMP).
 */
static bool klet_is_fault_signal(int signr, int si_code)
{
	switch (signr) {
	case SIGSEGV:
	case SIGBUS:
	case SIGTRAP:
	case SIGFPE:
		if (si_code == SI_KERNEL)
			return true;
		fallthrough;
	case SIGILL:
		return si_code > 0 && si_code < SI_KERNEL;
	default:
		return false;
	}
}

/*
 * Whether Linux has made a signal fatal to this task for good:
 * force_sig_info_to_task() with HANDLER_EXIT, which seccomp's kill actions
 * (force_sig_seccomp(..., true)), force_fatal_sig() and force_exit_sig() use,
 * resets the handler to SIG_DFL and marks it SA_IMMUTABLE, which sigaction()
 * then refuses to change (kernel/signal.c). Such a signal is Linux's verdict
 * that the task dies, and the endovisor must not overrule it: seccomp, for
 * one, has already marked the task dead, and the task's next system call
 * would find it alive, WARN, and kill it then, if it ever made one. Read
 * under the siglock, or without it by the task itself: only the task's own
 * forced signals set the flag, and nothing clears it.
 */
static bool klet_sig_immutable(int sig)
{
	return current->sighand->action[sig - 1].sa.sa_flags & SA_IMMUTABLE;
}

/* The first signal pending that Linux has made fatal for good, or 0. */
static int klet_forced_fatal(void)
{
	int sig, found = 0;

	if (!signal_pending(current))
		return 0;
	spin_lock_irq(&current->sighand->siglock);
	for (sig = 1; sig <= _NSIG && !found; sig++)
		if (klet_sig_immutable(sig) &&
		    (sigismember(&current->pending.signal, sig) ||
		     sigismember(&current->signal->shared_pending.signal, sig)))
			found = sig;
	spin_unlock_irq(&current->sighand->siglock);
	return found;
}

/*
 * Drains the carrier's pending signals and turns the ones Linux raised for a
 * fault of the tenant's own making into a kernelet exception; every other
 * signal is dropped. SIGKILL is never drained, so that Linux kills the carrier
 * as it would any task, and nor is a signal Linux has made fatal for good
 * (klet_sig_immutable): the resume hook leaves both for Linux to deliver.
 * Nor is a carrier's SIGSTOP: Linux's own stop handling applies to it on its
 * way to user mode, as to any task, and a stopped carrier is a stopped
 * virtual CPU.
 *
 * Returns true if an exception is now pending on the carrier.
 */
static bool klet_drain_signals(struct klet_carrier *c)
{
	kernel_siginfo_t info;
	enum pid_type type;
	sigset_t mask;
	bool exception = false, reignored;
	int signr;

	if (!signal_pending(current))
		return false;

	mask = current->blocked;
	sigaddset(&mask, SIGKILL);
	sigaddset(&mask, SIGSTOP);

	spin_lock_irq(&current->sighand->siglock);
	for (;;) {
		int sig;

		/* Under the lock, at every turn, since it is dropped in between. */
		for (sig = 1; sig <= _NSIG; sig++)
			if (klet_sig_immutable(sig))
				sigaddset(&mask, sig);
		signr = dequeue_signal(&mask, &info, &type);
		if (!signr)
			break;
		spin_unlock_irq(&current->sighand->siglock);

		/*
		 * Every signal a carrier can be sent is ignored (klet_load_binary),
		 * so what is queued is a signal Linux forced on it, which set its
		 * disposition back to SIG_DFL on the way: a fault, or seccomp's
		 * SIGSYS. Ignore it again, so that the next one is forced, and so
		 * drained, too, and the same signal sent by a process in the
		 * meantime is discarded rather than left for Linux to deliver.
		 * Never an SA_IMMUTABLE action, which is not dequeued here at all.
		 *
		 * kernel_sigaction() is documented for kernel threads only, and
		 * not for a task whose sighand is shared (CLONE_SIGHAND): it
		 * changes the action without the checks of do_sigaction(), which
		 * would be wrong for a thread group that shares it. A carrier is
		 * a process of its own, single-threaded, cloned without
		 * CLONE_SIGHAND, so the action it changes is its own alone.
		 */
		reignored = false;
		if (!sig_kernel_only(signr) && !klet_sig_immutable(signr) &&
		    current->sighand->action[signr - 1].sa.sa_handler !=
			    SIG_IGN) {
			kernel_sigaction(signr, SIG_IGN);
			reignored = true;
		}

		if (klet_is_fault_signal(signr, info.si_code) && !exception) {
			c->exc_trap = current->thread.trap_nr;
			c->exc_error = current->thread.error_code;
			c->exc_addr = (unsigned long)info.si_addr;
			c->exc_pending = true;
			exception = true;
			pr_info("kernelet: signal %d (si_code %d) from pid %d is trap %llu -> exception%s\n",
				signr, info.si_code, current->pid, c->exc_trap,
				reignored ? "; ignored again" : "");
		} else {
			pr_info("kernelet: signal %d (si_code %d) to pid %d dropped%s\n",
				signr, info.si_code, current->pid,
				reignored ? "; ignored again" : "");
		}

		spin_lock_irq(&current->sighand->siglock);
	}
	spin_unlock_irq(&current->sighand->siglock);

	return exception;
}

/* ------------------------------------------------------------------ */
/* Arrival, and the end                                               */
/* ------------------------------------------------------------------ */

/*
 * A carrier that has arrived (klet_load_binary) waits, on its first way out to
 * user mode, until its virtual CPU may enter the image. vCPU 0 enters at
 * kernelet_entry once every carrier has arrived, because a kernel that starts
 * its other processors expects each of them to answer; the others enter at
 * vcpu_entry when the kernel proper asks for them through the vcpu_boot
 * service, which is where OSTD would have started an application processor.
 *
 * Killable rather than interruptible: a SIGSTOP stays pending on a carrier
 * until it goes to user mode, and must not cut this wait short. TASK_NOLOAD:
 * waiting is not load on the host. Returns false if the carrier must die
 * instead: the sandbox ended, or the carrier was killed, while it waited.
 */
static bool klet_vcpu_await(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;

	if (c->vcpu == 0) {
		wait_event_state(inst->arrive_wq,
				 READ_ONCE(inst->arrived) == inst->nr_vcpus ||
					 READ_ONCE(inst->dying) ||
					 fatal_signal_pending(current),
				 (TASK_KILLABLE | TASK_NOLOAD));
		if (READ_ONCE(inst->arrived) != inst->nr_vcpus ||
		    READ_ONCE(inst->dying) || fatal_signal_pending(current))
			return false;
		pr_info("kernelet: sandbox %d: every virtual CPU's carrier has arrived (%u); booting the kernelet\n",
			inst->slot, inst->nr_vcpus);
	} else {
		wait_event_state(c->idle_wq,
				 c->boot_requested || READ_ONCE(inst->dying) ||
					 fatal_signal_pending(current),
				 (TASK_KILLABLE | TASK_NOLOAD));
		if (!c->boot_requested || READ_ONCE(inst->dying))
			return false;
	}
	spin_lock(&inst->lock);
	inst->vslot[c->vcpu].state = KLET_VCPU_RUNNING;
	spin_unlock(&inst->lock);
	return true;
}

/* SIGKILL to every carrier, and every sleep of theirs ended. */
void klet_kill_carriers(struct klet_inst *inst)
{
	struct klet_carrier *c;

	klet_spaces_wake_all(inst);

	spin_lock(&inst->lock);
	list_for_each_entry(c, &inst->carriers, link)
	{
		if (c->task)
			send_sig(SIGKILL, c->task, 1);
		wake_up_all(&c->idle_wq);
	}
	spin_unlock(&inst->lock);

	wake_up_all(&inst->arrive_wq);
	wake_up_all(&inst->reclaim_wq);
}

/*
 * The kernelet asked to power off: the stop service, and a panic in the kernel
 * proper, which vOSTD turns into a stop. The sandbox ends as any end does
 * (klet_end): its exit record says EXITED with the code, every carrier is
 * killed, and the eviction sweep takes back whatever processor a vCPU is
 * spinning on in kernelet code, on a lock the stopped vCPU may have held.
 */
void klet_stop_instance(struct klet_inst *inst, u64 code)
{
	bool first;

	spin_lock(&inst->lock);
	first = !inst->stopped;
	WRITE_ONCE(inst->stopped, true);
	spin_unlock(&inst->lock);
	if (first)
		pr_info("kernelet: stopped, exit code %llu\n", code);
	klet_end(inst, KLET_END_EXITED, (s32)code, 0);
}

/*
 * A fatal signal was found pending on this carrier on the Linux stack, in a
 * service: end the sandbox if it is still live, and mark the carrier, so that
 * the stub leaves the kernelet for good instead of returning into it. Linux
 * acts on SIGKILL only on the way to user mode, and a carrier asleep in
 * vcpu_idle, or running only kernel tasks, may never go there: without this, a
 * kill (an operator's, or the OOM killer's) would end nothing, and vcpu_idle,
 * which does not sleep with a fatal signal pending, would return at once into
 * an idle loop that calls it again, burning a host processor for the rest of
 * the sandbox's life.
 */
static void klet_carrier_doom(struct klet_carrier *c, u64 op)
{
	struct klet_inst *inst = c->inst;

	if (c->doomed)
		return;
	c->doomed = true;
	if (READ_ONCE(inst->stopped) || READ_ONCE(inst->dying))
		return;
	c->killed_in = "a service";
	atomic_inc(&inst->n.kills_in_service);
	pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) has a fatal signal pending in a service (%llu)\n",
		inst->slot, c->vcpu, current->pid, op);
	klet_end(inst, KLET_END_KILLED, 0, KLET_KILLED_CARRIER_LOST);
}

/* ------------------------------------------------------------------ */
/* The carrier hooks                                                  */
/* ------------------------------------------------------------------ */

static noinline bool
klet_on_syscall_common(struct pt_regs *regs, u64 number,
		       const struct carrier_event_hooks *hooks, bool classic64)
{
	struct klet_carrier *c = klet_carrier_of(hooks);

	if (c->state != KLET_USER || !c->ctx)
		return false;

	if (!classic64 && (regs->cs != __USER_CS || in_compat_syscall())) {
		/*
		 * Not a 64-bit entry. On the other host that instruction raises a
		 * general-protection fault, so report one.
		 */
		c->exc_trap = X86_TRAP_GP;
		c->exc_error = 0;
		c->exc_addr = 0;
		c->exc_pending = true;
		set_thread_flag(TIF_NOTIFY_RESUME);
		return true;
	}

	// Keep the original host snapshot and the actual user TLS in hardware.
	// Guest CPU-local access uses GS aliases; only PKRU must be restored here.
	klet_regs_to_ctx(c, regs, number);
	c->user_live = false;
	regs->orig_ax = -1;

	c->user_return_protocol = KLET_USER_RETURN_SYSCALL;
	klet_enter(c, KLET_RUN_SYSCALL);
	while (c->state == KLET_USER && atomic_read(&c->vrec->pending))
		klet_enter(c, KLET_RUN_KERNEL_EVENT);

	if (c->state == KLET_USER) {
		// Address-space activation already installed the carrier's mm.
		// A rejected pending TLS write raises a guest exception through the
		// resume hook. Keep the previous live TLS until it is handled; the
		// unmodified components still belong to this guest task.
		klet_install_user_context(c, regs);
	} else {
		klet_restore_host_tls(c);
		klet_carrier_die(c);
	}

	return true;
}

static bool klet_on_syscall(struct pt_regs *regs,
			    const struct carrier_event_hooks *hooks)
{
	return klet_on_syscall_common(regs, regs->orig_ax, hooks, false);
}

static __always_inline void __noreturn
klet_enter_bound_syscall(struct klet_carrier *c, struct pt_regs *regs,
			 long number, struct klet_user_loop *loop)
{
	struct klet_user_ctx *x = c->ctx;
	WRITE_ONCE(c->hooks.direct_syscall_ready, false);
	c->user_tls_snapshot_valid = false;
#ifdef CONFIG_X86_INTEL_MEMORY_PROTECTION_KEYS
	preempt_disable();
	x->pkru = read_pkru();
	write_pkru(c->host_pkru);
	preempt_enable();
#endif
	x->rax = number;
	x->trap_num = 0;
	x->error_code = 0;
	x->fault_addr = 0;
	c->user_live = false;
	regs->orig_ax = -1;
	c->user_return_protocol = KLET_USER_RETURN_SYSCALL;
	c->run_ret = KLET_RUN_SYSCALL;
	c->state = KLET_RUNNING;
	c->depth = 0;
	c->strike1_ns = 0;
	klet_mirror_in(c);
	c->direct_entry = true;
	c->linux_sp = regs;
	klet_jump_user_loop(READ_ONCE(loop->event_sp), loop->syscall_entry,
			    loop, KLET_RUN_SYSCALL);
}

// The stable-frame case covers every ordinary 64-bit POSIX syscall.
// Legacy kernels, first entry and configurations without a live notifier use
// the full entry protocol; no syscall number selects this path.
static bool klet_on_syscall_64(struct pt_regs *regs, long number,
			       const struct carrier_event_hooks *hooks)
{
#ifdef CONFIG_PREEMPT_NOTIFIERS
	struct klet_carrier *c = klet_carrier_of(hooks);
	struct klet_user_ctx *x = c->ctx;
	struct klet_user_loop *loop = READ_ONCE(c->vrec->user_loop);

	if (likely(c->state == KLET_USER && x && loop && c->pnotifier_on &&
		   !c->excess && READ_ONCE(loop->event_sp) &&
		   READ_ONCE(x->frame) == (u64)(unsigned long)regs)) {
		klet_enter_bound_syscall(c, regs, number, loop);
	}
#endif
	return klet_on_syscall_common(regs, number, hooks, true);
}

#ifdef CONFIG_PREEMPT_NOTIFIERS
// Linux calls this only after observing a prepared-return opt-in flag.
// User mode cannot modify the kernel-owned descriptor or its bound context.
static void __noreturn
klet_on_syscall_64_direct(struct pt_regs *regs, long number,
			  const struct carrier_event_hooks *hooks)
{
	struct klet_carrier *c = klet_carrier_of(hooks);
	struct klet_user_loop *loop = READ_ONCE(c->vrec->user_loop);

	if (unlikely(c->state != KLET_USER || !c->ctx || !loop)) {
		c->state = KLET_DEAD;
		c->direct_entry = true;
		c->linux_sp = regs;
		klet_return_on_linux_stack(regs, c);
	}
	klet_enter_bound_syscall(c, regs, number, loop);
}

#endif

// Completes a direct callback on the Linux stack, after abandoning guest frames.
// The entry hook selected the matching Linux syscall or generic exit protocol.
static noinline void __noreturn
klet_complete_user_return_slow(struct klet_carrier *c)
{
	struct pt_regs *regs = task_pt_regs(current);
	struct klet_user_loop *loop = READ_ONCE(c->vrec->user_loop);
	enum klet_user_return_protocol protocol = c->user_return_protocol;

	if (loop && !klet_prepare_user_loop(c, loop)) {
		pr_err("kernelet: invalid direct user loop continuation or entry\n");
		klet_stop_instance(c->inst, 1);
		c->state = KLET_DEAD;
	}
	if (unlikely(c->mirror_fault_pc >= 0)) {
		pr_warn_once(
			"kernelet: direct return preempt count mismatch %d\n",
			c->mirror_fault_pc);
		c->mirror_fault_pc = -1;
	}
	while (c->state == KLET_USER && atomic_read(&c->vrec->pending))
		klet_enter(c, KLET_RUN_KERNEL_EVENT);

	if (c->state == KLET_USER && !c->inst->stopped && !c->inst->dying) {
		klet_install_user_context(c, regs);
	} else {
		klet_restore_host_tls(c);
		klet_carrier_die(c);
	}
	// Carrier detach may release c; only task-owned regs are used from here.
	klet_jump_user_return(regs, protocol);
}

// Returns a prepared bound frame through the checked Linux exit protocol.
static __always_inline void __noreturn
klet_return_bound_context(struct klet_carrier *c, struct pt_regs *regs)
{
	struct klet_user_ctx *x = c->ctx;
#ifdef CONFIG_X86_INTEL_MEMORY_PROTECTION_KEYS
	write_pkru(READ_ONCE(x->pkru));
#endif
	regs->ax = x->rax;
	regs->orig_ax = -1;
	c->user_live = true;
#ifdef CONFIG_PREEMPT_NOTIFIERS
	WRITE_ONCE(c->hooks.direct_syscall_ready,
		   c->pnotifier_on && !c->excess);
#endif
	klet_jump_user_return(regs, c->user_return_protocol);
}

// Completes the already prepared, bound context without cold C call frames.
// Initialization, pending work, TLS updates and carrier death retain the full
// completion routine below the same task_pt_regs Linux stack boundary.
void __noreturn klet_complete_user_return(struct klet_carrier *c)
{
	struct pt_regs *regs = task_pt_regs(current);
	struct klet_vcpu_rec *record = c->vrec;
	struct klet_user_loop *loop = READ_ONCE(record->user_loop);
	struct klet_user_ctx *x = c->ctx;

	if (likely(c->state == KLET_USER && loop && READ_ONCE(loop->event_sp) &&
		   c->mirror_fault_pc < 0 && !atomic_read(&record->pending) &&
		   !c->inst->stopped && !c->inst->dying && c->tls_installed &&
		   !READ_ONCE(record->user_aux_dirty) &&
		   READ_ONCE(x->frame) == (u64)(unsigned long)regs)) {
		klet_return_bound_context(c, regs);
	}
	klet_complete_user_return_slow(c);
}

static void klet_on_resume(struct pt_regs *regs)
{
	struct klet_carrier *c = klet_current_carrier();

	// Syscall-specific exit work precedes this generic exit-loop hook.
	c->user_return_protocol = KLET_USER_RETURN_GENERIC;

	for (;;) {
		int fatal;

		if (c->state == KLET_DEAD || c->inst->stopped ||
		    c->inst->dying) {
			klet_carrier_die(c);
			return;
		}

		/*
		 * Linux has decided that this carrier dies (seccomp killed it on
		 * one of the tenant's system calls, which the syscall hook never saw): go
		 * no further, and let the exit loop deliver the signal, which
		 * ends the task, and the lifeline then the sandbox. The kernelet
		 * must not run again on a task Linux considers dead.
		 */
		fatal = klet_forced_fatal();
		if (fatal) {
			if (c->forced_fatal_seen)
				return;
			c->forced_fatal_seen = true;
			if (c->tls_installed)
				klet_restore_host_tls(c);
			pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) has signal %d pending that Linux made fatal%s; left for Linux to deliver\n",
				c->inst->slot, c->vcpu, current->pid, fatal,
				fatal == SIGSYS ? " (seccomp killed it)" : "");
			return;
		}

		/*
		 * The carrier's first way out to user mode, from the exec that
		 * made it: wait until this virtual CPU may enter the image.
		 */
		if (c->state == KLET_NEW) {
			if (!klet_vcpu_await(c)) {
				klet_carrier_die(c);
				return;
			}
			klet_enter(c, KLET_RUN_KERNEL_EVENT);
			continue;
		}

		/*
		 * A synchronous fault of the tenant's that Linux turned into a
		 * signal (an illegal instruction, say) arrives here, because this
		 * hook runs before arch_do_signal_or_restart().
		 */
		if (c->state == KLET_USER && c->ctx && !c->exc_pending) {
			if (klet_drain_signals(c) && c->user_live) {
				klet_regs_snapshot(c, regs);
				c->user_live = false;
			}
		}

		if (c->exc_pending) {
			c->exc_pending = false;
			/*
			 * An exception the fault handler recorded must be reported with
			 * the registers of the faulting instruction, which are in
			 * pt_regs now, not with the ones the carrier last entered user
			 * mode with (ctx): the kernel proper resumes the tenant at the
			 * faulting instruction, not at its last system call's return.
			 */
			if (c->state == KLET_USER && c->ctx && c->user_live) {
				klet_regs_snapshot(c, regs);
				c->user_live = false;
			}
			klet_ctx_set_exception(c);
			klet_enter(c, KLET_RUN_EXCEPTION);
			continue;
		}

		/*
		 * A virtual interrupt arrived while the carrier was on its way to
		 * user mode, or the watch timer set one in user mode. Let the
		 * kernelet handle it with the privilege level saved before taking
		 * the register snapshot.
		 */
		if (atomic_read(&c->vrec->pending)) {
			bool from_user = c->user_live;

			/*
			 * The tenant was interrupted, so its registers are in pt_regs;
			 * without this snapshot the kernelet would send it back with the
			 * registers of its last system call, and a tenant in a long loop
			 * would restart it at every tick.
			 */
			if (c->state == KLET_USER && c->ctx && c->user_live) {
				klet_regs_snapshot(c, regs);
				c->user_live = false;
			}
			klet_enter(c, from_user ? KLET_RUN_USER_EVENT :
						  KLET_RUN_KERNEL_EVENT);
			continue;
		}

		/*
		 * Nothing for the kernelet, and the tenant's own registers are live
		 * in pt_regs: the exit loop is running this hook for work of Linux's
		 * own (a reschedule, a signal the drain dropped, a stop and continue,
		 * ...). Leave them alone, or the tenant would restart at its last
		 * system call's return. The carrier is in the right address space
		 * already: it went to user mode in it, and only this vCPU's kernelet
		 * code, which has not run since, could have activated another.
		 */
		if (c->state == KLET_USER && c->user_live)
			return;

		/*
		 * KLET_USER, with a context the kernelet has just handed over through
		 * user_run: the kernelet wants this carrier in user mode, in the
		 * address space its vCPU has activated.
		 */

		klet_install_user_context(c, regs);
		return;
	}
}

const struct carrier_event_hooks klet_carrier_hooks = {
	.on_syscall = klet_on_syscall,
	.on_syscall_64 = klet_on_syscall_64,
#ifdef CONFIG_PREEMPT_NOTIFIERS
	.on_syscall_64_direct = klet_on_syscall_64_direct,
#endif
	.on_resume = klet_on_resume,
};

/* ------------------------------------------------------------------ */
/* The service bodies, which all run on the carrier's Linux stack      */
/* ------------------------------------------------------------------ */

/*
 * The kernel log (log_write, vOSTD's own lines) and the console (console_write,
 * what the kernel proper prints): to the file the holder gave the sandbox for
 * each (KLET_SET_LOG, KLET_SET_CONSOLE), through a ring that a work item
 * drains (sandbox.c, klet_out_write), because a service may not block on a
 * terminal or a pipe while the kernel proper may hold one of its spin locks;
 * and without a file, to the host's kernel log, prefixed "kernelet:".
 */
static void klet_do_out_write(struct klet_inst *inst, struct klet_out *out,
			      const char *ptr, u64 len)
{
	/* The measurement klet_svc_log_write made on the first call, if any. */
	if (inst->stub_cycles && !inst->stub_reported) {
		inst->stub_reported = true;
		pr_info("kernelet: service stub: %llu cycles through the stack switch, %llu for the service body alone (least of %d rounds of %d, rdtsc, interrupts off)\n",
			inst->stub_cycles, inst->body_cycles,
			KLET_MEASURE_ROUNDS, KLET_MEASURE_N);
	}
	if (READ_ONCE(out->file))
		klet_out_write(inst, out, ptr, len);
	else
		printk(KERN_INFO "kernelet: %.*s%s",
		       (int)min_t(u64, len, KLET_OUT_RING), ptr,
		       out == &inst->log ? "\n" : "");
}

/*
 * The kernelet's heap uses kvmalloc, and it is the sandbox's: every block is
 * recorded in inst->heap from mem_alloc to mem_free, so that whatever the
 * kernelet still holds when the sandbox ends (its tasks, its address spaces,
 * its run queues, everything a Box, Vec or Arc kept alive at the stop or the
 * eviction) is freed then, and uncharged from the sandbox's memory cgroup,
 * rather than leaked for good.
 *
 * The record is the endovisor's, outside the blocks: a table of the blocks
 * kvmalloc returned, indexed by a small number, with a stack of the numbers
 * not in use, so that recording a block and forgetting it are each a few
 * instructions under a spin lock. A block's number is written in the eight
 * bytes below the address the kernelet is given, and mem_free trusts it no
 * further than as a guess: it frees only if the table holds a block under that
 * number and that block's address for the kernelet, computed again, is the
 * pointer being freed. A pointer mem_alloc did not hand out, or one whose
 * number the kernelet overwrote, is refused instead of passed to kvfree, and
 * the endovisor never writes through anything it read from a block.
 *
 * The table doubles when it is full, allocated outside the lock; it never
 * shrinks while the sandbox lives, and it stops at KLET_HEAP_MAX blocks live
 * at once, beyond which mem_alloc fails: 2^24 blocks, a 256 MiB table of
 * addresses and sizes and a 64 MiB stack of numbers, far more than any kernel proper
 * here holds, and well short of the sizes at which kvmalloc() itself would
 * refuse with a warning.
 *
 * Every allocation the kernelet causes here is __GFP_NOWARN: what it asks for
 * is the kernelet's business, often the tenant's (the hello kernel allocates
 * a buffer of whatever length a tenant passes to write), and a failure is an
 * answer the kernelet gets, as NULL, not a fault of the host to warn about.
 */
#define KLET_HEAP_FIRST 256
#define KLET_HEAP_MAX (1u << 24)
#define KLET_HEAP_GFP (GFP_KERNEL_ACCOUNT | __GFP_NOWARN)

void klet_heap_init(struct klet_inst *inst)
{
	spin_lock_init(&inst->heap.lock);
}

/*
 * Where in a block the kernelet's address is: past the block's number, and
 * aligned. kmalloc aligns every block to 8 at least, so that is at most
 * `align` bytes in, and a block of size + align bytes always has room.
 */
static void *klet_heap_ptr(void *base, u64 align)
{
	return PTR_ALIGN((char *)base + sizeof(u64), align);
}

static u64 klet_heap_align(u64 align)
{
	return align < sizeof(u64) ? sizeof(u64) : align;
}

/* Called with the heap's lock held, and returns with it held. */
static int klet_heap_grow(struct klet_heap *h)
{
	while (!h->nr_free) {
		u32 old = h->size, size = old ? old * 2 : KLET_HEAP_FIRST, n;
		struct klet_heap_block *block, *old_block;
		u32 *free, *old_free;

		if (old >= KLET_HEAP_MAX)
			return -ENOMEM;
		spin_unlock(&h->lock);
		block = kvcalloc(size, sizeof(*block), KLET_HEAP_GFP);
		free = kvmalloc_array(size, sizeof(*free), KLET_HEAP_GFP);
		spin_lock(&h->lock);
		if (!block || !free || h->size != old) {
			/* No memory, or another carrier grew it meanwhile. */
			spin_unlock(&h->lock);
			kvfree(block);
			kvfree(free);
			spin_lock(&h->lock);
			if (h->size == old)
				return -ENOMEM;
			continue;
		}
		if (old) {
			memcpy(block, h->block, old * sizeof(*block));
			/* Other carriers may have freed slots while we allocated. */
			memcpy(free, h->free, h->nr_free * sizeof(*free));
		}
		/* The new numbers, lowest on top. */
		for (n = size; n > old; n--)
			free[h->nr_free++] = n - 1;
		old_block = h->block;
		old_free = h->free;
		h->block = block;
		h->free = free;
		h->size = size;
		spin_unlock(&h->lock);
		kvfree(old_block);
		kvfree(old_free);
		spin_lock(&h->lock);
	}
	return 0;
}

static void *klet_do_mem_alloc(struct klet_inst *inst, u64 size, u64 align)
{
	struct klet_heap *h = &inst->heap;
	void *base, *ptr;
	u32 n;

	// kvmalloc accepts at most INT_MAX bytes. Include the header and
	// alignment padding before passing the caller's request to Linux.
	align = klet_heap_align(align);
	if (!is_power_of_2(align) || align > INT_MAX || size > INT_MAX - align)
		return NULL;

	/*
	 * Charged to the memory cgroup of the calling carrier, the sandbox's,
	 * and so is the table.
	 */
	base = kvmalloc(size + align, KLET_HEAP_GFP);
	if (!base)
		return NULL;

	spin_lock(&h->lock);
	if (unlikely(!h->nr_free) && klet_heap_grow(h)) {
		spin_unlock(&h->lock);
		kvfree(base);
		return NULL;
	}
	n = h->free[--h->nr_free];
	h->block[n].base = base;
	h->block[n].bytes = size + align;
	spin_unlock(&h->lock);

	ptr = klet_heap_ptr(base, align);
	((u64 *)ptr)[-1] = n;
	atomic64_inc(&inst->heap_allocs);
	return ptr;
}

static bool klet_do_mem_free(struct klet_inst *inst, void *ptr, u64 align)
{
	struct klet_heap *h = &inst->heap;
	void *base = NULL;
	u64 n;

	if (!ptr)
		return false;
	/*
	 * The number is read without trusting the pointer: one that is not a
	 * block's, say a kernelet stack's base just past vmalloc's guard page,
	 * may have nothing mapped below it, and a plain load would oops the
	 * host. get_kernel_nofault() refuses user addresses as well.
	 *
	 * What the table cannot catch is a double free after kmalloc has handed
	 * the same address out again for a later block: the number and the
	 * address then match the new block, and the second free frees it, so
	 * that the kernelet goes on using memory kmalloc may give to Linux.
	 * Safe Rust cannot free twice; only a bug in vOSTD's unsafe code can,
	 * and such a bug can corrupt the host whatever this function does. The
	 * table guards against a pointer that was never a block, not against
	 * that.
	 */
	if (get_kernel_nofault(n, (u64 *)ptr - 1))
		n = U64_MAX;

	spin_lock(&h->lock);
	if (n < h->size && h->block[n].base &&
	    klet_heap_ptr(h->block[n].base, klet_heap_align(align)) == ptr) {
		base = h->block[n].base;
		h->block[n].base = NULL;
		h->free[h->nr_free++] = n;
	}
	spin_unlock(&h->lock);

	if (!base) {
		atomic64_inc(&inst->heap_bad_frees);
		pr_warn_ratelimited(
			"kernelet: mem_free of %px, which mem_alloc did not hand out\n",
			ptr);
		return false;
	}
	kvfree(base);
	atomic64_inc(&inst->heap_frees);
	return true;
}

// Frees a stable guest-owned list on the Linux stack, without copying it all.
static s64 klet_do_mem_free_batch(struct klet_inst *inst, u64 address,
				  u64 count)
{
	u64 i;

	if (!count)
		return 0;
	if (count > KLET_MEM_FREE_BATCH_MAX ||
	    address > U64_MAX - count * sizeof(struct klet_mem_free))
		return -EINVAL;
	for (i = 0; i < count; i++) {
		struct klet_mem_free entry;
		const void *item = (const void *)(unsigned long)address;

		if (copy_from_kernel_nofault(&entry, item, sizeof(entry)))
			return -EFAULT;
		if (!entry.ptr || !is_power_of_2(entry.align) ||
		    entry.align > INT_MAX)
			return -EINVAL;
		if (!klet_do_mem_free(inst, entry.ptr, entry.align))
			return -EINVAL;
		address += sizeof(entry);
	}
	return count;
}

/*
 * Frees every block the kernelet did not, when the sandbox ends: no carrier is
 * left, so no kernelet code can run, and nothing the endovisor still holds
 * points into the heap (a carrier's register context, the one pointer it
 * keeps there between calls, went with the carrier). Returns how many blocks
 * it freed, and their size in *bytes. The heap is left empty and usable.
 */
unsigned long klet_heap_destroy(struct klet_inst *inst, unsigned long *bytes)
{
	struct klet_heap *h = &inst->heap;
	unsigned long count = 0, sum = 0;
	struct klet_heap_block *block;
	u32 *free, size, n;

	spin_lock(&h->lock);
	block = h->block;
	free = h->free;
	size = h->size;
	h->block = NULL;
	h->free = NULL;
	h->size = 0;
	h->nr_free = 0;
	spin_unlock(&h->lock);

	for (n = 0; n < size; n++) {
		if (!block[n].base)
			continue;
		sum += block[n].bytes;
		kvfree(block[n].base);
		count++;
	}
	kvfree(block);
	kvfree(free);
	atomic64_add(count, &inst->heap_reaped);
	if (bytes)
		*bytes = sum;
	return count;
}

static s64 klet_do_console_read_byte(struct klet_inst *inst)
{
	bool was_full, got_byte;
	u8 byte;

	spin_lock(&inst->lock);
	was_full = kfifo_is_full(&inst->console_input);
	got_byte = kfifo_get(&inst->console_input, &byte);
	spin_unlock(&inst->lock);
	if (was_full)
		wake_up_interruptible(&inst->input_wq);
	return got_byte ? byte : -EAGAIN;
}

static void klet_do_vcpu_boot(struct klet_inst *inst, u64 id)
{
	struct klet_carrier *target;

	if (id == 0 || id >= inst->nr_vcpus)
		return;

	spin_lock(&inst->lock);
	target = inst->vcpus[id];
	if (target)
		klet_carrier_get(target);
	spin_unlock(&inst->lock);
	if (!target)
		return;

	target->boot_requested = true;
	wake_up_all(&target->idle_wq);
	klet_carrier_put(target);
}

static s64 klet_do_vcpu_kick(struct klet_inst *inst, u64 id, bool reclaim)
{
	struct klet_carrier *target;
	s64 ticket = 0;

	if (id >= inst->nr_vcpus)
		return -EINVAL;

	spin_lock(&inst->lock);
	target = inst->vcpus[id];
	if (reclaim) {
		if (inst->dying || inst->vslot[id].state == KLET_VCPU_GONE) {
			ticket = -ESHUTDOWN;
			goto unlock;
		}
		// A vCPU that has not entered guest code owns no cached blocks.
		if (inst->vslot[id].state != KLET_VCPU_RUNNING)
			goto unlock;
		if (!target) {
			ticket = -ESRCH;
			goto unlock;
		}
		if (inst->reclaim_sequence == S64_MAX) {
			ticket = -EOVERFLOW;
			goto unlock;
		}
		ticket = ++inst->reclaim_sequence;
		atomic64_set_release(&target->vrec->reclaim_requested, ticket);
		atomic_set_release(&target->vrec->reclaim_pending, 1);
	}
	if (target)
		klet_carrier_get(target);
	spin_unlock(&inst->lock);
	if (!target)
		return ticket;
	if (reclaim)
		wake_up_all(&inst->reclaim_wq);

	/* Already asked: nothing to do, and no interrupt to send. */
	if ((atomic_fetch_or(KLET_VIRQ_KICK, &target->vrec->pending) &
	     KLET_VIRQ_KICK) &&
	    !reclaim) {
		klet_carrier_put(target);
		return ticket;
	}
	smp_mb();
	if (READ_ONCE(target->idle) && target->task)
		wake_up_process(target->task);
	if (target->task)
		set_notify_resume(target->task);
	/*
	 * If the target is running kernelet code right now, an inter-processor
	 * interrupt gets the upcall in within microseconds instead of waiting for
	 * that processor's next watch tick. This is the reschedule IPI.
	 */
	klet_kick_remote(target);
	klet_carrier_put(target);
	return ticket;
unlock:
	spin_unlock(&inst->lock);
	return ticket;
}

// Observes completion while the instance lock pins the target record.
static s64 klet_do_vcpu_reclaim_poll(struct klet_inst *inst, u64 id, u64 ticket)
{
	struct klet_carrier *target;
	s64 result;

	if (id >= inst->nr_vcpus || !ticket || ticket > S64_MAX)
		return -EINVAL;
	spin_lock(&inst->lock);
	target = inst->vcpus[id];
	if (inst->dying || inst->vslot[id].state == KLET_VCPU_GONE)
		result = -ESHUTDOWN;
	else if (!target)
		result = -ESRCH;
	else if (ticket > atomic64_read(&target->vrec->reclaim_requested))
		result = -EINVAL;
	else
		result = atomic64_read_acquire(
				 &target->vrec->reclaim_completed) >= ticket;
	spin_unlock(&inst->lock);
	return result;
}

// Sleeps only until completion, an incoming local request, or a short timer.
// Returning for incoming requests lets simultaneous allocators drain each other.
static s64 klet_do_vcpu_reclaim_wait(struct klet_carrier *c, u64 id, u64 ticket)
{
	s64 result;

	(void)wait_event_hrtimeout(
		c->inst->reclaim_wq,
		(result = klet_do_vcpu_reclaim_poll(c->inst, id, ticket)) !=
				0 ||
			atomic_read_acquire(&c->vrec->reclaim_pending),
		ns_to_ktime(100 * NSEC_PER_USEC));
	return result;
}

/*
 * OSTD's idle. Sleeps until this vCPU has a pending virtual interrupt, the
 * deadline passes, or the sandbox is dying.
 *
 * The unconditional timeout is a safety net, not a mechanism: a kick that got
 * lost would otherwise cost liveness rather than latency.
 */
static void klet_do_vcpu_idle(struct klet_carrier *c, u64 deadline_ns)
{
	struct klet_inst *inst = c->inst;
	ktime_t timeout;
	u64 ns = deadline_ns;

	/*
	 * OSTD has only a periodic tick, so a vCPU with nothing to run sleeps to the
	 * next one unless the kernelet named a deadline of its own. Never for less
	 * than the floor: arming an hrtimer costs more than a very short sleep saves.
	 */
	if (!ns || ns > KLET_IDLE_MAX_NS)
		ns = KLET_IDLE_MAX_NS;
	if (ns < KLET_IDLE_MIN_NS)
		ns = KLET_IDLE_MIN_NS;
	timeout = ns_to_ktime(ns);

	/*
	 * The idle protocol, in this order: announce that we are going to sleep,
	 * mark ourselves idle, *then* look at the pending word. A raiser sets the bit
	 * and then looks at the mark, so one of the two always sees the other.
	 */
	/* TASK_NOLOAD: an idle virtual CPU is not load on the host. */
	set_current_state(TASK_KILLABLE | TASK_FREEZABLE | TASK_NOLOAD);
	WRITE_ONCE(c->idle, true);
	smp_mb();

	// A guest handler may already have consumed a KICK after the runqueue was
	// checked but before this service began. Its scheduling request must also
	// prevent sleep; checking only `pending` would delay that wake until a tick.
	if ((READ_ONCE(c->vrec->preempt_info) & KLET_PREEMPT_NO_REQUEST) &&
	    !atomic_read(&c->vrec->pending) && !inst->stopped && !inst->dying &&
	    !fatal_signal_pending(current)) {
		c->vrec->idle_waits++;
		schedule_hrtimeout(&timeout, HRTIMER_MODE_REL);
	}

	__set_current_state(TASK_RUNNING);
	WRITE_ONCE(c->idle, false);

	/*
	 * However the sleep ended, the kernelet's tick callbacks are owed a run: time
	 * has passed and its scheduler accounts by the clock, not by counting ticks.
	 */
	atomic_or(KLET_VIRQ_TICK, &c->vrec->pending);
}

/*
 * Gives the CPU back.
 *
 * Which of the two calls does the work depends on the preemption model, and with
 * CONFIG_PREEMPT_DYNAMIC that is a boot parameter:
 *
 *  - `preempt=none` and `preempt=voluntary` enable the cond_resched static call,
 *    so cond_resched() is __cond_resched() and reschedules.
 *  - `preempt=full` *disables* it (__static_call_return0), because Linux already
 *    preempts on the way out of the interrupt; cond_resched() then returns 0
 *    without doing anything, and the schedule() below is what yields.
 *  - Without CONFIG_PREEMPT_DYNAMIC and with CONFIG_PREEMPTION=y, cond_resched()
 *    compiles to a literal `return 0`, so again only the schedule() works.
 *
 * By the time this runs, the service prologue has already taken the kernelet's
 * mirrored depth off Linux's preemption count, so schedule() is legal here even
 * when the kernelet is deep inside a critical section. That is what makes the
 * forced yield possible.
 */
static void klet_do_yield(struct klet_carrier *c)
{
	if (c->forced) {
		c->forced = false;
		atomic_inc(&c->inst->n.forced_yields);
	} else {
		atomic_inc(&c->inst->n.yields);
	}
	if (!cond_resched() && need_resched())
		schedule();
}

/* ------------------------------------------------------------------ */
/* Floating-point state                                               */
/* ------------------------------------------------------------------ */

/*
 * The kernelet's FpuContext::save() and ::load() are XSAVE and XRSTOR on bare
 * metal. Here the registers may not be live at all — Linux defers loading a task's
 * floating-point state until it returns to user mode — so the two operations are
 * these two services, which make the registers live first and then do the same
 * instruction.
 *
 * Two rules, both because the buffer is the *kernelet's*:
 *
 *  - XSAVE never writes into it and XRSTOR never reads out of it. Everything goes
 *    through a per-carrier staging page, and the kernelet's bytes are copied in or
 *    out around that. XRSTOR reads a header and acts on it; letting it read memory
 *    another processor may be writing is not something to reason about.
 *  - The staged header is validated before XRSTOR sees it. Linux's own validator
 *    and its notion of the permitted feature set are private to its FPU code, so
 *    the endovisor carries its own.
 */

/*
 * The features a tenant may restore: the legacy x87 and SSE state, AVX, and
 * AVX-512's opmask and upper halves — and only those of them the processor's XCR0
 * actually has. Deliberately *not* here:
 *
 *  - PKRU (bit 9), which Linux keeps out of its own user restore mask;
 *  - AMX and anything else behind XFD, because XRSTOR of a component whose
 *    XFD bit is armed raises #NM in kernel mode;
 *  - every supervisor state.
 */
#define KLET_XFEATURE_MASK_USER \
	(XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512)

// Linux exports the common MXCSR mask discovered at boot.
extern unsigned int mxcsr_feature_mask;

static u64 klet_fpu_mask __ro_after_init;
static unsigned int klet_fpu_size __ro_after_init = sizeof(struct fxregs_state);

int __init klet_fpu_init(void)
{
	unsigned long extended;
	u32 lo, hi;
	int bit;

	if (!boot_cpu_has(X86_FEATURE_XSAVE))
		return 0;

	asm volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0));
	if (lo & XFEATURE_MASK_XTILE) {
		pr_err("kernelet: AMX state is outside the one-page guest FPU layout\n");
		return -EOPNOTSUPP;
	}
	klet_fpu_mask = KLET_XFEATURE_MASK_USER & (((u64)hi << 32) | lo);
	klet_fpu_size = sizeof(struct xregs_state);
	// CPUID reports standard-format offsets for the components after the header.
	extended = klet_fpu_mask & ~XFEATURE_MASK_FPSSE;
	for_each_set_bit(bit, &extended, BITS_PER_LONG)
	{
		u32 size, offset, flags, unused;

		cpuid_count(XSTATE_CPUID, bit, &size, &offset, &flags, &unused);
		if (!size || offset < sizeof(struct xregs_state) ||
		    offset > PAGE_SIZE || size > PAGE_SIZE - offset) {
			pr_err("kernelet: xfeature %d does not fit the FPU staging page\n",
			       bit);
			return -EOPNOTSUPP;
		}
		klet_fpu_size = max(klet_fpu_size, offset + size);
	}
	return 0;
}

u64 klet_fpu_area_size(void)
{
	return klet_fpu_size;
}

static bool klet_fpu_valid(const struct xregs_state *regs)
{
	if (regs->i387.mxcsr & ~mxcsr_feature_mask)
		return false;
	if (!boot_cpu_has(X86_FEATURE_XSAVE))
		return true;
	return !(regs->header.xfeatures & ~klet_fpu_mask) &&
	       !regs->header.xcomp_bv &&
	       !memchr_inv(regs->header.reserved, 0,
			   sizeof(regs->header.reserved));
}

static void klet_do_fpu_save(struct klet_carrier *c, void *area, u64 len)
{
	void *stage = c->fpu_stage;
	u64 mask = klet_fpu_mask;

	if (!area || len < klet_fpu_size || len > PAGE_SIZE)
		return;
	atomic_inc(&c->inst->n.fpu_swaps);
	// Aligned kernel-owned output needs no intermediate copy.
	if (IS_ALIGNED((unsigned long)area, 64))
		stage = area;

	memset(stage, 0, len);
	fpregs_lock();
	/*
	 * Make the registers live first, exactly as Linux's own
	 * fpregs_lock_and_load() does (which is not exported to modules).
	 */
	if (test_thread_flag(TIF_NEED_FPU_LOAD))
		switch_fpu_return();
	if (boot_cpu_has(X86_FEATURE_XSAVE))
		asm volatile("xsave64 %[s]"
			     : [s] "+m"(*(char *)stage)
			     : "a"((u32)mask), "d"((u32)(mask >> 32))
			     : "memory");
	else
		asm volatile("fxsave64 %[s]"
			     : [s] "+m"(*(char *)stage)
			     :
			     : "memory");
	fpregs_unlock();

	if (stage != area)
		memcpy(area, stage, len);
}

static void klet_do_fpu_load(struct klet_carrier *c, const void *area, u64 len)
{
	struct xregs_state *stage = c->fpu_stage;
	u64 mask = klet_fpu_mask;

	atomic_inc(&c->inst->n.fpu_swaps);
	// A complete input covers every enabled component and the XSAVE header.
	// Keep staging and validation so a changing source cannot bypass checks.
	if (area && len >= klet_fpu_size && len <= PAGE_SIZE) {
		memcpy(stage, area, len);
		if (klet_fpu_valid(stage))
			goto load;
	}
	// A rejected context must also displace the previous tenant's registers.
	atomic_inc(&c->inst->n.fpu_rejects);
	memset(stage, 0, PAGE_SIZE);
	stage->i387.cwd = 0x037f;
	stage->i387.mxcsr = MXCSR_DEFAULT;

load:
	// XRSTOR initializes absent components only when its request mask includes them.

	fpregs_lock();
	if (test_thread_flag(TIF_NEED_FPU_LOAD))
		switch_fpu_return();
	// Linux uses the same sequence before restores on affected AMD CPUs:
	// an x87 operation replaces FIP, FDP and FOP even without an exception.
	if (unlikely(static_cpu_has_bug(X86_BUG_FXSAVE_LEAK)))
		asm volatile("fnclex; emms; fildl %0"
			     :
			     : "m"(*(const u32 *)stage));
	if (boot_cpu_has(X86_FEATURE_XSAVE))
		asm volatile("1: xrstor64 %[s]\n"
			     "2:\n" _ASM_EXTABLE_TYPE(1b, 2b,
						      EX_TYPE_FPU_RESTORE)
			     :
			     : [s] "m"(*stage), "a"((u32)mask),
			       "d"((u32)(mask >> 32))
			     : "memory");
	else
		asm volatile(
			"1: fxrstor64 %[s]\n"
			"2:\n" _ASM_EXTABLE_TYPE(1b, 2b, EX_TYPE_FPU_RESTORE)
			:
			: [s] "m"(*stage)
			: "memory");
	fpregs_unlock();
}

/*
 * The prologue and epilogue that bracket every service, on the carrier's Linux
 * stack:
 *
 *  - while depth is above zero the carrier is inside the host, which is exactly
 *    when the watch timer and the eviction sweep must leave its instruction
 *    pointer alone;
 *  - the kernelet's mirrored preemption count comes off on the way in and goes
 *    back on the way out, so a service may sleep even if the kernelet called it
 *    under a guard.
 *
 * Coming back into kernelet code, the epilogue also makes sure this processor
 * is being watched. That is how the yield stub gets the watch re-armed after
 * its schedule(), possibly on a different CPU.
 */
static inline void klet_svc_prologue(struct klet_carrier *c)
{
	c->depth++;
	klet_mirror_out(c, false);
}

static inline void klet_svc_epilogue(struct klet_carrier *c)
{
	klet_watch_arm(c);
	klet_mirror_in(c);
	c->depth--;
}

/* The one function every service stub lands in, always on the Linux stack. */
void klet_svc_body(struct klet_svc_args *args)
{
	struct klet_carrier *c = klet_current_carrier();

	klet_svc_prologue(c);
	if (args->op != KLET_SVC_NOP)
		atomic64_inc(&c->inst->service_calls);
	/* Counted for the tests: a memory service the kernelet called with its
	 * mirror raised, which the prologue has just lifted. */
	if (args->op >= KLET_SVC_VM_CREATE && c->excess > 0)
		atomic64_inc(&c->inst->mem_stats->lifted);

	switch (args->op) {
	case KLET_SVC_NOP:
		/*
		 * With a count, the measurement's second half: what the epilogue
		 * and prologue cost on their own, without the stack switch.
		 */
		if (args->a0) {
			u64 t0 = rdtsc_ordered(), i;

			for (i = 0; i < args->a0; i++) {
				klet_svc_epilogue(c);
				klet_svc_prologue(c);
			}
			args->ret = rdtsc_ordered() - t0;
		}
		break;
	case KLET_SVC_LOG_WRITE:
		klet_do_out_write(c->inst, &c->inst->log,
				  (const char *)args->a0, args->a1);
		break;
	case KLET_SVC_CONSOLE_WRITE:
		klet_do_out_write(c->inst, &c->inst->console,
				  (const char *)args->a0, args->a1);
		break;
	case KLET_SVC_AGENT_XFER:
		args->ret = klet_agent_xfer(c->inst, args->a0, args->a1,
					    (void *)args->a2, args->a3);
		break;
	case KLET_SVC_CONSOLE_READ_BYTE:
		args->ret = klet_do_console_read_byte(c->inst);
		break;
	case KLET_SVC_MEM_ALLOC:
		if (args->a2) {
			unsigned int flags = memalloc_try_save();

			// The scope covers payload, tracking tables and vmalloc page tables.
			// This path has no NOFAIL allocations or guest callbacks.
			args->ret = (u64)klet_do_mem_alloc(c->inst, args->a0,
							   args->a1);
			memalloc_try_restore(flags);
		} else {
			args->ret = (u64)klet_do_mem_alloc(c->inst, args->a0,
							   args->a1);
		}
		break;
	case KLET_SVC_MEM_FREE:
		klet_do_mem_free(c->inst, (void *)args->a0, args->a2);
		break;
	case KLET_SVC_MEM_FREE_BATCH:
		args->ret = klet_do_mem_free_batch(c->inst, args->a0, args->a1);
		break;
	case KLET_SVC_KSTACK_ALLOC:
		args->ret = klet_kstack_alloc(c->inst);
		break;
	case KLET_SVC_KSTACK_FREE:
		klet_kstack_put(c->inst, args->a0);
		break;
	case KLET_SVC_VCPU_BOOT:
		klet_do_vcpu_boot(c->inst, args->a0);
		break;
	case KLET_SVC_VCPU_KICK:
		args->ret = klet_do_vcpu_kick(c->inst, args->a0, args->a1 != 0);
		break;
	case KLET_SVC_VCPU_RECLAIM_WAIT:
		args->ret = klet_do_vcpu_reclaim_wait(c, args->a0, args->a1);
		break;
	case KLET_SVC_VCPU_RECLAIM_NOTIFY:
		wake_up_all(&c->inst->reclaim_wq);
		break;
	case KLET_SVC_VCPU_IDLE:
		klet_do_vcpu_idle(c, args->a0);
		break;
	case KLET_SVC_VCPU_YIELD:
		klet_do_yield(c);
		/* Eviction still wins: tell the stub not to resume. */
		args->ret = (c->inst->stopped || c->inst->dying || c->evicted) ?
				    1 :
				    0;
		break;
	case KLET_SVC_VCPU_ON_SPIN:
		klet_do_on_spin(c);
		break;
	case KLET_SVC_USER_AUX_SNAPSHOT: {
		u64 *words = (u64 *)(unsigned long)args->a0;
		struct klet_tls *tls = &c->user_tls_snapshot;

		preempt_disable();
		if (!c->user_tls_snapshot_valid) {
			*tls = klet_read_tls();
			c->user_tls_snapshot_valid = true;
		}
		words[0] = tls->fs;
		words[1] = tls->gs;
		words[2] = (u64)tls->fsindex | ((u64)tls->gsindex << 16);
		preempt_enable();
		break;
	}
	case KLET_SVC_FPU_SAVE:
		klet_do_fpu_save(c, (void *)args->a0, args->a1);
		break;
	case KLET_SVC_FPU_LOAD:
		klet_do_fpu_load(c, (const void *)args->a0, args->a1);
		break;
	case KLET_SVC_STOP:
		klet_stop_instance(c->inst, args->a0);
		break;
	case KLET_SVC_VM_CREATE:
		args->ret = (u64)klet_do_vm_create(c);
		break;
	case KLET_SVC_VM_DESTROY:
		args->ret = (u64)klet_do_vm_destroy(c, args->a0);
		break;
	case KLET_SVC_VM_ACTIVATE:
		args->ret = (u64)klet_do_vm_activate(c, args->a0);
		break;
	case KLET_SVC_VM_MAP:
		args->ret = (u64)klet_do_vm_map(c, args->a0, args->a1, args->a2,
						(u32)args->a3);
		break;
	case KLET_SVC_VM_UNMAP:
		args->ret =
			(u64)klet_do_vm_unmap(c, args->a0, args->a1, args->a2);
		break;
	case KLET_SVC_VM_PROTECT:
		args->ret = (u64)klet_do_vm_protect(c, args->a0, args->a1,
						    (u32)args->a2);
		break;
	case KLET_SVC_VM_UPDATE_BATCH:
		args->ret = (u64)klet_do_vm_update_batch(
			c, args->a0, (const struct klet_vm_update *)args->a1,
			args->a2, args->a3);
		break;
	case KLET_SVC_VM_FLUSH:
		args->ret =
			(u64)klet_do_vm_flush(c, args->a0, args->a1, args->a2);
		break;
	case KLET_SVC_VM_WAIT:
		args->ret = (u64)klet_do_vm_wait(c, args->a0, (u32)args->a1,
						 args->a2);
		break;
	case KLET_SVC_VM_WAKE:
		args->ret = (u64)klet_do_vm_wake(c, args->a0, (u32)args->a1);
		break;
	default:
		pr_err("kernelet: unknown service %llu\n", args->op);
		break;
	}

	/*
	 * Wherever the carrier was in the kernelet, a fatal signal ends it here,
	 * on the way back. Not for the empty service the measurement runs with
	 * interrupts off, where klet_kill_instance() may not run; the next real
	 * service catches it.
	 */
	if (unlikely(args->op != KLET_SVC_NOP && fatal_signal_pending(current)))
		klet_carrier_doom(c, args->op);

	klet_svc_epilogue(c);
}

/*
 * The stub proper, on the kernelet stack: find the carrier, pack the arguments,
 * and run the service body on the Linux stack. klet_svc_enter5 is the same for
 * the one service with more than three arguments.
 */
static u64 klet_svc_enter5(u64 op, u64 a0, u64 a1, u64 a2, u64 a3, u64 a4)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_svc_args args = {
		.op = op, .a0 = a0, .a1 = a1, .a2 = a2, .a3 = a3, .a4 = a4
	};

	klet_run_on_linux_stack(c->linux_sp, &args);
	/* A fatal signal: abandon the coroutine (klet_carrier_doom). */
	if (unlikely(READ_ONCE(c->doomed)))
		for (;;)
			klet_leave(c, KLET_DEAD);
	return args.ret;
}

static u64 klet_svc_enter(u64 op, u64 a0, u64 a1, u64 a2)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_svc_args args = { .op = op, .a0 = a0, .a1 = a1, .a2 = a2 };

	klet_run_on_linux_stack(c->linux_sp, &args);
	if (unlikely(READ_ONCE(c->doomed)))
		for (;;)
			klet_leave(c, KLET_DEAD);
	return args.ret;
}

/* ------------------------------------------------------------------ */
/* The service table                                                  */
/* ------------------------------------------------------------------ */

/*
 * What a service costs, measured once, on the first log line, with the
 * carrier's interrupts off: KLET_MEASURE_N empty services through the real
 * stub and stack switch, and then the same number of the empty body's
 * prologue and epilogue alone, run on the Linux stack. Only the loop and the
 * cycle counter run here on the kernelet stack; the result is printed by the
 * log service, on the Linux stack.
 *
 * Each half is timed KLET_MEASURE_ROUNDS times and the least round is kept:
 * interrupts off keep Linux out of a round, but not the hypervisor, which can
 * take the processor away in the middle of one, and a single round then
 * reports tens of cycles a call that were never spent on the call.
 */
static void klet_measure_switch(struct klet_carrier *c)
{
	struct klet_svc_args nop = { .op = KLET_SVC_NOP };
	struct klet_svc_args loop = { .op = KLET_SVC_NOP,
				      .a0 = KLET_MEASURE_N };
	u64 viastub = ~0ULL, body = ~0ULL;
	unsigned long flags;
	int r, i;

	for (r = 0; r < KLET_MEASURE_ROUNDS; r++) {
		u64 t0, t;

		local_irq_save(flags);
		t0 = rdtsc_ordered();
		for (i = 0; i < KLET_MEASURE_N; i++)
			klet_run_on_linux_stack(c->linux_sp, &nop);
		t = rdtsc_ordered() - t0;
		klet_run_on_linux_stack(c->linux_sp, &loop);
		local_irq_restore(flags);

		viastub = min(viastub, t);
		body = min(body, loop.ret);
	}

	c->inst->body_cycles = body / KLET_MEASURE_N;
	c->inst->stub_cycles = viastub / KLET_MEASURE_N;
}

static void klet_svc_log_write(const char *ptr, u64 len)
{
	struct klet_carrier *c = klet_current_carrier();

	if (!c->inst->stub_cycles)
		klet_measure_switch(c);
	klet_svc_enter(KLET_SVC_LOG_WRITE, (u64)ptr, len, 0);
}

static void klet_svc_console_write(const char *ptr, u64 len)
{
	struct klet_carrier *c = klet_current_carrier();

	if (!c->inst->stub_cycles)
		klet_measure_switch(c);
	klet_svc_enter(KLET_SVC_CONSOLE_WRITE, (u64)ptr, len, 0);
}

static s64 klet_svc_agent_xfer(u64 channel, u64 send, void *buf, u64 size)
{
	return (s64)klet_svc_enter5(KLET_SVC_AGENT_XFER, channel, send,
				    (u64)buf, size, 0);
}

static s64 klet_svc_console_read_byte(void)
{
	return (s64)klet_svc_enter(KLET_SVC_CONSOLE_READ_BYTE, 0, 0, 0);
}

static void *klet_svc_mem_alloc(u64 size, u64 align)
{
	return (void *)klet_svc_enter(KLET_SVC_MEM_ALLOC, size, align, 0);
}

// Uses the same tracking and ownership rules with a fallible first attempt.
static void *klet_svc_mem_alloc_try(u64 size, u64 align)
{
	return (void *)klet_svc_enter(KLET_SVC_MEM_ALLOC, size, align, 1);
}

static void klet_svc_mem_free(void *ptr, u64 size, u64 align)
{
	klet_svc_enter(KLET_SVC_MEM_FREE, (u64)ptr, size, align);
}

static s64 klet_svc_mem_free_batch(const struct klet_mem_free *entries,
				   u64 count)
{
	return (s64)klet_svc_enter(KLET_SVC_MEM_FREE_BATCH, (u64)entries, count,
				   0);
}

static s64 klet_svc_vm_create(void)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_CREATE, 0, 0, 0);
}

static s64 klet_svc_vm_destroy(u64 space)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_DESTROY, space, 0, 0);
}

static s64 klet_svc_vm_activate(u64 space)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_ACTIVATE, space, 0, 0);
}

static s64 klet_svc_vm_map(u64 space, u64 va, u64 paddr, u32 prot)
{
	return (s64)klet_svc_enter5(KLET_SVC_VM_MAP, space, va, paddr, prot, 0);
}

static s64 klet_svc_vm_unmap(u64 space, u64 va, u64 len)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_UNMAP, space, va, len);
}

static s64 klet_svc_vm_protect(u64 space, u64 va, u32 prot)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_PROTECT, space, va, prot);
}

static s64 klet_svc_vm_update_batch(u64 space,
				    const struct klet_vm_update *entries,
				    u64 count, u64 operation)
{
	return (s64)klet_svc_enter5(KLET_SVC_VM_UPDATE_BATCH, space,
				    (u64)entries, count, operation, 0);
}

static s64 klet_svc_vm_flush(u64 space, u64 va, u64 len)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_FLUSH, space, va, len);
}

/*
 * A kill wakes the waiters, and the stub then leaves the kernelet for good
 * rather than returning into it: there is no "cancelled" error for vOSTD to
 * handle, because a kernelet that is being killed has nothing left to do. A
 * fatal signal to this carrier is caught by klet_svc_enter (klet_carrier_doom);
 * the test here also catches a sandbox that is stopping or dying because of
 * another carrier, which may wake this one before its own SIGKILL is sent.
 */
static s64 klet_svc_vm_wait(u64 space, u32 stripe, u64 expected)
{
	struct klet_carrier *c = klet_current_carrier();
	s64 ret =
		(s64)klet_svc_enter(KLET_SVC_VM_WAIT, space, stripe, expected);

	if (c->inst->stopped || c->inst->dying || c->evicted ||
	    fatal_signal_pending(current)) {
		for (;;)
			klet_leave(c, KLET_DEAD);
	}
	return ret;
}

static s64 klet_svc_vm_wake(u64 space, u32 stripe)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_WAKE, space, stripe, 0);
}

static u64 klet_svc_kstack_alloc(void)
{
	return klet_svc_enter(KLET_SVC_KSTACK_ALLOC, 0, 0, 0);
}

static void klet_svc_kstack_free(u64 base)
{
	klet_svc_enter(KLET_SVC_KSTACK_FREE, base, 0, 0);
}

static void klet_svc_vcpu_boot(u64 id)
{
	klet_svc_enter(KLET_SVC_VCPU_BOOT, id, 0, 0);
}

// Uses the KICK transport but also publishes an independent cache request.
static s64 klet_svc_vcpu_reclaim(u64 id)
{
	return (s64)klet_svc_enter(KLET_SVC_VCPU_KICK, id, 1, 0);
}

static s64 klet_svc_vcpu_reclaim_wait(u64 id, u64 ticket)
{
	return (s64)klet_svc_enter(KLET_SVC_VCPU_RECLAIM_WAIT, id, ticket, 0);
}

static void klet_svc_vcpu_reclaim_notify(void)
{
	klet_svc_enter(KLET_SVC_VCPU_RECLAIM_NOTIFY, 0, 0, 0);
}

static void klet_svc_vcpu_kick(u64 id)
{
	klet_svc_enter(KLET_SVC_VCPU_KICK, id, 0, 0);
}

static void klet_svc_vcpu_idle(u64 deadline_ns)
{
	klet_svc_enter(KLET_SVC_VCPU_IDLE, deadline_ns, 0, 0);
}

static void klet_svc_vcpu_yield(void)
{
	struct klet_carrier *c = klet_current_carrier();

	if (klet_svc_enter(KLET_SVC_VCPU_YIELD, 0, 0, 0)) {
		/* The sandbox died while we were away. Abandon the coroutine. */
		for (;;)
			klet_leave(c, KLET_DEAD);
	}
}

static void klet_svc_vcpu_on_spin(void)
{
	klet_svc_enter(KLET_SVC_VCPU_ON_SPIN, 0, 0, 0);
}

static void klet_svc_fpu_save(void *area, u64 len)
{
	klet_svc_enter(KLET_SVC_FPU_SAVE, (u64)area, len, 0);
}

static void klet_svc_fpu_load(const void *area, u64 len)
{
	klet_svc_enter(KLET_SVC_FPU_LOAD, (u64)area, len, 0);
}

static void klet_svc_user_aux_snapshot(u64 *words)
{
	klet_svc_enter(KLET_SVC_USER_AUX_SNAPSHOT, (u64)words, 0, 0);
}

/*
 * Leaves the kernelet stack by itself: no stub.
 *
 * The carrier is marked as leaving *before* the pending word is read, so that a
 * virtual interrupt raised in the window is either seen here or makes the raiser
 * flag the carrier. Either way it is not lost: a flag raised while the resume
 * hook is still running makes the exit loop run the hook again, because the
 * patched loop clears TIF_NOTIFY_RESUME before the hook, not after (klet_virq_raise).
 */
static u64 klet_svc_user_run(struct klet_user_ctx *ctx)
{
	struct klet_carrier *c = klet_current_carrier();
	c->ctx = ctx;
	WRITE_ONCE(c->state, KLET_USER);
	// Every producer also sets TIF_NOTIFY_RESUME, even in guest-kernel
	// state. A missed pending load is caught by Linux before user return.
	barrier();
	if (atomic_read(&c->vrec->pending)) {
		WRITE_ONCE(c->state, KLET_RUNNING);
		return KLET_RUN_KERNEL_EVENT;
	}

	klet_mirror_out(c, false);
	if (c->direct_entry)
		klet_save_and_return(&c->coro_sp, c->linux_sp, c);
	else
		klet_switch(&c->coro_sp, c->linux_sp);
	return c->run_ret;
}

// This C frame may resume on another carrier. No per-carrier state is used
// after the switch, and a Linux per-task stack canary must not cross it.
static __no_stack_protector void
klet_svc_user_loop_enter(struct klet_user_loop *loop)
{
	struct klet_carrier *c = klet_current_carrier();

	c->ctx = READ_ONCE(loop->context);
	WRITE_ONCE(c->state, KLET_USER);
	klet_mirror_out(c, false);
	if (c->direct_entry)
		klet_save_and_return(&loop->root_sp, c->linux_sp, c);
	else
		klet_switch(&loop->root_sp, c->linux_sp);
}

// The Rust entry ended all local borrows and transferred its sole IRQ guard.
static void __noreturn klet_svc_user_loop_return(struct klet_user_loop *loop)
{
	struct klet_carrier *c = klet_current_carrier();

	if (unlikely(READ_ONCE(c->vrec->user_loop) != loop)) {
		WRITE_ONCE(c->state, KLET_DEAD);
	} else {
		c->ctx = READ_ONCE(loop->context);
		WRITE_ONCE(c->state, KLET_USER);
	}
	klet_mirror_out(c, false);
	if (c->direct_entry) {
		struct klet_vcpu_rec *record = c->vrec;
		struct pt_regs *regs = c->linux_sp;
		struct klet_user_ctx *x = c->ctx;

		// This callback already entered a validated root and prepared its
		// bound frame under the transferred IRQ guard. Linux's assembly
		// export changes stacks before running any Linux C exit work.
		if (likely(c->state == KLET_USER && c->mirror_fault_pc < 0 &&
			   !atomic_read(&record->pending) &&
			   !c->inst->stopped && !c->inst->dying &&
			   c->tls_installed &&
			   !READ_ONCE(record->user_aux_dirty) &&
			   READ_ONCE(x->frame) == (u64)(unsigned long)regs)) {
			klet_return_bound_context(c, regs);
		}
		klet_return_on_linux_stack(c->linux_sp, c);
	}
	klet_resume_saved_stack(c->linux_sp);
}

/*
 * The stopping itself goes through the stub like every other service; only the
 * final switch does not, because there is nothing to come back to.
 */
static void klet_svc_stop(u64 code)
{
	struct klet_carrier *c = klet_current_carrier();

	klet_svc_enter(KLET_SVC_STOP, code, 0, 0);

	/*
	 * The calling coroutine is abandoned: its stack is freed without
	 * unwinding, as the design says.
	 */
	for (;;)
		klet_leave(c, KLET_DEAD);
}

const struct klet_services klet_services = {
	.abi_version = KLET_ABI_VERSION,
	.user_aux_snapshot = klet_svc_user_aux_snapshot,
	.user_loop_enter = klet_svc_user_loop_enter,
	.user_loop_return = klet_svc_user_loop_return,
	.log_write = klet_svc_log_write,
	.mem_alloc = klet_svc_mem_alloc,
	.mem_free = klet_svc_mem_free,
	.user_run = klet_svc_user_run,
	.vm_create = klet_svc_vm_create,
	.vm_destroy = klet_svc_vm_destroy,
	.vm_activate = klet_svc_vm_activate,
	.vm_map = klet_svc_vm_map,
	.vm_unmap = klet_svc_vm_unmap,
	.vm_protect = klet_svc_vm_protect,
	.vm_flush = klet_svc_vm_flush,
	.vm_wait = klet_svc_vm_wait,
	.vm_wake = klet_svc_vm_wake,
	.kstack_alloc = klet_svc_kstack_alloc,
	.kstack_free = klet_svc_kstack_free,
	.vcpu_boot = klet_svc_vcpu_boot,
	.vcpu_kick = klet_svc_vcpu_kick,
	.vcpu_idle = klet_svc_vcpu_idle,
	.vcpu_yield = klet_svc_vcpu_yield,
	.vcpu_on_spin = klet_svc_vcpu_on_spin,
	.fpu_save = klet_svc_fpu_save,
	.fpu_load = klet_svc_fpu_load,
	.stop = klet_svc_stop,
	.console_write = klet_svc_console_write,
	.console_read_byte = klet_svc_console_read_byte,
	.agent_xfer = klet_svc_agent_xfer,
	.mem_alloc_try = klet_svc_mem_alloc_try,
	.vcpu_reclaim = klet_svc_vcpu_reclaim,
	.vcpu_reclaim_wait = klet_svc_vcpu_reclaim_wait,
	.vcpu_reclaim_notify = klet_svc_vcpu_reclaim_notify,
	.mem_free_batch = klet_svc_mem_free_batch,
	.vm_update_batch = klet_svc_vm_update_batch,
};
