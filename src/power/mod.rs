pub(crate) mod hfi;
pub(crate) mod hwp;
pub(crate) mod hwp_policy;
pub(crate) mod rapl;
pub(crate) mod thermal;
pub(crate) mod turbo;

use raw_cpuid::CpuId;
use spin::Once;

#[derive(Clone, Copy, Debug)]
pub struct PowerCaps {
    pub vendor_intel: bool,
    pub has_msr: bool,
    pub has_eist: bool,
    pub has_hwp: bool,
}

static CAPS: Once<Option<PowerCaps>> = Once::new();

/// Probe only CPUID-backed capabilities. HWP request paths touch their own
/// per-CPU MSRs lazily; boot does not arm or alter a power policy.
pub fn init() {
    let _ = caps();
}

pub fn caps() -> Option<&'static PowerCaps> {
    CAPS.call_once(detect_caps_cpuid_only).as_ref()
}

fn detect_caps_cpuid_only() -> Option<PowerCaps> {
    let cpuid = CpuId::new();
    let vendor_intel = cpuid
        .get_vendor_info()
        .map(|vendor| vendor.as_str() == "GenuineIntel")
        .unwrap_or(false);
    let features = cpuid.get_feature_info()?;
    let has_msr = features.has_msr();
    // EIST/HWP are Intel-specific. On other vendors, treating these bits as
    // authoritative can lead to invalid MSR reads and a #GP.
    let has_eist = vendor_intel && features.has_eist();
    let has_hwp = vendor_intel
        && cpuid
            .get_thermal_power_info()
            .map(|power| power.has_hwp())
            .unwrap_or(false);

    Some(PowerCaps {
        vendor_intel,
        has_msr,
        has_eist,
        has_hwp,
    })
}
