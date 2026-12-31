//! HyperVMCP kernel service authority (v1 skeleton).
//!
//! Exposes a structured MCP tool surface (`list_apps`, `refresh_apps`,
//! `start_app`, `stop_app`) so blueprints (such as `hello_world`) and Codex CLI
//! can launch/manage buildins and AppDB blueprints without raw HID ring
//! injection or per-button `Bucket::Ai` keyboard permits.
//!
//! Visual cursor motion remains strictly signaling/interpolated in UI4 and is
//! never used as app-control authority.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

use crate::shell3::service::AppLaunchSource;

include!(concat!(env!("OUT_DIR"), "/hyperv-mcp-apps.rs"));

pub fn seeded_catalog_description() -> String {
    alloc::format!(
        "Embedded Buildins ({}) include: {}. Embedded Blueprints ({}) include: {}",
        SEEDED_BUILDINS.len(),
        SEEDED_BUILDINS.join(", "),
        SEEDED_BLUEPRINTS.len(),
        SEEDED_BLUEPRINTS.join(", "),
    )
}

/// Idle grace window before the single pull-mode AppDB instance is closed.
pub const APPDB_IDLE_CLOSE_MS: u64 = 8_000;
/// Bound how long an MCP launch waits for a directly launched app to reach VM admission.
/// Downloads and the bounded readiness window can legitimately take longer.
pub const START_APP_OBSERVE_MS: u64 = 3_000;
/// Give a just-admitted app one short observation interval so an immediate exit is reported.
pub const START_APP_SETTLE_MS: u64 = 250;

/// Optional target corner when launching an app window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DockCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Kind of app entry advertised by `list_apps`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppKind {
    Buildin,
    Blueprint,
}

/// Minimal catalog record returned by `list_apps` / `refresh_apps`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppEntry {
    pub id: String,
    pub kind: AppKind,
    pub installed: bool,
    pub online: bool,
    /// Present in the compile-time application catalog, independently of AppDB and network state.
    pub seeded: bool,
}

/// Request payload for `start_app`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartAppRequest {
    pub app_id: String,
    pub dock_corner: Option<DockCorner>,
    pub target_window: Option<u32>,
}

/// Opaque handle returned by `start_app` for `stop_app`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AppHandle(pub u64);

/// Errors returned by HyperVMCP tool calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HyperVMcpError {
    NotFound,
    NotWired,
    InvalidHandle,
    Busy,
}

/// Lifecycle state for a tracked app handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppRunState {
    Running,
    Paused,
}

/// Observed launch progress for an MCP handle. `Started` and `Exited` are reports from the
/// actual launch worker, not inferences from elapsed time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartAppPhase {
    Queued,
    Started,
    Exited,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartAppStatus {
    pub handle: AppHandle,
    pub app_id: String,
    pub phase: StartAppPhase,
    pub source: Option<AppLaunchSource>,
    pub slot: String,
    pub vm: Option<u8>,
    pub error: Option<String>,
    pub exit_reason: Option<String>,
}

/// Snapshot returned by `status`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppStatus {
    pub handle: AppHandle,
    pub app_id: String,
    pub state: AppRunState,
    pub dock_corner: Option<DockCorner>,
    pub phase: StartAppPhase,
    pub source: Option<AppLaunchSource>,
    pub slot: String,
    pub vm: Option<u8>,
}

/// Summary returned by `peer`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerInfo {
    pub running_apps: usize,
    pub catalog_apps: usize,
    pub refresh_seq: u64,
}

/// Result returned by `probe`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProbeResult {
    pub healthy: bool,
    pub running_apps: usize,
    pub refresh_seq: u64,
    pub online_catalog_apps: usize,
    pub online_catalog_revision: u64,
    pub seeded_buildins: usize,
    pub seeded_blueprints: usize,
}

/// Running app record tracked by the HyperVMCP service.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RunningApp {
    handle: AppHandle,
    app_id: String,
    state: AppRunState,
    dock_corner: Option<DockCorner>,
    slot: String,
    lifetime: u64,
    phase: StartAppPhase,
    source: Option<AppLaunchSource>,
    vm: Option<u8>,
    error: Option<String>,
    exit_reason: Option<String>,
    online_baseline_lifetime: Option<u64>,
}

struct State {
    /// Catalogue entries published by the trusted App Store buildin after a successful fetch.
    catalog: Vec<AppEntry>,
    running: Vec<RunningApp>,
    next_handle: u64,
    refresh_seq: u64,
    catalog_revision: u64,
    appdb_active: bool,
    appdb_last_used_ms: u64,
}

impl State {
    const fn new() -> Self {
        Self {
            catalog: Vec::new(),
            running: Vec::new(),
            next_handle: 1,
            refresh_seq: 0,
            catalog_revision: 0,
            appdb_active: false,
            appdb_last_used_ms: 0,
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

/// Ensure the single pull-mode AppDB instance is marked active and touch its idle timer.
pub fn touch_appdb(now_ms: u64) -> bool {
    let mut state = STATE.lock();
    let was_active = state.appdb_active;
    state.appdb_active = true;
    state.appdb_last_used_ms = now_ms;
    !was_active
}

/// Close the pull-mode AppDB slot if it has been idle for `APPDB_IDLE_CLOSE_MS`.
///
/// Returns `true` when the idle window expired and the caller should release the slot.
pub fn reap_idle_appdb(now_ms: u64) -> bool {
    let mut state = STATE.lock();
    if state.appdb_active && now_ms.saturating_sub(state.appdb_last_used_ms) >= APPDB_IDLE_CLOSE_MS {
        state.appdb_active = false;
        return true;
    }
    false
}

/// Whether the single pull-mode AppDB instance is currently marked active.
pub fn appdb_active() -> bool {
    STATE.lock().appdb_active
}

/// Advertise the build-time application seed, installed AppDB entries, and the last online
/// catalogue published by App Store. The seed makes the first MCP catalog read independent of
/// network availability without pretending that uninstalled entries are already installed.
pub fn list_apps() -> Vec<AppEntry> {
    let online = STATE.lock().catalog.clone();
    let mut apps = Vec::new();
    for name in SEEDED_BUILDINS {
        apps.push(AppEntry {
            id: String::from(*name),
            kind: AppKind::Buildin,
            installed: false,
            online: false,
            seeded: true,
        });
    }
    for name in SEEDED_BLUEPRINTS {
        if apps.iter().any(|entry| entry.id.eq_ignore_ascii_case(name)) {
            continue;
        }
        apps.push(AppEntry {
            id: String::from(*name),
            kind: AppKind::Blueprint,
            installed: false,
            online: false,
            seeded: true,
        });
    }
    for installed in crate::app_db::list().unwrap_or_default() {
        let id = strip_bp_suffix(installed.archive.as_str());
        let kind = if crate::app_db::is_seeded_buildin_archive(installed.archive.as_str()) {
            AppKind::Buildin
        } else {
            AppKind::Blueprint
        };
        if let Some(entry) = apps.iter_mut().find(|entry| entry.id.eq_ignore_ascii_case(id)) {
            entry.kind = kind;
            entry.installed = true;
        } else {
            apps.push(AppEntry {
                id: String::from(id),
                kind,
                installed: true,
                online: false,
                seeded: false,
            });
        }
    }
    for entry in online {
        if let Some(app) = apps.iter_mut().find(|app| app.id.eq_ignore_ascii_case(entry.id.as_str())) {
            app.online = true;
        } else {
            apps.push(AppEntry {
                online: true,
                ..entry
            });
        }
    }
    apps.sort_by(|left, right| {
        left.id
            .to_ascii_lowercase()
            .cmp(&right.id.to_ascii_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    apps
}

fn strip_bp_suffix(value: &str) -> &str {
    let suffix = value.len().saturating_sub(3);
    if suffix < value.len()
        && value.is_char_boundary(suffix)
        && value[suffix..].eq_ignore_ascii_case(".bp")
    {
        &value[..suffix]
    } else {
        value
    }
}

fn valid_online_app_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
        })
}

/// Publish a complete online catalogue fetched and parsed by the App Store buildin.
///
/// The MCP service does not perform network I/O. It only caches the names that the App Store
/// successfully fetched from `https://trueos.eu/apps`, validates their identifiers, and merges
/// them with the installed AppDB view at read time.
pub fn publish_online_catalog(archives: &[String]) -> Result<u64, &'static str> {
    if archives.len() > 4096 {
        return Err("online catalogue exceeds entry limit");
    }
    let mut entries = Vec::with_capacity(archives.len());
    for archive in archives {
        let id = strip_bp_suffix(archive.trim());
        if !valid_online_app_id(id) {
            return Err("online catalogue contains invalid app id");
        }
        if entries
            .iter()
            .any(|entry: &AppEntry| entry.id.eq_ignore_ascii_case(id))
        {
            continue;
        }
        entries.push(AppEntry {
            id: String::from(id),
            kind: AppKind::Blueprint,
            installed: false,
            online: true,
            seeded: false,
        });
    }
    entries.sort_by(|left, right| {
        left.id
            .to_ascii_lowercase()
            .cmp(&right.id.to_ascii_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut state = STATE.lock();
    state.catalog = entries;
    state.catalog_revision = state.catalog_revision.wrapping_add(1);
    Ok(state.catalog_revision)
}

/// Refresh installed names and ask the App Store buildin to reload the upstream catalogue.
/// Publication from that bounded one-shot refresh updates the online snapshot asynchronously.
pub fn refresh_apps() -> u64 {
    crate::shell3::service::refresh_appdb_names();
    if let Err(error) = crate::shell3::service::request_appstore_catalog_refresh() {
        crate::log_warn!(target: "hyperv_mcp"; "hyperv_mcp: appstore refresh request failed: {error}\n");
    }
    let mut state = STATE.lock();
    state.refresh_seq = state.refresh_seq.wrapping_add(1);
    state.refresh_seq
}

/// Seed or replace the cached catalogue for kernel-internal callers.
pub fn set_catalog(entries: Vec<AppEntry>) {
    let mut state = STATE.lock();
    state.catalog = entries;
    state.catalog_revision = state.catalog_revision.wrapping_add(1);
}

/// Launch an app via HyperVMCP (`start_app`).
///
/// Kernel-initiated launches choose presentation from the Blueprint's linked
/// imports: terminal apps adopt a fresh Shell3, UI4-only apps keep their own
/// frame, and headless services remain attached only to their Matrix slot.
/// An explicit `target_window` retains the caller-selected frontend route.
pub fn start_app(req: StartAppRequest) -> Result<AppHandle, HyperVMcpError> {
    start_app_detailed(req).map_err(|_| HyperVMcpError::NotFound)
}

/// Detailed admission entry point for MCP transports that can return the actual launch error.
pub fn start_app_detailed(req: StartAppRequest) -> Result<AppHandle, String> {
    if req.app_id.is_empty() {
        return Err(String::from("app_id must not be empty"));
    }
    let online_baseline_lifetime = crate::hv::matrix::running_app_by_archive(&req.app_id)
        .map(|(receipt, _)| receipt.lifetime);
    let handle = {
        let mut state = STATE.lock();
        let handle = AppHandle(state.next_handle);
        state.next_handle = state.next_handle.wrapping_add(1);
        state.running.push(RunningApp {
            handle,
            app_id: req.app_id.clone(),
            state: AppRunState::Running,
            dock_corner: req.dock_corner,
            slot: String::new(),
            lifetime: 0,
            phase: StartAppPhase::Queued,
            source: None,
            vm: None,
            error: None,
            exit_reason: None,
            online_baseline_lifetime,
        });
        handle
    };
    let observer: alloc::boxed::Box<dyn crate::hv::launcher::LaunchObserver> =
        alloc::boxed::Box::new(StartAppObserver { handle });
    let explicit_frontend = req.target_window
        .and_then(crate::ui4::WindowId::from_raw)
        .and_then(crate::shell3::tui::frontend_for_window);
    let launched = if let Some(frontend) = explicit_frontend {
        crate::shell3::service::launch_app_observed(req.app_id.as_str(), frontend, Some(observer))
            .map(|(app, source)| {
                crate::shell3::tui::queue_launch(frontend.id, app.clone());
                (app, source)
            })
    } else {
        crate::shell3::service::launch_app_for_hypervisor_observed(
            req.app_id.as_str(),
            Some(observer),
        )
        .map(|(app, _, source)| (app, source))
    };
    match launched {
        Ok((app, source)) => {
            let slot = app.slot.clone();
            let lifetime = app.lifetime;
            crate::log_info!(target: "hyperv_mcp";
                "hyperv_mcp: start_app app={} target_window={:?} frontend={:?} slot={} queued=true\n",
                req.app_id, req.target_window, explicit_frontend.map(|frontend| frontend.id), app.slot);
            let mut state = STATE.lock();
            if let Some(entry) = state.running.iter_mut().find(|entry| entry.handle == handle) {
                entry.slot = slot;
                entry.lifetime = lifetime;
                entry.source = Some(source);
            }
        }
        Err(err) => {
            crate::log_warn!(target: "hyperv_mcp";
                "hyperv_mcp: launch_app failed app={} target_window={:?} frontend={:?} err={}\n",
                req.app_id, req.target_window, explicit_frontend.map(|frontend| frontend.id), err);
            STATE.lock().running.retain(|entry| entry.handle != handle);
            return Err(err);
        }
    }
    Ok(handle)
}

struct StartAppObserver {
    handle: AppHandle,
}

impl crate::hv::launcher::LaunchObserver for StartAppObserver {
    fn started(&self, vm: u8) {
        if let Some(entry) = STATE
            .lock()
            .running
            .iter_mut()
            .find(|entry| entry.handle == self.handle)
        {
            entry.phase = StartAppPhase::Started;
            entry.vm = Some(vm);
        }
    }

    fn finished(
        &self,
        target: &crate::shell3::MatrixTarget,
        vm: Option<u8>,
        error: Option<&str>,
        reason: Option<&str>,
    ) {
        if let Some(entry) = STATE
            .lock()
            .running
            .iter_mut()
            .find(|entry| entry.handle == self.handle)
        {
            if entry.source != Some(AppLaunchSource::AppStoreDownloaded) {
                if vm.is_some() {
                    entry.vm = vm;
                    if entry.phase == StartAppPhase::Queued {
                        entry.phase = StartAppPhase::Started;
                    }
                }
                if let Some(error) = error {
                    entry.phase = StartAppPhase::Failed;
                    entry.error = Some(String::from(error));
                } else {
                    entry.phase = StartAppPhase::Exited;
                }
                entry.exit_reason = reason.map(String::from);
            }
        }
        // The observed launch keeps its Matrix identity through retirement so
        // completion and the VM identity cannot race. For a VM that actually
        // started, this observer now owns the final release.
        if vm.is_some() {
            crate::hv::matrix::discard(target);
        }
    }
}

/// The App Store controller is a separate VM. Once its pull requests a launch, look for the
/// downloaded archive's actual VM in the Matrix registry and promote that evidence onto the
/// original handle. A lifetime that was already running before the request is not new evidence.
fn observe_online_target(handle: AppHandle) {
    let candidate = STATE
        .lock()
        .running
        .iter()
        .find(|entry| {
            entry.handle == handle
                && entry.source == Some(AppLaunchSource::AppStoreRequested)
        })
        .map(|entry| (entry.app_id.clone(), entry.online_baseline_lifetime));
    let Some((app_id, baseline)) = candidate else {
        return;
    };
    let Some((receipt, vm)) = crate::hv::matrix::running_app_by_archive(&app_id) else {
        return;
    };
    if Some(receipt.lifetime) == baseline {
        return;
    }
    if let Some(entry) = STATE
        .lock()
        .running
        .iter_mut()
        .find(|entry| entry.handle == handle)
    {
        entry.source = Some(AppLaunchSource::AppStoreDownloaded);
        entry.phase = StartAppPhase::Started;
        entry.slot = receipt.slot;
        entry.lifetime = receipt.lifetime;
        entry.vm = Some(vm);
        entry.error = None;
        entry.exit_reason = None;
    }
}

fn refresh_downloaded_target(handle: AppHandle) {
    let target = STATE
        .lock()
        .running
        .iter()
        .find(|entry| {
            entry.handle == handle
                && entry.source == Some(AppLaunchSource::AppStoreDownloaded)
                && entry.phase == StartAppPhase::Started
        })
        .map(|entry| (entry.slot.clone(), entry.lifetime));
    let Some((slot, lifetime)) = target else {
        return;
    };
    if crate::hv::matrix::running_app(&slot, lifetime).is_some() {
        return;
    }
    if let Some(entry) = STATE
        .lock()
        .running
        .iter_mut()
        .find(|entry| entry.handle == handle)
    {
        entry.phase = StartAppPhase::Exited;
    }
}

pub fn start_app_status(handle: AppHandle) -> Option<StartAppStatus> {
    STATE
        .lock()
        .running
        .iter()
        .find(|entry| entry.handle == handle)
        .map(start_status)
}

fn start_status(entry: &RunningApp) -> StartAppStatus {
    StartAppStatus {
        handle: entry.handle,
        app_id: entry.app_id.clone(),
        phase: entry.phase,
        source: entry.source,
        slot: entry.slot.clone(),
        vm: entry.vm,
        error: entry.error.clone(),
        exit_reason: entry.exit_reason.clone(),
    }
}

/// Observe one MCP launch for a bounded, caller-friendly window. A direct AppDB launch can
/// report actual VM admission or failure as soon as it happens. An online request first launches
/// App Store, so its controller VM is retained as context but is never mistaken for the requested
/// app; that target is still pending until the store finishes its separate download and launch.
pub async fn wait_for_start_app(handle: AppHandle) -> Option<StartAppStatus> {
    use trueos_time::{Duration, Instant, Timer};

    let deadline = Instant::now() + Duration::from_millis(START_APP_OBSERVE_MS);
    let mut started_at = None;
    loop {
        observe_online_target(handle);
        refresh_downloaded_target(handle);
        let status = start_app_status(handle)?;
        let direct_started = matches!(
            status.source,
            Some(AppLaunchSource::AppDb | AppLaunchSource::AppStoreDownloaded)
        )
            && status.phase == StartAppPhase::Started;
        let terminal = matches!(status.phase, StartAppPhase::Exited | StartAppPhase::Failed);
        let settled_start = if direct_started {
            let started = *started_at.get_or_insert_with(Instant::now);
            Instant::now() >= started + Duration::from_millis(START_APP_SETTLE_MS)
        } else {
            false
        };
        if settled_start || terminal || Instant::now() >= deadline {
            return Some(status);
        }
        Timer::after(Duration::from_millis(25)).await;
    }
}

fn control_slot(slot: &str, lifetime: u64, action: &str) {
    let Some(lease) = crate::hv::matrix::lease_for_app(slot, lifetime) else {
        crate::log_info!(
            target: "hyperv_mcp";
            "hyperv_mcp: {action} slot={slot} lifetime={lifetime} lease=none\n"
        );
        return;
    };
    let Some(vm) = crate::hv::matrix::vm_for_lease(&lease) else {
        crate::log_info!(
            target: "hyperv_mcp";
            "hyperv_mcp: {action} slot={slot} lifetime={lifetime} vm=none\n"
        );
        return;
    };
    let res = match action {
        "stop" => crate::hv::stop_for_matrix_slot(vm, &lease).map_err(|e| alloc::format!("{e:?}")),
        "pause" => crate::hv::pause_for_matrix_slot(vm, &lease).map_err(|e| alloc::format!("{e:?}")),
        "resume" => crate::hv::resume_for_matrix_slot(vm, &lease).map_err(|e| alloc::format!("{e:?}")),
        "kill" => crate::hv::kill_for_matrix_slot(vm, &lease).map_err(|e| alloc::format!("{e:?}")),
        _ => return,
    };
    match res {
        Ok(val) => crate::log_info!(
            target: "hyperv_mcp";
            "hyperv_mcp: {action} vm{vm} slot={slot} ok={val}\n"
        ),
        Err(err) => crate::log_warn!(
            target: "hyperv_mcp";
            "hyperv_mcp: {action} vm{vm} slot={slot} err={err}\n"
        ),
    }
}

/// Pause a running app handle (`pause`).
pub fn pause_app(handle: AppHandle) -> Result<(), HyperVMcpError> {
    let (slot, lifetime) = {
        let mut state = STATE.lock();
        let Some(entry) = state.running.iter_mut().find(|entry| entry.handle == handle) else {
            return Err(HyperVMcpError::InvalidHandle);
        };
        entry.state = AppRunState::Paused;
        (entry.slot.clone(), entry.lifetime)
    };
    control_slot(&slot, lifetime, "pause");
    Ok(())
}

/// Resume a paused app handle (`resume`).
pub fn resume_app(handle: AppHandle) -> Result<(), HyperVMcpError> {
    let (slot, lifetime) = {
        let mut state = STATE.lock();
        let Some(entry) = state.running.iter_mut().find(|entry| entry.handle == handle) else {
            return Err(HyperVMcpError::InvalidHandle);
        };
        entry.state = AppRunState::Running;
        (entry.slot.clone(), entry.lifetime)
    };
    control_slot(&slot, lifetime, "resume");
    Ok(())
}

/// Stop a running app handle gracefully and release its slot (`stop`).
///
/// Escalates to `kill_for_matrix_slot` if the graceful stop request does not
/// cleanly tear down the slot (e.g. a buildin whose UI4 window stays open).
pub fn stop_app(handle: AppHandle) -> Result<(), HyperVMcpError> {
    let entry = {
        let mut state = STATE.lock();
        let Some(pos) = state.running.iter().position(|entry| entry.handle == handle) else {
            return Err(HyperVMcpError::InvalidHandle);
        };
        state.running.remove(pos)
    };
    control_slot(&entry.slot, entry.lifetime, "stop");
    if crate::hv::matrix::lease_for_app(&entry.slot, entry.lifetime).is_some() {
        control_slot(&entry.slot, entry.lifetime, "kill");
    }
    Ok(())
}

/// Force-terminate a running app handle and release its slot (`kill`).
pub fn kill_app(handle: AppHandle) -> Result<(), HyperVMcpError> {
    let entry = {
        let mut state = STATE.lock();
        let Some(pos) = state.running.iter().position(|entry| entry.handle == handle) else {
            return Err(HyperVMcpError::InvalidHandle);
        };
        state.running.remove(pos)
    };
    control_slot(&entry.slot, entry.lifetime, "kill");
    Ok(())
}

/// Return status snapshots for all tracked app handles (`status`).
pub fn status() -> Vec<AppStatus> {
    STATE
        .lock()
        .running
        .iter()
        .filter(|entry| matches!(entry.phase, StartAppPhase::Queued | StartAppPhase::Started))
        .map(|entry| AppStatus {
            handle: entry.handle,
            app_id: entry.app_id.clone(),
            state: entry.state,
            dock_corner: entry.dock_corner,
            phase: entry.phase,
            source: entry.source,
            slot: entry.slot.clone(),
            vm: entry.vm,
        })
        .collect()
}

/// Return peer summary counts (`peer`).
pub fn peer() -> PeerInfo {
    let state = STATE.lock();
    PeerInfo {
        running_apps: active_app_count(&state),
        catalog_apps: state.catalog.len(),
        refresh_seq: state.refresh_seq,
    }
}

/// Lightweight health/readiness check (`probe`).
pub fn probe() -> ProbeResult {
    let state = STATE.lock();
    ProbeResult {
        healthy: true,
        running_apps: active_app_count(&state),
        refresh_seq: state.refresh_seq,
        online_catalog_apps: state.catalog.len(),
        online_catalog_revision: state.catalog_revision,
        seeded_buildins: SEEDED_BUILDINS.len(),
        seeded_blueprints: SEEDED_BLUEPRINTS.len(),
    }
}

/// Return the number of currently tracked running handles.
pub fn running_count() -> usize {
    active_app_count(&STATE.lock())
}

fn active_app_count(state: &State) -> usize {
    state
        .running
        .iter()
        .filter(|entry| matches!(entry.phase, StartAppPhase::Queued | StartAppPhase::Started))
        .count()
}
