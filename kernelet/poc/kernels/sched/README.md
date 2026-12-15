# sched: a kernel proper with its own scheduler

A kernel proper that injects its own task scheduler through real OSTD's
interface (`inject_scheduler`, `Scheduler`, `LocalRunQueue`): strict priority
over three levels, round robin within a level with a 5 ms slice, per-vCPU run
queues, pinning carried in the task's data. It shows that the *kernelet's*
scheduler decides which kernelet task runs, on virtual CPUs that Linux
schedules and knows nothing about. One image serves every scenario; the
sandbox's command line picks one with `mode=`:

| mode | test | what it shows |
|---|---|---|
| `policy` | `make -C poc sched-policy` | the policy is obeyed and it preempts; the trace is checked against a reference model (`poc/tests/sched/sched-model.py`) |
| `preempt` | `make -C poc sched-preempt` | Under all three Linux preemption models, Linux schedules the carrier out under both guard types and inside an IRQ handler. Unmasked timer callbacks run under a spin lock while a guest peer waits for unlock. A remote wake after an empty queue check skips the host idle call both at boot and after a task exits. |
| `fpu` | `make -C poc sched-fpu` | two tenant threads in two address spaces on one vCPU keep their floating-point registers across every switch |
| `fair` | `make -C poc sched-fair` (measurement) | a sibling control group's share of the processors does not depend on how many tasks the sandbox runs |
| `perf` | `make -C poc sched-perf` (measurement) | the cost of a kernelet task switch, a wake-up on the same and on the other vCPU, and a round trip between two tenant processes on one vCPU (timed in user mode, like the native one), beside native Linux's |

The book explains [tasks and virtual CPUs](../../../book/src/design/tasks-and-virtual-cpus.md),
[the host scheduling boundary](../../../book/src/design/sharing-a-processor-politely.md)
and [the measurements](../../../book/src/design/what-it-costs.md#tasks).

## Files

| file | what it is |
|---|---|
| `src/lib.rs` | the scheduler and the scenarios |
| `sched.S` | the tenant program: CPU-bound yields, or the floating-point check-ins |
| `Cargo.toml` | the crate (`schedk`) |
