//! Account-scoped discovery for live Hull browser MCP endpoints.

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use serde_json::json;

pub(crate) const VFILE_PREFIX: &str = "vFile:hull-mcp/";

pub(crate) fn is_read(path: &str) -> bool {
    path == "vFile:hull-mcp/list"
}

pub(crate) fn read_for_owner(owner: u32, path: &str) -> Result<Vec<u8>, i32> {
    if !is_read(path) {
        return Err(-2);
    }
    let actor = crate::r::fs::trueosfs::authorized::actor_from_owner(owner).map_err(|_| -1)?;
    let caller_account = crate::access_key_db::codex_mcp_account(actor).ok_or(-1)?;
    let mut servers = Vec::new();
    for (receipt, vm) in crate::hv::matrix::running_apps_by_archive("hull") {
        if crate::access_key_db::hull_mcp_instance_account(vm) != Some(caller_account) {
            continue;
        }
        let Some(port) = crate::allports::hull_mcp_tcp_port(vm) else {
            continue;
        };
        let slot: String = receipt
            .slot
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
            .collect();
        let name = format!("hull_instance_{}_{}", slot, receipt.lifetime);
        servers.push(json!({
            "name": name,
            "url": format!("http://127.0.0.1:{port}/mcp"),
            "matrix_slot": receipt.slot,
            "lifetime": receipt.lifetime,
            "vm_slot": vm,
        }));
    }
    serde_json::to_vec(&json!({"servers": servers})).map_err(|_| -1)
}
