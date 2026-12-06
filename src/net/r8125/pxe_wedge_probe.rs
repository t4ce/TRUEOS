//! One-shot test of recovery from the RX ring and filter loss seen on the rig.

use super::{
    CFG9346_LOCK, CFG9346_UNLOCK, CMD_RST, CMD_RX_EN, CMD_TX_EN, Mmio, R8125Adapter,
    RCR_DRIVER_OWNED_MASK, REG_CFG9346, REG_CMD, REG_INTR_MASK_8125, REG_MAR0, REG_MAR4,
    REG_PHYSTAT, REG_RCR, REG_RDSAR, REG_RDSAR_HI, REG_THPDS, REG_THPDS_HI, REG_TNPDS,
    REG_TNPDS_HI, pci,
};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const PCI_COMMAND: u16 = 0x04;
const PCI_MEMORY: u16 = 1 << 1;
const PCI_MASTER: u16 = 1 << 2;
const PCIE_CAPABILITY: u8 = 0x10;
const PCIE_DEVICE_STATUS: u16 = 0x0a;
const PCIE_TRANSACTIONS_PENDING: u16 = 1 << 5;
const PHY_LINK_UP: u8 = 1 << 1;
const ENGINES: u8 = CMD_RX_EN | CMD_TX_EN;

static ATTEMPTED: AtomicBool = AtomicBool::new(false);
static DATAPATH_PAUSED: AtomicBool = AtomicBool::new(false);
static CONSOLE_RESULT: AtomicU8 = AtomicU8::new(0);

struct Registers {
    mac: [u8; 6],
    backup: [u8; 6],
    cmd: u8,
    rx_base: u64,
    tx_base: u64,
    tx_high_priority_base: u64,
    multicast: u64,
    rcr: u32,
}

impl Registers {
    fn read(mmio: &Mmio) -> Self {
        unsafe {
            Self {
                mac: R8125Adapter::read_hw_mac(mmio),
                backup: R8125Adapter::read_backup_mac(mmio),
                cmd: mmio.read_u8(REG_CMD),
                rx_base: read_pair(mmio, REG_RDSAR, REG_RDSAR_HI),
                tx_base: read_pair(mmio, REG_TNPDS, REG_TNPDS_HI),
                tx_high_priority_base: read_pair(mmio, REG_THPDS, REG_THPDS_HI),
                multicast: read_pair(mmio, REG_MAR0, REG_MAR4),
                rcr: mmio.read_u32(REG_RCR),
            }
        }
    }

    fn matches_driver(&self, adapter: &R8125Adapter) -> bool {
        self.mac == adapter.mac
            && !R8125Adapter::mac_is_invalid(self.mac)
            && self.cmd & (CMD_RST | ENGINES) == ENGINES
            && self.rx_base == adapter.rx_desc_phys
            && self.tx_base == adapter.tx_desc_phys
            && self.tx_high_priority_base == adapter.tx_desc_phys
            && self.multicast == adapter.snapshot.multicast_hash
            && (self.rcr ^ adapter.snapshot.rcr) & RCR_DRIVER_OWNED_MASK == 0
    }

    fn log(&self, phase: &str, pci_command: u16) {
        crate::log_important!(target: "net";
            "net/r8125: pxe-wedge-probe phase={} bdf=02:00.0 ms={} mac={:02x?} backup={:02x?} chip_cmd=0x{:02x} pci_cmd=0x{:04x} rdsar=0x{:016x} tnpds=0x{:016x} thpds=0x{:016x} mar=0x{:016x} rcr=0x{:08x}\n",
            phase, trueos_time::Instant::now().as_millis(), self.mac, self.backup, self.cmd,
            pci_command, self.rx_base, self.tx_base, self.tx_high_priority_base,
            self.multicast, self.rcr);
    }
}

unsafe fn read_pair(mmio: &Mmio, low: u16, high: u16) -> u64 {
    u64::from(mmio.read_u32(low)) | (u64::from(mmio.read_u32(high)) << 32)
}

pub(super) fn poll_allowed(adapter: &mut R8125Adapter) -> bool {
    let device = adapter.pci;
    let snapshot = adapter.snapshot;
    if (device.bus, device.slot, device.function) != (2, 0, 0)
        || (device.vendor_id, device.device_id) != (0x10ec, 0x8125)
        || (snapshot.revision, snapshot.xid) != (0x05, 0x641)
        || (snapshot.subsystem_vendor, snapshot.subsystem_device) != (0x10ec, 0x0123)
    {
        return true;
    }
    if ATTEMPTED.load(Ordering::Relaxed) {
        return !DATAPATH_PAUSED.load(Ordering::Relaxed);
    }
    let phy = unsafe { adapter.mmio.read_u8(REG_PHYSTAT) };
    if phy == u8::MAX || phy & PHY_LINK_UP == 0 || ATTEMPTED.swap(true, Ordering::Relaxed) {
        return true;
    }

    match inject_and_recover(adapter) {
        Ok(()) => CONSOLE_RESULT.store(1, Ordering::Release),
        Err(reason) => {
            crate::log_error!(target: "net";
                "net/r8125: pxe-wedge-probe phase=failed reason={}\n", reason);
            CONSOLE_RESULT.store(2, Ordering::Release);
        }
    }
    let paused = DATAPATH_PAUSED.load(Ordering::Relaxed);
    if paused {
        adapter.dbg_tx_quarantined = true;
    }
    !paused
}

pub(in crate::net) fn report_to_console() {
    let message = match CONSOLE_RESULT.swap(0, Ordering::AcqRel) {
        1 => "RTL8125 PXE test recovered. Ready for manual reset.",
        2 => "RTL8125 PXE test failed. See kernel log.",
        _ => return,
    };
    crate::shell3::MatrixSlots::echo_default(alloc::string::String::from(message));
    crate::uart1_com1::write_bytes(message.as_bytes());
    crate::uart1_com1::write_bytes(b"\n");
}

fn inject_and_recover(adapter: &mut R8125Adapter) -> Result<(), &'static str> {
    let pci::PciDevice {
        bus,
        slot,
        function,
        ..
    } = adapter.pci;
    let pcie = pci::find_capability_bdf(bus, slot, function, PCIE_CAPABILITY)
        .filter(|offset| *offset <= 0xf0)
        .ok_or("PCIe device status unavailable")?;
    let command = pci::config_read_u16(bus, slot, function, PCI_COMMAND);
    let before = Registers::read(&adapter.mmio);
    before.log("before", command);
    if command == u16::MAX
        || command & (PCI_MEMORY | PCI_MASTER) != (PCI_MEMORY | PCI_MASTER)
        || !before.matches_driver(adapter)
        || unsafe { adapter.mmio.read_u32(REG_INTR_MASK_8125) } != 0
    {
        return Err("baseline datapath or PCI command did not match");
    }

    unsafe { adapter.mmio.write_u8(REG_CMD, 0) };
    let dma_off = command & !PCI_MASTER;
    // Write only Command. A zero high half leaves PCI Status W1C bits alone.
    pci::config_write_u32(bus, slot, function, PCI_COMMAND, u32::from(dma_off));
    let stopped = crate::wait::spin_until_timeout_no_exec(10, || {
        let cmd = unsafe { adapter.mmio.read_u8(REG_CMD) };
        let status = pci::config_read_u16(bus, slot, function, pcie + PCIE_DEVICE_STATUS);
        cmd & (CMD_RST | ENGINES) == 0
            && status != u16::MAX
            && status & PCIE_TRANSACTIONS_PENDING == 0
    });
    if !stopped || pci::config_read_u16(bus, slot, function, PCI_COMMAND) != dma_off {
        // No register state has been cleared. Resume only if the PCI command and
        // hardware status can be read back safely.
        pci::config_write_u32(bus, slot, function, PCI_COMMAND, u32::from(command));
        if pci::config_read_u16(bus, slot, function, PCI_COMMAND) == command
            && (unsafe { adapter.mmio.read_u8(REG_CMD) } & CMD_RST) == 0
        {
            unsafe { adapter.mmio.write_u8(REG_CMD, ENGINES) };
        }
        return Err("could not quiesce PCI DMA");
    }

    // The historic capture did not retain the multicast value. Clearing MAR
    // produces the observed filter mismatch without touching either MAC.
    DATAPATH_PAUSED.store(true, Ordering::Relaxed);
    unsafe {
        adapter.mmio.write_u8(REG_CFG9346, CFG9346_UNLOCK);
        adapter.mmio.write_u32(REG_RDSAR, 0);
        adapter.mmio.write_u32(REG_RDSAR_HI, 0);
        adapter.mmio.write_u32(REG_MAR0, 0);
        adapter.mmio.write_u32(REG_MAR4, 0);
        adapter.mmio.write_u8(REG_CFG9346, CFG9346_LOCK);
    }
    let injected = Registers::read(&adapter.mmio);
    injected.log("injected", dma_off);
    if injected.mac != before.mac || injected.backup != before.backup {
        return Err("station registers changed during injection; DMA remains off");
    }
    let reproduced = injected.rx_base == 0
        && injected.multicast == 0
        && before.multicast != 0
        && injected.tx_base == before.tx_base
        && injected.tx_high_priority_base == before.tx_high_priority_base;

    adapter.recover_datapath_if_needed("pxe-wedge-probe");
    let recovered = Registers::read(&adapter.mmio);
    recovered.log("recovered", dma_off);
    if recovered.backup != before.backup || !recovered.matches_driver(adapter) {
        return Err("recovery readback did not match; DMA remains off");
    }

    pci::config_write_u32(bus, slot, function, PCI_COMMAND, u32::from(command));
    if pci::config_read_u16(bus, slot, function, PCI_COMMAND) != command {
        return Err("could not restore the PCI command");
    }
    let ready = Registers::read(&adapter.mmio);
    if ready.backup != before.backup || !ready.matches_driver(adapter) {
        pci::config_write_u32(bus, slot, function, PCI_COMMAND, u32::from(dma_off));
        ready.log("changed-after-dma-enable", command);
        return Err("datapath changed after restoring DMA");
    }
    DATAPATH_PAUSED.store(false, Ordering::Relaxed);
    if !reproduced {
        return Err("injected readback did not match the captured fault");
    }
    ready.log("ready-for-manual-reset", command);
    Ok(())
}
