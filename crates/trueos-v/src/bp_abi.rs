/// State of a kernel-owned asynchronous web image. Pixels never cross this ABI.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosUi4HullImageInfoV1 {
    pub state: u32,
    /// Retained UI4 SpriteQuad source, valid only when state is READY.
    pub sprite_id: u32,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    pub error: i32,
    pub reserved: u32,
}
pub const UI4_HULL_IMAGE_PENDING: u32 = 0;
pub const UI4_HULL_IMAGE_READY: u32 = 1;
pub const UI4_HULL_IMAGE_FAILED: u32 = 2;
const _: () = assert!(core::mem::size_of::<TrueosUi4HullImageInfoV1>() == 32);

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosCabiHeapStats {
    pub heap_start: usize,
    pub heap_end: usize,
    pub usable_total: usize,
    pub free_bytes: usize,
    pub largest_free_block: usize,
    pub free_blocks: usize,
    pub initialized: u32,
    pub source: u32,
}

/// Completion report for a kernel-owned asynchronous archive operation.
///
/// The operation is complete only after the destination archive or extracted
/// files have been committed to TRUEOSFS.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosArchiveReport {
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub file_count: u32,
    /// Progress percentage (0–100); use archive_status to determine completion.
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosLifecyclePreparePause {
    pub operation: u64,
    pub deadline_ms: u64,
    pub reason: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosLifecycleIdentity {
    pub instance: [u8; 16],
    pub lineage: [u8; 16],
    pub generation: u64,
    pub flags: u32,
    pub reserved: u32,
}

pub const LUMEN_PHASE_IDLE: u32 = 0;
pub const LUMEN_PHASE_OPENING: u32 = 1;
pub const LUMEN_PHASE_READY: u32 = 2;
pub const LUMEN_PHASE_RUNNING: u32 = 3;
pub const LUMEN_PHASE_REPLY_READY: u32 = 4;
pub const LUMEN_PHASE_CHECKPOINTING: u32 = 5;
pub const LUMEN_PHASE_CHECKPOINT_READY: u32 = 6;
pub const LUMEN_PHASE_RESTORE_UPLOAD: u32 = 7;
pub const LUMEN_PHASE_RESTORING: u32 = 8;
pub const LUMEN_PHASE_ERROR: u32 = 9;

pub const DOBBY_UI4_POINTER_MOVE: u32 = 0;
pub const DOBBY_UI4_POINTER_PRIMARY_CLICK: u32 = 1;
pub const DOBBY_UI4_POINTER_BUTTON_PRESS: u32 = 2;
pub const DOBBY_UI4_POINTER_BUTTON_RELEASE: u32 = 3;
pub const DOBBY_UI4_POINTER_BUTTON_SHIFT: u32 = 16;
pub const DOBBY_UI4_POINTER_ACTION_MASK: u32 = (1u32 << DOBBY_UI4_POINTER_BUTTON_SHIFT) - 1;
pub const DOBBY_UI4_POINTER_BUTTON_MASK: u32 = !DOBBY_UI4_POINTER_ACTION_MASK;
pub const DOBBY_UI4_POINTER_BUTTON_LEFT: u32 = 1;
pub const DOBBY_UI4_POINTER_BUTTON_RIGHT: u32 = 1 << 1;
pub const DOBBY_UI4_POINTER_BUTTON_MIDDLE: u32 = 1 << 2;
pub const DOBBY_UI4_POINTER_CLICK_COUNT_SHIFT: u32 = 2;
pub const DOBBY_UI4_POINTER_CLICK_COUNT_MASK: u32 = 0x0f << DOBBY_UI4_POINTER_CLICK_COUNT_SHIFT;
pub const DOBBY_UI4_POINTER_CLICK_DELAY_SHIFT: u32 = 6;
pub const DOBBY_UI4_POINTER_CLICK_DELAY_MASK: u32 = 0x3ff << DOBBY_UI4_POINTER_CLICK_DELAY_SHIFT;
pub const DOBBY_UI4_POINTER_CLICK_COUNT_DEFAULT: u32 = 1;
pub const DOBBY_UI4_POINTER_CLICK_COUNT_MAX: u32 = 10;
pub const DOBBY_UI4_POINTER_CLICK_DELAY_MIN_MS: u32 = 100;
pub const DOBBY_UI4_POINTER_CLICK_DELAY_MAX_MS: u32 = 1_000;

pub const DOBBY_UI4_ERROR_DENIED: i32 = -1;
pub const DOBBY_UI4_ERROR_BAD_STATE: i32 = -2;
pub const DOBBY_UI4_ERROR_BAD_INPUT: i32 = -3;
pub const DOBBY_UI4_ERROR_BUSY: i32 = -4;
pub const DOBBY_UI4_ERROR_UNAVAILABLE: i32 = -5;
pub const DOBBY_UI4_ERROR_NOT_FOUND: i32 = -6;
pub const DOBBY_UI4_ERROR_TRANSPORT: i32 = -7;

/// Opaque endpoint value used by a hidden child Blueprint to address the
/// parent that spawned it.  Nonzero endpoint handles are returned only to the
/// parent by `trueos_cabi_blueprint_child_spawn_v1`.
pub const BLUEPRINT_CHILD_PARENT_HANDLE: u64 = 0;
pub const BLUEPRINT_CHILD_STATUS_STARTING: i32 = 1;
pub const BLUEPRINT_CHILD_STATUS_RUNNING: i32 = 2;
pub const BLUEPRINT_CHILD_STATUS_STOPPING: i32 = 3;
pub const BLUEPRINT_CHILD_STATUS_EXITED: i32 = 4;
pub const BLUEPRINT_CHILD_ERR_INVALID: i32 = -1;
pub const BLUEPRINT_CHILD_ERR_NOT_FOUND: i32 = -2;
pub const BLUEPRINT_CHILD_ERR_QUEUE_FULL: i32 = -3;
pub const BLUEPRINT_CHILD_ERR_UNAVAILABLE: i32 = -4;

pub const DOBBY_UI4_KEY_ENTER: u32 = 1;
pub const DOBBY_UI4_KEY_ESCAPE: u32 = 2;
pub const DOBBY_UI4_KEY_BACKSPACE: u32 = 3;
pub const DOBBY_UI4_KEY_TAB: u32 = 4;
pub const DOBBY_UI4_KEY_SPACE: u32 = 5;
pub const DOBBY_UI4_KEY_ARROW_RIGHT: u32 = 6;
pub const DOBBY_UI4_KEY_ARROW_LEFT: u32 = 7;
pub const DOBBY_UI4_KEY_ARROW_DOWN: u32 = 8;
pub const DOBBY_UI4_KEY_ARROW_UP: u32 = 9;
pub const DOBBY_UI4_KEY_DELETE: u32 = 10;
pub const DOBBY_UI4_KEY_HOME: u32 = 11;
pub const DOBBY_UI4_KEY_END: u32 = 12;
pub const DOBBY_UI4_KEY_PAGE_UP: u32 = 13;
pub const DOBBY_UI4_KEY_PAGE_DOWN: u32 = 14;
/// The low byte is a named key above or a lowercase ASCII letter. Bits 8–11
/// encode the left USB HID modifiers. All other bits are reserved.
pub const DOBBY_UI4_KEY_CODE_MASK: u32 = 0xff;
pub const DOBBY_UI4_KEY_MODIFIER_SHIFT: u32 = 8;
pub const DOBBY_UI4_KEY_MODIFIER_MASK: u32 = 0x0f << DOBBY_UI4_KEY_MODIFIER_SHIFT;
pub const DOBBY_UI4_KEY_MODIFIER_CONTROL: u8 = 1;
pub const DOBBY_UI4_KEY_MODIFIER_SHIFT_LEFT: u8 = 2;
pub const DOBBY_UI4_KEY_MODIFIER_ALT: u8 = 4;
pub const DOBBY_UI4_KEY_MODIFIER_META: u8 = 8;

/// Default UI4 behaviour: close the selected frame (and stop its Blueprint
/// VM).  `DELIVER_TO_APPLICATION` reserves Escape for this frame only.
pub const UI4_FRAME_ESCAPE_KEY_ACTION_CLOSE: u32 = 0;
pub const UI4_FRAME_ESCAPE_KEY_ACTION_DELIVER_TO_APPLICATION: u32 = 1;

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosLumenStatus {
    pub phase: u32,
    pub error: i32,
    pub position: u32,
    pub reply_len: u32,
    pub checkpoint_len: u64,
    pub reply_tail: [u32; 2],
    pub reply_tail_len: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4SolaraFontSize {
    pub native_scale: u32,
    pub target_pixels: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosUi4Shell2FontScaleStep {
    pub effective_pixels: u32,
    pub native_tier_pixels: u32,
    pub residual_milli: u32,
    pub columns_at_1280: u32,
    pub rows_at_720: u32,
    pub cache_eligible: u32,
}

/// One Hull microfont run in physical frame pixels. `advance_px` is the whole
/// run's SVG textLength, or zero for the font's natural advance. RGBA is packed
/// with `u32::from_le_bytes([r, g, b, a])`.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TrueosUi4HullTextRunV1 {
    pub text: *const u8,
    pub text_len: usize,
    pub x: f32,
    pub baseline_y: f32,
    pub size_px: f32,
    pub advance_px: f32,
    pub rgba: u32,
    /// Prior Unicode scalar columns for a split natural-advance run.
    pub column_offset: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosImageSourceInfo {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub byte_len: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosVmediaImageInfo {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub byte_len: u32,
    pub source_format: u32,
    pub pixel_format: u32,
    pub backend: u32,
    pub revision: u32,
}

const _: () = assert!(core::mem::size_of::<TrueosVmediaImageInfo>() == 32);

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosVmediaRetainedTextureInfo {
    pub texture_id: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub byte_len: u32,
    pub source_format: u32,
    pub pixel_format: u32,
    pub backend: u32,
    pub revision: u32,
    pub residency: u32,
    pub reserved: u32,
}

const _: () = assert!(core::mem::size_of::<TrueosVmediaRetainedTextureInfo>() == 48);

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TrueosUi4SolaraTextRow {
    pub text_ptr: *const u8,
    pub text_len: usize,
    pub x: f32,
    pub y: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TrueosUi4SolaraSceneTextRow {
    pub text_ptr: *const u8,
    pub text_len: usize,
    pub x: f32,
    pub y: f32,
    pub font_pixels: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TrueosUi4FontCanvasRow {
    pub text_ptr: *const u8,
    pub text_len: usize,
    pub x: f32,
    pub y: f32,
    pub font_pixels: f32,
    pub color_rgba: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4PanEvent {
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub hid_kind: u32,
    pub phase: u32,
    pub x: u32,
    pub y: u32,
    pub local_x: i32,
    pub local_y: i32,
    pub dx: i32,
    pub dy: i32,
    pub combo_id: u32,
    pub vcursor: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
/// One final producer extent. UI4-owned presentation animation never appears
/// as a stream of intermediate application resize events.
pub struct TrueosUi4ResizeEvent {
    pub old_width: u32,
    pub old_height: u32,
    pub width: u32,
    pub height: u32,
}

/// Select the calling Blueprint's current terminal lease for fixed context
/// menu registration and action polling. UI4 scene window handles are nonzero.
pub const UI4_CONTEXT_MENU_TERMINAL_WINDOW_ID: u32 = 0;

/// One row of a frame-owned context menu. `enabled` is 0 for a greyed
/// label which reports no action, non-zero for a selectable row.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TrueosUi4ContextMenuEntry {
    pub label_ptr: *const u8,
    pub label_len: usize,
    pub action_id: u32,
    pub enabled: u32,
}

/// Outcome of one context-menu invocation. `selected` is non-zero only when
/// the user chose an enabled row, in which case `action_id` is that row's id.
/// `reason` mirrors UI4's close reason: 0 selected, 1 dismissed, 2 replaced,
/// 3 owner released, 4 window closed.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4ContextMenuEvent {
    pub context: u64,
    pub action_id: u32,
    pub selected: u32,
    pub reason: u32,
}

/// Dynamic menu event: reason 5 requests entries; 0..=4 complete it.
/// The serial and frame-local click coordinates are frozen for the invocation.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4ContextMenuEventV2 {
    pub serial: u64,
    pub local_x: i32,
    pub local_y: i32,
    pub action_id: u32,
    pub selected: u32,
    pub reason: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4CursorSource {
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub hid_kind: u32,
}

/// A logical keyboard event and the exact cursor route UI4 used to deliver it.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4CursorKeyboardEventV1 {
    pub cursor: TrueosUi4CursorSource,
    pub event: TrueosKeyboardOutputEvent,
}

/// Version 1 owned RGBA8 cursor registration. Pixels are straight-alpha, top-down.
/// IDs are frame-local 1..=16; dimensions 1..=64; hotspot lies inside the image.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4CursorImageV1 {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
}
const _: () = assert!(core::mem::size_of::<TrueosUi4CursorImageV1>() == 20);

/// Window-local rectangular button outline and its independent content clip.
/// Registration replaces the frame's list; count zero clears it. UI4 derives
/// one hover/press association per cursor, never accepting a caller's HID state.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4ButtonRegionV1 {
    pub x:i32, pub y:i32, pub width:u32, pub height:u32,
    pub clip_x:i32, pub clip_y:i32, pub clip_width:u32, pub clip_height:u32,
    pub border_rgba:u32,
}
const _: ()=assert!(core::mem::size_of::<TrueosUi4ButtonRegionV1>()==36);

/// Frame-local presentation spacing for a UI4 software cursor. Advances use
/// 1/1024 pixel units so fractional glyph widths stay aligned.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4CursorStep {
    pub origin_x: u32,
    pub origin_y: u32,
    pub cell_width_subpx: u32,
    pub cell_height_subpx: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4PointerEvent {
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub hid_kind: u32,
    pub x: u32,
    pub y: u32,
    pub local_x: i32,
    pub local_y: i32,
    pub dx: i32,
    pub dy: i32,
    pub wheel: i32,
    pub buttons_down: u32,
    pub buttons_pressed: u32,
    pub buttons_released: u32,
    pub combo_id: u32,
    pub vcursor: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4KeyboardState {
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub combo_id: u32,
    pub modifiers: u8,
    pub source_kind: u8,
    pub virtual_keyboard: u8,
    pub reserved0: u8,
    pub keys: [u8; 6],
    pub ascii: [u8; 6],
    pub key_down_bits: [u32; 8],
}

pub const UI4_INPUT_ROUTE_SELECTED_FOR_WINDOW: u32 = 1 << 0;
pub const UI4_INPUT_ROUTE_APP_FOCUS: u32 = 1 << 1;
pub const UI4_INPUT_ROUTE_VCURSOR: u32 = 1 << 2;
pub const UI4_INPUT_ROUTE_KEYBOARD_PRESENT: u32 = 1 << 3;

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4InputRouteState {
    pub cursor_controller_id: u32,
    pub cursor_slot_id: u32,
    pub cursor_ep_target: u32,
    pub cursor_hid_kind: u32,
    pub combo_id: u32,
    pub color_rgba: u32,
    pub flags: u32,
    pub keyboard_controller_id: u32,
    pub keyboard_slot_id: u32,
    pub keyboard_ep_target: u32,
    pub keyboard_modifiers: u8,
    pub keyboard_source_kind: u8,
    pub virtual_keyboard: u8,
    pub reserved0: u8,
    pub keys: [u8; 6],
    pub ascii: [u8; 6],
    pub key_down_bits: [u32; 8],
}

const _: () = assert!(core::mem::size_of::<TrueosUi4InputRouteState>() == 88);

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4SkyboxRenderParams {
    pub right_x: f32,
    pub right_y: f32,
    pub right_z: f32,
    pub up_x: f32,
    pub up_y: f32,
    pub up_z: f32,
    pub forward_x: f32,
    pub forward_y: f32,
    pub forward_z: f32,
    pub aspect_tan_half_fov_y: f32,
    pub tan_half_fov_y: f32,
    pub rect_x: u32,
    pub rect_y: u32,
    pub rect_width: u32,
    pub rect_height: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4ParticleCraftParamsV1 {
    pub version: u32,
    pub flags: u32,
    pub seed: u32,
    pub active_count: u32,
    pub dt_seconds: f32,
    pub time_seconds: f32,
    pub emitter_x: f32,
    pub emitter_y: f32,
    pub attractor_x: f32,
    pub attractor_y: f32,
    pub attraction: f32,
    pub swirl: f32,
    pub gravity_x: f32,
    pub gravity_y: f32,
    pub drag: f32,
    pub intensity: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4ShadertoyParamsV1 {
    pub version: u32,
    pub shader_id: u32,
    pub frame: u32,
    pub flags: u32,
    pub time_seconds: f32,
    pub delta_seconds: f32,
    pub frame_rate: f32,
    pub sample_rate: f32,
    pub mouse_x: f32,
    pub mouse_y: f32,
    pub click_x: f32,
    pub click_y: f32,
    pub date_year: f32,
    pub date_month: f32,
    pub date_day: f32,
    pub date_seconds: f32,
}

const _: () = assert!(core::mem::size_of::<TrueosUi4ShadertoyParamsV1>() == 16 * 4);

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4SpriteQuad {
    pub sprite_id: u32,
    pub c0_x: f32,
    pub c0_y: f32,
    pub c0_u: f32,
    pub c0_v: f32,
    pub c1_x: f32,
    pub c1_y: f32,
    pub c1_u: f32,
    pub c1_v: f32,
    pub c2_x: f32,
    pub c2_y: f32,
    pub c2_u: f32,
    pub c2_v: f32,
    pub c3_x: f32,
    pub c3_y: f32,
    pub c3_u: f32,
    pub c3_v: f32,
    pub color_rgba: u32,
    pub flags: u32,
}

/// Opaque asynchronous glyph-resource state. The ticket and all glyph cache
/// keys remain Blueprint-owned; `sprite_id` is valid only while `state=READY`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosUi4FontSpriteStatusV1 {
    pub state: u32,
    pub sprite_id: u32,
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
}

/// Microemoji coverage for the UI4 font sprite requests.
pub const UI4_FONT_SPRITE_MICROEMOJI: u32 = 5;

#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct TrueosUi4FontMetricsV1 {
    pub version: u32,
    pub font_id: u32,
    pub flags: u32,
    pub pixels: f32,
    pub cell_advance: f32,
    pub line_height: f32,
    pub ascent: f32,
    pub descent: f32,
    pub underline_position: f32,
    pub underline_thickness: f32,
    pub strikeout_position: f32,
    pub strikeout_thickness: f32,
}

// Scalar imports marked `safe` below accept every bit-pattern in their scalar
// arguments. Host implementations validate operation/resource IDs and report
// invalid state through return codes; callers do not supply memory, perform
// ownership transfer, or establish privilege for Rust memory safety. Pointer,
// allocation, callback, direct hardware, and GPU submission imports remain
// unsafe because they still rely on caller-provided memory or lifecycle rules.
unsafe extern "C" {
    pub fn trueos_cabi_lumen_template_open(system_ptr: *const u8, system_len: usize) -> i32;
    pub fn trueos_cabi_lumen_prompt_submit(
        turn: u64,
        tail_ptr: *const u32,
        tail_len: usize,
        prompt_ptr: *const u8,
        prompt_len: usize,
    ) -> i32;
    pub fn trueos_cabi_lumen_prompt_submit_with_no_argument_tool_v1(
        turn: u64,
        tail_ptr: *const u32,
        tail_len: usize,
        prompt_ptr: *const u8,
        prompt_len: usize,
        tool_name_ptr: *const u8,
        tool_name_len: usize,
    ) -> i32;
    pub fn trueos_cabi_lumen_tool_result_submit(
        turn: u64,
        tail_ptr: *const u32,
        tail_len: usize,
        result_ptr: *const u8,
        result_len: usize,
    ) -> i32;
    pub fn trueos_cabi_lumen_status(out: *mut TrueosLumenStatus) -> i32;
    pub fn trueos_cabi_lumen_reply_read(out_ptr: *mut u8, out_cap: usize) -> isize;
    pub fn trueos_cabi_lumen_checkpoint_request() -> i32;
    pub fn trueos_cabi_lumen_checkpoint_read(
        offset: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub fn trueos_cabi_lumen_restore_begin(total_len: usize) -> i32;
    pub fn trueos_cabi_lumen_restore_write(
        offset: usize,
        data_ptr: *const u8,
        data_len: usize,
    ) -> i32;
    pub fn trueos_cabi_lumen_restore_commit() -> i32;
    pub fn trueos_cabi_lumen_close() -> i32;
    pub fn trueos_cabi_spirit_emotion_play(idea_ptr: *const u8, idea_len: usize) -> i32;
    pub fn trueos_cabi_spirit_contextual_play_v1(word_ptr: *const u8, word_len: usize) -> i32;
    pub fn trueos_cabi_spirit_response_present(
        turn: u64,
        text_ptr: *const u8,
        text_len: usize,
    ) -> i32;
    pub fn trueos_cabi_spirit_text_present_silent(
        turn: u64,
        text_ptr: *const u8,
        text_len: usize,
    ) -> i32;
    pub fn trueos_cabi_spirit_move(x_normalized: f32, y_normalized: f32) -> i32;
    pub fn trueos_cabi_spirit_agents_publish_v1(bytes: *const u8, len: usize) -> i32;
    pub fn trueos_cabi_dobby_ui4_windows(out_ptr: *mut u8, out_cap: usize) -> isize;
    pub safe fn trueos_cabi_dobby_ui4_focus(window_id: u64) -> i32;
    pub safe fn trueos_cabi_dobby_ui4_observe_prepare() -> isize;
    pub fn trueos_cabi_dobby_ui4_observe_metadata(out_ptr: *mut u8, out_cap: usize) -> isize;
    pub fn trueos_cabi_dobby_ui4_observe_read(
        offset: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub safe fn trueos_cabi_dobby_ui4_pointer(x: u16, y: u16, action: u32) -> i32;
    pub fn trueos_cabi_dobby_ui4_type(text_ptr: *const u8, text_len: usize) -> i32;
    pub safe fn trueos_cabi_dobby_ui4_key(key: u32) -> i32;

    pub fn trueos_cabi_gridpaper_snapshot_submit(
        generation: u64,
        scale_percent: u32,
        raw_ptr: *const u8,
        raw_len: usize,
    ) -> i32;
    pub fn trueos_cabi_gridpaper_snapshot_submit_instance(
        instance_id: u32,
        generation: u64,
        scale_percent: u32,
        raw_ptr: *const u8,
        raw_len: usize,
    ) -> i32;
    pub fn trueos_cabi_gridpaper_snapshot_checkpoint(out_ptr: *mut u8, out_len: usize) -> i32;
    pub fn trueos_cabi_gridpaper_snapshot_checkpoint_instance(
        instance_id: u32,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> i32;
    pub fn trueos_cabi_gridpaper_snapshot_submit_sized(
        generation: u64,
        scale_percent: u32,
        columns: u32,
        rows: u32,
        raw_ptr: *const u8,
        raw_len: usize,
    ) -> i32;
    pub fn trueos_cabi_gridpaper_snapshot_submit_instance_sized(
        instance_id: u32,
        generation: u64,
        scale_percent: u32,
        columns: u32,
        rows: u32,
        raw_ptr: *const u8,
        raw_len: usize,
    ) -> i32;
    pub fn trueos_cabi_gridpaper_text_animations_submit(raw_ptr: *const u8, raw_len: usize) -> i32;
    pub fn trueos_cabi_gridpaper_text_animations_submit_instance(
        instance_id: u32,
        raw_ptr: *const u8,
        raw_len: usize,
    ) -> i32;
    pub fn trueos_cabi_gridpaper_close() -> i32;
    pub fn trueos_cabi_gridpaper_close_instance(instance_id: u32) -> i32;
    pub fn trueos_cabi_gridpaper_print_request_take() -> u64;
    pub fn trueos_cabi_gridpaper_print_request_take_instance(instance_id: u32) -> u64;

    pub fn trueos_cabi_ui4_solara_frame_open(x: i32, y: i32, width: u32, height: u32) -> u32;
    pub fn trueos_cabi_ui4_scene_frame_open_immutable(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> u32;
    pub fn trueos_cabi_ui4_scene_frame_open_layered_v1(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        background_hz: u32,
    ) -> u32;
    pub fn trueos_cabi_ui4_winit_frame_open_v1(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        background_hz: u32,
    ) -> u32;
    pub fn trueos_cabi_ui4_winit_frame_open_scaled_v1(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        background_hz: u32,
        scene_divisor: u32,
    ) -> u32;
    pub fn trueos_cabi_ui4_scene_frame_layer_v1(window_id: u32, layer: u32) -> u32;
    pub fn trueos_cabi_ui4_scene_frame_open_streaming(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> u32;
    pub fn trueos_cabi_ui4_scene_frame_open_visual(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        target_hz: u32,
    ) -> u32;
    pub fn trueos_cabi_image_source_info(
        name_ptr: *const u8,
        name_len: usize,
        out: *mut TrueosImageSourceInfo,
    ) -> i32;
    pub fn trueos_cabi_image_source_read(
        name_ptr: *const u8,
        name_len: usize,
        offset: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub fn trueos_cabi_vmedia_image_decode_begin(format: u32, total_len: usize) -> i32;
    pub fn trueos_cabi_vmedia_image_decode_write(
        id: u32,
        offset: usize,
        bytes_ptr: *const u8,
        bytes_len: usize,
    ) -> i32;
    pub safe fn trueos_cabi_vmedia_image_decode_commit(id: u32) -> i32;
    pub safe fn trueos_cabi_vmedia_image_decode_status(id: u32) -> i32;
    pub fn trueos_cabi_vmedia_image_decode_info(id: u32, out: *mut TrueosVmediaImageInfo) -> i32;
    pub fn trueos_cabi_vmedia_image_decode_read(
        id: u32,
        offset: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub safe fn trueos_cabi_vmedia_image_decode_discard(id: u32) -> i32;
    pub fn trueos_cabi_vmedia_texture_decode_begin(
        device: u64,
        format: u32,
        total_len: usize,
    ) -> i32;
    pub fn trueos_cabi_vmedia_texture_decode_info(
        id: u32,
        out: *mut TrueosVmediaRetainedTextureInfo,
    ) -> i32;
    pub fn trueos_cabi_vgpu_retained_textured_frame_v1(
        device: u64,
        queue: u64,
        submit: *const crate::vgpu::RetainedTexturedFrameV1,
        point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vmedia_texture_release(device: u64, texture_id: u64) -> i32;
    pub fn trueos_cabi_vmedia_video_command_v1(
        command: u32,
        a: u64,
        b: u64,
        input: *const u8,
        input_len: usize,
        output: *mut u8,
        output_len: usize,
    ) -> i32;

    pub safe fn trueos_cabi_ui4_solara_frame_begin(window_id: u32, clear_rgba: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_pan_event_take(window_id: u32, out: *mut TrueosUi4PanEvent)
    -> i32;
    pub fn trueos_cabi_ui4_scene_resize_event_take(
        window_id: u32,
        out: *mut TrueosUi4ResizeEvent,
    ) -> i32;
    pub safe fn trueos_cabi_ui4_scene_first_presentation_take(window_id: u32) -> i32;
    pub safe fn trueos_cabi_ui4_scene_frame_was_presented_v1(window_id: u32, publish_serial: u64)
    -> i32;
    pub safe fn trueos_cabi_ui4_scene_output_dimensions() -> u64;
    pub safe fn trueos_cabi_ui4_scene_frame_max_extent_v1() -> u64;
    pub safe fn trueos_cabi_ui4_scene_physical_extent_v1(width_mm: u32, height_mm: u32) -> u64;
    pub fn trueos_cabi_clipboard_command_v1(
        window_id: u32,
        command: u32,
        kind: u32,
        input: *const u8,
        input_len: usize,
        output: *mut u8,
        output_cap: usize,
    ) -> i32;

    pub fn trueos_cabi_ui4_scene_keyboard_state(
        window_id: u32,
        out: *mut TrueosUi4KeyboardState,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_input_routes(
        window_id: u32,
        out: *mut TrueosUi4InputRouteState,
        out_cap: u32,
    ) -> isize;
    pub fn trueos_cabi_ui4_solara_frame_publish(
        window_id: u32,
        damage_x: u32,
        damage_y: u32,
        damage_width: u32,
        damage_height: u32,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_frame_publish_tracked_v1(
        window_id: u32,
        damage_x: u32,
        damage_y: u32,
        damage_width: u32,
        damage_height: u32,
        out_publish_serial: *mut u64,
    ) -> i32;
    /// Publish the active BlueprintScene lease after a compute producer has
    /// completed an exact RGBA8 surface write. The producer release remains
    /// kernel-owned and is bound to the active frame lease.
    pub fn trueos_cabi_ui4_scene_compute_frame_publish(
        window_id: u32,
        damage_x: u32,
        damage_y: u32,
        damage_width: u32,
        damage_height: u32,
    ) -> i32;
    pub safe fn trueos_cabi_ui4_solara_frame_close(window_id: u32) -> i32;
    pub safe fn trueos_cabi_ui4_solara_frame_close_requested(window_id: u32, flags: u32) -> i32;
    pub safe fn trueos_cabi_ui4_scene_frame_primary_activation(window_id: u32, enabled: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_frame_get_position(window_id: u32, out_xy: *mut i32) -> i32;
    pub safe fn trueos_cabi_ui4_scene_frame_set_position(window_id: u32, x: i32, y: i32) -> i32;
    pub safe fn trueos_cabi_ui4_scene_frame_set_opacity(window_id: u32, opacity: u32) -> i32;
    /// Arc in per-mille of a full half-short-side radius; 0=rect, 1000=circle for square frames.
    pub safe fn trueos_cabi_ui4_scene_frame_set_arc(window_id: u32, arc: u32) -> i32;
    /// Set the shared primary display bottom color (packed 0xRRGGBB), using an owned frame.
    pub safe fn trueos_cabi_ui4_scene_set_display_bottom_color(window_id: u32, rgb: u32) -> i32;
    /// Read the shared primary display bottom color, returning 0xRRGGBB or a negative status.
    pub safe fn trueos_cabi_ui4_scene_get_display_bottom_color(window_id: u32) -> i32;
    /// Program the shared primary display gamma LUT from a 3×256 RGB u16 ramp.
    pub fn trueos_cabi_ui4_scene_set_display_gamma_ramp(window_id: u32, ramp: *const u16) -> i32;
    pub safe fn trueos_cabi_ui4_scene_display_fade_v1(window_id: u32, amount: i32) -> i32;
    pub safe fn trueos_cabi_ui4_scene_frame_set_hit_testable(window_id: u32, enabled: u32) -> i32;
    pub safe fn trueos_cabi_ui4_scene_frame_set_escape_key_action(window_id: u32, action: u32) -> i32;
    // Cursor-scoped drag buffers. Window zero is the caller's Shell3 lease.
    pub fn trueos_cabi_ui4_drag_begin_v1(
        window_id: u32,
        kind: u32,
        label: *const u8,
        label_len: usize,
        payload: *const u8,
        payload_len: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_drag_cancel_v1(token: i32) -> i32;
    pub fn trueos_cabi_ui4_drag_take_v1(window_id: u32, out: *mut u8, cap: usize) -> i32;
    pub fn trueos_cabi_ui4_scene_collapse_v1(window_id: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_enable_collapse_v1(
        window_id: u32,
        width: u32,
        height: u32,
        rgba: *const u8,
        bytes: usize,
    ) -> i32;

    pub fn trueos_cabi_ui4_scene_register_cursor_image_v1(
        window_id: u32,
        image: *const TrueosUi4CursorImageV1,
        rgba: *const u8,
        bytes: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_button_regions_v1(window_id:u32, regions:*const TrueosUi4ButtonRegionV1, count:usize)->i32;
    /// Separate hover-only list; border_rgba supplies the ink color. Same geometry wire layout.
    pub fn trueos_cabi_ui4_scene_hover_regions_v1(window_id:u32, regions:*const TrueosUi4ButtonRegionV1, count:usize)->i32;
    pub fn trueos_cabi_ui4_scene_select_cursor_image_v1(window_id: u32, id: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_set_custom_cursor(window_id: u32, enabled: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_set_cursor_icon(
        window_id: u32,
        source: *const TrueosUi4CursorSource,
        icon: u32,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_set_cursor_step(
        window_id: u32,
        step: *const TrueosUi4CursorStep,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_set_center_snapped_mouse(window_id: u32, enabled: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_pointer_event_take(
        window_id: u32,
        out: *mut TrueosUi4PointerEvent,
    ) -> i32;
    pub fn trueos_cabi_ui4_context_menu_dynamic_v2(
        window_id: u32,
        serial: u64,
        entries: *const TrueosUi4ContextMenuEntry,
        entry_count: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_context_menu_event_take_v2(
        window_id: u32,
        out: *mut TrueosUi4ContextMenuEventV2,
    ) -> i32;
    pub fn trueos_cabi_ui4_context_menu_register(
        window_id: u32,
        entries: *const TrueosUi4ContextMenuEntry,
        entry_count: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_context_menu_event_take(
        window_id: u32,
        out: *mut TrueosUi4ContextMenuEvent,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_keyboard_event_take(
        window_id: u32,
        out: *mut TrueosKeyboardOutputEvent,
    ) -> i32;
    /// Take one logical keyboard event from the same queue, with its UI4 cursor.
    pub fn trueos_cabi_ui4_scene_cursor_keyboard_event_take_v1(
        window_id: u32,
        out: *mut TrueosUi4CursorKeyboardEventV1,
    ) -> i32;
    /// Open an owner-scoped UI4 connection; zero indicates failure.
    pub fn trueos_cabi_ui4_display_open_v1() -> u64;
    /// Retain/release a live connection. Return zero on success, negative on error.
    pub fn trueos_cabi_ui4_display_retain_v1(connection: u64) -> i32;
    pub fn trueos_cabi_ui4_display_close_v1(connection: u64) -> i32;
    /// Validate that the live connection and scene window belong to the caller.
    pub fn trueos_cabi_ui4_display_validate_window_v1(connection: u64, window: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_window_state_get_v1(
        window_id: u32,
        out: *mut TrueosUi4WindowStateV1,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_window_state_set_v1(
        window_id: u32,
        state: *const TrueosUi4WindowStateV1,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_window_title_get_v1(
        window_id: u32,
        out: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub fn trueos_cabi_ui4_scene_window_title_set_v1(
        window_id: u32,
        bytes: *const u8,
        len: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_keyboard_event_take_v1(
        window_id: u32,
        out: *mut TrueosKeyboardOutputEvent,
    ) -> i32;
    pub safe fn trueos_cabi_ui4_scene_frame_resize(window_id: u32, width: u32, height: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_frame_write_opaque_rgba8(
        window_id: u32,
        rgba_ptr: *const u8,
        rgba_len: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_sprite_upload_rgba8(
        window_id: u32,
        sprite_id: u32,
        width: u32,
        height: u32,
        data_ptr: *const u8,
        data_len: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_font_sprite_request_v1(
        window_id: u32,
        font_id: u32,
        scalar: u32,
        font_pixels: f32,
        color_rgba: u32,
        out_ticket: *mut u64,
    ) -> i32;
    /// Extra stroke width in source texture pixels; output dimensions are unchanged.
    pub fn trueos_cabi_ui4_scene_font_sprite_request_v2(
        window_id: u32,
        font_id: u32,
        scalar: u32,
        font_pixels: f32,
        color_rgba: u32,
        extra_stroke_px: f32,
        out_ticket: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_font_sprite_status_v1(
        window_id: u32,
        ticket: u64,
        out: *mut TrueosUi4FontSpriteStatusV1,
    ) -> i32;
    pub safe fn trueos_cabi_ui4_scene_sprite_frame_begin(window_id: u32, clear_rgba: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_sprite_frame_begin_region_v1(
        window_id: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> i32;
    pub safe fn trueos_cabi_ui4_scene_visual_frame_begin(window_id: u32) -> i32;
    pub fn trueos_cabi_ui4_scene_sprite_quads(
        window_id: u32,
        quads: *const TrueosUi4SpriteQuad,
        quad_count: usize,
    ) -> i32;
    /// Queue an owner/window scoped image; positive result is the request ticket.
    pub fn trueos_cabi_ui4_hull_image_request_v1(
        window_id: u32,
        url: *const u8,
        url_len: usize,
        cache_root: *const u8,
        cache_root_len: usize,
        page_host: *const u8,
        page_host_len: usize,
        width: u32,
        height: u32,
        generation: u64,
    ) -> i32;
    pub fn trueos_cabi_ui4_hull_image_status_v1(
        window_id: u32,
        ticket: u32,
        out: *mut TrueosUi4HullImageInfoV1,
    ) -> i32;
    pub fn trueos_cabi_ui4_hull_image_release_v1(window_id: u32, ticket: u32) -> i32;
    pub fn trueos_cabi_ui4_hull_image_reset_v1(window_id: u32, generation: u64) -> i32;

    pub fn trueos_cabi_ui4_hull_text_runs_v1(
        window_id: u32,
        runs: *const TrueosUi4HullTextRunV1,
        run_count: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_skybox_upload_rgb565(
        window_id: u32,
        width: u32,
        height: u32,
        data_ptr: *const u8,
        data_len: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_skybox_register_kernel(
        window_id: u32,
        package_len: u32,
        offset: u32,
        bytes: *const u8,
        len: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_skybox_render_rgb565(
        window_id: u32,
        params: *const TrueosUi4SkyboxRenderParams,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_particle_craft_render(
        window_id: u32,
        params: *const TrueosUi4ParticleCraftParamsV1,
    ) -> i32;
    /// Bounded (1..=2048 bytes), ordered package upload; final chunk authenticates.
    pub fn trueos_cabi_ui4_scene_shadertoy_upload_v1(
        window_id: u32,
        shader_id: u32,
        offset: u32,
        package_len: u32,
        bytes: *const u8,
        len: usize,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_shadertoy_render(
        window_id: u32,
        params: *const TrueosUi4ShadertoyParamsV1,
    ) -> i32;
    /// Experimental Xe-LP arithmetic body or complete SIMD8 kernel; odin-native-gpgpu.
    pub fn trueos_cabi_ui4_scene_native_compute_upload_v1(
        window_id: u32,
        offset: u32,
        code_len: u32,
        bytes: *const u8,
        len: usize,
    ) -> i32;
    /// Run one uploaded complete SIMD8 kernel with 1..=8 input registers; out holds 8 u32 lanes.
    pub fn trueos_cabi_ui4_scene_native_compute_dispatch_v1(
        window_id: u32, inputs: *const u32, registers: u32, out: *mut u32,
    ) -> i32;
    pub fn trueos_cabi_ui4_scene_native_compute_render_v1(
        window_id: u32,
        origin_x: f32,
        origin_y: f32,
        step_x: f32,
        step_y: f32,
    ) -> i32;
    /// Ten f32 values: origin.xy, positive step.xy, six scalar uniforms; len must be 40 bytes.
    pub fn trueos_cabi_ui4_scene_native_compute_render_v2(
        window_id: u32, params: *const f32, len: usize,
    ) -> i32;

    /// Six planar 192x144 f32 fields, uploaded in sequential chunks of at most 2048 bytes.
    pub fn trueos_cabi_ui4_scene_native_compute_fields_upload_v1(
        window_id: u32, offset: u32, total: u32, bytes: *const u8, len: usize,
    ) -> i32;
    /// The uploaded SIMD8 shader receives fields in r1..r6 and returns packed 24-bit RGB as f32.
    pub fn trueos_cabi_ui4_scene_native_compute_fields_render_v1(window_id: u32) -> i32;

    pub safe fn trueos_cabi_poll_once();
    pub safe fn trueos_cabi_sleep_ms(ms: u64);
    pub safe fn trueos_cabi_thread_current_id() -> usize;
    /// Fill writable storage with kernel CSPRNG bytes; zero means success.
    /// Returns -22 for invalid storage or -5 for unavailable entropy, clearing
    /// valid output on provider failure. Available on guest and native threads.
    pub fn trueos_cabi_random_bytes_v1(out: *mut u8, len: usize) -> i32;
    /// Create an independent stackful thread; zero reports successful admission.
    /// The returned handle must be consumed once by join or detach.
    pub fn trueos_cabi_thread_spawn(
        stack: usize,
        start: unsafe extern "C" fn(*mut core::ffi::c_void) -> *mut core::ffi::c_void,
        arg: *mut core::ffi::c_void,
        out: *mut usize,
    ) -> i32;
    pub fn trueos_cabi_thread_join(handle: usize) -> i32;
    pub fn trueos_cabi_thread_detach(handle: usize) -> i32;
    pub safe fn trueos_cabi_thread_available_parallelism() -> usize;
    /// Number of registered general application carriers eligible for matrix CPU workers (0..=64).
    pub safe fn trueos_cabi_matrix_compute_capacity_v1() -> u32;
    /// Headless unsigned dword A*A, N=1..=128, 1..=4 dependent squares.
    /// saturate: 0 wraps each MAC modulo 2^32, 1 clamps each MAC to u32::MAX.
    /// code is a complete Odin SIMD8 integer MAC kernel, 112..=2048 bytes.
    /// input/output each hold N*N u32 words; output is copied only after GPU retirement.
    /// Returns zero on completion or a negative errno; no CPU fallback.
    pub fn trueos_cabi_matrix_compute_v1(
        code: *const u8, code_len: usize, input: *const u32, n: u32,
        saturate: u32, rounds: u32, output: *mut u32,
    ) -> i32;
    /// Render one background with the production Spirit kernel into a private
    /// 256×256 target. Controls are 33 little-endian u32 words, and the output
    /// is 262144 bytes of top-down premultiplied BGRA8. Use the output only
    /// on zero return. A negative errno reports failure.
    pub fn trueos_cabi_lilyvfx_background_v1(
        controls: *const u8, controls_len: usize, output: *mut u8, output_len: usize,
    ) -> i32;
    /// Opt-in per-launch experiment: 0 single, 1 foreground isolated, 2 spread;
    /// background_cap is 1..=4. Configure before admission; positive errno on failure.
    pub safe fn trueos_cabi_thread_configure_placement_v1(mode: u32, background_cap: u32) -> i32;
    /// Swap the current logical continuation's child-admission hint: 0 general,
    /// 1 foreground, 2 Tokio pool, 3 dedicated blocking. Returns old hint or MAX.
    /// Restore the returned hint in the same continuation; hints are not inherited.
    pub safe fn trueos_cabi_thread_swap_child_role_v1(role: u32) -> u32;
    /// Swap diagnostic activity: 0 unknown, 1 foreground, 2 scheduler, 3 blocking.
    /// Returns the old activity or MAX. Does not affect thread placement.
    pub safe fn trueos_cabi_thread_swap_activity_v1(activity: u32) -> u32;
    pub fn trueos_cabi_thread_set_name(name: *const core::ffi::c_char) -> i32;
    pub safe fn trueos_cabi_wls_current_slot() -> u32;
    pub safe fn trueos_time_monotonic_nanos() -> u64;
    pub safe fn trueos_time_unix_seconds() -> u64;
    pub safe fn trueos_time_unix_nanos() -> u64;
    pub fn trueos_cabi_write(stream: u32, bytes: *const u8, len: usize);
    pub fn trueos_cabi_log(
        level: u32,
        target_ptr: *const u8,
        target_len: usize,
        message_ptr: *const u8,
        message_len: usize,
    ) -> i32;
    pub fn sys_alloc_aligned(size: usize, align: usize) -> *mut u8;
    /// Free a native Rust layout allocation through its address-owned heap.
    pub fn sys_dealloc(ptr: *mut u8);
    pub fn sys_rand(recv_buf: *mut u32, words: usize);
    pub fn trueos_cabi_heap_stats(out: *mut TrueosCabiHeapStats) -> i32;
    pub fn trueos_cabi_calculator_evaluate(
        operation: u32,
        arguments: *const f64,
        argument_count: usize,
        out_value: *mut f64,
    ) -> i32;
    pub safe fn trueos_cabi_boot_timestamp_secs() -> u64;
    pub fn trueos_cabi_fs_read_file(
        path_ptr: *const u8,
        path_len: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub fn trueos_cabi_fs_remove(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_fs_write_begin(
        path_ptr: *const u8,
        path_len: usize,
        total_len: u64,
        out_handle: *mut u32,
    ) -> i32;
    pub fn trueos_cabi_fs_typed_write_begin(
        path_ptr: *const u8,
        path_len: usize,
        total_len: u64,
        content_type: u32,
        out_handle: *mut u32,
    ) -> i32;
    pub fn trueos_cabi_fs_typed_stat(
        path_ptr: *const u8,
        path_len: usize,
        out_kind: *mut u32,
        out_len: *mut u64,
        out_content_type: *mut u32,
    ) -> i32;
    pub fn trueos_cabi_fs_typed_list_dir(
        path_ptr: *const u8,
        path_len: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub fn trueos_cabi_fs_write_chunk(handle: u32, data_ptr: *const u8, data_len: usize) -> i32;
    pub fn trueos_cabi_fs_write_finish(handle: u32) -> i32;
    pub fn trueos_cabi_fs_write_abort(handle: u32) -> i32;

    pub fn trueos_cabi_async_fs_read_start(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_write_begin(
        path_ptr: *const u8,
        path_len: usize,
        total_len: usize,
    ) -> i32;
    pub fn trueos_cabi_async_fs_typed_write_begin(
        path_ptr: *const u8,
        path_len: usize,
        total_len: usize,
        content_type: u32,
    ) -> i32;
    pub fn trueos_cabi_async_fs_checked_write_begin_v1(
        path_ptr: *const u8,
        path_len: usize,
        total_len: usize,
        content_type: u32,
        flags: u32,
        expected_sha256: *const u8,
    ) -> i32;
    pub fn trueos_cabi_async_fs_write_chunk(
        id: u32,
        offset: usize,
        data_ptr: *const u8,
        data_len: usize,
    ) -> i32;
    pub fn trueos_cabi_async_fs_write_commit(id: u32) -> i32;
    pub fn trueos_cabi_async_fs_create_dir_all_start(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_create_dir_start_v1(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_remove_leaf_start_v1(path_ptr: *const u8, path_len: usize, expected_kind: u32) -> i32;
    pub fn trueos_cabi_async_fs_metadata_start_v2(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_stat_start(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_typed_stat_start(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_record_key_start(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_list_dir_start(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_typed_list_dir_start(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_async_fs_select_files_start_v1(
        path_ptr: *const u8,
        path_len: usize,
        content_type: u32,
        max_depth: u32,
    ) -> i32;
    pub fn trueos_cabi_async_fs_list_mounts_start() -> i32;
    pub fn trueos_cabi_async_fs_remove_start(path_ptr: *const u8, path_len: usize) -> i32;
    /// Native file-object operations use ordinary owner-scoped async FS jobs.
    pub fn trueos_cabi_async_fs_object_start_v1(request_ptr: *const u8, request_len: usize) -> i32;
    /// flags bit 0 permits replacement of an existing file.
    pub fn trueos_cabi_async_fs_rename_start_v2(
        source_ptr: *const u8, source_len: usize,
        destination_ptr: *const u8, destination_len: usize, flags: u32,
    ) -> i32;
    pub fn trueos_cabi_async_fs_rename_start(
        source_ptr: *const u8,
        source_len: usize,
        destination_ptr: *const u8,
        destination_len: usize,
    ) -> i32;
    pub safe fn trueos_cabi_async_fs_status(id: u32) -> i32;
    pub safe fn trueos_cabi_async_fs_result_len(id: u32) -> isize;
    pub fn trueos_cabi_async_fs_result_read(
        id: u32,
        offset: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub safe fn trueos_cabi_async_fs_discard(id: u32) -> i32;
    pub fn trueos_cabi_archive_pack_start(
        source_ptr: *const u8,
        source_len: usize,
        archive_ptr: *const u8,
        archive_len: usize,
    ) -> i32;
    pub fn trueos_cabi_archive_pack_many_start(
        sources_ptr: *const u8,
        sources_len: usize,
        archive_ptr: *const u8,
        archive_len: usize,
    ) -> i32;
    pub fn trueos_cabi_archive_unpack_start(
        archive_ptr: *const u8,
        archive_len: usize,
        destination_ptr: *const u8,
        destination_len: usize,
    ) -> i32;
    pub fn trueos_cabi_archive_lz4_decode_start_v1(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_archive_result_len_v1(id: u32) -> isize;
    pub fn trueos_cabi_archive_result_read_v1(
        id: u32,
        offset: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub safe fn trueos_cabi_archive_status(id: u32) -> i32;
    pub fn trueos_cabi_archive_report(id: u32, out: *mut TrueosArchiveReport) -> i32;
    pub safe fn trueos_cabi_archive_discard(id: u32) -> i32;

    pub fn trueos_cabi_net_http_request_start_v1(payload: *const u8, len: usize) -> i32;
    pub fn trueos_cabi_net_http_request_head_v1(id: u32, out: *mut u8, cap: usize) -> isize;
    pub fn trueos_cabi_net_http_request_read_v1(id: u32, out: *mut u8, cap: usize) -> isize;
    pub safe fn trueos_cabi_net_http_request_discard_v1(id: u32) -> i32;

    pub fn trueos_cabi_net_fetch_start(
        url_ptr: *const u8,
        url_len: usize,
        path_ptr: *const u8,
        path_len: usize,
    ) -> u32;
    pub fn trueos_cabi_net_prewarm_url_start(url_ptr: *const u8, url_len: usize) -> i32;
    pub fn trueos_cabi_net_fetch_bytes_start(url_ptr: *const u8, url_len: usize) -> u32;
    pub fn trueos_cabi_net_fetch_bytes_start_with_options_v1(
        url_ptr: *const u8,
        url_len: usize,
        timeout_ms: u32,
        max_bytes: u64,
    ) -> u32;
    pub fn trueos_cabi_net_fetch_bytes_start_with_referrer(
        url_ptr: *const u8,
        url_len: usize,
        referrer_ptr: *const u8,
        referrer_len: usize,
    ) -> u32;
    pub fn trueos_cabi_net_fetch_bytes_start_happy_eyeballs(
        url_ptr: *const u8,
        url_len: usize,
    ) -> u32;
    pub fn trueos_cabi_net_fetch_post_json_start(
        url_ptr: *const u8,
        url_len: usize,
        path_ptr: *const u8,
        path_len: usize,
        body_ptr: *const u8,
        body_len: usize,
        bearer_ptr: *const u8,
        bearer_len: usize,
    ) -> u32;
    pub fn trueos_cabi_net_fetch_post_json_start_with_timeout(
        url_ptr: *const u8,
        url_len: usize,
        path_ptr: *const u8,
        path_len: usize,
        body_ptr: *const u8,
        body_len: usize,
        bearer_ptr: *const u8,
        bearer_len: usize,
        timeout_ms: u32,
    ) -> u32;
    pub fn trueos_cabi_net_fetch_post_json_bytes_start(
        url_ptr: *const u8,
        url_len: usize,
        body_ptr: *const u8,
        body_len: usize,
        bearer_ptr: *const u8,
        bearer_len: usize,
    ) -> u32;
    pub fn trueos_cabi_net_fetch_post_json_bytes_start_with_timeout(
        url_ptr: *const u8,
        url_len: usize,
        body_ptr: *const u8,
        body_len: usize,
        bearer_ptr: *const u8,
        bearer_len: usize,
        timeout_ms: u32,
    ) -> u32;
    pub safe fn trueos_cabi_net_fetch_result(op_id: u32) -> i32;
    pub fn trueos_cabi_net_fetch_bytes_result_len(op_id: u32) -> isize;
    pub fn trueos_cabi_net_fetch_bytes_read(op_id: u32, out_ptr: *mut u8, out_cap: usize) -> isize;
    /// Non-consuming final GET URL; query with out_cap=0 before reading body.
    pub fn trueos_cabi_net_fetch_bytes_final_url(op_id: u32, out_ptr: *mut u8, out_cap: usize) -> isize;
    pub safe fn trueos_cabi_net_fetch_discard(op_id: u32) -> i32;
    pub safe fn trueos_cabi_net_fetch_bytes_discard(op_id: u32) -> i32;
    pub safe fn trueos_cabi_net_fetch_wait(op_id: u32, timeout_ms: u64) -> i32;
    pub safe fn trueos_cabi_net_fetch_bytes_wait(op_id: u32, timeout_ms: u64) -> i32;
    pub fn trueos_cabi_dns_resolve_ipv4(
        host: *const u8,
        host_len: usize,
        out_octets: *mut u8,
    ) -> i32;

    pub fn trueos_cabi_socket_tcp_open(domain: i32, socket_type: i32, protocol: i32) -> i32;
    pub fn trueos_cabi_socket_tcp_close(socket_id: u32) -> i32;
    pub fn trueos_cabi_socket_tcp_set_nonblocking(socket_id: u32, nonblocking: u32) -> i32;
    pub fn trueos_cabi_socket_tcp_connect_v4(
        socket_id: u32,
        addr_be: u32,
        port_be: u16,
        nonblocking: u32,
    ) -> i32;
    pub fn trueos_cabi_socket_tcp_connect_v6(
        socket_id: u32,
        addr_ptr: *const u8,
        port_be: u16,
        nonblocking: u32,
    ) -> i32;
    pub fn trueos_cabi_socket_tcp_poll_connect(socket_id: u32, timeout_ms: u64) -> i32;
    pub fn trueos_cabi_socket_tcp_send(
        socket_id: u32,
        data_ptr: *const u8,
        data_len: usize,
    ) -> isize;
    pub fn trueos_cabi_socket_tcp_recv(
        socket_id: u32,
        out_ptr: *mut u8,
        out_cap: usize,
        flags: i32,
        nonblocking: u32,
        timeout_ms: u64,
    ) -> isize;
    pub fn trueos_cabi_socket_tcp_shutdown(socket_id: u32, how: u32) -> i32;
    pub fn trueos_cabi_socket_tcp_take_error(socket_id: u32) -> i32;
    pub fn trueos_cabi_tun_open(
        ipv4_be: u32,
        ipv4_prefix_len: u32,
        ipv6_ptr: *const u8,
        ipv6_prefix_len: u32,
        mtu: u32,
    ) -> i32;
    pub fn trueos_cabi_tun_close(tun_id: u32) -> i32;
    pub fn trueos_cabi_tun_send(tun_id: u32, data_ptr: *const u8, data_len: usize) -> isize;
    pub fn trueos_cabi_tun_recv(tun_id: u32, out_ptr: *mut u8, out_cap: usize) -> isize;
    pub fn trueos_cabi_socket_tcp_peer_v4(
        socket_id: u32,
        out_addr_be: *mut u32,
        out_port_be: *mut u16,
    ) -> i32;
    pub fn trueos_cabi_socket_tcp_peer_v6(
        socket_id: u32,
        out_addr_ptr: *mut u8,
        out_port_be: *mut u16,
    ) -> i32;

    pub fn trueos_cabi_smtp_send_text_start(
        to_ptr: *const u8,
        to_len: usize,
        subject_ptr: *const u8,
        subject_len: usize,
        body_ptr: *const u8,
        body_len: usize,
        timeout_ms: u32,
    ) -> u32;
    pub fn trueos_cabi_smtp_result(op_id: u32) -> i32;
    pub fn trueos_cabi_smtp_wait(op_id: u32, timeout_ms: u64) -> i32;
    pub fn trueos_cabi_smtp_discard(op_id: u32) -> i32;
    pub fn trueos_cabi_smtp_configure_account(
        user_ptr: *const u8,
        user_len: usize,
        pass_ptr: *const u8,
        pass_len: usize,
        from_ptr: *const u8,
        from_len: usize,
    ) -> i32;
    pub safe fn trueos_cabi_smtp_password_configured() -> i32;

    /// Complete stereo s16le/48 kHz clip (maximum 120 seconds). Zero means
    /// copied for HTTP playback or discarded because another clip owns the sink.
    pub fn trueos_cabi_http_audio_clip_submit_v1(pcm_ptr: *const u8, pcm_bytes: usize) -> i32;

    /// Progressive stereo s16le/48 kHz playback. Action 0 begins and returns
    /// a token. Action 5 begins with a shorter analog prebuffer and the
    /// standard HTTP prebuffer. Actions 1 (append), 2 (finish), 3 (abort),
    /// and 4 (query playing) take that token.
    /// Only append takes PCM. Action 6 is reserved for PTTS Spirit events and
    /// takes a kind byte followed by an eight-byte little-endian turn ID.
    /// Action 10 begins private analog playback for a running Codex Blueprint.
    /// Negative results are errors.
    pub fn trueos_cabi_http_audio_stream_v1(
        action: u32,
        stream: u64,
        pcm_ptr: *const u8,
        pcm_bytes: usize,
    ) -> i64;

    pub fn trueos_cabi_vgpu_open(requested_caps: u64, out_device: *mut u64) -> i32;
    pub fn trueos_cabi_vgpu_scalar_f32_v1(
        device: u64,
        code: u64,
        bytes: usize,
        a: f32,
        b: f32,
        out: *mut f32,
    ) -> i32;
    pub fn trueos_cabi_vgpu_flux_flash_attn_f32_v1(
        device: u64,
        req: *const crate::vgpu::FluxFlashAttnF32V1,
    ) -> i32;
    pub fn trueos_cabi_vgpu_flux_q8_matmul_dp4a_v1(
        device: u64,
        req: *const crate::vgpu::FluxQ8MatmulDp4aV1,
    ) -> i32;
    pub fn trueos_cabi_vgpu_flux_conv3x3_f16_v1(
        device: u64,
        req: *const crate::vgpu::FluxConv3x3F16V1,
    ) -> i32;
    pub fn trueos_cabi_vgpu_flux_batch_submit_v1(
        device: u64,
        req: *const crate::vgpu::FluxBatchSubmitV1,
        descs: *const crate::vgpu::FluxComputeDescV1,
        out_seq: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_vgpu_flux_batch_poll_v1(
        device: u64,
        req: *const crate::vgpu::FluxBatchPollV1,
        out_status: *mut u32,
    ) -> i32;
    pub fn trueos_cabi_vgpu_close(device: u64) -> i32;
    pub fn trueos_cabi_vgpu_device_info(device: u64, out_info: *mut crate::vgpu::DeviceInfo)
    -> i32;
    pub fn trueos_cabi_vgpu_device_diagnostics(
        device: u64,
        out: *mut crate::vgpu::DeviceDiagnostics,
    ) -> i32;
    pub fn trueos_cabi_vgpu_buffer_create(
        device: u64,
        bytes: usize,
        usage: u32,
        out_buffer: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_vgpu_buffer_destroy(device: u64, buffer: u64) -> i32;
    pub fn trueos_cabi_vgpu_buffer_write(
        device: u64,
        buffer: u64,
        offset: usize,
        data: *const u8,
        data_len: usize,
    ) -> isize;
    pub fn trueos_cabi_vgpu_buffer_read(
        device: u64,
        buffer: u64,
        offset: usize,
        out: *mut u8,
        out_len: usize,
    ) -> isize;
    pub fn trueos_cabi_vgpu_buffer_info(
        device: u64,
        buffer: u64,
        out_info: *mut crate::vgpu::BufferInfo,
    ) -> i32;
    /// Render a textured triangle list with depth testing into a private RGBA8 readback.
    pub fn trueos_cabi_vgpu_offscreen_indexed_draw_v1(
        device: u64,
        queue: u64,
        request: *const crate::vgpu::OffscreenIndexedDrawV1,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;

    pub fn trueos_cabi_vgpu_offscreen_indexed_batch_v1(
        device: u64,
        queue: u64,
        request: *const crate::vgpu::OffscreenIndexedBatchV1,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_ui4_surface_acquire(
        device: u64,
        window_id: u32,
        out: *mut crate::vgpu::SurfaceInfo,
    ) -> i32;
    pub fn trueos_cabi_vgpu_ui4_surface_discard(device: u64, surface: u64) -> i32;
    pub fn trueos_cabi_vgpu_ui4_surface_clear_submit(
        device: u64,
        queue: u64,
        surface: u64,
        rgba8_srgb: u32,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_shader_module_create(
        device: u64,
        package_digest: u64,
        out_shader: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_vgpu_shader_module_destroy(device: u64, shader: u64) -> i32;
    pub fn trueos_cabi_vgpu_render_pipeline_create(
        device: u64,
        shader: u64,
        vertex_stride: u32,
        position_offset: u32,
        out_pipeline: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_vgpu_render_pipeline_destroy(device: u64, pipeline: u64) -> i32;
    pub fn trueos_cabi_vgpu_emomodel_live_skin_create_v1(
        device: u64,
        window: u32,
        staging: u64,
        bind_bytes: u32,
        joint_count: u32,
        vertex_capacity: u32,
        index_capacity: u32,
    ) -> i32;
    pub fn trueos_cabi_vgpu_emomodel_live_skin_submit_v1(
        device: u64,
        queue: u64,
        draw: *const crate::vgpu::IndexedDraw,
        palette: *const u8,
        palette_bytes: usize,
        view_projection: *const f32,
        out: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_emomodel_skin_create_v1(
        device: u64,
        window: u32,
        staging: u64,
        bind_bytes: u32,
        index_count: u32,
        width: u32,
        joint_count: u32,
    ) -> i32;
    pub fn trueos_cabi_vgpu_emomodel_skin_submit_v1(
        device: u64,
        queue: u64,
        surface: u64,
        palette: *const u8,
        palette_bytes: usize,
        frame: *const f32,
        out: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_emomodel_skin_destroy_v1(device: u64, window: u32) -> i32;
    pub fn trueos_cabi_vgpu_ui4_indexed_submit(
        device: u64,
        queue: u64,
        draw: *const crate::vgpu::IndexedDraw,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_ui4_indexed_batch_submit(
        device: u64,
        queue: u64,
        batch: *const crate::vgpu::IndexedDrawBatch,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_ui4_indexed_batch_submit_v2(
        device: u64,
        queue: u64,
        batch: *const crate::vgpu::IndexedDrawBatchV2,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_ui4_prepared_raster_batch_v1(
        device: u64,
        queue: u64,
        batch: *const crate::vgpu::PreparedRasterBatchV1,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_retained_mesh_create(
        device: u64,
        descriptor: *const crate::vgpu::RetainedMeshDescriptor,
        out_mesh: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_vgpu_retained_mesh_destroy(device: u64, mesh: u64) -> i32;
    pub fn trueos_cabi_vgpu_retained_frame_submit(
        device: u64,
        queue: u64,
        submit: *const crate::vgpu::RetainedFrameSubmit,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_retained_frame_submit_v2(
        device: u64,
        queue: u64,
        submit: *const crate::vgpu::RetainedFrameSubmitV2,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_retained_frame_submit_v3(
        device: u64,
        queue: u64,
        submit: *const crate::vgpu::RetainedFrameSubmitV3,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_retained_frame_submit_v4(
        device: u64,
        queue: u64,
        submit: *const crate::vgpu::RetainedFrameSubmitV4,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_vvideo_create(
        device: u64,
        guest_va: u64,
        bytes: usize,
        usage: u32,
        out_buffer: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_vgpu_vvideo_flush(
        device: u64,
        buffer: u64,
        offset: usize,
        bytes: usize,
    ) -> i32;
    pub fn trueos_cabi_vgpu_vvideo_invalidate(
        device: u64,
        buffer: u64,
        offset: usize,
        bytes: usize,
    ) -> i32;
    pub fn trueos_cabi_vgpu_queue_create(device: u64, class: u32, out_queue: *mut u64) -> i32;
    pub fn trueos_cabi_vgpu_queue_destroy(device: u64, queue: u64) -> i32;
    pub fn trueos_cabi_vgpu_submit_control_nop(
        device: u64,
        queue: u64,
        out_point: *mut crate::vgpu::TimelinePoint,
    ) -> i32;
    pub fn trueos_cabi_vgpu_timeline(
        device: u64,
        queue: u64,
        out_status: *mut crate::vgpu::TimelineStatus,
    ) -> i32;
    pub fn trueos_cabi_vgpu_wait(device: u64, queue: u64, value: u64) -> i32;

    pub fn trueos_cabi_input_cursor_pos(cursor_id: u32, out_x: *mut i32, out_y: *mut i32) -> i32;
    pub fn trueos_cabi_input_cursor_buttons(cursor_id: u32, out_buttons_down: *mut u32) -> i32;
    pub fn trueos_cabi_input_read_cursor_events_since(
        read_seq: u64,
        out: *mut TrueosHidCursorEvent,
        out_cap: u32,
        out_next_seq: *mut u64,
        out_dropped: *mut u32,
    ) -> u32;
    pub fn trueos_cabi_input_write_cursor(
        slot_id: u32,
        x: i32,
        y: i32,
        buttons_down: u32,
        wheel: i32,
        flags: u32,
    ) -> i32;
    pub fn trueos_cabi_mouse_motion_cursor_request(
        label_ptr: *const u8,
        label_len: usize,
        out_cursor: *mut MouseMotionCursorInfo,
    ) -> i32;
    pub fn trueos_cabi_mouse_motion_cursor_release(handle: u64) -> i32;
    pub fn trueos_cabi_mouse_motion_submit(handle: u64, command: *const MouseMotionCommand) -> i32;
    pub fn trueos_cabi_mouse_motion_submit_json(
        handle: u64,
        json_ptr: *const u8,
        json_len: usize,
    ) -> i32;
    pub fn trueos_cabi_mouse_motion_cursor_idle(handle: u64) -> i32;
    pub fn trueos_cabi_keyboard_control_request(
        label_ptr: *const u8,
        label_len: usize,
        out_keyboard: *mut KeyboardControlDeviceInfo,
    ) -> i32;
    pub fn trueos_cabi_keyboard_control_release(handle: u64) -> i32;
    pub fn trueos_cabi_keyboard_control_submit(
        handle: u64,
        command: *const KeyboardControlCommand,
    ) -> i32;
    pub fn trueos_cabi_keyboard_control_submit_text(
        handle: u64,
        text_ptr: *const u8,
        text_len: usize,
        interval_ms: u32,
        flags: u32,
    ) -> i32;
    pub fn trueos_cabi_keyboard_control_submit_json(
        handle: u64,
        json_ptr: *const u8,
        json_len: usize,
    ) -> i32;
    pub fn trueos_cabi_keyboard_control_idle(handle: u64) -> i32;
    pub fn trueos_cabi_gamepad_control_request(
        label_ptr: *const u8,
        label_len: usize,
        out_gamepad: *mut GamepadControlDeviceInfo,
    ) -> i32;
    pub fn trueos_cabi_gamepad_control_release(handle: u64) -> i32;
    pub fn trueos_cabi_gamepad_control_submit(
        handle: u64,
        command: *const GamepadControlCommand,
    ) -> i32;
    pub fn trueos_cabi_gamepad_control_submit_json(
        handle: u64,
        json_ptr: *const u8,
        json_len: usize,
    ) -> i32;
    pub fn trueos_cabi_gamepad_control_idle(handle: u64) -> i32;
    pub fn trueos_cabi_gamepad_control_snapshot(
        handle: u64,
        out_snapshot: *mut GamepadControlSnapshot,
    ) -> i32;
    pub fn trueos_cabi_input_combo_request(
        source_kind: u8,
        requested_color: i32,
        label_ptr: *const u8,
        label_len: usize,
        out_combo: *mut TrueosInputCombo,
    ) -> i32;
    pub fn trueos_cabi_input_combo_set_color(combo_id: u32, color_id: u8) -> i32;
    pub fn trueos_cabi_input_combo_bind_mouse(
        combo_id: u32,
        controller_id: u32,
        slot_id: u32,
        ep_target: u32,
    ) -> i32;
    pub fn trueos_cabi_input_combo_bind_keyboard(
        combo_id: u32,
        controller_id: u32,
        slot_id: u32,
        ep_target: u32,
    ) -> i32;
    pub fn trueos_cabi_input_combo_bind_tablet(
        combo_id: u32,
        controller_id: u32,
        slot_id: u32,
        ep_target: u32,
    ) -> i32;
    pub fn trueos_cabi_input_combo_bind_gamepad(
        combo_id: u32,
        controller_id: u32,
        slot_id: u32,
        ep_target: u32,
    ) -> i32;
    pub safe fn trueos_cabi_input_combo_remove(combo_id: u32) -> i32;
    pub fn trueos_cabi_input_combo_read(out: *mut TrueosInputCombo, out_cap: u32) -> u32;
    pub fn trueos_cabi_hid_keyboard_read(
        controller_id: u32,
        slot_id: u32,
        ep_target: u32,
        out: *mut TrueosHidKeyboardSample,
        out_cap: u32,
        out_dropped: *mut u32,
    ) -> u32;
    pub fn trueos_cabi_hid_mouse_read(
        controller_id: u32,
        slot_id: u32,
        ep_target: u32,
        out: *mut TrueosHidMouseSample,
        out_cap: u32,
        out_dropped: *mut u32,
    ) -> u32;
    pub fn trueos_cabi_hid_tablet_read(
        controller_id: u32,
        slot_id: u32,
        ep_target: u32,
        out: *mut TrueosHidTabletSample,
        out_cap: u32,
        out_dropped: *mut u32,
    ) -> u32;
    pub fn trueos_cabi_hid_hut_read_mice(out: *mut TrueosHidHutMouseState, out_cap: u32) -> u32;
    pub fn trueos_cabi_hid_hut_read_tablets(out: *mut TrueosHidHutTabletState, out_cap: u32)
    -> u32;
    pub fn trueos_cabi_hid_hut_read_keyboards(
        out: *mut TrueosHidHutKeyboardState,
        out_cap: u32,
    ) -> u32;
    pub fn trueos_cabi_input_pop_keyboard_output(out: *mut TrueosKeyboardOutputEvent) -> i32;
    pub fn trueos_cabi_input_read_keyboard_output_since(
        read_seq: u64,
        out: *mut TrueosKeyboardOutputEvent,
        out_cap: u32,
        out_next_seq: *mut u64,
        out_dropped: *mut u32,
    ) -> u32;
    pub fn trueos_cabi_input_midi_read_v1(
        read_seq: u64,
        out: *mut TrueosMidiInputEventV1,
        out_cap: u32,
        out_next_seq: *mut u64,
        out_dropped: *mut u32,
    ) -> u32;
    pub fn trueos_cabi_mouse_poll(out: *mut TrueosMouseState) -> i32;

    /// Native byte-pair environment. Null/short output queries required bytes;
    /// get returns -2 when absent. Other errors are negative native codes.
    pub fn trueos_cabi_env_get_v1(
        key: *const u8, key_len: usize, out: *mut u8, capacity: usize,
    ) -> isize;
    /// Consistent LE u32 pair count, then key/value lengths and raw bytes.
    pub fn trueos_cabi_env_snapshot_v1(out: *mut u8, capacity: usize) -> isize;
    pub fn trueos_cabi_env_set_v1(
        key: *const u8, key_len: usize, value: *const u8, value_len: usize,
    ) -> i32;
    pub fn trueos_cabi_env_remove_v1(key: *const u8, key_len: usize) -> i32;
    /// Read-only native stream classification; stream 0/1/2 means stdin/out/err.
    /// Returns 1 for a terminal route, 0 otherwise, without claiming its lease.
    pub fn trueos_cabi_stdio_is_terminal_v1(stream: u32) -> i32;
    /// Native VM owner ID (which=0) or generation-checked parent (which=1).
    /// IDs are VM slot + 1; zero means no such execution owner.
    pub fn trueos_cabi_process_identity_v1(which: u32) -> u32;
    pub safe fn trueos_cabi_env_args_count() -> usize;
    pub fn trueos_cabi_env_arg(index: usize, out_ptr: *mut u8, out_cap: usize) -> isize;
    pub fn trueos_cabi_env_var(
        key_ptr: *const u8,
        key_len: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    /// Cooperative stop: operation 0 registers the sole cleanup owner;
    /// operation 1 returns 0 (running), 1 (stop requested), or -1 (invalid).
    /// Finish cleanup through trueos_cabi_blueprint_shutdown.
    pub fn trueos_cabi_blueprint_stop_control_v1(operation: u32) -> i32;
    pub fn trueos_cabi_lifecycle_poll(out: *mut TrueosLifecyclePreparePause) -> i32;
    pub fn trueos_cabi_lifecycle_ready(operation: u64, checkpoint_version: u64) -> i32;
    pub fn trueos_cabi_lifecycle_ready_with_checkpoint(
        operation: u64,
        checkpoint_version: u64,
        checkpoint_ptr: *const u8,
        checkpoint_len: usize,
    ) -> i32;
    pub fn trueos_cabi_lifecycle_checkpoint_restore(
        out_ptr: *mut u8,
        out_cap: usize,
        out_version: *mut u64,
    ) -> isize;
    pub fn trueos_cabi_lifecycle_identity(out: *mut TrueosLifecycleIdentity) -> i32;
    pub fn trueos_cabi_shell_attached_write(data_ptr: *const u8, data_len: usize) -> usize;
    pub fn trueos_cabi_shell_attached_read_v1(out_ptr: *mut u8, out_cap: usize) -> isize;
    pub safe fn trueos_cabi_shell_attached_observe_v1() -> u32;
    pub safe fn trueos_cabi_shell_attached_wait_after_v1(observed: u32, timeout_ms: u64) -> i32;
    pub safe fn trueos_cabi_shell_attached_wake_v1() -> i32;
    pub fn trueos_cabi_env_current_dir(out_ptr: *mut u8, out_cap: usize) -> isize;
    pub safe fn trueos_cabi_shell_attached_read_byte() -> i32;
    pub fn trueos_cabi_shell_attached_retarget_slot(slot_ptr: *const u8, slot_len: usize) -> i32;

    pub fn trueos_cabi_shell3_session_open_v1(
        script_ptr: *const u8,
        script_len: usize,
        cols: u32,
        rows: u32,
        stdin_open: u32,
    ) -> i64;
    pub fn trueos_cabi_shell3_session_read_v1(
        session: u64,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub fn trueos_cabi_shell3_session_write_v1(
        session: u64,
        bytes_ptr: *const u8,
        bytes_len: usize,
    ) -> isize;
    pub fn trueos_cabi_shell3_session_control_v1(
        session: u64,
        operation: u32,
        cols: u32,
        rows: u32,
    ) -> i32;
    pub fn trueos_cabi_shell3_window_v1(x: i32, y: i32, width: u32, height: u32) -> i64;
    pub fn trueos_cabi_blueprint_launch_script_v1(
        payload_ptr: *const u8,
        payload_len: usize,
    ) -> i32;
    pub fn trueos_cabi_img_open_v1(paths_ptr: *const u8, paths_len: usize) -> i32;
    pub fn trueos_cabi_vid_open_v1(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_vid_open_v2(path_ptr: *const u8, path_len: usize) -> i32;
    pub fn trueos_cabi_blueprint_child_spawn_v1(
        initial_ptr: *const u8,
        initial_len: usize,
        out_handle: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_blueprint_child_spawn_program_v1(
        request: *const u8,
        len: usize,
        out_handle: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_blueprint_child_read_v1(handle: u64, out: *mut u8, cap: usize) -> isize;
    pub fn trueos_cabi_blueprint_child_send_v1(
        handle: u64,
        data_ptr: *const u8,
        data_len: usize,
    ) -> isize;
    pub fn trueos_cabi_blueprint_child_receive_v1(
        handle: u64,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> isize;
    pub fn trueos_cabi_blueprint_child_status_v1(handle: u64) -> i32;
    pub fn trueos_cabi_blueprint_child_terminate_v1(handle: u64) -> i32;
    pub fn trueos_cabi_blueprint_exit_reason(data_ptr: *const u8, data_len: usize) -> i32;
    pub fn trueos_cabi_blueprint_shutdown(data_ptr: *const u8, data_len: usize) -> i32;
    pub safe fn trueos_cabi_blueprint_return_to_cli() -> i32;
    pub fn trueos_cabi_blueprint_terminal_lease_current_v1(
        ready_epoch: u64,
        out_epoch: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_blueprint_terminal_lease_release_v1(
        expected_epoch: u64,
        out_ticket: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_blueprint_terminal_lease_poll_reentry_v1(
        ticket: u64,
        out_epoch: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_blueprint_terminal_surface_snapshot_v1(
        out_generation: *mut u64,
        out_cols: *mut u32,
        out_rows: *mut u32,
    ) -> i32;
    pub fn trueos_cabi_konsole_size(out_cols: *mut u32, out_rows: *mut u32) -> i32;
    pub fn trueos_cabi_konsole_begin_frame(cols: u32, rows: u32, reserved_top_rows: u32) -> i32;
    pub fn trueos_cabi_ntp_current_unix_seconds() -> u64;
    pub fn trueos_cabi_ntp_kernel_date_day_month_year(out_ptr: *mut u8, out_cap: usize) -> usize;
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MouseMotionCursorInfo {
    pub handle: u64,
    pub slot_id: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MouseMotionCommand {
    pub opcode: u8,
    pub path: u8,
    pub easing: u8,
    pub flags: u8,
    pub duration_ms: u32,
    pub x: i32,
    pub y: i32,
    pub control1_x: i32,
    pub control1_y: i32,
    pub control2_x: i32,
    pub control2_y: i32,
    pub buttons_set: u32,
    pub buttons_clear: u32,
    pub wheel: i16,
    pub reserved: u16,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct KeyboardControlDeviceInfo {
    pub handle: u64,
    pub slot_id: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct KeyboardControlCommand {
    pub opcode: u8,
    pub flags: u8,
    pub modifiers: u8,
    pub reserved0: u8,
    pub duration_ms: u32,
    pub codepoint: u32,
    pub key_code: u16,
    pub reserved1: u16,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GamepadControlDeviceInfo {
    pub handle: u64,
    pub slot_id: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GamepadControlCommand {
    pub opcode: u8,
    pub easing: u8,
    pub flags: u8,
    pub reserved0: u8,
    pub duration_ms: u32,
    pub buttons_set: u32,
    pub buttons_clear: u32,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub left_trigger: u16,
    pub right_trigger: u16,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GamepadControlSnapshot {
    pub slot_id: u32,
    pub sequence: u32,
    pub buttons_down: u32,
    pub reserved0: u32,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub left_trigger: u16,
    pub right_trigger: u16,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosMouseState {
    pub x: i32,
    pub y: i32,
    pub dx: i32,
    pub dy: i32,
    pub wheel: i32,
    pub buttons: u32,
    pub seq: u32,
    pub slot_id: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosTabletEvent {
    pub slot_id: u32,
    pub buttons: u8,
    pub report_id: u8,
    pub x_raw: u16,
    pub y_raw: u16,
    pub x_norm_q15: u16,
    pub y_norm_q15: u16,
    pub flags: u8,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosHidMouseSample {
    pub t_ms: u32,
    pub seq: u32,
    pub slot_id: u32,
    pub buttons: u8,
    pub dx: i8,
    pub dy: i8,
    pub wheel: i8,
    pub flags: u8,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosHidKeyboardSample {
    pub t_ms: u32,
    pub seq: u32,
    pub slot_id: u32,
    pub modifiers: u8,
    pub reserved0: u8,
    pub reserved1: u16,
    pub keys: [u8; 6],
    pub ascii: [u8; 6],
    pub flags: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosHidTabletSample {
    pub t_ms: u32,
    pub seq: u32,
    pub slot_id: u32,
    pub buttons: u8,
    pub report_id: u8,
    pub flags: u8,
    pub reserved0: u8,
    pub x_raw: u16,
    pub y_raw: u16,
    pub x_norm_q15: u16,
    pub y_norm_q15: u16,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosKeyboardOutputEvent {
    pub t_ms: u32,
    pub seq: u32,
    pub device_seq: u32,
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub modifiers: u8,
    pub kind: u8,
    pub utf8_len: u8,
    pub reserved0: u8,
    pub key_code: u16,
    pub reserved1: u16,
    pub codepoint: u32,
    pub utf8: [u8; 4],
    pub flags: u32,
}

/// Versioned USB-MIDI note edge exported to Blueprint-owned synthesis.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosMidiInputEventV1 {
    pub seq: u64,
    pub controller_id: u32,
    pub slot_id: u32,
    pub channel: u8,
    pub note: u8,
    pub velocity: u8,
    pub gate: u8,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosHidCursorEvent {
    pub t_ms: u32,
    pub seq: u32,
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub hid_kind: u8,
    pub reserved0: u8,
    pub reserved1: u16,
    pub buttons_down: u32,
    pub wheel: i16,
    pub reserved2: u16,
    pub x: f64,
    pub y: f64,
    pub flags: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosHidHutMouseState {
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub buttons_down: u32,
    pub combo_id: u32,
    pub source_kind: u8,
    pub virtual_device: u8,
    pub source_tag_len: u8,
    pub reserved0: u8,
    pub source_tag: [u8; 32],
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosHidHutTabletState {
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub x_raw: u16,
    pub y_raw: u16,
    pub buttons_down: u32,
    pub report_id: u8,
    pub source_kind: u8,
    pub virtual_device: u8,
    pub source_tag_len: u8,
    pub combo_id: u32,
    pub source_tag: [u8; 32],
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosHidHutKeyboardState {
    pub controller_id: u32,
    pub slot_id: u32,
    pub ep_target: u32,
    pub combo_id: u32,
    pub modifiers: u8,
    pub source_kind: u8,
    pub virtual_device: u8,
    pub source_tag_len: u8,
    pub keys: [u8; 6],
    pub ascii: [u8; 6],
    pub key_down_bits: [u32; 8],
    pub source_tag: [u8; 32],
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct TrueosInputCombo {
    pub combo_id: u32,
    pub source_kind: u8,
    pub source_tag_len: u8,
    pub color_id: u8,
    pub flags: u8,
    pub source_tag: [u8; 32],
    pub mouse_controller_id: u32,
    pub mouse_slot_id: u32,
    pub mouse_ep_target: u32,
    pub keyboard_controller_id: u32,
    pub keyboard_slot_id: u32,
    pub keyboard_ep_target: u32,
    pub tablet_controller_id: u32,
    pub tablet_slot_id: u32,
    pub tablet_ep_target: u32,
    pub gamepad_controller_id: u32,
    pub gamepad_slot_id: u32,
    pub gamepad_ep_target: u32,
}

const _: () = assert!(core::mem::size_of::<TrueosInputCombo>() == 88);

/// Versioned UI4 state. Title is UTF-8 broker metadata, bounded to 120 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TrueosUi4WindowStateV1 {
    pub version: u32,
    pub visible: u32,
    pub hit_testable: u32,
    pub opacity: u32,
    pub focused: u32,
    pub reserved: [u32; 3],
}


mod scalar_import_safety {
    // Each safe import must coerce to a safe function pointer; pointer APIs
    // continue to require an unsafe function pointer.
    const _: extern "C" fn(u64) -> i32 = super::trueos_cabi_dobby_ui4_focus;
    const _: extern "C" fn() -> isize = super::trueos_cabi_dobby_ui4_observe_prepare;
    const _: extern "C" fn(u16, u16, u32) -> i32 = super::trueos_cabi_dobby_ui4_pointer;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_dobby_ui4_key;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_vmedia_image_decode_commit;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_vmedia_image_decode_status;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_vmedia_image_decode_discard;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_solara_frame_begin;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_ui4_scene_first_presentation_take;
    const _: extern "C" fn(u32, u64) -> i32 = super::trueos_cabi_ui4_scene_frame_was_presented_v1;
    const _: extern "C" fn() -> u64 = super::trueos_cabi_ui4_scene_output_dimensions;
    const _: extern "C" fn(u32, u32) -> u64 = super::trueos_cabi_ui4_scene_physical_extent_v1;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_ui4_solara_frame_close;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_solara_frame_close_requested;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_scene_frame_primary_activation;
    const _: extern "C" fn(u32, i32, i32) -> i32 = super::trueos_cabi_ui4_scene_frame_set_position;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_scene_frame_set_opacity;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_scene_frame_set_arc;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_scene_set_display_bottom_color;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_ui4_scene_get_display_bottom_color;
    const _: extern "C" fn(u32, i32) -> i32 = super::trueos_cabi_ui4_scene_display_fade_v1;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_scene_frame_set_hit_testable;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_scene_frame_set_escape_key_action;
    const _: extern "C" fn(u32, u32, u32) -> i32 = super::trueos_cabi_ui4_scene_frame_resize;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_ui4_scene_sprite_frame_begin;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_ui4_scene_visual_frame_begin;
    const _: extern "C" fn() = super::trueos_cabi_poll_once;
    const _: extern "C" fn(u64) = super::trueos_cabi_sleep_ms;
    const _: extern "C" fn() -> usize = super::trueos_cabi_thread_current_id;
    const _: extern "C" fn() -> usize = super::trueos_cabi_thread_available_parallelism;
    const _: extern "C" fn(u32, u32) -> i32 = super::trueos_cabi_thread_configure_placement_v1;
    const _: extern "C" fn(u32) -> u32 = super::trueos_cabi_thread_swap_child_role_v1;
    const _: extern "C" fn(u32) -> u32 = super::trueos_cabi_thread_swap_activity_v1;
    const _: extern "C" fn() -> u32 = super::trueos_cabi_wls_current_slot;
    const _: extern "C" fn() -> u64 = super::trueos_time_monotonic_nanos;
    const _: extern "C" fn() -> u64 = super::trueos_time_unix_seconds;
    const _: extern "C" fn() -> u64 = super::trueos_time_unix_nanos;
    const _: extern "C" fn() -> u64 = super::trueos_cabi_boot_timestamp_secs;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_async_fs_status;
    const _: extern "C" fn(u32) -> isize = super::trueos_cabi_async_fs_result_len;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_async_fs_discard;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_archive_status;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_archive_discard;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_net_fetch_result;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_net_fetch_discard;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_net_fetch_bytes_discard;
    const _: extern "C" fn(u32, u64) -> i32 = super::trueos_cabi_net_fetch_wait;
    const _: extern "C" fn(u32, u64) -> i32 = super::trueos_cabi_net_fetch_bytes_wait;
    const _: extern "C" fn() -> i32 = super::trueos_cabi_smtp_password_configured;
    const _: extern "C" fn(u32) -> i32 = super::trueos_cabi_input_combo_remove;
    const _: extern "C" fn() -> usize = super::trueos_cabi_env_args_count;
    const _: extern "C" fn() -> i32 = super::trueos_cabi_shell_attached_read_byte;
    const _: extern "C" fn() -> i32 = super::trueos_cabi_blueprint_return_to_cli;
    const _: unsafe extern "C" fn(u32, usize, *mut u8, usize) -> isize = super::trueos_cabi_async_fs_result_read;
}
