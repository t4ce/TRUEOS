//! Loopback HTTP/JSON-RPC MCP endpoint sitting in front of `hyperv_mcp_service`.
//!
//! Listens on `127.0.0.1:HYPERV_MCP_TCP_PORT` (42129) and dispatches `POST /mcp`
//! JSON-RPC requests (`initialize`, `tools/list`, `tools/call`) directly to
//! `crate::r::services::hyperv_mcp_service`.

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use serde_json::Value;

use crate::allports::services::HYPERV_MCP_TCP_PORT;
use crate::r::services::hyperv_mcp_service::{
    self, AppHandle, DockCorner, HyperVMcpError, StartAppRequest,
};

pub const LISTEN_PORT: u16 = HYPERV_MCP_TCP_PORT;

const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MCP_PATH: &str = "/mcp";
const LOCAL_HOST: &str = "127.0.0.1:42129";

/// Dispatch a single JSON-RPC / MCP request body and return `(http_status, json_body)`.
pub fn handle_mcp_request(body: &[u8]) -> (u16, String) {
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return rpc_error("null", -32700, "Parse error");
    };
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return rpc_error("null", -32600, "Invalid Request");
    }
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return rpc_error("null", -32600, "Invalid Request");
    };
    match method {
        "initialize" => {
            let Some(id) = request.get("id") else {
                return (202, String::new());
            };
            let id = id.to_string();
            let requested = request
                .get("params")
                .and_then(|params| params.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = if SUPPORTED_VERSIONS.contains(&requested) {
                requested
            } else {
                SUPPORTED_VERSIONS[0]
            };
            (
                200,
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"{version}","serverInfo":{{"name":"hyperv-mcp","version":"0.1.0"}},"capabilities":{{"tools":{{}}}},"instructions":"list_apps is preloaded from the kernel build with the Buildins seed and optional Blueprints apps.json seed. Call it before requesting an online refresh; installed and online fields report current AppDB and App Store evidence."}}}}}}}}"#
                ),
            )
        }
        "notifications/initialized" | "notifications/cancelled" => (202, String::new()),
        "ping" => {
            let Some(id) = request.get("id") else {
                return (202, String::new());
            };
            let id = id.to_string();
            (
                200,
                format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#),
            )
        }
        "tools/list" => {
            let Some(id) = request.get("id") else {
                return (202, String::new());
            };
            let id = id.to_string();
            let seed_summary = hyperv_mcp_service::seeded_catalog_description();
            (
                200,
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":[{{"name":"list_apps","description":"Immediate no-network catalog. {seed_summary}. Also returns installed/online evidence and tracked running instances.","inputSchema":{{"type":"object","properties":{{}},"additionalProperties":false}}}},{{"name":"refresh_apps","description":"Asynchronously ask the App Store to reload the upstream catalogue, then call list_apps to observe the new revision","inputSchema":{{"type":"object","properties":{{}},"additionalProperties":false}}}},{{"name":"start_app","description":"Launch an installed app or install-and-launch an online catalogue app by ID. Wait up to 3 seconds for a directly launched app to report VM admission, failure, or exit, and return its Matrix slot when known. An online request reports App Store controller progress without claiming the requested app started. Terminal apps open in a fresh Shell3; UI4-only and headless apps stay in their Matrix slot without taking over the caller terminal","inputSchema":{{"type":"object","properties":{{"app_id":{{"type":"string","description":"App or blueprint identifier"}},"dock_corner":{{"type":"string","enum":["TopLeft","TopRight","BottomLeft","BottomRight"]}},"target_window":{{"type":"integer","minimum":0}}}},"required":["app_id"],"additionalProperties":false}}}},{{"name":"stop_app","description":"Gracefully stop a running app handle","inputSchema":{{"type":"object","properties":{{"handle":{{"type":"integer","minimum":1}}}},"required":["handle"],"additionalProperties":false}}}},{{"name":"pause_app","description":"Pause a running app handle","inputSchema":{{"type":"object","properties":{{"handle":{{"type":"integer","minimum":1}}}},"required":["handle"],"additionalProperties":false}}}},{{"name":"resume_app","description":"Resume a paused app handle","inputSchema":{{"type":"object","properties":{{"handle":{{"type":"integer","minimum":1}}}},"required":["handle"],"additionalProperties":false}}}},{{"name":"kill_app","description":"Force-terminate a running app handle","inputSchema":{{"type":"object","properties":{{"handle":{{"type":"integer","minimum":1}}}},"required":["handle"],"additionalProperties":false}}}},{{"name":"status","description":"Return snapshots for all tracked app handles","inputSchema":{{"type":"object","properties":{{}},"additionalProperties":false}}}},{{"name":"predict","description":"Return a placeholder prediction for a single prompt string","inputSchema":{{"type":"object","properties":{{"input":{{"type":"string","description":"Prompt text"}}}},"required":["input"],"additionalProperties":false}}}},{{"name":"probe","description":"Check HyperVMCP service health, running app count, embedded seed counts, installed apps, and online catalogue state","inputSchema":{{"type":"object","properties":{{}},"additionalProperties":false}}}}]}}}}"#
                ),
            )
        }
        "tools/call" => {
            let Some(id) = request.get("id") else {
                return (202, String::new());
            };
            let params = request.get("params").unwrap_or(&Value::Null);
            handle_tool_call(&id.to_string(), params)
        }
        _ => {
            let Some(id) = request.get("id") else {
                return (202, String::new());
            };
            rpc_error(&id.to_string(), -32601, "Method not found")
        }
    }
}

/// Production MCP entry point. All calls except `start_app` use the immediate dispatcher; a launch
/// gets a bounded observation window so its tool result can contain lifecycle evidence instead of
/// merely a handle that still has to be checked by the caller.
async fn handle_mcp_request_observed(body: &[u8]) -> (u16, String) {
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return handle_mcp_request(body);
    };
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return handle_mcp_request(body);
    }
    let Some(id) = request.get("id") else {
        return handle_mcp_request(body);
    };
    let Some(params) = request.get("params") else {
        return handle_mcp_request(body);
    };
    if params.get("name").and_then(Value::as_str) != Some("start_app") {
        return handle_mcp_request(body);
    }
    let id = id.to_string();
    let args = params.get("arguments").unwrap_or(&Value::Null);
    let Some(app_id) = args.get("app_id").and_then(Value::as_str) else {
        return invalid_params(&id, "missing app_id");
    };
    let dock_corner = args
        .get("dock_corner")
        .and_then(Value::as_str)
        .and_then(|corner| match corner {
            "TopLeft" => Some(DockCorner::TopLeft),
            "TopRight" => Some(DockCorner::TopRight),
            "BottomLeft" => Some(DockCorner::BottomLeft),
            "BottomRight" => Some(DockCorner::BottomRight),
            _ => None,
        });
    let target_window = args
        .get("target_window")
        .and_then(Value::as_u64)
        .map(|window| window as u32);
    let request = StartAppRequest {
        app_id: String::from(app_id),
        dock_corner,
        target_window,
    };
    match hyperv_mcp_service::start_app_detailed(request) {
        Ok(handle) => match hyperv_mcp_service::wait_for_start_app(handle).await {
            Some(status) => tool_ok(&id, &start_observation_payload(&status)),
            None => mcp_error(&id, HyperVMcpError::InvalidHandle),
        },
        Err(error) => tool_error(&id, &error),
    }
}

fn rpc_error(id: &str, code: i32, message: &str) -> (u16, String) {
    (
        200,
        format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":"{message}"}}}}"#),
    )
}

fn invalid_params(id: &str, message: &str) -> (u16, String) {
    rpc_error(id, -32602, message)
}

fn tool_ok(id: &str, payload_json: &str) -> (u16, String) {
    let mut escaped = String::with_capacity(payload_json.len() + 8);
    for ch in payload_json.chars() {
        match ch {
            '"' => escaped.push_str(r#"\""#),
            '\\' => escaped.push_str(r#"\\"#),
            '\n' => escaped.push_str(r#"\n"#),
            '\r' => escaped.push_str(r#"\r"#),
            '\t' => escaped.push_str(r#"\t"#),
            c => escaped.push(c),
        }
    }
    (
        200,
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"content":[{{"type":"text","text":"{escaped}"}}],"isError":false}}}}"#
        ),
    )
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str(r#"\""#),
            '\\' => out.push_str(r#"\\"#),
            '\n' => out.push_str(r#"\n"#),
            '\r' => out.push_str(r#"\r"#),
            '\t' => out.push_str(r#"\t"#),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn optional_json_string(value: Option<&str>) -> String {
    value.map_or_else(|| String::from("null"), json_string)
}

fn start_observation_payload(status: &hyperv_mcp_service::StartAppStatus) -> String {
    use crate::shell3::service::AppLaunchSource;
    use hyperv_mcp_service::StartAppPhase;

    let source = match status.source {
        Some(AppLaunchSource::AppDb) => "appdb",
        Some(AppLaunchSource::AppStoreRequested) => "app_store_requested",
        Some(AppLaunchSource::AppStoreDownloaded) => "app_store",
        None => "unknown",
    };
    let controller = matches!(status.source, Some(AppLaunchSource::AppStoreRequested));
    let reported_error = status.error.as_deref().or_else(|| {
        controller
            .then_some(status.exit_reason.as_deref())
            .flatten()
            .and_then(|reason| reason.strip_prefix("apps:info:"))
    });
    let state = if controller {
        match status.phase {
            StartAppPhase::Failed => "app_store_failed",
            StartAppPhase::Exited if reported_error.is_some() => "app_store_failed",
            StartAppPhase::Exited => "app_store_finished_unverified",
            StartAppPhase::Queued | StartAppPhase::Started => "pending_online_launch",
        }
    } else {
        match status.phase {
            StartAppPhase::Queued => "pending",
            StartAppPhase::Started => "started",
            StartAppPhase::Exited => "exited",
            StartAppPhase::Failed => "failed",
        }
    };
    let message = match (controller, status.phase) {
        (false, StartAppPhase::Started) => {
            "The launch worker reported VM admission. This confirms the app VM started; it does not prove that the UI is usable or that it will remain running."
        }
        (false, StartAppPhase::Queued) => {
            "Launch admission succeeded, but no VM start or failure was reported within 3000 ms. Startup remains unverified."
        }
        (false, StartAppPhase::Exited) => {
            "The VM started and exited during the observation window. See exit_reason for the reported cause, if any."
        }
        (false, StartAppPhase::Failed) => {
            "The launch worker reported that the app failed before or during VM startup."
        }
        (true, StartAppPhase::Failed) => {
            "The App Store launch controller failed. The requested online app was not confirmed running."
        }
        (true, StartAppPhase::Exited) if reported_error.is_some() => {
            "The App Store reported an error while fetching or preparing the online app. The requested app was not confirmed running."
        }
        (true, StartAppPhase::Exited) => {
            "The App Store controller exited. The requested online app may still have been handled, but MCP did not receive a confirmed app launch."
        }
        (true, StartAppPhase::Queued | StartAppPhase::Started) => {
            "The app was not in AppDB, so an online pull was requested. App Store is handling the fetch and separate app launch; the requested app has not been confirmed running."
        }
    };
    let vm_slot = status.vm.map_or_else(|| String::from("null"), |vm| vm.to_string());
    let app_slot = if controller {
        String::from("null")
    } else {
        json_string(&status.slot)
    };
    let app_vm_slot = if controller {
        String::from("null")
    } else {
        vm_slot.clone()
    };
    let controller_field = if controller {
        let phase = match status.phase {
            StartAppPhase::Queued => "queued",
            StartAppPhase::Started => "started",
            StartAppPhase::Exited => "exited",
            StartAppPhase::Failed => "failed",
        };
        format!(
            r#","app_store_controller":{{"phase":"{phase}","matrix_slot":{},"vm_slot":{vm_slot}}}"#,
            json_string(&status.slot)
        )
    } else {
        String::new()
    };
    format!(
        r#"{{"handle":{},"app_id":{},"state":"{state}","source":"{source}","matrix_slot":{app_slot},"vm_slot":{app_vm_slot},"confirmed_started":{},"message":{},"error":{},"exit_reason":{}{controller_field}}}"#,
        status.handle.0,
        json_string(&status.app_id),
        !controller && status.phase == StartAppPhase::Started,
        json_string(message),
        optional_json_string(reported_error),
        optional_json_string(status.exit_reason.as_deref()),
    )
}

fn handle_tool_call(id: &str, params: &Value) -> (u16, String) {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return invalid_params(id, "missing tool name");
    };
    let args = params.get("arguments").unwrap_or(&Value::Null);
    match name {
        "predict" => {
            let Some(input) = args.get("input").and_then(Value::as_str) else {
                return invalid_params(id, "missing input");
            };
            let payload = format!(r#"{{"prediction":{}}}"#, json_string(input));
            tool_ok(id, &payload)
        }
        "probe" => {
            let p = hyperv_mcp_service::probe();
            let payload = format!(
                r#"{{"healthy":{},"running_apps":{},"refresh_seq":{},"online_catalog_apps":{},"online_catalog_revision":{},"seeded_buildins":{},"seeded_blueprints":{}}}"#,
                p.healthy,
                p.running_apps,
                p.refresh_seq,
                p.online_catalog_apps,
                p.online_catalog_revision,
                p.seeded_buildins,
                p.seeded_blueprints
            );
            tool_ok(id, &payload)
        }
        "refresh_apps" => {
            let seq = hyperv_mcp_service::refresh_apps();
            let p = hyperv_mcp_service::probe();
            let payload = format!(
                r#"{{"refresh_seq":{seq},"online_catalog_revision":{},"status":"requested"}}"#,
                p.online_catalog_revision
            );
            tool_ok(id, &payload)
        }
        "list_apps" => {
            let apps = hyperv_mcp_service::list_apps();
            let p = hyperv_mcp_service::probe();
            let running = hyperv_mcp_service::status();
            let mut items = String::new();
            for (idx, entry) in apps.iter().enumerate() {
                if idx != 0 {
                    items.push(',');
                }
                let kind = match entry.kind {
                    hyperv_mcp_service::AppKind::Buildin => "buildin",
                    hyperv_mcp_service::AppKind::Blueprint => "blueprint",
                };
                items.push_str(&format!(
                    r#"{{"id":{},"kind":"{kind}","installed":{},"online":{},"seeded":{},"launchable":true}}"#,
                    json_string(&entry.id),
                    entry.installed,
                    entry.online,
                    entry.seeded
                ));
            }
            let mut running_items = String::new();
            for (idx, entry) in running.iter().enumerate() {
                if idx != 0 {
                    running_items.push(',');
                }
                let vm_slot = entry.vm.map_or_else(|| String::from("null"), |vm| vm.to_string());
                running_items.push_str(&format!(
                    r#"{{"handle":{},"app_id":{},"matrix_slot":{},"vm_slot":{vm_slot}}}"#,
                    entry.handle.0,
                    json_string(&entry.app_id),
                    json_string(&entry.slot),
                ));
            }
            let payload = format!(
                r#"{{"apps":[{items}],"running":[{running_items}],"running_count":{},"online_catalog":{{"loaded":{},"revision":{},"app_count":{}}},"embedded_seed":{{"buildins":{},"blueprints":{}}}}}"#,
                p.running_apps,
                p.online_catalog_revision != 0,
                p.online_catalog_revision,
                p.online_catalog_apps,
                p.seeded_buildins,
                p.seeded_blueprints
            );
            tool_ok(id, &payload)
        }
        "status" => {
            let entries = hyperv_mcp_service::status();
            let mut items = String::new();
            for (idx, entry) in entries.iter().enumerate() {
                if idx != 0 {
                    items.push(',');
                }
                let phase = match entry.phase {
                    hyperv_mcp_service::StartAppPhase::Queued => "queued",
                    hyperv_mcp_service::StartAppPhase::Started => "started",
                    hyperv_mcp_service::StartAppPhase::Exited => "exited",
                    hyperv_mcp_service::StartAppPhase::Failed => "failed",
                };
                let source = match entry.source {
                    Some(crate::shell3::service::AppLaunchSource::AppDb) => "appdb",
                    Some(crate::shell3::service::AppLaunchSource::AppStoreRequested) => {
                        "app_store_requested"
                    }
                    Some(crate::shell3::service::AppLaunchSource::AppStoreDownloaded) => "app_store",
                    None => "unknown",
                };
                let vm_slot = entry.vm.map_or_else(|| String::from("null"), |vm| vm.to_string());
                items.push_str(&format!(
                    r#"{{"handle":{},"app_id":{},"phase":"{phase}","source":"{source}","matrix_slot":{},"vm_slot":{vm_slot}}}"#,
                    entry.handle.0,
                    json_string(&entry.app_id),
                    json_string(&entry.slot),
                ));
            }
            let payload = format!(r#"{{"running":[{items}]}}"#);
            tool_ok(id, &payload)
        }
        "start_app" => {
            let Some(app_id) = args.get("app_id").and_then(Value::as_str) else {
                return invalid_params(id, "missing app_id");
            };
            let dock_corner =
                args.get("dock_corner")
                    .and_then(Value::as_str)
                    .and_then(|c| match c {
                        "TopLeft" => Some(DockCorner::TopLeft),
                        "TopRight" => Some(DockCorner::TopRight),
                        "BottomLeft" => Some(DockCorner::BottomLeft),
                        "BottomRight" => Some(DockCorner::BottomRight),
                        _ => None,
                    });
            let target_window = args
                .get("target_window")
                .and_then(Value::as_u64)
                .map(|w| w as u32);
            let req = StartAppRequest {
                app_id: String::from(app_id),
                dock_corner,
                target_window,
            };
            match hyperv_mcp_service::start_app(req) {
                Ok(handle) => {
                    let payload = format!(r#"{{"handle":{}}}"#, handle.0);
                    tool_ok(id, &payload)
                }
                Err(err) => mcp_error(id, err),
            }
        }
        "stop_app" | "pause_app" | "resume_app" | "kill_app" => {
            let Some(raw_handle) = args.get("handle").and_then(Value::as_u64) else {
                return invalid_params(id, "missing handle");
            };
            let handle = AppHandle(raw_handle);
            let res = match name {
                "stop_app" => hyperv_mcp_service::stop_app(handle),
                "pause_app" => hyperv_mcp_service::pause_app(handle),
                "resume_app" => hyperv_mcp_service::resume_app(handle),
                _ => hyperv_mcp_service::kill_app(handle),
            };
            match res {
                Ok(()) => tool_ok(id, r#"{"ok":true}"#),
                Err(err) => mcp_error(id, err),
            }
        }
        _ => rpc_error(id, -32602, "Unknown tool"),
    }
}

fn mcp_error(id: &str, err: HyperVMcpError) -> (u16, String) {
    let msg = match err {
        HyperVMcpError::NotFound => "not found",
        HyperVMcpError::NotWired => "not wired",
        HyperVMcpError::InvalidHandle => "invalid handle",
        HyperVMcpError::Busy => "busy",
    };
    tool_error(id, msg)
}

fn tool_error(id: &str, message: &str) -> (u16, String) {
    (
        200,
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"content":[{{"type":"text","text":{}}}],"isError":true}}}}"#,
            json_string(message)
        ),
    )
}

#[derive(Debug)]
struct HttpHeaders<'a> {
    host: Option<&'a str>,
    origin_present: bool,
    protocol_version: Option<&'a str>,
    content_length: Option<usize>,
}

#[derive(Debug)]
enum HttpParse<'a> {
    Incomplete,
    Request {
        method: &'a str,
        path: &'a str,
        headers: HttpHeaders<'a>,
        body: &'a [u8],
    },
    BadRequest(&'static str),
}

#[derive(Debug)]
struct HttpReply {
    status: u16,
    body: String,
    allow_post: bool,
}

impl HttpReply {
    fn empty(status: u16) -> Self {
        Self {
            status,
            body: String::new(),
            allow_post: false,
        }
    }
}

#[cfg(test)]
fn dispatch_http_request(
    method: &str,
    path: &str,
    headers: &HttpHeaders<'_>,
    body: &[u8],
) -> HttpReply {
    if path != MCP_PATH {
        return HttpReply::empty(404);
    }
    // Native loopback clients omit Origin. Browser-originated requests are
    // rejected to prevent DNS rebinding, matching the rest of the TRUEOS
    // loopback MCP services.
    if headers.origin_present || headers.host != Some(LOCAL_HOST) {
        return HttpReply::empty(403);
    }
    if method != "POST" {
        let mut reply = HttpReply::empty(405);
        reply.allow_post = true;
        return reply;
    }
    if let Some(version) = headers.protocol_version
        && !SUPPORTED_VERSIONS.contains(&version)
    {
        return HttpReply::empty(400);
    }
    let (status, body) = handle_mcp_request(body);
    HttpReply {
        status,
        body,
        allow_post: false,
    }
}

async fn dispatch_http_request_observed(
    method: &str,
    path: &str,
    headers: &HttpHeaders<'_>,
    body: &[u8],
) -> HttpReply {
    if path != MCP_PATH {
        return HttpReply::empty(404);
    }
    if headers.origin_present || headers.host != Some(LOCAL_HOST) {
        return HttpReply::empty(403);
    }
    if method != "POST" {
        let mut reply = HttpReply::empty(405);
        reply.allow_post = true;
        return reply;
    }
    if let Some(version) = headers.protocol_version
        && !SUPPORTED_VERSIONS.contains(&version)
    {
        return HttpReply::empty(400);
    }
    let (status, body) = handle_mcp_request_observed(body).await;
    HttpReply {
        status,
        body,
        allow_post: false,
    }
}

/// Parse one HTTP/1.x request out of the accumulated receive buffer.
///
/// The previous code dispatched the moment `\r\n\r\n` appeared, which treated a
/// split TCP write (headers in one segment, JSON-RPC body in the next) as an
/// empty body and returned 400 before the client had sent anything. Read the
/// full `Content-Length` body instead.
fn parse_http_request(rx: &[u8]) -> HttpParse<'_> {
    let Some(sep) = rx.windows(4).position(|w| w == b"\r\n\r\n") else {
        return HttpParse::Incomplete;
    };
    let header_end = sep + 4;
    let headers = match core::str::from_utf8(&rx[..sep]) {
        Ok(headers) => headers,
        Err(_) => return HttpParse::BadRequest("invalid header encoding"),
    };

    let mut lines = headers.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_ascii_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut host = None;
    let mut origin_present = false;
    let mut protocol_version = None;
    let mut content_length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return HttpParse::BadRequest("malformed header");
        };
        let name = name.trim();
        if name.is_empty() {
            return HttpParse::BadRequest("empty header name");
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let Ok(length) = value.parse::<usize>() else {
                return HttpParse::BadRequest("invalid content-length");
            };
            if content_length.replace(length).is_some() {
                return HttpParse::BadRequest("duplicate content-length");
            }
        } else if name.eq_ignore_ascii_case("host") {
            if host.replace(value).is_some() {
                return HttpParse::BadRequest("duplicate host");
            }
        } else if name.eq_ignore_ascii_case("origin") {
            origin_present = true;
        } else if name.eq_ignore_ascii_case("mcp-protocol-version") {
            if protocol_version.replace(value).is_some() {
                return HttpParse::BadRequest("duplicate mcp-protocol-version");
            }
        }
    }

    let headers = HttpHeaders {
        host,
        origin_present,
        protocol_version,
        content_length,
    };

    match method {
        "GET" => HttpParse::Request {
            method,
            path,
            headers,
            body: &[],
        },
        "POST" => {
            let Some(len) = content_length else {
                return HttpParse::BadRequest("missing content-length");
            };
            if rx.len() < header_end + len {
                return HttpParse::Incomplete;
            }
            HttpParse::Request {
                method,
                path,
                headers,
                body: &rx[header_end..header_end + len],
            }
        }
        _ => HttpParse::Request {
            method,
            path,
            headers,
            body: &[],
        },
    }
}

/// Async entry point for the loopback HTTP/MCP service (spawned by `spawn_service`).
#[cfg_attr(
    all(not(test), not(trueos_host_source_tests)),
    trueos_executor::task
)]
pub async fn hyperv_mcp_http_task() {
    use crate::r::net::VNet;
    use alloc::vec::Vec;
    use trueos_time::{Duration, Instant, Timer};
    use v::vnet as api;

    const RX_BUF_MAX: usize = 8 * 1024;
    const POLL_MS: u64 = 5;
    const LISTENER_RETRY_MS: u64 = 250;

    let Some(vnet) = VNet::open_polled_usable() else {
        crate::log_warn!(
            target: "hyperv_mcp";
            "hyperv_mcp_http: no network device for loopback listener port={}\n",
            LISTEN_PORT
        );
        return;
    };

    let mut listener: Option<api::NetHandle> = None;
    let mut listener_retry = Instant::now();
    let mut sessions: Vec<(api::NetHandle, Vec<u8>)> = Vec::new();

    crate::log_info!(
        target: "hyperv_mcp";
        "hyperv_mcp_http: starting endpoint=http://127.0.0.1:{}/mcp\n",
        LISTEN_PORT
    );

    loop {
        let now = Instant::now();
        if listener.is_none() && now >= listener_retry {
            if vnet
                .submit(api::Command::OpenTcpListen { port: LISTEN_PORT })
                .is_err()
            {
                crate::log_warn!(
                    target: "hyperv_mcp";
                    "hyperv_mcp_http: listen submit rejected port={}\n",
                    LISTEN_PORT
                );
            }
            listener_retry = now + Duration::from_millis(LISTENER_RETRY_MS);
        }

        while let Some(ev) = vnet.pop_event() {
            match ev {
                api::Event::Opened { handle, kind } => {
                    if kind == api::SocketKind::Tcp {
                        if listener.is_some() {
                            let _ = vnet.submit(api::Command::Close { handle });
                            continue;
                        }
                        listener = Some(handle);
                        crate::log_info!(
                            target: "hyperv_mcp";
                            "hyperv_mcp_http: listening handle={} port={}\n",
                            handle.0,
                            LISTEN_PORT
                        );
                    }
                }
                api::Event::TcpEstablished { handle, .. } => {
                    if listener == Some(handle) {
                        listener = None;
                        listener_retry = now;
                    }
                    if !sessions.iter().any(|(h, _)| *h == handle) {
                        sessions.push((handle, Vec::new()));
                    }
                }
                api::Event::TcpData { handle, data } => {
                    if listener == Some(handle) {
                        listener = None;
                        listener_retry = now;
                    }
                    let idx = match sessions.iter().position(|(h, _)| *h == handle) {
                        Some(i) => i,
                        None => {
                            sessions.push((handle, Vec::new()));
                            sessions.len() - 1
                        }
                    };
                    let rx = &mut sessions[idx].1;
                    if rx.len().saturating_add(data.len()) > RX_BUF_MAX {
                        let _ = vnet.submit(api::Command::Close { handle });
                        sessions.remove(idx);
                        continue;
                    }
                    rx.extend_from_slice(data.as_slice());

                    let reply = match parse_http_request(rx) {
                        HttpParse::Incomplete => continue,
                        HttpParse::BadRequest(reason) => HttpReply {
                            status: 400,
                            body: format!(
                                r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32600,"message":"{reason}"}}}}"#
                            ),
                            allow_post: false,
                        },
                        HttpParse::Request {
                            method,
                            path,
                            headers,
                            body,
                        } => {
                            dispatch_http_request_observed(method, path, &headers, body).await
                        }
                    };
                    let reason = match reply.status {
                        200 => "OK",
                        202 => "Accepted",
                        400 => "Bad Request",
                        403 => "Forbidden",
                        404 => "Not Found",
                        405 => "Method Not Allowed",
                        _ => "Error",
                    };
                    let allow = if reply.allow_post {
                        "Allow: POST\r\n"
                    } else {
                        ""
                    };
                    let resp = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\n{allow}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.status,
                        reply.body.len(),
                        reply.body
                    );
                    let _ = vnet.send_tcp_all(handle, resp.as_bytes());
                    let _ = vnet.submit(api::Command::Close { handle });
                    sessions.remove(idx);
                }
                api::Event::Closed { handle, .. } => {
                    if listener == Some(handle) {
                        listener = None;
                        listener_retry = now;
                    }
                    if let Some(idx) = sessions.iter().position(|(h, _)| *h == handle) {
                        sessions.remove(idx);
                    }
                }
                api::Event::Error { msg } => {
                    crate::log_warn!(
                        target: "hyperv_mcp";
                        "hyperv_mcp_http: vnet error port={} msg={}\n",
                        LISTEN_PORT,
                        msg
                    );
                }
                _ => {}
            }
        }

        Timer::after(Duration::from_millis(POLL_MS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn dispatch(raw: &[u8]) -> HttpReply {
        match parse_http_request(raw) {
            HttpParse::Request {
                method,
                path,
                headers,
                body,
            } => dispatch_http_request(method, path, &headers, body),
            other => panic!("expected a complete HTTP request, got {other:?}"),
        }
    }

    fn post(body: &str, protocol_version: Option<&str>, extra_headers: &str) -> HttpReply {
        let version = protocol_version
            .map(|version| format!("MCP-Protocol-Version: {version}\r\n"))
            .unwrap_or_default();
        let raw = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:42129\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\n{version}{extra_headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        dispatch(raw.as_bytes())
    }

    #[test]
    fn post_waits_for_the_full_content_length_body() {
        let head = b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n";
        let body = br#"{"jsonrpc":"2.0"}"#;
        assert_eq!(body.len(), 17);

        assert!(matches!(parse_http_request(head), HttpParse::Incomplete));

        let mut full = head.to_vec();
        full.extend_from_slice(body);
        match parse_http_request(&full) {
            HttpParse::Request {
                method,
                path,
                body: parsed,
                ..
            } => {
                assert_eq!(method, "POST");
                assert_eq!(path, "/mcp");
                assert_eq!(parsed, body);
            }
            other => panic!("expected a parsed request, got {other:?}"),
        }
    }

    #[test]
    fn get_needs_no_body() {
        let head = b"GET /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        match parse_http_request(head) {
            HttpParse::Request { method, body, .. } => {
                assert_eq!(method, "GET");
                assert!(body.is_empty());
            }
            other => panic!("expected GET request, got {other:?}"),
        }
    }

    #[test]
    fn post_without_content_length_is_rejected() {
        let head = b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert!(matches!(
            parse_http_request(head),
            HttpParse::BadRequest("missing content-length")
        ));
    }

    #[test]
    fn codex_handshake_discovers_and_calls_hypervisor_tools() {
        let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"codex","version":"test"}}}"#;
        let reply = post(initialize, None, "");
        assert_eq!(reply.status, 200);
        let response: Value = serde_json::from_str(&reply.body).expect("initialize JSON");
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert!(response["result"]["capabilities"]["tools"].is_object());

        let initialized = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let reply = post(initialized, Some("2025-06-18"), "");
        assert_eq!(reply.status, 202);
        assert!(reply.body.is_empty());

        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let reply = post(list, Some("2025-06-18"), "");
        assert_eq!(reply.status, 200);
        let response: Value = serde_json::from_str(&reply.body).expect("tools/list JSON");
        let tools = response["result"]["tools"].as_array().expect("tool array");
        assert_eq!(tools.len(), 10);
        assert_eq!(tools[0]["name"], "list_apps");
        assert_eq!(tools[9]["name"], "probe");

        let call = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"probe","arguments":{}}}"#;
        let reply = post(call, Some("2025-06-18"), "");
        assert_eq!(reply.status, 200);
        let response: Value = serde_json::from_str(&reply.body).expect("tools/call JSON");
        assert_eq!(response["result"]["isError"], false);
        let payload: Value = serde_json::from_str(
            response["result"]["content"][0]["text"]
                .as_str()
                .expect("tool text"),
        )
        .expect("tool payload");
        assert_eq!(payload["healthy"], true);
    }

    #[test]
    fn mcp_transport_enforces_loopback_headers_and_protocol_version() {
        let origin = post("{}", Some("2025-06-18"), "Origin: https://example.com\r\n");
        assert_eq!(origin.status, 403);

        let bad_version = post("{}", Some("1999-01-01"), "");
        assert_eq!(bad_version.status, 400);

        let get =
            b"GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:42129\r\nAccept: text/event-stream\r\n\r\n";
        let reply = dispatch(get);
        assert_eq!(reply.status, 405);
        assert!(reply.allow_post);

        let unknown_method = r#"{"jsonrpc":"2.0","id":4,"method":"does/not/exist","params":{}}"#;
        let reply = post(unknown_method, Some("2025-06-18"), "");
        assert_eq!(reply.status, 200);
        let response: Value = serde_json::from_str(&reply.body).expect("JSON-RPC error");
        assert_eq!(response["error"]["code"], -32601);
    }

    #[test]
    fn launch_response_distinguishes_vm_admission_from_an_app_store_controller() {
        let direct = hyperv_mcp_service::StartAppStatus {
            handle: AppHandle(7),
            app_id: String::from("gridpaper"),
            phase: hyperv_mcp_service::StartAppPhase::Started,
            source: Some(crate::shell3::service::AppLaunchSource::AppDb),
            slot: String::from("app-gridpaper-3"),
            vm: Some(4),
            error: None,
            exit_reason: None,
        };
        let payload: Value = serde_json::from_str(&start_observation_payload(&direct))
            .expect("direct launch payload");
        assert_eq!(payload["state"], "started");
        assert_eq!(payload["confirmed_started"], true);
        assert_eq!(payload["matrix_slot"], "app-gridpaper-3");
        assert_eq!(payload["vm_slot"], 4);

        let online = hyperv_mcp_service::StartAppStatus {
            handle: AppHandle(8),
            app_id: String::from("large-download"),
            phase: hyperv_mcp_service::StartAppPhase::Started,
            source: Some(crate::shell3::service::AppLaunchSource::AppStoreRequested),
            slot: String::from("app-apps-9"),
            vm: Some(6),
            error: None,
            exit_reason: None,
        };
        let payload: Value = serde_json::from_str(&start_observation_payload(&online))
            .expect("online launch payload");
        assert_eq!(payload["state"], "pending_online_launch");
        assert_eq!(payload["confirmed_started"], false);
        assert_eq!(payload["app_store_controller"]["vm_slot"], 6);
        assert!(payload["matrix_slot"].is_null());

        let downloaded = hyperv_mcp_service::StartAppStatus {
            phase: hyperv_mcp_service::StartAppPhase::Started,
            source: Some(crate::shell3::service::AppLaunchSource::AppStoreDownloaded),
            slot: String::from("app-large-download-11"),
            vm: Some(8),
            ..online
        };
        let payload: Value = serde_json::from_str(&start_observation_payload(&downloaded))
            .expect("downloaded launch payload");
        assert_eq!(payload["state"], "started");
        assert_eq!(payload["source"], "app_store");
        assert_eq!(payload["confirmed_started"], true);
        assert_eq!(payload["matrix_slot"], "app-large-download-11");
        assert!(payload.get("app_store_controller").is_none());

        let failed_fetch = hyperv_mcp_service::StartAppStatus {
            handle: AppHandle(9),
            app_id: String::from("large-download"),
            phase: hyperv_mcp_service::StartAppPhase::Exited,
            source: Some(crate::shell3::service::AppLaunchSource::AppStoreRequested),
            slot: String::from("app-apps-10"),
            vm: Some(5),
            error: None,
            exit_reason: Some(String::from(
                "apps:info:Could not fetch app catalog (https://trueos.eu/apps). DNS lookup failed",
            )),
        };
        let payload: Value = serde_json::from_str(&start_observation_payload(&failed_fetch))
            .expect("failed fetch payload");
        assert_eq!(payload["state"], "app_store_failed");
        assert_eq!(payload["confirmed_started"], false);
        assert!(payload["error"].as_str().unwrap().starts_with("Could not fetch"));
    }
}
