#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use core::arch::x86_64::{__cpuid, _mm_mfence, _rdtsc};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering, fence};

use x86_64::registers::model_specific::Msr;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame};

pub(crate) const CHRONOS_TIMER_VECTOR: u8 = 0x40;

const MSR_IA32_X2APIC_EOI: u32 = 0x0000_080B;
const MSR_IA32_X2APIC_LVT_TIMER: u32 = 0x0000_0832;
const MSR_IA32_TSC_DEADLINE: u32 = 0x0000_06E0;
const X2APIC_LVT_TIMER_TSC_DEADLINE: u64 = 0b10 << 17;

static CHRONOS_AWAKE: AtomicBool = AtomicBool::new(false);
static TSC_DEADLINE_CAP: AtomicU8 = AtomicU8::new(0); // 0=unprobed, 1=no, 2=yes
static WATCH_SEQ: AtomicU64 = AtomicU64::new(0);
static LATEST_MONO_TICKS: AtomicU64 = AtomicU64::new(0);

// Lock-free seqlock storage for TimeSnapshot (even SNAPSHOT_SEQ = stable, odd = writing).
static SNAPSHOT_WRITER: AtomicBool = AtomicBool::new(false);
static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);
static SNAP_FIELD_SEQ: AtomicU64 = AtomicU64::new(0);
static SNAP_FIELD_MONO_TICKS: AtomicU64 = AtomicU64::new(0);
static SNAP_FIELD_MONO_MS: AtomicU64 = AtomicU64::new(0);
static SNAP_FIELD_TSC: AtomicU64 = AtomicU64::new(0);

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TimeSnapshot {
    pub seq: u64,
    pub mono_ticks: u64,
    pub mono_ms: u64,
    pub tsc: u64,
}

impl TimeSnapshot {
    pub const fn zero() -> Self {
        Self {
            seq: 0,
            mono_ticks: 0,
            mono_ms: 0,
            tsc: 0,
        }
    }
}

#[inline(always)]
fn read_cycle_counter() -> u64 {
    // SAFETY: `RDTSC` is unconditionally available on TRUEOS's x86-64 baseline at CPL 0.
    unsafe { _rdtsc() }
}

#[inline]
fn capture_snapshot(seq: u64) -> TimeSnapshot {
    let mono_ticks = embassy_time_driver::now();
    let hz = embassy_time_driver::TICK_HZ.max(1);
    TimeSnapshot {
        seq,
        mono_ticks,
        mono_ms: mono_ticks.saturating_mul(1000) / hz,
        tsc: read_cycle_counter(),
    }
}

#[inline]
fn try_publish_snapshot(snapshot: TimeSnapshot) {
    if snapshot.mono_ticks > LATEST_MONO_TICKS.load(Ordering::Relaxed) {
        LATEST_MONO_TICKS.fetch_max(snapshot.mono_ticks, Ordering::Release);
    }

    // Non-blocking writer claim: never spin inside an ISR if another AP is publishing.
    if SNAPSHOT_WRITER
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let s = SNAPSHOT_SEQ.load(Ordering::Relaxed);
    SNAPSHOT_SEQ.store(s.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);

    SNAP_FIELD_SEQ.store(snapshot.seq, Ordering::Relaxed);
    SNAP_FIELD_MONO_TICKS.store(snapshot.mono_ticks, Ordering::Relaxed);
    SNAP_FIELD_MONO_MS.store(snapshot.mono_ms, Ordering::Relaxed);
    SNAP_FIELD_TSC.store(snapshot.tsc, Ordering::Relaxed);

    SNAPSHOT_SEQ.store(s.wrapping_add(2), Ordering::Release);
    SNAPSHOT_WRITER.store(false, Ordering::Release);
}

#[inline]
pub fn monotonic_nanos() -> u64 {
    let live_ticks = embassy_time_driver::now();
    let snap_ticks = LATEST_MONO_TICKS.load(Ordering::Acquire);
    let ticks = if snap_ticks != 0 || is_awake() {
        live_ticks.max(snap_ticks)
    } else {
        live_ticks
    };
    let hz = embassy_time_driver::TICK_HZ.max(1) as u128;
    ((ticks as u128) * 1_000_000_000u128 / hz).min(u64::MAX as u128) as u64
}

#[inline]
pub fn best_effort_unix_time_seconds() -> Option<u64> {
    crate::r::net::ntp::current_unix_seconds().or_else(crate::time::unix_time_seconds)
}

pub(crate) fn interrupt_install(idt: &mut InterruptDescriptorTable) {
    idt[CHRONOS_TIMER_VECTOR].set_handler_fn(CHRONOS_TIMER);
}

pub(crate) fn awake() {
    CHRONOS_AWAKE.store(true, Ordering::Release);
    let seq = WATCH_SEQ.load(Ordering::Acquire);
    try_publish_snapshot(capture_snapshot(seq));
}

#[inline]
pub fn is_awake() -> bool {
    CHRONOS_AWAKE.load(Ordering::Acquire)
}

#[inline]
pub fn latest_snapshot() -> TimeSnapshot {
    loop {
        let s1 = SNAPSHOT_SEQ.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        let snap = TimeSnapshot {
            seq: SNAP_FIELD_SEQ.load(Ordering::Relaxed),
            mono_ticks: SNAP_FIELD_MONO_TICKS.load(Ordering::Relaxed),
            mono_ms: SNAP_FIELD_MONO_MS.load(Ordering::Relaxed),
            tsc: SNAP_FIELD_TSC.load(Ordering::Relaxed),
        };
        fence(Ordering::Acquire);
        if SNAPSHOT_SEQ.load(Ordering::Relaxed) == s1 {
            return snap;
        }
    }
}

#[inline]
fn local_tsc_deadline_supported() -> bool {
    match TSC_DEADLINE_CAP.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            let supported = (__cpuid(1).ecx & (1 << 24)) != 0;
            TSC_DEADLINE_CAP.store(if supported { 2 } else { 1 }, Ordering::Relaxed);
            supported
        }
    }
}

pub(crate) fn arm_local_tsc_deadline_after_ticks(ticks: u64) -> bool {
    if ticks == 0 || ticks == u64::MAX || !local_tsc_deadline_supported() {
        return false;
    }

    let tsc_hz = crate::time::tsc_hz();
    let tick_hz = embassy_time_driver::TICK_HZ.max(1);
    let delta_tsc =
        ((ticks as u128) * (tsc_hz as u128) / (tick_hz as u128)).clamp(1, u64::MAX as u128) as u64;
    let deadline = read_cycle_counter().wrapping_add(delta_tsc);

    let cpu_ptr = crate::percpu::fast_this_cpu_ptr();
    // SAFETY: When non-null, `fast_this_cpu_ptr()` points to this CPU's pinned per-CPU record.
    let needs_lvt_init = cpu_ptr.is_null() || !unsafe { (*cpu_ptr).tsc_deadline_lvt_armed() };
    // SAFETY: `local_tsc_deadline_supported()` verified `CPUID.01H:ECX[24]`,
    // the kernel runs at CPL 0 with x2APIC enabled, and `cpu_ptr` (when
    // non-null) belongs exclusively to the current CPU.
    unsafe {
        if needs_lvt_init {
            Msr::new(MSR_IA32_X2APIC_LVT_TIMER)
                .write(CHRONOS_TIMER_VECTOR as u64 | X2APIC_LVT_TIMER_TSC_DEADLINE);
            // Intel SDM Vol. 3A §11.5.4.1: MFENCE orders LVT switch before IA32_TSC_DEADLINE write.
            _mm_mfence();
            if !cpu_ptr.is_null() {
                (*cpu_ptr).set_tsc_deadline_lvt_armed(true);
            }
        }
        Msr::new(MSR_IA32_TSC_DEADLINE).write(deadline);
    }

    true
}

#[inline]
pub(crate) fn disarm_local_timer() {
    if !local_tsc_deadline_supported() {
        return;
    }
    // SAFETY: `local_tsc_deadline_supported()` verified `IA32_TSC_DEADLINE`
    // support; writing 0 at CPL 0 disarms the local APIC TSC-deadline timer.
    unsafe {
        Msr::new(MSR_IA32_TSC_DEADLINE).write(0);
    }
}

#[allow(non_snake_case)]
pub(crate) extern "x86-interrupt" fn CHRONOS_TIMER(_stack_frame: InterruptStackFrame) {
    let _isr = crate::percpu::enter_isr();
    let cpu_ptr = crate::percpu::fast_this_cpu_ptr();
    let slot = if !cpu_ptr.is_null() {
        // SAFETY: `cpu_ptr` points to this CPU's pinned per-CPU record and
        // `mark_chronos_timer_fired` / `cpu_index` use atomic/read-only fields.
        unsafe {
            (*cpu_ptr).mark_chronos_timer_fired();
            (*cpu_ptr).cpu_index() as usize
        }
    } else {
        crate::percpu::current_slot_via_cpuid()
    };

    crate::r::progress_probe::timer_received(slot);
    let seq = WATCH_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    try_publish_snapshot(capture_snapshot(seq));

    // SAFETY: `CHRONOS_TIMER` only fires from the local x2APIC LVT timer at CPL 0;
    // writing 0 to `IA32_X2APIC_EOI` acknowledges the in-service vector.
    unsafe {
        Msr::new(MSR_IA32_X2APIC_EOI).write(0);
    }
}

#[path = "chronos/signals.rs"]
pub mod signals;
