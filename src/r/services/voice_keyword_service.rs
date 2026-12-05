//! On-demand wake-word enrollment and matching from the Wi-Fi microphone.

use alloc::{collections::VecDeque, vec::Vec};
use core::arch::x86_64::{__cpuid, __cpuid_count};
use spin::Mutex;
use trueos_time::{Duration, Instant, Timer};

use super::audio_http::rtp_mic::{self, CAPTURE_SAMPLE_RATE, Tap, TapBlock};
use crate::intel::voice_keyword::Detector;

type Frame = [i16; 2];
const BLOCK_FRAMES: usize = CAPTURE_SAMPLE_RATE / 100;
const MAX_GAP_FRAMES: u32 = 2 * BLOCK_FRAMES as u32;
const CALIBRATION_BLOCKS: usize = 25;
const PRE_ROLL_FRAMES: usize = 4 * BLOCK_FRAMES;
const QUIET_BLOCKS: usize = 30;
const MIN_WORD_FRAMES: usize = CAPTURE_SAMPLE_RATE / 4;
const MAX_SAMPLE_FRAMES: usize = 3 * CAPTURE_SAMPLE_RATE;
const SAMPLES: usize = 3;

#[derive(Clone, Copy)]
enum Phase {
    Off,
    Waiting,
    Learning(usize),
    Armed,
    Stopping,
    Failed(&'static str),
}

static PHASE: Mutex<Phase> = Mutex::new(Phase::Off);

pub(crate) fn status() -> &'static str {
    match *PHASE.lock() {
        Phase::Off => "Wake word off.",
        Phase::Waiting => "Wake word waiting for Wi-Fi mic and a short quiet period…",
        Phase::Learning(0) => "Say TrueOS three times. Pause between each pronunciation.",
        Phase::Learning(1) => "First sample accepted. Say TrueOS twice more.",
        Phase::Learning(_) => "Second sample accepted. Say TrueOS once more.",
        Phase::Armed => "Listening for TrueOS. Use Stop wake word to turn it off.",
        Phase::Stopping => "Stopping wake word…",
        Phase::Failed(reason) => reason,
    }
}

pub(crate) fn start() -> Result<(), &'static str> {
    let (_, _, worker) = crate::workers::pick_eff_background_spawner_with_slot()
        .or_else(crate::workers::pick_background_spawner_with_slot)
        .ok_or("No background worker available for the wake word.")?;
    let mut phase = PHASE.lock();
    if !matches!(*phase, Phase::Off | Phase::Failed(_)) {
        return Err("Stop the current wake-word session before teaching it again.");
    }
    let task = listen().map_err(|_| "A wake-word task is still closing.")?;
    *phase = Phase::Waiting;
    drop(phase);
    worker.spawn(task);
    Ok(())
}

pub(crate) fn stop() {
    let mut phase = PHASE.lock();
    *phase = match *phase {
        Phase::Off | Phase::Failed(_) => Phase::Off,
        _ => Phase::Stopping,
    };
}

fn set_phase(next: Phase) -> bool {
    let mut phase = PHASE.lock();
    if matches!(*phase, Phase::Stopping) {
        false
    } else {
        *phase = next;
        true
    }
}

fn stopping() -> bool {
    matches!(*PHASE.lock(), Phase::Stopping)
}

#[trueos_executor::task]
async fn listen() {
    let result = run().await;
    let mut phase = PHASE.lock();
    *phase = match result {
        Err(reason) if !matches!(*phase, Phase::Stopping) => {
            crate::log_os::service_important_line(format_args!(
                "voice-keyword: state=failed reason={reason}\n",
            ));
            Phase::Failed(reason)
        }
        _ => Phase::Off,
    };
}

async fn run() -> Result<(), &'static str> {
    if !vnni_ready() {
        return Err("AVX-VNNI and YMM state are required on the wake-word worker.");
    }
    let tap = rtp_mic::start_tap()?;
    let mut detector = enroll(&tap).await?;
    if !set_phase(Phase::Armed) {
        return Ok(());
    }
    crate::log_os::service_important_line(format_args!(
        "voice-keyword: state=armed keyword=TrueOS source=rtp-mic templates={}\n",
        detector.template_count(),
    ));

    let mut timing = StreamPosition::default();
    let mut pcm = [[0; 2]; BLOCK_FRAMES];
    while !stopping() {
        for _ in 0..4 {
            let Some(block) = tap.drain(&mut pcm) else { break };
            let (start, gap) = timing.advance(block);
            if gap.is_none() {
                detector.reset();
            }
            let zeros = gap.unwrap_or(0);
            for (index, frame) in core::iter::repeat_n([0; 2], zeros)
                .chain(pcm[..block.frames].iter().copied())
                .enumerate()
            {
                // SAFETY: this task was admitted on the current VNNI/YMM worker.
                if let Some(hit) = unsafe { detector.push_pcm48(frame, start + index as u64) } {
                    let queued = crate::ui4::request_voice_notice();
                    crate::log_os::service_important_line(format_args!(
                        "voice-keyword: event=detected keyword=TrueOS ssrc={:08x} start_sample={} end_sample={} distance={} threshold={} paper_queued={queued}\n",
                        block.ssrc, hit.start_sample, hit.end_sample, hit.distance, hit.threshold,
                    ));
                }
            }
        }
        Timer::after_millis(5).await;
    }
    Ok(())
}

#[derive(Default)]
struct StreamPosition {
    next: Option<(u64, u32)>,
    sample: u64,
}

impl StreamPosition {
    fn advance(&mut self, block: TapBlock) -> (u64, Option<usize>) {
        let gap = self.next.and_then(|(generation, timestamp)| {
            let delta = block.first_timestamp.wrapping_sub(timestamp);
            (generation == block.stream_generation
                && delta <= MAX_GAP_FRAMES
                && (!block.discontinuity || delta > 0))
                .then_some(delta as usize)
        });
        let start = self.sample;
        self.sample += (block.frames + gap.unwrap_or(0)) as u64;
        self.next = Some((
            block.stream_generation,
            block.first_timestamp.wrapping_add(block.frames as u32),
        ));
        (start, gap)
    }
}

async fn enroll(tap: &Tap) -> Result<Detector, &'static str> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut position = StreamPosition::default();
    let mut pcm = [[0; 2]; BLOCK_FRAMES];
    let mut block = [[0; 2]; BLOCK_FRAMES];
    let mut fill = 0;
    let mut enrollment = Enrollment::new()?;
    let mut samples = Vec::with_capacity(SAMPLES);
    while !stopping() && Instant::now() < deadline {
        for _ in 0..4 {
            let Some(span) = tap.drain(&mut pcm) else { break };
            let (_, gap) = position.advance(span);
            if gap.is_none() {
                enrollment.reset_stream();
                fill = 0;
            }
            for frame in core::iter::repeat_n([0; 2], gap.unwrap_or(0))
                .chain(pcm[..span.frames].iter().copied())
            {
                block[fill] = frame;
                fill += 1;
                if fill != BLOCK_FRAMES {
                    continue;
                }
                fill = 0;
                let ready = enrollment.ready();
                let sample = enrollment.push(&block)?;
                if !ready && enrollment.ready() {
                    set_phase(Phase::Learning(samples.len()));
                    crate::log_os::service_important_line(format_args!(
                        "voice-keyword: enrollment=ready samples={} required={SAMPLES}\n",
                        samples.len(),
                    ));
                }
                if let Some(sample) = sample {
                    samples.push(sample);
                    if samples.len() == SAMPLES {
                        // SAFETY: the live worker admitted AVX-VNNI and YMM before enrollment.
                        return unsafe { Detector::from_calibrated_samples(&samples) };
                    }
                    set_phase(Phase::Learning(samples.len()));
                    crate::log_os::service_important_line(format_args!(
                        "voice-keyword: enrollment=sample-accepted samples={} required={SAMPLES}\n",
                        samples.len(),
                    ));
                }
            }
        }
        Timer::after_millis(5).await;
    }
    Err("Wake-word enrollment ended before three isolated samples arrived.")
}

struct Enrollment {
    noise: [u32; CALIBRATION_BLOCKS],
    calibration: usize,
    onset: u32,
    pre_roll: VecDeque<Frame>,
    utterance: Vec<Frame>,
    quiet: usize,
    too_long: bool,
}

impl Enrollment {
    fn new() -> Result<Self, &'static str> {
        let mut pre_roll = VecDeque::new();
        pre_roll.try_reserve_exact(PRE_ROLL_FRAMES).map_err(|_| "Wake-word pre-roll allocation failed.")?;
        Ok(Self {
            noise: [0; CALIBRATION_BLOCKS],
            calibration: 0,
            onset: 0,
            pre_roll,
            utterance: Vec::new(),
            quiet: 0,
            too_long: false,
        })
    }

    fn ready(&self) -> bool {
        self.calibration == CALIBRATION_BLOCKS
    }

    fn reset_stream(&mut self) {
        self.pre_roll.clear();
        self.utterance.clear();
        self.quiet = 0;
        self.too_long = false;
    }

    fn push(&mut self, frames: &[Frame; BLOCK_FRAMES]) -> Result<Option<Vec<Frame>>, &'static str> {
        let power = (frames.iter().map(|&[left, right]| {
            let mono = (i64::from(left) + i64::from(right)) / 2;
            (mono * mono) as u64
        }).sum::<u64>() / BLOCK_FRAMES as u64) as u32;
        if !self.ready() {
            self.noise[self.calibration] = power;
            self.calibration += 1;
            if self.ready() {
                self.noise.sort_unstable();
                self.onset = self.noise[CALIBRATION_BLOCKS / 2].saturating_mul(8).max(900);
            }
        } else if self.utterance.is_empty() && !self.too_long && power >= self.onset {
            self.utterance.try_reserve_exact(MAX_SAMPLE_FRAMES).map_err(|_| "Wake-word sample allocation failed.")?;
            self.utterance.extend(self.pre_roll.drain(..));
            self.utterance.extend_from_slice(frames);
        } else if !self.utterance.is_empty() || self.too_long {
            self.quiet = if power < (self.onset / 2).max(900) { self.quiet + 1 } else { 0 };
            if !self.too_long {
                if self.utterance.len() + BLOCK_FRAMES <= MAX_SAMPLE_FRAMES {
                    self.utterance.extend_from_slice(frames);
                } else {
                    self.utterance.clear();
                    self.too_long = true;
                }
            }
            if self.quiet >= QUIET_BLOCKS {
                let sample = core::mem::take(&mut self.utterance);
                let spoken = sample.len().saturating_sub(self.quiet * BLOCK_FRAMES + PRE_ROLL_FRAMES);
                self.reset_stream();
                if spoken >= MIN_WORD_FRAMES {
                    return Ok(Some(sample));
                }
            }
        } else {
            let discard = (self.pre_roll.len() + BLOCK_FRAMES).saturating_sub(PRE_ROLL_FRAMES);
            self.pre_roll.drain(..discard);
            self.pre_roll.extend(frames.iter().copied());
        }
        Ok(None)
    }
}

fn vnni_ready() -> bool {
    const XSAVE_OSXSAVE_AVX: u32 = (1 << 26) | (1 << 27) | (1 << 28);
    const AVX2: u32 = 1 << 5;
    const AVX_VNNI: u32 = 1 << 4;
    if __cpuid(0).eax < 7 || __cpuid(1).ecx & XSAVE_OSXSAVE_AVX != XSAVE_OSXSAVE_AVX {
        return false;
    }
    let leaf = __cpuid_count(7, 0);
    leaf.eax >= 1
        && leaf.ebx & AVX2 != 0
        && __cpuid_count(7, 1).eax & AVX_VNNI != 0
        && crate::cpu::vmx_xsave_mask() & 0b110 == 0b110
}
