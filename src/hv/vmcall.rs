//! VMX hypercall protocol — host side.
//!
//! Three roles in one compact module (to be split when the op table grows):
//!   vmx-comm  : shared CommPage layout + op/status codes
//!   vmx-trans : read request / write response helpers
//!   vmx-exec  : dispatch table executed by the host vmexit loop
//!
//! Guest writes request fields then issues `vmcall`.
//! Host reads, executes, writes response, then vmresumes.
//! The vmcall is synchronous from the guest's point of view.

use crate::r::io::abi_wire::WireRecord;
use crate::hv::memory::kernel_va_to_pa;
use crate::hv::{hvlogf, hvwarnf};
use core::sync::atomic::{AtomicU32, Ordering};
use log_os_core::LogLevel;

fn vm_has_trueosfs_scope(vm_id: u8) -> bool {
    crate::hv::blueprint_process_env_var(vm_id, "TRUEOS_FS_SCOPE").as_deref() == Some("trueosfs")
}

fn vm_mount_selector_allowed(vm_id: u8, path: &str) -> bool {
    !path.starts_with("trueosfs:disc") || vm_has_trueosfs_scope(vm_id)
}

// ── op codes (u32, written by guest before vmcall) ──────────────────────────
pub const OP_PRESERVE: u32 = 0x01; // snapshot + stop
pub const OP_PING: u32 = 0x02; // response_data = 0xCAFE_BABE
pub const OP_UNIX_TIME: u32 = 0x03; // response_data = unix seconds
pub const OP_YIELD: u32 = 0x04; // cooperative host yield point
pub const OP_SLEEP_MS: u32 = 0x05; // cooperative host sleep before resume
pub const OP_RAND_BYTES: u32 = 0x06; // arg0 requested bytes, response payload is random bytes
pub const OP_BP_CPU_COUNT: u32 = 0x07; // response is app-visible CPU/service lane count
pub const OP_MONOTONIC_NANOS: u32 = 0x08; // response_data = host monotonic nanos
pub const OP_LIFECYCLE_PAUSE: u32 = 0x09; // legacy request; begins PreparePause only
pub const OP_BP_REL_IMAGE_EXEC_ENABLE: u32 = 0x0A; // trusted loader: arg0 GVA,arg1 bytes
pub const OP_BP_REL_IMAGE_EXEC_DISABLE: u32 = 0x0B; // trusted loader: exact active range
pub const OP_BP_LIFECYCLE_POLL: u32 = 0x0C; // response operation + deadline/reason when PreparePause is pending
pub const OP_BP_LIFECYCLE_READY: u32 = 0x0D; // arg0 operation,arg1 checkpoint version -> pause/snapshot at exact boundary
pub const OP_BP_LIFECYCLE_IDENTITY: u32 = 0x0E; // response generation/flags + instance/lineage UUID bytes
pub const OP_LIFECYCLE_SNAPSHOT: u32 = 0x0F; // request PreparePause with warm snapshot disposition
pub const OP_BP_LIFECYCLE_CHECKPOINT_RESTORE: u32 = 0x160; // consume fresh-launch app checkpoint
pub const OP_BP_RAPL_SNAPSHOT_READ: u32 = 0x91; // arg0 offset, arg1 cap -> latest RAPL snapshot text
pub const OP_BP_RAPL_HISTORY_READ: u32 = 0x92; // arg0 offset, arg1 cap -> capped RAPL history text
pub const OP_BP_PCI_SNAPSHOT_READ: u32 = 0x93; // arg0 offset, arg1 cap -> latest PCI snapshot text
pub const OP_BP_THERMAL_SNAPSHOT_READ: u32 = 0x94; // arg0 offset, arg1 cap -> latest thermal snapshot text
pub const OP_BP_VGPU_VVIDEO_CREATE: u32 = 0x95; // arg0 device,arg1 guest VA,payload bytes+usage -> buffer
pub const OP_BP_VGPU_VVIDEO_FLUSH: u32 = 0x96; // arg0 device,arg1 buffer,payload offset+bytes -> rc
pub const OP_BP_VGPU_VVIDEO_INVALIDATE: u32 = 0x97; // arg0 device,arg1 buffer,payload offset+bytes -> rc
pub const OP_BP_VGPU_DEVICE_DIAGNOSTICS: u32 = 0x90; // arg0 device -> counters + mapping proof
pub const OP_BP_SYSTEM_SERVICES_SNAPSHOT_READ: u32 = 0xA4; // arg0 offset, arg1 cap -> task registry snapshot
pub const OP_BP_BIOS_SCHEMA_SNAPSHOT_READ: u32 = 0x178; // arg0 offset, arg1 cap -> cached read-only BIOS schema JSON
pub const OP_BP_VGPU_OPEN: u32 = 0xA5; // arg0 requested caps -> opaque device/rc
pub const OP_BP_VGPU_CLOSE: u32 = 0xA6; // arg0 device -> rc
pub const OP_BP_VGPU_DEVICE_INFO: u32 = 0xA7; // arg0 device -> DeviceInfo payload
pub const OP_BP_VGPU_BUFFER_CREATE: u32 = 0xA8; // arg0 device,arg1 bytes,payload usage -> buffer/rc
pub const OP_BP_VGPU_BUFFER_DESTROY: u32 = 0xA9; // arg0 device,arg1 buffer -> rc
pub const OP_BP_VGPU_BUFFER_INFO: u32 = 0xAA; // arg0 device,arg1 buffer -> BufferInfo payload
pub const OP_BP_VGPU_QUEUE_CREATE: u32 = 0xAB; // arg0 device,arg1 class -> queue/rc
pub const OP_BP_VGPU_QUEUE_DESTROY: u32 = 0xAC; // arg0 device,arg1 queue -> rc
pub const OP_BP_VGPU_SUBMIT_CONTROL_NOP: u32 = 0xAD; // arg0 device,arg1 queue -> TimelinePoint
pub const OP_BP_VGPU_TIMELINE: u32 = 0xAE; // arg0 device,arg1 queue -> TimelineStatus
pub const OP_BP_VGPU_WAIT: u32 = 0xAF; // arg0 device,arg1 queue,payload value -> rc
pub const OP_BP_VGPU_SCALAR_F32_V1: u32 = 0x234;
pub const OP_BP_VGPU_FLUX_FLASH_ATTN_F32_V1: u32 = trueos_vm::vmcall::OP_BP_VGPU_FLUX_FLASH_ATTN_F32_V1;
pub const OP_BP_VGPU_FLUX_Q8_MATMUL_DP4A_V1: u32 = trueos_vm::vmcall::OP_BP_VGPU_FLUX_Q8_MATMUL_DP4A_V1;
pub const OP_BP_VGPU_FLUX_CONV3X3_F16_V1: u32 = trueos_vm::vmcall::OP_BP_VGPU_FLUX_CONV3X3_F16_V1;
pub const OP_BP_VGPU_FLUX_BATCH_SUBMIT_V1: u32 = trueos_vm::vmcall::OP_BP_VGPU_FLUX_BATCH_SUBMIT_V1;
pub const OP_BP_VGPU_FLUX_BATCH_POLL_V1: u32 = trueos_vm::vmcall::OP_BP_VGPU_FLUX_BATCH_POLL_V1;
pub const OP_BP_VGPU_BUFFER_WRITE: u32 = 0xB0; // arg0 device,arg1 buffer,payload offset+bytes
pub const OP_BP_VGPU_BUFFER_READ: u32 = 0xB1; // arg0 device,arg1 buffer,payload offset+len
pub const OP_BP_VGPU_UI4_SURFACE_ACQUIRE: u32 = 0x124; // arg0 device,arg1 window -> SurfaceInfo
pub const OP_BP_VGPU_UI4_SURFACE_DISCARD: u32 = 0x125; // arg0 device,arg1 surface -> rc
pub const OP_BP_VGPU_UI4_SURFACE_CLEAR_SUBMIT: u32 = 0x126; // arg0 device,arg1 queue,payload surface+rgba -> TimelinePoint
pub const OP_BP_VGPU_SHADER_MODULE_CREATE: u32 = 0x127; // arg0 device,arg1 package digest -> shader
pub const OP_BP_VGPU_SHADER_MODULE_DESTROY: u32 = 0x128; // arg0 device,arg1 shader -> rc
pub const OP_BP_VGPU_RENDER_PIPELINE_CREATE: u32 = 0x129; // arg0 device,arg1 shader,payload stride+position -> pipeline
pub const OP_BP_VGPU_RENDER_PIPELINE_DESTROY: u32 = 0x12A; // arg0 device,arg1 pipeline -> rc
pub const OP_BP_VGPU_EMOMODEL_SKIN_CREATE_V1: u32 = 0x260;
pub const OP_BP_VGPU_EMOMODEL_SKIN_SUBMIT_V1: u32 = 0x261;
pub const OP_BP_VGPU_EMOMODEL_SKIN_DESTROY_V1: u32 = 0x262;
pub const OP_BP_VGPU_EMOMODEL_LIVE_SKIN_CREATE_V1: u32 = 0x263;
pub const OP_BP_VGPU_EMOMODEL_LIVE_SKIN_SUBMIT_V1: u32 = 0x264;
pub const OP_BP_VGPU_UI4_INDEXED_SUBMIT: u32 = 0x12B; // arg0 device,arg1 queue,payload IndexedDraw -> TimelinePoint
pub const OP_BP_ASYNC_FS_RECORD_KEY_START: u32 = 0x12C; // payload resolved file path -> operation id/rc
// arg0 window,arg1 x/y,payload w/h -> rc. The active BlueprintScene producer
// is identified by its release proof, not by a UI toolkit or render engine.
pub const OP_BP_UI4_SCENE_COMPUTE_FRAME_PUBLISH: u32 = 0x12D;
pub const OP_BP_UI4_SOLARA_FRAME_OPEN: u32 = 0xB3; // arg0 x/y,arg1 width/height -> window
pub const OP_BP_UI4_SOLARA_FRAME_BEGIN: u32 = 0xB4; // arg0 window,arg1 clear RGBA -> rc
pub const OP_BP_UI4_SOLARA_FRAME_PUBLISH: u32 = 0xB6; // arg0 mode:window,arg1 x/y,payload w/h -> rc [+ mode1 serial]
pub const OP_BP_UI4_SOLARA_FRAME_CLOSE: u32 = 0xB7; // arg0 window,arg1 close flags -> rc
 // arg0 generation,arg1 instance:scale,payload fixed page -> rc
 // arg0 instance, detach calling VM's producer -> rc
 // arg0 instance,payload CSS-like text color programs -> rc
pub const OP_BP_PRINTER_SNAPSHOT_READ: u32 = 0xBC; // arg0 offset, arg1 cap -> IPP printer registry
pub const OP_BP_PRINT2D_SUBMIT: u32 = 0xBD; // arg0 document kind,arg1 subject,payload compact document -> job/rc
pub const OP_BP_PRINT2D_STATUS: u32 = 0xBE; // arg0 job id -> PrintJobState/rc
 // arg0 instance, focused Print Screen request token
pub const OP_BP_UI4_SCENE_SKYBOX_UPLOAD_BEGIN: u32 = 0xC0; // arg0 window,arg1 width/height -> rc
pub const OP_BP_UI4_SCENE_SKYBOX_UPLOAD_CHUNK: u32 = 0xC1; // arg0 window,arg1 byte offset,payload RGB565 -> rc
pub const OP_BP_UI4_SCENE_SKYBOX_UPLOAD_FINISH: u32 = 0xC2; // arg0 window -> rc
pub const OP_BP_UI4_SCENE_SKYBOX_RENDER: u32 = 0xC3; // arg0 window,payload render params -> rc
pub const OP_BP_UI4_SCENE_SKYBOX_REGISTER_KERNEL: u32 = 0xC4; // arg0 window/package_len,arg1 offset,payload -> rc
pub const OP_BP_UI4_SCENE_WRITE_OPAQUE_RGBA8: u32 = 0xC8; // arg0 window,arg1 byte offset,payload RGBA8 -> rc
pub const OP_BP_UI4_SCENE_ENABLE_COLLAPSE_V1: u32 = 0x233;
pub const OP_BP_UI4_SCENE_FRAME_PRIMARY_ACTIVATION: u32 = 0x206;
pub const OP_BP_UI4_SCENE_FRAME_GET_POSITION: u32 = 0x205;
pub const OP_BP_UI4_SCENE_FRAME_SET_POSITION: u32 = 0xC5; // arg0 window,arg1 x/y -> rc
pub const OP_BP_UI4_SCENE_FRAME_RESIZE: u32 = 0xC6; // arg0 window,arg1 width/height -> rc
pub const OP_BP_UI4_SCENE_FRAME_OPEN_LAYERED_V1: u32 = 0x180;
pub const OP_BP_UI4_SCENE_FRAME_LAYER_V1: u32 = 0x181;
pub const OP_BP_UI4_WINIT_FRAME_OPEN_V1: u32 = 0x184;
pub const OP_BP_UI4_WINIT_FRAME_OPEN_SCALED_V1: u32 = 0x188;
pub const OP_BP_UI4_SCENE_SPRITE_FRAME_BEGIN_REGION_V1: u32 = 0x185;
pub const OP_BP_UI4_SCENE_FRAME_OPEN_STREAMING: u32 = 0xC7; // arg0 x/y,arg1 width/height -> window
pub const OP_BP_SHELL_ATTACHED_READ: u32 = 0xCB; // arg0 cap -> attached-shell input payload
pub const OP_BP_INPUT_KEYBOARD_OUTPUT_POP: u32 = 0xCC; // response payload is one keyboard event
pub const OP_BP_INPUT_KEYBOARD_OUTPUT_SINCE: u32 = 0xCD; // arg0 read seq,arg1 cap -> payload events
pub const OP_BP_INPUT_MIDI_READ_V1: u32 = 0x200; // arg0 read seq,arg1 cap -> MIDI edge payload
pub const OP_BP_INPUT_HUT_SNAPSHOT_V1: u32 = 0x257; // arg0 keyboard(1)/combo(2)/mouse(3)/tablet(4),arg1 cap(0=count) -> bounded records
pub const OP_BP_INPUT_COMBO_CONTROL_V1: u32 = 0x258; // arg0 operation(0..6),arg1 combo,payload request -> signed rc + bounded combo record
pub const OP_BP_MIO_SOCKET_POLL_READY: u32 = 0x201; // arg0 native socket,arg1 interests -> readiness/status
pub const OP_BP_MIO_SOCKET_OPTION: u32 = 0x247; // arg0 socket,arg1 option:u32/value:i32; -1 reads
pub const OP_BP_MIO_TCP_SOCKET_CREATE: u32 = 0x248; // arg0 family -> owned socket/status
pub const OP_BP_MIO_TCP_SOCKET_BIND: u32 = 0x249; // arg0 socket,payload local address
pub const OP_BP_MIO_TCP_SOCKET_CONNECT: u32 = 0x24a; // arg0 socket,payload peer address
pub const OP_BP_MIO_TCP_SOCKET_LISTEN: u32 = 0x24b; // arg0 socket,arg1 backlog
pub const OP_BP_TIMEZONE_OFFSET_SECONDS: u32 = 0x24c; // arg0 signed UTC seconds -> signed offset
pub const OP_VMEM_RESERVE: u32 = 0x26a; // arg0 size -> base VA
pub const OP_VMEM_COMMIT: u32 = 0x26b; // arg0 va, arg1 size -> status
pub const OP_VMEM_DECOMMIT: u32 = 0x26c; // arg0 va, arg1 size -> freed pages
pub const OP_VMEM_RELEASE: u32 = 0x26d; // arg0 va, arg1 size -> freed pages
pub const OP_BP_PLATFORM_WAIT_OBSERVE: u32 = 0x202; // arg0 VM-local key -> generation
pub const OP_BP_PLATFORM_WAIT_AFTER: u32 = 0x203; // arg0 key,arg1 observed:timeout -> notified
pub const OP_BP_ASYNC_FS_READ_START: u32 = 0xCE; // payload resolved path -> operation id/rc
pub const OP_BP_ASYNC_FS_REMOVE_START: u32 = 0xCF; // payload resolved path -> operation id/rc
pub const OP_BP_ASYNC_FS_STATUS: u32 = 0xD0; // arg0 operation id -> pending/ready/rc
pub const OP_BP_ASYNC_FS_RESULT_LEN: u32 = 0xD1; // arg0 operation id -> result length/rc
pub const OP_BP_ASYNC_FS_RESULT_READ: u32 = 0xD2; // arg0 id,arg1 offset:cap -> payload bytes
pub const OP_BP_ASYNC_FS_DISCARD: u32 = 0xD3; // arg0 operation id -> rc
pub const OP_BP_UI4_SCENE_PAN_EVENT_TAKE: u32 = 0xD4; // arg0 window -> rc + PanEvent payload
pub const OP_BP_ASYNC_FS_WRITE_BEGIN: u32 = 0xD5; // arg0 total length, payload path -> operation id/rc
pub const OP_BP_ASYNC_FS_WRITE_CHUNK: u32 = 0xD6; // arg0 id, arg1 offset, payload bytes -> rc
pub const OP_BP_ASYNC_FS_WRITE_COMMIT: u32 = 0xD7; // arg0 operation id -> rc
pub const OP_BP_ASYNC_FS_CREATE_DIR_ALL_START: u32 = 0xD8; // payload resolved path -> operation id/rc
pub const OP_BP_ASYNC_FS_STAT_START: u32 = 0xD9; // payload resolved path -> operation id/rc
pub const OP_BP_ASYNC_FS_LIST_DIR_START: u32 = 0xDA; // payload resolved path -> operation id/rc
pub const OP_BP_ASYNC_FS_LIST_MOUNTS_START: u32 = 0x139; // no payload -> mounted TRUEOSFS roots
pub const OP_BP_ASYNC_FS_RENAME_START: u32 = 0x13A; // payload src-len + resolved src/dst -> operation id/rc
pub const OP_BP_ASYNC_FS_TYPED_STAT_START: u32 = 0x170; // payload resolved path -> typed metadata operation id/rc
pub const OP_BP_ASYNC_FS_TYPED_LIST_DIR_START: u32 = 0x171; // payload resolved path -> TDL2 operation id/rc
pub const OP_BP_ASYNC_FS_TYPED_WRITE_BEGIN: u32 = 0x172; // arg0 total bytes,arg1 content type,payload path
pub const OP_BP_ASYNC_FS_CHECKED_WRITE_BEGIN_V1: u32 = 0x21E; // arg0 bytes,arg1 type,payload flags+sha256+path
pub const OP_BP_FS_TYPED_WRITE_BEGIN: u32 = 0x173; // arg0 total bytes,arg1 content type,payload path
pub const OP_BP_FS_TYPED_STAT: u32 = 0x174; // payload path -> kind,len,content type
pub const OP_BP_FS_TYPED_LIST_DIR: u32 = 0x175; // arg0 offset,arg1 cap,payload path -> TDL2 bytes
pub const OP_BP_UI4_SCENE_SET_CURSOR_STEP: u32 = 0x177; // arg0 window,optional payload cursor presentation step -> rc
pub const OP_BP_UI4_SCENE_SET_CENTER_SNAPPED_MOUSE: u32 = 0x17C; // arg0 window,arg1 enabled -> rc
pub const OP_BP_SHELL_ATTACHED_WAIT_READABLE: u32 = 0x13B; // arg0 timeout ms -> event-driven terminal wake
// Generic same-archive child-Hull service.  Child handle 0 names the worker's
// parent endpoint; nonzero handles are opaque parent-owned values.
pub const OP_BP_CHILD_SPAWN_V1: u32 = 0x13C; // payload initial message -> child handle
pub const OP_BP_CHILD_SEND_V1: u32 = 0x13D; // arg0 handle, payload message -> bytes/rc
pub const OP_BP_CHILD_RECEIVE_V1: u32 = 0x13E; // arg0 handle -> one queued message
pub const OP_BP_CHILD_STATUS_V1: u32 = 0x13F; // arg0 handle -> lifecycle state/rc
pub const OP_BP_CHILD_TERMINATE_V1: u32 = 0x140; // arg0 child handle -> rc
pub const OP_BP_SHELL3_WINDOW_V1: u32 = 0x187;
pub const OP_BP_SHELL3_SESSION_OPEN_V1: u32 = 0x189;
pub const OP_BP_SHELL3_SESSION_READ_V1: u32 = 0x18a;
pub const OP_BP_SHELL3_SESSION_WRITE_V1: u32 = 0x18b;
pub const OP_BP_SHELL3_SESSION_CONTROL_V1: u32 = 0x18c;
pub const OP_BP_LAUNCH_SCRIPT_V1: u32 = 0x186;
pub const OP_BP_IMG_OPEN_V1: u32 = 0x17B; // NUL-separated TRUEOSFS paths -> queued/rc
pub const OP_BP_VID_OPEN_V1: u32 = 0x182; // primary-root video path -> queued/rc
pub const OP_BP_VID_OPEN_V2: u32 = 0x183; // disc-qualified TRUEOSFS video path -> queued/rc
pub const OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT: u32 = 0x141; // arg0 device,arg1 queue,payload IndexedDrawBatch -> TimelinePoint
pub const OP_BP_VGPU_OFFSCREEN_INDEXED_BATCH_V1: u32 = 0x190;
pub const OP_BP_VGPU_OFFSCREEN_INDEXED_DRAW_V1: u32 =
    trueos_vm::vmcall::OP_BP_VGPU_OFFSCREEN_INDEXED_DRAW_V1;
pub const OP_BP_SPIRIT_AGENTS_PUBLISH_V1: u32 = trueos_vm::vmcall::OP_BP_SPIRIT_AGENTS_PUBLISH_V1;
pub const OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT_V2: u32 = 0x14C; // arg0 device,arg1 queue,payload IndexedDrawBatchV2 -> TimelinePoint
pub const OP_BP_VGPU_UI4_PREPARED_RASTER_BATCH_V1: u32 =
    trueos_vm::vmcall::OP_BP_VGPU_UI4_PREPARED_RASTER_BATCH_V1;
pub const OP_BP_VGPU_RETAINED_MESH_CREATE: u32 = 0x14D; // arg0 device,payload RetainedMeshDescriptor -> handle
pub const OP_BP_VGPU_RETAINED_MESH_DESTROY: u32 = 0x14E; // arg0 device,arg1 mesh -> rc
pub const OP_BP_VGPU_RETAINED_FRAME_SUBMIT: u32 = 0x14F; // arg0 device,arg1 queue,payload RetainedFrameSubmit -> TimelinePoint
pub const OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V2: u32 = 0x179; // payload RetainedFrameSubmitV2 -> TimelinePoint
pub const OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V3: u32 = 0x17A; // payload RetainedFrameSubmitV3 -> TimelinePoint
pub const OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V4: u32 = 0x17D; // payload RetainedFrameSubmitV4 -> TimelinePoint
pub const OP_BP_VGPU_UI4_SHINGLE_FLOOR_SUBMIT_V1: u32 = 0x23D; // payload ShingleFloorSubmitRequestV1 -> TimelinePoint
pub const OP_BP_VGPU_UI4_SHINGLE_FLOOR_SUBMIT_V2: u32 = 0x23E; // payload ShingleFloorSubmitRequestV2 -> TimelinePoint
const _: () = {
    assert!(OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT_V2 == 0x14C);
    assert!(OP_BP_VGPU_RETAINED_MESH_CREATE == 0x14D);
    assert!(OP_BP_VGPU_RETAINED_MESH_DESTROY == 0x14E);
    assert!(OP_BP_VGPU_RETAINED_FRAME_SUBMIT == 0x14F);
    assert!(OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V2 == 0x179);
    assert!(OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V3 == 0x17A);
    assert!(core::mem::size_of::<v::vgpu::IndexedDrawBatchV2>() <= PAYLOAD_CAP);
    assert!(core::mem::size_of::<v::vgpu::PreparedRasterBatchV1>() <= PAYLOAD_CAP);
    assert!(core::mem::size_of::<v::vgpu::RetainedMeshDescriptor>() <= PAYLOAD_CAP);
    assert!(core::mem::size_of::<v::vgpu::RetainedFrameSubmit>() <= PAYLOAD_CAP);
    assert!(core::mem::size_of::<v::vgpu::RetainedFrameSubmitV2>() <= PAYLOAD_CAP);
    assert!(core::mem::size_of::<v::vgpu::RetainedFrameSubmitV3>() <= PAYLOAD_CAP);
    assert!(core::mem::size_of::<v::vgpu::RetainedFrameSubmitV4>() <= PAYLOAD_CAP);
    assert!(core::mem::size_of::<v::vgpu::ShingleFloorSubmitRequestV1>() <= PAYLOAD_CAP);
    assert!(core::mem::size_of::<v::vgpu::ShingleFloorSubmitRequestV2>() <= PAYLOAD_CAP);
};
pub const OP_BP_CLIPBOARD_COMMAND_V1: u32 = 0x230;
pub const OP_BP_UI4_HULL_TEXT_RUNS_V1: u32 = 0x235;
pub const OP_BP_UI4_SCENE_FONT_SPRITE_REQUEST_V1: u32 = 0x15E;
pub const OP_BP_UI4_SCENE_FONT_SPRITE_STATUS_V1: u32 = 0x15F;
/// Owner-scoped asynchronous web-image lifecycle; no image bytes cross the VM.
pub const OP_BP_UI4_HULL_IMAGE_REQUEST_V1: u32 = 0x239;
pub const OP_BP_UI4_HULL_IMAGE_STATUS_V1: u32 = 0x23A;
pub const OP_BP_UI4_HULL_IMAGE_RELEASE_V1: u32 = 0x23B;
pub const OP_BP_UI4_HULL_IMAGE_RESET_V1: u32 = 0x23C;
pub const OP_BP_UI4_SCENE_KEYBOARD_STATE: u32 = 0xDB; // arg0 window -> rc + focused held-key state
pub const OP_BP_UI4_SCENE_FRAME_OPEN_IMMUTABLE: u32 = 0xDC; // arg0 x/y,arg1 width/height -> window
pub const OP_BP_UI4_SCENE_SPRITE_UPLOAD_BEGIN: u32 = 0xDD; // arg0 window,arg1 sprite,payload width/height -> rc
pub const OP_BP_UI4_SCENE_SPRITE_UPLOAD_CHUNK: u32 = 0xDE; // arg0 window,arg1 sprite:offset,payload RGBA8 -> rc
pub const OP_BP_UI4_SCENE_SPRITE_UPLOAD_FINISH: u32 = 0xDF; // arg0 window,arg1 sprite -> rc
pub const OP_BP_UI4_SCENE_SPRITE_FRAME_BEGIN: u32 = 0xE0; // arg0 window,arg1 clear RGBA -> rc
pub const OP_BP_UI4_SCENE_SPRITE_DRAW_BEGIN: u32 = 0xE1; // arg0 window,arg1 quad count -> rc
pub const OP_BP_UI4_SCENE_SPRITE_DRAW_CHUNK: u32 = 0xE2; // arg0 window,arg1 quad offset,payload records -> rc
pub const OP_BP_UI4_SCENE_SPRITE_DRAW_FINISH: u32 = 0xE3; // arg0 window -> rc
pub const OP_BP_VRAM_SNAPSHOT_READ: u32 = 0xE4; // arg0 offset, arg1 cap -> cached vGPU memory snapshot text
pub const OP_BP_UI4_SCENE_RESIZE_EVENT_TAKE: u32 = 0xE5; // arg0 window -> rc + ResizeEvent payload
pub const OP_BP_UI4_SCENE_REGISTER_CURSOR_IMAGE_V1: u32 = 0x213;
pub const OP_BP_UI4_DRAG_BEGIN_V1: u32 = 0x221;
pub const OP_BP_UI4_DRAG_CANCEL_V1: u32 = 0x222;
pub const OP_BP_UI4_DRAG_TAKE_V1: u32 = 0x223;
pub const OP_BP_UI4_SCENE_BUTTON_REGIONS_V1: u32 = 0x243;
pub const OP_BP_UI4_SCENE_HOVER_REGIONS_V1: u32 = 0x244;
pub const OP_BP_UI4_SCENE_SELECT_CURSOR_IMAGE_V1: u32 = 0x214;
pub const OP_BP_UI4_SCENE_SET_CUSTOM_CURSOR: u32 = 0xE6; // arg0 window,arg1 enabled -> rc
pub const OP_BP_UI4_SCENE_SET_CURSOR_ICON: u32 = 0xE7; // arg0 window,arg1 icon,optional cursor-source payload -> rc
pub const OP_BP_UI4_SCENE_POINTER_EVENT_TAKE: u32 = 0xE8; // arg0 window -> rc + PointerEvent payload
pub const OP_BP_UI4_SCENE_PARTICLE_CRAFT_RENDER: u32 = 0xE9; // arg0 window,payload ParticleCraftParamsV1 -> rc
pub const OP_BP_MOUSE_MOTION_CURSOR_REQUEST: u32 = 0xEA; // payload label -> rc + MouseMotionCursorInfo
pub const OP_BP_MOUSE_MOTION_CURSOR_RELEASE: u32 = 0xEB; // arg0 handle -> rc
pub const OP_BP_MOUSE_MOTION_SUBMIT: u32 = 0xEC; // arg0 handle,payload MouseMotionCommand -> rc
pub const OP_BP_MOUSE_MOTION_SUBMIT_JSON: u32 = 0xED; // arg0 handle,payload JSON -> command count/rc
pub const OP_BP_MOUSE_MOTION_CURSOR_IDLE: u32 = 0xEE; // arg0 handle -> bool/rc
pub const OP_BP_KEYBOARD_CONTROL_REQUEST: u32 = 0xEF; // payload label -> rc + KeyboardControlDeviceInfo
pub const OP_BP_KEYBOARD_CONTROL_RELEASE: u32 = 0xF0; // arg0 handle -> rc
pub const OP_BP_KEYBOARD_CONTROL_SUBMIT: u32 = 0xF1; // arg0 handle,payload KeyboardControlCommand -> rc
pub const OP_BP_KEYBOARD_CONTROL_SUBMIT_TEXT: u32 = 0xF2; // arg0 handle,arg1 interval:flags,payload UTF-8 -> count/rc
pub const OP_BP_KEYBOARD_CONTROL_SUBMIT_JSON: u32 = 0xF3; // arg0 handle,payload JSON -> command count/rc
pub const OP_BP_KEYBOARD_CONTROL_IDLE: u32 = 0xF4; // arg0 handle -> bool/rc
pub const OP_BP_UI4_SCENE_FIRST_PRESENTATION_TAKE: u32 = 0xF5; // arg0 mode:window; mode0 first event, mode1 arg1 exact serial -> presented/empty/rc
pub const OP_BP_UI4_SCENE_OUTPUT_DIMENSIONS: u32 = 0xF6; // -> packed output width:height
pub const OP_BP_UI4_SCENE_FRAME_MAX_EXTENT_V1: u32 = 0x18D; // -> packed admitted frame width:height
pub const OP_BP_USB_SNAPSHOT_READ: u32 = 0xF7; // arg0 offset, arg1 cap -> USB inventory snapshot
pub const OP_BP_UI4_SCENE_INPUT_ROUTES: u32 = 0xF8; // arg0 window,arg1 cap -> selected combo/keyboard routes
 // arg0 instance -> page image + release
pub const OP_BP_ARCHIVE_PACK_START: u32 = 0xFA; // arg0 source len,payload source+archive paths -> operation id/rc
pub const OP_BP_ARCHIVE_UNPACK_START: u32 = 0xFB; // arg0 archive len,payload archive+destination paths -> operation id/rc
pub const OP_BP_ARCHIVE_STATUS: u32 = 0xFC; // arg0 operation id -> pending/ready/rc
pub const OP_BP_ARCHIVE_REPORT: u32 = 0xFD; // arg0 operation id -> completion report payload/rc
pub const OP_BP_ARCHIVE_DISCARD: u32 = 0xFE; // arg0 operation id -> rc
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
pub const OP_BP_UI4_SCENE_KEYBOARD_EVENT_TAKE: u32 = 0x111; // arg0 window -> rc + routed KeyboardOutputEvent payload
pub const OP_BP_UI4_SCENE_CURSOR_KEYBOARD_EVENT_TAKE_V1: u32 = 0x25E;
pub const OP_BP_SPIRIT_TEXT_PRESENT_SILENT: u32 = 0x112; // arg0 turn,payload display-safe UTF-8 -> rc
pub const OP_BP_FETCH_POST_JSON_BYTES_START: u32 = 0x113; // arg0 timeout,arg1 hi32 bearer/lo32 URL,payload URL||bearer||JSON
pub const OP_BP_DOBBY_UI4_WINDOWS: u32 = 0x114; // arg0 cap -> compact live-window JSON
pub const OP_BP_DOBBY_UI4_FOCUS: u32 = 0x115; // arg0 generation-safe window id -> rc
pub const OP_BP_DOBBY_UI4_OBSERVE_PREPARE: u32 = 0x116; // selected Lilly frame -> cached PNG length/rc
pub const OP_BP_DOBBY_UI4_OBSERVE_METADATA: u32 = 0x117; // arg0 cap -> cached compact JSON
pub const OP_BP_DOBBY_UI4_OBSERVE_READ: u32 = 0x118; // arg0 offset,arg1 cap -> cached PNG bytes
pub const OP_BP_DOBBY_UI4_POINTER: u32 = 0x119; // arg0 x:u16|y:u16,arg1 action -> rc
pub const OP_BP_DOBBY_UI4_TYPE: u32 = 0x11A; // payload UTF-8 -> rc
pub const OP_BP_DOBBY_UI4_KEY: u32 = 0x11B; // arg0 named key -> rc
pub const OP_BP_UI4_SCENE_FRAME_OPEN_VISUAL: u32 = 0x11C; // arg0 x/y,arg1 width/height,payload target_hz -> window
pub const OP_BP_UI4_SCENE_SHADERTOY_UPLOAD_V1: u32 = 0x12F; // packed size/window, offset/id, package chunk
pub const OP_BP_UI4_NATIVE_COMPUTE_UPLOAD_V1: u32 = 0x236;
pub const OP_BP_UI4_NATIVE_COMPUTE_RENDER_V1: u32 = 0x237;
pub const OP_BP_UI4_NATIVE_COMPUTE_RENDER_V2: u32 = 0x240;
pub const OP_BP_UI4_NATIVE_COMPUTE_FIELDS_UPLOAD_V1: u32 = 0x241;
pub const OP_BP_UI4_NATIVE_COMPUTE_FIELDS_RENDER_V1: u32 = 0x242;
pub const OP_BP_UI4_NATIVE_COMPUTE_DISPATCH_V1: u32 = 0x238;
pub const OP_BP_MATRIX_COMPUTE_V1: u32 = 0x245;
pub const OP_BP_UI4_SCENE_SHADERTOY_RENDER: u32 = 0x11D; // arg0 window, versioned ShaderToy payload -> rc
pub const OP_BP_UI4_SCENE_VISUAL_FRAME_BEGIN: u32 = 0x11E; // arg0 window -> kernel-deadline wait + acquired back buffer
pub const OP_BP_UI4_CONTEXT_MENU_REGISTER: u32 = 0x11F; // arg0 window,payload labelled entries -> rc
pub const OP_BP_UI4_CONTEXT_MENU_EVENT_TAKE: u32 = 0x120; // arg0 window -> rc + TrueosUi4ContextMenuEvent payload
pub const OP_BP_IMAGE_SOURCE_INFO: u32 = 0x121; // payload source name -> ImageSourceInfo
pub const OP_BP_IMAGE_SOURCE_READ: u32 = 0x122; // arg0 offset,arg1 cap,payload source name -> bytes
pub const OP_BP_UI4_SCENE_FRAME_SET_HIT_TESTABLE: u32 = 0x123; // arg0 window,arg1 enabled -> rc
pub const OP_BP_LUMEN_TOOL_RESULT_SUBMIT: u32 = 0x151; // arg0 turn,payload tail then tool-role result -> rc
pub const OP_BP_UI4_SCENE_FRAME_SET_ESCAPE_KEY_ACTION: u32 = 0x150; // arg0 window,arg1 Ui4FrameEscapeKeyAction -> rc
pub const OP_BP_UI4_SCENE_FRAME_SET_OPACITY: u32 = 0x15D; // arg0 window,arg1 opacity:u8 -> rc
pub const OP_BP_UI4_SCENE_FRAME_SET_ARC: u32 = trueos_vm::vmcall::OP_BP_UI4_SCENE_FRAME_SET_ARC; // arg0 window,arg1 arc-per-mille -> rc
pub const OP_BP_UI4_SCENE_SET_DISPLAY_BOTTOM_COLOR: u32 =
    trueos_vm::vmcall::OP_BP_UI4_SCENE_SET_DISPLAY_BOTTOM_COLOR;
pub const OP_BP_VMEDIA_IMAGE_DECODE_BEGIN: u32 = 0x142; // arg0 format,arg1 encoded bytes -> operation id/rc
pub const OP_BP_VMEDIA_IMAGE_DECODE_WRITE: u32 = 0x143; // arg0 operation,arg1 offset,payload encoded chunk -> rc
pub const OP_BP_VMEDIA_IMAGE_DECODE_COMMIT: u32 = 0x144; // arg0 operation -> rc
pub const OP_BP_VMEDIA_IMAGE_DECODE_STATUS: u32 = 0x145; // arg0 operation -> pending/ready/rc
pub const OP_BP_VMEDIA_IMAGE_DECODE_INFO: u32 = 0x146; // arg0 operation -> ImageInfo payload/rc
pub const OP_BP_VMEDIA_IMAGE_DECODE_READ: u32 = 0x147; // arg0 operation,arg1 hi32 offset/lo32 cap -> RGBA bytes
pub const OP_BP_VMEDIA_IMAGE_DECODE_DISCARD: u32 = 0x148; // arg0 operation -> rc
pub const OP_BP_VMEDIA_TEXTURE_DECODE_BEGIN: u32 = 0x157; // arg0 device,arg1 format:u32|encoded_len:u32 -> retained operation id/rc
pub const OP_BP_VMEDIA_TEXTURE_DECODE_INFO: u32 = 0x158; // arg0 operation -> opaque retained texture contract/rc
pub const OP_BP_VGPU_RETAINED_TEXTURED_FRAME_V1: u32 = 0x162;
pub const OP_BP_VMEDIA_VIDEO_COMMAND_V1: u32 = 0x161;
pub const OP_BP_VMEDIA_TEXTURE_RELEASE: u32 = 0x159; // arg0 device,arg1 opaque texture id -> rc
pub const OP_BP_ARCHIVE_PACK_MANY_START: u32 = 0x15A; // arg0 NUL-separated source-path bytes,payload sources+archive path -> operation id/rc
pub const OP_BP_ARCHIVE_LZ4_DECODE_START: u32 = trueos_vm::vmcall::OP_BP_ARCHIVE_LZ4_DECODE_START;
pub const OP_BP_ARCHIVE_RESULT_LEN: u32 = trueos_vm::vmcall::OP_BP_ARCHIVE_RESULT_LEN;
pub const OP_BP_ARCHIVE_RESULT_READ: u32 = trueos_vm::vmcall::OP_BP_ARCHIVE_RESULT_READ;
pub const OP_BP_TERMINAL_LEASE_CURRENT_V1: u32 = 0x134; // arg0 ready epoch or 0 -> active epoch/error
pub const OP_BP_TERMINAL_LEASE_RELEASE_V1: u32 = 0x135; // arg0 expected active epoch -> parking ticket/error
pub const OP_BP_TERMINAL_LEASE_POLL_REENTRY_V1: u32 = 0x136; // arg0 parking ticket -> pending/active epoch/error
pub const OP_BP_TERMINAL_SURFACE_SNAPSHOT_V1: u32 = 0x137; // active terminal surface generation + geometry record/error
pub const OP_BP_LOG_RECORD_V1: u32 = 0x138; // arg0 level,arg1 target bytes,payload target || message -> host LogOs
pub const OP_NET_TCP_WRITE: u32 = 0x10; // request payload -> net tcp shell tx
pub const OP_NET_TCP_READ: u32 = 0x11; // net tcp shell rx -> response payload
pub const OP_BP_NET_OPEN: u32 = 0x20; // host-owned blueprint vnet session
pub const OP_BP_NET_SUBMIT: u32 = 0x21; // request payload is wire Command
pub const OP_BP_NET_POLL: u32 = 0x22; // response payload is optional wire Event
pub const OP_BP_FETCH_BYTES_START: u32 = 0x23; // flags: bit0 Happy Eyeballs, bit1 URL\0Referer; response is op id
pub const OP_BP_FETCH_BYTES_START_WITH_OPTIONS_V1: u32 = trueos_vm::vmcall::OP_BP_FETCH_BYTES_START_WITH_OPTIONS_V1;
pub const OP_BP_HTTP_REQUEST_START_V1: u32 = 0x250;
pub const OP_BP_HTTP_REQUEST_HEAD_V1: u32 = 0x251;
pub const OP_BP_HTTP_REQUEST_READ_V1: u32 = 0x252;
pub const OP_BP_HTTP_REQUEST_DISCARD_V1: u32 = 0x253;
pub const OP_BP_HTTP_AUDIO_CLIP_SUBMIT_V1: u32 = trueos_vm::vmcall::OP_BP_HTTP_AUDIO_CLIP_SUBMIT_V1;
pub const OP_BP_HTTP_AUDIO_STREAM_V1: u32 = trueos_vm::vmcall::OP_BP_HTTP_AUDIO_STREAM_V1;
pub const OP_BP_STDIO_IS_TERMINAL_V1: u32 = trueos_vm::vmcall::OP_BP_STDIO_IS_TERMINAL_V1;
pub const OP_BP_PROCESS_IDENTITY_V1: u32 = trueos_vm::vmcall::OP_BP_PROCESS_IDENTITY_V1;
pub const OP_BP_FETCH_BYTES_RESULT_LEN: u32 = 0x24; // arg0 is op id, response is signed len/rc
pub const OP_BP_FETCH_BYTES_READ: u32 = 0x25; // arg0 op id,arg1 offset:cap,response payload bytes
pub const OP_BP_FETCH_BYTES_FINAL_URL_V1: u32 = 0x246; // arg0 op id,arg1 zero=>len or offset:cap=>non-consuming URL bytes
pub const OP_BP_FETCH_BYTES_DISCARD: u32 = 0x26; // arg0 is op id
pub const OP_BP_FETCH_FILE_START: u32 = 0x27; // arg0 url len, payload is URL || cache path
pub const OP_BP_FETCH_FILE_RESULT: u32 = 0x28; // arg0 is op id, response is signed rc/pending
pub const OP_BP_FETCH_FILE_DISCARD: u32 = 0x29; // arg0 is op id
pub const OP_BP_ENV_ARGS_COUNT: u32 = 0x2A; // response is argc
pub const OP_BP_ENV_ARG: u32 = 0x2B; // arg0 is index, response payload is arg bytes
pub const OP_BP_ENV_VAR: u32 = 0x2C; // request payload is key, response payload is value bytes
pub const OP_BP_FS_READ_FILE: u32 = 0x2D; // arg0 offset, arg1 cap; payload path -> payload bytes
pub const OP_BP_FS_WRITE_BEGIN: u32 = 0x2E; // arg0 total len, payload path -> response handle/rc
pub const OP_BP_FS_WRITE_CHUNK: u32 = 0x2F; // arg0 handle, payload chunk -> rc
pub const OP_BP_FS_WRITE_FINISH: u32 = 0x30; // arg0 handle -> rc
pub const OP_BP_FS_WRITE_ABORT: u32 = 0x31; // arg0 handle -> rc
pub const OP_BP_FS_EXISTS: u32 = 0x33; // payload path -> 0/1/rc
pub const OP_BP_FS_REMOVE: u32 = 0x34; // payload path -> rc
pub const OP_BP_FS_STAT: u32 = 0x60; // payload path -> rc + kind in response_data[63:32], optional payload kind:u32 len:u64
pub const OP_BP_THREAD_CURRENT_ID: u32 = 0x61; // response is current TRUEOS vthread id
pub const OP_BP_SERVICE_LANE_SUBMIT: u32 = 0x62; // arg0/arg1 boxed service-lane job raw parts
pub const OP_BP_X86_LAST_AP_SUBMIT: u32 = trueos_vm::vmcall::OP_BP_X86_LAST_AP_SUBMIT;
pub const OP_BP_THREAD_SUBMIT: u32 = 0x217; // raw closure + payload stack bytes/thread identity
pub const OP_BP_THREAD_CONTROL_V1: u32 = 0x226; // authenticated launch config / scoped Hull hint
pub const OP_BP_STOP_CONTROL_V1: u32 = 0x21A; // arg0 register(0)/poll(1) -> rc/requested
pub const OP_BP_SERVICE_LANE_CAPACITY: u32 = 0x204; // no args -> advisory available native workers
pub const OP_BP_SERVICE_LANE_CANCELLED: u32 = 0x207; // no args -> closed native-job admission
pub const OP_BP_GUEST_COMPUTE_SUBMIT: u32 = trueos_vm::vmcall::OP_BP_GUEST_COMPUTE_SUBMIT;
pub const OP_BP_GUEST_COMPUTE_CAPACITY: u32 = trueos_vm::vmcall::OP_BP_GUEST_COMPUTE_CAPACITY;
pub const OP_BP_SERVICE_LANE_PLACEMENT_V1: u32 = trueos_vm::vmcall::OP_BP_SERVICE_LANE_PLACEMENT_V1;
pub const OP_BP_TOKIO_BLOCKING_SPAWN: u32 = OP_BP_SERVICE_LANE_SUBMIT; // compatibility alias
pub const OP_BP_PLATFORM_WAKE_ONE: u32 = 0x63; // arg0 VM-local wait key -> woke bool
pub const OP_BP_PLATFORM_WAKE_ALL: u32 = 0x64; // arg0 VM-local wait key -> wake count
pub const OP_BP_INPUT_CURSOR_POS: u32 = 0x68; // arg0 cursor id -> packed x/y
pub const OP_BP_INPUT_CURSOR_BUTTONS: u32 = 0x69; // arg0 cursor id -> buttons
pub const OP_BP_INPUT_CURSOR_EVENTS: u32 = 0x6A; // arg0 read seq, arg1 cap -> payload events
pub const OP_BP_DNS_RESOLVE_IPV4: u32 = 0x6B; // payload host -> response payload IPv4 bytes
pub const OP_BP_SHELL_ATTACHED_WRITE: u32 = 0x6C; // payload bytes -> attached shell
pub const OP_BP_SHELL_ATTACHED_READ_BYTE: u32 = 0x6D; // response is byte or u64::MAX
pub const OP_BP_ENV_ALL: u32 = 0x6E; // response payload is newline-separated key=value text
pub const OP_BP_FS_LIST_TREE: u32 = 0x6F; // payload path -> response payload tree text
pub const OP_BP_SHELL_ATTACHED_READABLE_LEN: u32 = 0x70; // response is pending attached-shell input bytes
pub const OP_BP_FS_LIST_DIR: u32 = 0x81; // arg0 offset, arg1 cap; payload path -> newline children
pub const OP_BP_SHELL_RAW_WRITE: u32 = 0x99; // payload bytes -> shell2 raw surface, no log mirror
pub const OP_BP_SHELL_KONSOLE_SIZE: u32 = 0x9F; // response data packs cols:rows for attached shell
pub const OP_BP_EXIT_REASON: u32 = 0xA0; // payload utf8-ish reason string for lifecycle logs
pub const OP_BP_SHELL_KONSOLE_BEGIN_FRAME: u32 = 0xA1; // arg cols/rows+flags -> resize shell terminal
pub const OP_BP_SHUTDOWN: u32 = 0xA2; // payload utf8-ish reason, stop current blueprint VM
pub const OP_BP_RETURN_TO_CLI: u32 = 0xA3; // release rich terminal back to the launching shell2
// 0x9A..=0x9E, 0x152..=0x154 and 0x156 are retired audio opcodes; do not reuse.
pub const OP_BP_SOCKET_TCP_OPEN: u32 = 0x35; // arg0 domain/type, arg1 protocol -> socket/rc
pub const OP_BP_SOCKET_TCP_CLOSE: u32 = 0x36; // arg0 socket -> rc
pub const OP_BP_SOCKET_TCP_SET_NONBLOCKING: u32 = 0x37; // arg0 socket, arg1 bool -> rc
pub const OP_BP_SOCKET_TCP_BIND_V4: u32 = 0x38; // arg0 socket, arg1 addr/port -> rc
pub const OP_BP_SOCKET_TCP_BIND_V6: u32 = 0x39; // arg0 socket, arg1 port, payload addr -> rc
pub const OP_BP_SOCKET_TCP_CONNECT_V4: u32 = 0x3A; // arg0 socket, arg1 addr/port/nb -> rc
pub const OP_BP_SOCKET_TCP_CONNECT_V6: u32 = 0x3B; // arg0 socket, arg1 port/nb, payload addr -> rc
pub const OP_BP_SOCKET_TCP_POLL_CONNECT: u32 = 0x3C; // arg0 socket, arg1 timeout -> rc
pub const OP_BP_SOCKET_TCP_SEND: u32 = 0x3D; // arg0 socket, payload data -> signed count/rc
pub const OP_BP_SOCKET_TCP_RECV: u32 = 0x3E; // arg0 socket, arg1 cap, payload recv opts -> data
pub const OP_BP_SOCKET_TCP_SHUTDOWN: u32 = 0x3F; // arg0 socket, arg1 how -> rc
pub const OP_BP_SOCKET_TCP_TAKE_ERROR: u32 = 0x40; // arg0 socket -> rc
pub const OP_BP_SOCKET_TCP_PEER_V4: u32 = 0x41; // arg0 socket -> rc + addr/port payload
pub const OP_BP_SOCKET_TCP_PEER_V6: u32 = 0x42; // arg0 socket -> rc + addr/port payload
pub const OP_BP_MIO_TCP_LISTENER_BIND: u32 = 0x50; // payload addr -> socket id/status
pub const OP_BP_MIO_TCP_STREAM_CONNECT: u32 = 0x51; // payload addr -> socket id/status
pub const OP_BP_MIO_UDP_SOCKET_BIND: u32 = 0x52; // payload addr -> socket id/status
pub const OP_BP_MIO_SOCKET_CLOSE: u32 = 0x53; // arg0 socket -> status
pub const OP_BP_MIO_SOCKET_SHUTDOWN: u32 = 0x5D; // arg0 socket, arg1 how -> status
pub const OP_BP_MIO_SOCKET_LOCAL_ADDR: u32 = 0x54; // arg0 socket -> addr/status
pub const OP_BP_MIO_SOCKET_PEER_ADDR: u32 = 0x55; // arg0 socket -> addr/status
pub const OP_BP_MIO_SOCKET_TAKE_ERROR: u32 = 0x56; // arg0 socket -> status
/// High bit of the TCP read capacity requests a non-consuming receive.
pub const MIO_TCP_READ_PEEK: u64 = 1 << 63;
pub const OP_BP_MIO_TCP_STREAM_READ: u32 = 0x57; // arg0 socket, arg1 cap -> bytes/status
pub const OP_BP_MIO_TCP_STREAM_WRITE: u32 = 0x58; // arg0 socket, payload bytes -> signed rc
pub const OP_BP_MIO_UDP_SOCKET_CONNECT: u32 = 0x59; // arg0 socket, payload addr -> status
pub const OP_BP_MIO_UDP_SOCKET_SEND_TO: u32 = 0x5A; // arg0 socket, payload addr+bytes -> rc
pub const OP_BP_MIO_UDP_SOCKET_RECV_FROM: u32 = 0x5B; // arg0 socket, arg1 cap -> addr+bytes
pub const OP_BP_MIO_TCP_LISTENER_ACCEPT: u32 = 0x5C; // arg0 socket -> child+addr/status

// ── response status codes (u32, written by host) ────────────────────────────
pub const STATUS_OK: u32 = 0;
pub const STATUS_UNKNOWN_OP: u32 = 1;
pub const STATUS_BAD_ARG: u32 = 2;
pub(crate) const MAX_GUEST_SLEEP_MS: u64 = 10_000;
pub const COMM_PAGE_VM_ID_MAGIC: u32 = 0x4856_0000;

// ── shared page ─────────────────────────────────────────────────────────────

/// Guest virtual address of the comm page.
/// Fixed above the maximum supported guest stack span so guest-side code can
/// use a stable address independent of the runtime-selected stack size.
pub fn comm_page_guest_va() -> u64 {
    crate::hv::memory::GUEST_COMM_PAGE_VA
}
pub const COMM_PAGE_BYTES: usize = 160 * 1024;
pub const COMM_PAGE_PAGES: usize = COMM_PAGE_BYTES / 4096;
pub const PAYLOAD_CAP: usize = COMM_PAGE_BYTES - 56;

/// Layout of the communication page shared between guest and host.
/// Guest writes request_* fields then vmcall.
/// Host writes response_* fields then vmresumes.
#[repr(C)]
pub struct CommPage {
    // guest fills before vmcall
    pub request_op: u32,
    pub request_seq: u32,
    pub request_arg0: u64,
    pub request_arg1: u64,
    pub request_len: u32,
    pub request_pad: u32,
    // host fills before vmresume
    pub response_seq: u32,
    pub response_status: u32,
    pub response_data: u64,
    pub response_len: u32,
    pub response_pad: u32,
    pub payload: [u8; PAYLOAD_CAP],
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DispatchOutcome {
    Resume,
    Stop,
    #[cfg(feature = "legacy_vm_checkpoint")]
    Pause,
    Preserve,
    Yield,
    SleepMs(u64),
    /// Park this Hull vthread until its attached terminal receives input, its
    /// typed surface changes, or the supplied timeout expires.
    WaitConsoleInput {
        seq: u32,
        timeout_ms: u64,
    },
    /// Park one synchronous Hull platform wait on a VM-local readiness generation.
    /// This is an executor rendezvous, not a thread or descriptor registry.
    PlatformWait {
        seq: u32,
        key: u64,
        observed: u32,
        timeout_ms: u64,
    },
    /// Keep the current VMCALL pending, sleep in the host, then dispatch the
    /// unchanged request again before the guest resumes.
    RetryAfterMs(u64),
}

static GUEST_CABI_SEQ: AtomicU32 = AtomicU32::new(1);

/// Static backing pages for CommPage.
#[repr(C, align(4096))]
pub struct CommPageBacking([u8; COMM_PAGE_BYTES]);

pub static mut COMM_PAGES: [CommPageBacking; crate::hv::TRUEOS_VM_ID_LIMIT] =
    [const { CommPageBacking([0u8; COMM_PAGE_BYTES]) }; crate::hv::TRUEOS_VM_ID_LIMIT];

#[inline]
fn host_ptr(vm_id: u8) -> Option<*mut CommPage> {
    if (vm_id as usize) >= crate::hv::TRUEOS_VM_ID_LIMIT {
        return None;
    }
    Some(unsafe { core::ptr::addr_of_mut!(COMM_PAGES[vm_id as usize].0) as *mut CommPage })
}

pub fn prepare_for_vm(vm_id: u8, reset_transport: bool) -> bool {
    let Some(p) = host_ptr(vm_id) else {
        return false;
    };
    if reset_transport {
        crate::r::lilyvfx_cabi::discard_guest(vm_id);
        unsafe {
            core::ptr::write_bytes(p as *mut u8, 0, core::mem::size_of::<CommPage>());
        }
    }
    unsafe {
        core::ptr::write_volatile(
            &mut (*p).response_pad,
            COMM_PAGE_VM_ID_MAGIC | vm_id.saturating_add(1) as u32,
        );
    }
    true
}

pub(crate) fn guest_comm_page_vm_id_tag() -> Option<u32> {
    let p = comm_page_guest_va() as *const CommPage;
    unsafe {
        let tag = core::ptr::read_volatile(&(*p).response_pad);
        if (tag & 0xFFFF_0000) != COMM_PAGE_VM_ID_MAGIC {
            return None;
        }
        Some(tag & 0xFF)
    }
}

pub fn pa_for_vm(vm_id: u8) -> Option<u64> {
    pa_for_vm_page(vm_id, 0)
}

pub fn pa_for_vm_page(vm_id: u8, page_index: usize) -> Option<u64> {
    if (vm_id as usize) >= crate::hv::TRUEOS_VM_ID_LIMIT {
        return None;
    }
    if page_index >= COMM_PAGE_PAGES {
        return None;
    }
    let va = unsafe { core::ptr::addr_of!(COMM_PAGES[vm_id as usize].0) as u64 }
        .saturating_add((page_index * 4096) as u64);
    kernel_va_to_pa(va)
}

// ── transport helpers ────────────────────────────────────────────────────────

fn read_request(vm_id: u8) -> Option<(u32, u32, u64, u64, u32)> {
    let p = host_ptr(vm_id)?;
    unsafe {
        Some((
            core::ptr::read_volatile(&(*p).request_op),
            core::ptr::read_volatile(&(*p).request_seq),
            core::ptr::read_volatile(&(*p).request_arg0),
            core::ptr::read_volatile(&(*p).request_arg1),
            core::ptr::read_volatile(&(*p).request_len),
        ))
    }
}

fn write_response(vm_id: u8, seq: u32, status: u32, data: u64, len: u32) {
    let Some(p) = host_ptr(vm_id) else {
        return;
    };
    unsafe {
        core::ptr::write_volatile(&mut (*p).response_status, status);
        core::ptr::write_volatile(&mut (*p).response_data, data);
        core::ptr::write_volatile(&mut (*p).response_len, len);
        // seq written last — guest may poll this as a completion flag
        core::ptr::write_volatile(&mut (*p).response_seq, seq);
    }
}

pub(crate) fn complete_console_input_wait(vm_id: u8, seq: u32, woke: bool) {
    write_response(vm_id, seq, STATUS_OK, u64::from(woke), 0);
}

pub(crate) fn complete_platform_wait(vm_id: u8, seq: u32, notified: bool) {
    write_response(vm_id, seq, STATUS_OK, u64::from(notified), 0);
}

fn release_guest_comm_page(vm_id: u8) {
    let Some(p) = host_ptr(vm_id) else {
        return;
    };
    let lock = unsafe { AtomicU32::from_ptr(core::ptr::addr_of_mut!((*p).request_pad)) };
    lock.store(0, Ordering::Release);
}

/// Control records use explicit fields, so padding is initialized before the
/// existing byte transport copies it into the communication page.
fn write_control_record_response<T: WireRecord>(vm_id: u8, seq: u32, data: u64, value: &T) {
    // All current control records fit within 128 bytes. Larger future records
    // fail explicitly instead of allocating on the VM-exit stack.
    let mut bytes = [0u8; 128];
    let len = T::WIRE_SIZE;
    if len > bytes.len() || !value.encode(&mut bytes) {
        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
        return;
    }
    write_record_slice_response(vm_id, seq, data, &bytes[..len]);
}

fn write_record_response<T: Copy>(vm_id: u8, seq: u32, data: u64, value: &T) {
    let len = core::mem::size_of::<T>();
    if len > PAYLOAD_CAP {
        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
        return;
    }
    let Some(page) = host_ptr(vm_id) else {
        return;
    };
    unsafe {
        core::ptr::copy_nonoverlapping(
            (value as *const T).cast::<u8>(),
            (*page).payload.as_mut_ptr(),
            len,
        );
    }
    write_response(vm_id, seq, STATUS_OK, data, len as u32);
}

fn write_record_slice_response<T: Copy>(vm_id: u8, seq: u32, data: u64, values: &[T]) {
    let Some(len) = core::mem::size_of::<T>().checked_mul(values.len()) else {
        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
        return;
    };
    if len > PAYLOAD_CAP {
        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
        return;
    }
    let Some(page) = host_ptr(vm_id) else {
        return;
    };
    if len != 0 {
        unsafe {
            core::ptr::copy_nonoverlapping(
                values.as_ptr().cast::<u8>(),
                (*page).payload.as_mut_ptr(),
                len,
            );
        }
    }
    write_response(vm_id, seq, STATUS_OK, data, len as u32);
}

fn request_payload(vm_id: u8, req_len: u32) -> Option<&'static [u8]> {
    if req_len as usize > PAYLOAD_CAP {
        return None;
    }
    let p = host_ptr(vm_id)?;
    Some(unsafe { &(&(*p).payload)[..req_len as usize] })
}

fn handle_vlayer_text_read_vmcall(
    vm_id: u8,
    seq: u32,
    offset: u64,
    cap: u64,
    len_fn: fn() -> usize,
    read_fn: fn(usize, &mut [u8]) -> usize,
) {
    if cap == 0 {
        write_response(vm_id, seq, STATUS_OK, len_fn() as u64, 0);
        return;
    }

    let Some(p) = host_ptr(vm_id) else {
        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
        return;
    };

    let want = core::cmp::min(cap as usize, PAYLOAD_CAP);
    let copied = unsafe { read_fn(offset as usize, &mut (&mut (*p).payload)[..want]) };
    write_response(vm_id, seq, STATUS_OK, copied as u64, copied as u32);
}

pub fn guest_call(op: u32, arg0: u64, arg1: u64) -> (u32, u64) {
    guest_call_with_payload(op, arg0, arg1, &[])
}

pub fn guest_call_with_payload(op: u32, arg0: u64, arg1: u64, payload: &[u8]) -> (u32, u64) {
    if payload.len() > PAYLOAD_CAP {
        return (STATUS_BAD_ARG, 0);
    }
    let p = comm_page_guest_va() as *mut CommPage;
    // The Hull has one comm page per VM, shared by all of its vthreads and by
    // both guest-side call paths. Use the transport-private request padding as
    // the common lock word so payloads and responses cannot cross-contaminate.
    let lock = unsafe {
        AtomicU32::from_ptr(core::ptr::addr_of_mut!((*p).request_pad)) as *const AtomicU32
    };
    while unsafe { &*lock }
        .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    struct Unlock(*const AtomicU32);
    impl Drop for Unlock {
        fn drop(&mut self) {
            unsafe { &*self.0 }.store(0, Ordering::Release);
        }
    }
    let unlock = Unlock(lock);
    let seq = GUEST_CABI_SEQ.fetch_add(1, Ordering::Relaxed);
    unsafe {
        (&mut (*p).payload)[..payload.len()].copy_from_slice(payload);
        core::ptr::write_volatile(&mut (*p).request_arg0, arg0);
        core::ptr::write_volatile(&mut (*p).request_arg1, arg1);
        core::ptr::write_volatile(&mut (*p).request_len, payload.len() as u32);
        core::ptr::write_volatile(&mut (*p).request_seq, seq);
        core::ptr::write_volatile(&mut (*p).request_op, op);
        core::arch::asm!("vmcall", options(nostack, preserves_flags));
        if matches!(op, OP_YIELD | OP_SLEEP_MS) {
            core::mem::forget(unlock);
            return (STATUS_OK, 0);
        }
        let status = core::ptr::read_volatile(&(*p).response_status);
        let data = core::ptr::read_volatile(&(*p).response_data);
        (status, data)
    }
}

pub fn guest_yield() {
    let _ = guest_call(OP_YIELD, 0, 0);
}

pub fn guest_platform_wait_observe(key: u64) -> u32 {
    let (status, generation) = guest_call(OP_BP_PLATFORM_WAIT_OBSERVE, key, 0);
    if status == STATUS_OK {
        generation as u32
    } else {
        0
    }
}

pub fn guest_platform_wait_after(key: u64, observed: u32, timeout_ms: u64) -> bool {
    // POSIX poll exposes an i32 millisecond timeout. Reserve u32::MAX for infinity.
    let timeout = if timeout_ms == u64::MAX {
        u32::MAX
    } else {
        timeout_ms.min(u64::from(u32::MAX - 1)) as u32
    };
    let packed = (u64::from(observed) << 32) | u64::from(timeout);
    let (status, notified) = guest_call(OP_BP_PLATFORM_WAIT_AFTER, key, packed);
    // The wire format can shorten a finite wait to about 49 days. Its expiry
    // is only a spurious wake relative to the requested deadline, not a known
    // timeout. Callers recheck their atomic predicate or monotonic deadline.
    let shortened = timeout_ms != u64::MAX && timeout_ms > u64::from(u32::MAX - 1);
    status == STATUS_OK && (notified != 0 || shortened)
}

pub fn guest_cpu_count() -> Option<usize> {
    let (status, count) = guest_call(OP_BP_CPU_COUNT, 0, 0);
    if status == STATUS_OK {
        Some(count.max(1) as usize)
    } else {
        None
    }
}

pub fn guest_monotonic_nanos() -> u64 {
    let (status, nanos) = guest_call(OP_MONOTONIC_NANOS, 0, 0);
    if status == STATUS_OK { nanos } else { 0 }
}

pub fn guest_unix_seconds() -> u64 {
    let (status, seconds) = guest_call(OP_UNIX_TIME, 0, 0);
    if status == STATUS_OK { seconds } else { 0 }
}

#[inline]
pub fn pack_i32_pair(a: i32, b: i32) -> u64 {
    ((a as u32 as u64) << 32) | (b as u32 as u64)
}

#[inline]
pub fn pack_u32_pair(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | (b as u64)
}

#[inline]
fn unpack_i32_pair(raw: u64) -> (i32, i32) {
    ((raw >> 32) as u32 as i32, raw as u32 as i32)
}

#[inline]
fn unpack_u32_pair(raw: u64) -> (u32, u32) {
    ((raw >> 32) as u32, raw as u32)
}

const MIO_ADDR_BYTES: usize = core::mem::size_of::<crate::mio_compat::TrueosMioSocketAddr>();

fn read_mio_addr(bytes: &[u8]) -> Option<crate::mio_compat::TrueosMioSocketAddr> {
    if bytes.len() < MIO_ADDR_BYTES {
        return None;
    }
    Some(unsafe {
        core::ptr::read_unaligned(bytes.as_ptr() as *const crate::mio_compat::TrueosMioSocketAddr)
    })
}

fn write_mio_addr(out: &mut [u8], addr: crate::mio_compat::TrueosMioSocketAddr) -> bool {
    if out.len() < MIO_ADDR_BYTES {
        return false;
    }
    let bytes =
        unsafe { core::slice::from_raw_parts(&addr as *const _ as *const u8, MIO_ADDR_BYTES) };
    out[..MIO_ADDR_BYTES].copy_from_slice(bytes);
    true
}

// ── exec dispatch ────────────────────────────────────────────────────────────

/// Called from the vmexit loop on every VMCALL exit.
pub fn dispatch(vm_id: u8) -> DispatchOutcome {
    crate::allocators::with_host_alloc_domain(|| {
        crate::r::kernel_task_domain::with(
            crate::r::kernel_task_domain::KernelTaskDomain::VmBroker,
            Some(vm_id),
            || crate::hv::with_guest_broker_context(vm_id, || dispatch_inner(vm_id)),
        )
    })
}

// An undeclared opcode in a match is a binding, not an unknown-constant error.
// Never allow one to silently swallow the remaining hypercall handlers.
#[deny(unreachable_patterns)]
fn dispatch_inner(vm_id: u8) -> DispatchOutcome {
    let Some((op, seq, arg0, arg1, req_len)) = read_request(vm_id) else {
        hvwarnf(format_args!("hv: vm{} reporting: vmcall bad vm id", vm_id));
        return DispatchOutcome::Stop;
    };
    if crate::log_os::flags::UI4_DIAG_PROFILE_ENABLED {
        let permission = super::vmx_permissions::for_vmcall(op);
        crate::log_rate_limited!(
            target: "ui4/vmx"; level: LogLevel::Trace; first: 16; every: 256;
            "vmx operation vm={} op={:#x} permission={:?} risk={:?}\n",
            vm_id, op, permission, permission.risk_level(),
        );
    }
    match op {
        OP_PRESERVE => {
            match crate::hv::prepare_preserve_mode(vm_id, crate::hv::PreserveMode::Stop) {
                Ok(true) => {
                    write_response(vm_id, seq, STATUS_OK, 0, 0);
                    DispatchOutcome::Preserve
                }
                Ok(false) | Err(_) => {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    DispatchOutcome::Resume
                }
            }
        }
        OP_LIFECYCLE_PAUSE => {
            match crate::hv::request_blueprint_prepare_pause(
                vm_id,
                crate::hv::BlueprintPauseReason::Pause,
            ) {
                Ok(true) => {
                    write_response(vm_id, seq, STATUS_OK, 0, 0);
                    DispatchOutcome::Resume
                }
                Ok(false) | Err(_) => {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    DispatchOutcome::Resume
                }
            }
        }
        OP_LIFECYCLE_SNAPSHOT => {
            match crate::hv::request_blueprint_prepare_pause(
                vm_id,
                crate::hv::BlueprintPauseReason::Replicate,
            ) {
                Ok(true) => {
                    write_response(vm_id, seq, STATUS_OK, 0, 0);
                    DispatchOutcome::Resume
                }
                Ok(false) | Err(_) => {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    DispatchOutcome::Resume
                }
            }
        }
        OP_BP_STOP_CONTROL_V1 => {
            if arg0 > 1 || arg1 != 0 || req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let rc = crate::hv::blueprint_stop_control(vm_id, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, rc as i64 as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LIFECYCLE_POLL => {
            #[repr(C)]
            #[derive(Copy, Clone)]
            struct PrepareWire {
                deadline_ms: u64,
                reason: u32,
                reserved: u32,
            }

            if let Some(prepare) = crate::hv::blueprint_prepare_pause(vm_id) {
                let wire = PrepareWire {
                    deadline_ms: prepare.deadline_ms,
                    reason: prepare.reason as u32,
                    reserved: 0,
                };
                write_record_response(vm_id, seq, prepare.operation, &wire);
            } else {
                write_response(vm_id, seq, STATUS_OK, 0, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_LIFECYCLE_READY => {
            if req_len != 0
                && !request_payload(vm_id, req_len).is_some_and(|bytes| {
                    crate::hv::submit_blueprint_replication_checkpoint(vm_id, arg0, arg1, bytes)
                })
            {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            #[cfg(feature = "legacy_vm_checkpoint")]
            {
                match crate::hv::acknowledge_blueprint_ready(vm_id, arg0, arg1) {
                    Some(crate::hv::BlueprintReadyDisposition::Pause) => {
                        write_response(vm_id, seq, STATUS_OK, arg0, 0);
                        DispatchOutcome::Pause
                    }
                    Some(crate::hv::BlueprintReadyDisposition::Snapshot) => {
                        write_response(vm_id, seq, STATUS_OK, arg0, 0);
                        DispatchOutcome::Preserve
                    }
                    None => {
                        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                        DispatchOutcome::Resume
                    }
                }
            }
            #[cfg(not(feature = "legacy_vm_checkpoint"))]
            {
                let _ = crate::hv::acknowledge_blueprint_ready(vm_id, arg0, arg1);
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                DispatchOutcome::Resume
            }
        }
        OP_BP_LIFECYCLE_IDENTITY => {
            #[repr(C)]
            #[derive(Copy, Clone)]
            struct IdentityWire {
                instance: [u8; 16],
                lineage: [u8; 16],
                flags: u32,
                reserved: u32,
            }

            // replication::ready performs this call immediately after exact
            // continuation returns to guest code. VM entry alone is not proof
            // that the retained checkpoint may be discarded.
            if let Some(identity) = crate::hv::blueprint_instance_identity(vm_id) {
                crate::hv::commit_replicatable_resume(vm_id);
                let wire = IdentityWire {
                    instance: identity.instance,
                    lineage: identity.lineage,
                    flags: u32::from(identity.clone),
                    reserved: 0,
                };
                write_record_response(vm_id, seq, identity.generation, &wire);
            } else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_LIFECYCLE_CHECKPOINT_RESTORE => {
            let Some(pending) = crate::hv::blueprint_replication_checkpoint(vm_id) else {
                write_response(vm_id, seq, STATUS_OK, 0, 0);
                return DispatchOutcome::Resume;
            };
            if arg0 < pending.bytes.len() as u64 {
                write_response(vm_id, seq, STATUS_BAD_ARG, pending.bytes.len() as u64, 0);
                return DispatchOutcome::Resume;
            }
            let Some(checkpoint) = crate::hv::take_blueprint_replication_checkpoint(vm_id) else {
                write_response(vm_id, seq, STATUS_OK, 0, 0);
                return DispatchOutcome::Resume;
            };
            if checkpoint.bytes.len() > PAYLOAD_CAP {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(page) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    checkpoint.bytes.as_ptr(),
                    (*page).payload.as_mut_ptr(),
                    checkpoint.bytes.len(),
                );
            }
            write_response(
                vm_id,
                seq,
                STATUS_OK,
                ((checkpoint.version & u64::from(u32::MAX)) << 32) | checkpoint.bytes.len() as u64,
                checkpoint.bytes.len() as u32,
            );
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_TEMPLATE_OPEN => {
            let rc = request_payload(vm_id, req_len)
                .map(|system| crate::ai::lumen_service::template_open(vm_id, system))
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_PROMPT_SUBMIT => {
            let rc = request_payload(vm_id, req_len)
                .and_then(|payload| {
                    let tail_len = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?) as usize;
                    if tail_len > 2 {
                        return None;
                    }
                    let tail_end = 4usize.checked_add(tail_len.checked_mul(4)?)?;
                    let tail_bytes = payload.get(4..tail_end)?;
                    let mut tail = [0u32; 2];
                    for (index, chunk) in tail_bytes.chunks_exact(4).enumerate() {
                        tail[index] = u32::from_le_bytes(chunk.try_into().ok()?);
                    }
                    let prompt = payload.get(tail_end..)?;
                    Some(crate::ai::lumen_service::prompt_submit(
                        vm_id,
                        arg0,
                        &tail[..tail_len],
                        prompt,
                    ))
                })
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_PROMPT_SUBMIT_WITH_NO_ARGUMENT_TOOL_V1 => {
            let rc = request_payload(vm_id, req_len)
                .and_then(|payload| {
                    let tail_len = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?) as usize;
                    let tool_name_len =
                        u32::from_le_bytes(payload.get(4..8)?.try_into().ok()?) as usize;
                    if tail_len > 2 || tool_name_len == 0 {
                        return None;
                    }
                    let tail_end = 8usize.checked_add(tail_len.checked_mul(4)?)?;
                    let tool_name_end = tail_end.checked_add(tool_name_len)?;
                    let tail_bytes = payload.get(8..tail_end)?;
                    let tool_name = payload.get(tail_end..tool_name_end)?;
                    let prompt = payload.get(tool_name_end..)?;
                    let mut tail = [0u32; 2];
                    for (index, chunk) in tail_bytes.chunks_exact(4).enumerate() {
                        tail[index] = u32::from_le_bytes(chunk.try_into().ok()?);
                    }
                    Some(crate::ai::lumen_service::prompt_submit_with_no_argument_tool(
                        vm_id,
                        arg0,
                        &tail[..tail_len],
                        prompt,
                        tool_name,
                    ))
                })
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_TOOL_RESULT_SUBMIT => {
            let rc = request_payload(vm_id, req_len)
                .and_then(|payload| {
                    let tail_len = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?) as usize;
                    if tail_len == 0 || tail_len > 2 {
                        return None;
                    }
                    let tail_end = 4usize.checked_add(tail_len.checked_mul(4)?)?;
                    let tail_bytes = payload.get(4..tail_end)?;
                    let mut tail = [0u32; 2];
                    for (index, chunk) in tail_bytes.chunks_exact(4).enumerate() {
                        tail[index] = u32::from_le_bytes(chunk.try_into().ok()?);
                    }
                    let result = payload.get(tail_end..)?;
                    Some(crate::ai::lumen_service::tool_result_submit(
                        vm_id,
                        arg0,
                        &tail[..tail_len],
                        result,
                    ))
                })
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_STATUS => {
            if let Some(status) = crate::ai::lumen_service::status(vm_id) {
                write_record_response(vm_id, seq, 0, &status);
            } else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_REPLY_READ => {
            let Some(page) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let cap = (arg0 as usize).min(PAYLOAD_CAP);
            let rc = unsafe {
                crate::ai::lumen_service::reply_read(vm_id, &mut (&mut (*page).payload)[..cap])
            };
            let len = usize::try_from(rc).unwrap_or(0).min(cap);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_CHECKPOINT_REQUEST => {
            let rc = crate::ai::lumen_service::checkpoint_request(vm_id);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_CHECKPOINT_READ => {
            let Some(page) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let cap = (arg1 as usize).min(PAYLOAD_CAP);
            let rc = unsafe {
                crate::ai::lumen_service::checkpoint_read(
                    vm_id,
                    arg0 as usize,
                    &mut (&mut (*page).payload)[..cap],
                )
            };
            let len = usize::try_from(rc).unwrap_or(0).min(cap);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_RESTORE_BEGIN => {
            let rc = crate::ai::lumen_service::restore_begin(vm_id, arg0 as usize);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_RESTORE_WRITE => {
            let rc = request_payload(vm_id, req_len)
                .map(|data| crate::ai::lumen_service::restore_write(vm_id, arg0 as usize, data))
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_RESTORE_COMMIT => {
            let rc = crate::ai::lumen_service::restore_commit(vm_id);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LUMEN_CLOSE => {
            let rc = crate::ai::lumen_service::close(vm_id);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SPIRIT_EMOTION_PLAY => {
            let rc = request_payload(vm_id, req_len)
                .and_then(|idea| core::str::from_utf8(idea).ok())
                .map(|idea| {
                    crate::spirit::enqueue_presentation_word(idea)
                        .map(|_| 0)
                        .unwrap_or(-5)
                })
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SPIRIT_CONTEXTUAL_PLAY_V1 => {
            let rc = request_payload(vm_id, req_len)
                .map(crate::ai::spirit_abi::spirit_contextual_play)
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SPIRIT_RESPONSE_PRESENT => {
            let rc = request_payload(vm_id, req_len)
                .map(|text| crate::ai::lumen_service::spirit_response_present(vm_id, arg0, text))
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SPIRIT_TEXT_PRESENT_SILENT => {
            let rc = request_payload(vm_id, req_len)
                .map(|text| crate::ai::spirit_abi::spirit_text_present_silent(arg0, text))
                .unwrap_or(-3);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SPIRIT_MOVE => {
            let x = f32::from_bits(arg0 as u32);
            let y = f32::from_bits(arg1 as u32);
            let rc = crate::ai::spirit_abi::spirit_move(x, y);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SPIRIT_AGENTS_PUBLISH_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::spirit::publish_agent_snapshot_bytes(vm_id, payload);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_DOBBY_UI4_WINDOWS => {
            let Some(page) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let cap = (arg0 as usize).min(PAYLOAD_CAP);
            let rc = unsafe {
                crate::spirit::ui4_interaction::windows(vm_id, &mut (&mut (*page).payload)[..cap])
            };
            let response_len = usize::try_from(rc)
                .ok()
                .filter(|len| *len <= cap)
                .unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, response_len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_DOBBY_UI4_FOCUS => {
            let rc = crate::spirit::ui4_interaction::focus(vm_id, arg0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_DOBBY_UI4_OBSERVE_PREPARE => {
            let rc = crate::spirit::ui4_interaction::observe_prepare(vm_id);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_DOBBY_UI4_OBSERVE_METADATA => {
            let Some(page) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let cap = (arg0 as usize).min(PAYLOAD_CAP);
            let rc = unsafe {
                crate::spirit::ui4_interaction::observe_metadata(vm_id, &mut (&mut (*page).payload)[..cap])
            };
            let response_len = usize::try_from(rc)
                .ok()
                .filter(|len| *len <= cap)
                .unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, response_len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_DOBBY_UI4_OBSERVE_READ => {
            let Some(page) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let cap = (arg1 as usize).min(PAYLOAD_CAP);
            let rc = unsafe {
                crate::spirit::ui4_interaction::observe_read(
                    vm_id,
                    arg0 as usize,
                    &mut (&mut (*page).payload)[..cap],
                )
            };
            let response_len = usize::try_from(rc)
                .ok()
                .filter(|len| *len <= cap)
                .unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, response_len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_DOBBY_UI4_POINTER => {
            let rc = if arg0 >> 32 != 0 || arg1 > u64::from(u32::MAX) {
                crate::spirit::ui4_interaction::ERROR_BAD_INPUT
            } else {
                let x = (arg0 & 0xFFFF) as u16;
                let y = ((arg0 >> 16) & 0xFFFF) as u16;
                crate::spirit::ui4_interaction::pointer(vm_id, x, y, arg1 as u32)
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_DOBBY_UI4_TYPE => {
            let rc = request_payload(vm_id, req_len)
                .map(|text| crate::spirit::ui4_interaction::type_text(vm_id, text))
                .unwrap_or(crate::spirit::ui4_interaction::ERROR_BAD_INPUT);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_DOBBY_UI4_KEY => {
            let rc = u32::try_from(arg0)
                .map(|key| crate::spirit::ui4_interaction::key(vm_id, key))
                .unwrap_or(crate::spirit::ui4_interaction::ERROR_BAD_INPUT);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }

        OP_PING => {
            write_response(vm_id, seq, STATUS_OK, 0xCAFE_BABE, 0);
            DispatchOutcome::Resume
        }
        OP_BP_CPU_COUNT => {
            let count = crate::hv::blueprint_exposed_cpu_count(vm_id);
            write_response(vm_id, seq, STATUS_OK, count as u64, 0);
            DispatchOutcome::Resume
        }
        OP_UNIX_TIME => {
            let t = crate::chronos::best_effort_unix_time_seconds().unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, t, 0);
            DispatchOutcome::Resume
        }
        OP_MONOTONIC_NANOS => {
            let t = crate::chronos::monotonic_nanos();
            write_response(vm_id, seq, STATUS_OK, t, 0);
            DispatchOutcome::Resume
        }
        OP_BP_REL_IMAGE_EXEC_ENABLE | OP_BP_REL_IMAGE_EXEC_DISABLE => {
            let executable = op == OP_BP_REL_IMAGE_EXEC_ENABLE;
            match crate::hv::memory::set_guest_rel_image_exec(
                vm_id,
                arg0,
                arg1 as usize,
                executable,
            ) {
                Ok((start, end)) => {
                    let boundary = if executable {
                        "rel-exec-enable"
                    } else {
                        "rel-exec-disable"
                    };
                    if let Err(error) =
                        crate::hv::vpid::invalidate_active_guest_translations(vm_id, boundary)
                    {
                        crate::hv::hverrorf(format_args!(
                            "blueprint-rel: vm={} stage={} status=fatal reason={} action=stop-vm",
                            vm_id,
                            if executable {
                                "exec-enable"
                            } else {
                                "exec-disable"
                            },
                            error,
                        ));
                        write_response(vm_id, seq, STATUS_BAD_ARG, (-13i64) as u64, 0);
                        return DispatchOutcome::Stop;
                    }
                    hvlogf(format_args!(
                        "blueprint-rel: vm={} stage={} status=ok pages={} gva=0x{:016X}..0x{:016X}",
                        vm_id,
                        if executable {
                            "exec-enable"
                        } else {
                            "exec-disable"
                        },
                        end.saturating_sub(start).div_ceil(4096),
                        start,
                        end,
                    ));
                    write_response(vm_id, seq, STATUS_OK, 0, 0);
                }
                Err(error) => {
                    hvwarnf(format_args!(
                        "blueprint-rel: vm={} stage={} status=error reason={}",
                        vm_id,
                        if executable {
                            "exec-enable"
                        } else {
                            "exec-disable"
                        },
                        error,
                    ));
                    write_response(vm_id, seq, STATUS_OK, (-13i64) as u64, 0);
                }
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_OPEN => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let data = match crate::r::io::vgpu_cabi::broker_open(principal, arg0) {
                Ok(device) => {
                    hvlogf(format_args!(
                        "vgpu-vvideo: vm={} stage=open status=ok capabilities=0x{:X}",
                        vm_id, arg0
                    ));
                    device
                }
                Err(rc) => {
                    hvwarnf(format_args!(
                        "vgpu-vvideo: vm={} stage=open status=error rc={} capabilities=0x{:X}",
                        vm_id, rc, arg0
                    ));
                    (rc as i64) as u64
                }
            };
            write_response(vm_id, seq, STATUS_OK, data, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_CLOSE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = crate::r::io::vgpu_cabi::broker_close(principal, arg0);
            if rc == 0 {
                hvlogf(format_args!("vgpu-vvideo: vm={} stage=close status=ok", vm_id));
            } else {
                hvwarnf(format_args!(
                    "vgpu-vvideo: vm={} stage=close status=error rc={}",
                    vm_id, rc
                ));
            }
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_DEVICE_INFO => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            match crate::r::io::vgpu_cabi::broker_device_info(principal, arg0) {
                Ok(info) => write_record_response(vm_id, seq, 0, &info),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_DEVICE_DIAGNOSTICS => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            match crate::r::io::vgpu_cabi::broker_device_diagnostics(principal, arg0) {
                Ok(diagnostics) => {
                    hvlogf(format_args!(
                        "vgpu-vvideo: vm={} stage=diagnostics status=ok copied_upload_bytes={} flushed_vvideo_bytes={} buffers={} mapping_identity={} mapping_digest=0x{:016X}",
                        vm_id,
                        diagnostics.copied_upload_bytes,
                        diagnostics.flushed_vvideo_bytes,
                        diagnostics.vvideo_buffers,
                        u8::from(
                            diagnostics.flags & v::vgpu::DeviceDiagnostics::FLAG_MAPPING_IDENTITY
                                != 0
                        ),
                        diagnostics.mapping_digest,
                    ));
                    write_record_response(vm_id, seq, 0, &diagnostics)
                }
                Err(rc) => {
                    hvwarnf(format_args!(
                        "vgpu-vvideo: vm={} stage=diagnostics status=error rc={}",
                        vm_id, rc
                    ));
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0)
                }
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_BUFFER_CREATE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let usage = request_payload(vm_id, req_len)
                .and_then(|payload| payload.get(..4))
                .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
            let data = match usage {
                Some(usage) => crate::r::io::vgpu_cabi::broker_buffer_create(
                    principal,
                    arg0,
                    arg1 as usize,
                    usage,
                )
                .unwrap_or_else(|rc| (rc as i64) as u64),
                None => (-22i64) as u64,
            };
            write_response(vm_id, seq, STATUS_OK, data, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_BUFFER_DESTROY => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = crate::r::io::vgpu_cabi::broker_buffer_destroy(principal, arg0, arg1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_BUFFER_WRITE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let request = request_payload(vm_id, req_len);
            let result = request
                .filter(|payload| payload.len() >= 8)
                .map(|payload| {
                    let offset = u64::from_le_bytes([
                        payload[0], payload[1], payload[2], payload[3], payload[4], payload[5],
                        payload[6], payload[7],
                    ]) as usize;
                    crate::r::io::vgpu_cabi::broker_buffer_write(
                        principal,
                        arg0,
                        arg1,
                        offset,
                        &payload[8..],
                    )
                })
                .unwrap_or(Err(-22));
            let data = result
                .map(|count| count as u64)
                .unwrap_or_else(|rc| (rc as i64) as u64);
            write_response(vm_id, seq, STATUS_OK, data, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_BUFFER_READ => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let request = request_payload(vm_id, req_len);
            let parsed = request
                .filter(|payload| payload.len() >= 16)
                .map(|payload| {
                    let offset = u64::from_le_bytes([
                        payload[0], payload[1], payload[2], payload[3], payload[4], payload[5],
                        payload[6], payload[7],
                    ]) as usize;
                    let count = u64::from_le_bytes([
                        payload[8],
                        payload[9],
                        payload[10],
                        payload[11],
                        payload[12],
                        payload[13],
                        payload[14],
                        payload[15],
                    ]) as usize;
                    (offset, count.min(PAYLOAD_CAP))
                });
            let Some((offset, count)) = parsed else {
                write_response(vm_id, seq, STATUS_OK, (-22i64) as u64, 0);
                return DispatchOutcome::Resume;
            };
            let Some(page) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*page).payload)[..count] };
            match crate::r::io::vgpu_cabi::broker_buffer_read(principal, arg0, arg1, offset, out) {
                Ok(got) => write_response(vm_id, seq, STATUS_OK, got as u64, got as u32),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_SCALAR_F32_V1 => {
            let result = request_payload(vm_id, req_len)
                .filter(|p| p.len() == 12)
                .ok_or(-22)
                .and_then(|p| crate::r::io::vgpu_cabi::broker_scalar_f32_v1(
                    crate::gpu::vgpu::Principal::HullGuest(vm_id as u16), arg0, arg1,
                    u32::from_le_bytes(p[0..4].try_into().unwrap()) as usize,
                    u32::from_le_bytes(p[4..8].try_into().unwrap()),
                    u32::from_le_bytes(p[8..12].try_into().unwrap()),
                ));
            match result {
                Ok(bits) => {
                    let Some(page) = host_ptr(vm_id) else {
                        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                        return DispatchOutcome::Resume;
                    };
                    unsafe { (&mut (*page).payload)[..4].copy_from_slice(&bits.to_le_bytes()); }
                    write_response(vm_id, seq, STATUS_OK, 0, 4);
                }
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_FLUX_FLASH_ATTN_F32_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let req = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::FluxFlashAttnF32V1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::FluxFlashAttnF32V1>(),
                    )
                });
            let rc = req
                .map(|req| {
                    crate::r::io::vgpu_cabi::broker_flux_flash_attn_f32_v1(principal, arg0, req)
                })
                .unwrap_or(-22);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_FLUX_Q8_MATMUL_DP4A_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let req = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::FluxQ8MatmulDp4aV1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::FluxQ8MatmulDp4aV1>(),
                    )
                });
            let rc = req
                .map(|req| {
                    crate::r::io::vgpu_cabi::broker_flux_q8_matmul_dp4a_v1(principal, arg0, req)
                })
                .unwrap_or(-22);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_FLUX_CONV3X3_F16_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let req = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::FluxConv3x3F16V1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::FluxConv3x3F16V1>(),
                    )
                });
            let rc = req
                .map(|req| {
                    crate::r::io::vgpu_cabi::broker_flux_conv3x3_f16_v1(principal, arg0, req)
                })
                .unwrap_or(-22);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_FLUX_BATCH_SUBMIT_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let hdr_len = core::mem::size_of::<v::vgpu::FluxBatchSubmitV1>();
            let desc_size = core::mem::size_of::<v::vgpu::FluxComputeDescV1>();
            let res: Result<u64, i32> = match request_payload(vm_id, req_len) {
                Some(payload) if payload.len() >= hdr_len => {
                    let req = unsafe {
                        core::ptr::read_unaligned(
                            payload.as_ptr().cast::<v::vgpu::FluxBatchSubmitV1>(),
                        )
                    };
                    let count = req.desc_count as usize;
                    if count == 0
                        || count > v::vgpu::FLUX_BATCH_MAX_DESCS
                        || payload.len() != hdr_len + count * desc_size
                    {
                        Err(-22)
                    } else {
                        let mut descs = [v::vgpu::FluxComputeDescV1::default();
                            v::vgpu::FLUX_BATCH_MAX_DESCS];
                        for (i, slot) in descs.iter_mut().take(count).enumerate() {
                            *slot = unsafe {
                                core::ptr::read_unaligned(
                                    payload
                                        .as_ptr()
                                        .add(hdr_len + i * desc_size)
                                        .cast::<v::vgpu::FluxComputeDescV1>(),
                                )
                            };
                        }
                        crate::r::io::vgpu_cabi::broker_flux_batch_submit_v1(
                            principal,
                            arg0,
                            req,
                            &descs[..count],
                        )
                    }
                }
                _ => Err(-22),
            };
            let data = match res {
                Ok(batch_seq) => batch_seq,
                Err(rc) => (rc as i64) as u64,
            };
            write_response(vm_id, seq, STATUS_OK, data, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_FLUX_BATCH_POLL_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let req = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::FluxBatchPollV1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::FluxBatchPollV1>(),
                    )
                });
            let rc = match req {
                Some(req) => {
                    match crate::r::io::vgpu_cabi::broker_flux_batch_poll_v1(principal, arg0, req) {
                        Ok(status) => status as i32,
                        Err(e) => e,
                    }
                }
                None => -22,
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_BUFFER_INFO => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            match crate::r::io::vgpu_cabi::broker_buffer_info(principal, arg0, arg1) {
                Ok(info) => write_record_response(vm_id, seq, 0, &info),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_SURFACE_ACQUIRE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            match crate::r::io::vgpu_cabi::broker_ui4_surface_acquire(principal, arg0, arg1 as u32)
            {
                Ok(info) => write_record_response(vm_id, seq, 0, &info),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_SURFACE_DISCARD => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = crate::r::io::vgpu_cabi::broker_ui4_surface_discard(principal, arg0, arg1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_SURFACE_CLEAR_SUBMIT => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let parsed = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() >= 12)
                .map(|payload| {
                    let surface = u64::from_le_bytes(payload[..8].try_into().unwrap());
                    let rgba = u32::from_le_bytes(payload[8..12].try_into().unwrap());
                    (surface, rgba)
                });
            let result = parsed.ok_or(-22).and_then(|(surface, rgba)| {
                crate::r::io::vgpu_cabi::broker_ui4_surface_clear_submit(
                    principal, arg0, arg1, surface, rgba,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_SHADER_MODULE_CREATE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let data = crate::r::io::vgpu_cabi::broker_shader_module_create(principal, arg0, arg1)
                .unwrap_or_else(|rc| (rc as i64) as u64);
            write_response(vm_id, seq, STATUS_OK, data, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_SHADER_MODULE_DESTROY => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = crate::r::io::vgpu_cabi::broker_shader_module_destroy(principal, arg0, arg1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RENDER_PIPELINE_CREATE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let parsed = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() == 8)
                .map(|payload| {
                    (
                        u32::from_le_bytes(payload[..4].try_into().unwrap()),
                        u32::from_le_bytes(payload[4..].try_into().unwrap()),
                    )
                });
            let data = parsed
                .ok_or(-22)
                .and_then(|(stride, position)| {
                    crate::r::io::vgpu_cabi::broker_render_pipeline_create(
                        principal, arg0, arg1, stride, position,
                    )
                })
                .unwrap_or_else(|rc| (rc as i64) as u64);
            write_response(vm_id, seq, STATUS_OK, data, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RENDER_PIPELINE_DESTROY => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = crate::r::io::vgpu_cabi::broker_render_pipeline_destroy(principal, arg0, arg1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_EMOMODEL_SKIN_CREATE_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = request_payload(vm_id, req_len).ok_or(-22).and_then(|payload| {
                crate::r::io::vgpu_emomodel_skin::broker_emomodel_skin_create(principal, arg0, arg1, payload)
            }).err().unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_EMOMODEL_SKIN_SUBMIT_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let result = request_payload(vm_id, req_len).ok_or(-22).and_then(|payload| {
                crate::r::io::vgpu_emomodel_skin::broker_emomodel_skin_submit(principal, arg0, arg1, payload)
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_EMOMODEL_SKIN_DESTROY_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = crate::r::io::vgpu_emomodel_skin::broker_emomodel_skin_destroy(principal, arg0, arg1)
                .err().unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_EMOMODEL_LIVE_SKIN_CREATE_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = request_payload(vm_id, req_len).ok_or(-22).and_then(|payload| {
                crate::r::io::vgpu_emomodel_skin::broker_emomodel_live_skin_create(principal, arg0, arg1, payload)
            }).err().unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_EMOMODEL_LIVE_SKIN_SUBMIT_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let result = request_payload(vm_id, req_len).ok_or(-22).and_then(|payload| {
                crate::r::io::vgpu_emomodel_skin::broker_emomodel_live_skin_submit(principal, arg0, arg1, payload)
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_INDEXED_SUBMIT => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let draw = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() == core::mem::size_of::<v::vgpu::IndexedDraw>())
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(payload.as_ptr().cast::<v::vgpu::IndexedDraw>())
                });
            let result = draw.ok_or(-22).and_then(|draw| {
                crate::r::io::vgpu_cabi::broker_ui4_indexed_submit(principal, arg0, arg1, draw)
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let batch = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::IndexedDrawBatch>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(payload.as_ptr().cast::<v::vgpu::IndexedDrawBatch>())
                });
            let result = batch.ok_or(-22).and_then(|batch| {
                crate::r::io::vgpu_cabi::broker_ui4_indexed_batch_submit(
                    principal, arg0, arg1, batch,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_OFFSCREEN_INDEXED_DRAW_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let request = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::OffscreenIndexedDrawV1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::OffscreenIndexedDrawV1>(),
                    )
                });
            let result = request.ok_or(-22).and_then(|request| {
                crate::r::io::vgpu_cabi::broker_offscreen_indexed_draw_v1(
                    principal, arg0, arg1, request,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_OFFSCREEN_INDEXED_BATCH_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let batch = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::OffscreenIndexedBatchV1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::OffscreenIndexedBatchV1>(),
                    )
                });
            let result = batch.ok_or(-22).and_then(|batch| {
                crate::r::io::vgpu_cabi::broker_offscreen_indexed_batch_v1(
                    principal, arg0, arg1, batch,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT_V2 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let batch = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::IndexedDrawBatchV2>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::IndexedDrawBatchV2>(),
                    )
                });
            let result = batch.ok_or(-22).and_then(|batch| {
                crate::r::io::vgpu_cabi::broker_ui4_indexed_batch_submit_v2(
                    principal, arg0, arg1, batch,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_SHINGLE_FLOOR_SUBMIT_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let request = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len()
                        == core::mem::size_of::<v::vgpu::ShingleFloorSubmitRequestV1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::ShingleFloorSubmitRequestV1>(),
                    )
                });
            let result = request.ok_or(-22).and_then(|request| {
                crate::r::io::vgpu_cabi::broker_ui4_shingle_floor_submit_v1(
                    principal, arg0, arg1, request,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_SHINGLE_FLOOR_SUBMIT_V2 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let request = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len()
                        == core::mem::size_of::<v::vgpu::ShingleFloorSubmitRequestV2>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::ShingleFloorSubmitRequestV2>(),
                    )
                });
            let result = request.ok_or(-22).and_then(|request| {
                crate::r::io::vgpu_cabi::broker_ui4_shingle_floor_submit_v2(
                    principal, arg0, arg1, request,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_UI4_PREPARED_RASTER_BATCH_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let batch = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::PreparedRasterBatchV1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::PreparedRasterBatchV1>(),
                    )
                });
            let result = batch.ok_or(-22).and_then(|batch| {
                crate::r::io::vgpu_cabi::broker_ui4_prepared_raster_batch_v1(
                    principal, arg0, arg1, batch,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RETAINED_MESH_CREATE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let descriptor = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::RetainedMeshDescriptor>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::RetainedMeshDescriptor>(),
                    )
                });
            let result = descriptor.ok_or(-22).and_then(|descriptor| {
                crate::r::io::vgpu_cabi::broker_retained_mesh_create(principal, arg0, descriptor)
            });
            match result {
                Ok(mesh) => write_response(vm_id, seq, STATUS_OK, mesh, 0),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RETAINED_MESH_DESTROY => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = crate::r::io::vgpu_cabi::broker_retained_mesh_destroy(principal, arg0, arg1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RETAINED_FRAME_SUBMIT => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let submit = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::RetainedFrameSubmit>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::RetainedFrameSubmit>(),
                    )
                });
            let result = submit.ok_or(-22).and_then(|submit| {
                crate::r::io::vgpu_cabi::broker_retained_frame_submit(principal, arg0, arg1, submit)
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V2 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let submit = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::RetainedFrameSubmitV2>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::RetainedFrameSubmitV2>(),
                    )
                });
            let result = submit.ok_or(-22).and_then(|submit| {
                crate::r::io::vgpu_cabi::broker_retained_frame_submit_v2(
                    principal, arg0, arg1, submit,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V3 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let submit = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::RetainedFrameSubmitV3>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::RetainedFrameSubmitV3>(),
                    )
                });
            let result = submit.ok_or(-22).and_then(|submit| {
                crate::r::io::vgpu_cabi::broker_retained_frame_submit_v3(
                    principal, arg0, arg1, submit,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V4 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let submit = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::RetainedFrameSubmitV4>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::RetainedFrameSubmitV4>(),
                    )
                });
            let result = submit.ok_or(-22).and_then(|submit| {
                crate::r::io::vgpu_cabi::broker_retained_frame_submit_v4(
                    principal, arg0, arg1, submit,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_RETAINED_TEXTURED_FRAME_V1 => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let submit = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vgpu::RetainedTexturedFrameV1>()
                })
                .map(|payload| unsafe {
                    core::ptr::read_unaligned(
                        payload.as_ptr().cast::<v::vgpu::RetainedTexturedFrameV1>(),
                    )
                });
            let result = submit.ok_or(-22).and_then(|submit| {
                crate::r::io::vgpu_cabi::broker_retained_textured_frame_v1(
                    principal, arg0, arg1, submit,
                )
            });
            match result {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_QUEUE_CREATE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let data =
                match crate::r::io::vgpu_cabi::broker_queue_create(principal, arg0, arg1 as u32) {
                    Ok(queue) => {
                        hvlogf(format_args!(
                            "vgpu-vvideo: vm={} stage=queue-create status=ok class={}",
                            vm_id, arg1
                        ));
                        queue
                    }
                    Err(rc) => {
                        hvwarnf(format_args!(
                            "vgpu-vvideo: vm={} stage=queue-create status=error rc={} class={}",
                            vm_id, rc, arg1
                        ));
                        (rc as i64) as u64
                    }
                };
            write_response(vm_id, seq, STATUS_OK, data, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_QUEUE_DESTROY => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let rc = crate::r::io::vgpu_cabi::broker_queue_destroy(principal, arg0, arg1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_SUBMIT_CONTROL_NOP => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            match crate::r::io::vgpu_cabi::broker_submit_control_nop(principal, arg0, arg1) {
                Ok(point) => write_record_response(vm_id, seq, 0, &point),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_TIMELINE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            match crate::r::io::vgpu_cabi::broker_timeline(principal, arg0, arg1) {
                Ok(status) => write_record_response(vm_id, seq, 0, &status),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_WAIT => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let value = request_payload(vm_id, req_len)
                .and_then(|payload| payload.get(..8))
                .map(|bytes| {
                    u64::from_le_bytes([
                        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
                        bytes[7],
                    ])
                });
            let rc = value
                .map(|value| crate::r::io::vgpu_cabi::broker_wait(principal, arg0, arg1, value))
                .unwrap_or(-22);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_VVIDEO_CREATE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let parsed = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() >= 12)
                .and_then(|payload| {
                    let bytes = u64::from_le_bytes(payload[..8].try_into().ok()?);
                    let bytes = usize::try_from(bytes).ok()?;
                    let usage = u32::from_le_bytes(payload[8..12].try_into().ok()?);
                    Some((bytes, usage))
                });
            let data = match parsed {
                Some((bytes, usage)) => match crate::r::io::vgpu_cabi::broker_vvideo_create(
                    principal, arg0, arg1, bytes, usage,
                ) {
                    Ok(buffer) => {
                        hvlogf(format_args!(
                            "vgpu-vvideo: vm={} stage=map status=ok bytes={} pages={} usage=0x{:X}",
                            vm_id,
                            bytes,
                            bytes.div_ceil(4096),
                            usage
                        ));
                        buffer
                    }
                    Err(rc) => {
                        hvwarnf(format_args!(
                            "vgpu-vvideo: vm={} stage=map status=error rc={} bytes={} usage=0x{:X}",
                            vm_id, rc, bytes, usage
                        ));
                        (rc as i64) as u64
                    }
                },
                None => {
                    hvwarnf(format_args!(
                        "vgpu-vvideo: vm={} stage=map status=error rc=-22 reason=bad-request",
                        vm_id
                    ));
                    (-22i64) as u64
                }
            };
            write_response(vm_id, seq, STATUS_OK, data, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VGPU_VVIDEO_FLUSH | OP_BP_VGPU_VVIDEO_INVALIDATE => {
            let principal = crate::gpu::vgpu::Principal::HullGuest(vm_id as u16);
            let parsed = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() >= 16)
                .and_then(|payload| {
                    let offset =
                        usize::try_from(u64::from_le_bytes(payload[..8].try_into().ok()?)).ok()?;
                    let bytes =
                        usize::try_from(u64::from_le_bytes(payload[8..16].try_into().ok()?))
                            .ok()?;
                    Some((offset, bytes))
                });
            let rc = parsed
                .map(|(offset, bytes)| {
                    if op == OP_BP_VGPU_VVIDEO_FLUSH {
                        crate::r::io::vgpu_cabi::broker_vvideo_flush(
                            principal, arg0, arg1, offset, bytes,
                        )
                    } else {
                        crate::r::io::vgpu_cabi::broker_vvideo_invalidate(
                            principal, arg0, arg1, offset, bytes,
                        )
                    }
                })
                .unwrap_or(-22);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SOLARA_FRAME_OPEN => {
            let (x, y) = unpack_i32_pair(arg0);
            let (width, height) = unpack_u32_pair(arg1);
            let window =
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_solara_frame_open(x, y, width, height);
            write_response(vm_id, seq, STATUS_OK, window as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SOLARA_FRAME_BEGIN => {
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_solara_frame_begin(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_CONTEXT_MENU_REGISTER => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(header) = payload.get(..4) else {
                write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            };
            let entry_count =
                u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
            if entry_count > 16 {
                write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let mut offset = 4usize;
            let mut entries = alloc::vec::Vec::with_capacity(entry_count);
            for _ in 0..entry_count {
                let Some(entry_header) = payload.get(offset..offset.saturating_add(12)) else {
                    write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                    return DispatchOutcome::Resume;
                };
                let action_id = u32::from_le_bytes([
                    entry_header[0],
                    entry_header[1],
                    entry_header[2],
                    entry_header[3],
                ]);
                let enabled = u32::from_le_bytes([
                    entry_header[4],
                    entry_header[5],
                    entry_header[6],
                    entry_header[7],
                ]);
                let label_len = u32::from_le_bytes([
                    entry_header[8],
                    entry_header[9],
                    entry_header[10],
                    entry_header[11],
                ]) as usize;
                offset = offset.saturating_add(12);
                let Some(label) = payload.get(offset..offset.saturating_add(label_len)) else {
                    write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                    return DispatchOutcome::Resume;
                };
                entries.push(crate::ui4::blueprint_ui4::TrueosUi4ContextMenuEntry {
                    label_ptr: label.as_ptr(),
                    label_len,
                    action_id,
                    enabled,
                });
                offset = offset.saturating_add(label_len);
            }
            if offset != payload.len() {
                write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let rc = unsafe {
                if arg0 >> 32 == 1 {
                    crate::ui4::blueprint_ui4::trueos_cabi_ui4_context_menu_dynamic_v2(
                        arg0 as u32,
                        arg1,
                        entries.as_ptr(),
                        entries.len(),
                    )
                } else if arg0 >> 32 == 0 && arg1 == 0 {
                    crate::ui4::blueprint_ui4::trueos_cabi_ui4_context_menu_register(
                        arg0 as u32,
                        entries.as_ptr(),
                        entries.len(),
                    )
                } else {
                    -1
                }
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_CONTEXT_MENU_EVENT_TAKE => {
            if arg1 == 1 {
                let mut event = crate::ui4::blueprint_ui4::TrueosUi4ContextMenuEventV2::default();
                let rc = unsafe {
                    crate::ui4::blueprint_ui4::trueos_cabi_ui4_context_menu_event_take_v2(
                        arg0 as u32,
                        &mut event,
                    )
                };
                if rc == 0 {
                    write_control_record_response(vm_id, seq, 0, &event);
                } else {
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                }
                return DispatchOutcome::Resume;
            }
            if arg1 != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let mut event = crate::ui4::blueprint_ui4::TrueosUi4ContextMenuEvent::default();
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_context_menu_event_take(
                    arg0 as u32,
                    &mut event,
                )
            };
            if rc == 0 {
                write_control_record_response(vm_id, seq, 0, &event);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SOLARA_FRAME_PUBLISH => {
            if arg0 >> 32 > 1 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(extent) = payload.get(..8) else {
                write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            };
            let width = u32::from_le_bytes([extent[0], extent[1], extent[2], extent[3]]);
            let height = u32::from_le_bytes([extent[4], extent[5], extent[6], extent[7]]);
            let (x, y) = unpack_u32_pair(arg1);
            if arg0 & trueos_vm::vmcall::UI4_SCENE_TRACK_PUBLICATION_V1 != 0 {
                let mut serial = 0;
                let rc = unsafe {
                    crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_publish_tracked_v1(
                        arg0 as u32, x, y, width, height, &mut serial,
                    )
                };
                if rc == 0 {
                    write_record_response(vm_id, seq, 0, &serial);
                } else {
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                }
                return DispatchOutcome::Resume;
            }
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_solara_frame_publish(
                arg0 as u32,
                x,
                y,
                width,
                height,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_COMPUTE_FRAME_PUBLISH => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(extent) = payload.get(..8) else {
                write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            };
            let width = u32::from_le_bytes([extent[0], extent[1], extent[2], extent[3]]);
            let height = u32::from_le_bytes([extent[4], extent[5], extent[6], extent[7]]);
            let (x, y) = unpack_u32_pair(arg1);
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_compute_frame_publish(
                arg0 as u32,
                x,
                y,
                width,
                height,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SOLARA_FRAME_CLOSE => {
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_solara_frame_close_requested(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SKYBOX_UPLOAD_BEGIN => {
            let (width, height) = unpack_u32_pair(arg1);
            let rc = crate::ui4::blueprint_ui4::begin_skybox_rgb565_upload(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                width,
                height,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SKYBOX_REGISTER_KERNEL => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_skybox_register_kernel(
                    arg0 as u32,
                    (arg0 >> 32) as u32,
                    arg1 as u32,
                    payload.as_ptr(),
                    payload.len(),
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SKYBOX_UPLOAD_CHUNK => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::ui4::blueprint_ui4::write_skybox_rgb565_upload_chunk(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                arg1 as usize,
                payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SKYBOX_UPLOAD_FINISH => {
            let rc = crate::ui4::blueprint_ui4::finish_skybox_rgb565_upload(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SKYBOX_RENDER => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let mut words = [0u32; 15];
            if payload.len() != words.len() * core::mem::size_of::<u32>() {
                write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            for (word, bytes) in words.iter_mut().zip(payload.chunks_exact(4)) {
                *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            }
            let params = crate::ui4::blueprint_ui4::TrueosUi4SkyboxRenderParams {
                right_x: f32::from_bits(words[0]),
                right_y: f32::from_bits(words[1]),
                right_z: f32::from_bits(words[2]),
                up_x: f32::from_bits(words[3]),
                up_y: f32::from_bits(words[4]),
                up_z: f32::from_bits(words[5]),
                forward_x: f32::from_bits(words[6]),
                forward_y: f32::from_bits(words[7]),
                forward_z: f32::from_bits(words[8]),
                aspect_tan_half_fov_y: f32::from_bits(words[9]),
                tan_half_fov_y: f32::from_bits(words[10]),
                rect_x: words[11],
                rect_y: words[12],
                rect_width: words[13],
                rect_height: words[14],
            };
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_skybox_render_rgb565(
                    arg0 as u32,
                    &params,
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_PARTICLE_CRAFT_RENDER => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let mut words = [0u32; 16];
            if payload.len() != words.len() * core::mem::size_of::<u32>() {
                write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            for (word, bytes) in words.iter_mut().zip(payload.chunks_exact(4)) {
                *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            }
            let params = crate::ui4::blueprint_ui4::TrueosUi4ParticleCraftParamsV1 {
                version: words[0],
                flags: words[1],
                seed: words[2],
                active_count: words[3],
                dt_seconds: f32::from_bits(words[4]),
                time_seconds: f32::from_bits(words[5]),
                emitter_x: f32::from_bits(words[6]),
                emitter_y: f32::from_bits(words[7]),
                attractor_x: f32::from_bits(words[8]),
                attractor_y: f32::from_bits(words[9]),
                attraction: f32::from_bits(words[10]),
                swirl: f32::from_bits(words[11]),
                gravity_x: f32::from_bits(words[12]),
                gravity_y: f32::from_bits(words[13]),
                drag: f32::from_bits(words[14]),
                intensity: f32::from_bits(words[15]),
            };
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_particle_craft_render(
                    arg0 as u32,
                    &params,
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        trueos_vm::vmcall::OP_BP_LILYVFX_BACKGROUND_V1 => {
            use crate::r::lilyvfx_cabi::{self, CHUNK_BYTES, CONTROL_BYTES};

            const _: () = assert!(CHUNK_BYTES <= PAYLOAD_CAP);
            let Some(page) = host_ptr(vm_id) else {
                return DispatchOutcome::Resume;
            };
            let result = match (arg0, arg1, req_len as usize) {
                (0, 0, CONTROL_BYTES) => {
                    // The first image chunk overwrites the request on success.
                    let mut controls = [0u8; CONTROL_BYTES];
                    controls.copy_from_slice(unsafe { &(&(*page).payload)[..CONTROL_BYTES] });
                    let head = unsafe { &mut (&mut (*page).payload)[..CHUNK_BYTES] };
                    lilyvfx_cabi::capture_guest(vm_id, &controls, head)
                }
                (1, ticket, 0) => {
                    let tail = unsafe { &mut (&mut (*page).payload)[..CHUNK_BYTES] };
                    lilyvfx_cabi::finish_guest(vm_id, ticket, tail).map(|()| 0)
                }
                _ => Err(-22),
            };
            match result {
                Ok(data) => write_response(vm_id, seq, STATUS_OK, data, CHUNK_BYTES as u32),
                Err(error) => write_response(vm_id, seq, STATUS_OK, error as i64 as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_MATRIX_COMPUTE_V1 => {
            if arg0 == 1 && arg1 == 0 && req_len == 0 {
                write_response(vm_id, seq, STATUS_OK, u64::from(crate::r::matrix_cabi::capacity()), 0);
                return DispatchOutcome::Resume;
            }
            let result = if arg0 != 0 || arg1 != 0 { Err(-22) } else {
                request_payload(vm_id, req_len).ok_or(-22).and_then(crate::r::matrix_cabi::compute_wire)
            };
            match result {
                Ok(output) => {
                    let Some(page) = host_ptr(vm_id) else {
                        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                        return DispatchOutcome::Resume;
                    };
                    unsafe { (&mut (*page).payload)[..output.len()].copy_from_slice(&output); }
                    write_response(vm_id, seq, STATUS_OK, 0, output.len() as u32);
                }
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_NATIVE_COMPUTE_UPLOAD_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::ui4::blueprint_ui4::native_compute_api::upload_chunk(
                crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32,
                arg1 as usize, (arg0 >> 32) as usize, payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_NATIVE_COMPUTE_FIELDS_UPLOAD_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::ui4::blueprint_ui4::native_compute_api::fields_upload_chunk(
                crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32,
                arg1 as usize, (arg0 >> 32) as usize, payload);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_NATIVE_COMPUTE_FIELDS_RENDER_V1 => {
            let rc = if req_len != 0 { -22 } else {
                crate::ui4::blueprint_ui4::native_compute_api::fields_render(
                    crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32)
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_NATIVE_COMPUTE_DISPATCH_V1 => {
            let result = request_payload(vm_id, req_len).ok_or(-22).and_then(|payload|
                crate::ui4::blueprint_ui4::native_compute_api::dispatch_wire(
                    crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32, payload));
            match result {
                Ok(lanes) => {
                    let Some(page) = host_ptr(vm_id) else {
                        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                        return DispatchOutcome::Resume;
                    };
                    for (i, value) in lanes.iter().enumerate() {
                        unsafe { (&mut (*page).payload)[4*i..4*i+4].copy_from_slice(&value.to_le_bytes()); }
                    }
                    write_response(vm_id, seq, STATUS_OK, 0, 32);
                }
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_NATIVE_COMPUTE_RENDER_V1 | OP_BP_UI4_NATIVE_COMPUTE_RENDER_V2 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let render = if op == OP_BP_UI4_NATIVE_COMPUTE_RENDER_V2 {
                crate::ui4::blueprint_ui4::native_compute_api::render_uniforms_wire
            } else {
                crate::ui4::blueprint_ui4::native_compute_api::render_wire
            };
            let rc = render(
                crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32, payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SHADERTOY_UPLOAD_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::ui4::blueprint_ui4::write_shadertoy_package_chunk(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                arg1 as u32,
                (arg1 >> 32) as usize,
                (arg0 >> 32) as usize,
                payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SHADERTOY_RENDER => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::ui4::blueprint_ui4::render_shadertoy_wire(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_WRITE_OPAQUE_RGBA8 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::ui4::blueprint_ui4::write_opaque_rgba8_chunk(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                arg1 as usize,
                payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_ENABLE_COLLAPSE_V1 => {
            if req_len != 0 || arg1 > 1 || arg0 > u32::MAX as u64 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let owner = crate::ui4::WindowOwner::Vm(vm_id);
            let rc = if arg1 == 0 {
                crate::ui4::blueprint_ui4::collapse_api::finish(owner, arg0 as u32)
            } else {
                crate::ui4::blueprint_ui4::collapse_api::collapse(owner, arg0 as u32)
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_PRIMARY_ACTIVATION => {
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_primary_activation(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_GET_POSITION => {
            let mut xy = [0i32; 2];
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_get_position(
                    arg0 as u32,
                    xy.as_mut_ptr(),
                )
            };
            if rc == 0 {
                write_record_response(vm_id, seq, 0, &xy);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_SET_POSITION => {
            let (x, y) = unpack_i32_pair(arg1);
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_set_position(
                arg0 as u32,
                x,
                y,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SET_DISPLAY_BOTTOM_COLOR => {
            let rc = if arg0 > u32::MAX as u64 || arg1 > 0x00ff_ffff {
                -1 // Match the scene ABI's invalid-argument status; never truncate RGB.
            } else {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_set_display_bottom_color(
                    arg0 as u32,
                    arg1 as u32,
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        trueos_vm::vmcall::OP_BP_UI4_SCENE_GET_DISPLAY_BOTTOM_COLOR => {
            let rc = if arg0 > u32::MAX as u64 || arg1 != 0 || req_len != 0 {
                -1
            } else {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_get_display_bottom_color(arg0 as u32)
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        trueos_vm::vmcall::OP_BP_UI4_SCENE_SET_DISPLAY_GAMMA_RAMP => {
            const GAMMA_RAMP_BYTES: usize = 3 * 256 * 2;
            let rc = if arg0 > u32::MAX as u64 || req_len as usize != GAMMA_RAMP_BYTES {
                -1
            } else if let Some(payload) = request_payload(vm_id, req_len) {
                let mut ramp = [0u16; 3 * 256];
                for (word, bytes) in ramp.iter_mut().zip(payload.chunks_exact(2)) {
                    *word = u16::from_le_bytes([bytes[0], bytes[1]]);
                }
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_set_display_gamma_ramp(
                    arg0 as u32,
                    ramp.as_ptr(),
                )
            } else {
                -1
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        trueos_vm::vmcall::OP_BP_UI4_SCENE_DISPLAY_FADE => {
            let amount = arg1 as i64;
            let rc = if arg0 > u32::MAX as u64 || !(-65535..=65535).contains(&amount) || req_len != 0 {
                -1
            } else {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_display_fade_v1(arg0 as u32, amount as i32)
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_SET_OPACITY => {
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_set_opacity(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_SET_ARC => {
            let rc = if arg0 > u32::MAX as u64 || arg1 > u32::MAX as u64 {
                -1
            } else {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_set_arc(
                    arg0 as u32,
                    arg1 as u32,
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_SET_HIT_TESTABLE => {
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_set_hit_testable(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_SET_ESCAPE_KEY_ACTION => {
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_set_escape_key_action(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_RESIZE => {
            let (width, height) = unpack_u32_pair(arg1);
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_resize(
                arg0 as u32,
                width,
                height,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_OPEN_LAYERED_V1 => {
            let (x, y) = unpack_i32_pair(arg0);
            let (width, height) = unpack_u32_pair(arg1);
            let window = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() == 4)
                .map(|payload| {
                    crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_open_layered_v1(
                        x,
                        y,
                        width,
                        height,
                        u32::from_le_bytes(payload.try_into().unwrap()),
                    )
                })
                .unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, window as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_WINIT_FRAME_OPEN_V1 => {
            let (x, y) = unpack_i32_pair(arg0);
            let (width, height) = unpack_u32_pair(arg1);
            let window = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() == 4)
                .map(|payload| {
                    crate::ui4::blueprint_ui4::trueos_cabi_ui4_winit_frame_open_v1(
                        x,
                        y,
                        width,
                        height,
                        u32::from_le_bytes(payload.try_into().unwrap()),
                    )
                })
                .unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, window as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_WINIT_FRAME_OPEN_SCALED_V1 => {
            let (x, y) = unpack_i32_pair(arg0);
            let (width, height) = unpack_u32_pair(arg1);
            let window = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() == 8)
                .map(|payload| {
                    crate::ui4::blueprint_ui4::trueos_cabi_ui4_winit_frame_open_scaled_v1(
                        x,
                        y,
                        width,
                        height,
                        u32::from_le_bytes(payload[..4].try_into().unwrap()),
                        u32::from_le_bytes(payload[4..].try_into().unwrap()),
                    )
                })
                .unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, window as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_LAYER_V1 => {
            let target = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_layer_v1(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, target as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_OPEN_STREAMING => {
            let (x, y) = unpack_i32_pair(arg0);
            let (width, height) = unpack_u32_pair(arg1);
            let window = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_open_streaming(
                x, y, width, height,
            );
            write_response(vm_id, seq, STATUS_OK, window as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_OPEN_VISUAL => {
            let (x, y) = unpack_i32_pair(arg0);
            let (width, height) = unpack_u32_pair(arg1);
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            if payload.len() != core::mem::size_of::<u32>() {
                write_response(vm_id, seq, STATUS_OK, 0, 0);
                return DispatchOutcome::Resume;
            }
            let target_hz = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
            let window = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_open_visual(
                x, y, width, height, target_hz,
            );
            write_response(vm_id, seq, STATUS_OK, window as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_OPEN_IMMUTABLE => {
            let (x, y) = unpack_i32_pair(arg0);
            let (width, height) = unpack_u32_pair(arg1);
            let window = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_open_immutable(
                x, y, width, height,
            );
            write_response(vm_id, seq, STATUS_OK, window as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SPRITE_UPLOAD_BEGIN => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            if payload.len() != 8 {
                write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let width = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
            let height = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let rc = crate::ui4::blueprint_ui4::begin_sprite_rgba8_upload(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                arg1 as u32,
                width,
                height,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SPRITE_UPLOAD_CHUNK => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let sprite_id = (arg1 >> 32) as u32;
            let offset = arg1 as u32 as usize;
            let rc = crate::ui4::blueprint_ui4::write_sprite_rgba8_upload_chunk(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                sprite_id,
                offset,
                payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SPRITE_UPLOAD_FINISH => {
            let rc = crate::ui4::blueprint_ui4::finish_sprite_rgba8_upload(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SPRITE_FRAME_BEGIN_REGION_V1 => {
            let rc = request_payload(vm_id, req_len)
                .filter(|payload| payload.len() == 16)
                .map(|payload| {
                    let value = |i| u32::from_le_bytes(payload[i..i + 4].try_into().unwrap());
                    crate::ui4::blueprint_ui4::begin_blueprint_sprite_region(
                        crate::ui4::WindowOwner::Vm(vm_id),
                        arg0 as u32,
                        crate::ui4::DamageRect {
                            x: value(0), y: value(4), width: value(8), height: value(12),
                        },
                    )
                })
                .unwrap_or(crate::ui4::blueprint_ui4::ERROR_INVALID);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SPRITE_FRAME_BEGIN => {
            let rc = crate::ui4::blueprint_ui4::begin_blueprint_frame(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                arg1 as u32,
                false,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_VISUAL_FRAME_BEGIN => {
            let owner = crate::ui4::WindowOwner::Vm(vm_id);
            let rc =
                crate::ui4::blueprint_ui4::begin_blueprint_frame(owner, arg0 as u32, 0, false);
            if rc == crate::ui4::blueprint_ui4::ERROR_BUSY
                && let Some(wait_ms) =
                    crate::ui4::blueprint_ui4::visual_frame_retry_ms(owner, arg0 as u32)
            {
                return DispatchOutcome::RetryAfterMs(wait_ms);
            }
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SPRITE_DRAW_BEGIN => {
            let rc = crate::ui4::blueprint_ui4::begin_sprite_scene(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                arg1 as usize,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SPRITE_DRAW_CHUNK => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::ui4::blueprint_ui4::append_sprite_scene_bytes(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                arg1 as usize,
                payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FONT_SPRITE_REQUEST_V1 => {
            let result = request_payload(vm_id, req_len)
                .ok_or(crate::ui4::blueprint_ui4::ERROR_INVALID)
                .and_then(|payload| crate::ui4::blueprint_ui4::font_sprite_api::request(
                    crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32, payload));
            match result {
                Ok(ticket) => write_record_response(vm_id, seq, 0, &ticket),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FONT_SPRITE_STATUS_V1 => {
            match crate::ui4::blueprint_ui4::font_sprite_api::status(
                crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32, arg1) {
                Ok(info) => write_record_response(vm_id, seq, 0, &info),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_HULL_IMAGE_REQUEST_V1 => {
            let rc = request_payload(vm_id, req_len)
                .map(|payload| crate::ui4::blueprint_ui4::hull_image_api::request_wire(
                    crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32, payload,
                ))
                .unwrap_or(crate::ui4::blueprint_ui4::ERROR_INVALID);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_HULL_IMAGE_STATUS_V1 => {
            match crate::ui4::blueprint_ui4::hull_image_api::status(
                crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32, arg1 as u32,
            ) {
                Ok(info) => write_record_response(vm_id, seq, 0, &info),
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_HULL_IMAGE_RELEASE_V1 => {
            let rc = crate::ui4::blueprint_ui4::hull_image_api::release(
                crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32, arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_HULL_IMAGE_RESET_V1 => {
            let rc = crate::ui4::blueprint_ui4::hull_image_api::reset(
                crate::ui4::WindowOwner::Vm(vm_id), arg0 as u32, arg1,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_HULL_TEXT_RUNS_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::ui4::blueprint_ui4::hull_text_api::draw_wire(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
                payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SPRITE_DRAW_FINISH => {
            let rc = crate::ui4::blueprint_ui4::finish_sprite_scene(
                crate::ui4::WindowOwner::Vm(vm_id),
                arg0 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_PAN_EVENT_TAKE => {
            let mut event = crate::ui4::blueprint_ui4::TrueosUi4PanEvent::default();
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_pan_event_take(
                    arg0 as u32,
                    &mut event,
                )
            };
            if rc == 0 {
                write_control_record_response(vm_id, seq, 0, &event);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_RESIZE_EVENT_TAKE => {
            let mut event = crate::ui4::blueprint_ui4::TrueosUi4ResizeEvent::default();
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_resize_event_take(
                    arg0 as u32,
                    &mut event,
                )
            };
            if rc == 0 {
                write_control_record_response(vm_id, seq, 0, &event);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FIRST_PRESENTATION_TAKE => {
            let rc = match arg0 >> 32 {
                0 if arg1 == 0 => {
                    crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_first_presentation_take(
                        arg0 as u32,
                    )
                }
                1 => crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_was_presented_v1(
                    arg0 as u32, arg1,
                ),
                _ => {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                }
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_FRAME_MAX_EXTENT_V1 => {
            let extent = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_frame_max_extent_v1();
            write_response(vm_id, seq, STATUS_OK, extent, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_OUTPUT_DIMENSIONS => {
            let dimensions = if arg0 != 0 && arg1 != 0 {
                crate::intel::physical_extent_pixels(arg0 as u32, arg1 as u32)
                    .map(|(w, h)| (u64::from(w) << 32) | u64::from(h)).unwrap_or(0)
            } else {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_output_dimensions()
            };
            write_response(vm_id, seq, STATUS_OK, dimensions, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_DRAG_BEGIN_V1 => {
            let payload = request_payload(vm_id, req_len).unwrap_or(&[]);
            let label_len = payload.get(..4).map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()) as usize).unwrap_or(usize::MAX);
            let rc = if label_len <= 256 && payload.len() >= 4 + label_len {
                unsafe { crate::ui4::blueprint_ui4::drag_drop_api::trueos_cabi_ui4_drag_begin_v1(arg0 as u32, arg1 as u32, payload[4..].as_ptr(), label_len, payload[4 + label_len..].as_ptr(), payload.len() - 4 - label_len) }
            } else { -1 };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_DRAG_CANCEL_V1 => {
            let rc = crate::ui4::blueprint_ui4::drag_drop_api::trueos_cabi_ui4_drag_cancel_v1(arg0 as i32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_DRAG_TAKE_V1 => {
            let mut out = [0u8; 3088];
            let rc = unsafe { crate::ui4::blueprint_ui4::drag_drop_api::trueos_cabi_ui4_drag_take_v1(arg0 as u32, out.as_mut_ptr(), (arg1 as usize).min(out.len())) };
            let len = if rc > 0 { rc as usize } else { 0 };
            if let Some(page) = host_ptr(vm_id) { unsafe { (&mut (*page).payload)[..len].copy_from_slice(&out[..len]); } }
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_REGISTER_CURSOR_IMAGE_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            if payload.len() < 20 || payload.len() > 20 + 64 * 64 * 4 || arg1 != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let word = |i: usize| u32::from_le_bytes(payload[i..i + 4].try_into().unwrap());
            let image = v::bp_abi::TrueosUi4CursorImageV1 {
                id: word(0),
                width: word(4),
                height: word(8),
                hotspot_x: word(12),
                hotspot_y: word(16),
            };
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_register_cursor_image_v1(
                    arg0 as u32,
                    &image,
                    payload[20..].as_ptr(),
                    payload.len() - 20,
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_BUTTON_REGIONS_V1 | OP_BP_UI4_SCENE_HOVER_REGIONS_V1 => {
            let Some(payload)=request_payload(vm_id,req_len) else {
                write_response(vm_id,seq,STATUS_BAD_ARG,0,0);
                return DispatchOutcome::Resume;
            };
            if arg1>256 || payload.len()!=arg1 as usize*36 {
                write_response(vm_id,seq,STATUS_BAD_ARG,0,0);
                return DispatchOutcome::Resume;
            }
            let rc=unsafe {if op == OP_BP_UI4_SCENE_HOVER_REGIONS_V1 {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_hover_regions_v1(
                    arg0 as u32,payload.as_ptr().cast(),arg1 as usize)
            }else{crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_button_regions_v1(
                arg0 as u32,payload.as_ptr().cast(),arg1 as usize)}};
            write_response(vm_id,seq,STATUS_OK,(rc as i64) as u64,0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SELECT_CURSOR_IMAGE_V1 => {
            if req_len != 0 || arg1 > 16 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_select_cursor_image_v1(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SET_CUSTOM_CURSOR => {
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_set_custom_cursor(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SET_CURSOR_ICON => {
            let source = match req_len as usize {
                0 => None,
                len if len
                    == core::mem::size_of::<crate::ui4::blueprint_ui4::TrueosUi4CursorSource>(
                    ) =>
                {
                    let Some(payload) = request_payload(vm_id, req_len) else {
                        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                        return DispatchOutcome::Resume;
                    };
                    crate::ui4::blueprint_ui4::TrueosUi4CursorSource::decode(payload)
                }
                _ => {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                }
            };
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_set_cursor_icon(
                    arg0 as u32,
                    source
                        .as_ref()
                        .map_or(core::ptr::null(), |source| source as *const _),
                    arg1 as u32,
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SET_CURSOR_STEP => {
            let step = match req_len as usize {
                0 => None,
                len if len
                    == core::mem::size_of::<crate::ui4::blueprint_ui4::TrueosUi4CursorStep>() =>
                {
                    let Some(payload) = request_payload(vm_id, req_len) else {
                        write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                        return DispatchOutcome::Resume;
                    };
                    crate::ui4::blueprint_ui4::TrueosUi4CursorStep::decode(payload)
                }
                _ => {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                }
            };
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_set_cursor_step(
                    arg0 as u32,
                    step.as_ref()
                        .map_or(core::ptr::null(), |step| step as *const _),
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_SET_CENTER_SNAPPED_MOUSE => {
            if req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let rc = crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_set_center_snapped_mouse(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_POINTER_EVENT_TAKE => {
            let mut event = crate::ui4::blueprint_ui4::TrueosUi4PointerEvent::default();
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_pointer_event_take(
                    arg0 as u32,
                    &mut event,
                )
            };
            if rc == 0 {
                write_control_record_response(vm_id, seq, 0, &event);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_KEYBOARD_EVENT_TAKE => {
            let mut event = crate::r::keyboard::TrueosKeyboardOutputEvent::default();
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_keyboard_event_take(
                    arg0 as u32,
                    &mut event,
                )
            };
            if rc == 0 {
                write_control_record_response(vm_id, seq, 0, &event);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_CURSOR_KEYBOARD_EVENT_TAKE_V1 => {
            use crate::ui4::blueprint_ui4::{
                TrueosUi4CursorKeyboardEventV1, trueos_cabi_ui4_scene_cursor_keyboard_event_take_v1,
            };
            if arg0 > u32::MAX as u64 || arg1 != 0 || req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let mut event = TrueosUi4CursorKeyboardEventV1::default();
            let rc = unsafe {
                trueos_cabi_ui4_scene_cursor_keyboard_event_take_v1(arg0 as u32, &mut event)
            };
            if rc == 0 {
                write_control_record_response(vm_id, seq, 0, &event);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_WINDOW_STATE_V1 => {
            use crate::ui4::blueprint_ui4::{
                TrueosUi4WindowStateV1, trueos_cabi_ui4_scene_window_state_get_v1,
                trueos_cabi_ui4_scene_window_state_set_v1,
            };
            if arg0 > u32::MAX as u64 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            if arg1 == 0 && req_len == 0 {
                let mut state = TrueosUi4WindowStateV1::default();
                let rc =
                    unsafe { trueos_cabi_ui4_scene_window_state_get_v1(arg0 as u32, &mut state) };
                if rc == 0 {
                    write_control_record_response(vm_id, seq, 0, &state);
                } else {
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                }
            } else if arg1 == 1
                && req_len as usize == core::mem::size_of::<TrueosUi4WindowStateV1>()
            {
                let Some(payload) = request_payload(vm_id, req_len) else {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                };
                let Some(state) = TrueosUi4WindowStateV1::decode(payload) else {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                };
                let rc = unsafe { trueos_cabi_ui4_scene_window_state_set_v1(arg0 as u32, &state) };
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            } else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_DISPLAY_OPEN_V1
        | OP_BP_UI4_DISPLAY_RETAIN_V1
        | OP_BP_UI4_DISPLAY_CLOSE_V1
        | OP_BP_UI4_DISPLAY_VALIDATE_WINDOW_V1 => {
            use crate::ui4::blueprint_ui4::display_api::*;
            if req_len != 0
                || (op == OP_BP_UI4_DISPLAY_OPEN_V1 && (arg0 != 0 || arg1 != 0))
                || (op != OP_BP_UI4_DISPLAY_VALIDATE_WINDOW_V1 && arg1 != 0)
                || arg1 > u32::MAX as u64
            {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let result = match op {
                OP_BP_UI4_DISPLAY_OPEN_V1 => trueos_cabi_ui4_display_open_v1(),
                OP_BP_UI4_DISPLAY_RETAIN_V1 => {
                    trueos_cabi_ui4_display_retain_v1(arg0) as i64 as u64
                }
                OP_BP_UI4_DISPLAY_CLOSE_V1 => trueos_cabi_ui4_display_close_v1(arg0) as i64 as u64,
                _ => trueos_cabi_ui4_display_validate_window_v1(arg0, arg1 as u32) as i64 as u64,
            };
            write_response(vm_id, seq, STATUS_OK, result, 0);
            DispatchOutcome::Resume
        }
        OP_BP_UI4_WINDOW_TITLE_V1 => {
            use crate::ui4::blueprint_ui4::{
                trueos_cabi_ui4_scene_window_title_get_v1,
                trueos_cabi_ui4_scene_window_title_set_v1,
            };
            const MAX_TITLE: usize = crate::ui4::MAX_WINDOW_TITLE_BYTES;
            if arg0 > u32::MAX as u64 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            if arg1 == 0 && req_len == 0 {
                let mut title = [0u8; MAX_TITLE];
                let len = unsafe {
                    trueos_cabi_ui4_scene_window_title_get_v1(
                        arg0 as u32,
                        title.as_mut_ptr(),
                        title.len(),
                    )
                };
                if len >= 0 {
                    write_record_slice_response(vm_id, seq, len as u64, &title[..len as usize]);
                } else {
                    write_response(vm_id, seq, STATUS_OK, (len as i64) as u64, 0);
                }
            } else if arg1 == 1 && req_len as usize <= MAX_TITLE {
                let Some(payload) = request_payload(vm_id, req_len) else {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                };
                let rc = unsafe {
                    trueos_cabi_ui4_scene_window_title_set_v1(
                        arg0 as u32,
                        payload.as_ptr(),
                        payload.len(),
                    )
                };
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            } else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_KEYBOARD_EVENT_TAKE_V1 => {
            let mut event = crate::r::keyboard::TrueosKeyboardOutputEvent::default();
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_keyboard_event_take_v1(
                    arg0 as u32,
                    &mut event,
                )
            };
            if rc == 0 {
                write_control_record_response(vm_id, seq, 0, &event);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_CLIPBOARD_COMMAND_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let mut output = zeroize::Zeroizing::new([0u8; 512]);
            let rc = unsafe { crate::ui4::blueprint_ui4::clipboard_api::trueos_cabi_clipboard_command_v1(
                arg0 as u32, arg1 as u32, (arg1 >> 32) as u32,
                payload.as_ptr(), payload.len(), output.as_mut_ptr(), output.len()) };
            if rc > 0 {
                write_record_slice_response(vm_id, seq, rc as u64, &output[..rc as usize]);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_KEYBOARD_STATE => {
            let mut state = crate::ui4::blueprint_ui4::TrueosUi4KeyboardState::default();
            let rc = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_keyboard_state(
                    arg0 as u32,
                    &mut state,
                )
            };
            if rc == 0 {
                write_control_record_response(vm_id, seq, 0, &state);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_UI4_SCENE_INPUT_ROUTES => {
            use crate::ui4::{MAX_CURSOR_ROUTES, blueprint_ui4::TrueosUi4InputRouteState};
            const _: () =
                assert!(MAX_CURSOR_ROUTES * TrueosUi4InputRouteState::WIRE_SIZE <= PAYLOAD_CAP);
            let cap = (arg1 as usize).min(MAX_CURSOR_ROUTES);
            let mut routes = alloc::vec![TrueosUi4InputRouteState::default(); cap];
            let count = unsafe {
                crate::ui4::blueprint_ui4::trueos_cabi_ui4_scene_input_routes(
                    arg0 as u32,
                    routes.as_mut_ptr(),
                    cap as u32,
                )
            };
            if count < 0 {
                write_response(vm_id, seq, STATUS_OK, (count as i64) as u64, 0);
            } else {
                let copied = (count as usize).min(cap);
                write_record_slice_response(vm_id, seq, count as u64, &routes[..copied]);
            }
            DispatchOutcome::Resume
        }
        OP_BP_IMAGE_SOURCE_INFO => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Ok(name) = core::str::from_utf8(payload) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            match crate::ui4::blueprint_ui4::blueprint_image_source_info(name) {
                Ok(info) => write_control_record_response(vm_id, seq, 0, &info),
                Err(error) => write_response(vm_id, seq, STATUS_OK, (error as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_IMAGE_SOURCE_READ => {
            const MAX_READ_BYTES: usize = 16 * 1024;
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Ok(name) = core::str::from_utf8(payload) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let capacity = (arg1 as usize).min(MAX_READ_BYTES);
            if capacity == 0 {
                write_response(vm_id, seq, STATUS_OK, (-3i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let mut bytes = alloc::vec![0u8; capacity];
            match crate::ui4::blueprint_ui4::copy_blueprint_image_source(
                name,
                arg0 as usize,
                &mut bytes,
            ) {
                Ok(copied) => {
                    write_record_slice_response(vm_id, seq, copied as u64, &bytes[..copied])
                }
                Err(error) => write_response(vm_id, seq, STATUS_OK, (error as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_IMAGE_DECODE_BEGIN => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::services::media_service::begin(owner, arg0 as u32, arg1 as usize);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_TEXTURE_DECODE_BEGIN => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let format = (arg1 >> 32) as u32;
            let total_len = arg1 as u32 as usize;
            let rc =
                crate::r::services::media_service::begin_retained(owner, arg0, format, total_len);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_IMAGE_DECODE_WRITE => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::services::media_service::write(
                owner,
                arg0 as u32,
                arg1 as usize,
                payload,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_IMAGE_DECODE_COMMIT => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::services::media_service::commit(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_IMAGE_DECODE_STATUS => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::services::media_service::status(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_IMAGE_DECODE_INFO => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            match crate::r::services::media_service::info(owner, arg0 as u32) {
                Ok(info) => write_record_response(vm_id, seq, 0, &info),
                Err(error) => write_response(vm_id, seq, STATUS_OK, (error as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_TEXTURE_DECODE_INFO => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            match crate::r::services::media_service::retained_info(owner, arg0 as u32) {
                Ok(info) => write_record_response(vm_id, seq, 0, &info),
                Err(error) => write_response(vm_id, seq, STATUS_OK, (error as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_IMAGE_DECODE_READ => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let offset = (arg1 >> 32) as usize;
            let capacity = (arg1 as u32 as usize).min(PAYLOAD_CAP);
            if capacity == 0 {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::services::media_service::ERR_INVALID as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*p).payload)[..capacity] };
            match crate::r::services::media_service::read(owner, arg0 as u32, offset, out) {
                Ok(copied) => write_response(vm_id, seq, STATUS_OK, copied as u64, copied as u32),
                Err(error) => write_response(vm_id, seq, STATUS_OK, (error as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_IMAGE_DECODE_DISCARD => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::services::media_service::discard(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_VIDEO_COMMAND_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            // Commands 6 (URL stream) and 7 (pause) use the same bounded,
            // owner-scoped transport as uploaded video commands 0..=5.
            // 8/9 reuse it for detached browser playback and first-frame status.
            // 10..=16 add owner-scoped live Annex-B ingress without changing
            // the existing chunk bound or exposing decoded surfaces.
            if payload.len() < 8 || payload.len() > if arg0 == 8 { 6153 } else { 3080 } || arg0 > 16 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let b = u64::from_le_bytes(payload[..8].try_into().unwrap());
            let mut output = [0u8; 24];
            let rc = crate::r::services::video_service::command(
                owner,
                arg0 as u32,
                arg1,
                b,
                &payload[8..],
                if arg0 == 3 { &mut output } else { &mut [] },
            );
            if arg0 == 3 && rc == 1 {
                write_record_slice_response(vm_id, seq, 1, &output);
            } else {
                write_response(vm_id, seq, STATUS_OK, rc as i64 as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_VMEDIA_TEXTURE_RELEASE => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::services::media_service::release_retained(owner, arg0, arg1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_CHILD_SPAWN_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let result = match arg0 {
                0 => crate::hv::blueprint_child_spawn(vm_id, payload),
                1 => crate::hv::blueprint_child_spawn_program(vm_id, payload),
                _ => Err(-1),
            };
            write_response(
                vm_id,
                seq,
                STATUS_OK,
                result.unwrap_or_else(|error| (error as i64) as u64),
                0,
            );
            DispatchOutcome::Resume
        }
        OP_BP_CHILD_SEND_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let result = crate::hv::blueprint_child_send(vm_id, arg0, payload)
                .map(|written| written as i64)
                .unwrap_or_else(i64::from);
            write_response(vm_id, seq, STATUS_OK, result as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_CHILD_RECEIVE_V1 => {
            let Some(page) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (*page).payload };
            let result = if arg1 == 0 {
                crate::hv::blueprint_child_receive(vm_id, arg0, out)
            } else {
                let cap = (arg1 as usize).min(out.len());
                crate::hv::blueprint_child_receive_stream(vm_id, arg0, &mut out[..cap])
            };
            match result {
                Ok(length) => write_response(vm_id, seq, STATUS_OK, length as u64, length as u32),
                Err(error) => write_response(vm_id, seq, STATUS_OK, (error as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_CHILD_STATUS_V1 => {
            let result = crate::hv::blueprint_child_status(vm_id, arg0)
                .map(i64::from)
                .unwrap_or_else(i64::from);
            write_response(vm_id, seq, STATUS_OK, result as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_CHILD_TERMINATE_V1 => {
            let result = crate::hv::blueprint_child_terminate(vm_id, arg0)
                .map(|()| 0i64)
                .unwrap_or_else(i64::from);
            write_response(vm_id, seq, STATUS_OK, result as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL3_SESSION_OPEN_V1 => {
            let rc = request_payload(vm_id, req_len).filter(|p| p.len() >= 12).map(|p| {
                crate::shell3::sessions::open(vm_id, &p[12..],
                    u32::from_le_bytes(p[..4].try_into().unwrap()) as usize,
                    u32::from_le_bytes(p[4..8].try_into().unwrap()) as usize,
                    u32::from_le_bytes(p[8..12].try_into().unwrap()) != 0)
            }).unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, rc as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL3_SESSION_READ_V1 => {
            let mut output = [0u8; PAYLOAD_CAP];
            let cap = (arg1 as usize).min(PAYLOAD_CAP);
            let rc = crate::shell3::sessions::read(vm_id, arg0, &mut output[..cap]);
            if rc > 0 { write_record_slice_response(vm_id, seq, rc as u64, &output[..rc as usize]); }
            else { write_response(vm_id, seq, STATUS_OK, rc as u64, 0); }
            DispatchOutcome::Resume
        }
        OP_BP_SHELL3_SESSION_WRITE_V1 => {
            let rc = request_payload(vm_id, req_len)
                .map(|p| crate::shell3::sessions::write(vm_id, arg0, p)).unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, rc as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL3_SESSION_CONTROL_V1 => {
            let rc = request_payload(vm_id, req_len).filter(|p| p.len() == 8).map(|p| {
                crate::shell3::sessions::control(vm_id, arg0, arg1 as u32,
                    u32::from_le_bytes(p[..4].try_into().unwrap()) as usize,
                    u32::from_le_bytes(p[4..].try_into().unwrap()) as usize)
            }).unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL3_WINDOW_V1 => {
            let rc = if arg0 == 0 {
                crate::shell3::service::blueprint_window_spawn(vm_id, None)
            } else if arg0 == 2 {
                u32::try_from(arg1).map_or(-1, |window| {
                    crate::shell3::service::blueprint_window_close(vm_id, window)
                })
            } else if arg0 == 3 {
                let window = arg1 as u32;
                let quadrant = (arg1 >> 32) as u8;
                crate::shell3::service::blueprint_window_dock_quadrant(vm_id, window, quadrant)
            } else if arg0 == 4 {
                let target_window = {
                    let raw = arg1 as u32;
                    (raw != 0).then_some(raw)
                };
                let dock_corner = match (arg1 >> 32) as u8 {
                    1 => Some(crate::r::services::hyperv_mcp_service::DockCorner::TopLeft),
                    2 => Some(crate::r::services::hyperv_mcp_service::DockCorner::TopRight),
                    3 => Some(crate::r::services::hyperv_mcp_service::DockCorner::BottomLeft),
                    4 => Some(crate::r::services::hyperv_mcp_service::DockCorner::BottomRight),
                    _ => None,
                };
                request_payload(vm_id, req_len)
                    .and_then(|payload| core::str::from_utf8(payload).ok())
                    .map_or(-22, |app_id| {
                        let req = crate::r::services::hyperv_mcp_service::StartAppRequest {
                            app_id: alloc::string::String::from(app_id),
                            dock_corner,
                            target_window,
                        };
                        match crate::r::services::hyperv_mcp_service::start_app(req) {
                            Ok(handle) => handle.0 as i64,
                            Err(crate::r::services::hyperv_mcp_service::HyperVMcpError::NotFound) => -2,
                            Err(crate::r::services::hyperv_mcp_service::HyperVMcpError::NotWired) => -38,
                            Err(crate::r::services::hyperv_mcp_service::HyperVMcpError::InvalidHandle) => -22,
                            Err(crate::r::services::hyperv_mcp_service::HyperVMcpError::Busy) => -16,
                        }
                    })
            } else if matches!(arg0, 5 | 6 | 7 | 8) {
                let handle = crate::r::services::hyperv_mcp_service::AppHandle(arg1);
                let result = match arg0 {
                    5 => crate::r::services::hyperv_mcp_service::stop_app(handle),
                    6 => crate::r::services::hyperv_mcp_service::pause_app(handle),
                    7 => crate::r::services::hyperv_mcp_service::resume_app(handle),
                    8 => crate::r::services::hyperv_mcp_service::kill_app(handle),
                    _ => unreachable!(),
                };
                match result {
                    Ok(()) => 0,
                    Err(crate::r::services::hyperv_mcp_service::HyperVMcpError::NotFound) => -2,
                    Err(crate::r::services::hyperv_mcp_service::HyperVMcpError::NotWired) => -38,
                    Err(crate::r::services::hyperv_mcp_service::HyperVMcpError::InvalidHandle) => -22,
                    Err(crate::r::services::hyperv_mcp_service::HyperVMcpError::Busy) => -16,
                }
            } else if let Some(payload) = request_payload(vm_id, req_len).filter(|p| p.len() == 16) {
                let geometry = crate::shell3::service::WindowGeometry {
                    x: i32::from_le_bytes(payload[0..4].try_into().unwrap()),
                    y: i32::from_le_bytes(payload[4..8].try_into().unwrap()),
                    width: u32::from_le_bytes(payload[8..12].try_into().unwrap()),
                    height: u32::from_le_bytes(payload[12..16].try_into().unwrap()),
                };
                crate::shell3::service::blueprint_window_spawn(vm_id, Some(geometry))
            } else { -1 };
            write_response(vm_id, seq, STATUS_OK, rc as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LAUNCH_SCRIPT_V1 => {
            let rc = request_payload(vm_id, req_len)
                .map(|payload| crate::r::io::fs_cabi::blueprint_launch_script_payload(vm_id, payload))
                .unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, (i64::from(rc)) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_VID_OPEN_V1 | OP_BP_VID_OPEN_V2 => {
            let rc = request_payload(vm_id, req_len)
                .map(|payload| crate::r::services::video_open_service::enqueue(vm_id, payload, op == OP_BP_VID_OPEN_V2))
                .unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, i64::from(rc) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_IMG_OPEN_V1 => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::r::io::fs_cabi::blueprint_img_open_payload(vm_id, payload);
            write_response(vm_id, seq, STATUS_OK, (i64::from(rc)) as u64, 0);
            DispatchOutcome::Resume
        }

        
        
        
        
        
        OP_BP_PRINT2D_SUBMIT => {
            let Some(payload) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let result = crate::r::print2d::submit_for_owner(vm_id, arg0 as u32, arg1, payload);
            write_response(vm_id, seq, STATUS_OK, result as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_PRINT2D_STATUS => {
            let state = crate::r::print2d::status_for_owner(vm_id, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (state as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_YIELD => {
            write_response(vm_id, seq, STATUS_OK, 0, 0);
            release_guest_comm_page(vm_id);
            DispatchOutcome::Yield
        }
        OP_SLEEP_MS => {
            let sleep_ms = arg0.min(MAX_GUEST_SLEEP_MS);
            write_response(vm_id, seq, STATUS_OK, sleep_ms, 0);
            release_guest_comm_page(vm_id);
            DispatchOutcome::SleepMs(sleep_ms)
        }
        OP_RAND_BYTES => {
            let want = core::cmp::min(arg0 as usize, PAYLOAD_CAP);
            if want == 0 {
                write_response(vm_id, seq, STATUS_OK, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            if crate::tyche::fill_bytes(out) {
                crate::tyche::record_vmcall_fill(vm_id, want);
                write_response(vm_id, seq, STATUS_OK, want as u64, want as u32);
            } else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_THREAD_CURRENT_ID => {
            let vtid = 0x8000u32.saturating_add(vm_id as u32);
            write_response(vm_id, seq, STATUS_OK, vtid as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SERVICE_LANE_CAPACITY => {
            if arg0 != 0 || arg1 != 0 || req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                let count = crate::r::blocking::service_lane_available_capacity_for_vm(Some(vm_id));
                write_response(vm_id, seq, STATUS_OK, count as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_SERVICE_LANE_CANCELLED => {
            if arg0 != 0 || arg1 != 0 || req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                let cancelled = crate::r::blocking::guest_job_cancellation_requested(vm_id);
                write_response(vm_id, seq, STATUS_OK, cancelled as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_SERVICE_LANE_PLACEMENT_V1 => {
            if arg0 != 0 || arg1 != 0 || req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                let placement = crate::r::blocking::trueos_service_lane_current_placement();
                write_response(vm_id, seq, STATUS_OK, placement, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_SERVICE_LANE_SUBMIT | OP_BP_X86_LAST_AP_SUBMIT => {
            if op == OP_BP_X86_LAST_AP_SUBMIT && !cfg!(feature = "wc3") {
                write_response(vm_id, seq, STATUS_OK, (-2i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let preference = request_payload(vm_id, req_len)
                .and_then(crate::r::blocking::service_lane_preference_from_payload);
            let rc = match preference {
                Some(preference) => unsafe {
                    crate::r::blocking::submit_guest_service_lane_job_from_raw_with_preference(
                        vm_id,
                        arg0 as usize,
                        arg1 as usize,
                        "vmx-service-lane",
                        preference,
                    )
                },
                None => -5,
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_THREAD_CONTROL_V1 => {
            let result = if req_len == 0 { crate::r::threads::hull_thread_control(vm_id, arg0, arg1) } else { Err(22) };
            match result {
                Ok(value) => write_response(vm_id, seq, STATUS_OK, value as u64, 0),
                Err(error) => write_response(vm_id, seq, STATUS_BAD_ARG, error as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_THREAD_SUBMIT => {
            let rc = match request_payload(vm_id, req_len) {
                Some(bytes) if bytes.len() == 16 => unsafe {
                    crate::r::threads::submit_guest_from_raw(
                        vm_id,
                        u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize,
                        u64::from_le_bytes(bytes[8..].try_into().unwrap()) as usize,
                        arg0 as usize, arg1 as usize,
                    )
                },
                _ => 22,
            };
            write_response(vm_id, seq, STATUS_OK, rc as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_GUEST_COMPUTE_SUBMIT => {
            let rc = unsafe {
                crate::r::blocking::submit_guest_compute_job_from_raw(
                    vm_id,
                    arg0 as usize,
                    arg1 as usize,
                )
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_GUEST_COMPUTE_CAPACITY => {
            if arg0 != 0 || arg1 != 0 || req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    crate::r::blocking::guest_compute_capacity() as u64,
                    0,
                );
            }
            DispatchOutcome::Resume
        }
        OP_BP_MIO_SOCKET_POLL_READY => {
            if arg0 > u64::from(u32::MAX) || arg1 > u64::from(u8::MAX) || req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let ready = crate::hv::with_guest_broker_context(vm_id, || {
                crate::mio_compat::mio_socket_poll_ready_for_vm_host(vm_id, arg0 as u32, arg1 as u8)
            });
            match ready {
                Some(ready) => write_response(vm_id, seq, STATUS_OK, u64::from(ready), 0),
                None => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_PLATFORM_WAIT_OBSERVE => {
            if arg1 != 0 || req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let observed = crate::wait::platform_wait_observe_for_vm(vm_id, arg0);
            write_response(vm_id, seq, STATUS_OK, u64::from(observed), 0);
            DispatchOutcome::Resume
        }
        OP_BP_PLATFORM_WAIT_AFTER => {
            if req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let observed = (arg1 >> 32) as u32;
            let timeout_raw = arg1 as u32;
            let timeout_ms = if timeout_raw == u32::MAX {
                u64::MAX
            } else {
                u64::from(timeout_raw)
            };
            let current = crate::wait::platform_wait_observe_for_vm(vm_id, arg0);
            if current != observed || timeout_ms == 0 {
                write_response(vm_id, seq, STATUS_OK, u64::from(current != observed), 0);
                DispatchOutcome::Resume
            } else {
                DispatchOutcome::PlatformWait {
                    seq,
                    key: arg0,
                    observed,
                    timeout_ms,
                }
            }
        }
        OP_BP_PLATFORM_WAKE_ONE => {
            let woke = crate::wait::platform_wake_one_for_vm(vm_id, arg0);
            write_response(vm_id, seq, STATUS_OK, u64::from(woke), 0);
            DispatchOutcome::Resume
        }
        OP_BP_PLATFORM_WAKE_ALL => {
            let count = crate::wait::platform_wake_all_for_vm(vm_id, arg0);
            write_response(vm_id, seq, STATUS_OK, count as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MOUSE_MOTION_CURSOR_REQUEST => {
            let rc = request_payload(vm_id, req_len)
                .and_then(|payload| core::str::from_utf8(payload).ok())
                .filter(|label| !label.is_empty())
                .map(|label| {
                    let mut cursor = v::vinput::MouseMotionCursorInfo::default();
                    let rc = unsafe {
                        crate::r::io::cabi::trueos_cabi_mouse_motion_cursor_request(
                            label.as_ptr(),
                            label.len(),
                            &mut cursor,
                        )
                    };
                    (rc, cursor)
                });
            match rc {
                Some((0, cursor)) => write_control_record_response(vm_id, seq, 0, &cursor),
                Some((rc, _)) => {
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                }
                None => write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_MOUSE_MOTION_CURSOR_RELEASE => {
            let rc = crate::r::io::cabi::trueos_cabi_mouse_motion_cursor_release(arg0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MOUSE_MOTION_SUBMIT => {
            let command = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vinput::MouseMotionCommand>()
                })
                .and_then(v::vinput::MouseMotionCommand::decode);
            let rc = command
                .map(|command| unsafe {
                    crate::r::io::cabi::trueos_cabi_mouse_motion_submit(arg0, &command)
                })
                .unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MOUSE_MOTION_SUBMIT_JSON => {
            let rc = request_payload(vm_id, req_len)
                .filter(|payload| !payload.is_empty())
                .map(|payload| unsafe {
                    crate::r::io::cabi::trueos_cabi_mouse_motion_submit_json(
                        arg0,
                        payload.as_ptr(),
                        payload.len(),
                    )
                })
                .unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MOUSE_MOTION_CURSOR_IDLE => {
            let rc = crate::r::io::cabi::trueos_cabi_mouse_motion_cursor_idle(arg0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_KEYBOARD_CONTROL_REQUEST => {
            let rc = request_payload(vm_id, req_len)
                .and_then(|payload| core::str::from_utf8(payload).ok())
                .filter(|label| !label.is_empty())
                .map(|label| {
                    let mut keyboard = v::vinput::KeyboardControlDeviceInfo::default();
                    let rc = unsafe {
                        crate::r::io::cabi::trueos_cabi_keyboard_control_request(
                            label.as_ptr(),
                            label.len(),
                            &mut keyboard,
                        )
                    };
                    (rc, keyboard)
                });
            match rc {
                Some((0, keyboard)) => write_control_record_response(vm_id, seq, 0, &keyboard),
                Some((rc, _)) => {
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                }
                None => write_response(vm_id, seq, STATUS_OK, (-1i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_KEYBOARD_CONTROL_RELEASE => {
            let rc = crate::r::io::cabi::trueos_cabi_keyboard_control_release(arg0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_KEYBOARD_CONTROL_SUBMIT => {
            let command = request_payload(vm_id, req_len)
                .filter(|payload| {
                    payload.len() == core::mem::size_of::<v::vinput::KeyboardControlCommand>()
                })
                .and_then(v::vinput::KeyboardControlCommand::decode);
            let rc = command
                .map(|command| unsafe {
                    crate::r::io::cabi::trueos_cabi_keyboard_control_submit(arg0, &command)
                })
                .unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_KEYBOARD_CONTROL_SUBMIT_TEXT => {
            let interval_ms = (arg1 >> 32) as u32;
            let flags = arg1 as u32;
            let rc = request_payload(vm_id, req_len)
                .and_then(|payload| core::str::from_utf8(payload).ok())
                .filter(|text| !text.is_empty())
                .map(|text| unsafe {
                    crate::r::io::cabi::trueos_cabi_keyboard_control_submit_text(
                        arg0,
                        text.as_ptr(),
                        text.len(),
                        interval_ms,
                        flags,
                    )
                })
                .unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_KEYBOARD_CONTROL_SUBMIT_JSON => {
            let rc = request_payload(vm_id, req_len)
                .filter(|payload| !payload.is_empty())
                .map(|payload| unsafe {
                    crate::r::io::cabi::trueos_cabi_keyboard_control_submit_json(
                        arg0,
                        payload.as_ptr(),
                        payload.len(),
                    )
                })
                .unwrap_or(-1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_KEYBOARD_CONTROL_IDLE => {
            let rc = crate::r::io::cabi::trueos_cabi_keyboard_control_idle(arg0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_INPUT_CURSOR_POS => {
            let mut x = 0i32;
            let mut y = 0i32;
            let rc = crate::r::io::cabi::host_input_cursor_pos(arg0 as u32, &mut x, &mut y);
            let packed = ((x as u32 as u64) << 32) | (y as u32 as u64);
            if rc == 0 {
                write_response(vm_id, seq, STATUS_OK, packed, 0);
            } else {
                write_response(vm_id, seq, STATUS_BAD_ARG, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_INPUT_CURSOR_BUTTONS => {
            let mut buttons = 0u32;
            let rc = crate::r::io::cabi::host_input_cursor_buttons(arg0 as u32, &mut buttons);
            write_response(vm_id, seq, STATUS_OK, ((rc as i64 as u64) << 32) | (buttons as u64), 0);
            DispatchOutcome::Resume
        }
        OP_BP_INPUT_CURSOR_EVENTS => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let (wrote, response_len) =
                crate::r::io::cabi::host_input_cursor_events_since(arg0, arg1 as u32, unsafe {
                    &mut (*p).payload
                });
            write_response(vm_id, seq, STATUS_OK, wrote as u64, response_len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_INPUT_KEYBOARD_OUTPUT_POP => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, (-1i64) as u64, 0);
                return DispatchOutcome::Resume;
            };
            let (rc, response_len) =
                crate::r::io::cabi::host_input_pop_keyboard_output(unsafe { &mut (*p).payload });
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, response_len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_INPUT_KEYBOARD_OUTPUT_SINCE => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let (wrote, response_len) =
                crate::r::io::cabi::host_input_keyboard_output_since(arg0, arg1 as u32, unsafe {
                    &mut (*p).payload
                });
            write_response(vm_id, seq, STATUS_OK, wrote as u64, response_len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_INPUT_COMBO_CONTROL_V1 => {
            if arg0 > 6 || arg1 > u64::from(u32::MAX) {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(request) = request_payload(vm_id, req_len).map(|payload| payload.to_vec()) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            // The host owns combo provenance, virtual stations and terminal
            // sessions. Hulls must never consult or mutate their private copies.
            let (rc, bytes) = crate::r::io::input_cabi::host_input_combo_control_v1(
                vm_id, arg0 as u32, arg1, &request, unsafe { &mut (*p).payload },
            );
            if bytes > PAYLOAD_CAP {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, bytes as u32);
            }
            DispatchOutcome::Resume
        }
        OP_BP_INPUT_HUT_SNAPSHOT_V1 => {
            if req_len != 0 || arg0 > u64::from(u32::MAX) || arg1 > 32 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            match crate::r::io::input_cabi::host_input_hut_snapshot_v1(
                arg0 as u32, arg1 as u32, unsafe { &mut (*p).payload },
            ) {
                Ok((count, bytes)) => write_response(vm_id, seq, STATUS_OK, count as u64, bytes as u32),
                Err(error) => write_response(vm_id, seq, STATUS_BAD_ARG, error as i64 as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_INPUT_MIDI_READ_V1 => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let (wrote, response_len) =
                crate::r::io::cabi::host_input_midi_read_v1(arg0, arg1 as u32, unsafe {
                    &mut (*p).payload
                });
            write_response(vm_id, seq, STATUS_OK, wrote as u64, response_len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_DNS_RESOLVE_IPV4 => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(host) = core::str::from_utf8(bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    crate::r::net::vlayer::dns_resolve_error_code(
                        crate::r::net::vlayer::DnsResolveError::BadName,
                    ),
                    0,
                );
                return DispatchOutcome::Resume;
            };
            match crate::r::net::vlayer::resolve_ipv4_for_sync_abi_host(host) {
                Ok(ip) => {
                    unsafe {
                        (&mut (*p).payload)[..4].copy_from_slice(&ip);
                    }
                    write_response(vm_id, seq, STATUS_OK, 0, 4);
                }
                Err(err) => {
                    write_response(
                        vm_id,
                        seq,
                        STATUS_OK,
                        crate::r::net::vlayer::dns_resolve_error_code(err),
                        0,
                    );
                }
            }
            DispatchOutcome::Resume
        }
        OP_BP_RAPL_SNAPSHOT_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::rapl_snapshot_len_host,
                crate::r::net::vlayer::rapl_snapshot_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_BP_RAPL_HISTORY_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::rapl_history_len_host,
                crate::r::net::vlayer::rapl_history_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_BP_PCI_SNAPSHOT_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::pci_snapshot_len_host,
                crate::r::net::vlayer::pci_snapshot_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_BP_USB_SNAPSHOT_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::usb_snapshot_len_host,
                crate::r::net::vlayer::usb_snapshot_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_BP_THERMAL_SNAPSHOT_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::thermal_snapshot_len_host,
                crate::r::net::vlayer::thermal_snapshot_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_BP_VRAM_SNAPSHOT_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::vram_snapshot_len_host,
                crate::r::net::vlayer::vram_snapshot_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_BP_SYSTEM_SERVICES_SNAPSHOT_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::system_services_snapshot_len_host,
                crate::r::net::vlayer::system_services_snapshot_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_BP_BIOS_SCHEMA_SNAPSHOT_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::bios_schema_snapshot_len_host,
                crate::r::net::vlayer::bios_schema_snapshot_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_BP_PRINTER_SNAPSHOT_READ => {
            handle_vlayer_text_read_vmcall(
                vm_id,
                seq,
                arg0,
                arg1,
                crate::r::net::vlayer::printer_snapshot_len_host,
                crate::r::net::vlayer::printer_snapshot_read_host,
            );
            DispatchOutcome::Resume
        }
        OP_NET_TCP_WRITE => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            match crate::hv::vnet::tcp_write(vm_id, bytes) {
                Ok(written) => write_response(vm_id, seq, STATUS_OK, written as u64, 0),
                Err(_) => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        OP_NET_TCP_READ => {
            let want = core::cmp::min(arg0 as usize, PAYLOAD_CAP);
            if want == 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }

            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            match crate::hv::vnet::tcp_read(vm_id, out) {
                Ok(got) => write_response(vm_id, seq, STATUS_OK, got as u64, got as u32),
                Err(_) => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        #[cfg(any(target_os = "trueos", target_os = "zkvm"))]
        OP_BP_NET_OPEN => {
            match crate::hv::blueprint_net::open_primary(vm_id) {
                Some(session_id) => write_response(vm_id, seq, STATUS_OK, session_id as u64, 0),
                None => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        #[cfg(any(target_os = "trueos", target_os = "zkvm"))]
        OP_BP_NET_SUBMIT => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            match crate::hv::blueprint_net::submit(vm_id, arg0 as u32, bytes) {
                Ok(()) => write_response(vm_id, seq, STATUS_OK, 0, 0),
                Err(()) => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        #[cfg(any(target_os = "trueos", target_os = "zkvm"))]
        OP_BP_NET_POLL => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*p).payload)[..PAYLOAD_CAP] };
            match crate::hv::blueprint_net::poll_event(vm_id, arg0 as u32, out) {
                Ok(Some(len)) => write_response(vm_id, seq, STATUS_OK, 1, len as u32),
                Ok(None) => write_response(vm_id, seq, STATUS_OK, 0, 0),
                Err(()) => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_BYTES_START => {
            let n = req_len as usize;
            if n == 0 || n > PAYLOAD_CAP {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let Some((url, referrer, happy_eyeballs)) =
                crate::r::net::https::fetch_bytes_request_context(bytes, arg0)
            else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            const TIMEOUT_MS: u32 = 45_000;
            const MAX_BYTES: usize = 8 * 1024 * 1024;
            let op_id = crate::r::net::https::cabi_net_fetch_bytes_start_with_context_host(
                url, TIMEOUT_MS, MAX_BYTES, happy_eyeballs, referrer,
            );
            if op_id == 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                write_response(vm_id, seq, STATUS_OK, op_id as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_HTTP_AUDIO_CLIP_SUBMIT_V1 => {
            if req_len != 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                let rc = crate::r::services::audio_http::handoff::submit_guest(vm_id, arg0, arg1);
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_HTTP_AUDIO_STREAM_V1 => {
            use crate::r::services::audio_http::handoff;
            if arg0 == handoff::SPEECH_QUERY {
                let Some(cap) = handoff::speech_query_capacity(arg1).filter(|_| req_len == 0) else {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                };
                let Some(page) = host_ptr(vm_id) else {
                    return DispatchOutcome::Resume;
                };
                let out = unsafe { &mut (&mut (*page).payload)[..cap] };
                let rc = handoff::query_speech_guest(vm_id, out);
                write_response(vm_id, seq, STATUS_OK, rc as u64, rc.max(0) as u32);
            } else if let Some(pcm) = request_payload(vm_id, req_len) {
                let rc = handoff::stream_guest(vm_id, arg0, arg1, pcm);
                write_response(vm_id, seq, STATUS_OK, rc as u64, 0);
            } else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_HTTP_REQUEST_START_V1 | OP_BP_HTTP_REQUEST_HEAD_V1
        | OP_BP_HTTP_REQUEST_READ_V1 | OP_BP_HTTP_REQUEST_DISCARD_V1 => {
            use crate::r::net::http_request_cabi::{self as http, VmCommand};
            let Ok(command) = http::decode_vm_command(op, arg0, arg1, req_len as usize) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(owner) = http::owner_for_vm(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let (rc, payload_len) = match command {
                VmCommand::Start => {
                    let frame = unsafe { &(&(*p).payload)[..req_len as usize] };
                    (http::start_host(owner, frame) as isize, 0)
                }
                VmCommand::Head { id, cap } => {
                    let out = unsafe { &mut (&mut (*p).payload)[..cap] };
                    let rc = http::head_host(owner, id, out);
                    (rc, if cap != 0 && rc > 0 { rc as usize } else { 0 })
                }
                VmCommand::Read { id, cap } => {
                    let out = unsafe { &mut (&mut (*p).payload)[..cap] };
                    let rc = http::read_host(owner, id, out);
                    (rc, if rc > 0 { rc as usize } else { 0 })
                }
                VmCommand::Discard { id } => (http::discard_host(owner, id) as isize, 0),
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, payload_len as u32);
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_BYTES_START_WITH_OPTIONS_V1 => {
            let n = req_len as usize;
            if n == 0 || n > PAYLOAD_CAP {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let payload = unsafe { &(&(*p).payload)[..n] };
            let Some((url, timeout_ms, max_bytes)) =
                crate::r::net::https::bounded_fetch_request(payload, arg0, arg1)
            else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(generation) = crate::hv::vm_run_generation(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let op_id = crate::r::net::https::cabi_net_fetch_bytes_start_bounded_host(
                url, u64::from(timeout_ms), max_bytes as u64, Some((vm_id, generation)),
            );
            if op_id == 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                write_response(vm_id, seq, STATUS_OK, u64::from(op_id), 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_POST_JSON_BYTES_START => {
            let n = req_len as usize;
            if arg0 > u64::from(u32::MAX) || n == 0 || n > PAYLOAD_CAP {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let payload = unsafe { &(&(*p).payload)[..n] };
            let Some(request) =
                crate::r::net::https::decode_post_json_bytes_vm_request(payload, arg1)
            else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            const MAX_BYTES: usize = 4 * 1024 * 1024;
            let op_id = crate::r::net::https::cabi_net_fetch_post_json_bytes_start_host(
                request.url,
                request.body,
                request.bearer,
                arg0 as u32,
                MAX_BYTES,
            );
            if op_id == 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                write_response(vm_id, seq, STATUS_OK, u64::from(op_id), 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_BYTES_RESULT_LEN => {
            if arg0 > u64::from(u32::MAX)
                || !crate::r::net::https::bounded_fetch_accessible_to_vm(arg0 as u32, vm_id)
            {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let rc = crate::r::net::https::cabi_net_fetch_bytes_result_len_host(arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_BYTES_READ => {
            if arg0 > u64::from(u32::MAX)
                || !crate::r::net::https::bounded_fetch_accessible_to_vm(arg0 as u32, vm_id)
            {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some((offset, want)) = crate::r::net::https::decode_fetch_bytes_vm_read(arg1)
            else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            let rc = crate::r::net::https::cabi_net_fetch_bytes_read_chunk_host(
                arg0 as u32,
                offset,
                out,
            );
            if rc > want as isize {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let out_len = if rc > 0 { rc as u32 } else { 0 };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, out_len);
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_BYTES_DISCARD => {
            if arg0 > u64::from(u32::MAX)
                || !crate::r::net::https::bounded_fetch_accessible_to_vm(arg0 as u32, vm_id)
            {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let rc = crate::r::net::https::cabi_net_fetch_bytes_discard_host(arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_BYTES_FINAL_URL_V1 => {
            if arg0 > u64::from(u32::MAX)
                || !crate::r::net::https::bounded_fetch_accessible_to_vm(arg0 as u32, vm_id)
            {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            if arg1 == 0 {
                let rc = crate::r::net::https::cabi_net_fetch_bytes_final_url_read_chunk_host(arg0 as u32, 0, &mut []);
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let Some((offset, want)) = crate::r::net::https::decode_fetch_bytes_vm_read(arg1) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            let rc = crate::r::net::https::cabi_net_fetch_bytes_final_url_read_chunk_host(arg0 as u32, offset, out);
            if rc > want as isize {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, if rc > 0 { rc as u32 } else { 0 });
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_FILE_START => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let url_len = arg0 as usize;
            if url_len == 0 || url_len >= n {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(url) = core::str::from_utf8(&bytes[..url_len]) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Ok(path) = core::str::from_utf8(&bytes[url_len..]) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            const TIMEOUT_MS: u32 = 45_000;
            const MAX_BYTES: usize = 8 * 1024 * 1024;
            let op_id =
                crate::r::net::https::cabi_net_fetch_start_host(url, path, TIMEOUT_MS, MAX_BYTES);
            if op_id == 0 {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
            } else {
                write_response(vm_id, seq, STATUS_OK, op_id as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_FILE_RESULT => {
            let rc = crate::r::net::https::cabi_net_fetch_result_host(arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FETCH_FILE_DISCARD => {
            let rc = crate::r::net::https::cabi_net_fetch_discard_host(arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_PROCESS_IDENTITY_V1 => {
            let identity = u32::try_from(arg0).ok()
                .map(|which| crate::hv::blueprint_native_process_identity(vm_id, which)).unwrap_or(0);
            write_response(vm_id, seq, STATUS_OK, u64::from(identity), 0);
            DispatchOutcome::Resume
        }
        OP_BP_STDIO_IS_TERMINAL_V1 => {
            let terminal = u32::try_from(arg0).ok()
                .is_some_and(|stream| crate::hv::blueprint_stdio_is_terminal(vm_id, stream));
            write_response(vm_id, seq, STATUS_OK, terminal as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ENV_ARGS_COUNT => {
            let count = crate::hv::blueprint_process_arg_count(vm_id)
                .unwrap_or_else(crate::r::io::env::arg_count);
            write_response(vm_id, seq, STATUS_OK, count as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ENV_ARG => {
            let Some(arg) = crate::hv::blueprint_process_arg(vm_id, arg0 as usize)
                .or_else(|| crate::r::io::env::arg(arg0 as usize))
            else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = arg.as_bytes();
            let Ok(offset) = usize::try_from(arg1) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(chunk) = bytes.get(offset..) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let n = core::cmp::min(chunk.len(), PAYLOAD_CAP);
            unsafe {
                (&mut (&mut (*p).payload)[..n]).copy_from_slice(&chunk[..n]);
            }
            write_response(vm_id, seq, STATUS_OK, bytes.len() as u64, n as u32);
            DispatchOutcome::Resume
        }
        OP_BP_ENV_VAR => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let key_bytes = unsafe { &(&(*p).payload)[..n] };
            let Some(value) = crate::r::native_process::environment_bytes(Some(vm_id), key_bytes)
            else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = value.as_slice();
            let out_n = core::cmp::min(bytes.len(), PAYLOAD_CAP);
            unsafe {
                (&mut (&mut (*p).payload)[..out_n]).copy_from_slice(&bytes[..out_n]);
            }
            write_response(vm_id, seq, STATUS_OK, bytes.len() as u64, out_n as u32);
            DispatchOutcome::Resume
        }
        OP_BP_ENV_ALL => {
            let Some(text) = crate::hv::blueprint_process_env_text(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = text.as_bytes();
            let out_n = core::cmp::min(bytes.len(), PAYLOAD_CAP);
            unsafe {
                (&mut (&mut (*p).payload)[..out_n]).copy_from_slice(&bytes[..out_n]);
            }
            write_response(vm_id, seq, STATUS_OK, bytes.len() as u64, out_n as u32);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL_ATTACHED_WRITE => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let data = unsafe { &(&(*p).payload)[..n] };
            let written = crate::hv::blueprint_console_write(vm_id, data);
            write_response(vm_id, seq, STATUS_OK, written as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL_RAW_WRITE => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let data = unsafe { &(&(*p).payload)[..n] };
            let written = crate::hv::blueprint_console_raw_write(vm_id, data);
            write_response(vm_id, seq, STATUS_OK, written as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL_KONSOLE_SIZE => {
            let (cols, rows) = crate::hv::blueprint_console_konsole_size(vm_id);
            let packed = (u64::from(cols) << 32) | u64::from(rows);
            write_response(vm_id, seq, STATUS_OK, packed, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL_KONSOLE_BEGIN_FRAME => {
            let cols = arg0 as usize;
            let rows = (arg1 & 0xFFFF_FFFF) as usize;
            let terminal_handoff = (arg1 >> 63) != 0;
            let (actual_cols, actual_rows) = crate::hv::blueprint_console_konsole_begin_frame(
                vm_id,
                cols,
                rows,
                terminal_handoff,
            );
            let packed = (u64::from(actual_cols) << 32) | u64::from(actual_rows);
            write_response(vm_id, seq, STATUS_OK, packed, 0);
            DispatchOutcome::Resume
        }
        OP_BP_LOG_RECORD_V1 => {
            const TARGET_MAX: usize = 256;
            let Some(data) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let target_len = arg1 as usize;
            let Some(level_code) = u32::try_from(arg0).ok() else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let query = level_code & v::vsys::LOG_FLAG_QUERY_ENABLED != 0;
            let level = match Some(level_code & !v::vsys::LOG_FLAG_QUERY_ENABLED) {
                Some(trueos_vm::vmcall::BP_LOG_LEVEL_ERROR) => LogLevel::Error,
                Some(trueos_vm::vmcall::BP_LOG_LEVEL_WARN) => LogLevel::Warn,
                Some(trueos_vm::vmcall::BP_LOG_LEVEL_INFO) => LogLevel::Info,
                Some(trueos_vm::vmcall::BP_LOG_LEVEL_DEBUG) => LogLevel::Debug,
                Some(trueos_vm::vmcall::BP_LOG_LEVEL_TRACE) => LogLevel::Trace,
                Some(trueos_vm::vmcall::BP_LOG_LEVEL_IMPORTANT) => LogLevel::Important,
                Some(trueos_vm::vmcall::BP_LOG_LEVEL_ONCE) => LogLevel::Once,
                _ => {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                }
            };
            if target_len == 0 || target_len > TARGET_MAX || target_len > data.len() {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let Ok(target) = core::str::from_utf8(&data[..target_len]) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Ok(message) = core::str::from_utf8(&data[target_len..]) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let message = message.trim_end_matches(&['\r', '\n'][..]);
            if query {
                if target_len != data.len() {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                } else {
                    let enabled = crate::log_os::flags::area_log_enabled(
                        crate::log_os::flags::LogArea::Apps, level);
                    write_response(vm_id, seq, STATUS_OK, u64::from(enabled), 0);
                }
                return DispatchOutcome::Resume;
            }
            if target == "termdir-startup-probe" {
                // This sparse, enumerated startup channel exists specifically
                // to distinguish pre-lease app initialization from terminal
                // transport and first-frame readiness. Reject control bytes so
                // an application cannot forge adjacent LogOs records.
                if !message.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'=' | b'-' | b'_' | b':' | b' ')
                }) {
                    write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                    return DispatchOutcome::Resume;
                }
                crate::log_os::blueprint_important_line(format_args!(
                    "termdir-startup-probe: vm={} {}\n",
                    vm_id, message
                ));
            } else {
                crate::log_os::log_with_area_purpose(
                    crate::log_os::flags::LogArea::Apps,
                    level,
                    Some(crate::log_os::purpose_for_level(level)),
                    format_args!("vm{} {}: {}\n", vm_id, target, message),
                );
            }
            write_response(vm_id, seq, STATUS_OK, data.len() as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_EXIT_REASON => {
            let Some(data) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            if data.is_empty() {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            }
            let reason = core::str::from_utf8(data).unwrap_or("non-utf8-exit-reason");
            crate::hv::blueprint_console_set_exit_reason(vm_id, reason);
            write_response(vm_id, seq, STATUS_OK, data.len() as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHUTDOWN => {
            let Some(data) = request_payload(vm_id, req_len) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let reason = if data.is_empty() {
                "blueprint shutdown requested"
            } else {
                core::str::from_utf8(data).unwrap_or("non-utf8-shutdown-reason")
            };
            // VM teardown is the authoritative terminal-owner revocation
            // boundary.  Do this before accepting the stop request so an
            // application that exits before its own RAII guard is built (or
            // whose Rust entry point terminates through `_exit`) cannot leave
            // the launching shell's terminal attached to a stopped guest.
            // `clear_blueprint_process_context` remains the final backstop if
            // an exact backend refuses this first release.
            crate::log_os::blueprint_important_line(format_args!(
                "terminal-lifecycle: vm={} phase=shutdown-enter state=stop-requested\n",
                vm_id
            ));
            let terminal_returned = crate::hv::blueprint_console_return_to_cli(vm_id);
            crate::hv::blueprint_console_set_exit_reason(vm_id, reason);
            crate::hv::mark_blueprint_clean_exit(vm_id);
            write_response(vm_id, seq, STATUS_OK, data.len() as u64, 0);
            crate::log_os::blueprint_important_line(format_args!(
                "terminal-lifecycle: vm={} phase=shutdown-ack state=stopping terminal_returned={}\n",
                vm_id, terminal_returned as u8
            ));
            DispatchOutcome::Stop
        }
        OP_BP_RETURN_TO_CLI => {
            crate::log_os::blueprint_important_line(format_args!(
                "terminal-lifecycle: vm={} phase=return-to-cli-enter state=release-requested\n",
                vm_id
            ));
            let changed = crate::hv::blueprint_console_return_to_cli(vm_id);
            if changed {
                write_response(vm_id, seq, STATUS_OK, 1, 0);
                crate::log_os::blueprint_important_line(format_args!(
                    "terminal-lifecycle: vm={} phase=return-to-cli-ack state=returned\n",
                    vm_id
                ));
            } else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_BAD_ARG,
                    crate::hv::BlueprintTerminalLeaseError::NotActive.code(),
                    0,
                );
                crate::log_os::blueprint_important_line(format_args!(
                    "terminal-lifecycle: vm={} phase=return-to-cli-failed state=not-active\n",
                    vm_id
                ));
            }
            DispatchOutcome::Resume
        }
        OP_BP_TERMINAL_LEASE_CURRENT_V1 => {
            match crate::hv::blueprint_terminal_lease_current(vm_id, arg0) {
                Ok(epoch) => write_response(vm_id, seq, STATUS_OK, epoch, 0),
                Err(error) => write_response(vm_id, seq, STATUS_BAD_ARG, error.code(), 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_TERMINAL_LEASE_RELEASE_V1 => {
            match crate::hv::blueprint_terminal_lease_release(vm_id, arg0) {
                Ok(ticket) => write_response(vm_id, seq, STATUS_OK, ticket, 0),
                Err(error) => write_response(vm_id, seq, STATUS_BAD_ARG, error.code(), 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_TERMINAL_LEASE_POLL_REENTRY_V1 => {
            match crate::hv::blueprint_terminal_lease_poll_reentry(vm_id, arg0) {
                Ok(crate::hv::BlueprintTerminalReentryPoll::Pending) => {
                    write_response(vm_id, seq, STATUS_OK, 0, 0);
                }
                Ok(crate::hv::BlueprintTerminalReentryPoll::Ready(epoch)) => {
                    write_response(vm_id, seq, STATUS_OK, epoch, 0);
                }
                Err(error) => write_response(vm_id, seq, STATUS_BAD_ARG, error.code(), 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_TERMINAL_SURFACE_SNAPSHOT_V1 => {
            match crate::hv::blueprint_terminal_surface_snapshot(vm_id) {
                Ok(snapshot) => write_record_response(vm_id, seq, 0, &snapshot),
                Err(error) => write_response(vm_id, seq, STATUS_BAD_ARG, error.code(), 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_SHELL_ATTACHED_READ_BYTE => {
            let byte = crate::hv::blueprint_console_read_byte(vm_id)
                .map(u64::from)
                .unwrap_or(u64::MAX);
            write_response(vm_id, seq, STATUS_OK, byte, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL_ATTACHED_READ => {
            let want = core::cmp::min(arg0 as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            let read = crate::hv::blueprint_console_read(vm_id, out);
            write_response(vm_id, seq, STATUS_OK, read as u64, read as u32);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL_ATTACHED_READABLE_LEN => {
            let len = crate::hv::blueprint_console_readable_len(vm_id);
            write_response(vm_id, seq, STATUS_OK, len as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SHELL_ATTACHED_WAIT_READABLE => {
            let len = crate::hv::blueprint_console_readable_len(vm_id);
            if len != 0 || arg0 == 0 {
                write_response(vm_id, seq, STATUS_OK, u64::from(len != 0), 0);
                DispatchOutcome::Resume
            } else {
                DispatchOutcome::WaitConsoleInput {
                    seq,
                    timeout_ms: arg0.min(MAX_GUEST_SLEEP_MS),
                }
            }
        }
        OP_BP_ARCHIVE_PACK_START | OP_BP_ARCHIVE_UNPACK_START => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let split = arg0 as usize;
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            if split == 0 || split >= n {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let (first_bytes, second_bytes) = bytes.split_at(split);
            let (Ok(first), Ok(second)) =
                (core::str::from_utf8(first_bytes), core::str::from_utf8(second_bytes))
            else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let (Some(first), Some(second)) = (
                crate::r::io::env::resolve_fs_path(first, false),
                crate::r::io::env::resolve_fs_path(second, false),
            ) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = if op == OP_BP_ARCHIVE_PACK_START {
                crate::r::archive_cabi::start_pack(owner, first, second)
            } else {
                crate::r::archive_cabi::start_unpack(owner, first, second)
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ARCHIVE_PACK_MANY_START => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let sources_len = arg0 as usize;
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            if sources_len == 0 || sources_len >= n {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let (source_bytes, archive_bytes) = bytes.split_at(sources_len);
            let Ok(archive) = core::str::from_utf8(archive_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let mut sources = alloc::vec::Vec::new();
            for source_bytes in source_bytes.split(|byte| *byte == 0) {
                if source_bytes.is_empty()
                    || sources.len() >= crate::r::archive_cabi::PACK_MANY_SOURCE_CAP
                {
                    write_response(
                        vm_id,
                        seq,
                        STATUS_OK,
                        (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64,
                        0,
                    );
                    return DispatchOutcome::Resume;
                }
                let Ok(source) = core::str::from_utf8(source_bytes) else {
                    write_response(
                        vm_id,
                        seq,
                        STATUS_OK,
                        (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                        0,
                    );
                    return DispatchOutcome::Resume;
                };
                let Some(source) = crate::r::io::env::resolve_fs_path(source, false) else {
                    write_response(
                        vm_id,
                        seq,
                        STATUS_OK,
                        (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                        0,
                    );
                    return DispatchOutcome::Resume;
                };
                sources.push(source);
            }
            let Some(archive) = crate::r::io::env::resolve_fs_path(archive, false) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::archive_cabi::start_pack_many(owner, sources, archive);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ARCHIVE_STATUS => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::archive_cabi::status(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ARCHIVE_LZ4_DECODE_START => {
            let n = req_len as usize;
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = if n == 0 || n > PAYLOAD_CAP || n > crate::r::io::cabi::BLUEPRINT_ASYNC_FS_MAX_PATH {
                crate::r::io::cabi::FS_ERR_BAD_PARAM
            } else {
                let payload = unsafe { &(&(*p).payload)[..n] };
                match core::str::from_utf8(payload) {
                    Ok(path) => match crate::r::archive_cabi::resolve_lz4_decode_path(path) {
                        Some(path) => crate::r::archive_cabi::start_lz4_decode(crate::r::io::async_fs_cabi::owner_for_vm(vm_id), path),
                        None => crate::r::io::cabi::FS_ERR_BAD_PATH,
                    },
                    Err(_) => crate::r::io::cabi::FS_ERR_BAD_UTF8,
                }
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ARCHIVE_RESULT_LEN => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::archive_cabi::result_len(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ARCHIVE_RESULT_READ => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let offset = (arg1 >> 32) as usize;
            let want = (arg1 as u32 as usize).min(PAYLOAD_CAP);
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::archive_cabi::result_read(owner, arg0 as u32, offset, out);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, if rc > 0 { rc as u32 } else { 0 });
            DispatchOutcome::Resume
        }
        OP_BP_ARCHIVE_REPORT => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            match crate::r::archive_cabi::report(owner, arg0 as u32) {
                Ok(report) => {
                    let out = unsafe { &mut (&mut (*p).payload)[..24] };
                    out[0..8].copy_from_slice(&report.input_bytes.to_le_bytes());
                    out[8..16].copy_from_slice(&report.output_bytes.to_le_bytes());
                    out[16..20].copy_from_slice(&report.file_count.to_le_bytes());
                    out[20..24].copy_from_slice(&report.reserved.to_le_bytes());
                    write_response(vm_id, seq, STATUS_OK, 0, 24);
                }
                Err(rc) => {
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                }
            }
            DispatchOutcome::Resume
        }
        OP_BP_ARCHIVE_DISCARD => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::archive_cabi::discard(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_RENAME_START => {
            // Bit zero requests POSIX replacement of a file. Existing native
            // callers send zero and retain no-replace namespace moves.
            if arg0 > 1 || arg1 != 0 {
                write_response(vm_id, seq, STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let payload = unsafe { &(&(*p).payload)[..n] };
            if payload.len() < 4 {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let source_len = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
            let Some(destination_offset) = 4usize.checked_add(source_len) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            if source_len == 0 || destination_offset >= payload.len() {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let Ok(source) = core::str::from_utf8(&payload[4..destination_offset]) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let Ok(destination) = core::str::from_utf8(&payload[destination_offset..]) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let Ok(source) = crate::r::path::FsPath::parse(source, false) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let Ok(destination) = crate::r::path::FsPath::parse(destination, false) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let source = source.to_relative_string();
            let destination = destination.to_relative_string();
            if !vm_mount_selector_allowed(vm_id, source.as_str())
                || !vm_mount_selector_allowed(vm_id, destination.as_str())
            {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let rc = crate::r::io::async_fs_cabi::start_rename_with_policy(
                crate::r::io::async_fs_cabi::owner_for_vm(vm_id),
                source,
                destination,
                arg0 == 1,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_LIST_MOUNTS_START => {
            let rc = if vm_has_trueosfs_scope(vm_id) {
                crate::r::io::async_fs_cabi::start_list_mounts(
                    crate::r::io::async_fs_cabi::owner_for_vm(vm_id),
                )
            } else {
                crate::r::io::cabi::FS_ERR_BAD_PATH
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_READ_START | OP_BP_ASYNC_FS_REMOVE_START => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            // `vFile:` names kernel-provided virtual data, not TrueOSFS
            // paths. Preserve the identifier verbatim so the async-FS
            // provider can dispatch it before filesystem normalization.
            let path = if op == OP_BP_ASYNC_FS_READ_START
                && crate::r::io::async_fs_cabi::is_virtual_read(path)
            {
                path.into()
            } else {
                let Ok(path) = crate::r::path::FsPath::parse(path, false) else {
                    write_response(
                        vm_id,
                        seq,
                        STATUS_OK,
                        (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                        0,
                    );
                    return DispatchOutcome::Resume;
                };
                path.to_relative_string()
            };
            if !vm_mount_selector_allowed(vm_id, path.as_str()) {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = if op == OP_BP_ASYNC_FS_READ_START {
                crate::r::io::async_fs_cabi::start_read(owner, path)
            } else {
                crate::r::io::async_fs_cabi::start_remove(owner, path)
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_WRITE_BEGIN => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let path = if crate::r::io::async_fs_cabi::is_virtual_write(path) { alloc::string::String::from(path) } else {
            let Ok(path) = crate::r::path::FsPath::parse(path, false) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            path.to_relative_string()
            };
            if !vm_mount_selector_allowed(vm_id, path.as_str()) {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::io::async_fs_cabi::start_write(owner, path, arg0 as usize);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_TYPED_WRITE_BEGIN => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let Ok(path) = crate::r::path::FsPath::parse(path, false) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let path = path.to_relative_string();
            if !vm_mount_selector_allowed(vm_id, path.as_str()) {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let id = crate::r::fs::trueosfs::ContentTypeId::from_raw(arg1 as u32);
            let rc = crate::r::io::async_fs_cabi::start_write_typed(
                crate::r::io::async_fs_cabi::owner_for_vm(vm_id),
                path,
                arg0 as usize,
                id,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        trueos_vm::vmcall::OP_BP_ASYNC_FS_OBJECT_START_V1 => {
            let rc = (|| -> i32 {
                if arg0 != 0 || arg1 != 0 || req_len < 24 || req_len as usize > PAYLOAD_CAP {
                    return crate::r::io::cabi::FS_ERR_BAD_PARAM;
                }
                let Some(p) = host_ptr(vm_id) else { return crate::r::io::cabi::FS_ERR_BAD_PARAM; };
                let bytes = unsafe { &(&(*p).payload)[..req_len as usize] };
                if u32::from_le_bytes(bytes[..4].try_into().unwrap()) == 1 {
                    let Ok(raw_path) = core::str::from_utf8(&bytes[24..]) else {
                        return crate::r::io::cabi::FS_ERR_BAD_UTF8;
                    };
                    let Ok(path) = crate::r::path::FsPath::parse(raw_path, false) else {
                        return crate::r::io::cabi::FS_ERR_BAD_PATH;
                    };
                    let path = path.to_relative_string();
                    if !vm_mount_selector_allowed(vm_id, &path) {
                        return crate::r::io::cabi::FS_ERR_BAD_PATH;
                    }
                    let mut resolved = alloc::vec::Vec::from(&bytes[..24]);
                    resolved.extend_from_slice(path.as_bytes());
                    return crate::r::io::async_fs_cabi::start_object(
                        crate::r::io::async_fs_cabi::owner_for_vm(vm_id), &resolved,
                    );
                }
                crate::r::io::async_fs_cabi::start_object(
                    crate::r::io::async_fs_cabi::owner_for_vm(vm_id), bytes,
                )
            })();
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_CHECKED_WRITE_BEGIN_V1 => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let rc = (|| -> i32 {
                if req_len as usize > PAYLOAD_CAP || arg1 > u32::MAX as u64 {
                    return crate::r::io::cabi::FS_ERR_BAD_PARAM;
                }
                let payload = unsafe { &(&(*p).payload)[..req_len as usize] };
                let (options, raw_path) = match crate::r::io::async_fs_cabi::decode_checked_write_payload(payload) {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                let path = match crate::r::path::FsPath::parse(raw_path, false) {
                    Ok(path) => path.to_relative_string(),
                    Err(_) => return crate::r::io::cabi::FS_ERR_BAD_PATH,
                };
                if !vm_mount_selector_allowed(vm_id, path.as_str()) {
                    return crate::r::io::cabi::FS_ERR_BAD_PATH;
                }
                crate::r::io::async_fs_cabi::start_write_checked(
                    crate::r::io::async_fs_cabi::owner_for_vm(vm_id), path, arg0 as usize,
                    crate::r::fs::trueosfs::ContentTypeId::from_raw(arg1 as u32), options,
                )
            })();
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_WRITE_CHUNK => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc =
                crate::r::io::async_fs_cabi::write_chunk(owner, arg0 as u32, arg1 as usize, bytes);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_WRITE_COMMIT => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::io::async_fs_cabi::write_commit(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_CREATE_DIR_ALL_START
        | trueos_vm::vmcall::OP_BP_ASYNC_FS_CREATE_DIR_START_V1
        | trueos_vm::vmcall::OP_BP_ASYNC_FS_REMOVE_LEAF_START_V1
        | OP_BP_ASYNC_FS_STAT_START
        | OP_BP_ASYNC_FS_LIST_DIR_START
        | trueos_vm::vmcall::OP_BP_ASYNC_FS_METADATA_START_V1
        | trueos_vm::vmcall::OP_BP_ASYNC_FS_METADATA_START_V2
        | OP_BP_ASYNC_FS_TYPED_STAT_START
        | OP_BP_ASYNC_FS_TYPED_LIST_DIR_START
        | trueos_vm::vmcall::OP_BP_ASYNC_FS_SELECT_FILES_START_V1
        | OP_BP_ASYNC_FS_RECORD_KEY_START => {
            if op == trueos_vm::vmcall::OP_BP_ASYNC_FS_CREATE_DIR_START_V1
                && (arg0 != 0 || arg1 != 0
                    || req_len as usize > crate::r::cabi_codes::BLUEPRINT_ASYNC_FS_MAX_PATH)
            {
                write_response(vm_id, seq, STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            if op == trueos_vm::vmcall::OP_BP_ASYNC_FS_REMOVE_LEAF_START_V1
                && (!matches!(arg0, 1 | 2) || arg1 != 0 || req_len == 0
                    || req_len as usize > crate::r::cabi_codes::BLUEPRINT_ASYNC_FS_MAX_PATH)
            {
                write_response(vm_id, seq, STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PARAM as i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let Ok(path) = crate::r::path::FsPath::parse(path, true) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let path = path.to_relative_string();
            if !vm_mount_selector_allowed(vm_id, path.as_str()) {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_PATH as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            }
            let rc = match op {
                OP_BP_ASYNC_FS_CREATE_DIR_ALL_START => {
                    crate::r::io::async_fs_cabi::start_create_dir_all(owner, path)
                }
                trueos_vm::vmcall::OP_BP_ASYNC_FS_CREATE_DIR_START_V1 => {
                    crate::r::io::async_fs_cabi::start_create_dir(owner, path)
                }
                trueos_vm::vmcall::OP_BP_ASYNC_FS_REMOVE_LEAF_START_V1 => {
                    let kind = if arg0 == 1 { crate::r::fs::trueosfs::NodeKind::File }
                        else { crate::r::fs::trueosfs::NodeKind::Directory };
                    crate::r::io::async_fs_cabi::start_remove_leaf(owner, path, kind)
                }
                OP_BP_ASYNC_FS_STAT_START => crate::r::io::async_fs_cabi::start_stat(owner, path),
                OP_BP_ASYNC_FS_LIST_DIR_START => {
                    crate::r::io::async_fs_cabi::start_list_dir(owner, path)
                }
                trueos_vm::vmcall::OP_BP_ASYNC_FS_METADATA_START_V2 => {
                    crate::r::io::async_fs_cabi::start_metadata_v2(owner, path)
                }
                trueos_vm::vmcall::OP_BP_ASYNC_FS_METADATA_START_V1 => {
                    crate::r::io::async_fs_cabi::start_metadata(owner, path)
                }
                OP_BP_ASYNC_FS_TYPED_STAT_START => {
                    crate::r::io::async_fs_cabi::start_typed_stat(owner, path)
                }
                OP_BP_ASYNC_FS_TYPED_LIST_DIR_START => {
                    crate::r::io::async_fs_cabi::start_typed_list_dir(owner, path)
                }
                trueos_vm::vmcall::OP_BP_ASYNC_FS_SELECT_FILES_START_V1 => {
                    if arg0 > u32::MAX as u64 {
                        crate::r::io::cabi::FS_ERR_BAD_PARAM
                    } else {
                        crate::r::io::async_fs_cabi::start_select_files(
                            owner,
                            path,
                            arg0 as u32,
                            arg1,
                        )
                    }
                }
                OP_BP_ASYNC_FS_RECORD_KEY_START => {
                    crate::r::io::async_fs_cabi::start_record_key(owner, path)
                }
                _ => unreachable!(),
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_STATUS => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::io::async_fs_cabi::status(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_RESULT_LEN => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::io::async_fs_cabi::result_len(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_RESULT_READ => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let offset = (arg1 >> 32) as usize;
            let want = core::cmp::min(arg1 as u32 as usize, PAYLOAD_CAP);
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::io::async_fs_cabi::result_read(owner, arg0 as u32, offset, out);
            let out_len = if rc > 0 { rc as u32 } else { 0 };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, out_len);
            DispatchOutcome::Resume
        }
        OP_BP_ASYNC_FS_DISCARD => {
            let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm_id);
            let rc = crate::r::io::async_fs_cabi::discard(owner, arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FS_LIST_TREE => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let Some(text) = crate::hv::blueprint_process_file_tree_text(vm_id, path) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = text.as_bytes();
            let out_n = core::cmp::min(bytes.len(), PAYLOAD_CAP);
            unsafe {
                (&mut (&mut (*p).payload)[..out_n]).copy_from_slice(&bytes[..out_n]);
            }
            write_response(vm_id, seq, STATUS_OK, bytes.len() as u64, out_n as u32);
            DispatchOutcome::Resume
        }
        OP_BP_FS_LIST_DIR => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let text = match crate::r::io::cabi::fs_list_dir_host_text(path) {
                Ok(text) => text,
                Err(rc) => {
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                    return DispatchOutcome::Resume;
                }
            };
            if arg1 == 0 {
                write_response(vm_id, seq, STATUS_OK, text.len() as u64, 0);
                return DispatchOutcome::Resume;
            }
            let bytes = text.as_bytes();
            let offset = core::cmp::min(arg0 as usize, bytes.len());
            let want = core::cmp::min(arg1 as usize, PAYLOAD_CAP);
            let end = core::cmp::min(offset.saturating_add(want), bytes.len());
            let out_n = end.saturating_sub(offset);
            unsafe {
                (&mut (&mut (*p).payload)[..out_n]).copy_from_slice(&bytes[offset..end]);
            }
            write_response(vm_id, seq, STATUS_OK, out_n as u64, out_n as u32);
            DispatchOutcome::Resume
        }
        OP_BP_FS_TYPED_LIST_DIR => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let bytes = match crate::r::io::cabi::fs_typed_list_dir_host_bytes(path) {
                Ok(bytes) => bytes,
                Err(rc) => {
                    write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                    return DispatchOutcome::Resume;
                }
            };
            if arg1 == 0 {
                write_response(vm_id, seq, STATUS_OK, bytes.len() as u64, 0);
                return DispatchOutcome::Resume;
            }
            let offset = core::cmp::min(arg0 as usize, bytes.len());
            let want = core::cmp::min(arg1 as usize, PAYLOAD_CAP);
            let end = core::cmp::min(offset.saturating_add(want), bytes.len());
            let out_n = end.saturating_sub(offset);
            unsafe {
                (&mut (&mut (*p).payload)[..out_n]).copy_from_slice(&bytes[offset..end]);
            }
            write_response(vm_id, seq, STATUS_OK, out_n as u64, out_n as u32);
            DispatchOutcome::Resume
        }
        OP_BP_FS_READ_FILE => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            if arg1 == 0 {
                let rc = crate::r::io::cabi::fs_read_file_len_host(path);
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let want = core::cmp::min(arg1 as usize, PAYLOAD_CAP);
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            let rc = crate::r::io::cabi::fs_read_file_chunk_host(path, arg0 as usize, out);
            let out_len = if rc > 0 { rc as u32 } else { 0 };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, out_len);
            DispatchOutcome::Resume
        }
        OP_BP_FS_WRITE_BEGIN => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let rc = crate::r::io::cabi::fs_write_begin_host(path, arg0);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FS_TYPED_WRITE_BEGIN => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let content_type = crate::r::fs::trueosfs::ContentTypeId::from_raw(arg1 as u32);
            let rc = crate::r::io::cabi::fs_typed_write_begin_host(path, arg0, content_type);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FS_WRITE_CHUNK => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let rc = crate::r::io::cabi::fs_write_chunk_host(arg0 as u32, bytes);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FS_WRITE_FINISH => {
            let rc = crate::r::io::cabi::fs_write_finish_host(arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FS_WRITE_ABORT => {
            let rc = crate::r::io::cabi::fs_write_abort_host(arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FS_EXISTS => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let rc = crate::r::io::cabi::fs_exists_host(path);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_FS_STAT => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let mut kind = 0u32;
            let mut len = 0u64;
            let rc = crate::r::io::cabi::fs_stat_host(path, &mut kind, &mut len);
            let data = (rc as u32 as u64) | ((kind as u64) << 32);
            if path.contains("ggml-tiny") {
                crate::log!(
                    "vmcall: bp-fs-stat path={} rc={} kind={} len={}\n",
                    path,
                    rc,
                    kind,
                    len
                );
            }
            let out_len = if rc == 0 {
                let payload = unsafe { &mut (&mut (*p).payload)[..12] };
                payload[..4].copy_from_slice(&kind.to_le_bytes());
                payload[4..12].copy_from_slice(&len.to_le_bytes());
                12
            } else {
                0
            };
            write_response(vm_id, seq, STATUS_OK, data, out_len);
            DispatchOutcome::Resume
        }
        OP_BP_FS_TYPED_STAT => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let mut kind = 0u32;
            let mut len = 0u64;
            let mut content_type = 0u32;
            let rc = crate::r::io::cabi::fs_typed_stat_host(
                path,
                &mut kind,
                &mut len,
                &mut content_type,
            );
            let out_len = if rc == 0 {
                let payload = unsafe { &mut (&mut (*p).payload)[..16] };
                payload[..4].copy_from_slice(&kind.to_le_bytes());
                payload[4..12].copy_from_slice(&len.to_le_bytes());
                payload[12..16].copy_from_slice(&content_type.to_le_bytes());
                16
            } else {
                0
            };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, out_len);
            DispatchOutcome::Resume
        }
        OP_BP_FS_REMOVE => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let path_bytes = unsafe { &(&(*p).payload)[..n] };
            let Ok(path) = core::str::from_utf8(path_bytes) else {
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    (crate::r::io::cabi::FS_ERR_BAD_UTF8 as i64) as u64,
                    0,
                );
                return DispatchOutcome::Resume;
            };
            let rc = crate::r::io::cabi::fs_remove_host(path);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_OPEN => {
            let domain = arg0 as u32 as i32;
            let socket_type = (arg0 >> 32) as u32 as i32;
            let protocol = arg1 as u32 as i32;
            let rc =
                crate::r::net::socket_cabi::socket_tcp_open_host(domain, socket_type, protocol);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_CLOSE => {
            let rc = crate::r::net::socket_cabi::socket_tcp_close_host(arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_SET_NONBLOCKING => {
            let rc = crate::r::net::socket_cabi::socket_tcp_set_nonblocking_host(
                arg0 as u32,
                arg1 as u32,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_BIND_V4 => {
            let addr_be = arg1 as u32;
            let port_be = ((arg1 >> 32) & 0xFFFF) as u16;
            let rc =
                crate::r::net::socket_cabi::socket_tcp_bind_v4_host(arg0 as u32, addr_be, port_be);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_BIND_V6 => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            if n < 16 {
                write_response(vm_id, seq, STATUS_OK, (-22i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let mut addr = [0u8; 16];
            unsafe {
                addr.copy_from_slice(&(&(*p).payload)[..16]);
            }
            let rc =
                crate::r::net::socket_cabi::socket_tcp_bind_v6_host(arg0 as u32, addr, arg1 as u16);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_CONNECT_V4 => {
            let addr_be = arg1 as u32;
            let port_be = ((arg1 >> 32) & 0xFFFF) as u16;
            let nonblocking = ((arg1 >> 48) & 1) as u32;
            let rc = crate::r::net::socket_cabi::socket_tcp_connect_v4_host(
                arg0 as u32,
                addr_be,
                port_be,
                nonblocking,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_CONNECT_V6 => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            if n < 16 {
                write_response(vm_id, seq, STATUS_OK, (-22i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let mut addr = [0u8; 16];
            unsafe {
                addr.copy_from_slice(&(&(*p).payload)[..16]);
            }
            let port_be = arg1 as u16;
            let nonblocking = ((arg1 >> 16) & 1) as u32;
            let rc = crate::r::net::socket_cabi::socket_tcp_connect_v6_host(
                arg0 as u32,
                addr,
                port_be,
                nonblocking,
            );
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_POLL_CONNECT => {
            let rc = crate::r::net::socket_cabi::socket_tcp_poll_connect_host(arg0 as u32, arg1);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_SEND => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let rc = crate::r::net::socket_cabi::socket_tcp_send_host(arg0 as u32, bytes);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_RECV => {
            let want = core::cmp::min(arg1 as usize, PAYLOAD_CAP);
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            if n < 16 {
                write_response(vm_id, seq, STATUS_OK, (-22i64) as u64, 0);
                return DispatchOutcome::Resume;
            }
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let payload = unsafe { &mut (*p).payload };
            let flags = i32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
            let nonblocking = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let timeout_ms = u64::from_le_bytes([
                payload[8],
                payload[9],
                payload[10],
                payload[11],
                payload[12],
                payload[13],
                payload[14],
                payload[15],
            ]);
            let rc = crate::r::net::socket_cabi::socket_tcp_recv_host(
                arg0 as u32,
                &mut payload[..want],
                flags,
                nonblocking,
                timeout_ms,
            );
            let out_len = if rc > 0 { rc as u32 } else { 0 };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, out_len);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_SHUTDOWN => {
            let rc = crate::r::net::socket_cabi::socket_tcp_shutdown_host(arg0 as u32, arg1 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_TAKE_ERROR => {
            let rc = crate::r::net::socket_cabi::socket_tcp_take_error_host(arg0 as u32);
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_PEER_V4 => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            match crate::r::net::socket_cabi::socket_tcp_peer_v4_host(arg0 as u32) {
                Ok((addr, port)) => {
                    unsafe {
                        (&mut (*p).payload)[..4].copy_from_slice(&addr.to_le_bytes());
                        (&mut (*p).payload)[4..6].copy_from_slice(&port.to_le_bytes());
                    }
                    write_response(vm_id, seq, STATUS_OK, 0, 6);
                }
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_SOCKET_TCP_PEER_V6 => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            match crate::r::net::socket_cabi::socket_tcp_peer_v6_host(arg0 as u32) {
                Ok((addr, port)) => {
                    unsafe {
                        (&mut (*p).payload)[..16].copy_from_slice(&addr);
                        (&mut (*p).payload)[16..18].copy_from_slice(&port.to_le_bytes());
                    }
                    write_response(vm_id, seq, STATUS_OK, 0, 18);
                }
                Err(rc) => write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_MIO_TCP_SOCKET_CREATE | OP_BP_MIO_TCP_LISTENER_BIND | OP_BP_MIO_TCP_STREAM_CONNECT | OP_BP_MIO_UDP_SOCKET_BIND => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let Some(addr) = read_mio_addr(bytes) else {
                write_response(vm_id, seq, STATUS_OK, (-4i64) as u64, 0);
                return DispatchOutcome::Resume;
            };
            let mut socket_id = 0u32;
            let status = crate::hv::with_guest_broker_context(vm_id, || match op {
                OP_BP_MIO_TCP_SOCKET_CREATE => unsafe {
                    crate::mio_compat::mio_tcp_socket_create_host(u32::from(addr.family), &mut socket_id)
                },
                OP_BP_MIO_TCP_LISTENER_BIND => unsafe {
                    crate::mio_compat::mio_tcp_listener_bind_host(addr, &mut socket_id)
                },
                OP_BP_MIO_TCP_STREAM_CONNECT => unsafe {
                    crate::mio_compat::mio_tcp_stream_connect_host(addr, &mut socket_id)
                },
                _ => unsafe { crate::mio_compat::mio_udp_socket_bind_host(addr, &mut socket_id) },
            });
            if status == 0 {
                write_response(vm_id, seq, STATUS_OK, socket_id as u64, 0);
            } else {
                write_response(vm_id, seq, STATUS_OK, (status as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_MIO_TCP_SOCKET_BIND | OP_BP_MIO_TCP_SOCKET_CONNECT => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let addr = read_mio_addr(unsafe { &(&(*p).payload)[..n] });
            let rc = crate::hv::with_guest_broker_context(vm_id, || {
                match (u32::try_from(arg0), addr) {
                    (Ok(id), Some(addr)) if op == OP_BP_MIO_TCP_SOCKET_BIND =>
                        crate::mio_compat::mio_tcp_socket_bind_host(id, addr),
                    (Ok(id), Some(addr)) => crate::mio_compat::mio_tcp_socket_connect_host(id, addr),
                    _ => -4,
                }
            });
            write_response(vm_id, seq, STATUS_OK, rc as i64 as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_TCP_SOCKET_LISTEN => {
            let rc = crate::hv::with_guest_broker_context(vm_id, || {
                match (u32::try_from(arg0), u32::try_from(arg1)) {
                    (Ok(id), Ok(backlog)) => crate::mio_compat::mio_tcp_socket_listen_host(id, backlog),
                    _ => -4,
                }
            });
            write_response(vm_id, seq, STATUS_OK, rc as i64 as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_SOCKET_CLOSE => {
            let rc = crate::hv::with_guest_broker_context(vm_id, || unsafe {
                crate::mio_compat::mio_socket_close_host(arg0 as u32)
            });
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_SOCKET_SHUTDOWN => {
            let rc = crate::hv::with_guest_broker_context(vm_id, || {
                match u32::try_from(arg1) {
                    Ok(how) => crate::mio_compat::mio_socket_shutdown_host(arg0 as u32, how),
                    Err(_) => -4,
                }
            });
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_TIMEZONE_OFFSET_SECONDS => {
            let offset = crate::locale::utc_offset_seconds((arg0 as i64).max(0) as u64);
            write_response(vm_id, seq, STATUS_OK, offset as i64 as u64, 0);
            DispatchOutcome::Resume
        }
        OP_VMEM_RESERVE => {
            let Ok(size) = usize::try_from(arg0) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            match crate::hv::memory::guest_vmem::reserve_for_vm(vm_id, size) {
                Ok(base) => write_response(vm_id, seq, STATUS_OK, base, 0),
                Err(_) => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        OP_VMEM_COMMIT => {
            let Ok(size) = usize::try_from(arg1) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            match crate::hv::memory::guest_vmem::commit_for_vm(vm_id, arg0, size) {
                Ok(()) => write_response(vm_id, seq, STATUS_OK, 0, 0),
                Err(_) => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        OP_VMEM_DECOMMIT => {
            let Ok(size) = usize::try_from(arg1) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            match crate::hv::memory::guest_vmem::decommit_for_vm(vm_id, arg0, size, || {
                crate::hv::vpid::invalidate_active_guest_translations(vm_id, "guest-vmem-decommit")
            }) {
                Ok(freed) => write_response(vm_id, seq, STATUS_OK, freed as u64, 0),
                Err(_) => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        OP_VMEM_RELEASE => {
            let Ok(size) = usize::try_from(arg1) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            match crate::hv::memory::guest_vmem::release_for_vm(vm_id, arg0, size, || {
                crate::hv::vpid::invalidate_active_guest_translations(vm_id, "guest-vmem-release")
            }) {
                Ok(freed) => write_response(vm_id, seq, STATUS_OK, freed as u64, 0),
                Err(_) => write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0),
            }
            DispatchOutcome::Resume
        }
        OP_BP_MIO_SOCKET_OPTION => {
            let rc = crate::hv::with_guest_broker_context(vm_id, || {
                match u32::try_from(arg0) {
                    Ok(socket) => crate::mio_compat::mio_socket_option_host(
                        socket, (arg1 >> 32) as u32, arg1 as u32 as i32,
                    ),
                    Err(_) => -4,
                }
            });
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_SOCKET_LOCAL_ADDR | OP_BP_MIO_SOCKET_PEER_ADDR => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let mut addr = crate::mio_compat::TrueosMioSocketAddr::default();
            let rc = crate::hv::with_guest_broker_context(vm_id, || {
                if op == OP_BP_MIO_SOCKET_LOCAL_ADDR {
                    unsafe { crate::mio_compat::mio_socket_local_addr_host(arg0 as u32, &mut addr) }
                } else {
                    unsafe { crate::mio_compat::mio_socket_peer_addr_host(arg0 as u32, &mut addr) }
                }
            });
            if rc == 0 {
                let out = unsafe { &mut (&mut (*p).payload)[..PAYLOAD_CAP] };
                let len = if write_mio_addr(out, addr) {
                    MIO_ADDR_BYTES as u32
                } else {
                    0
                };
                write_response(vm_id, seq, STATUS_OK, 0, len);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_MIO_SOCKET_TAKE_ERROR => {
            let rc = crate::hv::with_guest_broker_context(vm_id, || unsafe {
                crate::mio_compat::mio_socket_take_error_host(arg0 as u32)
            });
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_TCP_STREAM_READ => {
            let peek = arg1 & MIO_TCP_READ_PEEK != 0;
            let want = core::cmp::min((arg1 & !MIO_TCP_READ_PEEK) as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let out = unsafe { &mut (&mut (*p).payload)[..want] };
            let rc = crate::hv::with_guest_broker_context(vm_id, || unsafe {
                if peek {
                    crate::mio_compat::mio_tcp_stream_peek_host(arg0 as u32, out.as_mut_ptr(), want)
                } else {
                    crate::mio_compat::mio_tcp_stream_read_host(arg0 as u32, out.as_mut_ptr(), want)
                }
            });
            let len = if rc > 0 { rc as u32 } else { 0 };
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, len);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_TCP_STREAM_WRITE => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let rc = crate::hv::with_guest_broker_context(vm_id, || unsafe {
                crate::mio_compat::mio_tcp_stream_write_host(
                    arg0 as u32,
                    bytes.as_ptr(),
                    bytes.len(),
                )
            });
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_UDP_SOCKET_CONNECT => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let Some(addr) = read_mio_addr(bytes) else {
                write_response(vm_id, seq, STATUS_OK, (-4i64) as u64, 0);
                return DispatchOutcome::Resume;
            };
            let rc = crate::hv::with_guest_broker_context(vm_id, || unsafe {
                crate::mio_compat::mio_udp_socket_connect_host(arg0 as u32, addr)
            });
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_UDP_SOCKET_SEND_TO => {
            let n = core::cmp::min(req_len as usize, PAYLOAD_CAP);
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let bytes = unsafe { &(&(*p).payload)[..n] };
            let Some(addr) = read_mio_addr(bytes) else {
                write_response(vm_id, seq, STATUS_OK, (-4i64) as u64, 0);
                return DispatchOutcome::Resume;
            };
            let data_len = core::cmp::min(arg1 as usize, n.saturating_sub(MIO_ADDR_BYTES));
            let data = &bytes[MIO_ADDR_BYTES..MIO_ADDR_BYTES + data_len];
            let rc = crate::hv::with_guest_broker_context(vm_id, || unsafe {
                crate::mio_compat::mio_udp_socket_send_to_host(
                    arg0 as u32,
                    addr,
                    data.as_ptr(),
                    data.len(),
                )
            });
            write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            DispatchOutcome::Resume
        }
        OP_BP_MIO_UDP_SOCKET_RECV_FROM => {
            let peek = arg1 & trueos_vm::vmcall::MIO_UDP_READ_PEEK != 0;
            let want = core::cmp::min(
                (arg1 & !trueos_vm::vmcall::MIO_UDP_READ_PEEK) as usize,
                PAYLOAD_CAP.saturating_sub(MIO_ADDR_BYTES),
            );
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let payload = unsafe { &mut (*p).payload };
            let mut addr = crate::mio_compat::TrueosMioSocketAddr::default();
            let rc = crate::hv::with_guest_broker_context(vm_id, || unsafe {
                crate::mio_compat::mio_udp_socket_receive_host(
                    arg0 as u32,
                    &mut addr,
                    payload[MIO_ADDR_BYTES..].as_mut_ptr(),
                    want,
                    peek,
                )
            });
            if rc >= 0 {
                let _ = write_mio_addr(&mut payload[..MIO_ADDR_BYTES], addr);
                write_response(
                    vm_id,
                    seq,
                    STATUS_OK,
                    rc as u64,
                    (MIO_ADDR_BYTES + rc as usize) as u32,
                );
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        OP_BP_MIO_TCP_LISTENER_ACCEPT => {
            let Some(p) = host_ptr(vm_id) else {
                write_response(vm_id, seq, STATUS_BAD_ARG, 0, 0);
                return DispatchOutcome::Resume;
            };
            let mut socket_id = 0u32;
            let mut addr = crate::mio_compat::TrueosMioSocketAddr::default();
            let rc = crate::hv::with_guest_broker_context(vm_id, || unsafe {
                crate::mio_compat::mio_tcp_listener_accept_host(
                    arg0 as u32,
                    &mut socket_id,
                    &mut addr,
                )
            });
            if rc == 0 {
                let out = unsafe { &mut (&mut (*p).payload)[..PAYLOAD_CAP] };
                let len = if write_mio_addr(out, addr) {
                    MIO_ADDR_BYTES as u32
                } else {
                    0
                };
                write_response(vm_id, seq, STATUS_OK, socket_id as u64, len);
            } else {
                write_response(vm_id, seq, STATUS_OK, (rc as i64) as u64, 0);
            }
            DispatchOutcome::Resume
        }
        _ => {
            hvlogf(format_args!(
                "hv: vm{} reporting: vmcall unknown op=0x{:02X} seq={}",
                vm_id, op, seq
            ));
            write_response(vm_id, seq, STATUS_UNKNOWN_OP, 0, 0);
            DispatchOutcome::Resume
        }
    }
}
