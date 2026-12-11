extern crate alloc;

use alloc::vec;
use alloc::{format, string::String, string::ToString, vec::Vec};

use trueos_time::{Duration as EmbassyDuration, Timer};

use v::vhttp_srv;
use v::vnet as api;

use crate::disc::block::DeviceHandle;
use crate::r::fs::trueosfs::authorized::{self as public_fs, Actor};
use crate::r::fs::content_type_boundary::{
    IngressTypeError, mime_or_octet_stream, verify_named_bytes,
};
use crate::r::net::{VNet, ports};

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

const MIB: usize = 1024 * 1024;
const HTTP_TRUEOSFS_MAX_ENTRIES: usize = 1024;
// Allow a 2 GiB upload plus room for the HTTP request line and headers.
const HTTP_TRUEOSFS_MAX_REQUEST_BYTES: usize = 2 * 1024 * MIB + 64 * 1024;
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
        server: vhttp_srv::HttpServer::new(
            ports::HTTP_TRUEOSFS_TCP_PORT,
            HTTP_TRUEOSFS_MAX_REQUEST_BYTES,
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
            vhttp_srv::HttpServerEvent::RequestReady { handle, .. } => {
                http_submit_busy_response(vnet, server, handle);
            }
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

struct PendingBlobUpload {
    token: u64,
    disk: DeviceHandle,
    path: String,
    request: vhttp_srv::HttpRequest,
}

impl PendingBlobUpload {
    fn body_bytes(&self) -> &[u8] {
        self.request.body_bytes()
    }
}

fn http_next_blob_token(next: &mut u64) -> u64 {
    let token = (*next).max(1);
    *next = token.wrapping_add(1).max(1);
    token
}

fn http_stage_blob_upload(pending: &mut Vec<PendingBlobUpload>, upload: PendingBlobUpload) {
    let upload_bytes = upload.body_bytes().len();
    let mut retained_bytes = pending
        .iter()
        .fold(0usize, |total, item| total.saturating_add(item.body_bytes().len()));

    // Never retain more rejected bodies than one maximum-sized HTTP request.
    // Old offers are discarded first, keeping memory bounded even if a browser
    // is closed while its confirmation dialog is open.
    while !pending.is_empty()
        && (pending.len() >= 8
            || retained_bytes.saturating_add(upload_bytes) > HTTP_TRUEOSFS_MAX_REQUEST_BYTES)
    {
        let evicted = pending.remove(0);
        retained_bytes = retained_bytes.saturating_sub(evicted.body_bytes().len());
        crate::log!(
            "http-trueosfs: discarded pending blob token={} path={} bytes={} reason=capacity\n",
            evicted.token,
            evicted.path,
            evicted.body_bytes().len(),
        );
    }
    pending.push(upload);
}

fn http_blob_offer_response(mut response: HttpResponsePlan, token: u64) -> HttpResponsePlan {
    response
        .extra_headers
        .push_str(format!("X-TRUEOSFS-Blob-Token: {}\r\n", token).as_str());
    response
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

fn http_upload_content_type(
    target: &str,
    name: &str,
    bytes: &[u8],
) -> Result<(infer::ContentTypeId, bool), HttpResponsePlan> {
    if let Some(raw) = vhttp_srv::query_param(target, "content") {
        if raw.eq_ignore_ascii_case("blob") {
            crate::log_important!(
                target: "storage";
                "http-trueosfs: content-admission decision=explicit-blob name={} bytes={} type={}\n",
                name,
                bytes.len(),
                infer::ContentTypeId::BLOB.raw(),
            );
            return Ok((infer::ContentTypeId::BLOB, true));
        }
        crate::r::fs::trueosfs::record_type_reject(
            crate::r::fs::trueosfs::ContentIdentityRejectReason::Other,
        );
        return Err(http_plain_response(
            "HTTP/1.1 400 Bad Request\r\n",
            "unsupported content override\n",
        ));
    }

    match verify_named_bytes(name, bytes) {
        Ok(content_type) => Ok((content_type, false)),
        Err(IngressTypeError::MissingExtension | IngressTypeError::UnsupportedExtension) => {
            crate::r::fs::trueosfs::record_type_reject(
                crate::r::fs::trueosfs::ContentIdentityRejectReason::UnsupportedIngress,
            );
            crate::log_important!(
                target: "storage";
                "http-trueosfs: content-admission decision=reject-unsupported name={} bytes={}\n",
                name,
                bytes.len(),
            );
            Err(http_plain_response(
                "HTTP/1.1 415 Unsupported Media Type\r\n",
                "unsupported or missing file type; choose Store as Blob to preserve opaque bytes\n",
            ))
        }
        Err(IngressTypeError::Mismatch { expected, observed }) => {
            crate::r::fs::trueosfs::record_type_reject(
                crate::r::fs::trueosfs::ContentIdentityRejectReason::EvidenceMismatch,
            );
            let observed_raw = observed.map(infer::ContentTypeId::raw);
            crate::log_important!(
                target: "storage";
                "http-trueosfs: content-admission decision=reject-mismatch name={} bytes={} expected={} observed={:?}\n",
                name,
                bytes.len(),
                expected.raw(),
                observed_raw,
            );
            Err(http_owned_plain_response(
                "HTTP/1.1 409 Conflict\r\n",
                format!(
                    "content type mismatch: expected={} observed={}\n",
                    expected.raw(),
                    observed_raw
                        .map(|raw| raw.to_string())
                        .unwrap_or_else(|| "none".to_string()),
                ),
            ))
        }
    }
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
function upHref(root,dir,name){var base="/up/"+root;var enc=encodePath(dir);if(enc){base+="/"+enc;}return base+="?name="+encodeURIComponent(name);}
function blobDecisionHref(action,token){return "/up-"+action+"?token="+encodeURIComponent(token);}
function mkdirHref(root,dir,name){var base="/mkdir/"+root;var enc=encodePath(dir);if(enc){base+="/"+enc;}return base+"?name="+encodeURIComponent(name);}
function setStatus(target,msg){if(target){target.textContent=msg;}}
function decideBlobUpload(token,file,status,accept){var action=accept?"confirm":"discard";setStatus(status,accept?"storing "+file.name+" as Blob ...":"upload cancelled");fetch(blobDecisionHref(action,token),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}if(accept){setStatus(status,"uploaded "+file.name+" as Blob");window.setTimeout(function(){window.location.reload();},250);}}).catch(function(err){setStatus(status,(accept?"blob commit failed: ":"discard failed: ")+err.message);});}
function uploadFile(root,dir,file,status){if(!file){return;}var started=Date.now();var xhr=new XMLHttpRequest();xhr.open("POST",upHref(root,dir,file.name));xhr.setRequestHeader("Content-Type","application/octet-stream");xhr.upload.onprogress=function(ev){if(!ev.lengthComputable){setStatus(status,"uploading "+file.name+" ...");return;}var elapsed=Math.max((Date.now()-started)/1000,0.001);var rate=ev.loaded/elapsed;setStatus(status,"uploading "+file.name+" "+ev.loaded+"/"+ev.total+" bytes @ "+Math.round(rate/1024)+" KiB/s");};xhr.onload=function(){if(xhr.status>=200&&xhr.status<300){setStatus(status,"uploaded "+file.name);window.setTimeout(function(){window.location.reload();},250);}else if(xhr.status===409||xhr.status===415){var token=xhr.getResponseHeader("X-TRUEOSFS-Blob-Token");if(token){decideBlobUpload(token,file,status,window.confirm("TRUEOS could not prove the named type. Store this file explicitly as Blob?"));}else{setStatus(status,"upload failed: server did not retain the rejected upload");}}else{setStatus(status,"upload failed: HTTP "+xhr.status+" "+(xhr.responseText||""));}};xhr.onerror=function(){setStatus(status,"upload failed");};xhr.send(file);}
function deleteFile(root,path,label,status){if(!window.confirm("Delete "+label+"?")){return;}setStatus(status,"deleting "+label+" ...");fetch(rmHref(root,path),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}setStatus(status,"deleted "+label);window.setTimeout(function(){window.location.reload();},250);}).catch(function(err){setStatus(status,"delete failed: "+err.message);});}
function wireFile(root,li,path,label){if(label==="..."){return;}var ready=li.querySelector('button[data-action="delete"]');if(ready){ready.addEventListener("click",function(){deleteFile(root,path,label,li.querySelector("small"));});return;}var text=firstTextNode(li);if(text){text.textContent="";}var del=document.createElement("button");del.type="button";del.textContent="x";var a=document.createElement("a");a.href=dlHref(root,path);a.textContent=label;a.setAttribute("download","");var status=document.createElement("small");li.insertBefore(del,li.firstChild);li.insertBefore(document.createTextNode(" "),del.nextSibling);li.insertBefore(a,del.nextSibling.nextSibling);li.appendChild(document.createTextNode(" "));li.appendChild(status);del.addEventListener("click",function(){deleteFile(root,path,label,status);});}
function controls(summary,remove){var host=summary.querySelector(".fs-controls");if(host){return host;}host=document.createElement("span");host.className="fs-controls";host.innerHTML=(remove?' <button type="button" data-action="delete">x</button>':'')+' <button type="button" data-action="upload">upload</button> <button type="button" data-action="mkdir">+</button> <small></small>';summary.appendChild(host);return host;}
function wireRoot(root,tree){var details=tree.parentElement;if(!details||details.getAttribute("data-trueosfs-root")==="1"){return;}details.setAttribute("data-trueosfs-root","1");var summary=details.querySelector("summary");if(!summary){return;}var host=controls(summary,false);var uploadBtn=host.querySelector('[data-action="upload"]');var createBtn=host.querySelector('[data-action="mkdir"]');var picker=document.createElement("input");picker.type="file";picker.hidden=true;var status=host.querySelector("small");details.appendChild(picker);uploadBtn.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();picker.click();});picker.addEventListener("change",function(){if(picker.files&&picker.files[0]){uploadFile(root,"",picker.files[0],status);}picker.value="";});createBtn.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();var name=window.prompt("Folder name");if(!name){return;}setStatus(status,"creating "+name+" ...");fetch(mkdirHref(root,"",name),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}setStatus(status,"created "+name);window.setTimeout(function(){window.location.reload();},250);}).catch(function(err){setStatus(status,"create failed: "+err.message);});});}
function ensureFolderDetails(li){var d=folderDetails(li);if(d){return d;}var ul=null;for(var i=0;i<li.children.length;i++){if(li.children[i].tagName==="UL"){ul=li.children[i];break;}}if(!ul){return null;}var label=trimmedPathPart(cleanLabel(li));var text=firstTextNode(li);if(text){text.textContent="";}d=document.createElement("details");d.open=false;var summary=document.createElement("summary");summary.appendChild(document.createTextNode(label));d.appendChild(summary);li.insertBefore(d,ul);d.appendChild(ul);return d;}
function wireFolder(root,li,path){if(li.getAttribute("data-trueosfs-folder")==="1"){return;}li.setAttribute("data-trueosfs-folder","1");var details=ensureFolderDetails(li);var summary=folderSummary(li)||li;summary.style.fontWeight="bold";var host=controls(summary,true);var del=host.querySelector('[data-action="delete"]');var uploadBtn=host.querySelector('[data-action="upload"]');var createBtn=host.querySelector('[data-action="mkdir"]');var picker=document.createElement("input");picker.type="file";picker.hidden=true;var status=host.querySelector("small");li.appendChild(picker);del.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();deleteFile(root,path,cleanLabel(li),status);});uploadBtn.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();picker.click();});picker.addEventListener("change",function(){if(picker.files&&picker.files[0]){uploadFile(root,path,picker.files[0],status);}picker.value="";});createBtn.addEventListener("click",function(ev){ev.preventDefault();ev.stopPropagation();var name=window.prompt("Folder name");if(!name){return;}setStatus(status,"creating "+name+" ...");fetch(mkdirHref(root,path,name),{method:"POST"}).then(function(resp){if(!resp.ok){throw new Error(String(resp.status));}setStatus(status,"created "+name);window.setTimeout(function(){window.location.reload();},250);}).catch(function(err){setStatus(status,"create failed: "+err.message);});});}
function wireTree(root,tree){var nodes=tree.querySelectorAll("li");for(var i=0;i<nodes.length;i++){var li=nodes[i];var label=cleanLabel(li);if(!label){continue;}var path=pathFor(li);if(!path){var children=childList(li);if(children&&li.parentElement){var fragment=document.createDocumentFragment();while(children.firstChild){fragment.appendChild(children.firstChild);}li.parentElement.replaceChild(fragment,li);}continue;}if(isFolder(li)){wireFolder(root,li,path);}else{wireFile(root,li,path,label);}}}
function bootClock(){var status=document.getElementById("ws-time-status");var value=document.getElementById("ws-time-value");var meta=document.getElementById("ws-time-meta");if(!status||!value||!meta||!window.WebSocket){return;}var host=window.location.hostname||"localhost";var url="ws://"+host+":56765/time";var sock=null;var retry=0;function set(text){status.textContent=text;}function later(){if(retry){return;}retry=window.setTimeout(function(){retry=0;open();},3000);}function open(){set("connecting to "+url);try{sock=new WebSocket(url);}catch(_err){set("websocket unavailable");later();return;}sock.onopen=function(){set("live");};sock.onmessage=function(ev){try{var msg=JSON.parse(ev.data);if(msg&&msg.unix){value.textContent=new Date(msg.unix*1000).toLocaleString();meta.textContent=(msg.utc||"")+" | source: "+(msg.source||"unknown")+" | unix: "+msg.unix;}}catch(_err){set("bad payload");}};sock.onclose=function(){set("disconnected, retrying");later();};sock.onerror=function(){set("socket error");};}open();window.addEventListener("beforeunload",function(){if(sock){sock.close();}});}
function boot(){var trees=document.querySelectorAll(".tree[data-root]");for(var i=0;i<trees.length;i++){var root=trees[i].getAttribute("data-root")||"";wireRoot(root,trees[i]);wireTree(root,trees[i]);}bootClock();}
if(document.readyState==="loading"){document.addEventListener("DOMContentLoaded",boot);}else{boot();}
})();</script>"##
}

fn http_clock_html() -> &'static str {
    "<section><p><strong id=\"ws-time-value\">waiting for live time...</strong></p><p id=\"ws-time-status\">starting websocket clock</p><p id=\"ws-time-meta\">guest ws endpoint: :56765/time</p></section>"
}

fn http_page_style() -> &'static str {
    "<style>ul{list-style:none;padding-left:1.25rem;}summary{cursor:pointer;}</style>"
}

fn http_mount_page(roots_html: &str, has_roots: bool) -> HttpResponsePlan {
    let body = if has_roots {
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>TRUEOSFS</title>{}{}</head><body><h1>TRUEOSFS</h1>{}{}</body></html>",
            http_page_style(),
            http_root_tree_script(),
            http_clock_html(),
            roots_html
        )
    } else {
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>TRUEOSFS</title>{}{}</head><body><h1>TRUEOSFS</h1>{}<p>(no TRUEOSFS mounted)</p></body></html>",
            http_page_style(),
            http_root_tree_script(),
            http_clock_html()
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
        let mut pending_blob_uploads: Vec<PendingBlobUpload> = Vec::new();
        let mut next_blob_token = 1u64;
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
                        let mut staged_blob_upload: Option<(u64, DeviceHandle, String)> = None;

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
                        } else if method == "POST" && path_only == "/up-confirm" {
                            'resp: {
                                if !body_bytes.is_empty() {
                                    break 'resp http_plain_response(
                                        "HTTP/1.1 400 Bad Request\r\n",
                                        "blob confirmation must not include a body\n",
                                    );
                                }
                                let token = match vhttp_srv::query_param(target.as_str(), "token")
                                    .and_then(|raw| raw.parse::<u64>().ok())
                                {
                                    Some(token) => token,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "missing blob token\n",
                                        );
                                    }
                                };
                                let Some(pos) = pending_blob_uploads
                                    .iter()
                                    .position(|upload| upload.token == token)
                                else {
                                    break 'resp http_plain_response(
                                        "HTTP/1.1 410 Gone\r\n",
                                        "blob upload offer expired\n",
                                    );
                                };
                                let upload = pending_blob_uploads.remove(pos);
                                match public_fs::write(Actor::Public,
                                    upload.disk,
                                    upload.path.as_str(),
                                    upload.body_bytes(),
                                    infer::ContentTypeId::BLOB, false)
                                .await
                                {
                                    Ok(true) => {
                                        crate::r::fs::trueosfs::record_explicit_blob_import();
                                        crate::log_important!(
                                            target: "storage";
                                            "http-trueosfs: content-admission decision=confirmed-blob token={} path={} bytes={} type={}\n",
                                            upload.token,
                                            upload.path,
                                            upload.body_bytes().len(),
                                            infer::ContentTypeId::BLOB.raw(),
                                        );
                                        if http_is_runnable_root_artifact(upload.path.as_str()) {
                                            let stamp_path =
                                                http_root_artifact_timestamp_path(upload.path.as_str());
                                            let mut stamp = http_current_timestamp_label();
                                            stamp.push('\n');
                                            let _ = public_fs::write(Actor::Public,
                                                upload.disk,
                                                stamp_path.as_str(),
                                                stamp.as_bytes(),
                                                infer::ContentTypeId::UTF8_TEXT, false)
                                            .await;
                                        }
                                        http_plain_response("HTTP/1.1 200 OK\r\n", "upload ok\n")
                                    }
                                    Ok(false) => {
                                        pending_blob_uploads.push(upload);
                                        http_plain_response(
                                            "HTTP/1.1 507 Insufficient Storage\r\n",
                                            "upload failed; blob offer retained\n",
                                        )
                                    }
                                    Err(_) => {
                                        pending_blob_uploads.push(upload);
                                        http_plain_response(
                                            "HTTP/1.1 500 Internal Server Error\r\n",
                                            "upload error; blob offer retained\n",
                                        )
                                    }
                                }
                            }
                        } else if method == "POST" && path_only == "/up-discard" {
                            'resp: {
                                if !body_bytes.is_empty() {
                                    break 'resp http_plain_response(
                                        "HTTP/1.1 400 Bad Request\r\n",
                                        "blob discard must not include a body\n",
                                    );
                                }
                                let token = match vhttp_srv::query_param(target.as_str(), "token")
                                    .and_then(|raw| raw.parse::<u64>().ok())
                                {
                                    Some(token) => token,
                                    None => {
                                        break 'resp http_plain_response(
                                            "HTTP/1.1 400 Bad Request\r\n",
                                            "missing blob token\n",
                                        );
                                    }
                                };
                                if let Some(pos) = pending_blob_uploads
                                    .iter()
                                    .position(|upload| upload.token == token)
                                {
                                    let upload = pending_blob_uploads.remove(pos);
                                    crate::log!(
                                        "http-trueosfs: discarded pending blob token={} path={} bytes={} reason=user\n",
                                        upload.token,
                                        upload.path,
                                        upload.body_bytes().len(),
                                    );
                                    http_plain_response("HTTP/1.1 200 OK\r\n", "upload discarded\n")
                                } else {
                                    http_plain_response(
                                        "HTTP/1.1 410 Gone\r\n",
                                        "blob upload offer expired\n",
                                    )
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
                                let (content_type, explicit_blob) =
                                    match http_upload_content_type(target.as_str(), name.as_str(), body_bytes) {
                                        Ok(value) => value,
                                        Err(response) => {
                                            if vhttp_srv::query_param(target.as_str(), "content").is_none() {
                                                let token = http_next_blob_token(&mut next_blob_token);
                                                staged_blob_upload = Some((token, disk, full_path));
                                                break 'resp http_blob_offer_response(response, token);
                                            }
                                            break 'resp response;
                                        }
                                    };
                                match public_fs::write(Actor::Public,
                                    disk,
                                    full_path.as_str(),
                                    body_bytes,
                                    content_type, false)
                                .await
                                {
                                    Ok(true) => {
                                        if explicit_blob {
                                            crate::r::fs::trueosfs::record_explicit_blob_import();
                                        }
                                        if http_is_runnable_root_artifact(full_path.as_str()) {
                                            let stamp_path = http_root_artifact_timestamp_path(full_path.as_str());
                                            let mut stamp = http_current_timestamp_label();
                                            stamp.push('\n');
                                            let _ = public_fs::write(Actor::Public,
                                                disk,
                                                stamp_path.as_str(),
                                                stamp.as_bytes(),
                                                infer::ContentTypeId::UTF8_TEXT, false)
                                            .await;
                                        }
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
                            // Build HTML trees (best-effort), one per mounted TRUEOSFS root.
                            let mut trees_html = String::new();
                            for r in roots.iter() {
                                let raw = r.disk_id.raw();

                                let tree = match crate::disc::block::device_handle(r.disk_id) {
                                    None => None,
                                    Some(disk) => {
                                        match crate::r::fs::fs_html::html_browser_tree_async(disk, HTTP_TRUEOSFS_MAX_ENTRIES, raw)
                                            .await
                                        {
                                            Ok(v) => v,
                                            Err(_) => None,
                                        }
                                    }
                                };

                                trees_html.push_str(
                                    format!(
                                        "<details open><summary>{}<span class=\"fs-controls\"> <button type=\"button\" data-action=\"upload\">upload</button> <button type=\"button\" data-action=\"mkdir\">+</button> <small></small></span></summary><div class=\"tree\" data-root=\"{}\">",
                                        r.disk_id, raw
                                    )
                                    .as_str(),
                                );
                                if let Some(t) = tree {
                                    trees_html.push_str(t.as_str());
                                } else {
                                    trees_html.push_str("<p>(tree unavailable)</p>");
                                }
                                trees_html.push_str("</div></details>");
                            }
                            http_mount_page(trees_html.as_str(), !roots.is_empty())
                        };

                        if let Some((token, disk, path)) = staged_blob_upload {
                            http_stage_blob_upload(
                                &mut pending_blob_uploads,
                                PendingBlobUpload {
                                    token,
                                    disk,
                                    path,
                                    request,
                                },
                            );
                        }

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
                }
            }
            }

            Timer::after(EmbassyDuration::from_millis(10)).await;
        }
    }
    .await;
}
