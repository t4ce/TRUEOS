//! UI4 ownership wrapper for decoded video.
//!
//! The decoder remains a native media-Y-tiled NV12 producer only until one
//! SIMD16 GuC dispatch writes an exact broker-owned RGBA buffer. From that
//! completion onward the broker, compositor, and display exchange RGBA only.
//! The streaming Frame has distinct producer-write, broker-pending, and
//! display-live allocations; display ownership independently ends at SURFLIVE.
//! The older `Tile64` Rust/kernel symbol names are retained as an artifact ABI;
//! the shader uses the proven 128x32 media Y-tile byte layout.

use alloc::{collections::VecDeque, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use spin::Mutex;
use trueos_time::{Duration, Instant, Timer};

use crate::r::services::audio_playback::{self, VideoAudioOwner, VideoPcm};

use super::{
    DamageRect, FrameBuffering, FrameCadence, FrameContent, FrameHandle, FrameSpec, OutputId,
    ScanoutFormat, Ui4InputEvent, WindowCreate, WindowId, WindowOwner, WindowPlacement,
    WindowSessionCloseRequest, WindowSessionId, acquire_frame_buffer,
    begin_additional_window_session, cancel_frame_buffer, create_frame, create_window,
    destroy_frame, finish_window_session, finish_window_session_with_request, gpgpu_rgba_surface,
    publish_gpgpu_video_frame_buffer, publish_window_frame, take_owner_input_events,
};

// The decoded-video producer owns one ordinary broker window independently of
// the compositor service.
const VIDEO_OWNER: WindowOwner = WindowOwner::VIDEO_PLAYER;
const VIDEO_OUTPUT: OutputId = OutputId::from_slot(0).unwrap();
const VIDEO_PLANE_SLOT: usize = super::ALPHA_OVERLAY_PLANE_SLOT;
const VIDEO_RGBA_BUFFERING: FrameBuffering = FrameBuffering::Quad;
pub(crate) const VIDEO_RGBA_BUFFER_COUNT: usize = VIDEO_RGBA_BUFFERING.count();
/// Two ordered conversions may occupy the immutable RCS job slots at once.
/// Each request carries a decoder-surface pin until its exact RCS source read
/// retires, so IDR and non-reference output slots cannot be reused underneath
/// either conversion lane.
const VIDEO_CONVERSION_OUTSTANDING_CAP: usize = crate::intel::gpgpu::UI4_COMPOSITOR_RCS_JOB_SLOTS;
const _: () = assert!(VIDEO_RGBA_BUFFER_COUNT >= VIDEO_CONVERSION_OUTSTANDING_CAP + 2);
const VIDEO_CONVERSION_ERROR_LOG_INTERVAL_TICKS: u64 = trueos_time::TICK_HZ * 10;
const VIDEO_CONVERSION_PRESENT_ERROR: i32 = -34;
// A modest broker handoff lead; this is not a vblank prediction. Actual
// SURFLIVE observation is measured separately from the intended media time.
const VIDEO_PUBLICATION_LEAD_TICKS: u64 = trueos_time::TICK_HZ / 500;
const VIDEO_LATCH_WAIT_LIMIT_TICKS: u64 = trueos_time::TICK_HZ / 10;
const VIDEO_CONVERSION_PROBE_HISTOGRAM_BUCKET_US: u64 = 250;
const VIDEO_CONVERSION_PROBE_HISTOGRAM_BUCKETS: usize = 128;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct DecodedNv12Source {
    pub(crate) decode_sequence: u64,
    /// Decoder DPB slot pinned by the playback owner. The timed presenter
    /// releases it after RCS retirement and publication, retaining resize
    /// retry capability during the bounded RGBA-ready wait.
    pub(crate) decoder_surface_slot: u8,
    pub(crate) decoder_session_slot: usize,
    pub(crate) gpu: u64,
    pub(crate) phys: u64,
    pub(crate) virt: usize,
    pub(crate) byte_len: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) visible_width: u32,
    pub(crate) visible_height: u32,
    pub(crate) video_full_range: bool,
    pub(crate) matrix_coefficients: u8,
    pub(crate) pitch_bytes: usize,
    pub(crate) uv_offset: usize,
}

/// Bounded live-path probe for the ordered decode-to-publication architecture.
/// It submits no diagnostic GPU work and allocates nothing per frame: samples
/// are taken only at existing ownership transitions and folded into fixed
/// histograms after the request completes.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DecodedVideoConversionProbeReport {
    pub(crate) samples: usize,
    pub(crate) rcs_samples: usize,
    pub(crate) quantile_bucket_us: u64,
    pub(crate) avg_queue_wait_us: u64,
    pub(crate) max_queue_wait_us: u64,
    pub(crate) avg_end_to_end_us: u64,
    pub(crate) max_end_to_end_us: u64,
    pub(crate) p50_end_to_end_us: u64,
    pub(crate) p95_end_to_end_us: u64,
    pub(crate) p99_end_to_end_us: u64,
    pub(crate) avg_bind_layout_us: u64,
    pub(crate) max_bind_layout_us: u64,
    pub(crate) avg_rgba_acquire_us: u64,
    pub(crate) max_rgba_acquire_us: u64,
    pub(crate) avg_surface_prepare_us: u64,
    pub(crate) max_surface_prepare_us: u64,
    pub(crate) avg_rcs_queue_us: u64,
    pub(crate) max_rcs_queue_us: u64,
    pub(crate) avg_rcs_completion_us: u64,
    pub(crate) max_rcs_completion_us: u64,
    pub(crate) avg_publish_us: u64,
    pub(crate) max_publish_us: u64,
    pub(crate) avg_rcs_queue_prepare_us: u64,
    pub(crate) max_rcs_queue_prepare_us: u64,
    pub(crate) p50_rcs_queue_prepare_us: u64,
    pub(crate) p95_rcs_queue_prepare_us: u64,
    pub(crate) p99_rcs_queue_prepare_us: u64,
    pub(crate) avg_rcs_queue_total_us: u64,
    pub(crate) avg_rcs_forcewake_us: u64,
    pub(crate) avg_rcs_state_map_us: u64,
    pub(crate) avg_rcs_ppgtt_init_us: u64,
    pub(crate) avg_rcs_kernel_map_us: u64,
    pub(crate) avg_rcs_source_map_us: u64,
    pub(crate) avg_rcs_destination_map_us: u64,
    pub(crate) avg_rcs_batch_encode_us: u64,
    pub(crate) avg_rcs_admission_us: u64,
    pub(crate) avg_rcs_submit_to_marker_us: u64,
    pub(crate) max_rcs_submit_to_marker_us: u64,
    pub(crate) p50_rcs_submit_to_marker_us: u64,
    pub(crate) p95_rcs_submit_to_marker_us: u64,
    pub(crate) p99_rcs_submit_to_marker_us: u64,
    pub(crate) avg_completion_polls: u64,
    pub(crate) max_completion_polls: u64,
    pub(crate) gpu_timestamp_samples: usize,
    pub(crate) gpu_timestamp_frequency_hz: u64,
    pub(crate) avg_gpu_walker_us: u64,
    pub(crate) max_gpu_walker_us: u64,
    pub(crate) p50_gpu_walker_us: u64,
    pub(crate) p95_gpu_walker_us: u64,
    pub(crate) p99_gpu_walker_us: u64,
    pub(crate) gpu_phase_samples: usize,
    pub(crate) avg_gpu_pre_submit_to_batch_us: u64,
    pub(crate) max_gpu_pre_submit_to_batch_us: u64,
    pub(crate) p50_gpu_pre_submit_to_batch_us: u64,
    pub(crate) p95_gpu_pre_submit_to_batch_us: u64,
    pub(crate) gpu_h2g_split_samples: usize,
    pub(crate) avg_gpu_pre_submit_to_h2g_consumed_us: u64,
    pub(crate) max_gpu_pre_submit_to_h2g_consumed_us: u64,
    pub(crate) p50_gpu_pre_submit_to_h2g_consumed_us: u64,
    pub(crate) p95_gpu_pre_submit_to_h2g_consumed_us: u64,
    pub(crate) avg_gpu_h2g_consumed_to_batch_us: u64,
    pub(crate) max_gpu_h2g_consumed_to_batch_us: u64,
    pub(crate) p50_gpu_h2g_consumed_to_batch_us: u64,
    pub(crate) p95_gpu_h2g_consumed_to_batch_us: u64,
    pub(crate) avg_gpu_batch_to_walker_us: u64,
    pub(crate) max_gpu_batch_to_walker_us: u64,
    pub(crate) p50_gpu_batch_to_walker_us: u64,
    pub(crate) p95_gpu_batch_to_walker_us: u64,
    pub(crate) avg_gpu_walker_to_release_us: u64,
    pub(crate) max_gpu_walker_to_release_us: u64,
    pub(crate) p50_gpu_walker_to_release_us: u64,
    pub(crate) p95_gpu_walker_to_release_us: u64,
    pub(crate) avg_gpu_release_to_observe_us: u64,
    pub(crate) max_gpu_release_to_observe_us: u64,
    pub(crate) p50_gpu_release_to_observe_us: u64,
    pub(crate) p95_gpu_release_to_observe_us: u64,
    pub(crate) avg_gpu_pre_submit_to_observe_us: u64,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DecodedVideoConversionReport {
    pub(crate) generation: u64,
    pub(crate) queued: usize,
    pub(crate) completed: usize,
    pub(crate) published: usize,
    /// Confirmed compositor/display transactions, distinct from publication.
    pub(crate) latched: usize,
    pub(crate) latch_wait_expirations: usize,
    pub(crate) max_latch_observe_late_ticks: u64,
    pub(crate) presentation_waited_frames: usize,
    pub(crate) presentation_wait_ticks: u64,
    pub(crate) publication_late_frames: usize,
    pub(crate) max_publication_late_ticks: u64,
    pub(crate) first_failure_frame: usize,
    pub(crate) first_failure_error: i32,
    pub(crate) backpressure_events: usize,
    pub(crate) rgba_buffer_wait_events: usize,
    pub(crate) rcs_submit_wait_events: usize,
    pub(crate) max_outstanding: usize,
    pub(crate) total_conversion_us: u64,
    pub(crate) max_conversion_us: u64,
    pub(crate) probe: DecodedVideoConversionProbeReport,
}

impl DecodedVideoConversionReport {
    pub(crate) const fn avg_conversion_us(self) -> u64 {
        if self.completed == 0 {
            0
        } else {
            self.total_conversion_us / self.completed as u64
        }
    }
}

#[derive(Copy, Clone)]
struct DecodedVideoConversionRequest {
    session: VideoPlaybackSession,
    generation: u64,
    order: usize,
    playback_frame: usize,
    enqueued_tick: u64,
    presentation_ticks: u64,
    source: DecodedNv12Source,
}

struct PreparedVideoWindow {
    stream: VideoStream,
    replacement: RetireVideoFrame,
    placement: WindowPlacement,
    resize_epoch: u64,
    write: super::FrameWriteLease,
    release: crate::intel::gpgpu::GpgpuRgba8ReleaseFence,
    layout: NativeViewportLayout,
    destination_gpu: u64,
    submit_ms: u64,
}

enum PreparedVideoFrame {
    Window(PreparedVideoWindow),
    Texture(crate::r::services::video_service::ConvertedVideoTexture),
}

struct ReadyVideoConversion {
    request: DecodedVideoConversionRequest,
    outcome: DecodedVideoConversionOutcome,
    conversion_ticks: u64,
    ready_tick: u64,
    presentation_deadline: Option<u64>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct VideoPublication {
    frame: FrameHandle,
    buffer_index: u8,
    producer_release_sequence: u64,
}

#[derive(Copy, Clone)]
struct PendingVideoPublication {
    publication: VideoPublication,
    published_tick: u64,
    desired_tick: u64,
}

#[derive(Copy, Clone, Default)]
struct VideoConversionProbeMetric {
    total_us: u64,
    max_us: u64,
}

impl VideoConversionProbeMetric {
    const fn new() -> Self {
        Self {
            total_us: 0,
            max_us: 0,
        }
    }

    fn record(&mut self, value_us: u64) {
        self.total_us = self.total_us.saturating_add(value_us);
        self.max_us = self.max_us.max(value_us);
    }

    const fn average(self, samples: usize) -> u64 {
        if samples == 0 {
            0
        } else {
            self.total_us / samples as u64
        }
    }
}

#[derive(Copy, Clone)]
struct VideoConversionProbeHistogram {
    buckets: [u32; VIDEO_CONVERSION_PROBE_HISTOGRAM_BUCKETS],
    overflow: u32,
    samples: u64,
}

impl VideoConversionProbeHistogram {
    const fn new() -> Self {
        Self {
            buckets: [0; VIDEO_CONVERSION_PROBE_HISTOGRAM_BUCKETS],
            overflow: 0,
            samples: 0,
        }
    }

    fn record(&mut self, value_us: u64) {
        self.samples = self.samples.saturating_add(1);
        let bucket = (value_us / VIDEO_CONVERSION_PROBE_HISTOGRAM_BUCKET_US) as usize;
        if let Some(count) = self.buckets.get_mut(bucket) {
            *count = count.saturating_add(1);
        } else {
            self.overflow = self.overflow.saturating_add(1);
        }
    }

    fn percentile(&self, percent: u64, overflow_value_us: u64) -> u64 {
        if self.samples == 0 {
            return 0;
        }
        let rank = self.samples.saturating_mul(percent).saturating_add(99) / 100;
        let mut observed = 0u64;
        for (index, count) in self.buckets.iter().enumerate() {
            observed = observed.saturating_add(u64::from(*count));
            if observed >= rank {
                return (index as u64 + 1)
                    .saturating_mul(VIDEO_CONVERSION_PROBE_HISTOGRAM_BUCKET_US);
            }
        }
        overflow_value_us
    }
}

#[derive(Copy, Clone, Default)]
struct DecodedVideoConversionProbeSample {
    queue_wait_us: u64,
    end_to_end_us: u64,
    bind_layout_us: u64,
    rgba_acquire_us: u64,
    surface_prepare_us: u64,
    rcs_queue_us: u64,
    rcs_completion_us: u64,
    publish_us: u64,
    rcs: Option<crate::intel::gpgpu::GpgpuSubmissionProbe>,
}

struct DecodedVideoConversionOutcome {
    published: bool,
    retry_resize: bool,
    ready: Option<PreparedVideoFrame>,
    probe: DecodedVideoConversionProbeSample,
}

impl DecodedVideoConversionProbeSample {
    const fn finish(self, published: bool) -> DecodedVideoConversionOutcome {
        DecodedVideoConversionOutcome {
            published,
            retry_resize: false,
            ready: None,
            probe: self,
        }
    }
}

#[derive(Copy, Clone)]
struct DecodedVideoConversionProbeState {
    samples: usize,
    rcs_samples: usize,
    queue_wait: VideoConversionProbeMetric,
    end_to_end: VideoConversionProbeMetric,
    bind_layout: VideoConversionProbeMetric,
    rgba_acquire: VideoConversionProbeMetric,
    surface_prepare: VideoConversionProbeMetric,
    rcs_queue: VideoConversionProbeMetric,
    rcs_completion: VideoConversionProbeMetric,
    publish: VideoConversionProbeMetric,
    rcs_queue_prepare: VideoConversionProbeMetric,
    rcs_queue_total: VideoConversionProbeMetric,
    rcs_forcewake: VideoConversionProbeMetric,
    rcs_state_map: VideoConversionProbeMetric,
    rcs_ppgtt_init: VideoConversionProbeMetric,
    rcs_kernel_map: VideoConversionProbeMetric,
    rcs_source_map: VideoConversionProbeMetric,
    rcs_destination_map: VideoConversionProbeMetric,
    rcs_batch_encode: VideoConversionProbeMetric,
    rcs_admission: VideoConversionProbeMetric,
    rcs_submit_to_marker: VideoConversionProbeMetric,
    end_to_end_histogram: VideoConversionProbeHistogram,
    rcs_queue_prepare_histogram: VideoConversionProbeHistogram,
    rcs_submit_to_marker_histogram: VideoConversionProbeHistogram,
    gpu_timestamp_samples: usize,
    gpu_timestamp_frequency_hz: u64,
    gpu_walker: VideoConversionProbeMetric,
    gpu_walker_histogram: VideoConversionProbeHistogram,
    gpu_phase_samples: usize,
    gpu_pre_submit_to_batch: VideoConversionProbeMetric,
    gpu_pre_submit_to_batch_histogram: VideoConversionProbeHistogram,
    gpu_h2g_split_samples: usize,
    gpu_pre_submit_to_h2g_consumed: VideoConversionProbeMetric,
    gpu_pre_submit_to_h2g_consumed_histogram: VideoConversionProbeHistogram,
    gpu_h2g_consumed_to_batch: VideoConversionProbeMetric,
    gpu_h2g_consumed_to_batch_histogram: VideoConversionProbeHistogram,
    gpu_batch_to_walker: VideoConversionProbeMetric,
    gpu_batch_to_walker_histogram: VideoConversionProbeHistogram,
    gpu_walker_to_release: VideoConversionProbeMetric,
    gpu_walker_to_release_histogram: VideoConversionProbeHistogram,
    gpu_release_to_observe: VideoConversionProbeMetric,
    gpu_release_to_observe_histogram: VideoConversionProbeHistogram,
    gpu_pre_submit_to_observe: VideoConversionProbeMetric,
    total_completion_polls: u64,
    max_completion_polls: u64,
}

impl DecodedVideoConversionProbeState {
    const fn new() -> Self {
        Self {
            samples: 0,
            rcs_samples: 0,
            queue_wait: VideoConversionProbeMetric::new(),
            end_to_end: VideoConversionProbeMetric::new(),
            bind_layout: VideoConversionProbeMetric::new(),
            rgba_acquire: VideoConversionProbeMetric::new(),
            surface_prepare: VideoConversionProbeMetric::new(),
            rcs_queue: VideoConversionProbeMetric::new(),
            rcs_completion: VideoConversionProbeMetric::new(),
            publish: VideoConversionProbeMetric::new(),
            rcs_queue_prepare: VideoConversionProbeMetric::new(),
            rcs_queue_total: VideoConversionProbeMetric::new(),
            rcs_forcewake: VideoConversionProbeMetric::new(),
            rcs_state_map: VideoConversionProbeMetric::new(),
            rcs_ppgtt_init: VideoConversionProbeMetric::new(),
            rcs_kernel_map: VideoConversionProbeMetric::new(),
            rcs_source_map: VideoConversionProbeMetric::new(),
            rcs_destination_map: VideoConversionProbeMetric::new(),
            rcs_batch_encode: VideoConversionProbeMetric::new(),
            rcs_admission: VideoConversionProbeMetric::new(),
            rcs_submit_to_marker: VideoConversionProbeMetric::new(),
            end_to_end_histogram: VideoConversionProbeHistogram::new(),
            rcs_queue_prepare_histogram: VideoConversionProbeHistogram::new(),
            rcs_submit_to_marker_histogram: VideoConversionProbeHistogram::new(),
            gpu_timestamp_samples: 0,
            gpu_timestamp_frequency_hz: 0,
            gpu_walker: VideoConversionProbeMetric::new(),
            gpu_walker_histogram: VideoConversionProbeHistogram::new(),
            gpu_phase_samples: 0,
            gpu_pre_submit_to_batch: VideoConversionProbeMetric::new(),
            gpu_pre_submit_to_batch_histogram: VideoConversionProbeHistogram::new(),
            gpu_h2g_split_samples: 0,
            gpu_pre_submit_to_h2g_consumed: VideoConversionProbeMetric::new(),
            gpu_pre_submit_to_h2g_consumed_histogram: VideoConversionProbeHistogram::new(),
            gpu_h2g_consumed_to_batch: VideoConversionProbeMetric::new(),
            gpu_h2g_consumed_to_batch_histogram: VideoConversionProbeHistogram::new(),
            gpu_batch_to_walker: VideoConversionProbeMetric::new(),
            gpu_batch_to_walker_histogram: VideoConversionProbeHistogram::new(),
            gpu_walker_to_release: VideoConversionProbeMetric::new(),
            gpu_walker_to_release_histogram: VideoConversionProbeHistogram::new(),
            gpu_release_to_observe: VideoConversionProbeMetric::new(),
            gpu_release_to_observe_histogram: VideoConversionProbeHistogram::new(),
            gpu_pre_submit_to_observe: VideoConversionProbeMetric::new(),
            total_completion_polls: 0,
            max_completion_polls: 0,
        }
    }

    fn record(&mut self, sample: DecodedVideoConversionProbeSample) {
        self.samples = self.samples.saturating_add(1);
        self.queue_wait.record(sample.queue_wait_us);
        self.end_to_end.record(sample.end_to_end_us);
        self.end_to_end_histogram.record(sample.end_to_end_us);
        self.bind_layout.record(sample.bind_layout_us);
        self.rgba_acquire.record(sample.rgba_acquire_us);
        self.surface_prepare.record(sample.surface_prepare_us);
        self.rcs_queue.record(sample.rcs_queue_us);
        self.rcs_completion.record(sample.rcs_completion_us);
        self.publish.record(sample.publish_us);
        let Some(rcs) = sample.rcs else {
            return;
        };
        self.rcs_samples = self.rcs_samples.saturating_add(1);
        self.rcs_queue_prepare.record(rcs.queue_prepare_us);
        self.rcs_queue_prepare_histogram
            .record(rcs.queue_prepare_us);
        self.rcs_queue_total.record(rcs.queue_total_us);
        self.rcs_forcewake.record(rcs.forcewake_us);
        self.rcs_state_map.record(rcs.state_map_us);
        self.rcs_ppgtt_init.record(rcs.ppgtt_init_us);
        self.rcs_kernel_map.record(rcs.kernel_map_us);
        self.rcs_source_map.record(rcs.source_map_us);
        self.rcs_destination_map.record(rcs.destination_map_us);
        self.rcs_batch_encode.record(rcs.batch_encode_us);
        self.rcs_admission.record(rcs.admission_us);
        self.rcs_submit_to_marker.record(rcs.submit_to_marker_us);
        self.rcs_submit_to_marker_histogram
            .record(rcs.submit_to_marker_us);
        if rcs.gpu_walker_timestamp_valid {
            if self.gpu_timestamp_samples == 0 {
                self.gpu_timestamp_frequency_hz = rcs.gpu_timestamp_frequency_hz;
            } else if self.gpu_timestamp_frequency_hz != rcs.gpu_timestamp_frequency_hz {
                self.gpu_timestamp_frequency_hz = 0;
            }
            self.gpu_timestamp_samples = self.gpu_timestamp_samples.saturating_add(1);
            self.gpu_walker.record(rcs.gpu_walker_us);
            self.gpu_walker_histogram.record(rcs.gpu_walker_us);
        }
        if rcs.gpu_phase_timestamps_valid {
            self.gpu_phase_samples = self.gpu_phase_samples.saturating_add(1);
            self.gpu_pre_submit_to_batch
                .record(rcs.gpu_pre_submit_to_batch_us);
            self.gpu_pre_submit_to_batch_histogram
                .record(rcs.gpu_pre_submit_to_batch_us);
            if rcs.gpu_h2g_split_valid {
                self.gpu_h2g_split_samples = self.gpu_h2g_split_samples.saturating_add(1);
                self.gpu_pre_submit_to_h2g_consumed
                    .record(rcs.gpu_pre_submit_to_h2g_consumed_us);
                self.gpu_pre_submit_to_h2g_consumed_histogram
                    .record(rcs.gpu_pre_submit_to_h2g_consumed_us);
                self.gpu_h2g_consumed_to_batch
                    .record(rcs.gpu_h2g_consumed_to_batch_us);
                self.gpu_h2g_consumed_to_batch_histogram
                    .record(rcs.gpu_h2g_consumed_to_batch_us);
            }
            self.gpu_batch_to_walker.record(rcs.gpu_batch_to_walker_us);
            self.gpu_batch_to_walker_histogram
                .record(rcs.gpu_batch_to_walker_us);
            self.gpu_walker_to_release
                .record(rcs.gpu_walker_to_release_us);
            self.gpu_walker_to_release_histogram
                .record(rcs.gpu_walker_to_release_us);
            self.gpu_release_to_observe
                .record(rcs.gpu_release_to_observe_us);
            self.gpu_release_to_observe_histogram
                .record(rcs.gpu_release_to_observe_us);
            self.gpu_pre_submit_to_observe
                .record(rcs.gpu_pre_submit_to_observe_us);
        }
        self.total_completion_polls = self
            .total_completion_polls
            .saturating_add(rcs.completion_polls);
        self.max_completion_polls = self.max_completion_polls.max(rcs.completion_polls);
    }

    fn report(&self) -> DecodedVideoConversionProbeReport {
        let samples = self.samples;
        let rcs_samples = self.rcs_samples;
        DecodedVideoConversionProbeReport {
            samples,
            rcs_samples,
            quantile_bucket_us: VIDEO_CONVERSION_PROBE_HISTOGRAM_BUCKET_US,
            avg_queue_wait_us: self.queue_wait.average(samples),
            max_queue_wait_us: self.queue_wait.max_us,
            avg_end_to_end_us: self.end_to_end.average(samples),
            max_end_to_end_us: self.end_to_end.max_us,
            p50_end_to_end_us: self
                .end_to_end_histogram
                .percentile(50, self.end_to_end.max_us),
            p95_end_to_end_us: self
                .end_to_end_histogram
                .percentile(95, self.end_to_end.max_us),
            p99_end_to_end_us: self
                .end_to_end_histogram
                .percentile(99, self.end_to_end.max_us),
            avg_bind_layout_us: self.bind_layout.average(samples),
            max_bind_layout_us: self.bind_layout.max_us,
            avg_rgba_acquire_us: self.rgba_acquire.average(samples),
            max_rgba_acquire_us: self.rgba_acquire.max_us,
            avg_surface_prepare_us: self.surface_prepare.average(samples),
            max_surface_prepare_us: self.surface_prepare.max_us,
            avg_rcs_queue_us: self.rcs_queue.average(samples),
            max_rcs_queue_us: self.rcs_queue.max_us,
            avg_rcs_completion_us: self.rcs_completion.average(samples),
            max_rcs_completion_us: self.rcs_completion.max_us,
            avg_publish_us: self.publish.average(samples),
            max_publish_us: self.publish.max_us,
            avg_rcs_queue_prepare_us: self.rcs_queue_prepare.average(rcs_samples),
            max_rcs_queue_prepare_us: self.rcs_queue_prepare.max_us,
            p50_rcs_queue_prepare_us: self
                .rcs_queue_prepare_histogram
                .percentile(50, self.rcs_queue_prepare.max_us),
            p95_rcs_queue_prepare_us: self
                .rcs_queue_prepare_histogram
                .percentile(95, self.rcs_queue_prepare.max_us),
            p99_rcs_queue_prepare_us: self
                .rcs_queue_prepare_histogram
                .percentile(99, self.rcs_queue_prepare.max_us),
            avg_rcs_queue_total_us: self.rcs_queue_total.average(rcs_samples),
            avg_rcs_forcewake_us: self.rcs_forcewake.average(rcs_samples),
            avg_rcs_state_map_us: self.rcs_state_map.average(rcs_samples),
            avg_rcs_ppgtt_init_us: self.rcs_ppgtt_init.average(rcs_samples),
            avg_rcs_kernel_map_us: self.rcs_kernel_map.average(rcs_samples),
            avg_rcs_source_map_us: self.rcs_source_map.average(rcs_samples),
            avg_rcs_destination_map_us: self.rcs_destination_map.average(rcs_samples),
            avg_rcs_batch_encode_us: self.rcs_batch_encode.average(rcs_samples),
            avg_rcs_admission_us: self.rcs_admission.average(rcs_samples),
            avg_rcs_submit_to_marker_us: self.rcs_submit_to_marker.average(rcs_samples),
            max_rcs_submit_to_marker_us: self.rcs_submit_to_marker.max_us,
            p50_rcs_submit_to_marker_us: self
                .rcs_submit_to_marker_histogram
                .percentile(50, self.rcs_submit_to_marker.max_us),
            p95_rcs_submit_to_marker_us: self
                .rcs_submit_to_marker_histogram
                .percentile(95, self.rcs_submit_to_marker.max_us),
            p99_rcs_submit_to_marker_us: self
                .rcs_submit_to_marker_histogram
                .percentile(99, self.rcs_submit_to_marker.max_us),
            avg_completion_polls: if rcs_samples == 0 {
                0
            } else {
                self.total_completion_polls / rcs_samples as u64
            },
            max_completion_polls: self.max_completion_polls,
            gpu_timestamp_samples: self.gpu_timestamp_samples,
            gpu_timestamp_frequency_hz: self.gpu_timestamp_frequency_hz,
            avg_gpu_walker_us: self.gpu_walker.average(self.gpu_timestamp_samples),
            max_gpu_walker_us: self.gpu_walker.max_us,
            p50_gpu_walker_us: self
                .gpu_walker_histogram
                .percentile(50, self.gpu_walker.max_us),
            p95_gpu_walker_us: self
                .gpu_walker_histogram
                .percentile(95, self.gpu_walker.max_us),
            p99_gpu_walker_us: self
                .gpu_walker_histogram
                .percentile(99, self.gpu_walker.max_us),
            gpu_phase_samples: self.gpu_phase_samples,
            avg_gpu_pre_submit_to_batch_us: self
                .gpu_pre_submit_to_batch
                .average(self.gpu_phase_samples),
            max_gpu_pre_submit_to_batch_us: self.gpu_pre_submit_to_batch.max_us,
            p50_gpu_pre_submit_to_batch_us: self
                .gpu_pre_submit_to_batch_histogram
                .percentile(50, self.gpu_pre_submit_to_batch.max_us),
            p95_gpu_pre_submit_to_batch_us: self
                .gpu_pre_submit_to_batch_histogram
                .percentile(95, self.gpu_pre_submit_to_batch.max_us),
            gpu_h2g_split_samples: self.gpu_h2g_split_samples,
            avg_gpu_pre_submit_to_h2g_consumed_us: self
                .gpu_pre_submit_to_h2g_consumed
                .average(self.gpu_h2g_split_samples),
            max_gpu_pre_submit_to_h2g_consumed_us: self.gpu_pre_submit_to_h2g_consumed.max_us,
            p50_gpu_pre_submit_to_h2g_consumed_us: self
                .gpu_pre_submit_to_h2g_consumed_histogram
                .percentile(50, self.gpu_pre_submit_to_h2g_consumed.max_us),
            p95_gpu_pre_submit_to_h2g_consumed_us: self
                .gpu_pre_submit_to_h2g_consumed_histogram
                .percentile(95, self.gpu_pre_submit_to_h2g_consumed.max_us),
            avg_gpu_h2g_consumed_to_batch_us: self
                .gpu_h2g_consumed_to_batch
                .average(self.gpu_h2g_split_samples),
            max_gpu_h2g_consumed_to_batch_us: self.gpu_h2g_consumed_to_batch.max_us,
            p50_gpu_h2g_consumed_to_batch_us: self
                .gpu_h2g_consumed_to_batch_histogram
                .percentile(50, self.gpu_h2g_consumed_to_batch.max_us),
            p95_gpu_h2g_consumed_to_batch_us: self
                .gpu_h2g_consumed_to_batch_histogram
                .percentile(95, self.gpu_h2g_consumed_to_batch.max_us),
            avg_gpu_batch_to_walker_us: self.gpu_batch_to_walker.average(self.gpu_phase_samples),
            max_gpu_batch_to_walker_us: self.gpu_batch_to_walker.max_us,
            p50_gpu_batch_to_walker_us: self
                .gpu_batch_to_walker_histogram
                .percentile(50, self.gpu_batch_to_walker.max_us),
            p95_gpu_batch_to_walker_us: self
                .gpu_batch_to_walker_histogram
                .percentile(95, self.gpu_batch_to_walker.max_us),
            avg_gpu_walker_to_release_us: self
                .gpu_walker_to_release
                .average(self.gpu_phase_samples),
            max_gpu_walker_to_release_us: self.gpu_walker_to_release.max_us,
            p50_gpu_walker_to_release_us: self
                .gpu_walker_to_release_histogram
                .percentile(50, self.gpu_walker_to_release.max_us),
            p95_gpu_walker_to_release_us: self
                .gpu_walker_to_release_histogram
                .percentile(95, self.gpu_walker_to_release.max_us),
            avg_gpu_release_to_observe_us: self
                .gpu_release_to_observe
                .average(self.gpu_phase_samples),
            max_gpu_release_to_observe_us: self.gpu_release_to_observe.max_us,
            p50_gpu_release_to_observe_us: self
                .gpu_release_to_observe_histogram
                .percentile(50, self.gpu_release_to_observe.max_us),
            p95_gpu_release_to_observe_us: self
                .gpu_release_to_observe_histogram
                .percentile(95, self.gpu_release_to_observe.max_us),
            avg_gpu_pre_submit_to_observe_us: self
                .gpu_pre_submit_to_observe
                .average(self.gpu_phase_samples),
        }
    }
}

struct DecodedVideoConversionState {
    generation: u64,
    online: bool,
    active: usize,
    queue: VecDeque<DecodedVideoConversionRequest>,
    ready: Vec<ReadyVideoConversion>,
    clock: super::video_presentation_timing::PresentationClock,
    awaiting_latch: Option<PendingVideoPublication>,
    last_latched: Option<VideoPublication>,
    displayed_source: Option<DecodedNv12Source>,
    repaint_needed: bool,
    repaint_active: bool,
    queued: usize,
    completed: usize,
    published: usize,
    latched: usize,
    latch_wait_expirations: usize,
    max_latch_observe_late_ticks: u64,
    presentation_waited_frames: usize,
    presentation_wait_ticks: u64,
    publication_late_frames: usize,
    max_publication_late_ticks: u64,
    first_failure_frame: usize,
    first_failure_error: i32,
    backpressure_events: usize,
    rgba_buffer_wait_events: usize,
    rcs_submit_wait_events: usize,
    max_outstanding: usize,
    total_conversion_ticks: u64,
    max_conversion_ticks: u64,
    probe: DecodedVideoConversionProbeState,
}

impl DecodedVideoConversionState {
    const fn new() -> Self {
        Self {
            generation: 0,
            online: false,
            active: 0,
            queue: VecDeque::new(),
            ready: Vec::new(),
            clock: super::video_presentation_timing::PresentationClock::new(),
            awaiting_latch: None,
            last_latched: None,
            displayed_source: None,
            repaint_needed: false,
            repaint_active: false,
            queued: 0,
            completed: 0,
            published: 0,
            latched: 0,
            latch_wait_expirations: 0,
            max_latch_observe_late_ticks: 0,
            presentation_waited_frames: 0,
            presentation_wait_ticks: 0,
            publication_late_frames: 0,
            max_publication_late_ticks: 0,
            first_failure_frame: 0,
            first_failure_error: 0,
            backpressure_events: 0,
            rgba_buffer_wait_events: 0,
            rcs_submit_wait_events: 0,
            max_outstanding: 0,
            total_conversion_ticks: 0,
            max_conversion_ticks: 0,
            probe: DecodedVideoConversionProbeState::new(),
        }
    }

    fn outstanding(&self) -> usize {
        self.queued.saturating_sub(self.completed)
    }

    fn reset_batch(&mut self) -> bool {
        if self.active != 0
            || self.repaint_active
            || !self.queue.is_empty()
            || !self.ready.is_empty()
            || self.outstanding() != 0
        {
            return false;
        }
        self.repaint_needed = false;
        self.generation = self.generation.wrapping_add(1).max(1);
        self.queued = 0;
        self.completed = 0;
        self.published = 0;
        self.latched = 0;
        self.latch_wait_expirations = 0;
        self.max_latch_observe_late_ticks = 0;
        self.presentation_waited_frames = 0;
        self.presentation_wait_ticks = 0;
        self.publication_late_frames = 0;
        self.max_publication_late_ticks = 0;
        self.clock = super::video_presentation_timing::PresentationClock::new();
        self.awaiting_latch = None;
        self.last_latched = None;
        self.first_failure_frame = 0;
        self.first_failure_error = 0;
        self.backpressure_events = 0;
        self.rgba_buffer_wait_events = 0;
        self.rcs_submit_wait_events = 0;
        self.max_outstanding = 0;
        self.total_conversion_ticks = 0;
        self.max_conversion_ticks = 0;
        self.probe = DecodedVideoConversionProbeState::new();
        true
    }

    fn report(&self) -> DecodedVideoConversionReport {
        DecodedVideoConversionReport {
            generation: self.generation,
            queued: self.queued,
            completed: self.completed,
            published: self.published,
            latched: self.latched,
            latch_wait_expirations: self.latch_wait_expirations,
            max_latch_observe_late_ticks: self.max_latch_observe_late_ticks,
            presentation_waited_frames: self.presentation_waited_frames,
            presentation_wait_ticks: self.presentation_wait_ticks,
            publication_late_frames: self.publication_late_frames,
            max_publication_late_ticks: self.max_publication_late_ticks,
            first_failure_frame: self.first_failure_frame,
            first_failure_error: self.first_failure_error,
            backpressure_events: self.backpressure_events,
            rgba_buffer_wait_events: self.rgba_buffer_wait_events,
            rcs_submit_wait_events: self.rcs_submit_wait_events,
            max_outstanding: self.max_outstanding,
            total_conversion_us: video_conversion_ticks_to_micros(self.total_conversion_ticks),
            max_conversion_us: video_conversion_ticks_to_micros(self.max_conversion_ticks),
            probe: self.probe.report(),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct NativeViewportLayout {
    pub(crate) source_x: u32,
    pub(crate) source_y: u32,
    pub(crate) destination_x: u32,
    pub(crate) destination_y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// Dimensions used to bind one decoded picture to its UI4 viewport. Pixel
/// storage stays decoder-owned until GuC completion; only the converted RGBA
/// allocation enters the UI4 publication lifetime.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct DecodedVideoFrameSpec {
    pub(crate) coded_width: u32,
    pub(crate) coded_height: u32,
    pub(crate) visible_width: u32,
    pub(crate) visible_height: u32,
}

impl DecodedVideoFrameSpec {
    const fn from_nv12_source(source: DecodedNv12Source) -> Self {
        Self {
            coded_width: source.width,
            coded_height: source.height,
            visible_width: source.visible_width,
            visible_height: source.visible_height,
        }
    }

    const fn valid(self) -> bool {
        self.coded_width != 0
            && self.coded_height != 0
            && self.visible_width != 0
            && self.visible_height != 0
            && self.visible_width <= self.coded_width
            && self.visible_height <= self.coded_height
    }
}

const VIDEO_ZOOM_DEFAULT_STEP: u8 = 1;
const VIDEO_ZOOM_MAX_STEP: u8 = 4;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct ZoomedViewportLayout {
    native: NativeViewportLayout,
    zoom_mode: u8,
    sub_x: u8,
    sub_y: u8,
}

#[derive(Copy, Clone)]
struct VideoStream {
    session: WindowSessionId,
    frame: FrameHandle,
    window: WindowId,
    source_width: u32,
    source_height: u32,
    visible_width: u32,
    visible_height: u32,
    frame_width: u32,
    frame_height: u32,
    pan_x: u32,
    pan_y: u32,
    zoom_step: u8,
    active_pan_source: Option<super::Ui4CursorSource>,
}

/// A slot is reusable only after its producer and conversion requests drain.
/// Generation checks prevent a late close from cancelling its replacement.
pub(crate) const VIDEO_PLAYBACK_SESSIONS: usize = 3;
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct VideoPlaybackSession {
    pub(crate) slot: usize,
    generation: u64,
}
struct VideoPlaybackState {
    occupied: AtomicBool,
    generation: AtomicU64,
    cancelled: AtomicBool,
    paused: AtomicBool,
    // Serialize audio lifecycle changes and slot reuse with first publication.
    audio_published: Mutex<bool>,
    stream: Mutex<Option<VideoStream>>,
    texture_target: core::sync::atomic::AtomicU32,
    conversion: Mutex<DecodedVideoConversionState>,
}
impl VideoPlaybackState {
    const fn new() -> Self {
        Self {
            occupied: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            audio_published: Mutex::new(false),
            stream: Mutex::new(None),
            texture_target: core::sync::atomic::AtomicU32::new(0),
            conversion: Mutex::new(DecodedVideoConversionState::new()),
        }
    }
}
static VIDEO_SESSIONS: [VideoPlaybackState; VIDEO_PLAYBACK_SESSIONS] =
    [const { VideoPlaybackState::new() }; VIDEO_PLAYBACK_SESSIONS];
static VIDEO_RETIRED_FRAMES: Mutex<Vec<FrameHandle>> = Mutex::new(Vec::new());
static VIDEO_PUBLISH_SEQ: AtomicU64 = AtomicU64::new(0);
static VIDEO_CONVERSION_LAST_ERROR_LOG_TICK: AtomicU64 = AtomicU64::new(0);
static VIDEO_CONVERSION_NEXT_SESSION: AtomicU64 = AtomicU64::new(0);
// Exactly one presenter consumes this signal. Conversion lanes retain their
// independent polling until a multi-waiter work notification exists.
static VIDEO_PRESENTATION_WAKE: embassy_sync::signal::Signal<crate::wait::EmbassySpinRawMutex, ()> =
    embassy_sync::signal::Signal::new();

impl VideoPlaybackSession {
    fn state(self) -> &'static VideoPlaybackState {
        &VIDEO_SESSIONS[self.slot]
    }

    fn audio_owner(self) -> VideoAudioOwner {
        VideoAudioOwner {
            slot: self.slot,
            generation: self.generation,
        }
    }

    pub(crate) fn begin_audio(self) -> Result<VideoPcm, i32> {
        let state = self.state();
        let published = state.audio_published.lock();
        if self.is_cancelled() {
            return Err(-125);
        }
        let owner = self.audio_owner();
        let stream = audio_playback::begin_video_pcm(owner)?;
        audio_playback::pause_video(owner, state.paused.load(Ordering::Acquire));
        if *published {
            audio_playback::start_video(owner);
        }
        Ok(stream)
    }

    pub(crate) fn reset_audio_published(self) {
        let mut published = self.state().audio_published.lock();
        if !self.is_cancelled() {
            *published = false;
        }
    }

    pub(crate) fn has_published(self) -> bool {
        let published = self.state().audio_published.lock();
        !self.is_cancelled() && *published
    }

    fn did_publish(self) {
        let mut published = self.state().audio_published.lock();
        if !self.is_cancelled() && !*published {
            *published = true;
            audio_playback::start_video(self.audio_owner());
        }
    }

    pub(crate) fn is_cancelled(self) -> bool {
        let state = self.state();
        state.generation.load(Ordering::Acquire) != self.generation
            || state.cancelled.load(Ordering::Acquire)
            || !state.occupied.load(Ordering::Acquire)
    }
    pub(crate) fn set_paused(self, paused: bool) {
        let state = self.state();
        let _audio = state.audio_published.lock();
        if !self.is_cancelled() {
            state.conversion.lock().clock.set_paused(paused, Instant::now().as_ticks());
            state.paused.store(paused, Ordering::Release);
            audio_playback::pause_video(self.audio_owner(), paused);
            VIDEO_PRESENTATION_WAKE.signal(());
        }
    }

    /// Returns whether this is the first cancellation of the occupied slot.
    fn cancel_current(self) -> Option<bool> {
        let state = self.state();
        let _audio = state.audio_published.lock();
        if state.generation.load(Ordering::Acquire) != self.generation
            || !state.occupied.load(Ordering::Acquire)
        {
            return None;
        }
        let first = !state.cancelled.swap(true, Ordering::AcqRel);
        if first {
            audio_playback::stop_video(self.audio_owner());
            VIDEO_PRESENTATION_WAKE.signal(());
        }
        Some(first)
    }

    pub(crate) fn cancel(self) {
        let _ = self.cancel_current();
    }

    pub(crate) async fn wait_until_playing(self) -> bool {
        loop {
            poll_decoded_video_player_input();
            if self.is_cancelled() {
                return false;
            }
            if !self.state().paused.load(Ordering::Acquire) {
                return true;
            }
            Timer::after(Duration::from_millis(5)).await;
        }
    }
    pub(crate) fn finish(self, reason: &str) -> bool {
        if self.state().generation.load(Ordering::Acquire) != self.generation {
            return false;
        }
        let stopped = stop_decoded_nv12_stream(self, reason);
        // Retain the slot on unexpected task abandonment with live GPU reads.
        if decoded_video_conversion_idle(self) {
            let state = self.state();
            let _audio = state.audio_published.lock();
            if state.generation.load(Ordering::Acquire) == self.generation {
                state.texture_target.store(0, Ordering::Release);
                state.occupied.store(false, Ordering::Release);
            }
        }
        stopped
    }
}

pub(super) fn decoded_video_window_closed(owner: WindowOwner, window: WindowId) {
    if owner != VIDEO_OWNER {
        return;
    }
    for (slot, state) in VIDEO_SESSIONS.iter().enumerate() {
        let stream = state.stream.lock();
        if stream
            .as_ref()
            .is_some_and(|stream| stream.window == window)
        {
            VideoPlaybackSession {
                slot,
                generation: state.generation.load(Ordering::Acquire),
            }
            .cancel();
            return;
        }
    }
}

fn decoded_video_conversion_idle(session: VideoPlaybackSession) -> bool {
    let state = session.state().conversion.lock();
    state.active == 0
        && !state.repaint_active
        && state.queue.is_empty()
        && state.ready.is_empty()
        && state.outstanding() == 0
}

fn release_displayed_source(source: DecodedNv12Source) {
    crate::intel::hw_pic::release_h264_output_surface_slot(
        source.decoder_session_slot,
        source.decoder_surface_slot,
    );
}

/// Release a pinned displayed decoder surface only while playback is active and
/// not repainting, preventing DPB slot starvation on high-reference streams
/// while keeping paused pictures pinned for resize, zoom, and pan.
pub(crate) fn release_reclaimable_video_source(decoder_session_slot: usize) -> bool {
    for state in &VIDEO_SESSIONS {
        if state.paused.load(Ordering::Acquire) {
            continue;
        }
        let mut conversion = state.conversion.lock();
        if conversion.repaint_active {
            continue;
        }
        if conversion
            .displayed_source
            .is_some_and(|source| source.decoder_session_slot == decoder_session_slot)
        {
            if let Some(source) = conversion.displayed_source.take() {
                release_displayed_source(source);
                return true;
            }
        }
    }
    false
}

fn video_conversion_ticks_to_micros(ticks: u64) -> u64 {
    ((ticks as u128).saturating_mul(1_000_000) / trueos_time::TICK_HZ.max(1) as u128) as u64
}

fn should_log_video_conversion_error() -> bool {
    let now = Instant::now().as_ticks().max(1);
    loop {
        let previous = VIDEO_CONVERSION_LAST_ERROR_LOG_TICK.load(Ordering::Acquire);
        if previous != 0 && now.saturating_sub(previous) < VIDEO_CONVERSION_ERROR_LOG_INTERVAL_TICKS
        {
            return false;
        }
        if VIDEO_CONVERSION_LAST_ERROR_LOG_TICK
            .compare_exchange_weak(previous, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

fn log_video_conversion_backpressure(
    phase: &str,
    playback_frame: usize,
    report: DecodedVideoConversionReport,
    worker_online: bool,
) {
    if phase == "enqueue" {
        // A full two-picture ahead queue is ordinary flow control. Preserve
        // its counters without consuming the error log budget or classifying
        // every correctly paced stream as a hardware failure.
        return;
    }
    if !should_log_video_conversion_error() {
        return;
    }
    crate::log_error!(
        target: "ui4";
        "ui4 video-conversion backpressure generation={} phase={} playback_frame={} queued={} completed={} outstanding={} cap={} handoff_wait_events={} rgba_buffer_wait_events={} rcs_submit_wait_events={} worker_online={} policy=wait-ordered-no-drop rate_limit_ms=10000\n",
        report.generation,
        phase,
        playback_frame,
        report.queued,
        report.completed,
        report.queued.saturating_sub(report.completed),
        VIDEO_CONVERSION_OUTSTANDING_CAP,
        report.backpressure_events,
        report.rgba_buffer_wait_events,
        report.rcs_submit_wait_events,
        worker_online as u8,
    );
}

/// Start a fresh accounting batch without changing the broker Frame/window.
/// Loop playback calls this only after the prior batch drained completely.
pub(crate) fn begin_decoded_nv12_conversion_batch(session: VideoPlaybackSession) -> bool {
    let (reset, stale_source) = {
        let mut state = session.state().conversion.lock();
        let reset = state.reset_batch();
        let stale_source = if reset {
            state.displayed_source.take()
        } else {
            None
        };
        if reset {
            state.clock.set_paused(
                session.state().paused.load(Ordering::Acquire),
                Instant::now().as_ticks(),
            );
            crate::log_info!(
                target: "ui4";
                "ui4 video-conversion batch generation={} worker=independent-rcs presenter=independent-pts ordered=1 outstanding_cap={} no_drop=1 decoder_surface_release=publication-after-rcs-completion worker_online={}\n",
                state.generation,
                VIDEO_CONVERSION_OUTSTANDING_CAP,
                state.online as u8,
            );
        }
        (reset, stale_source)
    };
    if let Some(source) = stale_source {
        release_displayed_source(source);
    }
    reset
}

/// Hand one decoder-retired NV12 surface to the independent RCS conversion
/// worker. Capacity is deliberately bounded; saturation waits and reports an
/// error at most once per ten seconds, never discarding or replacing a frame.
pub(crate) async fn enqueue_decoded_nv12_stream_frame(
    session: VideoPlaybackSession,
    source: DecodedNv12Source,
    playback_frame: usize,
    presentation_ticks: u64,
) -> bool {
    if !valid_source(source) || session.is_cancelled() {
        return false;
    }
    let mut backpressure_counted = false;
    loop {
        let (enqueued, report, worker_online) = {
            let mut state = session.state().conversion.lock();
            let outstanding = state.outstanding();
            if outstanding < VIDEO_CONVERSION_OUTSTANDING_CAP {
                let generation = state.generation;
                state.queued = state.queued.saturating_add(1);
                let order = state.queued;
                state.queue.push_back(DecodedVideoConversionRequest {
                    session,
                    generation,
                    order,
                    playback_frame,
                    enqueued_tick: Instant::now().as_ticks(),
                    presentation_ticks,
                    source,
                });
                state.max_outstanding = state.max_outstanding.max(state.outstanding());
                (true, state.report(), state.online)
            } else {
                if !backpressure_counted {
                    state.backpressure_events = state.backpressure_events.saturating_add(1);
                    backpressure_counted = true;
                }
                (false, state.report(), state.online)
            }
        };
        if enqueued {
            return true;
        }
        log_video_conversion_backpressure("enqueue", playback_frame, report, worker_online);
        Timer::after(Duration::from_millis(1)).await;
        if session.is_cancelled() {
            return false;
        }
    }
}

/// Wait for all conversion requests in the current batch. This is used at IDR
/// reuse boundaries and once at EOS; it does not reset cumulative accounting.
pub(crate) async fn wait_decoded_nv12_conversion_idle(
    session: VideoPlaybackSession,
) -> DecodedVideoConversionReport {
    loop {
        let (idle, report, worker_online, stale_source) = {
            let mut state = session.state().conversion.lock();
            let idle = state.active == 0
                && !state.repaint_active
                && state.queue.is_empty()
                && state.ready.is_empty()
                && state.outstanding() == 0
                && (session.is_cancelled() || state.awaiting_latch.is_none());
            let stale_source = if idle { state.displayed_source.take() } else { None };
            (idle, state.report(), state.online, stale_source)
        };
        if let Some(source) = stale_source {
            release_displayed_source(source);
        }
        if idle {
            return report;
        }
        if !worker_online {
            log_video_conversion_backpressure("drain-worker-offline", 0, report, worker_online);
        }
        Timer::after(Duration::from_millis(1)).await;
    }
}

fn take_decoded_video_conversion_request() -> Option<DecodedVideoConversionRequest> {
    let start = VIDEO_CONVERSION_NEXT_SESSION.fetch_add(1, Ordering::Relaxed) as usize;
    for offset in 0..VIDEO_PLAYBACK_SESSIONS {
        let mut state = VIDEO_SESSIONS[(start + offset) % VIDEO_PLAYBACK_SESSIONS]
            .conversion
            .lock();
        let target = VIDEO_SESSIONS[(start + offset) % VIDEO_PLAYBACK_SESSIONS]
            .texture_target
            .load(Ordering::Acquire);
        // A held texture must not occupy either shared conversion lane. Admit
        // only one request per texture stream, and only with destination room.
        if target != 0
            && (state.active != 0 || !crate::r::services::video_service::conversion_ready(target))
        {
            continue;
        }
        if let Some(request) = state.queue.pop_front() {
            state.active += 1;
            return Some(request);
        }
    }
    None
}

fn complete_decoded_video_conversion(
    request: DecodedVideoConversionRequest,
    outcome: DecodedVideoConversionOutcome,
    elapsed_ticks: u64,
) {
    let mut state = request.session.state().conversion.lock();
    if state.generation == request.generation {
        state.completed = state.completed.saturating_add(1);
        if outcome.published {
            state.published = state.published.saturating_add(1);
        } else if state.first_failure_frame == 0 && !request.session.is_cancelled() {
            state.first_failure_frame = request.playback_frame;
            state.first_failure_error = VIDEO_CONVERSION_PRESENT_ERROR;
        }
        state.total_conversion_ticks = state.total_conversion_ticks.saturating_add(elapsed_ticks);
        state.max_conversion_ticks = state.max_conversion_ticks.max(elapsed_ticks);
        state.probe.record(outcome.probe);
    }
}

#[trueos_executor::task(pool_size = 2)]
pub(crate) async fn ui4_video_conversion_service_task(worker_slot: u32, lane: u8) {
    for session in &VIDEO_SESSIONS {
        session.conversion.lock().online = true;
    }
    crate::log_info!(
        target: "ui4";
        "ui4 video-conversion worker online producer=decoded-nv12 consumer=broker-rgba engine=guc-rcs assigned_slot={} current_slot={} lane={} lanes={} ordered=1 outstanding_cap={} rcs_queue_depth={} no_drop=1 backpressure=wait error_rate_limit_ms=10000\n",
        worker_slot,
        crate::percpu::current_slot(),
        lane,
        VIDEO_CONVERSION_OUTSTANDING_CAP,
        VIDEO_CONVERSION_OUTSTANDING_CAP,
        crate::intel::gpgpu::UI4_COMPOSITOR_RCS_JOB_SLOTS,
    );
    loop {
        poll_decoded_video_player_input();
        if let Some((session, source)) = take_paused_video_repaint_request() {
            repaint_displayed_video_frame(session, source).await;
            continue;
        }
        let Some(request) = take_decoded_video_conversion_request() else {
            // Both cooperative lanes poll the bounded queue. A single-waker
            // signal would let one lane replace the other's waiter.
            Timer::after(Duration::from_millis(1)).await;
            continue;
        };
        let started = Instant::now();
        let mut outcome = loop {
            let outcome = convert_prepare_decoded_nv12_stream_frame(request).await;
            if !outcome.retry_resize || request.session.is_cancelled() {
                break outcome;
            }
            // Keep the exact decoder picture pinned while a newer geometry
            // supersedes this conversion. A resize never drops a picture or
            // turns an expected stale transaction into a playback failure.
        };
        let finished = Instant::now();
        let elapsed_ticks = finished.saturating_duration_since(started).as_ticks();
        outcome.probe.queue_wait_us = video_conversion_ticks_to_micros(
            started.as_ticks().saturating_sub(request.enqueued_tick),
        );
        outcome.probe.end_to_end_us = video_conversion_ticks_to_micros(
            finished.as_ticks().saturating_sub(request.enqueued_tick),
        );
        // RCS is retired. Move the bounded RGBA lease to the presenter instead
        // of occupying either shared conversion lane while waiting for PTS.
        // Retain the source pin until publication so a stale resize can retry
        // the same picture, even if its PTS wait spans a decoder IDR.
        let mut state = request.session.state().conversion.lock();
        state.active = state.active.saturating_sub(1);
        state.ready.push(ReadyVideoConversion {
            request,
            outcome,
            conversion_ticks: elapsed_ticks,
            ready_tick: finished.as_ticks(),
            presentation_deadline: None,
        });
        VIDEO_PRESENTATION_WAKE.signal(());
    }
}

fn take_paused_video_repaint_request() -> Option<(VideoPlaybackSession, DecodedNv12Source)> {
    for (slot, state) in VIDEO_SESSIONS.iter().enumerate() {
        if state.cancelled.load(Ordering::Acquire)
            || !state.occupied.load(Ordering::Acquire)
            || state.texture_target.load(Ordering::Acquire) != 0
        {
            continue;
        }
        let generation = state.generation.load(Ordering::Acquire);
        let mut conversion = state.conversion.lock();
        if conversion.repaint_needed
            && !conversion.repaint_active
            && (state.paused.load(Ordering::Acquire)
                || (conversion.queue.is_empty() && conversion.active == 0))
            && let Some(source) = conversion.displayed_source
        {
            conversion.repaint_needed = false;
            conversion.repaint_active = true;
            return Some((VideoPlaybackSession { slot, generation }, source));
        }
    }
    None
}

async fn repaint_displayed_video_frame(session: VideoPlaybackSession, source: DecodedNv12Source) {
    let request = DecodedVideoConversionRequest {
        session,
        generation: 0,
        order: 0,
        playback_frame: 0,
        enqueued_tick: Instant::now().as_ticks(),
        presentation_ticks: 0,
        source,
    };
    let mut published_frame = None;
    loop {
        if session.is_cancelled() {
            break;
        }
        let mut outcome = convert_prepare_decoded_nv12_stream_frame(request).await;
        if outcome.retry_resize {
            continue;
        }
        let Some(prepared) = outcome.ready.take() else {
            break;
        };
        let still_current = !session.is_cancelled()
            && session
                .state()
                .conversion
                .lock()
                .displayed_source
                .is_some_and(|cur| cur.decode_sequence == source.decode_sequence);
        if !still_current {
            discard_prepared_video_frame(prepared);
            break;
        }
        match prepared {
            PreparedVideoFrame::Window(window) => {
                let frame = window.stream.frame;
                let retry = publish_prepared_video_window(request, window, outcome.probe);
                if retry.retry_resize {
                    continue;
                }
                if retry.published {
                    published_frame = Some(frame);
                }
                break;
            }
            PreparedVideoFrame::Texture(texture) => {
                let _ = crate::r::services::video_service::finish_conversion(texture, false);
                break;
            }
        }
    }
    let stale_source = {
        let state = session.state();
        let mut conversion = state.conversion.lock();
        conversion.repaint_active = false;
        if let Some(frame) = published_frame
            && conversion
                .awaiting_latch
                .is_some_and(|pending| pending.publication.frame != frame)
        {
            conversion.awaiting_latch = None;
        }
        if session.is_cancelled() {
            conversion.displayed_source.take()
        } else {
            None
        }
    };
    if let Some(source) = stale_source {
        release_displayed_source(source);
    }
}

/// Select only the next presentation-ordered ready allocation. Returning None
/// retains every write/source lease. The caller sleeps until an exact PTS or
/// latch-expiry deadline, or a state-change signal.
fn take_ready_video_conversion(
    conversion: &mut DecodedVideoConversionState,
    now: u64,
    next_wake: &mut Option<u64>,
) -> Option<ReadyVideoConversion> {
    if conversion.awaiting_latch.is_some_and(|pending| {
        super::video_presentation_timing::latch_wait_expired(
            now,
            pending.published_tick,
            VIDEO_LATCH_WAIT_LIMIT_TICKS,
        )
    }) {
        // Hidden/occluded windows, missing planes or display loss
        // must not hold playback or its EOS drain indefinitely.
        // Expiry is never reported as a confirmed scanout.
        conversion.awaiting_latch = None;
        conversion.latch_wait_expirations = conversion.latch_wait_expirations.saturating_add(1);
    }
    if let Some(pending) = conversion.awaiting_latch {
        let expires = pending
            .published_tick
            .saturating_add(VIDEO_LATCH_WAIT_LIMIT_TICKS);
        *next_wake = Some(next_wake.map_or(expires, |next| next.min(expires)));
    }
    let expected = conversion.completed.saturating_add(1);
    let Some(index) = conversion
        .ready
        .iter()
        .position(|ready| ready.request.order == expected)
    else {
        return None;
    };
    let request = conversion.ready[index].request;
    if !request.session.is_cancelled() && conversion.ready[index].outcome.ready.is_some() {
        let prior_pending = conversion.awaiting_latch.is_some();
        let Some(deadline) = conversion.clock.deadline(
            now.saturating_add(VIDEO_PUBLICATION_LEAD_TICKS),
            request.presentation_ticks,
            prior_pending,
        ) else {
            return None;
        };
        let publish_at = super::video_presentation_timing::publication_deadline(
            deadline,
            VIDEO_PUBLICATION_LEAD_TICKS,
        );
        if now < publish_at {
            *next_wake = Some(next_wake.map_or(publish_at, |next| next.min(publish_at)));
            return None;
        }
        conversion.ready[index].presentation_deadline = Some(deadline);
        let wait_ticks = publish_at.saturating_sub(conversion.ready[index].ready_tick);
        if wait_ticks != 0 {
            conversion.presentation_waited_frames += 1;
            conversion.presentation_wait_ticks = conversion
                .presentation_wait_ticks
                .saturating_add(wait_ticks);
        }
        let late_ticks = now.saturating_sub(publish_at);
        if late_ticks != 0 {
            conversion.publication_late_frames += 1;
            conversion.max_publication_late_ticks =
                conversion.max_publication_late_ticks.max(late_ticks);
        }
    }
    Some(conversion.ready.remove(index))
}

/// A separate presenter owns all PTS waits. It sleeps without a timer while
/// idle/paused and never occupies either shared RCS conversion worker.
#[trueos_executor::task]
pub(crate) async fn ui4_video_presentation_service_task() {
    use core::{
        future::{Future, poll_fn},
        pin::pin,
        task::Poll,
    };
    loop {
        let mut next_wake = None;
        let mut progressed = false;
        for state in &VIDEO_SESSIONS {
            let ready = take_ready_video_conversion(
                &mut state.conversion.lock(),
                Instant::now().as_ticks(),
                &mut next_wake,
            );
            if let Some(ready) = ready {
                present_ready_video_conversion(ready);
                progressed = true;
            }
        }
        if progressed {
            continue;
        }
        if let Some(deadline) = next_wake {
            let mut changed = pin!(VIDEO_PRESENTATION_WAKE.wait());
            let mut timer = pin!(Timer::at(Instant::from_ticks(deadline)));
            poll_fn(|cx| {
                if changed.as_mut().poll(cx).is_ready() || timer.as_mut().poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        } else {
            VIDEO_PRESENTATION_WAKE.wait().await;
        }
    }
}

fn discard_prepared_video_frame(prepared: PreparedVideoFrame) {
    match prepared {
        PreparedVideoFrame::Window(window) => {
            let _ = cancel_frame_buffer(window.write);
            // The staged replacement's guard retires it after the write lease.
        }
        PreparedVideoFrame::Texture(texture) => {
            crate::r::services::video_service::finish_conversion(texture, false);
        }
    }
}

fn present_ready_video_conversion(mut ready: ReadyVideoConversion) {
    let request = ready.request;
    let session = request.session;
    let mut publication = None;
    if let Some(prepared) = ready.outcome.ready.take() {
        if session.is_cancelled() {
            discard_prepared_video_frame(prepared);
        } else {
            ready.outcome = match prepared {
                PreparedVideoFrame::Window(window) => {
                    publication = Some(VideoPublication {
                        frame: window.write.frame,
                        buffer_index: window.write.buffer_index,
                        producer_release_sequence: window.release.sequence(),
                    });
                    publish_prepared_video_window(request, window, ready.outcome.probe)
                }
                PreparedVideoFrame::Texture(texture) => {
                    let published = crate::r::services::video_service::finish_conversion(texture, true);
                    if published {
                        session.did_publish();
                    }
                    ready.outcome.probe.finish(published)
                }
            };
        }
    }
    if ready.outcome.retry_resize && !session.is_cancelled() {
        // PTS waits can span a resize. The request still owns its bounded
        // decoder pin, so retry this exact ordered picture in the new extent.
        session.state().conversion.lock().queue.push_front(request);
        return;
    }
    let release_source = if ready.outcome.published
        && let Some(publication) = publication
    {
        let mut conversion = session.state().conversion.lock();
        // A compositor on another CPU may already have confirmed this buffer
        // between broker publication and this bookkeeping lock.
        if conversion.last_latched == Some(publication) {
            conversion.latched = conversion.latched.saturating_add(1);
            conversion.max_latch_observe_late_ticks = conversion.max_latch_observe_late_ticks.max(
                Instant::now().as_ticks().saturating_sub(
                    ready
                        .presentation_deadline
                        .unwrap_or(Instant::now().as_ticks()),
                ),
            );
        } else {
            conversion.awaiting_latch = Some(PendingVideoPublication {
                publication,
                published_tick: Instant::now().as_ticks(),
                desired_tick: ready
                    .presentation_deadline
                    .unwrap_or(Instant::now().as_ticks()),
            });
        }
        if !session.is_cancelled() {
            conversion.displayed_source.replace(request.source)
        } else {
            Some(request.source)
        }
    } else {
        Some(request.source)
    };
    if let Some(source) = release_source {
        release_displayed_source(source);
    }
    ready.outcome.probe.end_to_end_us = video_conversion_ticks_to_micros(
        Instant::now()
            .as_ticks()
            .saturating_sub(request.enqueued_tick),
    );
    complete_decoded_video_conversion(request, ready.outcome, ready.conversion_ticks);
}

/// Called only after an actual compositor display transaction crossed its
/// SURFLIVE boundary. Frame/buffer identity survives intervening window moves
/// and resize serial changes; publication alone never increments this count.
pub(super) fn decoded_video_frame_latched(
    frame: FrameHandle,
    buffer_index: u8,
    producer_release_sequence: u64,
) {
    let publication = VideoPublication {
        frame,
        buffer_index,
        producer_release_sequence,
    };
    for state in &VIDEO_SESSIONS {
        let owns_frame = state
            .stream
            .lock()
            .as_ref()
            .is_some_and(|stream| stream.frame == frame);
        let mut conversion = state.conversion.lock();
        let pending = conversion
            .awaiting_latch
            .filter(|pending| pending.publication == publication);
        if owns_frame || pending.is_some() {
            conversion.last_latched = Some(publication);
            if let Some(pending) = pending {
                conversion.awaiting_latch = None;
                conversion.latched = conversion.latched.saturating_add(1);
                VIDEO_PRESENTATION_WAKE.signal(());
                conversion.max_latch_observe_late_ticks =
                    conversion.max_latch_observe_late_ticks.max(
                        Instant::now()
                            .as_ticks()
                            .saturating_sub(pending.desired_tick),
                    );
            }
        }
    }
}

/// Reserve a decoded-video slot before asynchronous source discovery. The
/// Frame/window is opened separately after the stream SPS supplies its visible
/// dimensions.
pub(crate) fn reserve_shell_decoded_video_player() -> Option<VideoPlaybackSession> {
    reserve_video_slot(0)
}

fn reserve_video_slot(texture_target: u32) -> Option<VideoPlaybackSession> {
    VIDEO_SESSIONS.iter().enumerate().find_map(|(slot, state)| {
        let mut published = state.audio_published.lock();
        if state.occupied.load(Ordering::Acquire) {
            return None;
        }
        let generation = state.generation.load(Ordering::Relaxed).checked_add(1)?;
        *published = false;
        state.generation.store(generation, Ordering::Release);
        state.cancelled.store(false, Ordering::Release);
        state.paused.store(false, Ordering::Release);
        state.texture_target.store(texture_target, Ordering::Release);
        state.occupied.store(true, Ordering::Release);
        Some(VideoPlaybackSession { slot, generation })
    })
}

/// Open the reserved shell-video Frame/window at the media's visible extent.
/// No placeholder is published: the first visible buffer remains a fully
/// converted and GuC-released decoded picture.
pub(crate) fn open_shell_decoded_video_player(
    session: VideoPlaybackSession,
    width: u32,
    height: u32,
) -> bool {
    if session.is_cancelled()
        || !super::video_frame_extent_admitted(width, height)
        || session.state().stream.lock().is_some()
    {
        return false;
    }
    let spec = DecodedVideoFrameSpec {
        coded_width: width,
        coded_height: height,
        visible_width: width,
        visible_height: height,
    };
    let Some(stream) = create_stream(spec, width, height, session.slot) else {
        return false;
    };
    *session.state().stream.lock() = Some(stream);
    crate::log_info!(target: "intel-media";
        "ui4 video-player initialized slot={} generation={} window={} frame={} media_visible={}x{} sessions=3\n",
        session.slot, session.generation, stream.window.raw(), stream.frame.raw(), width, height);
    true
}

fn poll_decoded_video_player_input() {
    reap_retired_video_frames();
    for event in take_owner_input_events(VIDEO_OWNER) {
        match event {
            Ui4InputEvent::Pan(event) => pan_video_viewport(event),
            Ui4InputEvent::Pointer(event) if event.wheel != 0 => {
                zoom_video_viewport(event.window, event.wheel);
            }
            Ui4InputEvent::Keyboard(event)
                if event.event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
                    && event.event.key_code == crate::r::keyboard::KEYBOARD_KEY_SPACE
                    && event.event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS != 0 =>
            {
                toggle_video_playback_pause(event.window);
            }
            // Queue an immediate repaint for paused sessions; active playback
            // already converts the next picture against the live placement.
            Ui4InputEvent::Resize(event) => request_video_resize_repaint(event.window),
            _ => {}
        }
    }
}

fn request_video_resize_repaint(window: WindowId) {
    for state in &VIDEO_SESSIONS {
        let matches_window = state
            .stream
            .lock()
            .as_ref()
            .is_some_and(|stream| stream.window == window);
        if matches_window {
            state.conversion.lock().repaint_needed = true;
            return;
        }
    }
}

fn zoom_video_viewport(window: WindowId, wheel: i16) {
    let delta = i32::from(wheel.signum());
    if delta == 0 {
        return;
    }
    for state in &VIDEO_SESSIONS {
        let changed = {
            let mut slot = state.stream.lock();
            let Some(stream) = slot.as_mut() else {
                continue;
            };
            if stream.window != window {
                continue;
            }
            let old_step = stream.zoom_step;
            let new_step =
                (i32::from(old_step) + delta).clamp(0, i32::from(VIDEO_ZOOM_MAX_STEP)) as u8;
            if new_step == old_step {
                return;
            }
            stream.pan_x = zoom_axis_pan(
                stream.visible_width,
                stream.frame_width,
                stream.pan_x,
                old_step,
                new_step,
            );
            stream.pan_y = zoom_axis_pan(
                stream.visible_height,
                stream.frame_height,
                stream.pan_y,
                old_step,
                new_step,
            );
            stream.zoom_step = new_step;
            true
        };
        if changed {
            state.conversion.lock().repaint_needed = true;
            return;
        }
    }
}

fn toggle_video_playback_pause(window: WindowId) {
    for (slot, state) in VIDEO_SESSIONS.iter().enumerate() {
        let session = {
            let stream = state.stream.lock();
            if !stream.as_ref().is_some_and(|stream| stream.window == window) {
                continue;
            }
            VideoPlaybackSession {
                slot,
                generation: state.generation.load(Ordering::Acquire),
            }
        };
        let paused = !state.paused.load(Ordering::Acquire);
        session.set_paused(paused);
        crate::log_info!(target: "ui4";
            "ui4 video-player playback-toggle slot={} window={} state={} input=space selected-frame=1\n",
            slot + 1,
            window.raw(),
            if paused { "paused" } else { "playing" },
        );
        return;
    }
}

fn pan_video_viewport(event: super::Ui4PanEvent) {
    for state in &VIDEO_SESSIONS {
        let (matched, moved) = {
            let mut slot = state.stream.lock();
            let Some(stream) = slot.as_mut() else {
                continue;
            };
            if event.window != stream.window {
                continue;
            }
            let moved = match event.phase {
                super::Ui4PanPhase::Begin => {
                    stream.active_pan_source = Some(event.source);
                    false
                }
                super::Ui4PanPhase::Update if stream.active_pan_source == Some(event.source) => {
                    let max_x = video_zoom_scaled_extent(stream.visible_width, stream.zoom_step)
                        .saturating_sub(stream.frame_width);
                    let max_y = video_zoom_scaled_extent(stream.visible_height, stream.zoom_step)
                        .saturating_sub(stream.frame_height);
                    let next_x = move_crop_origin(stream.pan_x, event.dx, max_x);
                    let next_y = move_crop_origin(stream.pan_y, event.dy, max_y);
                    let changed = next_x != stream.pan_x || next_y != stream.pan_y;
                    stream.pan_x = next_x;
                    stream.pan_y = next_y;
                    changed
                }
                super::Ui4PanPhase::End if stream.active_pan_source == Some(event.source) => {
                    stream.active_pan_source = None;
                    crate::log_info!(
                        target: "ui4";
                        "ui4 video-player pan ended window={} native={}x{} viewport={}x{} crop_origin={},{} zoom_step={}\n",
                        stream.window.raw(),
                        stream.visible_width,
                        stream.visible_height,
                        stream.frame_width,
                        stream.frame_height,
                        stream.pan_x,
                        stream.pan_y,
                        stream.zoom_step,
                    );
                    false
                }
                _ => false,
            };
            (true, moved)
        };
        if moved {
            state.conversion.lock().repaint_needed = true;
        }
        if matched {
            return;
        }
    }
}

fn move_crop_origin(origin: u32, drag_delta: i32, maximum: u32) -> u32 {
    (i64::from(origin) - i64::from(drag_delta)).clamp(0, i64::from(maximum)) as u32
}

fn stage_video_resize(
    stream: &mut VideoStream,
) -> Result<(RetireVideoFrame, WindowPlacement, u64), super::WindowBrokerError> {
    let (placement, epoch) = super::window_resize_state(VIDEO_OWNER, stream.window)?;
    let mut replacement = RetireVideoFrame(None);
    if (placement.width, placement.height) != (stream.frame_width, stream.frame_height) {
        let Ok(frame) = create_video_frame(placement.width, placement.height) else {
            // Memory pressure or an unsupported target must not stop playback.
            // Keep updating the committed frame and retry on the next picture.
            return Ok((replacement, placement, epoch));
        };
        replacement.0 = Some(frame);
        stream.frame = frame;
        stream.frame_width = placement.width;
        stream.frame_height = placement.height;
        stream.pan_x = stream.pan_x.min(
            video_zoom_scaled_extent(stream.visible_width, stream.zoom_step)
                .saturating_sub(stream.frame_width),
        );
        stream.pan_y = stream.pan_y.min(
            video_zoom_scaled_extent(stream.visible_height, stream.zoom_step)
                .saturating_sub(stream.frame_height),
        );
    }
    Ok((replacement, placement, epoch))
}

fn publish_video_conversion(
    live: &mut VideoStream,
    rendered: VideoStream,
    replacement: &mut RetireVideoFrame,
    placement: WindowPlacement,
    resize_epoch: u64,
) -> Result<u64, super::WindowBrokerError> {
    if replacement.0.is_some() {
        let serial = super::commit_window_frame_replacement(
            VIDEO_OWNER,
            rendered.window,
            rendered.frame,
            placement,
            resize_epoch,
            DamageRect::FULL,
        )?;
        // Retirement waits for any other conversion lease and SURFLIVE.
        // Preserve pan and zoom input that arrived while the GPU was converting.
        replacement.0 = Some(live.frame);
        live.frame = rendered.frame;
        live.frame_width = rendered.frame_width;
        live.frame_height = rendered.frame_height;
        live.pan_x = live.pan_x.min(
            video_zoom_scaled_extent(live.visible_width, live.zoom_step)
                .saturating_sub(live.frame_width),
        );
        live.pan_y = live.pan_y.min(
            video_zoom_scaled_extent(live.visible_height, live.zoom_step)
                .saturating_sub(live.frame_height),
        );
        Ok(serial)
    } else if live.frame != rendered.frame || live.zoom_step != rendered.zoom_step {
        // The preceding lane committed a replacement or zoom changed while this
        // lane rendered. Reconvert this exact pinned picture against live state.
        Err(super::WindowBrokerError::StaleResize)
    } else {
        publish_window_frame(VIDEO_OWNER, rendered.window, DamageRect::FULL)
    }
}

// A staged allocation must retire on every early return, including cancelled
// playback and superseded resize epochs, after accepted GPU reads complete.
struct RetireVideoFrame(Option<FrameHandle>);

impl Drop for RetireVideoFrame {
    fn drop(&mut self) {
        if let Some(frame) = self.0 {
            retire_video_frame(frame);
        }
    }
}

fn retire_video_frame(frame: FrameHandle) {
    match destroy_frame(frame) {
        Ok(()) | Err(super::FramePoolError::InvalidHandle) => {}
        Err(super::FramePoolError::Busy) => {
            let mut retired = VIDEO_RETIRED_FRAMES.lock();
            if !retired.contains(&frame) {
                retired.push(frame);
            }
        }
        Err(error) => crate::log_warn!(
            target: "ui4";
            "ui4 video-frame retire abandoned frame={} error={:?}\n",
            frame.raw(),
            error,
        ),
    }
}

fn reap_retired_video_frames() {
    VIDEO_RETIRED_FRAMES
        .lock()
        .retain(|frame| matches!(destroy_frame(*frame), Err(super::FramePoolError::Busy)));
}

/// Worker-side conversion of one decoder picture into an exact UI4 RGBA
/// backbuffer. The caller is the dedicated RCS service, never the VDBOX
/// playback loop. It returns after the GuC read of NV12 has retired. The timed
/// presenter owns its completed RGBA write lease until PTS; display SURFLIVE
/// remains independently owned by UI4.
async fn convert_prepare_decoded_nv12_stream_frame(
    request: DecodedVideoConversionRequest,
) -> DecodedVideoConversionOutcome {
    let session = request.session;
    let source = request.source;
    let playback_frame = request.playback_frame;
    let reason = "independent-rcs-worker";
    let mut probe = DecodedVideoConversionProbeSample::default();
    let bind_layout_started = Instant::now();
    if !valid_source(source) || session.is_cancelled() {
        probe.bind_layout_us =
            video_conversion_ticks_to_micros(bind_layout_started.elapsed().as_ticks());
        return probe.finish(false);
    }
    let target = session.state().texture_target.load(Ordering::Acquire);
    if target != 0 {
        let converted = crate::r::services::video_service::convert(target, session, source).await;
        let mut outcome = probe.finish(false);
        outcome.ready = converted.map(PreparedVideoFrame::Texture);
        return outcome;
    }
    // Shell-driven playback owns the same application window as boot playback;
    // drain its broker queue at frame cadence so move/resize/pan never depends
    // on the boot-only pause gate.
    poll_decoded_video_player_input();
    let Some(mut stream) = bind_decoded_source_stream(
        session,
        DecodedVideoFrameSpec::from_nv12_source(source),
        reason,
    ) else {
        probe.bind_layout_us =
            video_conversion_ticks_to_micros(bind_layout_started.elapsed().as_ticks());
        return probe.finish(false);
    };
    let (replacement, placement, resize_epoch) = match stage_video_resize(&mut stream) {
        Ok(staged) => staged,
        Err(_) => return probe.finish(false),
    };
    let Some(zoom_layout) = zoomed_viewport_layout(
        stream.visible_width,
        stream.visible_height,
        stream.frame_width,
        stream.frame_height,
        stream.pan_x,
        stream.pan_y,
        stream.zoom_step,
    ) else {
        probe.bind_layout_us =
            video_conversion_ticks_to_micros(bind_layout_started.elapsed().as_ticks());
        return probe.finish(false);
    };
    let layout = zoom_layout.native;
    probe.bind_layout_us =
        video_conversion_ticks_to_micros(bind_layout_started.elapsed().as_ticks());

    let rgba_acquire_started = Instant::now();
    let mut rgba_buffer_wait_counted = false;
    let mut ownership_at_first_busy = None;
    let write = loop {
        if session.is_cancelled() {
            return probe.finish(false);
        }
        match acquire_frame_buffer(stream.frame) {
            Ok(write) => break write,
            Err(super::FramePoolError::Busy) => {
                // Buffer reuse is driven directly by the compositor releasing
                // a non-front RGBA read lease after SURFLIVE. No decoder pixels
                // are copied, replaced, or published while ownership is busy.
                if ownership_at_first_busy.is_none() {
                    ownership_at_first_busy =
                        super::frame_buffer_ownership_probe(stream.frame).ok();
                }
                let (report, worker_online) = {
                    let mut state = session.state().conversion.lock();
                    if !rgba_buffer_wait_counted {
                        state.rgba_buffer_wait_events =
                            state.rgba_buffer_wait_events.saturating_add(1);
                        rgba_buffer_wait_counted = true;
                    }
                    (state.report(), state.online)
                };
                log_video_conversion_backpressure(
                    "frame-buffer-busy",
                    playback_frame,
                    report,
                    worker_online,
                );
                // Two conversion lanes may wait simultaneously, while the
                // frame-pool notification is intentionally single-waker.
                Timer::after(Duration::from_millis(1)).await;
            }
            Err(super::FramePoolError::InvalidHandle)
                if session
                    .state()
                    .stream
                    .lock()
                    .as_ref()
                    .is_some_and(|live| live.frame != stream.frame) =>
            {
                let mut outcome = probe.finish(false);
                outcome.retry_resize = true;
                return outcome;
            }
            Err(error) => {
                crate::log_warn!(target: "ui4";
                    "ui4 video-frame acquire failed reason={} error={:?}\n", reason, error,
                );
                probe.rgba_acquire_us =
                    video_conversion_ticks_to_micros(rgba_acquire_started.elapsed().as_ticks());
                return probe.finish(false);
            }
        }
    };
    probe.rgba_acquire_us =
        video_conversion_ticks_to_micros(rgba_acquire_started.elapsed().as_ticks());
    let ownership_after_acquire = super::frame_buffer_ownership_probe(stream.frame).ok();
    let start_buffer_count = ownership_at_first_busy.map_or(0, |state| state.buffer_count);
    let start_front = ownership_at_first_busy
        .and_then(|state| state.front_buffer)
        .map_or(u8::MAX, |index| index);
    let start_acquired_mask = ownership_at_first_busy.map_or(0, |state| state.acquired_mask);
    let start_reader_mask = ownership_at_first_busy.map_or(0, |state| state.reader_mask);
    let start_readers =
        ownership_at_first_busy.map_or([0u16; VIDEO_RGBA_BUFFER_COUNT], |state| state.readers);
    let end_front = ownership_after_acquire
        .and_then(|state| state.front_buffer)
        .map_or(u8::MAX, |index| index);
    let end_acquired_mask = ownership_after_acquire.map_or(0, |state| state.acquired_mask);
    let end_reader_mask = ownership_after_acquire.map_or(0, |state| state.reader_mask);
    let end_readers =
        ownership_after_acquire.map_or([0u16; VIDEO_RGBA_BUFFER_COUNT], |state| state.readers);
    crate::log_trace!(target: "ui4";
        "ui4 video-surface-lifecycle event=rgba-acquired playback_frame={} decode_seq={} frame={} buffer={} busy={} wait_us={} observed_ns={} start_buffers={} start_front={} start_acquired_mask=0x{:X} start_reader_mask=0x{:X} start_readers={:?} end_front={} end_acquired_mask=0x{:X} end_reader_mask=0x{:X} end_readers={:?} probe=lock-consistent-snapshots ownership_unchanged=1\n",
        playback_frame,
        source.decode_sequence,
        stream.frame.raw(),
        write.buffer_index,
        rgba_buffer_wait_counted as u8,
        probe.rgba_acquire_us,
        crate::chronos::monotonic_nanos(),
        start_buffer_count,
        start_front,
        start_acquired_mask,
        start_reader_mask,
        start_readers,
        end_front,
        end_acquired_mask,
        end_reader_mask,
        end_readers,
    );

    let surface_prepare_started = Instant::now();
    let destination = match gpgpu_rgba_surface(write) {
        Ok(surface) => surface,
        Err(error) => {
            let _ = cancel_frame_buffer(write);
            crate::log_warn!(target: "ui4";
                "ui4 video-frame destination unavailable frame={} buffer={} error={:?} reason={}\n",
                stream.frame.raw(), write.buffer_index, error, reason,
            );
            probe.surface_prepare_us =
                video_conversion_ticks_to_micros(surface_prepare_started.elapsed().as_ticks());
            return probe.finish(false);
        }
    };
    let pitch_bytes = match u32::try_from(source.pitch_bytes) {
        Ok(pitch) => pitch,
        Err(_) => {
            let _ = cancel_frame_buffer(write);
            probe.surface_prepare_us =
                video_conversion_ticks_to_micros(surface_prepare_started.elapsed().as_ticks());
            return probe.finish(false);
        }
    };
    let uv_offset = match u32::try_from(source.uv_offset) {
        Ok(offset) => offset,
        Err(_) => {
            let _ = cancel_frame_buffer(write);
            probe.surface_prepare_us =
                video_conversion_ticks_to_micros(surface_prepare_started.elapsed().as_ticks());
            return probe.finish(false);
        }
    };
    let Some(native_source) = crate::intel::gpgpu::GpgpuNv12Tile64Surface::new(
        source.phys,
        source.gpu,
        source.byte_len,
        source.width,
        source.height,
        pitch_bytes,
        uv_offset,
    ) else {
        let _ = cancel_frame_buffer(write);
        crate::log_warn!(target: "ui4";
            "ui4 video-frame native source rejected frame={} decode_seq={} media_gpu=0x{:X} reason={}\n",
            stream.frame.raw(), source.decode_sequence, source.gpu, reason,
        );
        probe.surface_prepare_us =
            video_conversion_ticks_to_micros(surface_prepare_started.elapsed().as_ticks());
        return probe.finish(false);
    };
    probe.surface_prepare_us =
        video_conversion_ticks_to_micros(surface_prepare_started.elapsed().as_ticks());

    let rcs_queue_started = Instant::now();
    let mut rcs_submit_wait_counted = false;
    let submission = loop {
        if session.is_cancelled() {
            let _ = cancel_frame_buffer(write);
            return probe.finish(false);
        }
        match crate::intel::gpgpu::queue_ui4_video_frame_nv12_tile64_to_rgba8(
            native_source,
            destination,
            layout.destination_x,
            layout.destination_y,
            layout.width,
            layout.height,
            layout.source_x,
            layout.source_y,
            source.video_full_range,
            source.matrix_coefficients,
            zoom_layout.zoom_mode,
            zoom_layout.sub_x,
            zoom_layout.sub_y,
        ) {
            Ok(submission) => break submission,
            Err(crate::intel::gpgpu::Ui4CompositorSubmitError::Busy)
            | Err(crate::intel::gpgpu::Ui4CompositorSubmitError::SubmissionRejected) => {
                // The dedicated Frame lease and decoder picture remain pinned
                // until this GuC runtime accepts their exact handoff. GuC
                // admission rejection is transient just like a full local
                // queue; other UI4 producers follow the same retry contract.
                let (report, worker_online) = {
                    let mut state = session.state().conversion.lock();
                    if !rcs_submit_wait_counted {
                        state.rcs_submit_wait_events =
                            state.rcs_submit_wait_events.saturating_add(1);
                        rcs_submit_wait_counted = true;
                    }
                    (state.report(), state.online)
                };
                log_video_conversion_backpressure(
                    "guc-rcs-submit-busy",
                    playback_frame,
                    report,
                    worker_online,
                );
                Timer::after(Duration::from_millis(1)).await;
            }
            Err(error) => {
                let _ = cancel_frame_buffer(write);
                crate::log_warn!(target: "ui4";
                    "ui4 video-frame GuC queue failed frame={} buffer={} decode_seq={} error={:?} reason={}\n",
                    stream.frame.raw(), write.buffer_index, source.decode_sequence, error, reason,
                );
                probe.rcs_queue_us =
                    video_conversion_ticks_to_micros(rcs_queue_started.elapsed().as_ticks());
                return probe.finish(false);
            }
        }
    };
    probe.rcs_queue_us = video_conversion_ticks_to_micros(rcs_queue_started.elapsed().as_ticks());

    let rcs_completion_started = Instant::now();
    let mut completion_failure_logged = false;
    let (release, stats) = loop {
        match crate::intel::gpgpu::poll_ui4_video_frame_submission(submission, destination) {
            crate::intel::gpgpu::Ui4VideoFrameCompletion::Pending => {
                Timer::after(Duration::from_millis(1)).await;
            }
            crate::intel::gpgpu::Ui4VideoFrameCompletion::Complete { stats, release } => {
                break (release, stats);
            }
            crate::intel::gpgpu::Ui4VideoFrameCompletion::Failed => {
                // An accepted request has no cancellation proof. Keep the NV12
                // picture and write lease quarantined instead of permitting
                // either allocation to be reused under unfinished GPU work.
                if !completion_failure_logged {
                    completion_failure_logged = true;
                    crate::log_error!(target: "ui4";
                        "ui4 video-frame GuC completion failed frame={} buffer={} decode_seq={} reason={} action=retain-native-and-write-lease-no-publish log=once\n",
                        stream.frame.raw(), write.buffer_index, source.decode_sequence, reason,
                    );
                }
                Timer::after(Duration::from_millis(1)).await;
            }
        }
    };
    probe.rcs_completion_us =
        video_conversion_ticks_to_micros(rcs_completion_started.elapsed().as_ticks());
    probe.rcs = Some(stats.probe);
    let submit_ms = stats.submit_ms;

    let mut outcome = probe.finish(false);
    outcome.ready = Some(PreparedVideoFrame::Window(PreparedVideoWindow {
        stream,
        replacement,
        placement,
        resize_epoch,
        write,
        release,
        layout,
        destination_gpu: destination.gpu,
        submit_ms,
    }));
    outcome
}

fn publish_prepared_video_window(
    request: DecodedVideoConversionRequest,
    prepared: PreparedVideoWindow,
    mut probe: DecodedVideoConversionProbeSample,
) -> DecodedVideoConversionOutcome {
    let PreparedVideoWindow {
        stream,
        mut replacement,
        placement,
        resize_epoch,
        write,
        release,
        layout,
        destination_gpu,
        submit_ms,
    } = prepared;
    let session = request.session;
    let source = request.source;
    let playback_frame = request.playback_frame;
    let reason = "pts-ready-rgba-presentation";
    // Only the completed RGBA allocation crosses into UI4.
    let publish_started = Instant::now();
    let sequence = VIDEO_PUBLISH_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    let published = match publish_gpgpu_video_frame_buffer(write, release) {
        Ok(published) => published,
        Err(error) => {
            let _ = cancel_frame_buffer(write);
            crate::log_warn!(target: "ui4";
                "ui4 video-frame GPU publish failed frame={} buffer={} error={:?} reason={}\n",
                stream.frame.raw(), write.buffer_index, error, reason,
            );
            probe.publish_us =
                video_conversion_ticks_to_micros(publish_started.elapsed().as_ticks());
            return probe.finish(false);
        }
    };
    let window_serial = match crate::r::services::video_open_service::publish_browser_frame(
        session,
        || {
            let mut slot = session.state().stream.lock();
            let live = slot.as_mut().ok_or(super::WindowBrokerError::Closed)?;
            publish_video_conversion(live, stream, &mut replacement, placement, resize_epoch)
        },
    ) {
        Some(Ok(serial)) => {
            session.did_publish();
            serial
        }
        None => return probe.finish(false),
        Some(Err(super::WindowBrokerError::StaleResize)) => {
            let mut outcome = probe.finish(false);
            outcome.retry_resize = true;
            return outcome;
        }
        Some(Err(error)) => {
            crate::log_warn!(target: "ui4";
                "ui4 video-frame window publish failed frame={} window={} error={:?} reason={} action=close-stream source_release=after-publication\n",
                stream.frame.raw(), stream.window.raw(), error, reason,
            );
            if !session.is_cancelled() {
                let mut state = session.state().conversion.lock();
                if state.first_failure_frame == 0 {
                    state.first_failure_frame = playback_frame;
                    state.first_failure_error = VIDEO_CONVERSION_PRESENT_ERROR;
                }
            }
            let _ = stop_decoded_nv12_stream(session, "window-publish-failed");
            probe.publish_us =
                video_conversion_ticks_to_micros(publish_started.elapsed().as_ticks());
            return probe.finish(false);
        }
    };
    probe.publish_us = video_conversion_ticks_to_micros(publish_started.elapsed().as_ticks());
    crate::log_trace!(target: "ui4";
        "ui4 video-surface-lifecycle event=published playback_frame={} decode_seq={} frame={} buffer={} frame_serial={} window_serial={} producer_release={} observed_ns={} probe=producer-to-display-chain ownership_unchanged=1\n",
        playback_frame,
        source.decode_sequence,
        stream.frame.raw(),
        published.buffer_index,
        published.publish_serial,
        window_serial,
        release.sequence(),
        crate::chronos::monotonic_nanos(),
    );
    if sequence <= 8 || sequence.is_multiple_of(120) {
        crate::log_info!(target: "ui4";
            "ui4 video-frame published seq={} decode_seq={} frame={} window={} buffer={} frame_serial={} window_serial={} producer=guc-nv12-to-ui4-rgba8-frame producer_release={} submit_ms={} source=media-ytile-nv12 {}x{} visible={}x{} crop={}x{}@{},{} destination={},{} media_gpu=0x{:X} target_gpu=0x{:X} rgba_buffers={} rgba_ownership=producer-write+broker-pending+display-live plane_route=slot1-rgba8 decoder_source_release=publication-after-guc-completion display_release=surflive native_attachment=0 linked_nv12_slots=0 producer_plane_mmio=0 cpu_pixel_copy=0\n",
            sequence,
            source.decode_sequence,
            stream.frame.raw(),
            stream.window.raw(),
            published.buffer_index,
            published.publish_serial,
            window_serial,
            release.sequence(),
            submit_ms,
            source.width,
            source.height,
            source.visible_width,
            source.visible_height,
            layout.width,
            layout.height,
            layout.source_x,
            layout.source_y,
            layout.destination_x,
            layout.destination_y,
            source.gpu,
            destination_gpu,
            VIDEO_RGBA_BUFFER_COUNT,
        );
    }
    probe.finish(true)
}

fn bind_decoded_source_stream(
    session: VideoPlaybackSession,
    spec: DecodedVideoFrameSpec,
    reason: &str,
) -> Option<VideoStream> {
    if !spec.valid() || session.is_cancelled() {
        return None;
    }
    {
        let mut slot = session.state().stream.lock();
        if let Some(stream) = slot.as_mut() {
            let source_changed = stream.source_width != spec.coded_width
                || stream.source_height != spec.coded_height
                || stream.visible_width != spec.visible_width
                || stream.visible_height != spec.visible_height;
            stream.source_width = spec.coded_width;
            stream.source_height = spec.coded_height;
            stream.visible_width = spec.visible_width;
            stream.visible_height = spec.visible_height;
            if source_changed {
                stream.zoom_step = VIDEO_ZOOM_DEFAULT_STEP;
                stream.pan_x = centered_crop_origin(spec.visible_width, stream.frame_width);
                stream.pan_y = centered_crop_origin(spec.visible_height, stream.frame_height);
                let layout = native_viewport_layout(
                    stream.visible_width,
                    stream.visible_height,
                    stream.frame_width,
                    stream.frame_height,
                    stream.pan_x,
                    stream.pan_y,
                )?;
                crate::log_info!(target: "ui4";
                    "ui4 video-player source-bound frame={} window={} source={}x{} visible={}x{} viewport={}x{} source_crop={}x{}@{},{} destination={},{} scaling=none-1to1 playback=playing producer=guc-nv12-to-ui4-rgba8-frame attachment=none rgba_buffers={} rgba_ownership=producer-write+broker-pending+display-live plane_slot={} reason={}\n",
                    stream.frame.raw(),
                    stream.window.raw(),
                    spec.coded_width,
                    spec.coded_height,
                    spec.visible_width,
                    spec.visible_height,
                    stream.frame_width,
                    stream.frame_height,
                    layout.width,
                    layout.height,
                    layout.source_x,
                    layout.source_y,
                    layout.destination_x,
                    layout.destination_y,
                    VIDEO_RGBA_BUFFER_COUNT,
                    VIDEO_PLANE_SLOT,
                    reason,
                );
            }
            return Some(*stream);
        }
    }
    // Closing a window never recreates a producer behind the user's back.
    None
}

pub(crate) fn stop_decoded_nv12_stream(session: VideoPlaybackSession, reason: &str) -> bool {
    let Some(reserved) = session.cancel_current() else {
        return false;
    };
    let stale_source = {
        let mut conversion = session.state().conversion.lock();
        conversion.repaint_needed = false;
        conversion.displayed_source.take()
    };
    if let Some(source) = stale_source {
        release_displayed_source(source);
    }
    let stream = {
        let state = session.state();
        let mut stream = state.stream.lock();
        if state.generation.load(Ordering::Acquire) != session.generation {
            return false;
        }
        stream.take()
    };
    if let Some(stream) = stream {
        let close = finish_window_session_with_request(
            VIDEO_OWNER,
            stream.session,
            WindowSessionCloseRequest::default().direct_plane_animate_and_retire_frames(),
        );
        // Escape already marks this window Closed. In that case the broker's
        // session close succeeds with zero windows and transfers no frames.
        // The producer must still retire its RGBA allocations after SURFLIVE.
        let retirement_transferred = matches!(close, Ok(closed) if closed != 0);
        if !retirement_transferred {
            let _ = finish_window_session(VIDEO_OWNER, stream.session);
            retire_video_frame(stream.frame);
        }
        crate::log_info!(
            target: "ui4";
            "ui4 video-frame stopped reason={} frame={} window={} teardown={} display_release=surflive plane_mutation=none\n",
            reason,
            stream.frame.raw(),
            stream.window.raw(),
            if retirement_transferred { "broker-owned-retirement" } else { "producer-retirement-after-close" },
        );
        true
    } else if reserved {
        crate::log_info!(
            target: "ui4";
            "ui4 video-frame stopped reason={} frame=none window=none teardown=none-before-first-decoded-frame display_release=none plane_mutation=none\n",
            reason,
        );
        true
    } else {
        false
    }
}

fn create_stream(
    spec: DecodedVideoFrameSpec,
    frame_width: u32,
    frame_height: u32,
    slot: usize,
) -> Option<VideoStream> {
    if !spec.valid() || !super::video_frame_extent_admitted(frame_width, frame_height) {
        return None;
    }
    let frame = create_video_frame(frame_width, frame_height).ok()?;
    let session = match begin_additional_window_session(VIDEO_OWNER) {
        Ok(session) => session,
        Err(_) => {
            let _ = destroy_frame(frame);
            return None;
        }
    };
    let (scanout_width, scanout_height) =
        crate::intel::active_scanout_dimensions().unwrap_or((frame_width, frame_height));
    let placement = WindowPlacement {
        x: ((scanout_width.saturating_sub(frame_width) / 2) as i32 + slot as i32 * 56)
            .min(scanout_width.saturating_sub(frame_width) as i32),
        y: ((scanout_height.saturating_sub(frame_height) / 2) as i32 + slot as i32 * 40)
            .min(scanout_height.saturating_sub(frame_height) as i32),
        width: frame_width,
        height: frame_height,
        z: 100,
        opacity: 0xFF,
        visible: true,
    };
    let window = match create_window(WindowCreate {
        owner: VIDEO_OWNER,
        session,
        frame,
        output: VIDEO_OUTPUT,
        plane: super::WindowPlane::Universal(VIDEO_PLANE_SLOT as u8),
        placement,
        interaction: super::WindowInteraction::APPLICATION,
    }) {
        Ok(window) => window,
        Err(_) => {
            let _ = finish_window_session(VIDEO_OWNER, session);
            let _ = destroy_frame(frame);
            return None;
        }
    };
    // No placeholder is published. The first visible buffer is always a fully
    // converted, GuC-released RGBA picture; the producer never writes display
    // MMIO and decoder memory is never attached to the broker Frame.
    let visible_width = spec.visible_width;
    let visible_height = spec.visible_height;
    let pan_x = centered_crop_origin(visible_width, frame_width);
    let pan_y = centered_crop_origin(visible_height, frame_height);
    let layout = native_viewport_layout(
        spec.visible_width,
        spec.visible_height,
        frame_width,
        frame_height,
        centered_crop_origin(spec.visible_width, frame_width),
        centered_crop_origin(spec.visible_height, frame_height),
    )?;
    crate::log_info!(
        target: "ui4";
        "ui4 video-frame created owner={:?} frame={} window={} rgba_buffers={} rgba_ownership=producer-write+broker-pending+display-live cadence=streaming frame_format=rgba8-premultiplied native_format=media-ytile-nv12 attachment=none source={} source_size={}x{} frame_size={}x{} source_crop={}x{}@{},{} destination={},{} scaling=none-1to1 placement={},{} z={} plane_slot={} direct_import=after-compute-release plane_mutation=none\n",
        VIDEO_OWNER,
        frame.raw(),
        window.raw(),
        VIDEO_RGBA_BUFFER_COUNT,
        "media-ytile-nv12",
        spec.coded_width,
        spec.coded_height,
        frame_width,
        frame_height,
        layout.width,
        layout.height,
        layout.source_x,
        layout.source_y,
        layout.destination_x,
        layout.destination_y,
        placement.x,
        placement.y,
        placement.z,
        VIDEO_PLANE_SLOT,
    );
    Some(VideoStream {
        session,
        frame,
        window,
        source_width: spec.coded_width,
        source_height: spec.coded_height,
        visible_width,
        visible_height,
        frame_width,
        frame_height,
        pan_x,
        pan_y,
        zoom_step: VIDEO_ZOOM_DEFAULT_STEP,
        active_pan_source: None,
    })
}

fn create_video_frame(width: u32, height: u32) -> Result<FrameHandle, super::FramePoolError> {
    create_frame(FrameSpec {
        output: VIDEO_OUTPUT,
        content: FrameContent::Video,
        cadence: FrameCadence::Streaming,
        buffering: VIDEO_RGBA_BUFFERING,
        format: ScanoutFormat::Rgba8888Premultiplied,
        width,
        height,
        // The SIMD16 producer overwrites every pixel, including opaque-black
        // letterbox regions, before this allocation can be published.
        base_color: None,
    })
}

const fn centered_crop_origin(source_extent: u32, viewport_extent: u32) -> u32 {
    source_extent.saturating_sub(viewport_extent) / 2
}

const fn video_zoom_scaled_extent(visible_extent: u32, zoom_step: u8) -> u32 {
    match zoom_step {
        0 => {
            let half = visible_extent / 2;
            if half == 0 { 1 } else { half }
        }
        1 => visible_extent,
        2 => visible_extent.saturating_mul(2),
        3 => visible_extent.saturating_mul(4),
        _ => visible_extent.saturating_mul(8),
    }
}

const fn video_zoom_ratio(zoom_step: u8) -> (u64, u64) {
    match zoom_step {
        0 => (1, 2),
        1 => (1, 1),
        2 => (2, 1),
        3 => (4, 1),
        _ => (8, 1),
    }
}

const fn video_zoom_shader_mode(zoom_step: u8) -> u8 {
    match zoom_step {
        0 => 1,
        1 => 0,
        2..=4 => zoom_step,
        _ => 0,
    }
}

fn zoom_axis_pan(
    visible_extent: u32,
    viewport_extent: u32,
    old_pan: u32,
    old_step: u8,
    new_step: u8,
) -> u32 {
    let old_scaled = video_zoom_scaled_extent(visible_extent, old_step);
    let new_scaled = video_zoom_scaled_extent(visible_extent, new_step);
    let old_clamped = old_pan.min(old_scaled.saturating_sub(viewport_extent));
    let old_center = if old_scaled > viewport_extent {
        u64::from(old_clamped) + u64::from(viewport_extent) / 2
    } else {
        u64::from(old_scaled) / 2
    };
    let (old_num, old_den) = video_zoom_ratio(old_step);
    let (new_num, new_den) = video_zoom_ratio(new_step);
    let new_center = old_center
        .saturating_mul(new_num)
        .saturating_mul(old_den)
        / (old_num * new_den);
    new_center
        .saturating_sub(u64::from(viewport_extent) / 2)
        .min(u64::from(new_scaled.saturating_sub(viewport_extent))) as u32
}

fn zoomed_viewport_layout(
    source_width: u32,
    source_height: u32,
    destination_width: u32,
    destination_height: u32,
    pan_x: u32,
    pan_y: u32,
    zoom_step: u8,
) -> Option<ZoomedViewportLayout> {
    if source_width == 0 || source_height == 0 || destination_width == 0 || destination_height == 0
    {
        return None;
    }
    let scaled_width = video_zoom_scaled_extent(source_width, zoom_step);
    let scaled_height = video_zoom_scaled_extent(source_height, zoom_step);
    let clamped_pan_x = pan_x.min(scaled_width.saturating_sub(destination_width));
    let clamped_pan_y = pan_y.min(scaled_height.saturating_sub(destination_height));
    let (src_x, sub_x) = match zoom_step {
        0 => (clamped_pan_x << 1, 0),
        1 => (clamped_pan_x, 0),
        2..=4 => {
            let shift = u32::from(zoom_step - 1);
            (
                clamped_pan_x >> shift,
                (clamped_pan_x & ((1u32 << shift) - 1)) as u8,
            )
        }
        _ => (clamped_pan_x, 0),
    };
    let (src_y, sub_y) = match zoom_step {
        0 => (clamped_pan_y << 1, 0),
        1 => (clamped_pan_y, 0),
        2..=4 => {
            let shift = u32::from(zoom_step - 1);
            (
                clamped_pan_y >> shift,
                (clamped_pan_y & ((1u32 << shift) - 1)) as u8,
            )
        }
        _ => (clamped_pan_y, 0),
    };
    Some(ZoomedViewportLayout {
        native: NativeViewportLayout {
            source_x: src_x,
            source_y: src_y,
            destination_x: destination_width.saturating_sub(scaled_width) / 2,
            destination_y: destination_height.saturating_sub(scaled_height) / 2,
            width: scaled_width.min(destination_width),
            height: scaled_height.min(destination_height),
        },
        zoom_mode: video_zoom_shader_mode(zoom_step),
        sub_x,
        sub_y,
    })
}

/// Map native pixels into an equally-sized destination rectangle. A smaller
/// viewport selects a movable source crop; a larger viewport centers the whole
/// native picture and leaves the surrounding initialized pixels as letterbox.
fn native_viewport_layout(
    source_width: u32,
    source_height: u32,
    destination_width: u32,
    destination_height: u32,
    pan_x: u32,
    pan_y: u32,
) -> Option<NativeViewportLayout> {
    zoomed_viewport_layout(
        source_width,
        source_height,
        destination_width,
        destination_height,
        pan_x,
        pan_y,
        VIDEO_ZOOM_DEFAULT_STEP,
    )
    .map(|layout| layout.native)
}

fn valid_source(source: DecodedNv12Source) -> bool {
    source.decode_sequence != 0
        && source.decoder_surface_slot < 16
        && source.gpu != 0
        && source.phys != 0
        && source.virt != 0
        && source.byte_len != 0
        && source.width != 0
        && source.height != 0
        && source.visible_width != 0
        && source.visible_height != 0
        && source.visible_width <= source.width
        && source.visible_height <= source.height
        && source.pitch_bytes >= source.width as usize
        && source.pitch_bytes.is_multiple_of(128)
        && source.uv_offset < source.byte_len
        && source.uv_offset.is_multiple_of(source.pitch_bytes)
}

/// Reserve from the very same pool as `vid fs`, without creating a display window.
pub(crate) fn begin_texture_video_player(target: u32) -> Option<VideoPlaybackSession> {
    if target == 0 {
        return None;
    }
    reserve_video_slot(target)
}
