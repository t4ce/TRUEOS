//! One RTL8125B MSI route with task-owned RX/TX processing.
//!
//! The ISR only masks/acknowledges owned causes and publishes readiness. It
//! takes no network/device mutex and never allocates or polls an executor.

use atomic_waker::AtomicWaker;
use core::{future::poll_fn, sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering}, task::Poll};
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame};

mod registers;
use registers::Registers;

pub(crate) const NETWORK_VECTOR: u8 = 0x45;
pub(crate) const NETWORK_VECTOR_Q1: u8 = 0x46;
const _: () = {
    assert!(NETWORK_VECTOR != crate::chronos::CHRONOS_TIMER_VECTOR);
    assert!(NETWORK_VECTOR != crate::remote_work_wake::REMOTE_WORK_WAKE_VECTOR);
    assert!(NETWORK_VECTOR != crate::hv::control_kick::LIFECYCLE_KICK_VECTOR);
    assert!(NETWORK_VECTOR != crate::live_update::RENDEZVOUS_VECTOR);
    assert!(NETWORK_VECTOR != crate::intel::interrupts::GRAPHICS_VECTOR);
    assert!(NETWORK_VECTOR_Q1 != crate::chronos::CHRONOS_TIMER_VECTOR);
    assert!(NETWORK_VECTOR_Q1 != crate::remote_work_wake::REMOTE_WORK_WAKE_VECTOR);
    assert!(NETWORK_VECTOR_Q1 != crate::hv::control_kick::LIFECYCLE_KICK_VECTOR);
    assert!(NETWORK_VECTOR_Q1 != crate::live_update::RENDEZVOUS_VECTOR);
    assert!(NETWORK_VECTOR_Q1 != crate::intel::interrupts::GRAPHICS_VECTOR);
    assert!(NETWORK_VECTOR_Q1 != NETWORK_VECTOR);
};
static CONFIGURING: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);
static FAULTED: AtomicBool = AtomicBool::new(false);
static DEVICE: AtomicUsize = AtomicUsize::new(usize::MAX);
static MMIO: AtomicUsize = AtomicUsize::new(0);
static PCI_BUS: AtomicU8 = AtomicU8::new(0);
static PCI_SLOT: AtomicU8 = AtomicU8::new(0);
static PCI_FUNCTION: AtomicU8 = AtomicU8::new(0);
static LAPIC_DEST: AtomicU32 = AtomicU32::new(0);
static USING_MSIX: AtomicBool = AtomicBool::new(false);
static MSIX_CAP: AtomicU16 = AtomicU16::new(0);
static MSIX_TABLE_ENTRIES: AtomicUsize = AtomicUsize::new(0);
static MSIX_BIR: AtomicU8 = AtomicU8::new(0);
static MSIX_TABLE_OFFSET: AtomicUsize = AtomicUsize::new(0);
static MSIX_TABLE_VIRT: AtomicUsize = AtomicUsize::new(0);
static USING_ISR_V2: AtomicBool = AtomicBool::new(false);
static Q1_OWNER_ACTIVE: AtomicBool = AtomicBool::new(false);
static Q1_CPU_SLOT: AtomicU32 = AtomicU32::new(u32::MAX);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static WAKER: AtomicWaker = AtomicWaker::new();
static Q1_GENERATION: AtomicU64 = AtomicU64::new(0);
static Q1_WAKER: AtomicWaker = AtomicWaker::new();
static INTERRUPTS: AtomicU64 = AtomicU64::new(0);
static Q1_INTERRUPTS: AtomicU64 = AtomicU64::new(0);
static REARM_RACES: AtomicU64 = AtomicU64::new(0);
static Q1_REARM_RACES: AtomicU64 = AtomicU64::new(0);
static LAST_STATUS: AtomicUsize = AtomicUsize::new(0);
static Q1_LAST_STATUS: AtomicUsize = AtomicUsize::new(0);
static HANDLERS: AtomicUsize = AtomicUsize::new(0);
static Q1_HANDLERS: AtomicUsize = AtomicUsize::new(0);
static Q1_SPURIOUS: AtomicU64 = AtomicU64::new(0);

struct Mmio(usize);
impl Registers for Mmio {
    fn read(&mut self, offset: usize) -> u32 {
        unsafe { core::ptr::read_volatile((self.0 + offset) as *const u32) }
    }
    fn write(&mut self, offset: usize, value: u32) {
        unsafe { core::ptr::write_volatile((self.0 + offset) as *mut u32, value) }
    }
}

pub(crate) fn interrupt_install(idt: &mut InterruptDescriptorTable) {
    idt[NETWORK_VECTOR].set_handler_fn(network_isr);
    idt[NETWORK_VECTOR_Q1].set_handler_fn(network_isr_q1);
}

fn interrupts_unowned(bus: u8, slot: u8, function: u8) -> bool {
    if crate::pci::config_read_u16(bus, slot, function, 0x06) & (1 << 4) == 0 {
        return false;
    }
    let mut capability = u16::from(crate::pci::config_read_u8(bus, slot, function, 0x34) & !3);
    for _ in 0..48 {
        if !(0x40..0x100).contains(&capability) {
            break;
        }
        let kind = crate::pci::config_read_u8(bus, slot, function, capability);
        let control = crate::pci::config_read_u16(bus, slot, function, capability + 2);
        if (kind == 0x05 && (control & 1) != 0) || (kind == 0x11 && (control & (1 << 15)) != 0) {
            return false;
        }
        capability = u16::from(crate::pci::config_read_u8(bus, slot, function, capability + 1) & !3);
    }
    true
}

fn available_msi(bus: u8, slot: u8, function: u8) -> Option<u16> {
    if crate::pci::config_read_u16(bus, slot, function, 0x06) & (1 << 4) == 0 { return None; }
    let mut capability = u16::from(crate::pci::config_read_u8(bus, slot, function, 0x34) & !3);
    let mut msi = None;
    for _ in 0..48 {
        if !(0x40..0x100).contains(&capability) { break; }
        let kind = crate::pci::config_read_u8(bus, slot, function, capability);
        let control = crate::pci::config_read_u16(bus, slot, function, capability + 2);
        if kind == 0x05 {
            if control & 1 != 0 { return None; }
            msi = Some(capability);
        } else if kind == 0x11 && control & (1 << 15) != 0 { return None; }
        capability = u16::from(crate::pci::config_read_u8(bus, slot, function, capability + 1) & !3);
    }
    msi
}

/// Initialization is serialized before network tasks are published. Only the
/// physical 10ec:8125 rev05 path is admitted; other NICs retain their poller.
/// An enabled MSI/MSI-X belonging to another owner is never taken over.
pub(crate) fn configure_r8125(
    index: usize,
    bus: u8,
    slot: u8,
    function: u8,
    mmio: usize,
    multi_queue: bool,
) -> bool {
    if is_ready(index) { return true; }
    if mmio == 0 || index >= super::adapter::MAX_NET_DEVICES
        || crate::pci::config_read_u32(bus, slot, function, 0) != 0x8125_10ec
        || crate::pci::config_read_u8(bus, slot, function, 8) != 5
        || READY.load(Ordering::Acquire)
        || CONFIGURING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err()
    { return false; }
    let admitted = configure(index, bus, slot, function, mmio, multi_queue);
    CONFIGURING.store(false, Ordering::Release);
    if !admitted {
        crate::log_warn!(target: "net";
            "net/irq: RTL8125 route unavailable dev={} bdf={:02x}:{:02x}.{} fallback=polled\n", index, bus, slot, function);
    }
    admitted
}

fn configure(index: usize, bus: u8, slot: u8, function: u8, mmio: usize, multi_queue: bool) -> bool {
    if !interrupts_unowned(bus, slot, function) {
        return false;
    }
    let Some(destination) = crate::percpu::cpu_slots().iter().find(|cpu| cpu.slot == 0)
        .map(|cpu| cpu.lapic_id).filter(|id| *id <= u8::MAX as u32) else { return false; };
    let mut registers = Mmio(mmio);
    if registers.read(registers::MASK) != 0 { return false; }
    registers::mask(&mut registers);
    DEVICE.store(index, Ordering::Release);
    MMIO.store(mmio, Ordering::Release);
    PCI_BUS.store(bus, Ordering::Release);
    PCI_SLOT.store(slot, Ordering::Release);
    PCI_FUNCTION.store(function, Ordering::Release);
    LAPIC_DEST.store(destination, Ordering::Release);
    USING_ISR_V2.store(false, Ordering::Release);
    Q1_OWNER_ACTIVE.store(false, Ordering::Release);
    Q1_CPU_SLOT.store(u32::MAX, Ordering::Release);

    let msix_entries = crate::pci::msix_capability_info(bus, slot, function)
        .map(|(_, entries, _, _)| entries)
        .unwrap_or(0);
    if multi_queue
        && msix_entries >= 22
        && let Some(info) = crate::pci::enable_msix(
            bus,
            slot,
            function,
            &[
                (0, NETWORK_VECTOR, destination),
                (1, NETWORK_VECTOR_Q1, destination),
                (16, NETWORK_VECTOR, destination),
                (21, NETWORK_VECTOR, destination),
            ],
        )
    {
        registers::mask(&mut registers);
        registers.write(registers::STATUS, u32::MAX);
        registers.write(registers::IMR_V2_CLEAR, u32::MAX);
        registers.write(registers::ISR_V2, u32::MAX);
        unsafe {
            core::ptr::write_volatile(
                (mmio + registers::INT_CFG0_8125) as *mut u8,
                registers::INT_CFG0_ENABLE_8125,
            );
        }
        let int_cfg0_rb = unsafe {
            core::ptr::read_volatile((mmio + registers::INT_CFG0_8125) as *const u8)
        };
        let imr_v2_rb = registers.read(registers::IMR_V2_SET);
        USING_MSIX.store(true, Ordering::Release);
        USING_ISR_V2.store(true, Ordering::Release);
        MSIX_CAP.store(info.cap, Ordering::Release);
        MSIX_TABLE_ENTRIES.store(info.table_entries, Ordering::Release);
        MSIX_BIR.store(info.bir, Ordering::Release);
        MSIX_TABLE_OFFSET.store(info.table_offset, Ordering::Release);
        MSIX_TABLE_VIRT.store(info.table_virt, Ordering::Release);
        READY.store(true, Ordering::Release);
        crate::log_important!(target: "net";
            "net/irq: RTL8125 MSI-X v2 owned dev={} bdf={:02x}:{:02x}.{} entries={} bir={} off=0x{:x} q0_vec=0x{:02x} q1_vec=0x{:02x} int_cfg0=0x{:02x} imr_v2_rb=0x{:08x} q0_mask=0x{:08x} q1_mask=0x{:08x}\n",
            index, bus, slot, function, info.table_entries, info.bir, info.table_offset,
            NETWORK_VECTOR, NETWORK_VECTOR_Q1, int_cfg0_rb, imr_v2_rb,
            registers::V2_Q0_EVENTS, registers::V2_Q1_EVENTS);
        return true;
    }

    if let Some(info) = crate::pci::enable_msix(bus, slot, function, &[(0, NETWORK_VECTOR, destination)]) {
        USING_MSIX.store(true, Ordering::Release);
        MSIX_CAP.store(info.cap, Ordering::Release);
        MSIX_TABLE_ENTRIES.store(info.table_entries, Ordering::Release);
        MSIX_BIR.store(info.bir, Ordering::Release);
        MSIX_TABLE_OFFSET.store(info.table_offset, Ordering::Release);
        MSIX_TABLE_VIRT.store(info.table_virt, Ordering::Release);
        READY.store(true, Ordering::Release);
        crate::log_important!(target: "net";
            "net/irq: RTL8125 MSI-X owned dev={} bdf={:02x}:{:02x}.{} entries={} bir={} off=0x{:x} vector=0x{:02x} destination={} mask=0x{:02x}\n",
            index, bus, slot, function, info.table_entries, info.bir, info.table_offset, NETWORK_VECTOR, destination, registers::OWNED_EVENTS);
        return true;
    }

    let Some(capability) = available_msi(bus, slot, function) else {
        MMIO.store(0, Ordering::Release);
        DEVICE.store(usize::MAX, Ordering::Release);
        return false;
    };
    let command = crate::pci::config_read_u16(bus, slot, function, 0x04);
    let control = crate::pci::config_read_u16(bus, slot, function, capability + 2);
    let address = crate::pci::config_read_u32(bus, slot, function, capability + 4);
    let is_64 = control & (1 << 7) != 0;
    let high = if is_64 { crate::pci::config_read_u32(bus, slot, function, capability + 8) } else { 0 };
    let data_offset = if is_64 { 12 } else { 8 };
    let data = crate::pci::config_read_u16(bus, slot, function, capability + data_offset);
    if !crate::pci::enable_single_msi(bus, slot, function, NETWORK_VECTOR, destination) {
        crate::pci::config_write_u16(bus, slot, function, capability + 2, control & !1);
        crate::pci::config_write_u32(bus, slot, function, capability + 4, address);
        if is_64 { crate::pci::config_write_u32(bus, slot, function, capability + 8, high); }
        crate::pci::config_write_u16(bus, slot, function, capability + data_offset, data);
        crate::pci::config_write_u16(bus, slot, function, 0x04, command);
        MMIO.store(0, Ordering::Release);
        DEVICE.store(usize::MAX, Ordering::Release);
        return false;
    }
    USING_MSIX.store(false, Ordering::Release);
    // Leave masked until the service's initial descriptor drain and rearm.
    READY.store(true, Ordering::Release);
    crate::log_info!(target: "net";
        "net/irq: RTL8125 MSI owned dev={} bdf={:02x}:{:02x}.{} vector=0x{:02x} destination={} mask=0x{:02x} scheduling=deferred-rx-tx\n",
        index, bus, slot, function, NETWORK_VECTOR, destination, registers::OWNED_EVENTS);
    true
}

/// Retarget an admitted RTL8125B interrupt route to the AP LAPIC owning the
/// queue service task. Delivery stays masked until the service task drains and rearms.
pub(crate) fn retarget_r8125_cpu(index: usize, cpu_slot: u32) -> Option<u32> {
    if !is_ready(index) || is_faulted(index) {
        return None;
    }
    let lapic_id = crate::percpu::cpu_slots()
        .iter()
        .find(|cpu| cpu.slot == cpu_slot)
        .map(|cpu| cpu.lapic_id)
        .filter(|id| *id <= u8::MAX as u32)?;
    let mmio = MMIO.load(Ordering::Acquire);
    if mmio == 0 {
        return None;
    }
    let bus = PCI_BUS.load(Ordering::Acquire);
    let slot = PCI_SLOT.load(Ordering::Acquire);
    let function = PCI_FUNCTION.load(Ordering::Acquire);
    registers::mask(&mut Mmio(mmio));
    if USING_MSIX.load(Ordering::Acquire) {
        let info = crate::pci::MsixInfo {
            cap: MSIX_CAP.load(Ordering::Acquire),
            table_entries: MSIX_TABLE_ENTRIES.load(Ordering::Acquire),
            bir: MSIX_BIR.load(Ordering::Acquire),
            table_offset: MSIX_TABLE_OFFSET.load(Ordering::Acquire),
            table_virt: MSIX_TABLE_VIRT.load(Ordering::Acquire),
        };
        if USING_ISR_V2.load(Ordering::Acquire) {
            registers::mask_v2(&mut Mmio(mmio), registers::V2_Q0_EVENTS);
            for entry in [0usize, 16usize, 21usize] {
                if !crate::pci::retarget_msix_entry(&info, entry, NETWORK_VECTOR, lapic_id) {
                    return None;
                }
            }
            LAPIC_DEST.store(lapic_id, Ordering::Release);
            crate::log_important!(target: "net";
                "net/irq: RTL8125 MSI-X retargeted dev={} q=0 entries=0,16,21 cpu_slot={} lapic={} vector=0x{:02x}\n",
                index, cpu_slot, lapic_id, NETWORK_VECTOR);
            return Some(lapic_id);
        }
        if !crate::pci::retarget_msix_entry(&info, 0, NETWORK_VECTOR, lapic_id) {
            return None;
        }
        LAPIC_DEST.store(lapic_id, Ordering::Release);
        crate::log_important!(target: "net";
            "net/irq: RTL8125 MSI-X retargeted dev={} entry=0 cpu_slot={} lapic={} vector=0x{:02x}\n",
            index, cpu_slot, lapic_id, NETWORK_VECTOR);
        return Some(lapic_id);
    }
    if !crate::pci::enable_single_msi(bus, slot, function, NETWORK_VECTOR, lapic_id) {
        return None;
    }
    LAPIC_DEST.store(lapic_id, Ordering::Release);
    crate::log_important!(target: "net";
        "net/irq: RTL8125 MSI retargeted dev={} cpu_slot={} lapic={} vector=0x{:02x}\n",
        index, cpu_slot, lapic_id, NETWORK_VECTOR);
    Some(lapic_id)
}

/// Retarget RX queue 1 MSI-X entry 1 to a distinct AP LAPIC owning `net_r8125_q1_task`.
pub(crate) fn retarget_r8125_q1_cpu(index: usize, cpu_slot: u32) -> Option<u32> {
    if !is_ready(index) || is_faulted(index) || !USING_MSIX.load(Ordering::Acquire) || !USING_ISR_V2.load(Ordering::Acquire) {
        return None;
    }
    let lapic_id = crate::percpu::cpu_slots()
        .iter()
        .find(|cpu| cpu.slot == cpu_slot)
        .map(|cpu| cpu.lapic_id)
        .filter(|id| *id <= u8::MAX as u32)?;
    let mmio = MMIO.load(Ordering::Acquire);
    if mmio == 0 {
        return None;
    }
    registers::mask_v2(&mut Mmio(mmio), registers::V2_Q1_EVENTS);
    let info = crate::pci::MsixInfo {
        cap: MSIX_CAP.load(Ordering::Acquire),
        table_entries: MSIX_TABLE_ENTRIES.load(Ordering::Acquire),
        bir: MSIX_BIR.load(Ordering::Acquire),
        table_offset: MSIX_TABLE_OFFSET.load(Ordering::Acquire),
        table_virt: MSIX_TABLE_VIRT.load(Ordering::Acquire),
    };
    if !crate::pci::retarget_msix_entry(&info, 1, NETWORK_VECTOR_Q1, lapic_id) {
        return None;
    }
    Q1_CPU_SLOT.store(cpu_slot, Ordering::Release);
    Q1_OWNER_ACTIVE.store(true, Ordering::Release);
    crate::log_important!(target: "net";
        "net/irq: RTL8125 MSI-X retargeted dev={} q=1 entry=1 cpu_slot={} lapic={} vector=0x{:02x}\n",
        index, cpu_slot, lapic_id, NETWORK_VECTOR_Q1);
    Some(lapic_id)
}

pub(crate) fn using_isr_v2(index: usize) -> bool {
    is_ready(index) && USING_ISR_V2.load(Ordering::Acquire)
}

pub(crate) fn q1_owner_active(index: usize) -> bool {
    is_ready(index)
        && !is_faulted(index)
        && USING_ISR_V2.load(Ordering::Acquire)
        && Q1_OWNER_ACTIVE.load(Ordering::Acquire)
}

pub(crate) fn q1_generation(_index: usize) -> u64 { Q1_GENERATION.load(Ordering::Acquire) }

pub(crate) async fn wait_after_q1(index: usize, observed: u64) {
    poll_fn(|cx| {
        if q1_generation(index) != observed || is_faulted(index) { return Poll::Ready(()); }
        Q1_WAKER.register(cx.waker());
        if q1_generation(index) != observed || is_faulted(index) { Poll::Ready(()) } else { Poll::Pending }
    }).await;
}

pub(crate) fn mask_q1(index: usize) {
    if using_isr_v2(index) {
        registers::mask_v2(&mut Mmio(MMIO.load(Ordering::Acquire)), registers::V2_Q1_EVENTS);
    }
}

pub(crate) fn mask_and_ack_q1(index: usize) {
    if using_isr_v2(index) {
        registers::mask_and_ack_v2(&mut Mmio(MMIO.load(Ordering::Acquire)), registers::V2_Q1_EVENTS);
    }
}

pub(crate) fn rearm_q1(index: usize) -> bool {
    if !using_isr_v2(index) || is_faulted(index) { return false; }
    let observed = q1_generation(index);
    let pending = match registers::rearm_v2(
        &mut Mmio(MMIO.load(Ordering::Acquire)),
        registers::V2_Q1_EVENTS,
        || Q1_HANDLERS.load(Ordering::SeqCst) != 0 || q1_generation(index) != observed,
    ) {
        Ok(pending) => { if pending { Q1_REARM_RACES.fetch_add(1, Ordering::Relaxed); } pending }
        Err(()) => { FAULTED.store(true, Ordering::Release); notify(); notify_q1(); true }
    };
    if is_faulted(index) {
        mask_q1(index);
        return true;
    }
    pending
}

pub(crate) fn restore_int_cfg0_if_v2(index: usize) {
    if !using_isr_v2(index) { return; }
    let mmio = MMIO.load(Ordering::Acquire);
    if mmio == 0 { return; }
    let mut registers = Mmio(mmio);
    registers::mask(&mut registers);
    registers.write(registers::STATUS, u32::MAX);
    registers.write(registers::IMR_V2_CLEAR, u32::MAX);
    registers.write(registers::ISR_V2, u32::MAX);
    unsafe {
        core::ptr::write_volatile(
            (mmio + registers::INT_CFG0_8125) as *mut u8,
            registers::INT_CFG0_ENABLE_8125,
        );
    }
}

/// Ownership remains stable on fault: the service retains RX responsibility
/// and explicitly falls back to polling instead of reviving a retired task.
pub(crate) fn is_ready(index: usize) -> bool {
    READY.load(Ordering::Acquire) && DEVICE.load(Ordering::Acquire) == index
}
pub(crate) fn is_faulted(index: usize) -> bool { is_ready(index) && FAULTED.load(Ordering::Acquire) }
pub(crate) fn generation(_index: usize) -> u64 { GENERATION.load(Ordering::Acquire) }
pub(crate) async fn wait_after(index: usize, observed: u64) {
    poll_fn(|cx| {
        if generation(index) != observed || is_faulted(index) { return Poll::Ready(()); }
        WAKER.register(cx.waker());
        if generation(index) != observed || is_faulted(index) { Poll::Ready(()) } else { Poll::Pending }
    }).await;
}
pub(crate) fn mask(index: usize) {
    if is_ready(index) {
        let mut registers = Mmio(MMIO.load(Ordering::Acquire));
        if USING_ISR_V2.load(Ordering::Acquire) {
            registers::mask_v2(&mut registers, registers::V2_Q0_EVENTS);
        } else {
            registers::mask(&mut registers);
        }
    }
}
pub(crate) fn mask_and_ack(index: usize) {
    if is_ready(index) {
        let mut registers = Mmio(MMIO.load(Ordering::Acquire));
        if USING_ISR_V2.load(Ordering::Acquire) {
            registers::mask_and_ack_v2(&mut registers, registers::V2_Q0_EVENTS);
        } else {
            registers::mask(&mut registers);
        }
    }
}
pub(crate) fn rearm(index: usize) -> bool {
    if !is_ready(index) || is_faulted(index) { return false; }
    let observed = generation(index);
    let mut registers = Mmio(MMIO.load(Ordering::Acquire));
    let res = if USING_ISR_V2.load(Ordering::Acquire) {
        registers::rearm_v2(&mut registers, registers::V2_Q0_EVENTS, || {
            HANDLERS.load(Ordering::SeqCst) != 0 || generation(index) != observed
        })
    } else {
        registers::rearm(&mut registers, || {
            HANDLERS.load(Ordering::SeqCst) != 0 || generation(index) != observed
        })
    };
    let pending = match res {
        Ok(pending) => { if pending { REARM_RACES.fetch_add(1, Ordering::Relaxed); } pending }
        Err(()) => { FAULTED.store(true, Ordering::Release); notify(); notify_q1(); true }
    };
    if is_faulted(index) {
        // A concurrent handler may have latched the fault before our arm
        // write. Its mask must remain effective throughout fallback polling.
        mask(index);
        return true;
    }
    pending
}
fn notify() { GENERATION.fetch_add(1, Ordering::AcqRel); WAKER.wake(); }
fn notify_q1() { Q1_GENERATION.fetch_add(1, Ordering::AcqRel); Q1_WAKER.wake(); }

#[derive(Clone, Copy, Debug)]
pub(crate) struct Snapshot {
    pub interrupts: u64,
    pub rearm_races: u64,
    pub last_status: u32,
    pub faulted: bool,
    pub isr_v2: bool,
    pub q1_interrupts: u64,
    pub q1_rearm_races: u64,
    pub q1_last_status: u32,
    pub q1_spurious: u64,
    pub q1_cpu_slot: u32,
}
pub(crate) fn snapshot() -> Snapshot {
    Snapshot {
        interrupts: INTERRUPTS.load(Ordering::Acquire),
        rearm_races: REARM_RACES.load(Ordering::Acquire),
        last_status: LAST_STATUS.load(Ordering::Acquire) as u32,
        faulted: FAULTED.load(Ordering::Acquire),
        isr_v2: USING_ISR_V2.load(Ordering::Acquire),
        q1_interrupts: Q1_INTERRUPTS.load(Ordering::Acquire),
        q1_rearm_races: Q1_REARM_RACES.load(Ordering::Acquire),
        q1_last_status: Q1_LAST_STATUS.load(Ordering::Acquire) as u32,
        q1_spurious: Q1_SPURIOUS.load(Ordering::Acquire),
        q1_cpu_slot: Q1_CPU_SLOT.load(Ordering::Acquire),
    }
}

extern "x86-interrupt" fn network_isr(_frame: InterruptStackFrame) {
    let _isr = crate::percpu::enter_isr();
    HANDLERS.fetch_add(1, Ordering::SeqCst);
    if READY.load(Ordering::Acquire) && !FAULTED.load(Ordering::Acquire) {
        let mut registers = Mmio(MMIO.load(Ordering::Acquire));
        let res = if USING_ISR_V2.load(Ordering::Acquire) {
            registers::dispatch_v2(&mut registers, registers::V2_Q0_EVENTS)
        } else {
            registers::dispatch(&mut registers)
        };
        match res {
            Ok(0) => {}
            Ok(status) => { INTERRUPTS.fetch_add(1, Ordering::Relaxed); LAST_STATUS.store(status as usize, Ordering::Release); notify(); }
            Err(()) => { FAULTED.store(true, Ordering::Release); notify(); notify_q1(); }
        }
    }
    // Publish the generation before retiring the in-flight marker. Rearm can
    // therefore recognize every interval of a legitimate ISR masking the NIC.
    HANDLERS.fetch_sub(1, Ordering::SeqCst);
    crate::remote_work_wake::local_eoi();
}

extern "x86-interrupt" fn network_isr_q1(_frame: InterruptStackFrame) {
    let _isr = crate::percpu::enter_isr();
    Q1_HANDLERS.fetch_add(1, Ordering::SeqCst);
    if READY.load(Ordering::Acquire) && !FAULTED.load(Ordering::Acquire) && USING_ISR_V2.load(Ordering::Acquire) {
        let mut registers = Mmio(MMIO.load(Ordering::Acquire));
        match registers::dispatch_v2(&mut registers, registers::V2_Q1_EVENTS) {
            Ok(0) => {
                Q1_SPURIOUS.fetch_add(1, Ordering::Relaxed);
                registers::mask_v2(&mut registers, registers::V2_Q1_EVENTS);
                notify_q1();
            }
            Ok(status) => {
                Q1_INTERRUPTS.fetch_add(1, Ordering::Relaxed);
                Q1_LAST_STATUS.store(status as usize, Ordering::Release);
                notify_q1();
            }
            Err(()) => {
                FAULTED.store(true, Ordering::Release);
                notify();
                notify_q1();
            }
        }
    }
    Q1_HANDLERS.fetch_sub(1, Ordering::SeqCst);
    crate::remote_work_wake::local_eoi();
}
