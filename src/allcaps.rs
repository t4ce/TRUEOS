//! Central kernel policy caps and soft limits.
//!
//! Keep hardware register offsets, protocol opcodes, bit flags, and wire-format
//! constants in their driver/protocol modules. Put tunable resource budgets,
//! queue depths, ring sizes, stack sizes, retry limits, and service timing here.

pub(crate) mod shell3 {
    /// Optional pan rasters, including pitch/page padding, per Show instance.
    /// UI4 display leases and the shared Matrix transcript are separate owners.
    pub const SH3_PANBUFFER_CAP_BYTES: usize = 2 * 1024 * 1024;
    /// Four cells per edge: eight extra columns and rows at full budget.
    pub const PANBUFFER_GUARD_CELLS: u32 = 4;
}

pub(crate) mod text_blit {
    // Alder Lake-S/AP5 physical sweep: CPU wins at 270,336 copy pixels,
    // BCS0 wins at 540,672. Use 20% of the lower bound, further capped at half
    // a character row by the owner. Mono stayed CPU-faster through 270,336
    // pixels; this deliberately uses the same smaller, verified ceiling.
    pub const CPU_MONO_MAX_PIXELS: usize = 270_336 / 5;
    pub const CPU_COPY_MAX_PIXELS: usize = 270_336 / 5;
    pub const BENCHMARK: bool = false;
    pub const DIAGNOSTICS: bool = false;
}

pub mod boot {
    pub const BSP_BOOT_STACK_BYTES: usize = 8 * 1024 * 1024;
}

pub mod executor {
    pub const EXEC_BENCH: bool = false;
    /// Short spin iterations before `try_sti_hlt` on idle APs (0 = pure subtractive H-J).
    pub const AP_IDLE_SPIN_BEFORE_HLT_ITERS: u32 = 64;
    #[cfg(feature = "trueos_task_profile")]
    pub const BSP_TASK_PROFILE_ENABLED: bool = true;
    #[cfg(feature = "trueos_task_profile")]
    pub const BSP_TASK_PROFILE_REPORT_MS: u64 = 1_000;
    #[cfg(feature = "trueos_task_profile")]
    pub const BSP_TASK_PROFILE_SLOW_POLL_US: u64 = 2_000;
    #[cfg(feature = "trueos_task_profile")]
    pub const BSP_TASK_PROFILE_SLOTS: usize = 128;
    #[cfg(feature = "trueos_task_profile")]
    pub const BSP_TASK_PROFILE_HISTORY_SLOTS: usize = 1_024;
    #[cfg(feature = "trueos_task_profile")]
    pub const BSP_TASK_PROFILE_WATCHERS: usize = 8;
}

/// Bounds for explicitly admitted CPU-intensive jobs running on AP executors.
///
/// This is deliberately separate from the executor's general task storage:
/// a VNNI/GEMM row shard can occupy a carrier for a substantial amount of
/// time, so its admission must remain bounded by both this storage limit and
/// the number of worker CPUs discovered at runtime.
pub mod cpu_task_pool {
    /// Maximum number of live kernel-dispatched compute jobs. 32 covers a
    /// 30-thread i9/H-class topology after BSP and UI/service reservations
    /// without making the kernel reserve 256 task frames for one service.
    pub const TASK_STORAGE_SLOTS: usize = 32;

    /// XPAPP's software raster workers are admitted as normal work on a
    /// performance AP, but deliberately leave time for the executor's other
    /// services.  Accounting uses measured elapsed carrier time, not number
    /// of submitted row bands.
    pub const GUEST_COMPUTE_DUTY_PERCENT: u64 = 66;
    /// Accumulate small raster bands into a useful burst before sleeping.  The
    /// band code itself is bounded, so this is slack for throughput rather
    /// than permission for an unbounded executor poll.
    pub const GUEST_COMPUTE_BURST_TICKS: u64 = 4;
}

pub mod probes {
    pub const MIO_BOOT_PROBE: bool = false;
    pub(crate) const GNA_PREFERRED_CORE_KIND: u8 = crate::workers::CORE_KIND_EFF;
    pub const INTEL_GPGPU_ARTIFACT_BOOT_SMOKETESTS: bool = false;
    /// Synchronous GT register checkpoints, render-buffer readbacks and boot
    /// EDID logs are useful when explicitly diagnosing a board bring-up path.
    pub const INTEL_BOOT_DIAGNOSTICS: bool = false;
    /// One small, non-display Collapse5/merge arithmetic probe is started by
    /// the boot task registry and verified word-for-word after RCS retirement.
    pub const TOKIO_NET_WRITABLE_TIMEOUT_MS: u64 = 1000;
}

pub mod blueprint {
    // Codex's relocated CLI image exceeds 128 MiB; guest-heap bounds still
    // independently constrain allocation and executable mappings.
    pub const PORTAL_IMAGE_CAP_BYTES: usize = 256 * 1024 * 1024;
    // Retained-scene Blueprints keep their relocated REL image alongside
    // Picasso's runtime asset database. A large embedded GLB therefore needs
    // substantially more guest heap than the image itself. Keep this ceiling
    // above the 2 GiB recommendation that the heavy-graphics profile can
    // derive, rather than silently clamping it to 512 MiB.
    pub const HEAVY_GRAPHICS_HEAP_UPPER_MIB: usize = 2048;
    pub const ASSET_ARCHIVE_CAP_BYTES: usize = 1024 * 1024 * 1024;
    pub const ASSET_DECODE_CAP_BYTES: usize = 2 * 1024 * 1024 * 1024;
    pub const ASSET_FILE_CAP_BYTES: usize = 512 * 1024 * 1024;
    pub const ASSET_ENTRY_COUNT_CAP: usize = 65_536;
    pub const ASSET_PATH_BYTES_CAP: usize = 4096;
    pub const ASSET_PATH_COMPONENT_BYTES_CAP: usize = 255;
    pub const ASSET_WRITE_CHUNK_BYTES: usize = 256 * 1024;
}

pub mod memory {
    /// Softcap for the host kernel heap arena so ~3 GiB stays available in PMM
    /// for high-RAM (`universe-ram`) Blueprints while keeping ~700 MiB headroom.
    pub const HOST_HEAP_SOFTCAP_BYTES: usize = 1024 * 1024 * 1024 * 2;
}

pub mod gfx {
    pub const SCREENSHOT_CAPTURE_ENABLED: bool = false;
}

pub mod ui4 {
    /// Maximum press-to-press interval for a desktop double click. A pair at
    /// exactly this boundary still counts; later presses start a new pair.
    pub const DESKTOP_DOUBLE_CLICK_INTERVAL_SOFTCAP_MS: u64 = 500;
    /// Minimum time between shell launches requested for the same cursor.
    pub const DESKTOP_SHELL_LAUNCH_MIN_INTERVAL_MS: u64 = 1_000;
}

pub mod media_encode {
    // Single source of truth for stream pacing and AVC SPS VUI timing.
    // The encoder currently validates the 40, 50 and 60 Hz operating points.
    pub const REALTIME_HZ: usize = 33;
    pub const STREAM_MAX_ACCESS_UNIT_BYTES: usize = 4 * 1024 * 1024;
    pub const VALIDATION_SESSION_SECONDS: usize = 10;
    pub const VALIDATION_SESSION_ACCESS_UNITS: usize = REALTIME_HZ * VALIDATION_SESSION_SECONDS;
}

pub mod wls {
    pub const WORKER_SLOT_COUNT: usize = 16;
    pub const CPU_TRACK_COUNT: usize = 64;
    pub const TLS_SLOT_COUNT: usize = 4096;
}

pub mod hv {
    #[cfg(feature = "wc3")]
    pub const VMX_WC3_TRANSIENT_PREEMPTION_QUANTUM_MS: u64 = 500;
    pub const LOG_LINE_BYTES: usize = 200;

    pub const VM_ID_LIMIT: usize = 64;
    pub const VM_CPU_SLOT_LIMIT: usize = 256;
    pub const VMX_LIFECYCLE_PREEMPTION_QUANTUM_MS: u64 = 125;
    // A Rust spin hint must not become a millisecond host sleep. Hardware
    // preemption bounds native spinning; false restores PAUSE interception.
    pub const VMX_NATIVE_PAUSE_WITH_TIMER: bool = true;
    // Bringup experiment: Codex continuations use a separate executor task on
    // LastAP, outside ordinary std-thread placement. False restores the
    // general carrier selector. Laptop MicroFont stays a regular service.
    pub const CODEX_EXECUTOR_EXPERIMENT_ENABLED: bool = true;
    pub const INPUT_TIMING_ENABLED: bool = true;
    // Passive cross-carrier progress/interrupt probes. No forced interrupts,
    // preemption, timeout recovery or scheduler policy changes.
    pub const CODEX_PROGRESS_PROBES_ENABLED: bool = false;
    // Detailed crash snapshots publish shared atomics on every guest allocation.
    // Keep coarse heap work counters; enable this only in a diagnostic image.
    pub const HV_ALLOC_DETAIL_PROBES_ENABLED: bool = false;
    // Alloc/free breadcrumbs are substantially hotter than other ABI boundaries.
    // Other Codex progress, wait, filesystem and startup probes remain enabled.
    pub const CODEX_ALLOC_ABI_PROBES_ENABLED: bool = false;

    pub const GUEST_STACK_MIN_MIB: usize = 8;
    pub const GUEST_STACK_DEFAULT_MIB: usize = 64;
    pub const GUEST_STACK_MAX_MIB: usize = 512;

    // Each 4 GiB guest heap can occupy up to five 1 GiB EPT PD slots when the
    // physical arena is not 1 GiB aligned. Keep enough metadata for the declared
    // VM limit plus fixed kernel/stack/comm/table spans.
    pub const EPT_DYNAMIC_PD_CAP: usize = 8 + VM_ID_LIMIT * 5;
    pub const EPT_DYNAMIC_PT_CAP: usize = 1024;
}

pub mod io {
    /// Shared policy ceiling for each per-process Unix descriptor registry and
    /// readiness set. This is deliberately not an ABI encoding limit:
    /// descriptor numbers and `poll(2)`'s `nfds` remain full-width values.
    pub const DESCRIPTOR_SOFT_CAP: usize = 4096;
}

pub mod net {
    pub const VNET_CMD_QUEUE_DEPTH: usize = 256;
    pub const VNET_EVENT_QUEUE_DEPTH_DEFAULT: usize = 16_384;

    pub const RX_QUEUE_SOFT_CAP: usize = 64;
    pub const PACKET_POOL_MAX: usize = 1024;
    pub const RX_BUF_SIZE: usize = 2048;

    /// Network admission follows the same policy ceiling as process-visible
    /// descriptors. Memory and protocol queues may apply tighter runtime
    /// backpressure before this ceiling is reached.
    pub const SOCKET_SOFT_CAP: usize = super::io::DESCRIPTOR_SOFT_CAP;
    pub const MAX_DRAIN_PER_LOOP: usize = 128;
    pub const TCP_RX_BUF_BYTES: usize = 1024 * 1024;
    pub const TCP_TX_BUF_BYTES: usize = 1024 * 1024;
    // Video keyframes arrive as a burst of MTU-sized UDP datagrams. Preserve
    // a bounded burst between adapter polls instead of dropping after 2 KiB.
    pub const UDP_RX_BUF_BYTES: usize = 128 * 1024;
    pub const UDP_RX_PACKET_SLOTS: usize = 128;
    pub const ICMP_VNET_MAX_INFLIGHT: usize = 32;
    pub const ICMP_VNET_TIMEOUT_MS: i64 = 2000;
    pub const CHECKED_UDP_SEND_RESULTS_CAP: usize = 256;
    // Idle NICs need no sub-millisecond polling. Busy polls still request an
    // immediate follow-up so this cap does not throttle active RX/TX drains.
    pub const NET_POLL_IDLE_SOFTCAP_MS: u64 = 5;
    pub const NET_SERVICE_SLEEP_US: u64 = 100;

    pub const DNS_SERVER_MAX: usize = 4;
    pub const IPV6_RS_RETRY_MS: i64 = 5_000;
    pub const MAX_NET_DEVICES: usize = 8;
}

pub mod usb {
    // Keep the xHCI event pump responsive, but give controller-owner maintenance
    // only a small cooperative window at a deliberately low idle cadence.
    pub const CONTROLLER_MAINTENANCE_CADENCE_MS: u64 = 100;
    pub const CONTROLLER_SNAPSHOT_CADENCE_MS: u64 = 5_000;
}

pub mod storage {
    pub const NVME_ADMIN_TIMEOUT_MS: u64 = 1_500;
    pub const NVME_IO_TIMEOUT_MS: u64 = 5_000;
    pub const NVME_READY_TIMEOUT_MS: u64 = 5_000;
    pub const NVME_CAP_TO_GRANULARITY_MS: u64 = 500;
    pub const NVME_IO_HOT_POLL_LIMIT: usize = 16;
    pub const NVME_IO_POLL_INTERVAL_MS: u64 = 1;
    pub const NVME_QUEUE_DEPTH_CAP: u16 = 64;
    pub const NVME_IO_TRANSFER_PAGES_CAP: u64 = 128;

    pub const USB_MASS_UAS_IO_TIMEOUT_MS: u64 = 10_000;
    pub const USB_MASS_MAX_RUNTIMES: usize = 8;
    pub const USB_MASS_MAX_ACTIVE_STREAMS: usize = 8;
    pub const USB_MASS_BOT_KEEPALIVE_ENABLED: bool = false;
    pub const USB_MASS_FORCE_CONSERVATIVE_BOT: bool = true;
    pub const USB_MASS_BOT_IO_TIMEOUT_MS: u64 = 2_000;
    pub const USB_MASS_BOT_RECOVERY_SETTLE_MS: u64 = 1_000;
    pub const USB_MASS_KEEPALIVE_MS: u64 = 2_000;
    pub const USB_MASS_IO_RETRY_LIMIT: u8 = 8;
    pub const USB_MASS_IO_RETRY_DELAY_MS: u64 = 25;
    pub const USB_MASS_RUNTIME_WAIT_LIMIT: u16 = 500;
    pub const USB_MASS_RUNTIME_WAIT_DELAY_MS: u64 = 10;
    pub const USB_MASS_MIN_IO_BYTES: usize = 8 * 1024;
    pub const USB_MASS_MAX_IO_BYTES: usize = 1024 * 1024;
    pub const USB_MASS_IO_GROW_SUCCESS_TARGET: u16 = 16;
    pub const USB_MASS_IO_GROW_SUCCESS_TARGET_FAST_BOT: u16 = 4;
    pub const USB_MASS_FAST_BOT_INITIAL_IO_BYTES: usize = 1024 * 1024;
    pub const USB_MASS_FAST_BOT_WRITE_MAX_IO_BYTES: usize = 128 * 1024;

    // BSP-owned TRUEOSFS mount/index work is throughput-insensitive at boot.
    // Deliberately trade completion time for predictable executor fairness.
    pub const TRUEOSFS_BOOT_WORK_YIELD_MS: u64 = 1;
    pub const TRUEOSFS_INDEX_CHECKPOINT_ENTRIES_PER_YIELD: usize = 64;
}

pub mod input {
    pub const HID_CURSOR_EVENT_RING_CAP: usize = 2048;
    pub const HID_MOUSE_RING_CAP: usize = 2048;
    pub const HID_KEYBOARD_RING_CAP: usize = 512;
    pub const HID_TABLET_RING_CAP: usize = 1024;
    pub const HID_UDP_DEVICE_STATE_CAP: usize = 128;
}
