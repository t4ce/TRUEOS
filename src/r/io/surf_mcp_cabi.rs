//! Direct kernel query ABI for account-scoped live Surf browser MCP endpoints.
//! Avoids routing live service discovery through virtual filesystem paths.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_surf_mcp_list_v1(
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    let cap = out_cap.min(trueos_vm::vmcall::PAYLOAD_CAP);
    if cap == 0 || out_ptr.is_null() {
        return -1;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, cap) };
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SURF_MCP_LIST_V1,
            cap as u64,
            0,
            &[],
            out,
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return -3;
        }
        let rc = rc as isize;
        return if rc > cap as isize { -1 } else { rc };
    }
    let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else {
        return -3;
    };
    let Some(out) = crate::native_abi::abi_write_bytes(out_ptr, cap) else {
        return -1;
    };
    let owner = crate::r::io::async_fs_cabi::owner_for_vm(vm);
    match crate::r::services::surf_mcp_registry::list_for_owner(owner) {
        Ok(bytes) if bytes.len() <= cap => {
            out[..bytes.len()].copy_from_slice(&bytes);
            bytes.len() as isize
        }
        Ok(_) => -2,
        Err(code) => code as isize,
    }
}
