//! PCI admission and capability probe for Alder Lake and Raptor Lake GNA 3.0.

use core::ptr::read_volatile;

use crate::pci::{self, PciDevice};

const PCI_OWNER: &str = "intel-gna";
const ALDER_LAKE_GNA: u16 = 0x464f;
const RAPTOR_LAKE_GNA: u16 = 0xa74f;
const ALDER_LAKE_S_HOST_BRIDGE: u16 = 0x4640;
const RAPTOR_LAKE_S_HOST_BRIDGE: u16 = 0xa700;
const HOST_BRIDGE_DEVICE_ENABLE: u16 = 0x54;
const HOST_BRIDGE_CAPABILITIES_B: u16 = 0xe8;
const DEVICE_8_ENABLE: u32 = 1 << 15;
const GMM_DISABLE: u32 = 1 << 8;
const PCI_SYSTEM_PERIPHERAL: u8 = 0x08;
const PCI_OTHER_SYSTEM_PERIPHERAL: u8 = 0x80;
const PCI_COMMAND: u16 = 0x04;
const PCI_COMMAND_MEMORY: u16 = 1 << 1;
const PCI_COMMAND_BUS_MASTER: u16 = 1 << 2;
const PCI_POWER_MANAGEMENT: u8 = 0x01;
const PMCSR_OFFSET: u16 = 0x04;
const PMCSR_STATE_MASK: u16 = 0x03;

const BAR0_BYTES: usize = 4096;
const BAR0_64_BIT_MEMORY: u32 = 0x04;
const STATUS: usize = 0x80;
const INPUT_BUFFER_SIZE: usize = 0xb4;
// Intel's GNA library expects eight 4 KiB input buffers for this generation.
const EXPECTED_INPUT_BUFFER_KIB: u8 = 32;

pub(crate) fn probe_enumerated() {
    let (mut matched, mut compatible) = (0, 0);
    for device in pci::find_by_class(PCI_SYSTEM_PERIPHERAL) {
        if device.vendor_id != super::INTEL_VENDOR_ID
            || device.subclass != PCI_OTHER_SYSTEM_PERIPHERAL
            || !matches!(device.device_id, ALDER_LAKE_GNA | RAPTOR_LAKE_GNA)
        {
            continue;
        }
        matched += 1;
        if let Err(error) = pci::claim_device(&device, PCI_OWNER) {
            crate::log_warn!(target: "service";
                "intel-gna: claim failed bdf={:02x}:{:02x}.{} device=8086:{:04x} error={:?}\n",
                device.bus, device.slot, device.function, device.device_id, error);
            continue;
        }
        match probe(&device) {
            Ok((bar0, status, ibuffs)) => {
                let input_buffer_kib = ibuffs as u8; // IBuffS[7:0].
                let profile_matches = input_buffer_kib == EXPECTED_INPUT_BUFFER_KIB;
                let revision = pci::config_read_u8(device.bus, device.slot, device.function, 0x08);
                crate::log_os::service_important_line(format_args!(
                    "intel-gna: bdf={:02x}:{:02x}.{} device=8086:{:04x} rev={:02x} bar0={:#x} status={:#010x} ibuffs={:#010x} input_buffer_kib={} expected_kib={} gna3_profile_match={}\n",
                    device.bus,
                    device.slot,
                    device.function,
                    device.device_id,
                    revision,
                    bar0,
                    status,
                    ibuffs,
                    input_buffer_kib,
                    EXPECTED_INPUT_BUFFER_KIB,
                    u8::from(profile_matches),
                ));
                if profile_matches {
                    compatible += 1;
                    continue;
                }
            }
            Err(error) => crate::log_warn!(target: "service";
                "intel-gna: probe failed bdf={:02x}:{:02x}.{} device=8086:{:04x} error={}\n",
                device.bus, device.slot, device.function, device.device_id, error),
        }
        pci::release_device_claim(device.bus, device.slot, device.function, PCI_OWNER);
    }
    if matched == 0 {
        log_desktop_config_visibility();
    }
    crate::log_os::service_important_line(format_args!(
        "intel-gna: probe complete matched={} gna3_profile_matches={} owner={}\n",
        matched, compatible, PCI_OWNER,
    ));
}

fn log_desktop_config_visibility() {
    let host_id = pci::config_read_u32(0, 0, 0, 0);
    if host_id as u16 != super::INTEL_VENDOR_ID
        || !matches!(
            (host_id >> 16) as u16,
            ALDER_LAKE_S_HOST_BRIDGE | RAPTOR_LAKE_S_HOST_BRIDGE
        )
    {
        return;
    }
    // Intel documents GNA at device 8, function 0 on both host bridges.
    let id = pci::config_read_u32(0, 8, 0, 0);
    let legacy_id = pci::config_read_u32_legacy(0, 8, 0, 0);
    let device_enable = pci::config_read_u32(0, 0, 0, HOST_BRIDGE_DEVICE_ENABLE);
    let capabilities_b = pci::config_read_u32(0, 0, 0, HOST_BRIDGE_CAPABILITIES_B);
    crate::log_os::service_important_line(format_args!(
        "intel-gna: visibility bdf=00:08.0 config_id={:#010x} legacy_id={:#010x} host_deven={:#010x} d8en={} host_capid0_b={:#010x} gmm_dis={}\n",
        id,
        legacy_id,
        device_enable,
        u8::from(device_enable & DEVICE_8_ENABLE != 0),
        capabilities_b,
        u8::from(capabilities_b & GMM_DISABLE != 0),
    ));
}

fn probe(device: &PciDevice) -> Result<(u64, u32, u32), &'static str> {
    let (bus, slot, function) = (device.bus, device.slot, device.function);
    let id = (u32::from(device.device_id) << 16) | u32::from(device.vendor_id);
    if pci::config_read_u32(bus, slot, function, 0) != id {
        return Err("PCI identity changed after enumeration");
    }
    let pm = pci::find_capability_bdf(bus, slot, function, PCI_POWER_MANAGEMENT)
        .filter(|&offset| offset <= 0xf8)
        .ok_or("PCI power management capability missing or malformed")?;
    let pmcsr = pci::config_read_u16(bus, slot, function, pm + PMCSR_OFFSET);
    if pmcsr == u16::MAX {
        return Err("PCI power state unavailable");
    }
    if pmcsr & PMCSR_STATE_MASK != 0 {
        return Err("PCI function is not in D0");
    }

    let (low, high) = pci::read_bar0_raw(bus, slot, function);
    let high = high.ok_or("BAR0 is not a 64-bit memory BAR")?;
    if low & (BAR0_BYTES as u32 - 1) != BAR0_64_BIT_MEMORY {
        return Err("invalid GNA BAR0 attributes or alignment");
    }
    let bar0 = (u64::from(high) << 32) | u64::from(low & !0xf);
    if bar0 == 0 || x86_64::PhysAddr::try_new(bar0).is_err() {
        return Err("invalid GNA BAR0 address");
    }
    let command = pci::config_read_u16(bus, slot, function, PCI_COMMAND);
    if command == u16::MAX || command & PCI_COMMAND_BUS_MASTER != 0 {
        return Err("PCI command unavailable or bus mastering active");
    }
    let mmio =
        pci::mmio::map_mmio_region_exact(bar0, BAR0_BYTES).map_err(|_| "could not map GNA BAR0")?;
    let decode_disabled = command & PCI_COMMAND_MEMORY == 0;
    if decode_disabled {
        // The zero high half leaves adjacent write-one-to-clear PCI status bits intact.
        pci::config_write_u32(
            bus,
            slot,
            function,
            PCI_COMMAND,
            u32::from(command | PCI_COMMAND_MEMORY),
        );
    }
    let observed = pci::config_read_u16(bus, slot, function, PCI_COMMAND);
    let registers =
        if observed & (PCI_COMMAND_MEMORY | PCI_COMMAND_BUS_MASTER) == PCI_COMMAND_MEMORY {
            // The GNA register aperture is mapped uncached and both offsets are dword-aligned.
            Some(unsafe {
                (
                    read_volatile(mmio.as_ptr().add(STATUS).cast::<u32>()),
                    read_volatile(mmio.as_ptr().add(INPUT_BUFFER_SIZE).cast::<u32>()),
                )
            })
        } else {
            None
        };
    if decode_disabled {
        pci::config_write_u32(bus, slot, function, PCI_COMMAND, u32::from(command));
        if pci::config_read_u16(bus, slot, function, PCI_COMMAND)
            & (PCI_COMMAND_MEMORY | PCI_COMMAND_BUS_MASTER)
            != 0
        {
            return Err("PCI command restore failed");
        }
    }
    let (status, ibuffs) = registers.ok_or("PCI memory-only decode rejected")?;
    if status == u32::MAX || ibuffs == u32::MAX {
        return Err("GNA registers unavailable");
    }
    Ok((bar0, status, ibuffs))
}
