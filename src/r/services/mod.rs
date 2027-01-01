//! Long-lived kernel service authorities and worker control planes.
pub(crate) mod codex_input_service;
pub(crate) mod codex_progress_service;
pub(crate) mod ide_workspace_service;
pub(crate) mod ide_source_service;

pub mod gamepad_control_service;
pub(crate) mod gna_service;
pub(crate) mod voice_keyword_service;

pub mod hid_udp_service;
pub(crate) mod hda_service;
pub(crate) mod surf_font_service;
pub(crate) mod surf_download_service;
pub(crate) mod surf_image_policy;
pub(crate) mod surf_image_service;
mod surf_svg_cache;
mod surf_svg_policy;
pub(crate) mod hyperv_mcp_http;
pub(crate) mod surf_mcp_registry;
pub mod hyperv_mcp_service;
pub(crate) mod filesystem_mcp_http;
pub(crate) mod filesystem_mcp_service;
pub(crate) mod mcp_http;
pub(crate) mod network_mcp_http;
pub(crate) mod network_mcp_service;
pub(crate) mod image_open_service;
pub mod keyboard_control_service;
pub mod media_service;
pub(crate) mod microemoji_mask_service;
mod microfont_line_overlap;
pub(crate) mod microfont_mask_service;
pub mod mouse_motion_service;

pub(crate) mod shell3_font_service;
pub mod spawn_service;
pub(crate) mod tpm_service;
pub mod vcpy_service;
pub(crate) mod video_open_service;
pub mod video_service;
pub(crate) mod live_video_service;
pub(crate) mod audio_http;
pub(crate) mod audio_playback;
