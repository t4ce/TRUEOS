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
    unsafe {
        trueos_cabi_hyperv_mcp_start_app_in_window(
            app_id_ptr,
            app_id_len,
            dock_corner,
            0,
            out_handle,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_start_app_in_window(
    app_id_ptr: *const u8,
    app_id_len: usize,
    dock_corner: u8,
    target_window: u32,
    out_handle: *mut u64,
) -> i32 {
    if app_id_ptr.is_null() || out_handle.is_null() {
        return -22;
    }
    let bytes = unsafe { slice::from_raw_parts(app_id_ptr, app_id_len) };
    let Ok(app_id) = str::from_utf8(bytes) else {
        return -22;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let arg1 = u64::from(target_window) | (u64::from(dock_corner) << 32);
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHELL3_WINDOW_V1,
            4,
            arg1,
            bytes,
            &mut [],
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return -3;
        }
        let rc = rc as i64;
        if rc > 0 {
            unsafe { *out_handle = rc as u64 };
            return 0;
        }
        return rc as i32;
    }
    let req = StartAppRequest {
        app_id: String::from(app_id),
        dock_corner: decode_dock_corner(dock_corner),
        target_window: (target_window != 0).then_some(target_window),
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
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHELL3_WINDOW_V1,
            5,
            handle,
            &[],
            &mut [],
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return -3;
        }
        return (rc as i64) as i32;
    }
    match hyperv_mcp_service::stop_app(AppHandle(handle)) {
        Ok(()) => 0,
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_pause_app(handle: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHELL3_WINDOW_V1,
            6,
            handle,
            &[],
            &mut [],
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return -3;
        }
        return (rc as i64) as i32;
    }
    match hyperv_mcp_service::pause_app(AppHandle(handle)) {
        Ok(()) => 0,
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_resume_app(handle: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHELL3_WINDOW_V1,
            7,
            handle,
            &[],
            &mut [],
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return -3;
        }
        return (rc as i64) as i32;
    }
    match hyperv_mcp_service::resume_app(AppHandle(handle)) {
        Ok(()) => 0,
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_kill_app(handle: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHELL3_WINDOW_V1,
            8,
            handle,
            &[],
            &mut [],
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return -3;
        }
        return (rc as i64) as i32;
    }
    match hyperv_mcp_service::kill_app(AppHandle(handle)) {
        Ok(()) => 0,
        Err(err) => encode_error(err),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_refresh_apps() -> u64 {
    hyperv_mcp_service::refresh_apps()
}

/// Publish the complete successfully fetched online catalogue from the Apps buildin. Names are
/// newline-separated archive basenames; the MCP service validates them and performs no network
/// I/O. Calls from other guest programs are rejected.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_publish_online_apps_v1(
    apps_ptr: *const u8,
    apps_len: usize,
) -> i32 {
    const MAX_CATALOG_BYTES: usize = 256 * 1024;
    if apps_ptr.is_null() || apps_len > MAX_CATALOG_BYTES {
        return -22;
    }
    if let Some(vm) = crate::hv::current_hull_guest_context_vm_id()
        && crate::hv::app_vm_archive(vm).as_deref() != Some("apps.bp")
    {
        return -1;
    }
    let bytes = unsafe { slice::from_raw_parts(apps_ptr, apps_len) };
    let Ok(text) = str::from_utf8(bytes) else {
        return -22;
    };
    let archives: alloc::vec::Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(String::from)
        .collect();
    match hyperv_mcp_service::publish_online_catalog(&archives) {
        Ok(_) => archives.len().min(i32::MAX as usize) as i32,
        Err(_) => -22,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_hyperv_mcp_probe() -> i32 {
    if hyperv_mcp_service::probe().healthy {
        1
    } else {
        0
    }
}
