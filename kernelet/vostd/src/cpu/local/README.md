# CPU-local validation

`validation.rs` checks template relocation, per-vCPU initialization, single-instruction integer access and multiword copies. Enable `cpu-local-test` and run with this branch's endovisor and `klet_mirror=0`; ordinary interrupts must run while a guest preemption guard is held. The check also forces a local CAS retry after an interrupt update. Benchmark-only code remains excluded from production builds.
