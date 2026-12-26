//! Realtek RTL8169/8168/8111 Gigabit Ethernet Driver
//!
//! Full driver for Realtek RTL8169-family NICs.
//! Supports QEMU `-device rtl8139` (8139C+/8169 compatible mode).
//!
//! Features:
//! - MMIO register access (volatile)
//! - TX/RX descriptor rings (C+ mode)
//! - Link detection
//! - MAC address read
//! - Polled packet send/receive

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use alloc::vec;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

use super::{Driver, DriverInfo, DriverStatus, NetworkDriver};
use crate::mmio::{MmioReg, MmioRegion, MmioValue, Readable, RoReg, RwReg, WoReg, Writable};
use crate::net::core::VendorAdapter;
use crate::net::device::LinkState;
use crate::net::ring::NetRing;
use crate::pci::PciDevice;

#[inline]
fn phys_addr_of(virt: u64) -> u64 {
    crate::phys::virt_to_phys_checked(virt as *const u8)
        .unwrap_or_else(|| virt.wrapping_sub(crate::limine::hhdm_offset().unwrap_or(0)))
}

#[inline]
fn map_mmio(phys: u64, size: usize) -> Result<MmioRegion, &'static str> {
    crate::pci::mmio::map_mmio_window_exact(phys, size)
        .map_err(|_| "Failed to map RTL8169 MMIO")
}

// ============================================================================
// RTL8169 Typed MMIO Register Descriptors
// ============================================================================

const REG_MAC0: RoReg<u32> = RoReg::new(0x00); // MAC address bytes 0-3
const REG_MAC4: RoReg<u32> = RoReg::new(0x04); // MAC address bytes 4-5
const REG_TNPDS: WoReg<u32> = WoReg::new(0x20); // TX Normal Priority Descriptors (lo)
const REG_TNPDS_HI: WoReg<u32> = WoReg::new(0x24); // TX Normal Priority Descriptors (hi)
const REG_CMD: RwReg<u8> = RwReg::new(0x37); // Command register (8-bit)
const REG_TPPOLL: WoReg<u8> = WoReg::new(0x38); // TX Priority Polling (8-bit)
const REG_IMR: WoReg<u16> = WoReg::new(0x3C); // Interrupt Mask Register (16-bit)
const REG_ISR: RwReg<u16> = RwReg::new(0x3E); // Interrupt Status Register (16-bit, W1C)
const REG_TX_CONFIG: WoReg<u32> = WoReg::new(0x40); // TX Configuration
const REG_RX_CONFIG: WoReg<u32> = WoReg::new(0x44); // RX Configuration
const REG_9346CR: WoReg<u8> = WoReg::new(0x50); // 93C46 Command Register (8-bit)
const REG_PHY_STATUS: RoReg<u32> = RoReg::new(0x6C); // PHY Status
const REG_RX_MAX_SIZE: WoReg<u16> = WoReg::new(0xDA); // RX Max Packet Size (16-bit)
const REG_CPCR: WoReg<u16> = WoReg::new(0xE0); // C+ Command Register (16-bit)
const REG_RDSAR: WoReg<u32> = WoReg::new(0xE4); // RX Descriptor Start Address (lo)
const REG_RDSAR_HI: WoReg<u32> = WoReg::new(0xE8); // RX Descriptor Start Address (hi)
const REG_ETH_TX_EARLY: WoReg<u8> = WoReg::new(0xEC); // Early TX threshold (8-bit)

// ============================================================================
// Register Bit Definitions
// ============================================================================

// CMD register (0x37)
const CMD_RESET: u8 = 0x10;
const CMD_RX_ENABLE: u8 = 0x08;
const CMD_TX_ENABLE: u8 = 0x04;

// TPPOLL register (0x38)
const TPPOLL_NPQ: u8 = 0x40; // Normal Priority Queue polling

// Interrupt bits (IMR/ISR)
const INT_ROK: u16 = 0x0001; // RX OK
const INT_TOK: u16 = 0x0004; // TX OK
const INT_LINK_CHG: u16 = 0x0020; // Link change
const INT_RX_OVERFLOW: u16 = 0x0010;
const INT_ALL: u16 = INT_ROK | INT_TOK | INT_LINK_CHG | INT_RX_OVERFLOW;

// TX Config
const TX_CFG_IFG: u32 = 0x03 << 24; // Inter-frame gap (standard)
const TX_CFG_DMA_BURST: u32 = 0x07 << 8; // max DMA burst (unlimited)

// RX Config
const RX_CFG_APM: u32 = 1 << 1; // Accept Physical Match
const RX_CFG_AM: u32 = 1 << 2; // Accept Multicast
const RX_CFG_AB: u32 = 1 << 3; // Accept Broadcast
const RX_CFG_DMA_BURST: u32 = 0x07 << 8; // Max DMA burst
const RX_CFG_NO_THRESHOLD: u32 = 0x07 << 13; // No FIFO threshold

// C+ Command Register
const CPCR_RX_CHKSUM: u16 = 1 << 5;
const CPCR_PCI_MUL_RW: u16 = 1 << 3;

// 93C46 Command Register (unlock/lock config)
const CFG_9346_UNLOCK: u8 = 0xC0;
const CFG_9346_LOCK: u8 = 0x00;

// PHY Status register (0x6C)
const PHY_STATUS_LINK: u32 = 0x02;
const PHY_STATUS_1000M: u32 = 0x10;
const PHY_STATUS_100M: u32 = 0x08;
const PHY_STATUS_10M: u32 = 0x04;

// ============================================================================
// Descriptor Format (C+ mode, 16 bytes each)
// ============================================================================

const NUM_RX_DESC: usize = 64;
const NUM_TX_DESC: usize = 64;
const RX_BUFFER_SIZE: usize = 2048;

// Descriptor flags (first u32: opts1)
const DESC_OWN: u32 = 1 << 31; // Owned by NIC
const DESC_EOR: u32 = 1 << 30; // End of Ring
const DESC_FS: u32 = 1 << 29; // First Segment
const DESC_LS: u32 = 1 << 28; // Last Segment

/// RTL8169 C+ mode descriptor (16 bytes, 256-byte aligned ring recommended)
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Descriptor {
    opts1: u32,  // OWN | EOR | FS | LS | length
    opts2: u32,  // VLAN tag, offload flags
    buf_lo: u32, // buffer physical address low
    buf_hi: u32, // buffer physical address high
}

impl Default for Descriptor {
    fn default() -> Self {
        Self {
            opts1: 0,
            opts2: 0,
            buf_lo: 0,
            buf_hi: 0,
        }
    }
}

// ============================================================================
// RTL8169 Driver
// ============================================================================

pub struct Rtl8169Driver {
    status: DriverStatus,
    pci: Option<PciDevice>,
    mmio: Option<MmioRegion>,
    mac: [u8; 6],

    // Descriptor rings
    rx_descs: Vec<Descriptor>,
    tx_descs: Vec<Descriptor>,
    rx_buffers: Vec<Vec<u8>>,
    tx_buffers: Vec<Vec<u8>>,

    // Ring indices
    rx_cur: usize,
    tx_cur: usize,

    // Statistics
    tx_packets: AtomicU64,
    rx_packets: AtomicU64,
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    tx_errors: AtomicU64,
    rx_errors: AtomicU64,

    // State
    link_up: AtomicBool,
    initialized: AtomicBool,
    ring: Option<*mut NetRing>,
}

impl Rtl8169Driver {
    pub fn new() -> Self {
        Self {
            status: DriverStatus::Unloaded,
            pci: None,
            mmio: None,
            mac: [0x52, 0x54, 0x00, 0x81, 0x69, 0x00],
            rx_descs: Vec::new(),
            tx_descs: Vec::new(),
            rx_buffers: Vec::new(),
            tx_buffers: Vec::new(),
            rx_cur: 0,
            tx_cur: 0,
            tx_packets: AtomicU64::new(0),
            rx_packets: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            tx_errors: AtomicU64::new(0),
            rx_errors: AtomicU64::new(0),
            link_up: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            ring: None,
        }
    }

    pub fn init_all() -> Vec<Self> {
        let mut out = Vec::new();
        for dev in detect_all() {
            let mut driver = Self::new();
            match driver.probe(&dev) {
                Ok(()) => out.push(driver),
                Err(err) => {
                    crate::log_warn!(
                        target: "net";
                        "net/r8169: init failed for {:02x}:{:02x}.{} vid={:04x} did={:04x}: {}\n",
                        dev.bus,
                        dev.slot,
                        dev.function,
                        dev.vendor_id,
                        dev.device_id,
                        err
                    );
                }
            }
        }
        out
    }

    // ---- Typed MMIO register helpers ----

    #[inline]
    fn read_reg<T: MmioValue + Default, A: Readable>(&self, reg: MmioReg<T, A>) -> T {
        self.mmio
            .as_ref()
            .map_or_else(T::default, |mmio| mmio.read(reg))
    }

    #[inline]
    fn write_reg<T: MmioValue, A: Writable>(&self, reg: MmioReg<T, A>, val: T) {
        if let Some(mmio) = &self.mmio {
            mmio.write(reg, val);
        }
    }

    /// Convert virtual address to physical (HHDM)
    fn virt_to_phys(virt: u64) -> u64 {
        phys_addr_of(virt)
    }

    /// Software reset — set CMD.Reset, wait for it to clear
    fn reset(&self) {
        crate::log_trace!(target: "net"; "rtl8169: Resetting controller...\n");

        self.write_reg(REG_CMD, CMD_RESET);

        // Wait up to 100ms for reset to complete
        for _ in 0..10_000 {
            if self.read_reg(REG_CMD) & CMD_RESET == 0 {
                crate::log_trace!(target: "net"; "rtl8169: Reset complete\n");
                return;
            }
            for _ in 0..1000 {
                core::hint::spin_loop();
            }
        }

        crate::log_info!(target: "net"; "rtl8169: Reset timeout - continuing anyway\n");
    }

    /// Read MAC address from registers 0x00-0x05
    fn read_mac(&mut self) {
        let lo = self.read_reg(REG_MAC0);
        let hi = self.read_reg(REG_MAC4);

        self.mac[0] = (lo >> 0) as u8;
        self.mac[1] = (lo >> 8) as u8;
        self.mac[2] = (lo >> 16) as u8;
        self.mac[3] = (lo >> 24) as u8;
        self.mac[4] = (hi >> 0) as u8;
        self.mac[5] = (hi >> 8) as u8;

        // Fallback if MAC is all zeros (QEMU default)
        if self.mac == [0; 6] {
            self.mac = [0x52, 0x54, 0x00, 0x12, 0x81, 0x69];
        }
    }

    /// Unlock 93C46 config registers
    fn unlock_config(&self) {
        self.write_reg(REG_9346CR, CFG_9346_UNLOCK);
    }

    /// Lock 93C46 config registers
    fn lock_config(&self) {
        self.write_reg(REG_9346CR, CFG_9346_LOCK);
    }

    /// Initialize RX descriptor ring and buffers
    fn init_rx(&mut self) {
        crate::log_trace!(
            target: "net";
            "rtl8169: Initializing RX ring ({} descriptors)\n",
            NUM_RX_DESC
        );

        self.rx_descs = vec![Descriptor::default(); NUM_RX_DESC];
        self.rx_buffers = Vec::with_capacity(NUM_RX_DESC);

        for i in 0..NUM_RX_DESC {
            let buffer = vec![0u8; RX_BUFFER_SIZE];
            let phys = Self::virt_to_phys(buffer.as_ptr() as u64);

            let mut flags = DESC_OWN | (RX_BUFFER_SIZE as u32 & 0x3FFF);
            if i == NUM_RX_DESC - 1 {
                flags |= DESC_EOR; // Mark end of ring
            }

            self.rx_descs[i].opts1 = flags;
            self.rx_descs[i].opts2 = 0;
            self.rx_descs[i].buf_lo = phys as u32;
            self.rx_descs[i].buf_hi = (phys >> 32) as u32;

            self.rx_buffers.push(buffer);
        }

        // Write RX descriptor ring address
        let ring_phys = Self::virt_to_phys(self.rx_descs.as_ptr() as u64);
        self.write_reg(REG_RDSAR, ring_phys as u32);
        self.write_reg(REG_RDSAR_HI, (ring_phys >> 32) as u32);

        self.rx_cur = 0;
    }

    /// Initialize TX descriptor ring and buffers
    fn init_tx(&mut self) {
        crate::log_trace!(
            target: "net";
            "rtl8169: Initializing TX ring ({} descriptors)\n",
            NUM_TX_DESC
        );

        self.tx_descs = vec![Descriptor::default(); NUM_TX_DESC];
        self.tx_buffers = Vec::with_capacity(NUM_TX_DESC);

        for i in 0..NUM_TX_DESC {
            let buffer = vec![0u8; RX_BUFFER_SIZE];

            let mut flags = 0u32;
            if i == NUM_TX_DESC - 1 {
                flags |= DESC_EOR; // Mark end of ring
            }

            self.tx_descs[i].opts1 = flags;
            self.tx_descs[i].opts2 = 0;

            let phys = Self::virt_to_phys(buffer.as_ptr() as u64);
            self.tx_descs[i].buf_lo = phys as u32;
            self.tx_descs[i].buf_hi = (phys >> 32) as u32;

            self.tx_buffers.push(buffer);
        }

        // Write TX descriptor ring address
        let ring_phys = Self::virt_to_phys(self.tx_descs.as_ptr() as u64);
        self.write_reg(REG_TNPDS, ring_phys as u32);
        self.write_reg(REG_TNPDS_HI, (ring_phys >> 32) as u32);

        self.tx_cur = 0;
    }

    /// Configure and enable the NIC
    fn enable(&mut self) {
        // Unlock config
        self.unlock_config();

        // C+ mode: enable PCI multiple read/write, checksum offload
        let cpcr = CPCR_PCI_MUL_RW | CPCR_RX_CHKSUM;
        self.write_reg(REG_CPCR, cpcr);

        // Set RX max packet size
        self.write_reg(REG_RX_MAX_SIZE, RX_BUFFER_SIZE as u16);

        // TX config: standard IFG, max DMA burst
        self.write_reg(REG_TX_CONFIG, TX_CFG_IFG | TX_CFG_DMA_BURST);

        // RX config: accept broadcast + physical match + multicast, max DMA burst
        let rxcfg = RX_CFG_APM | RX_CFG_AB | RX_CFG_AM | RX_CFG_DMA_BURST | RX_CFG_NO_THRESHOLD;
        self.write_reg(REG_RX_CONFIG, rxcfg);

        // Set early TX threshold
        self.write_reg(REG_ETH_TX_EARLY, 0x3F);

        // Lock config
        self.lock_config();

        // Enable RX and TX
        self.write_reg(REG_CMD, CMD_RX_ENABLE | CMD_TX_ENABLE);

        // Enable interrupts (all relevant)
        self.write_reg(REG_IMR, INT_ALL);

        crate::log_info!(target: "net"; "rtl8169: Controller enabled (RX+TX)\n");
    }

    /// Check and update link status
    fn check_link(&mut self) {
        let phy = self.read_reg(REG_PHY_STATUS);
        let up = phy & PHY_STATUS_LINK != 0;
        self.link_up.store(up, Ordering::SeqCst);

        if up {
            let speed = if phy & PHY_STATUS_1000M != 0 {
                1000
            } else if phy & PHY_STATUS_100M != 0 {
                100
            } else {
                10
            };
            crate::log_info!(target: "net"; "rtl8169: Link up at {} Mbps\n", speed);
        }
    }

    fn poll_rx_ring(&mut self) {
        <Self as NetworkDriver>::poll(self);

        let Some(ring_ptr) = self.ring else {
            return;
        };

        let mut processed = 0usize;
        while processed < NUM_RX_DESC {
            let Some(packet) = <Self as NetworkDriver>::receive(self) else {
                break;
            };
            // SAFETY: `ring_ptr` was bound by the owning `NetDevice` and
            // `poll_rx` runs under the device mutex without aliasing `ring_ptr`.
            unsafe {
                if (*ring_ptr).push_rx_packet(&packet).is_err() {
                    self.rx_errors.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
            processed += 1;
        }
    }
}

// SAFETY: `Rtl8169Driver` owns its descriptor vectors and mapped `MmioRegion`,
// and is accessed exclusively under the network device mutex.
unsafe impl Send for Rtl8169Driver {}

// ============================================================================
// Driver trait implementation
// ============================================================================

impl Driver for Rtl8169Driver {
    fn info(&self) -> &DriverInfo {
        &DRIVER_INFO
    }

    fn probe(&mut self, pci_device: &PciDevice) -> Result<(), &'static str> {
        self.status = DriverStatus::Loading;
        self.pci = Some(*pci_device);

        crate::log_info!(
            target: "net";
            "rtl8169: Probing {:04X}:{:04X}\n",
            pci_device.vendor_id,
            pci_device.device_id
        );

        // Enable PCI bus mastering (DMA) and memory space access
        crate::pci::enable_mem_and_bus_master(pci_device.bus, pci_device.slot, pci_device.function);

        // Get BAR0 (MMIO)
        let bar0 = pci_device.bar_address(0).ok_or("No BAR0")?;
        if bar0 == 0 {
            return Err("BAR0 is zero");
        }

        // Map MMIO (256 bytes is the standard register space)
        const RTL8169_MMIO_SIZE: usize = 4096;
        let mmio = map_mmio(bar0, RTL8169_MMIO_SIZE).map_err(|e| {
            crate::log_warn!(target: "net"; "rtl8169: map_mmio failed: {}\n", e);
            e
        })?;
        let mmio_virt = mmio.addr();
        self.mmio = Some(mmio);

        crate::log_info!(
            target: "net";
            "rtl8169: MMIO: phys={:#x} virt={:#x}\n",
            bar0,
            mmio_virt
        );

        // Reset
        self.reset();

        // Read MAC address
        self.read_mac();

        // Initialize descriptor rings
        self.init_rx();
        self.init_tx();

        // Configure and enable
        self.enable();

        // Check link
        self.check_link();

        self.initialized.store(true, Ordering::SeqCst);
        self.status = DriverStatus::Running;

        crate::log_info!(
            target: "net";
            "rtl8169: MAC: {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}\n",
            self.mac[0],
            self.mac[1],
            self.mac[2],
            self.mac[3],
            self.mac[4],
            self.mac[5]
        );

        Ok(())
    }

    fn start(&mut self) -> Result<(), &'static str> {
        self.status = DriverStatus::Running;
        Ok(())
    }

    fn status(&self) -> DriverStatus {
        self.status
    }
}

impl VendorAdapter for Rtl8169Driver {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn poll_rx(&mut self) {
        self.poll_rx_ring();
    }

    fn pop_rx(&mut self) -> Option<Vec<u8>> {
        <Self as NetworkDriver>::receive(self)
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), ()> {
        <Self as NetworkDriver>::send(self, frame).map_err(|_| ())
    }

    fn link_state(&self) -> LinkState {
        LinkState {
            up: <Self as NetworkDriver>::link_up(self),
            speed_mbps: <Self as NetworkDriver>::link_speed(self),
            full_duplex: false,
        }
    }

    fn pci_device(&self) -> Option<PciDevice> {
        self.pci
    }

    fn bind_ring(&mut self, ring: *mut NetRing) {
        self.ring = Some(ring);
    }
}

// ============================================================================
// NetworkDriver trait implementation
// ============================================================================

impl NetworkDriver for Rtl8169Driver {
    fn link_up(&self) -> bool {
        if let Some(mmio) = &self.mmio {
            mmio.read(REG_PHY_STATUS) & PHY_STATUS_LINK != 0
        } else {
            self.link_up.load(Ordering::Relaxed)
        }
    }

    fn link_speed(&self) -> u32 {
        let Some(mmio) = &self.mmio else {
            return 0;
        };
        let phy = mmio.read(REG_PHY_STATUS);
        if phy & PHY_STATUS_1000M != 0 {
            1000
        } else if phy & PHY_STATUS_100M != 0 {
            100
        } else if phy & PHY_STATUS_10M != 0 {
            10
        } else {
            0
        }
    }

    fn send(&mut self, data: &[u8]) -> Result<(), &'static str> {
        if !self.initialized.load(Ordering::Relaxed) {
            return Err("Driver not initialized");
        }
        if !<Self as NetworkDriver>::link_up(self) {
            return Err("Link down");
        }
        if data.len() > RX_BUFFER_SIZE {
            return Err("Packet too large");
        }
        if data.len() < 14 {
            return Err("Packet too small");
        }

        let idx = self.tx_cur;

        // Wait for descriptor to become available (OWN bit cleared by NIC)
        let mut timeout = 10_000;
        let desc: *mut Descriptor = &mut self.tx_descs[idx];
        // SAFETY: `desc` points to `self.tx_descs[idx]` (16-byte aligned, live DMA slot).
        while unsafe { read_volatile(core::ptr::addr_of!((*desc).opts1)) } & DESC_OWN != 0 {
            timeout -= 1;
            if timeout == 0 {
                self.tx_errors.fetch_add(1, Ordering::Relaxed);
                return Err("TX timeout — descriptor still owned by NIC");
            }
            core::hint::spin_loop();
        }

        // Observe device completion before reusing the descriptor and buffer.
        fence(Ordering::Acquire);

        // Copy packet data to TX buffer
        let buffer = &mut self.tx_buffers[idx];
        buffer[..data.len()].copy_from_slice(data);

        // Update descriptor physical address (buffer may have moved)
        let phys = Self::virt_to_phys(buffer.as_ptr() as u64);
        // SAFETY: `OWN` was observed cleared above, so the driver owns `desc` fields.
        unsafe {
            write_volatile(core::ptr::addr_of_mut!((*desc).buf_lo), phys as u32);
            write_volatile(core::ptr::addr_of_mut!((*desc).buf_hi), (phys >> 32) as u32);
        }

        // Set descriptor flags: OWN + FS + LS + length (+ EOR if last)
        let mut flags = DESC_OWN | DESC_FS | DESC_LS | (data.len() as u32 & 0x3FFF);
        if idx == NUM_TX_DESC - 1 {
            flags |= DESC_EOR;
        }
        // SAFETY: `desc` points to `self.tx_descs[idx]`; `opts1` is written last after Release fence.
        unsafe {
            write_volatile(core::ptr::addr_of_mut!((*desc).opts2), 0);
            // Publish ownership only after packet bytes and descriptor fields.
            fence(Ordering::Release);
            write_volatile(core::ptr::addr_of_mut!((*desc).opts1), flags);
        }
        fence(Ordering::Release);

        // Notify NIC: poll TX normal priority queue
        self.write_reg(REG_TPPOLL, TPPOLL_NPQ);

        // Advance ring index
        self.tx_cur = (self.tx_cur + 1) % NUM_TX_DESC;

        self.tx_packets.fetch_add(1, Ordering::Relaxed);
        self.tx_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);

        Ok(())
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        if !self.initialized.load(Ordering::Relaxed) {
            return None;
        }

        let idx = self.rx_cur;
        let desc: *const Descriptor = &self.rx_descs[idx];
        // SAFETY: `desc` points to `self.rx_descs[idx]` (16-byte aligned, live DMA slot).
        let opts1 = unsafe { read_volatile(core::ptr::addr_of!((*desc).opts1)) };

        // Check if NIC has released this descriptor (OWN bit cleared)
        if opts1 & DESC_OWN != 0 {
            return None;
        }

        // Read DMA packet bytes only after observing device completion.
        fence(Ordering::Acquire);

        // Check for first+last segment (we only support single-segment packets)
        if opts1 & (DESC_FS | DESC_LS) != (DESC_FS | DESC_LS) {
            // Multi-descriptor packet — reclaim and skip
            self.rx_errors.fetch_add(1, Ordering::Relaxed);
            self.reclaim_rx(idx);
            return None;
        }

        // Extract packet length (bits 0..13, minus 4 for CRC)
        let length = (opts1 & 0x3FFF) as usize;
        if length < 4 || length > RX_BUFFER_SIZE {
            self.rx_errors.fetch_add(1, Ordering::Relaxed);
            self.reclaim_rx(idx);
            return None;
        }

        let pkt_len = length - 4; // Strip CRC
        if pkt_len == 0 {
            self.reclaim_rx(idx);
            return None;
        }

        // Copy packet data
        let packet = self.rx_buffers[idx][..pkt_len].to_vec();

        // Reclaim descriptor
        self.reclaim_rx(idx);

        self.rx_packets.fetch_add(1, Ordering::Relaxed);
        self.rx_bytes.fetch_add(pkt_len as u64, Ordering::Relaxed);

        Some(packet)
    }

    fn poll(&mut self) {
        if !self.initialized.load(Ordering::Relaxed) {
            return;
        }

        // Read and acknowledge interrupt status
        let isr = self.read_reg(REG_ISR);
        if isr != 0 {
            self.write_reg(REG_ISR, isr); // Clear by writing back
        }

        // Update link status on link change
        if isr & INT_LINK_CHG != 0 {
            let phy = self.read_reg(REG_PHY_STATUS);
            self.link_up
                .store(phy & PHY_STATUS_LINK != 0, Ordering::SeqCst);
        }
    }
}

impl Rtl8169Driver {
    /// Reclaim an RX descriptor back to the NIC
    fn reclaim_rx(&mut self, idx: usize) {
        let mut flags = DESC_OWN | (RX_BUFFER_SIZE as u32 & 0x3FFF);
        if idx == NUM_RX_DESC - 1 {
            flags |= DESC_EOR;
        }
        let desc: *mut Descriptor = &mut self.rx_descs[idx];
        // SAFETY: `desc` points to `self.rx_descs[idx]`; `opts1` is written last after Release fence.
        unsafe {
            write_volatile(core::ptr::addr_of_mut!((*desc).opts2), 0);
            // Finish consuming the packet before returning ownership to the NIC.
            fence(Ordering::Release);
            write_volatile(core::ptr::addr_of_mut!((*desc).opts1), flags);
        }
        self.rx_cur = (self.rx_cur + 1) % NUM_RX_DESC;
    }
}

// ============================================================================
// Driver Info & Registration
// ============================================================================

const DRIVER_INFO: DriverInfo = DriverInfo {
    name: "rtl8169",
    vendor_ids: &[
        (0x10EC, 0x8169), // RTL8169
        (0x10EC, 0x8168), // RTL8168/8111
        (0x10EC, 0x8161), // RTL8169SC
        (0x10EC, 0x8136), // RTL8101E/8102E
    ],
};

pub fn detect_all() -> Vec<PciDevice> {
    let mut out = Vec::new();
    crate::pci::with_devices(|list| {
        for dev in list {
            let supported = DRIVER_INFO
                .vendor_ids
                .iter()
                .any(|&(vendor, device)| dev.vendor_id == vendor && dev.device_id == device);
            if supported && dev.class == crate::pci::class::NETWORK {
                out.push(*dev);
            }
        }
    });
    out
}
