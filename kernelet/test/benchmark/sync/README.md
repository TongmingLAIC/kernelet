# Synchronization microbenchmark

`bench.rs` runs in the first kernel thread, pinned to the bootstrap CPU, before userspace starts. Enable the `sync-bench` Cargo feature for standalone Asterinas or `SYNC_BENCH=1` for the Kernelet image. Both use the same source and ordered TSC reader. Ordinary builds do not run the benchmark.

Each case has an untimed warmup round, then 15 rotated samples. A sample measures 100,000 acquire/drop pairs in one interval and 10,000 individual acquire/drop intervals separately. The split results include timestamp fences and must be compared with the `empty` case; they need not sum to the batched pair cost. Counters are invariant TSC ticks, not core cycles. Every guard is dropped before printing.

Cases cover uncontended SpinLock (preempt and IRQ variants), Mutex, RwLock and RwMutex (read/write), RCU read, plus atomic and guard controls. Nested cases retain an outer guard outside the timed interval. `rcu_read_with` reuses that guard; its release is just dropping a reference. RCU publication, grace periods and reclamation, contention, and scheduler wakeup latency are outside this microbenchmark.

Use the same release-LTO configuration and CPU model on both backends. Repeat boots in alternating order, keep the raw serial logs and environment, and report both raw split intervals and baseline-adjusted estimates. The timestamp helper requires dispatch-serializing LFENCE and uses MFENCE before the counter so the release store completes before the ending timestamp.

Version 2 adds direct CPU-local cell load/store/add, CPU ID, and guarded cell-load cases. Kernelet builds also validate cell initialization and execution-boundary rejection before timing. These checks are untimed.

Version 3 runs `correctness.rs` after timing. It verifies that a remote RCU update cannot reclaim a value held by a reader, that reclamation completes after both CPUs pass a quiescent state, and that four kernel threads preserve paired counters while contending on preempt/IRQ spin locks. The collector requires the correctness completion marker.

Sync version 4 adds `scheduling.rs`; its scheduling records have an independent version. The current native scheduling version remains 2, while the asynchronous Kernelet candidate emits scheduling version 5. CPU 0 first observes a waiter parked on that same CPU, then enters a 20 ms busy loop. A CPU-1 producer wakes the waiter only after observing the first loop iteration. The no-safepoint case requires the native waiter to remain blocked until the loop ends, and the Kernelet waiter to run before it ends. The other case explicitly yields every 1 ms. Latency is measured from loop start and includes remote trigger delay; it is not a hard wall-clock bound. Nine rounds follow an unreported warmup. A separate 5,000-round-trip wait-queue ping-pong measures blocking handoffs, including queue operations and two task switches per round trip. These timings are separate from synchronization hot loops and do not measure userspace or host/guest boundary costs.

The experimental ABI exposes a per-carrier host idle-wait count. The boundary checks simulate an already-delivered scheduling request and assert that 64 idle calls do not enter the host wait path; this is a state check rather than a timing threshold.

Version 5 adds a waiter creation/drop probe and a ping-pong variant that reuses one waiter per thread while keeping the same wait queues. The latter is a diagnostic with a deliberately restricted lifetime (no cancellation or unrelated events), not a replacement implementation of the general wait-queue API. The allocation probe includes task reference counting and waiter close/drop; differences are not allocator-only measurements.

Version 6 adds heap layout/zeroing/reallocation checks to the Kernelet boundary tests and moves aligned objects and growable vectors from CPU 0 to CPU 1 for verification and destruction on both backends. The collector also rejects host free errors or nonzero teardown live counts. Timing still uses the normal WaitQueue API; the waiter-reuse probe remains diagnostic only.

The RCU test starts a witness task on the writer CPU after retiring the old value. The reader remains live until that witness runs, proving that the writer CPU has switched through a quiescent state before the reclamation assertion (`SYNC-RCU-QUIESCENCE PASS`).

Version 8 adds a required Kernelet check for asynchronous remote-cache reclamation: CPU 0 holds a spin lock and triggers a rejected host allocation; CPU 1 fills every size-class bin and tries to acquire that same lock. With the current 4096-byte cache limit, IRQ reclamation must free all 288 cached blocks across nine bins before CPU 0 releases the lock, while nine live objects remain intact. This also exercises splitting a full snapshot across the host ABI's 224-entry batch limit. The test checks notification and ownership without relying on a guest worker or claiming recovery from actual OOM.

Scheduling version 5 adds a Kernelet-only low-stack case: a fixed vOSTD body runs with 24,568 bytes remaining on its normal stack and publishes readiness only after moving SP. The helper requires the remote-woken peer to run before the absolute TSC deadline while still on the low stack; ordinary no-safepoint cases also compare with that deadline. The native case set is unchanged.
