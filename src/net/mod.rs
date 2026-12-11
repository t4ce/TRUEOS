pub mod adapter;
pub mod core;
pub mod device;
pub mod dhcpv6;
pub mod e1000;
pub mod i226;
pub(crate) mod interrupts;
pub mod iwl4965;
pub mod iwl_ax211;
pub mod iwl_ax201;
pub(crate) mod iwl_ax201_fw;
pub(crate) mod iwl_ax201_transport;
pub(crate) mod iwl_ax201_station;
pub(crate) mod iwl_ax201_wpa2;
pub(crate) mod laptop_profile;
pub mod r8125;
pub mod r8139;
pub mod r8169;
pub mod ring;
mod tcp_tx_queue;
pub mod tls;
pub mod tls_socket;
pub(crate) mod usb;
pub mod vio;
pub mod wifi;
mod wifi_adapter;

use ::core::sync::atomic::{AtomicUsize, Ordering};
use spin::Mutex;
use trueos_wall::packet::{Direction, PacketWall};

use crate::net::core::NetCore;
use crate::net::device::NetDevice;
use crate::net::e1000::E1000Adapter;
use crate::net::i226::I226Adapter;
use crate::net::r8125::R8125Adapter;
use crate::net::r8169::Rtl8169Driver;
use crate::net::ring::NetRing;
use crate::net::vio::VirtioNetAdapter;
use crate::pci::PciDevice;

const RX_DESC_COUNT: usize = 256;
const RX_BUF_SIZE: usize = 2048;
const POLL_BUDGET: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverStatus {
    Unloaded,
    Loading,
    Running,
}

#[derive(Debug, Clone, Copy)]
pub struct DriverInfo {
    pub name: &'static str,
    pub vendor_ids: &'static [(u16, u16)],
}

pub trait Driver {
    fn info(&self) -> &DriverInfo;
    fn probe(&mut self, pci_dev: &PciDevice) -> Result<(), &'static str>;
    fn start(&mut self) -> Result<(), &'static str>;
    fn status(&self) -> DriverStatus;
}

pub trait NetworkDriver: Driver {
    fn link_up(&self) -> bool;
    fn link_speed(&self) -> u32 {
        0
    }
    fn send(&mut self, data: &[u8]) -> Result<(), &'static str>;
    fn receive(&mut self) -> Option<alloc::vec::Vec<u8>>;
    fn poll(&mut self);
}

// Initialize both families and let physical link state select the primary NIC.
const ENABLE_R8125: bool = true;

enum ActiveDevice {
    Usb(usb::UsbNic),
    Wifi(wifi_adapter::WifiNic),
    Virtio(NetCore<VirtioNetAdapter>),
    E1000(NetCore<E1000Adapter>),
    I226(NetCore<I226Adapter>),
    Rtl8169(NetCore<Rtl8169Driver>),
    R8125(NetCore<R8125Adapter>),
}

impl NetDevice for ActiveDevice {
    fn mac(&self) -> [u8; 6] {
        match self {
            ActiveDevice::Virtio(dev) => dev.mac(),
            ActiveDevice::E1000(dev) => dev.mac(),
            ActiveDevice::I226(dev) => dev.mac(),
            ActiveDevice::Rtl8169(dev) => dev.mac(),
            ActiveDevice::R8125(dev) => dev.mac(),
            ActiveDevice::Usb(dev) => dev.mac(),
            ActiveDevice::Wifi(dev) => dev.mac(),
        }
    }

    fn poll_rx(&mut self) -> bool {
        match self {
            ActiveDevice::Virtio(dev) => dev.poll_rx(),
            ActiveDevice::E1000(dev) => dev.poll_rx(),
            ActiveDevice::I226(dev) => dev.poll_rx(),
            ActiveDevice::Rtl8169(dev) => dev.poll_rx(),
            ActiveDevice::R8125(dev) => dev.poll_rx(),
            ActiveDevice::Usb(dev) => dev.poll_rx(),
            ActiveDevice::Wifi(dev) => dev.poll_rx(),
        }
    }

    fn pop_rx(&mut self) -> Option<alloc::vec::Vec<u8>> {
        match self {
            ActiveDevice::Virtio(dev) => dev.pop_rx(),
            ActiveDevice::E1000(dev) => dev.pop_rx(),
            ActiveDevice::I226(dev) => dev.pop_rx(),
            ActiveDevice::Rtl8169(dev) => dev.pop_rx(),
            ActiveDevice::R8125(dev) => dev.pop_rx(),
            ActiveDevice::Usb(dev) => dev.pop_rx(),
            ActiveDevice::Wifi(dev) => dev.pop_rx(),
        }
    }

    fn rx_queue_len(&self) -> usize {
        match self {
            ActiveDevice::Virtio(dev) => dev.rx_queue_len(),
            ActiveDevice::E1000(dev) => dev.rx_queue_len(),
            ActiveDevice::I226(dev) => dev.rx_queue_len(),
            ActiveDevice::Rtl8169(dev) => dev.rx_queue_len(),
            ActiveDevice::R8125(dev) => dev.rx_queue_len(),
            ActiveDevice::Usb(dev) => dev.rx_queue_len(),
            ActiveDevice::Wifi(dev) => dev.rx_queue_len(),
        }
    }

    fn drain_rx_each(&mut self, limit: usize, f: &mut dyn FnMut(alloc::vec::Vec<u8>)) -> usize {
        match self {
            ActiveDevice::Virtio(dev) => dev.drain_rx_each(limit, f),
            ActiveDevice::E1000(dev) => dev.drain_rx_each(limit, f),
            ActiveDevice::I226(dev) => dev.drain_rx_each(limit, f),
            ActiveDevice::Rtl8169(dev) => dev.drain_rx_each(limit, f),
            ActiveDevice::R8125(dev) => dev.drain_rx_each(limit, f),
            ActiveDevice::Usb(dev) => dev.drain_rx_each(limit, f),
            ActiveDevice::Wifi(dev) => dev.drain_rx_each(limit, f),
        }
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), ()> {
        match self {
            ActiveDevice::Virtio(dev) => dev.transmit(frame),
            ActiveDevice::E1000(dev) => dev.transmit(frame),
            ActiveDevice::I226(dev) => dev.transmit(frame),
            ActiveDevice::Rtl8169(dev) => dev.transmit(frame),
            ActiveDevice::R8125(dev) => dev.transmit(frame),
            ActiveDevice::Usb(dev) => dev.transmit(frame),
            ActiveDevice::Wifi(dev) => dev.transmit(frame),
        }
    }

    fn transmit_queued(&mut self, frame: &[u8]) -> Result<(), ()> {
        match self {
            ActiveDevice::Virtio(dev) => dev.transmit_queued(frame),
            ActiveDevice::E1000(dev) => dev.transmit_queued(frame),
            ActiveDevice::I226(dev) => dev.transmit_queued(frame),
            ActiveDevice::Rtl8169(dev) => dev.transmit_queued(frame),
            ActiveDevice::R8125(dev) => dev.transmit_queued(frame),
            ActiveDevice::Usb(dev) => dev.transmit_queued(frame),
            ActiveDevice::Wifi(dev) => dev.transmit_queued(frame),
        }
    }

    fn flush_tx(&mut self) {
        match self {
            ActiveDevice::Virtio(dev) => dev.flush_tx(),
            ActiveDevice::E1000(dev) => dev.flush_tx(),
            ActiveDevice::I226(dev) => dev.flush_tx(),
            ActiveDevice::Rtl8169(dev) => dev.flush_tx(),
            ActiveDevice::R8125(dev) => dev.flush_tx(),
            ActiveDevice::Usb(dev) => dev.flush_tx(),
            ActiveDevice::Wifi(dev) => dev.flush_tx(),
        }
    }

    fn checksum_capabilities(&self) -> smoltcp::phy::ChecksumCapabilities {
        match self {
            ActiveDevice::Virtio(dev) => dev.checksum_capabilities(),
            ActiveDevice::E1000(dev) => dev.checksum_capabilities(),
            ActiveDevice::I226(dev) => dev.checksum_capabilities(),
            ActiveDevice::Rtl8169(dev) => dev.checksum_capabilities(),
            ActiveDevice::R8125(dev) => dev.checksum_capabilities(),
            ActiveDevice::Usb(dev) => dev.checksum_capabilities(),
            ActiveDevice::Wifi(dev) => dev.checksum_capabilities(),
        }
    }

    fn transmit_with(
        &mut self,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> Result<(), ()>,
    ) -> Result<(), ()> {
        match self {
            ActiveDevice::Virtio(dev) => dev.transmit_with(len, fill),
            ActiveDevice::E1000(dev) => dev.transmit_with(len, fill),
            ActiveDevice::I226(dev) => dev.transmit_with(len, fill),
            ActiveDevice::Rtl8169(dev) => dev.transmit_with(len, fill),
            ActiveDevice::R8125(dev) => dev.transmit_with(len, fill),
            ActiveDevice::Usb(dev) => dev.transmit_with(len, fill),
            ActiveDevice::Wifi(dev) => dev.transmit_with(len, fill),
        }
    }

    fn transmit_ready(&mut self) -> bool {
        match self {
            ActiveDevice::Virtio(dev) => dev.transmit_ready(),
            ActiveDevice::E1000(dev) => dev.transmit_ready(),
            ActiveDevice::I226(dev) => dev.transmit_ready(),
            ActiveDevice::Rtl8169(dev) => dev.transmit_ready(),
            ActiveDevice::R8125(dev) => dev.transmit_ready(),
            ActiveDevice::Usb(dev) => dev.transmit_ready(),
            ActiveDevice::Wifi(dev) => dev.transmit_ready(),
        }
    }

    fn link_state(&self) -> crate::net::device::LinkState {
        match self {
            ActiveDevice::Virtio(dev) => dev.link_state(),
            ActiveDevice::E1000(dev) => dev.link_state(),
            ActiveDevice::I226(dev) => dev.link_state(),
            ActiveDevice::Rtl8169(dev) => dev.link_state(),
            ActiveDevice::R8125(dev) => dev.link_state(),
            ActiveDevice::Usb(dev) => dev.link_state(),
            ActiveDevice::Wifi(dev) => dev.link_state(),
        }
    }
}

pub fn device_name_at(index: usize) -> Option<&'static str> {
    // Access DEVICES directly to match on enum variants
    let guard = DEVICES.lock();
    let dev = guard.get(index)?;
    Some(match dev {
        ActiveDevice::Virtio(_) => "Virtio Net",
        ActiveDevice::E1000(_) => "Intel e1000/e1000e",
        ActiveDevice::I226(_) => "Intel I226-V (diagnostic)",
        ActiveDevice::Rtl8169(_) => "Realtek RTL8169/8168",
        ActiveDevice::R8125(_) => "Realtek RTL8125",
        ActiveDevice::Usb(_) => "Realtek RTL8153 USB ECM",
        ActiveDevice::Wifi(nic) => nic.name(),
    })
}

pub fn pci_device_at(index: usize) -> Option<PciDevice> {
    let guard = DEVICES.lock();
    let dev = guard.get(index)?;
    match dev {
        ActiveDevice::Virtio(n) => n.pci_device(),
        ActiveDevice::E1000(n) => n.pci_device(),
        ActiveDevice::I226(n) => n.pci_device(),
        ActiveDevice::Rtl8169(n) => n.pci_device(),
        ActiveDevice::R8125(n) => n.pci_device(),
        ActiveDevice::Usb(_) => None,
        ActiveDevice::Wifi(nic) => Some(nic.pci_device()),
    }
}

/// Hardware identity for either a PCI NIC or the claimed USB ECM NIC.
pub fn device_id_at(index: usize) -> Option<(u16, u16)> {
    {
        let devices = DEVICES.lock();
        if matches!(devices.get(index)?, ActiveDevice::Usb(_)) {
            return Some((0x0bda, 0x8153));
        }
    }
    pci_id_at(index)
}

pub fn pci_id_at(index: usize) -> Option<(u16, u16)> {
    let d = pci_device_at(index)?;
    Some((d.vendor, d.device))
}

pub fn bdf_at(index: usize) -> Option<(u8, u8, u8)> {
    let d = pci_device_at(index)?;
    Some((d.bus, d.slot, d.function))
}

pub fn find_device_by_vidpid(vendor: u16, device: u16) -> Option<usize> {
    let count = device_count();
    for idx in 0..count {
        if device_id_at(idx) == Some((vendor, device)) {
            return Some(idx);
        }
    }
    None
}

pub fn find_device_by_bdf(bus: u8, slot: u8, function: u8) -> Option<usize> {
    let count = device_count();
    for idx in 0..count {
        if bdf_at(idx) == Some((bus, slot, function)) {
            return Some(idx);
        }
    }
    None
}

fn parse_hex_u16(s: &str) -> Option<u16> {
    let s = s.trim();
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    let mut out: u16 = 0;
    for b in s.as_bytes() {
        let v = match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
        out = (out << 4) | v;
    }
    Some(out)
}

fn parse_hex_u8(s: &str) -> Option<u8> {
    let v = parse_hex_u16(s)?;
    if v > u8::MAX as u16 {
        return None;
    }
    Some(v as u8)
}

fn parse_u8_dec_or_hex(s: &str) -> Option<u8> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let has_hex_alpha = s
        .as_bytes()
        .iter()
        .any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'));
    if has_hex_alpha {
        parse_hex_u8(s)
    } else {
        s.parse::<u8>().ok()
    }
}

/// Map an app/service owner string to a NIC index.
///
/// Supported suffix formats (after the last '@'):
/// - `@<index>` (legacy)
/// - `@vvvv:pppp` (PCI or USB vendor:device, hex)
/// - `@bb:dd.f` (PCI bus:slot.function; bus/slot hex, function dec/hex)
pub fn device_index_from_owner(owner: &str) -> Option<usize> {
    let (base, suffix) = owner.rsplit_once('@')?;
    if base.is_empty() || suffix.is_empty() {
        return None;
    }
    let suffix = suffix.trim();

    // Legacy numeric index.
    if suffix.as_bytes().iter().all(|b| b.is_ascii_digit()) {
        return suffix.parse::<usize>().ok();
    }

    // BDF: bb:dd.f
    if let Some((bus_s, rest)) = suffix.split_once(':')
        && let Some((slot_s, func_s)) = rest.split_once('.')
        && let (Some(bus), Some(slot), Some(function)) =
            (parse_hex_u8(bus_s), parse_hex_u8(slot_s), parse_u8_dec_or_hex(func_s))
        && let Some(idx) = find_device_by_bdf(bus, slot, function)
    {
        return Some(idx);
    }

    // VID:PID: vvvv:pppp
    if let Some((vid_s, pid_s)) = suffix.split_once(':')
        && let (Some(vid), Some(pid)) = (parse_hex_u16(vid_s), parse_hex_u16(pid_s))
        && let Some(idx) = find_device_by_vidpid(vid, pid)
    {
        return Some(idx);
    }

    None
}

static DEVICES: Mutex<alloc::vec::Vec<ActiveDevice>> = Mutex::new(alloc::vec::Vec::new());
static PACKET_WALL: Mutex<PacketWall> = Mutex::new(PacketWall::new());
static PRIMARY_DEVICE_INDEX: AtomicUsize = AtomicUsize::new(0);

pub fn init() {
    {
        let mut guard = DEVICES.lock();
        guard.clear();
        *PACKET_WALL.lock() = PacketWall::new();
    }
    PRIMARY_DEVICE_INDEX.store(0, Ordering::Relaxed);

    let mut added: usize = 0;
    let mut dormant_detected: usize = 0;

    // The Intel CNVi function is a real PCI network device, but it is not one
    // of the Ethernet-style ActiveDevice variants below. Probe it separately
    // so enumeration, ownership, and BAR mapping are still exercised.
    // Runtime Wi-Fi admission waits for firmware/NVM to provide a station MAC
    // and for the driver to opt into Ethernet RX/TX. Probe-only devices never
    // appear as usable NICs merely because their BAR was mapped.
    let wifi_pci = crate::pci::with_devices(|devices| {
        devices
            .iter()
            .copied()
            .find(|dev| dev.vendor_id == 0x8086 && matches!(dev.device_id, 0x7A70 | 0xA0F0))
    });
    if let Some(dev) = wifi_pci {
        if wifi::probe_pci(&dev) {
            crate::log_info!(
                target: "net";
                "net/wifi: claimed {:04x}:{:04x} at {:02x}:{:02x}.{} and mapped BAR0\n",
                dev.vendor_id,
                dev.device_id,
                dev.bus,
                dev.slot,
                dev.function
            );
            match wifi::start_scan() {
                Ok(()) => {
                    crate::log_info!(target: "net"; "wifi-probe: initial scan started\n")
                }
                Err(error) => crate::log_warn!(target: "net";
                    "wifi-probe: initial scan failed reason={}\n", error
                ),
            }
        } else {
            crate::log_warn!(
                target: "net";
                "net/wifi: probe failed for {:04x}:{:04x} at {:02x}:{:02x}.{}\n",
                dev.vendor_id,
                dev.device_id,
                dev.bus,
                dev.slot,
                dev.function
            );
        }
    }

    // Ordering matters: most of the stack defaults to device 0 as the primary
    // interface (e.g. `mac_address()` and early boot probes). Prefer virtio in
    // virtualized environments so we get the best-performing/most-reliable NIC
    // without requiring any external run flags.

    for adapter in VirtioNetAdapter::init_all() {
        let ring = NetRing::new(RX_DESC_COUNT, RX_BUF_SIZE, POLL_BUDGET);
        let mut guard = DEVICES.lock();
        guard.push(ActiveDevice::Virtio(NetCore::new(adapter, ring)));
        added += 1;
    }
    for adapter in E1000Adapter::init_all() {
        let ring = NetRing::new(RX_DESC_COUNT, RX_BUF_SIZE, POLL_BUDGET);
        let mut guard = DEVICES.lock();
        guard.push(ActiveDevice::E1000(NetCore::new(adapter, ring)));
        added += 1;
    }
    for adapter in Rtl8169Driver::init_all() {
        let ring = NetRing::new(RX_DESC_COUNT, RX_BUF_SIZE, POLL_BUDGET);
        let mut guard = DEVICES.lock();
        guard.push(ActiveDevice::Rtl8169(NetCore::new(adapter, ring)));
        added += 1;
    }

    for adapter in I226Adapter::init_all() {
        let ring = NetRing::new(RX_DESC_COUNT, RX_BUF_SIZE, POLL_BUDGET);
        let mut guard = DEVICES.lock();
        guard.push(ActiveDevice::I226(NetCore::new(adapter, ring)));
        added += 1;
    }

    if ENABLE_R8125 {
        for mut adapter in R8125Adapter::init_all() {
            let ring = NetRing::new(RX_DESC_COUNT, RX_BUF_SIZE, POLL_BUDGET);
            let mut guard = DEVICES.lock();
            adapter.configure_irq(guard.len());
            guard.push(ActiveDevice::R8125(NetCore::new(adapter, ring)));
            added += 1;
        }
    }

    if crate::log_os::flags::BOOT_INFO_LOGS {
        for dev in r8139::detect_all() {
            dormant_detected += 1;
            crate::log_info!(target: "net";
                "net: detected rtl8139 bdf={:02x}:{:02x}.{} vid={:04x} did={:04x} (not wired)\n",
                dev.bus,
                dev.slot,
                dev.function,
                dev.vendor_id,
                dev.device_id
            );
        }
    }

    // Prefer a link-up device as primary so swapping cables between ports
    // doesn't strand the stack on a permanently link-down dev0.
    if added != 0 {
        let mut chosen: usize = 0;
        {
            let guard = DEVICES.lock();
            for (idx, dev) in guard.iter().enumerate() {
                if dev.link_state().up {
                    chosen = idx;
                    break;
                }
            }
        }
        PRIMARY_DEVICE_INDEX.store(chosen, Ordering::Relaxed);
        if crate::log_os::flags::BOOT_INFO_LOGS {
            crate::log_info!(target: "net"; "net: primary={} (link-up preference)\n", chosen);
        }
    }

    if added == 0 {
        if crate::log_os::flags::BOOT_INFO_LOGS {
            if dormant_detected == 0 {
                crate::log_info!(target: "net"; "net: no supported NIC detected.\n");
            } else {
                crate::log_info!(target: "net";
                    "net: no supported NIC detected; {} rtl candidate(s) present but not wired.\n",
                    dormant_detected
                );
            }
        }
    } else {
        if crate::log_os::flags::BOOT_INFO_LOGS {
            crate::log_info!(target: "net"; "net: detected {} NIC(s)\n", added);

            // Device inventory helps interpret logs like "tx-batch dev=0".
            let count = device_count();
            for idx in 0..count {
                let name = device_name_at(idx).unwrap_or("?");
                let link_up = link_state_at(idx).map(|ls| ls.up as u8).unwrap_or(0);
                let bdf = bdf_at(idx);
                if let Some((bus, slot, func)) = bdf {
                    crate::log_info!(target: "net";
                        "net: dev{} {} bdf={:02x}:{:02x}.{} link_up={}\n",
                        idx,
                        name,
                        bus,
                        slot,
                        func,
                        link_up
                    );
                } else {
                    crate::log_info!(target: "net"; "net: dev{} {} bdf=? link_up={}\n", idx, name, link_up);
                }
            }
        }
    }

    if crate::log_os::flags::BOOT_INFO_LOGS {
        crate::log_info!(target: "net";
            "net: hint: prefer virtio-net in QEMU (e.g. -netdev user,id=net0,hostfwd=tcp::4245-:4245 -device virtio-net-pci,netdev=net0)\n"
        );
    }
}

pub fn poll_at(index: usize) -> bool {
    const STALL_WARN_MS: u64 = 10;

    let lock_started_ms = trueos_time::Instant::now().as_millis();
    let mut guard = DEVICES.lock();
    let lock_acquired_ms = trueos_time::Instant::now().as_millis();
    let lock_wait_ms = lock_acquired_ms.saturating_sub(lock_started_ms);

    let Some(dev) = guard.get_mut(index) else {
        return false;
    };
    let driver_started_ms = trueos_time::Instant::now().as_millis();
    let busy = dev.poll_rx();
    let driver_finished_ms = trueos_time::Instant::now().as_millis();
    let driver_poll_ms = driver_finished_ms.saturating_sub(driver_started_ms);
    drop(guard);

    #[cfg(rtl8125_pxe_wedge_probe)]
    r8125::pxe_wedge_probe::report_to_console();
    if lock_wait_ms >= STALL_WARN_MS {
        crate::log_warn!(
            target: "net";
            "net-poll-path: DEVICE LOCK STALL dev={} wait_ms={} at_ms={}\n",
            index,
            lock_wait_ms,
            lock_acquired_ms
        );
    }
    if driver_poll_ms >= STALL_WARN_MS {
        crate::log_warn!(
            target: "net";
            "net-poll-path: DRIVER POLL STALL dev={} elapsed_ms={} started_ms={} finished_ms={} busy={}\n",
            index,
            driver_poll_ms,
            driver_started_ms,
            driver_finished_ms,
            busy as u8
        );
    }

    busy
}

pub(crate) fn irq_supported_at(index: usize) -> bool {
    interrupts::is_ready(index)
}

pub(crate) fn mask_irq_at(index: usize) {
    interrupts::mask(index);
}

pub(crate) fn mask_and_ack_irq_at(index: usize) {
    interrupts::mask_and_ack(index);
}

/// Drain/rearm handshake. Descriptor readiness closes the race where a DMA
/// completion is visible before its interrupt status has reached the CPU.
pub(crate) fn rearm_irq_at(index: usize) -> bool {
    let descriptor_pending = || {
        let mut devices = DEVICES.lock();
        match devices.get_mut(index) {
            Some(ActiveDevice::R8125(device)) => device.adapter_mut().irq_work_pending(),
            _ => false,
        }
    };
    if descriptor_pending() {
        interrupts::mask(index);
        return true;
    }
    if interrupts::rearm(index) {
        return true;
    }
    if descriptor_pending() {
        interrupts::mask(index);
        return true;
    }
    false
}

pub(crate) fn poll_r8125_q1_at(index: usize) -> usize {
    let mut devices = DEVICES.lock();
    match devices.get_mut(index) {
        Some(ActiveDevice::R8125(dev)) => dev.adapter_mut().poll_rx_q1(),
        _ => 0,
    }
}

pub(crate) fn rearm_irq_q1_at(index: usize) -> bool {
    let descriptor_pending = || {
        let mut devices = DEVICES.lock();
        match devices.get_mut(index) {
            Some(ActiveDevice::R8125(device)) => device.adapter_mut().irq_q1_work_pending(),
            _ => false,
        }
    };
    if descriptor_pending() {
        interrupts::mask_q1(index);
        return true;
    }
    if interrupts::rearm_q1(index) {
        return true;
    }
    if descriptor_pending() {
        interrupts::mask_q1(index);
        return true;
    }
    false
}

pub fn drain_rx_packets_each_at(
    index: usize,
    limit: usize,
    f: &mut dyn FnMut(alloc::vec::Vec<u8>),
) -> usize {
    with_device_at(index, |dev| {
        let now_secs = trueos_time::Instant::now().as_secs();
        let mut wall = PACKET_WALL.lock();
        let mut admitted = 0;
        dev.drain_rx_each(limit, &mut |packet| {
            if wall.allows_frame(index, Direction::Inbound, &packet, now_secs) {
                f(packet);
                admitted += 1;
            } else {
                ring::recycle_rx_buf(packet);
            }
        });
        admitted
    })
    .unwrap_or(0)
}

pub fn rx_pending_at(index: usize) -> usize {
    with_device_at(index, |dev| dev.rx_queue_len()).unwrap_or(0)
}

pub fn link_state_at(index: usize) -> Option<crate::net::device::LinkState> {
    with_device_at(index, |dev| dev.link_state())
}

pub fn transmit_batch_at(index: usize, packets: impl Iterator<Item = alloc::vec::Vec<u8>>) {
    with_device_at(index, |dev| {
        let link_up = dev.link_state().up;
        if !link_up {
            for pkt in packets {
                crate::net::ring::recycle_packet_buf(pkt);
            }
            return;
        }

        let mut ok_count: u32 = 0;
        let mut err_count: u32 = 0;
        let now_secs = trueos_time::Instant::now().as_secs();
        let mut wall = PACKET_WALL.lock();
        for pkt in packets {
            if wall.allows_frame(index, Direction::Outbound, &pkt, now_secs) {
                match dev.transmit_queued(&pkt) {
                    Ok(()) => ok_count = ok_count.saturating_add(1),
                    Err(()) => err_count = err_count.saturating_add(1),
                }
            }
            // TX path copies into device DMA buffers for all current NICs, so we can
            // immediately recycle the Vec backing storage.
            crate::net::ring::recycle_packet_buf(pkt);
        }
        if ok_count != 0 {
            dev.flush_tx();
        }

        // If this ever triggers, the stack is producing frames but the NIC backend
        // is rejecting them (most commonly: TX ring full / wedged DMA).
        if err_count != 0 {
            crate::log_warn!(target: "net"; "net: tx-batch dev={} ok={} err={}\n", index, ok_count, err_count);
        }
    });
}

pub fn transmit_ready_at(index: usize) -> bool {
    with_device_at(index, |dev| dev.transmit_ready()).unwrap_or(false)
}

pub(crate) fn checksum_capabilities_at(index: usize) -> smoltcp::phy::ChecksumCapabilities {
    with_device_at(index, |dev| dev.checksum_capabilities()).unwrap_or_default()
}

pub(crate) fn r8125_offload_stats_at(index: usize) -> Option<r8125::R8125OffloadStats> {
    let mut devices = DEVICES.lock();
    match devices.get_mut(index) {
        Some(ActiveDevice::R8125(dev)) => Some(dev.adapter_mut().offload_stats()),
        _ => None,
    }
}

pub fn transmit_with_at(
    index: usize,
    len: usize,
    fill: &mut dyn FnMut(&mut [u8]),
) -> Result<(), ()> {
    with_device_at(index, |dev| {
        let now_secs = trueos_time::Instant::now().as_secs();
        let mut wall = PACKET_WALL.lock();
        dev.transmit_with(len, &mut |frame| {
            fill(frame);
            if wall.allows_frame(index, Direction::Outbound, frame, now_secs) {
                Ok(())
            } else {
                Err(())
            }
        })
    })
    .unwrap_or(Err(()))
}

pub fn mac_address_at(index: usize) -> Option<[u8; 6]> {
    with_device_at(index, |dev| Some(dev.mac())).flatten()
}

#[cfg(rtl8125_pxe_recovery_watch)]
pub(crate) fn r8125_live_watch() -> Option<alloc::string::String> {
    let mut devices = DEVICES.lock();
    devices.iter_mut().find_map(|device| match device {
        ActiveDevice::R8125(device) => r8125::pxe_recovery_watch::current(device.adapter_mut()),
        _ => None,
    })
}

pub fn device_count() -> usize {
    DEVICES.lock().len()
}

pub fn default_device_index() -> usize {
    if device_count() == 0 { 0 } else { 0 }
}

pub fn primary_device_index() -> usize {
    let count = device_count();
    if count == 0 {
        return 0;
    }
    let idx = PRIMARY_DEVICE_INDEX.load(Ordering::Relaxed);
    idx.min(count - 1)
}

fn with_device_at<R>(index: usize, f: impl FnOnce(&mut dyn NetDevice) -> R) -> Option<R> {
    let mut guard = DEVICES.lock();
    let dev = guard.get_mut(index)?;
    Some(f(dev))
}

pub(crate) fn set_esp32_rtp_multicast_at(index: usize, enabled: bool) {
    if let Some(ActiveDevice::R8125(dev)) = DEVICES.lock().get_mut(index) {
        dev.adapter_mut().set_esp32_rtp_multicast(enabled);
    }
}

pub(crate) fn register_usb_nic(nic: usb::UsbNic) -> Result<usize, &'static str> {
    let mut devices = DEVICES.lock();
    if devices.len() >= adapter::MAX_NET_DEVICES {
        return Err("network device capacity");
    }
    let index = devices.len();
    devices.push(ActiveDevice::Usb(nic));
    Ok(index)
}

/// Keep a working primary NIC; adopt a late USB NIC when the current one is down.
pub(crate) fn prefer_link_up_device(index: usize) {
    let devices = DEVICES.lock();
    let current = PRIMARY_DEVICE_INDEX.load(Ordering::Relaxed);
    if devices
        .get(current)
        .is_some_and(|device| device.link_state().up)
    {
        return;
    }
    if devices
        .get(index)
        .is_some_and(|device| device.link_state().up)
    {
        PRIMARY_DEVICE_INDEX.store(index, Ordering::Relaxed);
    }
}

/// Admit one firmware-backed Wi-Fi station to the normal TCP/IP device list.
/// Caller must drop the radio lock before entering the global NIC lock.
pub(crate) fn register_wifi_nic(nic: wifi_adapter::WifiNic) -> Result<usize, &'static str> {
    let mut devices = DEVICES.lock();
    if let Some(index) = devices.iter().position(|device| matches!(device, ActiveDevice::Wifi(_))) {
        return Ok(index);
    }
    if devices.len() >= adapter::MAX_NET_DEVICES {
        return Err("network device capacity");
    }
    let index = devices.len();
    devices.push(ActiveDevice::Wifi(nic));
    Ok(index)
}
