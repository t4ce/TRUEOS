//! UI4 input focus and delivery over the kernel HID rings.
//!
//! The HID/HUT layer owns device discovery and identity. UI4 starts at its
//! sequence rings: it hit-tests windows, keeps one selected-frame association
//! per cursor plus a most-recent application input focus, maintains pointer
//! capture per cursor source, associates keyboards through HUT combos, and
//! queues callbacks for the trusted `WindowOwner`. Consumers never drain a
//! global HID queue.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

use embassy_sync::signal::Signal;
use heapless::Vec;
use spin::Mutex;
use trueos_crypto::{RiskLevel, VmxPermission};
use trueos_time::{Duration, with_timeout};

use super::desktop_gesture::DesktopPointerGesture;
use super::{
    CursorFrameKey, OutputId, Ui4CursorSource, WindowId, WindowOwner, WindowPlacement,
    WindowSnapshot, WindowState,
};

// Keep the existing input allowance alongside the trusted 32-marker budget.
pub(crate) const MAX_CURSOR_ROUTES: usize = 64;
const MAX_OWNER_QUEUES: usize = 64;
const MAX_OWNER_EVENTS: usize = 256;
const _: () = assert!(MAX_OWNER_EVENTS >= super::window_broker::MAX_WINDOWS);
const CURSOR_BATCH: usize = 64;
const KEYBOARD_BATCH: usize = 64;
const PRIMARY_BUTTON_MASK: u32 = 1 << 0;
const SECONDARY_BUTTON_MASK: u32 = 1 << 1;
const MIDDLE_BUTTON_MASK: u32 = 1 << 2;
// Exact-window F1 capture remains outside the current UI input contract. Full
// display capture is deliberately available only through Shell2 `shot`.
const INTERACTIVE_SCREENSHOT_ENABLED: bool = false;
const FRAME_DRAG_GESTURE_MIN_TRAVEL_PX: u32 = 8;
const DOCK_REFERENCE_WIDTH_MM: u32 = 64;
const DOCK_REFERENCE_HEIGHT_MM: u32 = 40;
const DOCK_CORNER_MM: u32 = 24;
const DOCK_EDGE_DEPTH_MM: u32 = 12;
const CONTEXT_MENU_BORDER_PX: u32 = 2;
pub(super) const CONTEXT_MENU_OFFSET_PX: u32 = 14;
pub(super) const CONTEXT_MENU_WIDTH_PX: u32 = super::color_picker::PICKER_WIDTH;
pub(super) const CONTEXT_MENU_ROW_GAP_PX: u32 = 2;
pub(super) const CONTEXT_MENU_ROW_HEIGHT_PX: u32 = (v::microfont::FHEIGHT as u32)
    .saturating_mul(2)
    .saturating_add(CONTEXT_MENU_ROW_GAP_PX);
pub(super) const DESKTOP_CONTEXT_MENU_ENTRY_COUNT: u32 = DESKTOP_CONTEXT_MENU_ENTRIES.len() as u32;
pub(super) const DESKTOP_CONTEXT_MENU_HORIZONTAL_INSET_PX: u32 = 12;
pub(super) const DESKTOP_CONTEXT_MENU_VERTICAL_INSET_PX: u32 = 12;

static OWNER_QUEUE_DROPS: AtomicU32 = AtomicU32::new(0);
static KEYBOARD_TEXT_FORWARDS: AtomicU32 = AtomicU32::new(0);
// 0 = fine (1px lines), 1 = default, 2 = big.
static SOFTWARE_CURSOR_MODE: AtomicU8 = AtomicU8::new(1);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct DesktopShellLaunchRequest {
    source: Ui4CursorSource,
    x: u32,
    y: u32,
    appdb: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct DesktopShellLaunch {
    pub(super) source: Ui4CursorSource,
    pub(super) x: u32,
    pub(super) y: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct DesktopShellLaunchIntent {
    token: u32,
    launch: DesktopShellLaunch,
}

static DESKTOP_SHELL_LAUNCH_REQUESTS: Mutex<Vec<DesktopShellLaunchRequest, MAX_CURSOR_ROUTES>> =
    Mutex::new(Vec::new());
static DESKTOP_SHELL_LAUNCH_INTENTS: Mutex<Vec<DesktopShellLaunchIntent, MAX_CURSOR_ROUTES>> =
    Mutex::new(Vec::new());
static DESKTOP_SHELL_LAUNCH_SIGNAL: Signal<crate::wait::EmbassySpinRawMutex, ()> = Signal::new();

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum DesktopContextMenuAction {
    ColorPicker,
    Chromatic,
    Shell,
    HidLink,
    AudioLink,
    AppDb,
}

pub(super) const DESKTOP_CONTEXT_MENU_ENTRIES: &[(DesktopContextMenuAction, &str)] = &[
    (DesktopContextMenuAction::ColorPicker, "COLOR PICKER"),
    (DesktopContextMenuAction::Chromatic, "CHROMATIC"),
    (DesktopContextMenuAction::Shell, "SHELL"),
    (DesktopContextMenuAction::HidLink, "HID LINK"),
    (DesktopContextMenuAction::AudioLink, "AUDIO LINK"),
    (DesktopContextMenuAction::AppDb, "APPDB"),
];

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4PointerEvent {
    pub(crate) source: Ui4CursorSource,
    pub(crate) window: WindowId,
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) local_x: i32,
    pub(crate) local_y: i32,
    pub(crate) dx: i32,
    pub(crate) dy: i32,
    pub(crate) wheel: i16,
    pub(crate) buttons_down: u32,
    pub(crate) buttons_pressed: u32,
    pub(crate) buttons_released: u32,
    pub(crate) combo_id: u32,
    pub(crate) vcursor: bool,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct Ui4KeyboardEvent {
    pub(crate) source: Ui4CursorSource,
    pub(crate) window: WindowId,
    pub(crate) event: crate::r::keyboard::TrueosKeyboardOutputEvent,
}



#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Ui4ButtonPhase {
    Down,
    Up,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4ButtonEvent {
    pub(crate) source: Ui4CursorSource,
    pub(crate) window: WindowId,
    pub(crate) phase: Ui4ButtonPhase,
    /// All buttons which made this transition together.
    pub(crate) changed_buttons: u32,
    /// Complete coherent button state after the transition.
    pub(crate) buttons_down: u32,
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) local_x: i32,
    pub(crate) local_y: i32,
    pub(crate) combo_id: u32,
    pub(crate) vcursor: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Ui4PanPhase {
    Begin,
    Update,
    End,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4PanEvent {
    pub(crate) source: Ui4CursorSource,
    pub(crate) window: WindowId,
    pub(crate) phase: Ui4PanPhase,
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) local_x: i32,
    pub(crate) local_y: i32,
    pub(crate) dx: i32,
    pub(crate) dy: i32,
    pub(crate) combo_id: u32,
    pub(crate) vcursor: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4ResizeEvent {
    pub(crate) window: WindowId,
    pub(crate) resize_epoch: u64,
    pub(crate) old_width: u32,
    pub(crate) old_height: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum Ui4InputEvent {
    Pointer(Ui4PointerEvent),
    Button(Ui4ButtonEvent),
    Pan(Ui4PanEvent),
    Resize(Ui4ResizeEvent),
    Keyboard(Ui4KeyboardEvent),
    
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4VisualRect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4DockPreview {
    pub(crate) target: super::WindowDockTarget,
    pub(crate) destination: Ui4VisualRect,
    pub(crate) spirit_access_granted: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct Ui4DockZone {
    pub(super) radius_x: u32,
    pub(super) radius_y: u32,
    pub(super) target: super::WindowDockTarget,
    pub(super) rect: Ui4VisualRect,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct Ui4SpiritDockCircle {
    pub(super) center_x: i32,
    pub(super) center_y: i32,
    pub(super) radius: u32,
}

pub(super) fn spirit_dock_circle() -> Option<Ui4SpiritDockCircle> {
    if !super::drag_drop::codex_receiver_ready()
        && !super::codex_handoff::has_parked()
    {
        return None;
    }
    // marker_anchor reports the applied hardware-cursor-plane geometry, rather
    // than Spirit's queued destination. Its center is the cursor hotspot.
    let (_, _, left, top, width, height) = crate::spirit::marker_anchor()?;
    Some(Ui4SpiritDockCircle {
        center_x: left.saturating_add((width / 2) as i32),
        center_y: top.saturating_add((height / 2) as i32),
        radius: 150,
    })
}

pub(super) fn spirit_circle_contains(circle: Ui4SpiritDockCircle, x: u32, y: u32) -> bool {
    let dx = i64::from(x).abs_diff(i64::from(circle.center_x));
    let dy = i64::from(y).abs_diff(i64::from(circle.center_y));
    u128::from(dx) * u128::from(dx) + u128::from(dy) * u128::from(dy)
        <= u128::from(circle.radius) * u128::from(circle.radius)
}

pub(super) fn spirit_circle_row_span(
    circle: Ui4SpiritDockCircle, row: u32, screen_width: u32,
) -> Option<Ui4VisualRect> {
    let dy = i64::from(row).abs_diff(i64::from(circle.center_y));
    let radius = u64::from(circle.radius);
    if dy > radius || screen_width == 0 { return None; }
    let remaining = radius * radius - dy * dy;
    let half = last_true_prefix(circle.radius.saturating_add(1), |offset| {
        u64::from(offset) * u64::from(offset) <= remaining
    })?;
    let left = (i64::from(circle.center_x) - i64::from(half)).max(0);
    let right = (i64::from(circle.center_x) + i64::from(half) + 1).min(i64::from(screen_width));
    (right > left).then_some(Ui4VisualRect {
        x: left as u32, y: row, width: (right - left) as u32, height: 1,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4SoftwareCursorVisual {
    pub(crate) drag_preview: Option<Arc<super::drag_drop::DragPreview>>,
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) color: crate::graphics::primitives::Rgba8,
    pub(crate) text_color: Option<crate::graphics::primitives::Rgba8>,
    pub(crate) interactive: bool,
    pub(crate) glyph: Option<Arc<crate::r::services::mouse_motion_service::MouseControlGlyph>>,
    pub(crate) icon: super::Ui4CursorIcon,
    pub(crate) custom_cursor: Option<Arc<super::Ui4CursorImage>>,
    pub(crate) stepped_cell: Option<Ui4VisualRect>,
    pub(crate) context_menu: Option<DesktopContextMenu>,
    pub(crate) selection: Option<Ui4VisualRect>,
    pub(crate) dock_fields_visible: bool,
    pub(super) spirit_dock_circle: Option<Ui4SpiritDockCircle>,
    pub(crate) dock_preview: Option<Ui4DockPreview>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DesktopContextMenu {
    pub(super) anchor: (u32, u32),
    pub(super) opened_at_ms: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Ui4WindowInputRoute {
    pub(crate) source: Ui4CursorSource,
    pub(crate) combo_id: u32,
    pub(crate) color: crate::graphics::primitives::Rgba8,
    pub(crate) vcursor: bool,
    pub(crate) selected_for_window: bool,
    pub(crate) app_focus: bool,
    pub(crate) keyboard: Option<crate::usb2::hid::hut::HidKeyboardState>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Ui4ProgrammaticSelectionError {
    NotFound,
    NotReady,
    OutputUnavailable,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct WindowTarget {
    owner: WindowOwner,
    window: WindowId,
}

impl From<WindowSnapshot> for WindowTarget {
    fn from(window: WindowSnapshot) -> Self {
        Self {
            owner: window.owner,
            window: window.id,
        }
    }
}

impl WindowTarget {
    const fn cursor_frame_key(self) -> super::CursorFrameKey {
        super::CursorFrameKey::new(self.owner, self.window)
    }
}

impl From<super::CursorFrameKey> for WindowTarget {
    fn from(key: super::CursorFrameKey) -> Self {
        Self {
            owner: key.owner,
            window: key.window,
        }
    }
}

#[derive(Copy, Clone)]
enum GeometryGesture {
    Move(WindowTarget),
    ConsumeUntilRelease,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct KeyboardSource {
    controller_id: u32,
    slot_id: u32,
    ep_target: u32,
}

impl From<crate::r::keyboard::TrueosKeyboardOutputEvent> for KeyboardSource {
    fn from(event: crate::r::keyboard::TrueosKeyboardOutputEvent) -> Self {
        Self {
            controller_id: event.controller_id,
            slot_id: event.slot_id,
            ep_target: event.ep_target,
        }
    }
}

#[derive(Copy, Clone)]
struct CursorRoute {
    source: Ui4CursorSource,
    remote_input_authority: Option<crate::shell3::tui::RemoteInputAuthority>,
    /// Retained through canonical-device removal so a Human pointer group can
    /// keep its selected frame when another physical member takes over.
    combo_id: u32,
    human_pointer_group: bool,
    x: u32,
    y: u32,
    buttons_down: u32,
    capture: Option<WindowTarget>,
    /// Private selection and gesture for geometry, separate from input focus.
    geometry_selection: Option<WindowTarget>,
    geometry_gesture: Option<GeometryGesture>,
    keyboard_source: Option<KeyboardSource>,
    selection_serial: u64,
    visible_after_motion: bool,
    visual_only: bool,
    secondary_anchor: Option<(u32, u32)>,
    secondary_start_placement: Option<WindowPlacement>,
    secondary_dragged: bool,
    /// Suppress only the field a docked drag just restored from. Leaving it
    /// or jumping directly into a different field re-arms docking.
    secondary_restore_origin: Option<super::WindowDockTarget>,
    dock_fields_visible: bool,
    spirit_dock_circle: Option<Ui4SpiritDockCircle>,
    dock_preview: Option<Ui4DockPreview>,
    context_menu: Option<DesktopContextMenu>,
    context_menu_owns_gesture: bool,
    context_menu_pressed_action: Option<DesktopContextMenuAction>,
    requested_context_menu_gesture: Option<u64>,
    suppress_context_menu_open: bool,
    collapse_press: Option<(WindowTarget, super::collapse::RestorePress)>,
    spirit_restore_press: Option<(WindowTarget, super::collapse::RestorePress)>,
    /// A dock-collapsed icon follows this source until the next placing click.
    collapse_drag: Option<WindowTarget>,
    selection_anchor: Option<(u32, u32)>,
    absorb_select: bool,
    resize_latch: Option<(WindowTarget, u64)>,
    screenshot_latch: bool,
    desktop_gesture: DesktopPointerGesture,
}

impl CursorRoute {
    /// Resolve the live combo palette; binding and palette edits can happen
    /// after the route is created, without another pointer motion event.
    fn color(&self) -> crate::graphics::primitives::Rgba8 {
        super::cursor_frame_inout::cursor_color(self.source)
    }

    fn new(source: Ui4CursorSource, x: u32, y: u32, buttons_down: u32) -> Self {
        Self {
            source,
            remote_input_authority: None,
            combo_id: 0,
            human_pointer_group: false,
            x,
            y,
            buttons_down,
            capture: None,
            geometry_selection: None,
            geometry_gesture: None,
            keyboard_source: None,
            selection_serial: 0,
            visible_after_motion: false,
            visual_only: false,
            secondary_anchor: None,
            secondary_start_placement: None,
            secondary_dragged: false,
            secondary_restore_origin: None,
            dock_fields_visible: false,
            spirit_dock_circle: None,
            dock_preview: None,
            context_menu: None,
            context_menu_owns_gesture: false,
            context_menu_pressed_action: None,
            requested_context_menu_gesture: None,
            suppress_context_menu_open: false,
            collapse_press: None,
            spirit_restore_press: None,
            collapse_drag: None,
            selection_anchor: None,
            absorb_select: false,
            resize_latch: None,
            screenshot_latch: false,
            desktop_gesture: DesktopPointerGesture::new(
                crate::allcaps::ui4::DESKTOP_DOUBLE_CLICK_INTERVAL_SOFTCAP_MS,
                crate::allcaps::ui4::DESKTOP_SHELL_LAUNCH_MIN_INTERVAL_MS,
            ),
        }
    }

    fn clear_frame_interaction(&mut self) {
        self.resize_latch = None;
        self.screenshot_latch = false;
        self.capture = None;
        self.geometry_selection = None;
        self.keyboard_source = None;
        self.secondary_anchor = None;
        self.spirit_dock_circle = None;
        self.secondary_start_placement = None;
        self.secondary_dragged = false;
        self.secondary_restore_origin = None;
        self.dock_fields_visible = false;
        self.dock_preview = None;
        self.collapse_press = None;
        self.spirit_restore_press = None;
        self.collapse_drag = None;
        self.selection_anchor = None;
    }

    fn clear_window_interaction(&mut self) {
        self.clear_frame_interaction();
        self.context_menu = None;
        self.context_menu_owns_gesture = false;
        self.context_menu_pressed_action = None;
        self.requested_context_menu_gesture = None;
        self.suppress_context_menu_open = false;
    }

    /// The desktop menu owns presses inside its original visual bounds. An
    /// outside press dismisses it and remains available to ordinary routing.
    fn handle_context_menu_mouse_down(
        &mut self,
        x: u32,
        y: u32,
        screen_width: u32,
        screen_height: u32,
    ) {
        let Some(menu) = self.context_menu else {
            return;
        };
        let menu = context_menu_rect(menu.anchor, screen_width, screen_height);
        if visual_rect_contains(menu, x, y) {
            self.context_menu_owns_gesture = true;
            self.context_menu_pressed_action = desktop_context_menu_action_at(menu, x, y);
        } else {
            self.context_menu = None;
            self.context_menu_pressed_action = None;
            self.suppress_context_menu_open = true;
        }
    }
}

struct OwnerQueue {
    owner: WindowOwner,
    events: Vec<QueuedOwnerEvent, MAX_OWNER_EVENTS>,
}

/// Retain the permit that admitted the event, rather than borrowing a later
/// binding for the same shared input device after revocation or regrant.
#[derive(Clone, Copy)]
struct QueuedOwnerEvent {
    event: Ui4InputEvent,
    stamp: super::spirit_access::InputStamp,
}

#[derive(Copy, Clone)]
struct OwnerResizeState {
    owner: WindowOwner,
    window: WindowId,
    latest_epoch: u64,
    pending: Option<Ui4ResizeEvent>,
}

/// A click-to-place split preview. Geometry is committed only by its owner's
/// next left press, so cancellation never needs to roll producer state back.
#[derive(Copy, Clone)]
struct QuadResizeGesture {
    source: Ui4CursorSource,
    windows: [WindowSnapshot; 4],
    x: u32,
    y: u32,
}

#[derive(Copy, Clone)]
pub(super) struct QuadResizeVisual {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) color: crate::graphics::primitives::Rgba8,
    pub(super) selected: bool,
}

fn current_quad_layout(width: u32, height: u32) -> Option<[WindowSnapshot; 4]> {
    let output = OutputId::from_slot(0)?;
    super::window_broker::quad_dock_layout(
        &super::visible_windows_for_output(output),
        width,
        height,
    )
}

fn quad_handle_contains(center: (u32, u32), x: u32, y: u32) -> bool {
    (x.abs_diff(center.0) <= 7 && y.abs_diff(center.1) <= 40)
        || (y.abs_diff(center.1) <= 7 && x.abs_diff(center.0) <= 40)
}

fn quad_gesture_valid(gesture: QuadResizeGesture, windows: [WindowSnapshot; 4]) -> bool {
    gesture
        .windows
        .iter()
        .zip(windows)
        .all(|(a, b)| a.id == b.id && a.owner == b.owner && a.placement == b.placement)
}

struct InputBroker {
    quad_resize: Option<QuadResizeGesture>,
    quad_cancel_key: Option<KeyboardSource>,
    cursor_read_seq: u64,
    keyboard_read_seq: u64,
    physical_read_seq: u64,
    physical_keys: Vec<(WindowOwner, Ui4KeyboardEvent), MAX_OWNER_EVENTS>,
    consumed_keys: Vec<crate::r::keyboard::TrueosKeyboardOutputEvent, MAX_OWNER_EVENTS>,
    selection_serial: u64,
    cursors: Vec<CursorRoute, MAX_CURSOR_ROUTES>,
}

impl InputBroker {
    const fn new() -> Self {
        Self {
            quad_resize: None,
            quad_cancel_key: None,
            cursor_read_seq: 0,
            keyboard_read_seq: 0,
            physical_read_seq: 0,
            physical_keys: Vec::new(),
            consumed_keys: Vec::new(),
            selection_serial: 0,
            cursors: Vec::new(),
        }
    }

    fn refresh_remote_input_route(&mut self, index: usize) {
        let source = self.cursors[index].source;
        let authority = super::spirit_access::cursor_remote_authority(source);
        if self.cursors[index].remote_input_authority == authority {
            return;
        }
        let route = &mut self.cursors[index];
        route.clear_window_interaction();
        if route.geometry_gesture.is_some() {
            route.geometry_gesture = Some(GeometryGesture::ConsumeUntilRelease);
        }
        route.buttons_down = 0;
        route.absorb_select = false;
        route.remote_input_authority = authority;
        super::context_menu::dismiss_for_source(source);
        if self.quad_resize.is_some_and(|gesture| gesture.source == source) {
            self.quad_resize = None;
        }
    }

    fn cursor_index(&mut self, source: Ui4CursorSource, x: u32, y: u32) -> usize {
        let (combo_id, virtual_cursor) = cursor_hut_metadata(source);
        let human_pointer_group = combo_id != 0 && !virtual_cursor
            && super::spirit_access::cursor_is_human(source);
        if let Some(index) = self.cursors.iter().position(|route| route.source == source) {
            self.cursors[index].combo_id = combo_id;
            self.cursors[index].human_pointer_group = human_pointer_group;
            return index;
        }
        if human_pointer_group {
            if let Some(index) = self.cursors.iter().position(|route| {
                !route.visual_only && route.human_pointer_group && route.combo_id == combo_id
            }) {
                let previous = self.cursors[index].source;
                super::context_menu::dismiss_for_source(previous);
                super::cursor_frame_inout::retarget_source(previous, source);
                if self.quad_resize.is_some_and(|gesture| gesture.source == previous) {
                    self.quad_resize = None;
                }
                let keyboard_source = self.cursors[index].keyboard_source;
                self.cursors[index].clear_window_interaction();
                self.cursors[index].keyboard_source = keyboard_source;
                self.cursors[index].source = source;
                return index;
            }
        }
        if self.cursors.push(CursorRoute::new(source, x, y, 0)).is_ok() {
            let index = self.cursors.len() - 1;
            self.cursors[index].combo_id = combo_id;
            self.cursors[index].human_pointer_group = human_pointer_group;
            return index;
        }
        let index = self
            .cursors
            .iter()
            .enumerate()
            .min_by_key(|(_, route)| route.selection_serial)
            .map(|(index, _)| index)
            .unwrap_or(0);
        super::context_menu::dismiss_for_source(self.cursors[index].source);
        super::cursor_frame_inout::cursor_retired(self.cursors[index].source);
        if self.quad_resize.is_some_and(|gesture| gesture.source == self.cursors[index].source) {
            self.quad_resize = None;
        }
        self.cursors[index] = CursorRoute::new(source, x, y, 0);
        self.cursors[index].combo_id = combo_id;
        self.cursors[index].human_pointer_group = human_pointer_group;
        index
    }

    fn select_frame(
        &mut self,
        cursor_index: usize,
        next: Option<WindowTarget>,
        combo_id: u32,
        vcursor: bool,
    ) -> bool {
                let _ = (combo_id, vcursor);
        let source = self.cursors[cursor_index].source;
        if self.cursors[cursor_index].visual_only || visual_only_cursor(source) {
            return false;
        }
        if next.is_some_and(|target| !super::spirit_access::cursor_target_allowed(source, target.cursor_frame_key())) {
            return false;
        }
        if next.is_some_and(|target| super::codex_handoff::parked(target.owner, target.window)) {
            return false;
        }
        let color = self.cursors[cursor_index].color();
        let change = super::cursor_frame_inout::select_frame(
            next.map(WindowTarget::cursor_frame_key),
            source,
            color,
        );
        self.selection_serial = self.selection_serial.wrapping_add(1).max(1);
        self.cursors[cursor_index].selection_serial = self.selection_serial;
        if !change.changed && !change.focus_changed {
            return false;
        }
        super::context_menu::dismiss_for_source(source);
        if change.changed {
            // Pointer capture belongs to the selecting cursor. A different
            // cursor changing the singular keyboard focus must not cancel an
            // already selected frame's independent pointer gesture.
            self.cursors[cursor_index].clear_frame_interaction();
        }
        if change.focus_changed {
            
            if let Some(next) = change.selected.map(WindowTarget::from) {
                // Focus is the hot signal. The frame the user just reached for
                // claims a hardware lease plane when one is free or revocable
                // and otherwise keeps presenting from the stack, so this can
                // neither fail nor gate the focus event below.
                let _ = super::window_broker::note_window_focused(next.owner, next.window);
                
            }
        }
        // Only a change to this cursor's own frame association is an
        // absorb-select. Merely restoring global keyboard focus to a frame
        // already owned by this cursor must leave its next drag gesture live.
        change.changed
    }

    fn release_owner(&mut self, owner: WindowOwner) -> usize {
        self.physical_keys
            .retain(|(held_owner, _)| *held_owner != owner);
        let mut released = 0usize;
        for route in &mut self.cursors {
            let owned_interaction = [route.capture, route.collapse_drag]
                .into_iter()
                .flatten()
                .any(|target| target.owner == owner);
            let geometry_selected = route.geometry_selection.is_some_and(|target| target.owner == owner);
            if !owned_interaction && !geometry_selected {
                continue;
            }
            route.clear_window_interaction();
            if geometry_selected && route.geometry_gesture.is_some() {
                route.geometry_gesture = Some(GeometryGesture::ConsumeUntilRelease);
            }
            released = released.saturating_add(1);
        }
        released
    }

    /// A Link move may retire a shared pointer without removing the device's
    /// keyboard interface. Group changes must not retire that keyboard.
    fn retire_pointer_group(&mut self, source: Ui4CursorSource) {
        if let Some(index) = self.cursors.iter().position(|route| route.source == source) {
            self.cursors.remove(index);
        }
        if self.quad_resize.is_some_and(|gesture| gesture.source == source) {
            self.quad_resize = None;
        }
        super::context_menu::dismiss_for_source(source);
        super::cursor_frame_inout::cursor_retired(source);
    }

    fn retire_hid_slot(&mut self, controller_id: u32, slot_id: u32) -> (usize, usize) {
        let mut retired_routes = 0usize;
        let mut index = 0usize;
        while index < self.cursors.len() {
            if self.cursors[index].source.controller_id == controller_id
                && self.cursors[index].source.slot_id == slot_id
            {
                let route = self.cursors.remove(index);
                if self.quad_resize.is_some_and(|gesture| gesture.source == route.source) {
                    self.quad_resize = None;
                }
                super::context_menu::dismiss_for_source(route.source);
                super::cursor_frame_inout::cursor_retired(route.source);
                retired_routes = retired_routes.saturating_add(1);
            } else {
                index += 1;
            }
        }

        let mut retired_keyboards = 0usize;
        for route in &mut self.cursors {
            if route.keyboard_source.is_some_and(|source| {
                source.controller_id == controller_id && source.slot_id == slot_id
            }) {
                route.keyboard_source = None;
                retired_keyboards = retired_keyboards.saturating_add(1);
            }
        }
        (retired_routes, retired_keyboards)
    }

    fn process_cursor(&mut self, event: crate::usb2::hid::TrueosHidCursorEvent, ring_sequence: u64) {
        if event.flags & crate::usb2::hid::HID_CURSOR_EVENT_FLAG_POINTER_GROUP_RETIRED != 0 {
            self.retire_pointer_group(Ui4CursorSource::from_event(event));
            return;
        }
        if event.flags & crate::usb2::hid::HID_CURSOR_EVENT_FLAG_DEVICE_LOST != 0 {
            let (routes, keyboards) = self.retire_hid_slot(event.controller_id, event.slot_id);
            crate::log_info!(target: "ui4";
                "ui4/input: hid device-lost consumed controller={} slot={} cursor_routes={} keyboard_routes={}\n",
                event.controller_id,
                event.slot_id,
                routes,
                keyboards
            );
            return;
        }
        let Some((width, height)) = crate::ui4::output_dimensions() else {
            return;
        };
        let source = Ui4CursorSource::from_event(event);
        let visual_only = event.flags
            & crate::r::services::mouse_motion_service::MOUSE_CONTROL_EVENT_FLAG_VISUAL_ONLY != 0
            || visual_only_cursor(source);
        let (raw_x, raw_y) = if visual_only {
            (
                normalized_visual_cursor_pixel(event.x, width),
                normalized_visual_cursor_pixel(event.y, height),
            )
        } else {
            (normalized_to_pixel(event.x, width), normalized_to_pixel(event.y, height))
        };
        let index = self.cursor_index(source, raw_x, raw_y);
        self.refresh_remote_input_route(index);
        if visual_only {
            // These reports use the same mediated HID motion station but own
            // presentation only. Do not hit-test, hover, select, capture or
            // let a keyboard choose this route as its most-recent fallback.
            let route = &mut self.cursors[index];
            route.visual_only = true;
            route.x = raw_x;
            route.y = raw_y;
            route.buttons_down = 0;
            route.visible_after_motion = true;
            return;
        }
        if !super::spirit_access::cursor_event_allowed(source, ring_sequence) {
            return;
        }
        let (combo_id, vcursor) = cursor_hut_metadata(source);
        let snapped_window = super::center_snapped_frame_for_source(source)
            .filter(|key| !super::codex_handoff::parked(key.owner, key.window))
            .and_then(|key| super::window_broker::window_snapshot(key.owner, key.window));
        let (x, y) = snapped_window.map_or((raw_x, raw_y), |window| {
            let placement = window.presentation_placement;
            let center_x = i64::from(placement.x) + i64::from(placement.width) / 2;
            let center_y = i64::from(placement.y) + i64::from(placement.height) / 2;
            (
                center_x.clamp(0, i64::from(width.saturating_sub(1))) as u32,
                center_y.clamp(0, i64::from(height.saturating_sub(1))) as u32,
            )
        });
        let previous_buttons = self.cursors[index].buttons_down;
        let routed_button_mask = u32::MAX;
        let buttons_down = event.buttons_down & routed_button_mask;
        let previous_routed_buttons = previous_buttons & routed_button_mask;
        let pressed = buttons_down & !previous_routed_buttons;
        let released = previous_routed_buttons & !buttons_down;
        if previous_routed_buttons == 0 && pressed == PRIMARY_BUTTON_MASK {
            self.cursors[index].desktop_gesture.begin_primary_press();
        }
        let (dx, dy) = pointer_motion_delta(
            snapped_window.is_some(),
            event.reserved0 & 1 != 0,
            event.reserved1,
            event.reserved2,
            x,
            y,
            self.cursors[index].x,
            self.cursors[index].y,
        );
        if self.cursors[index].geometry_gesture.is_some() || !super::spirit_access::cursor_is_human(source) {
            self.process_restricted_cursor(index, event, x, y, buttons_down, pressed, released, dx, dy, ring_sequence);
            return;
        }
        // A retained gesture cannot keep access to a frame after its account
        // authority changes. Check before desktop actions mutate geometry.
        let allowed = |target: WindowTarget| super::spirit_access::cursor_target_allowed(
            source, target.cursor_frame_key());
        let route = &self.cursors[index];
        let parked = |target: WindowTarget| super::codex_handoff::parked(target.owner, target.window);
        if route.capture.is_some_and(|target| !allowed(target))
            || route.collapse_drag.is_some_and(|target| !allowed(target))
            || route.collapse_press.is_some_and(|(target, _)| !allowed(target))
            || route.spirit_restore_press.is_some_and(|(target, _)| !allowed(target))
            || route.resize_latch.is_some_and(|(target, _)| !allowed(target))
            || route.capture.is_some_and(parked)
            || route.collapse_drag.is_some_and(parked)
            || route.collapse_press.is_some_and(|(target, _)| parked(target))
            || route.resize_latch.is_some_and(|(target, _)| parked(target))
        {
            self.cursors[index].clear_window_interaction();
        }
        // The shared handle takes precedence over frame hit testing. Other
        // sources can keep using UI4 but cannot take this gesture's ownership.
        let quad = current_quad_layout(width, height).filter(|windows|
            windows.iter().all(|window| allowed(WindowTarget::from(*window))));
        if self.quad_resize.is_some_and(|gesture| {
            !quad.is_some_and(|windows| quad_gesture_valid(gesture, windows))
                || !self
                    .cursors
                    .iter()
                    .any(|route| route.source == gesture.source)
        }) {
            self.quad_resize = None;
        }
        if let Some(mut gesture) = self.quad_resize {
            if gesture.source == source {
                gesture.x = raw_x.clamp(32, width - 32);
                gesture.y = raw_y.clamp(32, height - 32);
                self.quad_resize = Some(gesture);
                let route = &mut self.cursors[index];
                route.x = raw_x;
                route.y = raw_y;
                route.buttons_down = buttons_down;
                route.visible_after_motion = true;
                if pressed & SECONDARY_BUTTON_MASK != 0 {
                    self.quad_resize = None;
                } else if pressed & PRIMARY_BUTTON_MASK != 0 {
                    self.quad_resize = None;
                    if let Err(error) = super::window_broker::resize_quad_dock(
                        gesture.windows,
                        width,
                        height,
                        gesture.x,
                        gesture.y,
                    ) {
                        crate::log_warn!(target: "ui4"; "ui4/input: quad resize rejected error={:?}\n", error);
                    }
                }
                route.absorb_select = buttons_down != 0;
                return;
            }
            if pressed != 0 && quad_handle_contains((gesture.x, gesture.y), raw_x, raw_y) {
                let route = &mut self.cursors[index];
                route.x = raw_x;
                route.y = raw_y;
                route.buttons_down = buttons_down;
                route.visible_after_motion = true;
                route.absorb_select = true;
                return;
            }
        } else if let Some(windows) = quad {
            let center = (windows[0].placement.width, windows[0].placement.height);
            if pressed & PRIMARY_BUTTON_MASK != 0 && quad_handle_contains(center, raw_x, raw_y) {
                super::context_menu::dismiss_for_source(source);
                let route = &mut self.cursors[index];
                route.clear_window_interaction();
                route.x = raw_x;
                route.y = raw_y;
                route.buttons_down = buttons_down;
                route.visible_after_motion = true;
                route.absorb_select = true;
                self.quad_resize = Some(QuadResizeGesture {
                    source,
                    windows,
                    x: center.0,
                    y: center.1,
                });
                return;
            }
        }
        let hit = snapped_window.or_else(|| topmost_window_at(x, y))
            .filter(|window| allowed(WindowTarget::from(*window)));
        let fresh_primary_press = previous_routed_buttons == 0 && pressed == PRIMARY_BUTTON_MASK;
        if let Some(target) = self.cursors[index].collapse_drag {
            let following = super::window_broker::follow_collapsed_cursor(
                target.owner, target.window, x, y,
            ).is_ok();
            let route = &mut self.cursors[index];
            route.x = x;
            route.y = y;
            route.buttons_down = buttons_down;
            route.visible_after_motion = true;
            if !following || pressed != 0 {
                route.collapse_drag = None;
                route.capture = None;
                // Placement consumes the entire click, so it cannot also
                // restore the icon or select an application underneath it.
                route.absorb_select = buttons_down != 0;
            }
            return;
        }
        if released & PRIMARY_BUTTON_MASK != 0 {
            let destination = hit.map(|window| {
                let frame = WindowTarget::from(window).cursor_frame_key();
                let recipient = super::drag_drop::recipient(frame);
                (
                    recipient,
                    frame,
                    signed_local(x, window.presentation_placement.x),
                    signed_local(y, window.presentation_placement.y),
                )
            });
            let on_lilly = self.cursors[index].spirit_dock_circle
                .is_some_and(|circle| spirit_circle_contains(circle, x, y));
            let on_prompt = hit.is_some_and(|window| window.owner == WindowOwner::CODEX_PROMPT_SERVICE);
            if !(on_lilly || on_prompt)
                || !super::drag_drop::release_to_codex(source, (x, y))
            {
                super::drag_drop::pointer_released(source, destination);
            }
        }

        if self.cursors[index].screenshot_latch {
            let route = &mut self.cursors[index];
            route.x = x;
            route.y = y;
            route.buttons_down = buttons_down;
            route.visible_after_motion = true;
            if pressed & !PRIMARY_BUTTON_MASK != 0 || event.wheel != 0 {
                route.screenshot_latch = false;
                route.selection_anchor = None;
                route.absorb_select = buttons_down & PRIMARY_BUTTON_MASK != 0;
            } else {
                if pressed & PRIMARY_BUTTON_MASK != 0 {
                    route.selection_anchor = Some((x, y));
                }
                if released & PRIMARY_BUTTON_MASK != 0 {
                    let area = route
                        .selection_anchor
                        .take()
                        .map(|anchor| selection_rect_between(anchor, (x, y)));
                    route.screenshot_latch = false;
                    if let Some(area) = area {
                        if let Err(error) =
                            super::screenshot::request_wd_postblend_capture(None, Some(area))
                        {
                            crate::log_warn!(target: "ui4/screenshot"; "ui4/screenshot: selection failed error={}\n", error);
                        }
                    }
                }
            }
            return;
        }

        // Own the complete rectangle gesture before menus, selection or app input.
        if let Some((target, armed_ms)) = self.cursors[index].resize_latch {
            let cancelled = resize_latch_cancelled(
                armed_ms,
                trueos_time::Instant::now().as_millis(),
                pressed,
                event.wheel,
            );
            let window = window_snapshot_for_target(target);
            if cancelled || window.is_none() {
                self.cursors[index].resize_latch = None;
                self.cursors[index].selection_anchor = None;
                // A partially drawn rectangle remains absorbed through release.
                if previous_buttons & PRIMARY_BUTTON_MASK != 0 {
                    self.cursors[index].absorb_select = true;
                }
            } else {
                let route = &mut self.cursors[index];
                route.x = x;
                route.y = y;
                route.buttons_down = buttons_down;
                if pressed & PRIMARY_BUTTON_MASK != 0 {
                    route.selection_anchor = Some((x, y));
                }
                if released & PRIMARY_BUTTON_MASK != 0 {
                    if let Some(anchor) = route.selection_anchor.take() {
                        let rect = selection_rect_between(anchor, (x, y));
                        if point_travel_reached(anchor, (x, y), FRAME_DRAG_GESTURE_MIN_TRAVEL_PX) {
                            let window = window.unwrap();
                            let placement = WindowPlacement {
                                x: rect.x as i32,
                                y: rect.y as i32,
                                width: rect.width,
                                height: rect.height,
                                ..window.placement
                            };
                            if let Err(error) = super::window_broker::set_window_placement(
                                target.owner,
                                target.window,
                                placement,
                            ) {
                                crate::log_warn!(target: "ui4";
                                    "ui4/input: generic resize rejected error={:?}\n", error);
                            }
                        }
                    }
                    route.resize_latch = None;
                }
                return;
            }
        }

        super::context_menu::pointer_moved(source, x, y, width, height);
        if dx != 0 || dy != 0 {
            self.cursors[index].visible_after_motion = true;
        }
        self.cursors[index].dock_fields_visible = false;
        self.cursors[index].dock_preview = None;

        if pressed != 0
            && let Some(serial) = super::context_menu::pointer_down(source, x, y, width, height)
        {
            self.cursors[index].requested_context_menu_gesture = Some(serial);
        }

        if let Some(serial) = self.cursors[index].requested_context_menu_gesture {
            self.cursors[index].x = x;
            self.cursors[index].y = y;
            self.cursors[index].buttons_down = event.buttons_down;
            if buttons_down == 0 {
                self.cursors[index].requested_context_menu_gesture = None;
                super::context_menu::pointer_up(source, serial, x, y, width, height);
                self.cursors[index].absorb_select = false;
                self.cursors[index].suppress_context_menu_open = false;
            }
            return;
        }

        if pressed != 0 {
            self.cursors[index].handle_context_menu_mouse_down(x, y, width, height);
        }

        if self.cursors[index].context_menu_owns_gesture {
            self.cursors[index].x = x;
            self.cursors[index].y = y;
            self.cursors[index].buttons_down = event.buttons_down;
            if buttons_down == 0 {
                let selected = self.cursors[index].context_menu.and_then(|menu| {
                    let anchor = menu.anchor;
                    let menu = context_menu_rect(anchor, width, height);
                    let released_action = desktop_context_menu_action_at(menu, x, y);
                    (released_action == self.cursors[index].context_menu_pressed_action)
                        .then_some((anchor, released_action?))
                });
                self.cursors[index].context_menu_owns_gesture = false;
                self.cursors[index].context_menu_pressed_action = None;
                self.cursors[index].absorb_select = false;
                self.cursors[index].suppress_context_menu_open = false;
                if let Some((anchor, action)) = selected {
                    self.cursors[index].context_menu = None;
                    match action {
                        DesktopContextMenuAction::ColorPicker => {
                            super::color_picker::request_open(source, anchor);
                        }
                        DesktopContextMenuAction::Chromatic => {
                            super::chromaservice::request_open(source, anchor);
                        }
                        DesktopContextMenuAction::Shell => {
                            let now_ms = trueos_time::Instant::now().as_millis();
                            if self.cursors[index]
                                .desktop_gesture
                                .reserve_shell_launch(now_ms)
                            {
                                request_desktop_shell_launch(source, x, y, false)
                            } else {
                                crate::log_info!(target: "ui4";
                                    "ui4/input: desktop shell launch rate-limited cursor={}:{}:{} position={},{}\n",
                                    source.controller_id,
                                    source.slot_id,
                                    source.ep_target,
                                    x,
                                    y,
                                );
                            }
                        }
                        DesktopContextMenuAction::HidLink => {
                            super::link_service::request_open(source, anchor);
                        }
                        DesktopContextMenuAction::AudioLink => {
                            super::link_service::request_audio_open(source, anchor);
                        }
                        DesktopContextMenuAction::AppDb => request_desktop_shell_launch(source, anchor.0, anchor.1, true),
                    }
                }
            }
            return;
        }

        // The same live circle used for docking is the folded Codex's restore
        // hitbox. Own its whole click before selecting a frame underneath it.
        // Drag/drop, resize and menu gestures have already had first refusal.
        let spirit_circle = spirit_dock_circle();
        let inside_spirit = spirit_circle.is_some_and(|circle| spirit_circle_contains(circle, x, y));
        if previous_routed_buttons == 0
            && pressed == PRIMARY_BUTTON_MASK
            && !self.cursors[index].absorb_select
            && inside_spirit
            && let Some((owner, window)) = super::codex_handoff::folded_target()
        {
            let target = WindowTarget { owner, window };
            if allowed(target) {
                self.cursors[index].spirit_restore_press =
                    Some((target, super::collapse::RestorePress::new(x, y)));
            }
        }
        if let Some((target, mut press)) = self.cursors[index].spirit_restore_press {
            press.update(x, y, buttons_down & !PRIMARY_BUTTON_MASK != 0);
            self.cursors[index].spirit_restore_press = Some((target, press));
            self.cursors[index].buttons_down = event.buttons_down;
            self.cursors[index].x = x;
            self.cursors[index].y = y;
            if released & PRIMARY_BUTTON_MASK != 0 {
                self.cursors[index].spirit_restore_press = None;
                self.cursors[index].capture = None;
                if press.clicked(inside_spirit)
                    && super::codex_handoff::folded_target() == Some((target.owner, target.window))
                    && super::window_broker::toggle_collapse(target.owner, target.window).is_ok()
                {
                    self.select_frame(index, Some(target), combo_id, vcursor);
                }
            }
            return;
        }

        if fresh_primary_press
            && hit.is_none()
            && self.cursors[index]
                .desktop_gesture
                .observe_background_primary_press(trueos_time::Instant::now().as_millis())
        {
            request_desktop_shell_launch(source, x, y, false);
        }

        if previous_routed_buttons == 0 && pressed != 0 {
            let next = hit.map(WindowTarget::from);
            let changed = self.select_frame(index, next, combo_id, vcursor);
            if absorb_selection_gesture(
                changed,
                pressed,
                hit.is_some_and(|window| window.interaction.primary_activation),
            ) {
                self.cursors[index].absorb_select = true;
            } else {
                let selected = super::selected_frame_for_source(source);
                self.cursors[index].capture = hit
                    .filter(|window| {
                        selected == Some(WindowTarget::from(*window).cursor_frame_key())
                            && (window.interaction.movable
                                || window.interaction.maximizable
                                || window.interaction.receives_input)
                    })
                    .map(WindowTarget::from);
            }
        }

        // A selection-changing click is a complete absorbed gesture. Keeping
        // the latch through button-up prevents a release (or drag motion)
        // leaking into the newly selected application.
        if self.cursors[index].absorb_select {
            self.cursors[index].x = x;
            self.cursors[index].y = y;
            self.cursors[index].buttons_down = event.buttons_down;
            if buttons_down == 0 {
                self.cursors[index].absorb_select = false;
                self.cursors[index].suppress_context_menu_open = false;
            }
            return;
        }

        if pressed & PRIMARY_BUTTON_MASK != 0
            && let Some(window) = hit.filter(|window| {
                super::window_broker::collapse_state(window.owner, window.id) == Some(true)
            })
        {
            self.cursors[index].collapse_press =
                Some((WindowTarget::from(window), super::collapse::RestorePress::new(x, y)));
        }
        if let Some((target, mut press)) = self.cursors[index].collapse_press {
            press.update(x, y, buttons_down & SECONDARY_BUTTON_MASK != 0);
            self.cursors[index].collapse_press = Some((target, press));
            self.cursors[index].buttons_down = event.buttons_down;
            self.cursors[index].x = x;
            self.cursors[index].y = y;
            if released & PRIMARY_BUTTON_MASK != 0 {
                self.cursors[index].collapse_press = None;
                self.cursors[index].capture = None;
                if super::window_broker::collapse_state(target.owner, target.window) == Some(true)
                    && press.clicked(hit.is_some_and(|window| {
                        window.owner == target.owner && window.id == target.window
                    }))
                {
                    let _ = super::window_broker::toggle_collapse(target.owner, target.window);
                }
            }
            return;
        }

        if pressed & PRIMARY_BUTTON_MASK != 0 {
            self.cursors[index].selection_anchor = Some((x, y));
        }
        if released & PRIMARY_BUTTON_MASK != 0 {
            self.cursors[index].selection_anchor = None;
        }
        if pressed & SECONDARY_BUTTON_MASK != 0 {
            self.cursors[index].secondary_anchor = Some((x, y));
            self.cursors[index].spirit_dock_circle = spirit_dock_circle();
            self.cursors[index].secondary_start_placement = hit.map(|window| window.placement);
            self.cursors[index].secondary_dragged = false;
            self.cursors[index].secondary_restore_origin = None;
            self.cursors[index].context_menu = None;
            self.cursors[index].context_menu_pressed_action = None;
        }
        if buttons_down & SECONDARY_BUTTON_MASK != 0
            && self.cursors[index].secondary_anchor.is_some_and(|anchor| {
                point_travel_reached(anchor, (x, y), FRAME_DRAG_GESTURE_MIN_TRAVEL_PX)
            })
        {
            self.cursors[index].secondary_dragged = true;
        }
        let secondary_released = released & SECONDARY_BUTTON_MASK != 0;
        let secondary_drop = secondary_released
            && self.cursors[index].secondary_anchor.is_some()
            && self.cursors[index].secondary_dragged;
        if secondary_released {
            let had_anchor = self.cursors[index].secondary_anchor.take().is_some();
            if had_anchor && !secondary_drop && !self.cursors[index].suppress_context_menu_open {
                // A frame owns the secondary-click gesture over its own pixels
                // whenever it has registered a menu. The broker's only job here
                // is to say where the click landed; it does not own the menu.
                // The kernel desktop menu is therefore the no-frame case, plus
                // frames which registered nothing.
                let color = self.cursors[index].color();
                // A passive frame can own a menu without becoming keyboard
                // focus. Its registered menu still answers a secondary click
                // at the frame's pixels, while ordinary hit testing continues
                // to skip the frame and leaves the TUI's selection untouched.
                let menu_window = topmost_visible_window_at(x, y)
                    .filter(|window| {
                        super::context_menu::registered_request(window.owner, window.id).is_some()
                    })
                    .or(hit);
                let frame_menu = menu_window.and_then(|window| {
                    super::context_menu::registered_request(window.owner, window.id)
                        .map(|request| (window.owner, window.id, request))
                });
                let opened_frame_menu = frame_menu.is_some_and(|(owner, window, request)| {
                    super::context_menu::open(source, owner, window, (x, y), color, request).is_ok()
                });
                if !opened_frame_menu {
                    self.cursors[index].context_menu = Some(DesktopContextMenu {
                        anchor: (x, y),
                        opened_at_ms: trueos_time::Instant::now().as_millis(),
                    });
                }
            }
            self.cursors[index].secondary_dragged = false;
        }

        // Pointer routing and capture follow this cursor's selected frame.
        // Global selection remains the singular keyboard/application focus.
        let selected = super::selected_frame_for_source(source);
        let target = self.cursors[index]
            .capture
            .and_then(window_snapshot_for_target)
            .filter(|window| selected == Some(WindowTarget::from(*window).cursor_frame_key()))
            .or_else(|| {
                hit.filter(|window| {
                    selected == Some(WindowTarget::from(*window).cursor_frame_key())
                })
            })
            .filter(|window| allowed(WindowTarget::from(*window)));
        if let Some(mut target) = target {
            let mut restored_this_event = false;
            let mut frame_geometry_changed = false;
            if target.dock_target.is_some()
                && buttons_down & SECONDARY_BUTTON_MASK != 0
                && self.cursors[index].secondary_dragged
            {
                let restore_origin = target.dock_target;
                match super::restore_docked_window(target.owner, target.id, width, height, (x, y)) {
                    Ok(transition) => {
                        target.placement = transition.placement;
                        target.dock_target = transition.dock_target;
                        target.maximized = false;
                        // If this same gesture later docks elsewhere, that new
                        // dock must restore to the normal geometry we just
                        // recovered, not to the old dock rectangle captured on
                        // button-down.
                        self.cursors[index].secondary_start_placement = Some(transition.placement);
                        self.cursors[index].secondary_restore_origin = restore_origin;
                        restored_this_event = true;
                        frame_geometry_changed = true;
                        crate::log_info!(target: "ui4";
                            "ui4/input: frame-dock owner={:?} window={} plane={} state=restored old={}x{}@{},{} new={}x{}@{},{} cursor={}:{}:{} trigger=secondary-drag-begin\n",
                            target.owner,
                            target.id.raw(),
                            target.plane.slot(),
                            transition.previous.width,
                            transition.previous.height,
                            transition.previous.x,
                            transition.previous.y,
                            transition.placement.width,
                            transition.placement.height,
                            transition.placement.x,
                            transition.placement.y,
                            source.controller_id,
                            source.slot_id,
                            source.ep_target,
                        );
                    }
                    Err(error) => {
                        crate::log_warn!(target: "ui4";
                            "ui4/input: frame-dock-restore rejected owner={:?} window={} error={:?}\n",
                            target.owner,
                            target.id.raw(),
                            error,
                        );
                    }
                }
            }
            if target.interaction.movable
                && buttons_down & SECONDARY_BUTTON_MASK != 0
                && self.cursors[index].secondary_dragged
                && (dx != 0 || dy != 0)
                && !restored_this_event
            {
                if let Some(next) =
                    translated_frame_placement(target.placement, dx, dy, width, height)
                {
                    match super::move_window(target.owner, target.id, next) {
                        Ok(()) => {
                            target.placement = next;
                            frame_geometry_changed = true;
                            // Keep the lease alive for the whole gesture. The
                            // idle grace is shorter than a long drag, so
                            // without this refresh a continuously dragged
                            // frame would become revocable mid-motion.
                            let _ = super::window_broker::note_window_hot(target.owner, target.id);
                            crate::log_trace!(target: "ui4";
                                "ui4/input: frame-drag owner={:?} window={} plane={} dx={} dy={} placement={},{} trigger=secondary-button\n",
                                target.owner,
                                target.id.raw(),
                                target.plane.slot(),
                                dx,
                                dy,
                                next.x,
                                next.y,
                            );
                        }
                        Err(error) => {
                            crate::log_warn!(target: "ui4";
                                "ui4/input: frame-drag rejected owner={:?} window={} error={:?}\n",
                                target.owner,
                                target.id.raw(),
                                error,
                            );
                        }
                    }
                }
            }
            // Restoring a docked frame must not immediately relatch the field
            // it came from. Leaving that field, including a direct absolute
            // jump into another one, re-arms docking for the same gesture.
            if let Some(origin) = self.cursors[index].secondary_restore_origin
                && dock_target_at(x, y, width, height, self.cursors[index].spirit_dock_circle) != Some(origin)
            {
                self.cursors[index].secondary_restore_origin = None;
            }
            let docking_gesture = target.interaction.movable
                && target.dock_target.is_none()
                && self.cursors[index].secondary_restore_origin.is_none()
                && (self.cursors[index].secondary_dragged || secondary_drop);
            let dock_target = docking_gesture
                .then(|| dock_target_at(x, y, width, height, self.cursors[index].spirit_dock_circle))
                .flatten()
                .filter(|dock| *dock != super::WindowDockTarget::SpiritAccess || super::drag_drop::codex_receiver_ready())
                .filter(|dock| target.interaction.maximizable
                    || matches!(*dock, super::WindowDockTarget::SpiritAccess | super::WindowDockTarget::Close));
            if docking_gesture && buttons_down & SECONDARY_BUTTON_MASK != 0 {
                self.cursors[index].dock_fields_visible = true;
                if let Some(dock_target) = dock_target {
                    let preview = if dock_target == super::WindowDockTarget::Collapse {
                        let size = super::collapse::COLLAPSED_SIZE;
                        WindowPlacement {
                            x: x.saturating_sub(size / 2).min(width.saturating_sub(size)) as i32,
                            y: y.saturating_sub(size / 2).min(height.saturating_sub(size)) as i32,
                            width: size,
                            height: size,
                            ..target.placement
                        }
                    } else {
                        super::window_broker::docked_window_placement(
                            target.interaction,
                            target.placement,
                            dock_target,
                            width,
                            height,
                        )
                    };
                    self.cursors[index].dock_preview = Some(Ui4DockPreview {
                        target: dock_target,
                        spirit_access_granted: super::spirit_access::is_granted(
                            WindowTarget::from(target).cursor_frame_key(),
                        ),
                        destination: Ui4VisualRect {
                            x: preview.x.max(0) as u32,
                            y: preview.y.max(0) as u32,
                            width: preview.width,
                            height: preview.height,
                        },
                    });
                }
            }
            if secondary_drop
                && dock_target == Some(super::WindowDockTarget::SpiritAccess)
                && buttons_down == 0
            {
                // The registry independently rejects software input and captures
                // this exact brokered frame; apps cannot grant access themselves.
                let result = super::spirit_access::toggle_from_human(
                    source, WindowTarget::from(target).cursor_frame_key(),
                );
                if let Ok(Some(permit)) = result {
                    crate::spirit::request_shared_frame_focus(permit);
                }
                crate::log_info!(target: "ui4";
                    "ui4/input: Spirit access owner={:?} window={} result={:?}\n",
                    target.owner, target.id.raw(), result.map(|permit| permit.is_some()));
                let route = &mut self.cursors[index];
                route.capture = None;
                route.secondary_anchor = None;
                route.spirit_dock_circle = None;
                route.secondary_start_placement = None;
                route.secondary_restore_origin = None;
                route.secondary_dragged = false;
                route.dock_fields_visible = false;
                route.dock_preview = None;
                route.selection_anchor = None;
                route.x = x;
                route.y = y;
                route.buttons_down = 0;
                return;
            }
            if secondary_drop
                && dock_target == Some(super::WindowDockTarget::Collapse)
                && buttons_down == 0
            {
                match super::window_broker::collapse_at_cursor(target.owner, target.id, x, y) {
                    Ok(()) => {
                        let route = &mut self.cursors[index];
                        // The alternate collapse has already detached input
                        // ownership. Its sprite never becomes a placing drag.
                        if super::codex_handoff::parked(target.owner, target.id) {
                            route.clear_frame_interaction();
                        } else {
                            route.collapse_drag = Some(WindowTarget::from(target));
                        }
                        route.capture = None;
                        route.secondary_start_placement = None;
                        route.secondary_restore_origin = None;
                        route.dock_fields_visible = false;
                        route.dock_preview = None;
                        route.selection_anchor = None;
                        route.x = x;
                        route.y = y;
                        route.buttons_down = 0;
                        return;
                    }
                    Err(error) => crate::log_warn!(target: "ui4";
                        "ui4/input: collapse drop rejected owner={:?} window={} error={:?}\n",
                        target.owner, target.id.raw(), error),
                }
            }
            if secondary_drop
                && dock_target == Some(super::WindowDockTarget::Close)
                && buttons_down == 0
            {
                if matches!(
                    super::window_escape_key_action(target.owner, target.id),
                    Ok(super::Ui4FrameEscapeKeyAction::DeliverToApplication)
                ) {
                    // The frame reserved Escape for its own shutdown path
                    // (e.g. Shell3), so hand it the key it would have received.
                    // Owners drop input from keyboards they cannot attribute to a
                    // human, so borrow the identity of this cursor's keyboard.
                    let cursor_combo = cursor_hut_metadata(source).0;
                    let frame = WindowTarget::from(target).cursor_frame_key();
                    let escape_from = |controller_id, slot_id, ep_target| {
                        crate::r::keyboard::TrueosKeyboardOutputEvent {
                            controller_id,
                            slot_id,
                            ep_target,
                            kind: crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY,
                            key_code: crate::r::keyboard::KEYBOARD_KEY_ESCAPE,
                            flags: crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS
                                | crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_SYNTHETIC,
                            ..Default::default()
                        }
                    };
                    // Prefer the cursor's paired or last-typing keyboard, but
                    // that memory is cleared by frame interaction. Fall back to
                    // any non-virtual keyboard the access policy accepts as a
                    // local human for this exact frame.
                    let keyboards = crate::usb2::hid::hut::keyboards_snapshot();
                    let preferred = keyboards
                        .iter()
                        .find(|keyboard| cursor_combo != 0 && keyboard.combo_id == cursor_combo)
                        .map(|keyboard| (keyboard.controller_id, keyboard.slot_id, keyboard.ep_target))
                        .or_else(|| {
                            self.cursors[index].keyboard_source.map(|keyboard| {
                                (keyboard.controller_id, keyboard.slot_id, keyboard.ep_target)
                            })
                        });
                    let event = preferred
                        .into_iter()
                        .chain(
                            keyboards
                                .iter()
                                .filter(|keyboard| !keyboard.virtual_device)
                                .map(|keyboard| (keyboard.controller_id, keyboard.slot_id, keyboard.ep_target)),
                        )
                        .map(|(controller_id, slot_id, ep_target)| escape_from(controller_id, slot_id, ep_target))
                        .find(|event| {
                            super::spirit_access::keyboard_is_human(event)
                                && super::spirit_access::keyboard_target_allowed(event, frame)
                        });
                    if let Some(event) = event {
                        enqueue_owner_event(
                            target.owner,
                            Ui4InputEvent::Keyboard(Ui4KeyboardEvent {
                                source,
                                window: target.id,
                                event,
                            }),
                        );
                    } else {
                        crate::log_warn!(target: "ui4";
                            "ui4/input: dock-close ignored owner={:?} window={} reason=no-human-keyboard\n",
                            target.owner, target.id.raw());
                    }
                } else {
                    default_close_frame(target.owner, target.id, combo_id, "dock-close");
                }
                let route = &mut self.cursors[index];
                route.clear_frame_interaction();
                route.x = x;
                route.y = y;
                route.buttons_down = 0;
                return;
            }
            if secondary_drop
                && dock_target == Some(super::WindowDockTarget::GenericResize)
                && buttons_down == 0
            {
                self.select_frame(index, None, combo_id, vcursor);
                self.cursors[index].resize_latch =
                    Some((WindowTarget::from(target), trueos_time::Instant::now().as_millis()));
                self.cursors[index].x = width / 2;
                self.cursors[index].y = height / 2;
                self.cursors[index].buttons_down = 0;
                crate::usb2::hid::center_cursor(
                    source.controller_id,
                    source.slot_id,
                    source.ep_target,
                );
                return;
            }
            if secondary_drop {
                crate::log_info!(target: "ui4";
                    "ui4/input: secondary-drop owner={:?} window={} pos=({},{}) size={}x{} dragged={} dock_target={:?} existing_dock={:?} maximizable={}\n",
                    target.owner, target.id.raw(), x, y, width, height,
                    self.cursors[index].secondary_dragged,
                    dock_target, target.dock_target, target.interaction.maximizable);
            }
            if secondary_drop
                && let Some(dock_target) = dock_target
                && !matches!(dock_target,
                    super::WindowDockTarget::GenericResize | super::WindowDockTarget::Collapse | super::WindowDockTarget::SpiritAccess | super::WindowDockTarget::Close)
            {
                match super::dock_window(
                    target.owner,
                    target.id,
                    dock_target,
                    width,
                    height,
                    self.cursors[index].secondary_start_placement,
                ) {
                    Ok(transition) => {
                        target.placement = transition.placement;
                        target.dock_target = transition.dock_target;
                        target.maximized =
                            transition.dock_target == Some(super::WindowDockTarget::Maximize);
                        frame_geometry_changed = true;
                        crate::log_info!(target: "ui4";
                            "ui4/input: frame-dock owner={:?} window={} plane={} target={} old={}x{}@{},{} new={}x{}@{},{} cursor={}:{}:{} trigger=secondary-drag-drop\n",
                            target.owner,
                            target.id.raw(),
                            target.plane.slot(),
                            dock_target_label(dock_target),
                            transition.previous.width,
                            transition.previous.height,
                            transition.previous.x,
                            transition.previous.y,
                            transition.placement.width,
                            transition.placement.height,
                            transition.placement.x,
                            transition.placement.y,
                            source.controller_id,
                            source.slot_id,
                            source.ep_target,
                        );
                    }
                    Err(error) => {
                        crate::log_warn!(target: "ui4";
                            "ui4/input: frame-dock rejected owner={:?} window={} target={} error={:?}\n",
                            target.owner,
                            target.id.raw(),
                            dock_target_label(dock_target),
                            error,
                        );
                    }
                }
            }
            if target.interaction.receives_input
                && super::window_broker::collapse_state(target.owner, target.id) != Some(true)
            {
                // While a dock resize is waiting for a producer replacement,
                // input follows the exact 1:1 pixels currently on screen rather
                // than the newer logical destination hidden behind them.
                let input_placement = if frame_geometry_changed {
                    window_snapshot_for_target(WindowTarget::from(target))
                        .map(|snapshot| snapshot.presentation_placement)
                        .unwrap_or(target.presentation_placement)
                } else {
                    target.presentation_placement
                };
                let local_x = signed_local(x, input_placement.x);
                let local_y = signed_local(y, input_placement.y);
                enqueue_owner_event(
                    target.owner,
                    Ui4InputEvent::Pointer(Ui4PointerEvent {
                        source,
                        window: target.id,
                        x,
                        y,
                        local_x,
                        local_y,
                        dx,
                        dy,
                        wheel: event.wheel,
                        buttons_down,
                        buttons_pressed: pressed,
                        buttons_released: released,
                        combo_id,
                        vcursor,
                    }),
                );
                if pressed != 0 {
                    enqueue_owner_event(
                        target.owner,
                        Ui4InputEvent::Button(Ui4ButtonEvent {
                            source,
                            window: target.id,
                            phase: Ui4ButtonPhase::Down,
                            changed_buttons: pressed,
                            buttons_down,
                            x,
                            y,
                            local_x,
                            local_y,
                            combo_id,
                            vcursor,
                        }),
                    );
                }
                if released != 0 {
                    enqueue_owner_event(
                        target.owner,
                        Ui4InputEvent::Button(Ui4ButtonEvent {
                            source,
                            window: target.id,
                            phase: Ui4ButtonPhase::Up,
                            changed_buttons: released,
                            buttons_down,
                            x,
                            y,
                            local_x,
                            local_y,
                            combo_id,
                            vcursor,
                        }),
                    );
                }
                if pressed & MIDDLE_BUTTON_MASK != 0 {
                    enqueue_pan_event(
                        target,
                        source,
                        Ui4PanPhase::Begin,
                        x,
                        y,
                        local_x,
                        local_y,
                        0,
                        0,
                        combo_id,
                        vcursor,
                    );
                }
                if buttons_down & MIDDLE_BUTTON_MASK != 0 && (dx != 0 || dy != 0) {
                    enqueue_pan_event(
                        target,
                        source,
                        Ui4PanPhase::Update,
                        x,
                        y,
                        local_x,
                        local_y,
                        dx,
                        dy,
                        combo_id,
                        vcursor,
                    );
                }
                if released & MIDDLE_BUTTON_MASK != 0 {
                    enqueue_pan_event(
                        target,
                        source,
                        Ui4PanPhase::End,
                        x,
                        y,
                        local_x,
                        local_y,
                        0,
                        0,
                        combo_id,
                        vcursor,
                    );
                }
            }
        }

        self.cursors[index].x = x;
        self.cursors[index].y = y;
        self.cursors[index].buttons_down = event.buttons_down;
        if secondary_released {
            self.cursors[index].spirit_dock_circle = None;
            self.cursors[index].secondary_start_placement = None;
            self.cursors[index].secondary_restore_origin = None;
            self.cursors[index].dock_fields_visible = false;
            self.cursors[index].dock_preview = None;
        }
        if buttons_down == 0 {
            self.cursors[index].spirit_dock_circle = None;
            self.cursors[index].capture = None;
            self.cursors[index].suppress_context_menu_open = false;
        }
    }

    /// Application input requires a frame permit. A secondary drag can also
    /// translate a frame through a separate geometry-only route.
    #[allow(clippy::too_many_arguments)]
    fn process_restricted_cursor(&mut self, index: usize,
        event: crate::usb2::hid::TrueosHidCursorEvent, x: u32, y: u32,
        buttons_down: u32, pressed: u32, released: u32, dx: i32, dy: i32, ring_sequence: u64,
    ) {
        let source = self.cursors[index].source;
        let route = &mut self.cursors[index];
        route.x = x; route.y = y; route.buttons_down = buttons_down;
        route.visible_after_motion = true;
        route.context_menu = None; route.dock_fields_visible = false; route.dock_preview = None;

        if let Some(gesture) = route.geometry_gesture {
            if buttons_down == 0 {
                route.geometry_gesture = None;
            } else if let GeometryGesture::Move(drag) = gesture {
                let window = window_snapshot_for_target(drag).filter(geometry_drag_target);
                if let Some(window) = window.filter(|_| buttons_down == SECONDARY_BUTTON_MASK) {
                    if (dx != 0 || dy != 0)
                        && let Some((width, height)) = super::output_dimensions()
                        && let Some(next) = translated_frame_placement(window.placement, dx, dy, width, height)
                    {
                        let _ = super::move_window(window.owner, window.id, next);
                    }
                } else {
                    route.geometry_selection = None;
                    route.geometry_gesture = Some(GeometryGesture::ConsumeUntilRelease);
                }
            }
            // The complete gesture stays on this route, even if the frame is
            // closed or gains a permit while the button is still held.
            return;
        }

        if pressed == SECONDARY_BUTTON_MASK && buttons_down == SECONDARY_BUTTON_MASK
            && let Some(selected) = route.geometry_selection
            && topmost_window_at(x, y).filter(geometry_drag_target).map(WindowTarget::from) == Some(selected)
        {
            route.geometry_gesture = Some(GeometryGesture::Move(selected));
            return;
        }

        let target = route.capture.and_then(window_snapshot_for_target).or_else(|| topmost_window_at(x, y));
        let Some(mut target) = target.filter(|target| super::spirit_access::cursor_target_allowed(
            source, WindowTarget::from(*target).cursor_frame_key())) else {
            route.capture = None;
            if pressed == PRIMARY_BUTTON_MASK && buttons_down == PRIMARY_BUTTON_MASK
                && VmxPermission::MoveWindow.risk_level() == RiskLevel::No
            {
                route.geometry_selection = topmost_window_at(x, y)
                    .filter(geometry_drag_target).map(WindowTarget::from);
                route.geometry_gesture = Some(GeometryGesture::ConsumeUntilRelease);
            }
            return;
        };
        if pressed & PRIMARY_BUTTON_MASK != 0 {
            route.geometry_selection = None;
        }
        let (combo_id, vcursor) = cursor_hut_metadata(source);
        let key = WindowTarget::from(target).cursor_frame_key();
        if !super::spirit_access::cursor_sequence_allowed(source, key, ring_sequence) { return; }
        if pressed != 0 {
            let changed = self.select_frame(index, Some(WindowTarget::from(target)), combo_id, vcursor);
            let primary_activation = target.interaction.primary_activation
                && buttons_down == PRIMARY_BUTTON_MASK;
            if absorb_selection_gesture(changed, pressed, primary_activation) {
                self.cursors[index].absorb_select = true;
            }
        }
        if self.cursors[index].absorb_select {
            if buttons_down == 0 { self.cursors[index].absorb_select = false; }
            return;
        }
        if super::selected_frame_for_source(source) != Some(key) { return; }
        if pressed != 0 { self.cursors[index].capture = Some(WindowTarget::from(target)); }
        // A permitted frame may be moved, without opening global docking fields.
        if target.interaction.movable && buttons_down & SECONDARY_BUTTON_MASK != 0
            && (dx != 0 || dy != 0) {
            if let Some((width, height)) = super::output_dimensions()
                && let Some(next) = translated_frame_placement(target.placement, dx, dy, width, height)
                && super::move_window(target.owner, target.id, next).is_ok() {
                target = window_snapshot_for_target(WindowTarget::from(target)).unwrap_or(target);
            }
        }
        if target.interaction.receives_input {
            let local_x = signed_local(x, target.presentation_placement.x);
            let local_y = signed_local(y, target.presentation_placement.y);
            enqueue_owner_event(target.owner, Ui4InputEvent::Pointer(Ui4PointerEvent {
                source, window: target.id, x, y, local_x, local_y, dx, dy,
                wheel: event.wheel, buttons_down, buttons_pressed: pressed,
                buttons_released: released, combo_id, vcursor,
            }));
            for (changed_buttons, phase) in [(pressed, Ui4ButtonPhase::Down), (released, Ui4ButtonPhase::Up)] {
                if changed_buttons != 0 {
                    enqueue_owner_event(target.owner, Ui4InputEvent::Button(Ui4ButtonEvent {
                        source, window: target.id, phase, changed_buttons, buttons_down,
                        x, y, local_x, local_y, combo_id, vcursor,
                    }));
                }
            }
        }
        if buttons_down == 0 { self.cursors[index].capture = None; }
    }

    fn process_restricted_keyboard(&mut self, event: crate::r::keyboard::TrueosKeyboardOutputEvent) {
        let (combo_id, _) = keyboard_hut_metadata(&event);
        // An unpaired AI keyboard cannot borrow the human's recent selector.
        if combo_id == 0 { return; }
        let Some(index) = self.keyboard_route_index(&event, combo_id, true) else { return; };
        let Some(frame) = super::selected_frame_for_source(self.cursors[index].source) else { return; };
        if !super::spirit_access::keyboard_target_allowed(&event, frame)
            || !super::spirit_access::cursor_target_allowed(self.cursors[index].source, frame) { return; }
        let Some(window) = window_snapshot_for_target(WindowTarget::from(frame)) else { return; };
        if !window.interaction.receives_input { return; }
        self.cursors[index].keyboard_source = Some(event.into());
        enqueue_owner_event(
            frame.owner,
            Ui4InputEvent::Keyboard(Ui4KeyboardEvent {
                source: self.cursors[index].source,
                window: frame.window,
                event,
            }),
        );
    }

    fn retire_keyboard_source(
        &mut self,
        controller_id: u32,
        slot_id: u32,
        ep_target: u32,
    ) -> usize {
        if self.quad_cancel_key == Some(KeyboardSource { controller_id, slot_id, ep_target }) {
            self.quad_cancel_key = None;
        }
        let mut retired = 0usize;
        for route in &mut self.cursors {
            if route.keyboard_source.is_some_and(|source| {
                source.controller_id == controller_id
                    && source.slot_id == slot_id
                    && source.ep_target == ep_target
            }) {
                route.keyboard_source = None;
                retired = retired.saturating_add(1);
            }
        }
        retired
    }

    fn process_keyboard(&mut self, event: crate::r::keyboard::TrueosKeyboardOutputEvent) {
        if event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_DEVICE_LOST {
            let routes =
                self.retire_keyboard_source(event.controller_id, event.slot_id, event.ep_target);
            crate::log_info!(target: "ui4";
                "ui4/input: keyboard device-lost consumed controller={} slot={} ep={} routes={}\n",
                event.controller_id,
                event.slot_id,
                event.ep_target,
                routes
            );
            return;
        }
        if !super::spirit_access::keyboard_event_allowed(&event) {
            return;
        }
        // A key can arrive before the first pointer report after reentry.
        for index in 0..self.cursors.len() {
            if self.cursors[index].remote_input_authority.is_some() {
                self.refresh_remote_input_route(index);
            }
        }
        if !super::spirit_access::keyboard_is_human(&event) {
            self.process_restricted_keyboard(event);
            return;
        }
        // Own Escape through release: the normal selected-frame path also
        // closes frames on that edge, after the preview has already vanished.
        if (self.quad_resize.is_some()
            || self.quad_cancel_key == Some(KeyboardSource::from(event)))
            && event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
            && event.key_code == crate::r::keyboard::KEYBOARD_KEY_ESCAPE
        {
            if event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS != 0 {
                self.quad_cancel_key = Some(KeyboardSource::from(event));
                if self.quad_resize.take().is_some() {
                    notify_slot4_visual_change();
                }
            } else {
                self.quad_cancel_key = None;
            }
            let _ = self.consumed_keys.push(event);
            return;
        }
        if event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
            && event.key_code == crate::r::keyboard::KEYBOARD_KEY_F10
            && event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS != 0
        {
            let (combo_id, _) = keyboard_hut_metadata(&event);
            let destination = self.cursors.iter()
                .filter(|route| !route.visual_only)
                .filter(|route| {
                    if combo_id != 0 {
                        cursor_hut_metadata(route.source).0 == combo_id
                    } else {
                        route.source.controller_id == event.controller_id
                            && route.source.slot_id == event.slot_id
                    }
                })
                .max_by_key(|route| route.selection_serial)
                .and_then(|route| {
                    let (width, height) = super::output_dimensions()?;
                    Some((
                        f64::from(route.x) / f64::from(width.saturating_sub(1).max(1)),
                        f64::from(route.y) / f64::from(height.saturating_sub(1).max(1)),
                    ))
                });
            if let Err(error) = crate::spirit::scanrunmon(destination) {
                crate::log_warn!(target: "ui4"; "ui4/input: F10 scanrunmon rejected error={:?}\n", error);
            }
        }
        if !super::cursor_frame_inout::global_keyboard_passes(&event) {
            let _ = self.consumed_keys.push(event);
            return;
        }
        let (combo_id, virtual_keyboard) = keyboard_hut_metadata(&event);
        if event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
            && event.key_code == crate::r::keyboard::KEYBOARD_KEY_PRINT_SCREEN
        {
            let _ = self.consumed_keys.push(event);
            if event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS != 0 {
                if let Some(index) = self.keyboard_route_index(&event, combo_id, false) {
                    let route = &mut self.cursors[index];
                    // Convert the existing resize rectangle into a capture,
                    // including a primary drag already in progress.
                    if route.resize_latch.take().is_none() && !route.screenshot_latch {
                        route.selection_anchor = None;
                    }
                    route.screenshot_latch = true;
                }
            }
            return;
        }
        if event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
            && event.key_code == crate::r::keyboard::KEYBOARD_KEY_ESCAPE
        {
            if let Some(index) = self.keyboard_route_index(&event, combo_id, false) {
                let route = &mut self.cursors[index];
                if route.screenshot_latch {
                    route.screenshot_latch = false;
                    route.selection_anchor = None;
                    route.absorb_select = route.buttons_down & PRIMARY_BUTTON_MASK != 0;
                    let _ = self.consumed_keys.push(event);
                    return;
                }
            }
        }
        if INTERACTIVE_SCREENSHOT_ENABLED
            && event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
            && event.key_code == crate::r::keyboard::KEYBOARD_KEY_F1
        {
            let route = self
                .cursors
                .iter()
                .filter(|route| {
                    if combo_id != 0 {
                        cursor_hut_metadata(route.source).0 == combo_id
                    } else {
                        route.source.controller_id == event.controller_id
                            && route.source.slot_id == event.slot_id
                    }
                })
                .max_by_key(|route| route.selection_serial)
                .or_else(|| {
                    self.cursors
                        .iter()
                        .max_by_key(|route| route.selection_serial)
                });
            let Some(route) = route else {
                crate::log_warn!(target: "ui4/screenshot";
                    "ui4/screenshot: F1 ignored reason=no-ui4-cursor keyboard_ctrl={} keyboard_slot={} combo={}\n",
                    event.controller_id,
                    event.slot_id,
                    combo_id,
                );
                return;
            };
            let Some(window) = topmost_window_at(route.x, route.y) else {
                crate::log_warn!(target: "ui4/screenshot";
                    "ui4/screenshot: F1 ignored reason=no-window-below-cursor cursor={},{} combo={}\n",
                    route.x,
                    route.y,
                    combo_id,
                );
                return;
            };
            let frame = WindowTarget::from(window).cursor_frame_key();
            if !super::spirit_access::keyboard_target_allowed(&event, frame)
                || !super::spirit_access::cursor_target_allowed(route.source, frame) {
                return;
            }
            super::screenshot::request_window_capture(window, route.x, route.y);
            return;
        }
        let route_index = self.keyboard_route_index(&event, combo_id, true);
        let Some(route_index) = route_index else {
            return;
        };
        let route_source = self.cursors[route_index].source;
        let Some(key) = super::selected_frame_for_source(route_source) else {
            return;
        };
        if !super::spirit_access::keyboard_target_allowed(&event, key)
            || !super::spirit_access::cursor_target_allowed(route_source, key) {
            return;
        }
        let target = WindowTarget {
            owner: key.owner,
            window: key.window,
        };
        let Some(window) = window_snapshot_for_target(target) else {
            return;
        };
        if event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
            && event.key_code == crate::r::keyboard::KEYBOARD_KEY_ESCAPE
            && matches!(
                super::window_escape_key_action(target.owner, target.window),
                Ok(super::Ui4FrameEscapeKeyAction::Close)
            )
        {
            let _ = self.consumed_keys.push(event);
            // Escape is scoped to this keyboard/cursor's selected frame.  A
            // Blueprint frame ends its VM; a kernel-owned frame simply closes
            // that one UI4 window.  Either way it is consumed here, before
            // the owner queue, unless the frame explicitly reserved Escape.
            default_close_frame(target.owner, target.window, combo_id, "Escape");
            return;
        }
        if !window.interaction.receives_input {
            return;
        }
        if event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
            && matches!(
                event.key_code,
                crate::r::keyboard::KEYBOARD_KEY_F10
                    | crate::r::keyboard::KEYBOARD_KEY_PRINT_SCREEN
            )
        {
            crate::log_info!(target: "ui4";
                "ui4/input: printer shortcut forwarded named_key={} ring_seq={} device_seq={} controller={} slot={} ep={} owner={:?} window={} cursor={}:{}:{} combo={} virtual_keyboard={}\n",
                event.key_code,
                event.seq,
                event.device_seq,
                event.controller_id,
                event.slot_id,
                event.ep_target,
                target.owner,
                target.window.raw(),
                route_source.controller_id,
                route_source.slot_id,
                route_source.ep_target,
                combo_id,
                virtual_keyboard,
            );
        }
        // Keep the keyboard identity beside the cursor which participated in
        // selecting its frame. An exact HUT combo (including Lilly's paired
        // vCursor/vKeyboard) therefore cannot type into a more recently
        // selected frame owned by another cursor. Blueprint game consumers can
        // then
        // sample held HID usages without access to the global HUT list.
        self.cursors[route_index].keyboard_source = Some(event.into());
        if event.kind == crate::r::keyboard::KEYBOARD_OUTPUT_KIND_TEXT {
            let forwards = KEYBOARD_TEXT_FORWARDS.fetch_add(1, Ordering::Relaxed) + 1;
            if forwards <= 64 || forwards.is_multiple_of(120) {
                // The selected owner may be accepting a password. Log routing
                // metadata only; even numeric codepoints disclose its text.
                crate::log_info!(target: "ui4";
                    "ui4/input: text forwarded forward_seq={} ring_seq={} device_seq={} controller={} slot={} ep={} owner={:?} window={} combo={} virtual_keyboard={} path=keyboard-output-ring->selected-frame-owner-queue text=omitted log_policy=first-64+each-120\n",
                    forwards,
                    event.seq,
                    event.device_seq,
                    event.controller_id,
                    event.slot_id,
                    event.ep_target,
                    target.owner,
                    target.window.raw(),
                    combo_id,
                    virtual_keyboard,
                );
            }
        }
        enqueue_owner_event(
            target.owner,
            Ui4InputEvent::Keyboard(Ui4KeyboardEvent {
                source: route_source,
                window: target.window,
                event,
            }),
        );
    }

    fn process_physical_keyboard(&mut self, event: crate::r::keyboard::TrueosKeyboardOutputEvent) {
        use crate::r::keyboard::{KEYBOARD_OUTPUT_FLAG_PRESS, KEYBOARD_OUTPUT_KIND_PHYSICAL};
        if event.kind != KEYBOARD_OUTPUT_KIND_PHYSICAL {
            return;
        }
        self.physical_keys
            .retain(|(owner, held)| super::window_state(*owner, held.window).is_ok());
        let source = KeyboardSource::from(event);
        let existing = self.physical_keys.iter().position(|(_, held)| {
            KeyboardSource::from(held.event) == source && held.event.key_code == event.key_code
        });
        if event.flags & KEYBOARD_OUTPUT_FLAG_PRESS == 0 {
            if let Some(index) = existing {
                let (owner, mut held) = self.physical_keys.remove(index);
                held.event = event;
                if super::window_state(owner, held.window).is_ok() {
                    enqueue_physical_owner_event(owner, held);
                }
            }
            return;
        }
        if existing.is_some() {
            return;
        }
        // Shortcut callbacks already ran on the legacy logical event. Reusing
        // their disposition avoids executing global actions twice per key.
        let named = u8::try_from(event.key_code)
            .ok()
            .and_then(crate::r::keyboard::hid_boot_keycode_to_named_key);
        if self.consumed_keys.iter().any(|consumed| {
            KeyboardSource::from(*consumed) == source
                && consumed.device_seq == event.device_seq
                && (named == Some(consumed.key_code)
                    || (event.codepoint != 0 && consumed.codepoint == event.codepoint))
        }) {
            return;
        }
        let (combo_id, virtual_keyboard) = keyboard_hut_metadata(&event);
                let _ = virtual_keyboard;
        let Some(index) = self.keyboard_route_index(&event, combo_id, true) else {
            return;
        };
        let route_source = self.cursors[index].source;
        let Some(key) = super::selected_frame_for_source(route_source) else {
            return;
        };
        let Some(window) = window_snapshot_for_target(WindowTarget {
            owner: key.owner,
            window: key.window,
        }) else {
            return;
        };
        if !window.interaction.receives_input
            || !super::spirit_access::keyboard_target_allowed(&event, key)
            || !super::spirit_access::cursor_target_allowed(route_source, key) {
            return;
        }
        if super::spirit_access::keyboard_is_human(&event) && event.key_code == 0x19 && event.modifiers & 0x11 != 0 {
            super::blueprint_ui4::clipboard_api::trusted_paste(key.owner, key.window);
        }
        let routed = Ui4KeyboardEvent {
            source: route_source,
            window: key.window,
            event,
        };
        // Retain the press destination: focus changes must never deliver its
        // release to a different application or leave the old one holding it.
        if self.physical_keys.push((key.owner, routed)).is_err() {
            return;
        }
        self.cursors[index].keyboard_source = Some(source);
        enqueue_physical_owner_event(key.owner, routed);
    }

    fn keyboard_route_index(
        &self,
        event: &crate::r::keyboard::TrueosKeyboardOutputEvent,
        combo_id: u32,
        selected_only: bool,
    ) -> Option<usize> {
        let matched = self
            .cursors
            .iter()
            .enumerate()
            .filter_map(|(index, route)| {
                if route.visual_only { return None; }
                if selected_only && !super::cursor_frame_inout::source_selected(route.source) {
                    return None;
                }
                let matches = if combo_id != 0 {
                    cursor_hut_metadata(route.source).0 == combo_id
                } else {
                    route.source.controller_id == event.controller_id
                        && route.source.slot_id == event.slot_id
                };
                matches.then_some((route.selection_serial, index))
            })
            .max_by_key(|(serial, _)| *serial)
            .map(|(_, index)| index);
        matched.or_else(|| {
            if combo_id != 0 {
                return None;
            }
            self.cursors
                .iter()
                .enumerate()
                .filter_map(|(index, route)| {
                    (!route.visual_only && (!selected_only || super::cursor_frame_inout::source_selected(route.source)))
                        .then_some((route.selection_serial, index))
                })
                .max_by_key(|(serial, _)| *serial)
                .map(|(_, index)| index)
        })
    }

    fn focused_keyboard_state(
        &self,
        target: WindowTarget,
    ) -> Option<crate::usb2::hid::hut::HidKeyboardState> {
        if super::selected_frame() != Some(target.cursor_frame_key())
            || window_snapshot_for_target(target).is_none()
        {
            return None;
        }
        let source = self
            .cursors
            .iter()
            .filter(|route| super::cursor_frame_inout::source_selected(route.source))
            .filter(|route| super::selected_frame_for_source(route.source) == Some(target.cursor_frame_key())
                && super::spirit_access::cursor_target_allowed(route.source, target.cursor_frame_key()))
            .filter_map(|route| {
                route
                    .keyboard_source
                    .map(|source| (route.selection_serial, source))
            })
            .max_by_key(|(serial, _)| *serial)
            .map(|(_, source)| source)?;
        crate::usb2::hid::hut::keyboards_snapshot()
            .into_iter()
            .find(|keyboard| {
                keyboard.controller_id == source.controller_id
                    && keyboard.slot_id == source.slot_id
                    && keyboard.ep_target == source.ep_target
                    && super::spirit_access::keyboard_state_target_allowed(keyboard, target.cursor_frame_key())
            })
    }

    fn window_input_routes(
        &self,
        target: WindowTarget,
    ) -> Vec<Ui4WindowInputRoute, MAX_CURSOR_ROUTES> {
        if window_snapshot_for_target(target).is_none() {
            return Vec::new();
        }
        let keyboards = crate::usb2::hid::hut::keyboards_snapshot();
        let app_focus = super::selected_frame() == Some(target.cursor_frame_key());
        self.cursors
            .iter()
            .filter(|route| !route.visual_only)
            .filter(|route| super::spirit_access::cursor_target_allowed(route.source, target.cursor_frame_key()))
            .filter_map(|route| {
                let (combo_id, vcursor) = cursor_hut_metadata(route.source);
                let keyboard = if combo_id != 0 {
                    keyboards
                        .iter()
                        .find(|keyboard| keyboard.combo_id == combo_id)
                        .cloned()
                } else {
                    route.keyboard_source.and_then(|source| {
                        keyboards
                            .iter()
                            .find(|keyboard| {
                                keyboard.controller_id == source.controller_id
                                    && keyboard.slot_id == source.slot_id
                                    && keyboard.ep_target == source.ep_target
                            })
                            .cloned()
                    })
                };
                // Route discovery may describe other human cursors, but only
                // the frame selected by this route receives its keyboard data.
                // Otherwise a guest could poll key state typed into another app.
                let selected_for_window = super::selected_frame_for_source(route.source)
                    == Some(target.cursor_frame_key());
                let keyboard = keyboard.filter(|keyboard| selected_for_window
                    && super::spirit_access::keyboard_state_target_allowed(keyboard, target.cursor_frame_key()));
                Some(Ui4WindowInputRoute {
                    source: route.source,
                    combo_id,
                    color: route.color(),
                    vcursor,
                    selected_for_window,
                    app_focus,
                    keyboard,
                })
            })
            .collect()
    }

    fn pump(&mut self) -> bool {
        let mut cursor_activity = false;
        let mut cursor_events = [crate::usb2::hid::TrueosHidCursorEvent::default(); CURSOR_BATCH];
        loop {
            let (next, dropped, wrote) = crate::usb2::hid::read_cursor_events_since(
                self.cursor_read_seq,
                &mut cursor_events,
            );
            if dropped != 0 {
                crate::log_warn!(target: "ui4";
                    "ui4/input: cursor-ring overrun read_seq={} dropped={}\n",
                    self.cursor_read_seq,
                    dropped
                );
            }
            if wrote == 0 {
                break;
            }
            cursor_activity = true;
            self.cursor_read_seq = next;
            let first_sequence = next - wrote as u64 + 1;
            for (offset, event) in cursor_events.iter().take(wrote).copied().enumerate() {
                self.process_cursor(event, first_sequence + offset as u64);
            }
            if wrote < cursor_events.len() {
                break;
            }
        }

        let mut keyboard_events =
            [crate::r::keyboard::TrueosKeyboardOutputEvent::default(); KEYBOARD_BATCH];
        loop {
            let (next, dropped, wrote) = crate::r::keyboard::read_output_events_since(
                self.keyboard_read_seq,
                &mut keyboard_events,
            );
            if dropped != 0 {
                crate::log_warn!(target: "ui4";
                    "ui4/input: keyboard-ring overrun read_seq={} dropped={}\n",
                    self.keyboard_read_seq,
                    dropped
                );
            }
            if wrote == 0 {
                break;
            }
            self.keyboard_read_seq = next;
            for event in keyboard_events.iter().take(wrote).copied() {
                self.process_keyboard(event);
            }
            if wrote < keyboard_events.len() {
                break;
            }
        }
        loop {
            let (next, dropped, wrote) = crate::r::keyboard::read_physical_events_since(
                self.physical_read_seq,
                &mut keyboard_events,
            );
            self.physical_read_seq = next;
            if dropped != 0 {
                // Recover held state explicitly after a bounded-ring overrun.
                for (owner, mut held) in self.physical_keys.drain(..) {
                    held.event.flags = crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_SYNTHETIC;
                    held.event.codepoint = 0;
                    held.event.utf8_len = 0;
                    held.event.modifiers = 0;
                    enqueue_physical_owner_event(owner, held);
                }
            }
            for event in keyboard_events.iter().take(wrote).copied() {
                self.process_physical_keyboard(event);
            }
            if wrote < keyboard_events.len() {
                break;
            }
        }
        self.consumed_keys.clear();
        cursor_activity
    }

    fn software_cursor_visuals(&self) -> Vec<Ui4SoftwareCursorVisual, MAX_CURSOR_ROUTES> {
        let mut visuals = Vec::new();
        for route in &self.cursors {
            if !route.visible_after_motion {
                continue;
            }
            let metadata = (route.source.hid_kind == crate::r::cursor::HID_KIND_VIRTUAL_CURSOR)
                .then(|| crate::r::services::mouse_motion_service::cursor_visual_metadata(route.source.slot_id))
                .flatten();
            if metadata.as_ref().is_some_and(|visual| !visual.visible)
                || (route.visual_only && metadata.is_none()) {
                continue;
            }
            if route.visual_only {
                let _ = visuals.push(Ui4SoftwareCursorVisual {
                    drag_preview: None, x: route.x, y: route.y,
                    color: metadata.as_ref().and_then(|visual| visual.color).unwrap_or_else(|| route.color()),
                    text_color: metadata.as_ref().and_then(|visual| visual.text_color),
                    interactive: false,
                    glyph: metadata.and_then(|visual| visual.glyph),
                    icon: super::Ui4CursorIcon::Default, custom_cursor: None,
                    stepped_cell: None, context_menu: None, selection: None,
                    dock_fields_visible: false, spirit_dock_circle: None, dock_preview: None,
                });
                continue;
            }
            let (x, y, icon, custom_cursor, stepped_cell) = cursor_visual_presentation(route);
            let drag_preview = super::drag_drop::cursor_preview(route.source);
            let frame_active = route.capture.or(route.collapse_drag)
                .is_none_or(|target| !super::codex_handoff::parked(target.owner, target.window));
            let reference_drag = super::drag_drop::codex_reference_drag(route.source);
            let spirit_dock_circle = (frame_active && (route.dock_fields_visible || reference_drag))
                .then_some(route.spirit_dock_circle).flatten()
                .filter(|_| super::drag_drop::codex_receiver_ready());
            let selection = route
                .selection_anchor
                .filter(|_| frame_active)
                .filter(|_| drag_preview.is_none())
                .and_then(|anchor| {
                    (route.buttons_down & PRIMARY_BUTTON_MASK != 0)
                        .then(|| selection_rect_between(anchor, (route.x, route.y)))
                });
            let _ = visuals.push(Ui4SoftwareCursorVisual {
                drag_preview,
                x,
                y,
                color: metadata.as_ref().and_then(|visual| visual.color).unwrap_or_else(|| route.color()),
                text_color: metadata.as_ref().and_then(|visual| visual.text_color),
                interactive: true,
                glyph: metadata.and_then(|visual| visual.glyph),
                icon,
                custom_cursor,
                stepped_cell,
                context_menu: route.context_menu,
                dock_fields_visible: frame_active && route.dock_fields_visible,
                spirit_dock_circle,
                dock_preview: route.dock_preview.filter(|_| frame_active),
                selection,
            });
        }
        visuals
    }
}

static INPUT_BROKER: Mutex<InputBroker> = Mutex::new(InputBroker::new());
static OWNER_QUEUES: Mutex<Vec<OwnerQueue, MAX_OWNER_QUEUES>> = Mutex::new(Vec::new());
/// Resize is final broker state, not a lossy input sample. The global capacity
/// covers every broker window while avoiding one registry-sized inline array
/// per owner queue.
static OWNER_RESIZE_STATES: Mutex<Vec<OwnerResizeState, MAX_OWNER_EVENTS>> = Mutex::new(Vec::new());
static SLOT4_VISUAL_CHANGE: Signal<crate::wait::EmbassySpinRawMutex, ()> = Signal::new();

fn capture_gt_power_mode_hotkey(
    event: &crate::r::keyboard::TrueosKeyboardOutputEvent,
) -> super::GlobalKeyboardDisposition {
    if event.kind != crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
        || event.key_code != crate::r::keyboard::KEYBOARD_KEY_F12
    {
        return super::GlobalKeyboardDisposition::PassThrough;
    }

    if event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS != 0 {
        match crate::intel::toggle_global_gt_power_mode() {
            Ok(marker) => crate::log_info!(target: "ui4";
                "ui4/input: F12 global GT power mode accepted marker={} active={} requested_mhz={} actual_mhz={} rp0_mhz={} spirit_delivery=async-engine-marker key_delivery=consumed\n",
                marker.generation,
                marker.active as u8,
                marker.requested_mhz,
                marker.actual_mhz,
                marker.rp0_mhz,
            ),
            Err(reason) => crate::log_warn!(target: "ui4";
                "ui4/input: F12 global GT power mode rejected reason={} spirit_delivery=none key_delivery=consumed\n",
                reason,
            ),
        }
    }
    // Consume both edges so applications never observe half of the global
    // function-key gesture.
    super::GlobalKeyboardDisposition::Consume
}

fn capture_spirit_gpu_logger_hotkey(
    event: &crate::r::keyboard::TrueosKeyboardOutputEvent,
) -> super::GlobalKeyboardDisposition {
    if event.kind != crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
        || event.key_code != crate::r::keyboard::KEYBOARD_KEY_F9
    {
        return super::GlobalKeyboardDisposition::PassThrough;
    }
    if event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS != 0
        && event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_REPEAT == 0
    {
        let enabled = crate::spirit::gpu_logger::toggle();
        crate::log_info!(target: "ui4";
            "ui4/input: F9 Spirit GPU logger toggled active={} key_delivery=consumed\n",
            enabled as u8,
        );
    }
    // Consume releases and repeats too, so apps receive no partial gesture.
    super::GlobalKeyboardDisposition::Consume
}

fn capture_spirit_scanrunmon_hotkey(
    event: &crate::r::keyboard::TrueosKeyboardOutputEvent,
) -> super::GlobalKeyboardDisposition {
    if event.kind != crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
        || event.key_code != crate::r::keyboard::KEYBOARD_KEY_F10
    {
        return super::GlobalKeyboardDisposition::PassThrough;
    }
    // The broker supplies the linked cursor destination before running hooks.
    super::GlobalKeyboardDisposition::Consume
}

fn capture_cpu_boost_hotkey(
    event: &crate::r::keyboard::TrueosKeyboardOutputEvent,
) -> super::GlobalKeyboardDisposition {
    if event.kind != crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
        || event.key_code != crate::r::keyboard::KEYBOARD_KEY_F11
    {
        return super::GlobalKeyboardDisposition::PassThrough;
    }

    if event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS != 0
        && event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_REPEAT == 0
    {
        // Only publishes the request; each CPU applies it when it next wakes.
        let profile = crate::power::hwp::toggle_boost();
        crate::log_info!(target: "ui4";
            "ui4/input: F11 global CPU profile requested profile={} key_delivery=consumed\n",
            profile.name(),
        );
    }
    // Consume both edges so applications never observe half of the global
    // function-key gesture.
    super::GlobalKeyboardDisposition::Consume
}

fn capture_software_cursor_size_hotkey(
    event: &crate::r::keyboard::TrueosKeyboardOutputEvent,
) -> super::GlobalKeyboardDisposition {
    if event.kind != crate::r::keyboard::KEYBOARD_OUTPUT_KIND_KEY
        || event.key_code != crate::r::keyboard::KEYBOARD_KEY_F8
    {
        return super::GlobalKeyboardDisposition::PassThrough;
    }

    if event.flags & crate::r::keyboard::KEYBOARD_OUTPUT_FLAG_PRESS != 0 {
        let mode = match SOFTWARE_CURSOR_MODE.load(Ordering::Acquire) {
            0 => 1,
            1 => 2,
            _ => 0,
        };
        SOFTWARE_CURSOR_MODE.store(mode, Ordering::Release);
        SLOT4_VISUAL_CHANGE.signal(());
        crate::log_info!(target: "ui4";
            "ui4/input: F8 global software cursor size cycled mode={} key_delivery=consumed\n",
            match mode {
                0 => "fine",
                1 => "default",
                _ => "big",
            },
        );
    }
    // Consume both edges so applications never observe half of the global
    // function-key gesture.
    super::GlobalKeyboardDisposition::Consume
}

#[trueos_executor::task]
pub(crate) async fn ui4_input_service_task(ap1_spawner: crate::workers::WorkerSpawner) {
    match super::register_global_keyboard_hook(u8::MAX, capture_spirit_gpu_logger_hotkey) {
        Ok(_) => crate::log_info!(target: "ui4";
            "ui4/input: global hotkey online key=F9 action=toggle-spirit-gpu-logger key_delivery=consumed\n"
        ),
        Err(error) => crate::log_warn!(target: "ui4";
            "ui4/input: global hotkey unavailable key=F9 error={:?}\n", error
        ),
    }
    match super::register_global_keyboard_hook(u8::MAX, capture_spirit_scanrunmon_hotkey) {
        Ok(_) => {
            crate::log_info!(target: "ui4"; "ui4/input: global hotkey online key=F10 action=spirit-scanrunmon duration_ms=250\n")
        }
        Err(error) => {
            crate::log_warn!(target: "ui4"; "ui4/input: global hotkey unavailable key=F10 error={:?}\n", error)
        }
    }
    let cursor_size_hook =
        super::register_global_keyboard_hook(u8::MAX, capture_software_cursor_size_hotkey);
    match cursor_size_hook {
        Ok(_) => crate::log_info!(target: "ui4";
            "ui4/input: global hotkey online key=F8 action=toggle-software-cursor-size cycle=fine,default,big key_delivery=consumed\n"
        ),
        Err(error) => crate::log_warn!(target: "ui4";
            "ui4/input: global hotkey unavailable key=F8 error={:?}\n",
            error,
        ),
    }
    match super::register_global_keyboard_hook(u8::MAX, capture_cpu_boost_hotkey) {
        Ok(_) => crate::log_info!(target: "ui4";
            "ui4/input: global hotkey online key=F11 action=toggle-cpu-performance-profile key_delivery=consumed\n"
        ),
        Err(error) => crate::log_warn!(target: "ui4";
            "ui4/input: global hotkey unavailable key=F11 error={:?}\n",
            error,
        ),
    }
    let power_mode_hook =
        super::register_global_keyboard_hook(u8::MAX, capture_gt_power_mode_hotkey);
    match power_mode_hook {
        Ok(_) => crate::log_info!(target: "ui4";
            "ui4/input: global hotkey online key=F12 action=toggle-gt-power-mode delivery=engine-confirmed-marker->spirit-async key_delivery=consumed\n"
        ),
        Err(error) => crate::log_warn!(target: "ui4";
            "ui4/input: global hotkey unavailable key=F12 error={:?}\n",
            error,
        ),
    }
    let launcher_spawner = crate::workers::pick_background_spawner().unwrap_or(ap1_spawner);
    match ui4_desktop_shell_launcher_task() {
        Ok(token) => {
            launcher_spawner.spawn(token);
            crate::log_info!(target: "ui4";
                "ui4/input: desktop shell launcher online carrier_slot={} fallback_ap1={}\n",
                launcher_spawner.cpu_slot(),
                launcher_spawner.cpu_slot() == ap1_spawner.cpu_slot(),
            );
        }
        Err(error) => crate::log_warn!(target: "ui4";
            "ui4/input: desktop shell launcher unavailable error={:?}\n",
            error,
        ),
    }
    crate::log_info!(target: "ui4";
        "ui4/input: service online source=hid-sequence-rings cursor_wake=producer-signal keyboard_watchdog_hz={} selection=per-cursor-zero-or-one-frame+most-recent-input-focus first-click=absorb-select keyboard=global-hooks-before-ui4/hut-combo/exact-slot/recent-selector-fallback start_key=reveal-menu-button cursor=slot4-software/all-active-sources/per-frame-per-cursor hardware-cursor=preferred-physical-source/concurrent virtual=vcursor frame_drag=secondary-button/per-cursor-selected-frame-only dock=top-center-maximize+center-sides-halves+corners-quadrants+bottom-third-collapse+spirit-hardware-cursor-circle-access+bottom-two-thirds-resize-latch-10s/dpi-mm-first outline=primary-button/selected-frame-only desktop_menu=per-cursor/color-picker+shell owner_events=selected-frame-only screenshot=parked\n",
        super::INTERACTION_CADENCE_HZ,
    );
    loop {
        let cursor_activity = INPUT_BROKER.lock().pump();
        super::context_menu::dispatch_pending_callbacks();
        if cursor_activity {
            SLOT4_VISUAL_CHANGE.signal(());
        }
        // Cursor reports wake the broker as soon as their absolute snapshot
        // and HUT identity are published. The timeout preserves the existing
        // bounded-latency path for keyboard/general HID producers and acts as
        // a lost-wakeup watchdog without turning cursor ingestion into a poll.
        let _ = with_timeout(
            Duration::from_hz(super::INTERACTION_CADENCE_HZ),
            crate::usb2::hid::wait_cursor_event_ready(),
        )
        .await;
    }
}

fn request_desktop_shell_launch(source: Ui4CursorSource, x: u32, y: u32, appdb: bool) {
    let queued = DESKTOP_SHELL_LAUNCH_REQUESTS
        .lock()
        .push(DesktopShellLaunchRequest { source, x, y, appdb })
        .is_ok();
    if queued {
        DESKTOP_SHELL_LAUNCH_SIGNAL.signal(());
        crate::log_info!(target: "ui4";
            "ui4/input: desktop shell launch requested cursor={}:{}:{} position={},{} startup={}\n",
            source.controller_id,
            source.slot_id,
            source.ep_target,
            x,
            y,
            if appdb { "apps.bp" } else { "shell3" },
        );
    } else {
        crate::log_warn!(target: "ui4";
            "ui4/input: desktop shell launch dropped cursor={}:{}:{} reason=request-queue-full capacity={}\n",
            source.controller_id,
            source.slot_id,
            source.ep_target,
            MAX_CURSOR_ROUTES,
        );
    }
}

#[trueos_executor::task(pool_size = 1)]
async fn ui4_desktop_shell_launcher_task() {
    loop {
        let request = {
            let mut requests = DESKTOP_SHELL_LAUNCH_REQUESTS.lock();
            (!requests.is_empty()).then(|| requests.remove(0))
        };
        if let Some(request) = request {
            let startup = Some(if request.appdb {
                crate::shell3::startup::Startup::AppDb {
                    source: request.source,
                    anchor: (request.x, request.y),
                }
            } else {
                crate::shell3::startup::Startup::DesktopShell {
                    source: request.source,
                    anchor: (request.x, request.y),
                }
            });
            if let Err(error) = crate::shell3::service::request_shell3_with_startup(startup) {
                crate::log_warn!(target: "ui4";
                    "ui4/input: desktop shell launch rejected appdb={} error={:?}\n", request.appdb, error,
                );
            }
        } else {
            DESKTOP_SHELL_LAUNCH_SIGNAL.wait().await;
        }
    }
}

pub(super) fn claim_desktop_shell_launch(owner: WindowOwner) -> Option<DesktopShellLaunch> {
    let WindowOwner::Vm(vm_id) = owner else {
        return None;
    };
    let archive = crate::hv::blueprint_process_arg(vm_id, 0)?;
    if !archive
        .rsplit('/')
        .next()
        .unwrap_or(archive.as_str())
        .trim_end_matches(".bp")
        .eq_ignore_ascii_case("shell")
    {
        return None;
    }
    let identity = crate::hv::blueprint_instance_identity(vm_id)?;
    let token: u32 = identity.name?.strip_prefix("ui4_shell_")?.parse().ok()?;
    let mut intents = DESKTOP_SHELL_LAUNCH_INTENTS.lock();
    let index = intents.iter().position(|intent| intent.token == token)?;
    Some(intents.remove(index).launch)
}

pub(super) async fn wait_slot4_visual_change() {
    SLOT4_VISUAL_CHANGE.wait().await;
}

pub(super) fn notify_slot4_visual_change() {
    SLOT4_VISUAL_CHANGE.signal(());
}

/// Presentation-only metadata updates wake the same slot-4 cursor plane as HID
/// motion, without synthesizing an input report or requiring a moving cursor.
pub(crate) fn notify_cursor_visual_change() {
    notify_slot4_visual_change();
}

pub(crate) fn take_owner_input_events(owner: WindowOwner) -> Vec<Ui4InputEvent, MAX_OWNER_EVENTS> {
    let mut out = Vec::new();
    // Deliver final resize state first. Ordinary transitions remain queued if
    // every output slot is needed for distinct window resizes and are drained
    // on the next owner poll without loss.
    {
        let mut resizes = OWNER_RESIZE_STATES.lock();
        for resize in resizes.iter_mut() {
            if out.is_full() {
                break;
            }
            if resize.owner == owner
                && let Some(event) = resize.pending.take()
            {
                let _ = out.push(Ui4InputEvent::Resize(event));
            }
        }
    }
    let mut queues = OWNER_QUEUES.lock();
    let Some(queue) = queues.iter_mut().find(|queue| queue.owner == owner) else {
        return out;
    };
    let mut events = Vec::new();
    core::mem::swap(&mut events, &mut queue.events);
    for queued in events {
        if !queued_owner_event_allowed(owner, &queued) { continue; }
        if out.is_full() {
            let _ = queue.events.push(queued);
        } else {
            let _ = out.push(queued.event);
        }
    }
    out
}

pub(crate) fn focused_keyboard_state(
    owner: WindowOwner,
    window: WindowId,
) -> Option<crate::usb2::hid::hut::HidKeyboardState> {
    INPUT_BROKER
        .lock()
        .focused_keyboard_state(WindowTarget { owner, window })
}

pub(crate) fn window_input_routes(
    owner: WindowOwner,
    window: WindowId,
) -> Vec<Ui4WindowInputRoute, MAX_CURSOR_ROUTES> {
    INPUT_BROKER
        .lock()
        .window_input_routes(WindowTarget { owner, window })
}

/// Only a cursor with a live primary gesture in this frame may start a drag.
pub(super) fn drag_source(frame: super::CursorFrameKey) -> Option<Ui4CursorSource> {
    INPUT_BROKER
        .lock()
        .cursors
        .iter()
        .rev()
        .find(|route| {
            route.buttons_down & PRIMARY_BUTTON_MASK != 0
                && super::selected_frame_for_source(route.source) == Some(frame)
                && super::spirit_access::cursor_target_allowed(route.source, frame)
                && !route.absorb_select
        })
        .map(|route| route.source)
}

/// Drag-drop owns the rest of this primary gesture, even if it is cancelled.
pub(super) fn claim_drag_gesture(source: Ui4CursorSource) {
    if let Some(route) = INPUT_BROKER
        .lock()
        .cursors
        .iter_mut()
        .find(|route| route.source == source)
    {
        route.selection_anchor = None;
        route.spirit_dock_circle = spirit_dock_circle();
    }
}



pub(super) fn release_owner(owner: WindowOwner) -> (usize, usize) {
    let routes = INPUT_BROKER.lock().release_owner(owner);
    PHYSICAL_OWNER_QUEUES
        .lock()
        .retain(|queue| queue.owner != owner);
    let mut queued_events = {
        let mut queues = OWNER_QUEUES.lock();
        if let Some(index) = queues.iter().position(|queue| queue.owner == owner) {
            let queued_events = queues[index].events.len();
            queues.remove(index);
            queued_events
        } else {
            0
        }
    };
    let mut resize_events = OWNER_RESIZE_STATES.lock();
    let mut index = 0;
    while index < resize_events.len() {
        if resize_events[index].owner == owner {
            let removed = resize_events.remove(index);
            queued_events = queued_events.saturating_add(usize::from(removed.pending.is_some()));
        } else {
            index += 1;
        }
    }
    if routes != 0 || queued_events != 0 {
        SLOT4_VISUAL_CHANGE.signal(());
    }
    (routes, queued_events)
}

/// Snapshot only live routed cursors; visual-only devices never own feedback.
pub(super) fn button_outline_cursors() -> alloc::vec::Vec<super::button_outline::Cursor> {
    INPUT_BROKER.lock().cursors.iter().filter(|r| r.visible_after_motion && !r.visual_only
        && !r.absorb_select && !r.context_menu_owns_gesture && !r.secondary_dragged
        && r.requested_context_menu_gesture.is_none() && r.context_menu.is_none())
        .filter(|r| r.source.hid_kind != crate::r::cursor::HID_KIND_VIRTUAL_CURSOR
            || crate::r::services::mouse_motion_service::cursor_visual_metadata(r.source.slot_id)
                .is_some_and(|metadata|metadata.visible))
        .map(|r|super::button_outline::Cursor{source:r.source,x:r.x,y:r.y,pressed:r.buttons_down & PRIMARY_BUTTON_MASK != 0})
        .collect()
}

pub(crate) fn software_cursor_visuals() -> Vec<Ui4SoftwareCursorVisual, MAX_CURSOR_ROUTES> {
    INPUT_BROKER.lock().software_cursor_visuals()
}

pub(super) fn quad_resize_visual() -> Option<QuadResizeVisual> {
    let (width, height) = super::output_dimensions()?;
    let mut broker = INPUT_BROKER.lock();
    let Some(windows) = current_quad_layout(width, height) else {
        broker.quad_resize = None;
        return None;
    };
    if let Some(gesture) = broker.quad_resize {
        if quad_gesture_valid(gesture, windows) {
            if let Some(route) = broker
                .cursors
                .iter()
                .find(|route| route.source == gesture.source)
            {
                return Some(QuadResizeVisual {
                    x: gesture.x,
                    y: gesture.y,
                    color: (route.source.hid_kind == crate::r::cursor::HID_KIND_VIRTUAL_CURSOR)
                        .then(|| {
                            crate::r::services::mouse_motion_service::cursor_visual_metadata(
                                route.source.slot_id,
                            )
                        })
                        .flatten()
                        .and_then(|visual| visual.color)
                        .unwrap_or_else(|| route.color()),
                    selected: true,
                });
            }
        }
        broker.quad_resize = None;
    }
    Some(QuadResizeVisual {
        x: windows[0].placement.width,
        y: windows[0].placement.height,
        color: crate::graphics::primitives::Rgba8::new(255, 55, 255, 128),
        selected: false,
    })
}

pub(super) fn software_cursor_scale() -> u32 {
    match SOFTWARE_CURSOR_MODE.load(Ordering::Acquire) {
        0 => 0,
        1 => 1,
        _ => 3,
    }
}

/// Select one ready UI4 frame for an existing cursor identity without
/// synthesizing any mouse button transition. Focus and selection-strip
/// ownership follow the same broker path as an absorb-select click, while no
/// Pointer or Button event is delivered to the application.
pub(crate) fn select_window_for_cursor(
    source: Ui4CursorSource,
    owner: WindowOwner,
    window: WindowId,
) -> Result<bool, Ui4ProgrammaticSelectionError> {
    if visual_only_cursor(source)
        || super::codex_handoff::parked(owner, window)
        || !super::spirit_access::cursor_target_allowed(source, CursorFrameKey::new(owner, window)) {
        return Err(Ui4ProgrammaticSelectionError::NotReady);
    }
    let snapshot = super::window_broker::window_snapshot(owner, window)
        .ok_or(Ui4ProgrammaticSelectionError::NotFound)?;
    if snapshot.state != WindowState::Ready || !snapshot.placement.visible {
        return Err(Ui4ProgrammaticSelectionError::NotReady);
    }
    let (screen_width, screen_height) =
        crate::ui4::output_dimensions().ok_or(Ui4ProgrammaticSelectionError::OutputUnavailable)?;
    if screen_width == 0 || screen_height == 0 {
        return Err(Ui4ProgrammaticSelectionError::OutputUnavailable);
    }
    let x =
        i64::from(snapshot.placement.x).clamp(0, i64::from(screen_width.saturating_sub(1))) as u32;
    let y =
        i64::from(snapshot.placement.y).clamp(0, i64::from(screen_height.saturating_sub(1))) as u32;
    let (combo_id, vcursor) = cursor_hut_metadata(source);
    let mut broker = INPUT_BROKER.lock();
    let index = broker.cursor_index(source, x, y);
    broker.cursors[index].x = x;
    broker.cursors[index].y = y;
    broker.cursors[index].visible_after_motion = true;
    Ok(broker.select_frame(index, Some(WindowTarget { owner, window }), combo_id, vcursor))
}

/// Transfer an existing cursor's selection to a replacement application frame
/// without moving the cursor. Preview applications use this after an input-
/// driven mode switch closes one broker session and opens the next.
pub(crate) fn reselect_window_for_cursor(
    source: Ui4CursorSource,
    owner: WindowOwner,
    window: WindowId,
) -> Result<bool, Ui4ProgrammaticSelectionError> {
    if visual_only_cursor(source)
        || super::codex_handoff::parked(owner, window)
        || !super::spirit_access::cursor_target_allowed(source, CursorFrameKey::new(owner, window)) {
        return Err(Ui4ProgrammaticSelectionError::NotReady);
    }
    let snapshot = super::window_broker::window_snapshot(owner, window)
        .ok_or(Ui4ProgrammaticSelectionError::NotFound)?;
    if snapshot.state != WindowState::Ready || !snapshot.placement.visible {
        return Err(Ui4ProgrammaticSelectionError::NotReady);
    }
    let (combo_id, vcursor) = cursor_hut_metadata(source);
    let mut broker = INPUT_BROKER.lock();
    let index = broker
        .cursors
        .iter()
        .position(|route| route.source == source)
        .ok_or(Ui4ProgrammaticSelectionError::NotFound)?;
    Ok(broker.select_frame(index, Some(WindowTarget { owner, window }), combo_id, vcursor))
}

/// Transfer the launching keyboard's cursor selection without moving it.
pub(crate) fn reselect_window_for_keyboard(
    event: &crate::r::keyboard::TrueosKeyboardOutputEvent,
    from: CursorFrameKey,
    to: CursorFrameKey,
) {
    let (combo_id, _) = keyboard_hut_metadata(event);
    let mut broker = INPUT_BROKER.lock();
    let Some(index) = broker.keyboard_route_index(event, combo_id, true) else {
        return;
    };
    let source = broker.cursors[index].source;
    if super::selected_frame_for_source(source) != Some(from)
        || !super::spirit_access::keyboard_target_allowed(event, to)
        || !super::window_broker::window_snapshot(to.owner, to.window)
            .is_some_and(|window| window.state == WindowState::Ready && window.placement.visible)
    {
        return;
    }
    let (_, vcursor) = cursor_hut_metadata(source);
    broker.select_frame(index, Some(WindowTarget::from(to)), combo_id, vcursor);
}

/// Programmatically focus a ready frame while retaining a known cursor
/// position. Context-menu actions use their captured anchor so opening a
/// service frame never teleports the software cursor to the frame origin.
pub(crate) fn select_window_for_cursor_at(
    source: Ui4CursorSource,
    owner: WindowOwner,
    window: WindowId,
    x: u32,
    y: u32,
) -> Result<bool, Ui4ProgrammaticSelectionError> {
    if visual_only_cursor(source)
        || super::codex_handoff::parked(owner, window)
        || !super::spirit_access::cursor_target_allowed(source, CursorFrameKey::new(owner, window)) {
        return Err(Ui4ProgrammaticSelectionError::NotReady);
    }
    let snapshot = super::window_broker::window_snapshot(owner, window)
        .ok_or(Ui4ProgrammaticSelectionError::NotFound)?;
    if snapshot.state != WindowState::Ready || !snapshot.placement.visible {
        return Err(Ui4ProgrammaticSelectionError::NotReady);
    }
    let (screen_width, screen_height) =
        crate::ui4::output_dimensions().ok_or(Ui4ProgrammaticSelectionError::OutputUnavailable)?;
    if screen_width == 0 || screen_height == 0 {
        return Err(Ui4ProgrammaticSelectionError::OutputUnavailable);
    }
    let x = x.min(screen_width - 1);
    let y = y.min(screen_height - 1);
    let (combo_id, vcursor) = cursor_hut_metadata(source);
    let mut broker = INPUT_BROKER.lock();
    let index = broker.cursor_index(source, x, y);
    broker.cursors[index].x = x;
    broker.cursors[index].y = y;
    broker.cursors[index].visible_after_motion = true;
    Ok(broker.select_frame(index, Some(WindowTarget { owner, window }), combo_id, vcursor))
}

pub(super) fn enqueue_window_resize(
    owner: WindowOwner,
    window: WindowId,
    resize_epoch: u64,
    old_width: u32,
    old_height: u32,
    width: u32,
    height: u32,
) {
    enqueue_owner_event(
        owner,
        Ui4InputEvent::Resize(Ui4ResizeEvent {
            window,
            resize_epoch,
            old_width,
            old_height,
            width,
            height,
        }),
    );
}

#[allow(clippy::too_many_arguments)]
fn enqueue_pan_event(
    target: WindowSnapshot,
    source: Ui4CursorSource,
    phase: Ui4PanPhase,
    x: u32,
    y: u32,
    local_x: i32,
    local_y: i32,
    dx: i32,
    dy: i32,
    combo_id: u32,
    vcursor: bool,
) {
    enqueue_owner_event(
        target.owner,
        Ui4InputEvent::Pan(Ui4PanEvent {
            source,
            window: target.id,
            phase,
            x,
            y,
            local_x,
            local_y,
            dx,
            dy,
            combo_id,
            vcursor,
        }),
    );
}

struct PhysicalOwnerQueue {
    owner: WindowOwner,
    events: Vec<QueuedKeyboardEvent, MAX_OWNER_EVENTS>,
    reset: bool,
}

#[derive(Clone, Copy)]
struct QueuedKeyboardEvent {
    event: Ui4KeyboardEvent,
    stamp: super::spirit_access::InputStamp,
}
static PHYSICAL_OWNER_QUEUES: Mutex<Vec<PhysicalOwnerQueue, MAX_OWNER_QUEUES>> =
    Mutex::new(Vec::new());

fn enqueue_physical_owner_event(owner: WindowOwner, event: Ui4KeyboardEvent) {
    let Some(stamp) = super::spirit_access::stamp_keyboard(&event.event,
        CursorFrameKey::new(owner, event.window)) else { return; };
    if super::window_broker::collapse_state(owner, event.window) == Some(true) {
        return;
    }
    let mut queues = PHYSICAL_OWNER_QUEUES.lock();
    let index = if let Some(index) = queues.iter().position(|queue| queue.owner == owner) {
        index
    } else {
        if queues
            .push(PhysicalOwnerQueue {
                owner,
                events: Vec::new(),
                reset: false,
            })
            .is_err()
        {
            return;
        }
        queues.len() - 1
    };
    let queue = &mut queues[index];
    if queue.events.is_full() {
        queue.events.clear();
        queue.reset = true;
    }
    let _ = queue.events.push(QueuedKeyboardEvent { event, stamp });
}

pub(super) fn take_physical_owner_events(
    owner: WindowOwner,
) -> (bool, Vec<Ui4KeyboardEvent, MAX_OWNER_EVENTS>) {
    let mut queues = PHYSICAL_OWNER_QUEUES.lock();
    let Some(queue) = queues.iter_mut().find(|queue| queue.owner == owner) else {
        return (false, Vec::new());
    };
    let reset = core::mem::take(&mut queue.reset);
    let events = core::mem::take(&mut queue.events);
    let mut out = Vec::new();
    for queued in events {
        let frame = CursorFrameKey::new(owner, queued.event.window);
        if super::spirit_access::stamp_valid(queued.stamp, frame)
            && super::spirit_access::keyboard_target_allowed(&queued.event.event, frame) {
            let _ = out.push(queued.event);
        }
    }
    (reset, out)
}

fn owner_event_stamp(owner: WindowOwner, event: &Ui4InputEvent) -> Option<super::spirit_access::InputStamp> {
    match event {
        Ui4InputEvent::Pointer(event) => super::spirit_access::stamp_cursor(event.source, CursorFrameKey::new(owner, event.window)),
        Ui4InputEvent::Button(event) => super::spirit_access::stamp_cursor(event.source, CursorFrameKey::new(owner, event.window)),
        Ui4InputEvent::Pan(event) => super::spirit_access::stamp_cursor(event.source, CursorFrameKey::new(owner, event.window)),
        Ui4InputEvent::Keyboard(event) => super::spirit_access::stamp_keyboard(&event.event, CursorFrameKey::new(owner, event.window)),
        Ui4InputEvent::Resize(_) => None,
    }
}

fn queued_owner_event_allowed(owner: WindowOwner, queued: &QueuedOwnerEvent) -> bool {
    let window = match &queued.event {
        Ui4InputEvent::Pointer(event) => event.window,
        Ui4InputEvent::Button(event) => event.window,
        Ui4InputEvent::Pan(event) => event.window,
        Ui4InputEvent::Keyboard(event) => event.window,
        Ui4InputEvent::Resize(_) => return false,
    };
    super::spirit_access::stamp_valid(queued.stamp, CursorFrameKey::new(owner, window))
        && owner_event_allowed(owner, &queued.event)
}

fn owner_event_allowed(owner: WindowOwner, event: &Ui4InputEvent) -> bool {
    match event {
        Ui4InputEvent::Pointer(event) => super::spirit_access::cursor_target_allowed(event.source, CursorFrameKey::new(owner, event.window)),
        Ui4InputEvent::Button(event) => super::spirit_access::cursor_target_allowed(event.source, CursorFrameKey::new(owner, event.window)),
        Ui4InputEvent::Pan(event) => super::spirit_access::cursor_target_allowed(event.source, CursorFrameKey::new(owner, event.window)),
        Ui4InputEvent::Keyboard(event) => super::spirit_access::keyboard_target_allowed(&event.event, CursorFrameKey::new(owner, event.window)),
        Ui4InputEvent::Resize(_) => true,
    }
}

fn enqueue_owner_event(owner: WindowOwner, event: Ui4InputEvent) {
    if let Ui4InputEvent::Resize(incoming) = event {
        enqueue_owner_resize(owner, incoming);
        return;
    }
    let Some(stamp) = owner_event_stamp(owner, &event) else { return; };
    if let Ui4InputEvent::Keyboard(key) = event
        && super::window_broker::collapse_state(owner, key.window) == Some(true)
    {
        return;
    }
    let mut queues = OWNER_QUEUES.lock();
    let queue_index = if let Some(index) = queues.iter().position(|queue| queue.owner == owner) {
        index
    } else if queues
        .push(OwnerQueue {
            owner,
            events: Vec::new(),
        })
        .is_ok()
    {
        queues.len() - 1
    } else {
        note_owner_queue_drop(owner, event, "owner-capacity");
        return;
    };
    let queue = &mut queues[queue_index].events;
    if let Some(queued) = queue.last_mut() {
        if queued.stamp == stamp && coalesce_owner_state_sample(&mut queued.event, event) {
            return;
        }
    }
    let queued = QueuedOwnerEvent { event, stamp };
    if queue.push(queued).is_ok() {
        return;
    }

    // UI4 keyboard events are ordered transitions. Never silently evict an
    // earlier transition to admit a newer event. Under pressure, discard one
    // replaceable pointer/pan sample first; consumers still receive the newest
    // absolute coordinates and accumulated deltas.  Wheel samples belong to
    // this class when no button changed: consumers such as Shell2's scalable
    // text frontend need the complete signed wheel distance, not every raw
    // HID report as a separately queued event.
    if !owner_event_is_state_sample(&event)
        && let Some(index) = queue.iter().position(|queued| owner_event_is_state_sample(&queued.event))
    {
        let evicted = queue.remove(index);
        note_owner_queue_drop(owner, evicted.event, "evict-state-for-transition");
        if queue.push(queued).is_ok() {
            return;
        }
    }
    note_owner_queue_drop(owner, event, "queue-full-reject-newest");
}

fn enqueue_owner_resize(owner: WindowOwner, incoming: Ui4ResizeEvent) {
    let mut resize_events = OWNER_RESIZE_STATES.lock();
    if let Some(index) = resize_events
        .iter()
        .position(|current| current.owner == owner && current.window == incoming.window)
    {
        let latest_epoch = resize_events[index].latest_epoch;
        // Geometry mutations release the window-broker lock before entering
        // this queue. Preserve broker order even if two callers enqueue in
        // the opposite scheduler order after those serialized mutations. The
        // watermark survives delivery, so a delayed older caller cannot enter
        // an empty pending slot after the final event was already consumed.
        if resize_epoch_is_newer(incoming.resize_epoch, latest_epoch) {
            resize_events[index].latest_epoch = incoming.resize_epoch;
            resize_events[index].pending = Some(incoming);
        } else if incoming.resize_epoch == latest_epoch && resize_events[index].pending.is_some() {
            resize_events[index].pending = Some(incoming);
        }
        return;
    }
    if resize_events
        .push(OwnerResizeState {
            owner,
            window: incoming.window,
            latest_epoch: incoming.resize_epoch,
            pending: Some(incoming),
        })
        .is_err()
    {
        // Capacity equals the complete live broker registry. Generation churn
        // can leave closed-window notifications behind, so prove staleness and
        // purge those entries rather than ever evicting a live final target.
        let mut index = 0;
        while index < resize_events.len() {
            let queued = resize_events[index];
            let live = super::window_broker::window_snapshot(queued.owner, queued.window)
                .is_some_and(|snapshot| {
                    matches!(snapshot.state, WindowState::Pending | WindowState::Ready)
                });
            if !live {
                resize_events.remove(index);
            } else {
                index += 1;
            }
        }
        if resize_events
            .push(OwnerResizeState {
                owner,
                window: incoming.window,
                latest_epoch: incoming.resize_epoch,
                pending: Some(incoming),
            })
            .is_err()
        {
            note_owner_queue_drop(
                owner,
                Ui4InputEvent::Resize(incoming),
                "resize-capacity-live-invariant",
            );
        }
    }
}

const fn resize_epoch_is_newer(candidate: u64, current: u64) -> bool {
    candidate != current && candidate.wrapping_sub(current) < (1_u64 << 63)
}

fn owner_event_is_state_sample(event: &Ui4InputEvent) -> bool {
    match event {
        Ui4InputEvent::Pointer(pointer) => {
            pointer.buttons_pressed == 0 && pointer.buttons_released == 0
        }
        Ui4InputEvent::Pan(pan) => pan.phase == Ui4PanPhase::Update,
        _ => false,
    }
}

fn owner_event_kind(event: Ui4InputEvent) -> &'static str {
    match event {
        Ui4InputEvent::Pointer(_) => "pointer",
        Ui4InputEvent::Button(_) => "button",
        Ui4InputEvent::Pan(_) => "pan",
        Ui4InputEvent::Resize(_) => "resize",
        Ui4InputEvent::Keyboard(_) => "keyboard",
        
    }
}

fn coalesce_owner_state_sample(queued: &mut Ui4InputEvent, incoming: Ui4InputEvent) -> bool {
    match (queued, incoming) {
        (Ui4InputEvent::Pointer(previous), Ui4InputEvent::Pointer(mut next))
            if owner_event_is_state_sample(&Ui4InputEvent::Pointer(*previous))
                && owner_event_is_state_sample(&Ui4InputEvent::Pointer(next))
                && previous.source == next.source
                && previous.window == next.window
                && previous.buttons_down == next.buttons_down =>
        {
            next.dx = previous.dx.saturating_add(next.dx);
            next.dy = previous.dy.saturating_add(next.dy);
            // Preserve the total detent distance under input pressure.  This
            // keeps wheel-driven continuous scale deterministic while still
            // bounding an owner queue to its most recent pointer state.
            next.wheel = previous.wheel.saturating_add(next.wheel);
            *previous = next;
            true
        }
        (Ui4InputEvent::Pan(previous), Ui4InputEvent::Pan(mut next))
            if previous.phase == Ui4PanPhase::Update
                && next.phase == Ui4PanPhase::Update
                && previous.source == next.source
                && previous.window == next.window =>
        {
            next.dx = previous.dx.saturating_add(next.dx);
            next.dy = previous.dy.saturating_add(next.dy);
            *previous = next;
            true
        }
        _ => false,
    }
}

fn note_owner_queue_drop(owner: WindowOwner, event: Ui4InputEvent, reason: &'static str) {
    let drops = OWNER_QUEUE_DROPS.fetch_add(1, Ordering::Relaxed) + 1;
    if drops <= 8 || drops.is_power_of_two() {
        let keyboard_exact_once_violation = matches!(event, Ui4InputEvent::Keyboard(_));
        crate::log_warn!(target: "ui4";
            "ui4/input: owner-queue loss count={} owner={:?} event={} reason={} keyboard_exact_once_violation={}\n",
            drops,
            owner,
            owner_event_kind(event),
            reason,
            keyboard_exact_once_violation,
        );
    }
}

fn normalized_to_pixel(value: f64, extent: u32) -> u32 {
    if extent == 0 {
        return 0;
    }
    let last_pixel = extent - 1;
    (value.clamp(0.0, 1.0) * f64::from(last_pixel)) as u32
}

/// Station-owned visuals originate at integer pixels before HID normalization.
/// Recover those pixels exactly: truncation can turn `8 / 1919 * 1919` into 7
/// and consume the glyph's promised screen-edge clearance.
fn normalized_visual_cursor_pixel(value: f64, extent: u32) -> u32 {
    if extent == 0 {
        return 0;
    }
    (value.clamp(0.0, 1.0) * f64::from(extent - 1) + 0.5) as u32
}

fn signed_delta(next: u32, previous: u32) -> i32 {
    i64::from(next)
        .saturating_sub(i64::from(previous))
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn signed_local(pixel: u32, origin: i32) -> i32 {
    i64::from(pixel)
        .saturating_sub(i64::from(origin))
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Preserve a physical mouse's relative HID report while UI4 presents and
/// routes its cursor at the selected frame's center. Reconstructing motion
/// from the pinned coordinates would otherwise produce zero after the first
/// snapped event. Absolute pointer kinds continue to use coordinate deltas.
fn pointer_motion_delta(
    center_snapped: bool,
    relative_report: bool,
    relative_dx_bits: u16,
    relative_dy_bits: u16,
    x: u32,
    y: u32,
    previous_x: u32,
    previous_y: u32,
) -> (i32, i32) {
    if center_snapped && relative_report {
        return (i32::from(relative_dx_bits as i16), i32::from(relative_dy_bits as i16));
    }
    (signed_delta(x, previous_x), signed_delta(y, previous_y))
}

#[cfg(test)]
mod pointer_motion_delta_tests {
    use super::pointer_motion_delta;

    #[test]
    fn snapped_mouse_uses_relative_report_while_coordinates_stay_centered() {
        assert_eq!(
            pointer_motion_delta(true, true, 12, (-7i16) as u16, 960, 540, 960, 540),
            (12, -7),
        );
    }

    #[test]
    fn ordinary_pointer_uses_absolute_coordinate_delta() {
        assert_eq!(pointer_motion_delta(false, true, 99, 88, 113, 71, 100, 80), (13, -9),);
    }

    #[test]
    fn snapped_source_without_relative_payload_keeps_absolute_fallback() {
        assert_eq!(pointer_motion_delta(true, false, 0, 0, 210, 190, 200, 200), (10, -10),);
    }
}

/// Resolve only the slot-4 presentation. Raw cursor state, hit testing, and
/// every application-delivered pointer coordinate stay untouched.
fn cursor_visual_presentation(
    route: &CursorRoute,
) -> (u32, u32, super::Ui4CursorIcon, Option<Arc<super::Ui4CursorImage>>, Option<Ui4VisualRect>) {
    if let Some(key) = super::center_snapped_frame_for_source(route.source)
        && let Some(window) = super::window_broker::window_snapshot(key.owner, key.window)
    {
        let placement = window.presentation_placement;
        let x = (i64::from(placement.x) + i64::from(placement.width) / 2)
            .clamp(0, i64::from(u32::MAX)) as u32;
        let y = (i64::from(placement.y) + i64::from(placement.height) / 2)
            .clamp(0, i64::from(u32::MAX)) as u32;
        let icon = super::cursor_presentation_for_source(route.source)
            .map(|(_, icon, _)| icon)
            .unwrap_or_default();
        return (x, y, icon, super::cursor_image_for_source(route.source), None);
    }
    let Some((key, icon, step)) = super::cursor_presentation_for_source(route.source) else {
        return (route.x, route.y, super::Ui4CursorIcon::Default, None, None);
    };
    let custom_cursor = super::cursor_image_for_source(route.source);
    if icon != super::Ui4CursorIcon::CellOutline {
        return (route.x, route.y, icon, custom_cursor, None);
    }
    let Some(step) = step else {
        return (route.x, route.y, icon, custom_cursor, None);
    };
    let Some(window) = super::window_broker::window_snapshot(key.owner, key.window) else {
        return (route.x, route.y, icon, custom_cursor, None);
    };
    let placement = window.presentation_placement;
    if !placement_contains(placement, window.arc, route.x, route.y) {
        return (route.x, route.y, icon, custom_cursor, None);
    }
    let (Ok(local_x), Ok(local_y)) = (
        u32::try_from(signed_local(route.x, placement.x)),
        u32::try_from(signed_local(route.y, placement.y)),
    ) else {
        return (route.x, route.y, icon, custom_cursor, None);
    };
    let Some((left, top, width, height)) = step.cell_bounds_local(local_x, local_y) else {
        return (route.x, route.y, icon, custom_cursor, None);
    };
    let Some(cell) = stepped_cell_rect(placement, left, top, width, height) else {
        return (route.x, route.y, icon, custom_cursor, None);
    };
    (cell.x, cell.y, icon, custom_cursor, Some(cell))
}

fn stepped_cell_rect(
    placement: WindowPlacement,
    local_x: u32,
    local_y: u32,
    width: u32,
    height: u32,
) -> Option<Ui4VisualRect> {
    let left = i64::from(placement.x).saturating_add(i64::from(local_x));
    let top = i64::from(placement.y).saturating_add(i64::from(local_y));
    let right = left.saturating_add(i64::from(width));
    let bottom = top.saturating_add(i64::from(height));
    let max = i64::from(u32::MAX);
    let clipped_left = left.clamp(0, max);
    let clipped_top = top.clamp(0, max);
    let clipped_right = right.clamp(0, max);
    let clipped_bottom = bottom.clamp(0, max);
    (clipped_right > clipped_left && clipped_bottom > clipped_top).then_some(Ui4VisualRect {
        x: clipped_left as u32,
        y: clipped_top as u32,
        width: clipped_right.saturating_sub(clipped_left) as u32,
        height: clipped_bottom.saturating_sub(clipped_top) as u32,
    })
}

/// Motion and primary input are permitted; other clicks and scrolling discard the latch.
fn resize_latch_cancelled(armed_ms: u64, now_ms: u64, pressed: u32, wheel: i16) -> bool {
    now_ms.saturating_sub(armed_ms) >= 10_000 || pressed & !PRIMARY_BUTTON_MASK != 0 || wheel != 0
}

fn selection_rect_between(anchor: (u32, u32), point: (u32, u32)) -> Ui4VisualRect {
    Ui4VisualRect {
        x: anchor.0.min(point.0),
        y: anchor.1.min(point.1),
        width: anchor.0.abs_diff(point.0).saturating_add(1),
        height: anchor.1.abs_diff(point.1).saturating_add(1),
    }
}

pub(crate) fn context_menu_rect(
    anchor: (u32, u32),
    screen_width: u32,
    screen_height: u32,
) -> Ui4VisualRect {
    let menu_rows = DESKTOP_CONTEXT_MENU_ENTRY_COUNT.max(1);
    let menu_height = CONTEXT_MENU_BORDER_PX
        .saturating_mul(2)
        .saturating_add(DESKTOP_CONTEXT_MENU_VERTICAL_INSET_PX.saturating_mul(2))
        .saturating_add(CONTEXT_MENU_ROW_HEIGHT_PX.saturating_mul(menu_rows))
        .min(screen_height);
    Ui4VisualRect {
        x: anchor
            .0
            .saturating_add(CONTEXT_MENU_OFFSET_PX)
            .min(screen_width.saturating_sub(CONTEXT_MENU_WIDTH_PX)),
        y: anchor
            .1
            .saturating_add(CONTEXT_MENU_OFFSET_PX)
            .min(screen_height.saturating_sub(menu_height)),
        width: CONTEXT_MENU_WIDTH_PX.min(screen_width),
        height: menu_height,
    }
}

fn desktop_context_menu_action_at(
    menu: Ui4VisualRect,
    x: u32,
    y: u32,
) -> Option<DesktopContextMenuAction> {
    if !visual_rect_contains(menu, x, y) {
        return None;
    }
    let row = y
        .saturating_sub(menu.y)
        .saturating_sub(DESKTOP_CONTEXT_MENU_VERTICAL_INSET_PX)
        / CONTEXT_MENU_ROW_HEIGHT_PX;
    DESKTOP_CONTEXT_MENU_ENTRIES
        .get(row as usize)
        .map(|(action, _)| *action)
}

fn visual_rect_contains(rect: Ui4VisualRect, x: u32, y: u32) -> bool {
    x >= rect.x
        && y >= rect.y
        && x < rect.x.saturating_add(rect.width)
        && y < rect.y.saturating_add(rect.height)
}

fn point_travel_reached(origin: (u32, u32), point: (u32, u32), threshold: u32) -> bool {
    let dx = u64::from(origin.0.abs_diff(point.0));
    let dy = u64::from(origin.1.abs_diff(point.1));
    let threshold = u64::from(threshold);
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
        >= threshold.saturating_mul(threshold)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct DockZoneMetrics {
    corner_width: u32,
    corner_height: u32,
    side_depth: u32,
    side_span: u32,
    top_span: u32,
    top_depth: u32,
}

/// Resolve physically stable edge targets from EDID. The proportional fallback
/// follows the supplied Full-HD layout when monitor size is unavailable.
fn dock_zone_metrics(
    screen_width: u32,
    screen_height: u32,
    physical_reference: Option<(u32, u32)>,
) -> DockZoneMetrics {
    let (corner_width, corner_height, side_depth, side_span, top_span, top_depth) =
        if let Some((reference_width, reference_height)) = physical_reference {
            (
                scale_reference(reference_width, DOCK_CORNER_MM, DOCK_REFERENCE_WIDTH_MM),
                scale_reference(reference_height, DOCK_CORNER_MM, DOCK_REFERENCE_HEIGHT_MM),
                scale_reference(reference_width, DOCK_EDGE_DEPTH_MM, DOCK_REFERENCE_WIDTH_MM),
                scale_reference(reference_height, 84, DOCK_REFERENCE_HEIGHT_MM),
                scale_reference(reference_width, 168, DOCK_REFERENCE_WIDTH_MM),
                scale_reference(reference_height, DOCK_EDGE_DEPTH_MM, DOCK_REFERENCE_HEIGHT_MM),
            )
        } else {
            (
                screen_width / 20,
                screen_height / 11,
                screen_width / 40,
                screen_height * 7 / 24,
                screen_width * 7 / 20,
                screen_height / 24,
            )
        };
    DockZoneMetrics {
        corner_width: clamp_zone_metric(corner_width, screen_width / 4, screen_width),
        corner_height: clamp_zone_metric(corner_height, screen_height / 4, screen_height),
        side_depth: clamp_zone_metric(side_depth, screen_width / 4, screen_width),
        side_span: clamp_zone_metric(side_span, screen_height / 2, screen_height),
        top_span: clamp_zone_metric(top_span, screen_width / 2, screen_width),
        top_depth: clamp_zone_metric(top_depth, screen_height / 4, screen_height),
    }
}

fn scale_reference(pixels: u32, millimeters: u32, reference_millimeters: u32) -> u32 {
    ((u64::from(pixels)
        .saturating_mul(u64::from(millimeters))
        .saturating_add(u64::from(reference_millimeters / 2)))
        / u64::from(reference_millimeters.max(1)))
    .min(u64::from(u32::MAX)) as u32
}

fn clamp_zone_metric(value: u32, limit: u32, screen_extent: u32) -> u32 {
    if screen_extent == 0 {
        return 0;
    }
    value.max(1).min(limit.max(1)).min(screen_extent)
}

pub(super) fn dock_zones(screen_width: u32, screen_height: u32) -> [Ui4DockZone; 10] {
    let physical_reference =
        crate::intel::physical_extent_pixels(DOCK_REFERENCE_WIDTH_MM, DOCK_REFERENCE_HEIGHT_MM);
    dock_zones_with_reference(screen_width, screen_height, physical_reference)
}

fn dock_zones_with_reference(
    screen_width: u32,
    screen_height: u32,
    physical_reference: Option<(u32, u32)>,
) -> [Ui4DockZone; 10] {
    use super::WindowDockTarget;

    let metrics = dock_zone_metrics(screen_width, screen_height, physical_reference);
    let right_x = screen_width.saturating_sub(metrics.corner_width);
    let bottom_y = screen_height.saturating_sub(metrics.corner_height);
    let side_y = screen_height.saturating_sub(metrics.side_span) / 2;
    let top_x = screen_width.saturating_sub(metrics.top_span) / 2;
    // Separate the bottom actions even when a monitor reports an unusually
    // large physical pixel density. Their centers stay at one and two thirds.
    let bottom_span = (metrics.top_span / 2).min(screen_width / 3);
    let collapse_x = (screen_width / 3).saturating_sub(bottom_span / 2);
    let resize_x = ((u64::from(screen_width) * 2 / 3) as u32)
        .saturating_sub(bottom_span / 2);
    let close_height = metrics.top_depth.min(screen_width);
    let close_width = (close_height * 2).min(screen_width);
    let close_x = screen_width.saturating_sub(close_width) / 2;
    let radius_x = (metrics.corner_width / 4).max(1);
    let radius_y = (metrics.corner_height / 4).max(1);
    [
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::TopLeft,
            rect: Ui4VisualRect {
                x: 0,
                y: 0,
                width: metrics.corner_width,
                height: metrics.corner_height,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::TopRight,
            rect: Ui4VisualRect {
                x: right_x,
                y: 0,
                width: metrics.corner_width,
                height: metrics.corner_height,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::BottomLeft,
            rect: Ui4VisualRect {
                x: 0,
                y: bottom_y,
                width: metrics.corner_width,
                height: metrics.corner_height,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::BottomRight,
            rect: Ui4VisualRect {
                x: right_x,
                y: bottom_y,
                width: metrics.corner_width,
                height: metrics.corner_height,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::LeftHalf,
            rect: Ui4VisualRect {
                x: 0,
                y: side_y,
                width: metrics.side_depth,
                height: metrics.side_span,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::RightHalf,
            rect: Ui4VisualRect {
                x: screen_width.saturating_sub(metrics.side_depth),
                y: side_y,
                width: metrics.side_depth,
                height: metrics.side_span,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::Maximize,
            rect: Ui4VisualRect {
                x: top_x,
                y: 0,
                width: metrics.top_span,
                height: metrics.top_depth,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::Collapse,
            rect: Ui4VisualRect {
                x: collapse_x,
                y: screen_height.saturating_sub(metrics.top_depth),
                width: bottom_span,
                height: metrics.top_depth,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::GenericResize,
            rect: Ui4VisualRect {
                x: resize_x,
                y: screen_height.saturating_sub(metrics.top_depth),
                width: bottom_span,
                height: metrics.top_depth,
            },
        },
        Ui4DockZone {
            radius_x,
            radius_y,
            target: WindowDockTarget::Close,
            rect: Ui4VisualRect {
                x: close_x,
                y: screen_height.saturating_sub(close_height),
                width: close_width,
                height: close_height,
            },
        },
    ]
}

fn dock_target_at(
    x: u32, y: u32, screen_width: u32, screen_height: u32,
    spirit_circle: Option<Ui4SpiritDockCircle>,
) -> Option<super::WindowDockTarget> {
    if spirit_circle.is_some_and(|circle| spirit_circle_contains(circle, x, y)) {
        return Some(super::WindowDockTarget::SpiritAccess);
    }
    dock_target_at_in_zones(x, y, &dock_zones(screen_width, screen_height))
}

fn dock_target_at_in_zones(
    x: u32,
    y: u32,
    zones: &[Ui4DockZone],
) -> Option<super::WindowDockTarget> {
    zones
        .iter()
        .find(|zone| dock_zone_contains(**zone, x, y))
        .map(|zone| zone.target)
}

pub(super) fn dock_zone_contains(zone: Ui4DockZone, x: u32, y: u32) -> bool {
    if !visual_rect_contains(zone.rect, x, y) {
        return false;
    }
    dock_zone_local_contains(
        zone.target,
        zone.radius_x,
        zone.radius_y,
        zone.rect.width,
        zone.rect.height,
        x.saturating_sub(zone.rect.x),
        y.saturating_sub(zone.rect.y),
    )
}

/// Return the exact horizontal coverage of one row of a dock field. Slot 4
/// builds its translucent mask from the same predicate used by hit-testing so
/// the visible curved field and the active pixels cannot drift apart.
pub(super) fn dock_zone_row_span(zone: Ui4DockZone, row: u32) -> Option<Ui4VisualRect> {
    if row >= zone.rect.height {
        return None;
    }

    use super::WindowDockTarget;

    let contains = |column| {
        dock_zone_local_contains(zone.target, zone.radius_x, zone.radius_y, zone.rect.width, zone.rect.height, column, row)
    };
    let (first, last) = match zone.target {
        WindowDockTarget::TopLeft | WindowDockTarget::BottomLeft | WindowDockTarget::LeftHalf => {
            let last = last_true_prefix(zone.rect.width, contains)?;
            (0, last)
        }
        WindowDockTarget::TopRight
        | WindowDockTarget::BottomRight
        | WindowDockTarget::RightHalf => {
            let first = first_true_suffix(zone.rect.width, contains)?;
            (first, zone.rect.width.saturating_sub(1))
        }
        WindowDockTarget::Maximize | WindowDockTarget::Collapse | WindowDockTarget::GenericResize | WindowDockTarget::SpiritAccess | WindowDockTarget::Close => {
            let left_half = zone.rect.width / 2 + zone.rect.width % 2;
            let first = first_true_suffix(left_half, contains)?;
            (first, zone.rect.width.saturating_sub(1).saturating_sub(first))
        }
    };
    Some(Ui4VisualRect {
        x: zone.rect.x.saturating_add(first),
        y: zone.rect.y.saturating_add(row),
        width: last.saturating_sub(first).saturating_add(1),
        height: 1,
    })
}

/// Column equivalent of [`dock_zone_row_span`]. Tall side fields are emitted
/// column-wise so Slot 4's rectangle count follows the shorter dimension
/// instead of their much longer vertical diameter.
pub(super) fn dock_zone_column_span(zone: Ui4DockZone, column: u32) -> Option<Ui4VisualRect> {
    if column >= zone.rect.width {
        return None;
    }

    use super::WindowDockTarget;

    let contains =
        |row| dock_zone_local_contains(zone.target, zone.radius_x, zone.radius_y, zone.rect.width, zone.rect.height, column, row);
    let (first, last) = match zone.target {
        WindowDockTarget::TopLeft | WindowDockTarget::TopRight | WindowDockTarget::Maximize => {
            let last = last_true_prefix(zone.rect.height, contains)?;
            (0, last)
        }
        WindowDockTarget::BottomLeft
        | WindowDockTarget::BottomRight
        | WindowDockTarget::Collapse
        | WindowDockTarget::GenericResize
        | WindowDockTarget::Close
        | WindowDockTarget::SpiritAccess => {
            let first = first_true_suffix(zone.rect.height, contains)?;
            (first, zone.rect.height.saturating_sub(1))
        }
        WindowDockTarget::LeftHalf | WindowDockTarget::RightHalf => {
            let top_half = zone.rect.height / 2 + zone.rect.height % 2;
            let first = first_true_suffix(top_half, contains)?;
            (first, zone.rect.height.saturating_sub(1).saturating_sub(first))
        }
    };
    Some(Ui4VisualRect {
        x: zone.rect.x.saturating_add(column),
        y: zone.rect.y.saturating_add(first),
        width: 1,
        height: last.saturating_sub(first).saturating_add(1),
    })
}

fn last_true_prefix(extent: u32, mut predicate: impl FnMut(u32) -> bool) -> Option<u32> {
    let mut low = 0;
    let mut high = extent;
    while low < high {
        let middle = low.saturating_add(high.saturating_sub(low) / 2);
        if predicate(middle) {
            low = middle.saturating_add(1);
        } else {
            high = middle;
        }
    }
    low.checked_sub(1)
}

fn first_true_suffix(extent: u32, mut predicate: impl FnMut(u32) -> bool) -> Option<u32> {
    let mut low = 0;
    let mut high = extent;
    while low < high {
        let middle = low.saturating_add(high.saturating_sub(low) / 2);
        if predicate(middle) {
            high = middle;
        } else {
            low = middle.saturating_add(1);
        }
    }
    (low < extent).then_some(low)
}

/// Rounded rectangles extend through the display edge; only inward corners round.
fn dock_zone_local_contains(
    target: super::WindowDockTarget,
    radius_x: u32,
    radius_y: u32,
    width: u32,
    height: u32,
    x: u32,
    y: u32,
) -> bool {
    use super::WindowDockTarget::*;
    if width == 0 || height == 0 || x >= width || y >= height {
        return false;
    }
    let rx = radius_x.min(width / 2).max(1);
    let ry = radius_y.min(height / 2).max(1);
    let round_left = !matches!(target, TopLeft | BottomLeft | LeftHalf);
    let round_right = !matches!(target, TopRight | BottomRight | RightHalf);
    let round_top = !matches!(target, TopLeft | TopRight | Maximize);
    let round_bottom = !matches!(target, BottomLeft | BottomRight | Collapse | GenericResize | Close | SpiritAccess);
    let dx = if round_left && x < rx { rx - x } else if round_right && x >= width - rx {
        x - (width - rx) + 1
    } else { 0 };
    let dy = if round_top && y < ry { ry - y } else if round_bottom && y >= height - ry {
        y - (height - ry) + 1
    } else { 0 };
    dx == 0 || dy == 0 || normalized_ellipse_contains(
        u64::from(dx) * 2 - 1, u64::from(rx) * 2,
        u64::from(dy) * 2 - 1, u64::from(ry) * 2,
    )
}

/// Pixel centers are expressed in doubled coordinates, then compared against
/// the ellipse equation using integer cross-products. This keeps the mask
/// deterministic at every DPI and avoids a floating-point boundary mismatch.
fn normalized_ellipse_contains(nx: u64, dx: u64, ny: u64, dy: u64) -> bool {
    if dx == 0 || dy == 0 {
        return false;
    }

    let nx = u128::from(nx);
    let dx = u128::from(dx);
    let ny = u128::from(ny);
    let dy = u128::from(dy);
    let nx_squared = nx.saturating_mul(nx);
    let dx_squared = dx.saturating_mul(dx);
    let ny_squared = ny.saturating_mul(ny);
    let dy_squared = dy.saturating_mul(dy);
    nx_squared
        .saturating_mul(dy_squared)
        .saturating_add(ny_squared.saturating_mul(dx_squared))
        <= dx_squared.saturating_mul(dy_squared)
}

/// Shared by the Escape key and the Close dock field.
fn default_close_frame(
    owner: super::WindowOwner,
    window: WindowId,
    combo_id: u32,
    trigger: &str,
) {
    match owner {
        super::WindowOwner::Vm(vm_id) => {
            let stop = crate::hv::stop(vm_id);
            crate::log_info!(target: "ui4";
                "ui4/input: {} default-close selected_frame owner=vm{} window={} combo={} action=stop-vmx result={:?}\n",
                trigger, vm_id, window.raw(), combo_id, stop);
        }
        owner => {
            let close = super::close_window(owner, window);
            crate::log_info!(target: "ui4";
                "ui4/input: {} default-close selected_frame owner={:?} window={} combo={} action=close-frame result={:?}\n",
                trigger, owner, window.raw(), combo_id, close);
        }
    }
}

const fn dock_target_label(target: super::WindowDockTarget) -> &'static str {
    match target {
        super::WindowDockTarget::Close => "close",
        super::WindowDockTarget::Collapse => "collapse",
        super::WindowDockTarget::GenericResize => "generic-resize",
        super::WindowDockTarget::SpiritAccess => "spirit-access",
        super::WindowDockTarget::Maximize => "maximize",
        super::WindowDockTarget::LeftHalf => "left-half",
        super::WindowDockTarget::RightHalf => "right-half",
        super::WindowDockTarget::TopLeft => "top-left",
        super::WindowDockTarget::TopRight => "top-right",
        super::WindowDockTarget::BottomLeft => "bottom-left",
        super::WindowDockTarget::BottomRight => "bottom-right",
    }
}

fn translated_frame_placement(
    mut placement: WindowPlacement,
    dx: i32,
    dy: i32,
    screen_width: u32,
    screen_height: u32,
) -> Option<WindowPlacement> {
    let max_x = i64::from(screen_width.saturating_sub(placement.width));
    let max_y = i64::from(screen_height.saturating_sub(placement.height));
    let next_x = i64::from(placement.x)
        .saturating_add(i64::from(dx))
        .clamp(0, max_x) as i32;
    let next_y = i64::from(placement.y)
        .saturating_add(i64::from(dy))
        .clamp(0, max_y) as i32;
    if next_x == placement.x && next_y == placement.y {
        return None;
    }
    placement.x = next_x;
    placement.y = next_y;
    Some(placement)
}

pub(super) fn placement_contains(placement: WindowPlacement, arc: u16, x: u32, y: u32) -> bool {
    if !placement.visible {
        return false;
    }
    let x = i64::from(x);
    let y = i64::from(y);
    let left = i64::from(placement.x);
    let top = i64::from(placement.y);
    let in_bounds = x >= left
        && y >= top
        && x < left.saturating_add(i64::from(placement.width))
        && y < top.saturating_add(i64::from(placement.height));
    in_bounds
        && super::window_arc::contains(
            placement.width,
            placement.height,
            arc,
            (x - left) as u32,
            (y - top) as u32,
        )
}

fn topmost_window_at(x: u32, y: u32) -> Option<WindowSnapshot> {
    topmost_visible_window_at(x, y).filter(|window| window.interaction.hit_testable)
}

fn topmost_visible_window_at(x: u32, y: u32) -> Option<WindowSnapshot> {
    let output = OutputId::from_slot(0)?;
    super::visible_windows_for_output(output)
        .into_iter()
        .filter(|window| window.state == WindowState::Ready)
        .filter(|window| placement_contains(window.presentation_placement, window.arc, x, y))
        // Rank follows physical stacking, including interaction above the
        // optional application carrier despite its lower logical slot number.
        .max_by_key(|window| (window.plane.stack_rank(), window.placement.z, window.id))
}

fn geometry_drag_target(window: &WindowSnapshot) -> bool {
    window.plane.is_application()
        && window.interaction.hit_testable
        && window.interaction.movable
        && !super::codex_handoff::parked(window.owner, window.id)
}

fn window_snapshot_for_target(target: WindowTarget) -> Option<WindowSnapshot> {
    for output_slot in 0..super::OUTPUT_COUNT {
        let Some(output) = OutputId::from_slot(output_slot) else {
            continue;
        };
        if let Some(window) = super::visible_windows_for_output(output)
            .into_iter()
            .find(|window| {
                window.state == WindowState::Ready
                    && window.id == target.window
                    && window.owner == target.owner
            })
        {
            return Some(window);
        }
    }
    None
}

fn visual_only_cursor(source: Ui4CursorSource) -> bool {
    source.hid_kind == crate::r::cursor::HID_KIND_VIRTUAL_CURSOR
        && crate::r::services::mouse_motion_service::cursor_visual_metadata(source.slot_id)
            .is_some_and(|metadata| metadata.visual_only)
}

#[cfg(test)]
mod visual_only_cursor_tests {
    use super::*;

    #[test]
    fn normalized_visual_positions_preserve_every_screen_pixel() {
        for extent in [1_u32, 320, 768, 1080, 1440, 1920, 2560] {
            for pixel in 0..extent {
                let normalized = f64::from(pixel) / f64::from(extent.saturating_sub(1).max(1));
                assert_eq!(normalized_visual_cursor_pixel(normalized, extent), pixel,
                    "station pixel={pixel} extent={extent}");
            }
        }
        assert_eq!(normalized_visual_cursor_pixel(1.0, 0), 0);
        assert_eq!(normalized_visual_cursor_pixel(-1.0, 1920), 0);
        assert_eq!(normalized_visual_cursor_pixel(2.0, 1920), 1919);
    }

    #[test]
    fn portrait_and_landscape_glyph_margins_survive_hid_normalization() {
        for (width, height) in [(1920_u32, 1080_u32), (2560, 1440), (1080, 1920)] {
            for extent in [width, height] {
                for center in [8, extent - 8, extent - 1] {
                    let normalized = f64::from(center) / f64::from(extent - 1);
                    assert_eq!(normalized_visual_cursor_pixel(normalized, extent), center);
                }
            }
        }
    }

    #[test]
    fn visual_only_route_cannot_be_keyboard_fallback_or_select_a_frame() {
        let mut broker = InputBroker::new();
        let source = Ui4CursorSource { controller_id: 0, slot_id: 0x5600_1234,
            ep_target: 0, hid_kind: crate::r::cursor::HID_KIND_VIRTUAL_CURSOR };
        let index = broker.cursor_index(source, 10, 10);
        broker.cursors[index].visual_only = true;
        let keyboard = crate::r::keyboard::TrueosKeyboardOutputEvent::default();
        assert_eq!(broker.keyboard_route_index(&keyboard, 0, false), None);
        assert_eq!(broker.keyboard_route_index(&keyboard, 7, false), None);
        assert!(!broker.select_frame(index, None, 0, true));
    }
}

fn cursor_hut_metadata(source: Ui4CursorSource) -> (u32, bool) {
    let combo_id = crate::usb2::hid::hut::combos_snapshot()
        .into_iter()
        .find(|combo| {
            if source.hid_kind == crate::r::cursor::HID_KIND_TABLET {
                combo.tablet_controller_id == source.controller_id
                    && combo.tablet_slot_id == source.slot_id
                    && combo.tablet_ep_target == source.ep_target
            } else {
                combo.mouse_controller_id == source.controller_id
                    && combo.mouse_slot_id == source.slot_id
                    && combo.mouse_ep_target == source.ep_target
            }
        })
        .map(|combo| combo.combo_id)
        .unwrap_or(0);
    if source.hid_kind == crate::r::cursor::HID_KIND_TABLET {
        if let Some(tablet) = crate::usb2::hid::hut::tablets_snapshot()
            .into_iter()
            .find(|tablet| {
                tablet.controller_id == source.controller_id
                    && tablet.slot_id == source.slot_id
                    && tablet.ep_target == source.ep_target
            })
        {
            return (
                if combo_id != 0 {
                    combo_id
                } else {
                    tablet.combo_id
                },
                tablet.virtual_device,
            );
        }
    } else if let Some(mouse) = crate::usb2::hid::hut::mice_snapshot()
        .into_iter()
        .find(|mouse| {
            mouse.controller_id == source.controller_id
                && mouse.slot_id == source.slot_id
                && mouse.ep_target == source.ep_target
        })
    {
        return (
            if combo_id != 0 {
                combo_id
            } else {
                mouse.combo_id
            },
            mouse.virtual_device || source.hid_kind == crate::r::cursor::HID_KIND_VIRTUAL_CURSOR,
        );
    }
    (combo_id, source.hid_kind == crate::r::cursor::HID_KIND_VIRTUAL_CURSOR)
}

fn keyboard_hut_metadata(event: &crate::r::keyboard::TrueosKeyboardOutputEvent) -> (u32, bool) {
    let combo_id = crate::usb2::hid::hut::combos_snapshot()
        .into_iter()
        .find(|combo| {
            combo.keyboard_controller_id == event.controller_id
                && combo.keyboard_slot_id == event.slot_id
                && combo.keyboard_ep_target == event.ep_target
        })
        .map(|combo| combo.combo_id)
        .unwrap_or(0);
    crate::usb2::hid::hut::keyboards_snapshot()
        .into_iter()
        .find(|keyboard| {
            keyboard.controller_id == event.controller_id
                && keyboard.slot_id == event.slot_id
                && keyboard.ep_target == event.ep_target
        })
        .map(|keyboard| {
            (
                if combo_id != 0 {
                    combo_id
                } else {
                    keyboard.combo_id
                },
                keyboard.virtual_device,
            )
        })
        .unwrap_or((combo_id, event.controller_id == 0))
}

#[cfg(test)]
mod tests {
    use super::{
        DesktopContextMenuAction, Ui4CursorSource, Ui4InputEvent, Ui4PointerEvent, WindowId,
        coalesce_owner_state_sample, desktop_context_menu_action_at, dock_target_at_in_zones,
        Ui4SpiritDockCircle, spirit_circle_contains, spirit_circle_row_span,
        dock_zone_column_span, dock_zone_contains, dock_zone_metrics, dock_zone_row_span,
        dock_zones_with_reference, owner_event_is_state_sample, resize_epoch_is_newer,
    };
    use crate::ui4::WindowDockTarget;

    fn pointer(wheel: i16) -> Ui4InputEvent {
        Ui4InputEvent::Pointer(Ui4PointerEvent {
            source: Ui4CursorSource {
                controller_id: 1,
                slot_id: 2,
                ep_target: 3,
                hid_kind: 4,
            },
            window: WindowId::from_raw(7).expect("non-zero test window"),
            x: 40,
            y: 50,
            local_x: 4,
            local_y: 5,
            dx: 2,
            dy: -3,
            wheel,
            buttons_down: 0,
            buttons_pressed: 0,
            buttons_released: 0,
            combo_id: 0,
            vcursor: false,
        })
    }

    #[test]
    fn wheel_samples_are_coalesced_without_losing_signed_distance() {
        let mut queued = pointer(3);
        assert!(owner_event_is_state_sample(&queued));
        assert!(coalesce_owner_state_sample(&mut queued, pointer(-1)));
        let Ui4InputEvent::Pointer(event) = queued else {
            panic!("pointer was replaced with another event kind");
        };
        assert_eq!(event.wheel, 2);
        assert_eq!((event.dx, event.dy), (4, -6));
    }

    #[test]
    fn wheel_accumulation_saturates_at_the_abi_limit() {
        let mut queued = pointer(i16::MAX);
        assert!(coalesce_owner_state_sample(&mut queued, pointer(1)));
        let Ui4InputEvent::Pointer(event) = queued else {
            panic!("pointer was replaced with another event kind");
        };
        assert_eq!(event.wheel, i16::MAX);
    }

    #[test]
    fn desktop_context_menu_exposes_both_link_tools_above_appdb() {
        assert_eq!(
            &super::DESKTOP_CONTEXT_MENU_ENTRIES[3..],
            &[
                (DesktopContextMenuAction::HidLink, "HID LINK"),
                (DesktopContextMenuAction::AudioLink, "AUDIO LINK"),
                (DesktopContextMenuAction::AppDb, "APPDB"),
            ],
        );
        let menu = super::Ui4VisualRect {
            x: 0,
            y: 0,
            width: 256,
            height: 256,
        };
        let y = super::DESKTOP_CONTEXT_MENU_VERTICAL_INSET_PX
            + super::CONTEXT_MENU_ROW_HEIGHT_PX * 3
            + 1;
        assert_eq!(
            desktop_context_menu_action_at(menu, 12, y),
            Some(DesktopContextMenuAction::HidLink)
        );
        assert_eq!(
            desktop_context_menu_action_at(menu, 12, y + super::CONTEXT_MENU_ROW_HEIGHT_PX),
            Some(DesktopContextMenuAction::AudioLink)
        );
        assert_eq!(
            desktop_context_menu_action_at(menu, 12, y + super::CONTEXT_MENU_ROW_HEIGHT_PX * 2),
            Some(DesktopContextMenuAction::AppDb)
        );
        assert_eq!(
            desktop_context_menu_action_at(menu, 12, y + super::CONTEXT_MENU_ROW_HEIGHT_PX * 3),
            None
        );
    }

    #[test]
    fn resize_epoch_order_survives_delivery_and_wrap() {
        assert!(resize_epoch_is_newer(3, 2));
        assert!(!resize_epoch_is_newer(2, 3));
        assert!(!resize_epoch_is_newer(3, 3));
        assert!(resize_epoch_is_newer(1, u64::MAX));
        assert!(!resize_epoch_is_newer(u64::MAX, 1));
    }

    #[test]
    fn dock_spirit_circle_has_a_150_pixel_radius() {
        let circle = Ui4SpiritDockCircle { center_x: 500, center_y: 400, radius: 150 };
        for (x, y) in [(500, 400), (350, 400), (650, 400), (500, 250), (500, 550), (590, 520)] {
            assert!(spirit_circle_contains(circle, x, y));
        }
        for (x, y) in [(349, 400), (651, 400), (500, 249), (500, 551), (650, 550)] {
            assert!(!spirit_circle_contains(circle, x, y));
        }
    }

    #[test]
    fn dock_spirit_circle_paint_matches_hitbox_at_screen_edges() {
        for (center_x, center_y) in [(-100, -40), (0, 0), (320, 240), (639, 479), (900, 700)] {
            let circle = Ui4SpiritDockCircle { center_x, center_y, radius: 150 };
            for y in 0..480 {
                let span = spirit_circle_row_span(circle, y, 640);
                for x in 0..640 {
                    let painted = span.is_some_and(|span| x >= span.x && x < span.x + span.width);
                    assert_eq!(painted, spirit_circle_contains(circle, x, y), "center={center_x},{center_y} pixel={x},{y}");
                }
            }
            assert!(spirit_circle_row_span(circle, 0, 0).is_none());
        }
    }

    #[test]
    fn dock_fields_follow_physical_monitor_scale() {
        let zones = dock_zones_with_reference(1_920, 1_080, Some((256, 160)));
        let dense = dock_zones_with_reference(3_840, 2_160, Some((512, 320)));
        for (normal, dense) in zones.iter().zip(dense) {
            assert_eq!(dense.rect.width, normal.rect.width * 2);
            assert_eq!(dense.rect.height, normal.rect.height * 2);
            assert_eq!(dense.radius_x, normal.radius_x * 2);
            assert_eq!(dense.radius_y, normal.radius_y * 2);
        }

        assert_eq!(
            (zones[0].rect.width, zones[0].rect.height),
            (96, 96),
            "24 mm corners at four pixels per millimetre"
        );
        assert_eq!(
            (zones[4].rect.x, zones[4].rect.y, zones[4].rect.width, zones[4].rect.height,),
            (0, 372, 48, 336)
        );
        assert_eq!(
            (zones[6].rect.x, zones[6].rect.y, zones[6].rect.width, zones[6].rect.height,),
            (624, 0, 672, 48)
        );
        assert_eq!(
            (zones[7].rect.x, zones[7].rect.y, zones[7].rect.width, zones[7].rect.height,),
            (472, 1_032, 336, 48)
        );
        assert_eq!(
            (zones[8].rect.x, zones[8].rect.y, zones[8].rect.width, zones[8].rect.height,),
            (1_112, 1_032, 336, 48)
        );
    }

    #[test]
    fn dock_hitboxes_map_corners_sides_and_top_center_without_whole_edge_latches() {
        let zones = dock_zones_with_reference(1_920, 1_080, Some((256, 160)));
        assert_eq!(dock_target_at_in_zones(0, 0, &zones), Some(WindowDockTarget::TopLeft));
        assert_eq!(
            dock_target_at_in_zones(1_919, 1_079, &zones),
            Some(WindowDockTarget::BottomRight)
        );
        assert_eq!(dock_target_at_in_zones(0, 540, &zones), Some(WindowDockTarget::LeftHalf));
        assert_eq!(dock_target_at_in_zones(1_919, 540, &zones), Some(WindowDockTarget::RightHalf));
        assert_eq!(dock_target_at_in_zones(960, 0, &zones), Some(WindowDockTarget::Maximize));
        assert_eq!(dock_target_at_in_zones(500, 0, &zones), None);
        assert_eq!(dock_target_at_in_zones(960, 200, &zones), None);
        assert_eq!(dock_target_at_in_zones(95, 95, &zones), None);
        assert_eq!(dock_target_at_in_zones(47, 372, &zones), None);
        assert_eq!(dock_target_at_in_zones(624, 47, &zones), None);
    }

    #[test]
    fn bottom_dock_actions_have_separate_third_centers_and_a_gap() {
        for reference in [None, Some((256, 160))] {
            let zones = dock_zones_with_reference(1_920, 1_080, reference);
            assert_eq!(dock_target_at_in_zones(640, 1_079, &zones), Some(WindowDockTarget::Collapse));
            assert_eq!(
                dock_target_at_in_zones(1_280, 1_079, &zones),
                Some(WindowDockTarget::GenericResize)
            );
            assert_eq!(dock_target_at_in_zones(960, 1_079, &zones), Some(WindowDockTarget::Close));
            assert_eq!(dock_target_at_in_zones(900, 1_079, &zones), None);
            assert_eq!(zones[7].rect.width, zones[8].rect.width);
            assert_eq!(zones[7].rect.height, zones[8].rect.height);
        }
    }

    #[test]
    fn bottom_dock_actions_stay_bounded_and_separate_on_small_dense_outputs() {
        for width in [0, 1, 2, 3, 7, 32, 63, 320, 1_920] {
            for height in [0, 1, 7, 180] {
                let zones = dock_zones_with_reference(width, height, Some((8_000, 5_000)));
                let collapse = zones[7].rect;
                let resize = zones[8].rect;
                for rect in [collapse, resize] {
                    assert!(rect.x.saturating_add(rect.width) <= width);
                    assert!(rect.y.saturating_add(rect.height) <= height);
                }
                assert!(collapse.x.saturating_add(collapse.width) <= resize.x);
                if width >= 3 {
                    assert_eq!(collapse.x + collapse.width / 2, width / 3);
                    assert_eq!(resize.x + resize.width / 2, width * 2 / 3);
                }
            }
        }
    }

    #[test]
    fn dock_field_spans_cover_exactly_the_curved_hitbox() {
        let zones = dock_zones_with_reference(1_920, 1_080, Some((256, 160)));
        for zone in zones {
            for row in 0..zone.rect.height {
                let span = dock_zone_row_span(zone, row);
                for column in 0..zone.rect.width {
                    let x = zone.rect.x.saturating_add(column);
                    let y = zone.rect.y.saturating_add(row);
                    let painted = span
                        .is_some_and(|span| x >= span.x && x < span.x.saturating_add(span.width));
                    assert_eq!(painted, dock_zone_contains(zone, x, y));
                }
            }
            for column in 0..zone.rect.width {
                let span = dock_zone_column_span(zone, column);
                for row in 0..zone.rect.height {
                    let x = zone.rect.x.saturating_add(column);
                    let y = zone.rect.y.saturating_add(row);
                    let painted = span
                        .is_some_and(|span| y >= span.y && y < span.y.saturating_add(span.height));
                    assert_eq!(painted, dock_zone_contains(zone, x, y));
                }
            }
        }
    }

    #[test]
    fn dock_fields_have_full_hd_proportional_fallback() {
        let metrics = dock_zone_metrics(1_920, 1_080, None);
        assert_eq!(
            (
                metrics.corner_width,
                metrics.corner_height,
                metrics.side_depth,
                metrics.side_span,
                metrics.top_span,
                metrics.top_depth,
            ),
            (96, 98, 48, 315, 672, 45)
        );
    }
}

fn absorb_selection_gesture(changed: bool, pressed: u32, primary_activation: bool) -> bool {
    changed && !(primary_activation && pressed == PRIMARY_BUTTON_MASK)
}

#[cfg(test)]
mod primary_activation_tests {
    use super::*;
    #[test]
    fn only_opted_in_primary_selection_is_delivered() {
        assert!(absorb_selection_gesture(true, PRIMARY_BUTTON_MASK, false));
        assert!(!absorb_selection_gesture(true, PRIMARY_BUTTON_MASK, true));
        assert!(absorb_selection_gesture(true, SECONDARY_BUTTON_MASK, true));
        assert!(absorb_selection_gesture(true, PRIMARY_BUTTON_MASK | SECONDARY_BUTTON_MASK, true));
        assert!(!absorb_selection_gesture(false, SECONDARY_BUTTON_MASK, true));
    }
}
