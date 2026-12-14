// SPDX-License-Identifier: MPL-2.0

//! The Rust heap.
//!
//! The host supplies and tracks backing blocks through `mem_alloc`/`mem_free`.
//! Small blocks are retained in bounded per-vCPU caches to avoid a host call
//! for each object. The grant remains reserved for tenant frames. Cached
//! blocks stay charged until reuse, local idle/failure reclamation, or teardown.
//! The endovisor reclaims any remaining blocks with
//! all other outstanding backing blocks after the last carrier exits.

use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    mem::MaybeUninit,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{abi, cpu::CpuId, time};

struct HostHeap;

const MIN_CLASS: usize = 16;
const MAX_CLASS: usize = 4096;
const NUM_CLASSES: usize = (MAX_CLASS.ilog2() - MIN_CLASS.ilog2() + 1) as usize;
const BLOCKS_PER_CLASS: usize = 32;

#[derive(Clone, Copy)]
struct Bin {
    head: usize,
    len: usize,
}

// Keep neighboring vCPUs' cache metadata off the same cache line.
#[repr(align(64))]
struct LocalCache {
    bins: [Bin; NUM_CLASSES],
}

// Only this module dereferences the cell, after entering CacheBusy with
// ordinary IRQs masked or the independent maintenance entry active.
struct CacheSlot(UnsafeCell<LocalCache>);

// SAFETY: shared access exposes only UnsafeCell. Actual borrows stay local to
// the owner and exclude both kinds of entry through IRQ state and cache_busy.
unsafe impl Sync for CacheSlot {}

/// Excludes maintenance while cache storage or a detached snapshot is owned.
/// Nested ordinary IRQ work restores the outer busy state rather than clearing it.
struct CacheBusy(u64);

impl CacheBusy {
    /// Marks a cache operation on this initialized vCPU.
    ///
    /// # Safety
    /// Ordinary virtual IRQs must be masked, or reclaim_active must exclude
    /// all upcalls. No guest scheduling point may occur until this is dropped.
    #[inline(always)]
    unsafe fn new() -> Self {
        const OFFSET: usize = core::mem::offset_of!(abi::VcpuRec, cache_busy);
        // SAFETY: the caller pins this initialized vCPU and excludes ordinary
        // reentry. The asm write is also a compiler memory barrier before borrow.
        let old = unsafe {
            let old = crate::vcpu::local_read_u64::<OFFSET>();
            crate::vcpu::local_write_u64::<OFFSET>(1);
            old
        };
        Self(old)
    }
}

impl Drop for CacheBusy {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: no cache borrow outlives this token. The memory-clobbering
        // asm keeps prior accesses before the restore; this vCPU is still pinned.
        unsafe {
            crate::vcpu::local_write_u64::<{ core::mem::offset_of!(abi::VcpuRec, cache_busy) }>(
                self.0,
            )
        };
    }
}

crate::cpu_local! {
    #[cfg(feature = "cpu-local-test")]
    static TEST_RECLAIM_BLOCKS: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    static CACHE: CacheSlot = CacheSlot(UnsafeCell::new(LocalCache {
        bins: [Bin { head: 0, len: 0 }; NUM_CLASSES],
    }));
}

/// Uses one backing size and alignment for every layout in a size class.
/// This also applies before CPU-local state is available, so early allocations
/// can later be returned to a cache without changing their backing contract.
fn size_class(layout: Layout) -> Option<(usize, usize)> {
    let required = layout.size().max(layout.align()).max(MIN_CLASS);
    if required > MAX_CLASS {
        return None;
    }
    let bytes = required.next_power_of_two();
    Some((bytes.ilog2() as usize - MIN_CLASS.ilog2() as usize, bytes))
}

fn take_cached(index: usize) -> *mut u8 {
    let irq = crate::irq::disable_local();
    // SAFETY: this IRQ guard pins the owner and excludes ordinary reentry.
    let _busy = unsafe { CacheBusy::new() };
    // SAFETY: only this vCPU accesses its slot. IRQ masking excludes reentry,
    // and no host call, allocation, or scheduling point occurs during the borrow.
    let bin = unsafe { &mut (*CACHE.get_with(&irq).0.get()).bins[index] };
    if bin.head == 0 {
        return core::ptr::null_mut();
    }
    let block = core::ptr::with_exposed_provenance_mut::<usize>(bin.head);
    // SAFETY: cached blocks are exclusively owned, at least MIN_CLASS bytes
    // long and aligned, and contain the link written by put_cached.
    bin.head = unsafe { block.read() };
    bin.len -= 1;
    block.cast()
}

/// Returns whether the freed block was retained by this vCPU.
///
/// # Safety
///
/// `index` must identify a size class, and `block` must be exclusively owned,
/// writable backing storage allocated with that class's size and alignment.
/// Returning `true` transfers ownership to the cache: the caller must neither
/// access nor deallocate the block. Returning `false` leaves ownership unchanged.
unsafe fn put_cached(index: usize, block: *mut u8) -> bool {
    let irq = crate::irq::disable_local();
    // SAFETY: this IRQ guard pins the owner and excludes ordinary reentry.
    let _busy = unsafe { CacheBusy::new() };
    // SAFETY: as in take_cached; the caller has relinquished the whole block.
    let bin = unsafe { &mut (*CACHE.get_with(&irq).0.get()).bins[index] };
    if bin.len == BLOCKS_PER_CLASS {
        return false;
    }
    // SAFETY: the block was allocated with this class's size and alignment.
    // Only freed storage is used for the link; no live Rust object is overwritten.
    unsafe { block.cast::<usize>().write(bin.head) };
    bin.head = block.expose_provenance();
    bin.len += 1;
    true
}

/// Returns the current vCPU's cached blocks to the host.
///
/// Detaches and releases at most 288 blocks with ordinary IRQs masked.
/// The mask prevents a handler's allocation from waiting for remote reclamation
/// while this outer snapshot still excludes local maintenance.
/// No remote vCPU is accessed or waited for, and no guest task is scheduled.
pub(crate) fn reclaim_cached() -> usize {
    if !crate::vcpu::is_up() {
        return 0;
    }
    let _irq = crate::irq::disable_local();
    // SAFETY: this guard pins the owner and excludes ordinary reentry.
    let busy = unsafe { CacheBusy::new() };
    let count = release_bins(detach_bins(&busy));
    drop(busy);
    count
}

/// Detaches the cache while the token excludes every other cache accessor.
fn detach_bins(_busy: &CacheBusy) -> [Bin; NUM_CLASSES] {
    let slot = CACHE.get_on_cpu(CpuId::current_racy());
    // SAFETY: the token was created with ordinary IRQs masked or maintenance
    // active. No host call or scheduling point occurs during this local borrow.
    let cache = unsafe { &mut *slot.0.get() };
    core::mem::replace(&mut cache.bins, [Bin { head: 0, len: 0 }; NUM_CLASSES])
}

/// Returns one exclusively owned snapshot; no cache borrow crosses host calls.
fn release_bins(bins: [Bin; NUM_CLASSES]) -> usize {
    let mut entries = [MaybeUninit::<abi::MemFree>::uninit(); NUM_CLASSES * BLOCKS_PER_CLASS];
    let mut count = 0;
    for (index, bin) in bins.into_iter().enumerate() {
        let bytes = MIN_CLASS << index;
        let mut head = bin.head;
        for _ in 0..bin.len {
            let block = core::ptr::with_exposed_provenance_mut::<usize>(head);
            // SAFETY: the snapshot exclusively owns this class-aligned block
            // and its initialized link. Read the link before returning storage.
            head = unsafe { block.read() };
            entries[count].write(abi::MemFree {
                ptr: block.cast(),
                align: bytes as u64,
            });
            count += 1;
        }
        debug_assert_eq!(head, 0);
    }
    for batch in entries[..count].chunks(abi::MEM_FREE_BATCH_MAX) {
        // SAFETY: the detached snapshot owns distinct blocks with these backing
        // alignments. Every entry in this batch is initialized, and the host
        // reads only this batch. No cache borrow remains. This stack array
        // is immutable and stays at its original address across host migration.
        let released =
            unsafe { (abi::svc().mem_free_batch)(batch.as_ptr().cast(), batch.len() as u64) };
        // A rejected batch may have freed a prefix. Never retry or reuse it;
        // termination lets the host reclaim the remaining tracked allocations.
        assert_eq!(
            released,
            batch.len() as i64,
            "host rejected cache release batch"
        );
    }
    count
}

/// Waits until other initialized vCPUs have released one cache snapshot.
///
/// Services incoming requests between waits so simultaneous allocation failures
/// cannot leave every owner waiting inside a host service. No guest task switch,
/// cache borrow, allocation, or guest lock acquisition occurs in this loop.
/// Returns false if a target exits or the host rejects a request.
fn reclaim_remote() -> bool {
    if !crate::vcpu::is_up() {
        return true;
    }
    // No guest scheduling point occurs in this loop. Host migration does not
    // change the vCPU that owns the caller's cache.
    let current = CpuId::current_racy();
    let mut tickets = [0u64; crate::cpu::MAX_CPUS];
    for cpu in crate::cpu::all_cpus().filter(|cpu| *cpu != current) {
        let id = u32::from(cpu);
        // SAFETY: this is a valid vCPU ID; publishing never waits for its owner.
        let ticket = unsafe { (abi::svc().vcpu_reclaim)(u64::from(id)) };
        if ticket < 0 {
            return false;
        }
        tickets[id as usize] = ticket as u64;
    }
    while tickets.iter().any(|ticket| *ticket != 0) {
        {
            let _irq = crate::irq::disable_local();
            reclaim_if_requested();
        }
        for (id, ticket) in tickets.iter_mut().enumerate() {
            if *ticket == 0 {
                continue;
            }
            // SAFETY: this ticket came from a request to exactly this vCPU.
            match unsafe { (abi::svc().vcpu_reclaim_wait)(id as u64, *ticket) } {
                1 => *ticket = 0,
                0 => (),
                _ => return false,
            }
        }
    }
    true
}

/// Services one coalesced request from an IRQ or the independent entry.
///
/// The caller either keeps virtual interrupts masked or holds reclaim_active.
/// Neither context permits guest scheduling.
/// Only the owner detaches its bins; host frees run after the cache borrow ends.
/// A request arriving during the drain remains set for a later delivery pass.
pub(crate) fn reclaim_if_requested() {
    let rec = crate::vcpu::vrec();
    // SAFETY: this owner is pinned, and a host interrupt only observes busy.
    if unsafe { core::ptr::read_volatile(rec.cache_busy.get()) } != 0 {
        return;
    }
    if rec.reclaim_pending.load(Ordering::Relaxed) == 0 {
        return;
    }
    // SAFETY: callers either hold the ordinary IRQ mask or run with the
    // independent entry active. Neither path permits guest task switching.
    let busy = unsafe { CacheBusy::new() };
    // Exclude a nested maintenance entry before consuming or sampling a ticket.
    // Otherwise it could acknowledge a newer ticket before this pass stores an older one.
    if rec.reclaim_pending.swap(0, Ordering::Acquire) == 0 {
        return;
    }
    // Requests published after this sample retain pending for another pass.
    let ticket = rec.reclaim_requested.load(Ordering::Acquire);
    let reclaimed = release_bins(detach_bins(&busy));
    #[cfg(feature = "cpu-local-test")]
    TEST_RECLAIM_BLOCKS
        .get_on_cpu(CpuId::current_racy())
        .fetch_add(reclaimed, Ordering::Release);
    #[cfg(not(feature = "cpu-local-test"))]
    let _ = reclaimed;
    // Completion means host frees have returned, not merely that bins detached.
    rec.reclaim_completed.store(ticket, Ordering::Release);
    // SAFETY: the snapshot has been freed and this owner remains pinned.
    unsafe { (abi::svc().vcpu_reclaim_notify)() };
    drop(busy);
}

/// Tries host backing before allowing direct reclaim or OOM.
fn alloc_host(size: usize, align: usize) -> *mut u8 {
    // SAFETY: callers pass a valid nonzero layout or its normalized class.
    // The host rejects unsupported sizes; no cache borrow crosses the call.
    let block = unsafe { (abi::svc().mem_alloc_try)(size as u64, align as u64) };
    if block.is_null() {
        retry_after_reclaim(size, align)
    } else {
        block
    }
}

/// Reclaims cached backing, then retries once with normal host policy.
/// The first attempt may fail merely because it cannot do direct reclaim,
/// so the final attempt is needed even when the local cache was empty.
#[cold]
fn retry_after_reclaim(size: usize, align: usize) -> *mut u8 {
    reclaim_cached();
    if !reclaim_remote() {
        return core::ptr::null_mut();
    }
    // SAFETY: these are the same valid layout values as the first attempt.
    // Every requested snapshot has been freed; a repeated failure returns null.
    unsafe { (abi::svc().mem_alloc)(size as u64, align as u64) }
}

// SAFETY: each successful allocation transfers one suitably sized/aligned
// block to the caller. Deallocation either transfers it to an IRQ-protected
// local cache or returns it to its host owner with the same backing alignment.
unsafe impl GlobalAlloc for HostHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if let Some((index, bytes)) = size_class(layout) {
            if crate::vcpu::is_up() {
                let block = take_cached(index);
                if !block.is_null() {
                    return block;
                }
            }
            alloc_host(bytes, bytes)
        } else {
            alloc_host(layout.size(), layout.align())
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if let Some((index, bytes)) = size_class(layout) {
            // SAFETY: the caller relinquishes the live allocation, and alloc
            // used this same normalized class even before CPU-local setup.
            if crate::vcpu::is_up() && unsafe { put_cached(index, ptr) } {
                return;
            }
            // SAFETY: the cache did not take ownership; ptr retains the
            // backing size and alignment used in the original host allocation.
            unsafe { (abi::svc().mem_free)(ptr, bytes as u64, bytes as u64) }
        } else {
            // SAFETY: this layout bypassed caching, and GlobalAlloc's caller
            // supplies the still-live allocation and its matching layout.
            unsafe { (abi::svc().mem_free)(ptr, layout.size() as u64, layout.align() as u64) }
        }
    }
}

#[global_allocator]
static HEAP: HostHeap = HostHeap;

/// How many cycles a 64-byte allocation and its free take together, through
/// both services: measured once by `init`, printed by the kernelet's first
/// lines of log.
static ALLOC_FREE_CYCLES: AtomicU64 = AtomicU64::new(0);

const MEASURE_ROUNDS: u64 = 7;
const MEASURE_N: u64 = 1000;

/// Checks that the heap service works and records its minimum measured
/// allocation/free cost for `report`.
pub(crate) fn init() {
    // SAFETY: the nonzero size and power-of-two alignment are supported.
    let probe = unsafe { (abi::svc().mem_alloc)(64, 8) };
    assert!(!probe.is_null(), "the host heap service is not working");
    // SAFETY: probe is exclusively owned and freed with its original layout.
    unsafe { (abi::svc().mem_free)(probe, 64, 8) };

    // Immediate frees keep the host allocator's caches warm. The minimum
    // includes both service transitions, tracking and backing allocation/free.
    let mut least = u64::MAX;
    for _ in 0..MEASURE_ROUNDS {
        let t0 = time::read_tsc();
        for _ in 0..MEASURE_N {
            // SAFETY: the layout is valid. The host accepts null in mem_free
            // if allocation fails; otherwise this returns our live block.
            unsafe {
                let p = (abi::svc().mem_alloc)(64, 8);
                (abi::svc().mem_free)(p, 64, 8);
            }
        }
        least = least.min(time::read_tsc() - t0);
    }
    ALLOC_FREE_CYCLES.store(least / MEASURE_N, Ordering::Relaxed);
}

/// Logs the measurement `init` made.
pub(crate) fn report() {
    crate::info!(
        "vOSTD: heap: a 64-byte allocation and its free, {} cycles the pair (least of {} rounds of {}, rdtsc)",
        ALLOC_FREE_CYCLES.load(Ordering::Relaxed),
        MEASURE_ROUNDS,
        MEASURE_N
    );
}

/// Exercises size/alignment boundaries, cache overflow, zeroing and realloc.
#[cfg(feature = "cpu-local-test")]
pub fn test_cache_layouts() {
    use alloc::vec::Vec;

    let sizes = [
        1, 15, 16, 17, 31, 32, 33, 63, 65, 129, 257, 513, 1024, 1025, 4097,
    ];
    for size in sizes {
        for align in [1, 8, 64, 256, 1024, 4096] {
            let layout = Layout::from_size_align(size, align).unwrap();
            let mut blocks = Vec::with_capacity(BLOCKS_PER_CLASS + 8);
            // More live objects than a bin can retain also exercises overflow
            // returns to the host, with the normalized backing alignment.
            for id in 0..BLOCKS_PER_CLASS + 8 {
                // SAFETY: the nonzero layout is valid and every successful
                // allocation is uniquely owned until the matching deallocation.
                let ptr = unsafe { HEAP.alloc(layout) };
                assert!(!ptr.is_null());
                assert_eq!(ptr.addr() % align, 0);
                // SAFETY: this uniquely owned allocation covers size bytes.
                unsafe { ptr.write_bytes(id as u8 + 1, size) };
                blocks.push(ptr);
            }
            for (id, ptr) in blocks.into_iter().enumerate() {
                // SAFETY: all bytes were initialized above and are still live.
                let bytes = unsafe { core::slice::from_raw_parts(ptr, size) };
                assert!(bytes.iter().all(|byte| *byte == id as u8 + 1));
                // SAFETY: the read borrow has ended; ptr is still exclusively
                // owned and layout is the original allocation layout.
                unsafe { HEAP.dealloc(ptr, layout) };
            }

            // The default GlobalAlloc zeroing/realloc paths must work with
            // cached blocks whose backing size differs from the caller's layout.
            // SAFETY: layout is valid and nonzero.
            let zero = unsafe { HEAP.alloc_zeroed(layout) };
            assert!(!zero.is_null());
            assert_eq!(zero.addr() % align, 0);
            // SAFETY: alloc_zeroed initialized every requested byte.
            assert!(unsafe { core::slice::from_raw_parts(zero, size) }
                .iter()
                .all(|b| *b == 0));
            // SAFETY: the read borrow ended and zero owns size writable bytes.
            unsafe { zero.write_bytes(0x5a, size) };
            let grown_size = size + 79;
            // SAFETY: zero is live with layout; grown_size is nonzero and
            // fits isize even after rounding to the unchanged alignment.
            let grown = unsafe { HEAP.realloc(zero, layout, grown_size) };
            assert!(!grown.is_null());
            assert_eq!(grown.addr() % align, 0);
            // SAFETY: successful realloc preserves the original size bytes.
            assert!(unsafe { core::slice::from_raw_parts(grown, size) }
                .iter()
                .all(|b| *b == 0x5a));
            let grown_layout = Layout::from_size_align(grown_size, align).unwrap();
            // SAFETY: grown owns this layout; the new size is valid and nonzero.
            let shrunk = unsafe { HEAP.realloc(grown, grown_layout, 1) };
            assert!(!shrunk.is_null());
            assert_eq!(shrunk.addr() % align, 0);
            // SAFETY: the remaining byte is live and preserved by realloc.
            assert_eq!(unsafe { shrunk.read() }, 0x5a);
            // SAFETY: no borrows remain; this matches the successful shrink.
            unsafe { HEAP.dealloc(shrunk, Layout::from_size_align(1, align).unwrap()) };
        }
    }
    // The host rejects sizes beyond INT_MAX before trying to allocate memory.
    let rejected = Layout::from_size_align(isize::MAX as usize, 1).unwrap();
    // SAFETY: this is a valid nonzero Layout, although the host rejects its size.
    assert!(unsafe { HEAP.alloc(rejected) }.is_null());
    test_cache_reclaim();
    crate::early_println!("CPU-LOCAL-HEAP PASS layout zeroed realloc rejected_size");
}

/// Checks reclamation without freeing live objects, including failure recovery.
#[cfg(feature = "cpu-local-test")]
fn test_cache_reclaim() {
    // Prevent test accounting from including cache activity in IRQ handlers.
    // Host calls are permitted with this virtual mask, as in guarded allocation.
    let _irq = crate::irq::disable_local();
    reclaim_cached();
    for permanent_failure in [false, true] {
        let mut live = [core::ptr::null_mut::<u8>(); NUM_CLASSES];
        for (index, live_block) in live.iter_mut().enumerate() {
            let bytes = MIN_CLASS << index;
            let layout = Layout::from_size_align(bytes, bytes).unwrap();
            // SAFETY: layout is valid; the returned block is retained separately
            // from the blocks transferred to the cache below.
            *live_block = unsafe { HEAP.alloc(layout) };
            assert!(!live_block.is_null());
            // SAFETY: the live block owns bytes writable bytes.
            unsafe { live_block.write_bytes(0xa5, bytes) };
            let mut cached = [core::ptr::null_mut(); BLOCKS_PER_CLASS];
            for block in &mut cached {
                // SAFETY: layout is valid and each result is independently owned.
                *block = unsafe { HEAP.alloc(layout) };
                assert!(!block.is_null());
            }
            for block in cached {
                // SAFETY: each allocation is live with this layout and no borrow.
                unsafe { HEAP.dealloc(block, layout) };
            }
        }
        let probe_layout = if permanent_failure {
            // A valid Rust layout, but beyond the host's supported size.
            Layout::from_size_align(isize::MAX as usize, 1).unwrap()
        } else {
            // The fault-injection runner fails exactly this host request once.
            // Uninstrumented runs allocate normally and test explicit draining.
            Layout::from_size_align(1_048_833, 64).unwrap()
        };
        // SAFETY: the probe layout is valid and nonzero.
        let probe = unsafe { HEAP.alloc(probe_layout) };
        let remaining = reclaim_cached();
        if permanent_failure {
            assert!(probe.is_null());
            assert_eq!(remaining, 0, "failed allocation left cached backing");
        } else {
            assert!(!probe.is_null(), "allocation did not recover after reclaim");
            assert!(remaining == 0 || remaining == NUM_CLASSES * BLOCKS_PER_CLASS);
            // SAFETY: this is the successful, uniquely owned probe allocation.
            unsafe { HEAP.dealloc(probe, probe_layout) };
        }
        assert_eq!(reclaim_cached(), 0, "drain must not double-free backing");
        for (index, block) in live.into_iter().enumerate() {
            let bytes = MIN_CLASS << index;
            // SAFETY: live blocks were never freed or transferred to the cache.
            let contents = unsafe { core::slice::from_raw_parts(block, bytes) };
            assert!(contents.iter().all(|byte| *byte == 0xa5));
            // SAFETY: the read borrow ended; this is the original live layout.
            unsafe { HEAP.dealloc(block, Layout::from_size_align(bytes, bytes).unwrap()) };
        }
        assert_eq!(reclaim_cached(), NUM_CLASSES);
    }
    crate::early_println!("CPU-LOCAL-HEAP-RECLAIM PASS live_blocks retry permanent_failure");
}

/// Keeps live objects beside full caches while the caller exercises contention.
#[cfg(feature = "cpu-local-test")]
pub fn test_remote_cache_owner(contend_fn: impl FnOnce()) {
    let irq = crate::irq::disable_local();
    reclaim_cached();
    let cpu = CpuId::current_racy();
    crate::vcpu::vrec()
        .reclaim_pending
        .store(0, Ordering::Relaxed);
    TEST_RECLAIM_BLOCKS
        .get_on_cpu(cpu)
        .store(0, Ordering::Relaxed);
    let mut live = [core::ptr::null_mut::<u8>(); NUM_CLASSES];
    for (index, live_block) in live.iter_mut().enumerate() {
        let bytes = MIN_CLASS << index;
        let layout = Layout::from_size_align(bytes, bytes).unwrap();
        // SAFETY: each nonzero layout is valid and each result is owned here.
        *live_block = unsafe { HEAP.alloc(layout) };
        assert!(!live_block.is_null());
        // SAFETY: the whole live allocation is writable and exclusively owned.
        unsafe { live_block.write_bytes(0x6d, bytes) };
        let mut cached = [core::ptr::null_mut(); BLOCKS_PER_CLASS];
        for block in &mut cached {
            // SAFETY: same valid layout, each returned block is uniquely owned.
            *block = unsafe { HEAP.alloc(layout) };
            assert!(!block.is_null());
        }
        for block in cached {
            // SAFETY: no borrows remain, and layout matches the live allocation.
            unsafe { HEAP.dealloc(block, layout) };
        }
    }
    drop(irq);
    contend_fn();
    assert_eq!(test_remote_reclaimed(cpu), NUM_CLASSES * BLOCKS_PER_CLASS);
    for (index, block) in live.into_iter().enumerate() {
        let bytes = MIN_CLASS << index;
        // SAFETY: these live blocks were never transferred to any cache.
        let contents = unsafe { core::slice::from_raw_parts(block, bytes) };
        assert!(contents.iter().all(|byte| *byte == 0x6d));
        // SAFETY: the read borrow ended; this is the original live layout.
        unsafe { HEAP.dealloc(block, Layout::from_size_align(bytes, bytes).unwrap()) };
    }
}

/// Returns how many blocks a CPU's requested reclaim has actually freed.
#[cfg(feature = "cpu-local-test")]
pub fn test_remote_reclaimed(cpu: CpuId) -> usize {
    TEST_RECLAIM_BLOCKS.get_on_cpu(cpu).load(Ordering::Acquire)
}

/// Exercises notification through a real, permanently rejected host allocation.
#[cfg(feature = "cpu-local-test")]
pub fn test_remote_failure_notification() {
    let layout = Layout::from_size_align(isize::MAX as usize, 1).unwrap();
    // SAFETY: layout is valid, although the host must reject this size.
    assert!(unsafe { HEAP.alloc(layout) }.is_null());
}
