//! One-shot, OS-rendered context menus for trusted UI4 producers.
//!
//! A request contains the complete menu for one invocation. UI4 retains it
//! only until selection, dismissal, replacement, or owner/window teardown.
//! Standing registrations may provide fixed entries or request per-click entries.
//! The kernel owns the cursor-plane surface and every invocation lifetime.

use alloc::{
    collections::VecDeque,
    string::{String, ToString},
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};

use spin::Mutex;

use super::{Ui4CursorSource, Ui4VisualRect, WindowId, WindowOwner};

pub(crate) const MAX_CONTEXT_MENU_ENTRIES: usize = 16;
pub(super) const MENU_OFFSET_PX: u32 = 14;
pub(super) const MENU_WIDTH_PX: u32 = super::input_broker::CONTEXT_MENU_WIDTH_PX;
pub(super) const MENU_BORDER_PX: u32 = 2;
pub(super) const MENU_ROW_HEIGHT_PX: u32 = super::input_broker::CONTEXT_MENU_ROW_HEIGHT_PX;
const CONTEXT_MENU_FONT_SCALE: usize = 2;
pub(crate) const CONTEXT_MENU_FONT_WIDTH: usize = v::microfont::FWIDTH * CONTEXT_MENU_FONT_SCALE;
pub(crate) const CONTEXT_MENU_FONT_HEIGHT: usize = v::microfont::FHEIGHT * CONTEXT_MENU_FONT_SCALE;
pub(super) const MENU_TEXT_INSET_PX: u32 = 10;
pub(super) const MENU_RENDER_LABEL_CHARS: usize = 20;

static NEXT_MENU_SERIAL: AtomicU64 = AtomicU64::new(1);
static ACTIVE_MENU: Mutex<Option<ActiveContextMenu>> = Mutex::new(None);
static PENDING_CALLBACKS: Mutex<VecDeque<PendingCallback>> = Mutex::new(VecDeque::new());

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ContextMenuEntry {
    pub(crate) label: String,
    pub(crate) action_id: u32,
    pub(crate) enabled: bool,
}

impl ContextMenuEntry {
    pub(crate) fn action(label: impl ToString, action_id: u32) -> Self {
        Self {
            label: label.to_string(),
            action_id,
            enabled: true,
        }
    }

    pub(crate) fn disabled(label: impl ToString) -> Self {
        Self {
            label: label.to_string(),
            action_id: 0,
            enabled: false,
        }
    }
}

pub(crate) type ContextMenuCallback = fn(ContextMenuResult);

pub(crate) struct ContextMenuRequest {
    pub(crate) dynamic: bool,
    pub(crate) entries: Vec<ContextMenuEntry>,
    pub(crate) context: u64,
    pub(crate) callback: ContextMenuCallback,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ContextMenuCloseReason {
    Selected,
    Dismissed,
    Replaced,
    OwnerReleased,
    WindowClosed,
    Prepare,
}

pub(crate) struct ContextMenuResult {
    pub(crate) serial: u64,
    pub(crate) local: (i32, i32),
    pub(crate) owner: WindowOwner,
    pub(crate) window: WindowId,
    pub(crate) context: u64,
    pub(crate) selected_action: Option<u32>,
    pub(crate) reason: ContextMenuCloseReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ContextMenuError {
    Empty,
    TooManyEntries,
    EmptyLabel,
    NotFocused,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ContextMenuVisualEntry {
    pub(super) label: String,
    pub(super) enabled: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ContextMenuVisual {
    pub(super) anchor: (u32, u32),
    pub(super) opened_at_ms: u64,
    pub(super) color: crate::graphics::primitives::Rgba8,
    pub(super) entries: Vec<ContextMenuVisualEntry>,
    pub(super) hovered: Option<usize>,
}

struct ActiveContextMenu {
    serial: u64,
    local: (i32, i32),
    preparing: bool,
    source: Ui4CursorSource,
    owner: WindowOwner,
    window: WindowId,
    anchor: (u32, u32),
    opened_at_ms: u64,
    color: crate::graphics::primitives::Rgba8,
    entries: Vec<ContextMenuEntry>,
    context: u64,
    callback: ContextMenuCallback,
    hovered: Option<usize>,
    pressed: Option<usize>,
}

struct PendingCallback {
    callback: ContextMenuCallback,
    result: ContextMenuResult,
}

pub(super) fn validate_request(request: &ContextMenuRequest) -> Result<(), ContextMenuError> {
    if request.entries.is_empty() {
        return Err(ContextMenuError::Empty);
    }
    let system_rows = usize::from(
        request
            .entries
            .last()
            .is_some_and(|entry| entry.action_id == super::collapse::MENU_ACTION),
    );
    if request.entries.len() > MAX_CONTEXT_MENU_ENTRIES + system_rows {
        return Err(ContextMenuError::TooManyEntries);
    }
    if request
        .entries
        .iter()
        .any(|entry| entry.label.trim().is_empty())
    {
        return Err(ContextMenuError::EmptyLabel);
    }
    Ok(())
}

/// A frame's standing claim on the secondary-click gesture over its own
/// pixels.
///
/// Ownership of a frame's menu belongs to the frame, not to the input broker:
/// the broker only reports where the click landed. A window with a registration
/// here answers that click; a window without one leaves the gesture to the
/// kernel's desktop menu, which is what keeps the two cleanly split.
struct RegisteredWindowMenu {
    dynamic: bool,
    owner: WindowOwner,
    window: WindowId,
    context: u64,
    entries: Vec<ContextMenuEntry>,
    callback: ContextMenuCallback,
}

static WINDOW_MENUS: Mutex<Vec<RegisteredWindowMenu>> = Mutex::new(Vec::new());

/// Give this window a standing menu, replacing any previous registration.
pub(crate) fn register_window_menu(
    owner: WindowOwner,
    window: WindowId,
    context: u64,
    entries: Vec<ContextMenuEntry>,
    callback: ContextMenuCallback,
) -> Result<(), ContextMenuError> {
    register_window_menu_inner(owner, window, context, entries, callback, false)
}

fn register_window_menu_inner(
    owner: WindowOwner,
    window: WindowId,
    context: u64,
    entries: Vec<ContextMenuEntry>,
    callback: ContextMenuCallback,
    dynamic: bool,
) -> Result<(), ContextMenuError> {
    if entries.is_empty() {
        return Err(ContextMenuError::Empty);
    }
    if entries.len() > MAX_CONTEXT_MENU_ENTRIES {
        return Err(ContextMenuError::TooManyEntries);
    }
    if entries.iter().any(|entry| entry.label.trim().is_empty()) {
        return Err(ContextMenuError::EmptyLabel);
    }
    let mut menus = WINDOW_MENUS.lock();
    let registration = RegisteredWindowMenu {
        dynamic,
        owner,
        window,
        context,
        entries,
        callback,
    };
    match menus
        .iter()
        .position(|menu| menu.owner == owner && menu.window == window)
    {
        Some(index) => menus[index] = registration,
        None => menus.push(registration),
    }
    Ok(())
}

/// Opt in to per-invocation preparation without exposing the cursor plane.
pub(super) fn register_dynamic_window_menu(
    owner: WindowOwner,
    window: WindowId,
    callback: ContextMenuCallback,
) -> Result<(), ContextMenuError> {
    register_window_menu_inner(
        owner,
        window,
        0,
        alloc::vec![ContextMenuEntry::disabled("…")],
        callback,
        true,
    )
}

/// Resolve only the still-pending invocation owned by this exact window.
/// A delayed reply can never reopen a dismissed/replaced menu.
pub(super) fn resolve_window_menu(
    owner: WindowOwner,
    window: WindowId,
    serial: u64,
    entries: Vec<ContextMenuEntry>,
) -> Result<(), ContextMenuError> {
    let mut active = ACTIVE_MENU.lock();
    let Some(menu) = active
        .as_mut()
        .filter(|m| m.owner == owner && m.window == window && m.serial == serial && m.preparing)
    else {
        return Err(ContextMenuError::NotFocused);
    };
    let mut entries = entries;
    if let Some(entry) = super::collapse::menu_entry(owner, window) {
        entries.push(entry);
    }
    menu.entries = entries;
    menu.opened_at_ms = trueos_time::Instant::now().as_millis();
    menu.preparing = false;
    drop(active);
    super::input_broker::notify_slot4_visual_change();
    Ok(())
}

/// Drop this window's standing menu. The secondary-click gesture over its
/// pixels returns to the kernel's desktop menu.
pub(crate) fn clear_window_menu(owner: WindowOwner, window: WindowId) -> bool {
    let mut menus = WINDOW_MENUS.lock();
    match menus
        .iter()
        .position(|menu| menu.owner == owner && menu.window == window)
    {
        Some(index) => {
            menus.remove(index);
            true
        }
        None => false,
    }
}

/// Build one invocation from this window's standing menu, if it has one.
/// Returns `None` when the window registered nothing, which is the caller's
/// signal to fall back to the kernel desktop menu.
pub(super) fn registered_request(
    owner: WindowOwner,
    window: WindowId,
) -> Option<ContextMenuRequest> {
    let collapse = super::collapse::menu_entry(owner, window);
    let collapsed = super::window_broker::collapse_state(owner, window) == Some(true);
    let mut request = if collapsed {
        None
    } else {
        let app = WINDOW_MENUS
            .lock()
            .iter()
            .find(|menu| menu.owner == owner && menu.window == window)
            .map(|menu| ContextMenuRequest {
                dynamic: menu.dynamic,
                entries: menu.entries.clone(),
                context: menu.context,
                callback: menu.callback,
            });
        app.or_else(|| {
            if owner == WindowOwner::SHELL3_SERVICE {
                crate::shell3::tui::context_menu::request(window)
            } else {
                None
            }
        })
    };
    if let Some(menu) = &mut request {
        if !menu.dynamic && let Some(entry) = collapse {
            menu.entries.push(entry);
        }
        return request;
    }
    collapse.map(|entry| ContextMenuRequest {
        dynamic: false,
        entries: alloc::vec![entry],
        context: 0,
        callback: super::collapse::ignore_menu,
    })
}

/// Drop every standing menu belonging to one owner.
pub(super) fn release_owner_registrations(owner: WindowOwner) -> usize {
    let mut menus = WINDOW_MENUS.lock();
    let before = menus.len();
    menus.retain(|menu| menu.owner != owner);
    before.saturating_sub(menus.len())
}

pub(super) fn open(
    source: Ui4CursorSource,
    owner: WindowOwner,
    window: WindowId,
    anchor: (u32, u32),
    color: crate::graphics::primitives::Rgba8,
    request: ContextMenuRequest,
) -> Result<(), ContextMenuError> {
    validate_request(&request)?;
    let serial = next_menu_serial();
    let placement = super::window_broker::window_snapshot(owner, window)
        .ok_or(ContextMenuError::NotFocused)?
        .presentation_placement;
    let local = (
        (i64::from(anchor.0) - i64::from(placement.x)).clamp(i32::MIN as i64, i32::MAX as i64)
            as i32,
        (i64::from(anchor.1) - i64::from(placement.y)).clamp(i32::MIN as i64, i32::MAX as i64)
            as i32,
    );
    let entry_count = request.entries.len();
    let previous = ACTIVE_MENU.lock().replace(ActiveContextMenu {
        serial,
        local,
        preparing: request.dynamic,
        source,
        owner,
        window,
        anchor,
        opened_at_ms: trueos_time::Instant::now().as_millis(),
        color,
        entries: request.entries,
        context: request.context,
        callback: request.callback,
        hovered: None,
        pressed: None,
    });
    if let Some(previous) = previous {
        queue_close(previous, None, ContextMenuCloseReason::Replaced);
    }
    if request.dynamic {
        PENDING_CALLBACKS.lock().push_back(PendingCallback {
            callback: request.callback,
            result: ContextMenuResult {
                serial,
                local,
                owner,
                window,
                context: request.context,
                selected_action: None,
                reason: ContextMenuCloseReason::Prepare,
            },
        });
    }
    crate::log_info!(target: "ui4";
        "ui4/context-menu: opened owner={:?} window={} context={} entries={} cursor={}:{}:{} lifetime=one-shot\n",
        owner,
        window.raw(),
        request.context,
        entry_count,
        source.controller_id,
        source.slot_id,
        source.ep_target,
    );
    super::input_broker::notify_slot4_visual_change();
    Ok(())
}

pub(super) fn pointer_moved(
    source: Ui4CursorSource,
    x: u32,
    y: u32,
    screen_width: u32,
    screen_height: u32,
) {
    let changed = {
        let mut active = ACTIVE_MENU.lock();
        let Some(menu) = active.as_mut().filter(|menu| menu.source == source) else {
            return;
        };
        let hovered = entry_at(menu, x, y, screen_width, screen_height)
            .filter(|index| menu.entries[*index].enabled);
        if hovered == menu.hovered {
            false
        } else {
            menu.hovered = hovered;
            true
        }
    };
    if changed {
        super::input_broker::notify_slot4_visual_change();
    }
}

/// Return the active menu serial when this press belongs to the menu. An
/// outside press dismisses the menu and remains available to ordinary UI4
/// routing.
pub(super) fn pointer_down(
    source: Ui4CursorSource,
    x: u32,
    y: u32,
    screen_width: u32,
    screen_height: u32,
) -> Option<u64> {
    let mut dismissed = None;
    let owned = {
        let mut active = ACTIVE_MENU.lock();
        let Some(menu) = active.as_mut() else {
            return None;
        };
        let inside = !menu.preparing
            && menu.source == source
            && visual_rect_contains(
                menu_rect(menu.anchor, menu.entries.len(), screen_width, screen_height),
                x,
                y,
            );
        if inside {
            menu.pressed = entry_at(menu, x, y, screen_width, screen_height)
                .filter(|index| menu.entries[*index].enabled);
            Some(menu.serial)
        } else {
            dismissed = active.take();
            None
        }
    };
    if let Some(dismissed) = dismissed {
        queue_close(dismissed, None, ContextMenuCloseReason::Dismissed);
        super::input_broker::notify_slot4_visual_change();
    }
    owned
}

pub(super) fn pointer_up(
    source: Ui4CursorSource,
    menu_serial: u64,
    x: u32,
    y: u32,
    screen_width: u32,
    screen_height: u32,
) {
    let selected = {
        let mut active = ACTIVE_MENU.lock();
        let matches = active
            .as_ref()
            .is_some_and(|menu| menu.source == source && menu.serial == menu_serial);
        if !matches {
            return;
        }
        let menu = active.take().expect("matched active context menu");
        let released = entry_at(&menu, x, y, screen_width, screen_height)
            .filter(|index| menu.entries[*index].enabled);
        let selected = (released == menu.pressed)
            .then(|| released.map(|index| menu.entries[index].action_id))
            .flatten();
        (menu, selected)
    };
    let reason = if selected.1.is_some() {
        ContextMenuCloseReason::Selected
    } else {
        ContextMenuCloseReason::Dismissed
    };
    queue_close(selected.0, selected.1, reason);
    super::input_broker::notify_slot4_visual_change();
}

pub(super) fn dismiss_for_source(source: Ui4CursorSource) -> bool {
    dismiss_matching(|menu| menu.source == source, ContextMenuCloseReason::Dismissed)
}

pub(super) fn cancel_window(owner: WindowOwner, window: WindowId) -> bool {
    dismiss_matching(
        |menu| menu.owner == owner && menu.window == window,
        ContextMenuCloseReason::Dismissed,
    )
}

pub(super) fn dismiss_window(owner: WindowOwner, window: WindowId) -> bool {
    clear_window_menu(owner, window);
    dismiss_matching(
        |menu| menu.owner == owner && menu.window == window,
        ContextMenuCloseReason::WindowClosed,
    )
}

pub(super) fn release_owner(owner: WindowOwner) -> usize {
    let registrations = release_owner_registrations(owner);
    let dismissed = usize::from(dismiss_matching(
        |menu| menu.owner == owner,
        ContextMenuCloseReason::OwnerReleased,
    ));
    dismissed.saturating_add(registrations)
}

fn dismiss_matching(
    matches: impl FnOnce(&ActiveContextMenu) -> bool,
    reason: ContextMenuCloseReason,
) -> bool {
    let dismissed = {
        let mut active = ACTIVE_MENU.lock();
        if active.as_ref().is_some_and(matches) {
            active.take()
        } else {
            None
        }
    };
    let Some(dismissed) = dismissed else {
        return false;
    };
    queue_close(dismissed, None, reason);
    super::input_broker::notify_slot4_visual_change();
    true
}

pub(super) fn visual() -> Option<ContextMenuVisual> {
    let active = ACTIVE_MENU.lock();
    let menu = active.as_ref().filter(|m| !m.preparing)?;
    Some(ContextMenuVisual {
        anchor: menu.anchor,
        opened_at_ms: menu.opened_at_ms,
        color: menu.color,
        entries: menu
            .entries
            .iter()
            .map(|entry| ContextMenuVisualEntry {
                label: entry.label.clone(),
                enabled: entry.enabled,
            })
            .collect(),
        hovered: menu.hovered,
    })
}

pub(super) fn dispatch_pending_callbacks() {
    loop {
        let pending = PENDING_CALLBACKS.lock().pop_front();
        let Some(mut pending) = pending else {
            return;
        };
        if pending.result.selected_action == Some(super::collapse::MENU_ACTION) {
            let _ =
                super::window_broker::toggle_collapse(pending.result.owner, pending.result.window);
            pending.result.selected_action = None;
            pending.result.reason = ContextMenuCloseReason::Dismissed;
        }
        (pending.callback)(pending.result);
    }
}

pub(super) fn menu_rect(
    anchor: (u32, u32),
    entry_count: usize,
    screen_width: u32,
    screen_height: u32,
) -> Ui4VisualRect {
    let height = MENU_BORDER_PX
        .saturating_mul(2)
        .saturating_add(MENU_ROW_HEIGHT_PX.saturating_mul(entry_count as u32))
        .min(screen_height);
    let width = MENU_WIDTH_PX.min(screen_width);
    Ui4VisualRect {
        x: anchor
            .0
            .saturating_add(MENU_OFFSET_PX)
            .min(screen_width.saturating_sub(width)),
        y: anchor
            .1
            .saturating_add(MENU_OFFSET_PX)
            .min(screen_height.saturating_sub(height)),
        width,
        height,
    }
}

pub(super) fn entry_rect(menu: Ui4VisualRect, entry_index: usize) -> Option<Ui4VisualRect> {
    let y = menu
        .y
        .saturating_add(MENU_BORDER_PX)
        .saturating_add(MENU_ROW_HEIGHT_PX.saturating_mul(entry_index as u32));
    let bottom = y.saturating_add(MENU_ROW_HEIGHT_PX);
    (bottom <= menu.y.saturating_add(menu.height)).then_some(Ui4VisualRect {
        x: menu.x.saturating_add(MENU_BORDER_PX),
        y,
        width: menu.width.saturating_sub(MENU_BORDER_PX.saturating_mul(2)),
        height: MENU_ROW_HEIGHT_PX,
    })
}

fn entry_at(
    menu: &ActiveContextMenu,
    x: u32,
    y: u32,
    screen_width: u32,
    screen_height: u32,
) -> Option<usize> {
    if menu.preparing {
        return None;
    }
    let rect = menu_rect(menu.anchor, menu.entries.len(), screen_width, screen_height);
    if !visual_rect_contains(rect, x, y) {
        return None;
    }
    let local_y = y.saturating_sub(rect.y).saturating_sub(MENU_BORDER_PX);
    let index = (local_y / MENU_ROW_HEIGHT_PX) as usize;
    (index < menu.entries.len()).then_some(index)
}

fn visual_rect_contains(rect: Ui4VisualRect, x: u32, y: u32) -> bool {
    x >= rect.x
        && y >= rect.y
        && x < rect.x.saturating_add(rect.width)
        && y < rect.y.saturating_add(rect.height)
}

fn queue_close(
    menu: ActiveContextMenu,
    selected_action: Option<u32>,
    reason: ContextMenuCloseReason,
) {
    PENDING_CALLBACKS.lock().push_back(PendingCallback {
        callback: menu.callback,
        result: ContextMenuResult {
            serial: menu.serial,
            local: menu.local,
            owner: menu.owner,
            window: menu.window,
            context: menu.context,
            selected_action,
            reason,
        },
    });
}

fn next_menu_serial() -> u64 {
    loop {
        let serial = NEXT_MENU_SERIAL.fetch_add(1, Ordering::Relaxed);
        if serial != 0 {
            return serial;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ignore_result(_: ContextMenuResult) {}

    fn request(entries: Vec<ContextMenuEntry>) -> ContextMenuRequest {
        ContextMenuRequest {
            dynamic: false,
            entries,
            context: 7,
            callback: ignore_result,
        }
    }

    #[test]
    fn request_is_complete_and_bounded() {
        assert_eq!(validate_request(&request(Vec::new())), Err(ContextMenuError::Empty));
        assert_eq!(
            validate_request(&request(vec![ContextMenuEntry::disabled("  ")])),
            Err(ContextMenuError::EmptyLabel)
        );
        let too_many = (0..=MAX_CONTEXT_MENU_ENTRIES)
            .map(|index| ContextMenuEntry::action("printer", index as u32))
            .collect();
        assert_eq!(validate_request(&request(too_many)), Err(ContextMenuError::TooManyEntries));
    }

    #[test]
    fn geometry_clamps_and_maps_each_visible_row() {
        let rect = menu_rect((95, 75), 3, 100, 1000);
        assert_eq!(rect.width, 100);
        assert_eq!(rect.height, 2 * MENU_BORDER_PX + MENU_ROW_HEIGHT_PX * 3);
        assert_eq!(rect.x, 0);
        assert_eq!(rect.y, 89);
        assert_eq!(entry_rect(rect, 0).unwrap().y, rect.y + MENU_BORDER_PX);
        assert_eq!(
            entry_rect(rect, 2).unwrap().y,
            rect.y + MENU_BORDER_PX + MENU_ROW_HEIGHT_PX * 2
        );
        assert_eq!(entry_rect(rect, 3), None);
    }
}
