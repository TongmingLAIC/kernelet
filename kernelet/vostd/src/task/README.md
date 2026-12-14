# vOSTD task

This module creates and schedules guest kernel tasks, owns their stacks and tracks per-processor execution state.

`irq_stack_test.rs` is a cpu-local-test probe that executes a fixed busy loop with only 24 KiB of normal stack remaining. It announces entry after switching SP, allowing another CPU to wake a peer and verify preemption below the former 32 KiB upcall threshold.

`irq_migration_test.rs`, selected by `irq-migrate-test`, parks an actual interrupt-return frame on CPU 0, waits for another task on CPU 0 to handle at least two interrupts, and wakes the original task on CPU 1. It checks task-stack ownership before/after park, then 14 GPRs, normal SP and selected RFLAGS after IRET. RCX is used as loop control. Adding `irq-migrate-corrupt-flags` flips saved CF after migration and must produce register failure code 1 after IRET; both options are limited to the test build.
