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

const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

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
        "initialize" => {
            let requested = extract_json_str(body, "protocolVersion").unwrap_or("");
            let version = if SUPPORTED_VERSIONS.contains(&requested) {
                requested
            } else {
                SUPPORTED_VERSIONS[0]
            };
            (
                200,
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"{version}","serverInfo":{{"name":"hyperv-mcp","version":"0.1.0"}},"capabilities":{{"tools":{{}}}}}}}}"#
                ),
            )
        }
        "notifications/initialized" | "notifications/cancelled" => (202, String::new()),
        "ping" => (200, format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#)),
        "tools/list" => (
            200,
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":[{{"name":"list_apps","description":"List available AppDB blueprints and buildins","inputSchema":{{"type":"object","properties":{{}},"additionalProperties":false}}}},{{"name":"refresh_apps","description":"Refresh the online AppDB blueprint catalog","inputSchema":{{"type":"object","properties":{{}},"additionalProperties":false}}}},{{"name":"start_app","description":"Launch a buildin or AppDB blueprint by ID","inputSchema":{{"type":"object","properties":{{"app_id":{{"type":"string","description":"App or blueprint identifier"}},"dock_corner":{{"type":"string","enum":["TopLeft","TopRight","BottomLeft","BottomRight"]}},"target_window":{{"type":"integer","minimum":0}}}},"required":["app_id"],"additionalProperties":false}}}},{{"name":"stop_app","description":"Gracefully stop a running app handle","inputSchema":{{"type":"object","properties":{{"handle":{{"type":"integer","minimum":1}}}},"required":["handle"],"additionalProperties":false}}}},{{"name":"pause_app","description":"Pause a running app handle","inputSchema":{{"type":"object","properties":{{"handle":{{"type":"integer","minimum":1}}}},"required":["handle"],"additionalProperties":false}}}},{{"name":"resume_app","description":"Resume a paused app handle","inputSchema":{{"type":"object","properties":{{"handle":{{"type":"integer","minimum":1}}}},"required":["handle"],"additionalProperties":false}}}},{{"name":"kill_app","description":"Force-terminate a running app handle","inputSchema":{{"type":"object","properties":{{"handle":{{"type":"integer","minimum":1}}}},"required":["handle"],"additionalProperties":false}}}},{{"name":"status","description":"Return snapshots for all tracked app handles","inputSchema":{{"type":"object","properties":{{}},"additionalProperties":false}}}},{{"name":"predict","description":"Return a placeholder prediction for a single prompt string","inputSchema":{{"type":"object","properties":{{"input":{{"type":"string","description":"Prompt text"}}}},"required":["input"],"additionalProperties":false}}}},{{"name":"probe","description":"Check HyperVMCP service health and counters","inputSchema":{{"type":"object","properties":{{}},"additionalProperties":false}}}}]}}}}"#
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
        "predict" => {
            let Some(input) = extract_json_str(body, "input") else {
                return (
                    400,
                    format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32602,"message":"missing input"}}}}"#
                    ),
                );
            };
            let payload = format!(r#"{{"prediction":{}}}"#, json_string(input));
            tool_ok(id, &payload)
        }
        "probe" => {
            let p = hyperv_mcp_service::probe();
            let payload = format!(
                r#"{{"healthy":{},"running_apps":{},"refresh_seq":{}}}"#,
                p.healthy, p.running_apps, p.refresh_seq
            );
            tool_ok(id, &payload)
        }
        "refresh_apps" => {
            let seq = hyperv_mcp_service::refresh_apps();
            let payload = format!(r#"{{"refresh_seq":{seq}}}"#);
            tool_ok(id, &payload)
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
            let payload = format!(r#"{{"apps":[{items}]}}"#);
            tool_ok(id, &payload)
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
            let payload = format!(r#"{{"running":[{items}]}}"#);
            tool_ok(id, &payload)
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
                Ok(handle) => {
                    let payload = format!(r#"{{"handle":{}}}"#, handle.0);
                    tool_ok(id, &payload)
                }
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
                Ok(()) => tool_ok(id, r#"{"ok":true}"#),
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
    let msg = match err {
        HyperVMcpError::NotFound => "not found",
        HyperVMcpError::NotWired => "not wired",
        HyperVMcpError::InvalidHandle => "invalid handle",
        HyperVMcpError::Busy => "busy",
    };
    (
        200,
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"content":[{{"type":"text","text":"{msg}"}}],"isError":true}}}}"#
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

#[derive(Debug)]
enum HttpParse<'a> {
    Incomplete,
    Request {
        method: &'a str,
        path: &'a str,
        body: &'a [u8],
    },
    BadRequest(&'static str),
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

    let mut content_length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse::<usize>().ok();
        }
    }

    match method {
        "GET" => HttpParse::Request {
            method,
            path,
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
                body: &rx[header_end..header_end + len],
            }
        }
        _ => HttpParse::BadRequest("unsupported method"),
    }
}

/// Async entry point for the loopback HTTP/MCP service (spawned by `spawn_service`).
#[trueos_executor::task]
pub async fn hyperv_mcp_http_task() {
    use alloc::vec::Vec;
    use trueos_time::{Duration, Instant, Timer};
    use v::vnet as api;
    use crate::r::net::VNet;

    const RX_BUF_MAX: usize = 8 * 1024;
    const POLL_MS: u64 = 5;
    const LISTENER_RETRY_MS: u64 = 250;

    let Some(vnet) = VNet::open(0) else {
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
            let _ = vnet.submit(api::Command::OpenTcpListen { port: LISTEN_PORT });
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

                    let (status, json) = match parse_http_request(rx) {
                        HttpParse::Incomplete => continue,
                        HttpParse::BadRequest(reason) => {
                            (
                                400,
                                format!(
                                    r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32600,"message":"{reason}"}}}}"#
                                ),
                            )
                        }
                        HttpParse::Request {
                            method: "GET",
                            path: _,
                            body: _,
                        } => (405, String::new()),
                        HttpParse::Request {
                            method: _,
                            path: _,
                            body,
                        } => {
                            let body = core::str::from_utf8(body).unwrap_or("");
                            handle_mcp_request(body)
                        }
                    };
                    let reason = match status {
                        200 => "OK",
                        202 => "Accepted",
                        400 => "Bad Request",
                        404 => "Not Found",
                        405 => "Method Not Allowed",
                        _ => "Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        json.len(),
                        json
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
                _ => {}
            }
        }

        Timer::after(Duration::from_millis(POLL_MS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{HttpParse, parse_http_request};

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
}
