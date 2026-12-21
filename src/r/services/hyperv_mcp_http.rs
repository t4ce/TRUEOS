//! Loopback HTTP/JSON-RPC MCP endpoint sitting in front of `hyperv_mcp_service`.
//!
//! Listens on `127.0.0.1:HYPERV_MCP_TCP_PORT` (42129) and dispatches `POST /mcp`
//! JSON-RPC requests (`initialize`, `tools/list`, `tools/call`) directly to
//! `crate::r::services::hyperv_mcp_service`.

extern crate alloc;

use alloc::format;
use alloc::string::String;

use crate::allports::services::HYPERV_MCP_TCP_PORT;
use crate::r::services::hyperv_mcp_service::{
    self, AppHandle, DockCorner, HyperVMcpError, StartAppRequest,
};

pub const LISTEN_PORT: u16 = HYPERV_MCP_TCP_PORT;

/// Dispatch a single JSON-RPC / MCP request body and return `(http_status, json_body)`.
pub fn handle_mcp_request(body: &str) -> (u16, String) {
    let id = extract_json_id(body).unwrap_or("null");
    let Some(method) = extract_json_str(body, "method") else {
        return (
            400,
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32600,"message":"missing method"}}}}"#
            ),
        );
    };
    match method {
        "initialize" => (
            200,
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"2024-11-05","serverInfo":{{"name":"hyperv-mcp","version":"0.1.0"}},"capabilities":{{"tools":{{}}}}}}}}"#
            ),
        ),
        "tools/list" => (
            200,
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":[{{"name":"list_apps"}},{{"name":"refresh_apps"}},{{"name":"start_app"}},{{"name":"stop_app"}},{{"name":"pause_app"}},{{"name":"resume_app"}},{{"name":"kill_app"}},{{"name":"status"}},{{"name":"probe"}}]}}}}"#
            ),
        ),
        "tools/call" => handle_tool_call(id, body),
        _ => (
            404,
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"method not found"}}}}"#
            ),
        ),
    }
}

fn handle_tool_call(id: &str, body: &str) -> (u16, String) {
    let Some(name) = extract_json_str(body, "name") else {
        return (
            400,
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32602,"message":"missing tool name"}}}}"#
            ),
        );
    };
    match name {
        "probe" => {
            let p = hyperv_mcp_service::probe();
            (
                200,
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"healthy":{},"running_apps":{},"refresh_seq":{}}}}}"#,
                    p.healthy, p.running_apps, p.refresh_seq
                ),
            )
        }
        "refresh_apps" => {
            let seq = hyperv_mcp_service::refresh_apps();
            (
                200,
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"refresh_seq":{seq}}}}}"#
                ),
            )
        }
        "list_apps" => {
            let apps = hyperv_mcp_service::list_apps();
            let mut items = String::new();
            for (idx, entry) in apps.iter().enumerate() {
                if idx != 0 {
                    items.push(',');
                }
                items.push('"');
                items.push_str(&entry.id);
                items.push('"');
            }
            (
                200,
                format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"apps":[{items}]}}}}"#),
            )
        }
        "status" => {
            let entries = hyperv_mcp_service::status();
            let mut items = String::new();
            for (idx, entry) in entries.iter().enumerate() {
                if idx != 0 {
                    items.push(',');
                }
                items.push_str(&format!(
                    r#"{{"handle":{},"app_id":"{}"}}"#,
                    entry.handle.0, entry.app_id
                ));
            }
            (
                200,
                format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"running":[{items}]}}}}"#),
            )
        }
        "start_app" => {
            let Some(app_id) = extract_json_str(body, "app_id") else {
                return (
                    400,
                    format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32602,"message":"missing app_id"}}}}"#
                    ),
                );
            };
            let dock_corner = extract_json_str(body, "dock_corner").and_then(|c| match c {
                "TopLeft" => Some(DockCorner::TopLeft),
                "TopRight" => Some(DockCorner::TopRight),
                "BottomLeft" => Some(DockCorner::BottomLeft),
                "BottomRight" => Some(DockCorner::BottomRight),
                _ => None,
            });
            let target_window = extract_json_u64(body, "target_window").map(|w| w as u32);
            let req = StartAppRequest {
                app_id: String::from(app_id),
                dock_corner,
                target_window,
            };
            match hyperv_mcp_service::start_app(req) {
                Ok(handle) => (
                    200,
                    format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"result":{{"handle":{}}}}}"#,
                        handle.0
                    ),
                ),
                Err(err) => mcp_error(id, err),
            }
        }
        "stop_app" | "pause_app" | "resume_app" | "kill_app" => {
            let Some(raw_handle) = extract_json_u64(body, "handle") else {
                return (
                    400,
                    format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32602,"message":"missing handle"}}}}"#
                    ),
                );
            };
            let handle = AppHandle(raw_handle);
            let res = match name {
                "stop_app" => hyperv_mcp_service::stop_app(handle),
                "pause_app" => hyperv_mcp_service::pause_app(handle),
                "resume_app" => hyperv_mcp_service::resume_app(handle),
                _ => hyperv_mcp_service::kill_app(handle),
            };
            match res {
                Ok(()) => (
                    200,
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"ok":true}}}}"#),
                ),
                Err(err) => mcp_error(id, err),
            }
        }
        _ => (
            404,
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"tool not found"}}}}"#
            ),
        ),
    }
}

fn mcp_error(id: &str, err: HyperVMcpError) -> (u16, String) {
    let (code, msg) = match err {
        HyperVMcpError::NotFound => (-32004, "not found"),
        HyperVMcpError::NotWired => (-32001, "not wired"),
        HyperVMcpError::InvalidHandle => (-32602, "invalid handle"),
        HyperVMcpError::Busy => (-32005, "busy"),
    };
    (
        200,
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":"{msg}"}}}}"#
        ),
    )
}

fn extract_json_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!(r#""{key}""#);
    let idx = json.find(&needle)?;
    let rest = json[idx + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let needle = format!(r#""{key}""#);
    let idx = json.find(&needle)?;
    let rest = json[idx + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let len = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if len == 0 {
        return None;
    }
    rest[..len].parse().ok()
}

fn extract_json_id(json: &str) -> Option<&str> {
    let idx = json.find(r#""id""#)?;
    let rest = json[idx + 4..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    if let Some(s) = rest.strip_prefix('"') {
        let end = s.find('"')?;
        return Some(&rest[..end + 2]);
    }
    let len = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'-')
        .count();
    (len > 0).then_some(&rest[..len])
}

/// Async entry point for the loopback HTTP/MCP service (spawned by `spawn_service`).
pub async fn hyperv_mcp_http_task() {
    use alloc::vec::Vec;
    use trueos_time::{Duration, Instant, Timer};
    use v::vnet as api;
    use crate::r::net::VNet;

    const RX_BUF_MAX: usize = 8 * 1024;
    const POLL_MS: u64 = 5;
    const LISTENER_RETRY_MS: u64 = 250;

    let Some(vnet) = VNet::new_for_device(0) else {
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
            let _ = vnet.open_tcp_listen(LISTEN_PORT);
            listener_retry = now + Duration::from_millis(LISTENER_RETRY_MS);
        }

        while let Some(ev) = vnet.pop_event() {
            match ev {
                api::Event::Opened { handle, kind } => {
                    if kind == api::SocketKind::Tcp {
                        if listener.is_some() {
                            let _ = vnet.close(handle);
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
                        let _ = vnet.close(handle);
                        sessions.remove(idx);
                        continue;
                    }
                    rx.extend_from_slice(data.as_slice());

                    let body_opt = rx
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|sep| &rx[sep + 4..]);
                    if let Some(body_bytes) = body_opt {
                        let body = core::str::from_utf8(body_bytes).unwrap_or("");
                        let (status, json) = handle_mcp_request(body);
                        let reason = match status {
                            200 => "OK",
                            400 => "Bad Request",
                            404 => "Not Found",
                            _ => "Error",
                        };
                        let resp = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            json.len(),
                            json
                        );
                        let _ = vnet.send_tcp(handle, resp.as_bytes());
                        let _ = vnet.close(handle);
                        sessions.remove(idx);
                    }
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
                _ => {}
            }
        }

        Timer::after(Duration::from_millis(POLL_MS)).await;
    }
}
