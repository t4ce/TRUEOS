use core::{
    ffi::c_void,
    mem::{offset_of, size_of},
    ptr, slice,
};

use r_efi::{
    base::{Guid, Handle, Status},
    system::{BootFreePool, SystemTable, TableHeader},
};

use crate::gna_boot::RootBridgeIo;

const PAGE_SHIFT: usize = 12;
const PAGE_SIZE: u64 = 1 << PAGE_SHIFT;
// GNABAH implements bits 38:32 of the address.
const GNA_ADDRESS_LIMIT: u64 = 1 << 39;
// Keep away from TRUEOS's fallback PCI hot-plug allocation window.
const HOTPLUG_START: u64 = 0xc000_0000;
const HOTPLUG_END: u64 = 0xe000_0000;

const ACPI_QWORD: u8 = 0x8a;
const ACPI_QWORD_LEN: usize = 46;
const ACPI_END: u8 = 0x79;
const MAX_ROOT_DESCRIPTORS: usize = 32;
const MAX_GCD_DESCRIPTORS: usize = 4096;
const MAX_CONFIGURATION_TABLES: usize = 1024;

// PI Specification, DXE Services Table and Global Coherency Domain Services.
const DXE_GUID: Guid = Guid::from_fields(
    0x05ad_34ba,
    0x6f02,
    0x4214,
    0x95,
    0x2e,
    &[0x4d, 0xa0, 0x39, 0x8e, 0x2b, 0xb9],
);
const DXE_SIGNATURE: u64 = u64::from_le_bytes(*b"DXE_SERV");
const GCD_ALLOCATE_ADDRESS: u32 = 2;
const GCD_MMIO: u32 = 3;

type AllocateMemorySpace =
    unsafe extern "efiapi" fn(u32, u32, usize, u64, *mut u64, Handle, Handle) -> Status;
type FreeMemorySpace = unsafe extern "efiapi" fn(u64, u64) -> Status;
type GetMemorySpaceMap = unsafe extern "efiapi" fn(*mut usize, *mut *mut GcdDescriptor) -> Status;

#[repr(C)]
struct DxeServices {
    header: TableHeader,
    add_memory_space: *const c_void,
    allocate_memory_space: Option<AllocateMemorySpace>,
    free_memory_space: Option<FreeMemorySpace>,
    remove_memory_space: *const c_void,
    get_memory_space_descriptor: *const c_void,
    set_memory_space_attributes: *const c_void,
    get_memory_space_map: Option<GetMemorySpaceMap>,
}

#[repr(C)]
struct GcdDescriptor {
    base: u64,
    length: u64,
    capabilities: u64,
    attributes: u64,
    kind: u32,
    image: Handle,
    device: Handle,
}

const _: () = {
    assert!(offset_of!(DxeServices, allocate_memory_space) == 32);
    assert!(offset_of!(DxeServices, free_memory_space) == 40);
    assert!(offset_of!(DxeServices, get_memory_space_map) == 72);
    assert!(offset_of!(GcdDescriptor, image) == 40);
    assert!(offset_of!(GcdDescriptor, device) == 48);
    assert!(size_of::<GcdDescriptor>() == 56);
};

#[must_use]
pub(super) struct Page {
    pub(super) base: u64,
    free: FreeMemorySpace,
}

impl Page {
    // Call before ExitBootServices and after taking the device off this address.
    pub(super) unsafe fn release(self) {
        let _ = unsafe { (self.free)(self.base, PAGE_SIZE) };
    }
}

#[derive(Clone, Copy)]
struct Range {
    start: u64,
    end: u64,
}

impl Range {
    fn highest_page(self) -> Option<u64> {
        let mut page = self.end.checked_sub(PAGE_SIZE)? & !(PAGE_SIZE - 1);
        if (HOTPLUG_START..HOTPLUG_END).contains(&page) {
            page = HOTPLUG_START - PAGE_SIZE;
        }
        self.contains_page(page).then_some(page)
    }

    fn contains_page(self, base: u64) -> bool {
        base >= self.start
            && base != 0
            && base & (PAGE_SIZE - 1) == 0
            && !(HOTPLUG_START..HOTPLUG_END).contains(&base)
            && base
                .checked_add(PAGE_SIZE)
                .is_some_and(|end| end <= self.end)
    }
}

struct RootResources {
    has_bus_zero: bool,
    mmio: [Range; MAX_ROOT_DESCRIPTORS],
    mmio_count: usize,
}

unsafe fn root_resources(root: *mut RootBridgeIo) -> Result<RootResources, &'static str> {
    if root.is_null() || unsafe { (*root).segment_number } != 0 {
        return Err("PCI root bridge is outside segment zero");
    }
    let mut buffer: *mut c_void = ptr::null_mut();
    if unsafe { ((*root).configuration)(root, &mut buffer) } != Status::SUCCESS || buffer.is_null()
    {
        return Err("PCI root bridge configuration is unavailable");
    }

    // The UEFI protocol owns this terminated stream and does not report its byte
    // length. Read only the fixed formats it guarantees, with a descriptor cap.
    let mut cursor = buffer.cast::<u8>().cast_const();
    let mut resources = RootResources {
        has_bus_zero: false,
        mmio: [Range { start: 0, end: 0 }; MAX_ROOT_DESCRIPTORS],
        mmio_count: 0,
    };
    let mut checksum = 0_u8;
    for index in 0..=MAX_ROOT_DESCRIPTORS {
        let tag = unsafe { cursor.read() };
        if tag == ACPI_END {
            let end_checksum = unsafe { cursor.add(1).read() };
            if end_checksum != 0 && checksum.wrapping_add(tag).wrapping_add(end_checksum) != 0 {
                return Err("invalid PCI root bridge resource checksum");
            }
            return Ok(resources);
        }
        if index == MAX_ROOT_DESCRIPTORS || tag != ACPI_QWORD {
            return Err("invalid PCI root bridge resource descriptor");
        }
        let length = u16::from_le_bytes(unsafe { cursor.add(1).cast::<[u8; 2]>().read() });
        if usize::from(length) != ACPI_QWORD_LEN - 3 {
            return Err("invalid PCI root bridge resource descriptor length");
        }
        let bytes = unsafe { cursor.cast::<[u8; ACPI_QWORD_LEN]>().read() };
        checksum = bytes
            .iter()
            .fold(checksum, |sum, byte| sum.wrapping_add(*byte));
        cursor = unsafe { cursor.add(ACPI_QWORD_LEN) };

        let granularity = u64::from_le_bytes(bytes[6..14].try_into().unwrap());
        let start = u64::from_le_bytes(bytes[14..22].try_into().unwrap());
        let maximum = u64::from_le_bytes(bytes[22..30].try_into().unwrap());
        let translation = u64::from_le_bytes(bytes[30..38].try_into().unwrap());
        let length = u64::from_le_bytes(bytes[38..46].try_into().unwrap());
        if !matches!(bytes[3], 0..=2)
            || length == 0
            || start.checked_add(length - 1) != Some(maximum)
        {
            return Err("invalid PCI root bridge resource range");
        }

        // Only memory producers, uncacheable native memory ranges, and identity
        // translation qualify. The low type-specific bit is the ACPI RW flag.
        match bytes[3] {
            0 if bytes[4] & 1 == 0 && bytes[5] & !1 == 0 && translation == 0 => {
                let limit = match granularity {
                    32 => 1 << 32,
                    64 => GNA_ADDRESS_LIMIT,
                    _ => return Err("invalid PCI root bridge memory width"),
                };
                let end = maximum.saturating_add(1).min(limit);
                if start < end {
                    resources.mmio[resources.mmio_count] = Range { start, end };
                    resources.mmio_count += 1;
                }
            }
            2 if start == 0 && maximum <= u8::MAX.into() && translation == 0 => {
                resources.has_bus_zero = true;
            }
            _ => {}
        }
    }
    Err("PCI root bridge resource list is unterminated")
}

unsafe fn dxe_services(
    st: *mut SystemTable,
) -> Result<(*const DxeServices, BootFreePool), &'static str> {
    let st = unsafe { st.as_ref() }.ok_or("EFI system table is unavailable")?;
    let boot = unsafe { st.boot_services.as_ref() }.ok_or("EFI boot services are unavailable")?;
    if st.number_of_table_entries > MAX_CONFIGURATION_TABLES
        || st.configuration_table.is_null()
        || !st.configuration_table.is_aligned()
    {
        return Err("invalid EFI configuration table");
    }
    let entries =
        unsafe { slice::from_raw_parts(st.configuration_table, st.number_of_table_entries) };
    let services = entries
        .iter()
        .find(|entry| entry.vendor_guid == DXE_GUID)
        .map(|entry| entry.vendor_table.cast::<DxeServices>().cast_const())
        .ok_or("EFI DXE services are unavailable")?;
    if services.is_null() || !services.is_aligned() {
        return Err("invalid EFI DXE services table");
    }
    let header = unsafe { services.cast::<TableHeader>().read() };
    if header.signature != DXE_SIGNATURE || (header.header_size as usize) < size_of::<DxeServices>()
    {
        return Err("invalid EFI DXE services table header");
    }
    Ok((services, boot.free_pool))
}

fn select_page(map: &[GcdDescriptor], apertures: &[Range], existing: Option<u64>) -> Option<u64> {
    let mut candidate = None;
    for descriptor in map {
        if descriptor.kind != GCD_MMIO
            || !descriptor.image.is_null()
            || !descriptor.device.is_null()
        {
            continue;
        }
        let Some(end) = descriptor.base.checked_add(descriptor.length) else {
            continue;
        };
        for aperture in apertures {
            let range = Range {
                start: descriptor.base.max(aperture.start),
                end: end.min(aperture.end),
            };
            let page = match existing {
                Some(address) => range.contains_page(address).then_some(address),
                None => range.highest_page(),
            };
            candidate = candidate.max(page);
        }
    }
    candidate
}

pub(super) unsafe fn reserve_page(
    st: *mut SystemTable,
    root: *mut RootBridgeIo,
    root_handle: Handle,
    image: Handle,
    existing: Option<u64>,
) -> Result<Page, &'static str> {
    if root_handle.is_null() || image.is_null() {
        return Err("EFI GCD allocation requires root bridge and image handles");
    }
    let resources = unsafe { root_resources(root)? };
    if !resources.has_bus_zero || resources.mmio_count == 0 {
        return Err("no compatible segment-zero root bridge MMIO aperture");
    }
    let (services, free_pool) = unsafe { dxe_services(st)? };
    let get_map =
        unsafe { (*services).get_memory_space_map }.ok_or("EFI GCD map service is unavailable")?;
    let allocate = unsafe { (*services).allocate_memory_space }
        .ok_or("EFI GCD allocation service is unavailable")?;
    let free =
        unsafe { (*services).free_memory_space }.ok_or("EFI GCD free service is unavailable")?;

    let mut count = 0;
    let mut map: *mut GcdDescriptor = ptr::null_mut();
    if unsafe { get_map(&mut count, &mut map) } != Status::SUCCESS || map.is_null() {
        return Err("EFI GCD memory map is unavailable");
    }
    let candidate = if (1..=MAX_GCD_DESCRIPTORS).contains(&count) && map.is_aligned() {
        let descriptors = unsafe { slice::from_raw_parts(map, count) };
        Ok(select_page(
            descriptors,
            &resources.mmio[..resources.mmio_count],
            existing,
        ))
    } else {
        Err("invalid EFI GCD memory map")
    };
    if free_pool(map.cast()) != Status::SUCCESS {
        return Err("EFI GCD memory map buffer could not be freed");
    }
    let candidate = candidate?.ok_or("no free GCD MMIO page in the PCI root bridge aperture")?;
    let mut base = candidate;
    let status = unsafe {
        allocate(
            GCD_ALLOCATE_ADDRESS,
            GCD_MMIO,
            PAGE_SHIFT,
            PAGE_SIZE,
            &mut base,
            image,
            root_handle,
        )
    };
    if status != Status::SUCCESS || base != candidate {
        return Err("EFI GCD rejected the exact MMIO page reservation");
    }
    Ok(Page { base, free })
}
