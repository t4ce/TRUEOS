extern crate alloc;

use alloc::{collections::VecDeque, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

use spin::Mutex;

const HW_PIC_PENDING_CAP: usize = 16;
const HW_PIC_OUTPUT_CAP: usize = 32;
const HW_JPEG_OUTPUT_CAP: usize = 16;

static NEXT_ID: AtomicU32 = AtomicU32::new(1);
static SERVICE_STARTED: AtomicBool = AtomicBool::new(false);
static DETAILED_LOGGING_ENABLED: AtomicBool = AtomicBool::new(true);
static PENDING: Mutex<VecDeque<HwPicJob>> = Mutex::new(VecDeque::new());
static OUTPUTS: Mutex<VecDeque<HwPicOutput>> = Mutex::new(VecDeque::new());
static JPEG_OUTPUTS: Mutex<VecDeque<HwJpegCompletion>> = Mutex::new(VecDeque::new());
static WAIT: crate::wait::WaitQueue = crate::wait::WaitQueue::new();
static OUTPUT_WAIT: crate::wait::WaitQueue = crate::wait::WaitQueue::new();
static JPEG_OUTPUT_WAIT: crate::wait::WaitQueue = crate::wait::WaitQueue::new();
static AVC_DPB: [Mutex<AvcDpbState>; 3] = [const { Mutex::new(AvcDpbState::new()) }; 3];
static AVC_PRESENTATION_HOLDS: [AtomicU16; 3] = [const { AtomicU16::new(0) }; 3];

static AVC_DPB_GENERATIONS: [core::sync::atomic::AtomicU64; 3] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 3];

const AVC_DPB_RETAINED_REFS: usize = 8;
const AVC_INVALID_SURFACE_SLOT: u8 = u8::MAX;

macro_rules! hw_pic_info {
    ($($arg:tt)*) => {
        if $crate::intel::hw_pic::detailed_logging_enabled() {
            crate::log_info!(target: "media"; $($arg)*);
        }
    };
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum HwPicCodec {
    Jpeg,
    H264,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum HwPicStatus {
    Ready,
    Streamed,
    Failed,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum HwPicPixelFormat {
    Imc3,
    Nv12,
    Unknown,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct HwPicTiming {
    pub queue_wait_us: u64,
    pub process_us: u64,
    pub backend_mode_transition: bool,
    pub backend_engine_reset: bool,
    pub backend_reset_us: u64,
    pub backend_zero_clear_us: u64,
    pub backend_zero_us: u64,
    pub backend_scratch_zero_us: u64,
    pub backend_output_clear_us: u64,
    pub backend_missing_clear_us: u64,
    pub backend_scratch_flush_us: u64,
    pub backend_build_ctx_us: u64,
    pub backend_poll_us: u64,
    pub backend_post_us: u64,
    pub backend_poll_iters: usize,
}

impl HwPicTiming {
    const fn empty() -> Self {
        Self {
            queue_wait_us: 0,
            process_us: 0,
            backend_mode_transition: false,
            backend_engine_reset: false,
            backend_reset_us: 0,
            backend_zero_clear_us: 0,
            backend_zero_us: 0,
            backend_scratch_zero_us: 0,
            backend_output_clear_us: 0,
            backend_missing_clear_us: 0,
            backend_scratch_flush_us: 0,
            backend_build_ctx_us: 0,
            backend_poll_us: 0,
            backend_post_us: 0,
            backend_poll_iters: 0,
        }
    }
}

impl Default for HwPicTiming {
    fn default() -> Self {
        Self::empty()
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct HwPicOutput {
    pub id: u32,
    pub codec: HwPicCodec,
    pub status: HwPicStatus,
    pub format: HwPicPixelFormat,
    pub width: u32,
    pub height: u32,
    pub visible_width: u32,
    pub visible_height: u32,
    pub video_full_range: bool,
    pub matrix_coefficients: u8,
    pub pitch_bytes: usize,
    pub uv_offset: usize,
    pub byte_len: usize,
    pub gpu_addr: u64,
    pub phys_addr: u64,
    pub virt_addr: usize,
    pub surface_slot: u8,
    pub decoder_session_slot: usize,
    pub error_code: i32,
    pub timing: HwPicTiming,
}

#[derive(Debug)]
pub(crate) struct HwJpegImage {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub rgba: Vec<u8>,
}

struct HwJpegCompletion {
    id: u32,
    result: Result<HwJpegImage, i32>,
}

struct ProcessedHwPicJob {
    output: HwPicOutput,
    jpeg: Option<Result<HwJpegImage, i32>>,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct HwPicQueueSnapshot {
    pub pending: usize,
    pub outputs: usize,
    pub service_started: bool,
}

struct HwPicJob {
    id: u32,
    codec: HwPicCodec,
    submitted_tick: u64,
    media_session_generation: Option<u64>,
    encoded: Vec<u8>,
}

#[derive(Copy, Clone, Debug)]
struct AvcDpbEntry {
    slot: usize,
    frame_store_id: u8,
    frame_num: u16,
    top_field_order_cnt: i32,
    bottom_field_order_cnt: i32,
}

#[derive(Copy, Clone, Debug)]
struct AvcDpbState {
    entries: [Option<AvcDpbEntry>; AVC_DPB_RETAINED_REFS],
    prev_ref_pic_order_cnt_msb: i32,
    prev_ref_pic_order_cnt_lsb: i32,
}

impl AvcDpbState {
    const fn new() -> Self {
        Self {
            entries: [None; AVC_DPB_RETAINED_REFS],
            prev_ref_pic_order_cnt_msb: 0,
            prev_ref_pic_order_cnt_lsb: 0,
        }
    }

    fn reset(&mut self) {
        self.entries = [None; AVC_DPB_RETAINED_REFS];
        self.prev_ref_pic_order_cnt_msb = 0;
        self.prev_ref_pic_order_cnt_lsb = 0;
    }

    fn live_count(&self) -> usize {
        let mut count = 0usize;
        for entry in self.entries {
            if entry.is_some() {
                count += 1;
            }
        }
        count
    }

    fn contains_slot(&self, slot: usize) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|entry| entry.slot == slot)
    }

    fn remove_frame_num(&mut self, frame_num: u16) {
        for entry in &mut self.entries {
            if entry
                .map(|candidate| candidate.frame_num == frame_num)
                .unwrap_or(false)
            {
                *entry = None;
            }
        }
    }

    fn resolve_picture_order(
        &mut self,
        plan: &mut crate::intel::xelp_media_avc_decode_recipe::AvcLongFormatIdrPlan,
    ) -> Result<(), i32> {
        if plan.picture.pic_order_cnt_type != 0 {
            return Ok(());
        }
        let max_lsb = 1i32
            .checked_shl(u32::from(plan.picture.log2_max_pic_order_cnt_lsb_minus4) + 4)
            .ok_or(-35)?;
        let lsb = i32::from(plan.picture.pic_order_cnt_lsb);
        let msb = if plan.picture.idr_pic {
            0
        } else if lsb < self.prev_ref_pic_order_cnt_lsb
            && self.prev_ref_pic_order_cnt_lsb - lsb >= max_lsb / 2
        {
            self.prev_ref_pic_order_cnt_msb.saturating_add(max_lsb)
        } else if lsb > self.prev_ref_pic_order_cnt_lsb
            && lsb - self.prev_ref_pic_order_cnt_lsb > max_lsb / 2
        {
            self.prev_ref_pic_order_cnt_msb.saturating_sub(max_lsb)
        } else {
            self.prev_ref_pic_order_cnt_msb
        };
        plan.picture.top_field_order_cnt = msb.saturating_add(lsb);
        plan.picture.bottom_field_order_cnt = plan
            .picture
            .top_field_order_cnt
            .saturating_add(plan.picture.delta_pic_order_cnt_bottom);
        Ok(())
    }

    fn insert_decoded_ref(&mut self, entry: AvcDpbEntry, max_refs: usize, max_frame_num: i32) {
        let limit = max_refs.min(self.entries.len());
        if limit == 0 {
            return;
        }
        for existing in &mut self.entries {
            if existing
                .map(|old| old.frame_store_id == entry.frame_store_id)
                .unwrap_or(false)
            {
                *existing = Some(entry);
                return;
            }
        }
        // Evict only occupied slots; empty tail slots must never outrank live refs.
        while self.live_count() >= limit {
            let Some(oldest_idx) = self.oldest_occupied_slot(entry.frame_num, max_frame_num)
            else {
                break;
            };
            self.entries[oldest_idx] = None;
        }
        if let Some(empty) = self.entries.iter_mut().find(|slot| slot.is_none()) {
            *empty = Some(entry);
        }
    }

    fn oldest_occupied_slot(&self, current_frame_num: u16, max_frame_num: i32) -> Option<usize> {
        let mut oldest_idx = None;
        let mut oldest_wrap = 0i32;
        for (idx, candidate) in self.entries.iter().enumerate() {
            let Some(candidate) = candidate else {
                continue;
            };
            let wrap = avc_frame_num_wrap(*candidate, current_frame_num, max_frame_num);
            if oldest_idx.is_none() || wrap < oldest_wrap {
                oldest_idx = Some(idx);
                oldest_wrap = wrap;
            }
        }
        oldest_idx
    }
}

fn avc_frame_num_wrap(entry: AvcDpbEntry, current_frame_num: u16, max_frame_num: i32) -> i32 {
    if entry.frame_num > current_frame_num {
        i32::from(entry.frame_num).saturating_sub(max_frame_num)
    } else {
        i32::from(entry.frame_num)
    }
}

fn avc_apply_ref_list_modifications(
    list: &mut Vec<AvcDpbEntry>,
    modifications: &[crate::intel::xelp_media_avc_decode_recipe::AvcRefListModification; 32],
    modification_count: usize,
    current_frame_num: u16,
    max_frame_num: i32,
) -> Result<(), i32> {
    let current_pic_num = i32::from(current_frame_num);
    let mut pic_num_pred = current_pic_num;
    let mut ref_idx = 0usize;
    for modification in modifications.iter().take(modification_count) {
        let difference = i32::from(modification.abs_diff_pic_num_minus1).saturating_add(1);
        let pic_num_no_wrap = if modification.modification_of_pic_nums_idc == 0 {
            let candidate = pic_num_pred.saturating_sub(difference);
            if candidate < 0 {
                candidate.saturating_add(max_frame_num)
            } else {
                candidate
            }
        } else {
            let candidate = pic_num_pred.saturating_add(difference);
            if candidate >= max_frame_num {
                candidate.saturating_sub(max_frame_num)
            } else {
                candidate
            }
        };
        pic_num_pred = pic_num_no_wrap;
        let pic_num = if pic_num_no_wrap > current_pic_num {
            pic_num_no_wrap.saturating_sub(max_frame_num)
        } else {
            pic_num_no_wrap
        };
        let target = list
            .iter()
            .position(|entry| {
                avc_frame_num_wrap(*entry, current_frame_num, max_frame_num) == pic_num
            })
            .ok_or(-36)?;
        // H.264 8.2.4.3: insert, then remove duplicates only from the
        // unmodified suffix. Earlier entries may intentionally use this same
        // picture again with different prediction weights.
        let entry = list[target];
        if ref_idx > list.len() {
            return Err(-36);
        }
        list.insert(ref_idx, entry);
        let mut index = ref_idx + 1;
        while index < list.len() {
            if list[index].frame_store_id == entry.frame_store_id {
                list.remove(index);
            } else {
                index += 1;
            }
        }
        ref_idx = ref_idx.saturating_add(1);
    }
    Ok(())
}

fn hw_pic_now_ticks() -> u64 {
    embassy_time_driver::now()
}

fn hw_pic_ticks_to_micros(ticks: u64) -> u64 {
    let hz = embassy_time_driver::TICK_HZ.max(1);
    ((ticks as u128).saturating_mul(1_000_000) / hz as u128) as u64
}

fn submit_encoded_with_media_session(
    codec: HwPicCodec,
    encoded: &[u8],
    media_session_generation: Option<u64>,
) -> Result<u32, i32> {
    if encoded.is_empty() {
        return Err(-3);
    }

    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed).max(1);
    let mut pending = PENDING.lock();
    if pending.len() >= HW_PIC_PENDING_CAP {
        return Err(-11);
    }
    pending.push_back(HwPicJob {
        id,
        codec,
        submitted_tick: hw_pic_now_ticks(),
        media_session_generation,
        encoded: encoded.to_vec(),
    });
    drop(pending);

    WAIT.notify_one();
    Ok(id)
}

fn submit_encoded(codec: HwPicCodec, encoded: &[u8]) -> Result<u32, i32> {
    submit_encoded_with_media_session(codec, encoded, None)
}

pub(crate) fn submit_jpeg(encoded: &[u8]) -> Result<u32, i32> {
    if !super::xelp_media2_ngin_hw_pic::jpeg_supports_owned_rgba_staging(encoded) {
        return Err(-8);
    }
    submit_encoded(HwPicCodec::Jpeg, encoded)
}

fn take_jpeg_output_for_id(id: u32) -> Option<Result<HwJpegImage, i32>> {
    let mut outputs = JPEG_OUTPUTS.lock();
    let pos = outputs.iter().position(|output| output.id == id)?;
    outputs.remove(pos).map(|output| output.result)
}

async fn wait_jpeg_output_for_id(id: u32, timeout_ms: u64) -> Option<Result<HwJpegImage, i32>> {
    loop {
        if let Some(output) = take_jpeg_output_for_id(id) {
            return Some(output);
        }
        if timeout_ms == 0 {
            JPEG_OUTPUT_WAIT.wait_for_event().await;
        } else if !JPEG_OUTPUT_WAIT.wait_for_event_timeout(timeout_ms).await {
            return None;
        }
    }
}

pub(crate) async fn decode_jpeg_rgba(encoded: &[u8], timeout_ms: u64) -> Result<HwJpegImage, i32> {
    let id = submit_jpeg(encoded)?;
    wait_jpeg_output_for_id(id, timeout_ms).await.ok_or(-10)?
}

pub(crate) fn submit_h264_in_media_session(
    encoded: &[u8],
    media_session_generation: u64,
) -> Result<u32, i32> {
    submit_encoded_with_media_session(HwPicCodec::H264, encoded, Some(media_session_generation))
}

pub(crate) fn set_detailed_logging_enabled(enabled: bool) -> bool {
    DETAILED_LOGGING_ENABLED.swap(enabled, Ordering::AcqRel)
}

pub(crate) fn detailed_logging_enabled() -> bool {
    DETAILED_LOGGING_ENABLED.load(Ordering::Acquire)
}

pub(crate) fn output_for_id(id: u32) -> Option<HwPicOutput> {
    let mut outputs = OUTPUTS.lock();
    let pos = outputs.iter().position(|output| output.id == id)?;
    outputs.remove(pos)
}

pub(crate) async fn wait_output_for_id(id: u32, timeout_ms: u64) -> Option<HwPicOutput> {
    loop {
        if let Some(output) = output_for_id(id) {
            return Some(output);
        }
        if timeout_ms == 0 {
            OUTPUT_WAIT.wait_for_event().await;
        } else if !OUTPUT_WAIT.wait_for_event_timeout(timeout_ms).await {
            return None;
        }
    }
}

pub(crate) fn snapshot() -> HwPicQueueSnapshot {
    HwPicQueueSnapshot {
        pending: PENDING.lock().len(),
        outputs: OUTPUTS.lock().len(),
        service_started: SERVICE_STARTED.load(Ordering::Acquire),
    }
}

fn take_job() -> Option<HwPicJob> {
    PENDING.lock().pop_front()
}

fn push_output(output: HwPicOutput) {
    let mut outputs = OUTPUTS.lock();
    while outputs.len() >= HW_PIC_OUTPUT_CAP {
        outputs.pop_front();
    }
    outputs.push_back(output);
    drop(outputs);
    OUTPUT_WAIT.notify_all();
}

fn push_jpeg_output(id: u32, result: Result<HwJpegImage, i32>) {
    let mut outputs = JPEG_OUTPUTS.lock();
    while outputs.len() >= HW_JPEG_OUTPUT_CAP {
        outputs.pop_front();
    }
    outputs.push_back(HwJpegCompletion { id, result });
    drop(outputs);
    JPEG_OUTPUT_WAIT.notify_all();
}

#[trueos_executor::task]
pub(crate) async fn hw_pic_service() {
    if SERVICE_STARTED.swap(true, Ordering::AcqRel) {
        hw_pic_info!("intel/hw_pic: duplicate service task entered; parking\n");
        loop {
            trueos_time::Timer::after_secs(3600).await;
        }
    }
    hw_pic_info!("intel/hw_pic: service started backend=media-vdbox\n");
    hw_pic_service_inner().await;
}

async fn hw_pic_service_inner() {
    loop {
        let Some(job) = take_job() else {
            WAIT.wait_for_event().await;
            continue;
        };
        let queue_wait_us =
            hw_pic_ticks_to_micros(hw_pic_now_ticks().saturating_sub(job.submitted_tick));
        let process_start = hw_pic_now_ticks();
        let mut processed = process_job(job).await;
        let output = &mut processed.output;
        output.timing.queue_wait_us = queue_wait_us;
        output.timing.process_us =
            hw_pic_ticks_to_micros(hw_pic_now_ticks().saturating_sub(process_start));
        hw_pic_info!(
            "intel/hw_pic: output id={} codec={:?} status={:?} fmt={:?} size={}x{} visible={}x{} pitch=0x{:X} uv=0x{:X} bytes=0x{:X} gpu=0x{:X} phys=0x{:X} virt=0x{:X} err={} queue_us={} process_us={} mode_transition={} engine_reset={} reset_us={} zero_clear_us={} zero_us={} scratch_zero_us={} output_clear_us={} missing_clear_us={} scratch_flush_us={} build_ctx_us={} poll_us={} post_us={} poll_iters={}\n",
            output.id,
            output.codec,
            output.status,
            output.format,
            output.width,
            output.height,
            output.visible_width,
            output.visible_height,
            output.pitch_bytes,
            output.uv_offset,
            output.byte_len,
            output.gpu_addr,
            output.phys_addr,
            output.virt_addr,
            output.error_code,
            output.timing.queue_wait_us,
            output.timing.process_us,
            output.timing.backend_mode_transition as u8,
            output.timing.backend_engine_reset as u8,
            output.timing.backend_reset_us,
            output.timing.backend_zero_clear_us,
            output.timing.backend_zero_us,
            output.timing.backend_scratch_zero_us,
            output.timing.backend_output_clear_us,
            output.timing.backend_missing_clear_us,
            output.timing.backend_scratch_flush_us,
            output.timing.backend_build_ctx_us,
            output.timing.backend_poll_us,
            output.timing.backend_post_us,
            output.timing.backend_poll_iters
        );
        if let Some(result) = processed.jpeg {
            // JPEG completion is an owned RGBA allocation. Do not enqueue the
            // internal IMC3/raw-address descriptor in the generic output path.
            push_jpeg_output(output.id, result);
        } else {
            push_output(*output);
        }
        trueos_time::Timer::after_millis(1).await;
    }
}

async fn process_job(job: HwPicJob) -> ProcessedHwPicJob {
    match job.codec {
        HwPicCodec::Jpeg => {
            let (output, result) = process_jpeg_job(job);
            ProcessedHwPicJob {
                output,
                jpeg: Some(result),
            }
        }
        HwPicCodec::H264 => ProcessedHwPicJob {
            output: process_h264_job(job).await,
            jpeg: None,
        },
    }
}

fn log_stage(id: u32, stage: &str, accepted: bool, detail: &str, code: i32) {
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage={} accepted={} code={} detail={}\n",
        id,
        stage,
        accepted as u8,
        code,
        detail
    );
}

fn failed_output(job: &HwPicJob, code: i32) -> HwPicOutput {
    HwPicOutput {
        id: job.id,
        codec: job.codec,
        status: HwPicStatus::Failed,
        format: HwPicPixelFormat::Unknown,
        width: 0,
        height: 0,
        visible_width: 0,
        visible_height: 0,
        video_full_range: false,
        matrix_coefficients: 2,
        pitch_bytes: 0,
        uv_offset: 0,
        byte_len: job.encoded.len(),
        gpu_addr: 0,
        phys_addr: 0,
        virt_addr: 0,
        surface_slot: AVC_INVALID_SURFACE_SLOT,
        decoder_session_slot: 0,
        error_code: code,
        timing: HwPicTiming::default(),
    }
}

pub(crate) fn hold_h264_output_surface(output: &HwPicOutput) -> bool {
    if output.codec != HwPicCodec::H264 || output.surface_slot >= 16 {
        return false;
    }
    AVC_PRESENTATION_HOLDS[output.decoder_session_slot]
        .fetch_or(1u16 << output.surface_slot, Ordering::AcqRel);
    true
}

pub(crate) fn release_h264_output_surface(output: &HwPicOutput) {
    if output.codec == HwPicCodec::H264 && output.surface_slot < 16 {
        release_h264_output_surface_slot(output.decoder_session_slot, output.surface_slot);
    }
}

pub(crate) fn release_h264_output_surface_slot(decoder_session_slot: usize, surface_slot: u8) {
    if surface_slot < 16 {
        AVC_PRESENTATION_HOLDS[decoder_session_slot]
            .fetch_and(!(1u16 << surface_slot), Ordering::AcqRel);
    }
}

fn align_up_usize(value: usize, align: usize) -> usize {
    if align == 0 {
        return value;
    }
    (value + align - 1) & !(align - 1)
}

#[derive(Copy, Clone, Debug)]
struct AvcDpbProbeLayout {
    slot_bytes: usize,
    slot_count: usize,
    current_slot: usize,
    reference_slots: usize,
    current_gpu_addr: u64,
    first_reference_gpu_addr: u64,
    capacity_bytes: usize,
}

fn avc_dpb_probe_layout(
    output_gpu_addr: u64,
    output_capacity_bytes: usize,
    surface_bytes: usize,
) -> Option<AvcDpbProbeLayout> {
    if surface_bytes == 0 || surface_bytes > output_capacity_bytes {
        return None;
    }
    let slot_bytes = align_up_usize(
        surface_bytes,
        crate::intel::xelp_media_avc_decode_recipe::MFX_GENERAL_STATE_ALIGNMENT as usize,
    );
    if slot_bytes == 0 || slot_bytes > output_capacity_bytes {
        return None;
    }
    let slot_count = output_capacity_bytes / slot_bytes;
    if slot_count == 0 {
        return None;
    }
    let reference_slots = slot_count.saturating_sub(1).min(15);
    Some(AvcDpbProbeLayout {
        slot_bytes,
        slot_count,
        current_slot: 0,
        reference_slots,
        current_gpu_addr: output_gpu_addr,
        first_reference_gpu_addr: output_gpu_addr.saturating_add(slot_bytes as u64),
        capacity_bytes: output_capacity_bytes,
    })
}

fn avc_prepare_reference_state(
    decoder_session_slot: usize,
    plan: &mut crate::intel::xelp_media_avc_decode_recipe::AvcLongFormatIdrPlan,
    layout: AvcDpbProbeLayout,
    output_gpu_addr: u64,
    scratch_gpu_addr: u64,
) -> Result<
    (
        usize,
        crate::intel::xelp_media_avc_decode_recipe::AvcReferenceState,
        [crate::intel::xelp_media_avc_decode_recipe::AvcGpuResourceRange; 16],
        usize,
    ),
    i32,
> {
    use crate::intel::xelp_media_avc_decode_recipe::{
        AvcGpuResourceRange, AvcReferenceFrameBinding, AvcReferenceState, AvcSliceClass,
    };

    if layout.slot_count < AVC_DPB_RETAINED_REFS + 1 {
        return Err(-29);
    }

    let mut dpb = AVC_DPB[decoder_session_slot].lock();
    if plan.picture.idr_pic {
        dpb.reset();
    }
    dpb.resolve_picture_order(plan)?;

    let active_l0 = if matches!(plan.slice.class, AvcSliceClass::P | AvcSliceClass::B) {
        usize::from(plan.slice.num_ref_idx_l0_active_minus1) + 1
    } else {
        0
    };
    let active_l1 = if plan.slice.class == AvcSliceClass::B {
        usize::from(plan.slice.num_ref_idx_l1_active_minus1) + 1
    } else {
        0
    };
    let live_count = dpb.live_count();
    // List entries may repeat a DPB picture (e.g. weighted prediction).
    if active_l0 > 16
        || active_l1 > 16
        || usize::from(plan.picture.max_num_ref_frames) > AVC_DPB_RETAINED_REFS
    {
        return Err(-30);
    }

    let free_slot = |holds: u16| {
        (0..layout.slot_count.min(16))
            .find(|&slot| !dpb.contains_slot(slot) && holds & (1u16 << slot) == 0)
    };
    let mut presentation_holds =
        AVC_PRESENTATION_HOLDS[decoder_session_slot].load(Ordering::Acquire);
    let current_slot = if plan.picture.idr_pic && presentation_holds == 0 {
        0
    } else if let Some(slot) = free_slot(presentation_holds) {
        slot
    } else if crate::ui4::release_reclaimable_video_source(decoder_session_slot) {
        presentation_holds =
            AVC_PRESENTATION_HOLDS[decoder_session_slot].load(Ordering::Acquire);
        free_slot(presentation_holds).ok_or(-31)?
    } else {
        return Err(-31);
    };

    let dummy = AvcGpuResourceRange {
        gpu_addr: output_gpu_addr.saturating_add((current_slot * layout.slot_bytes) as u64),
        bytes: plan.resources.dest_surface.byte_len,
    };
    let mut reference_surfaces = [dummy; 16];
    let mut refs = [None; 16];
    for entry in dpb.entries.iter().flatten() {
        let frame_store_id = entry.frame_store_id as usize;
        if frame_store_id < 16 {
            let surface_gpu_addr =
                output_gpu_addr.saturating_add((entry.slot * layout.slot_bytes) as u64);
            reference_surfaces[frame_store_id] = AvcGpuResourceRange {
                gpu_addr: surface_gpu_addr,
                bytes: plan.resources.dest_surface.byte_len,
            };
            refs[frame_store_id] = Some(AvcReferenceFrameBinding {
                frame_store_id: entry.frame_store_id,
                frame_num: entry.frame_num,
                top_field_order_cnt: entry.top_field_order_cnt,
                bottom_field_order_cnt: entry.bottom_field_order_cnt,
                surface_gpu_addr,
                dmv_gpu_addr: avc_dmv_slot_gpu_addr(*plan, scratch_gpu_addr, entry.slot),
            });
        }
    }

    let max_frame_num = 1i32
        .checked_shl(u32::from(plan.picture.log2_max_frame_num_minus4) + 4)
        .ok_or(-35)?;
    let mut ordered: Vec<AvcDpbEntry> = dpb.entries.iter().flatten().copied().collect();
    if plan.slice.class == AvcSliceClass::P {
        ordered.sort_by(|lhs, rhs| {
            let lhs_wrap = avc_frame_num_wrap(*lhs, plan.picture.frame_num, max_frame_num);
            let rhs_wrap = avc_frame_num_wrap(*rhs, plan.picture.frame_num, max_frame_num);
            rhs_wrap.cmp(&lhs_wrap)
        });
    } else if plan.slice.class == AvcSliceClass::B {
        let current_poc = plan.picture.top_field_order_cnt;
        ordered.sort_by(|lhs, rhs| {
            let lhs_poc = lhs.top_field_order_cnt;
            let rhs_poc = rhs.top_field_order_cnt;
            match (lhs_poc < current_poc, rhs_poc < current_poc) {
                (true, true) => rhs_poc.cmp(&lhs_poc),
                (false, false) => lhs_poc.cmp(&rhs_poc),
                (true, false) => core::cmp::Ordering::Less,
                (false, true) => core::cmp::Ordering::Greater,
            }
        });
    }
    let mut ordered_l1 = ordered.clone();
    if plan.slice.class == AvcSliceClass::B {
        let current_poc = plan.picture.top_field_order_cnt;
        ordered_l1.sort_by(|lhs, rhs| {
            let lhs_poc = lhs.top_field_order_cnt;
            let rhs_poc = rhs.top_field_order_cnt;
            match (lhs_poc > current_poc, rhs_poc > current_poc) {
                (true, true) => lhs_poc.cmp(&rhs_poc),
                (false, false) => rhs_poc.cmp(&lhs_poc),
                (true, false) => core::cmp::Ordering::Less,
                (false, true) => core::cmp::Ordering::Greater,
            }
        });
        // The identical-default-list swap precedes slice modifications.
        if ordered_l1.len() > 1
            && ordered
                .iter()
                .map(|e| e.frame_store_id)
                .eq(ordered_l1.iter().map(|e| e.frame_store_id))
        {
            ordered_l1.swap(0, 1);
        }
    }
    avc_apply_ref_list_modifications(
        &mut ordered,
        &plan.slice.ref_list_modifications_l0,
        plan.slice.ref_list_modifications_l0_count,
        plan.picture.frame_num,
        max_frame_num,
    )?;
    let mut l0 = [0u8; 16];
    for idx in 0..active_l0 {
        l0[idx] = ordered.get(idx).ok_or(-32)?.frame_store_id;
    }
    let mut l1 = [0u8; 16];
    if plan.slice.class == AvcSliceClass::B {
        avc_apply_ref_list_modifications(
            &mut ordered_l1,
            &plan.slice.ref_list_modifications_l1,
            plan.slice.ref_list_modifications_l1_count,
            plan.picture.frame_num,
            max_frame_num,
        )?;
        for idx in 0..active_l1 {
            l1[idx] = ordered_l1.get(idx).ok_or(-32)?.frame_store_id;
        }
    }

    plan.resources.reference_surface_count = live_count;
    Ok((
        current_slot,
        AvcReferenceState {
            refs,
            ref_count: live_count,
            l0,
            l0_count: active_l0,
            l1,
            l1_count: active_l1,
        },
        reference_surfaces,
        live_count,
    ))
}

fn avc_commit_decoded_reference(
    decoder_session_slot: usize,
    plan: crate::intel::xelp_media_avc_decode_recipe::AvcLongFormatIdrPlan,
    current_slot: usize,
) {
    if !plan.picture.reference_pic || plan.picture.max_num_ref_frames == 0 {
        return;
    }
    let mut dpb = AVC_DPB[decoder_session_slot].lock();
    let max_frame_num = 1u32
        .checked_shl(u32::from(plan.picture.log2_max_frame_num_minus4) + 4)
        .unwrap_or(0);
    if max_frame_num != 0 {
        for operation in plan
            .slice
            .memory_management
            .iter()
            .take(plan.slice.memory_management_count)
        {
            if operation.operation == 1 {
                let difference =
                    u32::from(operation.difference_of_pic_nums_minus1).saturating_add(1);
                let target = (u32::from(plan.picture.frame_num)
                    .saturating_add(max_frame_num)
                    .saturating_sub(difference % max_frame_num))
                    % max_frame_num;
                dpb.remove_frame_num(target as u16);
            }
        }
    }
    if plan.picture.pic_order_cnt_type == 0 {
        dpb.prev_ref_pic_order_cnt_msb = plan
            .picture
            .top_field_order_cnt
            .saturating_sub(i32::from(plan.picture.pic_order_cnt_lsb));
        dpb.prev_ref_pic_order_cnt_lsb = i32::from(plan.picture.pic_order_cnt_lsb);
    }
    dpb.insert_decoded_ref(
        AvcDpbEntry {
            slot: current_slot,
            frame_store_id: current_slot as u8,
            frame_num: plan.picture.frame_num,
            top_field_order_cnt: plan.picture.top_field_order_cnt,
            bottom_field_order_cnt: plan.picture.bottom_field_order_cnt,
        },
        usize::from(plan.picture.max_num_ref_frames),
        max_frame_num as i32,
    );
}

fn avc_dmv_region_offset(
    plan: crate::intel::xelp_media_avc_decode_recipe::AvcLongFormatIdrPlan,
) -> usize {
    use crate::intel::xelp_media_avc_decode_recipe::MFX_GENERAL_STATE_ALIGNMENT;
    let align = MFX_GENERAL_STATE_ALIGNMENT as usize;
    align_up_usize(plan.resources.rowstore.intra, align)
        .saturating_add(align_up_usize(plan.resources.rowstore.deblocking_filter, align))
        .saturating_add(align_up_usize(plan.resources.rowstore.bsd_mpc, align))
        .saturating_add(align_up_usize(plan.resources.rowstore.mpr, align))
}

fn avc_dmv_slot_gpu_addr(
    plan: crate::intel::xelp_media_avc_decode_recipe::AvcLongFormatIdrPlan,
    scratch_gpu_addr: u64,
    slot: usize,
) -> u64 {
    use crate::intel::xelp_media_avc_decode_recipe::MFX_GENERAL_STATE_ALIGNMENT;
    let stride =
        align_up_usize(plan.resources.dmv_write_buffer_bytes, MFX_GENERAL_STATE_ALIGNMENT as usize);
    scratch_gpu_addr
        .saturating_add(avc_dmv_region_offset(plan) as u64)
        .saturating_add(slot.saturating_mul(stride) as u64)
}

fn avc_scratch_bindings(
    plan: crate::intel::xelp_media_avc_decode_recipe::AvcLongFormatIdrPlan,
    current_slot: usize,
    dmv_slot_count: usize,
    dest_gpu_addr: u64,
    dest_bytes: usize,
    missing_reference_gpu_addr: u64,
    missing_reference_bytes: usize,
    reference_surfaces: [crate::intel::xelp_media_avc_decode_recipe::AvcGpuResourceRange; 16],
    bitstream_gpu_addr: u64,
    bitstream_bytes: usize,
    scratch_gpu_addr: u64,
    scratch_bytes: usize,
) -> crate::intel::xelp_media_avc_decode_recipe::AvcPacketResourceBindings {
    use crate::intel::xelp_media_avc_decode_recipe::{
        AvcGpuResourceRange, MFX_GENERAL_STATE_ALIGNMENT,
    };

    let align = MFX_GENERAL_STATE_ALIGNMENT as usize;
    let mut next = scratch_gpu_addr;
    let scratch_end = scratch_gpu_addr.saturating_add(scratch_bytes as u64);
    let intra = AvcGpuResourceRange {
        gpu_addr: next,
        bytes: plan.resources.rowstore.intra,
    };
    next += align_up_usize(intra.bytes, align) as u64;
    let deblocking_filter = AvcGpuResourceRange {
        gpu_addr: next,
        bytes: plan.resources.rowstore.deblocking_filter,
    };
    next += align_up_usize(deblocking_filter.bytes, align) as u64;
    let bsd_mpc = AvcGpuResourceRange {
        gpu_addr: next,
        bytes: plan.resources.rowstore.bsd_mpc,
    };
    next += align_up_usize(bsd_mpc.bytes, align) as u64;
    let mpr = AvcGpuResourceRange {
        gpu_addr: next,
        bytes: plan.resources.rowstore.mpr,
    };
    next += align_up_usize(mpr.bytes, align) as u64;
    let dmv_stride = align_up_usize(plan.resources.dmv_write_buffer_bytes, align);
    let dmv_region = next;
    let dmv_write = AvcGpuResourceRange {
        gpu_addr: dmv_region.saturating_add(current_slot.saturating_mul(dmv_stride) as u64),
        bytes: plan.resources.dmv_write_buffer_bytes,
    };
    let dmv_reference = AvcGpuResourceRange {
        gpu_addr: dmv_region,
        bytes: plan.resources.dmv_reference_buffer_bytes,
    };
    let required_end =
        dmv_region.saturating_add(dmv_slot_count.min(16).saturating_mul(dmv_stride) as u64);
    let (dmv_write, dmv_reference) = if required_end <= scratch_end {
        (dmv_write, dmv_reference)
    } else {
        let invalid = AvcGpuResourceRange {
            gpu_addr: scratch_gpu_addr,
            bytes: 0,
        };
        (invalid, invalid)
    };

    crate::intel::xelp_media_avc_decode_recipe::AvcPacketResourceBindings {
        dest_surface: AvcGpuResourceRange {
            gpu_addr: dest_gpu_addr,
            bytes: dest_bytes,
        },
        missing_reference_surface: AvcGpuResourceRange {
            gpu_addr: missing_reference_gpu_addr,
            bytes: missing_reference_bytes,
        },
        reference_surfaces,
        bitstream: AvcGpuResourceRange {
            gpu_addr: bitstream_gpu_addr,
            bytes: bitstream_bytes,
        },
        intra_rowstore: intra,
        deblocking_filter_rowstore: deblocking_filter,
        bsd_mpc_rowstore: bsd_mpc,
        mpr_rowstore: mpr,
        dmv_write_buffer: dmv_write,
        dmv_reference_buffer: dmv_reference,
    }
}

async fn process_h264_job(job: HwPicJob) -> HwPicOutput {
    use crate::intel::xelp_media_avc_decode_recipe::{
        AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE, AVC_CMD_OFFSET_AVC_DPB_STATE,
        AVC_CMD_OFFSET_AVC_IMG_STATE, AVC_CMD_OFFSET_AVC_PICID_STATE,
        AVC_CMD_OFFSET_AVC_QM_INTRA_4X4_STATE, AVC_CMD_OFFSET_AVC_REF_IDX_STATE,
        AVC_CMD_OFFSET_BSP_BUF_BASE_ADDR_STATE, AVC_CMD_OFFSET_IND_OBJ_BASE_ADDR_STATE,
        AVC_CMD_OFFSET_PIPE_BUF_ADDR_STATE, AVC_CMD_OFFSET_PIPE_MODE, AVC_CMD_OFFSET_SURFACE_STATE,
        MFX_AVC_DMV_DEST_BOTTOM, MFX_AVC_DMV_DEST_TOP,
        build_long_format_single_picture_command_stream, parse_annexb_single_picture_plan,
    };

    log_stage(job.id, "job-start", true, "codec=h264 stage=avc-single-picture-live", 0);

    let mut plan = match parse_annexb_single_picture_plan(job.encoded.as_slice()) {
        Ok(plan) => plan,
        Err(err) => {
            hw_pic_info!(
                "intel/hw_pic-stage: id={} stage=avc-parse accepted=0 code=-20 err={:?} bytes=0x{:X}\n",
                job.id,
                err,
                job.encoded.len()
            );
            return failed_output(&job, -20);
        }
    };

    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-parse accepted=1 milestone=long-format-i-p-b-access-unit class={:?} frame_num={} poc={}/{} refs_l0={} coded={}x{} visible={}x{} mb={}x{} bitstream=0x{:X} slices={} first_slice=0x{:X}+0x{:X} payload_bit={} first_mb_byte={} first_mb_bit={} qp_delta={} entropy={} transform8x8={}\n",
        job.id,
        plan.slice.class,
        plan.picture.frame_num,
        plan.picture.top_field_order_cnt,
        plan.picture.bottom_field_order_cnt,
        plan.slice.num_ref_idx_l0_active_minus1.saturating_add(1),
        plan.picture.coded_width(),
        plan.picture.coded_height(),
        plan.picture.visible_width(),
        plan.picture.visible_height(),
        plan.picture.pic_width_in_mbs(),
        plan.picture.pic_height_in_mbs(),
        plan.bitstream_bytes,
        plan.slice_count,
        plan.slice.slice_data_offset,
        plan.slice.slice_data_size,
        plan.slice.slice_data_bit_offset_from_payload,
        plan.slice.first_mb_byte_offset,
        plan.slice.slice_data_bit_offset,
        plan.slice.slice_qp_delta,
        plan.picture.entropy_coding_mode as u8,
        plan.picture.transform_8x8 as u8
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-resources accepted=1 surface={}x{} pitch=0x{:X} uv=0x{:X} bytes=0x{:X} rowstore intra=0x{:X} deblock=0x{:X} bsd_mpc=0x{:X} mpr=0x{:X} dmv_write=0x{:X} dmv_ref=0x{:X} refs={}\n",
        job.id,
        plan.resources.dest_surface.width,
        plan.resources.dest_surface.height,
        plan.resources.dest_surface.pitch_bytes,
        plan.resources.dest_surface.uv_offset,
        plan.resources.dest_surface.byte_len,
        plan.resources.rowstore.intra,
        plan.resources.rowstore.deblocking_filter,
        plan.resources.rowstore.bsd_mpc,
        plan.resources.rowstore.mpr,
        plan.resources.dmv_write_buffer_bytes,
        plan.resources.dmv_reference_buffer_bytes,
        plan.resources.reference_surface_count
    );

    let Some(dev) = super::claimed_device() else {
        log_stage(job.id, "device", false, "claimed_device=none", -2);
        return failed_output(&job, -2);
    };
    log_stage(job.id, "device", true, "claimed_device=ok", 0);

    let Some(decoder_session_slot) =
        super::engine::avc_decode_session_slot(job.media_session_generation)
    else {
        return failed_output(&job, -16);
    };
    let generation = job.media_session_generation.unwrap_or(0);
    if AVC_DPB_GENERATIONS[decoder_session_slot].load(Ordering::Acquire) != generation {
        // The reservation cannot be recycled until decode and RCS have drained.
        if AVC_PRESENTATION_HOLDS[decoder_session_slot].load(Ordering::Acquire) != 0 {
            return failed_output(&job, -16);
        }
        AVC_DPB[decoder_session_slot].lock().reset();
        AVC_DPB_GENERATIONS[decoder_session_slot].store(generation, Ordering::Release);
    }
    let (engine, windows) = super::xelp_media2_ngin_hw_pic::default_decode_engine_and_window();
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=route accepted=1 codec=h264 engine={} bitstream_gpu=0x{:X} output_gpu=0x{:X} result_gpu=0x{:X}\n",
        job.id,
        engine.name,
        windows.bitstream_gpu_addr,
        windows.output_surface_gpu_addr,
        windows.result_gpu_addr
    );

    let Some(backing) =
        super::engine::ensure_avc_session_backing(dev, windows, decoder_session_slot)
    else {
        log_stage(job.id, "backing", false, "alloc-or-map-failed", -5);
        return failed_output(&job, -5);
    };
    if job.encoded.len() > backing.bitstream_bytes {
        log_stage(job.id, "input", false, "encoded-larger-than-bitstream", -12);
        return failed_output(&job, -12);
    }
    if plan.resources.dest_surface.byte_len > backing.output_surface_bytes {
        log_stage(job.id, "surface", false, "planned-surface-larger-than-backing", -22);
        return failed_output(&job, -22);
    }
    let Some(dpb_layout) = avc_dpb_probe_layout(
        windows.output_surface_gpu_addr,
        backing.output_surface_bytes,
        plan.resources.dest_surface.byte_len,
    ) else {
        hw_pic_info!(
            "intel/hw_pic-stage: id={} stage=avc-dpb-layout accepted=0 code=-28 surface_bytes=0x{:X} capacity=0x{:X}\n",
            job.id,
            plan.resources.dest_surface.byte_len,
            backing.output_surface_bytes
        );
        return failed_output(&job, -28);
    };
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-dpb-layout accepted=1 current_slot={} ref_slots={} total_slots={} slot_bytes=0x{:X} capacity=0x{:X} current_gpu=0x{:X} first_ref_gpu=0x{:X} policy=current-plus-eight-short-refs-with-presentation-holds\n",
        job.id,
        dpb_layout.current_slot,
        dpb_layout.reference_slots,
        dpb_layout.slot_count,
        dpb_layout.slot_bytes,
        dpb_layout.capacity_bytes,
        dpb_layout.current_gpu_addr,
        dpb_layout.first_reference_gpu_addr
    );
    let (current_slot, references, reference_surfaces, live_refs) =
        match avc_prepare_reference_state(
            decoder_session_slot,
            &mut plan,
            dpb_layout,
            windows.output_surface_gpu_addr,
            windows.avc_scratch_gpu_addr,
        ) {
            Ok(prepared) => prepared,
            Err(code) => {
                hw_pic_info!(
                    "intel/hw_pic-stage: id={} stage=avc-dpb-prepare accepted=0 code={} class={:?} frame_num={} poc={}/{} active_l0={} active_l1={} live_refs={}\n",
                    job.id,
                    code,
                    plan.slice.class,
                    plan.picture.frame_num,
                    plan.picture.top_field_order_cnt,
                    plan.picture.bottom_field_order_cnt,
                    plan.slice.num_ref_idx_l0_active_minus1.saturating_add(1),
                    plan.slice.num_ref_idx_l1_active_minus1.saturating_add(1),
                    AVC_DPB[decoder_session_slot].lock().live_count()
                );
                return failed_output(&job, code);
            }
        };
    let output_slot_offset = current_slot.saturating_mul(dpb_layout.slot_bytes);
    let output_gpu_addr = windows
        .output_surface_gpu_addr
        .saturating_add(output_slot_offset as u64);
    let output_phys_addr = backing
        .output_surface_phys
        .saturating_add(output_slot_offset as u64);
    let output_virt_addr = unsafe { backing.output_surface_virt.add(output_slot_offset) };
    let missing_ref_offset = output_slot_offset;
    let missing_ref_required =
        missing_ref_offset.saturating_add(plan.resources.dest_surface.byte_len);
    if missing_ref_required > backing.output_surface_bytes {
        hw_pic_info!(
            "intel/hw_pic-stage: id={} stage=avc-dummy-ref accepted=0 code=-27 offset=0x{:X} bytes=0x{:X} capacity=0x{:X}\n",
            job.id,
            missing_ref_offset,
            plan.resources.dest_surface.byte_len,
            backing.output_surface_bytes
        );
        return failed_output(&job, -27);
    }
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-dpb-prepare accepted=1 class={:?} frame_num={} poc={}/{} current_slot={} output_offset=0x{:X} output_gpu=0x{:X} live_refs={} active_l0={} l0=[{}, {}, {}] active_l1={} l1=[{}, {}, {}] ref_frames={}\n",
        job.id,
        plan.slice.class,
        plan.picture.frame_num,
        plan.picture.top_field_order_cnt,
        plan.picture.bottom_field_order_cnt,
        current_slot,
        output_slot_offset,
        output_gpu_addr,
        live_refs,
        references.l0_count,
        references.l0[0],
        references.l0[1],
        references.l0[2],
        references.l1_count,
        references.l1[0],
        references.l1[1],
        references.l1[2],
        plan.resources.reference_surface_count
    );
    let avc_scratch_required = align_up_usize(
        plan.resources.rowstore.intra,
        crate::intel::xelp_media_avc_decode_recipe::MFX_GENERAL_STATE_ALIGNMENT as usize,
    )
    .saturating_add(align_up_usize(
        plan.resources.rowstore.deblocking_filter,
        crate::intel::xelp_media_avc_decode_recipe::MFX_GENERAL_STATE_ALIGNMENT as usize,
    ))
    .saturating_add(align_up_usize(
        plan.resources.rowstore.bsd_mpc,
        crate::intel::xelp_media_avc_decode_recipe::MFX_GENERAL_STATE_ALIGNMENT as usize,
    ))
    .saturating_add(align_up_usize(
        plan.resources.rowstore.mpr,
        crate::intel::xelp_media_avc_decode_recipe::MFX_GENERAL_STATE_ALIGNMENT as usize,
    ))
    .saturating_add(
        align_up_usize(
            plan.resources.dmv_write_buffer_bytes,
            crate::intel::xelp_media_avc_decode_recipe::MFX_GENERAL_STATE_ALIGNMENT as usize,
        )
        .saturating_mul(dpb_layout.slot_count.min(16)),
    );
    if avc_scratch_required > backing.avc_scratch_bytes {
        hw_pic_info!(
            "intel/hw_pic-stage: id={} stage=avc-scratch accepted=0 code=-23 required=0x{:X} capacity=0x{:X}\n",
            job.id,
            avc_scratch_required,
            backing.avc_scratch_bytes
        );
        return failed_output(&job, -23);
    }
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-scratch accepted=1 gpu=0x{:X} phys=0x{:X} virt=0x{:X} required=0x{:X} capacity=0x{:X}\n",
        job.id,
        windows.avc_scratch_gpu_addr,
        backing.avc_scratch_phys,
        backing.avc_scratch_virt as usize,
        avc_scratch_required,
        backing.avc_scratch_bytes
    );

    let Some(proof) = super::xelp_media2_ngin_hw_pic::stream_encoded_to_bitstream(
        dev,
        engine,
        windows,
        backing,
        job.encoded.as_slice(),
    ) else {
        log_stage(job.id, "stream", false, "copy-to-bitstream-failed", -6);
        return failed_output(&job, -6);
    };
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=stream accepted=1 codec=h264 engine={} bytes=0x{:X}/0x{:X} sig=0x{:08X} bitstream_gpu=0x{:X} fw_engine_awake={} fw_global_ack=0x{:08X}\n",
        job.id,
        proof.engine_name,
        proof.bytes_written,
        proof.capacity,
        proof.signature,
        proof.bitstream_gpu_addr,
        proof.forcewake_engine_awake as u8,
        proof.forcewake_global_ack
    );

    let bindings = avc_scratch_bindings(
        plan,
        current_slot,
        dpb_layout.slot_count,
        output_gpu_addr,
        plan.resources.dest_surface.byte_len,
        output_gpu_addr,
        plan.resources.dest_surface.byte_len,
        reference_surfaces,
        windows.bitstream_gpu_addr,
        backing.bitstream_bytes,
        windows.avc_scratch_gpu_addr,
        backing.avc_scratch_bytes,
    );
    let stream = match build_long_format_single_picture_command_stream(plan, bindings, references) {
        Ok(stream) => stream,
        Err(err) => {
            hw_pic_info!(
                "intel/hw_pic-stage: id={} stage=avc-command-stream accepted=0 code=-21 err={:?}\n",
                job.id,
                err
            );
            return failed_output(&job, -21);
        }
    };
    let command_dword = |offset: usize| stream.dwords.get(offset).copied().unwrap_or(0);
    let command_addr = |offset: usize| {
        u64::from(command_dword(offset)) | (u64::from(command_dword(offset + 1)) << 32)
    };
    let slice_state_offset = stream.slice_state_offset;
    let bsd_object_offset = slice_state_offset
        + crate::intel::xelp_media_avc_decode_recipe::MFX_AVC_SLICE_STATE_DWORD_COUNT;

    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-command-stream accepted=1 submit_ready=1 commands={} dwords={} headers pipe=0x{:08X} surface=0x{:08X} pipebuf=0x{:08X} indobj=0x{:08X} bsp=0x{:08X} dpb=0x{:08X} picid=0x{:08X} img=0x{:08X} qm0=0x{:08X} direct=0x{:08X} refidx=0x{:08X} slice=0x{:08X} bsd=0x{:08X}\n",
        job.id,
        stream.command_count,
        stream.dwords.len(),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_PIPE_MODE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_SURFACE_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_PIPE_BUF_ADDR_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_IND_OBJ_BASE_ADDR_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_BSP_BUF_BASE_ADDR_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_DPB_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_PICID_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_IMG_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_QM_INTRA_4X4_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_REF_IDX_STATE)
            .copied()
            .unwrap_or(0),
        stream.dwords.get(slice_state_offset).copied().unwrap_or(0),
        stream.dwords.get(bsd_object_offset).copied().unwrap_or(0)
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-bitstream-state accepted=1 pipe_pre=0x{:X}/0x{:08X} pipe_post=0x{:X}/0x{:08X} ind_base=0x{:X} ind_attr=0x{:08X} ind_upper=0x{:X} bsd_len=0x{:X} bsd_start=0x{:X} bsd_dw3=0x{:08X} bsd_dw4=0x{:08X} bsd_dw5=0x{:08X} surface_dw2=0x{:08X} surface_dw3=0x{:08X} surface_y=0x{:08X} surface_uv=0x{:08X}\n",
        job.id,
        command_addr(AVC_CMD_OFFSET_PIPE_BUF_ADDR_STATE + 1),
        command_dword(AVC_CMD_OFFSET_PIPE_BUF_ADDR_STATE + 3),
        command_addr(AVC_CMD_OFFSET_PIPE_BUF_ADDR_STATE + 4),
        command_dword(AVC_CMD_OFFSET_PIPE_BUF_ADDR_STATE + 6),
        command_addr(AVC_CMD_OFFSET_IND_OBJ_BASE_ADDR_STATE + 1),
        command_dword(AVC_CMD_OFFSET_IND_OBJ_BASE_ADDR_STATE + 3),
        command_addr(AVC_CMD_OFFSET_IND_OBJ_BASE_ADDR_STATE + 4),
        command_dword(bsd_object_offset + 1),
        command_dword(bsd_object_offset + 2),
        command_dword(bsd_object_offset + 3),
        command_dword(bsd_object_offset + 4),
        command_dword(bsd_object_offset + 5),
        command_dword(AVC_CMD_OFFSET_SURFACE_STATE + 2),
        command_dword(AVC_CMD_OFFSET_SURFACE_STATE + 3),
        command_dword(AVC_CMD_OFFSET_SURFACE_STATE + 4),
        command_dword(AVC_CMD_OFFSET_SURFACE_STATE + 5)
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-dpb-state accepted=1 dw1=0x{:08X} used=0x{:08X} order0=0x{:08X} order1=0x{:08X} order2=0x{:08X} order3=0x{:08X}\n",
        job.id,
        command_dword(AVC_CMD_OFFSET_AVC_DPB_STATE + 1),
        command_dword(AVC_CMD_OFFSET_AVC_DPB_STATE + 2),
        command_dword(AVC_CMD_OFFSET_AVC_DPB_STATE + 3),
        command_dword(AVC_CMD_OFFSET_AVC_DPB_STATE + 4),
        command_dword(AVC_CMD_OFFSET_AVC_DPB_STATE + 5),
        command_dword(AVC_CMD_OFFSET_AVC_DPB_STATE + 6)
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-profile accepted=1 name=green-rollback clear_y={} clear_uv={} surface=tileys64-dw3-0x48003ff9 pipe=both ind=full-bitstream-window probe=tile64+ytile+linear\n",
        job.id,
        super::xelp_media2_ngin::MEDIA_AVC_ROLLBACK_CLEAR_LUMA,
        super::xelp_media2_ngin::MEDIA_AVC_ROLLBACK_CLEAR_CHROMA
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-bindings accepted=1 synthetic_rowstore=0 nv12_clear_y={} nv12_clear_uv={} dest=0x{:X}/0x{:X} missing_ref=0x{:X}/0x{:X} missing_ref_offset=0x{:X} bitstream=0x{:X}/0x{:X} intra=0x{:X}/0x{:X} deblock=0x{:X}/0x{:X} bsd_mpc=0x{:X}/0x{:X} mpr=0x{:X}/0x{:X} dmv_write=0x{:X}/0x{:X} dmv_ref=0x{:X}/0x{:X}\n",
        job.id,
        super::xelp_media2_ngin::MEDIA_AVC_ROLLBACK_CLEAR_LUMA,
        super::xelp_media2_ngin::MEDIA_AVC_ROLLBACK_CLEAR_CHROMA,
        bindings.dest_surface.gpu_addr,
        bindings.dest_surface.bytes,
        bindings.missing_reference_surface.gpu_addr,
        bindings.missing_reference_surface.bytes,
        missing_ref_offset,
        bindings.bitstream.gpu_addr,
        bindings.bitstream.bytes,
        bindings.intra_rowstore.gpu_addr,
        bindings.intra_rowstore.bytes,
        bindings.deblocking_filter_rowstore.gpu_addr,
        bindings.deblocking_filter_rowstore.bytes,
        bindings.bsd_mpc_rowstore.gpu_addr,
        bindings.bsd_mpc_rowstore.bytes,
        bindings.mpr_rowstore.gpu_addr,
        bindings.mpr_rowstore.bytes,
        bindings.dmv_write_buffer.gpu_addr,
        bindings.dmv_write_buffer.bytes,
        bindings.dmv_reference_buffer.gpu_addr,
        bindings.dmv_reference_buffer.bytes
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-ref-state accepted=1 picid_dw1=0x{:08X} picid_list0=0x{:08X} pipe_ref0=0x{:X} pipe_ref15=0x{:X} direct_ref0=0x{:X} direct_ref15=0x{:X} direct_attr=0x{:08X} direct_write=0x{:X} direct_write_attr=0x{:08X} poc_top={} poc_bottom={} refidx_dw1=0x{:08X} refidx_entry0=0x{:08X}\n",
        job.id,
        command_dword(AVC_CMD_OFFSET_AVC_PICID_STATE + 1),
        command_dword(AVC_CMD_OFFSET_AVC_PICID_STATE + 2),
        command_addr(AVC_CMD_OFFSET_PIPE_BUF_ADDR_STATE + 19),
        command_addr(AVC_CMD_OFFSET_PIPE_BUF_ADDR_STATE + 49),
        command_addr(AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE + 1),
        command_addr(AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE + 31),
        command_dword(AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE + 33),
        command_addr(AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE + 34),
        command_dword(AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE + 36),
        command_dword(AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE + 37 + MFX_AVC_DMV_DEST_TOP),
        command_dword(AVC_CMD_OFFSET_AVC_DIRECTMODE_STATE + 37 + MFX_AVC_DMV_DEST_BOTTOM),
        command_dword(AVC_CMD_OFFSET_AVC_REF_IDX_STATE + 1),
        command_dword(AVC_CMD_OFFSET_AVC_REF_IDX_STATE + 2)
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=avc-img-state accepted=1 dw3=0x{:08X} dw4=0x{:08X} dw13=0x{:08X} dw14=0x{:08X} dw15=0x{:08X} active_l0={} active_l1={} ref_frames={}\n",
        job.id,
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_IMG_STATE + 3)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_IMG_STATE + 4)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_IMG_STATE + 13)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_IMG_STATE + 14)
            .copied()
            .unwrap_or(0),
        stream
            .dwords
            .get(AVC_CMD_OFFSET_AVC_IMG_STATE + 15)
            .copied()
            .unwrap_or(0),
        plan.picture.num_ref_idx_l0_active_minus1.saturating_add(1),
        plan.picture.num_ref_idx_l1_active_minus1.saturating_add(1),
        plan.resources.reference_surface_count
    );

    log_stage(job.id, "submit", true, "enter-media-avc-single-picture-batch", 0);
    let Some(avc) = super::xelp_media2_ngin_hw_pic::submit_avc_single_idr_batch(
        dev,
        engine,
        windows,
        backing,
        stream.dwords.as_slice(),
        proof.bytes_written,
        plan.picture.coded_width(),
        plan.picture.coded_height(),
        plan.resources.dest_surface.pitch_bytes,
        plan.resources.dest_surface.byte_len,
        output_slot_offset,
        missing_ref_offset,
        job.id,
        job.media_session_generation,
        #[cfg(feature = "trueos_avc_sfc_probe")]
        super::sfc_shadow::Picture::for_avc(&plan),
    )
    .await
    else {
        log_stage(job.id, "submit", false, "media-avc-single-picture-batch-failed", -24);
        return failed_output(&job, -24);
    };

    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=submit accepted=1 codec=h264 engine={} submission_owner={} direct_execlist_submit={} guc_serial={} guc_context_destroyed={} retired={} detail={} polls={} mode_transition={} engine_reset={} reset_us={} zero_clear_us={} zero_us={} scratch_zero_us={} output_clear_us={} missing_clear_us={} scratch_flush_us={} build_ctx_us={} poll_us={} post_us={} coded={}x{} pitch=0x{:X} surface_bytes=0x{:X} command_dwords={} batch_bytes=0x{:X} ring_bytes=0x{:X}\n",
        job.id,
        avc.engine_name,
        avc.submission_owner,
        avc.direct_execlist_submit as u8,
        avc.guc_serial,
        avc.guc_context_destroyed as u8,
        avc.retired as u8,
        avc.output_surface_detail as u8,
        avc.poll_iters,
        avc.mode_transition as u8,
        avc.engine_reset as u8,
        avc.reset_us,
        avc.zero_clear_us,
        avc.zero_us,
        avc.scratch_zero_us,
        avc.output_clear_us,
        avc.missing_clear_us,
        avc.scratch_flush_us,
        avc.build_ctx_us,
        avc.poll_us,
        avc.post_us,
        avc.coded_width,
        avc.coded_height,
        avc.output_surface_pitch,
        avc.output_surface_bytes,
        avc.command_dwords,
        avc.batch_tail_bytes,
        avc.ring_tail_bytes
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=markers accepted={} kickoff=0x{:08X}/0x{:08X} presubmit=0x{:08X}/0x{:08X} postsubmit=0x{:08X}/0x{:08X} complete=0x{:08X}/0x{:08X}\n",
        job.id,
        avc.retired as u8,
        avc.kickoff_value,
        avc.kickoff_marker,
        avc.presubmit_value,
        avc.presubmit_marker,
        avc.postsubmit_value,
        avc.postsubmit_marker,
        avc.complete_value,
        avc.complete_marker
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=engine-regs accepted=1 el=0x{:08X}:0x{:08X} head=0x{:08X} tail=0x{:08X} acthd=0x{:08X}:0x{:08X} acthd_region={} acthd_off=0x{:X} acthd_dword=0x{:08X} bbaddr=0x{:08X}:0x{:08X} ipeir=0x{:08X} ipehr=0x{:08X} fault=0x{:08X}/0x{:08X} stage_flags=0x{:08X} sig=0x{:08X} nonzero={}\n",
        job.id,
        avc.execlist_status_lo,
        avc.execlist_status_hi,
        avc.ring_head,
        avc.ring_tail,
        avc.ring_acthd_hi,
        avc.ring_acthd,
        avc.acthd_region,
        avc.acthd_offset_bytes,
        avc.acthd_dword,
        avc.bbaddr_hi,
        avc.bbaddr_lo,
        avc.ipeir,
        avc.ipehr,
        avc.fault_gen8,
        avc.fault_gen12,
        avc.stage_flags_value,
        avc.output_surface_signature,
        avc.output_surface_nonzero_samples
    );
    hw_pic_info!(
        "intel/hw_pic: avc-submit id={} engine={} retired={} detail={} batch_gpu=0x{:X} result_gpu=0x{:X} bitstream_gpu=0x{:X} output_gpu=0x{:X} scratch_gpu=0x{:X} bytes=0x{:X} coded={}x{} pitch=0x{:X} surface_bytes=0x{:X} command_dwords={} batch_bytes=0x{:X} ring_bytes=0x{:X} kickoff=0x{:08X}/0x{:08X} presubmit=0x{:08X}/0x{:08X} postsubmit=0x{:08X}/0x{:08X} complete=0x{:08X}/0x{:08X} el=0x{:08X}:0x{:08X} start=0x{:08X} ctl=0x{:08X} hws=0x{:08X} head=0x{:08X} tail=0x{:08X} acthd=0x{:08X}:0x{:08X} acthd_region={} acthd_off=0x{:X} acthd_dword=0x{:08X} bbaddr64=0x{:016X} dma_fadd64=0x{:016X} bbstate=0x{:08X} esr=0x{:08X} instps=0x{:08X} psmi_ctl=0x{:08X} nopid=0x{:08X} ipeir=0x{:08X} ipehr=0x{:08X} fault8=0x{:08X} fault12=0x{:08X} fault8_tlb=0x{:08X}/0x{:08X} fault12_tlb=0x{:08X}/0x{:08X} bitstream_dword0=0x{:08X} sig=0x{:08X} nonzero={}\n",
        job.id,
        avc.engine_name,
        avc.retired as u8,
        avc.output_surface_detail as u8,
        avc.batch_gpu_addr,
        avc.result_gpu_addr,
        avc.bitstream_gpu_addr,
        avc.output_surface_gpu_addr,
        avc.avc_scratch_gpu_addr,
        avc.bitstream_bytes,
        avc.coded_width,
        avc.coded_height,
        avc.output_surface_pitch,
        avc.output_surface_bytes,
        avc.command_dwords,
        avc.batch_tail_bytes,
        avc.ring_tail_bytes,
        avc.kickoff_value,
        avc.kickoff_marker,
        avc.presubmit_value,
        avc.presubmit_marker,
        avc.postsubmit_value,
        avc.postsubmit_marker,
        avc.complete_value,
        avc.complete_marker,
        avc.execlist_status_lo,
        avc.execlist_status_hi,
        avc.ring_start,
        avc.ring_ctl,
        avc.ring_hws_pga,
        avc.ring_head,
        avc.ring_tail,
        avc.ring_acthd_hi,
        avc.ring_acthd,
        avc.acthd_region,
        avc.acthd_offset_bytes,
        avc.acthd_dword,
        ((avc.bbaddr_hi as u64) << 32) | avc.bbaddr_lo as u64,
        ((avc.dma_fadd_hi as u64) << 32) | avc.dma_fadd_lo as u64,
        avc.bbstate,
        avc.esr,
        avc.instps,
        avc.psmi_ctl,
        avc.nopid,
        avc.ipeir,
        avc.ipehr,
        avc.fault_gen8,
        avc.fault_gen12,
        avc.fault_tlb_data0_gen8,
        avc.fault_tlb_data1_gen8,
        avc.fault_tlb_data0_gen12,
        avc.fault_tlb_data1_gen12,
        avc.bitstream_dword0,
        avc.output_surface_signature,
        avc.output_surface_nonzero_samples
    );

    let decode_error = avc.decode_health.known_bad();
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=decode-health captured={} error_status=0x{:08X} error_mask=0xFBFF mb_count=0x{:08X} concealed_mbs={} known_bad={}\n",
        job.id,
        avc.decode_health.captured as u8,
        avc.decode_health.error_status,
        avc.decode_health.macroblock_count,
        avc.decode_health.concealed_macroblocks(),
        decode_error as u8,
    );
    if decode_error {
        // A retired batch may still contain a VLD error or concealed picture.
        // If it was a reference, discard the old DPB too: selecting an older
        // picture in place of the missing reference silently corrupts followers.
        if plan.picture.reference_pic {
            AVC_DPB[decoder_session_slot].lock().reset();
        }
        crate::log_error!(target: "intel-media";
            "intel/hw_pic: decode-error id={} engine={} class={:?} frame_num={} session_slot={} surface_slot={} mfd_error=0x{:08X} concealed_mbs={} action=reject-picture reset_dpb={}\n",
            job.id,
            avc.engine_name,
            plan.slice.class,
            plan.picture.frame_num,
            decoder_session_slot,
            current_slot,
            avc.decode_health.error_status,
            avc.decode_health.concealed_macroblocks(),
            plan.picture.reference_pic as u8,
        );
    }
    let output_status = if decode_error {
        HwPicStatus::Failed
    } else if avc.retired && avc.output_surface_detail {
        HwPicStatus::Ready
    } else if avc.retired {
        HwPicStatus::Streamed
    } else {
        HwPicStatus::Failed
    };
    let output_presentable = avc.retired && !decode_error;
    let output_error = if decode_error {
        -37
    } else if avc.retired {
        if avc.output_surface_detail { 0 } else { -26 }
    } else {
        -25
    };
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=classify accepted={} retired={} detail={} status={:?} err={}\n",
        job.id,
        output_presentable as u8,
        avc.retired as u8,
        avc.output_surface_detail as u8,
        output_status,
        output_error
    );
    if output_status == HwPicStatus::Ready {
        avc_commit_decoded_reference(decoder_session_slot, plan, current_slot);
        hw_pic_info!(
            "intel/hw_pic-stage: id={} stage=avc-dpb-commit accepted=1 class={:?} frame_num={} poc={}/{} slot={} retained_refs={}\n",
            job.id,
            plan.slice.class,
            plan.picture.frame_num,
            plan.picture.top_field_order_cnt,
            plan.picture.bottom_field_order_cnt,
            current_slot,
            AVC_DPB[decoder_session_slot].lock().live_count()
        );
    } else {
        hw_pic_info!(
            "intel/hw_pic-stage: id={} stage=avc-dpb-commit accepted=0 class={:?} frame_num={} slot={} reason=decode-not-ready status={:?}\n",
            job.id,
            plan.slice.class,
            plan.picture.frame_num,
            current_slot,
            output_status
        );
    }

    HwPicOutput {
        id: job.id,
        codec: job.codec,
        status: output_status,
        format: HwPicPixelFormat::Nv12,
        video_full_range: plan.picture.video_full_range,
        matrix_coefficients: plan.picture.matrix_coefficients,
        width: if avc.retired { avc.coded_width } else { 0 },
        height: if avc.retired { avc.coded_height } else { 0 },
        visible_width: if avc.retired {
            plan.picture.visible_width()
        } else {
            0
        },
        visible_height: if avc.retired {
            plan.picture.visible_height()
        } else {
            0
        },
        pitch_bytes: if avc.retired {
            avc.output_surface_pitch
        } else {
            0
        },
        uv_offset: if avc.retired {
            plan.resources.dest_surface.uv_offset
        } else {
            0
        },
        byte_len: if avc.retired {
            avc.output_surface_bytes
        } else {
            job.encoded.len()
        },
        gpu_addr: output_gpu_addr,
        phys_addr: output_phys_addr,
        virt_addr: output_virt_addr as usize,
        surface_slot: current_slot as u8,
        decoder_session_slot,
        error_code: output_error,
        timing: HwPicTiming {
            backend_mode_transition: avc.mode_transition,
            backend_engine_reset: avc.engine_reset,
            backend_reset_us: avc.reset_us,
            backend_zero_clear_us: avc.zero_clear_us,
            backend_zero_us: avc.zero_us,
            backend_scratch_zero_us: avc.scratch_zero_us,
            backend_output_clear_us: avc.output_clear_us,
            backend_missing_clear_us: avc.missing_clear_us,
            backend_scratch_flush_us: avc.scratch_flush_us,
            backend_build_ctx_us: avc.build_ctx_us,
            backend_poll_us: avc.poll_us,
            backend_post_us: avc.post_us,
            backend_poll_iters: avc.poll_iters,
            ..HwPicTiming::default()
        },
    }
}

fn failed_jpeg_job(job: &HwPicJob, code: i32) -> (HwPicOutput, Result<HwJpegImage, i32>) {
    (failed_output(job, code), Err(code))
}

fn process_jpeg_job(job: HwPicJob) -> (HwPicOutput, Result<HwJpegImage, i32>) {
    log_stage(job.id, "job-start", true, "codec=jpeg", 0);
    let Some(dev) = super::claimed_device() else {
        log_stage(job.id, "device", false, "claimed_device=none", -2);
        return failed_jpeg_job(&job, -2);
    };
    log_stage(job.id, "device", true, "claimed_device=ok", 0);

    let (engine, windows) = super::xelp_media2_ngin_hw_pic::default_decode_engine_and_window();
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=route accepted=1 engine={} ring_gpu=0x{:X} ctx_gpu=0x{:X} batch_gpu=0x{:X} bitstream_gpu=0x{:X} output_gpu=0x{:X} result_gpu=0x{:X}\n",
        job.id,
        engine.name,
        windows.ring_gpu_addr,
        windows.context_gpu_addr,
        windows.batch_gpu_addr,
        windows.bitstream_gpu_addr,
        windows.output_surface_gpu_addr,
        windows.result_gpu_addr
    );

    let Some(backing) = super::xelp_media2_ngin_hw_pic::ensure_decode_backing(dev, windows) else {
        log_stage(job.id, "backing", false, "alloc-or-map-failed", -5);
        return failed_jpeg_job(&job, -5);
    };
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=backing accepted=1 ring=0x{:X}/0x{:X} ctx=0x{:X}/0x{:X} batch=0x{:X}/0x{:X} bitstream=0x{:X}/0x{:X} output=0x{:X}/0x{:X} result=0x{:X}/0x{:X}\n",
        job.id,
        backing.ring_phys,
        backing.ring_bytes,
        backing.context_phys,
        backing.context_bytes,
        backing.batch_phys,
        backing.batch_bytes,
        backing.bitstream_phys,
        backing.bitstream_bytes,
        backing.output_surface_phys,
        backing.output_surface_bytes,
        backing.result_phys,
        backing.result_bytes
    );

    if job.encoded.len() > backing.bitstream_bytes {
        log_stage(job.id, "input", false, "encoded-larger-than-bitstream", -12);
        return failed_jpeg_job(&job, -12);
    }
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=input accepted=1 encoded=0x{:X} bitstream_capacity=0x{:X}\n",
        job.id,
        job.encoded.len(),
        backing.bitstream_bytes
    );

    let Some(proof) = super::xelp_media2_ngin_hw_pic::stream_encoded_to_bitstream(
        dev,
        engine,
        windows,
        backing,
        job.encoded.as_slice(),
    ) else {
        log_stage(job.id, "stream", false, "copy-to-bitstream-failed", -6);
        return failed_jpeg_job(&job, -6);
    };

    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=stream accepted=1 engine={} bytes=0x{:X} capacity=0x{:X} sig=0x{:08X} bitstream_gpu=0x{:X}\n",
        job.id,
        proof.engine_name,
        proof.bytes_written,
        proof.capacity,
        proof.signature,
        proof.bitstream_gpu_addr
    );
    hw_pic_info!(
        "intel/hw_pic: jpeg encoded-stream id={} engine={} bytes=0x{:X}/0x{:X} bitstream_gpu=0x{:X} bitstream_phys=0x{:X} bitstream_virt=0x{:X} sig=0x{:08X} fw_engine_ack_reg=0x{:X} fw_engine_ack=0x{:08X} fw_engine_awake={} fw_global_ack=0x{:08X} fw_awake={}\n",
        job.id,
        proof.engine_name,
        proof.bytes_written,
        proof.capacity,
        proof.bitstream_gpu_addr,
        proof.bitstream_phys,
        proof.bitstream_virt,
        proof.signature,
        proof.forcewake_engine_ack_reg,
        proof.forcewake_engine_ack,
        proof.forcewake_engine_awake,
        proof.forcewake_global_ack,
        proof.forcewake_awake_count
    );

    log_stage(job.id, "submit", true, "enter-media-jpeg-decode-batch", 0);
    let Some(smoke) = super::xelp_media2_ngin_hw_pic::submit_jpeg_decode_batch(
        dev,
        engine,
        windows,
        backing,
        proof.bytes_written,
        job.id,
    ) else {
        log_stage(job.id, "submit", false, "media-jpeg-decode-batch-failed", -7);
        return failed_jpeg_job(&job, -7);
    };

    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=submit accepted=1 engine={} retired={} polls={} coded={}x{} pitch=0x{:X} surface_bytes=0x{:X} batch_bytes=0x{:X} ring_bytes=0x{:X}\n",
        job.id,
        smoke.engine_name,
        smoke.retired as u8,
        smoke.poll_iters,
        smoke.coded_width,
        smoke.coded_height,
        smoke.output_surface_pitch,
        smoke.output_surface_bytes,
        smoke.batch_tail_bytes,
        smoke.ring_tail_bytes
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=jpeg-state accepted=1 input={} layout={} output={} components={} interleaved={} dri={} mcu_count={} scan=0x{:X}+0x{:X} bsd_dw4=0x{:08X} pipe_mode=0x{:08X} surface_dw=0x{:08X}/0x{:08X}/0x{:08X}/0x{:08X} pic_dw=0x{:08X}/0x{:08X} stage_flags=0x{:08X}\n",
        job.id,
        smoke.jpeg_input_format,
        crate::graphics::jpeg_layout::JpegSampling::from_mfx_input_format(smoke.jpeg_input_format)
            .as_str(),
        smoke.jpeg_output_format,
        smoke.jpeg_scan_component_count,
        smoke.jpeg_interleaved as u8,
        smoke.jpeg_restart_interval,
        smoke.jpeg_mcu_count,
        smoke.jpeg_scan_data_offset,
        smoke.jpeg_scan_data_length,
        smoke.jpeg_bsd_dw4,
        smoke.pipe_mode_dw1,
        smoke.surface_dw2,
        smoke.surface_dw3,
        smoke.surface_dw4,
        smoke.surface_dw5,
        smoke.jpeg_pic_dw1,
        smoke.jpeg_pic_dw2,
        smoke.stage_flags_value
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=markers accepted={} kickoff=0x{:08X}/0x{:08X} presubmit=0x{:08X}/0x{:08X} postsubmit=0x{:08X}/0x{:08X} complete=0x{:08X}/0x{:08X}\n",
        job.id,
        smoke.retired as u8,
        smoke.kickoff_value,
        smoke.kickoff_marker,
        smoke.presubmit_value,
        smoke.presubmit_marker,
        smoke.postsubmit_value,
        smoke.postsubmit_marker,
        smoke.complete_value,
        smoke.complete_marker
    );
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=engine-regs accepted=1 el=0x{:08X}:0x{:08X} head=0x{:08X} tail=0x{:08X} acthd=0x{:08X}:0x{:08X} bbaddr=0x{:08X}:0x{:08X} ipeir=0x{:08X} ipehr=0x{:08X} fault=0x{:08X}/0x{:08X}\n",
        job.id,
        smoke.execlist_status_lo,
        smoke.execlist_status_hi,
        smoke.ring_head,
        smoke.ring_tail,
        smoke.ring_acthd_hi,
        smoke.ring_acthd,
        smoke.bbaddr_hi,
        smoke.bbaddr_lo,
        smoke.ipeir,
        smoke.ipehr,
        smoke.fault_gen8,
        smoke.fault_gen12
    );
    hw_pic_info!(
        "intel/hw_pic: jpeg decode-submit id={} engine={} retired={} polls={} batch_gpu=0x{:X} result_gpu=0x{:X} bitstream_gpu=0x{:X} output_gpu=0x{:X} bytes=0x{:X} coded={}x{} jpeg_in={} jpeg_out={} scan_components={} interleaved={} dri={} mcu_count={} surface=0x{:08X}/0x{:08X} jpeg_pic=0x{:08X}/0x{:08X} batch_bytes=0x{:X} ring_bytes=0x{:X} kickoff=0x{:08X}/0x{:08X} presubmit=0x{:08X}/0x{:08X} postsubmit=0x{:08X}/0x{:08X} complete=0x{:08X}/0x{:08X} stage_flags=0x{:08X} el=0x{:08X}:0x{:08X} start=0x{:08X} ctl=0x{:08X} hws=0x{:08X} head=0x{:08X} tail=0x{:08X} acthd=0x{:08X} acthd64=0x{:016X} acthd_region={} acthd_off=0x{:X} acthd_dword=0x{:08X} bbaddr64=0x{:016X} dma_fadd64=0x{:016X} bbstate=0x{:08X} esr=0x{:08X} instps=0x{:08X} psmi_ctl=0x{:08X} nopid=0x{:08X} ipeir=0x{:08X} ipehr=0x{:08X} fault8=0x{:08X} fault12=0x{:08X} fault8_tlb=0x{:08X}/0x{:08X} fault12_tlb=0x{:08X}/0x{:08X} bitstream_dword0=0x{:08X}\n",
        job.id,
        smoke.engine_name,
        smoke.retired as u8,
        smoke.poll_iters,
        smoke.batch_gpu_addr,
        smoke.result_gpu_addr,
        smoke.bitstream_gpu_addr,
        smoke.output_surface_gpu_addr,
        smoke.bitstream_bytes,
        smoke.coded_width,
        smoke.coded_height,
        smoke.jpeg_input_format,
        smoke.jpeg_output_format,
        smoke.jpeg_scan_component_count,
        smoke.jpeg_interleaved as u8,
        smoke.jpeg_restart_interval,
        smoke.jpeg_mcu_count,
        smoke.surface_dw2,
        smoke.surface_dw3,
        smoke.jpeg_pic_dw1,
        smoke.jpeg_pic_dw2,
        smoke.batch_tail_bytes,
        smoke.ring_tail_bytes,
        smoke.kickoff_value,
        smoke.kickoff_marker,
        smoke.presubmit_value,
        smoke.presubmit_marker,
        smoke.postsubmit_value,
        smoke.postsubmit_marker,
        smoke.complete_value,
        smoke.complete_marker,
        smoke.stage_flags_value,
        smoke.execlist_status_lo,
        smoke.execlist_status_hi,
        smoke.ring_start,
        smoke.ring_ctl,
        smoke.ring_hws_pga,
        smoke.ring_head,
        smoke.ring_tail,
        smoke.ring_acthd,
        ((smoke.ring_acthd_hi as u64) << 32) | smoke.ring_acthd as u64,
        smoke.acthd_region,
        smoke.acthd_offset_bytes,
        smoke.acthd_dword,
        ((smoke.bbaddr_hi as u64) << 32) | smoke.bbaddr_lo as u64,
        ((smoke.dma_fadd_hi as u64) << 32) | smoke.dma_fadd_lo as u64,
        smoke.bbstate,
        smoke.esr,
        smoke.instps,
        smoke.psmi_ctl,
        smoke.nopid,
        smoke.ipeir,
        smoke.ipehr,
        smoke.fault_gen8,
        smoke.fault_gen12,
        smoke.fault_tlb_data0_gen8,
        smoke.fault_tlb_data1_gen8,
        smoke.fault_tlb_data0_gen12,
        smoke.fault_tlb_data1_gen12,
        smoke.bitstream_dword0,
    );

    let retired = smoke.retired;
    let output_ready = retired;
    hw_pic_info!(
        "intel/hw_pic-stage: id={} stage=classify accepted={} retired={} detail={} status={:?} err={}\n",
        job.id,
        output_ready as u8,
        retired as u8,
        smoke.output_surface_detail as u8,
        if output_ready {
            HwPicStatus::Ready
        } else {
            HwPicStatus::Failed
        },
        if output_ready { 0 } else { -13 }
    );
    let result = if output_ready {
        hw_pic_info!(
            "intel/hw_pic-stage: id={} stage=rgba-owned accepted=1 size={}x{} stride={} bytes={} source=imc3-ytile address_exposed=0\n",
            job.id,
            smoke.coded_width,
            smoke.coded_height,
            smoke.rgba_stride_bytes,
            smoke.rgba.len(),
        );
        Ok(HwJpegImage {
            width: smoke.coded_width,
            height: smoke.coded_height,
            stride_bytes: smoke.rgba_stride_bytes,
            rgba: smoke.rgba,
        })
    } else {
        Err(-13)
    };
    let output = HwPicOutput {
        id: job.id,
        codec: job.codec,
        status: if output_ready {
            HwPicStatus::Ready
        } else {
            HwPicStatus::Failed
        },
        format: if retired {
            HwPicPixelFormat::Imc3
        } else {
            HwPicPixelFormat::Unknown
        },
        width: if retired { smoke.coded_width } else { 0 },
        height: if retired { smoke.coded_height } else { 0 },
        visible_width: if retired { smoke.coded_width } else { 0 },
        visible_height: if retired { smoke.coded_height } else { 0 },
        video_full_range: true,
        matrix_coefficients: 6,
        pitch_bytes: if retired {
            smoke.output_surface_pitch
        } else {
            0
        },
        uv_offset: 0,
        byte_len: if retired {
            smoke.output_surface_bytes
        } else {
            job.encoded.len()
        },
        gpu_addr: windows.output_surface_gpu_addr,
        phys_addr: backing.output_surface_phys,
        virt_addr: backing.output_surface_virt as usize,
        surface_slot: AVC_INVALID_SURFACE_SLOT,
        decoder_session_slot: 0,
        error_code: if output_ready { 0 } else { -13 },
        timing: HwPicTiming::default(),
    };
    (output, result)
}
