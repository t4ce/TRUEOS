//! VM-owned virtual memory reservations (`reserve`, `commit`, `decommit`,
//! `release`) in dedicated guest PML4 slot 507.
//!
//! Modeled after `thread_stack.rs`:
//! - Both intermediate page tables and committed data chunks come from the
//!   VM's private, already EPT-admitted heap.
//! - Each `commit` requests one contiguous heap chunk first (1 `AllocTag` and
//!   1 heap-lock acquisition per commit, avoiding the ~2x per-page `AllocTag`
//!   alignment overhead) and falls back to 4 KiB chunks only if contiguous
//!   allocation fails.
//! - Table backing is tracked in physical-address order for checked O(log n)
//!   walks, so a guest root never traverses host pages or another VM's memory.
//! - Virtual address ranges are retired monotonically per VM incarnation.
//! - Empty intermediate tables stay VM-owned until offline VM retirement.

use super::*;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

const GUEST_VMEM_BASE: u64 = 0xFFFF_FD80_0000_0000;
const GUEST_VMEM_LIMIT: u64 = 0xFFFF_FE00_0000_0000;
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;
const TABLE_ACCESSED: u64 = 1 << 5;
static VMEM_FAILURES: AtomicUsize = AtomicUsize::new(0);

const _: () = assert!(((GUEST_VMEM_BASE >> 39) & 0x1ff) == 507);

#[inline]
fn same_root(current: u64, owned: u64) -> bool {
    current == owned || (owned != 0 && current & !TABLE_ACCESSED == owned)
}

#[inline]
fn align_up_page(size: usize) -> Option<usize> {
    size.checked_add(PAGE_SIZE_4K - 1)
        .map(|n| n & !(PAGE_SIZE_4K - 1))
}

struct OwnedPage {
    pointer: usize,
    physical: u64,
}

impl OwnedPage {
    fn allocate(vm: u8) -> Result<Self, &'static str> {
        let layout = core::alloc::Layout::from_size_align(PAGE_SIZE_4K, PAGE_SIZE_4K)
            .map_err(|_| "guest vmem page layout")?;
        let pointer = unsafe { crate::allocators::alloc_raw_hv_guest(vm, layout) };
        if pointer.is_null() {
            return Err("guest vmem page allocation");
        }
        let prepared = (|| {
            let physical =
                crate::phys::virt_to_phys_checked(pointer).ok_or("guest vmem page pa")?;
            validate_heap_span(vm, physical, PAGE_SIZE_4K)?;
            unsafe { core::ptr::write_bytes(pointer, 0, PAGE_SIZE_4K) };
            Ok(Self {
                pointer: pointer as usize,
                physical,
            })
        })();
        if prepared.is_err() {
            unsafe { crate::allocators::dealloc_raw(pointer) };
        }
        prepared
    }
}

impl Drop for OwnedPage {
    fn drop(&mut self) {
        unsafe { crate::allocators::dealloc_raw(self.pointer as *mut u8) };
    }
}

struct OwnedChunk {
    pointer: usize,
    physical: u64,
}

impl OwnedChunk {
    fn allocate(vm: u8, len: usize) -> Result<Self, &'static str> {
        let layout = core::alloc::Layout::from_size_align(len, PAGE_SIZE_4K)
            .map_err(|_| "guest vmem chunk layout")?;
        let pointer = unsafe { crate::allocators::alloc_raw_hv_guest(vm, layout) };
        if pointer.is_null() {
            return Err("guest vmem chunk allocation");
        }
        let prepared = (|| {
            let physical =
                crate::phys::virt_to_phys_checked(pointer).ok_or("guest vmem chunk pa")?;
            validate_heap_span(vm, physical, len)?;
            unsafe { core::ptr::write_bytes(pointer, 0, len) };
            Ok(Self {
                pointer: pointer as usize,
                physical,
            })
        })();
        if prepared.is_err() {
            unsafe { crate::allocators::dealloc_raw(pointer) };
        }
        prepared
    }
}

impl Drop for OwnedChunk {
    fn drop(&mut self) {
        unsafe { crate::allocators::dealloc_raw(self.pointer as *mut u8) };
    }
}

struct CommittedChunk {
    va: u64,
    len: usize,
    chunk: OwnedChunk,
    live_pages: usize,
}

#[derive(Copy, Clone)]
struct Reservation {
    base: u64,
    len: usize,
}

struct GuestVmemState {
    generation: u64,
    next_va: u64,
    root_entry: u64,
    table_pages: Vec<OwnedPage>,
    reservations: Vec<Reservation>,
    data_chunks: Vec<CommittedChunk>,
    reserve_ops: u64,
    commit_ops: u64,
    decommit_ops: u64,
    release_ops: u64,
    reserved_bytes: u64,
    committed_pages: u64,
    peak_committed_pages: u64,
}

impl GuestVmemState {
    const fn new() -> Self {
        Self {
            generation: 0,
            next_va: GUEST_VMEM_BASE,
            root_entry: 0,
            table_pages: Vec::new(),
            reservations: Vec::new(),
            data_chunks: Vec::new(),
            reserve_ops: 0,
            commit_ops: 0,
            decommit_ops: 0,
            release_ops: 0,
            reserved_bytes: 0,
            committed_pages: 0,
            peak_committed_pages: 0,
        }
    }

    fn reset_counters(&mut self) {
        self.reserve_ops = 0;
        self.commit_ops = 0;
        self.decommit_ops = 0;
        self.release_ops = 0;
        self.reserved_bytes = 0;
        self.committed_pages = 0;
        self.peak_committed_pages = 0;
    }

    fn for_generation(&mut self, generation: u64) -> Result<(), &'static str> {
        if generation == 0 {
            return Err("guest vmem generation absent");
        }
        if self.generation == 0 {
            self.generation = generation;
            self.next_va = GUEST_VMEM_BASE;
        }
        if self.generation != generation {
            return Err("guest vmem generation mismatch");
        }
        Ok(())
    }

    fn table_page(&self, physical: u64) -> Result<*mut [u64; 512], &'static str> {
        let index = self
            .table_pages
            .binary_search_by_key(&physical, |page| page.physical)
            .map_err(|_| "guest vmem table ownership")?;
        Ok(self.table_pages[index].pointer as *mut [u64; 512])
    }

    fn allocate_table(&mut self, vm: u8) -> Result<u64, &'static str> {
        self.table_pages
            .try_reserve(1)
            .map_err(|_| "guest vmem table registry allocation")?;
        let page = OwnedPage::allocate(vm)?;
        let physical = page.physical;
        let index = self
            .table_pages
            .binary_search_by_key(&physical, |page| page.physical)
            .expect_err("VM allocator returned an already live vmem table page");
        self.table_pages.insert(index, page);
        Ok(physical)
    }

    unsafe fn check_root(&self, root: *mut [u64; 512]) -> Result<(), &'static str> {
        let value = unsafe {
            core::ptr::read_volatile(core::ptr::addr_of!((*root)[pml4_index(GUEST_VMEM_BASE)]))
        };
        if !same_root(value, self.root_entry) {
            return Err("guest vmem root ownership");
        }
        if value != 0 {
            self.table_page(value & ADDRESS)?;
        }
        Ok(())
    }

    fn contains_subrange(&self, va: u64, len: usize) -> bool {
        let Some(end) = va.checked_add(len as u64) else {
            return false;
        };
        self.reservations.iter().any(|r| {
            r.base
                .checked_add(r.len as u64)
                .is_some_and(|r_end| va >= r.base && end <= r_end)
        })
    }
}

static STATES: StaticSlots<GuestVmemState, { crate::allcaps::hv::VM_ID_LIMIT }> =
    StaticSlots::from_slots(
        [const { Mutex::new(GuestVmemState::new()) }; crate::allcaps::hv::VM_ID_LIMIT],
    );

fn validate_heap_span(vm: u8, physical: u64, bytes: usize) -> Result<(), &'static str> {
    let end = physical
        .checked_add(bytes as u64)
        .ok_or("guest vmem backing overflow")?;
    let heap =
        crate::allocators::hv_guest_heap_stats_if_configured(vm).ok_or("guest vmem VM heap")?;
    if physical % PAGE_SIZE_4K as u64 != 0
        || !heap.initialized
        || physical < heap.phys_start as u64
        || end
            > (heap.phys_start as u64)
                .saturating_add(heap.heap_end.saturating_sub(heap.heap_start) as u64)
    {
        return Err("guest vmem ownership geometry");
    }
    Ok(())
}

fn validate_va_size(va: u64, size: usize) -> Result<(u64, usize), &'static str> {
    let aligned = align_up_page(size).ok_or("guest vmem size overflow")?;
    if aligned == 0
        || va % PAGE_SIZE_4K as u64 != 0
        || va < GUEST_VMEM_BASE
        || va.checked_add(aligned as u64).is_none_or(|end| end > GUEST_VMEM_LIMIT)
    {
        return Err("guest vmem range geometry");
    }
    Ok((va, aligned))
}

// Called under `PAGING_LOCK` and this VM's `STATES` lock.
unsafe fn leaf(
    vm: u8,
    root: *mut [u64; 512],
    va: u64,
    state: &mut GuestVmemState,
    create: bool,
) -> Result<Option<*mut u64>, &'static str> {
    let mut table = root;
    for (level, index) in [pml4_index(va), pdpt_index(va), pd_index(va)]
        .into_iter()
        .enumerate()
    {
        let entry = unsafe { core::ptr::addr_of_mut!((*table)[index]) };
        let mut value = unsafe { core::ptr::read_volatile(entry) };
        if value & PT_ENTRY_PRESENT == 0 {
            if value != 0 {
                return Err("guest vmem table flags");
            }
            if !create {
                return Ok(None);
            }
            let pa = state.allocate_table(vm)?;
            value = pa | PT_ENTRY_PRESENT | PT_ENTRY_WRITABLE;
            if level == 0 {
                state.root_entry = value;
            }
            unsafe { core::ptr::write_volatile(entry, value) };
        }
        if value & PT_ENTRY_LARGE_PAGE != 0 {
            return Err("guest vmem large parent");
        }
        if value & !(ADDRESS | PT_ENTRY_PRESENT | PT_ENTRY_WRITABLE | TABLE_ACCESSED) != 0
            || value & (PT_ENTRY_PRESENT | PT_ENTRY_WRITABLE)
                != PT_ENTRY_PRESENT | PT_ENTRY_WRITABLE
        {
            return Err("guest vmem table flags");
        }
        table = state.table_page(value & ADDRESS)?;
    }
    Ok(Some(unsafe {
        core::ptr::addr_of_mut!((*table)[pt_index(va)])
    }))
}

fn log_failure(vm: u8, op: &'static str, reason: &'static str, bytes: usize) {
    let seq = VMEM_FAILURES.fetch_add(1, Ordering::Relaxed);
    if seq < 32 || seq % 64 == 0 {
        crate::log_warn!(target: "blueprint";
            "guest-vmem vm={} op={} reason={} bytes={} failure_seq={}\n",
            vm, op, reason, bytes, seq);
    }
}

/// Reserve a contiguous virtual window in guest PML4 slot 507 without
/// allocating physical frames or modifying page tables.
pub(crate) fn reserve_for_vm(vm: u8, size: usize) -> Result<u64, &'static str> {
    let result = crate::allocators::with_host_alloc_domain_strong(|| {
        let aligned = align_up_page(size).ok_or("guest vmem size overflow")?;
        if aligned == 0 {
            return Err("guest vmem zero reserve");
        }
        let generation = crate::hv::vm_run_generation(vm).ok_or("guest vmem VM")?;
        let mut state = STATES.get(vm as usize).ok_or("guest vmem VM")?.lock();
        state.for_generation(generation)?;
        let end = state
            .next_va
            .checked_add(aligned as u64)
            .filter(|e| *e <= GUEST_VMEM_LIMIT)
            .ok_or("guest vmem arena exhausted")?;
        state
            .reservations
            .try_reserve(1)
            .map_err(|_| "guest vmem reservation registry allocation")?;
        let base = state.next_va;
        state.next_va = end;
        state.reservations.push(Reservation { base, len: aligned });
        state.reserve_ops = state.reserve_ops.saturating_add(1);
        state.reserved_bytes = state.reserved_bytes.saturating_add(aligned as u64);
        Ok(base)
    });
    if let Err(reason) = result {
        log_failure(vm, "reserve", reason, size);
    }
    result
}

/// Back `[va, va + align_up(size))` inside an active reservation with zeroed
/// memory from the VM's private heap. Uses one contiguous heap chunk when
/// possible (avoiding per-page `AllocTag` overhead) and falls back to 4 KiB
/// chunks on fragmentation.
pub(crate) fn commit_for_vm(vm: u8, va: u64, size: usize) -> Result<(), &'static str> {
    if size == 0 {
        return Ok(());
    }
    let result = crate::allocators::with_host_alloc_domain_strong(|| {
        let (va, aligned) = validate_va_size(va, size)?;
        let page_count = aligned / PAGE_SIZE_4K;
        let generation = crate::hv::vm_run_generation(vm).ok_or("guest vmem VM")?;
        let mut leaves = Vec::<*mut u64>::new();
        leaves
            .try_reserve_exact(page_count)
            .map_err(|_| "guest vmem leaf scratch allocation")?;
        let mut new_chunks = Vec::<CommittedChunk>::new();

        crate::pci::mmio::with_page_table_lock(|| {
            let guest = guest_tables_ptr_for_vm(vm)?;
            let root = unsafe { core::ptr::addr_of_mut!((*guest).pml4.0) };
            let mut state = STATES.get(vm as usize).ok_or("guest vmem VM")?.lock();
            state.for_generation(generation)?;
            if !state.contains_subrange(va, aligned) {
                return Err("guest vmem unreserved commit");
            }
            let end_va = va + aligned as u64;
            let insert_idx = state
                .data_chunks
                .partition_point(|c| c.va.saturating_add(c.len as u64) <= va);
            if insert_idx < state.data_chunks.len() && state.data_chunks[insert_idx].va < end_va {
                return Err("guest vmem already committed");
            }
            unsafe {
                state.check_root(root)?;
            }
            // Provision intermediate tables and verify every leaf is absent
            // before allocating or publishing any data chunk.
            for i in 0..page_count {
                let page_va = va + i as u64 * PAGE_SIZE_4K as u64;
                let entry = unsafe { leaf(vm, root, page_va, &mut state, true)? }.unwrap();
                if unsafe { core::ptr::read_volatile(entry) } != 0 {
                    return Err("guest vmem leaf conflict");
                }
                leaves.push(entry);
            }

            // Fast path: one contiguous heap chunk per commit (1 AllocTag).
            if let Ok(chunk) = OwnedChunk::allocate(vm, aligned) {
                state
                    .data_chunks
                    .try_reserve(1)
                    .map_err(|_| "guest vmem chunk registry allocation")?;
                let base_phys = chunk.physical;
                for (i, entry) in leaves.into_iter().enumerate() {
                    let phys = base_phys + i as u64 * PAGE_SIZE_4K as u64;
                    unsafe {
                        core::ptr::write_volatile(
                            entry,
                            phys | PT_ENTRY_PRESENT | PT_ENTRY_WRITABLE | PT_ENTRY_NO_EXECUTE,
                        );
                    }
                }
                new_chunks.push(CommittedChunk {
                    va,
                    len: aligned,
                    chunk,
                    live_pages: page_count,
                });
            } else {
                // Fallback: page-by-page 4 KiB chunks under fragmentation.
                new_chunks
                    .try_reserve_exact(page_count)
                    .map_err(|_| "guest vmem fallback scratch allocation")?;
                state
                    .data_chunks
                    .try_reserve(page_count)
                    .map_err(|_| "guest vmem chunk registry allocation")?;
                for i in 0..page_count {
                    let page_va = va + i as u64 * PAGE_SIZE_4K as u64;
                    let chunk = OwnedChunk::allocate(vm, PAGE_SIZE_4K)?;
                    new_chunks.push(CommittedChunk {
                        va: page_va,
                        len: PAGE_SIZE_4K,
                        chunk,
                        live_pages: 1,
                    });
                }
                for (entry, committed) in leaves.into_iter().zip(new_chunks.iter()) {
                    unsafe {
                        core::ptr::write_volatile(
                            entry,
                            committed.chunk.physical
                                | PT_ENTRY_PRESENT
                                | PT_ENTRY_WRITABLE
                                | PT_ENTRY_NO_EXECUTE,
                        );
                    }
                }
            }

            state.data_chunks.splice(insert_idx..insert_idx, new_chunks);
            state.commit_ops = state.commit_ops.saturating_add(1);
            state.committed_pages = state.committed_pages.saturating_add(page_count as u64);
            if state.committed_pages > state.peak_committed_pages {
                state.peak_committed_pages = state.committed_pages;
            }
            Ok(())
        })
    });
    if let Err(reason) = result {
        log_failure(vm, "commit", reason, size);
    }
    result
}

/// Unmap committed pages in `[va, va + aligned)`, invoke `on_unmapped` before
/// freeing any backing (for VPID invalidation when called from `vmcall`), and
/// return the number of unmapped pages.
fn unmap_range_for_vm(
    vm: u8,
    va: u64,
    aligned: usize,
    require_exact_reservation: bool,
    on_unmapped: impl FnOnce() -> Result<(), &'static str>,
) -> Result<usize, &'static str> {
    let generation = crate::hv::vm_run_generation(vm).ok_or("guest vmem VM")?;
    let (freed_pages, retired) = crate::pci::mmio::with_page_table_lock(|| {
        let guest = guest_tables_ptr_for_vm(vm)?;
        let root = unsafe { core::ptr::addr_of_mut!((*guest).pml4.0) };
        let mut state = STATES.get(vm as usize).ok_or("guest vmem VM")?.lock();
        state.for_generation(generation)?;
        let exact_idx = if require_exact_reservation {
            Some(
                state
                    .reservations
                    .iter()
                    .position(|r| r.base == va && r.len == aligned)
                    .ok_or("guest vmem unknown reservation")?,
            )
        } else {
            if !state.contains_subrange(va, aligned) {
                return Err("guest vmem unreserved decommit");
            }
            None
        };
        unsafe {
            state.check_root(root)?;
        }

        let end_va = va + aligned as u64;
        let lo = state
            .data_chunks
            .partition_point(|c| c.va.saturating_add(c.len as u64) <= va);
        let hi = state.data_chunks.partition_point(|c| c.va < end_va);

        // Verify ownership of every present leaf before clearing anything.
        for idx in lo..hi {
            let (c_va, c_len, c_phys) = {
                let c = &state.data_chunks[idx];
                (c.va, c.len, c.chunk.physical)
            };
            let ov_lo = va.max(c_va);
            let ov_hi = end_va.min(c_va + c_len as u64);
            let mut page_va = ov_lo;
            while page_va < ov_hi {
                let expected = c_phys + (page_va - c_va);
                if let Some(entry) = unsafe { leaf(vm, root, page_va, &mut state, false)? } {
                    let value = unsafe { core::ptr::read_volatile(entry) };
                    if value & PT_ENTRY_PRESENT != 0 && value & ADDRESS != expected {
                        return Err("guest vmem leaf ownership");
                    }
                }
                page_va += PAGE_SIZE_4K as u64;
            }
        }

        // Clear all present leaves in the overlap and track remaining live pages.
        let mut cleared_total = 0usize;
        let mut retired = Vec::<OwnedChunk>::new();
        for idx in (lo..hi).rev() {
            let (c_va, c_len) = {
                let c = &state.data_chunks[idx];
                (c.va, c.len)
            };
            let ov_lo = va.max(c_va);
            let ov_hi = end_va.min(c_va + c_len as u64);
            let mut cleared_here = 0usize;
            let mut page_va = ov_lo;
            while page_va < ov_hi {
                if let Some(entry) = unsafe { leaf(vm, root, page_va, &mut state, false)? } {
                    let value = unsafe { core::ptr::read_volatile(entry) };
                    if value & PT_ENTRY_PRESENT != 0 {
                        unsafe { core::ptr::write_volatile(entry, 0) };
                        cleared_here += 1;
                    }
                }
                page_va += PAGE_SIZE_4K as u64;
            }
            cleared_total += cleared_here;
            let c = &mut state.data_chunks[idx];
            c.live_pages = c.live_pages.saturating_sub(cleared_here);
            if c.live_pages == 0 {
                let removed = state.data_chunks.remove(idx);
                retired.push(removed.chunk);
            }
        }

        if let Some(idx) = exact_idx {
            state.reservations.swap_remove(idx);
            state.release_ops = state.release_ops.saturating_add(1);
        } else {
            state.decommit_ops = state.decommit_ops.saturating_add(1);
        }
        state.committed_pages = state.committed_pages.saturating_sub(cleared_total as u64);
        Ok((cleared_total, retired))
    })?;

    if freed_pages != 0 {
        if let Err(err) = on_unmapped() {
            // Never recycle backing memory if guest TLB/VPID invalidation
            // failed and a stale translation could still reference it.
            core::mem::forget(retired);
            return Err(err);
        }
    }
    drop(retired);
    Ok(freed_pages)
}

/// Decommit committed pages in `[va, va + align_up(size))` inside an active
/// reservation. Absent pages are skipped idempotently.
pub(crate) fn decommit_for_vm(
    vm: u8,
    va: u64,
    size: usize,
    on_unmapped: impl FnOnce() -> Result<(), &'static str>,
) -> Result<usize, &'static str> {
    if size == 0 {
        return Ok(0);
    }
    let result = crate::allocators::with_host_alloc_domain_strong(|| {
        let (va, aligned) = validate_va_size(va, size)?;
        unmap_range_for_vm(vm, va, aligned, false, on_unmapped)
    });
    if let Err(reason) = result {
        log_failure(vm, "decommit", reason, size);
    }
    result
}

/// Release a previously reserved window, unmapping and returning all still
/// committed pages. The VA range stays monotonically retired.
pub(crate) fn release_for_vm(
    vm: u8,
    va: u64,
    size: usize,
    on_unmapped: impl FnOnce() -> Result<(), &'static str>,
) -> Result<usize, &'static str> {
    if va == 0 || size == 0 {
        return Ok(0);
    }
    let result = crate::allocators::with_host_alloc_domain_strong(|| {
        let (va, aligned) = validate_va_size(va, size)?;
        unmap_range_for_vm(vm, va, aligned, true, on_unmapped)
    });
    if let Err(reason) = result {
        log_failure(vm, "release", reason, size);
    }
    result
}

/// Reattach this VM incarnation's retained vmem branch after rebuilding CR3.
pub(super) unsafe fn restore_root_for_vm(
    vm: u8,
    root: *mut [u64; 512],
) -> Result<(), &'static str> {
    crate::pci::mmio::with_page_table_lock(|| {
        let state = STATES.get(vm as usize).ok_or("guest vmem VM")?.lock();
        if state.table_pages.is_empty() {
            return Ok(());
        }
        if crate::hv::vm_run_generation(vm) != Some(state.generation) {
            return Err("guest vmem generation mismatch");
        }
        state.table_page(state.root_entry & ADDRESS)?;
        let entry = unsafe { core::ptr::addr_of_mut!((*root)[pml4_index(GUEST_VMEM_BASE)]) };
        let current = unsafe { core::ptr::read_volatile(entry) };
        if current != 0 && !same_root(current, state.root_entry) {
            return Err("guest vmem root ownership");
        }
        unsafe { core::ptr::write_volatile(entry, state.root_entry) };
        Ok(())
    })
}

/// Release all guest vmem data and table frames before releasing the VM heap.
///
/// # Safety
/// The VM must be offline, admission closed, and all execution owners retired.
pub(crate) unsafe fn release_guest_vmem_for_vm(vm: u8) -> Result<(), &'static str> {
    crate::allocators::with_host_alloc_domain_strong(|| {
        let (summary, retired_data, retired_tables, retired_reservations) =
            crate::pci::mmio::with_page_table_lock(|| {
                let mut state = STATES.get(vm as usize).ok_or("guest vmem VM")?.lock();
                let summary = (
                    state.reserve_ops,
                    state.commit_ops,
                    state.decommit_ops,
                    state.release_ops,
                    state.reserved_bytes,
                    state.peak_committed_pages,
                    state.table_pages.len(),
                );
                if state.table_pages.is_empty()
                    && state.data_chunks.is_empty()
                    && state.reservations.is_empty()
                {
                    state.root_entry = 0;
                    state.generation = 0;
                    state.next_va = GUEST_VMEM_BASE;
                    state.reset_counters();
                    return Ok((summary, Vec::new(), Vec::new(), Vec::new()));
                }
                if !state.table_pages.is_empty() {
                    state.table_page(state.root_entry & ADDRESS)?;
                    let guest = guest_tables_ptr_for_vm(vm)?;
                    let entry = unsafe {
                        core::ptr::addr_of_mut!((*guest).pml4.0[pml4_index(GUEST_VMEM_BASE)])
                    };
                    let current = unsafe { core::ptr::read_volatile(entry) };
                    if current != 0 && !same_root(current, state.root_entry) {
                        return Err("guest vmem root ownership");
                    }
                    unsafe { core::ptr::write_volatile(entry, 0) };
                }
                state.root_entry = 0;
                state.generation = 0;
                state.next_va = GUEST_VMEM_BASE;
                state.reset_counters();
                Ok((
                    summary,
                    core::mem::take(&mut state.data_chunks),
                    core::mem::take(&mut state.table_pages),
                    core::mem::take(&mut state.reservations),
                ))
            })?;
        let (reserve_ops, commit_ops, decommit_ops, release_ops, reserved_bytes, peak_pages, table_pages) =
            summary;
        if reserve_ops > 0 {
            crate::log_info!(
                target: "blueprint";
                "guest-vmem-summary vm={} reserve={} commit={} decommit={} release={} reserved_mib={} peak_committed_mib={} table_pages={}\n",
                vm,
                reserve_ops,
                commit_ops,
                decommit_ops,
                release_ops,
                reserved_bytes / (1024 * 1024),
                (peak_pages * PAGE_SIZE_4K as u64) / (1024 * 1024),
                table_pages
            );
        }
        drop(retired_data);
        drop(retired_tables);
        drop(retired_reservations);
        Ok(())
    })
}
