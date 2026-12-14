# Isolation fixture userspace

The integration Make rules compile these small programs into the two guest archives. The local init runs workload and console checks and reports observations to the Linux driver.

`local-state.c` checks per-thread TLS and XMM register contents across 2,000 explicit yields by each of four pthreads. The integration init runs it on both the one-vCPU and two-vCPU configurations.

`local-state.c` also installs a distinct nonzero GS base in each worker, reads through `GS:0` after every yield, and restores the previous base before exit. This checks that GS-relative guest-kernel execution preserves user FS and GS across task and carrier scheduling.

`local-state.c` requires ID to be initially clear after exec, alternates RFLAGS.ID across each worker's yields, and checks CPUID and getppid with both values. It restores each worker's initial flags before exit. Inline stack operations reserve the compiler red zone.

`syscall-state.c` verifies real getppid reparenting through a subreaper, virtual timers and a queued blocked signal during syscall loops, and both ptrace syscall stops with return-register mutation. It has a 15-second watchdog and runs in both guest CPU configurations.
