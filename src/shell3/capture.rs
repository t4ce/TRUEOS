//! Persistent Shell3 capture helpers. Copy, navigation, scheduling and recording
//! admission live here; Shell3 only launches the helper and selects its slot.
use super::helper;
mod audio;
#[cfg(feature = "trueos_h264_encode_stream")]
mod mux;

use super::{
    capture::helper::{Action, Input, Screen},
    tui::{self, Frontend},
};
use crate::shell3::{MatrixTarget};
use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use spin::Mutex;
use trueos_time::{Duration, Timer};

const VIDEO: u8 = 1;
const AUDIO: u8 = 2;
const MIN_SHOT_NS: u64 = 250_000_000;
const DURATIONS: [u32; 5] = [3, 30, 60, 300, 900];
const RECORD_LABELS: [&str; 5] = [
    "Record 3 sec",
    "Record 30 sec",
    "Record 1 min",
    "Record 5 min",
    "Record 15 min",
];
const AUDIO_LABELS: [&str; 5] = ["3  sec", "30 sec", "1  min", "5  min", "15 min"];
const PIC_LABELS: [&str; 3] = [
    "Take one screenshot",
    "Delay by 10 sec",
    "3 by 3 — three pictures, 3 sec apart",
];
const FOOTER: &str = "↑/↓ or j/k select   Enter choose   ←/h back   Esc/q quit   Mouse choose";
static LAST_SHOT: AtomicU64 = AtomicU64::new(0);

fn single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
pub(crate) fn saved_result(path: &str) -> String {
    format!("Saved: {}", single_line(path.rsplit('/').next().unwrap_or(path)))
}
pub(crate) fn error_result(error: &str) -> String {
    let error = error
        .strip_prefix("film: ")
        .or_else(|| error.strip_prefix("rec: "))
        .unwrap_or(error);
    let error = error.split("; retained ").next().unwrap_or(error);
    format!("Error: {}", single_line(error))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pic,
    Vid,
    Aud,
    Vaud,
    Mic,
}
impl Kind {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "pic" => Self::Pic,
            "vid" => Self::Vid,
            "aud" => Self::Aud,
            "vaud" => Self::Vaud,
            "mic" => Self::Mic,
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            Self::Pic => "pic",
            Self::Vid => "vid",
            Self::Aud => "aud",
            Self::Vaud => "vaud",
            Self::Mic => "mic",
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Pic => "PIC  screen pictures",
            Self::Vid => "VID  screen recording",
            Self::Aud => "Capture general AUDIO",
            Self::Vaud => "VAUD  screen + microphone",
            Self::Mic => "Capture microphone AUDIO",
        }
    }
}

/// Both tracks arm before a common start/deadline. A failure wakes/stops its peer.
struct Clock {
    ready: AtomicU8,
    expected: u8,
    epoch: AtomicU64,
    stop: AtomicBool,
    seconds: u32,
}
impl Clock {
    fn new(expected: u8, seconds: u32) -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicU8::new(0),
            expected,
            epoch: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            seconds,
        })
    }
}
#[derive(Default)]
pub(crate) struct RecordingStatus {
    pub finished: bool,
    pub saved: bool,
    pub started_ns: u64,
    pub channels: u8,
    pub message: String,
    // Exact AU byte boundaries and actual capture times preserve pauses caused
    // by disk I/O, rather than assigning nominal FPS to a delayed recording.
    pub frames: Vec<(usize, u64)>,
}
#[derive(Clone)]
pub(crate) struct Recording {
    pub disk: crate::disc::block::DeviceHandle,
    pub path: String,
    pub status: Arc<Mutex<RecordingStatus>>,
    clock: Arc<Clock>,
    track: u8,
}
impl Recording {
    fn new(
        disk: crate::disc::block::DeviceHandle,
        path: String,
        clock: Arc<Clock>,
        track: u8,
    ) -> Self {
        Self {
            disk,
            path,
            status: Arc::new(Mutex::new(RecordingStatus::default())),
            clock,
            track,
        }
    }
    pub(crate) fn stopped(&self) -> bool {
        self.clock.stop.load(Ordering::Acquire)
    }
    pub(crate) fn stop(&self) {
        self.clock.stop.store(true, Ordering::Release);
    }
    pub(crate) async fn ready(&self) -> Option<u64> {
        let ready = self.clock.ready.fetch_or(self.track, Ordering::AcqRel) | self.track;
        if ready == self.clock.expected {
            let epoch = crate::chronos::monotonic_nanos() + 100_000_000;
            let _ =
                self.clock
                    .epoch
                    .compare_exchange(0, epoch, Ordering::AcqRel, Ordering::Acquire);
        }
        let timeout = crate::chronos::monotonic_nanos() + 10_000_000_000;
        loop {
            if self.stopped() {
                return None;
            }
            let now = crate::chronos::monotonic_nanos();
            let epoch = self.clock.epoch.load(Ordering::Acquire);
            if epoch != 0 && now >= epoch {
                return Some(epoch);
            }
            if now >= timeout {
                self.stop();
                return None;
            }
            Timer::after(Duration::from_millis(1)).await;
        }
    }
    pub(crate) fn seconds(&self) -> u32 {
        self.clock.seconds
    }
    pub(crate) fn deadline(&self, epoch: u64) -> u64 {
        epoch + u64::from(self.clock.seconds) * 1_000_000_000
    }
    pub(crate) fn started(&self, ns: u64, channels: u8) {
        let mut status = self.status.lock();
        status.started_ns = ns;
        status.channels = channels;
    }
    pub(crate) fn frame(&self, bytes: usize, ns: u64) {
        if self.clock.expected == VIDEO | AUDIO {
            self.status.lock().frames.push((bytes, ns));
        }
    }
    pub(crate) fn finish(&self, message: &str, saved: bool) {
        let mut status = self.status.lock();
        status.finished = true;
        status.saved = saved;
        status.message = message.into();
        drop(status);
        if !saved {
            self.stop();
        }
        super::service::notify_work();
    }
}

pub(super) fn recognizes(name: &str) -> bool {
    Kind::parse(name).is_some()
}
pub(super) fn start(name: &str, frontend: Frontend) -> Result<(), String> {
    let kind = Kind::parse(name).ok_or("capture: unknown helper")?;
    // These native helpers record the whole station. Guest shells must use
    // Spirit's explicitly admitted frame observation instead.
    if tui::guest_frontend_account(frontend).is_some() {
        return Err("capture: desktop recording requires a human terminal".into());
    }
    let Some((target, spawner)) = helper::admit(name, frontend)? else {
        return Ok(());
    };
    let token = match menu_task(kind, target.clone()) {
        Ok(token) => token,
        Err(_) => {
            tui::cancel_native_attach(&target);
            super::MatrixSlots::drop_slot(Some(name));
            return Err("capture: helper task pool is full".into());
        }
    };
    spawner.spawn(token);
    Ok(())
}

struct Pictures {
    remaining: u8,
    next: u64,
}
struct Menu {
    kind: Kind,
    selected: usize,
    input: Input,
    pictures: Option<Pictures>,
    pending_pictures: usize,
    work: Option<helper::Work>,
    video: Option<Recording>,
    audio: Option<Recording>,
    message: String,
    result: String,
    saved: Vec<String>,
    seconds: u32,
    muxing: Option<Arc<Mutex<Option<Result<String, String>>>>>,
}
impl Menu {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            selected: 0,
            input: Input::default(),
            pictures: None,
            pending_pictures: 0,
            work: None,
            video: None,
            audio: None,
            message: String::new(),
            result: String::new(),
            saved: Vec::new(),
            seconds: 0,
            muxing: None,
        }
    }
    fn busy(&self) -> bool {
        self.video.is_some()
            || self.audio.is_some()
            || self.pictures.is_some()
            || self.muxing.is_some()
    }
    fn working(&self) -> bool {
        self.busy() || self.pending_pictures != 0
    }
    fn sync_work(&mut self, target: &MatrixTarget) {
        if self.working() {
            if self.work.is_none() {
                self.work = Some(helper::Work::new(target));
            }
        } else {
            self.work = None;
        }
    }
    fn labels(&self) -> Vec<&'static str> {
        if self.busy() {
            alloc::vec![
                if self.pictures.is_some() {
                    "Cancel pictures"
                } else if self.muxing.is_some() {
                    "Saving combined file…"
                } else {
                    "Stop and save"
                },
                "Return"
            ]
        } else {
            let mut labels = if self.kind == Kind::Pic {
                PIC_LABELS.to_vec()
            } else if self.audio_menu() {
                AUDIO_LABELS.to_vec()
            } else {
                RECORD_LABELS.to_vec()
            };
            labels.push("Return");
            labels
        }
    }
    fn layout(&self, rows: usize) -> (usize, usize, usize) {
        let first = if rows >= 14 && self.audio_menu() && !self.busy() { 5 }
            else if rows >= 12 { 4 } else { 2 };
        let visible = rows
            .saturating_sub(first + 2 + usize::from(self.return_gap(rows)))
            .max(1)
            .min(self.labels().len());
        let offset = self.selected.saturating_sub(visible - 1);
        (first, visible, offset)
    }
    fn status_row(&self, rows: usize) -> usize {
        let (first, visible, offset) = self.layout(rows);
        let gap = usize::from(self.return_gap(rows) && offset + visible == self.labels().len());
        (first + visible + gap + 1).min(rows.saturating_sub(2))
    }
    fn audio_menu(&self) -> bool {
        matches!(self.kind, Kind::Aud | Kind::Mic)
    }
    fn return_gap(&self, rows: usize) -> bool {
        self.audio_menu() && !self.busy() && rows >= 14
    }
    fn label_row(&self, first: usize, index: usize, offset: usize, rows: usize) -> usize {
        first + index - offset
            + usize::from(self.return_gap(rows) && index + 1 == self.labels().len())
    }
    fn action(&mut self, action: Action, target: &MatrixTarget, rows: usize, now: u64) -> bool {
        let labels = self.labels();
        self.selected = self.selected.min(labels.len() - 1);
        match action {
            Action::Up => self.selected = (self.selected + labels.len() - 1) % labels.len(),
            Action::Down => self.selected = (self.selected + 1) % labels.len(),
            Action::Quit => {
                tui::native_return(target);
                return true;
            }
            Action::Click(row) => {
                if row == 1 {
                    tui::native_return(target);
                    return true;
                }
                let (first, visible, offset) = self.layout(rows);
                let Some(index) = (offset..offset + visible)
                    .find(|&index| self.label_row(first, index, offset, rows) == row)
                else {
                    return false;
                };
                self.selected = index;
                if self.selected == labels.len() - 1 {
                    tui::native_return(target);
                    return true;
                }
                self.choose(target, now);
            }
            Action::Choose => {
                if self.selected == labels.len() - 1 {
                    tui::native_return(target);
                    return true;
                }
                self.choose(target, now);
            }
        }
        false
    }
    fn choose(&mut self, target: &MatrixTarget, now: u64) {
        if self.selected == self.labels().len() - 1 {
            tui::native_return(target);
            return;
        }
        if self.muxing.is_some() {
            return;
        }
        if self.busy() {
            let pictures_cancelled = self.pictures.take().is_some();
            for recording in self.video.iter().chain(self.audio.iter()) {
                recording.stop();
            }
            self.message = if pictures_cancelled {
                "Pictures cancelled."
            } else {
                "Stopping and saving…"
            }
            .into();
            return;
        }
        if self.kind == Kind::Pic {
            self.pictures = Some(Pictures {
                remaining: if self.selected == 2 { 3 } else { 1 },
                next: now
                    + if self.selected == 1 {
                        10_000_000_000
                    } else {
                        0
                    },
            });
            self.message = "Picture scheduled.".into();
            self.selected = 0;
        } else {
            let seconds = DURATIONS[self.selected];
            match self.record(target, seconds) {
                Ok(()) => self.message = "Arming recording…".into(),
                Err(error) => self.problem(error),
            }
            self.selected = 0;
        }
    }
    fn problem(&mut self, error: &str) {
        self.result = error_result(error);
        self.message.clear();
    }
    fn notice(&mut self, notice: &str) {
        self.pending_pictures = self.pending_pictures.saturating_sub(1);
        self.result = single_line(notice);
        if self.pictures.is_none() && self.pending_pictures == 0 {
            self.message.clear();
        }
    }
    fn result_line(&self, cols: usize) -> String {
        let chars: Vec<char> = self.result.chars().collect();
        if chars.len() <= cols {
            return self.result.clone();
        }
        if cols == 0 {
            return String::new();
        }
        let available = cols - 1;
        if self.result.starts_with("Saved: ") {
            // Keep both the filename's identifying prefix and its extension.
            let tail = available / 2;
            chars[..available - tail]
                .iter()
                .chain(core::iter::once(&'…'))
                .chain(chars[chars.len() - tail..].iter())
                .copied()
                .collect()
        } else {
            chars[..available]
                .iter()
                .copied()
                .chain(core::iter::once('…'))
                .collect()
        }
    }
    fn record(&mut self, target: &MatrixTarget, seconds: u32) -> Result<(), &'static str> {
        if self.kind == Kind::Vaud {
            crate::log!("in maintainance to audio refactor\n");
            return Err("in maintainance to audio refactor");
        }
        let disk = crate::ui4::writable_capture_root_handle()
            .ok_or("No writable TRUEOSFS root is mounted.")?;
        let expected = match self.kind {
            Kind::Vid => VIDEO,
            Kind::Aud | Kind::Mic => AUDIO,
            _ => VIDEO | AUDIO,
        };
        let clock = Clock::new(expected, seconds);
        let wall = crate::chronos::best_effort_unix_time_seconds().unwrap_or(0);
        let now = crate::chronos::monotonic_nanos();
        let prefix = if self.kind == Kind::Mic { "aud" } else { self.kind.name() };
        let name = format!("{prefix}-{wall}-{now}");
        // Temporary proven outputs are retained if either capture or mux fails.
        if expected & VIDEO != 0 {
            #[cfg(feature = "trueos_h264_encode_stream")]
            {
                let recording =
                    Recording::new(disk, format!("screenfilms/{name}.h264"), clock.clone(), VIDEO);
                crate::ui4::request_capture_film(target.clone(), recording.clone())?;
                self.video = Some(recording);
            }
            #[cfg(not(feature = "trueos_h264_encode_stream"))]
            return Err("Hardware encoder support is disabled in this build.");
        }
        if expected == AUDIO {
            let recording = Recording::new(disk, format!("recordings/{name}.wav"), clock, AUDIO);
            let source = if self.kind == Kind::Mic {
                audio::Source::Microphone
            } else {
                audio::Source::Playback
            };
            audio::request(target.clone(), recording.clone(), source)?;
            self.audio = Some(recording);
        }
        self.seconds = seconds;
        Ok(())
    }
    fn frame(&self, cols: usize, rows: usize, now: u64) -> Vec<String> {
        let labels = self.labels();
        let (first, visible, offset) = self.layout(rows);
        let mut lines = alloc::vec![String::new(); rows];
        lines[0] = self.kind.title().into();
        if first >= 4 && self.kind == Kind::Mic {
            lines[2] = format!("{} Local mic / line-in unavailable.", audio::source_status());
        } else if first == 4 && !self.audio_menu() {
            lines[2] = "Choose an operation.".into();
        }
        if self.audio_menu() && !self.busy() && first == 5 {
            lines[4] = "Select Record duration".into();
        }
        for i in 0..visible {
            let index = i + offset;
            let row = self.label_row(first, index, offset, rows);
            lines[row] =
                format!("  {} {}", if index == self.selected { "›" } else { " " }, labels[index]);
        }
        // Progress never replaces the last saved filename or failure.
        let status_row = self.status_row(rows);
        let status = if let Some(pictures) = &self.pictures {
            format!(
                "{} picture(s) remaining; next in {} sec. {}",
                pictures.remaining,
                pictures.next.saturating_sub(now).div_ceil(1_000_000_000),
                self.message
            )
        } else if self.video.is_some() || self.audio.is_some() {
            let recording = self.video.as_ref().or(self.audio.as_ref()).unwrap();
            let epoch = recording.clock.epoch.load(Ordering::Acquire);
            if epoch == 0 || now < epoch {
                self.message.clone()
            } else if self.audio_menu() && recording.stopped() {
                "Saving WAV…".into()
            } else if self.audio_menu() {
                let started = recording.status.lock().started_ns;
                if started == 0 {
                    self.message.clone()
                } else {
                    let elapsed = now.saturating_sub(started) / 1_000_000_000;
                    format!("{} / {} sec", elapsed.min(u64::from(self.seconds)), self.seconds)
                }
            } else {
                format!(
                    "{} / {} sec{}  {}",
                    now.saturating_sub(epoch) / 1_000_000_000,
                    self.seconds,
                    if recording.stopped() {
                        " · saving"
                    } else {
                        ""
                    },
                    self.message
                )
            }
        } else if self.kind == Kind::Mic && first < 4 && self.message.is_empty() {
            audio::source_status().into()
        } else {
            self.message.clone()
        };
        lines[status_row] = if self.working() {
            format!("{} {}", helper::spinner(now), status)
        } else {
            status
        };
        if self.audio_menu() && self.result.starts_with("Error: ") {
            lines[status_row + 1] = self.result_line(cols);
        } else if self.audio_menu() && !self.saved.is_empty() {
            if status_row + 1 < rows {
                lines[status_row + 1] = "Saved".into();
            }
            for (index, name) in self.saved.iter().rev().take(rows.saturating_sub(status_row + 2)).enumerate() {
                lines[status_row + 2 + index] = format!("  {name}");
            }
        } else {
            lines[status_row + 1] = self.result_line(cols);
        }
        if !self.audio_menu() && status_row + 3 < rows {
            for (index, recording) in self.video.iter().chain(self.audio.iter()).enumerate() {
                let status = recording.status.lock();
                lines[status_row + 2 + index] = if status.message.is_empty() {
                    format!("trueosfs:/{}", recording.path)
                } else {
                    status.message.clone()
                };
            }
        }
        lines[1] = if cols < 70 {
            "↑/↓ j/k  Enter choose  Esc/q Return".into()
        } else {
            FOOTER.into()
        };
        lines
    }

    fn pictures(&mut self, target: &MatrixTarget, now: u64) {
        let Some(pictures) = self.pictures.as_mut() else {
            return;
        };
        if now < pictures.next {
            return;
        }
        if crate::ui4::writable_capture_root_handle().is_none() {
            self.pictures = None;
            self.problem("No writable TRUEOSFS root is mounted.");
            return;
        }
        let previous = LAST_SHOT.load(Ordering::Acquire);
        if previous != 0 && now.saturating_sub(previous - 1) < MIN_SHOT_NS {
            self.pictures = None;
            self.problem("Please wait 250 ms between pictures.");
            return;
        }
        if LAST_SHOT
            .compare_exchange(previous, now.saturating_add(1), Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        match crate::ui4::request_wd_postblend_capture(Some(target.clone()), None) {
            Ok(()) => {
                self.pending_pictures += 1;
                self.message = "Picture armed; waiting for capture and save…".into();
                pictures.remaining -= 1;
                pictures.next = now + 3_000_000_000;
                if pictures.remaining == 0 {
                    self.pictures = None;
                }
            }
            Err(error) => {
                self.pictures = None;
                self.problem(error);
            }
        }
    }
    fn recordings(&mut self, target: &MatrixTarget) {
        if let Some(muxing) = &self.muxing {
            let Some(result) = muxing.lock().take() else {
                return;
            };
            self.message = match result {
                Ok(path) => {
                    self.result = saved_result(&path);
                    format!("Saved trueosfs:/{path}")
                }
                Err(error) => {
                    self.result = error_result(&error);
                    format!("{error}; source H.264/WAV retained.")
                }
            };
            self.muxing = None;
        } else {
            if self.video.is_none() && self.audio.is_none() {
                return;
            }
            if self
                .video
                .iter()
                .chain(self.audio.iter())
                .any(|r| !r.status.lock().finished)
            {
                return;
            }
            if self.kind == Kind::Vaud && self.video.is_some() && self.audio.is_some() {
                let video = self.video.as_ref().unwrap();
                let audio = self.audio.as_ref().unwrap();
                if video.status.lock().saved && audio.status.lock().saved {
                    let status = Arc::new(Mutex::new(None));
                    if let Some(spawner) = crate::workers::pick_eff_background_spawner_with_slot()
                        .map(|(_, _, spawner)| spawner)
                        .or_else(crate::workers::pick_background_spawner)
                    {
                        if let Ok(token) = mux_task(video.clone(), audio.clone(), status.clone()) {
                            spawner.spawn(token);
                            self.muxing = Some(status);
                            self.message = "Combining video and audio into one MKV…".into();
                            return;
                        }
                    }
                    self.message = "Cannot start mux; source H.264/WAV retained.".into();
                    self.result = error_result("Cannot start combined-file save.");
                } else {
                    let failed = self
                        .video
                        .iter()
                        .chain(self.audio.iter())
                        .find(|recording| !recording.status.lock().saved)
                        .unwrap();
                    self.result = error_result(&failed.status.lock().message);
                    self.message =
                        "Capture failed; available source files and recovery chunks retained."
                            .into();
                }
            } else {
                let recording = self.video.as_ref().or(self.audio.as_ref()).unwrap();
                let status = recording.status.lock();
                self.result = if status.saved {
                    if self.audio_menu() {
                        self.saved.push(recording.path.rsplit('/').next().unwrap_or(&recording.path).into());
                        if self.saved.len() > 32 {
                            self.saved.remove(0);
                        }
                    }
                    saved_result(&recording.path)
                } else {
                    error_result(&status.message)
                };
                self.message = status.message.clone();
            }
        }
        print_line(target, &self.message);
        self.message.clear();
        self.video = None;
        self.audio = None;
        self.selected = 0;
    }
}

#[trueos_executor::task(pool_size = 5)]
async fn menu_task(kind: Kind, target: MatrixTarget) {
    let mut menu = Menu::new(kind);
    let mut screen = Screen::default();
    while let Some((bytes, notices)) = tui::native_read(&target) {
        let now = crate::chronos::monotonic_nanos();
        let Some(surface) = tui::surface(&target) else {
            break;
        };
        let mut actions = menu.input.feed(&bytes, now);
        if let Some(action) = menu.input.timeout(now) {
            actions.push(action);
        }
        for action in actions {
            if menu.action(action, &target, surface.rows as usize, now) {
                break;
            }
        }
        for notice in notices {
            menu.notice(&notice);
        }
        menu.pictures(&target, now);
        menu.recordings(&target);
        menu.sync_work(&target);
        let frame = menu.frame(surface.cols as usize, surface.rows as usize, now);
        if menu.audio_menu() {
            let rows = surface.rows as usize;
            let (first, visible, offset) = menu.layout(rows);
            let mut bold = Vec::new();
            if !menu.busy() && first == 5 {
                bold.push(4);
            }
            let last = menu.labels().len() - 1;
            if last >= offset && last < offset + visible {
                bold.push(menu.label_row(first, last, offset, rows));
            }
            screen.paint_bold(&target, &frame, surface.cols as usize, rows, &bold);
        } else {
            screen.paint(&target, &frame, surface.cols as usize, surface.rows as usize);
        }
        Timer::after(Duration::from_millis(20)).await;
    }
    for recording in menu.video.iter().chain(menu.audio.iter()) {
        recording.stop();
    }
}

#[trueos_executor::task(pool_size = 1)]
async fn mux_task(
    video: Recording,
    audio: Recording,
    status: Arc<Mutex<Option<Result<String, String>>>>,
) {
    #[cfg(feature = "trueos_h264_encode_stream")]
    let result = mux::save(&video, &audio).await.map_err(String::from);
    #[cfg(not(feature = "trueos_h264_encode_stream"))]
    let result = {
        let _ = (video, audio);
        Err(String::from("Hardware encoder support is disabled in this build."))
    };
    *status.lock() = Some(result);
    super::service::notify_work();
}

/// Capture status belongs to the exact slot lifetime.
pub(crate) fn print_line(target: &MatrixTarget, text: &str) {
    super::MatrixSlots::echo_output(&super::matrix_target_slot_lease(target), text.into());
}
pub(crate) fn interrupted(target: &MatrixTarget) -> bool {
    !super::matrix_target::matrix_slot_is_live(&super::matrix_target_slot_lease(target))
}
