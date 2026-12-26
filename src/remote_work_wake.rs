#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use core::arch::{asm, x86_64::__cpuid};
use core::sync::atomic::{AtomicU64, Ordering, fence};

use x86_64::registers::model_specific::Msr;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame};

pub(crate) const REMOTE_WORK_WAKE_VECTOR: u8 = 0x41;
const AP_SPURIOUS_VECTOR: u8 = 0xFF;

#[repr(C, align(64))]
struct SenderCounters {
    requests: AtomicU64,
    sent: AtomicU64,
    suppressed: AtomicU64,
    failed: AtomicU64,
}

#[repr(C, align(64))]
struct ReceiverCounters {
    interrupts: AtomicU64,
    spurious: AtomicU64,
}

static SENDER_COUNTERS: SenderCounters = SenderCounters {
    requests: AtomicU64::new(0),
    sent: AtomicU64::new(0),
    suppressed: AtomicU64::new(0),
    failed: AtomicU64::new(0),
};

static RECEIVER_COUNTERS: ReceiverCounters = ReceiverCounters {
    interrupts: AtomicU64::new(0),
    spurious: AtomicU64::new(0),
};

#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct WakeCountersSnapshot {
    pub requests: u64,
    pub sent: u64,
    pub suppressed: u64,
    pub interrupts: u64,
}

#[inline]
pub(crate) fn wake_counters_snapshot() -> WakeCountersSnapshot {
    WakeCountersSnapshot {
        requests: SENDER_COUNTERS.requests.load(Ordering::Relaxed),
        sent: SENDER_COUNTERS.sent.load(Ordering::Relaxed),
        suppressed: SENDER_COUNTERS.suppressed.load(Ordering::Relaxed),
        interrupts: RECEIVER_COUNTERS.interrupts.load(Ordering::Relaxed),
    }
}

const MSR_IA32_APIC_BASE: u32 = 0x0000_001B;
const MSR_IA32_X2APIC_EOI: u32 = 0x0000_080B;
const MSR_IA32_X2APIC_SIVR: u32 = 0x0000_080F;
const MSR_IA32_X2APIC_ICR: u32 = 0x0000_0830;
const MSR_IA32_X2APIC_SELF_IPI: u32 = 0x0000_083F;
const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_X2APIC_ENABLE: u64 = 1 << 10;
const X2APIC_SIVR_SOFTWARE_ENABLE: u64 = 1 << 8;

pub(crate) fn interrupt_install(idt: &mut InterruptDescriptorTable) {
    idt[REMOTE_WORK_WAKE_VECTOR].set_handler_fn(remote_work_wake_isr);
    idt[AP_SPURIOUS_VECTOR].set_handler_fn(ap_spurious_isr);
}

pub(crate) fn enable_local_apic_for_this_cpu() -> bool {
    if !cpu_supports_x2apic() {
        return false;
    }

    // SAFETY: `cpu_supports_x2apic()` verified APIC + x2APIC support on this
    // CPU; enabling `IA32_APIC_BASE` and configuring `IA32_X2APIC_SIVR` at CPL 0
    // follows the Intel SDM x2APIC transition sequence.
    unsafe {
        let apic_base = Msr::new(MSR_IA32_APIC_BASE).read();
        Msr::new(MSR_IA32_APIC_BASE).write(apic_base | APIC_BASE_ENABLE | APIC_BASE_X2APIC_ENABLE);

        let sivr = Msr::new(MSR_IA32_X2APIC_SIVR).read();
        Msr::new(MSR_IA32_X2APIC_SIVR)
            .write((sivr & !0xFF) | AP_SPURIOUS_VECTOR as u64 | X2APIC_SIVR_SOFTWARE_ENABLE);
    }

    let cpu_ptr = crate::percpu::fast_this_cpu_ptr();
    if !cpu_ptr.is_null() {
        // SAFETY: `cpu_ptr` points to this CPU's pinned per-CPU record.
        unsafe { (*cpu_ptr).set_x2apic_enabled(true) };
    }
    true
}

fn cpu_supports_x2apic() -> bool {
    let cpuid = __cpuid(1);
    let has_apic = (cpuid.edx & (1 << 9)) != 0;
    let has_x2apic = (cpuid.ecx & (1 << 21)) != 0;
    has_apic && has_x2apic
}

#[inline(always)]
fn local_x2apic_enabled() -> bool {
    let cpu_ptr = crate::percpu::fast_this_cpu_ptr();
    // SAFETY: When non-null, `cpu_ptr` points to this CPU's pinned per-CPU record.
    if !cpu_ptr.is_null() && unsafe { (*cpu_ptr).x2apic_enabled() } {
        return true;
    }
    if !cpu_supports_x2apic() {
        return false;
    }
    // SAFETY: `cpu_supports_x2apic()` confirmed `IA32_APIC_BASE` is readable at CPL 0.
    let apic_base = unsafe { Msr::new(MSR_IA32_APIC_BASE).read() };
    let enabled =
        (apic_base & APIC_BASE_ENABLE) != 0 && (apic_base & APIC_BASE_X2APIC_ENABLE) != 0;
    if enabled && !cpu_ptr.is_null() {
        // SAFETY: `cpu_ptr` points to this CPU's pinned per-CPU record.
        unsafe { (*cpu_ptr).set_x2apic_enabled(true) };
    }
    enabled
}

#[inline(always)]
fn lapic_id_for_slot(cpu_slot: u32) -> Option<u32> {
    let slots = crate::percpu::cpu_slots();
    if let Some(entry) = slots.get(cpu_slot as usize)
        && entry.slot == cpu_slot
    {
        return Some(entry.lapic_id);
    }
    slots
        .iter()
        .find(|slot| slot.slot == cpu_slot)
        .map(|slot| slot.lapic_id)
}

pub(crate) fn wake_cpu_for_remote_work(cpu_slot: u32) -> bool {
    // Same-AP fast path FIRST: single gs:0 load, zero RDMSR, zero shared atomics.
    let cpu_ptr = crate::percpu::fast_this_cpu_ptr();
    // SAFETY: When non-null, `cpu_ptr` points to this CPU's pinned per-CPU record.
    if !cpu_ptr.is_null() && unsafe { (*cpu_ptr).cpu_index() == cpu_slot } {
        return true;
    }

    if crate::allcaps::executor::EXEC_BENCH {
        SENDER_COUNTERS.requests.fetch_add(1, Ordering::Relaxed);
    }

    // Pair with `try_sti_hlt`'s SeqCst store to `needs_wake_ipi` before its final ready check.
    fence(Ordering::SeqCst);
    if !crate::percpu::slot_needs_wake_ipi(cpu_slot) {
        if crate::allcaps::executor::EXEC_BENCH {
            SENDER_COUNTERS.suppressed.fetch_add(1, Ordering::Relaxed);
        }
        return true;
    }

    if send_fixed_x2apic_ipi(cpu_slot, REMOTE_WORK_WAKE_VECTOR) {
        crate::r::progress_probe::ipi_sent(cpu_slot as usize, true);
        if crate::allcaps::executor::EXEC_BENCH {
            SENDER_COUNTERS.sent.fetch_add(1, Ordering::Relaxed);
        }
        true
    } else {
        crate::r::progress_probe::ipi_sent(cpu_slot as usize, false);
        if crate::allcaps::executor::EXEC_BENCH {
            SENDER_COUNTERS.failed.fetch_add(1, Ordering::Relaxed);
        }
        false
    }
}

#[unsafe(export_name = "__trueos_embassy_pender")]
pub extern "Rust" fn trueos_embassy_pender(context: *mut ()) {
    let cpu_slot = context as usize;
    if cpu_slot == 0 {
        return;
    }
    let _ = wake_cpu_for_remote_work(cpu_slot as u32);
}

pub(crate) fn send_fixed_x2apic_ipi(cpu_slot: u32, vector: u8) -> bool {
    if !local_x2apic_enabled() {
        return false;
    }
    let Some(lapic_id) = lapic_id_for_slot(cpu_slot) else {
        return false;
    };

    let icr = ((lapic_id as u64) << 32) | u64::from(vector);
    // SAFETY: `local_x2apic_enabled()` verified x2APIC mode on this CPU, and
    // `icr` encodes a fixed IPI to a registered destination `lapic_id`.
    unsafe {
        Msr::new(MSR_IA32_X2APIC_ICR).write(icr);
    }
    true
}

pub(crate) fn replay_vmexit_interrupt_through_host(vector: u8) -> bool {
    if vector == AP_SPURIOUS_VECTOR {
        return true;
    }
    if vector == crate::hv::control_kick::LIFECYCLE_KICK_VECTOR || !local_x2apic_enabled() {
        return false;
    }

    local_eoi();
    // SAFETY: Called from the VM-exit host boundary with interrupts masked and
    // x2APIC enabled; `SELF_IPI` queues `vector`, and `sti; hlt; cli` delivers
    // that single pending host interrupt before returning with IF cleared.
    unsafe {
        Msr::new(MSR_IA32_X2APIC_SELF_IPI).write(u64::from(vector));
        asm!("sti", "hlt", "cli");
    }
    true
}

#[inline]
pub(crate) fn local_eoi() {
    if local_x2apic_enabled() {
        // SAFETY: `local_x2apic_enabled()` verified x2APIC mode at CPL 0.
        unsafe {
            Msr::new(MSR_IA32_X2APIC_EOI).write(0);
        }
    }
}

#[allow(non_snake_case)]
extern "x86-interrupt" fn remote_work_wake_isr(_stack_frame: InterruptStackFrame) {
    let _isr = crate::percpu::enter_isr();
    let cpu_ptr = crate::percpu::fast_this_cpu_ptr();
    let slot = if !cpu_ptr.is_null() {
        // SAFETY: `cpu_ptr` points to this CPU's pinned per-CPU record.
        unsafe { (*cpu_ptr).cpu_index() as usize }
    } else {
        crate::percpu::current_slot_via_cpuid()
    };
    crate::r::progress_probe::ipi_received(slot);
    if crate::allcaps::executor::EXEC_BENCH {
        RECEIVER_COUNTERS.interrupts.fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: Running inside an x2APIC-delivered IPI handler at CPL 0; writing
    // 0 to `IA32_X2APIC_EOI` acknowledges the interrupt.
    unsafe {
        Msr::new(MSR_IA32_X2APIC_EOI).write(0);
    }
}

#[allow(non_snake_case)]
extern "x86-interrupt" fn ap_spurious_isr(_stack_frame: InterruptStackFrame) {
    let _isr = crate::percpu::enter_isr();
    if crate::allcaps::executor::EXEC_BENCH {
        RECEIVER_COUNTERS.spurious.fetch_add(1, Ordering::Relaxed);
    }
}
