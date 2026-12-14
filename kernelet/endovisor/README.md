# endovisor: the kernel module that hosts kernelets

The experimental `local.c` reserves a fixed GS alias window through Linux patch
0004, prepares per-carrier PTE values, and maps/unmaps them in preempt notifiers.
It keeps the original stable backing addresses for pointers and remote access.
Each transition currently flushes every local PCID and global translation;
the scheduling and lifetime protocol is still being validated.

The endovisor is the component inside the host kernel that creates, runs,
schedules and destroys kernelets. Here it is one loadable Linux module,
`endovisor.ko`, which offers the endovisor UAPI, `uapi/endovisor.h`: the
device node `/dev/endovisor`, its `ioctl`s and their structures, which the
book's chapter 5 specifies and `userspace/sandbox.c` uses.

The module carries no kernelet image. An image is a self-contained PIE
(`ET_DYN`) containing a kernel proper and vOSTD. `KLET_KIND_REGISTER` reads it
as a module file is read and validates it as a *kind*. The kind retains shared
code/read-only pages and a pristine data template. Each sandbox maps the same
layout at its own virtual address, with private writable pages and only
`R_X86_64_RELATIVE` runtime relocations (`image.c`). A sandbox (`KLET_CREATE`) is one instance of a
kind; its carriers are children the holder forked, each of which executed its
virtual CPU's exec descriptor, a file the binary-format handler recognizes by
its inode. The endovisor serves the image ABI's other half for each sandbox:
it allocates the grant at the sandbox's start, writes the boot arguments,
publishes the host offsets that let vOSTD find its own virtual-CPU record,
implements every service in the service table, and calls the image through
its entry table. Every carrier enters and leaves kernelet code through the two
carrier hooks.

It depends on the patch (`../linux/patches`) and on nothing else that is not
exported to modules, bar the one prototype it repeats for `flush_tlb_mm_range`.

## How it is built

`make endovisor-module` from the top level: an ordinary out-of-tree module
build against the patched tree in `.build/linux-6.12` (`make module
DIR=endovisor`). `Makefile` in this directory is the Kbuild file. The
images are built apart, by `make image` (`.build/<kernel>.image`), and one
module serves every kernel proper.

## Module parameters

| parameter | default | what it does |
|---|---|---|
| `klet_watch` | 1 | the per-processor watch timer: the kernelet's tick, the delivery of virtual interrupts into kernelet code, and the bound on a critical section; `make -C poc yield` turns it off for its control boot |
| `klet_mirror` | 0 | This experimental vOSTD requires mirroring disabled and rejects a nonzero `mirror_preempt` at boot. |
| `klet_test_hooks` | 0 | runs the grant membership self-test (empty and fragmented arrays, holes, misaligned and out-of-range addresses), then enables the test hook: a `vm_map` whose protection carries `KLET_PROT_TEST_SLEEP` sleeps in Linux; `make -C poc mem-conc` turns it on |
| `klet_test_sleep_ms` | 20 | how long such a `vm_map` sleeps, in milliseconds |

## Files

| file | what it is | chapter |
|---|---|---|
| `Makefile` | the Kbuild file: which objects make `endovisor.ko` | 6 |
| `uapi/endovisor.h` | the endovisor UAPI, shared with host programs | 5 |
| `kernelet.h` | the C mirror of the image ABI (`struct klet_boot_args`, `klet_services`, `klet_entry_table`, `klet_vcpu_rec`, `klet_space_rec`, `klet_mem_stats`), the kind, instance and carrier records (the heap's table among them), the counters and their module totals, and every internal declaration | 6 |
| `main.c` | module init and exit (including the refusal to load on a kernel that emulates the vsyscall page); the device and its system operations (`KLET_GET_API_VERSION`, `KLET_KIND_REGISTER` with the checks of `init_module`, `KLET_KIND_LIST`, `KLET_KIND_UNREGISTER`); the lifeline file; `klet_publish_host_offsets`; the binary-format handler `klet_load_binary`, which makes the executing process the carrier of its virtual CPU: the checks, an emptied address space, every signal it can ignore ignored, not dumpable, named `kernelet/<slot>/<i>`, and the first arrival starting the sandbox; the module parameters; and the totals printed at unload | 5, 6, 8, 10 |
| `image.c` | the PIE loader: ELF/program-header and relocation checks; shared physical code/read-only pages; per-sandbox mappings and private data; the relocated entry table; mapping teardown | 5, 6 |
| `sandbox.c` | `KLET_CREATE` and the table of sandboxes; the sandbox descriptor (`KLET_GET_VCPU_EXEC_FD`, `KLET_SET_CONSOLE`, `KLET_SET_LOG`, `KLET_KILL`, `read`, `write`, `poll`, `KLET_GET_STATS`, `release`); the exec descriptors' files; the start (`klet_sandbox_start`: the instance's image mapped, the grant, the boot arguments); the end (`klet_end`, `klet_sandbox_exited`) and automatic cleanup after exit and last close; the console and log rings and the work item that drains them | 5 |
| `carrier.c` | carriers (`klet_carrier_new`, `klet_carrier_attach`, `klet_carrier_die`, the death notice `klet_carrier_lifeline_closed`), the wait of an arrived carrier until its virtual CPU may enter the image (`klet_vcpu_await`), `klet_enter`/`klet_leave`, the mirror (`klet_mirror_in`/`out`), the carrier hooks `klet_on_syscall` and `klet_on_resume`, signals (`klet_drain_signals`, which also ignores again a fault signal Linux forced, and leaves a signal Linux made fatal for good, such as seccomp's kill, for Linux to deliver; `klet_is_fault_signal`), registers, the kernelet-stack pool and its bound, the heap (`klet_do_mem_alloc`, `klet_do_mem_free`: `kmalloc` with every block recorded, so that what the kernelet still holds is freed when the sandbox ends; no request beyond what `kmalloc` can give, and no warning from Linux for one that fails), `klet_sandbox_gone` (what the kernelet held, its spaces, heap and stack pool, goes back to Linux when its last carrier dies), the service table and `klet_svc_body`, the two output services, `user_run`, idle, kick, yield, the floating-point services, stop and kill (`klet_carrier_doom`: a fatal signal found in a service ends the sandbox), the carrier records' two references, and the one-off measurement of a service's cost | 8, 9, 10, 11, 13, 14 |
| `space.c` | tenant memory: a `VmSpace` as a Linux address space with one PFN-mapped area; the area's fault handlers; `vm_create`, `vm_destroy`, `vm_activate`, `vm_map`, `vm_unmap`, `vm_protect`, `vm_update_batch`, `vm_flush`, `vm_wait`, `vm_wake`; adoption (`klet_space_adopt`) and `klet_leave_space` | 15, 16 |
| `watch.c` | the per-processor watch timer `klet_watch_fn`, which also evicts a carrier it finds running kernelet code with a fatal signal pending; `klet_virq_redirect`, which points an interrupted instruction pointer at the image's upcall stub; `klet_watch_fire_now`, which makes the timer fire at once for a kick | 12, 13 |
| `sched.c` | the preempt notifiers (`klet_sched_in`/`out`: arming the watch, counting involuntary deschedules in a critical section, stolen time), `vcpu_on_spin`, and the kick IPI (`klet_kick_remote`, `klet_kick_ipi`) | 11, 12, 13 |
| `evict.c` | the eviction sweep: taking a processor back from kernelet code of a dying sandbox, armed by every end of a sandbox while it has carriers | 14 |
| `switch.S` | `klet_switch` (the coroutine switch between a carrier's Linux stack and a kernelet stack), `klet_run_on_linux_stack`, the yield stub and the eviction exit stub | 9, 13, 14 |

Build products (`*.o`, `*.ko`, Kbuild's own files) are not in the repository.

The FPU save service clears and saves directly into a 64-byte-aligned kernel-owned output buffer; unaligned outputs retain the staging-and-copy path. Restore always copies into the carrier's staging page and validates that stable copy before loading it. A complete valid input covers the XSAVE header and every enabled component, so it needs no preceding full-page clear. Invalid or short inputs still clear the staging page and restore initial state. These paths are shared by signal delivery, task switching and fork.

## CPU-local experiment

Experimental ABI 65551 maps each carrier's stable CPU-local backing into a reserved Linux GS window. `image.c` validates the page-aligned, writable cell template and copies it after image relocation. Integer cells use one GS-relative instruction without masking guest interrupts; multiword copies use a short guest IRQ mask. Linux may schedule and migrate carriers while guest preemption guards are held. `local.c` installs and retires aliases through scheduler notifiers and flushes remote translations before backing is freed. Images and modules using other ABI versions are rejected. All syscalls enter the guest dispatcher; this branch has no direct-result descriptor or syscall bypass.

ABI 65541 appends `mem_alloc_try(size, align)` to the service table. It has the
same layout validation, allocation tracking, ownership and `mem_free` contract
as `mem_alloc`. During this call only, payload, heap-table growth and nested
vmalloc page-table allocations use Linux's experimental `memalloc_try` scope:
physical-page allocation and memcg charging return failure instead of starting
direct reclaim or OOM. Locks may sleep and background reclaim may run; other
tasks can still initiate OOM. This is not a nonblocking or guaranteed-success
allocation. The scope is restored before returning to guest code, on success
and failure. The audited allocation path never requests `__GFP_NOFAIL` or
enters `PF_MEMALLOC`. `mem_alloc` retains the normal Linux allocation policy.

vOSTD uses `mem_alloc_try` after a cache miss. On failure it returns a bounded
local cache snapshot, sends asynchronous remote requests, and calls `mem_alloc`
once even if its local cache was empty. Remote completion is not awaited, so
this gives reclamation an earlier opportunity without guaranteeing that remote
blocks have been released before the final allocation. Images and modules from
ABI 65540 are incompatible with this experimental table.


ABI 65543 adds `vcpu_reclaim(id)` and a cache-only asynchronous `reclaim_entry`. The host posts a coalescing request and kicks the target; absent or invalid vCPUs are ignored, and the caller never waits. The watch redirects only the running owner in guest image text, outside host services, with `cache_busy == 0` and no active maintenance entry. The entry saves architectural state, preserves ordinary IRQ/guard state, releases one free-cache snapshot and returns without scheduling or ordinary IRQ callbacks. An active maintenance entry excludes both asynchronous entry types.

`cache_busy` covers each cache borrow and every detached snapshot until its actual host frees complete. Local nested operations restore the prior busy state. No live allocation changes ownership. Requests arriving during a release remain for a later pass. Each carrier preallocates a private 256 KiB maintenance stack from the accounted stack pool. The host places RIP, CS, RFLAGS, RSP and SS at its top; the entry saves general registers, clears DF for Rust and returns with IRETQ. Both upcall types are excluded while SP remains in that stack, including after the guest clears active. Maintenance no longer requires 32 KiB of free task stack; ordinary delivery uses the task IRQ stack and a separate Linux entry reserve. A busy cache, a blocked host service or Linux scheduling can defer delivery. The legacy IDT return contract requires CONFIG_X86_FRED=n; FRED and kernel shadow-stack support require a separate protocol. The allocating vCPU waits for requested completion tickets before its final allocation attempt, servicing incoming requests between waits; this is not a wall-clock response bound. Images and modules from ABI 65542 or earlier are incompatible. The stack pool reserves two stacks per carrier in addition to max_tasks; failed creation, detach and lifeline cleanup return the maintenance stack before the pool can be destroyed.

Ordinary IRQ delivery takes precedence over independent maintenance and services reclamation after its handlers. When ordinary delivery is unavailable, the watch checks required host yielding before selecting maintenance; repeated reclaim requests must not suppress either timer handling or the host yield bound.

Experimental ABI 65551 places ordinary upcalls on the current Task's interrupt stack, published alongside its normal stack limit. It excludes redirects while SP is on that interrupt stack, including its return tail. Bootstrap uses the carrier maintenance stack and does not schedule from ordinary interrupt return. The normal stack must retain 16 KiB of Linux entry reserve; this is not a guarantee for exhausted stacks.

The fork batching experiment uses image ABI 65551. `vm_update_batch` retains one space reference and mmap read lock for at most 64 mapping or protection updates. It snapshots and validates each descriptor, retains the existing PFN insertion and protection helpers, and returns the successfully completed prefix. It does not flush the TLB. `BATCHSTATS` reports calls and updated pages separately; the existing map and protection counters continue to count individual page operations.

Grant membership checks first validate an address-derived candidate against the immutable sorted grant array. An exact match establishes ownership; other addresses use inline binary search. The candidate index is bounds checked and speculation clamped. Fragmented grants retain the same membership semantics.
