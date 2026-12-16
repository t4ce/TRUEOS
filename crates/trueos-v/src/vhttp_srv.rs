extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::vnet as api;

#[derive(Clone, Copy, Debug)]
pub struct HttpRequestLine<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub version: &'a str,
}

#[derive(Clone, Debug)]
pub struct HttpRequestHead {
    method: String,
    target: String,
    version: String,
    raw_headers: Vec<u8>,
    keep_alive: bool,
}

impl HttpRequestHead {
    pub fn method(&self) -> &str {
        self.method.as_str()
    }

    pub fn target(&self) -> &str {
        self.target.as_str()
    }

    pub fn version(&self) -> &str {
        self.version.as_str()
    }

    pub fn header_bytes(&self) -> &[u8] {
        self.raw_headers.as_slice()
    }

    pub fn keep_alive(&self) -> bool {
        self.keep_alive
    }
}

#[derive(Clone, Debug)]
pub struct HttpRequest {
    method: String,
    target: String,
    version: String,
    raw: Vec<u8>,
    header_end: usize,
    keep_alive: bool,
}

impl HttpRequest {
    pub fn method(&self) -> &str {
        self.method.as_str()
    }

    pub fn target(&self) -> &str {
        self.target.as_str()
    }

    pub fn version(&self) -> &str {
        self.version.as_str()
    }

    pub fn header_bytes(&self) -> &[u8] {
        &self.raw[..self.header_end]
    }

    pub fn body_bytes(&self) -> &[u8] {
        &self.raw[self.header_end..]
    }

    pub fn raw_bytes(&self) -> &[u8] {
        self.raw.as_slice()
    }

    pub fn keep_alive(&self) -> bool {
        self.keep_alive
    }
}

#[derive(Default)]
struct HttpSession {
    req: Vec<u8>,
    stream_remaining: u64,
    keep_alive_stream: bool,
    discard_until_close: bool,
    pending_close: bool,
    pending_bytes: usize,
    sent_bytes: usize,
}

pub enum HttpServerEvent {
    None,
    RequestReady {
        handle: api::NetHandle,
        request: HttpRequest,
    },
    StreamStart {
        handle: api::NetHandle,
        head: HttpRequestHead,
        content_length: u64,
        initial_body: Vec<u8>,
    },
    StreamData {
        handle: api::NetHandle,
        data: api::ByteBuf<{ api::MAX_MSG }>,
        done: bool,
    },
    StreamAborted {
        handle: api::NetHandle,
    },
    ServerBusy {
        handle: api::NetHandle,
    },
    RequestTooLarge {
        handle: api::NetHandle,
    },
    BadRequest {
        handle: api::NetHandle,
    },
    Submit(api::Command),
    Error(&'static str),
}

pub struct HttpServer {
    listener_handle: Option<api::NetHandle>,
    listen_pending: bool,
    listen_retry_at_ms: Option<u64>,
    sessions: BTreeMap<u32, HttpSession>,
    max_sessions: usize,
    max_request_bytes: usize,
    max_header_bytes: usize,
    max_buffered_body_bytes: Option<usize>,
    max_stream_body_bytes: u64,
    max_buffered_total_bytes: usize,
    listen_port: u16,
}

impl HttpServer {
    pub fn new(listen_port: u16, max_request_bytes: usize) -> Self {
        Self::with_session_limit(listen_port, max_request_bytes, 16)
    }

    /// The owner submits the initial OpenTcpListen before delivering events.
    /// Keep at most this many accepted sessions plus one listening socket.
    pub fn with_session_limit(listen_port: u16, max_request_bytes: usize, max_sessions: usize) -> Self {
        Self {
            listener_handle: None,
            listen_pending: true,
            listen_retry_at_ms: None,
            sessions: BTreeMap::new(),
            max_sessions: max_sessions.max(1),
            max_request_bytes,
            max_header_bytes: max_request_bytes,
            max_buffered_body_bytes: None,
            max_stream_body_bytes: 0,
            max_buffered_total_bytes: usize::MAX,
            listen_port,
        }
    }

    /// Buffer requests up to `max_buffered_body_bytes` in RAM (bounded across
    /// all sessions by `max_buffered_total_bytes`), and stream larger bodies up
    /// to `max_stream_body_bytes` incrementally via `StreamStart`/`StreamData`.
    pub fn with_streaming_limits(
        listen_port: u16,
        max_header_bytes: usize,
        max_buffered_body_bytes: usize,
        max_stream_body_bytes: u64,
        max_buffered_total_bytes: usize,
    ) -> Self {
        Self {
            listener_handle: None,
            listen_pending: true,
            listen_retry_at_ms: None,
            sessions: BTreeMap::new(),
            max_sessions: 16,
            max_request_bytes: max_header_bytes.saturating_add(max_buffered_body_bytes),
            max_header_bytes,
            max_buffered_body_bytes: Some(max_buffered_body_bytes),
            max_stream_body_bytes,
            max_buffered_total_bytes,
            listen_port,
        }
    }

    pub fn abort_stream(&mut self, handle: api::NetHandle) {
        if let Some(session) = self.sessions.get_mut(&handle.0) {
            session.stream_remaining = 0;
            session.keep_alive_stream = false;
            session.discard_until_close = true;
            session.req = Vec::new();
        }
    }

    fn rearm_listener(&mut self) -> HttpServerEvent {
        if self.listener_handle.is_none() && !self.listen_pending && self.sessions.len() < self.max_sessions {
            self.listen_pending = true;
            self.listen_retry_at_ms = None;
            HttpServerEvent::Submit(api::Command::OpenTcpListen { port: self.listen_port })
        } else {
            HttpServerEvent::None
        }
    }

    /// Retry a confirmed failed listen even when no further socket events
    /// arrive. An accepted command with a missing acknowledgement keeps its
    /// pending token: elapsed time alone must never duplicate a listener.
    pub fn poll_listener(&mut self, now_ms: u64) -> HttpServerEvent {
        if self.listener_handle.is_some() || self.listen_pending || self.sessions.len() >= self.max_sessions {
            return HttpServerEvent::None;
        }
        let retry_at = *self.listen_retry_at_ms.get_or_insert_with(|| now_ms.saturating_add(1_000));
        if now_ms < retry_at {
            return HttpServerEvent::None;
        }
        self.rearm_listener()
    }

    /// The owner must call this only when its command queue rejected the
    /// OpenTcpListen emitted by this server. No adapter acknowledgement can
    /// follow a command that was never enqueued.
    pub fn listener_submit_rejected(&mut self) {
        if self.listener_handle.is_none() && self.listen_pending {
            self.listen_pending = false;
            self.listen_retry_at_ms = None;
        }
    }

    pub fn on_event(&mut self, ev: api::Event) -> HttpServerEvent {
        match ev {
            api::Event::Opened { handle, kind } => {
                if kind == api::SocketKind::Tcp {
                    if self.listener_handle.is_some_and(|listener| listener != handle) {
                        return HttpServerEvent::Submit(api::Command::Close { handle });
                    }
                    self.listen_pending = false;
                    self.listen_retry_at_ms = None;
                    self.listener_handle = Some(handle);
                }
                HttpServerEvent::None
            }
            api::Event::TcpEstablished { handle, .. } => {
                if self.listener_handle != Some(handle) && !self.sessions.contains_key(&handle.0) {
                    return HttpServerEvent::Submit(api::Command::Close { handle });
                }
                if self.listener_handle == Some(handle) {
                    // A smoltcp listen socket becomes the connected socket;
                    // it cannot accept another peer. Replenish it now, while
                    // the accepted session is still alive, rather than at EOF.
                    self.listener_handle = None;
                }
                if !self.sessions.contains_key(&handle.0) && self.sessions.len() >= self.max_sessions {
                    return HttpServerEvent::Submit(api::Command::Close { handle });
                }
                self.sessions.entry(handle.0).or_default();
                self.rearm_listener()
            }
            api::Event::TcpData { handle, data } => {
                // The network adapter may deliver data before Established in
                // the same poll. Preserve that ordering without bypassing the
                // accepted-session admission bound.
                if !self.sessions.contains_key(&handle.0) && (self.listener_handle != Some(handle) || self.sessions.len() >= self.max_sessions) {
                    return HttpServerEvent::Submit(api::Command::Close { handle });
                }
                let other_buffered_body: usize = self
                    .sessions
                    .iter()
                    .filter(|(k, _)| **k != handle.0)
                    .map(|(_, s)| {
                        let h_end = header_end(s.req.as_slice())
                            .unwrap_or_else(|| s.req.len().min(self.max_header_bytes));
                        s.req.len().saturating_sub(h_end)
                    })
                    .sum();
                let session = self.sessions.entry(handle.0).or_default();
                if session.discard_until_close {
                    return HttpServerEvent::None;
                }

                if session.stream_remaining > 0 {
                    let slice = data.as_slice();
                    let take = (slice.len() as u64).min(session.stream_remaining) as usize;
                    session.stream_remaining -= take as u64;
                    let done = session.stream_remaining == 0;
                    if take < slice.len() {
                        if session.keep_alive_stream {
                            let tail = &slice[take..];
                            if tail.len() > self.max_header_bytes.saturating_add(self.max_buffered_total_bytes)
                                || session.req.try_reserve(tail.len()).is_err()
                            {
                                session.discard_until_close = true;
                            } else {
                                session.req.extend_from_slice(tail);
                            }
                        } else {
                            session.discard_until_close = true;
                        }
                    }
                    let chunk = if take == slice.len() {
                        data
                    } else {
                        api::ByteBuf::from_slice_trunc(&slice[..take])
                    };
                    return HttpServerEvent::StreamData {
                        handle,
                        data: chunk,
                        done,
                    };
                }

                let cur_h_end = header_end(session.req.as_slice())
                    .unwrap_or_else(|| session.req.len().min(self.max_header_bytes));
                let cur_body = session.req.len().saturating_sub(cur_h_end);
                if cur_h_end < session.req.len()
                    && other_buffered_body
                        .saturating_add(cur_body)
                        .saturating_add(data.len())
                        > self.max_buffered_total_bytes
                {
                    session.discard_until_close = true;
                    session.req = Vec::new();
                    return HttpServerEvent::ServerBusy { handle };
                }
                if session.req.try_reserve(data.len()).is_err() {
                    session.discard_until_close = true;
                    session.req = Vec::new();
                    return HttpServerEvent::ServerBusy { handle };
                }
                session.req.extend_from_slice(data.as_slice());

                if session.pending_bytes != 0 {
                    return HttpServerEvent::None;
                }

                let Some(header_end) = header_end(session.req.as_slice()) else {
                    if session.req.len() > self.max_header_bytes || session.req.len() > self.max_request_bytes {
                        session.discard_until_close = true;
                        session.req = Vec::new();
                        return HttpServerEvent::RequestTooLarge { handle };
                    }
                    return HttpServerEvent::None;
                };

                if header_end > self.max_header_bytes || header_end > self.max_request_bytes {
                    session.discard_until_close = true;
                    session.req = Vec::new();
                    return HttpServerEvent::RequestTooLarge { handle };
                }

                let header_bytes = &session.req[..header_end];
                let Some(req_line) = parse_request_line(header_bytes) else {
                    session.discard_until_close = true;
                    session.req = Vec::new();
                    return HttpServerEvent::BadRequest { handle };
                };

                let content_len = match content_length_checked(header_bytes) {
                    Ok(len) => len,
                    Err(()) => {
                        session.discard_until_close = true;
                        session.req = Vec::new();
                        return HttpServerEvent::BadRequest { handle };
                    }
                };

                let should_stream = if let Some(max_body) = self.max_buffered_body_bytes {
                    if content_len <= max_body as u64 {
                        false
                    } else if content_len <= self.max_stream_body_bytes {
                        true
                    } else {
                        session.discard_until_close = true;
                        session.req = Vec::new();
                        return HttpServerEvent::RequestTooLarge { handle };
                    }
                } else {
                    let Some(content_usize) = usize::try_from(content_len).ok() else {
                        session.discard_until_close = true;
                        session.req = Vec::new();
                        return HttpServerEvent::RequestTooLarge { handle };
                    };
                    if header_end.saturating_add(content_usize) > self.max_request_bytes {
                        session.discard_until_close = true;
                        session.req = Vec::new();
                        return HttpServerEvent::RequestTooLarge { handle };
                    }
                    false
                };

                if should_stream {
                    let method = req_line.method.to_string();
                    let target = req_line.target.to_string();
                    let version = req_line.version.to_string();
                    let keep_alive_flag = keep_alive(header_bytes, req_line.version);
                    let avail_body = session.req.len().saturating_sub(header_end);
                    let take_body = (avail_body as u64).min(content_len) as usize;
                    let raw_headers = session.req[..header_end].to_vec();
                    let initial_body = session.req[header_end..header_end + take_body].to_vec();
                    let extra_start = header_end + take_body;
                    if extra_start < session.req.len() && keep_alive_flag {
                        let tail = session.req[extra_start..].to_vec();
                        session.req = tail;
                    } else {
                        session.req = Vec::new();
                    }
                    session.stream_remaining = content_len - take_body as u64;
                    session.keep_alive_stream = keep_alive_flag;
                    return HttpServerEvent::StreamStart {
                        handle,
                        head: HttpRequestHead {
                            method,
                            target,
                            version,
                            raw_headers,
                            keep_alive: keep_alive_flag,
                        },
                        content_length: content_len,
                        initial_body,
                    };
                }

                let total_needed = header_end.saturating_add(content_len as usize);
                if total_needed > self.max_request_bytes {
                    session.discard_until_close = true;
                    session.req = Vec::new();
                    return HttpServerEvent::RequestTooLarge { handle };
                }
                if other_buffered_body.saturating_add(content_len as usize) > self.max_buffered_total_bytes {
                    session.discard_until_close = true;
                    session.req = Vec::new();
                    return HttpServerEvent::ServerBusy { handle };
                }
                if session.req.len() < total_needed {
                    return HttpServerEvent::None;
                }

                let method = req_line.method.to_string();
                let target = req_line.target.to_string();
                let version = req_line.version.to_string();
                let keep_alive_flag = keep_alive(header_bytes, req_line.version);
                let req = if session.req.len() == total_needed {
                    core::mem::take(&mut session.req)
                } else {
                    let tail = if keep_alive_flag {
                        session.req[total_needed..].to_vec()
                    } else {
                        Vec::new()
                    };
                    session.req.truncate(total_needed);
                    core::mem::replace(&mut session.req, tail)
                };

                HttpServerEvent::RequestReady {
                    handle,
                    request: HttpRequest {
                        method,
                        target,
                        version,
                        raw: req,
                        header_end,
                        keep_alive: keep_alive_flag,
                    },
                }
            }
            api::Event::Closed { handle } => {
                let was_streaming = self
                    .sessions
                    .remove(&handle.0)
                    .is_some_and(|session| session.stream_remaining > 0);
                if self.listener_handle == Some(handle) {
                    self.listener_handle = None;
                }
                // Closing an older accepted session must never replace or
                // duplicate a newer listener that is open or still pending.
                match self.rearm_listener() {
                    HttpServerEvent::None if was_streaming => {
                        HttpServerEvent::StreamAborted { handle }
                    }
                    other => other,
                }
            }
            api::Event::TcpReadClosed { handle } => {
                if let Some(session) = self.sessions.get_mut(&handle.0) {
                    if session.stream_remaining > 0 {
                        session.stream_remaining = 0;
                        session.discard_until_close = true;
                        return HttpServerEvent::StreamAborted { handle };
                    }
                }
                HttpServerEvent::None
            }
            api::Event::Error { msg } => {
                if msg == "bad handle" {
                    HttpServerEvent::None
                } else {
                    // Generic link-down errors also come from sends on active
                    // sessions. Only an identified listen failure releases an
                    // outstanding listen token; a late Opened must stay unique.
                    if self.listener_handle.is_none() && self.listen_pending
                        && matches!(msg, "no sockets available" | "listen failed" | "tcp listen link down") {
                        self.listen_pending = false;
                        self.listen_retry_at_ms = None;
                    }
                    HttpServerEvent::Error(msg)
                }
            }
            api::Event::TcpSent { handle, len } => {
                if let Some(session) = self.sessions.get_mut(&handle.0)
                    && session.pending_bytes != 0
                {
                    session.sent_bytes = session.sent_bytes.saturating_add(len as usize);
                    if session.sent_bytes >= session.pending_bytes {
                        let should_close = session.pending_close;
                        session.pending_close = false;
                        session.pending_bytes = 0;
                        session.sent_bytes = 0;
                        if should_close {
                            // TcpSent confirms admission to TCP's send buffer,
                            // not delivery or acknowledgement by the peer.
                            // Keep that socket alive until its queued bytes and
                            // FIN drain; Close is the immediate abort path.
                            return HttpServerEvent::Submit(api::Command::FinishTcp { handle });
                        }
                        if session.req.len() > self.max_request_bytes {
                            session.req.clear();
                            return HttpServerEvent::Submit(api::Command::Close { handle });
                        }
                    }
                }
                HttpServerEvent::None
            }
            api::Event::UdpPacket { .. }
            | api::Event::UdpPacketV6 { .. }
            | api::Event::IpPacket { .. }
            | api::Event::IcmpReply { .. }
            | api::Event::IcmpReplyV6 { .. } => HttpServerEvent::None,
        }
    }

    pub fn mark_response(
        &mut self,
        handle: api::NetHandle,
        pending_bytes: usize,
        keep_alive: bool,
    ) {
        let Some(session) = self.sessions.get_mut(&handle.0) else { return; };
        session.pending_bytes = pending_bytes;
        session.sent_bytes = 0;
        session.pending_close = !keep_alive;
    }
}

pub fn parse_request_line(req: &[u8]) -> Option<HttpRequestLine<'_>> {
    let s = core::str::from_utf8(req).ok()?;
    let line_end = s.find("\r\n").or_else(|| s.find('\n')).unwrap_or(s.len());
    let line = s.get(..line_end)?;
    let mut it = line.split_whitespace();
    let method = it.next()?;
    let target = it.next()?;
    let version = it.next()?;
    Some(HttpRequestLine {
        method,
        target,
        version,
    })
}

pub fn query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let (_, q) = target.split_once('?')?;
    for part in q.split('&') {
        if let Some((k, v)) = part.split_once('=')
            && k == key
        {
            return Some(v);
        }
    }
    None
}

pub fn path_only(target: &str) -> &str {
    target.split_once('?').map(|(p, _)| p).unwrap_or(target)
}

pub fn header_has_token(req: &[u8], key: &str, token: &str) -> bool {
    let Some(value) = find_header(req, key) else {
        return false;
    };
    value
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(token))
}

pub fn keep_alive(req: &[u8], version: &str) -> bool {
    match version {
        "HTTP/1.1" => !header_has_token(req, "Connection", "close"),
        "HTTP/1.0" => header_has_token(req, "Connection", "keep-alive"),
        _ => false,
    }
}

pub fn header_end(req: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    while i + 3 < req.len() {
        if &req[i..i + 4] == b"\r\n\r\n" {
            return Some(i + 4);
        }
        i += 1;
    }
    let mut j = 0usize;
    while j + 1 < req.len() {
        if &req[j..j + 2] == b"\n\n" {
            return Some(j + 2);
        }
        j += 1;
    }
    None
}

pub fn find_header<'a>(req: &'a [u8], key: &str) -> Option<&'a str> {
    let s = core::str::from_utf8(req).ok()?;
    let mut lines = s.split('\n');
    let _ = lines.next()?;
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(key)
        {
            return Some(v.trim());
        }
    }
    None
}

pub fn content_length(req: &[u8]) -> Option<usize> {
    let value = find_header(req, "Content-Length")?;
    value.parse::<usize>().ok()
}

pub fn content_length_u64(req: &[u8]) -> Option<u64> {
    let value = find_header(req, "Content-Length")?;
    value.parse::<u64>().ok()
}

fn content_length_checked(req: &[u8]) -> Result<u64, ()> {
    match find_header(req, "Content-Length") {
        None => Ok(0),
        Some(value) => value.parse::<u64>().map_err(|_| ()),
    }
}

pub fn url_decode(s: &str, max_len: usize) -> Option<String> {
    if s.len() > max_len.saturating_mul(3) {
        return None;
    }

    let mut out = String::new();
    let mut i = 0usize;
    let b = s.as_bytes();
    while i < b.len() {
        if out.len() >= max_len {
            return None;
        }
        match b[i] {
            b'+' => {
                out.push(' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= b.len() {
                    return None;
                }
                let hi = b[i + 1];
                let lo = b[i + 2];
                let hex = |c: u8| -> Option<u8> {
                    match c {
                        b'0'..=b'9' => Some(c - b'0'),
                        b'a'..=b'f' => Some(c - b'a' + 10),
                        b'A'..=b'F' => Some(c - b'A' + 10),
                        _ => None,
                    }
                };
                let v = (hex(hi)? << 4) | hex(lo)?;
                out.push(char::from(v));
                i += 3;
            }
            other => {
                out.push(char::from(other));
                i += 1;
            }
        }
    }
    Some(out)
}

pub fn queue_response_head(
    out: &mut Vec<api::Command>,
    handle: api::NetHandle,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body_len: u64,
    keep_alive: bool,
) -> usize {
    let mut header = String::new();
    header.push_str(status);
    header.push_str("Content-Type: ");
    header.push_str(content_type);
    header.push_str("\r\n");
    if !extra_headers.is_empty() {
        header.push_str(extra_headers);
    }
    header.push_str("Content-Length: ");
    header.push_str(format!("{}", body_len).as_str());
    header.push_str(if keep_alive {
        "\r\nConnection: keep-alive\r\n\r\n"
    } else {
        "\r\nConnection: close\r\n\r\n"
    });
    let body_len_usize = body_len.min(usize::MAX as u64) as usize;
    let pending = header.len().saturating_add(body_len_usize);
    queue_send_bytes(out, handle, header.as_bytes());
    pending
}

pub fn queue_send_bytes(out: &mut Vec<api::Command>, handle: api::NetHandle, bytes: &[u8]) {
    for chunk in bytes.chunks(api::MAX_MSG) {
        out.push(api::Command::SendTcp {
            handle,
            data: api::ByteBuf::from_slice_trunc(chunk),
        });
    }
}

#[cfg(test)]
#[path = "vhttp_srv/tests.rs"]
mod tests;
