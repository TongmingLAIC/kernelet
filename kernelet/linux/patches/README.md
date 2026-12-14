# patches: the carrier hooks

`0001-carrier-hooks.patch` supplies the base carrier support for Linux v6.12. It adds,
behind `CONFIG_KERNELET`:

- a `carrier_hooks` pointer in `struct task_struct` and a syscall-work bit, which
  together mark a task as a carrier (`include/linux/sched.h`,
`include/linux/thread_info.h`, `include/linux/entry-common.h`);
- the two hooks of `struct carrier_event_hooks` in the generic entry code
  (`kernel/entry/common.c`): `syscall`, offered every system call of a carrier   after
seccomp, and `resume`, run on every exit to user mode with work   pending, before
signals are delivered (`include/linux/kernelet.h`). For a   carrier, the exit loop runs
Linux's own resume work, which clears   `TIF_NOTIFY_RESUME`, *before* the hook rather
than after it, so that a   virtual interrupt the endovisor flags while the hook runs is
not cleared   with it but makes the loop run the hook again;
- `kernelet_switch_mm()`, which makes the current user task run in another
  address space, modelled on `exec_mmap()` with the concurrency-id brackets
(`kernel/fork.c`);
- `kernelet_mm_alloc()`, `mm_alloc()` with the sandbox's owner task as the
  memory controller's owner of the new address space (`kernel/fork.c`);
- two exports not already provided to modules: `kernel_clone`
  (`kernel/fork.c`), retained from the earlier carrier implementation,   and
`flush_tlb_mm_range` (`arch/x86/mm/tlb.c`), the synchronous   flush of `vm_flush`;
- the Kconfig entry, which selects `PREEMPT_NOTIFIERS` (`init/Kconfig`);
- four more exports, for the endovisor's PIE image loader and registration:
  `set_memory_rox`, `set_memory_ro`, and `set_memory_rw`
(`arch/x86/mm/pat/set_memory.c`) set executable/read-only permissions and   restore
backing-page writability before freeing; `modules_disabled`   (`kernel/module/main.c`)
is checked by `KLET_KIND_REGISTER` as by `init_module`.   Each is one
`EXPORT_SYMBOL_GPL` line:

  ```text   arch/x86/mm/pat/set_memory.c  +EXPORT_SYMBOL_GPL(set_memory_rox);
arch/x86/mm/pat/set_memory.c  +EXPORT_SYMBOL_GPL(set_memory_ro);
arch/x86/mm/pat/set_memory.c  +EXPORT_SYMBOL_GPL(set_memory_rw);   kernel/module/main.c
+EXPORT_SYMBOL_GPL(modules_disabled);   ```

  `kernel_clone` is no longer used: the carriers are the holder's children,   made by
`fork`; its export stays in the patch.

It adds 223 lines (202 of them not blank) and removes none, counted with `git apply
--numstat`.

The book explains the patch in chapter 7 (carrier hooks), `kernel_clone` in chapter 8
(carriers), the two address-space helpers in chapter 15, and the image loader's exports
in chapter 5.

## How it is applied

`make patch` applies the ordered series to `.build/linux-6.12`. The replay helper stores
the applied patch contents in `.carrier-hooks-patch`. When the series changes, it checks
reversing the old series and applying the new one in a temporary tree before changing
the real source files. Conflicting manual source edits stop the update and remain
intact. See [the Linux build README](../README.md#replaying-a-changed-patch-series) for
cache migration, rollback and validation commands.

## Experimental follow-up patches

`0002-carrier-user-gs.patch` preserves the guest's user GS state at carrier entry
boundaries. `0003-allocation-try-scope.patch` adds a nested task allocation scope for a
first heap attempt: page allocation and memcg charging inherit `!__GFP_DIRECT_RECLAIM`
and `__GFP_NOMEMALLOC`. Existing `__GFP_ACCOUNT` and background reclaim flags are
preserved. It may still sleep on kernel locks. The caller must audit the scope to
exclude `__GFP_NOFAIL`, `PF_MEMALLOC`, and fork, then restore the saved scope on the
same task on every exit. The scope does not change other tasks' policies and does not
prevent them initiating OOM. The endovisor uses it only around its first heap allocation
attempt, including payload and bookkeeping; final allocation keeps the normal policy.

`0004-gs-local-window.patch` is an experimental Linux GS alias reservation. It preserves
the fixed canary offset, reserves 1 MiB plus one record page at GS offset 4096, and
forces the page first-chunk allocator under CONFIG_KERNELET. The endovisor maps only its
active backing pages and restores the original PTEs at every carrier switch-out. The
full reservation still consumes placeholder physical pages per possible Linux CPU. This
prototype is not yet validated.

The syscall continuation implementation adds four patches:

- `0005-user-loop-noreturn.patch` records the nonreturning module stack trampolines for objtool.
- `0006-direct-user-return.patch` exports the checked Linux user-return path, retaining normal exit work and SYSRET/IRET eligibility checks.
- `0007-direct-syscall64.patch` forwards validated hooks and a classic 64-bit syscall number when no additional syscall work is present. Generic entry uses the same work snapshot; ptrace and seccomp keep their existing ordering.

- `0008-balanced-user-loop-return.patch` adds the prepared nonreturning Linux entry and returns through the original syscall entry continuation, keeping the return predictor balanced. Its objtool support recognizes only the named stack-discard entry stubs.

Apply the series through `make patch`. The replay helper described in [the Linux build
README](../README.md#replaying-a-changed-patch-series) handles overlapping patches and
preserves conflicting manual source changes.
