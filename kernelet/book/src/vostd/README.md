# vOSTD API

vOSTD exposes an OSTD-shaped Rust API to kernelet kernel code, using endovisor host
services to provide its execution environment.

## User contexts and execution

`UserContext` owns a pinned register allocation and is neither `Send` nor `Sync`. Only
its running guest task may use a frame-backed context. `snapshot()` copies independent
registers into `UserContextSnapshot`, which can be transferred to a new task; construct
its local handle with `from_snapshot`. Import and safe writeback normalize user control
flags. `general_regs()` returns an owned copy, and `general_regs_mut()` returns a guard
that writes its private copy back on drop after resolving the current carrier.
Forgetting that writeback guard discards the edits.

`UserMode::execute(&mut self, hooks)` suspends until it returns a `ReturnReason`.
`UserMode::run(self, hooks) -> Self` handles events through `UserModeEventHooks` until a
handler returns `false`, then resumes its retained root continuation and returns the
final mode for ordinary destruction. `run` is a vOSTD extension; native OSTD callers
retain their ordinary execute loop. Neither execution method may be nested inside an
active `run` on the same task; bootstrap entry or nesting panics.

`UserModeHooks` provides `pre_user_run`, `on_user_interrupt` and `has_kernel_event`.
`pre_user_run` receives the sole counted IRQ guard and must restore any pending
per-thread FPU/FS/GS state before returning. It must not sleep, switch guest tasks or
leak another atomic-mode guard. `on_user_interrupt` runs after interrupt accounting with
guest IRQs enabled. `has_kernel_event` selects whether ordinary kernel-event handling is
needed. Their default implementations respectively do nothing, do nothing and return
false.

`UserModeEventHooks::handle_event(reason, &mut context) -> bool` is required.
`handle_syscall(&mut context) -> bool` defaults to calling it with `UserSyscall`. Both
run with guest interrupts enabled and may block or migrate their task. `true` requests
another user entry; `false` finishes the retained loop. Their borrows must end before
returning control through the host boundary. Recoverable panics must be caught inside
these hooks; unwinding through their C entry or host service boundaries is unsupported.
The borrowed hooks and the root stack remain alive until `run` returns. Forced sandbox
termination does not return and does not run destructors.

See the [endovisor user-execution
contract](../endovisor/README.md#user-execution-in-image-abi-65558) for the matching
image ABI and [the user-mode
design](../design/into-user-mode-and-back.md#retained-roots-for-full-kernels) for the
execution mechanism.

## Panic handling

vOSTD exposes OSTD's `panic` module and `#[ostd::panic_handler]` attribute with the same
API. Kernel code can use the same thread-entry wrapper with either panic strategy. `make
-C kernelet image KLET_KERNEL=asterinas KLET_PANIC=abort` selects the default strategy;
`KLET_PANIC=unwind` enables stack unwinding.

- `panic::catch_unwind(f)` returns `Ok(f())` on normal completion. An unwind build can return an error containing the panic payload when the kernel's handler calls `panic::begin_panic`. An abort build cannot recover a panic through this wrapper.
- `#[ostd::panic_handler]` replaces the default handler. The default prints a backtrace and aborts; selecting `unwind` alone does not change this policy. Asterinas likewise retains its own panic-on-oops policy.
- `panic::print_stack_trace()` prints the current guest stack's backtrace in either build. It does not unwind the stack or execute destructors.
- `panic::abort()` powers off the sandbox with a failure status through the vOSTD power interface. It does not return or unwind the current stack. Host-forced sandbox teardown also does not run guest destructors.

Recovery applies within a guest Rust call stack. It does not allow unwinding through
host services, task switches, or virtual-interrupt entry boundaries. `make -C
kernelet/poc panic-test` checks both strategies, including normal returns, panic
payloads, destructors and sandbox termination.

<!-- TODO: Specify the Rust API exposed to kernelet kernels, including supported OSTD interfaces, behavioral contracts, and compatibility limits. -->
