//! Shared loopback Streamable HTTP/JSON-RPC transport for kernel MCP services.
//!
//! This module owns only protocol framing and common MCP discovery methods. Tool
//! implementations stay in their service modules and use existing kernel APIs.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::future::Future;
use serde_json::{Value, json};

use crate::r::net::VNet;
use trueos_time::{Duration, Instant, Timer};
use v::vnet as api;

const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MCP_PATH: &str = "/mcp";
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_SESSIONS: usize = 16;
const RX_BUF_MAX: usize = MAX_REQUEST_BYTES + MAX_HEADER_BYTES;
const POLL_MS: u64 = 5;
const LISTENER_RETRY_MS: u64 = 250;

/// One validated MCP `tools/call` request delivered to a service handler.
#[derive(Clone, Debug)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Value,
}

/// The service-layer outcome of one MCP tool call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolReply {
    Ok(String),
    Error(String),
}

impl ToolReply {
    pub fn ok(payload: impl Into<String>) -> Self {
        Self::Ok(payload.into())
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::Error(message.into())
    }
}

/// Serve one HTTP/1.1 MCP endpoint on loopback until the task is cancelled.
///
/// The HTTP connection is closed after one request. MCP's POST-only discovery
/// and tool calls follow the Streamable HTTP behavior used by HyperVMCP.
pub async fn serve<F, Fut>(
    port: u16,
    server_name: &'static str,
    server_version: &'static str,
    tools_json: &'static str,
    mut handler: F,
) where
    F: FnMut(ToolCall) -> Fut,
    Fut: Future<Output = ToolReply>,
{
    let Some(vnet) = VNet::open_polled_usable() else {
        crate::log_warn!(target: "mcp";
            "mcp_http: no network device for loopback listener service={} port={}\n",
            server_name,
            port
        );
        return;
    };

    let local_host = alloc::format!("127.0.0.1:{port}");
    let mut listener: Option<api::NetHandle> = None;
    let mut listener_retry = Instant::now();
    let mut sessions: Vec<(api::NetHandle, Vec<u8>)> = Vec::new();

    crate::log_info!(target: "mcp";
        "mcp_http: starting service={} endpoint=http://{local_host}/mcp\n",
        server_name
    );

    loop {
        let now = Instant::now();
        if listener.is_none() && now >= listener_retry {
            if vnet.submit(api::Command::OpenTcpListen { port }).is_err() {
                crate::log_warn!(target: "mcp";
                    "mcp_http: listen submit rejected service={} port={}\n",
                    server_name,
                    port
                );
            }
            listener_retry = now + Duration::from_millis(LISTENER_RETRY_MS);
        }

        while let Some(event) = vnet.pop_event() {
            match event {
                api::Event::Opened { handle, kind } => {
                    if kind == api::SocketKind::Tcp {
                        if listener.is_some() {
                            let _ = vnet.submit(api::Command::Close { handle });
                            continue;
                        }
                        listener = Some(handle);
                    }
                }
                api::Event::TcpEstablished { handle, .. } => {
                    if listener == Some(handle) {
                        listener = None;
                        listener_retry = now;
                    }
                    if !sessions.iter().any(|(h, _)| *h == handle) {
                        if sessions.len() >= MAX_SESSIONS {
                            let _ = vnet.submit(api::Command::Close { handle });
                        } else {
                            sessions.push((handle, Vec::new()));
                        }
                    }
                }
                api::Event::TcpData { handle, data } => {
                    if listener == Some(handle) {
                        listener = None;
                        listener_retry = now;
                    }
                    let idx = match sessions.iter().position(|(h, _)| *h == handle) {
                        Some(index) => index,
                        None => {
                            if sessions.len() >= MAX_SESSIONS {
                                let _ = vnet.submit(api::Command::Close { handle });
                                continue;
                            }
                            sessions.push((handle, Vec::new()));
                            sessions.len() - 1
                        }
                    };
                    let rx = &mut sessions[idx].1;
                    if rx.len().saturating_add(data.len()) > RX_BUF_MAX {
                        let reply = HttpReply::json(
                            413,
                            serde_json::to_string(&json!({
                                "jsonrpc":"2.0",
                                "id":null,
                                "error":{"code":-32600,"message":"request too large"}
                            }))
                            .unwrap_or_default(),
                        );
                        let _ = send_http_reply(&vnet, handle, reply);
                        let _ = vnet.submit(api::Command::Close { handle });
                        sessions.remove(idx);
                        continue;
                    }
                    rx.extend_from_slice(data.as_slice());

                    let parsed = parse_http_request(rx);
                    if matches!(parsed, HttpParse::Incomplete) {
                        continue;
                    }
                    sessions.remove(idx);
                    let reply = match parsed {
                        HttpParse::Incomplete => unreachable!(),
                        HttpParse::BadRequest(reason) => rpc_http_error_status(400, -32600, reason),
                        HttpParse::TooLarge => {
                            rpc_http_error_status(413, -32600, "request exceeds MCP service limit")
                        }
                        HttpParse::Request(request) => {
                            dispatch_http_request(
                                request,
                                &local_host,
                                server_name,
                                server_version,
                                tools_json,
                                &mut handler,
                            )
                            .await
                        }
                    };
                    let _ = send_http_reply(&vnet, handle, reply);
                    let _ = vnet.submit(api::Command::Close { handle });
                }
                api::Event::Closed { handle, .. } => {
                    if listener == Some(handle) {
                        listener = None;
                        listener_retry = now;
                    }
                    if let Some(index) = sessions.iter().position(|(h, _)| *h == handle) {
                        sessions.remove(index);
                    }
                }
                api::Event::Error { msg } => {
                    crate::log_warn!(target: "mcp";
                        "mcp_http: vnet error service={} port={} msg={}\n",
                        server_name,
                        port,
                        msg
                    );
                }
                _ => {}
            }
        }

        Timer::after(Duration::from_millis(POLL_MS)).await;
    }
}

fn send_http_reply(vnet: &VNet, handle: api::NetHandle, reply: HttpReply) -> Result<(), ()> {
    let reason = match reply.status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let allow = if reply.allow_post {
        "Allow: POST\r\n"
    } else {
        ""
    };
    let response = alloc::format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\n{allow}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    );
    vnet.send_tcp_all(handle, response.as_bytes())
        .map_err(|_| ())
}

#[derive(Debug)]
struct HttpHeaders {
    host: Option<String>,
    origin_present: bool,
    protocol_version: Option<String>,
    content_length: Option<usize>,
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: HttpHeaders,
    body: Vec<u8>,
}

#[derive(Debug)]
enum HttpParse {
    Incomplete,
    Request(HttpRequest),
    BadRequest(&'static str),
    TooLarge,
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

    fn json(status: u16, body: String) -> Self {
        Self {
            status,
            body,
            allow_post: false,
        }
    }
}

fn parse_http_request(rx: &[u8]) -> HttpParse {
    let Some(sep) = rx.windows(4).position(|window| window == b"\r\n\r\n") else {
        return if rx.len() > MAX_HEADER_BYTES {
            HttpParse::TooLarge
        } else {
            HttpParse::Incomplete
        };
    };
    if sep > MAX_HEADER_BYTES {
        return HttpParse::TooLarge;
    }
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
            if host.replace(String::from(value)).is_some() {
                return HttpParse::BadRequest("duplicate host");
            }
        } else if name.eq_ignore_ascii_case("origin") {
            origin_present = true;
        } else if name.eq_ignore_ascii_case("mcp-protocol-version") {
            if protocol_version.replace(String::from(value)).is_some() {
                return HttpParse::BadRequest("duplicate mcp-protocol-version");
            }
        }
    }
    if content_length.is_some_and(|length| length > MAX_REQUEST_BYTES) {
        return HttpParse::TooLarge;
    }
    let headers = HttpHeaders {
        host,
        origin_present,
        protocol_version,
        content_length,
    };
    let method = String::from(method);
    let path = String::from(path);
    match method.as_str() {
        "GET" => HttpParse::Request(HttpRequest {
            method,
            path,
            headers,
            body: Vec::new(),
        }),
        "POST" => {
            let Some(length) = headers.content_length else {
                return HttpParse::BadRequest("missing content-length");
            };
            if rx.len() < header_end + length {
                return HttpParse::Incomplete;
            }
            HttpParse::Request(HttpRequest {
                method,
                path,
                headers,
                body: rx[header_end..header_end + length].to_vec(),
            })
        }
        _ => HttpParse::Request(HttpRequest {
            method,
            path,
            headers,
            body: Vec::new(),
        }),
    }
}

async fn dispatch_http_request<F, Fut>(
    request: HttpRequest,
    local_host: &str,
    server_name: &'static str,
    server_version: &'static str,
    tools_json: &'static str,
    handler: &mut F,
) -> HttpReply
where
    F: FnMut(ToolCall) -> Fut,
    Fut: Future<Output = ToolReply>,
{
    if request.path != MCP_PATH {
        return HttpReply::empty(404);
    }
    // Native loopback clients omit Origin. Reject browser-originated traffic
    // to prevent DNS rebinding from reaching kernel authority.
    if request.headers.origin_present || request.headers.host.as_deref() != Some(local_host) {
        return HttpReply::empty(403);
    }
    if request.method != "POST" {
        let mut reply = HttpReply::empty(405);
        reply.allow_post = true;
        return reply;
    }
    if let Some(version) = request.headers.protocol_version.as_deref()
        && !SUPPORTED_VERSIONS.contains(&version)
    {
        return HttpReply::empty(400);
    }
    dispatch_jsonrpc(
        &request.body,
        server_name,
        server_version,
        tools_json,
        handler,
    )
    .await
}

async fn dispatch_jsonrpc<F, Fut>(
    body: &[u8],
    server_name: &'static str,
    server_version: &'static str,
    tools_json: &'static str,
    handler: &mut F,
) -> HttpReply
where
    F: FnMut(ToolCall) -> Fut,
    Fut: Future<Output = ToolReply>,
{
    let request = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Value::Object(object),
        Ok(_) => return rpc_http_error(-32600, "Invalid Request"),
        Err(_) => return rpc_http_error(-32700, "Parse error"),
    };
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return rpc_http_error(-32600, "Invalid Request");
    }
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return rpc_http_error(-32600, "Invalid Request");
    };
    let id = request.get("id").cloned();

    match method {
        "initialize" => {
            let Some(id) = id else {
                return HttpReply::empty(202);
            };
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
            rpc_result(
                id,
                json!({
                    "protocolVersion":version,
                    "serverInfo":{"name":server_name,"version":server_version},
                    "capabilities":{"tools":{}}
                }),
            )
        }
        "notifications/initialized" | "notifications/cancelled" => HttpReply::empty(202),
        "ping" => match id {
            Some(id) => rpc_result(id, json!({})),
            None => HttpReply::empty(202),
        },
        "tools/list" => {
            let Some(id) = id else {
                return HttpReply::empty(202);
            };
            let tools = serde_json::from_str::<Value>(tools_json)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
            rpc_result(id, json!({"tools":tools}))
        }
        "tools/call" => {
            let Some(id) = id else {
                return HttpReply::empty(202);
            };
            let params = request.get("params").unwrap_or(&Value::Null);
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return rpc_error(Value::from(id), -32602, "missing tool name");
            };
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            let reply = handler(ToolCall {
                name: String::from(name),
                arguments,
            })
            .await;
            match reply {
                ToolReply::Ok(payload) => tool_result(Value::from(id), payload, false),
                ToolReply::Error(message) => tool_result(Value::from(id), message, true),
            }
        }
        _ => match id {
            Some(id) => rpc_error(Value::from(id), -32601, "Method not found"),
            None => HttpReply::empty(202),
        },
    }
}

fn rpc_http_error(code: i32, message: &str) -> HttpReply {
    rpc_error(Value::Null, code, message)
}

fn rpc_http_error_status(status: u16, code: i32, message: &str) -> HttpReply {
    let mut reply = rpc_error(Value::Null, code, message);
    reply.status = status;
    reply
}

fn rpc_result(id: Value, result: Value) -> HttpReply {
    HttpReply::json(
        200,
        serde_json::to_string(&json!({
            "jsonrpc":"2.0",
            "id":id,
            "result":result
        }))
        .unwrap_or_else(|_| String::from("{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"serialization failed\"}}")),
    )
}

fn rpc_error(id: Value, code: i32, message: &str) -> HttpReply {
    HttpReply::json(
        200,
        serde_json::to_string(&json!({
            "jsonrpc":"2.0",
            "id":id,
            "error":{"code":code,"message":message}
        }))
        .unwrap_or_else(|_| String::from("{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"serialization failed\"}}")),
    )
}

fn tool_result(id: Value, text: String, is_error: bool) -> HttpReply {
    HttpReply::json(
        200,
        serde_json::to_string(&json!({
            "jsonrpc":"2.0",
            "id":id,
            "result":{
                "content":[{"type":"text","text":text}],
                "isError":is_error
            }
        }))
        .unwrap_or_else(|_| String::from("{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"serialization failed\"}}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::future::{Future, ready};
    use core::pin::pin;
    use alloc::task::Wake;
    use core::task::{Context, Poll, Waker};
    use std::sync::Arc;

    struct TestWake;

    impl Wake for TestWake {
        fn wake(self: Arc<Self>) {}
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::from(Arc::new(TestWake));
        let mut context = Context::from_waker(&waker);
        let mut future = pin!(future);
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
        }
    }

    fn parse_post(host: &str, body: &str) -> HttpParse {
        let raw = alloc::format!(
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        parse_http_request(raw.as_bytes())
    }

    #[test]
    fn post_body_waits_for_complete_content_length() {
        let mut raw =
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:42130\r\nContent-Length: 16\r\n\r\n".to_vec();
        assert!(matches!(parse_http_request(&raw), HttpParse::Incomplete));
        raw.extend_from_slice(br#"{"jsonrpc":"2.0"}"#);
        assert!(matches!(parse_http_request(&raw), HttpParse::Request(_)));
    }

    #[test]
    fn oversized_declared_body_is_rejected_before_receive_completes() {
        let raw =
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:42130\r\nContent-Length: 99999999\r\n\r\n";
        assert!(matches!(parse_http_request(raw), HttpParse::TooLarge));
    }

    #[test]
    fn parsed_request_preserves_json_body() {
        let parsed = parse_post("127.0.0.1:42130", r#"{"jsonrpc":"2.0"}"#);
        let HttpParse::Request(request) = parsed else {
            panic!("expected request");
        };
        assert_eq!(request.body, br#"{"jsonrpc":"2.0"}"#);
    }

    #[test]
    fn initialize_and_discovery_return_valid_jsonrpc_ids() {
        let tools = r#"[{"name":"probe","inputSchema":{"type":"object"}}]"#;
        let mut handler = |call: ToolCall| ready(ToolReply::Ok(call.name));

        let initialized = block_on(dispatch_jsonrpc(
            br#"{"jsonrpc":"2.0","id":"init-1","method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            "test-mcp",
            "0.1.0",
            tools,
            &mut handler,
        ));
        assert_eq!(initialized.status, 200);
        let initialized: Value = serde_json::from_str(&initialized.body).unwrap();
        assert_eq!(initialized["id"], "init-1");
        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(initialized["result"]["serverInfo"]["name"], "test-mcp");

        let listed = block_on(dispatch_jsonrpc(
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "test-mcp",
            "0.1.0",
            tools,
            &mut handler,
        ));
        let listed: Value = serde_json::from_str(&listed.body).unwrap();
        assert_eq!(listed["id"], 2);
        assert_eq!(listed["result"]["tools"][0]["name"], "probe");
    }

    #[test]
    fn tool_calls_keep_the_request_id_and_surface_tool_errors() {
        let mut ok_handler = |_call: ToolCall| ready(ToolReply::Ok(String::from("{\"ok\":true}")));
        let called = block_on(dispatch_jsonrpc(
            br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"probe","arguments":{}}}"#,
            "test-mcp",
            "0.1.0",
            "[]",
            &mut ok_handler,
        ));
        let called: Value = serde_json::from_str(&called.body).unwrap();
        assert_eq!(called["id"], 7);
        assert_eq!(called["result"]["isError"], false);
        assert_eq!(called["result"]["content"][0]["text"], "{\"ok\":true}");

        let mut error_handler =
            |_call: ToolCall| ready(ToolReply::Error(String::from("bad argument")));
        let failed = block_on(dispatch_jsonrpc(
            br#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"write_file","arguments":{}}}"#,
            "test-mcp",
            "0.1.0",
            "[]",
            &mut error_handler,
        ));
        let failed: Value = serde_json::from_str(&failed.body).unwrap();
        assert_eq!(failed["id"], 8);
        assert_eq!(failed["result"]["isError"], true);
        assert_eq!(failed["result"]["content"][0]["text"], "bad argument");
    }

    #[test]
    fn notifications_are_accepted_without_a_body() {
        let mut handler = |_call: ToolCall| ready(ToolReply::Ok(String::new()));
        let reply = block_on(dispatch_jsonrpc(
            br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "test-mcp",
            "0.1.0",
            "[]",
            &mut handler,
        ));
        assert_eq!(reply.status, 202);
        assert!(reply.body.is_empty());
    }
}
