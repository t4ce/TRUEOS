//! Wake-word enrollment and matching from the Wi-Fi microphone.

mod storage;

use alloc::{collections::VecDeque, vec::Vec};
use core::ops::Range;
use embassy_sync::signal::Signal;
use spin::Mutex;
use trueos_time::{Duration, Instant, Timer};

use super::audio_http::rtp_mic::{self, CAPTURE_SAMPLE_RATE, Tap, TapBlock};
use crate::intel::{
    gna::{Device, keyword_affine},
    voice_keyword::Detector,
};

type Frame = [i16; 2];
const BLOCK_FRAMES: usize = CAPTURE_SAMPLE_RATE / 100;
const MAX_GAP_FRAMES: u32 = 2 * BLOCK_FRAMES as u32;
const CALIBRATION_BLOCKS: usize = 25;
const PRE_ROLL_FRAMES: usize = 4 * BLOCK_FRAMES;
const QUIET_BLOCKS: usize = 30;
const TRAILING_QUIET_BLOCKS: usize = 4;
const MIN_WORD_FRAMES: usize = CAPTURE_SAMPLE_RATE / 4;
const MAX_SAMPLE_FRAMES: usize = 3 * CAPTURE_SAMPLE_RATE;
const SAMPLES: usize = 3;
const DISTANCE_THRESHOLD: u32 = 12_000;

#[derive(Clone, Copy)]
enum Phase {
    Off,
    Waiting,
    Learning(usize),
    Retry,
    Armed,
    Stopping,
    Failed(&'static str),
}

#[derive(Clone, Copy)]
enum Persistence {
    None,
    Pending,
    Saved,
    Failed,
}

struct State {
    phase: Phase,
    allow_restore: bool,
    persistence: Persistence,
}

static STATE: Mutex<State> = Mutex::new(State {
    phase: Phase::Off,
    allow_restore: true,
    persistence: Persistence::None,
});
static SAVE_BANK: Signal<crate::wait::EmbassySpinRawMutex, Vec<u8>> = Signal::new();

enum Start {
    Teach,
    Restore(Vec<u8>),
}

pub(crate) fn status() -> &'static str {
    let state = STATE.lock();
    match state.phase {
        Phase::Off => "Wake word off.",
        Phase::Waiting => "Wake word waiting for Wi-Fi mic and a short quiet period…",
        Phase::Learning(0) => "Say TrueOS three times. Pause between each pronunciation.",
        Phase::Learning(1) => "First sample accepted. Say TrueOS twice more.",
        Phase::Learning(_) => "Second sample accepted. Say TrueOS once more.",
        Phase::Retry => "That sample was rejected. Say TrueOS again, then pause.",
        Phase::Armed => match state.persistence {
            Persistence::None => "Listening for TrueOS.",
            Persistence::Pending => "Listening for TrueOS. Saving enrollment to TRUEOSFS…",
            Persistence::Saved => "Listening for TrueOS. Enrollment saved for the next boot.",
            Persistence::Failed => "Listening for TrueOS. Enrollment could not be saved.",
        },
        Phase::Stopping => "Stopping wake word…",
        Phase::Failed(reason) => reason,
    }
}

pub(crate) fn start() -> Result<(), &'static str> {
    start_session(Start::Teach)
}

fn start_session(start: Start) -> Result<(), &'static str> {
    let mut state = STATE.lock();
    let restore = matches!(start, Start::Restore(_));
    if restore && !state.allow_restore {
        return Ok(());
    }
    if !matches!(state.phase, Phase::Off | Phase::Failed(_)) {
        return Err("Stop the current wake-word session before teaching it again.");
    }
    let (_, _, worker) = crate::workers::pick_eff_background_spawner_with_slot()
        .or_else(crate::workers::pick_background_spawner_with_slot)
        .ok_or("No background worker available for the wake word.")?;
    let task = listen(start).map_err(|_| "A wake-word task is still closing.")?;
    state.allow_restore = false;
    state.phase = Phase::Waiting;
    drop(state);
    worker.spawn(task);
    Ok(())
}

pub(crate) fn stop() {
    let mut state = STATE.lock();
    state.allow_restore = false;
    state.phase = match state.phase {
        Phase::Off | Phase::Failed(_) => Phase::Off,
        _ => Phase::Stopping,
    };
}

fn set_phase(next: Phase) -> bool {
    let mut state = STATE.lock();
    if matches!(state.phase, Phase::Stopping) {
        false
    } else {
        state.phase = next;
        true
    }
}

fn stopping() -> bool {
    matches!(STATE.lock().phase, Phase::Stopping)
}

// The primary root can change during boot as physical disks finish mounting.
// Check each primary mount once until a bank is found or the user takes control.
async fn restore_saved() {
    let mut checked = None;
    while STATE.lock().allow_restore {
        let root = storage::root_identity();
        if root.is_some() && root != checked {
            let saved = storage::load().await;
            if storage::root_identity() == root {
                checked = root;
                let result = saved.and_then(|bank| match bank {
                    Some(bank) => start_session(Start::Restore(bank)),
                    None => Ok(()),
                });
                if let Err(reason) = result {
                    crate::log_os::service_important_line(format_args!(
                        "voice-keyword: enrollment=restore-failed reason={reason}\n",
                    ));
                }
            }
        }
        if STATE.lock().allow_restore {
            Timer::after_millis(250).await;
        }
    }
}

#[trueos_executor::task]
pub(super) async fn persistence_task() {
    restore_saved().await;
    loop {
        let bank = SAVE_BANK.wait().await;
        let persistence = match storage::save(&bank).await {
            Ok(()) => {
                crate::log_os::service_important_line(format_args!(
                    "voice-keyword: enrollment=saved path=trueos/gna\n",
                ));
                Persistence::Saved
            }
            Err(reason) => {
                crate::log_os::service_important_line(format_args!(
                    "voice-keyword: enrollment=save-failed path=trueos/gna reason={reason}\n",
                ));
                Persistence::Failed
            }
        };
        let mut state = STATE.lock();
        // A newer Teach may queue its bank while a previous write finishes.
        if matches!(state.persistence, Persistence::Pending) && !SAVE_BANK.signaled() {
            state.persistence = persistence;
        }
    }
}

fn arm(bank: Option<Result<Vec<u8>, &'static str>>) -> bool {
    let mut state = STATE.lock();
    if matches!(state.phase, Phase::Stopping) {
        return false;
    }
    state.phase = Phase::Armed;
    state.persistence = match bank {
        None => Persistence::Saved,
        Some(Ok(bank)) => {
            SAVE_BANK.signal(bank);
            Persistence::Pending
        }
        Some(Err(reason)) => {
            crate::log_os::service_important_line(format_args!(
                "voice-keyword: enrollment=save-failed path=trueos/gna reason={reason}\n",
            ));
            Persistence::Failed
        }
    };
    true
}

#[trueos_executor::task]
async fn listen(start: Start) {
    let result = run(start).await;
    let mut state = STATE.lock();
    state.phase = match result {
        Err(reason) if !matches!(state.phase, Phase::Stopping) => {
            crate::log_os::service_important_line(format_args!(
                "voice-keyword: state=failed reason={reason}\n",
            ));
            Phase::Failed(reason)
        }
        _ => Phase::Off,
    };
}

async fn run(start: Start) -> Result<(), &'static str> {
    let restored = match start {
        Start::Teach => None,
        Start::Restore(bank) => Some(Detector::load(&bank)?),
    };
    while !super::gna_service::boot_probe_complete() {
        if stopping() {
            return Ok(());
        }
        Timer::after_millis(25).await;
    }
    if stopping() {
        return Ok(());
    }
    let mut device = Device::open()?;
    let started = crate::chronos::monotonic_nanos();
    keyword_affine::probe(&mut device).await?;
    let elapsed_us = crate::chronos::monotonic_nanos().saturating_sub(started) / 1000;
    crate::log_os::service_important_line(format_args!(
        "voice-keyword: gna-affine=bit-exact score_us={elapsed_us}\n",
    ));
    if stopping() {
        return Ok(());
    }
    let tap = rtp_mic::start_tap()?;
    let mut audio = AudioBlocks::new();
    let mut enrollment = Enrollment::new()?;
    let (detector, bank, enrollment_source) = if let Some(detector) = restored {
        while !enrollment.ready() && !stopping() {
            if let Some(block) = audio.next(&tap) {
                block.segment(&mut enrollment)?;
            } else {
                Timer::after_millis(5).await;
            }
        }
        (detector, None, "trueos/gna")
    } else {
        let detector = enroll(&tap, &mut audio, &mut enrollment).await?;
        let bank = detector.encode_bank();
        (detector, Some(bank), "teach")
    };
    if stopping() {
        return Ok(());
    }
    let templates = detector.template_count();
    let mut detector = detector.into_gna(&mut device).await?;
    if !arm(bank) {
        return Ok(());
    }
    crate::log_os::service_important_line(format_args!(
        "voice-keyword: state=armed keyword=TrueOS source=rtp-mic backend=gna3 templates={templates} enrollment_source={enrollment_source}\n",
    ));

    while !stopping() {
        for _ in 0..4 {
            let Some(block) = audio.next(&tap) else {
                break;
            };
            let Some(sample) = block.segment(&mut enrollment)? else {
                continue;
            };
            if stopping() {
                return Ok(());
            }
            let hit = detector
                .match_utterance(&mut device, &sample.frames, sample.start_sample)
                .await?;
            if stopping() {
                return Ok(());
            }
            if let Some(hit) = hit {
                let codex_queued = crate::ui4::request_voice_start();
                let queued = crate::ui4::request_voice_notice();
                crate::log_os::service_important_line(format_args!(
                    "voice-keyword: event=detected keyword=TrueOS backend=gna3 ssrc={:08x} start_sample={} end_sample={} distance={} threshold={} paper_queued={queued} codex_queued={codex_queued}\n",
                    sample.ssrc, hit.start_sample, hit.end_sample, hit.distance, hit.threshold,
                ));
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

struct AudioBlocks {
    position: StreamPosition,
    pcm: [Frame; BLOCK_FRAMES],
    pending: Range<usize>,
    pending_start: u64,
    gap_frames: usize,
    ssrc: u32,
    discontinuity: bool,
    frames: [Frame; BLOCK_FRAMES],
    fill: usize,
}

impl AudioBlocks {
    fn new() -> Self {
        Self {
            position: StreamPosition::default(),
            pcm: [[0; 2]; BLOCK_FRAMES],
            pending: 0..0,
            pending_start: 0,
            gap_frames: 0,
            ssrc: 0,
            discontinuity: false,
            frames: [[0; 2]; BLOCK_FRAMES],
            fill: 0,
        }
    }

    fn next(&mut self, tap: &Tap) -> Option<AudioBlock<'_>> {
        while self.fill < BLOCK_FRAMES {
            if self.pending.is_empty() {
                let span = tap.drain(&mut self.pcm)?;
                let (start, gap) = self.position.advance(span);
                if gap.is_none() {
                    self.discontinuity = true;
                    self.fill = 0;
                }
                self.pending_start = start;
                self.gap_frames = gap.unwrap_or(0);
                self.pending = 0..self.gap_frames + span.frames;
                self.ssrc = span.ssrc;
            }
            if let Some(index) = self.pending.next() {
                self.frames[self.fill] = index
                    .checked_sub(self.gap_frames)
                    .map_or([0; 2], |index| self.pcm[index]);
                self.fill += 1;
            }
        }
        self.fill = 0;
        Some(AudioBlock {
            frames: &self.frames,
            end_sample: self.pending_start + self.pending.start as u64,
            ssrc: self.ssrc,
            discontinuity: core::mem::take(&mut self.discontinuity),
        })
    }
}

struct AudioBlock<'a> {
    frames: &'a [Frame; BLOCK_FRAMES],
    end_sample: u64,
    ssrc: u32,
    discontinuity: bool,
}

struct Utterance {
    frames: Vec<Frame>,
    start_sample: u64,
    ssrc: u32,
}

impl AudioBlock<'_> {
    fn segment(&self, enrollment: &mut Enrollment) -> Result<Option<Utterance>, &'static str> {
        if self.discontinuity {
            enrollment.reset_stream();
        }
        Ok(enrollment.push(self.frames)?.map(|mut frames| {
            let start_sample = self.end_sample - frames.len() as u64;
            frames.truncate(frames.len() - (QUIET_BLOCKS - TRAILING_QUIET_BLOCKS) * BLOCK_FRAMES);
            Utterance {
                frames,
                start_sample,
                ssrc: self.ssrc,
            }
        }))
    }
}

async fn enroll(
    tap: &Tap,
    audio: &mut AudioBlocks,
    enrollment: &mut Enrollment,
) -> Result<Detector, &'static str> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut detector = Detector::for_enrollment(SAMPLES)?;
    while !stopping() && Instant::now() < deadline {
        for _ in 0..4 {
            let Some(block) = audio.next(tap) else {
                break;
            };
            let ready = enrollment.ready();
            let sample = block.segment(enrollment)?;
            if !ready && enrollment.ready() {
                set_phase(Phase::Learning(detector.template_count()));
                crate::log_os::service_important_line(format_args!(
                    "voice-keyword: enrollment=ready samples={} required={SAMPLES} onset={} release_floor={}\n",
                    detector.template_count(),
                    enrollment.onset,
                    enrollment.release_floor(),
                ));
            }
            if let Some(sample) = sample {
                match detector.add_sample(&sample.frames, DISTANCE_THRESHOLD) {
                    Ok(()) => {
                        let samples = detector.template_count();
                        crate::log_os::service_important_line(format_args!(
                            "voice-keyword: enrollment=sample-accepted samples={samples} required={SAMPLES}\n",
                        ));
                        if samples == SAMPLES {
                            return Ok(detector);
                        }
                        set_phase(Phase::Learning(samples));
                    }
                    Err(reason) => {
                        set_phase(Phase::Retry);
                        crate::log_os::service_important_line(format_args!(
                            "voice-keyword: enrollment=sample-rejected samples={} required={SAMPLES} reason={reason}\n",
                            detector.template_count(),
                        ));
                    }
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
        pre_roll
            .try_reserve_exact(PRE_ROLL_FRAMES)
            .map_err(|_| "Wake-word pre-roll allocation failed.")?;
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

    fn release_floor(&self) -> u32 {
        (self.onset / 2).max(900)
    }

    fn reset_stream(&mut self) {
        self.pre_roll.clear();
        self.utterance.clear();
        self.quiet = 0;
        self.too_long = false;
    }

    fn push(&mut self, frames: &[Frame; BLOCK_FRAMES]) -> Result<Option<Vec<Frame>>, &'static str> {
        let power = (frames
            .iter()
            .map(|&[left, right]| {
                let mono = (i64::from(left) + i64::from(right)) / 2;
                (mono * mono) as u64
            })
            .sum::<u64>()
            / BLOCK_FRAMES as u64) as u32;
        if !self.ready() {
            self.noise[self.calibration] = power;
            self.calibration += 1;
            if self.ready() {
                self.noise.sort_unstable();
                self.onset = self.noise[CALIBRATION_BLOCKS / 2]
                    .saturating_mul(8)
                    .max(900);
            }
        } else if self.utterance.is_empty() && !self.too_long && power >= self.onset {
            self.utterance
                .try_reserve_exact(MAX_SAMPLE_FRAMES)
                .map_err(|_| "Wake-word sample allocation failed.")?;
            self.utterance.extend(self.pre_roll.drain(..));
            self.utterance.extend_from_slice(frames);
        } else if !self.utterance.is_empty() || self.too_long {
            self.quiet = if power < self.release_floor() {
                self.quiet + 1
            } else {
                0
            };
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
                let spoken = sample
                    .len()
                    .saturating_sub(self.quiet * BLOCK_FRAMES + PRE_ROLL_FRAMES);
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
