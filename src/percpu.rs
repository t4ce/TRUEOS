use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering, compiler_fence};

use alloc::boxed::Box;
use alloc::vec::Vec;
use trueos_executor::raw::Executor as RawExecutor;
use x86_64::registers::model_specific::Msr;

const MSR_IA32_GS_BASE: u32 = 0xC000_0101;

/// Host logical-CPU slot ceiling used by fixed per-CPU transition tables.
///
/// Keep this host-topology contract independent from VMX guest-slot policy.
pub const CPU_SLOT_LIMIT: usize = 256;

static TOTAL_SLOTS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static CPU_SLOT_TABLE: core::sync::atomic::AtomicPtr<CpuSlot> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
static CPU_SLOT_LEN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static PERCPU_READY: AtomicBool = AtomicBool::new(false);
static PERCPU_BY_SLOT: [AtomicPtr<PerCpu>; CPU_SLOT_LIMIT] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; CPU_SLOT_LIMIT];

#[repr(C)]
#[derive(Copy, Clone)]
pub struct CpuSlot {
    pub lapic_id: u32,
    pub slot: u32,
}

#[repr(C, align(64))]
struct WakeIpiLine {
    needs_wake_ipi: AtomicBool,
}

#[repr(C, align(64))]
pub struct PerCpu {
    self_ptr: *mut PerCpu,
    lapic_id: u32,
    cpu_index: u32,
    x2apic_enabled: AtomicBool,
    tsc_deadline_lvt_armed: AtomicBool,
    chronos_timer_fired: AtomicBool,
    executor_polling: AtomicBool,
    executor: *mut RawExecutor,
    isr_depth: AtomicUsize,
    active_executor: AtomicUsize,
    wake_line: WakeIpiLine,
}

const _: () = {
    assert!(core::mem::offset_of!(PerCpu, self_ptr) == 0);
    assert!(core::mem::offset_of!(PerCpu, wake_line) == 64);
};

impl PerCpu {
    #[inline(always)]
    pub fn lapic_id(&self) -> u32 {
        self.lapic_id
    }

    #[inline(always)]
    pub fn cpu_index(&self) -> u32 {
        self.cpu_index
    }

    #[inline(always)]
    pub fn set_executor_ptr(&mut self, ptr: *mut RawExecutor) {
        self.executor = ptr;
    }

    #[inline(always)]
    pub fn executor_ptr(&self) -> *mut RawExecutor {
        self.executor
    }

    #[inline(always)]
    pub fn try_enter_executor_poll(&self) -> bool {
        !self.executor_polling.swap(true, Ordering::AcqRel)
    }

    #[inline(always)]
    pub fn leave_executor_poll(&self) {
        self.executor_polling.store(false, Ordering::Release);
    }

    /// True while this CPU is inside its Embassy executor poll.
    ///
    /// Synchronous adapters which make progress by recursively polling the
    /// local executor must not be entered from this context: the executor's
    /// re-entry guard intentionally rejects that poll and the adapter would
    /// wait forever for work which cannot run.
    #[inline(always)]
    pub fn is_executor_polling(&self) -> bool {
        self.executor_polling.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub fn set_x2apic_enabled(&self, enabled: bool) {
        self.x2apic_enabled.store(enabled, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn x2apic_enabled(&self) -> bool {
        self.x2apic_enabled.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub fn tsc_deadline_lvt_armed(&self) -> bool {
        self.tsc_deadline_lvt_armed.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub fn set_tsc_deadline_lvt_armed(&self, armed: bool) {
        self.tsc_deadline_lvt_armed.store(armed, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn take_chronos_timer_fired(&self) -> bool {
        if self.chronos_timer_fired.load(Ordering::Relaxed) {
            self.chronos_timer_fired.store(false, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    #[inline(always)]
    pub fn mark_chronos_timer_fired(&self) {
        self.chronos_timer_fired.store(true, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn set_needs_wake_ipi(&self, needs: bool) {
        self.wake_line.needs_wake_ipi.store(needs, Ordering::SeqCst);
    }

    #[inline(always)]
    pub fn clear_needs_wake_ipi(&self) {
        self.wake_line
            .needs_wake_ipi
            .store(false, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn needs_wake_ipi(&self) -> bool {
        self.wake_line.needs_wake_ipi.load(Ordering::Relaxed)
    }
}

#[inline(always)]
pub fn slot_needs_wake_ipi(cpu_slot: u32) -> bool {
    let Some(entry) = PERCPU_BY_SLOT.get(cpu_slot as usize) else {
        return true;
    };
    let ptr = entry.load(Ordering::Acquire);
    if ptr.is_null() {
        return true;
    }
    unsafe { (*ptr).needs_wake_ipi() }
}

/// Zero-RDMSR current-CPU pointer load, guarded only by `PERCPU_READY` for early BSP calls.
#[inline(always)]
pub fn fast_this_cpu_ptr() -> *mut PerCpu {
    if !PERCPU_READY.load(Ordering::Relaxed) {
        return core::ptr::null_mut();
    }
    this_cpu_ptr()
}

/// RAII guard marking hardware ISR execution on the current CPU so the
/// executor's non-atomic local wake fast path falls back to remote atomic
/// ingress whenever an interrupt preempts an active poll pass.
pub struct IsrGuard(*mut PerCpu);

impl Drop for IsrGuard {
    #[inline(always)]
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                compiler_fence(Ordering::SeqCst);
                let depth = (*self.0).isr_depth.load(Ordering::Relaxed);
                (*self.0)
                    .isr_depth
                    .store(depth.saturating_sub(1), Ordering::Relaxed);
            }
        }
    }
}

#[inline(always)]
pub fn enter_isr() -> IsrGuard {
    let ptr = this_cpu_ptr();
    if !ptr.is_null() {
        unsafe {
            let depth = (*ptr).isr_depth.load(Ordering::Relaxed);
            (*ptr)
                .isr_depth
                .store(depth.wrapping_add(1), Ordering::Relaxed);
            compiler_fence(Ordering::SeqCst);
        }
    }
    IsrGuard(ptr)
}

#[unsafe(export_name = "__trueos_executor_enter_poll")]
#[inline]
pub extern "Rust" fn trueos_executor_enter_poll(exec: *const ()) -> *const () {
    let ptr = this_cpu_ptr();
    if ptr.is_null() {
        return core::ptr::null();
    }
    unsafe {
        let prev = (*ptr).active_executor.load(Ordering::Relaxed);
        (*ptr).active_executor.store(exec as usize, Ordering::Relaxed);
        compiler_fence(Ordering::AcqRel);
        prev as *const ()
    }
}

#[unsafe(export_name = "__trueos_executor_leave_poll")]
#[inline]
pub extern "Rust" fn trueos_executor_leave_poll(prev: *const ()) {
    let ptr = this_cpu_ptr();
    if ptr.is_null() {
        return;
    }
    unsafe {
        compiler_fence(Ordering::AcqRel);
        (*ptr).active_executor.store(prev as usize, Ordering::Relaxed);
    }
}

#[unsafe(export_name = "__trueos_executor_is_current_non_isr")]
#[inline]
pub extern "Rust" fn trueos_executor_is_current_non_isr(exec: *const ()) -> bool {
    let ptr = this_cpu_ptr();
    if ptr.is_null() {
        return false;
    }
    unsafe {
        (*ptr).isr_depth.load(Ordering::Relaxed) == 0
            && (*ptr).active_executor.load(Ordering::Relaxed) == exec as usize
    }
}

#[inline(always)]
pub fn in_executor_poll() -> bool {
    let ptr = try_this_cpu_ptr();
    !ptr.is_null() && unsafe { (*ptr).is_executor_polling() }
}

pub fn init_bsp() {
    let lapic_id = read_lapic_id_via_cpuid();

    init_with(lapic_id, 0, "bsp")
}

pub fn init_ap(lapic_id: u32, cpu_index: u32) {
    init_with(lapic_id, cpu_index, "ap")
}

pub fn init_executor() -> &'static mut RawExecutor {
    let cpu_ptr = this_cpu_ptr();
    let context = if cpu_ptr.is_null() {
        core::ptr::null_mut()
    } else {
        unsafe { (*cpu_ptr).cpu_index() as usize as *mut () }
    };
    let executor = Box::leak(Box::new(RawExecutor::new(context)));
    if !cpu_ptr.is_null() {
        unsafe {
            (&mut *cpu_ptr).set_executor_ptr(executor as *mut RawExecutor);
        }
    }
    executor
}

#[inline]
pub fn total_slots() -> usize {
    TOTAL_SLOTS.load(Ordering::Acquire)
}

#[inline]
pub fn cpu_slots() -> &'static [CpuSlot] {
    cpu_slot_table()
}

#[inline]
fn cpu_slot_table() -> &'static [CpuSlot] {
    let len = CPU_SLOT_LEN.load(Ordering::Acquire);
    let ptr = CPU_SLOT_TABLE.load(Ordering::Acquire);
    if ptr.is_null() || len == 0 {
        return &[];
    }
    unsafe { core::slice::from_raw_parts(ptr, len) }
}

#[inline]
pub fn cpu_slot_table_span() -> Option<(usize, usize)> {
    let len = CPU_SLOT_LEN.load(Ordering::Acquire);
    let ptr = CPU_SLOT_TABLE.load(Ordering::Acquire);
    if ptr.is_null() || len == 0 {
        return None;
    }
    Some((ptr as usize, len.saturating_mul(core::mem::size_of::<CpuSlot>())))
}

// Securit Risk and a Id to it: HVSR-0002.
// Keep the LAPIC-order table as boot/discovery plumbing. It is heap-backed on
// the host and must not become the normal current-CPU identity path for VM
// guests once broad host-heap EPT mappings are disabled.
#[inline]
pub(crate) fn slot_for_lapic_id(lapic_id: u32) -> usize {
    let slots = cpu_slot_table();
    if !slots.is_empty() {
        for entry in slots {
            if entry.lapic_id == lapic_id {
                return entry.slot as usize;
            }
        }
    }
    let total = total_slots();
    if total == 0 {
        0
    } else {
        (lapic_id as usize) % total
    }
}

pub fn install_cpu_slot_lapic_order_owned(lapic_ids: Vec<u32>) {
    let mut slots: Vec<CpuSlot> = Vec::with_capacity(lapic_ids.len());
    for lapic_id in lapic_ids {
        if slots.iter().any(|s| s.lapic_id == lapic_id) {
            continue;
        }
        let slot = slots.len() as u32;
        slots.push(CpuSlot { lapic_id, slot });
    }

    let len = slots.len();
    let mut boxed = slots.into_boxed_slice();
    let ptr = boxed.as_mut_ptr();
    core::mem::forget(boxed);
    CPU_SLOT_TABLE.store(ptr, Ordering::Release);
    CPU_SLOT_LEN.store(len, Ordering::Release);
    TOTAL_SLOTS.store(len, Ordering::Release);
}

#[inline(always)]
fn init_with(lapic_id: u32, cpu_index: u32, _tag: &str) {
    let mut percpu = Box::new(PerCpu {
        self_ptr: core::ptr::null_mut(),
        lapic_id,
        cpu_index,
        x2apic_enabled: AtomicBool::new(false),
        tsc_deadline_lvt_armed: AtomicBool::new(false),
        chronos_timer_fired: AtomicBool::new(false),
        executor_polling: AtomicBool::new(false),
        executor: core::ptr::null_mut(),
        isr_depth: AtomicUsize::new(0),
        active_executor: AtomicUsize::new(0),
        wake_line: WakeIpiLine {
            needs_wake_ipi: AtomicBool::new(false),
        },
    });

    let ptr: *mut PerCpu = &mut *percpu;
    percpu.self_ptr = ptr;

    let _leaked: &'static mut PerCpu = Box::leak(percpu);

    {
        let mut gs_base = Msr::new(MSR_IA32_GS_BASE);
        unsafe { gs_base.write(ptr as u64) };
    }

    if let Some(slot_entry) = PERCPU_BY_SLOT.get(cpu_index as usize) {
        slot_entry.store(ptr, Ordering::Release);
    }

    PERCPU_READY.store(true, Ordering::Release);

    let _ = crate::remote_work_wake::enable_local_apic_for_this_cpu();

    if crate::log_os::flags::BOOT_INFO_LOGS {
        crate::log!("0x{:016X} lapic={} cpu={}\n", ptr as u64, lapic_id, cpu_index);
    }
}

#[inline(always)]
pub fn this_cpu() -> &'static PerCpu {
    unsafe { &*this_cpu_ptr() }
}

#[inline(always)]
pub fn try_this_cpu_ptr() -> *mut PerCpu {
    if !PERCPU_READY.load(Ordering::Acquire) {
        return core::ptr::null_mut();
    }
    {
        let gs_base = unsafe { Msr::new(MSR_IA32_GS_BASE).read() };
        if gs_base == 0 {
            return core::ptr::null_mut();
        }
    }
    let ptr = this_cpu_ptr();
    if ptr.is_null() {
        return core::ptr::null_mut();
    }
    let self_ptr = unsafe { (*ptr).self_ptr };
    if self_ptr != ptr {
        return core::ptr::null_mut();
    }
    ptr
}

#[inline(always)]
pub fn current_lapic_id_via_cpuid() -> u32 {
    read_lapic_id_via_cpuid()
}

#[inline(always)]
pub fn current_slot() -> usize {
    let ptr = try_this_cpu_ptr();
    if !ptr.is_null() {
        return unsafe { (*ptr).cpu_index() as usize };
    }
    current_slot_via_cpuid()
}

#[inline(always)]
pub(crate) fn current_slot_via_cpuid() -> usize {
    slot_for_lapic_id(current_lapic_id_via_cpuid())
}

#[inline(always)]
pub fn this_cpu_ptr() -> *mut PerCpu {
    let ptr: *mut PerCpu;
    unsafe {
        asm!(
            "mov {0}, gs:0",
            out(reg) ptr,
            options(nostack, preserves_flags)
        );
    }
    ptr
}

#[inline(always)]
fn read_lapic_id_via_cpuid() -> u32 {
    let cpuid = raw_cpuid::CpuId::new();
    cpuid
        .get_feature_info()
        .map(|f| f.initial_local_apic_id() as u32)
        .unwrap_or(0)
}
