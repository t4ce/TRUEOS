//! Read-only snapshots around genuine recovery and before a manual reset.

use super::{
    Mmio, R8125Adapter, R8125Snapshot, REG_CMD, REG_CONFIG3, REG_INTR_STATUS_8125, REG_MAR0,
    REG_MAR4, REG_MCU, REG_PHYSTAT, REG_RCR, REG_RDSAR, REG_RDSAR_HI, REG_TNPDS, REG_TNPDS_HI, pci,
};
use alloc::string::String;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

const PCI_COMMAND: u16 = 0x04;
const PCI_MEMORY: u16 = 1 << 1;
const BAR_MAP_SIZE: usize = 0x2000;

static ARMED: AtomicBool = AtomicBool::new(false);
static SAW_ZERO_RX_BASE: AtomicBool = AtomicBool::new(false);
static SAW_BAD_MAC: AtomicBool = AtomicBool::new(false);
static SAW_DEFERRED_CHIP_CMD: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
pub(super) struct Registers {
    ms: u64,
    mac: [u8; 6],
    backup: [u8; 6],
    pci_command: u16,
    cmd: u8,
    config3: u8,
    phy: u8,
    mcu: u8,
    isr: u32,
    rx_base: u64,
    tx_base: u64,
    multicast: u64,
    rcr: u32,
}

impl Registers {
    fn read(mmio: &Mmio, pci_command: u16) -> Self {
        unsafe {
            Self {
                ms: trueos_time::Instant::now().as_millis(),
                mac: R8125Adapter::read_hw_mac(mmio),
                backup: R8125Adapter::read_backup_mac(mmio),
                pci_command,
                cmd: mmio.read_u8(REG_CMD),
                config3: mmio.read_u8(REG_CONFIG3),
                phy: mmio.read_u8(REG_PHYSTAT),
                mcu: mmio.read_u8(REG_MCU),
                isr: mmio.read_u32(REG_INTR_STATUS_8125),
                rx_base: read_pair(mmio, REG_RDSAR, REG_RDSAR_HI),
                tx_base: read_pair(mmio, REG_TNPDS, REG_TNPDS_HI),
                multicast: read_pair(mmio, REG_MAR0, REG_MAR4),
                rcr: mmio.read_u32(REG_RCR),
            }
        }
    }

    fn sample(adapter: &R8125Adapter) -> Self {
        Self::read(&adapter.mmio, pci_command(&adapter.pci))
    }
}

impl fmt::Display for Registers {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "ms={} mac={:02x?} backup={:02x?} pci=0x{:04x} cmd=0x{:02x} cfg3=0x{:02x} phy=0x{:02x} mcu=0x{:02x} isr=0x{:08x} rx=0x{:016x} tx=0x{:016x} mar=0x{:016x} rcr=0x{:08x}",
            self.ms,
            self.mac,
            self.backup,
            self.pci_command,
            self.cmd,
            self.config3,
            self.phy,
            self.mcu,
            self.isr,
            self.rx_base,
            self.tx_base,
            self.multicast,
            self.rcr,
        )
    }
}

unsafe fn read_pair(mmio: &Mmio, low: u16, high: u16) -> u64 {
    u64::from(mmio.read_u32(low)) | (u64::from(mmio.read_u32(high)) << 32)
}

fn is_rig_nic(device: &pci::PciDevice) -> bool {
    (device.bus, device.slot, device.function) == (2, 0, 0)
        && (device.vendor_id, device.device_id) == (0x10ec, 0x8125)
}

fn is_rig_snapshot(snapshot: &R8125Snapshot) -> bool {
    (snapshot.revision, snapshot.xid) == (0x05, 0x641)
        && (snapshot.subsystem_vendor, snapshot.subsystem_device) == (0x10ec, 0x0123)
}

fn pci_command(device: &pci::PciDevice) -> u16 {
    pci::config_read_u16(device.bus, device.slot, device.function, PCI_COMMAND)
}

pub(super) fn record_driver_entry(device: &pci::PciDevice) {
    if !is_rig_nic(device) {
        return;
    }
    let command = pci_command(device);
    if command != u16::MAX
        && command & PCI_MEMORY != 0
        && let Ok((2, bar)) = super::find_mmio_bar_phys(device)
        && let Ok(base) = pci::mmio::map_mmio_region_exact(bar, BAR_MAP_SIZE)
    {
        let registers = Registers::read(&Mmio { base }, command);
        crate::log_important!(target: "net"; "rtl8125-watch driver-entry {}\n", registers);
    } else {
        crate::log_important!(target: "net";
            "rtl8125-watch driver-entry BAR2 unavailable pci=0x{:04x}\n", command);
    }
}

pub(super) fn arm(adapter: &R8125Adapter) {
    if is_rig_nic(&adapter.pci)
        && is_rig_snapshot(&adapter.snapshot)
        && !ARMED.swap(true, Ordering::Relaxed)
    {
        crate::log_important!(target: "net"; "rtl8125-watch armed {}\n", Registers::sample(adapter));
    }
}

pub(super) fn begin_recovery(
    adapter: &R8125Adapter,
    reason: &str,
    mac_bad: bool,
    zero_rx_base: bool,
) -> Option<Registers> {
    if !is_rig_nic(&adapter.pci) || !is_rig_snapshot(&adapter.snapshot) {
        return None;
    }
    let first_bad_mac = mac_bad && !SAW_BAD_MAC.swap(true, Ordering::Relaxed);
    let first_zero_rx_base = zero_rx_base && !SAW_ZERO_RX_BASE.swap(true, Ordering::Relaxed);
    if !first_bad_mac && !first_zero_rx_base {
        return None;
    }
    let before = Registers::sample(adapter);
    crate::log_important!(target: "net";
        "rtl8125-watch recovery-before reason={} tx_sub={} tx_rec={} rx_ok={} {}\n",
        reason, adapter.dbg_tx_submitted, adapter.dbg_tx_reclaimed, adapter.dbg_rx_ok, before);
    Some(before)
}

pub(super) fn finish_recovery(adapter: &R8125Adapter, before: Option<Registers>, success: bool) {
    if before.is_some() {
        crate::log_important!(target: "net";
            "rtl8125-watch recovery-after completed={} {}\n", success, Registers::sample(adapter));
    }
}

pub(super) fn record_deferred_chip_cmd(adapter: &R8125Adapter, reason: &str, value: u8) {
    if is_rig_nic(&adapter.pci)
        && is_rig_snapshot(&adapter.snapshot)
        && !SAW_DEFERRED_CHIP_CMD.swap(true, Ordering::Relaxed)
    {
        crate::log_important!(target: "net";
            "rtl8125-watch deferred-chip-cmd reason={} read=0x{:02x} tx_sub={} ms={}\n",
            reason, value, adapter.dbg_tx_submitted, trueos_time::Instant::now().as_millis());
    }
}

pub(in crate::net) fn current(adapter: &R8125Adapter) -> Option<String> {
    if !is_rig_nic(&adapter.pci) || !is_rig_snapshot(&adapter.snapshot) {
        return None;
    }
    let sample = Registers::sample(adapter);
    crate::log_important!(target: "net"; "rtl8125-watch live {}\n", sample);
    Some(alloc::format!(
        "RTL8125 02:00.0 recoveries={} tx_sub={} tx_rec={} rx_ok={}\n\
         ms={} MAC={:02x?} backup={:02x?}\n\
         pci=0x{:04x} cmd=0x{:02x} phy=0x{:02x} mcu=0x{:02x} isr=0x{:08x}\n\
         rx=0x{:016x} tx=0x{:016x}\n\
         mar=0x{:016x} rcr=0x{:08x} cfg3=0x{:02x}",
        adapter.dbg_datapath_recoveries,
        adapter.dbg_tx_submitted,
        adapter.dbg_tx_reclaimed,
        adapter.dbg_rx_ok,
        sample.ms,
        sample.mac,
        sample.backup,
        sample.pci_command,
        sample.cmd,
        sample.phy,
        sample.mcu,
        sample.isr,
        sample.rx_base,
        sample.tx_base,
        sample.multicast,
        sample.rcr,
        sample.config3,
    ))
}
