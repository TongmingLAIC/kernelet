// SPDX-License-Identifier: MPL-2.0

//! Ordered timestamps for the synchronization microbenchmark.

/// Reads the TSC after preceding loads and stores complete, before later work.
///
/// Requires a CPU with dispatch-serializing `LFENCE` (as on the tested Zen 5).
/// Counts reference-clock ticks, not variable-frequency core cycles.
#[inline(always)]
pub fn read_tsc_ordered() -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: x86-64 provides these instructions; no pointers or stack are used.
    // The implicit memory clobber also prevents compiler motion across the read.
    // Intel SDM, RDTSC: MFENCE; LFENCE orders earlier stores, LFENCE orders later work.
    unsafe {
        core::arch::asm!(
            "mfence",
            "lfence",
            "rdtsc",
            "lfence",
            out("eax") low,
            out("edx") high,
            options(nostack, preserves_flags),
        );
    }
    ((high as u64) << 32) | low as u64
}
