# Generic optimization benchmark branch

This branch integrates the generic performance prototype onto main commit `033dc972d`. It is an experimental CI comparison branch and is not intended for merging as one patch. The frozen prototype remains separate. Changes here use image ABI 65551, requiring this branch's Linux patches, endovisor and guest image together.

## Included changes

CPU-local statics use a relocated per-vCPU template and a GS alias installed by Linux scheduler notifiers. This includes PR #45's distinction between constructible array-backed cells and static template cells, its single-instruction integer load/store/RMW operations without an extra IRQ mask, and short IRQ protection for wider values. Backing addresses remain stable across carrier migration. Final GS backing retirement synchronously invalidates remote TLB translations.

Locks use real atomic-mode guard state at execution boundaries instead of a second held-lock counter. Their uncontended path is separated from the cold contention loop. Guest guard accounting uses direct local operations with overflow rejection. Guest preemption guards neither suppress ordinary virtual IRQs nor raise Linux's preemption count. The SpinLockGuard Sync implementation additionally requires its contained guard to be Sync.

The heap retains bounded size-class caches per vCPU, avoiding a host allocation/free service on every small object. Cache misses use a non-reclaiming allocation attempt before reclamation and the final allocation policy. Local snapshots, remote completion tickets, an independent maintenance stack and synchronous batch-free services support reclamation. These mechanisms have substantial ownership and progress obligations; passing CI does not establish an arbitrary-pressure response bound.

Ordinary syscall handling keeps user TLS installed when GS permits it and avoids redundant host/user TLS transitions. Register and VMAR state needed by scheduling hooks is separated from ThreadLocal borrows. FPU/FS/GS cache operations share one IRQ lock. Address-space adoption checks whether the carrier already holds the selected live mm before taking the slow path. Slot destruction and reuse retain their lifetime checks.

Scheduling uses private idle tasks, a schedulable RCU callback worker, and per-task interrupt stacks supporting interrupt-return guest preemption and migration. Large mprotect walks release cursor/guard ownership between batches before explicitly yielding. These changes support correctness and responsiveness as well as reducing some hot-path work. A SysV stack-alignment bridge protects C-to-Rust bootstrap entry.

## Excluded changes

There is no getppid direct-result path, borrowed atomic syscall descriptor, descriptor cache or host syscall-number special case. getppid enters the ordinary guest dispatcher. Its reparenting, signal and ptrace tests remain as ordinary syscall semantic coverage in `test/integration/guest/syscall-state.c`.

The rejected FPU pre-zeroing removal and VMAR borrowed-reference experiment are not included. This branch does not change CI benchmark workload definitions, sampling budgets or eligibility to improve its score.

## Validation and CI

Run the normal `make -C kernelet/poc test`, `make -C kernelet test`, `make -C kernelet check-format CLANG_FORMAT=clang-format-18`, `make -C kernelet clippy`, and `make -C kernelet check build` workflows. The shared upper-kernel changes also require native `make check` and `make run_kernel AUTO_TEST=regression`. Optional CPU-local validation is compiled with the `cpu-local-test` feature and runs against this branch's ordinary endovisor with klet_mirror=0.

The old sched-coop mirror-on assertions have been replaced by checks for actual host preemption with nonzero guest preemption depth and host competitor progress. The counter spans the entire contention workload; it does not identify which individual critical section was interrupted. Memory tests require zero host-mirror lifts while preserving mapping correctness, guest task pinning and legal host sleeping. The legacy preempt=none yield test retains its checksum and progress checks through a host-requested scheduling fallback; full-preemption hosts use normal Linux scheduling.

The normal benchmark workflow can be dispatched with this branch as its ref. Its native Asterinas comparator is built from this branch's shared kernel sources; the resulting record must be interpreted as a same-revision backend comparison, not as an unchanged-mainline native baseline. The CI run record identifies the exact revision. No performance result is assumed from older prototype measurements.
