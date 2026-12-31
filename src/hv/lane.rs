extern crate alloc;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use crate::r::spawn_spec::SpawnPlacement;
use crate::workers::WorkerSpawner;

const AP2_FIRST_CARRIER_SLOT: u32 = 2;

const LANE_FREE: u8 = 0;
const LANE_VM_HULL: u8 = 1;
const LANE_TOKIO_BLOCKING: u8 = 2;
const LANE_WORKER: u8 = 3;
const LANE_GUEST_COMPUTE: u8 = 4;
const LANE_QUARANTINED: u8 = u8::MAX;

static LANE_OWNER: [AtomicU8; crate::allcaps::hv::VM_CPU_SLOT_LIMIT] =
    [const { AtomicU8::new(LANE_FREE) }; crate::allcaps::hv::VM_CPU_SLOT_LIMIT];
static LANE_VM_OWNER: [AtomicU8; crate::allcaps::hv::VM_CPU_SLOT_LIMIT] =
    [const { AtomicU8::new(0) }; crate::allcaps::hv::VM_CPU_SLOT_LIMIT];
static LANE_RR: AtomicU64 = AtomicU64::new(0);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LaneRole {
    VmHull,
    TokioBlocking,
    Worker,
    GuestCompute,
}

impl LaneRole {
    const fn code(self) -> u8 {
        match self {
            Self::VmHull => LANE_VM_HULL,
            Self::TokioBlocking => LANE_TOKIO_BLOCKING,
            Self::Worker => LANE_WORKER,
            Self::GuestCompute => LANE_GUEST_COMPUTE,
        }
    }

    pub const fn owner_label(self) -> &'static str {
        match self {
            Self::VmHull => "hull",
            Self::TokioBlocking => "tokio-blocking-lane",
            Self::Worker => "TRUEOS-executor-lane",
            Self::GuestCompute => "guest-compute-lane",
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LaneProfile {
    pub role: LaneRole,
    pub placement: SpawnPlacement,
}

/// A soft preference among otherwise eligible, exclusively leased carriers.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CorePreference {
    Any,
    /// Prefer a registered performance core; fall back when none can be leased.
    PreferPerformance,
}

#[derive(Clone)]
struct LaneCandidate {
    slot: u32,
    core_kind: u8,
    spawner: WorkerSpawner,
}

pub struct LaneTarget {
    pub slot: u32,
    pub core_kind: u8,
    pub spawner: WorkerSpawner,
    pub lease: LaneLease,
}

#[derive(Debug)]
pub struct LaneLease {
    slot: u32,
    role: LaneRole,
    wls_identity: Option<crate::wls::WorkerIdentityLease>,
    armed: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LanePickError {
    MissingWorkerLane,
    MissingReservedVmLane,
    Busy,
}

impl LanePickError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingWorkerLane => "no AP2+ worker lanes are registered",
            Self::MissingReservedVmLane => "no AP2+ reserved VM lanes are registered",
            Self::Busy => "matching runtime carrier lanes are currently leased",
        }
    }
}

impl LaneLease {
    fn release(&mut self) {
        if !self.armed {
            return;
        }

        if self.role == LaneRole::VmHull && !crate::hv::vpid::lane_reusable(self.slot as usize) {
            if let Some(owner) = LANE_OWNER.get(self.slot as usize) {
                let _ = owner.compare_exchange(
                    self.role.code(),
                    LANE_QUARANTINED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            crate::hv::hverrorf(format_args!(
                "hv: lane quarantine slot={} role={} vpid_state={} action=deny-executor-reuse-until-reboot",
                self.slot,
                self.role.owner_label(),
                crate::hv::vpid::lane_state_name(self.slot as usize),
            ));
            self.armed = false;
            return;
        }

        drop(self.wls_identity.take());
        if let Some(owner) = LANE_OWNER.get(self.slot as usize) {
            if owner
                .compare_exchange(self.role.code(), LANE_FREE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
                && let Some(vm_owner) = LANE_VM_OWNER.get(self.slot as usize)
            {
                vm_owner.store(0, Ordering::Release);
            }
        }
        self.armed = false;
    }

    pub(crate) fn release_now(&mut self) {
        self.release();
    }

    pub(crate) const fn slot(&self) -> u32 {
        self.slot
    }

    pub(crate) fn enter_wls(&self) -> crate::wls::WorkerIdentityGuard {
        self.wls_identity
            .as_ref()
            .expect("guest lane missing WLS identity")
            .enter()
    }

    pub fn set_vm_owner(&mut self, vm_id: u8) {
        if !self.armed {
            return;
        }
        if let Some(owner) = LANE_VM_OWNER.get(self.slot as usize) {
            owner.store(vm_id.saturating_add(1), Ordering::Release);
        }
    }

    pub fn clear_vm_owner(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(owner) = LANE_VM_OWNER.get(self.slot as usize) {
            owner.store(0, Ordering::Release);
        }
    }
}

impl Drop for LaneLease {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn pick_carrier_lane(profile: LaneProfile) -> Result<LaneTarget, LanePickError> {
    pick_carrier_lane_with_preference(profile, CorePreference::Any)
}

pub fn pick_carrier_lane_with_preference(
    profile: LaneProfile,
    preference: CorePreference,
) -> Result<LaneTarget, LanePickError> {
    let missing_error = match profile.placement {
        SpawnPlacement::Worker => LanePickError::MissingWorkerLane,
        SpawnPlacement::ReservedVmLane => LanePickError::MissingReservedVmLane,
    };

    let pool = collect_candidates(profile);
    if pool.is_empty() {
        return Err(missing_error);
    }

    let start = LANE_RR.fetch_add(1, Ordering::Relaxed) as usize;
    let target = match preference {
        CorePreference::Any => try_pick_from_tier(&pool, profile.role, start, None),
        CorePreference::PreferPerformance => {
            try_pick_from_tier(&pool, profile.role, start, Some(true))
                .or_else(|| try_pick_from_tier(&pool, profile.role, start, Some(false)))
        }
    };
    target.ok_or(LanePickError::Busy)
}

/// Reserve the dedicated LastAP carrier for a quarantined Blueprint's Hull
/// VMX task so both its Hull and its native/Tokio continuations share LastAP
/// without occupying a general AP2+ P-core.
pub fn pick_quarantined_last_ap_hull_lane() -> Result<LaneTarget, LanePickError> {
    let slot = crate::workers::codex_application_slot()
        .ok_or(LanePickError::MissingReservedVmLane)?;
    let spawner = crate::workers::spawner_for_slot(slot)
        .ok_or(LanePickError::MissingReservedVmLane)?;
    let lease = try_lease(slot, LaneRole::VmHull).ok_or(LanePickError::Busy)?;
    Ok(LaneTarget {
        slot,
        core_kind: crate::workers::core_kind_for_slot(slot),
        spawner,
        lease,
    })
}

fn try_pick_from_tier(
    pool: &[LaneCandidate],
    role: LaneRole,
    start: usize,
    performance: Option<bool>,
) -> Option<LaneTarget> {
    let candidates = pool.iter().filter(|candidate| {
        performance.is_none_or(|preferred| {
            (candidate.core_kind == crate::workers::CORE_KIND_PERF) == preferred
        })
    });
    let count = candidates.clone().count();
    if count == 0 {
        return None;
    }
    // Rotate within the tier itself: interleaved E/unknown slots must not
    // weight one P carrier more heavily than another in the first pass.
    for candidate in candidates.cycle().skip(start % count).take(count) {
        if let Some(lease) = try_lease(candidate.slot, role) {
            return Some(LaneTarget {
                slot: candidate.slot,
                core_kind: candidate.core_kind,
                spawner: candidate.spawner,
                lease,
            });
        }
    }

    None
}

pub fn pick_tokio_blocking_lane() -> Result<LaneTarget, LanePickError> {
    pick_carrier_lane(LaneProfile {
        role: LaneRole::TokioBlocking,
        placement: SpawnPlacement::Worker,
    })
}

#[cfg(feature = "wc3")]
pub(crate) fn try_lease_x86_last_ap() -> Option<(u32, LaneLease)> {
    let slot = crate::workers::last_ap_execution_slot()?;
    crate::workers::spawner_for_slot(slot)?;
    Some((slot, try_lease(slot, LaneRole::TokioBlocking)?))
}

#[cfg(feature = "wc3")]
pub(crate) fn quarantine_x86_lane(slot: usize) {
    if let Some(owner) = LANE_OWNER.get(slot) {
        owner.store(LANE_QUARANTINED, Ordering::Release);
    }
}

pub fn try_lease_tokio_blocking_lane_for_slot(slot: u32) -> Option<LaneLease> {
    if !crate::workers::is_general_background_worker_slot(slot) {
        return None;
    }
    crate::workers::spawner_for_slot(slot)?;
    try_lease(slot, LaneRole::TokioBlocking)
}

/// Lease a carrier for a bounded guest compute task.  The lease is held only
/// while a compute task runs or yields for its duty cooldown; ordinary
/// executor services continue to share the AP.  It prevents a Hull or native
/// carrier from being admitted to the same worker mid-band.
pub fn try_lease_guest_compute_lane_for_slot(slot: u32) -> Option<LaneLease> {
    if !crate::workers::is_general_background_worker_slot(slot) {
        return None;
    }
    crate::workers::spawner_for_slot(slot)?;
    try_lease(slot, LaneRole::GuestCompute)
}

fn collect_candidates(profile: LaneProfile) -> Vec<LaneCandidate> {
    match profile.placement {
        SpawnPlacement::Worker | SpawnPlacement::ReservedVmLane => collect_ap2_candidates(),
    }
}

fn collect_ap2_candidates() -> Vec<LaneCandidate> {
    let mut pool = Vec::new();
    for slot in crate::workers::background_slot_range() {
        if slot < AP2_FIRST_CARRIER_SLOT || !crate::workers::is_general_background_worker_slot(slot)
        {
            continue;
        }
        let Some(spawner) = crate::workers::spawner_for_slot(slot) else {
            continue;
        };
        let core_kind = crate::workers::core_kind_for_slot(slot);
        pool.push(LaneCandidate {
            slot,
            core_kind,
            spawner,
        });
    }
    pool
}

fn try_lease(slot: u32, role: LaneRole) -> Option<LaneLease> {
    let owner = LANE_OWNER.get(slot as usize)?;
    owner
        .compare_exchange(LANE_FREE, role.code(), Ordering::AcqRel, Ordering::Acquire)
        .ok()?;

    let wls_identity = if role == LaneRole::TokioBlocking {
        match crate::wls::try_lease_worker_identity(slot) {
            Some(identity) => Some(identity),
            None => {
                let _ = owner.compare_exchange(
                    role.code(),
                    LANE_FREE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                return None;
            }
        }
    } else {
        None
    };

    Some(LaneLease {
        slot,
        role,
        wls_identity,
        armed: true,
    })
}

pub fn is_carrier_lane_free(slot: u32) -> bool {
    LANE_OWNER
        .get(slot as usize)
        .map(|owner| owner.load(Ordering::Acquire) == LANE_FREE)
        .unwrap_or(false)
}

pub fn vm_owner_for_slot(slot: usize) -> Option<u8> {
    let tagged = LANE_VM_OWNER.get(slot)?.load(Ordering::Acquire);
    tagged.checked_sub(1)
}

pub fn role_for_slot(slot: usize) -> Option<LaneRole> {
    match LANE_OWNER.get(slot)?.load(Ordering::Acquire) {
        LANE_VM_HULL => Some(LaneRole::VmHull),
        LANE_TOKIO_BLOCKING => Some(LaneRole::TokioBlocking),
        LANE_WORKER => Some(LaneRole::Worker),
        LANE_GUEST_COMPUTE => Some(LaneRole::GuestCompute),
        _ => None,
    }
}
