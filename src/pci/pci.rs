use core::arch::asm;
use x86_64::instructions::interrupts;

use heapless::Vec;
use spin::{Mutex, Once};

// PCI config access direction:
// - Legacy CF8/CFC is a single global address+data window, so accesses must be serialized.
// - Keep that serialization coarse for now so sub-dword read-modify-write helpers stay correct.
// - On x86_64 we also mask local CPU interrupts while holding the legacy lock to avoid
//   deadlocking against an interrupt handler re-entering CF8/CFC on the same core.
// - Future cleanup: preserve this conservative legacy fallback, but let ECAM-backed config
//   accesses stay parallel so independent PCI probe / hotplug / driver bring-up can fan out
//   without reintroducing CF8/CFC races.

const CFG_ADDR: u16 = 0xCF8;
const CFG_DATA: u16 = 0xCFC;
const CFG_ENABLE: u32 = 0x8000_0000;

const MAX_PCI_DEVICES: usize = 256;
const MAX_PCI_CLAIMS: usize = 64;

const PCI_COMMAND_IO_SPACE: u16 = 1 << 0;
const PCI_COMMAND_MEM_SPACE: u16 = 1 << 1;
const PCI_COMMAND_BUS_MASTER: u16 = 1 << 2;
const PCI_COMMAND_INTX_DISABLE: u16 = 1 << 10;
const PCI_STATUS_CAP_LIST: u16 = 1 << 4;

const PCI_CAP_PTR: u16 = 0x34;
const PCI_CAP_ID_MSI: u8 = 0x05;
const PCI_CAP_ID_PCI_EXPRESS: u8 = 0x10;
const PCI_CAP_ID_MSIX: u8 = 0x11;
const PCI_MSI_CONTROL: u16 = 0x02;
const PCI_MSI_ADDRESS_LO: u16 = 0x04;
const PCI_MSI_ADDRESS_HI: u16 = 0x08;
const PCI_MSI_DATA_32: u16 = 0x08;
const PCI_MSI_DATA_64: u16 = 0x0C;
const PCI_MSI_ENABLE: u16 = 1 << 0;
const PCI_MSI_MULTIPLE_MESSAGE_ENABLE: u16 = 0b111 << 1;
const PCI_MSIX_CONTROL: u16 = 0x02;
const PCI_MSIX_TABLE: u16 = 0x04;
const PCI_MSIX_TABLE_SIZE_MASK: u16 = 0x07FF;
const PCI_MSIX_FUNCTION_MASK: u16 = 1 << 14;
const PCI_MSIX_ENABLE: u16 = 1 << 15;
const PCI_MSI_64_BIT_CAPABLE: u16 = 1 << 7;
const PCI_EXP_DEVCAP: u16 = 0x04;
const PCI_EXP_DEVCTL: u16 = 0x08;
const PCI_EXP_DEVCAP_FLR: u32 = 1 << 28;
const PCI_EXP_DEVCTL_BCR_FLR: u16 = 1 << 15;

// PCI-to-PCI bridge class/subclass and Type 1 header registers used by the
// generic hotplug BAR allocator.
const PCI_CLASS_BRIDGE: u8 = 0x06;
const PCI_SUBCLASS_PCI_TO_PCI: u8 = 0x04;
const PCI_BRIDGE_BUS_NUMBERS: u16 = 0x18;
const PCI_BRIDGE_MEM_BASE_LIMIT: u16 = 0x20;
const MAX_BRIDGE_ALLOCS: usize = 32;

static LEGACY_CFG_LOCK: Mutex<()> = Mutex::new(());

#[derive(Copy, Clone, Debug)]
struct BridgeAlloc {
    bus: u8,
    slot: u8,
    function: u8,
    base: u64,
    next_top: u64,
    limit_excl: u64,
}

static BRIDGE_ALLOCS: Mutex<Vec<BridgeAlloc, MAX_BRIDGE_ALLOCS>> = Mutex::new(Vec::new());

pub mod class {
    pub const NETWORK: u8 = 0x02;
    pub const DISPLAY: u8 = 0x03;
    pub const MULTIMEDIA: u8 = 0x04;
    pub const BRIDGE: u8 = 0x06;
}

#[derive(Copy, Clone, Debug)]
pub struct PciDevice {
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
    pub vendor: u16,
    pub device: u16,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
}

impl PciDevice {
    /// Return the decoded BAR address for `index`.
    ///
    /// For MMIO BARs this masks off the low attribute bits.
    /// For 64-bit BARs this combines the low/high dwords.
    pub fn bar_address(&self, index: usize) -> Option<u64> {
        if index >= 6 {
            return None;
        }

        let (bar_lo, bar_hi) = read_bar_raw(self.bus, self.slot, self.function, index as u8);
        if bar_lo == 0 {
            return None;
        }

        if (bar_lo & 0x1) != 0 {
            return Some((bar_lo & !0x3) as u64);
        }

        let addr_lo = (bar_lo & !0xFu32) as u64;
        let is_64 = ((bar_lo >> 1) & 0x3) == 0x2;
        if is_64 {
            Some(((bar_hi.unwrap_or(0) as u64) << 32) | addr_lo)
        } else {
            Some(addr_lo)
        }
    }
}

static DEVICES: Mutex<Vec<PciDevice, MAX_PCI_DEVICES>> = Mutex::new(Vec::new());

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct PciClaim {
    bus: u8,
    slot: u8,
    function: u8,
    owner: &'static str,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PciClaimError {
    AlreadyClaimed(&'static str),
    RegistryFull,
}

static PCI_CLAIMS: Mutex<Vec<PciClaim, MAX_PCI_CLAIMS>> = Mutex::new(Vec::new());

const ECAM_MAX_REGIONS: usize = 8;
const ECAM_BUS_WINDOW_SIZE: usize = 1 << 20; // 1MiB per bus

#[derive(Copy, Clone, Debug)]
struct EcamRegion {
    segment: u16,
    bus_start: u8,
    bus_end: u8,
    phys_base: u64,
}

struct EcamState {
    regions: Vec<EcamRegion, ECAM_MAX_REGIONS>,
    bus_cache_seg0: [Option<usize>; 256],
}

static ECAM: Once<Option<Mutex<EcamState>>> = Once::new();

fn init_ecam_once() {
    ECAM.call_once(|| {
        let Some(tables) = crate::efi::acpi::ensure_tables() else {
            return None;
        };

        let Some(mcfg) = tables.find_table::<acpi::sdt::mcfg::Mcfg>() else {
            crate::log!("pci: MCFG missing; using legacy cfg\n");
            return None;
        };

        let mut regions: Vec<EcamRegion, ECAM_MAX_REGIONS> = Vec::new();
        for entry in mcfg.entries() {
            let region = EcamRegion {
                segment: entry.pci_segment_group,
                bus_start: entry.bus_number_start,
                bus_end: entry.bus_number_end,
                phys_base: entry.base_address,
            };
            if regions.push(region).is_err() {
                crate::log!("pci: MCFG has too many regions; truncating\n");
                break;
            }
        }

        let mut seg0_count = 0usize;
        for r in regions.iter() {
            if r.segment == 0 {
                seg0_count += 1;
            }
        }
        if crate::log_os::flags::BOOT_INFO_LOGS {
            crate::log!("pci: MCFG present (regions={}, seg0={})\n", regions.len(), seg0_count);
            for r in regions.iter() {
                if r.segment == 0 {
                    crate::log!(
                        "pci: ECAM seg0 base=0x{:X} bus={}-{}\n",
                        r.phys_base,
                        r.bus_start,
                        r.bus_end
                    );
                }
            }
        }

        Some(Mutex::new(EcamState {
            regions,
            bus_cache_seg0: [None; 256],
        }))
    });
}

fn ecam_region_seg0_for_bus(state: &EcamState, bus: u8) -> Option<EcamRegion> {
    for r in state.regions.iter() {
        if r.segment != 0 {
            continue;
        }
        if bus >= r.bus_start && bus <= r.bus_end {
            return Some(*r);
        }
    }
    None
}

fn ecam_bus_base_seg0(bus: u8) -> Option<usize> {
    init_ecam_once();
    let ecam = ECAM.get().and_then(|x| x.as_ref())?;

    let mut lock = ecam.lock();
    if let Some(virt) = lock.bus_cache_seg0[bus as usize] {
        return Some(virt);
    }

    let region = ecam_region_seg0_for_bus(&lock, bus)?;
    let bus_delta = (bus - region.bus_start) as u64;
    let phys_bus_base = region.phys_base + (bus_delta << 20);

    let virt = crate::pci::mmio::map_mmio_region_exact(phys_bus_base, ECAM_BUS_WINDOW_SIZE).ok()?;
    let virt_addr = virt.as_ptr() as usize;
    lock.bus_cache_seg0[bus as usize] = Some(virt_addr);
    Some(virt_addr)
}

fn ecam_read_u32(bus: u8, slot: u8, function: u8, aligned_off: u16) -> Option<u32> {
    if slot >= 32 || function >= 8 {
        return None;
    }
    if (aligned_off & 0x3) != 0 || aligned_off >= 0x1000 {
        return None;
    }

    let bus_base = ecam_bus_base_seg0(bus)?;
    let offset = ((slot as usize) << 15) | ((function as usize) << 12) | (aligned_off as usize);
    let ptr = (bus_base + offset) as *const u32;
    // Keep the ECAM transaction a plain dword MOV. LLVM can fold a volatile
    // read followed by variable bit extraction into SHRX [mmio], which KVM's
    // MMIO instruction emulator rejects (observed during AX201 enumeration).
    // Apply shifts to the register result, never to the device-memory operand.
    let value: u32;
    unsafe {
        core::arch::asm!(
            "mov {value:e}, dword ptr [{address}]",
            value = out(reg) value,
            address = in(reg) ptr,
            options(nostack, preserves_flags, readonly),
        );
    }
    Some(value)
}

fn ecam_write_u32(bus: u8, slot: u8, function: u8, aligned_off: u16, value: u32) -> Option<()> {
    if slot >= 32 || function >= 8 {
        return None;
    }
    if (aligned_off & 0x3) != 0 || aligned_off >= 0x1000 {
        return None;
    }

    let bus_base = ecam_bus_base_seg0(bus)?;
    let offset = ((slot as usize) << 15) | ((function as usize) << 12) | (aligned_off as usize);
    let ptr = (bus_base + offset) as *mut u32;
    unsafe { core::ptr::write_volatile(ptr, value) };
    Some(())
}

pub fn enumerate_impl() {
    let mut new_devices: Vec<PciDevice, MAX_PCI_DEVICES> = Vec::new();

    for bus in 0u8..=255 {
        for slot in 0u8..32 {
            let vendor0 = config_read_u16(bus, slot, 0, 0x00);
            if vendor0 == 0xFFFF {
                continue;
            }

            let device0 = config_read_u16(bus, slot, 0, 0x02);
            let class0 = config_read_u8(bus, slot, 0, 0x0B);
            let subclass0 = config_read_u8(bus, slot, 0, 0x0A);
            let prog_if0 = config_read_u8(bus, slot, 0, 0x09);
            let header0 = config_read_u8(bus, slot, 0, 0x0E);

            if new_devices
                .push(PciDevice {
                    bus,
                    slot,
                    function: 0,
                    vendor: vendor0,
                    device: device0,
                    vendor_id: vendor0,
                    device_id: device0,
                    class: class0,
                    subclass: subclass0,
                    prog_if: prog_if0,
                })
                .is_err()
            {
                crate::log!("pci device list full (>{})\n", MAX_PCI_DEVICES);
                break;
            }

            let functions = if (header0 & 0x80) != 0 { 8 } else { 1 };
            for function in 1..functions {
                let vendor = config_read_u16(bus, slot, function, 0x00);
                if vendor == 0xFFFF {
                    continue;
                }
                let device = config_read_u16(bus, slot, function, 0x02);
                let class = config_read_u8(bus, slot, function, 0x0B);
                let subclass = config_read_u8(bus, slot, function, 0x0A);
                let prog_if = config_read_u8(bus, slot, function, 0x09);
                if new_devices
                    .push(PciDevice {
                        bus,
                        slot,
                        function,
                        vendor,
                        device,
                        vendor_id: vendor,
                        device_id: device,
                        class,
                        subclass,
                        prog_if,
                    })
                    .is_err()
                {
                    crate::log!("pci device list full (>{})\n", MAX_PCI_DEVICES);
                    break;
                }
            }
        }
    }

    *DEVICES.lock() = new_devices;
}

fn cfg_address(bus: u8, slot: u8, function: u8, offset: u8) -> u32 {
    CFG_ENABLE
        | ((bus as u32) << 16)
        | ((slot as u32) << 11)
        | ((function as u32) << 8)
        | ((offset as u32) & 0xFC)
}

#[inline(always)]
fn with_legacy_cfg_lock<R>(f: impl FnOnce() -> R) -> R {
    interrupts::without_interrupts(|| {
        let _guard = LEGACY_CFG_LOCK.lock();
        f()
    })
}

fn read_u16(bus: u8, slot: u8, function: u8, offset: u8) -> u16 {
    with_legacy_cfg_lock(|| {
        let aligned = read_u32_unlocked(bus, slot, function, offset & !0x03);
        let shift = ((offset & 0x03) as u32) * 8;
        ((aligned >> shift) & 0xFFFF) as u16
    })
}

fn read_u8(bus: u8, slot: u8, function: u8, offset: u8) -> u8 {
    with_legacy_cfg_lock(|| {
        let aligned = read_u32_unlocked(bus, slot, function, offset & !0x03);
        let shift = ((offset & 0x03) as u32) * 8;
        ((aligned >> shift) & 0xFF) as u8
    })
}

fn write_u16(bus: u8, slot: u8, function: u8, offset: u8, value: u16) {
    with_legacy_cfg_lock(|| {
        let aligned_off = offset & !0x03;
        let shift = ((offset & 0x03) as u32) * 8;
        let mask = !(0xFFFFu32 << shift);

        let current = read_u32_unlocked(bus, slot, function, aligned_off);
        let new_val = (current & mask) | ((value as u32) << shift);
        write_u32_unlocked(bus, slot, function, aligned_off, new_val);
    })
}

fn write_u8(bus: u8, slot: u8, function: u8, offset: u8, value: u8) {
    with_legacy_cfg_lock(|| {
        let aligned_off = offset & !0x03;
        let shift = ((offset & 0x03) as u32) * 8;
        let mask = !(0xFFu32 << shift);

        let current = read_u32_unlocked(bus, slot, function, aligned_off);
        let new_val = (current & mask) | ((value as u32) << shift);
        write_u32_unlocked(bus, slot, function, aligned_off, new_val);
    })
}

fn read_u32(bus: u8, slot: u8, function: u8, offset: u8) -> u32 {
    debug_assert_eq!(offset & 0x03, 0);
    with_legacy_cfg_lock(|| read_u32_unlocked(bus, slot, function, offset))
}

fn read_u32_unlocked(bus: u8, slot: u8, function: u8, offset: u8) -> u32 {
    debug_assert_eq!(offset & 0x03, 0);
    let addr = cfg_address(bus, slot, function, offset);
    unsafe {
        outl(CFG_ADDR, addr);
        inl(CFG_DATA)
    }
}

fn write_u32(bus: u8, slot: u8, function: u8, offset: u8, value: u32) {
    debug_assert_eq!(offset & 0x03, 0);
    with_legacy_cfg_lock(|| write_u32_unlocked(bus, slot, function, offset, value))
}

fn write_u32_unlocked(bus: u8, slot: u8, function: u8, offset: u8, value: u32) {
    debug_assert_eq!(offset & 0x03, 0);
    let addr = cfg_address(bus, slot, function, offset);
    unsafe {
        outl(CFG_ADDR, addr);
        outl(CFG_DATA, value);
    }
}

pub fn with_devices<R, F: FnOnce(&[PciDevice]) -> R>(f: F) -> R {
    let lock = DEVICES.lock();
    f(lock.as_slice())
}

#[derive(Copy, Clone, Debug)]
pub struct FullforgetPciFunction {
    bus: u8,
    slot: u8,
    function: u8,
    vendor: u16,
    device: u16,
    class: u8,
    subclass: u8,
}

impl FullforgetPciFunction {
    pub fn bdf(&self) -> (u8, u8, u8) {
        (self.bus, self.slot, self.function)
    }

    pub fn identity(&self) -> (u16, u16, u8, u8) {
        (self.vendor, self.device, self.class, self.subclass)
    }

    pub fn is_network(&self) -> bool {
        self.class == class::NETWORK
    }

    pub fn is_display(&self) -> bool {
        self.class == class::DISPLAY
    }

    pub fn is_bridge(&self) -> bool {
        self.class == class::BRIDGE
    }
}

/// Capture an immutable BDF list while the ordinary runtime is still alive.
/// The final FULLFORGET path consumes this list without taking `DEVICES` or the
/// legacy PCI configuration lock after APs have been parked.
pub fn fullforget_snapshot() -> Vec<FullforgetPciFunction, MAX_PCI_DEVICES> {
    let mut out = Vec::new();
    with_devices(|devices| {
        for device in devices {
            let _ = out.push(FullforgetPciFunction {
                bus: device.bus,
                slot: device.slot,
                function: device.function,
                vendor: device.vendor,
                device: device.device,
                class: device.class,
                subclass: device.subclass,
            });
        }
    });
    out
}

#[inline]
fn fullforget_read_u8_unlocked(bus: u8, slot: u8, function: u8, offset: u8) -> u8 {
    let aligned = read_u32_unlocked(bus, slot, function, offset & !0x03);
    let shift = ((offset & 0x03) as u32) * 8;
    ((aligned >> shift) & 0xFF) as u8
}

#[inline]
fn fullforget_read_u16_unlocked(bus: u8, slot: u8, function: u8, offset: u8) -> u16 {
    let aligned = read_u32_unlocked(bus, slot, function, offset & !0x03);
    let shift = ((offset & 0x03) as u32) * 8;
    ((aligned >> shift) & 0xFFFF) as u16
}

#[inline]
fn fullforget_write_u16_unlocked(bus: u8, slot: u8, function: u8, offset: u8, value: u16) {
    let aligned_off = offset & !0x03;
    if offset == 0x04 {
        // Command occupies the low half and Status contains RW1C bits in the
        // high half. Writing zero there preserves pending status instead of
        // replaying the read value and accidentally acknowledging it.
        write_u32_unlocked(bus, slot, function, aligned_off, u32::from(value));
        return;
    }
    let shift = ((offset & 0x03) as u32) * 8;
    let current = read_u32_unlocked(bus, slot, function, aligned_off);
    let next = (current & !(0xFFFFu32 << shift)) | ((value as u32) << shift);
    write_u32_unlocked(bus, slot, function, aligned_off, next);
}

fn fullforget_find_capability_unlocked(bus: u8, slot: u8, function: u8, cap_id: u8) -> Option<u8> {
    let status = fullforget_read_u16_unlocked(bus, slot, function, 0x06);
    if (status & PCI_STATUS_CAP_LIST) == 0 {
        return None;
    }
    let mut pointer = fullforget_read_u8_unlocked(bus, slot, function, PCI_CAP_PTR as u8) & !0x03;
    let mut guard = 0usize;
    while pointer >= 0x40 && guard < 48 {
        if fullforget_read_u8_unlocked(bus, slot, function, pointer) == cap_id {
            return Some(pointer);
        }
        pointer = fullforget_read_u8_unlocked(bus, slot, function, pointer.wrapping_add(1)) & !0x03;
        guard += 1;
    }
    None
}

/// Disable device-originated interrupts and bus mastering without taking any
/// normal kernel lock. The caller must have interrupts disabled and every AP
/// parked. BAR decoding is intentionally retained for the replacement driver.
/// Quiesce one snapshotted requester. Returns true only when Bus Master Enable
/// remains asserted after the verified command-register writeback.
pub unsafe fn fullforget_quiesce_one_unlocked(device: &FullforgetPciFunction) -> bool {
    let vendor = fullforget_read_u16_unlocked(device.bus, device.slot, device.function, 0x00);
    if vendor == u16::MAX {
        return false;
    }
    let command = fullforget_read_u16_unlocked(device.bus, device.slot, device.function, 0x04);
    if command == u16::MAX {
        return false;
    }

    if let Some(cap) = fullforget_find_capability_unlocked(
        device.bus,
        device.slot,
        device.function,
        PCI_CAP_ID_MSI,
    ) {
        let control_offset = cap.wrapping_add(PCI_MSI_CONTROL as u8);
        let control =
            fullforget_read_u16_unlocked(device.bus, device.slot, device.function, control_offset);
        fullforget_write_u16_unlocked(
            device.bus,
            device.slot,
            device.function,
            control_offset,
            control & !(PCI_MSI_ENABLE | PCI_MSI_MULTIPLE_MESSAGE_ENABLE),
        );
    }
    if let Some(cap) = fullforget_find_capability_unlocked(
        device.bus,
        device.slot,
        device.function,
        PCI_CAP_ID_MSIX,
    ) {
        let control_offset = cap.wrapping_add(PCI_MSIX_CONTROL as u8);
        let control =
            fullforget_read_u16_unlocked(device.bus, device.slot, device.function, control_offset);
        fullforget_write_u16_unlocked(
            device.bus,
            device.slot,
            device.function,
            control_offset,
            (control | PCI_MSIX_FUNCTION_MASK) & !PCI_MSIX_ENABLE,
        );
    }

    fullforget_write_u16_unlocked(
        device.bus,
        device.slot,
        device.function,
        0x04,
        (command & !PCI_COMMAND_BUS_MASTER) | PCI_COMMAND_INTX_DISABLE,
    );
    let readback = fullforget_read_u16_unlocked(device.bus, device.slot, device.function, 0x04);
    if readback == u16::MAX {
        return false;
    }
    (readback & PCI_COMMAND_BUS_MASTER) != 0
}

/// Exclusively claim one enumerated PCI function for a kernel driver.
///
/// Repeating a claim by the same owner is idempotent. Different drivers cannot claim the
/// same BDF until the current owner releases it (for example after hot-unplug).
pub fn claim_device(dev: &PciDevice, owner: &'static str) -> Result<(), PciClaimError> {
    let mut claims = PCI_CLAIMS.lock();
    if let Some(claim) = claims.iter().find(|claim| {
        claim.bus == dev.bus && claim.slot == dev.slot && claim.function == dev.function
    }) {
        return if claim.owner == owner {
            Ok(())
        } else {
            Err(PciClaimError::AlreadyClaimed(claim.owner))
        };
    }
    claims
        .push(PciClaim {
            bus: dev.bus,
            slot: dev.slot,
            function: dev.function,
            owner,
        })
        .map_err(|_| PciClaimError::RegistryFull)
}

pub fn release_device_claim(bus: u8, slot: u8, function: u8, owner: &'static str) -> bool {
    let mut claims = PCI_CLAIMS.lock();
    let Some(index) = claims.iter().position(|claim| {
        claim.bus == bus && claim.slot == slot && claim.function == function && claim.owner == owner
    }) else {
        return false;
    };
    claims.swap_remove(index);
    true
}

pub fn find_by_class(class: u8) -> alloc::vec::Vec<PciDevice> {
    let mut out = alloc::vec::Vec::new();
    with_devices(|list| {
        for dev in list {
            if dev.class == class {
                out.push(*dev);
            }
        }
    });
    out
}

pub fn read_bar_raw(bus: u8, slot: u8, function: u8, index: u8) -> (u32, Option<u32>) {
    if index >= 6 {
        return (0, None);
    }

    let off = 0x10u16 + (index as u16) * 4;
    let bar_lo = config_read_u32(bus, slot, function, off);
    if (bar_lo & 0x1) != 0 {
        return (bar_lo, None);
    }

    let is_64 = ((bar_lo >> 1) & 0x3) == 0x2;
    if is_64 {
        let bar_hi = config_read_u32(bus, slot, function, off + 4);
        (bar_lo, Some(bar_hi))
    } else {
        (bar_lo, None)
    }
}

pub fn read_bar0_raw(bus: u8, slot: u8, function: u8) -> (u32, Option<u32>) {
    read_bar_raw(bus, slot, function, 0)
}

pub fn enable_mem_and_bus_master(bus: u8, slot: u8, function: u8) {
    let mut cmd = config_read_u16(bus, slot, function, 0x04);
    cmd |= PCI_COMMAND_MEM_SPACE | PCI_COMMAND_BUS_MASTER;
    config_write_u16(bus, slot, function, 0x04, cmd);
}

/// Enable BAR memory decoding while explicitly leaving DMA/bus mastering disabled.
pub fn enable_mem_space_only(bus: u8, slot: u8, function: u8) {
    let mut cmd = config_read_u16(bus, slot, function, 0x04);
    cmd |= PCI_COMMAND_MEM_SPACE;
    cmd &= !PCI_COMMAND_BUS_MASTER;
    config_write_u16(bus, slot, function, 0x04, cmd);
}

/// Program one edge-triggered, fixed-delivery MSI.
///
/// The destination is intentionally restricted to an 8-bit APIC ID. Systems that
/// need wider x2APIC destinations require interrupt remapping.
///
/// PCI_COMMAND_BUS_MASTER is required even though this transport does not implement
/// DMA: an MSI is a device-originated Memory Write TLP, and PCIe suppresses it while
/// Bus Master Enable is clear. Enabling the command bit grants requester permission;
/// it does not create a DMA/requester datapath in the endpoint firmware.
pub fn enable_single_msi(
    bus: u8,
    slot: u8,
    function: u8,
    vector: u8,
    destination_apic_id: u32,
) -> bool {
    if destination_apic_id > u8::MAX as u32 || vector < 0x20 {
        return false;
    }

    let Some(cap) = find_capability_bdf(bus, slot, function, PCI_CAP_ID_MSI) else {
        return false;
    };
    let control = config_read_u16(bus, slot, function, cap + PCI_MSI_CONTROL);
    if control == u16::MAX {
        return false;
    }

    // Disable while changing the message and request exactly one vector.
    let disabled = control & !(PCI_MSI_ENABLE | PCI_MSI_MULTIPLE_MESSAGE_ENABLE);
    config_write_u16(bus, slot, function, cap + PCI_MSI_CONTROL, disabled);

    let address = 0xFEE0_0000u32 | ((destination_apic_id & 0xFF) << 12);
    config_write_u32(bus, slot, function, cap + PCI_MSI_ADDRESS_LO, address);
    let data_offset = if (control & PCI_MSI_64_BIT_CAPABLE) != 0 {
        config_write_u32(bus, slot, function, cap + PCI_MSI_ADDRESS_HI, 0);
        PCI_MSI_DATA_64
    } else {
        PCI_MSI_DATA_32
    };
    config_write_u16(bus, slot, function, cap + data_offset, vector as u16);
    config_write_u16(bus, slot, function, cap + PCI_MSI_CONTROL, disabled | PCI_MSI_ENABLE);

    let mut command = config_read_u16(bus, slot, function, 0x04);
    command |= PCI_COMMAND_MEM_SPACE | PCI_COMMAND_BUS_MASTER | PCI_COMMAND_INTX_DISABLE;
    config_write_u16(bus, slot, function, 0x04, command);

    let enabled = config_read_u16(bus, slot, function, cap + PCI_MSI_CONTROL);
    let programmed_address = config_read_u32(bus, slot, function, cap + PCI_MSI_ADDRESS_LO);
    let programmed_data = config_read_u16(bus, slot, function, cap + data_offset);
    let programmed_command = config_read_u16(bus, slot, function, 0x04);
    (enabled & PCI_MSI_ENABLE) != 0
        && programmed_address == address
        && programmed_data == vector as u16
        && (programmed_command & (PCI_COMMAND_MEM_SPACE | PCI_COMMAND_BUS_MASTER))
            == (PCI_COMMAND_MEM_SPACE | PCI_COMMAND_BUS_MASTER)
}

#[derive(Copy, Clone, Debug)]
pub struct MsixInfo {
    pub cap: u16,
    pub table_entries: usize,
    pub bir: u8,
    pub table_offset: usize,
    pub table_virt: usize,
}

/// Read the PCI MSI-X capability layout: `(cap_offset, table_entries, bir, table_offset)`.
pub fn msix_capability_info(bus: u8, slot: u8, function: u8) -> Option<(u16, usize, u8, usize)> {
    let cap = find_capability_bdf(bus, slot, function, PCI_CAP_ID_MSIX)?;
    let control = config_read_u16(bus, slot, function, cap + PCI_MSIX_CONTROL);
    if control == u16::MAX {
        return None;
    }
    let table_entries = ((control & PCI_MSIX_TABLE_SIZE_MASK) as usize) + 1;
    let table_reg = config_read_u32(bus, slot, function, cap + PCI_MSIX_TABLE);
    let bir = (table_reg & 0x7) as u8;
    let table_offset = (table_reg & !0x7) as usize;
    Some((cap, table_entries, bir, table_offset))
}

/// Disable MSI-X on a PCI function while keeping its Function Mask set.
pub fn disable_msix(bus: u8, slot: u8, function: u8) {
    let Some(cap) = find_capability_bdf(bus, slot, function, PCI_CAP_ID_MSIX) else {
        return;
    };
    let control = config_read_u16(bus, slot, function, cap + PCI_MSIX_CONTROL);
    if control != u16::MAX {
        config_write_u16(
            bus,
            slot,
            function,
            cap + PCI_MSIX_CONTROL,
            (control | PCI_MSIX_FUNCTION_MASK) & !PCI_MSIX_ENABLE,
        );
    }
}

/// Enable PCI MSI-X and program the requested `(entry_idx, vector, apic_id)` table entries.
pub fn enable_msix(
    bus: u8,
    slot: u8,
    function: u8,
    entries: &[(usize, u8, u32)],
) -> Option<MsixInfo> {
    let (cap, table_entries, bir, table_offset) = msix_capability_info(bus, slot, function)?;
    if bir >= 6 || entries.is_empty() {
        return None;
    }
    for &(entry_idx, vector, apic_id) in entries {
        if entry_idx >= table_entries || vector < 0x20 || apic_id > u8::MAX as u32 {
            return None;
        }
    }

    let (bar_lo, bar_hi) = read_bar_raw(bus, slot, function, bir);
    if bar_lo == 0 || (bar_lo & 0x1) != 0 {
        return None;
    }
    let is_64 = ((bar_lo >> 1) & 0x3) == 0x2;
    let lo = u64::from(bar_lo & !0xFu32);
    let hi = if is_64 { u64::from(bar_hi.unwrap_or(0)) } else { 0 };
    let bar_phys = lo | (hi << 32);
    if bar_phys == 0 {
        return None;
    }

    let table_bytes = table_entries.checked_mul(16)?;
    let needed = table_offset.checked_add(table_bytes)?;
    let map_size = needed.next_multiple_of(4096);
    let mapped = crate::pci::mmio::map_mmio_region_exact(bar_phys, map_size).ok()?;

    if let Some(msi_cap) = find_capability_bdf(bus, slot, function, PCI_CAP_ID_MSI) {
        let msi_ctl = config_read_u16(bus, slot, function, msi_cap + PCI_MSI_CONTROL);
        if msi_ctl != u16::MAX && (msi_ctl & PCI_MSI_ENABLE) != 0 {
            config_write_u16(bus, slot, function, msi_cap + PCI_MSI_CONTROL, msi_ctl & !PCI_MSI_ENABLE);
        }
    }

    let mut command = config_read_u16(bus, slot, function, 0x04);
    command |= PCI_COMMAND_MEM_SPACE | PCI_COMMAND_BUS_MASTER | PCI_COMMAND_INTX_DISABLE;
    config_write_u16(bus, slot, function, 0x04, command);

    let control = config_read_u16(bus, slot, function, cap + PCI_MSIX_CONTROL);
    if control == u16::MAX {
        return None;
    }
    config_write_u16(
        bus,
        slot,
        function,
        cap + PCI_MSIX_CONTROL,
        control | PCI_MSIX_ENABLE | PCI_MSIX_FUNCTION_MASK,
    );

    let table_virt = mapped.as_ptr() as usize + table_offset;
    unsafe {
        for i in 0..table_entries {
            let ctrl_ptr = (table_virt + i * 16 + 12) as *mut u32;
            core::ptr::write_volatile(ctrl_ptr, 1u32);
        }
        for &(entry_idx, vector, apic_id) in entries {
            let base = table_virt + entry_idx * 16;
            let addr_lo = 0xFEE0_0000u32 | ((apic_id & 0xFF) << 12);
            core::ptr::write_volatile(base as *mut u32, addr_lo);
            core::ptr::write_volatile((base + 4) as *mut u32, 0u32);
            core::ptr::write_volatile((base + 8) as *mut u32, vector as u32);
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            core::ptr::write_volatile((base + 12) as *mut u32, 0u32);
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    }

    config_write_u16(
        bus,
        slot,
        function,
        cap + PCI_MSIX_CONTROL,
        (control | PCI_MSIX_ENABLE) & !PCI_MSIX_FUNCTION_MASK,
    );

    let rb_ctrl = config_read_u16(bus, slot, function, cap + PCI_MSIX_CONTROL);
    let rb_cmd = config_read_u16(bus, slot, function, 0x04);
    if (rb_ctrl & (PCI_MSIX_ENABLE | PCI_MSIX_FUNCTION_MASK)) != PCI_MSIX_ENABLE
        || (rb_cmd & (PCI_COMMAND_MEM_SPACE | PCI_COMMAND_BUS_MASTER))
            != (PCI_COMMAND_MEM_SPACE | PCI_COMMAND_BUS_MASTER)
    {
        disable_msix(bus, slot, function);
        return None;
    }

    Some(MsixInfo {
        cap,
        table_entries,
        bir,
        table_offset,
        table_virt,
    })
}

/// Retarget one MSI-X table entry to a new `(vector, apic_id)` using per-vector mask.
pub fn retarget_msix_entry(info: &MsixInfo, entry_idx: usize, vector: u8, apic_id: u32) -> bool {
    if info.table_virt == 0 || entry_idx >= info.table_entries || vector < 0x20 || apic_id > u8::MAX as u32 {
        return false;
    }
    let base = info.table_virt + entry_idx * 16;
    let addr_lo = 0xFEE0_0000u32 | ((apic_id & 0xFF) << 12);
    unsafe {
        core::ptr::write_volatile((base + 12) as *mut u32, 1u32);
        let _ = core::ptr::read_volatile((base + 12) as *const u32);
        core::ptr::write_volatile(base as *mut u32, addr_lo);
        core::ptr::write_volatile((base + 4) as *mut u32, 0u32);
        core::ptr::write_volatile((base + 8) as *mut u32, vector as u32);
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        core::ptr::write_volatile((base + 12) as *mut u32, 0u32);
        let _ = core::ptr::read_volatile((base + 12) as *const u32);
    }
    true
}

pub fn try_function_level_reset(bus: u8, slot: u8, function: u8) -> bool {
    let Some(pcie_cap) = find_capability_bdf(bus, slot, function, PCI_CAP_ID_PCI_EXPRESS) else {
        return false;
    };

    let devcap = config_read_u32(bus, slot, function, pcie_cap + PCI_EXP_DEVCAP);
    if (devcap & PCI_EXP_DEVCAP_FLR) == 0 {
        return false;
    }

    let mut devctl = config_read_u16(bus, slot, function, pcie_cap + PCI_EXP_DEVCTL);
    devctl |= PCI_EXP_DEVCTL_BCR_FLR;
    config_write_u16(bus, slot, function, pcie_cap + PCI_EXP_DEVCTL, devctl);

    // PCIe FLR requires software to wait 100ms before touching config space again.
    let _ = crate::wait::spin_until_timeout(100, || false);
    true
}

pub(crate) fn find_capability_bdf(bus: u8, slot: u8, function: u8, cap_id: u8) -> Option<u16> {
    let status = config_read_u16(bus, slot, function, 0x06);
    if (status & PCI_STATUS_CAP_LIST) == 0 {
        return None;
    }

    let mut ptr = (config_read_u8(bus, slot, function, PCI_CAP_PTR) & !0x3) as u16;
    let mut guard = 0usize;
    while ptr >= 0x40 && ptr < 0x100 && guard < 48 {
        let id = config_read_u8(bus, slot, function, ptr);
        if id == cap_id {
            return Some(ptr);
        }
        ptr = (config_read_u8(bus, slot, function, ptr + 1) & !0x3) as u16;
        guard += 1;
    }
    None
}

fn normalize_offset(offset: u16) -> u8 {
    if offset > 0xFF {
        panic!("Extended PCI config offset 0x{:X} unsupported", offset);
    }
    offset as u8
}

pub fn config_read_u8(bus: u8, slot: u8, function: u8, offset: u16) -> u8 {
    if offset < 0x1000 {
        let aligned_off = offset & !0x3;
        if let Some(aligned) = ecam_read_u32(bus, slot, function, aligned_off) {
            let shift = ((offset & 0x03) as u32) * 8;
            return ((aligned >> shift) & 0xFF) as u8;
        }
    }
    read_u8(bus, slot, function, normalize_offset(offset))
}

pub fn config_read_u16(bus: u8, slot: u8, function: u8, offset: u16) -> u16 {
    if offset < 0x1000 {
        let aligned_off = offset & !0x3;
        if let Some(aligned) = ecam_read_u32(bus, slot, function, aligned_off) {
            let shift = ((offset & 0x03) as u32) * 8;
            return ((aligned >> shift) & 0xFFFF) as u16;
        }
    }
    read_u16(bus, slot, function, normalize_offset(offset))
}

pub fn config_read_u32(bus: u8, slot: u8, function: u8, offset: u16) -> u32 {
    if (offset & 0x3) != 0 {
        panic!("Unaligned PCI config dword read at offset 0x{:X}", offset);
    }

    if offset < 0x1000
        && let Some(value) = ecam_read_u32(bus, slot, function, offset)
    {
        return value;
    }

    let off = normalize_offset(offset);
    read_u32(bus, slot, function, off)
}

pub fn config_write_u8(bus: u8, slot: u8, function: u8, offset: u16, value: u8) {
    if offset < 0x1000 {
        let aligned_off = offset & !0x3;
        if let Some(current) = ecam_read_u32(bus, slot, function, aligned_off) {
            let shift = ((offset & 0x03) as u32) * 8;
            let mask = !(0xFFu32 << shift);
            let new_val = (current & mask) | ((value as u32) << shift);
            if ecam_write_u32(bus, slot, function, aligned_off, new_val).is_some() {
                return;
            }
        }
    }
    write_u8(bus, slot, function, normalize_offset(offset), value);
}

pub fn config_write_u16(bus: u8, slot: u8, function: u8, offset: u16, value: u16) {
    if offset < 0x1000 {
        let aligned_off = offset & !0x3;
        if let Some(current) = ecam_read_u32(bus, slot, function, aligned_off) {
            let shift = ((offset & 0x03) as u32) * 8;
            let mask = !(0xFFFFu32 << shift);
            let new_val = (current & mask) | ((value as u32) << shift);
            if ecam_write_u32(bus, slot, function, aligned_off, new_val).is_some() {
                return;
            }
        }
    }
    write_u16(bus, slot, function, normalize_offset(offset), value);
}

pub fn config_write_u32(bus: u8, slot: u8, function: u8, offset: u16, value: u32) {
    if (offset & 0x3) != 0 {
        panic!("Unaligned PCI config dword write at offset 0x{:X}", offset);
    }

    if offset < 0x1000 && ecam_write_u32(bus, slot, function, offset, value).is_some() {
        return;
    }

    let off = normalize_offset(offset);
    write_u32(bus, slot, function, off, value);
}

/// Read config space via legacy CF8/CFC mechanism only (never ECAM).
pub fn config_read_u16_legacy(bus: u8, slot: u8, function: u8, offset: u16) -> u16 {
    read_u16(bus, slot, function, normalize_offset(offset))
}

/// Read config space via legacy CF8/CFC mechanism only (never ECAM).
pub fn config_read_u32_legacy(bus: u8, slot: u8, function: u8, offset: u16) -> u32 {
    if (offset & 0x3) != 0 {
        panic!("Unaligned PCI legacy config dword read at offset 0x{:X}", offset);
    }
    read_u32(bus, slot, function, normalize_offset(offset))
}

/// Write config space via legacy CF8/CFC mechanism only (never ECAM).
pub fn config_write_u16_legacy(bus: u8, slot: u8, function: u8, offset: u16, value: u16) {
    write_u16(bus, slot, function, normalize_offset(offset), value);
}

/// Write config space via legacy CF8/CFC mechanism only (never ECAM).
pub fn config_write_u32_legacy(bus: u8, slot: u8, function: u8, offset: u16, value: u32) {
    if (offset & 0x3) != 0 {
        panic!("Unaligned PCI legacy config dword write at offset 0x{:X}", offset);
    }
    write_u32(bus, slot, function, normalize_offset(offset), value);
}

pub fn read_bar0_raw_legacy(bus: u8, slot: u8, function: u8) -> (u32, Option<u32>) {
    let bar_lo = config_read_u32_legacy(bus, slot, function, 0x10);
    if (bar_lo & 0x1) != 0 {
        return (bar_lo, None);
    }
    let is_64 = ((bar_lo >> 1) & 0x3) == 0x2;
    if is_64 {
        let bar_hi = config_read_u32_legacy(bus, slot, function, 0x14);
        (bar_lo, Some(bar_hi))
    } else {
        (bar_lo, None)
    }
}

pub fn enable_mem_and_bus_master_legacy(bus: u8, slot: u8, function: u8) {
    let mut cmd = config_read_u16_legacy(bus, slot, function, 0x04);
    cmd |= PCI_COMMAND_MEM_SPACE | PCI_COMMAND_BUS_MASTER;
    config_write_u16_legacy(bus, slot, function, 0x04, cmd);
}

pub fn bar_size_bytes(bus: u8, slot: u8, function: u8, index: u8) -> Option<u64> {
    if index >= 6 {
        return None;
    }

    let cmd = config_read_u16(bus, slot, function, 0x04);
    config_write_u16(
        bus,
        slot,
        function,
        0x04,
        cmd & !(PCI_COMMAND_IO_SPACE | PCI_COMMAND_MEM_SPACE),
    );

    let result = (|| {
        let off = 0x10u16 + (index as u16) * 4;
        let orig_lo = config_read_u32(bus, slot, function, off);
        if (orig_lo & 0x1) != 0 {
            return None;
        }

        let is_64 = ((orig_lo >> 1) & 0x3) == 0x2;
        if is_64 && index >= 5 {
            return None;
        }
        let orig_hi = if is_64 {
            config_read_u32(bus, slot, function, off + 4)
        } else {
            0
        };

        config_write_u32(bus, slot, function, off, 0xFFFF_FFF0);
        if is_64 {
            config_write_u32(bus, slot, function, off + 4, 0xFFFF_FFFF);
        }

        let mask_lo = config_read_u32(bus, slot, function, off);
        let mask_hi = if is_64 {
            config_read_u32(bus, slot, function, off + 4)
        } else {
            0
        };

        config_write_u32(bus, slot, function, off, orig_lo);
        if is_64 {
            config_write_u32(bus, slot, function, off + 4, orig_hi);
        }

        let mask = if is_64 {
            ((mask_hi as u64) << 32) | mask_lo as u64
        } else {
            mask_lo as u64
        };

        if is_64 {
            let size_mask = mask & !0xFu64;
            if size_mask == 0 {
                return None;
            }
            Some((!size_mask).wrapping_add(1))
        } else {
            // For 32-bit BARs, do the inversion in 32-bit space.
            let size_mask = mask_lo & !0xFu32;
            if size_mask == 0 {
                return None;
            }
            Some((!size_mask).wrapping_add(1) as u64)
        }
    })();

    config_write_u16(bus, slot, function, 0x04, cmd);

    result
}

pub fn bar0_size_bytes(bus: u8, slot: u8, function: u8) -> Option<u64> {
    bar_size_bytes(bus, slot, function, 0)
}

fn bridge_bus_numbers(bus: u8, slot: u8, function: u8) -> (u8, u8, u8) {
    let v = config_read_u32(bus, slot, function, PCI_BRIDGE_BUS_NUMBERS);
    let primary = (v & 0xFF) as u8;
    let secondary = ((v >> 8) & 0xFF) as u8;
    let subordinate = ((v >> 16) & 0xFF) as u8;
    (primary, secondary, subordinate)
}

fn bridge_mem_window(bus: u8, slot: u8, function: u8) -> Option<(u64, u64)> {
    let v = config_read_u32(bus, slot, function, PCI_BRIDGE_MEM_BASE_LIMIT);
    let base_reg = (v & 0xFFFF) as u16;
    let limit_reg = (v >> 16) as u16;

    // The bridge memory window uses 1 MiB granularity.
    let base = ((base_reg as u64) & 0xFFF0u64) << 16;
    let limit_incl = (((limit_reg as u64) & 0xFFF0u64) << 16) | 0xFFFFFu64;
    if limit_incl < base {
        return None;
    }
    Some((base, limit_incl.saturating_add(1)))
}

fn parent_bridge_for_bus(target_bus: u8) -> Option<(u8, u8, u8)> {
    let mut best: Option<((u8, u8, u8), u16)> = None;
    with_devices(|list| {
        for dev in list {
            if dev.class != PCI_CLASS_BRIDGE || dev.subclass != PCI_SUBCLASS_PCI_TO_PCI {
                continue;
            }
            let (_primary, secondary, subordinate) =
                bridge_bus_numbers(dev.bus, dev.slot, dev.function);
            if secondary == 0 {
                continue;
            }

            let score = if secondary == target_bus {
                0u16
            } else if secondary <= target_bus && target_bus <= subordinate {
                1u16 + (target_bus as u16).saturating_sub(secondary as u16)
            } else {
                continue;
            };

            match best {
                Some((_bridge, best_score)) if score >= best_score => {}
                _ => best = Some(((dev.bus, dev.slot, dev.function), score)),
            }
        }
    });
    best.map(|(bdf, _)| bdf)
}

fn alloc_from_bridge_window(
    bridge_bus: u8,
    bridge_slot: u8,
    bridge_function: u8,
    window_base: u64,
    window_limit_excl: u64,
    size: u64,
    align: u64,
) -> Option<u64> {
    if size == 0 {
        return None;
    }

    let mut lock = BRIDGE_ALLOCS.lock();
    let mut idx: Option<usize> = None;
    for (i, allocation) in lock.iter().enumerate() {
        if allocation.bus == bridge_bus
            && allocation.slot == bridge_slot
            && allocation.function == bridge_function
        {
            idx = Some(i);
            break;
        }
    }

    let (base, mut next_top, limit_excl) = if let Some(i) = idx {
        let allocation = lock[i];
        (
            allocation.base.min(window_base),
            allocation
                .next_top
                .min(allocation.limit_excl.max(window_limit_excl)),
            allocation.limit_excl.max(window_limit_excl),
        )
    } else {
        (window_base, window_limit_excl, window_limit_excl)
    };

    // Allocate from the top downward because firmware commonly places boot-time
    // BARs from the bottom upward.
    next_top = next_top.min(limit_excl);
    if next_top <= base {
        return None;
    }

    let align = align.max(1);
    let raw_start = next_top.checked_sub(size)?;
    let start = (raw_start / align) * align;
    let end = start.checked_add(size)?;
    if start < base || end > limit_excl {
        return None;
    }

    let allocation = BridgeAlloc {
        bus: bridge_bus,
        slot: bridge_slot,
        function: bridge_function,
        base,
        next_top: start,
        limit_excl,
    };

    if let Some(i) = idx {
        lock[i] = allocation;
    } else {
        lock.push(allocation).ok()?;
    }

    Some(start)
}

/// Allocate a non-prefetchable MMIO address for a newly discovered PCI device.
///
/// Prefer the parent bridge's memory window, then fall back to the global
/// below-4-GiB allocator. This is shared infrastructure used by hotplug drivers.
pub fn alloc_hotplug_mmio_base(target_bus: u8, size: u64, align: u64) -> Option<u64> {
    if let Some((bridge_bus, bridge_slot, bridge_function)) = parent_bridge_for_bus(target_bus)
        && let Some((base, limit_excl)) =
            bridge_mem_window(bridge_bus, bridge_slot, bridge_function)
        && let Some(address) = alloc_from_bridge_window(
            bridge_bus,
            bridge_slot,
            bridge_function,
            base,
            limit_excl,
            size,
            align,
        )
    {
        return Some(address);
    }

    crate::pci::bar_alloc::alloc_mmio32(size, align).map(u64::from)
}

#[inline(always)]
unsafe fn outl(port: u16, val: u32) {
    asm!("out dx, eax", in("dx") port, in("eax") val, options(nomem, nostack, preserves_flags));
}

#[inline(always)]
unsafe fn inl(port: u16) -> u32 {
    let val: u32;
    asm!("in eax, dx", in("dx") port, out("eax") val, options(nomem, nostack, preserves_flags));
    val
}

/// Publish a freshly probed endpoint without replacing the rest of the inventory.
pub(crate) fn publish_discovered_device(device: PciDevice) {
    let mut devices = DEVICES.lock();
    if let Some(old) = devices.iter_mut().find(|old| {
        old.bus == device.bus && old.slot == device.slot && old.function == device.function
    }) {
        *old = device;
    } else if devices.push(device).is_err() {
        crate::log_warn!("pci: discovery inventory full\n");
    }
}

/// Retire only the matching endpoint; unrelated inventory entries are preserved.
pub(crate) fn forget_discovered_device(bus: u8, slot: u8, function: u8, vendor: u16, device: u16) {
    DEVICES.lock().retain(|old| {
        !(old.bus == bus
            && old.slot == slot
            && old.function == function
            && old.vendor == vendor
            && old.device == device)
    });
}
