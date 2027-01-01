extern crate alloc;

use alloc::vec;
use alloc::{format, string::String, string::ToString, vec::Vec};

use trueos_time::{Duration as EmbassyDuration, Timer};

#[path = "vhttp_srv.rs"]
mod vhttp_srv;
use v::vnet as api;

use crate::disc::block::DeviceHandle;
use crate::r::fs::content_type_boundary::{mime_or_octet_stream, verify_named_bytes};
use crate::r::fs::trueosfs::authorized::{self as public_fs, Actor};
use crate::r::net::{VNet, ports};

#[path = "http_trueosfs_upload.rs"]
mod upload;

#[inline]
fn tsc_now() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // Best-effort cycle counter for perf measurements.
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

#[derive(Default)]
struct HttpPerf {
    bytes: u64,
    tsc_read: u64,
    tsc_submit: u64,
}

impl HttpPerf {
    fn record_read(&mut self, delta_tsc: u64) {
        self.tsc_read = self.tsc_read.saturating_add(delta_tsc);
    }

    fn record_submit(&mut self, delta_tsc: u64, bytes: usize) {
        self.tsc_submit = self.tsc_submit.saturating_add(delta_tsc);
        self.bytes = self.bytes.saturating_add(bytes as u64);
    }

    fn log(&self) {
        if self.bytes == 0 {
            return;
        }
        let total = self.tsc_read.saturating_add(self.tsc_submit);
        let cycles_per_byte = total / self.bytes;
        crate::log!(
            "http-trueosfs: perf bytes={} tsc_read={} tsc_submit={} tsc_total={} cycles_per_byte={}\n",
            self.bytes,
            self.tsc_read,
            self.tsc_submit,
            total,
            cycles_per_byte
        );
    }
}

const HTTP_TRUEOSFS_MAX_ENTRIES: usize = 1024;
const HTTP_TRUEOSFS_MAX_HEADER_BYTES: usize = 64 * 1024;
const HTTP_TRUEOSFS_UPLOAD_IDLE_TIMEOUT_MS: u64 = 60_000;
// Keep a bounded TX backlog (~half of TCP_TX_BUF_BYTES = 1 MiB) paced by
// smoltcp TCP Reno + TcpSent acceptance-credit events instead of fixed sleeps.
const HTTP_TRUEOSFS_STREAM_MAX_BYTES: usize = 256 * 1024;
const HTTP_TRUEOSFS_IN_FLIGHT_MAX_BYTES: usize = 512 * 1024;
const HTTP_TRUEOSFS_SEND_YIELD_COMMANDS: usize = 32;
const HTTP_TRUEOSFS_CREDIT_POLL_MS: u64 = 50;
const HTTP_MULTIPART_BOUNDARY: &str = "trueosfs-boundary";
const HTTP_MULTIPART_CONTENT_TYPE: &str = "multipart/byteranges; boundary=trueosfs-boundary";

struct HttpTrueosfsEndpoint {
    vnet: VNet,
    server: vhttp_srv::HttpServer,
    listener_ready: bool,
    dev_idx: usize,
}

fn http_trueosfs_open_endpoint(dev_idx: usize) -> Option<HttpTrueosfsEndpoint> {
    let usable = crate::net::adapter::ipv4_at(dev_idx).is_some()
        || crate::net::link_state_at(dev_idx)
            .map(|state| state.up)
            .unwrap_or(false);
    if !usable {
        return None;
    }
    let vnet = VNet::open(dev_idx)?;
    if vnet
        .submit(api::Command::OpenTcpListen {
            port: ports::HTTP_TRUEOSFS_TCP_PORT,
        })
        .is_err()
    {
        crate::log!("http-trueosfs: listen submit failed dev={} owner={}\n", dev_idx, vnet.owner());
        return None;
    }
    let ip = crate::net::adapter::ipv4_at(dev_idx);
    let ip_mode = match crate::net::adapter::dhcp_has_lease_at(dev_idx) {
        Some(true) => "dhcp",
        Some(false) => "fallback",
        None => "unknown",
    };
    let name = crate::net::device_name_at(dev_idx).unwrap_or("?");
    match ip {
        Some([a, b, c, d]) => crate::log!(
            "http-trueosfs: listen requested on tcp {} owner={} dev={} {} ip={}.{}.{}.{} mode={}\n",
            ports::HTTP_TRUEOSFS_TCP_PORT,
            vnet.owner(),
            dev_idx,
            name,
            a,
            b,
            c,
            d,
            ip_mode
        ),
        None => crate::log!(
            "http-trueosfs: listen requested on tcp {} owner={} dev={} {} ip=none\n",
            ports::HTTP_TRUEOSFS_TCP_PORT,
            vnet.owner(),
            dev_idx,
            name
        ),
    }
    Some(HttpTrueosfsEndpoint {
        vnet,
        server: vhttp_srv::HttpServer::with_streaming_limits(
            ports::HTTP_TRUEOSFS_TCP_PORT,
            HTTP_TRUEOSFS_MAX_HEADER_BYTES,
            upload::HTTP_UPLOAD_SEGMENT_BYTES,
            upload::HTTP_UPLOAD_SOFTCAP_BYTES,
            upload::HTTP_UPLOAD_RAM_BUDGET_BYTES,
        ),
        listener_ready: false,
        dev_idx,
    })
}

fn http_trueosfs_add_endpoints(endpoints: &mut Vec<HttpTrueosfsEndpoint>) -> usize {
    let mut added = 0;
    for dev_idx in 0..crate::net::device_count() {
        if endpoints.iter().any(|endpoint| endpoint.dev_idx == dev_idx) {
            continue;
        }
        if let Some(endpoint) = http_trueosfs_open_endpoint(dev_idx) {
            endpoints.push(endpoint);
            added += 1;
        }
    }
    added
}

fn http_stream_chunk_bytes(disk: DeviceHandle) -> usize {
    let mut base = disk.max_transfer_bytes() as usize;
    if base == 0 {
        base = 256 * 1024;
    }
    const MIN: usize = 16 * 1024;
    const MAX: usize = HTTP_TRUEOSFS_STREAM_MAX_BYTES;
    let block_size = (disk.info().block_size as usize).max(1);
    let mut safe = base.clamp(MIN, MAX);
    safe -= safe % block_size;
    if safe < MIN {
        safe = MIN;
    }
    safe
}

fn http_log_target_preview(prefix: &str, target: &str) {
    let path = vhttp_srv::path_only(target);
    crate::log!("http-trueosfs: {} target={}\n", prefix, path);
}

fn http_is_runnable_root_artifact(path: &str) -> bool {
    !path.contains('/') && path.ends_with(".bp")
}

fn http_root_artifact_timestamp_path(name: &str) -> String {
    format!("apps/common/.bp-meta/root/{}.updated", name)
}

fn http_current_timestamp_label() -> String {
    let unix = crate::r::net::ntp::current_unix_seconds().or_else(crate::time::unix_time_seconds);
    match unix {
        Some(ts) => {
            let (year, month, day, hour, minute, second) = http_unix_timestamp_to_ymdhms(ts);
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                year, month, day, hour, minute, second
            )
        }
        None => format!("uptime+{}s", crate::time::uptime_seconds()),
    }
}

fn http_is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn http_month_lengths(year: u32) -> [u8; 12] {
    if http_is_leap_year(year) {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    }
}

fn http_unix_timestamp_to_ymdhms(ts: u64) -> (u32, u8, u8, u8, u8, u8) {
    const SECS_PER_MIN: u64 = 60;
    const SECS_PER_HOUR: u64 = 60 * SECS_PER_MIN;
    const SECS_PER_DAY: u64 = 24 * SECS_PER_HOUR;

    let mut days = ts / SECS_PER_DAY;
    let mut rem = ts % SECS_PER_DAY;

    let hour = (rem / SECS_PER_HOUR) as u8;
    rem %= SECS_PER_HOUR;
    let minute = (rem / SECS_PER_MIN) as u8;
    let second = (rem % SECS_PER_MIN) as u8;

    let mut year = 1970u32;
    loop {
        let days_in_year = if http_is_leap_year(year) { 366 } else { 365 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }

    let lengths = http_month_lengths(year);
    let mut month_idx = 0usize;
    while month_idx < lengths.len() {
        let len = lengths[month_idx] as u64;
        if days < len {
            return (year, (month_idx + 1) as u8, (days + 1) as u8, hour, minute, second);
        }
        days -= len;
        month_idx += 1;
    }

    (year, 12, 31, hour, minute, second)
}

fn http_submit_commands(vnet: &VNet, cmds: Vec<api::Command>) {
    for cmd in cmds {
        let _ = vnet.submit(cmd);
    }
}

fn http_submit_busy_response(
    vnet: &VNet,
    server: &mut vhttp_srv::HttpServer,
    handle: api::NetHandle,
) {
    let body = b"server busy\n";
    let mut cmds = Vec::new();
    let pending = vhttp_srv::queue_response_head(
        &mut cmds,
        handle,
        "HTTP/1.1 503 Service Unavailable\r\n",
        "text/plain; charset=utf-8",
        "",
        body.len() as u64,
        false,
    );
    server.mark_response(handle, pending, false);
    vhttp_srv::queue_send_bytes(&mut cmds, handle, body);
    http_submit_commands(vnet, cmds);
}

fn http_submit_error_response(
    vnet: &VNet,
    server: &mut vhttp_srv::HttpServer,
    handle: api::NetHandle,
    status: &'static str,
    body: &'static [u8],
) {
    let mut cmds = Vec::new();
    let pending = vhttp_srv::queue_response_head(
        &mut cmds,
        handle,
        status,
        "text/plain; charset=utf-8",
        "",
        body.len() as u64,
        false,
    );
    server.mark_response(handle, pending, false);
    vhttp_srv::queue_send_bytes(&mut cmds, handle, body);
    http_submit_commands(vnet, cmds);
}

fn http_stream_drain_events(
    vnet: &VNet,
    server: &mut vhttp_srv::HttpServer,
    active: api::NetHandle,
    in_flight: &mut usize,
) -> bool {
    http_poll_listener(vnet, server);
    const MAX_DRAIN: usize = 64;
    for _ in 0..MAX_DRAIN {
        let Some(ev) = vnet.pop_event() else {
            return true;
        };
        if let api::Event::TcpSent { handle, len } = ev
            && handle == active
        {
            *in_flight = in_flight.saturating_sub(len as usize);
        }
        if matches!(ev, api::Event::Closed { handle } if handle == active) {
            if let vhttp_srv::HttpServerEvent::Submit(cmd) = server.on_event(ev) {
                http_submit_server_command(vnet, server, cmd);
            }
            crate::log!("http-trueosfs: stream cancelled handle={}\n", active.0);
            return false;
        }
        match server.on_event(ev) {
            vhttp_srv::HttpServerEvent::None => {}
            vhttp_srv::HttpServerEvent::Submit(cmd) => {
                http_submit_server_command(vnet, server, cmd);
            }
            vhttp_srv::HttpServerEvent::Error(msg) => {
                crate::log!("http-trueosfs: error {}\n", msg);
            }
            vhttp_srv::HttpServerEvent::RequestTooLarge { handle } => {
                http_submit_error_response(
                    vnet,
                    server,
                    handle,
                    "HTTP/1.1 413 Payload Too Large\r\n",
                    b"request too large\n",
                );
            }
            vhttp_srv::HttpServerEvent::BadRequest { handle } => {
                http_submit_error_response(
                    vnet,
                    server,
                    handle,
                    "HTTP/1.1 400 Bad Request\r\n",
                    b"bad request\n",
                );
            }
            vhttp_srv::HttpServerEvent::ServerBusy { handle }
            | vhttp_srv::HttpServerEvent::RequestReady { handle, .. } => {
                http_submit_busy_response(vnet, server, handle);
            }
            vhttp_srv::HttpServerEvent::StreamStart { handle, .. }
            | vhttp_srv::HttpServerEvent::StreamData { handle, .. } => {
                server.abort_stream(handle);
                http_submit_busy_response(vnet, server, handle);
            }
            vhttp_srv::HttpServerEvent::StreamAborted { .. } => {}
        }
    }
    true
}

fn http_submit_server_command(vnet: &VNet, server: &mut vhttp_srv::HttpServer, cmd: api::Command) {
    let listener = matches!(&cmd, api::Command::OpenTcpListen { .. });
    if vnet.submit(cmd).is_err() && listener {
        server.listener_submit_rejected();
        crate::log_warn!(target: "net"; "http-trueosfs: listener queue rejected; retry delayed\n");
    }
}

fn http_poll_listener(vnet: &VNet, server: &mut vhttp_srv::HttpServer) {
    if let vhttp_srv::HttpServerEvent::Submit(cmd) = server.poll_listener(trueos_time::Instant::now().as_millis()) {
        http_submit_server_command(vnet, server, cmd);
    }
}

fn http_wifi_observe_body(method: &str, path: &str) -> Option<String> {
    (method == "GET" && path == "/wifi/observe")
        .then(crate::net::wifi::diagnostic_snapshot_text)
}

async fn http_yield_once() {
    let mut yielded = false;
    core::future::poll_fn(|cx| {
        if yielded {
            core::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            core::task::Poll::Pending
        }
    })
    .await;
}

async fn http_stream_wait_credit(
    vnet: &VNet,
    server: &mut vhttp_srv::HttpServer,
    active: api::NetHandle,
    in_flight: &mut usize,
) -> bool {
    loop {
        if !http_stream_drain_events(vnet, server, active, in_flight) {
            return false;
        }
        if *in_flight < HTTP_TRUEOSFS_IN_FLIGHT_MAX_BYTES {
            return true;
        }
        let observed = vnet.event_change_generation();
        if !http_stream_drain_events(vnet, server, active, in_flight) {
            return false;
        }
        if *in_flight < HTTP_TRUEOSFS_IN_FLIGHT_MAX_BYTES {
            return true;
        }
        let mut ev_wait = core::pin::pin!(vnet.wait_event_change(observed));
        let mut fallback =
            core::pin::pin!(Timer::after(EmbassyDuration::from_millis(HTTP_TRUEOSFS_CREDIT_POLL_MS)));
        core::future::poll_fn(|cx| {
            if ev_wait.as_mut().poll(cx).is_ready() {
                return core::task::Poll::Ready(());
            }
            fallback.as_mut().poll(cx)
        })
        .await;
    }
}

async fn http_submit_body_bytes(
    vnet: &VNet,
    server: &mut vhttp_srv::HttpServer,
    handle: api::NetHandle,
    bytes: &[u8],
    in_flight: &mut usize,
) -> usize {
    let mut submitted = 0usize;
    let mut commands = 0usize;
    for chunk in bytes.chunks(api::MAX_MSG) {
        if *in_flight >= HTTP_TRUEOSFS_IN_FLIGHT_MAX_BYTES
            && !http_stream_wait_credit(vnet, server, handle, in_flight).await
        {
            return submitted;
        }
        if vnet
            .submit_tcp_async(handle, api::ByteBuf::from_slice_trunc(chunk))
            .await
            .is_err()
        {
            return submitted;
        }
        *in_flight = in_flight.saturating_add(chunk.len());
        submitted = submitted.saturating_add(chunk.len());
        commands = commands.saturating_add(1);
        if commands.is_multiple_of(HTTP_TRUEOSFS_SEND_YIELD_COMMANDS) {
            if !http_stream_drain_events(vnet, server, handle, in_flight) {
                return submitted;
            }
            http_yield_once().await;
        }
    }
    submitted
}

async fn http_stream_memory_bytes(
    vnet: &VNet,
    server: &mut vhttp_srv::HttpServer,
    handle: api::NetHandle,
    bytes: &[u8],
    in_flight: &mut usize,
    perf: &mut HttpPerf,
) -> bool {
    let mut commands = 0usize;
    for chunk in bytes.chunks(api::MAX_MSG) {
        if *in_flight >= HTTP_TRUEOSFS_IN_FLIGHT_MAX_BYTES
            && !http_stream_wait_credit(vnet, server, handle, in_flight).await
        {
            return false;
        }

        let t0 = tsc_now();
        let ok = vnet
            .submit_tcp_async(handle, api::ByteBuf::from_slice_trunc(chunk))
            .await
            .is_ok();
        let t1 = tsc_now();
        if !ok {
            return false;
        }
        *in_flight = in_flight.saturating_add(chunk.len());
        perf.record_submit(t1.wrapping_sub(t0), chunk.len());

        commands = commands.saturating_add(1);
        if commands.is_multiple_of(HTTP_TRUEOSFS_SEND_YIELD_COMMANDS) {
            if !http_stream_drain_events(vnet, server, handle, in_flight) {
                return false;
            }
            http_yield_once().await;
        }
    }
    true
}

async fn http_stream_file_range(
    vnet: &VNet,
    server: &mut vhttp_srv::HttpServer,
    handle: api::NetHandle,
    disk: DeviceHandle,
    path: &str,
    offset: u64,
    len: u64,
    in_flight: &mut usize,
    perf: &mut HttpPerf,
) -> bool {
    let chunk_bytes = http_stream_chunk_bytes(disk);
    let mut buffers = [vec![0u8; chunk_bytes], vec![0u8; chunk_bytes]];
    let mut remaining = len;
    let mut off = offset;
    let mut slot = 0usize;

    while remaining > 0 {
        if !http_stream_wait_credit(vnet, server, handle, in_flight).await {
            return false;
        }

        let buf = &mut buffers[slot];
        let want = core::cmp::min(remaining, buf.len() as u64) as usize;
        let t0 = tsc_now();
        let read =
            match public_fs::read_range(Actor::Public, disk, path, off, &mut buf[..want])
                .await
            {
                Ok(Some(n)) => n,
                Ok(None) | Err(_) => return false,
            };
        let t1 = tsc_now();
        perf.record_read(t1.wrapping_sub(t0));
        if read == 0 {
            return false;
        }
        if !http_stream_drain_events(vnet, server, handle, in_flight) {
            return false;
        }

        let t2 = tsc_now();
        let submitted = http_submit_body_bytes(vnet, server, handle, &buf[..read], in_flight).await;
        let t3 = tsc_now();
        perf.record_submit(t3.wrapping_sub(t2), submitted);
        if submitted < read {
            return false;
        }

        off = off.saturating_add(read as u64);
        remaining = remaining.saturating_sub(read as u64);
        slot ^= 1;
    }
    true
}

#[derive(Clone, Debug)]
struct MultipartPart {
    start: u64,
    end: u64,
    header: String,
}

enum HttpBodyPlan {
    Bytes(Vec<u8>),
    File {
        disk: DeviceHandle,
        path: String,
        offset: u64,
        len: u64,
    },
    Multipart {
        disk: DeviceHandle,
        path: String,
        parts: Vec<MultipartPart>,
        boundary: String,
    },
    None,
}

struct HttpResponsePlan {
    status: &'static str,
    content_type: &'static str,
    extra_headers: String,
    body_len: u64,
    body: HttpBodyPlan,
}

fn http_plain_response(status: &'static str, msg: &'static str) -> HttpResponsePlan {
    let body = msg.as_bytes().to_vec();
    HttpResponsePlan {
        status,
        content_type: "text/plain; charset=utf-8",
        extra_headers: String::new(),
        body_len: body.len() as u64,
        body: HttpBodyPlan::Bytes(body),
    }
}

fn http_owned_plain_response(status: &'static str, msg: String) -> HttpResponsePlan {
    let body = msg.into_bytes();
    HttpResponsePlan {
        status,
        content_type: "text/plain; charset=utf-8",
        extra_headers: String::new(),
        body_len: body.len() as u64,
        body: HttpBodyPlan::Bytes(body),
    }
}

fn http_json_response(status: &'static str, body: Vec<u8>) -> HttpResponsePlan {
    HttpResponsePlan {
        status,
        content_type: "application/json; charset=utf-8",
        extra_headers: String::from("Cache-Control: no-store\r\n"),
        body_len: body.len() as u64,
        body: HttpBodyPlan::Bytes(body),
    }
}

/// The HTTP lane never touches USB registers. Live requests enter the bounded,
/// controller-selected queue and execute on the task owning the existing host.
async fn http_heal_request(body: &[u8]) -> HttpResponsePlan {
    use crate::usb3::heal_protocol::{self, HealSubmitError, HealWaitError};
    let pending = match heal_protocol::submit_json(body) {
        Ok(pending) => pending,
        Err(error) => {
            let (status, detail) = match error {
                HealSubmitError::TooLarge => ("HTTP/1.1 413 Payload Too Large\r\n", "Heal JSON exceeds 8192 bytes\n"),
                HealSubmitError::InvalidJson => ("HTTP/1.1 400 Bad Request\r\n", "invalid Heal JSON\n"),
                HealSubmitError::QueueFull => ("HTTP/1.1 503 Service Unavailable\r\n", "Heal queue full\n"),
                HealSubmitError::OwnerBusy => ("HTTP/1.1 503 Service Unavailable\r\n", "Heal repair unavailable: event pump stopped or owner enumeration/handoff in progress; use cached GET /usb/heal/observe\n"),
                HealSubmitError::ControllerUnavailable => ("HTTP/1.1 503 Service Unavailable\r\n", "controller has no Heal owner report; use GET /usb/heal/observe\n"),
            };
            return http_plain_response(status, detail);
        }
    };
    match pending.wait().await {
        Ok(response) => {
            let status = if response.status == heal_protocol::HealResponseStatus::Ok {
                "HTTP/1.1 200 OK\r\n"
            } else {
                "HTTP/1.1 409 Conflict\r\n"
            };
            http_json_response(status, serde_json::to_vec(&response).unwrap_or_default())
        }
        Err(HealWaitError::ExpiredBeforeExecution) => http_plain_response(
            "HTTP/1.1 504 Gateway Timeout\r\n",
            "Heal owner busy; queued request cancelled before execution; inspect cached /usb/heal/observe and runtime dump\n",
        ),
        Err(HealWaitError::OperationInProgress) => http_plain_response(
            "HTTP/1.1 504 Gateway Timeout\r\n",
            "Heal operation already executing; owner retains its bounded future; inspect /usb/heal/observe before retrying\n",
        ),
    }
}

fn http_parse_explicit_blob_override(
    target: &str,
    name: &str,
    byte_len: u64,
) -> Result<bool, HttpResponsePlan> {
    if let Some(raw) = vhttp_srv::query_param(target, "content") {
        if raw.eq_ignore_ascii_case("blob") {
            crate::log_important!(
                target: "storage";
                "http-trueosfs: content-admission decision=explicit-blob name={} bytes={} type={}\n",
                name,
                byte_len,
                infer::ContentTypeId::BLOB.raw(),
            );
            return Ok(true);
        }
        crate::r::fs::trueosfs::record_type_reject(
            crate::r::fs::trueosfs::ContentIdentityRejectReason::Other,
        );
        return Err(http_plain_response(
            "HTTP/1.1 400 Bad Request\r\n",
            "unsupported content override\n",
        ));
    }
    Ok(false)
}

fn http_upload_content_type(
    target: &str,
    name: &str,
    bytes: &[u8],
) -> Result<infer::ContentTypeId, HttpResponsePlan> {
    if http_parse_explicit_blob_override(target, name, bytes.len() as u64)? {
        return Ok(infer::ContentTypeId::BLOB);
    }

    match verify_named_bytes(name, bytes) {
        Ok(content_type) => Ok(content_type),
        Err(_) => {
            crate::log_important!(
                target: "storage";
                "http-trueosfs: content-admission decision=default-blob name={} bytes={} type={}\n",
                name,
                bytes.len(),
                infer::ContentTypeId::BLOB.raw(),
            );
            Ok(infer::ContentTypeId::BLOB)
        }
    }
}

async fn http_post_commit_bookkeeping(
    disk: DeviceHandle,
    full_path: &str,
    content_type: infer::ContentTypeId,
) {
    if content_type == infer::ContentTypeId::BLOB {
        crate::r::fs::trueosfs::record_explicit_blob_import();
    }
    if http_is_runnable_root_artifact(full_path) {
        let stamp_path = http_root_artifact_timestamp_path(full_path);
        let mut stamp = http_current_timestamp_label();
        stamp.push('\n');
        let _ = public_fs::write(
            Actor::Public,
            disk,
            stamp_path.as_str(),
            stamp.as_bytes(),
            infer::ContentTypeId::UTF8_TEXT,
            false,
        )
        .await;
    }
}

async fn http_remove_parts_on_disk(disk: DeviceHandle, part_paths: &[String]) {
    for part in part_paths {
        let _ = public_fs::remove(
            Actor::Public,
            disk,
            part.as_str(),
            Some(crate::r::fs::trueosfs::NodeKind::File),
        )
        .await;
    }
}

async fn http_remove_stale_parts(
    roots: &[crate::r::fs::trueosfs::RootInfo],
    stale_parts: &[(u32, String)],
) {
    for (root_raw, part_path) in stale_parts {
        if let Some(root) = roots.iter().find(|r| r.disk_id.raw() == *root_raw)
            && let Some(disk) = crate::disc::block::device_handle(root.disk_id)
        {
            let _ = public_fs::remove(
                Actor::Public,
                disk,
                part_path.as_str(),
                Some(crate::r::fs::trueosfs::NodeKind::File),
            )
            .await;
        }
    }
}

async fn http_validate_resume_request(
    target: &str,
    body_len: u64,
    roots: &[crate::r::fs::trueosfs::RootInfo],
    upload_mgr: &mut upload::UploadManager,
) -> Result<(DeviceHandle, upload::ResumePlan), HttpResponsePlan> {
    let Some(id) = vhttp_srv::query_param(target, "id").and_then(|v| v.parse::<u64>().ok()) else {
        return Err(http_plain_response("HTTP/1.1 400 Bad Request\r\n", "missing upload id\n"));
    };
    let Some(offset) = vhttp_srv::query_param(target, "offset").and_then(|v| v.parse::<u64>().ok()) else {
        return Err(http_plain_response("HTTP/1.1 400 Bad Request\r\n", "missing resume offset\n"));
    };
    let Some(total) = vhttp_srv::query_param(target, "total").and_then(|v| v.parse::<u64>().ok()) else {
        return Err(http_plain_response("HTTP/1.1 400 Bad Request\r\n", "missing total length\n"));
    };
    let Some(sha_hex) = vhttp_srv::query_param(target, "sha256") else {
        return Err(http_plain_response("HTTP/1.1 400 Bad Request\r\n", "missing resume sha256\n"));
    };

    let plan = match upload_mgr.prepare_resume(id, offset, total, sha_hex) {
        Ok(plan) => plan,
        Err(upload::ResumeError::Busy) => {
            return Err(http_plain_response("HTTP/1.1 503 Service Unavailable\r\n", "upload busy\n"));
        }
        Err(upload::ResumeError::NotFound) => {
            return Err(http_plain_response("HTTP/1.1 404 Not Found\r\n", "unknown partial upload\n"));
        }
        Err(upload::ResumeError::AlreadyActive) => {
            return Err(http_plain_response("HTTP/1.1 409 Conflict\r\n", "upload already active\n"));
        }
        Err(upload::ResumeError::OffsetOrSizeMismatch) => {
            return Err(http_plain_response(
                "HTTP/1.1 409 Conflict\r\n",
                "resume offset or total size mismatch\n",
            ));
        }
        Err(upload::ResumeError::BadHashFormat) => {
            return Err(http_plain_response("HTTP/1.1 400 Bad Request\r\n", "invalid sha256 hex\n"));
        }
        Err(upload::ResumeError::HashMismatch) => {
            return Err(http_plain_response(
                "HTTP/1.1 409 Conflict\r\n",
                "resume sha256 mismatch: selected file does not match partial upload\n",
            ));
        }
    };

    if body_len != plan.remaining_bytes {
        upload_mgr.interrupt_upload(plan.id, http_current_timestamp_label());
        return Err(http_plain_response(
            "HTTP/1.1 400 Bad Request\r\n",
            "resume body length mismatch\n",
        ));
    }

    let Some(root) = roots.iter().find(|r| r.disk_id.raw() == plan.root_raw) else {
        upload_mgr.interrupt_upload(plan.id, http_current_timestamp_label());
        return Err(http_plain_response("HTTP/1.1 404 Not Found\r\n", "unknown root\n"));
    };
    let Some(disk) = crate::disc::block::device_handle(root.disk_id) else {
        upload_mgr.interrupt_upload(plan.id, http_current_timestamp_label());
        return Err(http_plain_response(
            "HTTP/1.1 503 Service Unavailable\r\n",
            "root unavailable\n",
        ));
    };

    for part_path in plan.part_paths.iter() {
        match public_fs::node_info(Actor::Public, disk, part_path.as_str()).await {
            Ok(Some(info))
                if info.kind == crate::r::fs::trueosfs::NodeKind::File
                    && info.data_len == upload::HTTP_UPLOAD_SEGMENT_BYTES as u64 => {}
            _ => {
                upload_mgr.interrupt_upload(plan.id, http_current_timestamp_label());
                return Err(http_plain_response(
                    "HTTP/1.1 409 Conflict\r\n",
                    "partial upload segment missing on disk; forget and re-upload\n",
                ));
            }
        }
    }

    crate::log_important!(
        target: "storage";
        "http-trueosfs: resuming partial upload id={} path={} completed_parts={} remaining={} total={}\n",
        plan.id,
        plan.path,
        plan.completed_segments,
        plan.remaining_bytes,
        plan.total_bytes,
    );
    Ok((disk, plan))
}

async fn http_assemble_segmented_file(
    disk: DeviceHandle,
    upload_id: u64,
    tail_bytes: &[u8],
    upload_mgr: &mut upload::UploadManager,
) -> HttpResponsePlan {
    let Some((full_path, total_bytes, content_type, part_paths)) =
        upload_mgr.inspect_final_assembly(upload_id, tail_bytes)
    else {
        return http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "missing upload record\n");
    };

    // Pin immutable read handles for every committed 256 MiB part file BEFORE
    // acquiring the root write lease via `write_begin`, avoiding lease recursion.
    let mut part_handles = Vec::with_capacity(part_paths.len());
    for part_path in part_paths.iter() {
        match public_fs::open_read(Actor::Public, disk, part_path.as_str()).await {
            Ok(Some(read_handle))
                if read_handle.data_len() == upload::HTTP_UPLOAD_SEGMENT_BYTES as u64 =>
            {
                part_handles.push(read_handle);
            }
            Ok(_) => {
                upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
                return http_plain_response(
                    "HTTP/1.1 409 Conflict\r\n",
                    "partial upload segment missing during assembly\n",
                );
            }
            Err(crate::disc::block::Error::PermissionDenied) => {
                upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
                return http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n");
            }
            Err(_) => {
                upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
                return http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "part read error\n");
            }
        }
    }

    let stream_handle = match public_fs::write_begin(
        Actor::Public,
        disk,
        full_path.as_str(),
        total_bytes,
        content_type,
        false,
    )
    .await
    {
        Ok(Some(handle)) => handle,
        Ok(None) => {
            upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
            return http_plain_response("HTTP/1.1 507 Insufficient Storage\r\n", "upload failed\n");
        }
        Err(crate::disc::block::Error::PermissionDenied) => {
            upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
            return http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n");
        }
        Err(_) => {
            upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
            return http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "upload error\n");
        }
    };

    let copy_chunk_bytes = http_stream_chunk_bytes(disk);
    let mut copy_buf = vec![0u8; copy_chunk_bytes];
    for read_handle in part_handles {
        let part_len = read_handle.data_len();
        let mut off = 0u64;
        while off < part_len {
            let want = core::cmp::min(copy_buf.len() as u64, part_len - off) as usize;
            let got = match crate::r::fs::trueosfs::file_read_handle_range_async(
                read_handle,
                off,
                &mut copy_buf[..want],
            )
            .await
            {
                Ok(Some(n)) if n > 0 => n,
                _ => {
                    let _ = crate::r::fs::trueosfs::file_write_abort_async(stream_handle).await;
                    upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
                    return http_plain_response(
                        "HTTP/1.1 500 Internal Server Error\r\n",
                        "segment read error\n",
                    );
                }
            };
            if crate::r::fs::trueosfs::file_write_chunk_async(stream_handle, &copy_buf[..got])
                .await
                .is_err()
            {
                let _ = crate::r::fs::trueosfs::file_write_abort_async(stream_handle).await;
                upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
                return http_plain_response(
                    "HTTP/1.1 500 Internal Server Error\r\n",
                    "assembly write error\n",
                );
            }
            off = off.saturating_add(got as u64);
        }
    }
    drop(copy_buf);

    for chunk in tail_bytes.chunks(64 * 1024) {
        if crate::r::fs::trueosfs::file_write_chunk_async(stream_handle, chunk)
            .await
            .is_err()
        {
            let _ = crate::r::fs::trueosfs::file_write_abort_async(stream_handle).await;
            upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
            return http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "tail write error\n");
        }
    }

    if crate::r::fs::trueosfs::file_write_finish_async(stream_handle)
        .await
        .is_err()
    {
        let _ = crate::r::fs::trueosfs::file_write_abort_async(stream_handle).await;
        upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
        return http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "upload finish error\n");
    }

    if let Some(parts_to_remove) = upload_mgr.complete_upload(upload_id) {
        http_remove_parts_on_disk(disk, &parts_to_remove).await;
    }
    http_post_commit_bookkeeping(disk, full_path.as_str(), content_type).await;
    crate::log_important!(
        target: "storage";
        "http-trueosfs: segmented-upload assembled id={} path={} bytes={} parts={} type={}\n",
        upload_id,
        full_path,
        total_bytes,
        part_paths.len(),
        content_type.raw(),
    );
    http_plain_response("HTTP/1.1 200 OK\r\n", "upload ok\n")
}

#[allow(clippy::too_many_arguments)]
fn http_drain_upload_events(
    endpoint: &mut HttpTrueosfsEndpoint,
    active: api::NetHandle,
    recv_buf: &mut Vec<u8>,
    target_cap: usize,
    spill: &mut Vec<u8>,
    total_received: &mut u64,
    stream_done: &mut bool,
    stream_aborted: &mut bool,
    closed_by_peer: &mut bool,
) -> bool {
    http_poll_listener(&endpoint.vnet, &mut endpoint.server);
    if !spill.is_empty() && recv_buf.len() < target_cap {
        let room = target_cap - recv_buf.len();
        let take = room.min(spill.len());
        recv_buf.extend_from_slice(&spill[..take]);
        spill.drain(..take);
    }
    if recv_buf.len() >= target_cap || *stream_done || *stream_aborted {
        return false;
    }

    let mut progressed = false;
    const MAX_DRAIN: usize = 128;
    for _ in 0..MAX_DRAIN {
        if recv_buf.len() >= target_cap || *stream_done || *stream_aborted {
            break;
        }
        let Some(ev) = endpoint.vnet.pop_event() else {
            break;
        };
        progressed = true;
        if !endpoint.listener_ready
            && let api::Event::Opened {
                kind: api::SocketKind::Tcp,
                ..
            } = ev
        {
            endpoint.listener_ready = true;
            crate::r::readiness::set(crate::r::readiness::HTTP_TRUEOSFS_LISTENING);
        }
        let active_closed = matches!(ev, api::Event::Closed { handle } if handle == active);
        let active_eof = matches!(ev, api::Event::TcpReadClosed { handle } if handle == active);

        match endpoint.server.on_event(ev) {
            vhttp_srv::HttpServerEvent::None => {}
            vhttp_srv::HttpServerEvent::Submit(cmd) => {
                http_submit_server_command(&endpoint.vnet, &mut endpoint.server, cmd);
            }
            vhttp_srv::HttpServerEvent::Error(msg) => {
                crate::log!("http-trueosfs: error {}\n", msg);
            }
            vhttp_srv::HttpServerEvent::StreamData { handle, data, done } if handle == active => {
                let slice = data.as_slice();
                *total_received = total_received.saturating_add(slice.len() as u64);
                let room = target_cap.saturating_sub(recv_buf.len());
                let take = room.min(slice.len());
                if take > 0 {
                    recv_buf.extend_from_slice(&slice[..take]);
                }
                if take < slice.len() {
                    spill.extend_from_slice(&slice[take..]);
                }
                if done {
                    *stream_done = true;
                }
            }
            vhttp_srv::HttpServerEvent::StreamAborted { handle } if handle == active => {
                *stream_aborted = true;
            }
            vhttp_srv::HttpServerEvent::RequestTooLarge { handle } => {
                http_submit_error_response(
                    &endpoint.vnet,
                    &mut endpoint.server,
                    handle,
                    "HTTP/1.1 413 Payload Too Large\r\n",
                    b"request too large\n",
                );
            }
            vhttp_srv::HttpServerEvent::BadRequest { handle } => {
                http_submit_error_response(
                    &endpoint.vnet,
                    &mut endpoint.server,
                    handle,
                    "HTTP/1.1 400 Bad Request\r\n",
                    b"bad request\n",
                );
            }
            vhttp_srv::HttpServerEvent::ServerBusy { handle }
            | vhttp_srv::HttpServerEvent::RequestReady { handle, .. } => {
                http_submit_busy_response(&endpoint.vnet, &mut endpoint.server, handle);
            }
            vhttp_srv::HttpServerEvent::StreamStart { handle, .. }
            | vhttp_srv::HttpServerEvent::StreamData { handle, .. } => {
                endpoint.server.abort_stream(handle);
                http_submit_busy_response(&endpoint.vnet, &mut endpoint.server, handle);
            }
            vhttp_srv::HttpServerEvent::StreamAborted { .. } => {}
        }

        if active_closed {
            *closed_by_peer = true;
            if !*stream_done {
                *stream_aborted = true;
            }
        } else if active_eof && !*stream_done {
            *stream_aborted = true;
        }
    }
    progressed
}

/// Receive a `> 256 MiB` upload stream using at most two 256 MiB RAM buffers
/// (`512 MiB` ceiling), writing full 256 MiB segments to disk concurrently while
/// receiving the next segment, then assembling the final file.
#[allow(clippy::too_many_arguments)]
async fn http_receive_and_commit_segmented_upload(
    endpoint: &mut HttpTrueosfsEndpoint,
    handle: api::NetHandle,
    keep_alive: bool,
    disk: DeviceHandle,
    upload_id: u64,
    expected_stream_bytes: u64,
    initial_body: Vec<u8>,
    upload_mgr: &mut upload::UploadManager,
) -> Option<(HttpResponsePlan, bool)> {
    let first_cap =
        core::cmp::min(expected_stream_bytes, upload::HTTP_UPLOAD_SEGMENT_BYTES as u64) as usize;
    let mut recv_buf: Vec<u8> = Vec::new();
    if recv_buf.try_reserve_exact(first_cap).is_err() {
        upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
        endpoint.server.abort_stream(handle);
        return Some((
            http_plain_response(
                "HTTP/1.1 503 Service Unavailable\r\n",
                "cant upload currently: insufficient RAM\n",
            ),
            false,
        ));
    }

    let mut flush_buf: Vec<u8> = Vec::new();
    let mut spill: Vec<u8> = Vec::new();
    let mut total_received = initial_body.len() as u64;
    let mut flushed_in_this_stream = 0u64;
    let mut stream_done = total_received >= expected_stream_bytes;
    let mut stream_aborted = false;
    let mut closed_by_peer = false;

    let init_take = first_cap.min(initial_body.len());
    recv_buf.extend_from_slice(&initial_body[..init_take]);
    if init_take < initial_body.len() {
        spill.extend_from_slice(&initial_body[init_take..]);
    }
    drop(initial_body);

    loop {
        let unflushed_remaining = expected_stream_bytes.saturating_sub(flushed_in_this_stream);
        let current_target =
            core::cmp::min(unflushed_remaining, upload::HTTP_UPLOAD_SEGMENT_BYTES as u64) as usize;

        if !spill.is_empty() && recv_buf.len() < current_target {
            let room = current_target - recv_buf.len();
            let take = room.min(spill.len());
            recv_buf.extend_from_slice(&spill[..take]);
            spill.drain(..take);
        }

        // Flush a full 256 MiB segment to disk whenever additional bytes follow it.
        if recv_buf.len() == upload::HTTP_UPLOAD_SEGMENT_BYTES
            && unflushed_remaining > upload::HTTP_UPLOAD_SEGMENT_BYTES as u64
        {
            let Some((segment_idx, part_path)) = upload_mgr.next_segment_part_path(upload_id) else {
                endpoint.server.abort_stream(handle);
                return Some((
                    http_plain_response(
                        "HTTP/1.1 500 Internal Server Error\r\n",
                        "upload state lost\n",
                    ),
                    false,
                ));
            };

            flush_buf.clear();
            core::mem::swap(&mut flush_buf, &mut recv_buf);

            let after_this_flush =
                unflushed_remaining.saturating_sub(upload::HTTP_UPLOAD_SEGMENT_BYTES as u64);
            let next_cap =
                core::cmp::min(after_this_flush, upload::HTTP_UPLOAD_SEGMENT_BYTES as u64) as usize;
            let can_overlap_rx = recv_buf.capacity() >= next_cap
                || recv_buf
                    .try_reserve_exact(next_cap.saturating_sub(recv_buf.capacity()))
                    .is_ok();

            if can_overlap_rx && !spill.is_empty() && recv_buf.len() < next_cap {
                let room = next_cap - recv_buf.len();
                let take = room.min(spill.len());
                recv_buf.extend_from_slice(&spill[..take]);
                spill.drain(..take);
            }

            let write_res = {
                let mut write_fut = core::pin::pin!(public_fs::write(
                    Actor::Public,
                    disk,
                    part_path.as_str(),
                    flush_buf.as_slice(),
                    infer::ContentTypeId::BLOB,
                    false,
                ));
                let mut rx_fut = core::pin::pin!(async {
                    if !can_overlap_rx {
                        return;
                    }
                    while recv_buf.len() < next_cap && !stream_done && !stream_aborted {
                        let observed = endpoint.vnet.event_change_generation();
                        if http_drain_upload_events(
                            endpoint,
                            handle,
                            &mut recv_buf,
                            next_cap,
                            &mut spill,
                            &mut total_received,
                            &mut stream_done,
                            &mut stream_aborted,
                            &mut closed_by_peer,
                        ) {
                            continue;
                        }
                        if recv_buf.len() >= next_cap || stream_done || stream_aborted {
                            break;
                        }
                        endpoint.vnet.wait_event_change(observed).await;
                    }
                });
                let mut rx_finished = false;
                core::future::poll_fn(|cx| {
                    if !rx_finished && rx_fut.as_mut().poll(cx).is_ready() {
                        rx_finished = true;
                    }
                    write_fut.as_mut().poll(cx)
                })
                .await
            };

            match write_res {
                Ok(true) => {
                    upload_mgr.record_segment_committed(
                        upload_id,
                        segment_idx,
                        flush_buf.as_slice(),
                        http_current_timestamp_label(),
                    );
                    flushed_in_this_stream = flushed_in_this_stream
                        .saturating_add(upload::HTTP_UPLOAD_SEGMENT_BYTES as u64);
                    flush_buf.clear();
                    crate::log_important!(
                        target: "storage";
                        "http-trueosfs: segment committed id={} part={} seg={} total_flushed={}\n",
                        upload_id,
                        part_path,
                        segment_idx + 1,
                        flushed_in_this_stream,
                    );
                    // If the second buffer could not be reserved under memory pressure,
                    // recycle the existing 256 MiB buffer for the next segment.
                    if !can_overlap_rx && recv_buf.capacity() == 0 {
                        core::mem::swap(&mut recv_buf, &mut flush_buf);
                    }
                    continue;
                }
                Ok(false) => {
                    upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
                    endpoint.server.abort_stream(handle);
                    return (!closed_by_peer).then_some((
                        http_plain_response(
                            "HTTP/1.1 507 Insufficient Storage\r\n",
                            "upload failed: insufficient disk space\n",
                        ),
                        false,
                    ));
                }
                Err(crate::disc::block::Error::PermissionDenied) => {
                    upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
                    endpoint.server.abort_stream(handle);
                    return (!closed_by_peer).then_some((
                        http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n"),
                        false,
                    ));
                }
                Err(_) => {
                    upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
                    endpoint.server.abort_stream(handle);
                    return (!closed_by_peer).then_some((
                        http_plain_response(
                            "HTTP/1.1 500 Internal Server Error\r\n",
                            "segment write error\n",
                        ),
                        false,
                    ));
                }
            }
        }

        if stream_done && spill.is_empty() && recv_buf.len() == current_target {
            break;
        }

        if stream_aborted {
            let retained = upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
            crate::log_important!(
                target: "storage";
                "http-trueosfs: segmented-upload interrupted id={} retained_partial={}\n",
                upload_id,
                retained,
            );
            endpoint.server.abort_stream(handle);
            return (!closed_by_peer).then_some((
                http_plain_response(
                    "HTTP/1.1 400 Bad Request\r\n",
                    "upload interrupted; committed segments retained for resume\n",
                ),
                false,
            ));
        }

        let before = total_received;
        let observed = endpoint.vnet.event_change_generation();
        if http_drain_upload_events(
            endpoint,
            handle,
            &mut recv_buf,
            current_target,
            &mut spill,
            &mut total_received,
            &mut stream_done,
            &mut stream_aborted,
            &mut closed_by_peer,
        ) {
            continue;
        }
        if recv_buf.len() >= current_target || stream_done || stream_aborted {
            continue;
        }

        let mut ev_wait = core::pin::pin!(endpoint.vnet.wait_event_change(observed));
        let mut idle_timeout = core::pin::pin!(Timer::after(EmbassyDuration::from_millis(
            HTTP_TRUEOSFS_UPLOAD_IDLE_TIMEOUT_MS,
        )));
        let timed_out = core::future::poll_fn(|cx| {
            if ev_wait.as_mut().poll(cx).is_ready() {
                return core::task::Poll::Ready(false);
            }
            if idle_timeout.as_mut().poll(cx).is_ready() {
                return core::task::Poll::Ready(true);
            }
            core::task::Poll::Pending
        })
        .await;

        if timed_out && total_received == before {
            let retained = upload_mgr.interrupt_upload(upload_id, http_current_timestamp_label());
            crate::log_warn!(
                target: "storage";
                "http-trueosfs: segmented-upload idle timeout id={} retained_partial={}\n",
                upload_id,
                retained,
            );
            endpoint.server.abort_stream(handle);
            let _ = endpoint.vnet.submit(api::Command::Close { handle });
            return None;
        }
    }

    drop(flush_buf);
    let response =
        http_assemble_segmented_file(disk, upload_id, recv_buf.as_slice(), upload_mgr).await;
    let ok = response.status.starts_with("HTTP/1.1 200 ");
    Some((response, keep_alive && ok && !closed_by_peer))
}

async fn http_send_response_plan(
    endpoint: &mut HttpTrueosfsEndpoint,
    handle: api::NetHandle,
    keep_alive: bool,
    response: HttpResponsePlan,
) {
    let HttpResponsePlan {
        status,
        content_type,
        extra_headers,
        body_len,
        body,
    } = response;
    let mut cmds = Vec::new();
    let pending = vhttp_srv::queue_response_head(
        &mut cmds,
        handle,
        status,
        content_type,
        extra_headers.as_str(),
        body_len,
        keep_alive,
    );
    endpoint.server.mark_response(handle, pending, keep_alive);
    http_submit_commands(&endpoint.vnet, cmds);

    let mut perf = HttpPerf::default();
    let mut in_flight = 0usize;

    match body {
        HttpBodyPlan::Bytes(bytes) => {
            let _ = http_stream_memory_bytes(
                &endpoint.vnet,
                &mut endpoint.server,
                handle,
                bytes.as_slice(),
                &mut in_flight,
                &mut perf,
            )
            .await;
        }
        HttpBodyPlan::File {
            disk,
            path,
            offset,
            len,
        } => {
            http_stream_file_range(
                &endpoint.vnet,
                &mut endpoint.server,
                handle,
                disk,
                path.as_str(),
                offset,
                len,
                &mut in_flight,
                &mut perf,
            )
            .await;
        }
        HttpBodyPlan::Multipart {
            disk,
            path,
            parts,
            boundary,
        } => {
            for part in parts {
                let mut cmds = Vec::new();
                vhttp_srv::queue_send_bytes(&mut cmds, handle, part.header.as_bytes());
                http_submit_commands(&endpoint.vnet, cmds);
                let len = part.end.saturating_sub(part.start).saturating_add(1);
                if !http_stream_file_range(
                    &endpoint.vnet,
                    &mut endpoint.server,
                    handle,
                    disk,
                    path.as_str(),
                    part.start,
                    len,
                    &mut in_flight,
                    &mut perf,
                )
                .await
                {
                    break;
                }
                let mut cmds = Vec::new();
                vhttp_srv::queue_send_bytes(&mut cmds, handle, b"\r\n");
                http_submit_commands(&endpoint.vnet, cmds);
            }
            let closing = format!("--{}--\r\n", boundary);
            let mut cmds = Vec::new();
            vhttp_srv::queue_send_bytes(&mut cmds, handle, closing.as_bytes());
            http_submit_commands(&endpoint.vnet, cmds);
        }
        HttpBodyPlan::None => {}
    }

    perf.log();
}

fn http_normalize_rel_path(raw: &str, max_len: usize) -> Option<String> {
    let mut out = String::new();
    for seg in raw.split('/') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return None;
        }
        if seg.contains('\\') {
            return None;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(seg);
        if out.len() > max_len {
            return None;
        }
    }
    Some(out)
}

fn http_normalize_rel_path_decoded(raw: &str, max_len: usize) -> Option<String> {
    let decoded = vhttp_srv::url_decode(raw, max_len)?;
    http_normalize_rel_path(decoded.as_str(), max_len)
}

fn http_normalize_name(raw: &str, max_len: usize) -> Option<String> {
    let decoded = vhttp_srv::url_decode(raw, max_len)?;
    if decoded.is_empty() || decoded.contains('/') || decoded.contains('\\') {
        return None;
    }
    if decoded == "." || decoded == ".." {
        return None;
    }
    Some(decoded)
}

fn http_join_rel_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", dir, name)
    }
}

fn http_parse_root_and_dir(target: &str, prefix: &str) -> Option<(u32, String)> {
    let rest = vhttp_srv::path_only(target).strip_prefix(prefix)?;
    if rest.is_empty() {
        return None;
    }
    let (root_raw_s, enc_dir) = match rest.split_once('/') {
        Some((root, dir)) => (root, dir),
        None => (rest, ""),
    };
    let root_raw = root_raw_s.parse::<u32>().ok()?;
    let dir = http_normalize_rel_path_decoded(enc_dir, 240)?;
    Some((root_raw, dir))
}

fn http_etag_from_len(len: u64) -> String {
    // Weak ETag for baseline mode: stable per file length.
    format!("W/\"len-{}\"", len)
}

fn http_etag_matches(value: &str, etag: &str) -> bool {
    let etag_trim = etag.trim();
    let etag_unquoted = etag_trim.trim_matches('"');
    for raw in value.split(',') {
        let mut tag = raw.trim();
        if tag == "*" {
            return true;
        }
        if let Some(stripped) = tag.strip_prefix("W/") {
            tag = stripped.trim();
        }
        if tag == etag_trim {
            return true;
        }
        let tag_unquoted = tag.trim_matches('"');
        if tag_unquoted == etag_unquoted {
            return true;
        }
    }
    false
}

fn http_parse_range_header(value: &str, total_len: u64) -> Option<Vec<(u64, u64)>> {
    if total_len == 0 {
        return None;
    }
    let value = value.trim();
    let value = value.strip_prefix("bytes=")?;
    let mut out: Vec<(u64, u64)> = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (start_s, end_s) = part.split_once('-')?;
        if start_s.is_empty() {
            let suffix = end_s.parse::<u64>().ok()?;
            if suffix == 0 {
                return None;
            }
            let start = if suffix >= total_len {
                0
            } else {
                total_len.saturating_sub(suffix)
            };
            let end = total_len.saturating_sub(1);
            out.push((start, end));
        } else {
            let start = start_s.parse::<u64>().ok()?;
            let end = if end_s.is_empty() {
                total_len.saturating_sub(1)
            } else {
                end_s.parse::<u64>().ok()?
            };
            if start > end {
                return None;
            }
            if start >= total_len {
                return None;
            }
            let end = end.min(total_len.saturating_sub(1));
            out.push((start, end));
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

async fn http_prepare_file_response(
    disk: DeviceHandle,
    path: String,
    req: &[u8],
) -> HttpResponsePlan {
    let info = match public_fs::node_info(Actor::Public, disk, path.as_str()).await {
        Ok(Some(v)) if v.kind == crate::r::fs::trueosfs::NodeKind::File => v,
        Ok(Some(_)) | Ok(None) => return http_plain_response("HTTP/1.1 404 Not Found\r\n", "not found\n"),
        Err(crate::disc::block::Error::PermissionDenied) => return http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n"),
        Err(_) => {
            return http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "read error\n");
        }
    };

    let total_len = info.data_len;
    let content_mime = mime_or_octet_stream(info.content_type);
    let etag = http_etag_from_len(info.data_len);
    let mut extra_headers = String::new();
    extra_headers.push_str("Accept-Ranges: bytes\r\n");
    extra_headers.push_str(format!("ETag: {}\r\n", etag).as_str());

    if let Some(value) = vhttp_srv::find_header(req, "If-None-Match")
        && http_etag_matches(value, etag.as_str())
    {
        return HttpResponsePlan {
            status: "HTTP/1.1 304 Not Modified\r\n",
            content_type: "text/plain; charset=utf-8",
            extra_headers,
            body_len: 0,
            body: HttpBodyPlan::None,
        };
    }

    let mut allow_ranges = true;
    if let Some(value) = vhttp_srv::find_header(req, "If-Range")
        && !http_etag_matches(value, etag.as_str())
    {
        allow_ranges = false;
    }

    let mut ranges: Option<Vec<(u64, u64)>> = None;
    if allow_ranges && let Some(value) = vhttp_srv::find_header(req, "Range") {
        ranges = http_parse_range_header(value, total_len);
        if ranges.is_none() {
            let mut headers = extra_headers.clone();
            headers.push_str(format!("Content-Range: bytes */{}\r\n", total_len).as_str());
            return HttpResponsePlan {
                status: "HTTP/1.1 416 Range Not Satisfiable\r\n",
                content_type: "text/plain; charset=utf-8",
                extra_headers: headers,
                body_len: 0,
                body: HttpBodyPlan::None,
            };
        }
    }

    if let Some(ranges) = ranges {
        if ranges.len() == 1 {
            let (start, end) = ranges[0];
            let len = end.saturating_sub(start).saturating_add(1);
            let mut headers = extra_headers;
            headers.push_str(
                format!("Content-Range: bytes {}-{}/{}\r\n", start, end, total_len).as_str(),
            );
            return HttpResponsePlan {
                status: "HTTP/1.1 206 Partial Content\r\n",
                content_type: content_mime,
                extra_headers: headers,
                body_len: len,
                body: HttpBodyPlan::File {
                    disk,
                    path,
                    offset: start,
                    len,
                },
            };
        }

        let mut parts: Vec<MultipartPart> = Vec::new();
        let mut total_len_out: u64 = 0;
        for (start, end) in ranges.into_iter() {
            let header = format!(
                "--{}\r\nContent-Type: {}\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
                HTTP_MULTIPART_BOUNDARY, content_mime, start, end, total_len
            );
            let len = end.saturating_sub(start).saturating_add(1);
            total_len_out = total_len_out.saturating_add(header.len() as u64);
            total_len_out = total_len_out.saturating_add(len);
            total_len_out = total_len_out.saturating_add(2); // trailing CRLF
            parts.push(MultipartPart { start, end, header });
        }
        let closing = format!("--{}--\r\n", HTTP_MULTIPART_BOUNDARY);
        total_len_out = total_len_out.saturating_add(closing.len() as u64);

        return HttpResponsePlan {
            status: "HTTP/1.1 206 Partial Content\r\n",
            content_type: HTTP_MULTIPART_CONTENT_TYPE,
            extra_headers,
            body_len: total_len_out,
            body: HttpBodyPlan::Multipart {
                disk,
                path,
                parts,
                boundary: HTTP_MULTIPART_BOUNDARY.to_string(),
            },
        };
    }

    HttpResponsePlan {
        status: "HTTP/1.1 200 OK\r\n",
        content_type: content_mime,
        extra_headers,
        body_len: total_len,
        body: HttpBodyPlan::File {
            disk,
            path,
            offset: 0,
            len: total_len,
        },
    }
}

fn http_root_tree_script() -> &'static str {
    r##"<script>(function(){
function firstTextNode(el){for(var i=0;i<el.childNodes.length;i++){var n=el.childNodes[i];if(n.nodeType===3){return n;}}return null;}
function folderDetails(li){for(var i=0;i<li.children.length;i++){if(li.children[i].tagName==="DETAILS"){return li.children[i];}}return null;}
function folderSummary(li){var d=folderDetails(li);if(!d){return null;}for(var i=0;i<d.children.length;i++){if(d.children[i].tagName==="SUMMARY"){return d.children[i];}}return null;}
function rawLabel(li){if(li.hasAttribute("data-label")){return li.getAttribute("data-label");}var s=folderSummary(li);var n=firstTextNode(s||li);return n?n.textContent||"":"";}
function cleanLabel(li){return rawLabel(li).trim();}
function childList(li){for(var i=0;i<li.children.length;i++){if(li.children[i].tagName==="UL"){return li.children[i];}if(li.children[i].tagName==="DETAILS"){for(var j=0;j<li.children[i].children.length;j++){if(li.children[i].children[j].tagName==="UL"){return li.children[i].children[j];}}}}return null;}
// TRUEOSFS directories are emitted with a trailing slash even when empty.
// Empty directories have no child `<ul>`, so do not infer their type solely
// from the rendered tree shape.
function isFolder(li){return cleanLabel(li).endsWith("/")||!!childList(li);}
function trimmedPathPart(text){if(text==="/"){return "";}if(text.endsWith("/")){return text.slice(0,-1);}return text;}
function pathFor(li){if(li.hasAttribute("data-path")){return li.getAttribute("data-path");}var parts=[];var cur=li;while(cur){var label=trimmedPathPart(cleanLabel(cur));if(label){parts.push(label);}var parent=cur.parentElement;cur=parent&&parent.closest("li");}parts.reverse();return parts.join("/");}
function encodePath(path){if(!path){return "";}return path.split("/").filter(Boolean).map(function(seg){return encodeURIComponent(seg);}).join("/");}
function dlHref(root,path){var enc=encodePath(path);return enc?"/dl/"+root+"/"+enc:"#";}
function rmHref(root,path){var enc=encodePath(path);return enc?"/rm/"+root+"/"+enc:"#";}
function upHref(root,dir,name){var base="/up/"+root;var enc=encodePath(dir);if(enc){base+="/"+enc;}return base+"?name="+encodeURIComponent(name);}
function resumeHref(id,offset,total,sha256){return "/up-resume?id="+encodeURIComponent(id)+"&offset="+encodeURIComponent(offset)+"&total="+encodeURIComponent(total)+"&sha256="+encodeURIComponent(sha256);}
function forgetHref(id){return "/up-forget?id="+encodeURIComponent(id);}
function mkdirHref(root,dir,name){var base="/mkdir/"+root;var enc=encodePath(dir);if(enc){base+="/"+enc;}return base+"?name="+encodeURIComponent(name);}
function setStatus(target,msg){if(target){target.textContent=msg;}}
var SHA256_K=new Int32Array([0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2]);
function createSha256(){var h=new Int32Array([0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19]);var buf=new Uint8Array(64);var bufLen=0;var total=0;var w=new Int32Array(64);function compress(b,off){for(var i=0;i<16;i++){var j=off+i*4;w[i]=(b[j]<<24)|(b[j+1]<<16)|(b[j+2]<<8)|b[j+3];}for(var i=16;i<64;i++){var x=w[i-15],y=w[i-2];var s0=((x>>>7)|(x<<25))^((x>>>18)|(x<<14))^(x>>>3);var s1=((y>>>17)|(y<<15))^((y>>>19)|(y<<13))^(y>>>10);w[i]=(w[i-16]+s0+w[i-7]+s1)|0;}var a=h[0],bb=h[1],c=h[2],d=h[3],e=h[4],f=h[5],g=h[6],hh=h[7];for(var i=0;i<64;i++){var S1=((e>>>6)|(e<<26))^((e>>>11)|(e<<21))^((e>>>25)|(e<<7));var ch=(e&f)^((~e)&g);var t1=(hh+S1+ch+SHA256_K[i]+w[i])|0;var S0=((a>>>2)|(a<<30))^((a>>>13)|(a<<19))^((a>>>22)|(a<<10));var maj=(a&bb)^(a&c)^(bb&c);var t2=(S0+maj)|0;hh=g;g=f;f=e;e=(d+t1)|0;d=c;c=bb;bb=a;a=(t1+t2)|0;}h[0]=(h[0]+a)|0;h[1]=(h[1]+bb)|0;h[2]=(h[2]+c)|0;h[3]=(h[3]+d)|0;h[4]=(h[4]+e)|0;h[5]=(h[5]+f)|0;h[6]=(h[6]+g)|0;h[7]=(h[7]+hh)|0;}return{update:function(u8){total+=u8.length;var off=0;if(bufLen>0){var need=64-bufLen;var take=Math.min(need,u8.length);buf.set(u8.subarray(0,take),bufLen);bufLen+=take;off+=take;if(bufLen===64){compress(buf,0);bufLen=0;}}while(off+64<=u8.length){compress(u8,off);off+=64;}if(off<u8.length){buf.set(u8.subarray(off),0);bufLen=u8.length-off;}},hex:function(){buf[bufLen++]=0x80;if(bufLen>56){while(bufLen<64){buf[bufLen++]=0;}compress(buf,0);bufLen=0;}while(bufLen<56){buf[bufLen++]=0;}var hi=Math.floor(total/0x20000000);var lo=((total%0x20000000)*8)>>>0;buf[56]=(hi>>>24)&255;buf[57]=(hi>>>16)&255;buf[58]=(hi>>>8)&255;buf[59]=hi&255;buf[60]=(lo>>>24)&255;buf[61]=(lo>>>16)&255;buf[62]=(lo>>>8)&255;buf[63]=lo&255;compress(buf,0);var out="";for(var i=0;i<8;i++){var v=(h[i]>>>0).toString(16);while(v.length<8){v="0"+v;}out+=v;}return out;}};}
function readBlobBuffer(blob){return new Promise(function(resolve,reject){var r=new FileReader();r.onload=function(){resolve(r.result);};r.onerror=function(){reject(new Error("local file read failed"));};r.readAsArrayBuffer(blob);});}
function sha256Prefix(file,len,onProgress){var hasher=createSha256();var chunk=4*1024*1024;var off=0;function step(){if(off>=len){return Promise.resolve(hasher.hex());}var end=Math.min(off+chunk,len);return readBlobBuffer(file.slice(off,end)).then(function(ab){hasher.update(new Uint8Array(ab));off=end;if(onProgress){onProgress(off,len);}return step();});}return step();}
var UPLOAD_SOFTCAP=16*1024*1024*1024;
var UPLOAD_SEGMENT=256*1024*1024;
function uploadFile(root,dir,file,status){if(!file){return;}if(file.size>UPLOAD_SOFTCAP){setStatus(status,"upload rejected: exceeds 16 GiB softcap");return;}var started=Date.now();var xhr=new XMLHttpRequest();xhr.open("POST",upHref(root,dir,file.name));xhr.setRequestHeader("Content-Type","application/octet-stream");xhr.upload.onprogress=function(ev){if(!ev.lengthComputable){setStatus(status,"uploading "+file.name+" ...");return;}var elapsed=Math.max((Date.now()-started)/1000,0.001);var rate=ev.loaded/elapsed;setStatus(status,"uploading "+file.name+" "+ev.loaded+"/"+ev.total+" bytes @ "+Math.round(rate/1024)+" KiB/s");};xhr.onload=function(){if(xhr.status>=200&&xhr.status<300){setStatus(status,"uploaded "+file.name);window.setTimeout(function(){window.location.reload();},250);}else{setStatus(status,"upload failed: HTTP "+xhr.status+" "+(xhr.responseText||""));if(file.size>UPLOAD_SEGMENT){window.setTimeout(function(){window.location.reload();},1200);}}};xhr.onerror=function(){if(file.size>UPLOAD_SEGMENT){setStatus(status,"upload interrupted; reloading partial uploads ...");window.setTimeout(function(){window.location.reload();},900);}else{setStatus(status,"upload failed");}};xhr.send(file);}
function resumePartialUpload(li,file,status){if(!file){return;}var id=li.getAttribute("data-upload-id")||"";var expectedName=li.getAttribute("data-name")||"";var committed=Number(li.getAttribute("data-committed")||"0");var total=Number(li.getAttribute("data-total")||"0");var expectedSha=(li.getAttribute("data-sha256")||"").toLowerCase();if(file.size!==total){setStatus(status,"wrong file size: selected "+file.size+" bytes, expected "+total+" bytes ("+expectedName+")");return;}setStatus(status,"hashing first "+Math.round(committed/1048576)+" MiB of "+file.name+" ...");sha256Prefix(file,committed,function(done,all){setStatus(status,"verifying SHA-256 "+Math.round(done/1048576)+"/"+Math.round(all/1048576)+" MiB ...");}).then(function(actualSha){if(actualSha!==expectedSha){setStatus(status,"SHA-256 mismatch: selected file does not match committed segments");return;}var tail=file.slice(committed,total);var started=Date.now();var xhr=new XMLHttpRequest();xhr.open("POST",resumeHref(id,committed,total,actualSha));xhr.setRequestHeader("Content-Type","application/octet-stream");xhr.upload.onprogress=function(ev){if(!ev.lengthComputable){setStatus(status,"resuming "+expectedName+" ...");return;}var elapsed=Math.max((Date.now()-started)/1000,0.001);var rate=ev.loaded/elapsed;setStatus(status,"resuming "+(committed+ev.loaded)+"/"+total+" bytes @ "+Math.round(rate/1024)+" KiB/s");};xhr.onload=function(){if(xhr.status>=200&&xhr.status<300){setStatus(status,"resumed and completed "+expectedName);window.setTimeout(function(){window.location.reload();},250);}else{setStatus(status,"resume failed: HTTP "+xhr.status+" "+(xhr.responseText||""));window.setTimeout(function(){window.location.reload();},1200);}};xhr.onerror=function(){setStatus(status,"resume interrupted; reloading partial uploads ...");window.setTimeout(function(){window.location.reload();},900);};xhr.send(tail);}).catch(function(err){setStatus(status,"hash check error: "+err.message);});}
function forgetPartialUpload(li,status){var id=li.getAttribute("data-upload-id")||"";var path=li.getAttribute("data-path")||id;if(!window.confirm("Forget partial upload "+path+" and delete its incomplete segments?")){return;}setStatus(status,"forgetting "+path+" ...");fetch(forgetHref(id),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}setStatus(status,"forgot "+path);window.setTimeout(function(){window.location.reload();},250);}).catch(function(err){setStatus(status,"forget failed: "+err.message);});}
function wirePartialUploads(){var items=document.querySelectorAll("li.partial-upload[data-upload-id]");for(var i=0;i<items.length;i++){(function(li){if(li.getAttribute("data-wired")==="1"){return;}li.setAttribute("data-wired","1");var resumeBtn=li.querySelector('[data-action="resume"]');var forgetBtn=li.querySelector('[data-action="forget"]');var status=li.querySelector("small");var picker=document.createElement("input");picker.type="file";picker.hidden=true;li.appendChild(picker);if(resumeBtn){resumeBtn.addEventListener("click",function(ev){ev.preventDefault();picker.click();});}picker.addEventListener("change",function(){if(picker.files&&picker.files[0]){resumePartialUpload(li,picker.files[0],status);}picker.value="";});if(forgetBtn){forgetBtn.addEventListener("click",function(ev){ev.preventDefault();forgetPartialUpload(li,status);});}})(items[i]);}}
function deleteFile(root,path,label,status){if(!window.confirm("Delete "+label+"?")){return;}setStatus(status,"deleting "+label+" ...");fetch(rmHref(root,path),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}setStatus(status,"deleted "+label);window.setTimeout(function(){window.location.reload();},250);}).catch(function(err){setStatus(status,"delete failed: "+err.message);});}
function wireFile(root,li,path,label){if(label==="..."){return;}var ready=li.querySelector('button[data-action="delete"]');if(ready){ready.addEventListener("click",function(){deleteFile(root,path,label,li.querySelector("small"));});return;}var text=firstTextNode(li);if(text){text.textContent="";}var del=document.createElement("button");del.type="button";del.textContent="x";var a=document.createElement("a");a.href=dlHref(root,path);a.textContent=label;a.setAttribute("download","");var status=document.createElement("small");li.insertBefore(del,li.firstChild);li.insertBefore(document.createTextNode(" "),del.nextSibling);li.insertBefore(a,del.nextSibling.nextSibling);li.appendChild(document.createTextNode(" "));li.appendChild(status);del.addEventListener("click",function(){deleteFile(root,path,label,status);});}
function controls(summary,remove){var host=summary.querySelector(".fs-controls");if(host){return host;}host=document.createElement("span");host.className="fs-controls";host.innerHTML=(remove?' <button type="button" data-action="delete">x</button>':'')+' <button type="button" data-action="upload">upload</button> <button type="button" data-action="mkdir">+</button> <small></small>';summary.appendChild(host);return host;}
function wireRoot(root,tree){var details=tree.parentElement;if(!details||details.getAttribute("data-trueosfs-root")==="1"){return;}details.setAttribute("data-trueosfs-root","1");var summary=details.querySelector("summary");if(!summary){return;}var host=controls(summary,false);var uploadBtn=host.querySelector('[data-action="upload"]');var createBtn=host.querySelector('[data-action="mkdir"]');var picker=document.createElement("input");picker.type="file";picker.hidden=true;var status=host.querySelector("small");details.appendChild(picker);uploadBtn.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();picker.click();});picker.addEventListener("change",function(){if(picker.files&&picker.files[0]){uploadFile(root,"",picker.files[0],status);}picker.value="";});createBtn.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();var name=window.prompt("Folder name");if(!name){return;}setStatus(status,"creating "+name+" ...");fetch(mkdirHref(root,"",name),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}setStatus(status,"created "+name);window.setTimeout(function(){window.location.reload();},250);}).catch(function(err){setStatus(status,"create failed: "+err.message);});});}
function ensureFolderDetails(li){var d=folderDetails(li);if(d){return d;}var ul=null;for(var i=0;i<li.children.length;i++){if(li.children[i].tagName==="UL"){ul=li.children[i];break;}}if(!ul){return null;}var label=trimmedPathPart(cleanLabel(li));var text=firstTextNode(li);if(text){text.textContent="";}d=document.createElement("details");d.open=false;var summary=document.createElement("summary");summary.appendChild(document.createTextNode(label));d.appendChild(summary);li.insertBefore(d,ul);d.appendChild(ul);return d;}
function wireFolder(root,li,path){if(li.getAttribute("data-trueosfs-folder")==="1"){return;}li.setAttribute("data-trueosfs-folder","1");var details=ensureFolderDetails(li);var summary=folderSummary(li)||li;summary.style.fontWeight="bold";var host=controls(summary,true);var del=host.querySelector('[data-action="delete"]');var uploadBtn=host.querySelector('[data-action="upload"]');var createBtn=host.querySelector('[data-action="mkdir"]');var picker=document.createElement("input");picker.type="file";picker.hidden=true;var status=host.querySelector("small");li.appendChild(picker);del.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();deleteFile(root,path,cleanLabel(li),status);});uploadBtn.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();picker.click();});picker.addEventListener("change",function(){if(picker.files&&picker.files[0]){uploadFile(root,path,picker.files[0],status);}picker.value="";});createBtn.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();var name=window.prompt("Folder name");if(!name){return;}setStatus(status,"creating "+name+" ...");fetch(mkdirHref(root,path,name),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}setStatus(status,"created "+name);window.setTimeout(function(){window.location.reload();},250);}).catch(function(err){setStatus(status,"create failed: "+err.message);});});}
function wireTree(root,tree){var nodes=tree.querySelectorAll("li");for(var i=0;i<nodes.length;i++){var li=nodes[i];var label=cleanLabel(li);if(!label){continue;}var path=pathFor(li);if(!path){var children=childList(li);if(children&&li.parentElement){var fragment=document.createDocumentFragment();while(children.firstChild){fragment.appendChild(children.firstChild);}li.parentElement.replaceChild(fragment,li);}continue;}if(isFolder(li)){wireFolder(root,li,path);}else{wireFile(root,li,path,label);}}}
function bootClock(){var status=document.getElementById("ws-time-status");var value=document.getElementById("ws-time-value");var meta=document.getElementById("ws-time-meta");if(!status||!value||!meta||!window.WebSocket){return;}var host=window.location.hostname||"localhost";var url="ws://"+host+":56765/time";var sock=null;var retry=0;function set(text){status.textContent=text;}function later(){if(retry){return;}retry=window.setTimeout(function(){retry=0;open();},3000);}function open(){set("connecting to "+url);try{sock=new WebSocket(url);}catch(_err){set("websocket unavailable");later();return;}sock.onopen=function(){set("live");};sock.onmessage=function(ev){try{var msg=JSON.parse(ev.data);if(msg&&msg.unix){value.textContent=new Date(msg.unix*1000).toLocaleString();meta.textContent=(msg.utc||"")+" | source: "+(msg.source||"unknown")+" | unix: "+msg.unix;}}catch(_err){set("bad payload");}};sock.onclose=function(){set("disconnected, retrying");later();};sock.onerror=function(){set("socket error");};}open();window.addEventListener("beforeunload",function(){if(sock){sock.close();}});}
function findAttr(node,attr){var cur=node;while(cur){if(cur.getAttribute&&cur.getAttribute(attr)!==null&&cur.getAttribute(attr)!==undefined){return cur;}cur=cur.parentElement||cur.parentNode||null;}return null;}
function createVirtualList(container,opts){var rowH=opts.rowHeight||28;var overscan=opts.overscan||4;var items=[];var pool=[];container.style.position="relative";container.style.overflowY="auto";var spacer=document.createElement("div");spacer.style.position="relative";container.appendChild(spacer);container.addEventListener("click",function(ev){var btn=findAttr(ev.target,"data-action");var row=findAttr(ev.target,"data-idx");if(!row){return;}var idx=Number(row.getAttribute("data-idx"));var action=btn?btn.getAttribute("data-action"):"row";if(opts.onAction){opts.onAction(action,items[idx],idx,ev);}});function render(){var viewH=container.clientHeight||600;var scrollTop=container.scrollTop||0;var start=Math.max(0,Math.floor(scrollTop/rowH)-overscan);var needed=Math.ceil(viewH/rowH)+overscan*2;var end=Math.min(items.length,start+needed);spacer.style.height=(items.length*rowH)+"px";while(pool.length<end-start){var el=opts.createRow();el.style.position="absolute";el.style.left="0";el.style.right="0";el.style.height=rowH+"px";spacer.appendChild(el);pool.push(el);}for(var i=0;i<pool.length;i++){var idx=start+i;var el=pool[i];if(idx<end){el.style.display="";el.style.top=(idx*rowH)+"px";el.setAttribute("data-idx",String(idx));opts.updateRow(el,items[idx],idx);}else{el.style.display="none";}}}container.addEventListener("scroll",render);return{setItems:function(next){items=next||[];render();},refresh:render};}
function bootFsVirtualList(){var host=document.getElementById("fs-vlist");var dataEl=document.getElementById("fs-data");if(!host||!dataEl){return;}var roots=[];try{roots=JSON.parse(dataEl.textContent||"[]");}catch(_err){host.textContent="(tree data invalid)";return;}if(!roots.length){return;}var expanded=new Set();var picker=document.createElement("input");picker.type="file";picker.hidden=true;document.body.appendChild(picker);var pendingUpload=null;picker.addEventListener("change",function(){if(pendingUpload&&picker.files&&picker.files[0]){uploadFile(pendingUpload.root,pendingUpload.dir,picker.files[0],pendingUpload.status);}pendingUpload=null;picker.value="";});var statusEl=document.createElement("div");statusEl.style.marginTop="4px";var statusText=document.createElement("small");statusEl.appendChild(statusText);if(host.parentNode){host.parentNode.insertBefore(statusEl,host.nextSibling);}function flatten(){var out=[];function walk(node,depth,rootRaw){var key=rootRaw+":"+node.p;out.push({root:rootRaw,path:node.p||"",name:node.n||"",isDir:!!node.d,isRoot:false,truncated:!!node.t,depth:depth,key:key,hasChildren:Array.isArray(node.c)&&node.c.length>0});if(node.d&&expanded.has(key)&&Array.isArray(node.c)){for(var i=0;i<node.c.length;i++){walk(node.c[i],depth+1,rootRaw);}}}for(var r=0;r<roots.length;r++){var root=roots[r];var rKey="root:"+root.root;out.push({root:root.root,path:"",name:root.label||String(root.root),isDir:true,isRoot:true,truncated:false,depth:0,key:rKey,hasChildren:Array.isArray(root.c)&&root.c.length>0});if(expanded.has(rKey)&&Array.isArray(root.c)){for(var j=0;j<root.c.length;j++){walk(root.c[j],1,root.root);}}else if(expanded.has(rKey)&&root.c===null){out.push({root:root.root,path:"",name:"(tree unavailable)",isDir:false,isRoot:false,truncated:true,depth:1,key:rKey+":unavail",hasChildren:false});}}return out;}var list=createVirtualList(host,{rowHeight:28,overscan:6,createRow:function(){var row=document.createElement("div");row.style.display="flex";row.style.alignItems="center";row.style.gap="6px";row.style.whiteSpace="nowrap";row.style.overflow="hidden";var toggle=document.createElement("button");toggle.type="button";toggle.setAttribute("data-action","toggle");toggle.style.width="22px";toggle.style.padding="0";var label=document.createElement("span");label.style.fontWeight="bold";var link=document.createElement("a");link.setAttribute("download","");var controls=document.createElement("span");controls.className="fs-controls";var del=document.createElement("button");del.type="button";del.setAttribute("data-action","delete");del.textContent="x";var up=document.createElement("button");up.type="button";up.setAttribute("data-action","upload");up.textContent="upload";var mk=document.createElement("button");mk.type="button";mk.setAttribute("data-action","mkdir");mk.textContent="+";controls.appendChild(del);controls.appendChild(document.createTextNode(" "));controls.appendChild(up);controls.appendChild(document.createTextNode(" "));controls.appendChild(mk);row.appendChild(toggle);row.appendChild(label);row.appendChild(link);row.appendChild(controls);row._p={toggle:toggle,label:label,link:link,del:del,up:up,mk:mk,controls:controls};return row;},updateRow:function(row,item){var p=row._p;row.style.paddingLeft=(item.depth*20+4)+"px";if(item.truncated){p.toggle.style.display="none";p.link.style.display="none";p.controls.style.display="none";p.label.style.display="";p.label.style.fontWeight="normal";p.label.textContent=item.name;return;}if(item.isDir){p.toggle.style.display="";p.toggle.textContent=expanded.has(item.key)?"-":"+";p.label.style.display="";p.label.style.fontWeight="bold";p.label.textContent=item.name;p.link.style.display="none";p.controls.style.display="";p.del.style.display=item.isRoot?"none":"";p.up.style.display="";p.mk.style.display="";}else{p.toggle.style.display="none";p.label.style.display="none";p.link.style.display="";p.link.href=dlHref(item.root,item.path);p.link.textContent=item.name;p.controls.style.display="";p.del.style.display="";p.up.style.display="none";p.mk.style.display="none";}},onAction:function(action,item,_idx,ev){if(!item||item.truncated){return;}if(action==="toggle"||(action==="row"&&item.isDir)){if(ev){ev.preventDefault();ev.stopPropagation();}if(expanded.has(item.key)){expanded.delete(item.key);}else{expanded.add(item.key);}list.setItems(flatten());return;}if(action==="delete"){if(ev){ev.preventDefault();ev.stopPropagation();}deleteFile(item.root,item.path,item.name,statusText);return;}if(action==="upload"){if(ev){ev.preventDefault();ev.stopPropagation();}pendingUpload={root:item.root,dir:item.path,status:statusText};picker.click();return;}if(action==="mkdir"){if(ev){ev.preventDefault();ev.stopPropagation();}var name=window.prompt("Folder name");if(!name){return;}setStatus(statusText,"creating "+name+" ...");fetch(mkdirHref(item.root,item.path,name),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}setStatus(statusText,"created "+name);window.setTimeout(function(){window.location.reload();},250);}).catch(function(err){setStatus(statusText,"create failed: "+err.message);});}}});function syncHostHeight(){var vh=window.innerHeight||600;var h=Math.max(240,Math.floor(vh*0.7));host.style.height=h+"px";host.style.maxHeight=h+"px";}syncHostHeight();host.style.minHeight="240px";window.addEventListener("resize",function(){syncHostHeight();list.refresh();});list.setItems(flatten());}
function boot(){bootFsVirtualList();wirePartialUploads();bootClock();}
if(document.readyState==="loading"){document.addEventListener("DOMContentLoaded",boot);}else{boot();}
})();</script>"##
}

fn http_clock_html() -> &'static str {
    "<section><p><strong id=\"ws-time-value\">waiting for live time...</strong></p><p id=\"ws-time-status\">starting websocket clock</p><p id=\"ws-time-meta\">guest ws endpoint: :56765/time</p></section>"
}

fn http_page_style() -> &'static str {
    "<style>h1{font-size:24px;font-weight:bold;margin:0.4em 0;}h2{font-size:18px;font-weight:bold;margin:0.4em 0;}h3{font-size:15px;font-weight:bold;margin:0.35em 0;}ul{list-style:none;padding-left:1.25rem;}summary{cursor:pointer;}</style>"
}

fn http_mount_page(partials_html: &str, roots_html: &str, has_roots: bool) -> HttpResponsePlan {
    let body = if has_roots {
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>TRUEOSFS</title>{}{}</head><body><h1>TRUEOSFS</h1>{}{}{}</body></html>",
            http_page_style(),
            http_root_tree_script(),
            http_clock_html(),
            partials_html,
            roots_html
        )
    } else {
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>TRUEOSFS</title>{}{}</head><body><h1>TRUEOSFS</h1>{}{}<p>(no TRUEOSFS mounted)</p></body></html>",
            http_page_style(),
            http_root_tree_script(),
            http_clock_html(),
            partials_html
        )
    };
    let body_bytes = body.into_bytes();
    HttpResponsePlan {
        status: "HTTP/1.1 200 OK\r\n",
        content_type: "text/html; charset=utf-8",
        extra_headers: String::new(),
        body_len: body_bytes.len() as u64,
        body: HttpBodyPlan::Bytes(body_bytes),
    }
}

#[trueos_executor::task]
pub async fn http_trueosfs_task() {
    async move {
        let mut endpoints: Vec<HttpTrueosfsEndpoint> = Vec::new();
        let mut upload_mgr = upload::UploadManager::new();
        loop {
            http_trueosfs_add_endpoints(&mut endpoints);
            if !endpoints.is_empty() {
                break;
            }
            crate::log!("http-trueosfs: waiting for a usable NIC\n");
            Timer::after(EmbassyDuration::from_millis(250)).await;
        }

        let mut endpoint_discovery_ticks = 0u32;
        loop {
            if endpoint_discovery_ticks == 0 {
                http_trueosfs_add_endpoints(&mut endpoints);
            }
            endpoint_discovery_ticks = (endpoint_discovery_ticks + 1) % 100;
            for endpoint in endpoints.iter_mut() {
                http_poll_listener(&endpoint.vnet, &mut endpoint.server);
                while let Some(ev) = endpoint.vnet.pop_event() {
                    if !endpoint.listener_ready
                        && let api::Event::Opened {
                            kind: api::SocketKind::Tcp,
                            ..
                        } = ev
                    {
                        endpoint.listener_ready = true;
                        crate::r::readiness::set(crate::r::readiness::HTTP_TRUEOSFS_LISTENING);
                        crate::log!(
                            "http-trueosfs: tcp listen opened and ready dev={}\n",
                            endpoint.dev_idx
                        );
                    }

                    match endpoint.server.on_event(ev) {
                    vhttp_srv::HttpServerEvent::None => {}
                    vhttp_srv::HttpServerEvent::Submit(cmd) => {
                        http_submit_server_command(&endpoint.vnet, &mut endpoint.server, cmd);
                    }
                    vhttp_srv::HttpServerEvent::Error(msg) => {
                        crate::log!("http-trueosfs: error {}\n", msg);
                    }
                    vhttp_srv::HttpServerEvent::ServerBusy { handle } => {
                        http_submit_busy_response(&endpoint.vnet, &mut endpoint.server, handle);
                    }
                    vhttp_srv::HttpServerEvent::StreamData { handle, .. } => {
                        endpoint.server.abort_stream(handle);
                        http_submit_busy_response(&endpoint.vnet, &mut endpoint.server, handle);
                    }
                    vhttp_srv::HttpServerEvent::StreamAborted { .. } => {}
                    vhttp_srv::HttpServerEvent::StreamStart {
                        handle,
                        head,
                        content_length,
                        initial_body,
                    } => {
                        let method = head.method().to_string();
                        let target = head.target().to_string();
                        let keep_alive = head.keep_alive();
                        let path_only = vhttp_srv::path_only(target.as_str());
                        let roots = crate::r::fs::trueosfs::list_roots();

                        let outcome: Option<(HttpResponsePlan, bool)> =
                            if method == "POST" && path_only.starts_with("/up/") {
                                'stream_up: {
                                    let Some((root_raw, dir)) =
                                        http_parse_root_and_dir(target.as_str(), "/up/")
                                    else {
                                        endpoint.server.abort_stream(handle);
                                        break 'stream_up Some((
                                            http_plain_response(
                                                "HTTP/1.1 400 Bad Request\r\n",
                                                "bad upload path\n",
                                            ),
                                            false,
                                        ));
                                    };
                                    let Some(name) = vhttp_srv::query_param(target.as_str(), "name")
                                        .and_then(|v| http_normalize_name(v, 120))
                                    else {
                                        endpoint.server.abort_stream(handle);
                                        break 'stream_up Some((
                                            http_plain_response(
                                                "HTTP/1.1 400 Bad Request\r\n",
                                                "missing file name\n",
                                            ),
                                            false,
                                        ));
                                    };
                                    let explicit_blob = match http_parse_explicit_blob_override(
                                        target.as_str(),
                                        name.as_str(),
                                        content_length,
                                    ) {
                                        Ok(flag) => flag,
                                        Err(resp) => {
                                            endpoint.server.abort_stream(handle);
                                            break 'stream_up Some((resp, false));
                                        }
                                    };
                                    let Some(root) = roots.iter().find(|r| r.disk_id.raw() == root_raw) else {
                                        endpoint.server.abort_stream(handle);
                                        break 'stream_up Some((
                                            http_plain_response(
                                                "HTTP/1.1 404 Not Found\r\n",
                                                "unknown root\n",
                                            ),
                                            false,
                                        ));
                                    };
                                    let Some(disk) = crate::disc::block::device_handle(root.disk_id) else {
                                        endpoint.server.abort_stream(handle);
                                        break 'stream_up Some((
                                            http_plain_response(
                                                "HTTP/1.1 503 Service Unavailable\r\n",
                                                "root unavailable\n",
                                            ),
                                            false,
                                        ));
                                    };
                                    if !dir.is_empty() {
                                        match public_fs::create_dir_all(Actor::Public, disk, dir.as_str()).await {
                                            Ok(true) => {}
                                            Ok(false) => {
                                                endpoint.server.abort_stream(handle);
                                                break 'stream_up Some((
                                                    http_plain_response(
                                                        "HTTP/1.1 507 Insufficient Storage\r\n",
                                                        "mkdir failed\n",
                                                    ),
                                                    false,
                                                ));
                                            }
                                            Err(crate::disc::block::Error::PermissionDenied) => {
                                                endpoint.server.abort_stream(handle);
                                                break 'stream_up Some((
                                                    http_plain_response(
                                                        "HTTP/1.1 403 Forbidden\r\n",
                                                        "access denied\n",
                                                    ),
                                                    false,
                                                ));
                                            }
                                            Err(_) => {
                                                endpoint.server.abort_stream(handle);
                                                break 'stream_up Some((
                                                    http_plain_response(
                                                        "HTTP/1.1 500 Internal Server Error\r\n",
                                                        "mkdir error\n",
                                                    ),
                                                    false,
                                                ));
                                            }
                                        }
                                    }
                                    let full_path = http_join_rel_path(dir.as_str(), name.as_str());
                                    if let Err(crate::disc::block::Error::PermissionDenied) =
                                        public_fs::node_info(Actor::Public, disk, full_path.as_str()).await
                                    {
                                        endpoint.server.abort_stream(handle);
                                        break 'stream_up Some((
                                            http_plain_response(
                                                "HTTP/1.1 403 Forbidden\r\n",
                                                "access denied\n",
                                            ),
                                            false,
                                        ));
                                    }
                                    let root_label = format!("{}", root.disk_id);
                                    let (upload_id, stale_parts) = match upload_mgr.start_new_upload(
                                        root_raw,
                                        root_label,
                                        full_path,
                                        name,
                                        content_length,
                                        explicit_blob,
                                        http_current_timestamp_label(),
                                    ) {
                                        Ok(v) => v,
                                        Err(_) => {
                                            endpoint.server.abort_stream(handle);
                                            break 'stream_up Some((
                                                http_plain_response(
                                                    "HTTP/1.1 503 Service Unavailable\r\n",
                                                    "cant upload currently\n",
                                                ),
                                                false,
                                            ));
                                        }
                                    };
                                    http_remove_stale_parts(&roots, &stale_parts).await;
                                    http_receive_and_commit_segmented_upload(
                                        endpoint,
                                        handle,
                                        keep_alive,
                                        disk,
                                        upload_id,
                                        content_length,
                                        initial_body,
                                        &mut upload_mgr,
                                    )
                                    .await
                                }
                            } else if method == "POST" && path_only == "/up-resume" {
                                match http_validate_resume_request(
                                    target.as_str(),
                                    content_length,
                                    &roots,
                                    &mut upload_mgr,
                                )
                                .await
                                {
                                    Ok((disk, plan)) => {
                                        http_receive_and_commit_segmented_upload(
                                            endpoint,
                                            handle,
                                            keep_alive,
                                            disk,
                                            plan.id,
                                            plan.remaining_bytes,
                                            initial_body,
                                            &mut upload_mgr,
                                        )
                                        .await
                                    }
                                    Err(resp) => {
                                        endpoint.server.abort_stream(handle);
                                        Some((resp, false))
                                    }
                                }
                            } else {
                                endpoint.server.abort_stream(handle);
                                Some((
                                    http_plain_response(
                                        "HTTP/1.1 413 Payload Too Large\r\n",
                                        "request too large\n",
                                    ),
                                    false,
                                ))
                            };

                        if let Some((response, keep_conn)) = outcome {
                            http_send_response_plan(endpoint, handle, keep_conn, response).await;
                        }
                    }
                    vhttp_srv::HttpServerEvent::RequestTooLarge { handle } => {
                        let body = b"request too large\n";
                        let mut cmds = Vec::new();
                        let pending = vhttp_srv::queue_response_head(
                            &mut cmds,
                            handle,
                            "HTTP/1.1 413 Payload Too Large\r\n",
                            "text/plain; charset=utf-8",
                            "",
                            body.len() as u64,
                            false,
                        );
                        endpoint.server.mark_response(handle, pending, false);
                        vhttp_srv::queue_send_bytes(&mut cmds, handle, body);
                        http_submit_commands(&endpoint.vnet, cmds);
                    }
                    vhttp_srv::HttpServerEvent::BadRequest { handle } => {
                        crate::log!("http-trueosfs: 400 bad request line/header parse\n");
                        let body = b"bad request\n";
                        let mut cmds = Vec::new();
                        let pending = vhttp_srv::queue_response_head(
                            &mut cmds,
                            handle,
                            "HTTP/1.1 400 Bad Request\r\n",
                            "text/plain; charset=utf-8",
                            "",
                            body.len() as u64,
                            false,
                        );
                        endpoint.server.mark_response(handle, pending, false);
                        vhttp_srv::queue_send_bytes(&mut cmds, handle, body);
                        http_submit_commands(&endpoint.vnet, cmds);
                    }
                    vhttp_srv::HttpServerEvent::RequestReady { handle, request } => {
                        let method = request.method().to_string();
                        let target = request.target().to_string();
                        let req = request.raw_bytes();
                        let body_bytes = request.body_bytes();
                        let keep_alive = request.keep_alive();

                        let path_only = vhttp_srv::path_only(target.as_str());
                        // Diagnostics must not depend on filesystem mounts or
                        // even acquire the root registry while replay is busy.
                        let roots = if matches!(path_only, "/usb/heal" | "/usb/heal/describe" | "/usb/heal/observe" | "/wifi/observe") {
                            Vec::new()
                        } else {
                            crate::r::fs::trueosfs::list_roots()
                        };
                        let response: HttpResponsePlan = if let Some(body) = http_wifi_observe_body(method.as_str(), path_only) {
                            http_owned_plain_response("HTTP/1.1 200 OK\r\n", body)
                        } else if method == "GET" && path_only == "/usb/heal/describe" {
                            http_json_response("HTTP/1.1 200 OK\r\n", crate::usb3::heal_protocol::api_description_json())
                        } else if method == "GET" && path_only == "/usb/heal/observe" {
                            http_json_response("HTTP/1.1 200 OK\r\n", crate::usb3::heal_protocol::latest_report_json())
                        } else if method == "POST" && path_only == "/usb/heal" {
                            http_heal_request(body_bytes).await
                        } else if method == "GET"
                            && path_only.starts_with("/dl/")
                        {
                            // Download endpoint: /dl/<root_raw>/<path>
                            // (where <root_raw> is the DiscId raw value as decimal)
                            'resp: {
                                let rest = path_only.strip_prefix("/dl/").unwrap_or("");

                                let (root_raw_s, enc_path) = match rest.split_once('/') {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "missing root/path\n",
                                        );
                                    }
                                };

                                let root_raw = match root_raw_s.parse::<u32>() {
                                    Ok(v) => v,
                                    Err(_) => {
                                        break 'resp http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad root\n");
                                    }
                                };

                                let root = match roots.iter().find(|r| r.disk_id.raw() == root_raw) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response("HTTP/1.1 404 Not Found\r\n", "unknown root\n");
                                    }
                                };

                                let disk = match crate::disc::block::device_handle(root.disk_id) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 503 Service Unavailable\r\n",
                                            "root unavailable\n",
                                        );
                                    }
                                };

                                let path = match http_normalize_rel_path_decoded(enc_path, 240) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad path\n");
                                    }
                                };

                                if path.is_empty() {
                                    break 'resp http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad path\n");
                                }

                                http_prepare_file_response(disk, path, &req).await
                            }
                        } else if method == "GET" && target.starts_with("/dl") {
                            // Back-compat download endpoint: /dl?path=<urlencoded path> (uses primary root)
                            let disk = crate::r::fs::trueosfs::primary_root_handle();
                            match disk {
                                None => {
                                    http_plain_response("HTTP/1.1 503 Service Unavailable\r\n", "no TRUEOSFS mounted\n")
                                }
                                Some(disk) => match vhttp_srv::query_param(target.as_str(), "path") {
                                    None => http_plain_response("HTTP/1.1 400 Bad Request\r\n", "missing path\n"),
                                    Some(enc_path) => match http_normalize_rel_path_decoded(enc_path, 240) {
                                        None => http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad path\n"),
                                        Some(path) => {
                                            if path.is_empty() {
                                                http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad path\n")
                                            } else {
                                                http_prepare_file_response(disk, path, &req).await
                                            }
                                        }
                                    },
                                },
                            }
                        } else if method == "POST" && path_only == "/up-resume" {
                            match http_validate_resume_request(
                                target.as_str(),
                                body_bytes.len() as u64,
                                &roots,
                                &mut upload_mgr,
                            )
                            .await
                            {
                                Ok((disk, plan)) => {
                                    http_assemble_segmented_file(
                                        disk,
                                        plan.id,
                                        body_bytes,
                                        &mut upload_mgr,
                                    )
                                    .await
                                }
                                Err(resp) => resp,
                            }
                        } else if method == "POST" && path_only == "/up-forget" {
                            'resp: {
                                if !body_bytes.is_empty() {
                                    break 'resp http_plain_response(
                                        "HTTP/1.1 400 Bad Request\r\n",
                                        "forget request must not include a body\n",
                                    );
                                }
                                let Some(id) = vhttp_srv::query_param(target.as_str(), "id")
                                    .and_then(|v| v.parse::<u64>().ok())
                                else {
                                    break 'resp http_plain_response(
                                        "HTTP/1.1 400 Bad Request\r\n",
                                        "missing upload id\n",
                                    );
                                };
                                match upload_mgr.forget_upload(id) {
                                    Ok((root_raw, part_paths)) => {
                                        if let Some(root) =
                                            roots.iter().find(|r| r.disk_id.raw() == root_raw)
                                            && let Some(disk) =
                                                crate::disc::block::device_handle(root.disk_id)
                                        {
                                            http_remove_parts_on_disk(disk, &part_paths).await;
                                        }
                                        http_plain_response("HTTP/1.1 200 OK\r\n", "partial upload forgotten\n")
                                    }
                                    Err(upload::ForgetError::NotFound) => http_plain_response(
                                        "HTTP/1.1 404 Not Found\r\n",
                                        "unknown partial upload\n",
                                    ),
                                    Err(upload::ForgetError::Active) => http_plain_response(
                                        "HTTP/1.1 409 Conflict\r\n",
                                        "upload currently active\n",
                                    ),
                                }
                            }
                        } else if method == "POST" && path_only.starts_with("/up/") {
                            'resp: {
                                let (root_raw, dir) = match http_parse_root_and_dir(target.as_str(), "/up/") {
                                    Some(v) => v,
                                    None => {
                                        http_log_target_preview("400 bad upload path", target.as_str());
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "bad upload path\n",
                                        );
                                    }
                                };
                                let name = match vhttp_srv::query_param(target.as_str(), "name")
                                    .and_then(|v| http_normalize_name(v, 120))
                                {
                                    Some(v) => v,
                                    None => {
                                        http_log_target_preview("400 missing file name", target.as_str());
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "missing file name\n",
                                        );
                                    }
                                };
                                let root = match roots.iter().find(|r| r.disk_id.raw() == root_raw) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response("HTTP/1.1 404 Not Found\r\n", "unknown root\n");
                                    }
                                };
                                let disk = match crate::disc::block::device_handle(root.disk_id) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 503 Service Unavailable\r\n",
                                            "root unavailable\n",
                                        );
                                    }
                                };
                                let full_path = http_join_rel_path(dir.as_str(), name.as_str());
                                let content_type =
                                    match http_upload_content_type(target.as_str(), name.as_str(), body_bytes) {
                                        Ok(value) => value,
                                        Err(response) => break 'resp response,
                                    };
                                match public_fs::write(Actor::Public,
                                    disk,
                                    full_path.as_str(),
                                    body_bytes,
                                    content_type, false)
                                .await
                                {
                                    Ok(true) => {
                                        let superseded =
                                            upload_mgr.take_superseded_parts(root_raw, full_path.as_str());
                                        if !superseded.is_empty() {
                                            http_remove_parts_on_disk(disk, &superseded).await;
                                        }
                                        http_post_commit_bookkeeping(disk, full_path.as_str(), content_type).await;
                                        http_plain_response("HTTP/1.1 200 OK\r\n", "upload ok\n")
                                    }
                                    Ok(false) => {
                                        http_plain_response("HTTP/1.1 507 Insufficient Storage\r\n", "upload failed\n")
                                    }
                                    Err(crate::disc::block::Error::PermissionDenied) => {
                                        break 'resp http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n");
                                    }
                                    Err(_) => {
                                        http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "upload error\n")
                                    }
                                }
                            }
                        } else if method == "POST" && vhttp_srv::path_only(target.as_str()).starts_with("/mkdir/") {
                            'resp: {
                                let (root_raw, dir) = match http_parse_root_and_dir(target.as_str(), "/mkdir/") {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "bad mkdir path\n",
                                        );
                                    }
                                };
                                let name = match vhttp_srv::query_param(target.as_str(), "name")
                                    .and_then(|v| http_normalize_name(v, 120))
                                {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "missing folder name\n",
                                        );
                                    }
                                };
                                let root = match roots.iter().find(|r| r.disk_id.raw() == root_raw) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response("HTTP/1.1 404 Not Found\r\n", "unknown root\n");
                                    }
                                };
                                let disk = match crate::disc::block::device_handle(root.disk_id) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 503 Service Unavailable\r\n",
                                            "root unavailable\n",
                                        );
                                    }
                                };
                                let folder = http_join_rel_path(dir.as_str(), name.as_str());
                                match public_fs::create_dir_all(Actor::Public, disk, folder.as_str()).await {
                                    Ok(true) => http_plain_response("HTTP/1.1 200 OK\r\n", "mkdir ok\n"),
                                    Ok(false) => {
                                        http_plain_response("HTTP/1.1 507 Insufficient Storage\r\n", "mkdir failed\n")
                                    }
                                    Err(crate::disc::block::Error::PermissionDenied) => {
                                        break 'resp http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n");
                                    }
                                    Err(_) => {
                                        http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "mkdir error\n")
                                    }
                                }
                            }
                        } else if method == "POST" && vhttp_srv::path_only(target.as_str()).starts_with("/mv/") {
                            'resp: {
                                let path_only = vhttp_srv::path_only(target.as_str());
                                let rest = path_only.strip_prefix("/mv/").unwrap_or("");
                                let (root_raw_s, enc_src) = match rest.split_once('/') {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "missing root/src\n",
                                        );
                                    }
                                };
                                let root_raw = match root_raw_s.parse::<u32>() {
                                    Ok(v) => v,
                                    Err(_) => {
                                        break 'resp http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad root\n");
                                    }
                                };
                                let src = match http_normalize_rel_path_decoded(enc_src, 240) {
                                    Some(v) if !v.is_empty() => v,
                                    _ => break 'resp http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad src\n"),
                                };
                                let dst = match vhttp_srv::query_param(target.as_str(), "to")
                                    .and_then(|v| http_normalize_rel_path_decoded(v, 240))
                                {
                                    Some(v) if !v.is_empty() => v,
                                    _ => break 'resp http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad dst\n"),
                                };
                                let root = match roots.iter().find(|r| r.disk_id.raw() == root_raw) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response("HTTP/1.1 404 Not Found\r\n", "unknown root\n");
                                    }
                                };
                                let disk = match crate::disc::block::device_handle(root.disk_id) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 503 Service Unavailable\r\n",
                                            "root unavailable\n",
                                        );
                                    }
                                };

                                let kind = match public_fs::node_info(Actor::Public, disk, src.as_str()).await {
                                    Ok(Some(info)) => info.kind,
                                    Ok(None) => break 'resp http_plain_response("HTTP/1.1 404 Not Found\r\n", "source not found\n"),
                                    Err(crate::disc::block::Error::PermissionDenied) => {
                                        break 'resp http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n");
                                    }
                                    Err(_) => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 500 Internal Server Error\r\n",
                                            "move probe error\n",
                                        );
                                    }
                                };
                                let moved = if kind == crate::r::fs::trueosfs::NodeKind::File {
                                    match public_fs::rename(Actor::Public, disk, src.as_str(), dst.as_str(), false, false).await {
                                        Ok(v) => v,
                                        Err(crate::disc::block::Error::PermissionDenied) => {
                                            break 'resp http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n");
                                        }
                                        Err(_) => {
                                            break 'resp http_plain_response(
                                                "HTTP/1.1 500 Internal Server Error\r\n",
                                                "file move error\n",
                                            );
                                        }
                                    }
                                } else {
                                    match public_fs::rename(Actor::Public, disk, src.as_str(), dst.as_str(), false, true).await {
                                        Ok(v) => v,
                                        Err(crate::disc::block::Error::PermissionDenied) => {
                                            break 'resp http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n");
                                        }
                                        Err(_) => {
                                            break 'resp http_plain_response(
                                                "HTTP/1.1 500 Internal Server Error\r\n",
                                                "directory move error\n",
                                            );
                                        }
                                    }
                                };

                                if moved {
                                    http_plain_response("HTTP/1.1 200 OK\r\n", "move ok\n")
                                } else {
                                    http_plain_response("HTTP/1.1 409 Conflict\r\n", "move failed\n")
                                }
                            }
                        } else if method == "POST" && vhttp_srv::path_only(target.as_str()).starts_with("/rm/") {
                            'resp: {
                                let path_only = vhttp_srv::path_only(target.as_str());
                                let rest = path_only.strip_prefix("/rm/").unwrap_or("");
                                let (root_raw_s, enc_path) = match rest.split_once('/') {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "missing root/path\n",
                                        );
                                    }
                                };
                                let root_raw = match root_raw_s.parse::<u32>() {
                                    Ok(v) => v,
                                    Err(_) => {
                                        break 'resp http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad root\n");
                                    }
                                };
                                let path = match http_normalize_rel_path_decoded(enc_path, 240) {
                                    Some(v) if !v.is_empty() => v,
                                    _ => break 'resp http_plain_response("HTTP/1.1 400 Bad Request\r\n", "bad path\n"),
                                };
                                let root = match roots.iter().find(|r| r.disk_id.raw() == root_raw) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response("HTTP/1.1 404 Not Found\r\n", "unknown root\n");
                                    }
                                };
                                let disk = match crate::disc::block::device_handle(root.disk_id) {
                                    Some(v) => v,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 503 Service Unavailable\r\n",
                                            "root unavailable\n",
                                        );
                                    }
                                };
                                match public_fs::remove(Actor::Public, disk, path.as_str(), None).await {
                                    Ok(true) => http_plain_response("HTTP/1.1 200 OK\r\n", "delete ok\n"),
                                    Ok(false) => http_plain_response("HTTP/1.1 404 Not Found\r\n", "not found\n"),
                                    Err(crate::r::fs::trueosfs::RemoveNodeError::Device(crate::disc::block::Error::PermissionDenied)) => {
                                        http_plain_response("HTTP/1.1 403 Forbidden\r\n", "access denied\n")
                                    }
                                    Err(_) => {
                                        http_plain_response("HTTP/1.1 500 Internal Server Error\r\n", "delete error\n")
                                    }
                                }
                            }
                        } else {
                            // Emit compact JSON tree payload for the virtualized frontend list.
                            let mut data_json = String::from("[");
                            for (idx, r) in roots.iter().enumerate() {
                                if idx > 0 {
                                    data_json.push(',');
                                }
                                let raw = r.disk_id.raw();
                                let tree_json = match crate::disc::block::device_handle(r.disk_id) {
                                    None => None,
                                    Some(disk) => {
                                        match crate::r::fs::fs_html::json_browser_tree_async(disk, HTTP_TRUEOSFS_MAX_ENTRIES, raw)
                                            .await
                                        {
                                            Ok(v) => v,
                                            Err(_) => None,
                                        }
                                    }
                                };
                                let label = format!("{}", r.disk_id);
                                data_json.push_str(
                                    format!(
                                        "{{\"root\":{},\"label\":\"{}\",\"c\":",
                                        raw,
                                        label.replace('\\', "\\\\").replace('"', "\\\"")
                                    )
                                    .as_str(),
                                );
                                if let Some(t) = tree_json {
                                    data_json.push_str(t.as_str());
                                } else {
                                    data_json.push_str("null");
                                }
                                data_json.push('}');
                            }
                            data_json.push(']');
                            let trees_html = format!(
                                "<div id=\"fs-vlist\"></div><script id=\"fs-data\" type=\"application/json\">{}</script>",
                                data_json
                            );
                            let partials_html = upload_mgr.render_html();
                            http_mount_page(partials_html.as_str(), trees_html.as_str(), !roots.is_empty())
                        };

                        http_send_response_plan(endpoint, handle, keep_alive, response).await;
                    }
                }
            }
            }

            Timer::after(EmbassyDuration::from_millis(10)).await;
        }
    }
    .await;
}
