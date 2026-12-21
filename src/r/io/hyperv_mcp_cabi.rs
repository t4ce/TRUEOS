//! C ABI trampolines for the kernel `HyperVMCP` service authority.

extern crate alloc;

use alloc::string::String;
use core::{slice, str};

use crate::r::services::hyperv_mcp_service::{
    self, AppHandle, DockCorner, HyperVMcpError, StartAppRequest,
};

fn decode_dock_corner(raw: u8) -> Option<DockCorner> {
    match raw {
        1 => Some(DockCorner::TopLeft),
        2 => Some(DockCorner::TopRight),
        3 => Some(DockCorner::BottomLeft),
        4 => Some(DockCorner::BottomRight),
        _ => None,
    }
}

fn encode_error(err: HyperVMcpError) -> i32 {
    match err {
        HyperVMcpError::NotFound => -2,
        HyperVMcpError::NotWired => -38,
        HyperVMcpError::InvalidHandle => -22,
        HyperVMcpError::Busy => -16,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_start_app(
    app_id_ptr: *const u8,
    app_id_len: usize,
    dock_corner: u8,
    out_handle: *mut u64,
) -> i32 {
    if app_id_ptr.is_null() || out_handle.is_null() {
        return -22;
    }
    let bytes = unsafe { slice::from_raw_parts(app_id_ptr, app_id_len) };
    let Ok(app_id) = str::from_utf8(bytes) else {
        return -22;
    };
    let req = StartAppRequest {
        app_id: String::from(app_id),
        dock_corner: decode_dock_corner(dock_corner),
    };
    match hyperv_mcp_service::start_app(req) {
        Ok(handle) => {
            unsafe { *out_handle = handle.0 };
            0
        }
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_stop_app(handle: u64) -> i32 {
    match hyperv_mcp_service::stop_app(AppHandle(handle)) {
        Ok(()) => 0,
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_pause_app(handle: u64) -> i32 {
    match hyperv_mcp_service::pause_app(AppHandle(handle)) {
        Ok(()) => 0,
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_resume_app(handle: u64) -> i32 {
    match hyperv_mcp_service::resume_app(AppHandle(handle)) {
        Ok(()) => 0,
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_kill_app(handle: u64) -> i32 {
    match hyperv_mcp_service::kill_app(AppHandle(handle)) {
        Ok(()) => 0,
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_refresh_apps() -> u64 {
    hyperv_mcp_service::refresh_apps()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_probe() -> i32 {
    if hyperv_mcp_service::probe().healthy {
        1
    } else {
        0
    }
}
