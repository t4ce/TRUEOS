//! Guest-side vmcall protocol.
//!
//! Mirrors CommPage layout from src/hv/vmcall.rs.
//! Guest writes request fields, issues vmcall (synchronous — host handles
//! and vmresumes before this call returns), then reads back the response.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

// ── op codes ─────────────────────────────────────────────────────────────────
pub const OP_PRESERVE: u32 = 0x01;
pub const OP_PING: u32 = 0x02;
pub const OP_UNIX_TIME: u32 = 0x03;
pub const OP_YIELD: u32 = 0x04;
pub const OP_SLEEP_MS: u32 = 0x05;
pub const OP_RAND_BYTES: u32 = 0x06;
pub const OP_BP_CPU_COUNT: u32 = 0x07;
pub const OP_MONOTONIC_NANOS: u32 = 0x08;
pub const OP_LIFECYCLE_PAUSE: u32 = 0x09;
pub const OP_BP_REL_IMAGE_EXEC_ENABLE: u32 = 0x0A;
pub const OP_BP_REL_IMAGE_EXEC_DISABLE: u32 = 0x0B;
pub const OP_BP_LIFECYCLE_POLL: u32 = 0x0C;
pub const OP_BP_LIFECYCLE_READY: u32 = 0x0D;
pub const OP_BP_LIFECYCLE_IDENTITY: u32 = 0x0E;
pub const OP_LIFECYCLE_SNAPSHOT: u32 = 0x0F;
pub const OP_BP_LIFECYCLE_CHECKPOINT_RESTORE: u32 = 0x160;
pub const OP_BP_RAPL_SNAPSHOT_READ: u32 = 0x91;
pub const OP_BP_RAPL_HISTORY_READ: u32 = 0x92;
pub const OP_BP_PCI_SNAPSHOT_READ: u32 = 0x93;
pub const OP_BP_THERMAL_SNAPSHOT_READ: u32 = 0x94;
pub const OP_BP_VGPU_VVIDEO_CREATE: u32 = 0x95;
pub const OP_BP_VGPU_VVIDEO_FLUSH: u32 = 0x96;
pub const OP_BP_VGPU_VVIDEO_INVALIDATE: u32 = 0x97;
pub const OP_BP_VGPU_DEVICE_DIAGNOSTICS: u32 = 0x90;
pub const OP_BP_SYSTEM_SERVICES_SNAPSHOT_READ: u32 = 0xA4;
pub const OP_BP_BIOS_SCHEMA_SNAPSHOT_READ: u32 = 0x178;
pub const OP_BP_VGPU_OPEN: u32 = 0xA5;
pub const OP_BP_VGPU_CLOSE: u32 = 0xA6;
pub const OP_BP_VGPU_DEVICE_INFO: u32 = 0xA7;
pub const OP_BP_VGPU_BUFFER_CREATE: u32 = 0xA8;
pub const OP_BP_VGPU_BUFFER_DESTROY: u32 = 0xA9;
pub const OP_BP_VGPU_BUFFER_INFO: u32 = 0xAA;
pub const OP_BP_VGPU_QUEUE_CREATE: u32 = 0xAB;
pub const OP_BP_VGPU_QUEUE_DESTROY: u32 = 0xAC;
pub const OP_BP_VGPU_SUBMIT_CONTROL_NOP: u32 = 0xAD;
pub const OP_BP_VGPU_TIMELINE: u32 = 0xAE;
pub const OP_BP_VGPU_WAIT: u32 = 0xAF;
pub const OP_BP_VGPU_BUFFER_WRITE: u32 = 0xB0;
pub const OP_BP_VGPU_BUFFER_READ: u32 = 0xB1;
pub const OP_BP_VGPU_UI4_SURFACE_ACQUIRE: u32 = 0x124;
pub const OP_BP_VGPU_UI4_SURFACE_DISCARD: u32 = 0x125;
pub const OP_BP_VGPU_UI4_SURFACE_CLEAR_SUBMIT: u32 = 0x126;
pub const OP_BP_VGPU_SHADER_MODULE_CREATE: u32 = 0x127;
pub const OP_BP_VGPU_SHADER_MODULE_DESTROY: u32 = 0x128;
pub const OP_BP_VGPU_RENDER_PIPELINE_CREATE: u32 = 0x129;
pub const OP_BP_VGPU_RENDER_PIPELINE_DESTROY: u32 = 0x12A;
pub const OP_BP_VGPU_EMOMODEL_SKIN_CREATE_V1: u32 = 0x260;
pub const OP_BP_VGPU_EMOMODEL_SKIN_SUBMIT_V1: u32 = 0x261;
pub const OP_BP_VGPU_EMOMODEL_SKIN_DESTROY_V1: u32 = 0x262;
pub const OP_BP_VGPU_EMOMODEL_LIVE_SKIN_CREATE_V1: u32 = 0x263;
pub const OP_BP_VGPU_EMOMODEL_LIVE_SKIN_SUBMIT_V1: u32 = 0x264;
pub const OP_BP_VGPU_UI4_INDEXED_SUBMIT: u32 = 0x12B;
pub const OP_BP_ASYNC_FS_RECORD_KEY_START: u32 = 0x12C;
/// Publish an active BlueprintScene lease after its kernel-owned compute
/// producer has supplied the exact release proof. This opcode deliberately
/// names neither the producer nor a UI toolkit.
pub const OP_BP_UI4_SCENE_COMPUTE_FRAME_PUBLISH: u32 = 0x12D;
pub const OP_BP_UI4_SHELL2_FONT_SCALE_STEPS_V1: u32 = 0x12E;
pub const OP_BP_UI4_SOLARA_FONT_SIZES: u32 = 0xB2;
pub const OP_BP_UI4_SOLARA_FRAME_OPEN: u32 = 0xB3;
pub const OP_BP_UI4_SOLARA_FRAME_BEGIN: u32 = 0xB4;
pub const OP_BP_UI4_SOLARA_FRAME_PUBLISH: u32 = 0xB6;
/// `arg0=window`, `arg1=close flags` (zero preserves legacy/default teardown).
pub const OP_BP_UI4_SOLARA_FRAME_CLOSE: u32 = 0xB7;
pub const OP_BP_UI4_SOLARA_TEXT_SCENE: u32 = 0xB8;
pub const OP_BP_GRIDPAPER_SNAPSHOT_SUBMIT: u32 = 0xB9;
pub const OP_BP_GRIDPAPER_SNAPSHOT_CHECKPOINT: u32 = 0xF9;
pub const OP_BP_GRIDPAPER_CLOSE: u32 = 0xBA;
pub const OP_BP_GRIDPAPER_TEXT_ANIMATIONS_SUBMIT: u32 = 0xBB;
pub const OP_BP_PRINTER_SNAPSHOT_READ: u32 = 0xBC;
pub const OP_BP_PRINT2D_SUBMIT: u32 = 0xBD;
pub const OP_BP_PRINT2D_STATUS: u32 = 0xBE;
pub const OP_BP_GRIDPAPER_PRINT_REQUEST_TAKE: u32 = 0xBF;
pub const OP_BP_UI4_SCENE_SKYBOX_UPLOAD_BEGIN: u32 = 0xC0;
pub const OP_BP_UI4_SCENE_SKYBOX_UPLOAD_CHUNK: u32 = 0xC1;
pub const OP_BP_UI4_SCENE_SKYBOX_UPLOAD_FINISH: u32 = 0xC2;
pub const OP_BP_UI4_SCENE_SKYBOX_RENDER: u32 = 0xC3;
pub const OP_BP_UI4_SCENE_SKYBOX_REGISTER_KERNEL: u32 = 0xC4;
pub const OP_BP_UI4_SCENE_WRITE_OPAQUE_RGBA8: u32 = 0xC8;
pub const OP_BP_UI4_SCENE_ENABLE_COLLAPSE_V1: u32 = 0x233;
pub const OP_BP_UI4_SCENE_FRAME_PRIMARY_ACTIVATION: u32 = 0x206;
pub const OP_BP_UI4_SCENE_FRAME_GET_POSITION: u32 = 0x205;
pub const OP_BP_UI4_SCENE_FRAME_SET_POSITION: u32 = 0xC5;
pub const OP_BP_UI4_SCENE_FRAME_RESIZE: u32 = 0xC6;
pub const OP_BP_UI4_SCENE_FRAME_OPEN_LAYERED_V1: u32 = 0x180;
pub const OP_BP_UI4_SCENE_FRAME_LAYER_V1: u32 = 0x181;
pub const OP_BP_UI4_WINIT_FRAME_OPEN_V1: u32 = 0x184;
pub const OP_BP_UI4_WINIT_FRAME_OPEN_SCALED_V1: u32 = 0x188;
pub const OP_BP_UI4_SCENE_SPRITE_FRAME_BEGIN_REGION_V1: u32 = 0x185;
pub const OP_BP_UI4_SCENE_FRAME_OPEN_STREAMING: u32 = 0xC7;
pub const OP_BP_SHELL_ATTACHED_READ: u32 = 0xCB;
pub const OP_BP_INPUT_KEYBOARD_OUTPUT_POP: u32 = 0xCC;
pub const OP_BP_INPUT_KEYBOARD_OUTPUT_SINCE: u32 = 0xCD;
pub const OP_BP_INPUT_MIDI_READ_V1: u32 = 0x200;
pub const OP_BP_INPUT_HUT_SNAPSHOT_V1: u32 = 0x257;
/// arg0 operation 0=request, 1=color, 2..5=mouse/keyboard/tablet/gamepad bind,
/// 6=remove; arg1 combo id. Request payloads and combo replies use input wire V1.
pub const OP_BP_INPUT_COMBO_CONTROL_V1: u32 = 0x258;
pub const OP_BP_MIO_SOCKET_POLL_READY: u32 = 0x201;
pub const OP_BP_PLATFORM_WAIT_OBSERVE: u32 = 0x202;
pub const OP_BP_PLATFORM_WAIT_AFTER: u32 = 0x203;
pub const OP_BP_SERVICE_LANE_CAPACITY: u32 = 0x204;
pub const OP_BP_SERVICE_LANE_CANCELLED: u32 = 0x207;
/// No arguments/payload: logical CPU slot in low 32 bits, core kind in bits 32..39.
pub const OP_BP_SERVICE_LANE_PLACEMENT_V1: u32 = 0x25a;
pub const OP_BP_THREAD_SUBMIT: u32 = 0x217;
pub const OP_BP_GUEST_COMPUTE_SUBMIT: u32 = 0x215;
pub const OP_BP_GUEST_COMPUTE_CAPACITY: u32 = 0x216;
pub const OP_BP_X86_LAST_AP_SUBMIT: u32 = 0x227;
pub const OP_BP_THREAD_CONTROL_V1: u32 = 0x226;
pub const OP_BP_STOP_CONTROL_V1: u32 = 0x21A; // arg0 register(0)/poll(1) -> rc/requested
/// `arg0=owned frame`, `arg1=0xRRGGBB`; primary display's shared opaque backdrop.
pub const OP_BP_UI4_SCENE_SET_DISPLAY_BOTTOM_COLOR: u32 = 0x208;
/// `arg0=owned frame`; returns the shared backdrop as `0xRRGGBB` or a negative status.
pub const OP_BP_UI4_SCENE_GET_DISPLAY_BOTTOM_COLOR: u32 = 0x25F;
/// `arg0=owned frame`, payload=`red[256] + green[256] + blue[256]` u16 LE.
pub const OP_BP_UI4_SCENE_SET_DISPLAY_GAMMA_RAMP: u32 = 0x211;
/// arg0=owned window, arg1=signed fade -65535 (black)..65535 (white); 0 restores.
pub const OP_BP_UI4_SCENE_DISPLAY_FADE: u32 = 0x220;
pub const OP_BP_ASYNC_FS_READ_START: u32 = 0xCE;
pub const OP_BP_ASYNC_FS_REMOVE_START: u32 = 0xCF;
pub const OP_BP_ASYNC_FS_STATUS: u32 = 0xD0;
pub const OP_BP_ASYNC_FS_RESULT_LEN: u32 = 0xD1;
pub const OP_BP_ASYNC_FS_RESULT_READ: u32 = 0xD2;
pub const OP_BP_ASYNC_FS_DISCARD: u32 = 0xD3;
pub const OP_BP_UI4_SCENE_PAN_EVENT_TAKE: u32 = 0xD4;
pub const OP_BP_ASYNC_FS_WRITE_BEGIN: u32 = 0xD5;
pub const OP_BP_ASYNC_FS_WRITE_CHUNK: u32 = 0xD6;
pub const OP_BP_ASYNC_FS_WRITE_COMMIT: u32 = 0xD7;
pub const OP_BP_ASYNC_FS_CREATE_DIR_ALL_START: u32 = 0xD8;
/// Create one directory; parent must exist and destination must be absent.
pub const OP_BP_ASYNC_FS_CREATE_DIR_START_V1: u32 = 0x24e;
/// arg0=expected node kind (1=file, 2=empty directory), payload=path.
pub const OP_BP_ASYNC_FS_REMOVE_LEAF_START_V1: u32 = 0x24f;
pub const OP_BP_ASYNC_FS_STAT_START: u32 = 0xD9;
pub const OP_BP_ASYNC_FS_LIST_DIR_START: u32 = 0xDA;
pub const OP_BP_ASYNC_FS_LIST_MOUNTS_START: u32 = 0x139;
pub const OP_BP_ASYNC_FS_RENAME_START: u32 = 0x13A;
pub const OP_BP_ASYNC_FS_TYPED_STAT_START: u32 = 0x170;
pub const OP_BP_ASYNC_FS_TYPED_LIST_DIR_START: u32 = 0x171;
pub const OP_BP_ASYNC_FS_SELECT_FILES_START_V1: u32 = 0x212;
pub const OP_BP_ASYNC_FS_TYPED_WRITE_BEGIN: u32 = 0x172;
pub const OP_BP_ASYNC_FS_CHECKED_WRITE_BEGIN_V1: u32 = 0x21E;
pub const OP_BP_FS_TYPED_WRITE_BEGIN: u32 = 0x173;
pub const OP_BP_FS_TYPED_STAT: u32 = 0x174;
pub const OP_BP_FS_TYPED_LIST_DIR: u32 = 0x175;
pub const OP_BP_UI4_SCENE_SET_CURSOR_STEP: u32 = 0x177;
pub const OP_BP_UI4_SCENE_SET_CENTER_SNAPPED_MOUSE: u32 = 0x17C;
pub const OP_BP_SHELL_ATTACHED_WAIT_READABLE: u32 = 0x13B;
pub const OP_BP_CHILD_SPAWN_V1: u32 = 0x13C;
pub const OP_BP_CHILD_SEND_V1: u32 = 0x13D;
pub const OP_BP_CHILD_RECEIVE_V1: u32 = 0x13E;
pub const OP_BP_CHILD_STATUS_V1: u32 = 0x13F;
pub const OP_BP_CHILD_TERMINATE_V1: u32 = 0x140;
pub const OP_BP_SHELL3_WINDOW_V1: u32 = 0x187;
pub const OP_BP_SHELL3_SESSION_OPEN_V1: u32 = 0x189;
pub const OP_BP_SHELL3_SESSION_READ_V1: u32 = 0x18a;
pub const OP_BP_SHELL3_SESSION_WRITE_V1: u32 = 0x18b;
pub const OP_BP_SHELL3_SESSION_CONTROL_V1: u32 = 0x18c;
pub const OP_BP_LAUNCH_SCRIPT_V1: u32 = 0x186;
pub const OP_BP_IMG_OPEN_V1: u32 = 0x17B;
pub const OP_BP_VID_OPEN_V1: u32 = 0x182;
pub const OP_BP_VID_OPEN_V2: u32 = 0x183;
pub const OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT: u32 = 0x141;
pub const OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT_V2: u32 = 0x14C;
pub const OP_BP_VGPU_UI4_SHINGLE_FLOOR_SUBMIT_V2: u32 = 0x23E;
pub const OP_BP_VGPU_RETAINED_MESH_CREATE: u32 = 0x14D;
pub const OP_BP_VGPU_UI4_PREPARED_RASTER_BATCH_V1: u32 = 0x218;
pub const OP_BP_VGPU_RETAINED_MESH_DESTROY: u32 = 0x14E;
pub const OP_BP_VGPU_RETAINED_FRAME_SUBMIT: u32 = 0x14F;
pub const OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V2: u32 = 0x179; // payload RetainedFrameSubmitV2 -> TimelinePoint
pub const OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V3: u32 = 0x17A; // payload RetainedFrameSubmitV3 -> TimelinePoint
pub const OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V4: u32 = 0x17D; // payload RetainedFrameSubmitV4 -> TimelinePoint
const _: () = {
    assert!(OP_BP_VGPU_RETAINED_MESH_CREATE == 0x14D);
    assert!(OP_BP_VGPU_RETAINED_MESH_DESTROY == 0x14E);
    assert!(OP_BP_VGPU_RETAINED_FRAME_SUBMIT == 0x14F);
    assert!(OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V2 == 0x179);
    assert!(OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V3 == 0x17A);
};
pub const OP_BP_CLIPBOARD_COMMAND_V1: u32 = 0x230;
/// Bounded pointer-free Hull microfont text runs into a retired frame lease.
pub const OP_BP_UI4_HULL_TEXT_RUNS_V1: u32 = 0x235;
/// Owner-scoped asynchronous web-image lifecycle; no image bytes cross the VM.
pub const OP_BP_UI4_HULL_IMAGE_REQUEST_V1: u32 = 0x239;
pub const OP_BP_UI4_HULL_IMAGE_STATUS_V1: u32 = 0x23A;
pub const OP_BP_UI4_HULL_IMAGE_RELEASE_V1: u32 = 0x23B;
pub const OP_BP_UI4_HULL_IMAGE_RESET_V1: u32 = 0x23C;
pub const OP_BP_UI4_SCENE_KEYBOARD_STATE: u32 = 0xDB;
pub const OP_BP_UI4_SCENE_FRAME_SET_HIT_TESTABLE: u32 = 0x123;
pub const OP_BP_UI4_SCENE_FRAME_SET_ESCAPE_KEY_ACTION: u32 = 0x150;
pub const OP_BP_UI4_SCENE_FRAME_SET_OPACITY: u32 = 0x15D;
pub const OP_BP_UI4_SCENE_FRAME_SET_ARC: u32 = 0x210;
/// Request one caller-owned asynchronous RGBA glyph resource. The kernel
/// keeps only opaque ticket/resource state; Blueprint owns glyph cache keys.
pub const OP_BP_UI4_SCENE_FONT_METRICS_V1: u32 = 0x219;
pub const OP_BP_UI4_SCENE_FONT_SPRITE_REQUEST_V1: u32 = 0x15E;
/// Poll one asynchronous glyph ticket. Pending never acquires a frame lease.
pub const OP_BP_UI4_SCENE_FONT_SPRITE_STATUS_V1: u32 = 0x15F;
pub const OP_BP_VMEDIA_IMAGE_DECODE_BEGIN: u32 = 0x142;
pub const OP_BP_VMEDIA_IMAGE_DECODE_WRITE: u32 = 0x143;
pub const OP_BP_VMEDIA_IMAGE_DECODE_COMMIT: u32 = 0x144;
pub const OP_BP_VMEDIA_IMAGE_DECODE_STATUS: u32 = 0x145;
pub const OP_BP_VMEDIA_IMAGE_DECODE_INFO: u32 = 0x146;
pub const OP_BP_VMEDIA_IMAGE_DECODE_READ: u32 = 0x147;
pub const OP_BP_VMEDIA_IMAGE_DECODE_DISCARD: u32 = 0x148;
pub const OP_BP_VMEDIA_TEXTURE_DECODE_BEGIN: u32 = 0x157;
pub const OP_BP_VMEDIA_TEXTURE_DECODE_INFO: u32 = 0x158;
pub const OP_BP_VGPU_RETAINED_TEXTURED_FRAME_V1: u32 = 0x162;
pub const OP_BP_VMEDIA_VIDEO_COMMAND_V1: u32 = 0x161;
pub const OP_BP_VMEDIA_TEXTURE_RELEASE: u32 = 0x159;
/// Pack several regular TRUEOSFS files into one deterministic tar/LZ4 archive.
/// `arg0` is the byte length of the NUL-separated source-path list; the
/// payload is that list followed by the destination archive path.
pub const OP_BP_ARCHIVE_PACK_MANY_START: u32 = 0x15A;
pub const OP_BP_ARCHIVE_LZ4_DECODE_START: u32 = 0x21B;
pub const OP_BP_ARCHIVE_RESULT_LEN: u32 = 0x21C;
pub const OP_BP_ARCHIVE_RESULT_READ: u32 = 0x21D;
pub const OP_BP_TERMINAL_LEASE_CURRENT_V1: u32 = 0x134;
pub const OP_BP_TERMINAL_LEASE_RELEASE_V1: u32 = 0x135;
pub const OP_BP_TERMINAL_LEASE_POLL_REENTRY_V1: u32 = 0x136;
pub const OP_BP_TERMINAL_SURFACE_SNAPSHOT_V1: u32 = 0x137;
pub const OP_BP_LOG_RECORD_V1: u32 = 0x138;
/// Structured Blueprint log levels carried in `OP_BP_LOG_RECORD_V1.arg0`.
///
/// Values 1 through 5 are the original wire ABI and must not be renumbered.
/// V1 carries only the level, target, and message, so `ONCE` does not include
/// a stable guest callsite identifier; a future protocol revision is required
/// for host-side once tracking across distinct guest callsites.
pub const BP_LOG_LEVEL_ERROR: u32 = v::vsys::LOG_LEVEL_ERROR;
pub const BP_LOG_LEVEL_WARN: u32 = v::vsys::LOG_LEVEL_WARN;
pub const BP_LOG_LEVEL_INFO: u32 = v::vsys::LOG_LEVEL_INFO;
pub const BP_LOG_LEVEL_DEBUG: u32 = v::vsys::LOG_LEVEL_DEBUG;
pub const BP_LOG_LEVEL_TRACE: u32 = v::vsys::LOG_LEVEL_TRACE;
pub const BP_LOG_LEVEL_IMPORTANT: u32 = v::vsys::LOG_LEVEL_IMPORTANT;
pub const BP_LOG_LEVEL_ONCE: u32 = v::vsys::LOG_LEVEL_ONCE;
pub const OP_BP_UI4_SCENE_FRAME_OPEN_IMMUTABLE: u32 = 0xDC;
pub const OP_BP_UI4_SCENE_SPRITE_UPLOAD_BEGIN: u32 = 0xDD;
pub const OP_BP_UI4_SCENE_SPRITE_UPLOAD_CHUNK: u32 = 0xDE;
pub const OP_BP_UI4_SCENE_SPRITE_UPLOAD_FINISH: u32 = 0xDF;
pub const OP_BP_UI4_SCENE_SPRITE_FRAME_BEGIN: u32 = 0xE0;
pub const OP_BP_UI4_SCENE_SPRITE_DRAW_BEGIN: u32 = 0xE1;
pub const OP_BP_UI4_SCENE_SPRITE_DRAW_CHUNK: u32 = 0xE2;
pub const OP_BP_UI4_SCENE_SPRITE_DRAW_FINISH: u32 = 0xE3;
pub const OP_BP_VRAM_SNAPSHOT_READ: u32 = 0xE4;
pub const OP_BP_UI4_SCENE_RESIZE_EVENT_TAKE: u32 = 0xE5;
pub const OP_BP_UI4_SCENE_REGISTER_CURSOR_IMAGE_V1: u32 = 0x213;
pub const OP_BP_UI4_DRAG_BEGIN_V1: u32 = 0x221;
pub const OP_BP_UI4_DRAG_CANCEL_V1: u32 = 0x222;
pub const OP_BP_UI4_DRAG_TAKE_V1: u32 = 0x223;
pub const OP_BP_UI4_SCENE_BUTTON_REGIONS_V1: u32 = 0x243;
pub const OP_BP_UI4_SCENE_HOVER_REGIONS_V1: u32 = 0x244;
pub const OP_BP_UI4_SCENE_SELECT_CURSOR_IMAGE_V1: u32 = 0x214;
pub const OP_BP_UI4_SCENE_SET_CUSTOM_CURSOR: u32 = 0xE6;
pub const OP_BP_UI4_SCENE_SET_CURSOR_ICON: u32 = 0xE7;
pub const OP_BP_UI4_SCENE_POINTER_EVENT_TAKE: u32 = 0xE8;
pub const OP_BP_UI4_SCENE_PARTICLE_CRAFT_RENDER: u32 = 0xE9;
pub const OP_BP_MOUSE_MOTION_CURSOR_REQUEST: u32 = 0xEA;
pub const OP_BP_MOUSE_MOTION_CURSOR_RELEASE: u32 = 0xEB;
pub const OP_BP_MOUSE_MOTION_SUBMIT: u32 = 0xEC;
pub const OP_BP_MOUSE_MOTION_SUBMIT_JSON: u32 = 0xED;
pub const OP_BP_MOUSE_MOTION_CURSOR_IDLE: u32 = 0xEE;
pub const OP_BP_KEYBOARD_CONTROL_REQUEST: u32 = 0xEF;
pub const OP_BP_KEYBOARD_CONTROL_RELEASE: u32 = 0xF0;
pub const OP_BP_KEYBOARD_CONTROL_SUBMIT: u32 = 0xF1;
pub const OP_BP_KEYBOARD_CONTROL_SUBMIT_TEXT: u32 = 0xF2;
pub const OP_BP_KEYBOARD_CONTROL_SUBMIT_JSON: u32 = 0xF3;
pub const OP_BP_KEYBOARD_CONTROL_IDLE: u32 = 0xF4;
pub const OP_BP_UI4_SCENE_FIRST_PRESENTATION_TAKE: u32 = 0xF5;
/// High half of arg0 selects exact-publication tracking on the existing UI4
/// publish/first-presentation operations; low half remains the window handle.
pub const UI4_SCENE_TRACK_PUBLICATION_V1: u64 = 1 << 32;
pub const OP_BP_UI4_SCENE_OUTPUT_DIMENSIONS: u32 = 0xF6;
pub const OP_BP_UI4_SCENE_FRAME_MAX_EXTENT_V1: u32 = 0x18D;
pub const OP_BP_USB_SNAPSHOT_READ: u32 = 0xF7;
pub const OP_BP_UI4_SCENE_INPUT_ROUTES: u32 = 0xF8;
pub const OP_BP_ARCHIVE_PACK_START: u32 = 0xFA;
pub const OP_BP_ARCHIVE_UNPACK_START: u32 = 0xFB;
pub const OP_BP_ARCHIVE_STATUS: u32 = 0xFC;
pub const OP_BP_ARCHIVE_REPORT: u32 = 0xFD;
pub const OP_BP_ARCHIVE_DISCARD: u32 = 0xFE;
pub const OP_BP_UI4_FONT_CANVAS: u32 = 0xFF;
pub const OP_BP_LUMEN_TEMPLATE_OPEN: u32 = 0x100;
pub const OP_BP_LUMEN_PROMPT_SUBMIT: u32 = 0x101;
pub const OP_BP_LUMEN_STATUS: u32 = 0x102;
pub const OP_BP_LUMEN_REPLY_READ: u32 = 0x103;
pub const OP_BP_LUMEN_CHECKPOINT_REQUEST: u32 = 0x104;
pub const OP_BP_LUMEN_CHECKPOINT_READ: u32 = 0x105;
pub const OP_BP_LUMEN_RESTORE_BEGIN: u32 = 0x106;
pub const OP_BP_LUMEN_RESTORE_WRITE: u32 = 0x107;
pub const OP_BP_LUMEN_RESTORE_COMMIT: u32 = 0x108;
pub const OP_BP_LUMEN_CLOSE: u32 = 0x109;
pub const OP_BP_LUMEN_PROMPT_SUBMIT_WITH_NO_ARGUMENT_TOOL_V1: u32 = 0x155;
pub const OP_BP_SPIRIT_EMOTION_PLAY: u32 = 0x10A;
pub const OP_BP_SPIRIT_CONTEXTUAL_PLAY_V1: u32 = 0x25D;
pub const OP_BP_SPIRIT_RESPONSE_PRESENT: u32 = 0x10B;
pub const OP_BP_SPIRIT_MOVE: u32 = 0x10C;
pub const OP_BP_UI4_WINDOW_STATE_V1: u32 = 0x20A;
pub const OP_BP_UI4_WINDOW_TITLE_V1: u32 = 0x20B;
pub const OP_BP_UI4_DISPLAY_OPEN_V1: u32 = 0x20C;
pub const OP_BP_UI4_DISPLAY_RETAIN_V1: u32 = 0x20D;
pub const OP_BP_UI4_DISPLAY_CLOSE_V1: u32 = 0x20E;
pub const OP_BP_UI4_DISPLAY_VALIDATE_WINDOW_V1: u32 = 0x20F;

pub const OP_BP_UI4_SCENE_KEYBOARD_EVENT_TAKE_V1: u32 = 0x209;
pub const OP_BP_UI4_SCENE_KEYBOARD_EVENT_TAKE: u32 = 0x111;
pub const OP_BP_UI4_SCENE_CURSOR_KEYBOARD_EVENT_TAKE_V1: u32 = 0x25E;
pub const OP_BP_SPIRIT_TEXT_PRESENT_SILENT: u32 = 0x112;
/// Start a host-owned JSON POST returning bytes.
///
/// `arg0` is the timeout in milliseconds. `arg1` packs the URL length in the
/// low 32 bits and bearer length in the high 32 bits. The request payload is
/// exactly `URL || bearer || JSON body`; the body is the non-empty remainder.
pub const OP_BP_FETCH_POST_JSON_BYTES_START: u32 = 0x113;
pub const OP_BP_DOBBY_UI4_WINDOWS: u32 = 0x114;
pub const OP_BP_DOBBY_UI4_FOCUS: u32 = 0x115;
pub const OP_BP_DOBBY_UI4_OBSERVE_PREPARE: u32 = 0x116;
pub const OP_BP_DOBBY_UI4_OBSERVE_METADATA: u32 = 0x117;
pub const OP_BP_DOBBY_UI4_OBSERVE_READ: u32 = 0x118;
pub const OP_BP_DOBBY_UI4_POINTER: u32 = 0x119;
pub const OP_BP_DOBBY_UI4_TYPE: u32 = 0x11A;
pub const OP_BP_DOBBY_UI4_KEY: u32 = 0x11B;
pub const OP_BP_UI4_SCENE_FRAME_OPEN_VISUAL: u32 = 0x11C;
pub const OP_BP_UI4_SCENE_SHADERTOY_UPLOAD_V1: u32 = 0x12F; // packed size/window, offset/id, package chunk
pub const OP_BP_UI4_NATIVE_COMPUTE_UPLOAD_V1: u32 = 0x236;
pub const OP_BP_UI4_NATIVE_COMPUTE_RENDER_V1: u32 = 0x237;
pub const OP_BP_UI4_NATIVE_COMPUTE_RENDER_V2: u32 = 0x240;
pub const OP_BP_UI4_NATIVE_COMPUTE_FIELDS_UPLOAD_V1: u32 = 0x241;
pub const OP_BP_UI4_NATIVE_COMPUTE_FIELDS_RENDER_V1: u32 = 0x242;
pub const OP_BP_UI4_NATIVE_COMPUTE_DISPATCH_V1: u32 = 0x238;
pub const OP_BP_MATRIX_COMPUTE_V1: u32 = 0x245;
pub const OP_BP_UI4_SCENE_SHADERTOY_RENDER: u32 = 0x11D;
pub const OP_BP_UI4_SCENE_VISUAL_FRAME_BEGIN: u32 = 0x11E;
// REGISTER: arg0 low32=window, high32=mode (0 fixed, 1 dynamic), arg1=serial
// (dynamic zero registers, nonzero replies). Payload retains the v1 row encoding.
pub const OP_BP_UI4_CONTEXT_MENU_REGISTER: u32 = 0x11F;
// EVENT_TAKE: arg0=window, arg1=0 for v1 outcomes or 1 for v2 prepare/outcomes.
pub const OP_BP_UI4_CONTEXT_MENU_EVENT_TAKE: u32 = 0x120;
pub const OP_BP_IMAGE_SOURCE_INFO: u32 = 0x121;
pub const OP_BP_IMAGE_SOURCE_READ: u32 = 0x122;
pub const OP_BP_LUMEN_TOOL_RESULT_SUBMIT: u32 = 0x151;
pub const OP_NET_TCP_WRITE: u32 = 0x10;
pub const OP_NET_TCP_READ: u32 = 0x11;
pub const OP_BP_NET_OPEN: u32 = 0x20;
pub const OP_BP_NET_SUBMIT: u32 = 0x21;
pub const OP_BP_NET_POLL: u32 = 0x22;
pub const OP_BP_FETCH_BYTES_START: u32 = 0x23;
// arg0=total timeout milliseconds, arg1=decoded body byte cap, payload=UTF-8 URL.
pub const OP_BP_FETCH_BYTES_START_WITH_OPTIONS_V1: u32 = 0x24d;
pub const OP_BP_HTTP_REQUEST_START_V1: u32 = 0x250;
pub const OP_BP_HTTP_REQUEST_HEAD_V1: u32 = 0x251;
pub const OP_BP_HTTP_REQUEST_READ_V1: u32 = 0x252;
pub const OP_BP_HTTP_REQUEST_DISCARD_V1: u32 = 0x253;
/// Upload one bounded request-body chunk; arg0=request id, arg1=chunk length,
/// payload=chunk bytes.
pub const OP_BP_HTTP_REQUEST_BODY_V1: u32 = 0x26e;
/// Query account-scoped live Hull browser MCP endpoints directly from the kernel.
/// arg0 = output buffer capacity; response = JSON bytes or signed error code.
pub const OP_BP_HULL_MCP_LIST_V1: u32 = 0x270;
/// Read-only standard-stream terminal classification; arg0 is 0, 1, or 2.
pub const OP_BP_STDIO_IS_TERMINAL_V1: u32 = 0x254;
pub const OP_BP_ASYNC_FS_OBJECT_START_V1: u32 = 0x255;
/// Native execution identity; arg0 0=self VM owner, 1=live native parent.
pub const OP_BP_PROCESS_IDENTITY_V1: u32 = 0x256;
pub const OP_BP_FETCH_BYTES_RESULT_LEN: u32 = 0x24;
pub const OP_BP_FETCH_BYTES_READ: u32 = 0x25;
pub const OP_BP_FETCH_BYTES_FINAL_URL_V1: u32 = 0x246;
pub const OP_BP_FETCH_BYTES_DISCARD: u32 = 0x26;
pub const OP_BP_FETCH_FILE_START: u32 = 0x27;
pub const OP_BP_FETCH_FILE_RESULT: u32 = 0x28;
pub const OP_BP_FETCH_FILE_DISCARD: u32 = 0x29;
pub const OP_BP_ENV_ARGS_COUNT: u32 = 0x2A;
pub const OP_BP_ENV_ARG: u32 = 0x2B;
pub const OP_BP_ENV_VAR: u32 = 0x2C;
pub const OP_BP_FS_READ_FILE: u32 = 0x2D;
pub const OP_BP_FS_WRITE_BEGIN: u32 = 0x2E;
pub const OP_BP_FS_WRITE_CHUNK: u32 = 0x2F;
pub const OP_BP_FS_WRITE_FINISH: u32 = 0x30;
pub const OP_BP_FS_WRITE_ABORT: u32 = 0x31;
pub const OP_BP_FS_EXISTS: u32 = 0x33;
pub const OP_BP_FS_REMOVE: u32 = 0x34;
pub const OP_BP_FS_STAT: u32 = 0x60;
pub const OP_BP_THREAD_CURRENT_ID: u32 = 0x61;
pub const OP_BP_TOKIO_BLOCKING_SPAWN: u32 = 0x62;
pub const OP_BP_LEGACY_FRAME_CREATE: u32 = 0x63;
pub const OP_BP_LEGACY_FRAME_OP: u32 = 0x64;
pub const OP_BP_GFX_TEXTURE_UPLOAD_BEGIN: u32 = 0x65;
pub const OP_BP_GFX_TEXTURE_UPLOAD_CHUNK: u32 = 0x66;
pub const OP_BP_GFX_TEXTURE_UPLOAD_FINISH: u32 = 0x67;
pub const OP_BP_GFX_TEXTURE_DIMENSIONS: u32 = 0x70;
pub const OP_BP_GFX_QUEUE_RENDER_RGB: u32 = 0x71;
pub const OP_BP_GFX_QUEUE_RENDER_TEX: u32 = 0x72;
pub const OP_BP_GFX_QUEUE_RENDER_MANDELBROT: u32 = 0x73;
pub const OP_BP_GFX_QUEUE_RENDER_BEGIN: u32 = 0x74;
pub const OP_BP_GFX_QUEUE_RENDER_CHUNK: u32 = 0x75;
pub const OP_BP_GFX_QUEUE_RENDER_FINISH: u32 = 0x76;
pub const OP_BP_GFX_TEXTURE_STATUS: u32 = 0x77;
pub const OP_BP_GFX_FRAME_BEGIN: u32 = 0x78;
pub const OP_BP_GFX_FRAME_SET_TARGET: u32 = 0x79;
pub const OP_BP_GFX_FRAME_STATE: u32 = 0x7A;
pub const OP_BP_GFX_FRAME_DRAW_BEGIN: u32 = 0x7B;
pub const OP_BP_GFX_FRAME_DRAW_CHUNK: u32 = 0x7C;
pub const OP_BP_GFX_FRAME_DRAW_FINISH: u32 = 0x7D;
pub const OP_BP_GFX_FRAME_END: u32 = 0x7E;
pub const OP_BP_LEGACY_FRAME_CURSOR_EVENTS: u32 = 0x7F;
pub const OP_BP_INPUT_CURSOR_POS: u32 = 0x68;
pub const OP_BP_INPUT_CURSOR_BUTTONS: u32 = 0x69;
pub const OP_BP_INPUT_CURSOR_EVENTS: u32 = 0x6A;
pub const OP_BP_DNS_RESOLVE_IPV4: u32 = 0x6B;
pub const OP_BP_SHELL_ATTACHED_WRITE: u32 = 0x6C;
pub const OP_BP_SHELL_ATTACHED_READ_BYTE: u32 = 0x6D;
pub const OP_BP_ENV_ALL: u32 = 0x6E;
pub const OP_BP_FS_LIST_TREE: u32 = 0x6F;
pub const OP_BP_SHELL_ATTACHED_READABLE_LEN: u32 = 0x70;
pub const OP_BP_FS_LIST_DIR: u32 = 0x81;
pub const OP_BP_SHELL_RAW_WRITE: u32 = 0x99;
pub const OP_BP_SHELL_KONSOLE_SIZE: u32 = 0x9F;
pub const OP_BP_EXIT_REASON: u32 = 0xA0;
pub const OP_BP_SHELL_KONSOLE_BEGIN_FRAME: u32 = 0xA1;
pub const OP_BP_SHUTDOWN: u32 = 0xA2;
pub const OP_BP_RETURN_TO_CLI: u32 = 0xA3;
// 0x9A..=0x9E, 0x152..=0x154 and 0x156 are retired audio opcodes; do not reuse.
pub const OP_BP_SOCKET_TCP_OPEN: u32 = 0x35;
pub const OP_BP_SOCKET_TCP_CLOSE: u32 = 0x36;
pub const OP_BP_SOCKET_TCP_SET_NONBLOCKING: u32 = 0x37;
pub const OP_BP_SOCKET_TCP_BIND_V4: u32 = 0x38;
pub const OP_BP_SOCKET_TCP_BIND_V6: u32 = 0x39;
pub const OP_BP_SOCKET_TCP_CONNECT_V4: u32 = 0x3A;
pub const OP_BP_SOCKET_TCP_CONNECT_V6: u32 = 0x3B;
pub const OP_BP_SOCKET_TCP_POLL_CONNECT: u32 = 0x3C;
pub const OP_BP_SOCKET_TCP_SEND: u32 = 0x3D;
pub const OP_BP_SOCKET_TCP_RECV: u32 = 0x3E;
pub const OP_BP_SOCKET_TCP_SHUTDOWN: u32 = 0x3F;
pub const OP_BP_SOCKET_TCP_TAKE_ERROR: u32 = 0x40;
pub const OP_BP_SOCKET_TCP_PEER_V4: u32 = 0x41;
pub const OP_BP_SOCKET_TCP_PEER_V6: u32 = 0x42;
pub const OP_BP_MIO_TCP_LISTENER_BIND: u32 = 0x50;
pub const OP_BP_MIO_TCP_STREAM_CONNECT: u32 = 0x51;
pub const OP_BP_MIO_UDP_SOCKET_BIND: u32 = 0x52;
pub const OP_BP_MIO_SOCKET_CLOSE: u32 = 0x53;
pub const OP_BP_MIO_SOCKET_LOCAL_ADDR: u32 = 0x54;
pub const OP_BP_MIO_SOCKET_PEER_ADDR: u32 = 0x55;
pub const OP_BP_MIO_SOCKET_TAKE_ERROR: u32 = 0x56;
/// High bit of the TCP read capacity requests a non-consuming receive.
pub const MIO_TCP_READ_PEEK: u64 = 1 << 63;
pub const OP_BP_MIO_TCP_STREAM_READ: u32 = 0x57;
pub const OP_BP_MIO_TCP_STREAM_WRITE: u32 = 0x58;
pub const OP_BP_MIO_UDP_SOCKET_CONNECT: u32 = 0x59;
pub const OP_BP_MIO_UDP_SOCKET_SEND_TO: u32 = 0x5A;
pub const OP_BP_MIO_UDP_SOCKET_RECV_FROM: u32 = 0x5B;
/// arg1 high bit requests a nondestructive read; remaining bits are capacity.
pub const MIO_UDP_READ_PEEK: u64 = 1 << 63;
pub const OP_BP_MIO_TCP_LISTENER_ACCEPT: u32 = 0x5C;
pub const OP_BP_MIO_SOCKET_SHUTDOWN: u32 = 0x5D;
/// arg0 socket; arg1 option:u32/value:i32; -1 reads, otherwise applies.
pub const OP_BP_MIO_SOCKET_OPTION: u32 = 0x247;
pub const OP_BP_MIO_TCP_SOCKET_CREATE: u32 = 0x248;
pub const OP_BP_MIO_TCP_SOCKET_BIND: u32 = 0x249;
pub const OP_BP_MIO_TCP_SOCKET_CONNECT: u32 = 0x24a;
pub const OP_BP_MIO_TCP_SOCKET_LISTEN: u32 = 0x24b;
pub const OP_BP_TIMEZONE_OFFSET_SECONDS: u32 = 0x24c;

/// One complete PCM clip: arg0 guest heap pointer, arg1 byte length.
pub const OP_BP_HTTP_AUDIO_CLIP_SUBMIT_V1: u32 = 0x259;
/// Progressive PCM and speech metadata. Arg0 selects the action.
pub const OP_BP_HTTP_AUDIO_STREAM_V1: u32 = 0x25b;
pub const OP_BP_LILYVFX_BACKGROUND_V1: u32 = 0x25c;

pub const STATUS_OK: u32 = 0;
pub const STATUS_BAD_ARG: u32 = 2;
pub const COMM_PAGE_BYTES: usize = 160 * 1024;
pub const PAYLOAD_CAP: usize = COMM_PAGE_BYTES - 56;

/// Guest virtual address of the shared comm page.
const COMM_PAGE_VA: u64 = 0x0000_0000_2040_0000;

#[repr(C)]
struct CommPage {
    request_op: u32,
    request_seq: u32,
    request_arg0: u64,
    request_arg1: u64,
    request_len: u32,
    request_pad: u32,
    response_seq: u32,
    response_status: u32,
    response_data: u64,
    response_len: u32,
    response_pad: u32,
    payload: [u8; PAYLOAD_CAP],
}

const GUEST_RAND_BUF_BYTES: usize = 4096;

#[repr(C)]
struct GuestRandState {
    pos: usize,
    len: usize,
    buf: [u8; GUEST_RAND_BUF_BYTES],
}

#[repr(C)]
struct HullVmcallBss {
    seq: AtomicU32,
    rand_lock: AtomicU32,
    rand_state: UnsafeCell<GuestRandState>,
}

// SAFETY: `rand_state` is only accessed while holding `rand_lock`.
unsafe impl Sync for HullVmcallBss {}

static HULL_VMCALL_BSS: HullVmcallBss = HullVmcallBss {
    seq: AtomicU32::new(1),
    rand_lock: AtomicU32::new(0),
    rand_state: UnsafeCell::new(GuestRandState {
        pos: 0,
        len: 0,
        buf: [0; GUEST_RAND_BUF_BYTES],
    }),
};

struct RandBufGuard;

impl RandBufGuard {
    #[inline]
    fn acquire() -> Self {
        while HULL_VMCALL_BSS
            .rand_lock
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}

impl Drop for RandBufGuard {
    #[inline]
    fn drop(&mut self) {
        HULL_VMCALL_BSS.rand_lock.store(0, Ordering::Release);
    }
}

#[inline(always)]
fn page() -> *mut CommPage {
    COMM_PAGE_VA as *mut CommPage
}

/// Serializes access to the single communication page shared by every Hull
/// vthread in a VM. `request_pad` is transport-private and starts at zero when
/// the host prepares the page.
struct CommPageGuard {
    lock: *const AtomicU32,
}

impl CommPageGuard {
    #[inline]
    fn acquire(page: *mut CommPage) -> Self {
        // SAFETY: `COMM_PAGE_VA` is mapped for the lifetime of the Hull guest,
        // and `request_pad` is a natural 4-byte-aligned `u32` reserved solely
        // as an atomic lock word across all vthreads in the VM.
        let lock = unsafe {
            AtomicU32::from_ptr(core::ptr::addr_of_mut!((*page).request_pad)) as *const AtomicU32
        };
        // SAFETY: `lock` points to the permanently mapped `request_pad` word.
        while unsafe { &*lock }
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self { lock }
    }
}

impl Drop for CommPageGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self.lock` was created from the permanently mapped `CommPage::request_pad`.
        unsafe { &*self.lock }.store(0, Ordering::Release);
    }
}

pub fn hull_bss_anchor() -> u64 {
    core::ptr::addr_of!(HULL_VMCALL_BSS) as u64
}

pub fn hull_bss_anchor_range() -> (u64, u64) {
    let start = hull_bss_anchor();
    let end = start.saturating_add(core::mem::size_of::<HullVmcallBss>() as u64);
    (start, end)
}

/// Issue a vmcall and return (response_status, response_data).
/// Synchronous: host writes response before vmresume, so data is ready
/// on return.
pub fn call(op: u32, arg0: u64, arg1: u64) -> (u32, u64) {
    let p = page();
    let guard = CommPageGuard::acquire(p);
    let seq = HULL_VMCALL_BSS.seq.fetch_add(1, Ordering::Relaxed);
    // SAFETY: `guard` holds exclusive guest access to the mapped `CommPage` at `p`,
    // and `vmcall` synchronously transfers control to the TRUEOS hypervisor.
    unsafe {
        core::ptr::write_volatile(&mut (*p).request_arg0, arg0);
        core::ptr::write_volatile(&mut (*p).request_arg1, arg1);
        core::ptr::write_volatile(&mut (*p).request_len, 0);
        core::ptr::write_volatile(&mut (*p).request_seq, seq);
        // op written last — host treats this as the trigger
        core::ptr::write_volatile(&mut (*p).request_op, op);
        core::arch::asm!("vmcall", options(nostack, preserves_flags));
        // Yield/sleep requests are complete once the host has captured them.
        // The host releases the page before parking this vthread, and these
        // calls intentionally have no response value to preserve.
        if matches!(op, OP_YIELD | OP_SLEEP_MS) {
            core::mem::forget(guard);
            return (STATUS_OK, 0);
        }
        // vmcall is synchronous; response is ready on return
        let status = core::ptr::read_volatile(&(*p).response_status);
        let data = core::ptr::read_volatile(&(*p).response_data);
        (status, data)
    }
}

pub fn call_with_payload(op: u32, arg0: u64, arg1: u64, req: &[u8], out: &mut [u8]) -> (u32, u64) {
    let (status, data, _) = call_with_payload_reported_len(op, arg0, arg1, req, out);
    (status, data)
}

/// Like `call_with_payload`, also returning the host's reported payload length.
/// The length is reported before clamping to the output buffer or page capacity,
/// so fixed-record callers can reject truncated and oversized responses.
/// This reuses the response header read already required by the transport.
#[inline(always)]
pub fn call_with_payload_reported_len(
    op: u32,
    arg0: u64,
    arg1: u64,
    req: &[u8],
    out: &mut [u8],
) -> (u32, u64, usize) {
    let p = page();
    let _guard = CommPageGuard::acquire(p);
    let seq = HULL_VMCALL_BSS.seq.fetch_add(1, Ordering::Relaxed);
    // SAFETY: `_guard` holds exclusive guest access to the mapped `CommPage` at `p`,
    // payload slices are clamped to `PAYLOAD_CAP` and `out.len()`, and `vmcall`
    // synchronously traps to the TRUEOS hypervisor.
    unsafe {
        let req_n = core::cmp::min(req.len(), PAYLOAD_CAP);
        if req_n != 0 {
            (&mut (&mut (*p).payload)[..req_n]).copy_from_slice(&req[..req_n]);
        }

        core::ptr::write_volatile(&mut (*p).request_arg0, arg0);
        core::ptr::write_volatile(&mut (*p).request_arg1, arg1);
        core::ptr::write_volatile(&mut (*p).request_len, req_n as u32);
        core::ptr::write_volatile(&mut (*p).request_seq, seq);
        core::ptr::write_volatile(&mut (*p).request_op, op);
        core::arch::asm!("vmcall", options(nostack, preserves_flags));

        let status = core::ptr::read_volatile(&(*p).response_status);
        let data = core::ptr::read_volatile(&(*p).response_data);
        let reported_len = core::ptr::read_volatile(&(*p).response_len) as usize;
        let resp_n = core::cmp::min(
            reported_len,
            core::cmp::min(out.len(), PAYLOAD_CAP),
        );
        if resp_n != 0 {
            out[..resp_n].copy_from_slice(&(&(*p).payload)[..resp_n]);
        }
        if op == OP_BP_CLIPBOARD_COMMAND_V1 || (op == OP_BP_HTTP_AUDIO_STREAM_V1 && matches!(arg0, 7 | 9)) {
            // Clipboard and speech text must not linger in the VM-call page.
            for index in 0..req_n.max(resp_n) {
                core::ptr::write_volatile((*p).payload.as_mut_ptr().add(index), 0);
            }
        }
        (status, data, reported_len)
    }
}

#[inline]
fn wipe_bytes_volatile(bytes: &mut [u8]) {
    let ptr = bytes.as_mut_ptr();
    for i in 0..bytes.len() {
        // SAFETY: `i < bytes.len()`, so `ptr.add(i)` is a valid writable byte inside `bytes`.
        unsafe { core::ptr::write_volatile(ptr.add(i), 0) };
    }
}

/// Fill `out` with CSPRNG bytes inside a Hull guest.
///
/// Requests `<= 4 KiB` draw from a private per-VM consume-and-wipe buffer so
/// bursts of small nonce/key reads avoid repeated `OP_RAND_BYTES` VMEXITs.
/// Larger requests stream directly from the host in `PAYLOAD_CAP` chunks.
pub fn fill_random_bytes(out: &mut [u8]) -> bool {
    if out.is_empty() {
        return true;
    }
    if out.len() > GUEST_RAND_BUF_BYTES {
        for chunk in out.chunks_mut(PAYLOAD_CAP) {
            let want = chunk.len();
            let (status, got, reported) =
                call_with_payload_reported_len(OP_RAND_BYTES, want as u64, 0, &[], chunk);
            if status != STATUS_OK || got != want as u64 || reported != want {
                wipe_bytes_volatile(out);
                return false;
            }
        }
        return true;
    }

    let _guard = RandBufGuard::acquire();
    // SAFETY: `rand_lock` exclusively serializes access to `rand_state`.
    let state = unsafe { &mut *HULL_VMCALL_BSS.rand_state.get() };
    let mut offset = 0usize;
    while offset < out.len() {
        if state.pos == state.len {
            let (status, got, reported) = call_with_payload_reported_len(
                OP_RAND_BYTES,
                GUEST_RAND_BUF_BYTES as u64,
                0,
                &[],
                &mut state.buf,
            );
            if status != STATUS_OK
                || got != GUEST_RAND_BUF_BYTES as u64
                || reported != GUEST_RAND_BUF_BYTES
            {
                wipe_bytes_volatile(&mut state.buf);
                state.pos = 0;
                state.len = 0;
                wipe_bytes_volatile(out);
                return false;
            }
            state.pos = 0;
            state.len = GUEST_RAND_BUF_BYTES;
        }
        let take = core::cmp::min(out.len() - offset, state.len - state.pos);
        out[offset..offset + take].copy_from_slice(&state.buf[state.pos..state.pos + take]);
        wipe_bytes_volatile(&mut state.buf[state.pos..state.pos + take]);
        state.pos += take;
        offset += take;
    }
    true
}

pub fn ping() -> bool {
    let (s, d) = call(OP_PING, 0, 0);
    s == STATUS_OK && d == 0xCAFE_BABE
}

pub fn unix_time() -> u64 {
    let (_s, d) = call(OP_UNIX_TIME, 0, 0);
    d
}

pub fn monotonic_nanos() -> u64 {
    let (_s, d) = call(OP_MONOTONIC_NANOS, 0, 0);
    d
}

pub fn yield_now() {
    let _ = call(OP_YIELD, 0, 0);
}

pub fn sleep_ms(ms: u64) {
    let _ = call(OP_SLEEP_MS, ms, 0);
}

pub fn cpu_count() -> Option<usize> {
    let (status, count) = call(OP_BP_CPU_COUNT, 0, 0);
    if status == STATUS_OK {
        Some(count.max(1) as usize)
    } else {
        None
    }
}

pub fn net_tcp_write(bytes: &[u8]) -> usize {
    let mut total = 0usize;
    let mut out = [0u8; 1];
    while total < bytes.len() {
        let end = core::cmp::min(total + PAYLOAD_CAP, bytes.len());
        let (s, d) = call_with_payload(OP_NET_TCP_WRITE, 0, 0, &bytes[total..end], &mut out);
        if s != STATUS_OK {
            break;
        }
        let wrote = d as usize;
        if wrote == 0 {
            break;
        }
        total += wrote;
    }
    total
}

pub fn net_tcp_read(out: &mut [u8]) -> usize {
    if out.is_empty() {
        return 0;
    }
    let want = core::cmp::min(out.len(), PAYLOAD_CAP);
    let (s, d) = call_with_payload(OP_NET_TCP_READ, want as u64, 0, &[], &mut out[..want]);
    if s == STATUS_BAD_ARG {
        return 0;
    }
    if s != STATUS_OK {
        return 0;
    }
    let got = core::cmp::min(d as usize, want);
    got
}

/// Signal host to snapshot and stop executing the guest.
/// This is the final call; the guest halts after this.
#[inline(never)]
pub fn preserve() {
    let p = page();
    let _guard = CommPageGuard::acquire(p);
    // SAFETY: `_guard` holds exclusive access to the mapped `CommPage` at `p`,
    // and `OP_PRESERVE` triggers a terminal synchronous VMCALL exit.
    unsafe {
        core::ptr::write_volatile(&mut (*p).request_len, 0);
        core::ptr::write_volatile(&mut (*p).request_seq, 0xFFFF_FFFF);
        core::ptr::write_volatile(&mut (*p).request_op, OP_PRESERVE);
        core::arch::asm!("vmcall", options(nostack, preserves_flags));
    }
}

/// Stop a completed Blueprint hull without creating a preserve snapshot.
///
/// The host consumes this VMCALL without resuming the guest. The fallback loop
/// is therefore only reachable if a host implementation incorrectly resumes a
/// terminal shutdown request.
#[inline(never)]
pub fn shutdown(reason: &[u8]) -> ! {
    let _ = call_with_payload(OP_BP_SHUTDOWN, 0, 0, reason, &mut []);
    loop {
        core::hint::spin_loop();
    }
}

pub const OP_BP_VGPU_OFFSCREEN_INDEXED_BATCH_V1: u32 = 0x190;
/// Versioned, owner-bound agent presentation snapshot for resident Spirit.
pub const OP_BP_SPIRIT_AGENTS_PUBLISH_V1: u32 = 0x191;
pub const OP_BP_VGPU_OFFSCREEN_INDEXED_DRAW_V1: u32 = 0x192;

/// Versioned node metadata: kind,u64 size,u64 persistent id,u32 root identity.
pub const OP_BP_ASYNC_FS_METADATA_START_V1: u32 = 0x231;

/// Metadata v2 additionally reports the committed record revision.
pub const OP_BP_ASYNC_FS_METADATA_START_V2: u32 = 0x232;
pub const OP_BP_VGPU_SCALAR_F32_V1: u32 = 0x234;
pub const OP_BP_VGPU_FLUX_FLASH_ATTN_F32_V1: u32 = 0x265;
pub const OP_BP_VGPU_FLUX_Q8_MATMUL_DP4A_V1: u32 = 0x266;
pub const OP_BP_VGPU_FLUX_CONV3X3_F16_V1: u32 = 0x267;
pub const OP_BP_VGPU_FLUX_BATCH_SUBMIT_V1: u32 = 0x268;
pub const OP_BP_VGPU_FLUX_BATCH_POLL_V1: u32 = 0x269;
pub const OP_VMEM_RESERVE: u32 = 0x26a;
pub const OP_VMEM_COMMIT: u32 = 0x26b;
pub const OP_VMEM_DECOMMIT: u32 = 0x26c;
pub const OP_VMEM_RELEASE: u32 = 0x26d;
