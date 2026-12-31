# Kernelet allocators

This private crate builds the [OSDK buddy lists](../../osdk/deps/frame-allocator/src/set.rs) and [slab allocator](../../osdk/deps/heap-allocator/src/allocator.rs) against vOSTD. The [teaching kernels](../poc/kernels/ostd/README.md) and [Asterinas](../../kernel/core/src/vm/mod.rs) register the same allocators.

`Cargo.toml` selects vOSTD. `lib.rs` imports the [OSDK CPU-local allocator](../../osdk/deps/heap-allocator/src/cpu_local_allocator.rs) alongside the frame and heap allocators. `alloc_cpu_local` supports objects up to 32 bytes with alignment up to 32 bytes. Dropping the returned `CpuLocalBox` releases every vCPU’s value and returns the slot to the allocator.

Growing a size class requires one contiguous grant page per vCPU. If the pages or metadata are unavailable, the allocator returns `Error::NoMemory` before running the initializer. [`PerCpuCounter`](../../kernel/libs/aster-util/src/per_cpu_counter.rs) can then use a compact array of per-vCPU atomics when the grant is fragmented.

Each vCPU uses the OSDK [segment caches](../../osdk/deps/frame-allocator/src/cache.rs) and [local buddy pool](../../osdk/deps/frame-allocator/src/pools/mod.rs). The global buddy pool supplies and reclaims blocks as the local pools change size.

On allocation failure, the [native OSDK frame allocator](../../osdk/deps/frame-allocator/src/lib.rs) drains only the calling CPU's caches and local pool before retrying. An idle vCPU can hold the last backed free page.

`grant.rs` gives each local allocator its own lock. If allocation fails, the caller releases its local lock, locks all local allocators in ascending vCPU order and tries the request on each one. If none succeeds, the caller drains all caches and local pools into the global pool so that free buddies can merge. It retries the request on its own local allocator before releasing the locks.
