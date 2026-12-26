use crate::limine::MpCpu as LimineCpu;
use crate::power::hfi::IntelHfiCpuid;
use crate::{exceptions, percpu, runtime};
use alloc::vec::Vec;
use core::arch::x86_64::__cpuid;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use raw_cpuid::CpuId;
use trueos_executor::Spawner;
use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};

#[cfg(all(target_arch = "x86_64", target_os = "trueos"))]
const _: () = assert!(
    cfg!(all(
        target_feature = "avx",
        target_feature = "avx2",
        target_feature = "bmi1",
        target_feature = "bmi2",
        target_feature = "cmpxchg16b",
        target_feature = "f16c",
        target_feature = "fma",
        target_feature = "lahfsahf",
        target_feature = "lzcnt",
        target_feature = "movbe",
        target_feature = "pclmulqdq",
        target_feature = "popcnt",
        target_feature = "sha",
        target_feature = "sse3",
        target_feature = "sse2",
        target_feature = "ssse3",
        target_feature = "sse4.1",
        target_feature = "sse4.2",
        target_feature = "xsave",
        target_has_atomic = "128",
    )),
    "TRUEOS x86_64 kernel target must statically enable x86-64-v3 plus sha and pclmulqdq, including 128-bit atomics",
);

core::arch::global_asm!(
    ".global trueos_early_enable_avx_state",
    ".type trueos_early_enable_avx_state,@function",
    "trueos_early_enable_avx_state:",
    "push rbx",
    "mov rax, cr0",
    "and rax, -13",
    "or rax, 0x22",
    "mov cr0, rax",
    "mov rax, cr4",
    "or rax, 0x600",
    "mov cr4, rax",
    "mov eax, 1",
    "xor ecx, ecx",
    "cpuid",
    "and ecx, 0x14000000",
    "cmp ecx, 0x14000000",
    "jne 2f",
    "mov rax, cr4",
    "or rax, 0x40000",
    "mov cr4, rax",
    "xor ecx, ecx",
    "mov eax, 7",
    "xor edx, edx",
    "xsetbv",
    "2:",
    "fninit",
    "sub rsp, 8",
    "mov dword ptr [rsp], 0x1F80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "pop rbx",
    "ret",
    ".size trueos_early_enable_avx_state, .-trueos_early_enable_avx_state",
);


#[repr(C, align(64))]
struct CpuProfileRecord {
    registered: AtomicU8,
    core_kind: AtomicU8,
    hfi_flags: AtomicU8,
    lapic_id: AtomicU32,
    hfi_eax: AtomicU32,
    hfi_ebx: AtomicU32,
    hfi_ecx: AtomicU32,
    hfi_edx: AtomicU32,
}

impl CpuProfileRecord {
    const fn new() -> Self {
        Self {
            registered: AtomicU8::new(0),
            core_kind: AtomicU8::new(crate::workers::CORE_KIND_UNKNOWN),
            hfi_flags: AtomicU8::new(0),
            lapic_id: AtomicU32::new(0),
            hfi_eax: AtomicU32::new(0),
            hfi_ebx: AtomicU32::new(0),
            hfi_ecx: AtomicU32::new(0),
            hfi_edx: AtomicU32::new(0),
        }
    }
}

static CPU_PROFILE_PTR: AtomicPtr<CpuProfileRecord> = AtomicPtr::new(null_mut());
static CPU_PROFILE_LEN: AtomicUsize = AtomicUsize::new(0);
static CPU_PROFILE_INIT: spin::Once<()> = spin::Once::new();
static XSAVE_AVX_ENABLED: AtomicBool = AtomicBool::new(false);
static XSAVE_AVX_REASON: AtomicU8 = AtomicU8::new(SimdReason::NotProbed as u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SimdReason {
    NotProbed = 0,
    Enabled = 1,
    MissingXsave = 2,
    MissingAvx = 3,
    MissingAvx2 = 4,
    MissingFma = 5,
    Xcr0MissingYmm = 6,
}

impl SimdReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotProbed => "not-probed",
            Self::Enabled => "enabled",
            Self::MissingXsave => "cpuid-missing-xsave",
            Self::MissingAvx => "cpuid-missing-avx",
            Self::MissingAvx2 => "cpuid-missing-avx2",
            Self::MissingFma => "cpuid-missing-fma",
            Self::Xcr0MissingYmm => "xcr0-missing-ymm",
        }
    }

    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Enabled,
            2 => Self::MissingXsave,
            3 => Self::MissingAvx,
            4 => Self::MissingAvx2,
            5 => Self::MissingFma,
            6 => Self::Xcr0MissingYmm,
            _ => Self::NotProbed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimdStatus {
    pub avx_state_enabled: bool,
    pub avx_state_reason: SimdReason,
    pub avx2_fma_ready: bool,
    pub avx2_fma_reason: SimdReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuProfile {
    slot: u32,
    lapic_id: u32,
    core_kind: u8,
    hfi_cpuid: IntelHfiCpuid,
}

impl CpuProfile {
    pub const fn new(slot: u32, lapic_id: u32, core_kind: u8) -> Self {
        Self {
            slot,
            lapic_id,
            core_kind,
            hfi_cpuid: IntelHfiCpuid::unavailable(),
        }
    }

    fn detected(slot: u32, lapic_id: u32, core_kind: u8) -> Self {
        Self {
            slot,
            lapic_id,
            core_kind,
            hfi_cpuid: IntelHfiCpuid::detect_current(),
        }
    }

    pub fn current() -> Option<Self> {
        let cpu_ptr = percpu::try_this_cpu_ptr();
        if cpu_ptr.is_null() {
            return None;
        }

        let cpu = unsafe { &*cpu_ptr };
        Self::for_slot(cpu.cpu_index()).or_else(|| {
            Some(Self::detected(cpu.cpu_index(), cpu.lapic_id(), intel_core_kind_hint()))
        })
    }

    pub fn for_slot(slot: u32) -> Option<Self> {
        let rec = profile_record(slot as usize)?;
        if rec.registered.load(Ordering::Acquire) == 0 {
            return None;
        }

        Some(Self {
            slot,
            lapic_id: rec.lapic_id.load(Ordering::Acquire),
            core_kind: rec.core_kind.load(Ordering::Acquire),
            hfi_cpuid: IntelHfiCpuid::from_profile_storage(
                rec.hfi_flags.load(Ordering::Acquire),
                rec.hfi_eax.load(Ordering::Acquire),
                rec.hfi_ebx.load(Ordering::Acquire),
                rec.hfi_ecx.load(Ordering::Acquire),
                rec.hfi_edx.load(Ordering::Acquire),
            ),
        })
    }

    pub fn for_lapic_id(lapic_id: u32) -> Option<Self> {
        let slot = percpu::slot_for_lapic_id(lapic_id) as u32;
        let profile = Self::for_slot(slot)?;
        if profile.lapic_id == lapic_id {
            Some(profile)
        } else {
            None
        }
    }

    pub const fn slot(self) -> u32 {
        self.slot
    }

    pub const fn lapic_id(self) -> u32 {
        self.lapic_id
    }

    pub const fn core_kind(self) -> u8 {
        self.core_kind
    }

    pub fn core_kind_name(self) -> &'static str {
        match self.core_kind {
            crate::workers::CORE_KIND_PERF => "perf",
            crate::workers::CORE_KIND_EFF => "eff",
            _ => "unknown",
        }
    }

    pub(crate) const fn hfi_cpuid(self) -> IntelHfiCpuid {
        self.hfi_cpuid
    }

    pub const fn is_bsp(self) -> bool {
        self.slot == 0
    }

    pub const fn is_perf(self) -> bool {
        self.core_kind == crate::workers::CORE_KIND_PERF
    }

    pub const fn is_eff(self) -> bool {
        self.core_kind == crate::workers::CORE_KIND_EFF
    }

    pub fn register_worker_spawner(self, spawner: Spawner) {
        crate::workers::register_core_spawner(self.slot, self.core_kind, spawner);
    }
}

pub fn init_profiles(total_slots: usize) {
    CPU_PROFILE_INIT.call_once(|| {
        if total_slots == 0 {
            return;
        }

        let mut records: Vec<CpuProfileRecord> = Vec::with_capacity(total_slots);
        for _ in 0..total_slots {
            records.push(CpuProfileRecord::new());
        }

        let mut boxed = records.into_boxed_slice();
        let ptr = boxed.as_mut_ptr();
        let len = boxed.len();
        core::mem::forget(boxed);

        CPU_PROFILE_PTR.store(ptr, Ordering::Release);
        CPU_PROFILE_LEN.store(len, Ordering::Release);
    });
}

pub fn register_current_profile() -> Option<CpuProfile> {
    let cpu_ptr = percpu::try_this_cpu_ptr();
    if cpu_ptr.is_null() {
        return None;
    }

    let cpu = unsafe { &*cpu_ptr };
    let profile = CpuProfile::detected(cpu.cpu_index(), cpu.lapic_id(), intel_core_kind_hint());
    store_profile(profile);
    Some(profile)
}

pub fn register_current_worker_spawner(spawner: Spawner) -> Option<CpuProfile> {
    let profile = register_current_profile()?;
    profile.register_worker_spawner(spawner);
    if profile.slot() > 1 {
        crate::r::readiness::set(crate::r::readiness::BACKGROUND_AP_WORKER_READY);
    }
    Some(profile)
}

fn enter_ap_runtime(spawner: Spawner) -> ! {
    let _profile = register_current_worker_spawner(spawner)
        .unwrap_or_else(|| CpuProfile::current().unwrap_or(CpuProfile::new(0, 0, 0)));
    crate::smp::mark_online();
    exceptions::load_this_cpu();
    runtime::run_ap_forever()
}



pub fn can_restart_current_worker_ap_from_panic() -> bool {
    // Replacing the executor cannot retire a VM-owned continuation, restore
    // its realm or release its admission. Native guest abort uses the saved
    // carrier boundary instead. Retain a kernel panic in such a context for
    // diagnosis rather than advertising an empty replacement as recovery.
    if crate::hv::current_vm_id().is_some()
        || crate::hv::current_guest_execution_context_vm_id().is_some()
        || crate::r::kernel_task_domain::current().vm_id.is_some()
    {
        return false;
    }
    let Some(profile) = CpuProfile::current() else { return false };
    if profile.slot() < 2 {
        return false;
    }
    // A current host task says nothing about suspended guests on this CPU.
    // Once a spawner is published, remote owners can enqueue concurrently;
    // even a momentarily empty executor is not disposable. Only an AP that
    // has not joined shared scheduling may take this startup retry path.
    crate::workers::spawner_for_slot(profile.slot()).is_none()
}

pub fn restart_current_worker_ap_from_panic() -> ! {
    unsafe { enable_sse() };
    crate::microcode::apply_selected_to_current_cpu("ap-restart");

    let cpu = percpu::this_cpu();
    let slot = cpu.cpu_index();
    let lapic_id = cpu.lapic_id();

    crate::log!("PANIC PANIC PANIC: restarting worker ap slot={} lapic={}\n", slot, lapic_id);

    percpu::init_ap(lapic_id, slot);
    if slot > 1 {
        crate::hv::enter_vmx_root_for_current_cpu_contract()
            .expect("VMX core contract failed during AP restart");
    }
    let ex = percpu::init_executor();
    let spawner = ex.spawner();
    let _profile = register_current_worker_spawner(spawner);
    exceptions::load_this_cpu();
    exceptions::complete_worker_panic_restart();
    runtime::run_ap_forever()
}

#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn ap_start(_cpu: &LimineCpu) -> ! {
    core::arch::naked_asm!(
        "call trueos_early_enable_avx_state",
        "jmp {inner}",
        inner = sym ap_start_rust,
    );
}

unsafe extern "C" fn ap_start_rust(cpu: &LimineCpu) -> ! {
    crate::microcode::apply_selected_to_current_cpu("ap");
    let lapic_id = crate::limine::mp_cpu_id(cpu);
    let slot = percpu::slot_for_lapic_id(lapic_id);
    percpu::init_ap(lapic_id, slot as u32);
    if slot > 1 {
        crate::hv::enter_vmx_root_for_current_cpu_contract()
            .expect("VMX core contract failed during AP startup");
    }
    let ex = percpu::init_executor();
    let spawner = ex.spawner();
    enter_ap_runtime(spawner)
}

/// Enter a replacement generation after the FULLFORGET trampoline has already
/// supplied a transition stack, LAPIC identity, and CPU slot.
pub(crate) unsafe fn warm_ap_start(lapic_id: u32, cpu_index: u32) -> ! {
    crate::microcode::apply_selected_to_current_cpu("warm-ap");
    percpu::init_ap(lapic_id, cpu_index);
    // Interrupts remain disabled across the handoff. Load the candidate IDT
    // before this AP creates fresh VMX/executor state and opens its AP loop.
    exceptions::load_this_cpu();
    if cpu_index > 1 {
        crate::hv::enter_vmx_root_for_current_cpu_contract()
            .expect("VMX core contract failed during warm AP startup");
    }
    let ex = percpu::init_executor();
    enter_ap_runtime(ex.spawner())
}

pub(crate) fn intel_core_kind_hint() -> u8 {
    detect_current_core_kind()
}

fn detect_current_core_kind() -> u8 {
    let r0 = __cpuid(0);
    let max = r0.eax;
    if max < 0x1A {
        return crate::workers::CORE_KIND_UNKNOWN;
    }
    let r = __cpuid(0x1A);
    let core_type = (r.eax >> 24) as u8;
    match core_type {
        0x40 => crate::workers::CORE_KIND_PERF,
        0x20 => crate::workers::CORE_KIND_EFF,
        _ => crate::workers::CORE_KIND_UNKNOWN,
    }
}

fn profile_record(slot: usize) -> Option<&'static CpuProfileRecord> {
    let ptr = CPU_PROFILE_PTR.load(Ordering::Acquire);
    let len = CPU_PROFILE_LEN.load(Ordering::Acquire);
    if ptr.is_null() || slot >= len {
        return None;
    }
    Some(unsafe { &*ptr.add(slot) })
}

fn store_profile(profile: CpuProfile) {
    let Some(rec) = profile_record(profile.slot as usize) else {
        return;
    };

    rec.lapic_id.store(profile.lapic_id, Ordering::Release);
    rec.core_kind.store(profile.core_kind, Ordering::Release);
    rec.hfi_eax.store(profile.hfi_cpuid.eax, Ordering::Release);
    rec.hfi_ebx.store(profile.hfi_cpuid.ebx, Ordering::Release);
    rec.hfi_ecx.store(profile.hfi_cpuid.ecx, Ordering::Release);
    rec.hfi_edx.store(profile.hfi_cpuid.edx, Ordering::Release);
    rec.hfi_flags
        .store(profile.hfi_cpuid.profile_storage_flags(), Ordering::Release);
    rec.registered.store(1, Ordering::Release);
}

pub unsafe fn enable_sse() {
    let mut cr0 = Cr0::read();
    cr0.remove(Cr0Flags::EMULATE_COPROCESSOR);
    cr0.remove(Cr0Flags::TASK_SWITCHED);
    cr0.insert(Cr0Flags::MONITOR_COPROCESSOR | Cr0Flags::NUMERIC_ERROR);
    Cr0::write(cr0);

    let mut cr4 = Cr4::read();
    cr4.insert(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE);
    let avx_state_probe = probe_xsave_avx_state();
    if avx_state_probe == SimdReason::Enabled {
        cr4.insert(Cr4Flags::OSXSAVE);
    }
    Cr4::write(cr4);

    if avx_state_probe == SimdReason::Enabled {
        const XCR0_X87: u64 = 1 << 0;
        const XCR0_SSE: u64 = 1 << 1;
        const XCR0_YMM: u64 = 1 << 2;
        unsafe { xsetbv(0, XCR0_X87 | XCR0_SSE | XCR0_YMM) };
        let xcr0 = unsafe { xgetbv(0) };
        if (xcr0 & (XCR0_X87 | XCR0_SSE | XCR0_YMM)) == (XCR0_X87 | XCR0_SSE | XCR0_YMM) {
            XSAVE_AVX_ENABLED.store(true, Ordering::Release);
            XSAVE_AVX_REASON.store(SimdReason::Enabled as u8, Ordering::Release);
        } else {
            XSAVE_AVX_ENABLED.store(false, Ordering::Release);
            XSAVE_AVX_REASON.store(SimdReason::Xcr0MissingYmm as u8, Ordering::Release);
        }
    } else {
        XSAVE_AVX_ENABLED.store(false, Ordering::Release);
        XSAVE_AVX_REASON.store(avx_state_probe as u8, Ordering::Release);
    }

    // Reset the x87 and SSE control state so newly started cores begin from a
    // known-good environment before any C/Rust/QuickJS float code runs.
    core::arch::asm!("fninit", options(nostack, preserves_flags));
    let mxcsr: u32 = 0x1F80;
    core::arch::asm!(
        "ldmxcsr [{mxcsr_ptr}]",
        mxcsr_ptr = in(reg) &mxcsr,
        options(nostack, preserves_flags, readonly),
    );
}

/// Record the state established by `trueos_early_enable_avx_state` without
/// repeating its control-register and MXCSR writes. AP entry stubs already run
/// the same assembly initializer before entering Rust.
pub fn record_early_avx_state() {
    const XCR0_X87_SSE_YMM: u64 = (1 << 0) | (1 << 1) | (1 << 2);

    let probed = probe_xsave_avx_state();
    let enabled = probed == SimdReason::Enabled
        && Cr4::read().contains(Cr4Flags::OSXSAVE)
        && unsafe { xgetbv(0) } & XCR0_X87_SSE_YMM == XCR0_X87_SSE_YMM;
    let reason = if probed != SimdReason::Enabled {
        probed
    } else if enabled {
        SimdReason::Enabled
    } else {
        SimdReason::Xcr0MissingYmm
    };
    XSAVE_AVX_ENABLED.store(enabled, Ordering::Release);
    XSAVE_AVX_REASON.store(reason as u8, Ordering::Release);
}

pub fn sha_ni_hardware_supported() -> bool {
    let cpuid = CpuId::new();
    let Some(features) = cpuid.get_feature_info() else {
        return false;
    };
    let Some(ext) = cpuid.get_extended_feature_info() else {
        return false;
    };
    features.has_ssse3() && features.has_sse41() && ext.has_sha()
}

pub fn sse42_hardware_supported() -> bool {
    CpuId::new()
        .get_feature_info()
        .is_some_and(|features| features.has_sse42())
}

pub fn pclmulqdq_hardware_supported() -> bool {
    CpuId::new()
        .get_feature_info()
        .is_some_and(|features| features.has_pclmulqdq())
}

pub fn verify_baseline_features() {
    let cpuid = CpuId::new();
    let features = cpuid.get_feature_info();
    let extended = cpuid.get_extended_feature_info();
    let extended_cpu = cpuid.get_extended_processor_and_feature_identifiers();
    let sse2 = features.as_ref().is_some_and(|f| f.has_sse2());
    let sse3 = features.as_ref().is_some_and(|f| f.has_sse3());
    let ssse3 = features.as_ref().is_some_and(|f| f.has_ssse3());
    let sse41 = features.as_ref().is_some_and(|f| f.has_sse41());
    let sse42 = features.as_ref().is_some_and(|f| f.has_sse42());
    let popcnt = features.as_ref().is_some_and(|f| f.has_popcnt());
    let cmpxchg16b = features.as_ref().is_some_and(|f| f.has_cmpxchg16b());
    let pclmulqdq = features.as_ref().is_some_and(|f| f.has_pclmulqdq());
    let xsave = features.as_ref().is_some_and(|f| f.has_xsave());
    let avx = features.as_ref().is_some_and(|f| f.has_avx());
    let f16c = features.as_ref().is_some_and(|f| f.has_f16c());
    let fma = features.as_ref().is_some_and(|f| f.has_fma());
    let movbe = features.as_ref().is_some_and(|f| f.has_movbe());
    let bmi1 = extended.as_ref().is_some_and(|f| f.has_bmi1());
    let bmi2 = extended.as_ref().is_some_and(|f| f.has_bmi2());
    let avx2 = extended.as_ref().is_some_and(|f| f.has_avx2());
    let sha = extended.as_ref().is_some_and(|f| f.has_sha());
    let lahfsahf = extended_cpu.as_ref().is_some_and(|f| f.has_lahf_sahf());
    let lzcnt = extended_cpu.as_ref().is_some_and(|f| f.has_lzcnt());
    let xcr0_ymm = XSAVE_AVX_ENABLED.load(Ordering::Acquire);
    if !(sse2
        && sse3
        && ssse3
        && sse41
        && sse42
        && popcnt
        && cmpxchg16b
        && pclmulqdq
        && xsave
        && avx
        && f16c
        && avx2
        && fma
        && movbe
        && bmi1
        && bmi2
        && lzcnt
        && lahfsahf
        && sha
        && xcr0_ymm)
    {
        panic!(
            "CPU missing required x86-64-v3 baseline for TRUEOS kernel: sse2={} sse3={} ssse3={} sse4.1={} sse4.2={} popcnt={} cmpxchg16b={} pclmulqdq={} xsave={} avx={} f16c={} avx2={} fma={} movbe={} bmi1={} bmi2={} lzcnt={} lahf_sahf={} sha={} xcr0_ymm={}",
            sse2, sse3, ssse3, sse41, sse42, popcnt, cmpxchg16b, pclmulqdq, xsave, avx,
            f16c, avx2, fma, movbe, bmi1, bmi2, lzcnt, lahfsahf, sha, xcr0_ymm
        );
    }
}

pub fn simd_status() -> SimdStatus {
    let avx_state_enabled = XSAVE_AVX_ENABLED.load(Ordering::Acquire);
    let avx_state_reason = SimdReason::from_u8(XSAVE_AVX_REASON.load(Ordering::Acquire));
    let avx2_fma_reason = if avx_state_enabled {
        probe_avx2_fma()
    } else {
        avx_state_reason
    };
    SimdStatus {
        avx_state_enabled,
        avx_state_reason,
        avx2_fma_ready: avx2_fma_reason == SimdReason::Enabled,
        avx2_fma_reason,
    }
}

/// Return the extended-state components enabled on the current CPU.
///
/// A zero mask means that this CPU must use the legacy FXSAVE boundary. Reading
/// XCR0 here keeps the VMX boundary tied to the AP that will actually execute
/// XSAVE/XRSTOR; snapshot restore separately rejects a move to an incompatible
/// lane.
pub(crate) fn vmx_xsave_mask() -> u64 {
    const XCR0_X87_SSE_YMM: u64 = (1 << 0) | (1 << 1) | (1 << 2);

    if Cr4::read().contains(Cr4Flags::OSXSAVE)
        && unsafe { xgetbv(0) } & XCR0_X87_SSE_YMM == XCR0_X87_SSE_YMM
    {
        XCR0_X87_SSE_YMM
    } else {
        0
    }
}

fn probe_xsave_avx_state() -> SimdReason {
    let Some(features) = CpuId::new().get_feature_info() else {
        return SimdReason::MissingXsave;
    };
    if !features.has_xsave() {
        SimdReason::MissingXsave
    } else if !features.has_avx() {
        SimdReason::MissingAvx
    } else {
        SimdReason::Enabled
    }
}

fn probe_avx2_fma() -> SimdReason {
    let cpuid = CpuId::new();
    let Some(features) = cpuid.get_feature_info() else {
        return SimdReason::MissingAvx;
    };
    if !features.has_avx() {
        return SimdReason::MissingAvx;
    }
    if !features.has_fma() {
        return SimdReason::MissingFma;
    }

    if !cpuid
        .get_extended_feature_info()
        .map(|features| features.has_avx2())
        .unwrap_or(false)
    {
        return SimdReason::MissingAvx2;
    }

    SimdReason::Enabled
}

#[inline(always)]
unsafe fn xsetbv(xcr: u32, value: u64) {
    let eax = value as u32;
    let edx = (value >> 32) as u32;
    unsafe {
        core::arch::asm!(
            "xsetbv",
            in("ecx") xcr,
            in("eax") eax,
            in("edx") edx,
            options(nostack, preserves_flags),
        );
    }
}

#[inline(always)]
unsafe fn xgetbv(xcr: u32) -> u64 {
    let eax: u32;
    let edx: u32;
    unsafe {
        core::arch::asm!(
            "xgetbv",
            in("ecx") xcr,
            out("eax") eax,
            out("edx") edx,
            options(nostack, preserves_flags),
        );
    }
    ((edx as u64) << 32) | eax as u64
}
