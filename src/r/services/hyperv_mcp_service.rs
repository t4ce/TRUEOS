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
    catalog: Vec<AppEntry>,
    running: Vec<RunningApp>,
    next_handle: u64,
    refresh_seq: u64,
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

/// Advertise the currently cached AppDB/buildin catalog (`list_apps`).
///
/// Pulls directly from `shell3::service::appdb_names_snapshot()` so there is
/// only one source of truth for the online blueprint catalog.
pub fn list_apps() -> Vec<AppEntry> {
    let (_gen, names) = crate::shell3::service::appdb_names_snapshot();
    names
        .into_iter()
        .map(|id| AppEntry {
            id,
            kind: AppKind::Blueprint,
        })
        .collect()
}

/// Trigger a pull-mode catalog refresh (`refresh_apps`).
///
/// Calls `shell3::service::refresh_appdb_names()` directly so the single
/// AppDB authority refreshes the online catalog.
pub fn refresh_apps() -> u64 {
    crate::shell3::service::refresh_appdb_names();
    let mut state = STATE.lock();
    state.refresh_seq = state.refresh_seq.wrapping_add(1);
    state.refresh_seq
}

/// Seed or replace the cached catalog (used by the pull-mode AppDB adapter).
pub fn set_catalog(entries: Vec<AppEntry>) {
    STATE.lock().catalog = entries;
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
    }
}

/// Return the number of currently tracked running handles.
pub fn running_count() -> usize {
    STATE.lock().running.len()
}
