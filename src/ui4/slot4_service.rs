//! Independent UI4 interaction-plane service.
//!
//! Slot 4 contains the kernel color picker, fixed-shape colored crosshairs,
//! one-pixel selection and dock outlines, translucent elliptic dock fields,
//! selected-frame strips, button hover/press outlines, context menus, and the
//! detached Codex arrival sprite. It deliberately does not
//! participate in application-plane composition or its atomic SURF batch.
//! Cursor input is coalesced to the display cadence; hovered button dashes
//! add a 15 Hz wake only while present. Menu strokes and the detached sprite
//! update at display cadence. Virgl reuses the shape
//! builder in its final composition pass instead of queuing an Intel flip.

use alloc::vec::Vec;
use core::ops::Range;

use spin::Mutex;
use trueos_time::{Duration, Instant, with_timeout};

const SLOT4_RECT_BASE_CAPACITY: usize = 64;
const SOFTWARE_CURSOR_STROKE_PX: u32 = 5;
const SOFTWARE_CURSOR_LONG_PX: u32 = 27;
const DOCK_FIELD_ALPHA: u8 = 84;
const MENU_STROKE_DELAY_MS: u64 = 50;
const MENU_STROKE_PX_PER_SECOND: u64 = 3_600;
const MENU_LINE_WIDTH_PX: u32 = 1;

type Slot4Rects = Vec<crate::intel::LiveOverlayRect>;

#[derive(Clone, Copy)]
struct CodexTileRun {
    x: u8,
    y: u8,
    width: u8,
    rgba: [u8; 4],
}
static CODEX_TILE_RUNS: Mutex<Option<Vec<CodexTileRun>>> = Mutex::new(None);

/// A glyph cursor is drawn as many rectangles but moves as one visual.
struct Slot4Scene {
    rects: Slot4Rects,
    glyphs: Vec<Range<usize>>,
    menu_animating: bool,
}

impl Slot4Scene {
    const fn new() -> Self {
        Self {
            rects: Vec::new(),
            glyphs: Vec::new(),
            menu_animating: false,
        }
    }
}

struct Slot4State {
    previous_scene: Slot4Scene,
    previous_windows: Vec<Slot4WindowStamp>,
    consecutive_present_failures: u64,
    pending: Option<PendingSlot4Present>,
}

struct PendingSlot4Present {
    flip: crate::intel::Ui4LiveOverlayFlip,
    scene: Slot4Scene,
    windows: Vec<Slot4WindowStamp>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct Slot4WindowStamp {
    id: super::WindowId,
    frame: super::FrameHandle,
    publish_serial: u64,
    revision: u64,
    placement: super::WindowPlacement,
}

impl Slot4State {
    const fn new() -> Self {
        Self {
            previous_scene: Slot4Scene::new(),
            previous_windows: Vec::new(),
            consecutive_present_failures: 0,
            pending: None,
        }
    }
}

#[trueos_executor::task(pool_size = 1)]
pub(crate) async fn ui4_slot4_service_task() {
    crate::log_info!(target: "ui4/slot4";
        "ui4/slot4: service online carrier=ap1-ui-core plane=slot4 content=color-picker-rgba8+static-color-crosshairs+selected-frame-strips+selection-outline-1px+dpi-elliptic-dock-fields-33pct+spirit-access-circle-150px+frame-ai-badges+dock-destination-outline+context-menu hardware-cursor=preferred-physical-source/concurrent cadence_hz={} cadence_clock=absolute-fractional wake=input-or-frame-state-change coalesce=display-cadence damage=ordered-linear-diff+window-old-new gpu_submits=0 synthetic-motion=off\n",
        super::INTERACTION_CADENCE_HZ,
    );

    let mut state = Slot4State::new();
    let mut visual_dirty = true;
    let mut menu_animating = false;
    let mut cadence = super::InteractionCadence::new();
    let mut next_present = Instant::MIN;

    loop {
        super::codex_handoff::advance();
        let now = Instant::now();
        let codex_active = super::codex_handoff::active();
        visual_dirty |= super::button_outline::due(now) || codex_active || menu_animating;
        if let Some(pending) = state.pending.take() {
            match crate::intel::poll_ui4_live_overlay_flip(pending.flip) {
                crate::intel::Ui4LiveOverlayFlipPoll::Pending => {
                    state.pending = Some(pending);
                }
                crate::intel::Ui4LiveOverlayFlipPoll::Complete => {
                    commit_presented_slot4(&mut state, pending.scene, pending.windows);
                    state.consecutive_present_failures = 0;
                }
                crate::intel::Ui4LiveOverlayFlipPoll::Failed => {
                    note_present_failure(&mut state, pending.scene.rects.len());
                    visual_dirty = true;
                    next_present = cadence.next_deadline();
                }
            }
        }

        if state.pending.is_none() && visual_dirty && now >= next_present {
            // Anchor the next frame to this submission's start. Advancing the
            // cadence after rasterization adds its CPU time to every period.
            next_present = cadence.next_deadline();
            let scene = software_cursor_scene();
            menu_animating = scene.menu_animating;
            let windows = slot4_windows();
            match queue_slot4(&state, scene, &windows) {
                Ok(Some(pending)) => {
                    state.pending = Some(pending);
                    visual_dirty = false;
                }
                Ok(None) => {
                    state.consecutive_present_failures = 0;
                    visual_dirty = false;
                }
                Err(rect_count) => {
                    note_present_failure(&mut state, rect_count);
                    visual_dirty = true;
                }
            }
        }

        let now = Instant::now();
        if state.pending.is_none()
            && !visual_dirty
            && !codex_active
            && !menu_animating
            && super::button_outline::wait(now).is_none()
        {
            super::input_broker::wait_slot4_visual_change().await;
            visual_dirty = true;
            continue;
        }
        let present_wait = if state.pending.is_none() && visual_dirty {
            next_present.saturating_duration_since(now)
        } else {
            Duration::MAX
        };
        let flip_wait = if state.pending.is_some() {
            // Observe the latch promptly without starting another full frame
            // period after rasterization. Submission remains cadence-limited.
            Duration::from_millis(1)
        } else {
            Duration::MAX
        };
        let animation_wait = if (codex_active || menu_animating) && state.pending.is_none() {
            next_present.saturating_duration_since(now)
        } else {
            Duration::MAX
        };
        let wait = present_wait.min(flip_wait)
            .min(animation_wait)
            .min(super::button_outline::wait(now).unwrap_or(Duration::MAX))
            .max(Duration::from_ticks(1));
        if with_timeout(wait, super::input_broker::wait_slot4_visual_change())
            .await
            .is_ok()
        {
            visual_dirty = true;
        }
    }
}

fn queue_slot4(
    state: &Slot4State,
    scene: Slot4Scene,
    windows: &[super::WindowSnapshot],
) -> Result<Option<PendingSlot4Present>, usize> {
    let window_stamps = windows
        .iter()
        .copied()
        .map(slot4_window_stamp)
        .collect::<Vec<_>>();
    let mut damage = changed_scene_damage(&state.previous_scene, &scene);
    add_changed_window_damage(&mut damage, &state.previous_windows, &window_stamps);
    if damage.is_empty() {
        return Ok(None);
    }

    let mut leases = Vec::with_capacity(windows.len());
    for window in windows {
        match super::acquire_published_frame(window.frame) {
            Ok(lease) => leases.push(lease),
            Err(_) => {
                release_window_leases(&leases);
                return Err(scene.rects.len());
            }
        }
    }
    let result = (|| {
        let views = leases
            .iter()
            .copied()
            .map(super::published_rgba_view)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ())?;
        if views.iter().any(|view| view.gpu_authored) {
            crate::log_warn!(target: "ui4/slot4";
                "ui4/slot4: interaction-window rejected reason=gpu-authored-source windows={} policy=cpu-authored-slot4-only fallback_application_plane=0\n",
                windows.len(),
            );
            return Err(());
        }
        // These sources are CPU-authored and read by this CPU compositor.
        // Flushing them here only evicts retained sprites on every cursor move.
        let pixels = views
            .iter()
            .map(|view| unsafe {
                // SAFETY: the matching published-frame lease remains pinned
                // through the synchronous slot-4 raster copy below.
                core::slice::from_raw_parts(view.virt.cast_const(), view.byte_len)
            })
            .collect::<Vec<_>>();
        let tiles = windows
            .iter()
            .zip(views.iter())
            .zip(pixels.iter())
            .map(|((window, view), pixels)| crate::intel::RgbaOverlayTile {
                x: window.placement.x.max(0) as u32,
                y: window.placement.y.max(0) as u32,
                width: window.placement.width,
                height: window.placement.height,
                source_width: view.width,
                source_height: view.height,
                pitch_bytes: view.pitch as usize,
                pixels,
                gpgpu_surface: None,
                gpgpu_scanout_cache: false,
                opacity: window.placement.opacity,
                arc: window.arc,
                expected_rgba: None,
            })
            .collect::<Vec<_>>();
        crate::intel::queue_ui4_live_overlay_scene_on_slot_damage_region(
            super::INTERACTION_OVERLAY_PLANE_SLOT,
            &tiles,
            &scene.rects,
            damage,
            "ui4-slot4-interaction",
        )
        .ok_or(())
    })();
    // Rasterization is synchronous. Scanout owns the display copy, so producer
    // buffers no longer need to stay pinned while waiting for its SURFLIVE.
    release_window_leases(&leases);
    let flip = result.map_err(|_| scene.rects.len())?;
    Ok(Some(PendingSlot4Present {
        flip,
        scene,
        windows: window_stamps,
    }))
}

fn commit_presented_slot4(
    state: &mut Slot4State,
    scene: Slot4Scene,
    windows: Vec<Slot4WindowStamp>,
) {
    for window in &windows {
        let _ = super::window_broker::acknowledge_window_frame_revision(
            window.id,
            window.publish_serial,
            window.revision,
        );
    }
    state.previous_scene = scene;
    state.previous_windows = windows;
}

fn note_present_failure(state: &mut Slot4State, rect_count: usize) {
    state.consecutive_present_failures = state.consecutive_present_failures.saturating_add(1);
    if state.consecutive_present_failures <= 4
        || state.consecutive_present_failures.is_power_of_two()
    {
        crate::log_warn!(target: "ui4/slot4";
            "ui4/slot4: present deferred reason=display-transaction-busy rects={} consecutive={} retry_hz={}\n",
            rect_count,
            state.consecutive_present_failures,
            super::INTERACTION_CADENCE_HZ,
        );
    }
}

fn changed_scene_damage(
    previous: &Slot4Scene,
    current: &Slot4Scene,
) -> crate::intel::CompositionDamageRegion {
    let mut damage = crate::intel::CompositionDamageRegion::EMPTY;
    let (mut old_end, mut new_end) = (0, 0);
    for index in 0..previous.glyphs.len().max(current.glyphs.len()) {
        let old = previous
            .glyphs
            .get(index)
            .cloned()
            .unwrap_or(previous.rects.len()..previous.rects.len());
        let new = current
            .glyphs
            .get(index)
            .cloned()
            .unwrap_or(current.rects.len()..current.rects.len());
        damage.add_region(changed_rect_damage(
            &previous.rects[old_end..old.start],
            &current.rects[new_end..new.start],
        ));
        old_end = old.end;
        new_end = new.end;
        let old = &previous.rects[old];
        let new = &current.rects[new];
        if old.len() != new.len() || !old.iter().zip(new).all(|(a, b)| overlay_rect_eq(a, b)) {
            for rects in [old, new] {
                if let Some(bounds) = rects
                    .iter()
                    .map(|rect| {
                        crate::intel::CompositionDamageRect::new(
                            rect.x,
                            rect.y,
                            rect.width,
                            rect.height,
                        )
                    })
                    .reduce(crate::intel::CompositionDamageRect::union)
                {
                    damage.add(bounds);
                }
            }
        }
    }
    damage.add_region(changed_rect_damage(
        &previous.rects[old_end..],
        &current.rects[new_end..],
    ));
    damage
}

fn changed_rect_damage(
    previous: &[crate::intel::LiveOverlayRect],
    current: &[crate::intel::LiveOverlayRect],
) -> crate::intel::CompositionDamageRegion {
    let mut damage = crate::intel::CompositionDamageRegion::EMPTY;

    // The slot builder has stable ordering. Compare matching positions in one
    // linear pass; a changed entry contributes its old and new bounds.
    let common = previous.len().min(current.len());
    for index in 0..common {
        if !overlay_rect_eq(&previous[index], &current[index]) {
            let old = &previous[index];
            let new = &current[index];
            if old.color == new.color {
                // A creeping dash preserves its overlapping pixels: only the
                // removed and added end strips need damage, usually one pixel.
                use super::button_outline_geometry::{Rect, subtract};
                let a = Rect {
                    x: old.x as i32,
                    y: old.y as i32,
                    width: old.width,
                    height: old.height,
                };
                let b = Rect {
                    x: new.x as i32,
                    y: new.y as i32,
                    width: new.width,
                    height: new.height,
                };
                for rect in subtract(a, b).into_iter().chain(subtract(b, a)) {
                    damage.add(crate::intel::CompositionDamageRect::new(
                        rect.x as u32,
                        rect.y as u32,
                        rect.width,
                        rect.height,
                    ));
                }
            } else {
                add_overlay_rect_damage(&mut damage, old);
                add_overlay_rect_damage(&mut damage, new);
            }
        }
    }
    for rect in &previous[common..] {
        add_overlay_rect_damage(&mut damage, rect);
    }
    for rect in &current[common..] {
        add_overlay_rect_damage(&mut damage, rect);
    }
    damage
}

fn overlay_rect_eq(
    left: &crate::intel::LiveOverlayRect,
    right: &crate::intel::LiveOverlayRect,
) -> bool {
    left.x == right.x
        && left.y == right.y
        && left.width == right.width
        && left.height == right.height
        && left.color == right.color
}

fn add_overlay_rect_damage(
    damage: &mut crate::intel::CompositionDamageRegion,
    rect: &crate::intel::LiveOverlayRect,
) {
    damage.add(crate::intel::CompositionDamageRect::new(
        rect.x,
        rect.y,
        rect.width,
        rect.height,
    ));
}

fn slot4_windows() -> Vec<super::WindowSnapshot> {
    let Some(output) = super::OutputId::from_slot(0) else {
        return Vec::new();
    };
    super::window_broker::interaction_windows_for_output(output)
}

fn slot4_window_stamp(window: super::WindowSnapshot) -> Slot4WindowStamp {
    Slot4WindowStamp {
        id: window.id,
        frame: window.frame,
        publish_serial: window.publish_serial,
        revision: window.revision,
        placement: window.placement,
    }
}

fn add_changed_window_damage(
    damage: &mut crate::intel::CompositionDamageRegion,
    previous: &[Slot4WindowStamp],
    current: &[Slot4WindowStamp],
) {
    for current_window in current {
        match previous
            .iter()
            .find(|previous_window| previous_window.id == current_window.id)
        {
            Some(previous_window) if previous_window == current_window => {}
            Some(previous_window) => {
                add_window_stamp_damage(damage, *previous_window);
                add_window_stamp_damage(damage, *current_window);
            }
            None => add_window_stamp_damage(damage, *current_window),
        }
    }
    for previous_window in previous {
        if !current
            .iter()
            .any(|current_window| current_window.id == previous_window.id)
        {
            add_window_stamp_damage(damage, *previous_window);
        }
    }
}

fn add_window_stamp_damage(
    damage: &mut crate::intel::CompositionDamageRegion,
    window: Slot4WindowStamp,
) {
    let (screen_width, screen_height) = super::output_dimensions().unwrap_or((2560, 1440));
    let left = i64::from(window.placement.x).clamp(0, i64::from(screen_width));
    let top = i64::from(window.placement.y).clamp(0, i64::from(screen_height));
    let right = i64::from(window.placement.x)
        .saturating_add(i64::from(window.placement.width))
        .clamp(0, i64::from(screen_width));
    let bottom = i64::from(window.placement.y)
        .saturating_add(i64::from(window.placement.height))
        .clamp(0, i64::from(screen_height));
    if right <= left || bottom <= top {
        return;
    }
    damage.add(crate::intel::CompositionDamageRect::new(
        left as u32,
        top as u32,
        (right - left) as u32,
        (bottom - top) as u32,
    ));
}

fn release_window_leases(leases: &[super::FrameReadLease]) {
    for lease in leases {
        let _ = super::release_published_frame(*lease);
    }
}

pub(crate) fn software_cursor_rects() -> Slot4Rects {
    software_cursor_scene().rects
}

fn software_cursor_scene() -> Slot4Scene {
    use crate::graphics::primitives::Rgba8;

    let now_ms = Instant::now().as_millis();
    let visuals = super::software_cursor_visuals();
    let mut rects = Slot4Rects::with_capacity(SLOT4_RECT_BASE_CAPACITY);
    let mut menu_animating = false;
    let (screen_w, screen_h) = super::output_dimensions().unwrap_or((2560, 1440));

    if let Some(output) = super::OutputId::from_slot(0) {
        for strip in super::selection_strips(output, screen_w, screen_h) {
            push_overlay_rect(
                &mut rects,
                strip.x,
                strip.y,
                strip.width,
                strip.height,
                strip.color,
            );
        }
    }

    if visuals.iter().any(|visual| visual.dock_fields_visible) {
        let zones = super::input_broker::dock_zones(screen_w, screen_h);
        // A convex field emits at most one rectangle per row or column. Make
        // one density-aware reservation while still allowing the list to grow
        // for valid high-DPI EDIDs instead of silently dropping later chrome.
        let dock_rect_bound = zones.iter().fold(0usize, |total, zone| {
            total.saturating_add(zone.rect.width.min(zone.rect.height) as usize)
        });
        rects.reserve(dock_rect_bound);
        for zone in zones {
            let active = visuals.iter().any(|visual| {
                visual.dock_fields_visible
                    && visual
                        .dock_preview
                        .is_some_and(|preview| preview.target == zone.target)
            });
            let color = if zone.target == super::WindowDockTarget::Close {
                if active {
                    Rgba8::new(255, 120, 60, DOCK_FIELD_ALPHA)
                } else {
                    Rgba8::new(230, 80, 25, DOCK_FIELD_ALPHA)
                }
            } else if active {
                Rgba8::new(205, 210, 220, DOCK_FIELD_ALPHA)
            } else {
                Rgba8::new(118, 124, 136, DOCK_FIELD_ALPHA)
            };
            push_dock_zone_mask(&mut rects, zone, color);
        }
    }
    for visual in &visuals {
        if let Some(circle) = visual.spirit_dock_circle {
            let reference = visual.drag_preview.is_some() && !visual.dock_fields_visible;
            let preview = visual.dock_preview
                .filter(|preview| preview.target == super::WindowDockTarget::SpiritAccess);
            let granted = preview.is_some_and(|preview| preview.spirit_access_granted);
            let color = if reference { Rgba8::new(95, 170, 240, DOCK_FIELD_ALPHA) }
                else if granted { Rgba8::new(235, 100, 115, DOCK_FIELD_ALPHA) }
                else { Rgba8::new(70, 205, 160, DOCK_FIELD_ALPHA) };
            let top = i64::from(circle.center_y).saturating_sub(i64::from(circle.radius)).max(0) as u32;
            let bottom = (i64::from(circle.center_y) + i64::from(circle.radius) + 1)
                .clamp(0, i64::from(screen_h)) as u32;
            for row in top..bottom {
                if let Some(span) = super::input_broker::spirit_circle_row_span(circle, row, screen_w) {
                    push_visual_rect(&mut rects, span, color);
                }
            }
        }
    }

    // Frame badges belong to the brokered frame on slot 4, never to app pixels
    // or an app-wide permission. Each disappears as soon as its state clears.
    for window in super::OutputId::from_slot(0)
        .map(super::visible_windows_for_output).unwrap_or_default() {
        let frame = super::CursorFrameKey::new(window.owner, window.id);
        let ai_shared = super::spirit_access::is_granted(frame);
        let vm_paused = matches!(
            window.owner,
            super::WindowOwner::Vm(vm_id) if crate::hv::vm_is_paused(vm_id)
        );
        if !ai_shared && !vm_paused {
            continue;
        }
        let placement = window.presentation_placement;
        let height = placement.height.min((super::CONTEXT_MENU_FONT_HEIGHT + 4) as u32);
        let x = placement.x.max(0) as u32;
        let y = placement.y.max(0) as u32;
        let right_edge = (i64::from(placement.x) + i64::from(placement.width)).max(0) as u32;
        let mut cursor_x = x;
        if ai_shared {
            let width = right_edge.saturating_sub(cursor_x).min(34);
            if width > 8 {
                push_overlay_rect(&mut rects, cursor_x, y, width, height, Rgba8::new(30, 115, 85, 235));
                push_microfont_menu_text(&mut rects, cursor_x.saturating_add(4), y.saturating_add(2),
                    width.saturating_sub(8), "AI", Rgba8::new(255, 255, 255, 255));
                cursor_x = cursor_x.saturating_add(width).saturating_add(2);
            }
        }
        if vm_paused {
            let want = (6 * super::CONTEXT_MENU_FONT_WIDTH + 8) as u32;
            let width = right_edge.saturating_sub(cursor_x).min(want);
            if width > 8 {
                push_overlay_rect(&mut rects, cursor_x, y, width, height, Rgba8::new(175, 110, 20, 235));
                push_microfont_menu_text(&mut rects, cursor_x.saturating_add(4), y.saturating_add(2),
                    width.saturating_sub(8), "PAUSED", Rgba8::new(255, 255, 255, 255));
            }
        }
    }

    for (preview, x, y) in super::codex_prompt::attachment_visuals() {
        push_drag_preview(&mut rects, x, y, &preview, screen_w, screen_h);
    }

    for visual in &visuals {
        if let Some(preview) = visual.drag_preview.as_deref() {
            push_drag_preview(&mut rects, visual.x, visual.y, preview, screen_w, screen_h);
        }
        if let Some(selection) = visual.selection {
            push_selection_outline(&mut rects, selection, visual.color);
        }
        if let Some(dock_preview) = visual.dock_preview {
            push_rect_border(
                &mut rects,
                dock_preview.destination,
                2,
                Rgba8::new(220, 224, 232, 160),
            );
        }
    }

    for visual in &visuals {
        let Some(menu) = visual.context_menu else {
            continue;
        };
        let menu_rect = super::input_broker::context_menu_rect(menu.anchor, screen_w, screen_h);
        let row_height = super::input_broker::CONTEXT_MENU_ROW_HEIGHT_PX;
        let horizontal_inset = super::input_broker::DESKTOP_CONTEXT_MENU_HORIZONTAL_INSET_PX;
        let vertical_inset = super::input_broker::DESKTOP_CONTEXT_MENU_VERTICAL_INSET_PX;
        let row_x = menu_rect.x.saturating_add(horizontal_inset);
        let row_width = menu_rect.width.saturating_sub(horizontal_inset * 2);
        // Capitals occupy the first nine rows of MicroFont's eleven-row cell.
        // Split the remaining whitespace evenly around each divider.
        let divider_offset_y = row_height.saturating_sub(9 * 2) / 2;
        let row_top = menu_rect.y.saturating_add(vertical_inset);
        push_overlay_rect(
            &mut rects,
            menu_rect.x,
            menu_rect.y,
            menu_rect.width,
            menu_rect.height,
            Rgba8::new(22, 25, 33, 235),
        );
        for (index, &(action, label)) in super::input_broker::DESKTOP_CONTEXT_MENU_ENTRIES
            .iter()
            .enumerate()
        {
            let y = row_top.saturating_add((index as u32).saturating_mul(row_height));
            if action == super::input_broker::DesktopContextMenuAction::ColorPicker {
                push_microfont_rainbow_menu_text(&mut rects, row_x, y, row_width, label);
            } else {
                push_microfont_menu_text(
                    &mut rects,
                    row_x,
                    y,
                    row_width,
                    label,
                    Rgba8::new(255, 55, 255, 255),
                );
            }
        }
        let mut stroke = MenuStroke::new(menu.opened_at_ms, now_ms);
        stroke.border(&mut rects, menu_rect, visual.color);
        for row in 1..super::input_broker::DESKTOP_CONTEXT_MENU_ENTRY_COUNT {
            let y = row_top.saturating_add(row.saturating_mul(row_height))
                .saturating_sub(divider_offset_y);
            if y >= menu_rect.y.saturating_add(menu_rect.height) {
                break;
            }
            stroke.divider(&mut rects, row_x, y, row_width, Rgba8::new(180, 188, 204, 150));
        }
        menu_animating |= stroke.finish(&mut rects, menu_rect);
    }

    super::button_outline::append(&mut rects, screen_w, screen_h);
    super::terminal_outlines::append(&mut rects, screen_w, screen_h);

    if let Some(menu) = super::context_menu::visual() {
        menu_animating |= push_requested_context_menu(&mut rects, &menu, screen_w, screen_h, now_ms);
    }

    if let Some(handle) = super::input_broker::quad_resize_visual() {
        push_quad_resize_handle(&mut rects, handle, screen_w, screen_h);
    }

    // This is an interaction-plane sprite, not a broker window or an input
    // cursor. Mouse cursors remain above it and keep their existing routing.
    if let Some(visual) = crate::spirit::codex_handoff::software_visual() {
        let mut cached = CODEX_TILE_RUNS.lock();
        let runs = cached.get_or_insert_with(|| codex_tile_runs(crate::spirit::codex_handoff::ICON));
        push_codex_tile_runs(&mut rects, visual, runs, screen_w, screen_h);
    }

    let mut glyphs = Vec::new();
    for visual in &visuals {
        let start = rects.len();
        push_software_cursor_visual(&mut rects, visual, screen_w, screen_h);
        if visual.glyph.is_some() && rects.len() > start {
            glyphs.push(start..rects.len());
        }
    }

    Slot4Scene { rects, glyphs, menu_animating }
}

/// Compile the immutable native tile once. Movement translates short solid
/// runs, without inspecting image pixels or publishing frame-pool resources.
fn codex_tile_runs(icon: &[u8]) -> Vec<CodexTileRun> {
    let mut runs = Vec::new();
    for y in 0..64 {
        let mut x = 0;
        while x < 64 {
            let p = &icon[(y * 64 + x) * 4..][..4];
            let rgba = [p[0], p[1], p[2], p[3]];
            let start = x;
            x += 1;
            while x < 64 && icon[(y * 64 + x) * 4..][..4] == rgba {
                x += 1;
            }
            if rgba[3] != 0 {
                runs.push(CodexTileRun {
                    x: start as u8,
                    y: y as u8,
                    width: (x - start) as u8,
                    rgba,
                });
            }
        }
    }
    runs
}

fn push_codex_tile_runs(
    rects: &mut Slot4Rects,
    visual: crate::spirit::codex_handoff::Visual,
    runs: &[CodexTileRun],
    screen_w: u32,
    screen_h: u32,
) {
    use crate::graphics::primitives::Rgba8;
    if visual.hidden || visual.opacity == 0 {
        return;
    }
    let cursor = visual.pose.cursor;
    let icon = visual.pose.icon;
    if i64::from(icon.x) >= i64::from(cursor.x)
        && i64::from(icon.y) >= i64::from(cursor.y)
        && i64::from(icon.x) + 64 <= i64::from(cursor.x) + 256
        && i64::from(icon.y) + 64 <= i64::from(cursor.y) + 256
    {
        return;
    }
    // A 64px run cannot straddle both edges of the 256px exclusion, so
    // clipping emits at most one rectangle per run.
    rects.reserve(runs.len());
    for run in runs {
        let y = i64::from(icon.y) + i64::from(run.y);
        if y < 0 || y >= i64::from(screen_h) {
            continue;
        }
        let left = (i64::from(icon.x) + i64::from(run.x)).max(0);
        let right =
            (i64::from(icon.x) + i64::from(run.x) + i64::from(run.width)).min(i64::from(screen_w));
        if right <= left {
            continue;
        }
        let alpha = ((u32::from(run.rgba[3]) * u32::from(visual.opacity) + 127) / 255) as u8;
        if alpha == 0 {
            continue;
        }
        let color = Rgba8::new(run.rgba[0], run.rgba[1], run.rgba[2], alpha);
        let cursor_left = i64::from(cursor.x);
        let cursor_right = cursor_left + 256;
        let excluded = (i64::from(cursor.y)..i64::from(cursor.y) + 256).contains(&y);
        if !excluded || right <= cursor_left || left >= cursor_right {
            push_overlay_rect(
                rects,
                left as u32,
                y as u32,
                (right - left) as u32,
                1,
                color,
            );
        } else {
            let first_end = right.min(cursor_left);
            if first_end > left {
                push_overlay_rect(
                    rects,
                    left as u32,
                    y as u32,
                    (first_end - left) as u32,
                    1,
                    color,
                );
            }
            let last_start = left.max(cursor_right);
            if right > last_start {
                push_overlay_rect(
                    rects,
                    last_start as u32,
                    y as u32,
                    (right - last_start) as u32,
                    1,
                    color,
                );
            }
        }
    }
}

/// The large (3x) UI4 crosshair's silhouette, hollow with a two-pixel
/// border. Row spans avoid double blending the translucent arm junctions.
fn push_quad_resize_handle(
    rects: &mut Slot4Rects,
    handle: super::input_broker::QuadResizeVisual,
    screen_w: u32,
    screen_h: u32,
) {
    if handle.selected {
        push_overlay_rect(rects, 0, handle.y, screen_w, 1, handle.color);
        push_overlay_rect(rects, handle.x, 0, 1, handle.y, handle.color);
        push_overlay_rect(
            rects,
            handle.x,
            handle.y + 1,
            1,
            screen_h.saturating_sub(handle.y + 1),
            handle.color,
        );
    }
    let long = SOFTWARE_CURSOR_LONG_PX * 3;
    let stroke = SOFTWARE_CURSOR_STROKE_PX * 3;
    let radius = (long / 2) as i32;
    let half_stroke = (stroke / 2) as i32;
    for row in -radius..=radius {
        let y = i64::from(handle.y) + i64::from(row);
        if y < 0 || y >= i64::from(screen_h) {
            continue;
        }
        let outer = if row.abs() <= half_stroke {
            radius
        } else {
            half_stroke
        };
        let inner = if row.abs() <= half_stroke - 2 {
            radius - 2
        } else if row.abs() <= radius - 2 {
            half_stroke - 2
        } else {
            -1
        };
        let spans = if inner < 0 {
            [(-outer, outer), (1, 0)]
        } else {
            [(-outer, -inner - 1), (inner + 1, outer)]
        };
        for (left, right) in spans {
            let x0 = (i64::from(handle.x) + i64::from(left)).max(0);
            let x1 = (i64::from(handle.x) + i64::from(right) + 1).min(i64::from(screen_w));
            if x1 > x0 {
                push_overlay_rect(
                    rects,
                    x0 as u32,
                    y as u32,
                    (x1 - x0) as u32,
                    1,
                    handle.color,
                );
            }
        }
    }
}

fn push_software_cursor_visual(
    rects: &mut Slot4Rects,
    visual: &super::input_broker::Ui4SoftwareCursorVisual,
    screen_w: u32,
    screen_h: u32,
) {
    if let Some(glyph) = visual.glyph.as_deref() {
        push_cursor_text(
            rects,
            visual.x,
            visual.y,
            glyph,
            visual.color,
            visual.text_color.unwrap_or(visual.color),
            screen_w,
            screen_h,
        );
        return;
    }
    match visual.icon {
        super::Ui4CursorIcon::AppOwned => return,
        super::Ui4CursorIcon::Custom => {
            if let Some(image) = visual.custom_cursor.as_deref() {
                push_custom_cursor_image(rects, visual.x, visual.y, image, screen_w, screen_h);
                return;
            }
        }
        super::Ui4CursorIcon::CellOutline => {
            if let Some(cell) = visual
                .stepped_cell
                .and_then(|cell| clip_visual_rect(cell, screen_w, screen_h))
            {
                push_rect_border(rects, cell, 3, visual.color);
                return;
            }
        }
        _ => {}
    }
    push_software_crosshair(
        rects,
        visual.x,
        visual.y,
        screen_w,
        screen_h,
        visual.color,
        super::input_broker::software_cursor_scale(),
    );
}

#[cfg(test)]
fn push_cursor_glyph(
    rects: &mut Slot4Rects,
    cursor_x: u32,
    cursor_y: u32,
    glyph: &crate::r::services::mouse_motion_service::MouseControlGlyph,
    color: crate::graphics::primitives::Rgba8,
    screen_w: u32,
    screen_h: u32,
) {
    push_cursor_text(rects, cursor_x, cursor_y, glyph, color, color, screen_w, screen_h);
}

/// Station-owned text is another software-cursor shape on slot 4. Reuse the
/// overlay rectangle stream with a centered hotspot; no application renderer,
/// image upload or per-motion rasterization is involved.
fn push_cursor_text(
    rects: &mut Slot4Rects,
    cursor_x: u32,
    cursor_y: u32,
    glyph: &crate::r::services::mouse_motion_service::MouseControlGlyph,
    prefix_color: crate::graphics::primitives::Rgba8,
    text_color: crate::graphics::primitives::Rgba8,
    screen_w: u32,
    screen_h: u32,
) {
    let origin_x = i64::from(cursor_x) - i64::from(glyph.width / 2);
    let origin_y = i64::from(cursor_y) - i64::from(glyph.height / 2);
    for run in glyph.runs.iter() {
        let color = if let Some([r, g, b]) = run.rgb {
            crate::graphics::primitives::Rgba8::new(r, g, b, 255)
        } else if run.x < glyph.prefix_width {
            prefix_color
        } else {
            text_color
        };
        let y = origin_y + i64::from(run.y);
        if y < 0 || y >= i64::from(screen_h) {
            continue;
        }
        let left = (origin_x + i64::from(run.x)).max(0);
        let right = (origin_x + i64::from(run.x) + i64::from(run.width)).min(i64::from(screen_w));
        let alpha = ((u32::from(color.a) * u32::from(run.coverage) + 127) / 255) as u8;
        if right > left && alpha != 0 {
            push_overlay_rect(
                rects,
                left as u32,
                y as u32,
                (right - left) as u32,
                1,
                crate::graphics::primitives::Rgba8::new(color.r, color.g, color.b, alpha),
            );
        }
    }
}

fn push_drag_preview(
    rects: &mut Slot4Rects,
    cursor_x: u32,
    cursor_y: u32,
    preview: &super::drag_drop::DragPreview,
    screen_w: u32,
    screen_h: u32,
) {
    use crate::graphics::primitives::Rgba8;
    let width = (preview.width + 8).min(screen_w);
    let height = (preview.height + 8).min(screen_h);
    let x = cursor_x
        .saturating_add(16)
        .min(screen_w.saturating_sub(width));
    let y = cursor_y
        .saturating_add(16)
        .min(screen_h.saturating_sub(height));
    push_overlay_rect(rects, x, y, width, height, Rgba8::new(22, 25, 33, 230));
    for &(col, row, len, coverage) in &preview.runs {
        let px = x + 4 + col;
        let py = y + 4 + row;
        if px < screen_w && py < screen_h {
            push_overlay_rect(
                rects,
                px,
                py,
                len.min(screen_w - px),
                1,
                Rgba8::new(255, 255, 255, coverage),
            );
        }
    }
}

/// Translate and clip registration-time RGBA8 row runs into the slot-4
/// compositor's existing solid-rectangle stream. No pixel inspection or
/// image-sized temporary occurs on cursor movement.
fn push_custom_cursor_image(
    rects: &mut Slot4Rects,
    cursor_x: u32,
    cursor_y: u32,
    image: &super::Ui4CursorImage,
    screen_w: u32,
    screen_h: u32,
) {
    let origin_x = i64::from(cursor_x).saturating_sub(i64::from(image.hotspot_x));
    let origin_y = i64::from(cursor_y).saturating_sub(i64::from(image.hotspot_y));
    for run in image.row_runs.iter().copied() {
        let y = origin_y.saturating_add(i64::from(run.row));
        if y < 0 || y >= i64::from(screen_h) {
            continue;
        }
        let left = origin_x.saturating_add(i64::from(run.column)).max(0);
        let right = origin_x
            .saturating_add(i64::from(run.column).saturating_add(i64::from(run.width)))
            .min(i64::from(screen_w));
        if right > left {
            push_overlay_rect(
                rects,
                left as u32,
                y as u32,
                (right - left) as u32,
                1,
                run.color,
            );
        }
    }
}

#[derive(Clone, Copy)]
enum MenuStrokeDirection {
    Right,
    Down,
    Left,
    Up,
}

struct MenuStroke {
    remaining_px: u64,
    show_tip: bool,
    tip: Option<(u32, u32, crate::graphics::primitives::Rgba8)>,
}

impl MenuStroke {
    fn new(opened_at_ms: u64, now_ms: u64) -> Self {
        let age_ms = now_ms.saturating_sub(opened_at_ms);
        let drawing_ms = age_ms.saturating_sub(MENU_STROKE_DELAY_MS);
        Self {
            remaining_px: drawing_ms.saturating_mul(MENU_STROKE_PX_PER_SECOND) / 1_000,
            show_tip: age_ms >= MENU_STROKE_DELAY_MS,
            tip: None,
        }
    }

    fn border(
        &mut self,
        rects: &mut Slot4Rects,
        bounds: super::Ui4VisualRect,
        color: crate::graphics::primitives::Rgba8,
    ) {
        use MenuStrokeDirection::*;

        let [top, bottom, left, right] = rect_border_parts(bounds, MENU_LINE_WIDTH_PX);
        for (part, direction) in [(top, Right), (right, Down), (bottom, Left), (left, Up)] {
            self.segment(rects, part, direction, color);
        }
    }

    fn divider(
        &mut self,
        rects: &mut Slot4Rects,
        x: u32,
        y: u32,
        width: u32,
        color: crate::graphics::primitives::Rgba8,
    ) {
        self.segment(
            rects,
            super::Ui4VisualRect { x, y, width, height: MENU_LINE_WIDTH_PX },
            MenuStrokeDirection::Right,
            color,
        );
    }

    fn segment(
        &mut self,
        rects: &mut Slot4Rects,
        mut part: super::Ui4VisualRect,
        direction: MenuStrokeDirection,
        color: crate::graphics::primitives::Rgba8,
    ) {
        use MenuStrokeDirection::*;

        if self.tip.is_some() || part.width == 0 || part.height == 0 {
            return;
        }
        let horizontal = matches!(direction, Right | Left);
        let reverse = matches!(direction, Left | Up);
        let length = if horizontal { part.width } else { part.height };
        let drawn = self.remaining_px.min(u64::from(length)) as u32;
        self.remaining_px -= u64::from(drawn);
        let offset = if reverse { length - drawn } else { 0 };
        if drawn < length {
            let tip_offset = if reverse { offset - 1 } else { drawn };
            let (x, y) = if horizontal {
                (part.x.saturating_add(tip_offset), part.y)
            } else {
                (part.x, part.y.saturating_add(tip_offset))
            };
            self.tip = Some((x, y, color));
        }
        if horizontal {
            part.x = part.x.saturating_add(offset);
            part.width = drawn;
        } else {
            part.y = part.y.saturating_add(offset);
            part.height = drawn;
        }
        push_visual_rect(rects, part, color);
    }

    fn finish(self, rects: &mut Slot4Rects, bounds: super::Ui4VisualRect) -> bool {
        let Some((x, y, color)) = self.tip else {
            return false;
        };
        if self.show_tip {
            let width = (2 * MENU_LINE_WIDTH_PX).min(bounds.width);
            let height = (2 * MENU_LINE_WIDTH_PX).min(bounds.height);
            let x = x.min(bounds.x.saturating_add(bounds.width - width));
            let y = y.min(bounds.y.saturating_add(bounds.height - height));
            push_overlay_rect(
                rects, x, y, width, height,
                crate::graphics::primitives::Rgba8::new(color.r, color.g, color.b, 255),
            );
        }
        true
    }
}

fn push_requested_context_menu(
    rects: &mut Slot4Rects,
    menu: &super::context_menu::ContextMenuVisual,
    screen_w: u32,
    screen_h: u32,
    now_ms: u64,
) -> bool {
    use crate::graphics::primitives::Rgba8;

    let menu_rect =
        super::context_menu::menu_rect(menu.anchor, menu.entries.len(), screen_w, screen_h);
    push_overlay_rect(
        rects,
        menu_rect.x,
        menu_rect.y,
        menu_rect.width,
        menu_rect.height,
        Rgba8::new(22, 25, 33, 245),
    );
    for (index, entry) in menu.entries.iter().enumerate() {
        let Some(row) = super::context_menu::entry_rect(menu_rect, index) else {
            break;
        };
        if menu.hovered == Some(index) && entry.enabled {
            push_overlay_rect(
                rects,
                row.x,
                row.y,
                row.width,
                row.height,
                Rgba8::new(menu.color.r, menu.color.g, menu.color.b, 72),
            );
        }
        let text_color = if entry.enabled {
            Rgba8::new(236, 240, 248, 245)
        } else {
            Rgba8::new(125, 132, 146, 210)
        };
        let scaled_font_height = (v::microfont::FHEIGHT as u32).saturating_mul(2);
        let row_text_y = row.height.saturating_sub(scaled_font_height) / 2;
        push_microfont_menu_text(
            rects,
            row.x
                .saturating_add(super::context_menu::MENU_TEXT_INSET_PX),
            row.y.saturating_add(row_text_y),
            row.width
                .saturating_sub(super::context_menu::MENU_TEXT_INSET_PX),
            entry.label.as_str(),
            text_color,
        );
    }

    let mut stroke = MenuStroke::new(menu.opened_at_ms, now_ms);
    stroke.border(rects, menu_rect, menu.color);
    for index in 1..menu.entries.len() {
        let Some(row) = super::context_menu::entry_rect(menu_rect, index) else {
            break;
        };
        stroke.divider(
            rects,
            row.x.saturating_add(6),
            row.y,
            row.width.saturating_sub(12),
            Rgba8::new(180, 188, 204, 105),
        );
    }
    stroke.finish(rects, menu_rect)
}

fn push_microfont_menu_text(
    rects: &mut Slot4Rects,
    x: u32,
    y: u32,
    width: u32,
    text: &str,
    color: crate::graphics::primitives::Rgba8,
) {
    let text = menu_label_prefix(text, super::context_menu::MENU_RENDER_LABEL_CHARS);
    if text.is_empty() || width == 0 {
        return;
    }

    let width = usize::try_from(width).ok().unwrap_or(0);
    let height = super::CONTEXT_MENU_FONT_HEIGHT;
    let Some(pixel_count) = width.checked_mul(height) else {
        return;
    };
    let mut pixels = vec![0u8; pixel_count];
    if crate::r::services::microfont_mask_service::copy_text_mask(
        &mut pixels,
        width,
        height,
        0,
        0,
        text,
        super::CONTEXT_MENU_FONT_WIDTH,
        height,
    )
    .is_err()
    {
        return;
    }

    for (row, scanline) in pixels.chunks_exact(width).take(height).enumerate() {
        let mut col = 0usize;
        let y = y.saturating_add(u32::try_from(row).unwrap_or(0));
        while col < width {
            if scanline[col] == 0 {
                col = col.saturating_add(1);
                continue;
            }
            let coverage = scanline[col];
            let run_start = col;
            while col < width && scanline[col] == coverage {
                col = col.saturating_add(1);
            }
            push_overlay_rect(
                rects,
                x.saturating_add(u32::try_from(run_start).unwrap_or(0)),
                y,
                u32::try_from(col.saturating_sub(run_start)).unwrap_or(0),
                1,
                crate::graphics::primitives::Rgba8::new(
                    color.r,
                    color.g,
                    color.b,
                    ((u32::from(color.a) * u32::from(coverage) + 127) / 255) as u8,
                ),
            );
        }
    }
}

fn push_microfont_rainbow_menu_text(
    rects: &mut Slot4Rects,
    x: u32,
    y: u32,
    width: u32,
    text: &str,
) {
    let text = menu_label_prefix(text, super::context_menu::MENU_RENDER_LABEL_CHARS);
    if text.is_empty() || width == 0 {
        return;
    }

    let width = usize::try_from(width).ok().unwrap_or(0);
    let height = super::CONTEXT_MENU_FONT_HEIGHT;
    let Some(pixel_count) = width.checked_mul(height) else {
        return;
    };
    let mut pixels = vec![0u8; pixel_count];
    if crate::r::services::microfont_mask_service::copy_text_mask(
        &mut pixels,
        width,
        height,
        0,
        0,
        text,
        super::CONTEXT_MENU_FONT_WIDTH,
        height,
    )
    .is_err()
    {
        return;
    }

    let width_u32 = u32::try_from(width).ok().unwrap_or(0);
    for (row, scanline) in pixels.chunks_exact(width).take(height).enumerate() {
        let mut col = 0usize;
        let y = y.saturating_add(u32::try_from(row).unwrap_or(0));
        while col < width {
            if scanline[col] == 0 {
                col = col.saturating_add(1);
                continue;
            }
            let coverage = scanline[col];
            let run_start = col;
            while col < width && scanline[col] == coverage {
                col = col.saturating_add(1);
            }
            let run_width = col.saturating_sub(run_start);
            let run_midpoint = run_start.saturating_add(run_width / 2);
            let hue = if width_u32 == 0 {
                0
            } else {
                (u32::try_from(run_midpoint).unwrap_or(0).saturating_mul(360))
                    .saturating_div(width_u32)
            };
            let color = rainbow_color(hue);
            push_overlay_rect(
                rects,
                x.saturating_add(u32::try_from(run_start).unwrap_or(0)),
                y,
                u32::try_from(run_width).unwrap_or(0),
                1,
                crate::graphics::primitives::Rgba8::new(color.r, color.g, color.b, coverage),
            );
        }
    }
}

fn rainbow_color(hue: u32) -> crate::graphics::primitives::Rgba8 {
    let hue = hue % 360;
    let c = 255u32;
    let sector = hue / 60;
    let within_sector = hue % 60;
    let two_sector = within_sector.saturating_mul(2);
    let x = {
        let diff = if two_sector >= 60 {
            two_sector.saturating_sub(60)
        } else {
            60u32.saturating_sub(two_sector)
        };
        (c.saturating_mul(60u32.saturating_sub(diff))).saturating_div(60)
    };
    let (r, g, b) = match sector {
        0 => (c, x, 0),
        1 => (x, c, 0),
        2 => (0, c, x),
        3 => (0, x, c),
        4 => (x, 0, c),
        _ => (c, 0, x),
    };
    crate::graphics::primitives::Rgba8::new(r as u8, g as u8, b as u8, 255)
}

fn menu_label_prefix<'a>(text: &'a str, char_limit: usize) -> &'a str {
    if char_limit == 0 {
        return "";
    }
    let mut chars = text.char_indices();
    match chars.nth(char_limit) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// Draw a centered cross in the interior and deliberately morph it into an
/// inward-facing T at every display edge. Each component is clamped separately
/// so the top/left saturation effect is mirrored at the bottom/right, while no
/// cursor rectangle or its damage can extend beyond the scanout.
fn push_software_crosshair(
    rects: &mut Slot4Rects,
    x: u32,
    y: u32,
    screen_w: u32,
    screen_h: u32,
    color: crate::graphics::primitives::Rgba8,
    scale: u32,
) {
    // Scale 0 is the fine cursor: single-pixel lines at default length.
    let stroke = if scale == 0 {
        1
    } else {
        SOFTWARE_CURSOR_STROKE_PX.saturating_mul(scale)
    };
    let scale = scale.max(1);
    let long = SOFTWARE_CURSOR_LONG_PX.saturating_mul(scale);
    let long_before = long / 2;

    push_cursor_rect(
        rects,
        x,
        y,
        stroke / 2,
        long_before,
        stroke,
        long,
        screen_w,
        screen_h,
        color,
    );
    push_cursor_rect(
        rects,
        x,
        y,
        long_before,
        stroke / 2,
        long,
        stroke,
        screen_w,
        screen_h,
        color,
    );
}

#[allow(clippy::too_many_arguments)]
fn push_cursor_rect(
    rects: &mut Slot4Rects,
    center_x: u32,
    center_y: u32,
    pixels_before_x: u32,
    pixels_before_y: u32,
    width: u32,
    height: u32,
    screen_w: u32,
    screen_h: u32,
    color: crate::graphics::primitives::Rgba8,
) {
    let width = width.min(screen_w);
    let height = height.min(screen_h);
    if width == 0 || height == 0 {
        return;
    }
    let x = center_x
        .saturating_sub(pixels_before_x)
        .min(screen_w - width);
    let y = center_y
        .saturating_sub(pixels_before_y)
        .min(screen_h - height);
    push_overlay_rect(rects, x, y, width, height, color);
}

fn push_selection_outline(
    rects: &mut Slot4Rects,
    rect: super::Ui4VisualRect,
    color: crate::graphics::primitives::Rgba8,
) {
    push_rect_border(rects, rect, 1, color);
}

fn push_dock_zone_mask(
    rects: &mut Slot4Rects,
    zone: super::input_broker::Ui4DockZone,
    color: crate::graphics::primitives::Rgba8,
) {
    use super::WindowDockTarget::*;
    // Each band has uniform alpha, so no per-pixel buffer or upload is needed.
    let horizontal = !matches!(zone.target, LeftHalf | RightHalf);
    let extent = if horizontal { zone.rect.height } else { zone.rect.width };
    for position in 0..extent {
        let span = if horizontal {
            super::input_broker::dock_zone_row_span(zone, position)
        } else {
            super::input_broker::dock_zone_column_span(zone, position)
        };
        let Some(span) = span else { continue };
        let reverse = matches!(zone.target, BottomLeft | BottomRight | Collapse | GenericResize | Close | RightHalf);
        let inward = if reverse { extent - 1 - position } else { position };
        // 191/255 = 75%, 89/255 = 35%, linear in distance from the edge.
        let alpha = 191 - (102 * u64::from(inward) / u64::from(extent.saturating_sub(1).max(1))) as u8;
        push_visual_rect(rects, span, crate::graphics::primitives::Rgba8::new(color.r, color.g, color.b, alpha));
    }
}

fn push_visual_rect(
    rects: &mut Slot4Rects,
    rect: super::Ui4VisualRect,
    color: crate::graphics::primitives::Rgba8,
) {
    push_overlay_rect(rects, rect.x, rect.y, rect.width, rect.height, color);
}

fn clip_visual_rect(
    rect: super::Ui4VisualRect,
    screen_width: u32,
    screen_height: u32,
) -> Option<super::Ui4VisualRect> {
    let right = rect.x.saturating_add(rect.width).min(screen_width);
    let bottom = rect.y.saturating_add(rect.height).min(screen_height);
    (right > rect.x && bottom > rect.y).then_some(super::Ui4VisualRect {
        x: rect.x,
        y: rect.y,
        width: right.saturating_sub(rect.x),
        height: bottom.saturating_sub(rect.y),
    })
}

fn push_rect_border(
    rects: &mut Slot4Rects,
    rect: super::Ui4VisualRect,
    thickness: u32,
    color: crate::graphics::primitives::Rgba8,
) {
    for part in rect_border_parts(rect, thickness) {
        push_visual_rect(rects, part, color);
    }
}

pub(super) fn rect_border_parts(
    rect: super::Ui4VisualRect,
    thickness: u32,
) -> [super::Ui4VisualRect; 4] {
    let thickness = thickness.min(rect.width).min(rect.height);

    // Partition the border instead of overlapping its four corners. Damage
    // regions conservatively union overlapping rectangles into their bounding
    // box; overlapping border pieces would therefore turn a thin outline into
    // full-rectangle damage on every resize or selection movement.
    let top_height = thickness;
    let bottom_height = thickness.min(rect.height.saturating_sub(top_height));
    let middle_y = rect.y.saturating_add(top_height);
    let middle_height = rect
        .height
        .saturating_sub(top_height)
        .saturating_sub(bottom_height);
    let left_width = thickness;
    let right_width = thickness.min(rect.width.saturating_sub(left_width));

    [
        super::Ui4VisualRect { height: top_height, ..rect },
        super::Ui4VisualRect {
            y: rect.y.saturating_add(rect.height.saturating_sub(bottom_height)),
            height: bottom_height,
            ..rect
        },
        super::Ui4VisualRect { x: rect.x, y: middle_y, width: left_width, height: middle_height },
        super::Ui4VisualRect {
            x: rect.x.saturating_add(rect.width.saturating_sub(right_width)),
            y: middle_y,
            width: right_width,
            height: middle_height,
        },
    ]
}

fn push_overlay_rect(
    rects: &mut Slot4Rects,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    color: crate::graphics::primitives::Rgba8,
) {
    if width == 0 || height == 0 {
        return;
    }
    rects.push(crate::intel::LiveOverlayRect::new(
        x, y, width, height, color,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::primitives::Rgba8;
    use alloc::sync::Arc;

    const TEST_SCREEN_W: u32 = 100;
    const TEST_SCREEN_H: u32 = 80;

    fn test_cursor_rects(x: u32, y: u32) -> Slot4Rects {
        let mut rects = Slot4Rects::new();
        push_software_crosshair(
            &mut rects,
            x,
            y,
            TEST_SCREEN_W,
            TEST_SCREEN_H,
            Rgba8::new(255, 0, 0, 255),
            1,
        );
        rects
    }

    fn test_window_stamp(
        id: u32,
        publish_serial: u64,
        revision: u64,
        x: i32,
        opacity: u8,
    ) -> Slot4WindowStamp {
        Slot4WindowStamp {
            id: super::super::WindowId::from_raw(id).unwrap(),
            frame: super::super::FrameHandle::from_raw(id as u64).unwrap(),
            publish_serial,
            revision,
            placement: super::super::WindowPlacement {
                x,
                y: 20,
                width: 40,
                height: 30,
                z: 100,
                opacity,
                visible: true,
            },
        }
    }

    #[test]
    fn slot4_rect_storage_grows_past_the_legacy_high_dpi_limit() {
        let mut rects = Slot4Rects::new();
        let color = Rgba8::new(118, 124, 136, DOCK_FIELD_ALPHA);
        for x in 0..4_096 {
            push_overlay_rect(&mut rects, x, 0, 1, 1, color);
        }
        assert_eq!(rects.len(), 4_096);
    }

    #[test]
    fn creeping_dash_damages_only_its_removed_and_added_pixel_strips() {
        let color=Rgba8::new(255,255,255,128);
        let old=crate::intel::LiveOverlayRect::new(10,20,8,3,color);
        let new=crate::intel::LiveOverlayRect::new(11,20,8,3,color);
        let damage=changed_rect_damage(&[old],&[new]);
        assert_eq!(damage.rects().len(),2);
        assert_eq!(damage.rects().iter().map(|r|r.width*r.height).sum::<u32>(),6);
        assert!(damage.rects().iter().all(|r|r.width==1 && (r.x==10 || r.x==18)));
    }

    #[test]
    fn distant_cursor_damage_stays_disjoint() {
        let white = Rgba8::new(255, 255, 255, 255);
        let previous = [crate::intel::LiveOverlayRect::new(10, 20, 5, 27, white)];
        let current = [crate::intel::LiveOverlayRect::new(2_000, 900, 5, 27, white)];
        let damage = changed_rect_damage(&previous, &current);
        assert_eq!(damage.len(), 2);
        assert!(
            damage
                .rects()
                .contains(&crate::intel::CompositionDamageRect::new(10, 20, 5, 27))
        );
        assert!(
            damage
                .rects()
                .contains(&crate::intel::CompositionDamageRect::new(2_000, 900, 5, 27))
        );
    }

    #[test]
    fn interaction_window_damage_tracks_publish_move_and_removal() {
        let first = test_window_stamp(1, 1, 1, 10, u8::MAX);
        let published = test_window_stamp(1, 2, 2, 10, u8::MAX);
        let moved = test_window_stamp(1, 2, 3, 100, 128);

        let mut damage = crate::intel::CompositionDamageRegion::EMPTY;
        add_changed_window_damage(&mut damage, &[], &[first]);
        assert_eq!(
            damage.bounding_rect(),
            Some(crate::intel::CompositionDamageRect::new(10, 20, 40, 30))
        );

        let mut damage = crate::intel::CompositionDamageRegion::EMPTY;
        add_changed_window_damage(&mut damage, &[first], &[published]);
        assert_eq!(
            damage.bounding_rect(),
            Some(crate::intel::CompositionDamageRect::new(10, 20, 40, 30))
        );

        let mut damage = crate::intel::CompositionDamageRegion::EMPTY;
        add_changed_window_damage(&mut damage, &[published], &[moved]);
        assert_eq!(damage.len(), 2);
        assert_eq!(
            damage.bounding_rect(),
            Some(crate::intel::CompositionDamageRect::new(10, 20, 130, 30))
        );

        let mut damage = crate::intel::CompositionDamageRegion::EMPTY;
        add_changed_window_damage(&mut damage, &[moved], &[]);
        assert_eq!(
            damage.bounding_rect(),
            Some(crate::intel::CompositionDamageRect::new(100, 20, 40, 30))
        );
    }

    #[test]
    fn unchanged_interaction_window_adds_no_damage() {
        let window = test_window_stamp(1, 7, 11, 10, 200);
        let mut damage = crate::intel::CompositionDamageRegion::EMPTY;
        add_changed_window_damage(&mut damage, &[window], &[window]);
        assert!(damage.is_empty());
    }

    #[test]
    fn software_cursor_shape_is_mirrored_at_opposite_edges() {
        let left = test_cursor_rects(0, TEST_SCREEN_H / 2);
        let right = test_cursor_rects(TEST_SCREEN_W - 1, TEST_SCREEN_H / 2);
        let top = test_cursor_rects(TEST_SCREEN_W / 2, 0);
        let bottom = test_cursor_rects(TEST_SCREEN_W / 2, TEST_SCREEN_H - 1);

        assert_eq!(left.len(), 2);
        assert_eq!(right.len(), left.len());
        assert_eq!(top.len(), 2);
        assert_eq!(bottom.len(), top.len());
        for (left, right) in left.iter().zip(&right) {
            assert_eq!(right.x, TEST_SCREEN_W - left.x - left.width);
            assert_eq!(right.y, left.y);
            assert_eq!(right.width, left.width);
            assert_eq!(right.height, left.height);
        }
        for (top, bottom) in top.iter().zip(&bottom) {
            assert_eq!(bottom.x, top.x);
            assert_eq!(bottom.y, TEST_SCREEN_H - top.y - top.height);
            assert_eq!(bottom.width, top.width);
            assert_eq!(bottom.height, top.height);
        }
    }

    #[test]
    fn software_cursor_remains_centered_away_from_edges() {
        let rects = test_cursor_rects(50, 40);
        let expected = [
            (48, 27, SOFTWARE_CURSOR_STROKE_PX, SOFTWARE_CURSOR_LONG_PX),
            (37, 38, SOFTWARE_CURSOR_LONG_PX, SOFTWARE_CURSOR_STROKE_PX),
        ];

        assert_eq!(rects.len(), expected.len());
        for (rect, (x, y, width, height)) in rects.iter().zip(expected) {
            assert_eq!(
                (rect.x, rect.y, rect.width, rect.height),
                (x, y, width, height)
            );
            assert_eq!(rect.color, Rgba8::new(255, 0, 0, 255));
        }
    }

    #[test]
    fn cell_outline_cursor_uses_the_route_color_on_slot_four() {
        let color = Rgba8::new(17, 91, 203, 255);
        let visual = super::super::input_broker::Ui4SoftwareCursorVisual {
            drag_preview: None,
            x: 10,
            y: 20,
            color,
            text_color: None,
            interactive: true,
            glyph: None,
            icon: super::super::Ui4CursorIcon::CellOutline,
            custom_cursor: None,
            stepped_cell: Some(super::super::Ui4VisualRect {
                x: 10,
                y: 20,
                width: 15,
                height: 26,
            }),
            context_menu: None,
            selection: None,
            dock_fields_visible: false,
            spirit_dock_circle: None,
            dock_preview: None,
        };
        let mut rects = Slot4Rects::new();
        push_software_cursor_visual(&mut rects, &visual, TEST_SCREEN_W, TEST_SCREEN_H);

        assert_eq!(rects.len(), 4);
        assert!(rects.iter().all(|rect| rect.color == color));
        assert_eq!(
            (rects[0].x, rects[0].y, rects[0].width, rects[0].height),
            (10, 20, 15, 3)
        );
        assert_eq!(
            (rects[1].x, rects[1].y, rects[1].width, rects[1].height),
            (10, 43, 15, 3)
        );
    }

    #[test]
    fn moving_glyph_damages_old_and_new_label_bounds() {
        let make_scene = |x: u32| {
            let mut scene = Slot4Scene::new();
            let color = Rgba8::new(50, 100, 255, 255);
            scene.rects.push(crate::intel::LiveOverlayRect::new(1, 1, 1, 1, color));
            let start = scene.rects.len();
            for y in (10..42).step_by(2) {
                for dx in (0..64).step_by(2) {
                    scene.rects.push(crate::intel::LiveOverlayRect::new(x + dx, y, 1, 1, color));
                }
            }
            scene.glyphs.push(start..scene.rects.len());
            scene
        };
        let before = make_scene(100);
        assert!(changed_scene_damage(&before, &make_scene(100)).is_empty());
        let after = make_scene(106);
        let damage = changed_scene_damage(&before, &after);
        assert_eq!(damage.rects(), &[crate::intel::CompositionDamageRect::new(100, 10, 69, 31)]);
        let mut without_label = Slot4Scene::new();
        without_label.rects.push(crate::intel::LiveOverlayRect::new(1, 1, 1, 1, before.rects[0].color));
        assert_eq!(
            changed_scene_damage(&before, &without_label).rects(),
            &[crate::intel::CompositionDamageRect::new(100, 10, 63, 31)],
        );
    }

    #[test]
    fn glyph_cursor_centers_and_clips_prepared_runs_on_slot_four() {
        use crate::r::services::mouse_motion_service::{MouseControlGlyph, MouseControlGlyphRun};
        let glyph = MouseControlGlyph {
            text: Arc::from("§"), prefix_width: 4, width: 4, height: 4,
            runs: Arc::from(alloc::vec![
                MouseControlGlyphRun { x: 0, y: 0, width: 4, coverage: 255, rgb: None },
                MouseControlGlyphRun { x: 0, y: 2, width: 4, coverage: 128, rgb: None },
                MouseControlGlyphRun { x: 0, y: 3, width: 4, coverage: 255, rgb: None },
            ].into_boxed_slice()),
        };
        let mut rects = Slot4Rects::new();
        push_cursor_glyph(&mut rects, 1, 1, &glyph, Rgba8::new(0, 0, 0, 255), 2, 2);
        assert_eq!(rects.len(), 1);
        assert_eq!((rects[0].x, rects[0].y, rects[0].width, rects[0].height), (0, 1, 2, 1));
        assert_eq!(rects[0].color, Rgba8::new(0, 0, 0, 128));
    }

    #[test]
    fn glyph_recolor_only_changes_coverage_modulated_tint() {
        use crate::r::services::mouse_motion_service::{MouseControlGlyph, MouseControlGlyphRun};
        let glyph = MouseControlGlyph {
            text: Arc::from("§"), prefix_width: 2, width: 2, height: 2,
            runs: Arc::from(alloc::vec![MouseControlGlyphRun { x: 0, y: 0, width: 2, coverage: 128, rgb: None }].into_boxed_slice()),
        };
        for color in [Rgba8::new(0, 0, 0, 255), Rgba8::new(0, 160, 255, 255),
            Rgba8::new(0, 220, 120, 255), Rgba8::new(255, 0, 0, 255),
            Rgba8::new(255, 170, 0, 255), Rgba8::new(255, 255, 255, 255)] {
            let mut rects = Slot4Rects::new();
            push_cursor_glyph(&mut rects, 5, 5, &glyph, color, 10, 10);
            assert_eq!(rects.len(), 1);
            assert_eq!(rects[0].color, Rgba8::new(color.r, color.g, color.b, 128));
        }
    }

    #[test]
    fn text_cursor_recolor_keeps_nickname_rects_and_damage_outside_it_unchanged() {
        use crate::r::services::mouse_motion_service::{MouseControlGlyph, MouseControlGlyphRun};
        let neutral = Rgba8::new(0, 0, 0, 255);
        let glyph = MouseControlGlyph {
            text: Arc::from("§Joker"), prefix_width: 2, width: 12, height: 2,
            runs: Arc::from(alloc::vec![
                MouseControlGlyphRun { x: 0, y: 0, width: 2, coverage: 255, rgb: None },
                MouseControlGlyphRun { x: 0, y: 1, width: 2, coverage: 128, rgb: None },
                MouseControlGlyphRun { x: 2, y: 0, width: 10, coverage: 255, rgb: None },
                MouseControlGlyphRun { x: 2, y: 1, width: 10, coverage: 128, rgb: None },
            ].into_boxed_slice()),
        };
        let mut previous = Slot4Rects::new();
        push_cursor_text(&mut previous, 200, 100, &glyph,
            Rgba8::new(0, 0, 0, 255), neutral, 800, 600);
        let mut current = Slot4Rects::new();
        push_cursor_text(&mut current, 200, 100, &glyph,
            Rgba8::new(0, 160, 255, 255), neutral, 800, 600);
        assert_eq!(previous.len(), current.len());
        let nickname_left = 200 - u32::from(glyph.width / 2)
            + u32::from(glyph.prefix_width);
        let mut nickname_rects = 0;
        for (old, new) in previous.iter().zip(&current) {
            if old.x >= nickname_left {
                nickname_rects += 1;
                assert!(overlay_rect_eq(old, new));
                assert_eq!((new.color.r, new.color.g, new.color.b),
                    (neutral.r, neutral.g, neutral.b));
            }
        }
        assert!(nickname_rects != 0);
        let damage = changed_rect_damage(&previous, &current);
        assert!(!damage.is_empty());
        assert!(damage.rects().iter().all(|rect| rect.x + rect.width <= nickname_left));
    }

    #[test]
    fn custom_cursor_uses_precomputed_runs_and_clips_its_hotspot_origin() {
        let red = Rgba8::new(200, 10, 20, 255);
        let green = Rgba8::new(10, 200, 20, 128);
        let image = Arc::new(super::super::Ui4CursorImage {
            width: 4,
            height: 2,
            hotspot_x: 1,
            hotspot_y: 1,
            rgba: Arc::from(
                alloc::vec![
                    200, 10, 20, 255, 200, 10, 20, 255, 0, 0, 0, 0, 1, 2, 3, 255, 0, 0, 0, 0, 10,
                    200, 20, 128, 10, 200, 20, 128, 0, 0, 0, 0,
                ]
                .into_boxed_slice(),
            ),
            row_runs: Arc::from(
                alloc::vec![
                    super::super::Ui4CursorRowRun {
                        row: 0,
                        column: 0,
                        width: 2,
                        color: red,
                    },
                    super::super::Ui4CursorRowRun {
                        row: 0,
                        column: 3,
                        width: 1,
                        color: Rgba8::new(1, 2, 3, 255),
                    },
                    super::super::Ui4CursorRowRun {
                        row: 1,
                        column: 1,
                        width: 2,
                        color: green,
                    },
                ]
                .into_boxed_slice(),
            ),
        });
        let visual = super::super::input_broker::Ui4SoftwareCursorVisual {
            drag_preview: None,
            x: 1,
            y: 1,
            color: Rgba8::new(0, 0, 0, 0),
            text_color: None,
            interactive: true,
            glyph: None,
            icon: super::super::Ui4CursorIcon::Custom,
            custom_cursor: Some(image),
            stepped_cell: None,
            context_menu: None,
            selection: None,
            dock_fields_visible: false,
            spirit_dock_circle: None,
            dock_preview: None,
        };
        let mut rects = Slot4Rects::new();
        push_software_cursor_visual(&mut rects, &visual, 3, 2);

        assert_eq!(rects.len(), 2);
        assert_eq!(
            (rects[0].x, rects[0].y, rects[0].width, rects[0].height),
            (0, 0, 2, 1)
        );
        assert_eq!(rects[0].color, red);
        assert_eq!(
            (rects[1].x, rects[1].y, rects[1].width, rects[1].height),
            (1, 1, 2, 1)
        );
        assert_eq!(rects[1].color, green);
    }

    #[test]
    fn fat_software_cursor_is_three_times_the_normal_dimensions() {
        let mut rects = Slot4Rects::new();
        push_software_crosshair(
            &mut rects,
            150,
            150,
            300,
            300,
            Rgba8::new(255, 0, 0, 255),
            3,
        );

        let expected = [(143, 110, 15, 81), (110, 143, 81, 15)];
        assert_eq!(rects.len(), expected.len());
        for (rect, (x, y, width, height)) in rects.iter().zip(expected) {
            assert_eq!(
                (rect.x, rect.y, rect.width, rect.height),
                (x, y, width, height)
            );
        }
    }

    #[test]
    fn software_cursor_rects_stay_inside_every_corner() {
        for (x, y) in [
            (0, 0),
            (TEST_SCREEN_W - 1, 0),
            (0, TEST_SCREEN_H - 1),
            (TEST_SCREEN_W - 1, TEST_SCREEN_H - 1),
        ] {
            let rects = test_cursor_rects(x, y);
            assert_eq!(rects.len(), 2);
            for rect in rects {
                assert!(rect.x.saturating_add(rect.width) <= TEST_SCREEN_W);
                assert!(rect.y.saturating_add(rect.height) <= TEST_SCREEN_H);
            }
        }
    }

    #[test]
    fn selection_outline_is_one_pixel_and_non_overlapping() {
        let mut rects = Slot4Rects::new();
        push_selection_outline(
            &mut rects,
            super::super::Ui4VisualRect {
                x: 10,
                y: 20,
                width: 30,
                height: 20,
            },
            Rgba8::new(255, 0, 0, 255),
        );

        let expected = [
            (10, 20, 30, 1),
            (10, 39, 30, 1),
            (10, 21, 1, 18),
            (39, 21, 1, 18),
        ];
        assert_eq!(rects.len(), expected.len());
        for (rect, expected) in rects.iter().zip(expected) {
            assert_eq!((rect.x, rect.y, rect.width, rect.height), expected);
        }
        for left in 0..rects.len() {
            for right in left + 1..rects.len() {
                let left = &rects[left];
                let right = &rects[right];
                let left_right = left.x.saturating_add(left.width);
                let left_bottom = left.y.saturating_add(left.height);
                let right_right = right.x.saturating_add(right.width);
                let right_bottom = right.y.saturating_add(right.height);
                assert!(
                    left_right <= right.x
                        || right_right <= left.x
                        || left_bottom <= right.y
                        || right_bottom <= left.y
                );
            }
        }
    }

    #[test]
    fn one_pixel_high_border_is_not_emitted_four_times() {
        let mut rects = Slot4Rects::new();
        push_rect_border(
            &mut rects,
            super::super::Ui4VisualRect {
                x: 4,
                y: 7,
                width: 23,
                height: 1,
            },
            1,
            Rgba8::new(255, 0, 0, 255),
        );

        assert_eq!(rects.len(), 1);
        assert_eq!(
            (rects[0].x, rects[0].y, rects[0].width, rects[0].height),
            (4, 7, 23, 1)
        );
    }
}
