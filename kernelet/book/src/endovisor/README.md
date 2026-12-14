# Endovisor interfaces

The endovisor is the Linux kernel module that loads and runs kernelets, exposing a
user-space interface to host programs and a host-service interface to vOSTD.

## User execution in image ABI 65558

These x86-64 services require a matching Linux kernel, endovisor module and image. The
experimental image ABI accepts an exact version match. The Linux-private carrier hooks
also require matching kernel/module builds; their prepared-entry flag is not part of the
image service table.

The service table starts with its `u64` version at byte zero and has size 288 bytes.
Each remaining slot is an eight-byte function pointer. This section specifies the
user-execution subset:

| Service | Byte offset | Signature |
|---|---:|---|
| `user_run` | 32 | `u64 (*)(struct klet_user_ctx *)` |
| `user_aux_snapshot` | 264 | `void (*)(u64 *words)` |
| `user_loop_enter` | 272 | `void (*)(struct klet_user_loop *)` |
| `user_loop_return` | 280 | `void __noreturn (*)(struct klet_user_loop *)` |

The complete table declarations are in `endovisor/kernelet.h` and `vostd/src/abi.rs`.
The structures used by this subset are:

*Unchanged from `endovisor/kernelet.h`: `klet_user_ctx` and `klet_user_loop`.*

```c
struct klet_user_ctx {
	u64 rax, rbx, rcx, rdx, rsi, rdi, rbp, rsp;
	u64 r8, r9, r10, r11, r12, r13, r14, r15;
	u64 rip, rflags;
	u64 trap_num;
	u64 error_code;
	u64 fault_addr;
	u64 fs_base, gs_base;
	u16 fsindex, gsindex;
	u32 pkru;
	// Nonzero while canonical general registers belong to this carrier frame.
	u64 frame;
};

// Pinned task-owned callback state; immutable entries follow its two stacks.
struct klet_user_loop {
	struct klet_user_ctx *context;
	void *root_sp;
	void *event_sp;
	void (*syscall_entry)(struct klet_user_loop *, u64);
	void (*exception_entry)(struct klet_user_loop *, u64);
	void (*kernel_event_entry)(struct klet_user_loop *, u64);
};
```

`klet_user_ctx` is 200 bytes, aligned to eight bytes. `frame` is at byte 192; zero means
independent register storage. A nonzero `frame` names this task's current carrier
`pt_regs`. RAX remains canonical in the context allocation; the other general registers
may be canonical in that frame. The caller must materialize them before releasing the
task to another vCPU and bind them to the receiving carrier before permitting guest
interrupts. Safe imports and register edits normalize RFLAGS and fixed user CS/SS
selectors. The standalone context path retains host filtering.

`klet_user_loop` is 48 bytes, aligned to eight bytes. Its fields are at bytes 0, 8, 16,
24, 32 and 40 respectively. The caller initializes `context` and all three executable
image entry pointers, and initializes both stack fields to zero. The descriptor and its
enclosing state must remain pinned, writable and private to its logical task until
`user_loop_enter` returns. No Rust interior reference may remain live across a handoff
that can reenter it.

`user_loop_enter` suspends the root continuation once. The host fills `root_sp` and
validates it against the current task stack bounds, then initializes the separate
callback stack below that continuation. It enters userspace using the prepared context;
ordinary events enter the registered callbacks without restoring the root C/Rust frames.
A syscall callback receives reason 0, an exception callback reason 1, and the
kernel-event callback reason 2 for interrupted userspace or 3 for kernel work. Callbacks
must not return through their C entry boundary. They either invoke `user_loop_return` or
resume the saved root for completion. The root call may resume on a different carrier
when its logical guest task migrates; it must not retain a carrier-specific pointer or
stack canary across it. Normal completion unpublishes the descriptor before releasing
its allocation. Host-forced teardown does not resume the root or run guest destructors.

Both initial entry and `user_loop_return` transfer exactly one counted guest IRQ guard,
acquired from an unmasked context with no outer preemption or IRQ guards. The prepared
context must be bound to the current carrier frame. The callback consumes that ownership
before handling an event and must acquire, prepare and validate a new guard before its
next return. Guest task migration is excluded while that guard is held. Linux may still
preempt or migrate the carrier. Handlers may sleep after consuming the guard; a handler
must catch any allowed Rust panic before unwinding through the C entry boundary.

`user_loop_return` never resumes its callback frame. It completes pending guest work and
Linux exit work before returning to userspace. Normal SYSRET eligibility checks remain
in Linux; unsuitable states use IRET. An invalid continuation or violated host protocol
terminates the sandbox; a rejected TLS write is reported as a guest general-protection
exception.

`user_run` retains the suspended-call interface. Its caller keeps the context allocation
live until it returns. Return values are 0 for syscall, 1 for exception, 2 for
interrupted userspace and 3 for kernel work. Only exception returns supply new
trap/error/fault metadata. `user_aux_snapshot` synchronously writes three caller-owned
`u64` words: FS base, GS base, and FS selector OR (GS selector shifted left 16). The
caller must mask guest IRQs until it returns; the call does not sleep.

Address-space activation installs the carrier mm synchronously in `vm_activate`.
Dropping a previous mm's last user is deferred, so this activation may run under the
guest scheduling IRQ guard. User return does not repeat address-space adoption.

<!-- TODO: Define the remaining endovisor UAPI and host-service ABI, including image requirements and caller obligations. -->
