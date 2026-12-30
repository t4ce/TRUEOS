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

/// Idle grace window before the single pull-mode AppDB instance is closed.
pub const APPDB_IDLE_CLOSE_MS: u64 = 8_000;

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

/// Snapshot returned by `status`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppStatus {
    pub handle: AppHandle,
    pub app_id: String,
    pub state: AppRunState,
    pub dock_corner: Option<DockCorner>,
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

/// Advertise installed buildins/blueprints together with the last online catalogue published by
/// the App Store. Installed entries are launchable now; online-only entries are launchable
/// through the App Store's existing download-and-install path.
pub fn list_apps() -> Vec<AppEntry> {
    let online = STATE.lock().catalog.clone();
    let mut apps = Vec::new();
    for installed in crate::app_db::list().unwrap_or_default() {
        let id = strip_bp_suffix(installed.archive.as_str());
        let is_online = online
            .iter()
            .any(|entry| entry.id.eq_ignore_ascii_case(id));
        apps.push(AppEntry {
            id: String::from(id),
            kind: if crate::app_db::is_seeded_buildin_archive(installed.archive.as_str()) {
                AppKind::Buildin
            } else {
                AppKind::Blueprint
            },
            installed: true,
            online: is_online,
        });
    }
    for entry in online {
        if apps
            .iter()
            .any(|installed| installed.id.eq_ignore_ascii_case(entry.id.as_str()))
        {
            continue;
        }
        apps.push(AppEntry {
            id: entry.id,
            kind: AppKind::Blueprint,
            installed: false,
            online: true,
        });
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
/// Currently validates and records the handle; follow-up wiring dispatches
/// directly to the kernel's buildin/blueprint launch path and optional UI4
/// dock corner placement.
pub fn start_app(req: StartAppRequest) -> Result<AppHandle, HyperVMcpError> {
    if req.app_id.is_empty() {
        return Err(HyperVMcpError::NotFound);
    }
    let (live_count, frontend) = if let Some(raw_window) = req.target_window
        && let Some(window_id) = crate::ui4::WindowId::from_raw(raw_window)
        && let Some(bound) = crate::shell3::tui::frontend_for_window(window_id)
    {
        (1, bound)
    } else {
        let live = crate::shell3::tui::local_frontends();
        let slot_idx = STATE.lock().running.len();
        let frontend = if !live.is_empty() {
            live[slot_idx % live.len()]
        } else {
            crate::shell3::tui::Frontend {
                id: 0,
                cols: 80,
                rows: 24,
            }
        };
        (live.len(), frontend)
    };
    let (slot, lifetime) = match crate::shell3::service::launch_app(req.app_id.as_str(), frontend) {
        Ok(app) => {
            let slot = app.slot.clone();
            let lifetime = app.lifetime;
            crate::log_info!(target: "hyperv_mcp";
                "hyperv_mcp: start_app app={} live={} target_window={:?} frontend={} slot={} queued=true\n",
                req.app_id, live_count, req.target_window, frontend.id, app.slot);
            crate::shell3::tui::queue_launch(frontend.id, app);
            (slot, lifetime)
        }
        Err(err) => {
            crate::log_warn!(target: "hyperv_mcp";
                "hyperv_mcp: launch_app failed app={} live={} target_window={:?} frontend={} err={}\n",
                req.app_id, live_count, req.target_window, frontend.id, err);
            return Err(HyperVMcpError::NotFound);
        }
    };
    let mut state = STATE.lock();
    let handle = AppHandle(state.next_handle);
    state.next_handle = state.next_handle.wrapping_add(1);
    state.running.push(RunningApp {
        handle,
        app_id: req.app_id,
        state: AppRunState::Running,
        dock_corner: req.dock_corner,
        slot,
        lifetime,
    });
    Ok(handle)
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
        .map(|entry| AppStatus {
            handle: entry.handle,
            app_id: entry.app_id.clone(),
            state: entry.state,
            dock_corner: entry.dock_corner,
        })
        .collect()
}

/// Return peer summary counts (`peer`).
pub fn peer() -> PeerInfo {
    let state = STATE.lock();
    PeerInfo {
        running_apps: state.running.len(),
        catalog_apps: state.catalog.len(),
        refresh_seq: state.refresh_seq,
    }
}

/// Lightweight health/readiness check (`probe`).
pub fn probe() -> ProbeResult {
    let state = STATE.lock();
    ProbeResult {
        healthy: true,
        running_apps: state.running.len(),
        refresh_seq: state.refresh_seq,
        online_catalog_apps: state.catalog.len(),
        online_catalog_revision: state.catalog_revision,
    }
}

/// Return the number of currently tracked running handles.
pub fn running_count() -> usize {
    STATE.lock().running.len()
}
