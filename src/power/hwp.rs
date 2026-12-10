//! Intel HWP ("Speed Shift") state per logical CPU, and the policy the OS asks
//! each core to follow.
//!
//! Nothing in the boot path asks the CPU for a frequency, so every core keeps
//! whatever the firmware left until the first request (F11, `cpu`, or
//! `tlb hwp apply`). Hardware thermal, power and current limits still win over
//! the request.
//!
//! MSRs are per CPU, so each CPU applies and reports for itself. That happens
//! passively, like the thermal cache: a CPU checks a generation counter in
//! [`poll_current_cpu`] whenever it is awake for another reason. A halted CPU
//! is never woken for this, so it answers at its next natural wake-up. Until
//! the first request no MSR is touched at all.
use alloc::{format, string::String, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use raw_cpuid::CpuId;
use x86_64::registers::model_specific::Msr;

use super::hwp_policy::{Profile, Setting, resolve_request};
use crate::wait;

const MSR_PERF_STATUS: u32 = 0x198;
const MSR_PERF_CTL: u32 = 0x199;
const MSR_MISC_ENABLE: u32 = 0x1A0;
const MSR_PM_ENABLE: u32 = 0x770;
const MSR_HWP_CAPABILITIES: u32 = 0x771;
const MSR_HWP_REQUEST: u32 = 0x774;

const PM_ENABLE_HWP: u64 = 1;
const TURBO_DISABLE_BIT: u64 = 1 << 38;

const SLOTS: usize = crate::allcaps::hv::VM_CPU_SLOT_LIMIT;
const FIELDS: usize = 9;
const FIELD_STAMPED_GENERATION: usize = 0;
const FIELD_STAMP_MS: usize = 1;
const FIELD_APPLY_RESULT: usize = 8;
const WAIT_MS: u64 = 800;
const REFRESH_MS: u64 = 10_000;

const RET_OK: u64 = 0;
const RET_UNSUPPORTED: u64 = 1;
const RET_NO_CAPABILITIES: u64 = 2;

const CUSTOM_PROFILE: u8 = u8::MAX;

/// Which policy slot a core follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreKind {
    Performance,
    Efficiency,
}

impl CoreKind {
    pub fn of_slot(slot: usize) -> Self {
        match crate::workers::core_kind_for_slot(slot as u32) {
            crate::workers::CORE_KIND_EFF => Self::Efficiency,
            _ => Self::Performance,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Performance => "P",
            Self::Efficiency => "E",
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

/// Raw per-CPU state. `capabilities` and `request` are zero while HWP is off,
/// because reading them before HWP is enabled can fault.
#[derive(Clone, Copy, Debug, Default)]
pub struct Record {
    pub slot: usize,
    pub hwp_supported: bool,
    pub hwp_enabled: bool,
    pub capabilities: u64,
    pub request: u64,
    pub perf_status: u64,
    pub perf_ctl: u64,
    pub misc_enable: u64,
    pub apply_result: u64,
    /// Request generation this CPU last handled.
    pub generation: u64,
    /// Milliseconds since this CPU published the record.
    pub age_ms: u64,
}

impl Record {
    pub fn highest(&self) -> u8 {
        self.capabilities as u8
    }

    pub fn guaranteed(&self) -> u8 {
        (self.capabilities >> 8) as u8
    }

    pub fn efficient(&self) -> u8 {
        (self.capabilities >> 16) as u8
    }

    pub fn lowest(&self) -> u8 {
        (self.capabilities >> 24) as u8
    }

    pub fn request_min(&self) -> u8 {
        self.request as u8
    }

    pub fn request_max(&self) -> u8 {
        (self.request >> 8) as u8
    }

    pub fn request_desired(&self) -> u8 {
        (self.request >> 16) as u8
    }

    pub fn request_epp(&self) -> u8 {
        (self.request >> 24) as u8
    }

    pub fn current_ratio(&self) -> u8 {
        (self.perf_status >> 8) as u8
    }

    pub fn requested_ratio(&self) -> u8 {
        (self.perf_ctl >> 8) as u8
    }

    pub fn turbo_disabled(&self) -> bool {
        self.misc_enable & TURBO_DISABLE_BIT != 0
    }
}

#[derive(Debug, Default)]
pub struct Report {
    pub records: Vec<Record>,
    pub generation: u64,
    pub online_cpus: usize,
    /// Online CPUs that had not handled this request when the wait ended.
    pub pending_cpus: usize,
}

static GENERATION: AtomicU64 = AtomicU64::new(0);
// Sticky: once requested, a CPU that wakes later still applies it.
static APPLY: AtomicBool = AtomicBool::new(false);
static PROFILE: AtomicU8 = AtomicU8::new(Profile::Performance.index());
static POLICY: [AtomicU64; 2] = [
    AtomicU64::new(Profile::Performance.setting().pack()),
    AtomicU64::new(Profile::Performance.setting().pack()),
];
static SEEN: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static TABLE: [[AtomicU64; FIELDS]; SLOTS] =
    [const { [const { AtomicU64::new(0) }; FIELDS] }; SLOTS];

fn now_ms() -> u64 {
    crate::chronos::monotonic_nanos() / 1_000_000
}

pub fn setting(kind: CoreKind) -> Setting {
    Setting::unpack(POLICY[kind.index()].load(Ordering::Acquire))
}

/// The active named profile, or `None` after a per-kind edit.
pub fn profile() -> Option<Profile> {
    Profile::from_index(PROFILE.load(Ordering::Acquire))
}

pub fn set_profile(profile: Profile) {
    for policy in &POLICY {
        policy.store(profile.setting().pack(), Ordering::Release);
    }
    PROFILE.store(profile.index(), Ordering::Release);
}

/// Replaces one field of one core kind's setting from text like `max 40`.
pub fn edit_setting(kind: CoreKind, text: &str) -> Result<Setting, &'static str> {
    let edited = setting(kind).edit(text)?;
    POLICY[kind.index()].store(edited.pack(), Ordering::Release);
    PROFILE.store(CUSTOM_PROFILE, Ordering::Release);
    Ok(edited)
}

pub fn policy_text() -> String {
    let requested = if !APPLY.load(Ordering::Acquire) {
        " (not requested yet, CPUs still in the firmware state)"
    } else {
        ""
    };
    format!(
        "profile {}{requested} | P {} | E {}",
        profile().map_or("custom", Profile::name),
        setting(CoreKind::Performance).describe(),
        setting(CoreKind::Efficiency).describe(),
    )
}

/// Starts a request that every CPU applies when it next polls. Only touches
/// atomics, so it is safe from a hotkey hook.
pub fn request_apply() -> u64 {
    APPLY.store(true, Ordering::Release);
    GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

/// F11: jump to the performance profile, or back to balanced if it is
/// already active. Returns the profile now requested.
pub fn toggle_boost() -> Profile {
    let next = if profile() == Some(Profile::Performance) {
        Profile::Balanced
    } else {
        Profile::Performance
    };
    set_profile(next);
    request_apply();
    next
}

fn hwp_supported() -> bool {
    super::caps().is_some_and(|caps| caps.vendor_intel && caps.has_msr && caps.has_hwp)
}

fn eist_supported() -> bool {
    super::caps().is_some_and(|caps| caps.vendor_intel && caps.has_msr && caps.has_eist)
}

fn epp_supported() -> bool {
    CpuId::new()
        .get_thermal_power_info()
        .is_some_and(|info| info.has_hwp_energy_performance_preference())
}

fn read_local(slot: usize) -> Record {
    let mut record = Record {
        slot,
        hwp_supported: hwp_supported(),
        ..Record::default()
    };
    if record.hwp_supported {
        record.hwp_enabled = unsafe { Msr::new(MSR_PM_ENABLE).read() } & PM_ENABLE_HWP != 0;
    }
    if record.hwp_enabled {
        record.capabilities = unsafe { Msr::new(MSR_HWP_CAPABILITIES).read() };
        record.request = unsafe { Msr::new(MSR_HWP_REQUEST).read() };
    }
    if eist_supported() {
        record.perf_status = unsafe { Msr::new(MSR_PERF_STATUS).read() };
        record.perf_ctl = unsafe { Msr::new(MSR_PERF_CTL).read() };
    }
    if super::caps().is_some_and(|caps| caps.vendor_intel && caps.has_msr) {
        record.misc_enable = unsafe { Msr::new(MSR_MISC_ENABLE).read() };
    }
    record
}

fn apply_local(slot: usize) -> u64 {
    if !hwp_supported() {
        return RET_UNSUPPORTED;
    }
    let mut pm_enable = Msr::new(MSR_PM_ENABLE);
    if unsafe { pm_enable.read() } & PM_ENABLE_HWP == 0 {
        // Enabling is one-way until the next reset.
        unsafe { pm_enable.write(PM_ENABLE_HWP) };
    }
    let capabilities = unsafe { Msr::new(MSR_HWP_CAPABILITIES).read() };
    let mut request = Msr::new(MSR_HWP_REQUEST);
    let previous = unsafe { request.read() };
    let wanted = setting(CoreKind::of_slot(slot));
    let Some(word) = resolve_request(capabilities, previous, wanted, epp_supported()) else {
        return RET_NO_CAPABILITIES;
    };
    unsafe { request.write(word) };

    let mut misc = Msr::new(MSR_MISC_ENABLE);
    let value = unsafe { misc.read() };
    if value & TURBO_DISABLE_BIT != 0 {
        unsafe { misc.write(value & !TURBO_DISABLE_BIT) };
    }
    RET_OK
}

fn publish(record: &Record) {
    let Some(row) = TABLE.get(record.slot) else {
        return;
    };
    let flags = u64::from(record.hwp_supported) | u64::from(record.hwp_enabled) << 1;
    row[FIELD_STAMP_MS].store(now_ms(), Ordering::Relaxed);
    row[2].store(flags, Ordering::Relaxed);
    row[3].store(record.capabilities, Ordering::Relaxed);
    row[4].store(record.request, Ordering::Relaxed);
    row[5].store(record.perf_status, Ordering::Relaxed);
    row[6].store(record.perf_ctl, Ordering::Relaxed);
    row[7].store(record.misc_enable, Ordering::Relaxed);
    row[FIELD_APPLY_RESULT].store(record.apply_result, Ordering::Relaxed);
    // Stored plus one so that zero means "never published".
    row[FIELD_STAMPED_GENERATION].store(record.generation + 1, Ordering::Release);
}

fn from_table(slot: usize) -> Option<Record> {
    let row = TABLE.get(slot)?;
    let stamped = row[FIELD_STAMPED_GENERATION].load(Ordering::Acquire);
    if stamped == 0 {
        return None;
    }
    let flags = row[2].load(Ordering::Relaxed);
    Some(Record {
        slot,
        hwp_supported: flags & 1 != 0,
        hwp_enabled: flags & 2 != 0,
        capabilities: row[3].load(Ordering::Relaxed),
        request: row[4].load(Ordering::Relaxed),
        perf_status: row[5].load(Ordering::Relaxed),
        perf_ctl: row[6].load(Ordering::Relaxed),
        misc_enable: row[7].load(Ordering::Relaxed),
        apply_result: row[FIELD_APPLY_RESULT].load(Ordering::Relaxed),
        generation: stamped - 1,
        age_ms: now_ms().saturating_sub(row[FIELD_STAMP_MS].load(Ordering::Relaxed)),
    })
}

/// Handles a new request on the calling CPU and keeps its snapshot fresh.
/// Cheap when nothing was ever requested: one atomic load. Call it wherever
/// the CPU is already awake.
pub fn poll_current_cpu() {
    let generation = GENERATION.load(Ordering::Acquire);
    if generation == 0 {
        return;
    }
    let slot = crate::percpu::current_slot();
    let (Some(seen), Some(row)) = (SEEN.get(slot), TABLE.get(slot)) else {
        return;
    };
    let is_new = seen.load(Ordering::Acquire) != generation;
    let stale = now_ms().saturating_sub(row[FIELD_STAMP_MS].load(Ordering::Relaxed)) >= REFRESH_MS;
    if !is_new && !stale {
        return;
    }
    let result = if is_new && APPLY.load(Ordering::Acquire) {
        apply_local(slot)
    } else {
        row[FIELD_APPLY_RESULT].load(Ordering::Relaxed)
    };
    let mut record = read_local(slot);
    record.apply_result = result;
    record.generation = generation;
    publish(&record);
    seen.store(generation, Ordering::Release);
}

/// Starts a new request and gives awake CPUs `wait_ms` to answer; zero returns
/// the previous snapshots at once. Pass `apply` to also (re)apply the policy.
pub fn run(apply: bool, wait_ms: u64, total_cpus: usize, online: impl Fn(usize) -> bool) -> Report {
    let generation = if apply {
        request_apply()
    } else {
        GENERATION.fetch_add(1, Ordering::AcqRel) + 1
    };
    poll_current_cpu();

    let pending = |slot: usize| {
        slot < SLOTS && online(slot) && SEEN[slot].load(Ordering::Acquire) != generation
    };
    let deadline = now_ms().saturating_add(wait_ms);
    let mut pending_cpus;
    loop {
        pending_cpus = (0..total_cpus).filter(|&slot| pending(slot)).count();
        if pending_cpus == 0 || now_ms() >= deadline {
            break;
        }
        wait::spin_step();
    }

    Report {
        records: (0..total_cpus).filter_map(from_table).collect(),
        generation,
        online_cpus: (0..total_cpus).filter(|&slot| online(slot)).count(),
        pending_cpus,
    }
}

pub const DEFAULT_WAIT_MS: u64 = WAIT_MS;
