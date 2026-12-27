//! Resident UI4 scanout-to-Intel-H.264-to-authenticated-SSH service.
//!
//! After a boot-time hardware proof, the authenticated viewer receives bounded,
//! deadline-paced TME1 windows beginning with fresh IDRs. Capture backing and
//! ownership remain resident across successful windows for the same viewer.
//! MirrorMapDPEngine reflects Pipe A's six
//! display slots through Pipe B into WD0's packed-XYUV8888 surface; Gen12 VDEnc
//! consumes that surface directly and hands AVC to the bounded TME1 transport.
//! The same serialized capture/encoder also serves Shell3 `film` while no RDP
//! viewer owns it. No CPU frame copy, RCS conversion, or software codec participates.


#[path = "screenfilm.rs"]
pub(super) mod film;
#[path = "h264_capture_timing.rs"]
mod capture_timing;

use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use spin::Mutex;
use trueos_time::{Duration, Instant, Timer};

const VCS0_PROBE_RETRY_MS: u64 = 50;
const TEST_RIG_SCANOUT_WIDTH: u32 = crate::intel::media::avc_encode_probe::FRAME_WIDTH as u32;
const TEST_RIG_SCANOUT_HEIGHT: u32 = crate::intel::media::avc_encode_probe::FRAME_HEIGHT as u32;
const ENCODE_WIDTH: usize = TEST_RIG_SCANOUT_WIDTH as usize;
const ENCODE_HEIGHT: usize = TEST_RIG_SCANOUT_HEIGHT as usize;
const ACTIVE_HEIGHT: usize = ENCODE_HEIGHT;
const ACTIVE_TOP: usize = (ENCODE_HEIGHT - ACTIVE_HEIGHT) / 2;
const CADENCE_TOLERANCE_PERCENT: u64 = 5;
// WD0 currently owns one resident capture surface. Keep capture and VDEnc
// strictly serialized so the next writeback cannot overwrite a frame that
// VCS0 is still reading.
const PREPARE_SLOT_COUNT: usize = 1;
const WD_CAPTURE_TIMEOUT_MS: u64 = 100;
// Filling can also await an explicitly requested BCS screenshot. An expired
// drain leaves all capture ownership/backing quarantined rather than freeing
// a surface whose reader has not proved retirement.
const PREPARE_DRAIN_TIMEOUT_MS: u64 = 2_000;
// A foreground decode stream owns a session-level VCS0 reservation. Keep the
// boot proof retryable until that stream drains instead of permanently parking
// the encoder after an arbitrary startup window.
const VCS0_PROBE_WAIT_LOG_INTERVAL: usize = 600;

static STATE: AtomicU8 = AtomicU8::new(H264EncodeStreamState::Waiting as u8);
static ENCODE_US: AtomicU64 = AtomicU64::new(0);
static SOURCE_BYTES: AtomicUsize = AtomicUsize::new(0);
static ENCODED_BYTES: AtomicUsize = AtomicUsize::new(0);
static PREPARE_WORKER_SLOT: AtomicU32 = AtomicU32::new(u32::MAX);
static PREPARE_WAKE: embassy_sync::signal::Signal<crate::wait::EmbassySpinRawMutex, ()> =
    embassy_sync::signal::Signal::new();
static PREPARE_DRAIN_WAKE: embassy_sync::signal::Signal<crate::wait::EmbassySpinRawMutex, ()> =
    embassy_sync::signal::Signal::new();
static PREPARE_PIPELINE: Mutex<PreparePipeline> = Mutex::new(PreparePipeline::new());

const _: () = {
    assert!(ENCODE_WIDTH % 16 == 0);
    assert!(ENCODE_HEIGHT % 16 == 0);
    assert!(ENCODE_WIDTH == crate::intel::media::avc_encode_probe::FRAME_WIDTH);
    assert!(ENCODE_HEIGHT == crate::intel::media::avc_encode_probe::FRAME_HEIGHT);
    assert!(ACTIVE_TOP == 0);
    assert!((ENCODE_HEIGHT - ACTIVE_HEIGHT - ACTIVE_TOP) == 0);
};

#[derive(Default)]
struct LiveEncodeStats {
    frames: usize,
    idr_frames: usize,
    p_frames: usize,
    source_width: u32,
    source_height: u32,
    capture_us: u64,
    capture_max_us: u64,
    first_capture_us: u64,
    steady_capture_max_us: u64,
    prepared_samples: usize,
    prepared_age_us: u64,
    prepared_age_max_us: u64,
    capture_to_consume_us: u64,
    capture_to_consume_max_us: u64,
    wd_complete_to_ready_us: u64,
    wd_complete_to_ready_max_us: u64,
    convert_wall_us: u64,
    convert_wall_max_us: u64,
    convert_gpu_us: u64,
    convert_gpu_max_us: u64,
    encode_us: u64,
    encode_max_us: u64,
    coded_bytes: usize,
    coded_max_bytes: usize,
    slot3_scanout_frames: usize,
    slot3_scanout_pixels: usize,
    spirit_overlay_frames: usize,
    spirit_overlay_pixels: usize,
}

impl LiveEncodeStats {
    fn record_prepared_timing(&mut self, prepared: &PreparedScanout) {
        if !prepared.valid {
            return;
        }
        let prepared_age_us = prepared.consume_begin_ns.saturating_sub(prepared.ready_ns) / 1_000;
        let capture_to_consume_us =
            prepared.consume_begin_ns.saturating_sub(prepared.capture_begin_ns) / 1_000;
        let wd_complete_to_ready_us =
            prepared.ready_ns.saturating_sub(prepared.wd_complete_ns) / 1_000;
        self.prepared_samples = self.prepared_samples.saturating_add(1);
        self.prepared_age_us = self.prepared_age_us.saturating_add(prepared_age_us);
        self.prepared_age_max_us = self.prepared_age_max_us.max(prepared_age_us);
        self.capture_to_consume_us = self.capture_to_consume_us.saturating_add(capture_to_consume_us);
        self.capture_to_consume_max_us = self.capture_to_consume_max_us.max(capture_to_consume_us);
        self.wd_complete_to_ready_us = self.wd_complete_to_ready_us.saturating_add(wd_complete_to_ready_us);
        self.wd_complete_to_ready_max_us = self.wd_complete_to_ready_max_us.max(wd_complete_to_ready_us);
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PrepareSlotState {
    Empty,
    Filling,
    Ready,
    Consuming,
    Quarantined,
}

struct PrepareSlot {
    state: PrepareSlotState,
    generation: u64,
    session_id: u32,
    sequence: u32,
    source_width: u32,
    source_height: u32,
    capture_us: u64,
    capture_begin_ns: u64,
    wd_complete_ns: u64,
    ready_ns: u64,
    consume_begin_ns: u64,
    convert_wall_us: u64,
    convert_gpu_us: u64,
    slot3_scanout_pixels: usize,
    spirit_overlay_pixels: usize,
    valid: bool,
    xyuv8888: Option<crate::intel::media::wd_xyuv8888::WdXyuv8888DmaSurface>,
}

impl PrepareSlot {
    const fn new() -> Self {
        Self {
            state: PrepareSlotState::Empty,
            generation: 0,
            session_id: 0,
            sequence: 0,
            source_width: 0,
            source_height: 0,
            capture_us: 0,
            capture_begin_ns: 0,
            wd_complete_ns: 0,
            ready_ns: 0,
            consume_begin_ns: 0,
            convert_wall_us: 0,
            convert_gpu_us: 0,
            slot3_scanout_pixels: 0,
            spirit_overlay_pixels: 0,
            valid: false,
            xyuv8888: None,
        }
    }

    fn reset_metadata(&mut self) {
        self.source_width = 0;
        self.source_height = 0;
        self.capture_us = 0;
        self.capture_begin_ns = 0;
        self.wd_complete_ns = 0;
        self.ready_ns = 0;
        self.consume_begin_ns = 0;
        self.convert_wall_us = 0;
        self.convert_gpu_us = 0;
        self.slot3_scanout_pixels = 0;
        self.spirit_overlay_pixels = 0;
        self.valid = false;
        self.xyuv8888 = None;
    }
}

struct PreparePipeline {
    active: bool,
    capture_claimed: bool,
    quarantined: bool,
    generation: u64,
    session_id: u32,
    access_unit_count: usize,
    next_sequence: usize,
    next_capture_deadline: Option<CaptureDeadline>,
    capture_timing: capture_timing::CaptureTiming,
    slots: [PrepareSlot; PREPARE_SLOT_COUNT],
}

#[derive(Clone, Copy)]
struct CaptureDeadline {
    sequence: u32,
    encode_ticks: u64,
}

impl PreparePipeline {
    const fn new() -> Self {
        Self {
            active: false,
            capture_claimed: false,
            quarantined: false,
            generation: 0,
            session_id: 0,
            access_unit_count: 0,
            next_sequence: 0,
            next_capture_deadline: None,
            capture_timing: capture_timing::CaptureTiming::new(),
            slots: [PrepareSlot::new()],
        }
    }
}

struct PrepareJob {
    slot_index: usize,
    generation: u64,
    session_id: u32,
    sequence: u32,
}

struct PreparedScanout {
    slot_index: usize,
    generation: u64,
    session_id: u32,
    sequence: u32,
    source_width: u32,
    source_height: u32,
    capture_us: u64,
    capture_begin_ns: u64,
    wd_complete_ns: u64,
    ready_ns: u64,
    consume_begin_ns: u64,
    convert_wall_us: u64,
    convert_gpu_us: u64,
    slot3_scanout_pixels: usize,
    spirit_overlay_pixels: usize,
    valid: bool,
    xyuv8888: Option<crate::intel::media::wd_xyuv8888::WdXyuv8888DmaSurface>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum H264EncodeStreamState {
    Waiting = 0,
    Encoding = 1,
    Streaming = 2,
    Verified = 3,
    Failed = 4,
}

impl H264EncodeStreamState {
    fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::Encoding,
            2 => Self::Streaming,
            3 => Self::Verified,
            4 => Self::Failed,
            _ => Self::Waiting,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct H264EncodeStreamSnapshot {
    pub(crate) state: H264EncodeStreamState,
    pub(crate) encode_us: u64,
    pub(crate) source_bytes: usize,
    pub(crate) encoded_bytes: usize,
}

pub(crate) fn h264_encode_stream_snapshot() -> H264EncodeStreamSnapshot {
    H264EncodeStreamSnapshot {
        state: H264EncodeStreamState::from_raw(STATE.load(Ordering::Acquire)),
        encode_us: ENCODE_US.load(Ordering::Acquire),
        source_bytes: SOURCE_BYTES.load(Ordering::Acquire),
        encoded_bytes: ENCODED_BYTES.load(Ordering::Acquire),
    }
}

#[trueos_executor::task(pool_size = 1)]
pub(crate) async fn ui4_h264_encode_prepare_task() {
    let worker = crate::cpu::CpuProfile::current();
    let worker_slot = worker.map(|profile| profile.slot()).unwrap_or(u32::MAX);
    let worker_kind = worker
        .map(|profile| profile.core_kind_name())
        .unwrap_or("unknown");
    PREPARE_WORKER_SLOT.store(worker_slot, Ordering::Release);
    crate::log_info!(target: "intel/media-encode";
        "intel/media-encode: preparation service online carrier=bsp-cooperative worker_slot={} worker_kind={} pipeline=pipe-b-wd0-xyuv8888-to-vdenc cpu_pixel_math=0 gpu_shader=0 source_scope=mirror-map-slots0-5 dma_buffers=wd-xyuv8888-resident producer_buffering=serialized slots={} encode_size={}x{} mapping=one-to-one synchronization=wd-frame-complete-before-vdbox capture_schedule=encode-deadline-minus-recent8-peak-and-2ms first_frame=immediate\n",
        worker_slot,
        worker_kind,
        PREPARE_SLOT_COUNT,
        ENCODE_WIDTH,
        ENCODE_HEIGHT,
    );

    loop {
        let Some(job) = take_prepare_job() else {
            wait_for_prepare_work(preparation_wake_deadline()).await;
            continue;
        };
        prepare_scanout(job).await;
    }
}

async fn wait_for_prepare_work(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        let mut timer = core::pin::pin!(Timer::at(deadline));
        let mut changed = core::pin::pin!(PREPARE_WAKE.wait());
        core::future::poll_fn(|cx| {
            use core::future::Future;
            if changed.as_mut().poll(cx).is_ready() {
                return core::task::Poll::Ready(());
            }
            timer.as_mut().poll(cx)
        }).await;
    } else {
        PREPARE_WAKE.wait().await;
    }
}

fn take_prepare_job() -> Option<PrepareJob> {
    let mut pipeline = PREPARE_PIPELINE.lock();
    if !pipeline.active || pipeline.quarantined || pipeline.next_sequence >= pipeline.access_unit_count {
        return None;
    }
    let slot_index = pipeline
        .slots
        .iter()
        .position(|slot| slot.state == PrepareSlotState::Empty)?;
    if capture_not_before(&pipeline).is_some_and(|deadline| Instant::now().as_ticks() < deadline) {
        return None;
    }
    let generation = pipeline.generation;
    let session_id = pipeline.session_id;
    let sequence = pipeline.next_sequence as u32;
    pipeline.next_sequence = pipeline.next_sequence.saturating_add(1);
    pipeline.next_capture_deadline = None;
    let slot = &mut pipeline.slots[slot_index];
    slot.state = PrepareSlotState::Filling;
    slot.generation = generation;
    slot.session_id = session_id;
    slot.sequence = sequence;
    slot.reset_metadata();
    Some(PrepareJob {
        slot_index,
        generation,
        session_id,
        sequence,
    })
}

fn capture_not_before(pipeline: &PreparePipeline) -> Option<u64> {
    let deadline = pipeline.next_capture_deadline?;
    if deadline.sequence as usize != pipeline.next_sequence {
        return None;
    }
    let lead = pipeline.capture_timing.lead_ticks(
        trueos_time::TICK_HZ,
        crate::allcaps::media_encode::REALTIME_HZ,
    );
    Some(deadline.encode_ticks.saturating_sub(lead))
}

/// Return the timer even when it just became due. A due deadline must cause
/// another predicate check rather than sleeping for an unrelated signal.
fn preparation_wake_deadline() -> Option<Instant> {
    let pipeline = PREPARE_PIPELINE.lock();
    if !pipeline.active || pipeline.quarantined
        || pipeline.next_sequence >= pipeline.access_unit_count
        || !pipeline.slots.iter().any(|slot| slot.state == PrepareSlotState::Empty)
    {
        return None;
    }
    capture_not_before(&pipeline).map(Instant::from_ticks)
}

/// The producer publishes this before encoding the current frame can release
/// the single target. Deadlines belong to one exact session/next sequence.
fn schedule_next_capture(session_id: u32, sequence: u32, encode_deadline: Instant) -> bool {
    let mut pipeline = PREPARE_PIPELINE.lock();
    if !pipeline.active || pipeline.quarantined || pipeline.session_id != session_id
        || sequence as usize != pipeline.next_sequence
        || sequence as usize >= pipeline.access_unit_count
    {
        return false;
    }
    pipeline.next_capture_deadline = Some(CaptureDeadline {
        sequence,
        encode_ticks: encode_deadline.as_ticks(),
    });
    drop(pipeline);
    PREPARE_WAKE.signal(());
    true
}

async fn prepare_scanout(job: PrepareJob) {
    // A shell `shot` that arrived before the subscriber owns WD for only one
    // frame. Do not race its trigger or backing teardown; resume the stream as
    // soon as that bounded manual capture releases the display path.
    loop {
        match claim_prepare_capture(&job) {
            Some(true) => break,
            Some(false) => Timer::after(Duration::from_millis(1)).await,
            None => {
                PREPARE_DRAIN_WAKE.signal(());
                super::h264_encode_udp::wake_producer();
                return;
            }
        }
    }
    let mut source_width = 0;
    let mut source_height = 0;
    let capture_started_ns = crate::chronos::monotonic_nanos();
    let mut capture_begin_ns = capture_started_ns;
    let mut wd_complete_ns = 0;
    let mut xyuv8888 = None;
    let mut valid = false;
    let mut reset_wd = false;
    let capture_start = crate::intel::start_ui4_wd_xyuv8888_capture();
    if let Err(error) = capture_start {
        crate::log_error!(target: "intel/media-encode";
            "intel/media-encode: live frame rejected session={} sequence={} stage=wd-start error={:?} software_fallback=0\n",
            job.session_id,
            job.sequence,
            error,
        );
    } else if let Err(error) = {
        // Source age begins at the trigger, excluding one-time target setup.
        capture_begin_ns = crate::chronos::monotonic_nanos();
        crate::intel::begin_ui4_wd_xyuv8888_capture()
    } {
        crate::log_error!(target: "intel/media-encode";
            "intel/media-encode: live frame rejected session={} sequence={} stage=wd-trigger error={:?} software_fallback=0\n",
            job.session_id,
            job.sequence,
            error,
        );
    } else {
        match crate::intel::wait_ui4_wd_xyuv8888_capture(WD_CAPTURE_TIMEOUT_MS).await {
            crate::intel::WdCapturePoll::Pending => {
                crate::log_error!(target: "intel/media-encode";
                    "intel/media-encode: live frame rejected session={} sequence={} stage=wd-completion reason=timeout timeout_ms={} software_fallback=0\n",
                    job.session_id, job.sequence, WD_CAPTURE_TIMEOUT_MS,
                );
                reset_wd = true;
            }
            crate::intel::WdCapturePoll::Complete(frame) => {
                wd_complete_ns = crate::chronos::monotonic_nanos();
                source_width = frame.width;
                source_height = frame.height;
                xyuv8888 = unsafe {
                    crate::intel::media::wd_xyuv8888::WdXyuv8888DmaSurface::from_writeback(
                        frame,
                    )
                };
                if let Some(surface) = xyuv8888 {
                    if crate::intel::media::wd_xyuv8888::try_refresh_requested_screenshot(
                        surface,
                    )
                    .await
                    {
                        crate::log_info!(target: "ui4/screenshot";
                            "ui4/screenshot: raw WD frame acquired route=live-rdp borrow=next-completed-frame wd_sequence={} encode_flow=await-owned-bcs-snapshot\n",
                            surface.sequence(),
                        );
                    }
                    valid = surface.encoder_surface().is_some();
                }
            }
            crate::intel::WdCapturePoll::Failed { status } => {
                crate::log_error!(target: "intel/media-encode";
                    "intel/media-encode: live frame rejected session={} sequence={} stage=wd-completion status=0x{:08X} software_fallback=0\n",
                    job.session_id,
                    job.sequence,
                    status,
                );
                reset_wd = true;
            }
            crate::intel::WdCapturePoll::Idle => {
                reset_wd = true;
            }
        }
    }
    if reset_wd {
        let _ = crate::intel::stop_ui4_wd_xyuv8888_capture();
    }
    let capture_us = crate::chronos::monotonic_nanos().saturating_sub(capture_started_ns) / 1_000;
    if let Some(surface) = xyuv8888 {
        crate::log_trace!(target: "intel/media-encode";
            "intel/media-encode: wd-xyuv8888 retired session={} sequence={} wd_sequence={} source={}x{} pitch={} bytes={} capture_us={} next=vcs0-vdenc-xyuv8888 software_fallback=0\n",
            job.session_id,
            job.sequence,
            surface.sequence(),
            source_width,
            source_height,
            crate::intel::media::wd_xyuv8888::WD_XYUV8888_PITCH,
            crate::intel::media::wd_xyuv8888::WD_XYUV8888_BYTES,
            capture_us,
        );
    }

    let ready_ns = crate::chronos::monotonic_nanos();
    let mut pipeline = PREPARE_PIPELINE.lock();
    let session_current = pipeline.active
        && pipeline.generation == job.generation
        && pipeline.session_id == job.session_id;
    let slot = &mut pipeline.slots[job.slot_index];
    let mut published = false;
    if session_current
        && slot.state == PrepareSlotState::Filling
        && slot.generation == job.generation
        && slot.sequence == job.sequence
    {
        slot.source_width = source_width;
        slot.source_height = source_height;
        slot.capture_us = capture_us;
        slot.capture_begin_ns = capture_begin_ns;
        slot.wd_complete_ns = wd_complete_ns;
        slot.ready_ns = ready_ns;
        slot.convert_wall_us = 0;
        slot.convert_gpu_us = 0;
        slot.slot3_scanout_pixels = 0;
        slot.spirit_overlay_pixels = 0;
        slot.valid = valid;
        slot.xyuv8888 = xyuv8888;
        slot.state = PrepareSlotState::Ready;
        published = true;
    } else if slot.state == PrepareSlotState::Filling && slot.generation == job.generation {
        // Session shutdown waits for the in-flight WD operation to leave
        // Filling before disabling or freeing the capture target.
        slot.state = PrepareSlotState::Empty;
        slot.reset_metadata();
    }
    if published && valid {
        pipeline.capture_timing.observe(ready_ns.saturating_sub(capture_begin_ns));
    }
    drop(pipeline);
    PREPARE_DRAIN_WAKE.signal(());
    super::h264_encode_udp::wake_producer();
}

/// Check cancellation and publish the stream claim under the same pipeline
/// lock. Shutdown must never stop a manual capture which this job did not own.
fn claim_prepare_capture(job: &PrepareJob) -> Option<bool> {
    let mut pipeline = PREPARE_PIPELINE.lock();
    let current = pipeline.active
        && !pipeline.quarantined
        && pipeline.generation == job.generation
        && pipeline.session_id == job.session_id;
    let slot = &mut pipeline.slots[job.slot_index];
    if !current {
        if slot.generation == job.generation && slot.state == PrepareSlotState::Filling {
            slot.state = PrepareSlotState::Empty;
            slot.reset_metadata();
        }
        return None;
    }
    if slot.generation != job.generation || slot.state != PrepareSlotState::Filling {
        return None;
    }
    if pipeline.capture_claimed
        || crate::intel::media::wd_xyuv8888::try_claim_stream_capture()
    {
        pipeline.capture_claimed = true;
        Some(true)
    } else {
        Some(false)
    }
}

fn begin_preparation_session(session_id: u32, access_unit_count: usize) -> bool {
    let mut pipeline = PREPARE_PIPELINE.lock();
    if pipeline.active || pipeline.quarantined || access_unit_count == 0
        || pipeline.slots.iter().any(|slot| slot.state != PrepareSlotState::Empty)
    {
        return false;
    }
    // A manual screenshot may briefly own WD. The worker retries acquisition;
    // capture_claimed remains false until it can safely own teardown as well.
    if !pipeline.capture_claimed {
        pipeline.capture_claimed = crate::intel::media::wd_xyuv8888::try_claim_stream_capture();
    }
    pipeline.generation = pipeline.generation.wrapping_add(1);
    pipeline.active = true;
    pipeline.session_id = session_id;
    pipeline.access_unit_count = access_unit_count;
    pipeline.next_sequence = 0;
    pipeline.next_capture_deadline = None;
    let generation = pipeline.generation;
    for slot in &mut pipeline.slots {
        slot.state = PrepareSlotState::Empty;
        slot.generation = generation;
        slot.session_id = session_id;
        slot.sequence = 0;
        slot.reset_metadata();
    }
    drop(pipeline);
    PREPARE_WAKE.signal(());
    true
}

async fn end_preparation_session(session_id: u32) -> bool {
    finish_preparation_session(session_id, false).await
}

async fn release_retained_preparation_capture() -> bool {
    let session_id = {
        let pipeline = PREPARE_PIPELINE.lock();
        if pipeline.active || pipeline.quarantined {
            return false;
        }
        pipeline.session_id
    };
    end_preparation_session(session_id).await
}

async fn finish_preparation_session(session_id: u32, retain_target: bool) -> bool {
    {
        let mut pipeline = PREPARE_PIPELINE.lock();
        if pipeline.session_id != session_id || pipeline.quarantined {
            return false;
        }
        pipeline.active = false;
    }
    // A job awaiting its capture timer has not entered Filling yet. Wake it
    // to recheck cancellation before taking the target or triggering WD.
    PREPARE_WAKE.signal(());
    let mut watchdog = core::pin::pin!(Timer::after(Duration::from_millis(PREPARE_DRAIN_TIMEOUT_MS)));
    loop {
        let (filling, retained) = {
            let pipeline = PREPARE_PIPELINE.lock();
            (
                pipeline
                    .slots
                    .iter()
                    .any(|slot| slot.state == PrepareSlotState::Filling),
                pipeline.slots.iter().any(|slot| {
                    matches!(
                        slot.state,
                        PrepareSlotState::Consuming | PrepareSlotState::Quarantined
                    )
                }),
            )
        };
        if retained {
            // An ambiguous VDBOX submission may still read the WD target.
            // Retain the target and capture ownership; no new shot or stream
            // can overwrite it before a real hardware reset.
            PREPARE_PIPELINE.lock().quarantined = true;
            return false;
        }
        if !filling {
            break;
        }
        let mut changed = core::pin::pin!(PREPARE_DRAIN_WAKE.wait());
        let drained = core::future::poll_fn(|cx| {
            use core::future::Future;
            if changed.as_mut().poll(cx).is_ready() {
                return core::task::Poll::Ready(true);
            }
            watchdog.as_mut().poll(cx).map(|()| false)
        }).await;
        if !drained {
            // A reader/capture may still be live. Keep its slot, claim, target
            // and authenticated lease; the caller parks instead of reusing it.
            let mut pipeline = PREPARE_PIPELINE.lock();
            if !pipeline.slots.iter().any(|slot| slot.state == PrepareSlotState::Filling) {
                // Completion can race the watchdog's final wake.
                continue;
            }
            pipeline.quarantined = true;
            drop(pipeline);
            crate::log_error!(target: "gfx";
                "intel/media-encode: preparation drain timeout session={} timeout_ms={} action=retain-target-and-claim\n",
                session_id, PREPARE_DRAIN_TIMEOUT_MS);
            return false;
        }
    }
    let capture_claimed = {
        let mut pipeline = PREPARE_PIPELINE.lock();
        for slot in &mut pipeline.slots {
            slot.state = PrepareSlotState::Empty;
            slot.reset_metadata();
        }
        pipeline.next_capture_deadline = None;
        pipeline.capture_claimed
    };
    if retain_target && capture_claimed {
        return true;
    }
    if !capture_claimed {
        PREPARE_PIPELINE.lock().capture_timing = capture_timing::CaptureTiming::new();
        return true;
    }
    if crate::intel::stop_ui4_wd_xyuv8888_capture().is_err() {
        PREPARE_PIPELINE.lock().quarantined = true;
        return false;
    }
    crate::intel::media::wd_xyuv8888::release_stream_capture();
    {
        let mut pipeline = PREPARE_PIPELINE.lock();
        pipeline.capture_claimed = false;
        pipeline.capture_timing = capture_timing::CaptureTiming::new();
    }
    true
}

fn prepared_scanout_ready(session_id: u32, sequence: u32) -> bool {
    PREPARE_PIPELINE.lock().slots.iter().any(|slot| {
        slot.state == PrepareSlotState::Ready
            && slot.session_id == session_id
            && slot.sequence == sequence
    })
}

fn take_prepared_scanout(session_id: u32, sequence: u32) -> Option<PreparedScanout> {
    let mut pipeline = PREPARE_PIPELINE.lock();
    let slot_index = pipeline.slots.iter().position(|slot| {
        slot.state == PrepareSlotState::Ready
            && slot.session_id == session_id
            && slot.sequence == sequence
    })?;
    let slot = &mut pipeline.slots[slot_index];
    slot.consume_begin_ns = crate::chronos::monotonic_nanos();
    slot.state = PrepareSlotState::Consuming;
    Some(PreparedScanout {
        slot_index,
        generation: slot.generation,
        session_id: slot.session_id,
        sequence: slot.sequence,
        source_width: slot.source_width,
        source_height: slot.source_height,
        capture_us: slot.capture_us,
        capture_begin_ns: slot.capture_begin_ns,
        wd_complete_ns: slot.wd_complete_ns,
        ready_ns: slot.ready_ns,
        consume_begin_ns: slot.consume_begin_ns,
        convert_wall_us: slot.convert_wall_us,
        convert_gpu_us: slot.convert_gpu_us,
        slot3_scanout_pixels: slot.slot3_scanout_pixels,
        spirit_overlay_pixels: slot.spirit_overlay_pixels,
        valid: slot.valid,
        xyuv8888: slot.xyuv8888.take(),
    })
}

fn release_prepared_scanout(prepared: &mut PreparedScanout) {
    let mut pipeline = PREPARE_PIPELINE.lock();
    let session_current = pipeline.active
        && pipeline.generation == prepared.generation
        && pipeline.session_id == prepared.session_id;
    let slot = &mut pipeline.slots[prepared.slot_index];
    if session_current
        && slot.state == PrepareSlotState::Consuming
        && slot.generation == prepared.generation
        && slot.sequence == prepared.sequence
    {
        slot.xyuv8888 = prepared.xyuv8888.take();
        slot.state = PrepareSlotState::Empty;
        slot.reset_metadata();
    }
    drop(pipeline);
    PREPARE_DRAIN_WAKE.signal(());
    PREPARE_WAKE.signal(());
}

#[trueos_executor::task(pool_size = 1)]
pub(crate) async fn ui4_h264_encode_stream_task() {
    let worker = crate::cpu::CpuProfile::current();
    let worker_slot = worker.map(|profile| profile.slot()).unwrap_or(u32::MAX);
    let worker_kind = worker
        .map(|profile| profile.core_kind_name())
        .unwrap_or("unknown");
    crate::log_info!(target: "intel/media-encode";
        "intel/media-encode: service online carrier=bsp-cooperative worker_slot={} worker_kind={} exclusive_carrier=0 feature=trueos_h264_encode_stream initialization=on-demand live_source=pipe-b-wd0-xyuv8888-mirror-map-slots0-5 encode_size={}x{} target_fps={} backend=gen12-vdenc-mfx vcs0_context=retained-hwlrca+persistent-ring completion_wait=vcs0-user-interrupt+ring-ggtt-sequence saved_context_wait=timer-tick-poll output=authenticated-ssh live_high_water_cap={} pipeline=wd-capture+encode-producer->one-way-bounded-au-handoff media_egress=queue-readiness preparation=cooperative-bsp-serialized slots={} encoder_arena_cpu_maintenance=one-time-output-init+per-frame-command-result-only filesystem_writes=0 software_fallback=0 embedded_probe_asset_bytes=0 media_protocol=tme1 carrier=ssh\n",
        worker_slot,
        worker_kind,
        ENCODE_WIDTH,
        ENCODE_HEIGHT,
        crate::allcaps::media_encode::REALTIME_HZ,
        super::h264_encode_udp::encoded_access_unit_queue_cap(),
        PREPARE_SLOT_COUNT,
    );

    if !cfg!(feature = "trueos_h264_encode_probe") {
        // The capability comes from the bound device and wired media path. The
        // synthetic VCS0/AVC workloads below run only when an RDP viewer or a
        // screen-film request wakes this task.
        film::set_encoder_ready();
        super::h264_encode_udp::wait_producer_work().await;
    }

    let mut vcs0_probe = crate::intel::run_media_guc_vcs0_probe_once().await;
    let mut vcs0_probe_attempts = 1usize;
    while vcs0_probe.state == crate::intel::media::guc_probe::GucVcs0ProbeState::Deferred {
        if vcs0_probe_attempts % VCS0_PROBE_WAIT_LOG_INTERVAL == 0 {
            crate::log_info!(target: "intel/media-encode";
                "intel/media-encode: guc-vcs0-probe waiting state=deferred failure={} attempts={} retry_ms={} action=retry software_fallback=0\n",
                vcs0_probe.failure.name(),
                vcs0_probe_attempts,
                VCS0_PROBE_RETRY_MS,
            );
        }
        Timer::after(Duration::from_millis(VCS0_PROBE_RETRY_MS)).await;
        vcs0_probe = crate::intel::run_media_guc_vcs0_probe_once().await;
        vcs0_probe_attempts += 1;
    }
    if vcs0_probe.state == crate::intel::media::guc_probe::GucVcs0ProbeState::Passed {
        crate::log_info!(target: "intel/media-encode";
            "intel/media-encode: guc-vcs0-probe accepted=1 engine=vcs0 class=1 instance_mask=0x1 submission_owner=guc serial={} forcewake={} backing={} batch={} context={} registered={} submitted={} retired={} context_destroyed={} hwlrca=0x{:08X}:0x{:08X} markers=0x{:08X}/0x{:08X}/0x{:08X}/0x{:08X} poll_iters={} elapsed_us={} attempts={} codec_packets=0 encode_claim=0\n",
            vcs0_probe.serial,
            vcs0_probe.forcewake as u8,
            vcs0_probe.backing_ready as u8,
            vcs0_probe.batch_ready as u8,
            vcs0_probe.context_ready as u8,
            vcs0_probe.registered as u8,
            vcs0_probe.submitted as u8,
            vcs0_probe.retired as u8,
            vcs0_probe.context_destroyed as u8,
            vcs0_probe.hwlrca_hi,
            vcs0_probe.hwlrca_lo,
            vcs0_probe.kickoff,
            vcs0_probe.presubmit,
            vcs0_probe.postsubmit,
            vcs0_probe.complete,
            vcs0_probe.poll_iters,
            vcs0_probe.elapsed_us,
            vcs0_probe_attempts,
        );
    } else {
        crate::log_error!(target: "intel/media-encode";
            "intel/media-encode: guc-vcs0-probe accepted=0 state={:?} failure={} forcewake={} backing={} batch={} context={} registered={} submitted={} retired={} context_destroyed={} serial={} markers=0x{:08X}/0x{:08X}/0x{:08X}/0x{:08X} poll_iters={} elapsed_us={} attempts={} software_fallback=0 action=park encode_claim=0\n",
            vcs0_probe.state,
            vcs0_probe.failure.name(),
            vcs0_probe.forcewake as u8,
            vcs0_probe.backing_ready as u8,
            vcs0_probe.batch_ready as u8,
            vcs0_probe.context_ready as u8,
            vcs0_probe.registered as u8,
            vcs0_probe.submitted as u8,
            vcs0_probe.retired as u8,
            vcs0_probe.context_destroyed as u8,
            vcs0_probe.serial,
            vcs0_probe.kickoff,
            vcs0_probe.presubmit,
            vcs0_probe.postsubmit,
            vcs0_probe.complete,
            vcs0_probe.poll_iters,
            vcs0_probe.elapsed_us,
            vcs0_probe_attempts,
        );
    }

    if vcs0_probe.state == crate::intel::media::guc_probe::GucVcs0ProbeState::Passed {
        let mut avc_probe = crate::intel::run_media_avc_encode_probe_once().await;
        let mut avc_probe_attempts = 1usize;
        while avc_probe.state
            == crate::intel::media::avc_encode_probe::AvcEncodeProbeState::Deferred
        {
            if avc_probe_attempts % VCS0_PROBE_WAIT_LOG_INTERVAL == 0 {
                crate::log_info!(target: "intel/media-encode";
                    "intel/media-encode: avc-idr-probe waiting state=deferred failure={} attempts={} retry_ms={} action=retry software_fallback=0\n",
                    avc_probe.failure.name(),
                    avc_probe_attempts,
                    VCS0_PROBE_RETRY_MS,
                );
            }
            Timer::after(Duration::from_millis(VCS0_PROBE_RETRY_MS)).await;
            avc_probe = crate::intel::run_media_avc_encode_probe_once().await;
            avc_probe_attempts += 1;
        }
        if avc_probe.state == crate::intel::media::avc_encode_probe::AvcEncodeProbeState::Passed {
            crate::log_info!(target: "intel/media-encode";
                "intel/media-encode: avc-idr-probe accepted=1 engine=vcs0 codec_mode=avc-encode submission_owner=guc batch_level=second-level-return terminal_fence=ring-ggtt-sequence-after-primary-return source=procedural-nv12 source_layout=nv12-linear visible={}x{} pitch={} source_bytes={} source_fnv1a32=0x{:08X} embedded_probe_asset_bytes=0 backing={} surface_uploaded={} batch={} batch_bytes={} primary_batch_bytes={} ring_bytes={} codec_packets={} bitstream_buffer_bound={} registered={} submitted={} retired={} context_retained={} serial={} hwlrca=0x{:08X}:0x{:08X} markers=0x{:08X}/0x{:08X}/0x{:08X}/0x{:08X} poll_iters={} elapsed_us={} attempts={} coded_output_validated={} frame_bytes_no_excluded_headers={} excluded_header_bytes={} coded_bytes={} coded_fnv1a32=0x{:08X} nal_flags=0b{:04b} mfx_error=0x{:08X} image_status=0x{:08X} slice_bytes={} slices={} bitstream_head={:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X} hardware_encode=1\n",
                ENCODE_WIDTH,
                ENCODE_HEIGHT,
                ENCODE_WIDTH,
                avc_probe.source_dma_bytes,
                avc_probe.source_dma_fnv1a32,
                avc_probe.backing_ready as u8,
                avc_probe.surface_uploaded as u8,
                avc_probe.batch_ready as u8,
                avc_probe.batch_bytes,
                avc_probe.primary_batch_bytes,
                avc_probe.ring_bytes,
                avc_probe.codec_packets,
                avc_probe.bitstream_buffer_bound as u8,
                avc_probe.registered as u8,
                avc_probe.submitted as u8,
                avc_probe.retired as u8,
                (!avc_probe.context_destroyed) as u8,
                avc_probe.serial,
                avc_probe.hwlrca_hi,
                avc_probe.hwlrca_lo,
                avc_probe.kickoff,
                avc_probe.codec_begin,
                avc_probe.codec_end,
                avc_probe.complete,
                avc_probe.poll_iters,
                avc_probe.elapsed_us,
                avc_probe_attempts,
                avc_probe.coded_output_validated as u8,
                avc_probe.mfc_bitstream_bytecount_frame,
                avc_probe.excluded_header_bytes,
                avc_probe.coded_bytes,
                avc_probe.coded_fnv1a32,
                avc_probe.coded_nal_flags,
                avc_probe.mfx_error,
                avc_probe.mfc_image_status_control,
                avc_probe.mfc_bitstream_bytecount_slice,
                avc_probe.mfc_avc_num_slices,
                avc_probe.bitstream_head[0],
                avc_probe.bitstream_head[1],
                avc_probe.bitstream_head[2],
                avc_probe.bitstream_head[3],
                avc_probe.bitstream_head[4],
                avc_probe.bitstream_head[5],
                avc_probe.bitstream_head[6],
                avc_probe.bitstream_head[7],
            );
        } else {
            crate::log_error!(target: "intel/media-encode";
                "intel/media-encode: avc-idr-probe accepted=0 state={:?} failure={} codec_mode=avc-encode submission_owner=guc batch_level=second-level-return terminal_fence=ring-ggtt-sequence-after-primary-return forcewake={} backing={} surface_uploaded={} batch={} batch_bytes={} primary_batch_bytes={} ring_bytes={} codec_packets={} bitstream_buffer_bound={} registered={} submitted={} retired={} context_destroyed={} serial={} markers=0x{:08X}/0x{:08X}/0x{:08X}/0x{:08X} poll_iters={} elapsed_us={} attempts={} coded_output_validated={} frame_bytes_no_excluded_headers={} excluded_header_bytes={} coded_bytes={} coded_fnv1a32=0x{:08X} nal_flags=0b{:04b} mfx_error=0x{:08X} image_status=0x{:08X} slice_bytes={} slices={} bitstream_head={:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X} bitstream_tail={:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X} hardware_encode=0 software_fallback=0 action=park\n",
                avc_probe.state,
                avc_probe.failure.name(),
                avc_probe.forcewake as u8,
                avc_probe.backing_ready as u8,
                avc_probe.surface_uploaded as u8,
                avc_probe.batch_ready as u8,
                avc_probe.batch_bytes,
                avc_probe.primary_batch_bytes,
                avc_probe.ring_bytes,
                avc_probe.codec_packets,
                avc_probe.bitstream_buffer_bound as u8,
                avc_probe.registered as u8,
                avc_probe.submitted as u8,
                avc_probe.retired as u8,
                avc_probe.context_destroyed as u8,
                avc_probe.serial,
                avc_probe.kickoff,
                avc_probe.codec_begin,
                avc_probe.codec_end,
                avc_probe.complete,
                avc_probe.poll_iters,
                avc_probe.elapsed_us,
                avc_probe_attempts,
                avc_probe.coded_output_validated as u8,
                avc_probe.mfc_bitstream_bytecount_frame,
                avc_probe.excluded_header_bytes,
                avc_probe.coded_bytes,
                avc_probe.coded_fnv1a32,
                avc_probe.coded_nal_flags,
                avc_probe.mfx_error,
                avc_probe.mfc_image_status_control,
                avc_probe.mfc_bitstream_bytecount_slice,
                avc_probe.mfc_avc_num_slices,
                avc_probe.bitstream_head[0],
                avc_probe.bitstream_head[1],
                avc_probe.bitstream_head[2],
                avc_probe.bitstream_head[3],
                avc_probe.bitstream_head[4],
                avc_probe.bitstream_head[5],
                avc_probe.bitstream_head[6],
                avc_probe.bitstream_head[7],
                avc_probe.bitstream_head[8],
                avc_probe.bitstream_head[9],
                avc_probe.bitstream_head[10],
                avc_probe.bitstream_head[11],
                avc_probe.bitstream_head[12],
                avc_probe.bitstream_head[13],
                avc_probe.bitstream_head[14],
                avc_probe.bitstream_head[15],
                avc_probe.bitstream_head[16],
                avc_probe.bitstream_head[17],
                avc_probe.bitstream_head[18],
                avc_probe.bitstream_head[19],
            );
            let diag = avc_probe.timeout_diagnostics;
            if diag.valid {
                crate::log_error!(target: "intel/media-encode";
                    "intel/media-encode: avc-idr-timeout engine=vcs0 ring=start:0x{:08X},ctl:0x{:08X},head:0x{:08X},tail:0x{:08X} acthd=0x{:08X}:0x{:08X} acthd_region={} acthd_off=0x{:X} acthd_dword=0x{:08X} bbaddr=0x{:08X}:0x{:08X} dma_fadd=0x{:08X}:0x{:08X} bbstate=0x{:08X} instruction=instdone:0x{:08X},instps:0x{:08X},ipeir:0x{:08X},ipehr:0x{:08X} esr=0x{:08X} psmi_ctl=0x{:08X} nopid=0x{:08X} fault8=0x{:08X} fault12=0x{:08X} fault8_tlb=0x{:08X}/0x{:08X} fault12_tlb=0x{:08X}/0x{:08X}\n",
                    diag.ring_start,
                    diag.ring_ctl,
                    diag.ring_head,
                    diag.ring_tail,
                    diag.ring_acthd_hi,
                    diag.ring_acthd_lo,
                    diag.acthd_region,
                    diag.acthd_offset_bytes,
                    diag.acthd_dword,
                    diag.bbaddr_hi,
                    diag.bbaddr_lo,
                    diag.dma_fadd_hi,
                    diag.dma_fadd_lo,
                    diag.bbstate,
                    diag.instdone,
                    diag.instps,
                    diag.ipeir,
                    diag.ipehr,
                    diag.esr,
                    diag.psmi_ctl,
                    diag.nopid,
                    diag.fault_gen8,
                    diag.fault_gen12,
                    diag.fault_tlb_data0_gen8,
                    diag.fault_tlb_data1_gen8,
                    diag.fault_tlb_data0_gen12,
                    diag.fault_tlb_data1_gen12,
                );
                crate::log_error!(target: "intel/media-encode";
                    "intel/media-encode: avc-idr-timeout codec=mfx_error:0x{:08X},frame_crc:0x{:08X},mb_count:0x{:08X} mfc=frame_bytes:0x{:08X},frame_se_bits:0x{:08X},slice_bytes:0x{:08X},image_mask:0x{:08X},image_control:0x{:08X},qp_count:0x{:08X},slices:0x{:08X} bitstream_head={:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X}/{:08X} mfx_stats_head={:08X}/{:08X}/{:08X}/{:08X} vdenc_stats_head={:08X}/{:08X}/{:08X}/{:08X} slice_size_head={:08X}/{:08X}/{:08X}/{:08X}\n",
                    diag.mfx_error,
                    diag.mfx_frame_crc,
                    diag.mfx_mb_count,
                    diag.mfc_bitstream_bytecount_frame,
                    diag.mfc_bitstream_se_bitcount_frame,
                    diag.mfc_bitstream_bytecount_slice,
                    diag.mfc_image_status_mask,
                    diag.mfc_image_status_control,
                    diag.mfc_qp_status_count,
                    diag.mfc_avc_num_slices,
                    diag.bitstream_head[0],
                    diag.bitstream_head[1],
                    diag.bitstream_head[2],
                    diag.bitstream_head[3],
                    diag.bitstream_head[4],
                    diag.bitstream_head[5],
                    diag.bitstream_head[6],
                    diag.bitstream_head[7],
                    diag.mfx_stats_head[0],
                    diag.mfx_stats_head[1],
                    diag.mfx_stats_head[2],
                    diag.mfx_stats_head[3],
                    diag.vdenc_stats_head[0],
                    diag.vdenc_stats_head[1],
                    diag.vdenc_stats_head[2],
                    diag.vdenc_stats_head[3],
                    diag.slice_size_head[0],
                    diag.slice_size_head[1],
                    diag.slice_size_head[2],
                    diag.slice_size_head[3],
                );
            }
        }
    } else {
        crate::log_error!(target: "intel/media-encode";
            "intel/media-encode: avc-idr-probe accepted=0 state=deferred failure=guc-vcs0-transport-probe-unavailable surface_uploaded=0 codec_packets=0 submitted=0 retired=0 coded_output_validated=0 hardware_encode=0 software_fallback=0 action=park\n",
        );
    }

    let readiness = crate::intel::media_encode_readiness();
    crate::log_info!(target: "intel/media-encode";
        "intel/media-encode: hardware-readiness ready={} device_claimed={} vdbox_discovered={} guc_transport_ready={} guc_media_context_wired={} guc_media_transport_probe_passed={} avc_encode_commands_wired={} avc_encode_probe_passed={} coded_bitstream_output_wired={} decode_transport=guc-fuse-selected encode_transport=guc-vcs0 direct_execlist_live_avc=0 filesystem_writes=0 software_fallback=0\n",
        readiness.ready as u8,
        readiness.device_claimed as u8,
        readiness.vdbox_discovered as u8,
        readiness.guc_transport_ready as u8,
        readiness.guc_media_context_wired as u8,
        readiness.guc_media_transport_probe_passed as u8,
        readiness.avc_encode_commands_wired as u8,
        readiness.avc_encode_probe_passed as u8,
        readiness.coded_bitstream_output_wired as u8,
    );

    if !readiness.ready {
        STATE.store(H264EncodeStreamState::Failed as u8, Ordering::Release);
        film::fail_encoder_init("hardware encoder is not ready");
        crate::log_error!(target: "intel/media-encode";
            "intel/media-encode: stream rejected stage=hardware-readiness reason=required-gate-failed filesystem_writes=0 software_fallback=0\n",
        );
        park().await;
    }

    let avc_probe = crate::intel::media::avc_encode_probe::snapshot();
    STATE.store(H264EncodeStreamState::Encoding as u8, Ordering::Release);
    let Some(probe_annex_b) = crate::intel::media::avc_encode_probe::take_coded_access_unit()
    else {
        STATE.store(H264EncodeStreamState::Failed as u8, Ordering::Release);
        film::fail_encoder_init("hardware encoder initialization failed");
        crate::log_error!(target: "intel/media-encode";
            "intel/media-encode: stream rejected stage=coded-au-handoff reason=validated-access-unit-unavailable filesystem_writes=0 software_fallback=0\n",
        );
        park().await;
    };
    ENCODE_US.store(avc_probe.elapsed_us, Ordering::Release);
    SOURCE_BYTES.store(avc_probe.source_dma_bytes, Ordering::Release);
    ENCODED_BYTES.store(probe_annex_b.len(), Ordering::Release);
    drop(probe_annex_b);
    film::set_encoder_ready();

    let timestamp = crate::chronos::best_effort_unix_time_seconds();
    let mut stream_session_id = timestamp
        .map(|timestamp| timestamp as u32)
        .unwrap_or_else(|| (crate::time::uptime_seconds() as u32) ^ (vcs0_probe.serial as u32));
    // This producer owns both the capture lifetime and the authenticated view
    // lease. Keep them together across successful bounded transport windows.
    let mut viewer: Option<(u64, film::RdpViewLease)> = None;
    loop {
        if viewer.as_ref().is_some_and(|(owner, _)| !super::h264_encode_udp::subscriber_is(*owner)) {
            if !release_retained_preparation_capture().await {
                STATE.store(H264EncodeStreamState::Failed as u8, Ordering::Release);
                crate::log_error!(target: "gfx";
                    "intel/media-encode: retained capture cleanup failed reason=subscriber-changed action=park-with-view-lease\n");
                park().await;
            }
            // Hardware retirement precedes releasing admission to film or a
            // different authenticated viewer, including the rollover gap.
            drop(viewer.take());
        }
        if viewer.is_none() {
            if !release_retained_preparation_capture().await {
                STATE.store(H264EncodeStreamState::Failed as u8, Ordering::Release);
                park().await;
            }
            film::run_pending().await;
            let Some(subscriber) = super::h264_encode_udp::current_subscriber() else {
                super::h264_encode_udp::wait_producer_work().await;
                continue;
            };
            let Some(lease) = film::claim_rdp_view() else {
                super::h264_encode_udp::wait_producer_work().await;
                continue;
            };
            if !super::h264_encode_udp::subscriber_is(subscriber) {
                drop(lease);
                continue;
            }
            viewer = Some((subscriber, lease));
        }
        let subscriber = viewer.as_ref().unwrap().0;
        STATE.store(H264EncodeStreamState::Streaming as u8, Ordering::Release);
        let mut stats = LiveEncodeStats::default();
        let preparation_started = Cell::new(false);
        let access_unit_count = crate::allcaps::media_encode::VALIDATION_SESSION_ACCESS_UNITS;
        let udp_report = super::h264_encode_udp::stream_generated_annex_b(
            stream_session_id,
            subscriber,
            access_unit_count,
            crate::allcaps::media_encode::REALTIME_HZ,
            || {
                let started = super::h264_encode_udp::subscriber_is(subscriber)
                    && begin_preparation_session(stream_session_id, access_unit_count);
                preparation_started.set(started);
                started
            },
            |sequence, deadline| schedule_next_capture(stream_session_id, sequence, deadline),
            |sequence| prepared_scanout_ready(stream_session_id, sequence),
            async |sequence| encode_prepared_scanout(stream_session_id, sequence, &mut stats).await,
        )
        .await;
        let expected_units = crate::allcaps::media_encode::VALIDATION_SESSION_ACCESS_UNITS;
        let interval_millifps = if udp_report.sent_access_units > 1 && udp_report.elapsed_us != 0 {
            (udp_report.sent_access_units.saturating_sub(1) as u64).saturating_mul(1_000_000_000)
                / udp_report.elapsed_us
        } else {
            0
        };
        let target_millifps = crate::allcaps::media_encode::REALTIME_HZ as u64 * 1_000;
        let cadence_tolerance = target_millifps.saturating_mul(CADENCE_TOLERANCE_PERCENT) / 100;
        // This boundary proves admission to the authenticated SSH media
        // queue, not TCP/NIC/client delivery. Cadence is evaluated separately.
        let delivered = udp_report.queued_access_units == expected_units
            && udp_report.sent_access_units == expected_units
            && udp_report.dropped_access_units == 0
            && udp_report.adapter_send_errors == 0
            && stats.frames == expected_units;
        let retain_target = delivered && super::h264_encode_udp::subscriber_is(subscriber);
        let retired = if preparation_started.get() {
            finish_preparation_session(stream_session_id, retain_target).await
        } else {
            // Disconnect may cancel admission before the begin callback runs.
            // A target retained from the preceding window still belongs to us.
            release_retained_preparation_capture().await
        };
        if !retired {
            STATE.store(H264EncodeStreamState::Failed as u8, Ordering::Release);
            crate::log_error!(target: "gfx";
                "intel/media-encode: capture retained session={} reason=hardware-retirement-unproven action=park-stream wd_target_reusable=0 view_lease=retained ui4_wait=none\n",
                stream_session_id,
            );
            park().await;
        }
        if !retain_target {
            drop(viewer.take());
        }
        crate::log_info!(target: "gfx";
            "intel/media-encode: capture-lifecycle session={} subscriber={} frames={} target_retained={} prepare_slots={} prepared_samples={} prepared_age_avg_us={} prepared_age_max_us={} capture_to_consume_avg_us={} capture_to_consume_max_us={} wd_complete_to_ready_avg_us={} wd_complete_to_ready_max_us={} capture_wall_avg_us={} capture_wall_max_us={} first_capture_wall_us={} steady_capture_wall_avg_us={} steady_capture_wall_max_us={} encode_avg_us={} encode_max_us={} target_hz={} late_units={} max_late_us={} capture_schedule=encode-deadline-minus-recent8-peak-and-2ms timing_boundary=wd-trigger+wd-complete+prepared-ready+consume-before-media-admission clock_resolution_us=1000\n",
            stream_session_id, subscriber, stats.frames, retain_target as u8, PREPARE_SLOT_COUNT,
            stats.prepared_samples, average_u64(stats.prepared_age_us, stats.prepared_samples),
            stats.prepared_age_max_us, average_u64(stats.capture_to_consume_us, stats.prepared_samples),
            stats.capture_to_consume_max_us, average_u64(stats.wd_complete_to_ready_us, stats.prepared_samples),
            stats.wd_complete_to_ready_max_us, average_u64(stats.capture_us, stats.frames), stats.capture_max_us,
            stats.first_capture_us, average_u64(stats.capture_us.saturating_sub(stats.first_capture_us), stats.frames.saturating_sub(1)), stats.steady_capture_max_us,
            average_u64(stats.encode_us, stats.frames), stats.encode_max_us,
            crate::allcaps::media_encode::REALTIME_HZ, udp_report.late_access_units, udp_report.max_late_us,
        );
        let cadence_target_met = udp_report.late_access_units == 0
            && interval_millifps >= target_millifps.saturating_sub(cadence_tolerance)
            && interval_millifps <= target_millifps.saturating_add(cadence_tolerance);
        let retry_free =
            udp_report.submit_retries == 0 && udp_report.adapter_backpressure_events == 0;
        STATE.store(
            if delivered {
                H264EncodeStreamState::Verified
            } else {
                H264EncodeStreamState::Failed
            } as u8,
            Ordering::Release,
        );
        crate::log_info!(target: "intel/media-encode";
            "intel/media-encode: ssh-live encode-complete accepted={} queue_complete={} cadence_target_met={} retry_free={} source=pipe-b-wd0-xyuv8888-mirror-map-slots0-5 source_size={}x{} encode_size={}x{} mapping=one-to-one conversion=vdenc-fixed-function-xyuv8888-to-avc420 cpu_pixel_math=0 omitted=none cpu_rgba_copy_bytes=0 cpu_rgba_flush_bytes=0 source_import=wd-phys-to-vcs0-ppgtt-uc source_sampling=none dma_buffers=xyuv8888-resident-single vdbox_source=packed-xyuv8888-dma-direct vdbox_context=retained-hwlrca+persistent-ring cpu_nv12_copy_bytes=0 active_size={}x{} padding=top:0,bottom:0 legacy_slot3_frames={} legacy_slot3_pixels={} spirit_overlay_frames={} spirit_overlay_pixels={} synchronization=wd-frame-complete-before-vdbox format=xyuv8888-raw-to-avc420 target_fps={} measured_millifps={} backend=gen12-vdenc-mfx engine=vcs0 submission_owner=guc direct_execlist_submit=0 hardware_encode=1 gop=idr+p gop_pictures={} idr_units={} p_units={} protocol=tme1 version=1 egress_path=authenticated-ssh-media-queue session={} queued_units={} sent_units={} sent_datagrams={} sent_payload_bytes={} dropped_units={} dropped_bytes={} high_water_units={} high_water_bytes={} producer_queue_wait_events={} producer_queue_wait_us={} submit_retries={} adapter_backpressure_events={} adapter_send_errors={} network_waits={} subscriber_wait_polls={} late_units={} max_late_us={} elapsed_us={} capture_avg_us={} capture_max_us={} convert_wall_avg_us={} convert_wall_max_us={} convert_gpu_avg_us={} convert_gpu_max_us={} encode_avg_us={} encode_max_us={} coded_avg_bytes={} coded_max_bytes={} peer={}.{}.{}.{}:{} bounded_seconds={} pipeline=capture+encode+independent-egress buffering=serialized+bounded-au-queue prepare_slots={} prepare_worker_slot={} encode_worker_slot={} encode_worker_kind={} egress_worker_slot={} filesystem_writes=0 software_fallback=0 surflive_payload=0\n",
            delivered as u8,
            delivered as u8,
            cadence_target_met as u8,
            retry_free as u8,
            stats.source_width,
            stats.source_height,
            ENCODE_WIDTH,
            ENCODE_HEIGHT,
            ENCODE_WIDTH,
            ACTIVE_HEIGHT,
            stats.slot3_scanout_frames,
            stats.slot3_scanout_pixels,
            stats.spirit_overlay_frames,
            stats.spirit_overlay_pixels,
            crate::allcaps::media_encode::REALTIME_HZ,
            interval_millifps,
            crate::intel::media::avc_encode_probe::GOP_PICTURES,
            stats.idr_frames,
            stats.p_frames,
            udp_report.session_id,
            udp_report.queued_access_units,
            udp_report.sent_access_units,
            udp_report.sent_datagrams,
            udp_report.sent_payload_bytes,
            udp_report.dropped_access_units,
            udp_report.dropped_bytes,
            udp_report.high_water_access_units,
            udp_report.high_water_bytes,
            udp_report.producer_queue_wait_events,
            udp_report.producer_queue_wait_us,
            udp_report.submit_retries,
            udp_report.adapter_backpressure_events,
            udp_report.adapter_send_errors,
            udp_report.network_waits,
            udp_report.subscriber_wait_polls,
            udp_report.late_access_units,
            udp_report.max_late_us,
            udp_report.elapsed_us,
            average_u64(stats.capture_us, stats.frames),
            stats.capture_max_us,
            average_u64(stats.convert_wall_us, stats.frames),
            stats.convert_wall_max_us,
            average_u64(stats.convert_gpu_us, stats.frames),
            stats.convert_gpu_max_us,
            average_u64(stats.encode_us, stats.frames),
            stats.encode_max_us,
            average_usize(stats.coded_bytes, stats.frames),
            stats.coded_max_bytes,
            udp_report.peer_addr[0],
            udp_report.peer_addr[1],
            udp_report.peer_addr[2],
            udp_report.peer_addr[3],
            udp_report.peer_port,
            crate::allcaps::media_encode::VALIDATION_SESSION_SECONDS,
            PREPARE_SLOT_COUNT,
            PREPARE_WORKER_SLOT.load(Ordering::Acquire),
            worker_slot,
            worker_kind,
            super::h264_encode_udp::egress_worker_slot(),
        );

        if !delivered {
            let snapshot = h264_encode_stream_snapshot();
            crate::log_error!(target: "intel/media-encode";
                "intel/media-encode: live session rejected state={:?} encode_us={} source_bytes={} encoded_bytes={} queued_units={} sent_units={} dropped_units={} adapter_send_errors={} reason=delivery-incomplete action=return-to-subscriber-wait filesystem_writes=0 software_fallback=0\n",
                snapshot.state,
                snapshot.encode_us,
                snapshot.source_bytes,
                snapshot.encoded_bytes,
                udp_report.queued_access_units,
                udp_report.sent_access_units,
                udp_report.dropped_access_units,
                udp_report.adapter_send_errors,
            );
            Timer::after(Duration::from_millis(250)).await;
        }
        stream_session_id = stream_session_id.wrapping_add(1);
    }
}

async fn encode_prepared_scanout(
    session_id: u32,
    sequence: u32,
    stats: &mut LiveEncodeStats,
) -> Option<Vec<u8>> {
    let mut prepared = take_prepared_scanout(session_id, sequence)?;
    stats.record_prepared_timing(&prepared);
    if !prepared.valid {
        release_prepared_scanout(&mut prepared);
        return None;
    }

    STATE.store(H264EncodeStreamState::Encoding as u8, Ordering::Release);
    let Some(xyuv8888) = prepared.xyuv8888 else {
        release_prepared_scanout(&mut prepared);
        STATE.store(H264EncodeStreamState::Streaming as u8, Ordering::Release);
        return None;
    };
    let Some(surface) = xyuv8888.encoder_surface() else {
        release_prepared_scanout(&mut prepared);
        STATE.store(H264EncodeStreamState::Streaming as u8, Ordering::Release);
        return None;
    };
    let encode =
        crate::intel::media::avc_encode_probe::run_xyuv8888_dma_frame(surface, sequence).await;
    STATE.store(H264EncodeStreamState::Streaming as u8, Ordering::Release);
    if encode.state == crate::intel::media::avc_encode_probe::AvcEncodeProbeState::Quarantined {
        let mut pipeline = PREPARE_PIPELINE.lock();
        pipeline.active = false;
        pipeline.quarantined = true;
        let slot = &mut pipeline.slots[prepared.slot_index];
        slot.xyuv8888 = prepared.xyuv8888.take();
        slot.state = PrepareSlotState::Quarantined;
        drop(pipeline);
        PREPARE_DRAIN_WAKE.signal(());
    } else {
        release_prepared_scanout(&mut prepared);
    }
    if encode.state != crate::intel::media::avc_encode_probe::AvcEncodeProbeState::Passed
        || !encode.coded_output_validated
    {
        crate::log_error!(target: "intel/media-encode";
            "intel/media-encode: live frame rejected session={} sequence={} stage=hardware-encode idr={} frame_num={} state={:?} failure={} elapsed_us={} coded_bytes={} mfx_error=0x{:08X} software_fallback=0\n",
            session_id,
            sequence,
            encode.idr_picture as u8,
            encode.frame_num,
            encode.state,
            encode.failure.name(),
            encode.elapsed_us,
            encode.coded_bytes,
            encode.mfx_error,
        );
        if encode.failure
            == crate::intel::media::avc_encode_probe::AvcEncodeProbeFailure::CompletionTimeout
        {
            let diag = encode.timeout_diagnostics;
            crate::log_error!(target: "intel/media-encode";
                "intel/media-encode: live timeout session={} sequence={} markers=0x{:08X}/0x{:08X}/0x{:08X}/0x{:08X} acthd=0x{:08X}:0x{:08X} region={} offset=0x{:X} dword=0x{:08X} ipehr=0x{:08X} instdone=0x{:08X} mfx_error=0x{:08X} mb_count=0x{:08X} frame_bytes=0x{:08X} slice_bytes=0x{:08X} image_control=0x{:08X} slices=0x{:08X} bitstream_head={:08X}/{:08X}/{:08X}/{:08X} mfx_stats={:08X}/{:08X}/{:08X}/{:08X} vdenc_stats={:08X}/{:08X}/{:08X}/{:08X} surface_samples=current_recon:0x{:08X},reference_recon:0x{:08X},current_ds:0x{:08X},reference_ds:0x{:08X}\n",
                session_id,
                sequence,
                encode.kickoff,
                encode.codec_begin,
                encode.codec_end,
                encode.complete,
                diag.ring_acthd_hi,
                diag.ring_acthd_lo,
                diag.acthd_region,
                diag.acthd_offset_bytes,
                diag.acthd_dword,
                diag.ipehr,
                diag.instdone,
                diag.mfx_error,
                diag.mfx_mb_count,
                diag.mfc_bitstream_bytecount_frame,
                diag.mfc_bitstream_bytecount_slice,
                diag.mfc_image_status_control,
                diag.mfc_avc_num_slices,
                diag.bitstream_head[0],
                diag.bitstream_head[1],
                diag.bitstream_head[2],
                diag.bitstream_head[3],
                diag.mfx_stats_head[0],
                diag.mfx_stats_head[1],
                diag.mfx_stats_head[2],
                diag.mfx_stats_head[3],
                diag.vdenc_stats_head[0],
                diag.vdenc_stats_head[1],
                diag.vdenc_stats_head[2],
                diag.vdenc_stats_head[3],
                diag.current_recon_sample,
                diag.reference_recon_sample,
                diag.current_ds_sample,
                diag.reference_ds_sample,
            );
        }
        return None;
    }
    let Some(annex_b) = crate::intel::media::avc_encode_probe::take_coded_access_unit() else {
        crate::log_error!(target: "intel/media-encode";
            "intel/media-encode: live frame rejected sequence={} stage=coded-au-handoff reason=validated-access-unit-unavailable software_fallback=0\n",
            sequence,
        );
        return None;
    };

    if stats.frames == 0 {
        stats.first_capture_us = prepared.capture_us;
    } else {
        stats.steady_capture_max_us = stats.steady_capture_max_us.max(prepared.capture_us);
    }
    stats.frames = stats.frames.saturating_add(1);
    if encode.idr_picture {
        stats.idr_frames = stats.idr_frames.saturating_add(1);
    } else {
        stats.p_frames = stats.p_frames.saturating_add(1);
    }
    stats.source_width = prepared.source_width;
    stats.source_height = prepared.source_height;
    stats.capture_us = stats.capture_us.saturating_add(prepared.capture_us);
    stats.capture_max_us = stats.capture_max_us.max(prepared.capture_us);
    stats.convert_wall_us = stats
        .convert_wall_us
        .saturating_add(prepared.convert_wall_us);
    stats.convert_wall_max_us = stats.convert_wall_max_us.max(prepared.convert_wall_us);
    stats.convert_gpu_us = stats.convert_gpu_us.saturating_add(prepared.convert_gpu_us);
    stats.convert_gpu_max_us = stats.convert_gpu_max_us.max(prepared.convert_gpu_us);
    if prepared.slot3_scanout_pixels != 0 {
        stats.slot3_scanout_frames = stats.slot3_scanout_frames.saturating_add(1);
        stats.slot3_scanout_pixels = stats
            .slot3_scanout_pixels
            .saturating_add(prepared.slot3_scanout_pixels);
    }
    if prepared.spirit_overlay_pixels != 0 {
        stats.spirit_overlay_frames = stats.spirit_overlay_frames.saturating_add(1);
        stats.spirit_overlay_pixels = stats
            .spirit_overlay_pixels
            .saturating_add(prepared.spirit_overlay_pixels);
    }
    stats.encode_us = stats.encode_us.saturating_add(encode.elapsed_us);
    stats.encode_max_us = stats.encode_max_us.max(encode.elapsed_us);
    stats.coded_bytes = stats.coded_bytes.saturating_add(annex_b.len());
    stats.coded_max_bytes = stats.coded_max_bytes.max(annex_b.len());
    ENCODE_US.store(encode.elapsed_us, Ordering::Release);
    SOURCE_BYTES.store(crate::intel::media::wd_xyuv8888::WD_XYUV8888_BYTES, Ordering::Release);
    ENCODED_BYTES.store(annex_b.len(), Ordering::Release);
    Some(annex_b)
}

fn average_u64(total: u64, count: usize) -> u64 {
    total / count.max(1) as u64
}

fn average_usize(total: usize, count: usize) -> usize {
    total / count.max(1)
}

async fn park() -> ! {
    loop {
        Timer::after(Duration::from_secs(3_600)).await;
    }
}
