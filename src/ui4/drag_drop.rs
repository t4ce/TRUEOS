//! Cursor-scoped, copied drag payloads and previews. Apps never own slot 4.
use super::{CursorFrameKey, Ui4CursorSource, WindowOwner};
use alloc::{sync::Arc, vec, vec::Vec};

pub(crate) const MAX_LABEL_BYTES: usize = 256;
pub(crate) const MAX_PAYLOAD_BYTES: usize = 3072;
const MAX_DRAGS: usize = 32;
const MAX_DROPS: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DragPreview {
    pub width: u32,
    pub height: u32,
    /// Native atlas row runs (x, y, length, coverage), cached at final size.
    pub runs: Vec<(u32, u32, u32, u8)>,
}

// Keep the small overlay's existing 12×22 cell size without first reducing
// native coverage to a 6×11 binary bitmap and then enlarging it.
const PREVIEW_CELL_WIDTH: usize = v::microfont::FWIDTH * 2;
const PREVIEW_CELL_HEIGHT: usize = v::microfont::FHEIGHT * 2;

fn preview(label: &str) -> Option<Arc<DragPreview>> {
    // Apps compose their own labels, including optional text frames. Keep
    // multiline rasterization bounded independently of the payload format.
    let lines: Vec<alloc::string::String> = label.split('\n').take(8)
        .map(|line| line.chars().take(48).collect()).collect();
    let width = (lines.iter().map(|line| line.chars().count()).max().unwrap_or(1).max(1)
        * PREVIEW_CELL_WIDTH) as u32;
    let height = (lines.len().max(1) * PREVIEW_CELL_HEIGHT) as u32;
    let mut pixels = vec![0u8; width as usize * height as usize];
    for (row, text) in lines.iter().enumerate() {
        crate::r::services::microfont_mask_service::copy_text_mask(
            &mut pixels, width as usize, height as usize, 0, row * PREVIEW_CELL_HEIGHT,
            text, PREVIEW_CELL_WIDTH, PREVIEW_CELL_HEIGHT).ok()?;
    }
    let mut runs = Vec::new();
    for (y, row) in pixels.chunks_exact(width as usize).enumerate() {
        let mut x = 0;
        while x < row.len() {
            if row[x] == 0 {
                x += 1;
                continue;
            }
            let start = x;
            let coverage = row[x];
            while x < row.len() && row[x] == coverage {
                x += 1;
            }
            runs.push((start as u32, y as u32, (x - start) as u32, coverage));
        }
    }
    Some(Arc::new(DragPreview {
        width,
        height,
        runs,
    }))
}

struct Drag {
    token: i32,
    producer: WindowOwner,
    origin: CursorFrameKey,
    source: Ui4CursorSource,
    preview: Arc<DragPreview>,
    kind: u32,
    data: Vec<u8>,
    authority: Option<super::spirit_access::InputStamp>,
    codex_target: Option<crate::r::services::codex_input_service::Target>,
}
struct Drop {
    recipient: WindowOwner,
    target: CursorFrameKey,
    kind: u32,
    x: i32,
    y: i32,
    data: Vec<u8>,
}
struct Registry {
    next_token: i32,
    drags: Vec<Drag>,
    drops: Vec<Drop>,
    completed: Vec<(WindowOwner, i32, CursorFrameKey, bool)>,
}
impl Registry {
    const fn new() -> Self {
        Self {
            next_token: 0,
            drags: Vec::new(),
            drops: Vec::new(),
            completed: Vec::new(),
        }
    }
    fn begin(
        &mut self,
        producer: WindowOwner,
        origin: CursorFrameKey,
        source: Ui4CursorSource,
        kind: u32,
        label: &str,
        data: &[u8],
    ) -> Result<i32, i32> {
        if label.is_empty()
            || label.len() > MAX_LABEL_BYTES
            || label.chars().any(|ch| ch.is_control() && ch != '\n')
            || data.len() > MAX_PAYLOAD_BYTES
        {
            return Err(-1);
        }
        if self.drags.iter().any(|drag| drag.source == source)
            || self.drags.len() >= MAX_DRAGS
            || self.drags.len() + self.completed.len() >= 64
        {
            return Err(-5);
        }
        // If the shared atlas is unavailable, reject the floating preview so
        // the app retains its normal terminal preview. No alternate font.
        let preview = preview(label).ok_or(-5)?;
        self.next_token = self.next_token.checked_add(1).ok_or(-4)?;
        let token = self.next_token;
        self.drags.push(Drag {
            token,
            producer,
            origin,
            source,
            preview,
            kind,
            data: data.to_vec(),
            authority: None,
            codex_target: None,
        });
        Ok(token)
    }
    fn cancel(&mut self, producer: WindowOwner, token: i32) -> bool {
        self.drags
            .retain(|drag| drag.producer != producer || drag.token != token);
        if let Some(index) = self
            .completed
            .iter()
            .position(|entry| entry.0 == producer && entry.1 == token)
        {
            return self.completed.remove(index).3;
        }
        false
    }
    fn finish(
        &mut self,
        source: Ui4CursorSource,
        target: Option<(WindowOwner, CursorFrameKey, i32, i32)>,
    ) {
        let Some(index) = self.drags.iter().position(|drag| drag.source == source) else {
            return;
        };
        let drag = self.drags.remove(index);
        let cross_frame = target.is_some_and(|(_, frame, _, _)| frame != drag.origin);
        self.completed
            .push((drag.producer, drag.token, drag.origin, cross_frame));
        if let Some((recipient, target, x, y)) = target {
            // Local drops keep the app's existing handler; only cross-frame
            // drops enter the receiving frame's mailbox.
            if target == drag.origin {
                return;
            }
            if self.drops.len() == MAX_DROPS {
                self.drops.remove(0);
            }
            self.drops.push(Drop {
                recipient,
                target,
                kind: drag.kind,
                x,
                y,
                data: drag.data,
            });
        }
    }
    fn take(
        &mut self,
        recipient: WindowOwner,
        target: CursorFrameKey,
        out: &mut [u8],
    ) -> Result<usize, i32> {
        let Some(index) = self
            .drops
            .iter()
            .position(|drop| drop.recipient == recipient && drop.target == target)
        else {
            return Ok(0);
        };
        let drop = &self.drops[index];
        let len = 16 + drop.data.len();
        if out.len() < len {
            return Err(-4);
        }
        out[..4].copy_from_slice(&drop.kind.to_le_bytes());
        out[4..8].copy_from_slice(&drop.x.to_le_bytes());
        out[8..12].copy_from_slice(&drop.y.to_le_bytes());
        out[12..16].copy_from_slice(&(drop.data.len() as u32).to_le_bytes());
        out[16..len].copy_from_slice(&drop.data);
        self.drops.remove(index);
        Ok(len)
    }
    fn release_owner(&mut self, owner: WindowOwner) {
        self.drags
            .retain(|drag| drag.producer != owner && drag.origin.owner != owner);
        self.drops
            .retain(|drop| drop.recipient != owner && drop.target.owner != owner);
        self.completed.retain(|entry| entry.0 != owner);
    }
}
static REGISTRY: spin::Mutex<Registry> = spin::Mutex::new(Registry::new());

pub(crate) fn begin(
    producer: WindowOwner,
    origin: CursorFrameKey,
    source: Ui4CursorSource,
    kind: u32,
    label: &str,
    data: &[u8],
) -> Result<i32, i32> {
    let authority = super::spirit_access::stamp_cursor(source, origin).ok_or(-5)?;
    let codex_target = (kind == v::vdrag::PATH_LIST_V1)
        .then(live_codex_target).flatten();
    let token = {
        let mut registry = REGISTRY.lock();
        let token = registry.begin(producer, origin, source, kind, label, data)?;
        let drag = registry.drags.last_mut().ok_or(-5)?;
        drag.authority = Some(authority);
        drag.codex_target = codex_target;
        token
    };
    super::input_broker::claim_drag_gesture(source);
    super::input_broker::notify_slot4_visual_change();
    Ok(token)
}
pub(crate) fn cancel(producer: WindowOwner, token: i32) -> bool {
    let dropped_elsewhere = REGISTRY.lock().cancel(producer, token);
    super::input_broker::notify_slot4_visual_change();
    dropped_elsewhere
}
pub(crate) fn cursor_preview(source: Ui4CursorSource) -> Option<Arc<DragPreview>> {
    REGISTRY
        .lock()
        .drags
        .iter()
        .find(|drag| drag.source == source)
        .map(|drag| drag.preview.clone())
}

fn live_codex_target() -> Option<crate::r::services::codex_input_service::Target> {
    use crate::r::services::codex_input_service as codex;
    codex::current_target().filter(codex::is_target_live)
}

pub(super) fn codex_receiver_ready() -> bool { live_codex_target().is_some() }

fn codex_reference_target(drag: &Drag) -> Option<crate::r::services::codex_input_service::Target> {
    let target = drag.codex_target?;
    (drag.kind == v::vdrag::PATH_LIST_V1
        && super::spirit_access::cursor_is_human(drag.source)
        && drag.authority.is_some_and(|authority| super::spirit_access::stamp_valid(authority, drag.origin))
        && live_codex_target() == Some(target)).then_some(target)
}

/// The receiver and source grant are captured at drag admission. A replacement
/// conversation or a renewed grant cannot acquire an older reference gesture.
pub(super) fn codex_reference_drag(source: Ui4CursorSource) -> bool {
    REGISTRY.lock().drags.iter().find(|drag| drag.source == source)
        .and_then(codex_reference_target).is_some()
}
pub(crate) fn pointer_released(
    source: Ui4CursorSource,
    target: Option<(WindowOwner, CursorFrameKey, i32, i32)>,
) {
    let mut registry = REGISTRY.lock();
    let allowed = registry.drags.iter().find(|drag| drag.source == source)
        .is_some_and(|drag| drag.authority.is_some_and(|stamp| super::spirit_access::stamp_valid(stamp, drag.origin)));
    let target = target.filter(|(_, frame, _, _)| allowed
        && super::spirit_access::cursor_target_allowed(source, *frame));
    registry.finish(source, target);
    drop(registry);
    super::input_broker::notify_slot4_visual_change();
}
/// Called only on a primary release. Acceptance transfers the copied payload
/// to the native prompt, and suppresses the producer's local drop action.
pub(crate) fn release_to_codex(source: Ui4CursorSource, anchor: (u32, u32)) -> bool {
    let mut registry = REGISTRY.lock();
    let Some(index) = registry.drags.iter().position(|drag| drag.source == source) else {
        return false;
    };
    let drag = &registry.drags[index];
    let Some(target) = codex_reference_target(drag) else { return false; };
    if !super::codex_prompt::request_attachments(source, anchor, target, &drag.data, drag.preview.clone())
    {
        return false;
    }
    let drag = registry.drags.remove(index);
    registry.completed.push((drag.producer, drag.token, drag.origin, true));
    super::input_broker::notify_slot4_visual_change();
    true
}

pub(crate) fn take(
    recipient: WindowOwner,
    target: CursorFrameKey,
    out: &mut [u8],
) -> Result<usize, i32> {
    REGISTRY.lock().take(recipient, target, out)
}
pub(crate) fn release_owner(owner: WindowOwner) {
    REGISTRY.lock().release_owner(owner);
    super::input_broker::notify_slot4_visual_change();
}
pub(crate) fn release_terminal(owner: WindowOwner, window: super::WindowId) {
    let mut registry = REGISTRY.lock();
    registry
        .drags
        .retain(|drag| drag.producer != owner || drag.origin.window != window);
    registry
        .drops
        .retain(|drop| drop.recipient != owner || drop.target.window != window);
    registry
        .completed
        .retain(|entry| entry.0 != owner || entry.2.window != window);
    drop(registry);
    super::input_broker::notify_slot4_visual_change();
}
pub(crate) fn frame_closed(frame: CursorFrameKey) {
    let mut registry = REGISTRY.lock();
    registry.drags.retain(|drag| drag.origin != frame);
    registry.drops.retain(|drop| drop.target != frame);
    registry.completed.retain(|entry| entry.2 != frame);
    drop(registry);
    super::input_broker::notify_slot4_visual_change();
}
pub(crate) fn cursor_retired(source: Ui4CursorSource) {
    pointer_released(source, None);
}

pub(crate) fn recipient(frame: CursorFrameKey) -> WindowOwner {
    if frame.owner == WindowOwner::SHELL3_SERVICE {
        if let Some(vm) = crate::shell3::tui::vm_for_window(frame.window) {
            return WindowOwner::Vm(vm);
        }
    }
    frame.owner
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(vm: u8, id: u32) -> CursorFrameKey {
        CursorFrameKey::new(WindowOwner::Vm(vm), super::super::WindowId::from_raw(id).unwrap())
    }
    fn source(id: u32) -> Ui4CursorSource {
        Ui4CursorSource {
            controller_id: id,
            slot_id: 1,
            ep_target: 1,
            hid_kind: 1,
        }
    }

    #[test]
    fn each_cursor_owns_one_drag_and_another_owner_cannot_cancel_it() {
        let mut r = Registry::new();
        let owner = WindowOwner::Vm(1);
        let a = r
            .begin(owner, frame(1, 1), source(1), 9, "hello", b"payload")
            .unwrap();
        assert_eq!(r.begin(WindowOwner::Vm(2), frame(2, 2), source(1), 9, "other", b""), Err(-5));
        let b = r
            .begin(WindowOwner::Vm(2), frame(2, 2), source(2), 9, "other", b"")
            .unwrap();
        assert!(!r.cancel(WindowOwner::Vm(2), a));
        assert_eq!(r.drags.len(), 2);
        r.cancel(owner, a);
        assert_eq!(r.drags.len(), 1);
        assert_eq!(r.drags[0].token, b);
    }
    #[test]
    fn copied_payload_is_delivered_once_to_the_exact_receiving_frame() {
        let mut r = Registry::new();
        let mut bytes = b"copied".to_vec();
        let token = r
            .begin(WindowOwner::Vm(1), frame(1, 1), source(1), 9, "hello", &bytes)
            .unwrap();
        bytes.fill(0);
        r.finish(source(1), Some((WindowOwner::Vm(2), frame(2, 2), 100, 20)));
        assert!(r.drags.is_empty());
        let mut out = [0u8; 32];
        assert_eq!(r.take(WindowOwner::Vm(3), frame(2, 2), &mut out), Ok(0));
        assert_eq!(r.take(WindowOwner::Vm(2), frame(2, 3), &mut out), Ok(0));
        assert_eq!(r.take(WindowOwner::Vm(2), frame(2, 2), &mut out[..16]), Err(-4));
        assert_eq!(r.take(WindowOwner::Vm(2), frame(2, 2), &mut out), Ok(22));
        assert_eq!(&out[16..22], b"copied");
        assert_eq!(u32::from_le_bytes(out[..4].try_into().unwrap()), 9);
        assert_eq!(i32::from_le_bytes(out[4..8].try_into().unwrap()), 100);
        assert_eq!(r.take(WindowOwner::Vm(2), frame(2, 2), &mut out), Ok(0));
        // Source learns the drop was external even after the receiver read it.
        assert!(r.cancel(WindowOwner::Vm(1), token));
    }
    #[test]
    fn local_drop_and_desktop_release_leave_local_app_behavior_intact() {
        let mut r = Registry::new();
        let token = r
            .begin(WindowOwner::Vm(1), frame(1, 1), source(1), 1, "hello", b"payload")
            .unwrap();
        r.finish(source(1), Some((WindowOwner::Vm(1), frame(1, 1), 10, 20)));
        assert!(r.drops.is_empty());
        assert!(!r.cancel(WindowOwner::Vm(1), token));
        let token = r
            .begin(WindowOwner::Vm(1), frame(1, 1), source(1), 1, "hello", b"payload")
            .unwrap();
        r.finish(source(1), None);
        assert!(r.drags.is_empty());
        assert!(!r.cancel(WindowOwner::Vm(1), token));
    }
    #[test]
    fn owner_shutdown_and_limits_do_not_leave_previews_or_unbounded_mailboxes() {
        let mut r = Registry::new();
        assert_eq!(
            r.begin(WindowOwner::Vm(1), frame(1, 1), source(1), 1, "bad\tlabel", b""),
            Err(-1)
        );
        assert_eq!(
            r.begin(
                WindowOwner::Vm(1),
                frame(1, 1),
                source(1),
                1,
                "label",
                &vec![0; MAX_PAYLOAD_BYTES + 1]
            ),
            Err(-1)
        );
        for _ in 0..100 {
            let token = r
                .begin(WindowOwner::Vm(1), frame(1, 1), source(1), 1, "label", b"x")
                .unwrap();
            r.finish(source(1), Some((WindowOwner::Vm(2), frame(2, 2), 0, 0)));
            assert!(r.cancel(WindowOwner::Vm(1), token));
        }
        assert_eq!(r.drops.len(), MAX_DROPS);
        for _ in 0..64 {
            r.begin(WindowOwner::Vm(1), frame(1, 1), source(1), 1, "label", b"x")
                .unwrap();
            r.finish(source(1), None);
        }
        assert_eq!(r.completed.len(), 64);
        assert_eq!(r.begin(WindowOwner::Vm(1), frame(1, 1), source(1), 1, "label", b"x"), Err(-5));
        r.release_owner(WindowOwner::Vm(1));
        r.release_owner(WindowOwner::Vm(2));
        assert!(r.drops.is_empty());
        r.begin(WindowOwner::Vm(1), frame(1, 1), source(1), 1, "label", b"x")
            .unwrap();
        r.release_owner(WindowOwner::Vm(1));
        assert!(r.drags.is_empty());
        assert!(r.completed.is_empty());
    }
    #[test]
    fn preview_is_cached_as_microfont_runs_with_bounded_width() {
        let p = preview("hello").unwrap();
        assert!(!p.runs.is_empty());
        assert!(p.runs.iter().any(|&(_, _, _, coverage)| coverage < 255));
        assert_eq!(p.width, 5 * PREVIEW_CELL_WIDTH as u32);
        assert!(
            p.runs
                .iter()
                .all(|&(x, y, len, coverage)| len > 0 && coverage > 0 && x + len <= p.width && y < p.height)
        );
        assert_eq!(preview(&"x".repeat(100)).unwrap().width, 48 * PREVIEW_CELL_WIDTH as u32);
    }

    #[test]
    fn multiline_app_labels_keep_their_frame_and_payload() {
        let mut r = Registry::new();
        let label = "┌────┐\n│file│\n└────┘";
        r.begin(WindowOwner::Vm(1), frame(1, 1), source(1), 7, label, b"opaque").unwrap();
        let p = &r.drags[0].preview;
        assert_eq!(p.width, 6 * PREVIEW_CELL_WIDTH as u32);
        assert_eq!(p.height, 3 * PREVIEW_CELL_HEIGHT as u32);
        assert!(p.runs.iter().any(|&(_, y, _, _)| y >= 2 * PREVIEW_CELL_HEIGHT as u32));
        assert_eq!(r.drags[0].kind, 7);
        assert_eq!(r.drags[0].data, b"opaque");
        assert_eq!(preview(&"x\n".repeat(100)).unwrap().height, 8 * PREVIEW_CELL_HEIGHT as u32);
    }

    #[test]
    fn terminal_parking_and_frame_close_preserve_other_frames_of_the_same_vm() {
        let owner = WindowOwner::Vm(12);
        begin(owner, frame(12, 901), source(901), 1, "terminal", b"x").unwrap();
        begin(owner, frame(12, 902), source(902), 1, "another frame", b"x").unwrap();
        release_terminal(owner, frame(12, 901).window);
        assert!(cursor_preview(source(901)).is_none());
        assert!(cursor_preview(source(902)).is_some());
        frame_closed(frame(12, 902));
        assert!(cursor_preview(source(902)).is_none());
    }
}
