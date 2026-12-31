//! User input and on-demand headless startup for the Codex conversation.
//!
//! This kernel UI4 frame launches Codex from AppDB, installing its bundle on demand.
//! It retains the exact receiver selected at open, so changing or retiring a
//! Codex conversation cannot silently redirect the user's message.

#[path = "codex_attachments.rs"]
mod attachments;
#[path = "codex_prompt_editor.rs"]
mod editor;

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};
use embassy_sync::signal::Signal;
use spin::Mutex;
use trueos_time::{Duration, Instant, Timer};

use super::{
    DamageRect, FrameBuffering, FrameCadence, FrameContent, FrameHandle, FrameSpec, OutputId,
    PremultipliedRgba8, ScanoutFormat, Ui4CursorSource, Ui4InputEvent, WindowCreate, WindowId,
    WindowInteraction, WindowOwner, WindowPlacement, WindowPlane, WindowSessionCloseRequest,
    WindowSessionId,
};
use crate::r::services::{codex_input_service as codex, shell3_font_service as font};

const OWNER: WindowOwner = WindowOwner::CODEX_PROMPT_SERVICE;
use crate::spirit::{
    GREETING_GRID_HEIGHT_MM as HEIGHT_MM, GREETING_GRID_SCALE as GRID_SCALE,
    GREETING_GRID_WIDTH_MM as WIDTH_MM,
};
const POLL_MS: u64 = 16;
const LAUNCH_NOTICE_MS: u64 = 2_500;
const CARET_BLINK_MS: u64 = 500;
const VOICE_NOTICE_MS: u64 = 3_000;
const VOICE_NOTICE: &str = "Voice activation detected";

struct AttachmentRequest {
    source: Ui4CursorSource,
    anchor: (u32, u32),
    target: Option<codex::Target>,
    paths: Vec<String>,
    previews: Vec<(Arc<super::drag_drop::DragPreview>, (u32, u32))>,
}

enum OpenRequest {
    Attachments(AttachmentRequest),
    Voice { occurred_at: Option<u64> },
}

#[derive(Default)]
struct PromptAdmission {
    pending: Option<OpenRequest>,
    occupied: bool,
}

impl PromptAdmission {
    fn request_voice(&mut self, occurred_at: Option<u64>) -> bool {
        if self.occupied || self.pending.is_some() {
            return false;
        }
        self.pending = Some(OpenRequest::Voice { occurred_at });
        true
    }
}

// Reserve the singleton before awaiting UI work, and through its exit visual.
static ADMISSION: Mutex<PromptAdmission> = Mutex::new(PromptAdmission {
    pending: None,
    occupied: false,
});
static SUBMITTING: AtomicBool = AtomicBool::new(false);
static ACTIVE_TARGET: Mutex<Option<codex::Target>> = Mutex::new(None);
// Reserved paths include pending drops, so admission is atomic across polls.
static RESERVED_PATHS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static ATTACHMENT_VISUALS: Mutex<Vec<(Arc<super::drag_drop::DragPreview>, u32, u32)>> =
    Mutex::new(Vec::new());

pub(super) fn attachment_visuals() -> Vec<(Arc<super::drag_drop::DragPreview>, u32, u32)> {
    ATTACHMENT_VISUALS.lock().clone()
}

struct AttachedPreview {
    preview: Arc<super::drag_drop::DragPreview>,
    from: (u32, u32),
    since: Instant,
}

static OPEN_SIGNAL: Signal<crate::wait::EmbassySpinRawMutex, ()> = Signal::new();

struct ActivePrompt {
    session: WindowSessionId,
    frame: FrameHandle,
    window: WindowId,
    target: Option<codex::Target>,
    width: u32,
    height: u32,
    editor: editor::Editor,
    glyphs: BTreeMap<char, Vec<u8>>,
    dirty: bool,
    caret_visible: bool,
    blink: Instant,
    submitted: bool,
    paths: Vec<String>,
    previews: Vec<AttachedPreview>,
    seed: Option<&'static str>,
    seed_tick: Instant,
    launch: Option<ColdLaunch>,
    voice: Option<VoiceNotice>,
}

enum VoiceNotice {
    AwaitingPresentation(Instant),
    VisibleUntil(Instant),
}

impl VoiceNotice {
    fn deadline(&self) -> Instant {
        match *self {
            Self::AwaitingPresentation(deadline) | Self::VisibleUntil(deadline) => deadline,
        }
    }

    fn should_close(&mut self, now: Instant, presented_at: Option<Instant>) -> bool {
        if matches!(self, Self::AwaitingPresentation(_))
            && let Some(presented_at) = presented_at
        {
            *self = Self::VisibleUntil(presented_at + Duration::from_millis(VOICE_NOTICE_MS));
        }
        now >= self.deadline()
    }
}

// The installer and Codex each keep their Matrix slot through the exit
// callback. Take the result before admitting the next launch on the UI task.
#[derive(Default)]
struct LaunchState {
    run: Option<(u8, u64)>,
    finished: Option<Result<(), String>>,
}

struct LaunchStatus(Arc<Mutex<LaunchState>>);
impl crate::hv::launcher::LaunchObserver for LaunchStatus {
    fn started(&self, vm: u8) {
        self.0.lock().run = crate::hv::vm_run_generation(vm).map(|run| (vm, run));
    }

    fn finished(
        &self,
        target: &crate::shell3::MatrixTarget,
        _: Option<u8>,
        error: Option<&str>,
        reason: Option<&str>,
    ) {
        let error = error.or_else(|| reason.filter(|reason| reason.starts_with("apps:info:")));
        crate::hv::matrix::discard(target);
        self.0.lock().finished = Some(error.map_or(Ok(()), |error| {
            Err(error.strip_prefix("apps:info:").unwrap_or(error).into())
        }));
    }
}

struct ColdLaunch {
    opened: Instant,
    installing: bool,
    state: Arc<Mutex<LaunchState>>,
    notice: &'static str,
    error: Option<String>,
}

fn launch_codex(state: Arc<Mutex<LaunchState>>, allow_install: bool) -> Result<bool, String> {
    for vm in 0..crate::allcaps::hv::VM_ID_LIMIT {
        let vm = vm as u8;
        let status = crate::hv::vm_state(vm);
        if (status.running || status.starting)
            && let Some(run) = crate::hv::vm_run_generation(vm)
            && crate::hv::blueprint_current_run_archive(vm, run).as_deref() == Some("codex.bp")
        {
            state.lock().run = Some((vm, run));
            return Ok(false);
        }
    }
    let (mut request, installing) = if let Some(bytes) = crate::app_db::get("codex.bp")? {
        let mut request = crate::hv::launcher::LaunchRequest::new("codex.bp".into(), bytes);
        request.console_surface = crate::hv::BlueprintConsoleSurface::Terminal;
        (request, false)
    } else if allow_install {
        let bytes = crate::app_db::get("apps.bp")?
            .ok_or_else(|| String::from("App Store is unavailable."))?;
        let mut request = crate::hv::launcher::LaunchRequest::new("apps.bp".into(), bytes);
        request.script = Some("install codex\n".into());
        (request, true)
    } else {
        return Err("The App Store could not install Codex.".into());
    };
    request.signal_codex_startup = true;
    crate::hv::launcher::enqueue(request, Some(alloc::boxed::Box::new(LaunchStatus(state))))?;
    Ok(installing)
}

impl ColdLaunch {
    fn is_pending(&self) -> bool {
        self.error.is_none() && (self.installing || self.state.lock().run.is_none())
    }

    fn update(&mut self) -> Option<codex::Target> {
        if self.error.is_some() {
            return None;
        }
        let (run, finished) = {
            let mut state = self.state.lock();
            (state.run, state.finished.take())
        };
        if let Some(result) = finished {
            match result {
                Ok(()) if self.installing => {
                    self.state = Arc::new(Mutex::new(LaunchState::default()));
                    match launch_codex(self.state.clone(), false) {
                        Ok(installing) => self.installing = installing,
                        Err(error) => self.error = Some(error),
                    }
                }
                Ok(()) => {
                    self.error = Some("Codex stopped. Open Codex CLI in Shell3 to continue.".into())
                }
                Err(error) => self.error = Some(error),
            }
            return None;
        }
        if self.installing {
            return None;
        }
        let (vm, generation) = run?;
        let status = crate::hv::vm_state(vm);
        if crate::hv::vm_run_generation(vm) != Some(generation)
            || (!status.running && !status.starting)
        {
            self.error = Some("Codex stopped during startup.".into());
            return None;
        }
        codex::current_target().filter(|target| target.belongs_to_run(vm, generation))
    }
}

/// Queue one display-only notice from a voice activation event.
pub(crate) fn request_voice_notice() -> bool {
    let occurred_at = crate::chronos::best_effort_unix_time_seconds();
    let accepted = ADMISSION.lock().request_voice(occurred_at);
    if accepted {
        OPEN_SIGNAL.signal(());
    }
    accepted
}

/// Route a wake word to the same visible Codex terminal that can receive F8.
pub(crate) fn request_voice_start() -> bool {
    let Some(frame) = super::selected_frame()
        .filter(|frame| frame.owner == WindowOwner::SHELL3_SERVICE)
    else {
        return false;
    };
    let Some((vm, run)) = crate::shell3::tui::vm_run_for_window(frame.window) else {
        return false;
    };
    super::selected_frame() == Some(frame) && codex::request_voice_start(vm, run)
}

/// Queue only copied references. Called under the input broker's gesture lock;
/// frame creation, focus, animation and file I/O happen on the service task.
pub(super) fn request_attachments(
    source: Ui4CursorSource,
    anchor: (u32, u32),
    expected: codex::Target,
    data: &[u8],
    preview: Arc<super::drag_drop::DragPreview>,
) -> bool {
    let Some(paths) = attachments::decode(data) else {
        return false;
    };
    let retained = *ACTIVE_TARGET.lock();
    let Some(target) = retained.or_else(codex::current_target) else {
        return false;
    };
    if target != expected || !codex::is_target_live(&target) {
        return false;
    }
    let mut admission = ADMISSION.lock();
    if SUBMITTING.load(Ordering::Acquire) {
        return false;
    }
    let mut reserved = RESERVED_PATHS.lock();
    let mut combined = reserved.clone();
    if !attachments::accumulate(&mut combined, &paths) {
        return false;
    }
    if let Some(OpenRequest::Attachments(request)) = admission.pending.as_mut() {
        if request.target != Some(target)
            || request.previews.len() >= attachments::LIMIT
            || !attachments::accumulate(&mut request.paths, &paths)
        {
            return false;
        }
        request.previews.push((preview, anchor));
    } else {
        admission.pending = Some(OpenRequest::Attachments(AttachmentRequest {
            source,
            anchor,
            target: Some(target),
            paths,
            previews: alloc::vec![(preview, anchor)],
        }));
    }
    *reserved = combined;
    OPEN_SIGNAL.signal(());
    true
}

#[trueos_executor::task(pool_size = 1)]
pub(crate) async fn ui4_codex_prompt_service_task() {
    let mut active: Option<ActivePrompt> = None;
    let mut detached: Option<ColdLaunch> = None;
    let mut closing = None;
    loop {
        // Sleep while closed until a request arrives.
        if active.is_none() && detached.is_none() && closing.is_none() {
            OPEN_SIGNAL.wait().await;
        }
        if closing.is_some_and(|window| super::window_is_closed(OWNER, window)) {
            ADMISSION.lock().occupied = false;
            closing = None;
        }
        let request = {
            let mut admission = ADMISSION.lock();
            if active.as_ref().is_some_and(|prompt| prompt.voice.is_some()) {
                // Leave a real drop queued until the display-only notice closes.
                None
            } else {
                let request = admission.pending.take();
                admission.occupied |= request.is_some();
                request
            }
        };
        if let Some(request) = request {
            if let Some(prompt) = active.as_mut() {
                if let OpenRequest::Attachments(request) = request
                    && prompt.target == request.target
                    && !prompt.submitted
                {
                    append_attachments(prompt, request.paths, request.previews).await;
                }
            } else {
                let opened = match font::prepare().await {
                    Ok(()) => open_prompt(request, &mut detached).await,
                    Err(reason) => Err(reason),
                };
                match opened {
                    Ok(prompt) => {
                        active = Some(prompt);
                        closing = None;
                    }
                    Err(reason) => {
                        let mut admission = ADMISSION.lock();
                        admission.occupied = closing.is_some();
                        *RESERVED_PATHS.lock() = match admission.pending.as_ref() {
                            Some(OpenRequest::Attachments(request)) => request.paths.clone(),
                            _ => Vec::new(),
                        };
                        crate::log_warn!(target: "ui4/codex";
                            "ui4/codex: open rejected reason={}\n", reason);
                    }
                }
            }
        }

        if let Some(prompt) = active.as_mut() {
            let mut close = prompt.submitted
                || super::window_is_closed(OWNER, prompt.window)
                || prompt
                    .target
                    .as_ref()
                    .is_some_and(|target| !codex::is_target_live(target));
            if let Some(voice) = prompt.voice.as_mut() {
                let presented_at = if matches!(voice, VoiceNotice::AwaitingPresentation(_)) {
                    super::window_broker::take_window_first_presentation_time(OWNER, prompt.window)
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let now = Instant::now();
                if let Some(presented_at) = presented_at {
                    crate::log_os::service_important_line(format_args!(
                        "voice-activation: notice=shown window={} at_ms={}\n",
                        prompt.window.raw(),
                        presented_at.as_millis(),
                    ));
                }
                close |= voice.should_close(now, presented_at);
            } else if !close {
                if let Some(launch) = prompt.launch.as_mut() {
                    let previous_notice = launch.notice;
                    let had_error = launch.error.is_some();
                    let was_ready = prompt.target.is_some();
                    if launch.opened.elapsed().as_millis() >= LAUNCH_NOTICE_MS {
                        launch.notice = "Enter your Message: ";
                    }
                    if !was_ready {
                        prompt.target = launch.update();
                        if prompt.target.is_some() {
                            *ACTIVE_TARGET.lock() = prompt.target;
                        }
                    }
                    if previous_notice != launch.notice
                        || had_error != launch.error.is_some()
                        || was_ready != prompt.target.is_some()
                    {
                        prompt.dirty = true;
                        let title = if let Some(error) = launch.error.as_deref() {
                            error
                        } else if prompt.target.is_some() {
                            "Enter your Message: · Enter sends · Shift+Enter new line · Esc closes"
                        } else {
                            launch.notice
                        };
                        let _ = super::set_window_title(OWNER, prompt.window, title);
                    }
                }
                if prompt.seed_tick.elapsed().as_millis() >= 48 {
                    if let Some(seed) = prompt.seed {
                        if !super::spirit_access::is_granted(super::CursorFrameKey::new(
                            OWNER,
                            prompt.window,
                        )) {
                            // The user opened this attachment editor. Its default
                            // question is host UI content; it must not implicitly
                            // grant AI input to a newly created human frame.
                            for character in seed.chars() {
                                let _ = prompt.editor.insert(character);
                            }
                            prompt.seed = None;
                            prompt.dirty = true;
                        } else if crate::spirit::introduce_attachments(prompt.window, seed) {
                            prompt.seed = None;
                        }
                    }
                    prompt.seed_tick = Instant::now();
                }
                crate::spirit::poll_attachment_intro(prompt.window);
                close = process_input(prompt).await;
                update_attachment_visuals(prompt);
            }
            if close {
                if close_prompt(prompt) {
                    if prompt.voice.is_some() {
                        crate::log_os::service_important_line(format_args!(
                            "voice-activation: notice=closed window={} at_ms={}\n",
                            prompt.window.raw(),
                            Instant::now().as_millis(),
                        ));
                    }
                    // Serialize reset with drop admission.
                    let mut admission = ADMISSION.lock();
                    if prompt.voice.is_none() {
                        admission.pending = None;
                        RESERVED_PATHS.lock().clear();
                    }
                    *ACTIVE_TARGET.lock() = None;
                    SUBMITTING.store(false, Ordering::Release);
                    ATTACHMENT_VISUALS.lock().clear();
                    super::input_broker::notify_slot4_visual_change();
                    // Keep the requested launch if the composer closes before admission.
                    if let Some(launch) = prompt.launch.take().filter(ColdLaunch::is_pending) {
                        detached = Some(launch);
                    }
                    closing = Some(prompt.window);
                    active = None;
                }
            } else if prompt.voice.is_none() {
                if prompt.blink.elapsed().as_millis() >= CARET_BLINK_MS {
                    prompt.caret_visible = !prompt.caret_visible;
                    prompt.blink = Instant::now();
                    prompt.dirty = true;
                }
                if prompt.dirty && render_prompt(prompt).await.is_ok() {
                    prompt.dirty = false;
                }
            }
        }
        if let Some(launch) = detached.as_mut() {
            let _ = launch.update();
            if !launch.is_pending() {
                detached = None;
            }
        }
        if active.is_some() || detached.is_some() || closing.is_some() {
            let now = Instant::now();
            let poll = now + Duration::from_millis(POLL_MS);
            let next = active
                .as_ref()
                .and_then(|prompt| prompt.voice.as_ref())
                .map(VoiceNotice::deadline)
                .filter(|&deadline| deadline > now)
                .map_or(poll, |deadline| poll.min(deadline));
            Timer::at(next).await;
        }
    }
}

async fn open_prompt(
    request: OpenRequest,
    detached: &mut Option<ColdLaunch>,
) -> Result<ActivePrompt, &'static str> {
    let (mut attachment, occurred_at) = match request {
        OpenRequest::Voice { occurred_at } => (None, occurred_at),
        OpenRequest::Attachments(request) => (Some(request), None),
    };
    let voice = attachment.is_none();
    let target = attachment.as_ref().and_then(|request| request.target);
    if target
        .as_ref()
        .is_some_and(|target| !codex::is_target_live(target))
    {
        return Err("receiver-retired");
    }
    let output = OutputId::from_slot(0).ok_or("output-unavailable")?;
    let (screen_width, screen_height) = super::output_dimensions().ok_or("scanout-unavailable")?;
    let (width, height) =
        super::physical_extent_pixels(WIDTH_MM, HEIGHT_MM).ok_or("physical-size-unavailable")?;
    if width > screen_width || height > screen_height {
        return Err("sheet-exceeds-scanout");
    }
    let (x, y) = if let Some(request) = &attachment {
        let top_space = request
            .previews
            .first()
            .map_or(0, |(preview, _)| preview.height + 40);
        (
            request.anchor.0.min(screen_width - width),
            request.anchor.1.max(top_space).min(screen_height - height),
        )
    } else if let Some((_, _, left, top, spirit_width, _)) = crate::spirit::marker_anchor() {
        let x = i64::from(left) + (i64::from(spirit_width) - i64::from(width)) / 2;
        let y = i64::from(top) - i64::from(height);
        (
            x.clamp(0, i64::from(screen_width - width)) as u32,
            y.clamp(0, i64::from(screen_height - height)) as u32,
        )
    } else {
        ((screen_width - width) / 2, (screen_height - height) / 2)
    };
    let session = super::begin_window_session(OWNER).map_err(|_| "session-create")?;
    let frame = match super::create_frame(FrameSpec {
        output,
        content: FrameContent::Image,
        cadence: FrameCadence::Dirty,
        buffering: FrameBuffering::Double,
        format: ScanoutFormat::Rgba8888Premultiplied,
        width,
        height,
        base_color: Some(PremultipliedRgba8::TRANSPARENT),
    }) {
        Ok(frame) => frame,
        Err(_) => {
            let _ = super::finish_window_session(OWNER, session);
            return Err("frame-create");
        }
    };
    let window = match super::create_window(WindowCreate {
        owner: OWNER,
        session,
        frame,
        output,
        plane: WindowPlane::Primary,
        placement: WindowPlacement {
            x: x as i32,
            y: y as i32,
            width,
            height,
            z: 100,
            opacity: u8::MAX,
            visible: true,
        },
        interaction: if voice {
            WindowInteraction {
                movable: false,
                maximizable: false,
                receives_input: false,
                hit_testable: false,
                ..WindowInteraction::APPLICATION_FIXED_FRAME
            }
        } else {
            WindowInteraction::APPLICATION_FIXED_FRAME
        },
    }) {
        Ok(window) => window,
        Err(_) => {
            let _ = super::finish_window_session(OWNER, session);
            let _ = super::destroy_frame(frame);
            return Err("window-create");
        }
    };
    let _ = super::set_window_title(
        OWNER,
        window,
        if voice {
            "Voice activation"
        } else {
            "Codex · Enter sends · Shift+Enter new line · Esc closes"
        },
    );
    let mut prompt = ActivePrompt {
        session,
        frame,
        window,
        target,
        width,
        height,
        editor: editor::Editor::default(),
        glyphs: BTreeMap::new(),
        dirty: true,
        caret_visible: !voice,
        blink: Instant::now(),
        submitted: false,
        paths: Vec::new(),
        previews: Vec::new(),
        seed: None,
        seed_tick: Instant::now(),
        launch: (!voice && target.is_none()).then(|| ColdLaunch {
            opened: Instant::now(),
            installing: false,
            state: Arc::new(Mutex::new(LaunchState::default())),
            notice: "Launching Codex",
            error: None,
        }),
        voice: None,
    };
    if let Some(request) = &mut attachment {
        append_attachments(
            &mut prompt,
            core::mem::take(&mut request.paths),
            core::mem::take(&mut request.previews),
        )
        .await;
    } else {
        for character in VOICE_NOTICE.chars() {
            let _ = prompt.editor.insert(character);
        }
        if let Some(occurred_at) = occurred_at {
            let seconds = crate::locale::local_unix_time_seconds(occurred_at) % 86_400;
            let time = alloc::format!(
                "\n{:02}:{:02}:{:02}",
                seconds / 3_600,
                seconds / 60 % 60,
                seconds % 60,
            );
            for character in time.chars() {
                let _ = prompt.editor.insert(character);
            }
        }
    }
    if render_prompt(&mut prompt).await.is_err() {
        let _ = close_prompt(&prompt);
        return Err("initial-render");
    }
    prompt.dirty = false;
    let Some(request) = attachment else {
        prompt.voice = Some(VoiceNotice::AwaitingPresentation(
            Instant::now() + Duration::from_millis(VOICE_NOTICE_MS),
        ));
        return Ok(prompt);
    };
    // Select only through the same cursor/combo which requested the panel.
    // UI4 retains other cursors' independent selections and keyboard routes.
    if super::input_broker::select_window_for_cursor_at(
        request.source,
        OWNER,
        window,
        request.anchor.0,
        request.anchor.1,
    )
    .is_err()
    {
        let _ = close_prompt(&prompt);
        return Err("selection");
    }
    *ACTIVE_TARGET.lock() = prompt.target;
    if prompt.launch.is_some() && detached.is_some() {
        prompt.launch = detached.take();
        prompt.dirty = true;
    } else if let Some(launch) = prompt.launch.as_mut() {
        let _ = super::set_window_title(OWNER, window, "Codex · launching · Esc closes");
        match launch_codex(launch.state.clone(), true) {
            Ok(installing) => launch.installing = installing,
            Err(error) => {
                let _ = super::set_window_title(OWNER, window, &error);
                launch.error = Some(error);
                prompt.dirty = true;
            }
        }
    }
    Ok(prompt)
}

async fn append_attachments(
    prompt: &mut ActivePrompt,
    paths: Vec<String>,
    previews: Vec<(Arc<super::drag_drop::DragPreview>, (u32, u32))>,
) {
    let first = prompt.paths.is_empty();
    if !attachments::accumulate(&mut prompt.paths, &paths) {
        let _ = super::set_window_title(
            OWNER,
            prompt.window,
            "Codex · attachment limit 16 · drop not added",
        );
        return;
    }
    if first && !prompt.paths.is_empty() && prompt.editor.text().is_empty() {
        let (mut files, mut folders, mut unknown) = (0, 0, 0);
        for path in &prompt.paths {
            let kind = async {
                let name = crate::r::path::FsPath::parse(path, false)
                    .ok()?
                    .to_relative_string();
                let disk = crate::r::fs::volatile_files::selected_disk(&name)?;
                crate::r::fs::trueosfs::node_info_async(disk, &name)
                    .await
                    .ok()?
            }
            .await
            .map(|info| info.kind);
            match kind {
                Some(crate::r::fs::trueosfs::NodeKind::File) => files += 1,
                Some(crate::r::fs::trueosfs::NodeKind::Directory) => folders += 1,
                None => unknown += 1,
            }
        }
        prompt.seed = Some(attachments::question(files, folders, unknown));
    }
    for (preview, from) in previews {
        if prompt.previews.len() < attachments::LIMIT {
            prompt.previews.push(AttachedPreview {
                preview,
                from,
                since: Instant::now(),
            });
        }
    }
    let title = alloc::format!(
        "Codex · {} attachments / 16 · Enter sends · Esc closes",
        prompt.paths.len()
    );
    let _ = super::set_window_title(OWNER, prompt.window, &title);
}

fn update_attachment_visuals(prompt: &ActivePrompt) {
    let Some(window) = super::window_broker::window_snapshot(OWNER, prompt.window) else {
        return;
    };
    let p = window.presentation_placement;
    if !p.visible {
        return;
    }
    let mut visuals = ATTACHMENT_VISUALS.lock();
    let previous = visuals.clone();
    visuals.clear();
    for (index, item) in prompt.previews.iter().enumerate() {
        let t = item.since.elapsed().as_millis().min(350) as i64;
        let tx = i64::from(p.x.max(16)) - 16 + (index as i64 % 4) * i64::from(p.width / 4);
        let ty = i64::from(p.y)
            .saturating_sub(i64::from(item.preview.height) + 24)
            .max(0)
            + (index as i64 / 4) * 4;
        let x = (i64::from(item.from.0) * (350 - t) + tx * t) / 350;
        let y = (i64::from(item.from.1) * (350 - t) + ty * t) / 350;
        visuals.push((item.preview.clone(), x.max(0) as u32, y.max(0) as u32));
    }
    let changed = *visuals != previous;
    drop(visuals);
    if changed {
        super::input_broker::notify_slot4_visual_change();
    }
}

async fn message(prompt: &ActivePrompt) -> Option<String> {
    let mut text = String::from(prompt.editor.text());
    let mut remaining = attachments::INLINE_BUDGET;
    for path in &prompt.paths {
        use core::fmt::Write;
        // Debug quoting preserves spaces, newlines and delimiters unambiguously.
        let _ = write!(text, "\nAttached file/folder path: {:?}", path);
        if remaining == 0 {
            continue;
        }
        let Ok(parsed) = crate::r::path::FsPath::parse(path, false) else {
            continue;
        };
        let name = parsed.to_relative_string();
        let Some(disk) = crate::r::fs::volatile_files::selected_disk(&name) else {
            continue;
        };
        // Pin the file revision and check its size before allocating. Large
        // files and folders stay path-only; growth cannot expand this read.
        let Ok(Some(handle)) = crate::r::fs::trueosfs::file_read_open_async(disk, &name).await
        else {
            continue;
        };
        if handle.data_len() > remaining as u64 {
            continue;
        }
        let mut bytes = alloc::vec![0; handle.data_len() as usize];
        if let Ok(Some(len)) =
            crate::r::fs::trueosfs::file_read_handle_range_async(handle, 0, &mut bytes).await
        {
            if len == bytes.len()
                && let Some(content) = attachments::inline_text(&bytes, remaining)
            {
                remaining -= len;
                let _ = write!(
                    text,
                    "\nSmall text attachment ({} bytes):\n{}\nEnd attachment.\n",
                    len, content
                );
            }
        }
    }
    (text.len() <= codex::MAX_INPUT_BYTES).then_some(text)
}

async fn process_input(prompt: &mut ActivePrompt) -> bool {
    use crate::r::keyboard::*;
    for event in super::take_owner_input_events(OWNER) {
        match event {
            Ui4InputEvent::Keyboard(keyboard) if keyboard.window == prompt.window => {
                let event = keyboard.event;
                if !crate::spirit::attachment_intro_input(prompt.window, &event) {
                    continue;
                }
                prompt.seed = None;
                if event.kind == KEYBOARD_OUTPUT_KIND_TEXT {
                    if let Some(character) = char::from_u32(event.codepoint) {
                        let _ = prompt.editor.insert(character);
                    }
                } else if event.kind == KEYBOARD_OUTPUT_KIND_KEY
                    && event.flags & KEYBOARD_OUTPUT_FLAG_PRESS != 0
                {
                    match event.key_code {
                        KEYBOARD_KEY_ENTER => {
                            const SHIFT: u8 = (1 << 1) | (1 << 5);
                            if event.modifiers & SHIFT != 0 {
                                let _ = prompt.editor.insert('\n');
                            } else if let Some(target) = prompt.target
                                && !prompt.editor.text().trim().is_empty()
                            {
                                // Mark accepted before teardown. A temporarily
                                // busy close must never submit the same text twice.
                                // Freeze admission before awaiting disk I/O, then include
                                // any drop accepted since this poll began.
                                SUBMITTING.store(true, Ordering::Release);
                                let pending = ADMISSION.lock().pending.take();
                                if let Some(OpenRequest::Attachments(request)) = pending {
                                    if request.target == prompt.target {
                                        append_attachments(prompt, request.paths, request.previews)
                                            .await;
                                    }
                                }
                                if let Some(text) = message(prompt).await
                                    && codex::submit(&target, &text).is_ok()
                                {
                                    prompt.submitted = true;
                                    return true;
                                } else {
                                    SUBMITTING.store(false, Ordering::Release);
                                    let _ = super::set_window_title(
                                        OWNER,
                                        prompt.window,
                                        "Codex · send unavailable or message too long · edit and retry",
                                    );
                                }
                            }
                        }
                        KEYBOARD_KEY_ESCAPE => return true,
                        KEYBOARD_KEY_BACKSPACE => prompt.editor.backspace(),
                        KEYBOARD_KEY_DELETE => prompt.editor.delete(),
                        KEYBOARD_KEY_ARROW_LEFT => prompt.editor.left(),
                        KEYBOARD_KEY_ARROW_RIGHT => prompt.editor.right(),
                        KEYBOARD_KEY_ARROW_UP => prompt.editor.vertical(-1),
                        KEYBOARD_KEY_ARROW_DOWN => prompt.editor.vertical(1),
                        KEYBOARD_KEY_HOME => prompt.editor.home(),
                        KEYBOARD_KEY_END => prompt.editor.end(),
                        KEYBOARD_KEY_TAB => {
                            let _ = prompt.editor.insert('\t');
                        }
                        // Space arrives as text through the keyboard translator.
                        _ => {}
                    }
                } else {
                    continue;
                }
                prompt.caret_visible = true;
                prompt.blink = Instant::now();
                prompt.dirty = true;
            }
            Ui4InputEvent::Pointer(pointer)
                if pointer.window == prompt.window
                    && pointer.buttons_pressed & 1 != 0
                    && pointer.local_x >= 0
                    && pointer.local_y >= 0 =>
            {
                let column = pointer.local_x as usize * editor::COLUMNS / prompt.width as usize;
                let row = pointer.local_y as usize * editor::ROWS / prompt.height as usize;
                prompt.editor.click(column, row);
                prompt.caret_visible = true;
                prompt.blink = Instant::now();
                prompt.dirty = true;
            }
            _ => {}
        }
    }
    false
}

fn close_prompt(prompt: &ActivePrompt) -> bool {
    crate::spirit::cancel_attachment_intro(prompt.window);
    // UI4 owns scanout-safe frame retirement, including the default Escape
    // close which may already have hidden this window before this poll.
    if super::finish_window_session_with_request(
        OWNER,
        prompt.session,
        WindowSessionCloseRequest::default().animate_and_retire_frames(),
    )
    .is_err()
    {
        return false;
    }
    let _ = super::take_owner_input_events(OWNER);
    true
}

async fn render_prompt(prompt: &mut ActivePrompt) -> Result<(), ()> {
    let notice = prompt
        .launch
        .as_ref()
        .map(|launch| launch.error.as_deref().unwrap_or(launch.notice));
    let show_notice = prompt.editor.text().is_empty() && notice.is_some();
    let cells = if show_notice {
        let mut display = editor::Editor::default();
        for character in notice.unwrap_or_default().chars() {
            let _ = display.insert(character);
        }
        display.visible_cells()
    } else {
        prompt.editor.visible_cells()
    };
    let needed: BTreeSet<char> = cells.iter().map(|cell| cell.character).collect();
    // At most one visible sheet of cached glyphs, irrespective of edits or
    // message length. Each glyph comes from V's shared Microfont rasterizer.
    prompt
        .glyphs
        .retain(|character, _| needed.contains(character));
    for character in needed {
        if !prompt.glyphs.contains_key(&character) {
            let (_, height) = crate::ui4::physical_extent_pixels(5 * GRID_SCALE, 5 * GRID_SCALE)
                .ok_or(())?;
            let glyph = v::vfont::grid_glyph(
                character,
                height,
                crate::ui4::physical_extent_pixels(10, 10).map(|(_, height)| height),
            )
                .map_err(|_| ())?;
            prompt.glyphs.insert(character, glyph);
        }
    }
    let lease = super::acquire_frame_buffer(prompt.frame).map_err(|_| ())?;
    let view = match super::writable_rgba_view(lease) {
        Ok(view) => view,
        Err(_) => {
            let _ = super::cancel_frame_buffer(lease);
            return Err(());
        }
    };
    let pixels = unsafe { core::slice::from_raw_parts_mut(view.virt, view.byte_len) };
    pixels.fill(255);
    for column in 0..=editor::COLUMNS {
        let x = (column as u32 * prompt.width / editor::COLUMNS as u32).min(prompt.width - 1);
        fill_rect(
            pixels,
            view.pitch,
            prompt.width,
            prompt.height,
            x,
            0,
            1,
            prompt.height,
            [190, 190, 190, 255],
        );
    }
    for row in 0..=editor::ROWS {
        let y = (row as u32 * prompt.height / editor::ROWS as u32).min(prompt.height - 1);
        fill_rect(
            pixels,
            view.pitch,
            prompt.width,
            prompt.height,
            0,
            y,
            prompt.width,
            1,
            [190, 190, 190, 255],
        );
    }
    for cell in cells {
        if let Some(glyph) = prompt.glyphs.get(&cell.character) {
            let (x, y, width, height) =
                cell_bounds(cell.column, cell.row, prompt.width, prompt.height);
            draw_glyph(
                pixels,
                view.pitch,
                prompt.width,
                prompt.height,
                x,
                y,
                width,
                height,
                glyph,
            );
        }
    }
    if prompt.caret_visible && !show_notice {
        let (column, row) = prompt.editor.caret();
        let (x, y, width, height) = cell_bounds(column, row, prompt.width, prompt.height);
        fill_rect(
            pixels,
            view.pitch,
            prompt.width,
            prompt.height,
            x + width / 2,
            y + 2,
            1,
            height.saturating_sub(4),
            [0, 0, 0, 255],
        );
    }
    crate::intel::dma_flush(view.virt, view.byte_len);
    super::publish_frame_buffer(lease).map_err(|_| ())?;
    super::publish_window_frame(OWNER, prompt.window, DamageRect::FULL).map_err(|_| ())?;
    Ok(())
}

fn cell_bounds(column: usize, row: usize, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let x = column as u32 * width / editor::COLUMNS as u32;
    let y = row as u32 * height / editor::ROWS as u32;
    let right = (column + 1) as u32 * width / editor::COLUMNS as u32;
    let bottom = (row + 1) as u32 * height / editor::ROWS as u32;
    (x, y, right - x, bottom - y)
}

fn draw_glyph(
    pixels: &mut [u8],
    pitch: u32,
    width: u32,
    height: u32,
    cell_x: u32,
    cell_y: u32,
    cell_width: u32,
    cell_height: u32,
    glyph: &[u8],
) {
    if glyph.len() < 8 {
        return;
    }
    let glyph_width = u32::from_le_bytes(glyph[..4].try_into().unwrap());
    let glyph_height = u32::from_le_bytes(glyph[4..8].try_into().unwrap());
    let left = cell_x + cell_width.saturating_sub(glyph_width) / 2;
    let top = cell_y + cell_height.saturating_sub(glyph_height) / 2;
    // Paper crops its white em border inside the ruling, preserving 1px lines.
    for y in 1..glyph_height.saturating_sub(1) {
        for x in 1..glyph_width.saturating_sub(1) {
            let px = left + x;
            let py = top + y;
            if px >= width
                || py >= height
                || px >= cell_x + cell_width
                || py >= cell_y + cell_height
            {
                continue;
            }
            let src = 8 + (y as usize * glyph_width as usize + x as usize) * 4;
            let dst = py as usize * pitch as usize + px as usize * 4;
            if let (Some(source), Some(destination)) =
                (glyph.get(src..src + 4), pixels.get_mut(dst..dst + 4))
            {
                destination.copy_from_slice(source);
            }
        }
    }
}

fn fill_rect(
    pixels: &mut [u8],
    pitch: u32,
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    rect_width: u32,
    rect_height: u32,
    color: [u8; 4],
) {
    for row in y..y.saturating_add(rect_height).min(height) {
        for column in x..x.saturating_add(rect_width).min(width) {
            let offset = row as usize * pitch as usize + column as usize * 4;
            if let Some(pixel) = pixels.get_mut(offset..offset + 4) {
                pixel.copy_from_slice(&color);
            }
        }
    }
}
