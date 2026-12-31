# vOSTD cpu

The CPU module provides processor-local storage to code running on a guest vCPU.

`cpu_local!` still indexes a fixed array by vCPU ID. `cpu_local_cell!` accesses the carrier's copy of the static template. For dynamically allocated objects, `local.rs` shares OSTD's [storage abstraction](../../../../ostd/src/cpu/local/storage.rs) and [chunk implementation](../../../../ostd/src/cpu/local/dyn_cpu_local.rs). Each chunk reserves one grant page per active vCPU. A slot has the same offset on each page, so moving a carrier to another host CPU leaves the slot address unchanged.
