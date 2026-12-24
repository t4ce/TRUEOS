//! Zero-allocation frame accounting and rolling timing summaries.

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PresentOutcome {
    NotDue,
    SkippedBusy {
        retry_ms: u32,
    },
    Presented {
        buffer_index: u8,
        gpu_authored: bool,
        timeline_point: u64,
    },
    Failed(&'static str),
}

#[derive(Copy, Clone, Debug, Default)]
pub struct FrameTimings {
    pub acquire_us: u32,
    pub slab_step_ns: u32,
    pub upload_us: u32,
    pub submit_us: u32,
    pub publish_us: u32,
    pub interval_us: u32,
    pub buffer_index: u8,
    pub gpu_authored: bool,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TelemetrySnapshot {
    pub requested: u64,
    pub presented: u64,
    pub skipped_busy: u64,
    pub failed: u64,
    pub gpu_frames: u64,
    pub cpu_frames: u64,
    pub window_frames: u32,
    pub avg_acquire_us: u32,
    pub avg_slab_step_ns: u32,
    pub avg_upload_us: u32,
    pub avg_submit_us: u32,
    pub avg_publish_us: u32,
    pub max_total_us: u32,
    pub last_buffer_index: u8,
    pub last_interval_us: u32,
}

#[derive(Copy, Clone, Debug, Default)]
pub struct FrameTelemetry {
    pub requested: u64,
    pub presented: u64,
    pub skipped_busy: u64,
    pub failed: u64,
    pub gpu_frames: u64,
    pub cpu_frames: u64,
    window_frames: u32,
    window_acquire_us: u64,
    window_slab_step_ns: u64,
    window_upload_us: u64,
    window_submit_us: u64,
    window_publish_us: u64,
    window_max_total_us: u32,
    last_buffer_index: u8,
    last_interval_us: u32,
}

impl FrameTelemetry {
    pub const fn new() -> Self {
        Self {
            requested: 0,
            presented: 0,
            skipped_busy: 0,
            failed: 0,
            gpu_frames: 0,
            cpu_frames: 0,
            window_frames: 0,
            window_acquire_us: 0,
            window_slab_step_ns: 0,
            window_upload_us: 0,
            window_submit_us: 0,
            window_publish_us: 0,
            window_max_total_us: 0,
            last_buffer_index: 0,
            last_interval_us: 0,
        }
    }

    pub fn record_busy(&mut self) {
        self.requested += 1;
        self.skipped_busy += 1;
    }

    pub fn record_failed(&mut self) {
        self.requested += 1;
        self.failed += 1;
    }

    pub fn record_presented(&mut self, timing: FrameTimings) {
        self.requested += 1;
        self.presented += 1;
        if timing.gpu_authored {
            self.gpu_frames += 1;
        } else {
            self.cpu_frames += 1;
        }
        self.window_frames += 1;
        self.window_acquire_us += u64::from(timing.acquire_us);
        self.window_slab_step_ns += u64::from(timing.slab_step_ns);
        self.window_upload_us += u64::from(timing.upload_us);
        self.window_submit_us += u64::from(timing.submit_us);
        self.window_publish_us += u64::from(timing.publish_us);
        let total = timing
            .acquire_us
            .saturating_add(timing.slab_step_ns / 1_000)
            .saturating_add(timing.upload_us)
            .saturating_add(timing.submit_us)
            .saturating_add(timing.publish_us);
        self.window_max_total_us = self.window_max_total_us.max(total);
        self.last_buffer_index = timing.buffer_index;
        self.last_interval_us = timing.interval_us;
    }

    /// Return one rolling summary and reset only the window accumulators.
    pub fn take_window_snapshot(&mut self) -> TelemetrySnapshot {
        let divisor = u64::from(self.window_frames.max(1));
        let snapshot = TelemetrySnapshot {
            requested: self.requested,
            presented: self.presented,
            skipped_busy: self.skipped_busy,
            failed: self.failed,
            gpu_frames: self.gpu_frames,
            cpu_frames: self.cpu_frames,
            window_frames: self.window_frames,
            avg_acquire_us: (self.window_acquire_us / divisor) as u32,
            avg_slab_step_ns: (self.window_slab_step_ns / divisor) as u32,
            avg_upload_us: (self.window_upload_us / divisor) as u32,
            avg_submit_us: (self.window_submit_us / divisor) as u32,
            avg_publish_us: (self.window_publish_us / divisor) as u32,
            max_total_us: self.window_max_total_us,
            last_buffer_index: self.last_buffer_index,
            last_interval_us: self.last_interval_us,
        };
        self.window_frames = 0;
        self.window_acquire_us = 0;
        self.window_slab_step_ns = 0;
        self.window_upload_us = 0;
        self.window_submit_us = 0;
        self.window_publish_us = 0;
        self.window_max_total_us = 0;
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_and_failed_are_not_presented_frames() {
        let mut telemetry = FrameTelemetry::new();
        telemetry.record_busy();
        telemetry.record_failed();
        telemetry.record_presented(FrameTimings {
            acquire_us: 10,
            slab_step_ns: 20,
            upload_us: 30,
            submit_us: 40,
            publish_us: 50,
            buffer_index: 1,
            gpu_authored: true,
            ..Default::default()
        });
        let snapshot = telemetry.take_window_snapshot();
        assert_eq!((snapshot.requested, snapshot.presented), (3, 1));
        assert_eq!((snapshot.skipped_busy, snapshot.failed), (1, 1));
        assert_eq!(snapshot.max_total_us, 130);
        assert_eq!(snapshot.gpu_frames, 1);
    }
}
