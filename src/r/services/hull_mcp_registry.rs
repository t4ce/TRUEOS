//! Account-scoped kernel registry for live Hull browser MCP endpoints.
//!
//! Endpoints are registered when a Hull instance actually binds its loopback
//! MCP listener, instead of relying on filesystem-style discovery. The
//! `vFile:hull-mcp/list` read path remains as a thin compatibility shim over
//! `list_for_actor`.

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use serde_json::json;
use spin::Mutex;
use trueos_crypto::AccountId;

pub(crate) const VFILE_PREFIX: &str = "vFile:hull-mcp/";

#[derive(Clone, Debug, PartialEq, Eq)]
struct RegisteredEndpoint {
    vm: u8,
    run: u64,
    slot: String,
    lifetime: u64,
    has_receipt: bool,
    port: u16,
    account: Option<AccountId>,
    name: String,
    url: String,
}

static LIVE_ENDPOINTS: Mutex<Vec<RegisteredEndpoint>> = Mutex::new(Vec::new());

pub(crate) fn is_read(path: &str) -> bool {
    path == "vFile:hull-mcp/list"
}

fn sanitize_slot_name(slot: &str) -> String {
    slot.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect()
}

fn build_endpoint(
    vm: u8,
    run: u64,
    slot: String,
    lifetime: u64,
    has_receipt: bool,
    port: u16,
    account: Option<AccountId>,
) -> RegisteredEndpoint {
    let name = format!("hull_instance_{}_{}", sanitize_slot_name(&slot), lifetime);
    let url = format!("http://127.0.0.1:{port}/mcp");
    RegisteredEndpoint {
        vm,
        run,
        slot,
        lifetime,
        has_receipt,
        port,
        account,
        name,
        url,
    }
}

fn refresh_and_check_live(entry: &mut RegisteredEndpoint) -> bool {
    if crate::hv::vm_run_generation(entry.vm) != Some(entry.run) {
        return false;
    }
    if crate::access_key_db::hull_mcp_instance_account(entry.vm) != Some(entry.account) {
        return false;
    }
    if !entry.has_receipt {
        if let Some(receipt) = crate::hv::matrix::receipt_for_vm(entry.vm) {
            entry.slot = receipt.slot;
            entry.lifetime = receipt.lifetime;
            entry.name = format!(
                "hull_instance_{}_{}",
                sanitize_slot_name(&entry.slot),
                entry.lifetime
            );
            entry.has_receipt = true;
        } else {
            return true;
        }
    }
    crate::hv::matrix::running_app(&entry.slot, entry.lifetime).is_some()
}

/// Record that a Hull instance's MCP listener has bound its assigned port.
pub(crate) fn register_listener(vm: u8, port: u16, account: Option<AccountId>) {
    let Some(run) = crate::hv::vm_run_generation(vm) else {
        return;
    };
    let (slot, lifetime, has_receipt) = match crate::hv::matrix::receipt_for_vm(vm) {
        Some(receipt) => (receipt.slot, receipt.lifetime, true),
        None => (format!("hull{vm}"), run, false),
    };
    let entry = build_endpoint(vm, run, slot, lifetime, has_receipt, port, account);
    let mut endpoints = LIVE_ENDPOINTS.lock();
    endpoints.retain(|existing| existing.vm != vm && existing.port != port);
    endpoints.push(entry);
}

/// Remove any registered Hull MCP endpoint owned by `vm`.
#[allow(dead_code)]
pub(crate) fn unregister_vm(vm: u8) {
    LIVE_ENDPOINTS.lock().retain(|entry| entry.vm != vm);
}

fn live_endpoints_for_account(caller_account: Option<AccountId>) -> Vec<RegisteredEndpoint> {
    let mut endpoints = LIVE_ENDPOINTS.lock();
    endpoints.retain_mut(refresh_and_check_live);
    endpoints
        .iter()
        .filter(|entry| entry.account == caller_account)
        .cloned()
        .collect()
}

/// Structured discovery directly from the kernel registry (no filesystem path).
pub(crate) fn list_for_actor(
    actor: crate::r::fs::trueosfs::authorized::Actor,
) -> Result<Vec<u8>, i32> {
    let caller_account = crate::access_key_db::codex_mcp_account(actor).ok_or(-1)?;
    let servers: Vec<_> = live_endpoints_for_account(caller_account)
        .into_iter()
        .map(|entry| {
            json!({
                "name": entry.name,
                "url": entry.url,
                "matrix_slot": entry.slot,
                "lifetime": entry.lifetime,
                "vm_slot": entry.vm,
            })
        })
        .collect();
    serde_json::to_vec(&json!({"servers": servers})).map_err(|_| -1)
}

/// Human-readable snapshot of currently registered Hull MCP listeners.
pub(crate) fn summary_lines() -> Vec<String> {
    let mut endpoints = LIVE_ENDPOINTS.lock();
    endpoints.retain_mut(refresh_and_check_live);
    if endpoints.is_empty() {
        return alloc::vec![String::from("hull-mcp: no live endpoints registered")];
    }
    let mut lines = alloc::vec![format!(
        "hull-mcp: {} live endpoint(s)",
        endpoints.len()
    )];
    for entry in endpoints.iter() {
        lines.push(format!(
            "  {}  {}  slot={} vm={}",
            entry.name, entry.url, entry.slot, entry.vm
        ));
    }
    lines
}

pub(crate) fn list_for_owner(owner: u32) -> Result<Vec<u8>, i32> {
    let actor = crate::r::fs::trueosfs::authorized::actor_from_owner(owner).map_err(|_| -1)?;
    list_for_actor(actor)
}

pub(crate) fn read_for_owner(owner: u32, path: &str) -> Result<Vec<u8>, i32> {
    if !is_read(path) {
        return Err(-2);
    }
    list_for_owner(owner)
}
