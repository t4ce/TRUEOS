#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use core::{
    cmp,
    ptr::NonNull,
    sync::atomic::{AtomicU64, Ordering},
};

use spin::Mutex;
use x86_64::{
    PhysAddr, VirtAddr,
    registers::control::Cr3,
    structures::paging::{
        FrameAllocator, OffsetPageTable, Page, PageSize, PageTable, PageTableFlags, PhysFrame,
        Size4KiB, Translate,
        mapper::{MapToError, Mapper},
    },
};

use crate::dma;
use crate::limine;

const DEFAULT_MMIO_WINDOW: usize = 0x10_000;
const PAGE_SIZE: u64 = Size4KiB::SIZE;

// Dedicated virtual address space for MMIO mappings.
//
// Rationale:
// - The TRUEOS loader provides an HHDM direct map that may be backed by huge pages
//   and/or cacheable mappings.
// - Attempting to remap the same HHDM pages as uncached can fail (ParentEntryHugePage)
//   or be ignored (PageAlreadyMapped), leaving devices accessed through cacheable aliases.
// - Cacheable MMIO aliases can manifest as "device timeouts" (stale reads / posted writes).
//
// So we map MMIO into a separate, always-4KiB-mapped region with explicit flags.
const MMIO_VIRT_BASE: u64 = 0xFFFF_FF00_0000_0000;
const MMIO_VIRT_LIMIT: u64 = 0xFFFF_FF80_0000_0000;
pub(crate) const MMIO_PML4_SLOT: usize = ((MMIO_VIRT_BASE >> 39) & 0x1ff) as usize;

static MMIO_NEXT_VIRT: AtomicU64 = AtomicU64::new(MMIO_VIRT_BASE);

static PAGING_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug)]
pub enum MapError {
    NoHhdm,
    NotPhysical,
    InvalidArgs,
    InvalidPointer,
    AddressConflict,
    FrameAllocationFailed,
}

/// Map an address that may be a physical address or an HHDM address.
///
/// This follows the kernel-side contract:
/// 1) Translate the address into a physical address via bootloader handoff metadata.
/// 2) Explicitly map the physical range before dereferencing.
pub fn map_limine_addr_exact(addr: u64, size: usize) -> Result<NonNull<u8>, MapError> {
    if size == 0 {
        return Err(MapError::InvalidArgs);
    }
    let phys = limine::try_as_phys_addr(addr).ok_or(MapError::NotPhysical)?;
    map_mmio_region_exact(phys, size)
}

pub fn map_limine_struct<T>(addr: u64) -> Result<NonNull<T>, MapError> {
    let size = core::mem::size_of::<T>();
    if size == 0 {
        return Err(MapError::InvalidArgs);
    }
    let align = core::mem::align_of::<T>();
    if align != 0 && !(addr as usize).is_multiple_of(align) {
        return Err(MapError::InvalidArgs);
    }
    let mapped = map_limine_addr_exact(addr, size)?;
    NonNull::new(mapped.as_ptr() as *mut T).ok_or(MapError::InvalidPointer)
}

pub fn map_limine_slice<T>(addr: u64, count: usize) -> Result<(NonNull<T>, usize), MapError> {
    if count == 0 {
        return Err(MapError::InvalidArgs);
    }
    let elem_size = core::mem::size_of::<T>();
    if elem_size == 0 {
        return Err(MapError::InvalidArgs);
    }
    let align = core::mem::align_of::<T>();
    if align != 0 && !(addr as usize).is_multiple_of(align) {
        return Err(MapError::InvalidArgs);
    }
    let byte_len = elem_size.checked_mul(count).ok_or(MapError::InvalidArgs)?;
    let mapped = map_limine_addr_exact(addr, byte_len)?;
    let ptr = NonNull::new(mapped.as_ptr() as *mut T).ok_or(MapError::InvalidPointer)?;
    Ok((ptr, count))
}

pub fn map_mmio_region(phys_base: u64, size: usize) -> Result<NonNull<u8>, MapError> {
    map_mmio_region_custom(phys_base, cmp::max(size, DEFAULT_MMIO_WINDOW))
}

/// Map exactly the requested size (no default window expansion).
pub fn map_mmio_region_exact(phys_base: u64, size: usize) -> Result<NonNull<u8>, MapError> {
    map_mmio_region_custom(phys_base, size)
}

/// Map precisely `size` bytes of device MMIO and return a bounded [`crate::mmio::MmioRegion`].
pub(crate) fn map_mmio_window_exact(
    phys_base: u64,
    size: usize,
) -> Result<crate::mmio::MmioRegion, MapError> {
    if size == 0 {
        return Err(MapError::InvalidArgs);
    }
    let base = map_mmio_region_custom(phys_base, size)?;
    // SAFETY: `map_mmio_region_custom` mapped at least `size` uncached bytes
    // starting at `base` in the permanent MMIO virtual arena without wrapping.
    Ok(unsafe { crate::mmio::MmioRegion::from_raw_parts(base, size) })
}

/// Map at least `DEFAULT_MMIO_WINDOW` (or `size` if larger) and return a bounded [`crate::mmio::MmioRegion`].
#[allow(dead_code)]
pub(crate) fn map_mmio_window(
    phys_base: u64,
    size: usize,
) -> Result<crate::mmio::MmioRegion, MapError> {
    let window = cmp::max(size, DEFAULT_MMIO_WINDOW);
    let base = map_mmio_region_custom(phys_base, window)?;
    // SAFETY: `map_mmio_region_custom` mapped at least `window` uncached bytes
    // starting at `base` in the permanent MMIO virtual arena without wrapping.
    Ok(unsafe { crate::mmio::MmioRegion::from_raw_parts(base, window) })
}


/// Map an exclusively reserved stack window, leaving the page immediately
/// below and above it absent. Unlike firmware aliases, no existing mapping
/// may be accepted. Failed mappings roll back every installed leaf page.
///
/// The caller exclusively reserves this window until `unmap_guarded_stack`.
/// After the final reference into the stack expires, unmap it before returning
/// its physical memory. Without remote TLB shootdown, this virtual window must
/// never be reused, since safe shared stack references may populate other
/// CPUs' TLBs.
pub(crate) unsafe fn map_guarded_stack(
    virt_base: u64,
    phys_base: u64,
    size: usize,
) -> Result<NonNull<u8>, MapError> {
    let (low_guard, high_guard) = guarded_stack_geometry(virt_base, phys_base, size)?;
    let hhdm = limine::hhdm_offset().ok_or(MapError::NoHhdm)?;
    let _guard = PAGING_LOCK.lock();
    // SAFETY: `PAGING_LOCK` serializes kernel page-table mutations and `hhdm`
    // is the active bootloader direct-map offset for physical page-table frames.
    let mut mapper = unsafe { active_mapper(VirtAddr::new(hhdm))? };
    for addr in (low_guard..=high_guard).step_by(PAGE_SIZE as usize) {
        if mapper.translate_addr(VirtAddr::new(addr)).is_some() {
            return Err(MapError::AddressConflict);
        }
    }

    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
    let table_flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
    let mut allocator = PageTableAllocator;
    for delta in (0..size).step_by(PAGE_SIZE as usize) {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + delta as u64));
        let frame = PhysFrame::containing_address(PhysAddr::new(phys_base + delta as u64));
        // SAFETY: `page` was verified unmapped above, caller exclusively owns
        // `[phys_base, phys_base + size)`, and `PAGING_LOCK` is held.
        let mapped = unsafe {
            mapper.map_to_with_table_flags(page, frame, flags, table_flags, &mut allocator)
        };
        match mapped {
            Ok(flush) => flush.flush(),
            Err(error) => {
                for previous in (0..delta).step_by(PAGE_SIZE as usize) {
                    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(
                        virt_base + previous as u64,
                    ));
                    let (frame, _, flush) = mapper
                        .unmap(page)
                        .expect("owned stack rollback mapping vanished");
                    assert_eq!(frame.start_address().as_u64(), phys_base + previous as u64);
                    flush.flush();
                }
                return Err(match error {
                    MapToError::FrameAllocationFailed => MapError::FrameAllocationFailed,
                    MapToError::PageAlreadyMapped(_) | MapToError::ParentEntryHugePage => {
                        MapError::AddressConflict
                    }
                });
            }
        }
    }
    NonNull::new(virt_base as *mut u8).ok_or(MapError::InvalidPointer)
}

/// Retire a guarded stack alias on its execution carrier. Verify ownership of
/// every physical leaf before changing anything; invalidate each local TLB
/// entry before the caller releases PMM backing. Other carriers may have read
/// shared stack references, so callers must not reuse the virtual window until
/// they provide remote TLB invalidation. Empty page-table frames are retained.
pub(crate) unsafe fn unmap_guarded_stack(
    virt_base: u64,
    phys_base: u64,
    size: usize,
) -> Result<(), MapError> {
    let (low_guard, high_guard) = guarded_stack_geometry(virt_base, phys_base, size)?;
    let hhdm = limine::hhdm_offset().ok_or(MapError::NoHhdm)?;
    let _guard = PAGING_LOCK.lock();
    // SAFETY: `PAGING_LOCK` serializes kernel page-table mutations and `hhdm`
    // is the active bootloader direct-map offset.
    let mut mapper = unsafe { active_mapper(VirtAddr::new(hhdm))? };
    if mapper.translate_addr(VirtAddr::new(low_guard)).is_some()
        || mapper.translate_addr(VirtAddr::new(high_guard)).is_some()
    {
        return Err(MapError::AddressConflict);
    }
    for delta in (0..size).step_by(PAGE_SIZE as usize) {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + delta as u64));
        let frame = mapper
            .translate_page(page)
            .map_err(|_| MapError::AddressConflict)?;
        if frame.start_address().as_u64() != phys_base + delta as u64 {
            return Err(MapError::AddressConflict);
        }
    }
    for delta in (0..size).step_by(PAGE_SIZE as usize) {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + delta as u64));
        let (_, _, flush) = mapper
            .unmap(page)
            .expect("owned stack mapping vanished during unmap");
        flush.flush();
    }
    Ok(())
}

fn guarded_stack_geometry(
    virt_base: u64,
    phys_base: u64,
    size: usize,
) -> Result<(u64, u64), MapError> {
    if size == 0
        || !size.is_multiple_of(PAGE_SIZE as usize)
        || !virt_base.is_multiple_of(PAGE_SIZE)
        || !phys_base.is_multiple_of(PAGE_SIZE)
    {
        return Err(MapError::InvalidArgs);
    }
    let low = virt_base
        .checked_sub(PAGE_SIZE)
        .ok_or(MapError::InvalidArgs)?;
    let high = virt_base
        .checked_add(size as u64)
        .ok_or(MapError::InvalidArgs)?;
    let last = high
        .checked_add(PAGE_SIZE - 1)
        .ok_or(MapError::InvalidArgs)?;
    if !(low >= 0xFFFF_8000_0000_0000 && last >= low)
        || phys_base
            .checked_add(size as u64)
            .is_none_or(|end| end > (1 << 52))
    {
        return Err(MapError::InvalidArgs);
    }
    Ok((low, high))
}


fn map_mmio_region_custom(phys_base: u64, map_size: usize) -> Result<NonNull<u8>, MapError> {
    let requested = map_size;
    // We still require HHDM to access the active page tables (CR3 walk uses it).
    let _hhdm = limine::hhdm_offset().ok_or(MapError::NoHhdm)?;

    let phys_start = phys_base & !(PAGE_SIZE - 1);
    let offset = (phys_base - phys_start) as usize;
    let span = requested.checked_add(offset).ok_or(MapError::InvalidArgs)? as u64;
    let total = align_up(span, PAGE_SIZE);

    let total = total as usize;

    // Allocate a fresh virtual window for this MMIO mapping.
    let total_u64 = total as u64;
    let virt_start = MMIO_NEXT_VIRT.fetch_add(total_u64, Ordering::AcqRel);
    if virt_start < MMIO_VIRT_BASE || virt_start.saturating_add(total_u64) > MMIO_VIRT_LIMIT {
        return Err(MapError::FrameAllocationFailed);
    }

    let _guard = PAGING_LOCK.lock();
    let phys_offset = VirtAddr::new(_hhdm);
    // SAFETY: `PAGING_LOCK` serializes kernel page-table mutations and `_hhdm`
    // is the active bootloader direct-map offset.
    let mut mapper = unsafe { active_mapper(phys_offset)? };
    let mut allocator = PageTableAllocator;

    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_EXECUTE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::WRITE_THROUGH;
    let table_flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;

    for delta in (0..total).step_by(PAGE_SIZE as usize) {
        let phys_addr = phys_start + delta as u64;
        let virt_addr = virt_start + delta as u64;

        let page: Page<Size4KiB> = Page::containing_address(VirtAddr::new(virt_addr));
        let frame = PhysFrame::containing_address(PhysAddr::new(phys_addr));

        // SAFETY: `virt_start..virt_start + total` was freshly carved from
        // `MMIO_NEXT_VIRT` inside `[MMIO_VIRT_BASE, MMIO_VIRT_LIMIT)`, and
        // `frame` maps device MMIO with `NO_CACHE | WRITE_THROUGH | NO_EXECUTE`.
        unsafe {
            match mapper.map_to_with_table_flags(page, frame, flags, table_flags, &mut allocator) {
                Ok(flush) => flush.flush(),
                Err(MapToError::PageAlreadyMapped(_)) => {}
                Err(MapToError::ParentEntryHugePage) => {}
                Err(MapToError::FrameAllocationFailed) => {
                    return Err(MapError::FrameAllocationFailed);
                }
            }
        }
    }

    let virt_ptr = (virt_start + offset as u64) as *mut u8;
    NonNull::new(virt_ptr).ok_or(MapError::InvalidPointer)
}

/// Serialize a private copy of the active kernel page-table branches with
/// mappings published by the MMIO and guarded-stack helpers.
pub(crate) fn with_page_table_lock<T>(f: impl FnOnce() -> T) -> T {
    let _guard = PAGING_LOCK.lock();
    f()
}

fn align_up(value: u64, align: u64) -> u64 {
    if align == 0 {
        return value;
    }
    value.div_ceil(align) * align
}

pub(crate) unsafe fn active_mapper(offset: VirtAddr) -> Result<OffsetPageTable<'static>, MapError> {
    let (frame, _) = Cr3::read();
    let phys = frame.start_address().as_u64();
    let table_ptr = (phys + offset.as_u64()) as *mut PageTable;
    if table_ptr.is_null() {
        return Err(MapError::InvalidPointer);
    }
    // SAFETY: Caller guarantees `offset` is the active HHDM direct-map base and
    // serializes mutable page-table access (e.g. via `PAGING_LOCK`).
    Ok(unsafe { OffsetPageTable::from_phys_offset(&mut *table_ptr, offset) })
}

struct PageTableAllocator;

// SAFETY: `dma::alloc(4096, 4096)` returns a fresh, unused 4 KiB-aligned
// physical frame whose HHDM pointer `virt` is zeroed before returning.
unsafe impl FrameAllocator<Size4KiB> for PageTableAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame<Size4KiB>> {
        const SIZE: usize = Size4KiB::SIZE as usize;
        let (phys, virt) = dma::alloc(SIZE, SIZE)?;
        // SAFETY: `dma::alloc` guarantees `virt` points to `SIZE` writable bytes.
        unsafe {
            core::ptr::write_bytes(virt, 0, SIZE);
        }
        Some(PhysFrame::containing_address(PhysAddr::new(phys)))
    }
}
