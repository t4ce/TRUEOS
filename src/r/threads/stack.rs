//! Dedicated, NX stack mappings with an absent page at each boundary.
//!
//! The virtual alias is first accessed on its eventual execution carrier, and
//! its owner retires it after returning to the parent stack. Forced abandonment
//! also waits for the VM's collective guest-execution barrier. Safe Rust may
//! share references into a stack with other carriers. Until TRUEOS provides
//! synchronous remote TLB invalidation, retired virtual aliases are never
//! reused: no remote stale translation can become a later thread's stack.
//! Physical backing is reclaimed and cleared through HHDM before use. VM
//! threads use their private heap and publish the guarded alias to that VM;
//! host-only threads use dedicated PMM backing.
//! The 512 GiB virtual arena admits 261,123 default 2 MiB stacks per boot
//! (including both guards); exhausting it rejects further allocation. Empty
//! page tables are retained, bounded by the arena's 1 GiB of leaf table frames
//! plus intermediate tables and allocator bookkeeping.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use core::ptr::NonNull;

const PAGE_BYTES: usize = 4096;
const MIN_STACK_BYTES: usize = 64 * 1024;
pub(super) const MAX_STACK_BYTES: usize = 64 * 1024 * 1024;

fn usable_bytes(bytes: usize) -> Option<usize> {
    let bytes = bytes.max(MIN_STACK_BYTES);
    if bytes > MAX_STACK_BYTES {
        return None;
    }
    bytes
        .checked_add(PAGE_BYTES - 1)
        .map(|n| n & !(PAGE_BYTES - 1))
}

pub(super) struct Stack {
    backing: backing::Mapping,
    len: usize,
}

// SAFETY: The scheduler may move an untouched stack to its designated carrier;
// `Mapping::ptr` enforces that once activated, a stack's execution carrier never migrates.
unsafe impl Send for Stack {}

impl Stack {
    #[cfg(target_os = "linux")]
    pub(super) fn new(bytes: usize) -> Option<Self> {
        let len = usable_bytes(bytes)?;
        Some(Self { backing: backing::Mapping::new(len)?, len })
    }

    pub(super) fn new_for_vm(bytes: usize, vm_id: Option<u8>) -> Option<Self> {
        #[cfg(target_os = "linux")]
        { let _ = vm_id; Self::new(bytes) }
        #[cfg(not(target_os = "linux"))]
        {
            let len = usable_bytes(bytes)?;
            Some(Self { backing: backing::Mapping::new_for_vm(len, vm_id)?, len })
        }
    }

    /// The first call activates the alias on its permanent carrier. Call only
    /// from that carrier's first task poll, never from the submitting CPU.
    pub(super) fn ptr(&self) -> NonNull<u8> {
        self.backing.ptr()
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }
}

#[cfg(not(target_os = "linux"))]
mod backing {
    use super::*;
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    const VIRTUAL_BASE: u64 = 0xFFFF_FE00_0000_0000;
    const VIRTUAL_LIMIT: u64 = 0xFFFF_FE80_0000_0000;
    const NO_CARRIER: usize = usize::MAX;
    static NEXT_VIRTUAL: AtomicU64 = AtomicU64::new(VIRTUAL_BASE);

    enum BackingKind {
        HostVmem(Option<crate::vmem::VmemReservation>),
        VmStack {
            phys: u64,
            vm_id: u8,
            heap_backing: NonNull<u8>,
        },
    }

    pub(super) struct Mapping {
        ptr: NonNull<u8>,
        len: usize,
        carrier: AtomicUsize,
        kind: BackingKind,
    }

    impl Mapping {
        pub(super) fn new_for_vm(len: usize, vm_id: Option<u8>) -> Option<Self> {
            let Some(vm) = vm_id else {
                // Host-only guarded stack: reserve interior + 2 absent guard
                // pages and commit only the interior via kernel `vmem`.
                let total = len.checked_add(2 * PAGE_BYTES)?;
                let reservation = crate::vmem::reserve(total).ok()?;
                let ptr = match crate::vmem::commit(&reservation, PAGE_BYTES, len) {
                    Ok(ptr) => ptr,
                    Err(_) => {
                        let _ = crate::vmem::release(reservation);
                        return None;
                    }
                };
                return Some(Self {
                    ptr,
                    len,
                    carrier: AtomicUsize::new(NO_CARRIER),
                    kind: BackingKind::HostVmem(Some(reservation)),
                });
            };

            // The Hull's EPT already admits its private heap. Host PMM stack
            // pages are not guest memory and cannot back shared stack pointers.
            let layout = core::alloc::Layout::from_size_align(len, PAGE_BYTES).ok()?;
            // SAFETY: `layout` has non-zero page-aligned size `len` (`>= 64 KiB`).
            let pointer = NonNull::new(unsafe { crate::allocators::alloc_raw_hv_guest(vm, layout) })?;
            let Some(phys) = crate::phys::virt_to_phys_checked(pointer.as_ptr()) else {
                // SAFETY: `pointer` was just allocated by `alloc_raw_hv_guest` and has no aliases.
                unsafe { crate::allocators::dealloc_raw(pointer.as_ptr()) };
                return None;
            };
            let virt = pointer.as_ptr() as usize;
            let total = (len + 2 * PAGE_BYTES) as u64;
            let reserved = NEXT_VIRTUAL.try_update(Ordering::AcqRel, Ordering::Acquire, |next| {
                next.checked_add(total).filter(|end| *end <= VIRTUAL_LIMIT)
            });
            let base = match reserved {
                Ok(base) => base + PAGE_BYTES as u64,
                Err(_) => {
                    // SAFETY: `pointer` is owned here and no alias was mapped.
                    unsafe { crate::allocators::dealloc_raw(pointer.as_ptr()) };
                    return None;
                }
            };
            // HHDM initialization does not touch the execution-owned alias.
            // SAFETY: `virt` points to `len` writable bytes allocated by `alloc_raw_hv_guest`.
            unsafe { core::ptr::write_bytes(virt as *mut u8, 0, len) };
            // SAFETY: `base` sits inside a freshly carved `[base - 4K, base + len + 4K)`
            // window from `NEXT_VIRTUAL`, and `[phys, phys + len)` is exclusively owned.
            match unsafe { crate::pci::mmio::map_guarded_stack(base, phys, len) } {
                Ok(ptr) => {
                    if crate::hv::memory::map_thread_stack(vm, base, phys, len).is_err() {
                        // SAFETY: Rolls back the host guarded alias just mapped above on this CPU.
                        unsafe { crate::pci::mmio::unmap_guarded_stack(base, phys, len) }
                            .expect("rejected guest stack host alias rollback");
                        // SAFETY: Both aliases are absent; `pointer` is uniquely owned.
                        unsafe { crate::allocators::dealloc_raw(pointer.as_ptr()) };
                        return None;
                    }
                    Some(Self {
                        ptr,
                        len,
                        carrier: AtomicUsize::new(NO_CARRIER),
                        kind: BackingKind::VmStack {
                            phys,
                            vm_id: vm,
                            heap_backing: pointer,
                        },
                    })
                }
                Err(_) => {
                    // SAFETY: `map_guarded_stack` rolled back all leaf entries on error.
                    unsafe { crate::allocators::dealloc_raw(pointer.as_ptr()) };
                    None
                }
            }
        }

        pub(super) fn ptr(&self) -> NonNull<u8> {
            let current = crate::percpu::current_slot();
            let previous = self.carrier.compare_exchange(
                NO_CARRIER,
                current,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            assert!(
                previous.is_ok() || previous == Err(current),
                "activated stack migrated between carriers"
            );
            self.ptr
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            let carrier = self.carrier.load(Ordering::Acquire);
            assert!(
                carrier == NO_CARRIER || carrier == crate::percpu::current_slot(),
                "stack retired on a different carrier"
            );
            // Verification failures retain PMM backing: never
            // recycle pages while a live alias could still address them.
            match &mut self.kind {
                BackingKind::HostVmem(reservation) => {
                    if let Some(reservation) = reservation.take() {
                        crate::vmem::release(reservation)
                            .expect("failed to retire host vmem stack");
                    }
                }
                BackingKind::VmStack {
                    phys,
                    vm_id,
                    heap_backing,
                } => {
                    // SAFETY: Retired on the owning carrier (verified above)
                    // after all execution on this guarded stack has finished.
                    unsafe {
                        crate::pci::mmio::unmap_guarded_stack(
                            self.ptr.as_ptr() as u64,
                            *phys,
                            self.len,
                        )
                    }
                    .expect("failed to retire owned guarded stack");
                    crate::hv::memory::unmap_thread_stack(
                        *vm_id,
                        self.ptr.as_ptr() as u64,
                        *phys,
                        self.len,
                    )
                    .expect("retired guest stack alias ownership");
                    // SAFETY: Host and guest stack aliases were both unmapped above.
                    unsafe { crate::allocators::dealloc_raw(heap_backing.as_ptr()) };
                }
            }
        }
    }
}

// Real page guards for the standalone Linux context-switch/stack tests. Linux
// performs the required TLB invalidation when mmap/mprotect/munmap change maps.
#[cfg(target_os = "linux")]
mod backing {
    use super::*;
    use core::ffi::{c_int, c_void};

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }

    pub(super) struct Mapping {
        reservation: NonNull<u8>,
        total: usize,
    }

    impl Mapping {
        pub(super) fn new(len: usize) -> Option<Self> {
            let total = len.checked_add(2 * PAGE_BYTES)?;
            // SAFETY: Anonymous `MAP_PRIVATE | MAP_ANONYMOUS` reservation with `PROT_NONE`.
            let raw = unsafe { mmap(core::ptr::null_mut(), total, 0, 2 | 0x20, -1, 0) };
            if raw as usize == usize::MAX {
                return None;
            }
            let reservation = NonNull::new(raw.cast::<u8>())?;
            let mapping = Self { reservation, total };
            // SAFETY: `total == len + 2 * PAGE_BYTES`, so `add(PAGE_BYTES)` is in bounds.
            let usable = unsafe { reservation.as_ptr().add(PAGE_BYTES) };
            // SAFETY: `[usable, usable + len)` is page-aligned within `reservation`.
            if unsafe { mprotect(usable.cast(), len, 1 | 2) } != 0 {
                return None;
            }
            Some(mapping)
        }

        pub(super) fn ptr(&self) -> NonNull<u8> {
            // SAFETY: `self.reservation` is non-null and spans at least `3 * PAGE_BYTES`.
            unsafe { NonNull::new_unchecked(self.reservation.as_ptr().add(PAGE_BYTES)) }
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: `self.reservation` and `self.total` came from `mmap` in `Mapping::new`.
            assert_eq!(unsafe { munmap(self.reservation.as_ptr().cast(), self.total) }, 0);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    unsafe extern "C" {
        fn fork() -> i32;
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        fn _exit(status: i32) -> !;
    }

    #[test]
    fn size_rounding_and_limits() {
        assert_eq!(usable_bytes(0), Some(MIN_STACK_BYTES));
        assert_eq!(usable_bytes(MIN_STACK_BYTES + 1), Some(MIN_STACK_BYTES + PAGE_BYTES));
        assert_eq!(usable_bytes(MAX_STACK_BYTES), Some(MAX_STACK_BYTES));
        assert_eq!(usable_bytes(MAX_STACK_BYTES + 1), None);
        assert_eq!(usable_bytes(usize::MAX), None);
    }

    #[test]
    fn usable_pages_are_zeroed_and_writable() {
        let stack = Stack::new(80 * 1024 + 1).unwrap();
        // SAFETY: `[stack.ptr(), stack.ptr() + stack.len())` is uniquely owned and `PROT_READ | PROT_WRITE`.
        let bytes = unsafe { core::slice::from_raw_parts_mut(stack.ptr().as_ptr(), stack.len()) };
        assert!(bytes.iter().all(|byte| *byte == 0));
        bytes[0] = 17;
        bytes[bytes.len() - 1] = 23;
        assert_eq!(bytes[0], 17);
        assert_eq!(bytes[bytes.len() - 1], 23);
    }

    fn assert_guard_fault(address: *mut u8) {
        // SAFETY: Single-threaded child probes one guard byte and immediately calls `_exit`.
        let child = unsafe { fork() };
        assert!(child >= 0);
        if child == 0 {
            // SAFETY: Intentionally faults on the `PROT_NONE` guard page inside the isolated child process.
            unsafe {
                address.write_volatile(1);
                _exit(0);
            }
        }
        let mut status = 0;
        // SAFETY: `status` is a valid local `i32` waiting on `child`.
        assert_eq!(unsafe { waitpid(child, &mut status, 0) }, child);
        assert_eq!(status & 0x7f, 11, "guard access did not raise SIGSEGV");
    }

    #[test]
    fn both_boundaries_fault_before_touching_other_memory() {
        let stack = Stack::new(MIN_STACK_BYTES).unwrap();
        // SAFETY: One byte below `stack.ptr()` lies inside the lower `PROT_NONE` guard page of `Mapping`.
        assert_guard_fault(unsafe { stack.ptr().as_ptr().sub(1) });
        // SAFETY: `stack.ptr() + stack.len()` is the first byte of the upper `PROT_NONE` guard page.
        assert_guard_fault(unsafe { stack.ptr().as_ptr().add(stack.len()) });
    }
}
