extern crate alloc;

#[path = "happy_eyeballs.rs"]
mod happy_eyeballs;

#[path = "download_diagnostics.rs"]
mod download_diagnostics;

#[path = "image_retry.rs"]
mod image_retry;

use crate::r::cabi_codes::*;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::{vec, vec::Vec};
use core::future::Future;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::task::{Context, Poll};

use atomic_waker::AtomicWaker;
use spin::Mutex;
use trueos_time::{Duration as EmbassyDuration, Instant, Timer};
use v::vnet;

use crate::net::tls::{TlsClientConfig, TlsRoots};
use crate::net::tls_socket::{
    TlsCancelCompletion, TlsCommand, TlsEvent, TlsTimeouts, register_tls_app_queues,
};
use crate::r::net::{NetProfile, Queue};
use crate::r::net::wall::{Caller, Scope, Transport};
use core::net::{IpAddr, SocketAddr};

static CABI_NET_FETCH_SEQ: AtomicU32 = AtomicU32::new(1);
static HTTPS_FETCH_TLS_SEQ: AtomicU32 = AtomicU32::new(1);
const HTTPS_EVENT_DRAIN_MAX: usize = 512;
const HTTPS_COMMAND_QUEUE_DEPTH: usize = 128;
const HTTPS_EVENT_QUEUE_DEPTH: usize = 1024;
const HTTPS_RESPONSE_OVERHEAD_MAX: usize = 4096;
// Redirects from GitHub carry CSP and signed Location headers exceeding 4 KiB.
const HTTPS_PROBE_HEADER_MAX: usize = 32 * 1024;
const HTTPS_RESOLVED_HOST_CACHE_MAX: usize = 8;
const HTTPS_IDLE_SLEEP_MS: u64 = 100;
const HTTPS_CLIENT_WAIT_MS: u64 = 10;
const HTTPS_CLIENT_FENCE_TIMEOUT_MS: u64 = 1_000;
const HTTPS_REQUEST_CANCELLED: &str = "cancelled";
pub(crate) const FIREWALL_DENIED: &str = "firewall denied";

fn fetch_caller() -> Option<Caller> {
    Caller::current().filter(|caller| caller.permits_socket(Transport::Tcp))
}

pub(crate) fn authorize_destination(caller: Caller, host: &str, port: u16) -> Result<(), String> {
    let permitted = if let Ok(ip) = host.parse::<IpAddr>() {
        caller.permits_outbound(Transport::Tcp, SocketAddr::new(ip, port))
    } else {
        caller.permits_dns()
            && (caller.permits_outbound_port(Transport::Tcp, Scope::Network, port)
                || caller.permits_outbound_port(Transport::Tcp, Scope::Local, port))
    };
    permitted.then_some(()).ok_or_else(|| String::from(FIREWALL_DENIED))
}

pub(crate) fn authorize_url_for_caller(url: &str, caller: Caller) -> Result<(), String> {
    let target = parse_fetch_url(url).map_err(String::from)?;
    authorize_destination(caller, &target.host, target.port)
}

pub(crate) fn authorize_network_url_for_caller(url: &str, caller: Caller) -> Result<(), String> {
    let target = parse_fetch_url(url).map_err(String::from)?;
    if target.host.parse::<IpAddr>().is_ok_and(|ip| super::wall::scope(ip) == Scope::Local)
        || !caller.permits_outbound_port(Transport::Tcp, Scope::Network, target.port)
    {
        return Err(String::from(FIREWALL_DENIED));
    }
    Ok(())
}

fn authorize_peer(caller: Caller, address: impl Into<IpAddr>, port: u16) -> Result<(), String> {
    caller.permits_outbound(Transport::Tcp, SocketAddr::new(address.into(), port))
        .then_some(()).ok_or_else(|| String::from(FIREWALL_DENIED))
}
pub(crate) const DEFAULT_USER_AGENT: &str = "TRUEOS net-fetch";
static CABI_NET_FETCH_RESULTS: Mutex<BTreeMap<u32, Option<i32>>> = Mutex::new(BTreeMap::new());
static CABI_NET_FETCH_BYTES_RESULTS: Mutex<BTreeMap<u32, CabiNetFetchBytesResult>> =
    Mutex::new(BTreeMap::new());
static CABI_JSON_POST_CANCELLATIONS: Mutex<BTreeMap<u32, Arc<JsonPostCancellation>>> =
    Mutex::new(BTreeMap::new());

// The versioned package-fetch entry keeps its budgets independent of the
// browser/asset defaults. Limits cross the VM boundary as integers, never pointers.
const BOUNDED_FETCH_TIMEOUT_MAX_MS: u64 = 90_000;
const BOUNDED_FETCH_BODY_MAX_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn bounded_fetch_options(timeout_ms: u64, max_bytes: u64) -> Option<(u32, usize)> {
    if !(1..=BOUNDED_FETCH_TIMEOUT_MAX_MS).contains(&timeout_ms)
        || !(1..=BOUNDED_FETCH_BODY_MAX_BYTES).contains(&max_bytes)
    {
        return None;
    }
    Some((u32::try_from(timeout_ms).ok()?, usize::try_from(max_bytes).ok()?))
}

pub(crate) fn bounded_fetch_request(
    payload: &[u8], timeout_ms: u64, max_bytes: u64,
) -> Option<(&str, u32, usize)> {
    let (timeout_ms, max_bytes) = bounded_fetch_options(timeout_ms, max_bytes)?;
    if payload.is_empty() || payload.len() > trueos_vm::vmcall::PAYLOAD_CAP
        || payload.iter().any(|byte| byte.is_ascii_control())
    {
        return None;
    }
    let url = core::str::from_utf8(payload).ok()?;
    parse_fetch_url(url).ok()?;
    Some((url, timeout_ms, max_bytes))
}

fn bounded_fetch_error_code(error: &str) -> i32 {
    if error.starts_with("dns ") {
        NET_ERR_TIMEOUT_DNS
    } else if error.starts_with("tls ") {
        NET_ERR_TLS
    } else if error == "timeout" || error == "timed out" || error.starts_with("timeout ") {
        NET_ERR_TIMEOUT
    } else if error.starts_with("too large response framing") {
        NET_ERR_RESPONSE_FRAMING
    } else if error.starts_with("too large") {
        FS_ERR_TOO_LARGE
    } else if error.contains("allocation failed") {
        -5
    } else if error == "cancelled" {
        FS_ERR_BAD_PARAM
    } else {
        fetch_error_to_code(error)
    }
}

/// Signal timeout through the request's cancellation path, then keep polling
/// until its TLS-owner fence retires. Dropping the request would skip that fence.
async fn await_bounded_fetch<T>(
    future: impl Future<Output = Result<T, String>>,
    cancellation: &JsonPostCancellation,
    timeout_ms: u32,
) -> Result<T, i32> {
    let mut future = core::pin::pin!(future);
    let mut timer = core::pin::pin!(Timer::after(EmbassyDuration::from_millis(u64::from(timeout_ms))));
    let mut expired = false;
    core::future::poll_fn(|cx| {
        if !expired && timer.as_mut().poll(cx).is_ready() {
            expired = true;
            cancellation.cancel();
        }
        match future.as_mut().poll(cx) {
            Poll::Ready(_) if expired => Poll::Ready(Err(NET_ERR_TIMEOUT)),
            Poll::Ready(result) => {
                // A ready request can have performed several immediately
                // ready steps in one poll. Its final body still shares the
                // same absolute deadline as connect and redirect work.
                if timer.as_mut().poll(cx).is_ready() {
                    cancellation.cancel();
                    Poll::Ready(Err(NET_ERR_TIMEOUT))
                } else {
                    Poll::Ready(result.map_err(|error| bounded_fetch_error_code(&error)))
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }).await
}

async fn fetch_bounded_response(
    url: String, timeout_ms: u32, max_bytes: usize, cancellation: &JsonPostCancellation, caller: Caller,
) -> Result<FetchedBytes, String> {
    let request = HttpsRequest {
        method: "GET", headers_only: false, content_type: None, headers: Vec::new(), body: &[],
    };
    let deadline = Instant::now() + EmbassyDuration::from_millis(u64::from(timeout_ms));
    let mut current = url;
    let mut seen = alloc::collections::BTreeSet::new();
    for hop in 0..=10 {
        if cancellation.is_cancelled() { return Err(String::from(HTTPS_REQUEST_CANCELLED)); }
        if !seen.insert(current.clone()) { return Err(String::from("redirect loop")); }
        let target = parse_fetch_url(&current).map_err(String::from)?;
        let remaining = deadline.saturating_duration_since(Instant::now()).as_millis();
        if remaining == 0 { return Err(String::from("timeout")); }
        if target.scheme == "http" {
            // Pool wait cancellation removes queued/ready work or abandons an
            // active completion. Its worker retains its own finite I/O timeout.
            return await_json_post_or_cancel(
                crate::surfer::html_shack::fetch_bytes_via_pool_for_caller(current, remaining, max_bytes, caller),
                cancellation,
            ).await.map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))?
                .map(|response| FetchedBytes { final_url: response.url, body: response.bytes });
        }
        let response = request_https_response_once_cancellable(
            &target, &request, remaining.min(u64::from(u32::MAX)) as u32,
            max_bytes, Some(cancellation), caller,
        ).await?;
        if cancellation.is_cancelled() { return Err(String::from(HTTPS_REQUEST_CANCELLED)); }
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            if hop == 10 { return Err(String::from("too many redirects")); }
            let location = response.location.ok_or_else(|| String::from("redirect missing location"))?;
            let next = resolve_fetch_redirect(&target, &location)?;
            if parse_fetch_url(&next).map_err(String::from)?.scheme != "https" {
                return Err(String::from("https redirect to insecure scheme"));
            }
            current = next;
        } else {
            return success_body(response).map(|body| FetchedBytes { final_url: current, body });
        }
    }
    Err(String::from("too many redirects"))
}

pub(crate) fn cabi_net_fetch_bytes_start_bounded_host(
    url: &str, timeout_ms: u64, max_bytes: u64, owner: Option<(u8, u64)>,
) -> u32 {
    let Some((_, timeout_ms, max_bytes)) = bounded_fetch_request(url.as_bytes(), timeout_ms, max_bytes) else {
        return 0;
    };
    let Some(caller) = fetch_caller() else { return 0; };
    let op_id = CABI_NET_FETCH_SEQ.fetch_add(1, Ordering::Relaxed);
    CABI_NET_FETCH_BYTES_RESULTS.lock().insert(op_id, CabiNetFetchBytesResult { owner, ..Default::default() });
    let cancellation = register_json_post_cancellation(op_id);
    let url = String::from(url);
    crate::wait::spawn_local_detached(async move {
        let result = await_bounded_fetch(
            fetch_bounded_response(url, timeout_ms, max_bytes, cancellation.as_ref(), caller),
            cancellation.as_ref(), timeout_ms,
        ).await;
        finish_json_post_operation(op_id);
        if owner.is_some_and(|(vm, generation)| crate::hv::vm_run_generation(vm) != Some(generation)) {
            let _ = cabi_net_fetch_bytes_discard_host(op_id);
            return;
        }
        // Discard removes the slot. A late task may retire its transport, but
        // can never recreate a consumed result or replace a newer VM's result.
        if let Some(slot) = CABI_NET_FETCH_BYTES_RESULTS.lock().get_mut(&op_id) {
            if slot.owner != owner { return; }
            match result {
                Ok(response) => {
                    slot.body = response.body;
                    slot.final_url = Some(response.final_url);
                    slot.rc = Some(0);
                }
                Err(code) => slot.rc = Some(code),
            }
        }
    });
    op_id
}

/// Finite native GET with caller-selected total deadline and decoded-body cap.
/// The versioned entry accepts at most 90 seconds and 256 MiB.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_bytes_start_with_options_v1(
    url_ptr: *const u8, url_len: usize, timeout_ms: u32, max_bytes: u64,
) -> u32 {
    if bounded_fetch_options(u64::from(timeout_ms), max_bytes).is_none()
        || url_len == 0 || url_len > trueos_vm::vmcall::PAYLOAD_CAP
    {
        return 0;
    }
    let Some(url) = (unsafe { abi_str(url_ptr, url_len) }) else { return 0; };
    if bounded_fetch_request(url.as_bytes(), u64::from(timeout_ms), max_bytes).is_none() { return 0; }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, value) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_FETCH_BYTES_START_WITH_OPTIONS_V1,
            u64::from(timeout_ms), max_bytes, url.as_bytes(), &mut [],
        );
        guest_vmcall_op_id(status, value)
    } else {
        cabi_net_fetch_bytes_start_bounded_host(url, u64::from(timeout_ms), max_bytes, None)
    }
}

struct JsonPostCancellation {
    cancelled: AtomicBool,
    waker: AtomicWaker,
}

impl JsonPostCancellation {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.waker.wake();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn poll_cancelled(&self, cx: &Context<'_>) -> bool {
        if self.is_cancelled() {
            return true;
        }
        self.waker.register(cx.waker());
        self.is_cancelled()
    }
}

/// Cooperative media-download cancellation uses the same TLS-owner fence as
/// JSON requests. Dropping a future alone would leave its socket service live.
pub(crate) struct MediaFetchCancellation(JsonPostCancellation);
impl MediaFetchCancellation {
    pub(crate) fn new() -> Self {
        Self(JsonPostCancellation::new())
    }
    pub(crate) fn cancel(&self) {
        self.0.cancel();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct JsonPostCancelled;

async fn await_json_post_or_cancel<F>(
    future: F,
    cancellation: &JsonPostCancellation,
) -> Result<F::Output, JsonPostCancelled>
where
    F: Future,
{
    let mut future = core::pin::pin!(future);
    core::future::poll_fn(|cx| {
        if cancellation.poll_cancelled(cx) {
            return Poll::Ready(Err(JsonPostCancelled));
        }
        if let Poll::Ready(output) = future.as_mut().poll(cx) {
            return Poll::Ready(Ok(output));
        }
        if cancellation.poll_cancelled(cx) {
            Poll::Ready(Err(JsonPostCancelled))
        } else {
            Poll::Pending
        }
    })
    .await
}

fn register_json_post_cancellation(op_id: u32) -> Arc<JsonPostCancellation> {
    let cancellation = Arc::new(JsonPostCancellation::new());
    CABI_JSON_POST_CANCELLATIONS
        .lock()
        .insert(op_id, cancellation.clone());
    cancellation
}

fn cancel_json_post_operation(op_id: u32) {
    let cancellation = CABI_JSON_POST_CANCELLATIONS.lock().remove(&op_id);
    if let Some(cancellation) = cancellation {
        cancellation.cancel();
    }
}

fn finish_json_post_operation(op_id: u32) {
    CABI_JSON_POST_CANCELLATIONS.lock().remove(&op_id);
}

#[derive(Default)]
struct CabiNetFetchBytesResult {
    // Only versioned bounded fetches are tied to a native VM incarnation.
    owner: Option<(u8, u64)>,
    rc: Option<i32>,
    body: Vec<u8>,
    final_url: Option<String>,
}

/// Decoded `OP_BP_FETCH_POST_JSON_BYTES_START` request.
///
/// The shared payload ordering is deliberately fixed as
/// `URL || bearer || JSON body`. The URL and bearer lengths are carried in the
/// low and high 32 bits of `arg1`, respectively, and the non-empty remainder
/// is the JSON body. Keeping the token between the two required fields makes
/// an absent bearer unambiguous without putting credentials in metadata or
/// logs.
pub(crate) struct CabiNetPostJsonBytesVmRequest<'a> {
    pub(crate) url: &'a str,
    pub(crate) bearer: Option<&'a str>,
    pub(crate) body: &'a str,
}

fn pack_post_json_bytes_vm_request(
    url: &str,
    body: &str,
    bearer: Option<&str>,
) -> Result<(Vec<u8>, u64), i32> {
    if url.is_empty() || body.is_empty() {
        return Err(FS_ERR_BAD_PARAM);
    }
    let bearer = bearer.unwrap_or("");
    let url_len = u32::try_from(url.len()).map_err(|_| FS_ERR_TOO_LARGE)?;
    let bearer_len = u32::try_from(bearer.len()).map_err(|_| FS_ERR_TOO_LARGE)?;
    let total = url
        .len()
        .checked_add(bearer.len())
        .and_then(|prefix| prefix.checked_add(body.len()))
        .ok_or(FS_ERR_TOO_LARGE)?;
    if total > trueos_vm::vmcall::PAYLOAD_CAP {
        return Err(FS_ERR_TOO_LARGE);
    }

    let mut payload = Vec::new();
    payload
        .try_reserve_exact(total)
        .map_err(|_| FS_ERR_NO_SPACE)?;
    payload.extend_from_slice(url.as_bytes());
    payload.extend_from_slice(bearer.as_bytes());
    payload.extend_from_slice(body.as_bytes());
    let packed_lengths = u64::from(url_len) | (u64::from(bearer_len) << 32);
    Ok((payload, packed_lengths))
}

pub(crate) fn decode_post_json_bytes_vm_request(
    payload: &[u8],
    packed_lengths: u64,
) -> Option<CabiNetPostJsonBytesVmRequest<'_>> {
    if payload.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return None;
    }
    let url_len = packed_lengths as u32 as usize;
    let bearer_len = (packed_lengths >> 32) as u32 as usize;
    let body_offset = url_len.checked_add(bearer_len)?;
    if url_len == 0 || body_offset >= payload.len() {
        return None;
    }

    let url = core::str::from_utf8(&payload[..url_len]).ok()?;
    let bearer_bytes = &payload[url_len..body_offset];
    let bearer = if bearer_bytes.is_empty() {
        None
    } else {
        Some(core::str::from_utf8(bearer_bytes).ok()?)
    };
    let body = core::str::from_utf8(&payload[body_offset..]).ok()?;
    Some(CabiNetPostJsonBytesVmRequest { url, bearer, body })
}

fn pack_fetch_bytes_vm_read(offset: usize, want: usize) -> Option<u64> {
    if want == 0 || want > trueos_vm::vmcall::PAYLOAD_CAP {
        return None;
    }
    let offset = u32::try_from(offset).ok()?;
    let want = u32::try_from(want).ok()?;
    Some((u64::from(offset) << 32) | u64::from(want))
}

pub(crate) fn decode_fetch_bytes_vm_read(packed: u64) -> Option<(usize, usize)> {
    let offset = (packed >> 32) as u32 as usize;
    let want = packed as u32 as usize;
    if want == 0 || want > trueos_vm::vmcall::PAYLOAD_CAP {
        None
    } else {
        Some((offset, want))
    }
}

fn monotonic_ms() -> u64 {
    let hz = embassy_time_driver::TICK_HZ.max(1);
    embassy_time_driver::now().saturating_mul(1000) / hz
}

fn fetch_error_to_code(err: &str) -> i32 {
    if err == FIREWALL_DENIED {
        FS_ERR_PERMISSION_DENIED
    } else if err == "timed out" || err == "timeout" {
        NET_ERR_TIMEOUT
    } else if err == "url too long" || err == "empty url" {
        NET_ERR_BAD_URL
    } else {
        NET_ERR_HTTP
    }
}

async fn write_bytes_to_file_cancellable(
    path: &str,
    bytes: &[u8],
    cancellation: &JsonPostCancellation,
) -> i32 {
    if cancellation.is_cancelled() {
        return fetch_error_to_code(HTTPS_REQUEST_CANCELLED);
    }
    let Some(disk) = crate::r::fs::trueosfs::primary_root_handle() else {
        return FS_ERR_IO;
    };
    let handle = match crate::r::fs::trueosfs::file_write_begin_async(
        disk,
        path,
        bytes.len() as u64,
    )
    .await
    {
        Ok(Some(handle)) => handle,
        Ok(None) | Err(_) => return FS_ERR_IO,
    };

    for chunk in bytes.chunks(64 * 1024) {
        if cancellation.is_cancelled() {
            let _ = crate::r::fs::trueosfs::file_write_abort_async(handle).await;
            return fetch_error_to_code(HTTPS_REQUEST_CANCELLED);
        }
        if crate::r::fs::trueosfs::file_write_chunk_async(handle, chunk)
            .await
            .is_err()
        {
            let _ = crate::r::fs::trueosfs::file_write_abort_async(handle).await;
            return FS_ERR_IO;
        }
    }
    if cancellation.is_cancelled() {
        let _ = crate::r::fs::trueosfs::file_write_abort_async(handle).await;
        return fetch_error_to_code(HTTPS_REQUEST_CANCELLED);
    }

    // Finishing publishes the stream atomically and is deliberately an
    // uncancellable commit section. A discard racing with this await can hide
    // the operation result, but cannot safely roll back a completed publish.
    let rc = match crate::r::fs::trueosfs::file_write_finish_async(handle).await {
        Ok(()) => 0,
        Err(_) => FS_ERR_IO,
    };
    if cancellation.is_cancelled() {
        fetch_error_to_code(HTTPS_REQUEST_CANCELLED)
    } else {
        rc
    }
}

struct FetchTarget {
    scheme: &'static str,
    host: String,
    port: u16,
    path_and_query: String,
}

struct HttpsRequest<'a> {
    method: &'static str,
    headers_only: bool,
    content_type: Option<&'static str>,
    headers: Vec<(String, String)>,
    body: &'a [u8],
}

/// A bounded HTTP response returned by [`HttpsJsonClient`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpsJsonResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub location: Option<String>,
    pub content_encoding: Option<String>,
    pub content_type: Option<String>,
    pub content_disposition: Option<String>,
    pub content_range: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub retry_after: Option<String>,
    pub date: Option<String>,
}

#[derive(Clone, Copy)]
struct HttpsClientQueues {
    device_index: usize,
    cmds: &'static Queue<TlsCommand>,
    events: &'static Queue<TlsEvent>,
}

struct HttpsResolvedHost {
    device_index: usize,
    host: String,
    ip: [u8; 4],
}

/// Reusable HTTPS/1.1 JSON client for a long-lived kernel-side caller.
///
/// Its TLS command/event queues are allocated and registered lazily on the
/// first request, then reused for every subsequent request. Keep one client
/// for the lifetime of the workload instead of constructing one per request.
pub struct HttpsJsonClient {
    queues: Option<HttpsClientQueues>,
    resolved_hosts: Vec<HttpsResolvedHost>,
    tls_config: TlsClientConfig,
    roots: TlsRoots,
}

impl Default for HttpsJsonClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpsJsonClient {
    pub fn new() -> Self {
        Self {
            queues: None,
            resolved_hosts: Vec::new(),
            tls_config: TlsClientConfig::new().with_alpn_protocols(&[b"http/1.1"]),
            roots: TlsRoots::mozilla(),
        }
    }

    fn queues_for_device(&mut self, requested_device_index: usize) -> HttpsClientQueues {
        if let Some(queues) = self.queues {
            return queues;
        }

        let seq = HTTPS_FETCH_TLS_SEQ.fetch_add(1, Ordering::Relaxed);
        let owner = leak_str(format!(
            "https-json-client-{}@{}",
            seq, requested_device_index
        ));
        let cmds = Queue::new_leaked(
            leak_str(format!("{}-cmd", owner)),
            HTTPS_COMMAND_QUEUE_DEPTH,
        );
        let events = Queue::new_leaked(leak_str(format!("{}-evt", owner)), HTTPS_EVENT_QUEUE_DEPTH);
        register_tls_app_queues(owner, cmds, events);

        let queues = HttpsClientQueues {
            device_index: requested_device_index,
            cmds,
            events,
        };
        self.queues = Some(queues);
        queues
    }

    async fn resolve_host(
        &mut self,
        device_index: usize,
        host: &str,
        timeout_ms: u32,
    ) -> Result<[u8; 4], String> {
        if let Some(index) = self.resolved_hosts.iter().position(|cached| {
            cached.device_index == device_index && cached.host.eq_ignore_ascii_case(host)
        }) {
            let cached = self.resolved_hosts.remove(index);
            let ip = cached.ip;
            self.resolved_hosts.push(cached);
            return Ok(ip);
        }

        let ip = resolve_https_host(device_index, host, timeout_ms).await?;
        if self.resolved_hosts.len() >= HTTPS_RESOLVED_HOST_CACHE_MAX {
            self.resolved_hosts.remove(0);
        }
        self.resolved_hosts.push(HttpsResolvedHost {
            device_index,
            host: String::from(host),
            ip,
        });
        Ok(ip)
    }

    /// POST a JSON body and preserve both the HTTP status and bounded body.
    pub async fn post_json(
        &mut self,
        url: &str,
        body: &[u8],
        bearer: Option<&str>,
        timeout_ms: u32,
        max_bytes: usize,
    ) -> Result<HttpsJsonResponse, String> {
        self.post_json_inner(url, body, bearer, timeout_ms, max_bytes, None, Caller::Kernel)
            .await
    }

    async fn post_json_cancellable(
        &mut self,
        url: &str,
        body: &[u8],
        bearer: Option<&str>,
        timeout_ms: u32,
        max_bytes: usize,
        cancellation: &JsonPostCancellation,
        caller: Caller,
    ) -> Result<HttpsJsonResponse, String> {
        self.post_json_inner(url, body, bearer, timeout_ms, max_bytes, Some(cancellation), caller)
            .await
    }

    async fn post_json_inner(
        &mut self,
        url: &str,
        body: &[u8],
        bearer: Option<&str>,
        timeout_ms: u32,
        max_bytes: usize,
        cancellation: Option<&JsonPostCancellation>,
        caller: Caller,
    ) -> Result<HttpsJsonResponse, String> {
        if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
            return Err(String::from(HTTPS_REQUEST_CANCELLED));
        }
        let target = parse_fetch_url(url).map_err(String::from)?;
        if target.scheme != "https" {
            return Err(String::from("unsupported scheme"));
        }
        authorize_destination(caller, &target.host, target.port)?;

        let mut headers = vec![(String::from("Accept"), String::from("application/json"))];
        if let Some(token) = bearer {
            if !valid_header_value(token) {
                return Err(String::from("bad bearer token"));
            }
            headers.push((String::from("Authorization"), format!("Bearer {}", token)));
        }
        let request = HttpsRequest {
            method: "POST",
            headers_only: false,
            content_type: Some("application/json"),
            headers,
            body,
        };

        let readiness = crate::r::readiness::wait_for(
            crate::r::readiness::NET_ANY_CONFIGURED | crate::r::readiness::TLS_SOCKET_SERVICE_READY,
        );
        if let Some(cancellation) = cancellation {
            await_json_post_or_cancel(readiness, cancellation)
                .await
                .map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))?;
        } else {
            readiness.await;
        }
        if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
            return Err(String::from(HTTPS_REQUEST_CANCELLED));
        }
        let requested_device_index = NetProfile::default()
            .resolve_device_index()
            .ok_or_else(|| String::from("no nic"))?;
        let queues = self.queues_for_device(requested_device_index);
        let resolve =
            self.resolve_host(queues.device_index, target.host.as_str(), timeout_ms.max(1));
        let ip = if let Some(cancellation) = cancellation {
            await_json_post_or_cancel(resolve, cancellation)
                .await
                .map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))??
        } else {
            resolve.await?
        };
        if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
            return Err(String::from(HTTPS_REQUEST_CANCELLED));
        }
        let result = request_https_response(
            &target,
            ip,
            queues.cmds,
            queues.events,
            &request,
            &self.tls_config,
            &self.roots,
            timeout_ms.max(1),
            max_bytes,
            cancellation,
            caller,
        )
        .await;
        // The queue pair and DNS cache are reusable, but the HTTP connection
        // is not. Fence the owner on every exit so an unscoped late TLS error
        // from this request cannot be mistaken for the next one. A failed
        // fence retires only the queue owner; cached DNS data remains useful.
        if !fence_https_owner(queues.cmds).await {
            self.queues = None;
        }
        result
    }

    /// Convenience JSON POST that requires a successful (2xx) status.
    pub async fn post_json_bearer(
        &mut self,
        url: &str,
        body: &[u8],
        bearer: &str,
        timeout_ms: u32,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        success_body(
            self.post_json(url, body, Some(bearer), timeout_ms, max_bytes)
                .await?,
        )
    }
}

struct CabiHttpsJsonClientState {
    client: Option<HttpsJsonClient>,
    busy: bool,
}

static CABI_HTTPS_JSON_CLIENT: Mutex<CabiHttpsJsonClientState> =
    Mutex::new(CabiHttpsJsonClientState {
        client: None,
        busy: false,
    });

async fn take_cabi_https_json_client(
    cancellation: &JsonPostCancellation,
) -> Option<HttpsJsonClient> {
    loop {
        if cancellation.is_cancelled() {
            return None;
        }
        let acquired = {
            let mut state = CABI_HTTPS_JSON_CLIENT.lock();
            if state.busy {
                None
            } else {
                state.busy = true;
                Some(state.client.take())
            }
        };
        if let Some(client) = acquired {
            let client = client.unwrap_or_default();
            if cancellation.is_cancelled() {
                return_cabi_https_json_client(client);
                return None;
            }
            return Some(client);
        }
        if await_json_post_or_cancel(
            Timer::after(EmbassyDuration::from_millis(HTTPS_CLIENT_WAIT_MS)),
            cancellation,
        )
        .await
        .is_err()
        {
            return None;
        }
    }
}

fn return_cabi_https_json_client(client: HttpsJsonClient) {
    let mut state = CABI_HTTPS_JSON_CLIENT.lock();
    state.client = Some(client);
    state.busy = false;
}

fn request_has_header(request: &HttpsRequest<'_>, name: &str) -> bool {
    request
        .headers
        .iter()
        .any(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn valid_header_value(value: &str) -> bool {
    !value
        .bytes()
        .any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
}

fn build_http_request(target: &FetchTarget, request: &HttpsRequest<'_>) -> Result<Vec<u8>, String> {
    if target.host.is_empty()
        || !valid_header_value(target.host.as_str())
        || target.path_and_query.is_empty()
        || !valid_header_value(target.path_and_query.as_str())
        || !valid_header_name(request.method)
    {
        return Err(String::from("bad http request"));
    }

    let default_port = match target.scheme {
        "https" => 443,
        "http" => 80,
        _ => target.port,
    };
    let host_header = if target.port == default_port {
        target.host.clone()
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\n",
        request.method, target.path_and_query, host_header
    );
    if !request_has_header(request, "User-Agent") {
        req.push_str("User-Agent: ");
        req.push_str(DEFAULT_USER_AGENT);
        req.push_str("\r\n");
    }
    if !request_has_header(request, "Accept") {
        // Sites that negotiate HTML (including PeerTube) reject a wildcard
        // whose explicit HTML alternative has lower quality. Use the browser
        // ordering while retaining */* for generic assets and downloads.
        req.push_str("Accept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8\r\n");
    }
    if !request_has_header(request, "Accept-Encoding") {
        req.push_str("Accept-Encoding: identity\r\n");
    }
    if !request_has_header(request, "Connection") {
        req.push_str("Connection: close\r\n");
    }
    if let Some(content_type) = request.content_type {
        if !valid_header_value(content_type) {
            return Err(String::from("bad content type"));
        }
        if !request_has_header(request, "Content-Type") {
            req.push_str("Content-Type: ");
            req.push_str(content_type);
            req.push_str("\r\n");
        }
    }
    if (!request.body.is_empty() || request.method != "GET")
        && !request_has_header(request, "Content-Length")
    {
        req.push_str("Content-Length: ");
        req.push_str(format!("{}", request.body.len()).as_str());
        req.push_str("\r\n");
    }
    for (name, value) in &request.headers {
        if !valid_header_name(name.as_str()) || !valid_header_value(value.as_str()) {
            return Err(String::from("bad http header"));
        }
        req.push_str(name.as_str());
        req.push_str(": ");
        req.push_str(value.as_str());
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    let mut data = req.into_bytes();
    data.extend_from_slice(request.body);
    Ok(data)
}

fn parse_fetch_url(url: &str) -> Result<FetchTarget, &'static str> {
    let trimmed = url.trim();
    let (scheme, rest, default_port) = if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https", rest, 443)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http", rest, 80)
    } else {
        return Err("unsupported scheme");
    };

    let authority_end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("bad url");
    }

    let (host, port) = if let Some((host, port_text)) = authority.rsplit_once(':') {
        let port = port_text.parse::<u16>().map_err(|_| "bad port")?;
        (host, port)
    } else {
        (authority, default_port)
    };
    if host.is_empty() {
        return Err("bad host");
    }

    let mut path_and_query = if authority_end >= rest.len() {
        String::from("/")
    } else {
        let suffix = &rest[authority_end..];
        if suffix.starts_with('?') {
            format!("/{}", suffix)
        } else {
            String::from(suffix)
        }
    };
    if let Some(anchor) = path_and_query.find('#') {
        path_and_query.truncate(anchor);
    }
    if path_and_query.is_empty() {
        path_and_query.push('/');
    }

    Ok(FetchTarget {
        scheme,
        host: String::from(host),
        port,
        path_and_query,
    })
}

fn leak_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn find_http_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

fn parse_http_status(bytes: &[u8]) -> Option<u16> {
    let line_end = bytes.windows(2).position(|w| w == b"\r\n")?;
    let line = core::str::from_utf8(&bytes[..line_end]).ok()?;
    let mut parts = line.split_whitespace();
    let _http = parts.next()?;
    parts.next()?.parse::<u16>().ok()
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while matches!(bytes.first(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        bytes = &bytes[1..];
    }
    while matches!(bytes.last(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn header_value<'a>(headers: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    for line in headers.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|b| *b == b':') else {
            continue;
        };
        let key = &line[..colon];
        if key.len() == name.len()
            && key
                .iter()
                .zip(name.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == b.to_ascii_lowercase())
        {
            let mut value = &line[colon + 1..];
            while value.first() == Some(&b' ') || value.first() == Some(&b'\t') {
                value = &value[1..];
            }
            return Some(value);
        }
    }
    None
}

fn header_value_has_token(value: &[u8], token: &[u8]) -> bool {
    value.split(|b| *b == b',' || *b == b';').any(|part| {
        let part = trim_ascii(part);
        part.len() == token.len()
            && part
                .iter()
                .zip(token.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == b.to_ascii_lowercase())
    })
}

fn decode_chunked(body: &[u8], max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    // Scan framing before allocating. Incomplete TLS batches must not copy the
    // entire decoded prefix repeatedly while a large package is arriving.
    let mut decoded_len = 0usize;
    let mut offset = 0usize;
    loop {
        let Some(line_rel) = body[offset..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let line = &body[offset..offset + line_rel];
        let text = core::str::from_utf8(line.split(|b| *b == b';').next().unwrap_or(&[]))
            .map_err(|_| String::from("bad chunk size"))?;
        let size = usize::from_str_radix(text.trim(), 16).map_err(|_| String::from("bad chunk size"))?;
        offset += line_rel + 2;
        if size == 0 {
            let tail = &body[offset..];
            if !tail.starts_with(b"\r\n") && !tail.windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(None);
            }
            break;
        }
        if size > max_bytes.saturating_sub(decoded_len) {
            return Err(String::from("too large chunked body"));
        }
        let end = offset.checked_add(size).and_then(|end| end.checked_add(2))
            .ok_or_else(|| String::from("bad chunk size"))?;
        if end > body.len() { return Ok(None); }
        if &body[end - 2..end] != b"\r\n" { return Err(String::from("bad chunk delimiter")); }
        decoded_len += size;
        offset = end;
    }

    let mut out = Vec::new();
    out.try_reserve_exact(decoded_len).map_err(|_| String::from("response allocation failed"))?;
    offset = 0;
    loop {
        let line_rel = body[offset..].windows(2).position(|w| w == b"\r\n")
            .ok_or_else(|| String::from("bad chunk size"))?;
        let line = &body[offset..offset + line_rel];
        let text = core::str::from_utf8(line.split(|b| *b == b';').next().unwrap_or(&[]))
            .map_err(|_| String::from("bad chunk size"))?;
        let size = usize::from_str_radix(text.trim(), 16).map_err(|_| String::from("bad chunk size"))?;
        offset += line_rel + 2;
        if size == 0 { return Ok(Some(out)); }
        out.extend_from_slice(&body[offset..offset + size]);
        offset += size + 2;
    }
}

/// Headers plus a separate finite framing allowance. This is not an increase
/// to the decoded-body cap: very fragmented transfer encodings can exceed the
/// transport budget even when their decoded bytes would fit.
fn response_transport_limit(max_bytes: usize) -> usize {
    let framing = (max_bytes / 128).min(1024 * 1024);
    max_bytes.saturating_add(HTTPS_RESPONSE_OVERHEAD_MAX).saturating_add(framing)
}

fn final_response_bytes(mut response: &[u8]) -> Result<&[u8], String> {
    while let Some(end) = find_http_header_end(response) {
        let status = parse_http_status(response).ok_or_else(|| String::from("bad status"))?;
        if status == 101 {
            return Err(String::from("unsupported protocol upgrade"));
        }
        if !(100..200).contains(&status) {
            break;
        }
        response = &response[end..];
    }
    Ok(response)
}

fn bad_response_message(response: &[u8]) -> String {
    let preview_len = response.len().min(24);
    let mut preview = String::new();
    for (idx, byte) in response[..preview_len].iter().copied().enumerate() {
        if idx != 0 {
            preview.push(' ');
        }
        preview.push_str(format!("{:02X}", byte).as_str());
    }
    if response.len() > preview_len {
        preview.push_str(" ...");
    }
    if preview.is_empty() {
        preview.push_str("<empty>");
    }
    format!("bad response len={} first={}", response.len(), preview)
}

fn complete_http_response(
    response: &[u8],
    max_bytes: usize,
) -> Result<Option<HttpsJsonResponse>, String> {
    let response = final_response_bytes(response)?;
    let Some(hdr_end) = find_http_header_end(response) else {
        return Ok(None);
    };
    let status = parse_http_status(response).ok_or_else(|| String::from("bad status"))?;

    let headers = &response[..hdr_end];
    let body = &response[hdr_end..];
    let location = header_value(headers, b"location")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let retry_after = header_value(headers, b"retry-after")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let date = header_value(headers, b"date")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_encoding = header_value(headers, b"content-encoding")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_type = header_value(headers, b"content-type")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_disposition = header_value(headers, b"content-disposition")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_range = header_value(headers, b"content-range")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let etag = header_value(headers, b"etag")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let last_modified = header_value(headers, b"last-modified")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    if let Some(te) = header_value(headers, b"transfer-encoding")
        && header_value_has_token(te, b"chunked")
    {
        return Ok(
            decode_chunked(body, max_bytes)?.map(|body| HttpsJsonResponse {
                status,
                body,
                location,
                content_encoding,
                content_type,
                content_disposition,
                content_range,
                etag,
                last_modified,
                retry_after,
                date,
            }),
        );
    }

    if let Some(len_text) = header_value(headers, b"content-length")
        && let Ok(len) = core::str::from_utf8(trim_ascii(len_text))
            .unwrap_or("")
            .parse::<usize>()
    {
        if len > max_bytes {
            return Err(format!(
                "too large content_length={} max={}",
                len, max_bytes
            ));
        }
        if body.len() < len {
            return Ok(None);
        }
        let mut decoded = Vec::new();
        decoded.try_reserve_exact(len).map_err(|_| String::from("response allocation failed"))?;
        decoded.extend_from_slice(&body[..len]);
        return Ok(Some(HttpsJsonResponse {
            status,
            location,
            content_encoding,
            content_type,
            content_disposition,
            content_range,
            etag,
            last_modified,
            retry_after,
            date,
            body: decoded,
        }));
    }

    Ok(None)
}

fn complete_http_head_response(response: &[u8]) -> Result<Option<HttpsJsonResponse>, String> {
    let response = final_response_bytes(response)?;
    let Some(header_end) = find_http_header_end(response) else {
        return Ok(None);
    };
    let status = parse_http_status(response).ok_or_else(|| String::from("bad status"))?;
    let headers = &response[..header_end];
    let location = header_value(headers, b"location")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let retry_after = header_value(headers, b"retry-after")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let date = header_value(headers, b"date")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_encoding = header_value(headers, b"content-encoding")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_type = header_value(headers, b"content-type")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_disposition = header_value(headers, b"content-disposition")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_range = header_value(headers, b"content-range")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let etag = header_value(headers, b"etag")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let last_modified = header_value(headers, b"last-modified")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    // HEAD responses carry representation Content-Length metadata but never a
    // body. Stop at the header terminator instead of waiting for that length.
    Ok(Some(HttpsJsonResponse {
        status,
        body: Vec::new(),
        location,
        content_encoding,
        content_type,
        content_disposition,
        content_range,
        etag,
        last_modified,
        retry_after,
        date,
    }))
}

fn append_head_response_headers(
    response: &mut Vec<u8>,
    data: &[u8],
) -> Result<Option<HttpsJsonResponse>, String> {
    let room = HTTPS_PROBE_HEADER_MAX.saturating_sub(response.len());
    let take = data.len().min(room);
    response.extend_from_slice(&data[..take]);
    if let Some(parsed) = complete_http_head_response(response.as_slice())? {
        let final_response = final_response_bytes(response.as_slice())?;
        let header_end = find_http_header_end(final_response)
            .ok_or_else(|| String::from("bad response headers"))?;
        let prefix_len = response.len() - final_response.len();
        response.truncate(prefix_len + header_end);
        return Ok(Some(parsed));
    }
    if take != data.len() || response.len() >= HTTPS_PROBE_HEADER_MAX {
        return Err(String::from("too large response headers"));
    }
    Ok(None)
}

fn http_response_from_bytes(
    response: &[u8],
    max_bytes: usize,
) -> Result<HttpsJsonResponse, String> {
    if let Some(response) = complete_http_response(response, max_bytes)? {
        return Ok(response);
    }

    let response = final_response_bytes(response)?;
    let hdr_end = find_http_header_end(response).ok_or_else(|| bad_response_message(response))?;
    let status = parse_http_status(response).ok_or_else(|| String::from("bad status"))?;

    let headers = &response[..hdr_end];
    let body = &response[hdr_end..];
    let location = header_value(headers, b"location")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let retry_after = header_value(headers, b"retry-after")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let date = header_value(headers, b"date")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_encoding = header_value(headers, b"content-encoding")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_type = header_value(headers, b"content-type")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_disposition = header_value(headers, b"content-disposition")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let content_range = header_value(headers, b"content-range")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let etag = header_value(headers, b"etag")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    let last_modified = header_value(headers, b"last-modified")
        .and_then(|value| core::str::from_utf8(trim_ascii(value)).ok())
        .map(String::from);
    if let Some(te) = header_value(headers, b"transfer-encoding")
        && header_value_has_token(te, b"chunked")
    {
        let body =
            decode_chunked(body, max_bytes)?.ok_or_else(|| String::from("bad chunked body"))?;
        return Ok(HttpsJsonResponse {
            status,
            body,
            location,
            content_encoding,
            content_type,
            content_disposition,
            content_range,
            etag,
            last_modified,
            retry_after,
            date,
        });
    }

    if let Some(len_text) = header_value(headers, b"content-length")
        && let Ok(len) = core::str::from_utf8(trim_ascii(len_text))
            .unwrap_or("")
            .parse::<usize>()
    {
        if len > max_bytes {
            return Err(format!(
                "too large content_length={} max={}",
                len, max_bytes
            ));
        }
        if body.len() < len {
            return Err(format!(
                "incomplete body received={} expected={}",
                body.len(),
                len
            ));
        }
        let mut decoded = Vec::new();
        decoded.try_reserve_exact(len).map_err(|_| String::from("response allocation failed"))?;
        decoded.extend_from_slice(&body[..len]);
        return Ok(HttpsJsonResponse {
            status,
            location,
            content_encoding,
            content_type,
            content_disposition,
            content_range,
            etag,
            last_modified,
            retry_after,
            date,
            body: decoded,
        });
    }

    if body.len() > max_bytes {
        return Err(String::from("too large"));
    }
    let mut decoded = Vec::new();
    decoded.try_reserve_exact(body.len()).map_err(|_| String::from("response allocation failed"))?;
    decoded.extend_from_slice(body);
    Ok(HttpsJsonResponse {
        status,
        location,
        content_encoding,
        content_type,
        content_disposition,
        content_range,
        etag,
        last_modified,
        retry_after,
        date,
        body: decoded,
    })
}

fn decode_response_content(
    mut response: HttpsJsonResponse,
    max_bytes: usize,
) -> Result<HttpsJsonResponse, String> {
    response.body = crate::r::net::http_content::decode(
        response.content_encoding.as_deref(),
        response.body,
        max_bytes,
    )?;
    Ok(response)
}

fn success_body(response: HttpsJsonResponse) -> Result<Vec<u8>, String> {
    if (200..300).contains(&response.status) {
        Ok(response.body)
    } else {
        Err(format!("http status {}", response.status))
    }
}

async fn fetch_https_bytes(
    target: &FetchTarget,
    timeout_ms: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    fetch_https_bytes_with_policy(target, timeout_ms, max_bytes, false).await
}

async fn fetch_https_bytes_with_policy(
    target: &FetchTarget,
    timeout_ms: u32,
    max_bytes: usize,
    happy_eyeballs: bool,
) -> Result<Vec<u8>, String> {
    fetch_https_bytes_with_context(target, timeout_ms, max_bytes, happy_eyeballs, None).await
}

async fn fetch_https_bytes_with_context(
    target: &FetchTarget,
    timeout_ms: u32,
    max_bytes: usize,
    happy_eyeballs: bool,
    referrer: Option<&str>,
) -> Result<Vec<u8>, String> {
    fetch_https_response_bytes_with_context(target, timeout_ms, max_bytes, happy_eyeballs, referrer, Caller::Kernel)
        .await
        .map(|response| response.body)
}

/// Transport URL and bytes from the same completed GET, after redirects.
pub(crate) struct FetchedBytes {
    pub(crate) final_url: String,
    pub(crate) body: Vec<u8>,
}

async fn fetch_https_response_bytes_with_context(
    target: &FetchTarget,
    timeout_ms: u32,
    max_bytes: usize,
    happy_eyeballs: bool,
    referrer: Option<&str>,
    caller: Caller,
) -> Result<FetchedBytes, String> {
    fetch_https_response_bytes_with_cancellation(
        target,
        timeout_ms,
        max_bytes,
        happy_eyeballs,
        referrer,
        None,
        caller,
    )
    .await
}

async fn fetch_https_response_bytes_with_cancellation(
    target: &FetchTarget,
    timeout_ms: u32,
    max_bytes: usize,
    happy_eyeballs: bool,
    referrer: Option<&str>,
    cancellation: Option<&JsonPostCancellation>,
    caller: Caller,
) -> Result<FetchedBytes, String> {
    let mut request = HttpsRequest {
        method: "GET",
        headers_only: false,
        content_type: None,
        headers: Vec::new(),
        body: &[],
    };
    let mut current = fetch_target_url(target);
    let deadline = Instant::now() + EmbassyDuration::from_millis(timeout_ms as u64);
    let mut seen = alloc::collections::BTreeSet::new();
    for hop in 0..=10 {
        if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
            return Err(String::from(HTTPS_REQUEST_CANCELLED));
        }
        if !seen.insert(current.clone()) {
            return Err(String::from("redirect loop"));
        }
        let target = if referrer.is_some() {
            checked_media_target(&current)?
        } else {
            parse_fetch_url(&current).map_err(String::from)?
        };
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        if remaining == 0 {
            return Err(String::from("timeout"));
        }
        if target.scheme != "https" {
            return Err(String::from("https redirect to insecure scheme"));
        }
        request
            .headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("Referer"));
        if let Some(value) = media_referrer_for_target(referrer, &target)? {
            request.headers.push((String::from("Referer"), value));
        }
        let first = async {
            if happy_eyeballs && hop == 0 {
                request_https_happy_eyeballs(
                    &target,
                    &request,
                    remaining.min(u32::MAX as u64) as u32,
                    max_bytes,
                    cancellation,
                    caller,
                )
                .await
            } else {
                request_https_response_once_cancellable(
                    &target,
                    &request,
                    remaining.min(u32::MAX as u64) as u32,
                    max_bytes,
                    cancellation,
                    caller,
                )
                .await
            }
        };
        let response = match first.await {
            Err(err) if err.starts_with("bad response len=0 ") => {
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis();
                if remaining == 0 {
                    return Err(String::from("timeout"));
                }
                crate::log_info!(target: "net"; "https-fetch: retry empty connection host={}\n", target.host);
                request_https_response_once_cancellable(
                    &target,
                    &request,
                    remaining.min(u32::MAX as u64) as u32,
                    max_bytes,
                    cancellation,
                    caller,
                )
                .await?
            }
            result => result?,
        };
        if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
            return Err(String::from(HTTPS_REQUEST_CANCELLED));
        }
        if crate::log_os::flags::HTTP_FETCH_DIAG_PROFILE_ENABLED {
            crate::log_info!(target: "net"; "https-fetch: response host={} status={} bytes={} hop={}\n", target.host, response.status, response.body.len(), hop);
        }
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            if hop == 10 {
                return Err(String::from("too many redirects"));
            }
            let location = response
                .location
                .ok_or_else(|| String::from("redirect missing location"))?;
            current = resolve_fetch_redirect(&target, &location)?;
        } else {
            return success_body(response).map(|body| FetchedBytes { final_url: current, body });
        }
    }
    Err(String::from("too many redirects"))
}

fn fetch_target_url(target: &FetchTarget) -> String {
    format!(
        "{}://{}:{}{}",
        target.scheme, target.host, target.port, target.path_and_query
    )
}

pub(crate) fn resolve_http_location(url: &str, location: &str) -> Result<String, String> {
    resolve_fetch_redirect(&parse_fetch_url(url).map_err(String::from)?, location)
}

fn resolve_fetch_redirect(target: &FetchTarget, location: &str) -> Result<String, String> {
    let location = location.trim();
    if !valid_header_value(location) || location.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(String::from("bad redirect location"));
    }
    let location = location.split('#').next().unwrap_or("");
    if location.starts_with("https://") || location.starts_with("http://") {
        parse_fetch_url(location).map_err(String::from)?;
        return Ok(String::from(location));
    }
    if location.starts_with("//") {
        return Ok(format!("{}:{}", target.scheme, location));
    }
    if location.split('/').next().unwrap_or("").contains(':') {
        return Err(String::from("unsupported redirect scheme"));
    }
    let base_path = target.path_and_query.split('?').next().unwrap_or("/");
    let path = if location.is_empty() {
        target.path_and_query.clone()
    } else if location.starts_with('?') {
        format!("{}{}", base_path, location)
    } else if location.starts_with('/') {
        String::from(location)
    } else {
        let directory = base_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        format!("{}/{}", directory, location)
    };
    let (path, query) = path
        .split_once('?')
        .map(|(p, q)| (p, Some(q)))
        .unwrap_or((&path, None));
    let mut segments = Vec::new();
    for segment in path.split('/').skip(1) {
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    let mut normalized = format!("/{}", segments.join("/"));
    if (path.ends_with("/.") || path.ends_with("/..")) && !normalized.ends_with('/') {
        normalized.push('/');
    }
    if let Some(query) = query {
        normalized.push('?');
        normalized.push_str(query);
    }
    Ok(format!(
        "{}://{}:{}{}",
        target.scheme, target.host, target.port, normalized
    ))
}

async fn request_https_bytes(
    target: &FetchTarget,
    request: &HttpsRequest<'_>,
    timeout_ms: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    success_body(request_https_response_once(target, request, timeout_ms, max_bytes).await?)
}

async fn request_https_response_once(
    target: &FetchTarget,
    request: &HttpsRequest<'_>,
    timeout_ms: u32,
    max_bytes: usize,
) -> Result<HttpsJsonResponse, String> {
    request_https_response_once_cancellable(target, request, timeout_ms, max_bytes, None, Caller::Kernel).await
}

async fn request_https_response_once_cancellable(
    target: &FetchTarget,
    request: &HttpsRequest<'_>,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Option<&JsonPostCancellation>,
    caller: Caller,
) -> Result<HttpsJsonResponse, String> {
    authorize_destination(caller, &target.host, target.port)?;
    let started = Instant::now();
    let readiness = crate::r::readiness::wait_for(
        crate::r::readiness::NET_ANY_CONFIGURED | crate::r::readiness::TLS_SOCKET_SERVICE_READY,
    );
    if let Some(cancellation) = cancellation {
        await_json_post_or_cancel(readiness, cancellation)
            .await
            .map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))?;
    } else {
        readiness.await;
    }

    let ready_ms = Instant::now().saturating_duration_since(started).as_millis();
    let device_index = NetProfile::default()
        .resolve_device_index()
        .ok_or_else(|| String::from("no nic"))?;
    let resolve = resolve_https_host(device_index, target.host.as_str(), timeout_ms);
    let ip = if let Some(cancellation) = cancellation {
        await_json_post_or_cancel(resolve, cancellation)
            .await
            .map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))??
    } else {
        resolve.await?
    };
    let resolved_ms = Instant::now().saturating_duration_since(started).as_millis();

    let seq = HTTPS_FETCH_TLS_SEQ.fetch_add(1, Ordering::Relaxed);
    if crate::log_os::flags::HTTP_FETCH_DIAG_PROFILE_ENABLED {
        crate::log_important!(target: "net"; "download-http: {}\n", serde_json::json!({
            "schema":"download_http_v1", "event":"connect", "connection":seq,
            "url":download_diagnostics::public_url(&fetch_target_url(target)),
            "device":device_index, "family":"ipv4", "peer":ip, "port":target.port,
            "ready_ms":ready_ms, "dns_ms":resolved_ms.saturating_sub(ready_ms),
            "timeout_ms":timeout_ms,
        }));
    }
    let owner = leak_str(format!("https-fetch-{}@{}", seq, device_index));
    let cmds = Queue::new_leaked(
        leak_str(format!("{}-cmd", owner)),
        HTTPS_COMMAND_QUEUE_DEPTH,
    );
    let events = Queue::new_leaked(leak_str(format!("{}-evt", owner)), HTTPS_EVENT_QUEUE_DEPTH);
    register_tls_app_queues(owner, cmds, events);
    let tls_config = TlsClientConfig::new().with_alpn_protocols(&[b"http/1.1"]);
    let roots = TlsRoots::mozilla();

    let result = request_https_response(
        target,
        ip,
        cmds,
        events,
        request,
        &tls_config,
        &roots,
        timeout_ms,
        max_bytes,
        cancellation,
        caller,
    )
    .await;
    let _ = fence_https_owner(cmds).await;
    if crate::log_os::flags::HTTP_FETCH_DIAG_PROFILE_ENABLED {
        crate::log_important!(target: "net"; "download-http: {}\n", serde_json::json!({
            "schema":"download_http_v1", "event":"complete", "connection":seq,
            "url":download_diagnostics::public_url(&fetch_target_url(target)),
            "elapsed_ms":Instant::now().saturating_duration_since(started).as_millis(),
            "status":result.as_ref().ok().map(|r|r.status), "error":result.as_ref().err(),
        }));
    }
    if let Err(err) = &result {
        crate::log_warn!(target: "net"; "https-fetch: failed host={} reason={}\n", target.host, err);
    }
    result
}

async fn resolve_https_host(
    device_index: usize,
    host: &str,
    timeout_ms: u32,
) -> Result<[u8; 4], String> {
    crate::r::net::dns::resolve_ipv4_for_device(
        device_index,
        host,
        crate::r::net::dns::DnsConfig::for_device(device_index)
            .with_timeout_ms((timeout_ms as u64).min(5_000)),
    )
    .await
    .map_err(|err| format!("dns {:?}", err))
}

async fn fence_https_owner(cmds: &'static Queue<TlsCommand>) -> bool {
    trueos_time::with_timeout(
        EmbassyDuration::from_millis(HTTPS_CLIENT_FENCE_TIMEOUT_MS),
        async {
            let completion = Arc::new(TlsCancelCompletion::new());
            let mut command = TlsCommand::CancelOwner {
                completion: completion.clone(),
            };
            loop {
                match cmds.try_push(command) {
                    Ok(()) => break,
                    Err(returned) => {
                        command = returned;
                        Timer::after(EmbassyDuration::from_millis(HTTPS_CLIENT_WAIT_MS)).await;
                    }
                }
            }
            completion.wait().await;
        },
    )
    .await
    .is_ok()
}

async fn request_https_response(
    target: &FetchTarget,
    ip: [u8; 4],
    cmds: &'static Queue<TlsCommand>,
    events: &'static Queue<TlsEvent>,
    request: &HttpsRequest<'_>,
    tls_config: &TlsClientConfig,
    roots: &TlsRoots,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Option<&JsonPostCancellation>,
    caller: Caller,
) -> Result<HttpsJsonResponse, String> {
    request_https_response_preconnected(
        target,
        ip,
        cmds,
        events,
        request,
        tls_config,
        roots,
        timeout_ms,
        max_bytes,
        cancellation,
        None,
        caller,
    )
    .await
}

fn log_download_response(
    target: &FetchTarget,
    ip: [u8; 4],
    request: &HttpsRequest<'_>,
    raw: &[u8],
    response: &HttpsJsonResponse,
    started: Instant,
    handshake_ms: Option<u64>,
    first_data_ms: Option<u64>,
) {
    if !crate::log_os::flags::HTTP_FETCH_DIAG_PROFILE_ENABLED
        || !matches!(request.method, "GET" | "HEAD")
        || request_has_header(request, "Authorization")
    {
        return;
    }
    let user_agent = request.headers.iter().find(|(k,_)|k.eq_ignore_ascii_case("User-Agent"))
        .map(|(_,v)|v.as_str()).unwrap_or(DEFAULT_USER_AGENT);
    let peer = if ip == [0; 4] { String::from("preconnected") }
        else { format!("{}.{}.{}.{}",ip[0],ip[1],ip[2],ip[3]) };
    let record = download_diagnostics::response(
        &fetch_target_url(target), request.method, Some(user_agent), &peer,
        final_response_bytes(raw).unwrap_or(raw), response.status, &response.body,
        Instant::now().saturating_duration_since(started).as_millis(), handshake_ms, first_data_ms,
    );
    crate::log_important!(target: "net"; "download-http: {}\n", record);
}

async fn request_https_response_preconnected(
    target: &FetchTarget,
    ip: [u8; 4],
    cmds: &'static Queue<TlsCommand>,
    events: &'static Queue<TlsEvent>,
    request: &HttpsRequest<'_>,
    tls_config: &TlsClientConfig,
    roots: &TlsRoots,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Option<&JsonPostCancellation>,
    connected: Option<vnet::NetHandle>,
    caller: Caller,
) -> Result<HttpsJsonResponse, String> {
    request_https_response_exchange(
        target, ip, cmds, events, request, tls_config, roots, timeout_ms,
        max_bytes, cancellation, connected, None, caller,
    ).await
}

// Retain only an exact, length-delimited HTTP/1.1 response. Chunked and
// close-delimited responses still work through the existing parser, but close
// their connection so trailing bytes cannot become the next range's headers.
fn media_response_allows_reuse(response: &[u8]) -> bool {
    let Ok(response) = final_response_bytes(response) else { return false; };
    let Some(end) = find_http_header_end(response) else { return false; };
    let headers = &response[..end];
    if !headers.starts_with(b"HTTP/1.1 ") { return false; }
    let mut length = None;
    for line in headers.split(|byte| *byte == b'\n').skip(1) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() { continue; }
        // Obsolete folding and ambiguous length framing are never eligible
        // for persistence, even if the ordinary response parser accepts them.
        if matches!(line.first(), Some(b' ' | b'\t')) { return false; }
        let Some(colon) = line.iter().position(|byte| *byte == b':') else { return false; };
        let (name, value) = (&line[..colon], &line[colon + 1..]);
        if name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"connection") && header_value_has_token(value, b"close")
        {
            return false;
        }
        if name.eq_ignore_ascii_case(b"content-length") {
            if length.is_some() { return false; }
            let Some(parsed) = core::str::from_utf8(trim_ascii(value)).ok()
                .and_then(|value| value.parse::<usize>().ok()) else { return false; };
            length = Some(parsed);
        }
    }
    length.is_some_and(|length| response.len() - end == length)
}

async fn request_https_response_exchange(
    target: &FetchTarget,
    ip: [u8; 4],
    cmds: &'static Queue<TlsCommand>,
    events: &'static Queue<TlsEvent>,
    request: &HttpsRequest<'_>,
    tls_config: &TlsClientConfig,
    roots: &TlsRoots,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Option<&JsonPostCancellation>,
    connected: Option<vnet::NetHandle>,
    mut retained: Option<&mut Option<vnet::NetHandle>>,
    caller: Caller,
) -> Result<HttpsJsonResponse, String> {
    let started = Instant::now();
    let event_driven = retained.is_some();
    let mut handshake_ms = connected.map(|_|0);
    let mut first_data_ms = None;
    let request_data = build_http_request(target, request)?;

    if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
        return Err(String::from(HTTPS_REQUEST_CANCELLED));
    }

    // A reusable client can have a final Closed event left over after it has
    // already consumed a complete length-delimited response. No connection is
    // active for this client here, so discard such stale events before opening.
    if connected.is_none() {
        authorize_peer(caller, core::net::Ipv4Addr::from(ip), target.port)?;
        let _ = events.drain(HTTPS_EVENT_QUEUE_DEPTH);
        cmds.push(TlsCommand::OpenTcpConnect {
            caller,
            remote: vnet::EndpointV4 {
                addr: ip,
                port: target.port,
            },
            server_name: target.host.clone(),
            cfg: tls_config.clone(),
            roots: roots.clone(),
            timeouts: TlsTimeouts {
                connect_ms: timeout_ms,
                tls_ms: timeout_ms,
                idle_ms: timeout_ms,
            },
        })
        .map_err(|_| String::from("tls queue full"))?;
    }

    if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
        return Err(String::from(HTTPS_REQUEST_CANCELLED));
    }

    let deadline = Instant::now() + EmbassyDuration::from_millis(timeout_ms as u64);
    let mut tls_handle = connected;
    let mut sent_request = connected.is_some();
    if let Some(handle) = connected {
        cmds.push(TlsCommand::Send {
            handle,
            data: request_data.clone(),
        })
        .map_err(|_| String::from("tls send queue full"))?;
    }
    let mut response = Vec::new();

    loop {
        if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
            return Err(String::from(HTTPS_REQUEST_CANCELLED));
        }
        let observed = events.change_generation();
        let drained = events.drain(HTTPS_EVENT_DRAIN_MAX);
        let drained_any = !drained.is_empty();
        // A server can send its final bytes and close in the same drain. Do
        // not retain a handle whose terminal event would otherwise be dropped
        // when the complete Data response returns below.
        let terminal_in_batch = drained.iter().any(|event| matches!(event,
            TlsEvent::Closed { .. } | TlsEvent::Error { .. } | TlsEvent::TlsError { .. }
        ));
        for ev in drained {
            if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
                return Err(String::from(HTTPS_REQUEST_CANCELLED));
            }
            match ev {
                TlsEvent::Opened { handle } => tls_handle = Some(handle),
                TlsEvent::Connected { handle } => {
                    if tls_handle.is_none() {
                        tls_handle = Some(handle);
                    }
                    if tls_handle != Some(handle) || sent_request {
                        continue;
                    }
                    handshake_ms = Some(Instant::now().saturating_duration_since(started).as_millis());
                    if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
                        return Err(String::from(HTTPS_REQUEST_CANCELLED));
                    }
                    cmds.push(TlsCommand::Send {
                        handle,
                        data: request_data.clone(),
                    })
                    .map_err(|_| String::from("tls send queue full"))?;
                    sent_request = true;
                }
                TlsEvent::Data { handle, data } => {
                    if tls_handle != Some(handle) {
                        continue;
                    }
                    first_data_ms.get_or_insert_with(||Instant::now().saturating_duration_since(started).as_millis());
                    if request.headers_only || request.method == "HEAD" {
                        match append_head_response_headers(&mut response, data.as_slice()) {
                            Ok(Some(parsed)) => {
                                log_download_response(target,ip,request,&response,&parsed,started,handshake_ms,first_data_ms);
                                let _ = cmds.push(TlsCommand::Close { handle });
                                return Ok(parsed);
                            }
                            Ok(None) => {}
                            Err(err) => {
                                let _ = cmds.push(TlsCommand::Close { handle });
                                return Err(err);
                            }
                        }
                        continue;
                    }
                    if response.len().saturating_add(data.len())
                        > response_transport_limit(max_bytes)
                    {
                        let _ = cmds.push(TlsCommand::Close { handle });
                        return Err(format!(
                            "too large response framing received={} next={} max={}",
                            response.len(),
                            data.len(),
                            max_bytes
                        ));
                    }
                    response.try_reserve(data.len()).map_err(|_| String::from("response allocation failed"))?;
                    response.extend_from_slice(data.as_slice());
                    match complete_http_response(response.as_slice(), max_bytes) {
                        Ok(Some(parsed)) => {
                            log_download_response(target,ip,request,&response,&parsed,started,handshake_ms,first_data_ms);
                            let decoded = decode_response_content(parsed, max_bytes);
                            if decoded.is_ok() && !terminal_in_batch
                                && media_response_allows_reuse(&response)
                                && let Some(retained) = retained.as_deref_mut()
                            {
                                *retained = Some(handle);
                            } else {
                                let _ = cmds.push(TlsCommand::Close { handle });
                            }
                            return decoded;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let _ = cmds.push(TlsCommand::Close { handle });
                            return Err(err);
                        }
                    }
                }
                TlsEvent::Closed { handle } => {
                    if tls_handle == Some(handle) {
                        if (request.headers_only || request.method == "HEAD") && response.is_empty() {
                            return Err(format!("{} {}: connection closed {}; no HTTP headers", request.method, target.host,
                                if sent_request { "after submitting request" } else { "before TLS handshake completed" }));
                        }
                        if request.headers_only || request.method == "HEAD" {
                            let parsed = complete_http_head_response(response.as_slice())?
                                .ok_or_else(|| bad_response_message(response.as_slice()))?;
                            log_download_response(target,ip,request,&response,&parsed,started,handshake_ms,first_data_ms);
                            return Ok(parsed);
                        }
                        let parsed = http_response_from_bytes(response.as_slice(), max_bytes)?;
                        log_download_response(target,ip,request,&response,&parsed,started,handshake_ms,first_data_ms);
                        return decode_response_content(parsed,max_bytes);
                    }
                }
                TlsEvent::Error { msg } => {
                    if let Some(handle) = tls_handle {
                        let _ = cmds.push(TlsCommand::Close { handle });
                    }
                    return Err(String::from(msg));
                }
                TlsEvent::TlsError { err } => {
                    if let Some(handle) = tls_handle {
                        let _ = cmds.push(TlsCommand::Close { handle });
                    }
                    return Err(format!("tls {:?}", err));
                }
            }
        }

        if Instant::now() >= deadline {
            if let Some(handle) = tls_handle {
                let _ = cmds.push(TlsCommand::Close { handle });
            }
            return Err(format!(
                "timeout phase={} received={}",
                if sent_request {
                    "response"
                } else {
                    "handshake"
                },
                response.len()
            ));
        }
        // TLS publishes queue changes. Sleeping a fixed 100 ms here delayed
        // every handshake/data turn on the media path even with bytes ready.
        let sleep = async {
            if drained_any {
                Timer::after(EmbassyDuration::from_micros(0)).await;
                return;
            }
            if !event_driven {
                Timer::after(EmbassyDuration::from_millis(HTTPS_IDLE_SLEEP_MS)).await;
                return;
            }
            let changed = events.wait_change_after(observed);
            let timeout = Timer::at(deadline);
            let mut changed = core::pin::pin!(changed);
            let mut timeout = core::pin::pin!(timeout);
            core::future::poll_fn(|cx| {
                if timeout.as_mut().poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    changed.as_mut().poll(cx)
                }
            }).await;
        };
        if let Some(cancellation) = cancellation {
            if await_json_post_or_cancel(sleep, cancellation)
                .await
                .is_err()
            {
                return Err(String::from(HTTPS_REQUEST_CANCELLED));
            }
        } else {
            sleep.await;
        }
    }
}

pub async fn get_bytes_shared(
    url: &str,
    timeout_ms: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    get_bytes_response_shared(url, timeout_ms, max_bytes).await.map(|response| response.body)
}

pub(crate) async fn get_bytes_response_shared(
    url: &str,
    timeout_ms: u32,
    max_bytes: usize,
) -> Result<FetchedBytes, String> {
    get_bytes_response_for_caller(url, timeout_ms, max_bytes, Caller::Kernel).await
}

pub(crate) async fn get_bytes_response_for_caller(
    url: &str,
    timeout_ms: u32,
    max_bytes: usize,
    caller: Caller,
) -> Result<FetchedBytes, String> {
    get_bytes_response_for_caller_cancellable(url, timeout_ms, max_bytes, None, caller).await
}

async fn get_bytes_response_for_caller_cancellable(
    url: &str,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Option<&JsonPostCancellation>,
    caller: Caller,
) -> Result<FetchedBytes, String> {
    if cancellation.is_some_and(JsonPostCancellation::is_cancelled) {
        return Err(String::from(HTTPS_REQUEST_CANCELLED));
    }
    let target = parse_fetch_url(url).map_err(String::from)?;
    match target.scheme {
        "http" => {
            let fetch = crate::surfer::html_shack::fetch_bytes_via_pool_for_caller(
                String::from(url),
                timeout_ms as u64,
                max_bytes,
                caller,
            );
            let fetched = if let Some(cancellation) = cancellation {
                await_json_post_or_cancel(fetch, cancellation)
                    .await
                    .map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))?
            } else {
                fetch.await
            };
            fetched.map(|fetch| FetchedBytes { final_url: fetch.url, body: fetch.bytes })
        }
        "https" => fetch_https_response_bytes_with_cancellation(
            &target,
            timeout_ms.max(1),
            max_bytes,
            false,
            None,
            cancellation,
            caller,
        )
        .await,
        _ => Err(String::from("unsupported scheme")),
    }
}

// A server can close HEAD without sending any status. One GET-headers attempt
// is safe for this read-only probe; both attempts share the caller's deadline.
async fn probe_head_or_get<F, Fut>(mut send: F) -> Result<HttpsJsonResponse, String>
where
    F: FnMut(bool) -> Fut,
    Fut: core::future::Future<Output = Result<HttpsJsonResponse, String>>,
{
    match send(false).await {
        Ok(response) if !matches!(response.status, 405 | 501) => Ok(response),
        head => send(true).await.map_err(|get_error| {
            let head_error = match head {
                Err(error) => error,
                Ok(response) => format!("http status {}", response.status),
            };
            format!("HEAD: {head_error}; GET headers: {get_error}")
        }),
    }
}

/// Fetch only HTTPS response headers for a browser navigation probe. The
/// request follows the same bounded redirect policy as the pooled byte fetch
/// and returns without waiting for or reading any response body.
pub(crate) async fn probe_navigation_headers_shared(
    url: &str,
    timeout_ms: u32,
    caller: Caller,
) -> Result<HttpsJsonResponse, String> {
    let headers = vec![
        (String::from("Accept"), String::from("text/html,*/*;q=0.8")),
        (String::from("Accept-Encoding"), String::from("identity")),
        (
            String::from("User-Agent"),
            String::from("TRUEOS/html_shack"),
        ),
    ];
    let head_request = HttpsRequest {
        method: "HEAD",
        headers_only: true,
        content_type: None,
        headers: headers.clone(),
        body: &[],
    };
    let get_request = HttpsRequest {
        method: "GET",
        headers_only: true,
        content_type: None,
        headers,
        body: &[],
    };
    let mut current = String::from(url);
    let deadline = Instant::now() + EmbassyDuration::from_millis(timeout_ms.max(1) as u64);
    let mut seen = alloc::collections::BTreeSet::new();
    for hop in 0..=10 {
        if !seen.insert(current.clone()) {
            return Err(String::from("redirect loop"));
        }
        let target = parse_fetch_url(&current).map_err(String::from)?;
        if target.scheme != "https" {
            return Err(String::from("unsupported scheme"));
        }
        let response = probe_head_or_get(|use_get| {
            let target = &target;
            let head_request = &head_request;
            let get_request = &get_request;
            async move {
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis();
                if remaining == 0 {
                    return Err(String::from("timeout"));
                }
                if use_get {
                    crate::log_info!(target: "net"; "hull-navigation: retry with GET headers host={}\n", target.host);
                }
                request_https_happy_eyeballs(
                    target,
                    if use_get { get_request } else { head_request },
                    remaining.min(u32::MAX as u64) as u32,
                    0,
                    None,
                    caller,
                )
                .await
            }
        })
        .await?;
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            if hop == 10 {
                return Err(String::from("too many redirects"));
            }
            let location = response
                .location
                .ok_or_else(|| String::from("redirect missing location"))?;
            current = resolve_fetch_redirect(&target, &location)?;
            continue;
        }
        return Ok(response);
    }
    Err(String::from("too many redirects"))
}

static IMAGE_HOST_BACKOFF: Mutex<image_retry::HostBackoffTable> = Mutex::new(image_retry::HostBackoffTable::new());

/// A cancellable finite GET for background image assets. Redirects and at most
/// two 429 retries share one total deadline. Retry waits retain the caller's
/// pending image operation and share host pacing across image workers.
pub(crate) async fn get_image_bytes_shared(
    url: &str,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: &MediaFetchCancellation,
    caller: Caller,
) -> Result<Vec<u8>, String> {
    let request = HttpsRequest {
        method: "GET",
        headers_only: false,
        content_type: None,
        headers: vec![
            (String::from("Accept"), String::from("image/png,image/jpeg,image/bmp,image/webp,*/*;q=0.1")),
            (String::from("Accept-Encoding"), String::from("identity")),
            (String::from("User-Agent"), String::from("TRUEOS Hull raster/1")),
        ],
        body: &[],
    };
    let mut current = String::from(url);
    let budget_ms = u64::from(timeout_ms.clamp(1, 15_000));
    let deadline = Instant::now() + EmbassyDuration::from_millis(budget_ms);
    let mut seen = alloc::collections::BTreeSet::new();
    let mut retries = 0u32;
    for hop in 0..=5 {
        if cancellation.0.is_cancelled() { return Err(String::from(HTTPS_REQUEST_CANCELLED)); }
        current = crate::r::services::hull_image_policy::canonical_url(&current)
            .map_err(|_| String::from("unsupported image redirect URL"))?;
        if !seen.insert(current.clone()) { return Err(String::from("redirect loop")); }
        let target = parse_fetch_url(&current).map_err(String::from)?;
        if target.scheme == "http" {
            // Admission permits only a loopback preview port. Its existing pool
            // path remains unchanged; remote image GETs below expose statuses.
            let remaining = deadline.saturating_duration_since(Instant::now()).as_millis();
            if remaining == 0 { return Err(String::from("timeout")); }
            let fetch = crate::surfer::html_shack::fetch_bytes_via_pool_for_caller(current, remaining, max_bytes, caller);
            return await_json_post_or_cancel(fetch, &cancellation.0).await
                .map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))?
                .map(|response| response.bytes);
        }
        let host = format!("{}:{}", target.host.to_ascii_lowercase(), target.port);
        let mut retry_marker = None;
        let response = loop {
            wait_image_host_slot(&host, &current, deadline, budget_ms, retry_marker.take(), cancellation).await?;
            let remaining = deadline.saturating_duration_since(Instant::now()).as_millis();
            if remaining == 0 { return Err(String::from("timeout")); }
            let response = request_https_response_once_cancellable(
                &target, &request, remaining.min(u32::MAX as u64) as u32,
                max_bytes, Some(&cancellation.0), caller,
            );
            let mut response = core::pin::pin!(response);
            let mut timeout = core::pin::pin!(Timer::after(EmbassyDuration::from_millis(remaining)));
            let mut expired = false;
            let response = core::future::poll_fn(|cx| {
                if !expired && timeout.as_mut().poll(cx).is_ready() {
                    expired = true;
                    cancellation.cancel();
                }
                // Retire the TLS cancellation fence before dropping its owner.
                response.as_mut().poll(cx)
            }).await?;
            if cancellation.0.is_cancelled() { return Err(String::from(HTTPS_REQUEST_CANCELLED)); }
            if deadline.saturating_duration_since(Instant::now()).as_millis() == 0 {
                return Err(String::from("timeout"));
            }
            if response.status != 429 { break response; }
            let Some(delay_ms) = image_retry::retry_after_delay_ms(
                response.retry_after.as_deref(), response.date.as_deref(),
                crate::chronos::best_effort_unix_time_seconds(),
            ) else { return success_body(response); };
            let response_at_ms = Instant::now().as_millis();
            IMAGE_HOST_BACKOFF.lock().record_rate_limit(&host, response_at_ms, delay_ms);
            if retries == 2 { return success_body(response); }
            retries += 1;
            retry_marker = Some((retries, delay_ms, response_at_ms));
        };
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return success_body(response);
        }
        if hop == 5 { return Err(String::from("too many redirects")); }
        let location = response.location.ok_or_else(|| String::from("redirect missing location"))?;
        current = resolve_fetch_redirect(&target, &location)?;
    }
    Err(String::from("too many redirects"))
}

async fn wait_image_host_slot(
    host: &str,
    url: &str,
    deadline: Instant,
    budget_ms: u64,
    mut retry: Option<(u32, u64, u64)>,
    cancellation: &MediaFetchCancellation,
) -> Result<(), String> {
    let mut extension = false;
    loop {
        if cancellation.0.is_cancelled() { return Err(String::from(HTTPS_REQUEST_CANCELLED)); }
        let now = Instant::now().as_millis();
        let slot = IMAGE_HOST_BACKOFF.lock().reserve(host, now, deadline.as_millis())
            .ok_or_else(|| String::from("timeout"))?;
        let delay_ms = slot.saturating_sub(now);
        let remaining_ms = deadline.as_millis().saturating_sub(now);
        if let Some((attempt, retry_after_ms, response_at_ms)) = retry.take() {
            crate::log_important!(target: "net"; "download-http: {}\n", serde_json::json!({
                "schema":"download_http_v1", "event":"retry", "scope":"image", "status":429,
                "url":download_diagnostics::public_url(url), "attempt":attempt, "max_retries":2,
                "delay_ms":delay_ms, "retry_after_ms":retry_after_ms,
                "elapsed_since_response_ms":now.saturating_sub(response_at_ms),
                "elapsed_ms":budget_ms.saturating_sub(remaining_ms), "remaining_ms":remaining_ms, "budget_ms":budget_ms,
            }));
        } else if extension {
            crate::log_important!(target: "net"; "download-http: {}\n", serde_json::json!({
                "schema":"download_http_v1", "event":"image_backoff", "reason":"cooldown-extended",
                "url":download_diagnostics::public_url(url), "delay_ms":delay_ms,
                "remaining_ms":remaining_ms, "budget_ms":budget_ms,
            }));
        }
        if delay_ms != 0 {
            await_json_post_or_cancel(Timer::after(EmbassyDuration::from_millis(delay_ms)), &cancellation.0).await
                .map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))?;
        }
        if cancellation.0.is_cancelled() { return Err(String::from(HTTPS_REQUEST_CANCELLED)); }
        let now = Instant::now().as_millis();
        if now >= deadline.as_millis() { return Err(String::from("timeout")); }
        if IMAGE_HOST_BACKOFF.lock().cooldown_until(host, now) <= now { return Ok(()); }
        // A later response extended this host's Retry-After. Reserve again
        // instead of sending under the now-stale earlier reservation.
        extension = true;
    }
}

pub async fn get_bytes_bearer_shared(
    url: &str,
    bearer: Option<&str>,
    timeout_ms: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let target = parse_fetch_url(url).map_err(String::from)?;
    if target.scheme != "https" {
        return Err(String::from("unsupported scheme"));
    }
    let mut headers = Vec::new();
    if let Some(token) = bearer {
        headers.push((String::from("Authorization"), format!("Bearer {}", token)));
    }
    let request = HttpsRequest {
        method: "GET",
        headers_only: false,
        content_type: None,
        headers,
        body: &[],
    };
    request_https_bytes(&target, &request, timeout_ms.max(1), max_bytes).await
}

pub async fn get_range_bytes_shared(
    url: &str,
    offset: usize,
    length: usize,
    timeout_ms: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let target = parse_fetch_url(url).map_err(String::from)?;
    if target.scheme != "https" {
        return Err(String::from("unsupported scheme"));
    }
    if length == 0 {
        return Ok(Vec::new());
    }
    let end = offset
        .checked_add(length)
        .and_then(|value| value.checked_sub(1))
        .ok_or_else(|| String::from("range overflow"))?;
    let request = HttpsRequest {
        method: "GET",
        headers_only: false,
        content_type: None,
        headers: vec![(String::from("Range"), format!("bytes={}-{}", offset, end))],
        body: &[],
    };
    request_https_bytes(&target, &request, timeout_ms.max(1), max_bytes).await
}

/// One media stream owns one reusable TLS queue pair, DNS cache and optional
/// same-origin HTTP/1.1 connection. Range validation remains shared with the
/// one-shot API below; an idle server close gets one fresh-connection retry.
pub(crate) struct MediaRangeClient {
    client: HttpsJsonClient,
    connection: Option<(String, u16, vnet::NetHandle)>,
    owner_active: bool,
    caller: Caller,
}

impl MediaRangeClient {
    pub(crate) fn new(caller: Caller) -> Self {
        Self { client: HttpsJsonClient::new(), connection: None, owner_active: false, caller }
    }

    pub(crate) async fn close(&mut self) {
        self.connection = None;
        if self.owner_active && let Some(queues) = self.client.queues {
            if !fence_https_owner(queues.cmds).await {
                self.client.queues = None;
            }
        }
        self.owner_active = false;
    }

    async fn request(
        &mut self,
        target: &FetchTarget,
        request: &HttpsRequest<'_>,
        timeout_ms: u32,
        max_bytes: usize,
        cancellation: &JsonPostCancellation,
    ) -> Result<HttpsJsonResponse, String> {
        authorize_destination(self.caller, &target.host, target.port)?;
        let deadline = Instant::now() + EmbassyDuration::from_millis(u64::from(timeout_ms.max(1)));
        if self.connection.as_ref().is_some_and(|(host, port, _)|
            !host.eq_ignore_ascii_case(&target.host) || *port != target.port)
        {
            self.close().await;
        }
        for attempt in 0..2 {
            if cancellation.is_cancelled() {
                self.close().await;
                return Err(String::from(HTTPS_REQUEST_CANCELLED));
            }
            let readiness = crate::r::readiness::wait_for(
                crate::r::readiness::NET_ANY_CONFIGURED | crate::r::readiness::TLS_SOCKET_SERVICE_READY,
            );
            if await_json_post_or_cancel(readiness, cancellation).await.is_err() {
                self.close().await;
                return Err(String::from(HTTPS_REQUEST_CANCELLED));
            }
            let Some(requested_device) = NetProfile::default().resolve_device_index() else {
                self.close().await;
                return Err(String::from("no nic"));
            };
            let queues = self.client.queues_for_device(requested_device);
            let resolve = self.client.resolve_host(queues.device_index, &target.host, timeout_ms.max(1));
            let ip = match await_json_post_or_cancel(resolve, cancellation).await {
                Ok(Ok(ip)) => ip,
                Ok(Err(error)) => { self.close().await; return Err(error); }
                Err(_) => { self.close().await; return Err(String::from(HTTPS_REQUEST_CANCELLED)); }
            };
            authorize_peer(self.caller, core::net::Ipv4Addr::from(ip), target.port)?;
            let remaining = deadline.saturating_duration_since(Instant::now()).as_millis();
            if remaining == 0 {
                self.close().await;
                return Err(String::from("timeout"));
            }
            let connected = self.connection.take().map(|(_, _, handle)| handle);
            let mut retained = None;
            self.owner_active = true;
            let result = request_https_response_exchange(
                target, ip, queues.cmds, queues.events, request,
                &self.client.tls_config, &self.client.roots,
                remaining.min(u64::from(u32::MAX)) as u32, max_bytes,
                Some(cancellation), connected, Some(&mut retained), self.caller,
            ).await;
            if cancellation.is_cancelled() {
                self.close().await;
                return Err(String::from(HTTPS_REQUEST_CANCELLED));
            }
            if let (Ok(_), Some(handle)) = (&result, retained) {
                self.connection = Some((target.host.clone(), target.port, handle));
                return result;
            }
            // Fence even successful Connection: close responses. Any later
            // unscoped TLS error must retire before this owner is reused.
            if !fence_https_owner(queues.cmds).await {
                self.client.queues = None;
            }
            self.owner_active = false;
            if result.is_err() && connected.is_some() && attempt == 0 {
                continue;
            }
            return result;
        }
        Err(String::from("media reconnect failed"))
    }

    pub(crate) async fn get_range(
        &mut self,
        url: &str,
        offset: u64,
        length: usize,
        timeout_ms: u32,
        cancellation: &MediaFetchCancellation,
        user_agent: Option<&str>,
        referrer: Option<&str>,
        expected: Option<&MediaRangeIdentity>,
    ) -> Result<MediaRangeResponse, String> {
        let result = get_media_range_bytes_using(Some(self), url, offset, length, timeout_ms,
            cancellation, user_agent, referrer, expected).await;
        if result.is_err() { self.close().await; }
        result
    }
}

impl Drop for MediaRangeClient {
    fn drop(&mut self) {
        // Normal stream shutdown awaits close(). A dropped preparation future
        // still revokes its retained socket without borrowing caller memory.
        if self.owner_active && let Some(queues) = self.client.queues
        {
            if let Some((_, _, handle)) = self.connection.take() {
                let _ = queues.cmds.push(TlsCommand::Close { handle });
            }
            let _ = queues.cmds.push(TlsCommand::CancelOwner {
                completion: Arc::new(TlsCancelCompletion::new()),
            });
        }
    }
}

pub(crate) async fn get_media_bytes_profile_shared(
    url: &str,
    profile: &str,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: &MediaFetchCancellation,
    user_agent: Option<&str>,
    referrer: Option<&str>,
    caller: Caller,
) -> Result<Vec<u8>, String> {
    let target = parse_fetch_url(url).map_err(String::from)?;
    if target.scheme != "https" {
        return Err(String::from("unsupported scheme"));
    }
    let agent = String::from(user_agent.unwrap_or(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36",
    ));
    let mut headers = vec![
        (String::from("User-Agent"), agent),
        (String::from("Accept-Encoding"), String::from("identity")),
        (String::from("Connection"), String::from("close")),
    ];
    let use_range = !profile.contains("norange");
    match profile {
        "plain-range" | "plain-norange" => {
            headers.push((String::from("Accept"), String::from("*/*")));
        }
        _ => {
            headers.push((
                String::from("Accept"),
                String::from("video/webm,video/mp4,video/*;q=0.9,*/*;q=0.8"),
            ));
            headers.push((
                String::from("Accept-Language"),
                String::from("en-US,en;q=0.9"),
            ));
        }
    }
    if use_range {
        headers.push((String::from("Range"), String::from("bytes=0-")));
    }
    let mut request = HttpsRequest {
        method: "GET",
        headers_only: false,
        content_type: None,
        headers,
        body: &[],
    };
    let deadline=Instant::now()+EmbassyDuration::from_millis(timeout_ms.max(1) as u64);
    let mut current=String::from(url);
    let mut seen=alloc::collections::BTreeSet::new();
    for hop in 0..=5 {
        if cancellation.0.is_cancelled(){return Err(String::from(HTTPS_REQUEST_CANCELLED));}
        if !seen.insert(current.clone()){return Err(String::from("redirect loop"));}
        let target=checked_media_target(&current)?;
        request.headers.retain(|(name,_)|!name.eq_ignore_ascii_case("Referer"));
        if let Some(value)=media_referrer_for_target(referrer,&target)? {request.headers.push((String::from("Referer"),value));}
        let remaining=deadline.saturating_duration_since(Instant::now()).as_millis();
        if remaining==0{return Err(String::from("timeout"));}
        let response=request_https_response_once_cancellable(&target,&request,remaining.min(u32::MAX as u64) as u32,max_bytes,Some(&cancellation.0),caller);
        let mut response=core::pin::pin!(response);
        let mut timer=core::pin::pin!(Timer::after(EmbassyDuration::from_millis(remaining)));
        let mut expired=false;
        let response=core::future::poll_fn(|cx|{
            if !expired && timer.as_mut().poll(cx).is_ready(){expired=true;cancellation.cancel();}
            // Keep the TLS ownership fence alive through cancellation.
            response.as_mut().poll(cx)
        }).await?;
        if !matches!(response.status,301|302|303|307|308){return success_body(response);}
        if hop==5{return Err(String::from("too many redirects"));}
        let location=response.location.ok_or_else(||String::from("redirect missing location"))?;
        current=resolve_fetch_redirect(&target,&location)?;
    }
    Err(String::from("too many redirects"))
}

/// Identity retained across independent range requests. Strong ETags are used
/// with If-Match; Last-Modified is the fallback when the server has no strong
/// validator. The final URL and representation length must remain stable too.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MediaRangeIdentity {
    pub final_url: String,
    pub total_len: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug)]
pub(crate) struct MediaRangeResponse {
    pub bytes: Vec<u8>,
    pub identity: MediaRangeIdentity,
}

fn media_content_range(value: &str) -> Result<(u64, u64, u64), String> {
    let invalid = || String::from("invalid media Content-Range");
    let (unit, value) = value.split_once(' ').ok_or_else(invalid)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return Err(invalid());
    }
    let (range, total) = value.split_once('/').ok_or_else(invalid)?;
    let (start, end) = range.split_once('-').ok_or_else(invalid)?;
    let number = |s: &str| -> Result<u64, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        s.parse().map_err(|_| invalid())
    };
    let (start, end, total) = (number(start)?, number(end)?, number(total)?);
    if start > end || end >= total {
        return Err(invalid());
    }
    Ok((start, end, total))
}

/// Fetch one bounded, validated portion of a media representation. This never
/// requests the remaining file: servers ignoring Range hit the same body cap.
/// A complete 200 response is useful only for an initial, small representation.
pub(crate) async fn get_media_range_bytes_shared(
    url: &str,
    offset: u64,
    length: usize,
    timeout_ms: u32,
    cancellation: &MediaFetchCancellation,
    user_agent: Option<&str>,
    referrer: Option<&str>,
    expected: Option<&MediaRangeIdentity>,
) -> Result<MediaRangeResponse, String> {
    get_media_range_bytes_using(None, url, offset, length, timeout_ms,
        cancellation, user_agent, referrer, expected).await
}

async fn get_media_range_bytes_using(
    mut client: Option<&mut MediaRangeClient>,
    url: &str,
    offset: u64,
    length: usize,
    timeout_ms: u32,
    cancellation: &MediaFetchCancellation,
    user_agent: Option<&str>,
    referrer: Option<&str>,
    expected: Option<&MediaRangeIdentity>,
) -> Result<MediaRangeResponse, String> {
    if length == 0 || length > 32 * 1024 * 1024 {
        return Err(String::from("media range length outside limit"));
    }
    let end = offset.checked_add(length as u64 - 1)
        .ok_or_else(|| String::from("media range overflow"))?;
    if expected.is_some_and(|identity| offset >= identity.total_len) {
        return Err(String::from("media range outside representation"));
    }
    let mut headers = vec![
        (String::from("User-Agent"), String::from(user_agent.unwrap_or(DEFAULT_USER_AGENT))),
        (String::from("Accept"), String::from("video/mp4,video/*;q=0.9,*/*;q=0.8")),
        (String::from("Accept-Encoding"), String::from("identity")),
        (String::from("Connection"), String::from(if client.is_some() { "keep-alive" } else { "close" })),
        (String::from("Range"), format!("bytes={offset}-{end}")),
    ];
    if let Some(identity) = expected {
        if let Some(etag) = &identity.etag {
            headers.push((String::from("If-Match"), etag.clone()));
        } else if let Some(modified) = &identity.last_modified {
            headers.push((String::from("If-Unmodified-Since"), modified.clone()));
        }
    }
    let mut request = HttpsRequest {
        method: "GET", headers_only: false, content_type: None, headers, body: &[],
    };
    let deadline = Instant::now() + EmbassyDuration::from_millis(timeout_ms.max(1) as u64);
    let mut current = String::from(url);
    let mut seen = alloc::collections::BTreeSet::new();
    for hop in 0..=5 {
        if cancellation.0.is_cancelled() {
            return Err(String::from(HTTPS_REQUEST_CANCELLED));
        }
        let target = checked_media_target(&current)?;
        let canonical = fetch_target_url(&target);
        if !seen.insert(canonical.clone()) {
            return Err(String::from("redirect loop"));
        }
        request.headers.retain(|(name, _)| !name.eq_ignore_ascii_case("Referer"));
        if let Some(value) = media_referrer_for_target(referrer, &target)? {
            request.headers.push((String::from("Referer"), value));
        }
        let remaining = deadline.saturating_duration_since(Instant::now()).as_millis();
        if remaining == 0 {
            return Err(String::from("timeout"));
        }
        let response = async {
            let remaining = remaining.min(u64::from(u32::MAX)) as u32;
            match client.as_deref_mut() {
                Some(client) => client.request(&target, &request, remaining, length, &cancellation.0).await,
                None => request_https_response_once_cancellable(
                    &target, &request, remaining, length, Some(&cancellation.0), Caller::Kernel,
                ).await,
            }
        };
        let mut response = core::pin::pin!(response);
        let mut timer = core::pin::pin!(Timer::after(EmbassyDuration::from_millis(remaining)));
        let mut expired = false;
        let response = core::future::poll_fn(|cx| {
            if !expired && timer.as_mut().poll(cx).is_ready() {
                expired = true;
                cancellation.cancel();
            }
            // Cancellation retires the TLS owner before this future returns.
            response.as_mut().poll(cx)
        }).await?;
        if cancellation.0.is_cancelled() {
            return Err(String::from(HTTPS_REQUEST_CANCELLED));
        }
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            if hop == 5 {
                return Err(String::from("too many redirects"));
            }
            let location = response.location.ok_or_else(|| String::from("redirect missing location"))?;
            current = resolve_fetch_redirect(&target, &location)?;
            continue;
        }
        if response.content_encoding.as_deref().is_some_and(|value| !value.trim().eq_ignore_ascii_case("identity")) {
            return Err(String::from("encoded media range response unsupported"));
        }
        if response.body.len() > length {
            return Err(String::from("media range exceeds requested length"));
        }
        let total_len = match response.status {
            206 => {
                let (start, actual_end, total) = media_content_range(
                    response.content_range.as_deref().ok_or_else(|| String::from("media range missing Content-Range"))?,
                )?;
                if start != offset || actual_end != end.min(total - 1)
                    || actual_end - start + 1 != response.body.len() as u64 {
                    return Err(String::from("media range does not match request"));
                }
                total
            }
            200 if offset == 0 && expected.is_none() && !response.body.is_empty()
                && response.content_range.is_none() => response.body.len() as u64,
            200 => return Err(String::from("media server ignored byte range")),
            status => return Err(format!("http status {status}")),
        };
        let identity = MediaRangeIdentity {
            final_url: canonical,
            total_len,
            // Weak tags cannot protect a byte-for-byte reconstruction.
            etag: response.etag.filter(|value| value.starts_with('"') && value.ends_with('"')),
            last_modified: response.last_modified,
        };
        if let Some(expected) = expected {
            if identity.total_len != expected.total_len || identity.final_url != expected.final_url
                || expected.etag.as_ref().is_some_and(|value| identity.etag.as_ref() != Some(value))
                || expected.etag.is_none() && expected.last_modified.as_ref().is_some_and(|value| identity.last_modified.as_ref() != Some(value)) {
                return Err(String::from("media representation changed during playback"));
            }
        }
        return Ok(MediaRangeResponse { bytes: response.body, identity });
    }
    Err(String::from("too many redirects"))
}

fn checked_media_target(url:&str)->Result<FetchTarget,String>{
    if url.len()>8192 || url.bytes().any(|b|b.is_ascii_control()||b.is_ascii_whitespace()) || !url.starts_with("https://") || url[8..].split(['/', '?', '#']).next().is_none_or(|host|host.is_empty()||host.contains('@')) {return Err(String::from("unsupported media URL"));}
    parse_fetch_url(url).map_err(String::from)
}
fn media_referrer_for_target(referrer:Option<&str>,target:&FetchTarget)->Result<Option<String>,String>{
    let Some(referrer)=referrer else{return Ok(None)};
    let source=checked_media_target(referrer)?;
    if source.host.eq_ignore_ascii_case(&target.host)&&source.port==target.port {
        return Ok(Some(String::from(referrer.split('#').next().unwrap_or(referrer))));
    }
    Ok(Some(if source.port==443 {format!("https://{}/",source.host)} else {format!("https://{}:{}/",source.host,source.port)}))
}

pub async fn post_protobuf_shared(
    url: &str,
    body: &[u8],
    bearer: Option<&str>,
    timeout_ms: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let target = parse_fetch_url(url).map_err(String::from)?;
    if target.scheme != "https" {
        return Err(String::from("unsupported scheme"));
    }
    let mut headers = Vec::new();
    if let Some(token) = bearer {
        headers.push((String::from("Authorization"), format!("Bearer {}", token)));
    }
    let request = HttpsRequest {
        method: "POST",
        headers_only: false,
        content_type: Some("application/x-protobuf"),
        headers,
        body,
    };
    request_https_bytes(&target, &request, timeout_ms.max(1), max_bytes).await
}

async fn post_json_bytes(
    url: String,
    body_json: String,
    bearer: Option<String>,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: &JsonPostCancellation,
    caller: Caller,
) -> Result<Vec<u8>, i32> {
    let target = parse_fetch_url(url.as_str()).map_err(fetch_error_to_code)?;
    if target.scheme == "http" {
        if cancellation.is_cancelled() {
            return Err(fetch_error_to_code(HTTPS_REQUEST_CANCELLED));
        }

        let authorization = if let Some(token) = bearer.as_deref() {
            if !valid_header_value(token) {
                return Err(fetch_error_to_code("bad bearer token"));
            }
            Some(format!("Bearer {}", token))
        } else {
            None
        };
        let mut headers = vec![("Accept", "application/json")];
        if let Some(value) = authorization.as_deref() {
            headers.push(("Authorization", value));
        }

        let post = crate::surfer::html_shack::post_bytes_via_pool(
            url,
            "application/json",
            headers.as_slice(),
            body_json.as_bytes(),
            timeout_ms as u64,
            max_bytes,
            caller,
        );
        let fetch = await_json_post_or_cancel(post, cancellation)
            .await
            .map_err(|_| fetch_error_to_code(HTTPS_REQUEST_CANCELLED))?
            .map_err(|err| fetch_error_to_code(err.as_str()))?;
        if cancellation.is_cancelled() {
            return Err(fetch_error_to_code(HTTPS_REQUEST_CANCELLED));
        }
        return Ok(fetch.bytes);
    }

    // Blueprint callers use an operation id per request, but the kernel-side
    // HTTPS client is retained across operations. This keeps one registered
    // TLS queue pair and one bounded DNS cache for a long-running app loop.
    let Some(mut client) = take_cabi_https_json_client(cancellation).await else {
        return Err(fetch_error_to_code(HTTPS_REQUEST_CANCELLED));
    };
    let result = client
        .post_json_cancellable(
            url.as_str(),
            body_json.as_bytes(),
            bearer.as_deref(),
            timeout_ms,
            max_bytes,
            cancellation,
            caller,
        )
        .await
        .and_then(success_body);
    return_cabi_https_json_client(client);
    result.map_err(|err| fetch_error_to_code(err.as_str()))
}

fn spawn_fetch_file(
    op_id: u32,
    url: String,
    path: String,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Arc<JsonPostCancellation>,
    caller: Caller,
) {
    crate::wait::spawn_local_detached(async move {
        let rc = match fetch_bytes_response(
            url,
            timeout_ms,
            max_bytes,
            Some(cancellation.as_ref()),
            caller,
        )
        .await
        {
            Ok(response) if !cancellation.is_cancelled() => {
                write_bytes_to_file_cancellable(
                    path.as_str(),
                    response.body.as_slice(),
                    cancellation.as_ref(),
                )
                .await
            }
            Ok(_) => fetch_error_to_code(HTTPS_REQUEST_CANCELLED),
            Err(rc) => rc,
        };
        finish_json_post_operation(op_id);
        if !cancellation.is_cancelled()
            && let Some(slot) = CABI_NET_FETCH_RESULTS.lock().get_mut(&op_id)
        {
            *slot = Some(rc);
        }
    });
}

fn spawn_fetch_bytes(
    op_id: u32,
    url: String,
    timeout_ms: u32,
    max_bytes: usize,
    happy_eyeballs: bool,
    referrer: Option<String>,
    cancellation: Arc<JsonPostCancellation>,
    caller: Caller,
) {
    crate::wait::spawn_local_detached(async move {
        let started = Instant::now();
        if crate::log_os::flags::HTTP_FETCH_DIAG_PROFILE_ENABLED {
            let host = parse_fetch_url(&url)
                .map(|target| target.host)
                .unwrap_or_default();
            crate::log_info!(target: "net"; "asset-fetch: begin id={} host={} timeout_ms={} max_bytes={}\n", op_id, host, timeout_ms, max_bytes);
        }
        let fetched = if let Some(referrer) = referrer.as_deref() {
            match checked_media_target(&url) {
                Ok(target) => fetch_https_response_bytes_with_cancellation(
                    &target,
                    timeout_ms,
                    max_bytes,
                    happy_eyeballs,
                    Some(referrer),
                    Some(cancellation.as_ref()),
                    caller,
                )
                .await
                .map_err(|err| fetch_error_to_code(&err)),
                Err(err) => Err(fetch_error_to_code(&err)),
            }
        } else if happy_eyeballs {
            match parse_fetch_url(&url) {
                Ok(target) if target.scheme == "https" => {
                    fetch_https_response_bytes_with_cancellation(
                        &target,
                        timeout_ms,
                        max_bytes,
                        true,
                        None,
                        Some(cancellation.as_ref()),
                        caller,
                    )
                        .await
                        .map_err(|err| fetch_error_to_code(&err))
                }
                _ => {
                    fetch_bytes_response(
                        url,
                        timeout_ms,
                        max_bytes,
                        Some(cancellation.as_ref()),
                        caller,
                    )
                    .await
                }
            }
        } else {
            fetch_bytes_response(
                url,
                timeout_ms,
                max_bytes,
                Some(cancellation.as_ref()),
                caller,
            )
            .await
        };
        let (rc, body, final_url) = match fetched {
            Ok(response) => (0, response.body, Some(response.final_url)),
            Err(rc) => (rc, Vec::new(), None),
        };
        if crate::log_os::flags::HTTP_FETCH_DIAG_PROFILE_ENABLED {
            crate::log_info!(target: "net"; "asset-fetch: complete id={} rc={} bytes={} elapsed_ms={}\n", op_id, rc, body.len(), Instant::now().saturating_duration_since(started).as_millis());
        }
        finish_json_post_operation(op_id);
        if !cancellation.is_cancelled()
            && let Some(slot) = CABI_NET_FETCH_BYTES_RESULTS.lock().get_mut(&op_id)
        {
            slot.rc = Some(rc);
            slot.body = body;
            slot.final_url = final_url;
        }
    });
}

async fn fetch_bytes_response(
    url: String,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Option<&JsonPostCancellation>,
    caller: Caller,
) -> Result<FetchedBytes, i32> {
    get_bytes_response_for_caller_cancellable(
        url.as_str(),
        timeout_ms,
        max_bytes,
        cancellation,
        caller,
    )
    .await
    .map_err(|error| {
        if error != HTTPS_REQUEST_CANCELLED {
            let host = parse_fetch_url(&url).map(|target| target.host).unwrap_or_default();
            crate::log_warn!(target: "net"; "asset-fetch: failed host={} reason={}\n", host, error);
        }
        fetch_error_to_code(&error)
    })
}

fn spawn_post_json_file(
    op_id: u32,
    url: String,
    path: String,
    body_json: String,
    bearer: Option<String>,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Arc<JsonPostCancellation>,
    caller: Caller,
) {
    crate::wait::spawn_local_detached(async move {
        let rc = match post_json_bytes(
            url,
            body_json,
            bearer,
            timeout_ms,
            max_bytes,
            cancellation.as_ref(),
            caller,
        )
        .await
        {
            Ok(bytes) if !cancellation.is_cancelled() => {
                write_bytes_to_file_cancellable(
                    path.as_str(),
                    bytes.as_slice(),
                    cancellation.as_ref(),
                )
                .await
            }
            Ok(_) => fetch_error_to_code(HTTPS_REQUEST_CANCELLED),
            Err(rc) => rc,
        };
        finish_json_post_operation(op_id);
        if !cancellation.is_cancelled()
            && let Some(slot) = CABI_NET_FETCH_RESULTS.lock().get_mut(&op_id)
        {
            *slot = Some(rc);
        }
    });
}

fn spawn_post_json_bytes(
    op_id: u32,
    url: String,
    body_json: String,
    bearer: Option<String>,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Arc<JsonPostCancellation>,
    caller: Caller,
) {
    crate::wait::spawn_local_detached(async move {
        let (rc, body) = match post_json_bytes(
            url,
            body_json,
            bearer,
            timeout_ms,
            max_bytes,
            cancellation.as_ref(),
            caller,
        )
        .await
        {
            Ok(bytes) => (0, bytes),
            Err(rc) => (rc, Vec::new()),
        };
        finish_json_post_operation(op_id);
        if !cancellation.is_cancelled()
            && let Some(slot) = CABI_NET_FETCH_BYTES_RESULTS.lock().get_mut(&op_id)
        {
            slot.rc = Some(rc);
            slot.body = body;
        }
    });
}

pub(crate) fn cabi_net_fetch_start_host(
    url_s: &str,
    path_s: &str,
    timeout_ms: u32,
    max_bytes: usize,
) -> u32 {
    if url_s.trim().is_empty() || path_s.trim().is_empty() {
        return 0;
    }
    let Some(caller) = fetch_caller() else { return 0; };
    let op_id = CABI_NET_FETCH_SEQ.fetch_add(1, Ordering::Relaxed);
    CABI_NET_FETCH_RESULTS.lock().insert(op_id, None);
    let cancellation = register_json_post_cancellation(op_id);
    spawn_fetch_file(
        op_id,
        String::from(url_s),
        String::from(path_s),
        timeout_ms.max(1),
        max_bytes,
        cancellation,
        caller,
    );
    op_id
}

pub(crate) fn cabi_net_fetch_result_host(op_id: u32) -> i32 {
    match CABI_NET_FETCH_RESULTS.lock().get(&op_id) {
        Some(Some(rc)) => *rc,
        Some(None) | None => FS_ERR_NOT_FOUND,
    }
}

pub(crate) fn cabi_net_fetch_discard_host(op_id: u32) -> i32 {
    cancel_json_post_operation(op_id);
    CABI_NET_FETCH_RESULTS.lock().remove(&op_id);
    0
}

pub(crate) fn cabi_net_fetch_bytes_start_host(
    url_s: &str,
    timeout_ms: u32,
    max_bytes: usize,
) -> u32 {
    cabi_net_fetch_bytes_start_with_policy_host(url_s, timeout_ms, max_bytes, false)
}

pub(crate) fn cabi_net_fetch_bytes_start_with_policy_host(
    url_s: &str,
    timeout_ms: u32,
    max_bytes: usize,
    happy_eyeballs: bool,
) -> u32 {
    cabi_net_fetch_bytes_start_with_context_host(url_s, timeout_ms, max_bytes, happy_eyeballs, None)
}

pub(crate) fn cabi_net_fetch_bytes_start_with_context_host(
    url_s: &str,
    timeout_ms: u32,
    max_bytes: usize,
    happy_eyeballs: bool,
    referrer: Option<&str>,
) -> u32 {
    if referrer
        .is_some_and(|r| checked_media_target(r).is_err() || checked_media_target(url_s).is_err())
    {
        return 0;
    }
    if url_s.trim().is_empty() {
        return 0;
    }
    let Some(caller) = fetch_caller() else { return 0; };
    let op_id = CABI_NET_FETCH_SEQ.fetch_add(1, Ordering::Relaxed);
    CABI_NET_FETCH_BYTES_RESULTS
        .lock()
        .insert(op_id, CabiNetFetchBytesResult::default());
    let cancellation = register_json_post_cancellation(op_id);
    spawn_fetch_bytes(
        op_id,
        String::from(url_s),
        timeout_ms.max(1),
        max_bytes,
        happy_eyeballs,
        referrer.map(String::from),
        cancellation,
        caller,
    );
    op_id
}

pub(crate) fn cabi_net_fetch_post_json_bytes_start_host(
    url_s: &str,
    body_s: &str,
    bearer: Option<&str>,
    timeout_ms: u32,
    max_bytes: usize,
) -> u32 {
    let Some(caller) = fetch_caller() else { return 0; };
    let op_id = CABI_NET_FETCH_SEQ.fetch_add(1, Ordering::Relaxed);
    CABI_NET_FETCH_BYTES_RESULTS
        .lock()
        .insert(op_id, CabiNetFetchBytesResult::default());
    let cancellation = register_json_post_cancellation(op_id);
    spawn_post_json_bytes(
        op_id,
        String::from(url_s),
        String::from(body_s),
        bearer.map(String::from),
        timeout_ms.max(1),
        max_bytes,
        cancellation,
        caller,
    );
    op_id
}

/// Untagged legacy operations keep their existing access contract.
pub(crate) fn bounded_fetch_accessible_to_vm(op_id: u32, vm_id: u8) -> bool {
    let owner = CABI_NET_FETCH_BYTES_RESULTS.lock().get(&op_id).and_then(|entry| entry.owner);
    owner.is_none_or(|owner| {
        crate::hv::vm_run_generation(vm_id).map(|generation| (vm_id, generation)) == Some(owner)
    })
}

/// Teardown (including a pause that releases network resources) retires the
/// current run's bodies and signals in-flight requests. Resuming retries them.
pub(crate) fn discard_bounded_fetches_for_vm(vm_id: u8, generation: u64) -> usize {
    let ids: Vec<u32> = CABI_NET_FETCH_BYTES_RESULTS.lock().iter()
        .filter_map(|(&id, result)| (result.owner == Some((vm_id, generation))).then_some(id))
        .collect();
    for &id in &ids { let _ = cabi_net_fetch_bytes_discard_host(id); }
    ids.len()
}

pub(crate) fn cabi_net_fetch_bytes_result_len_host(op_id: u32) -> isize {
    match CABI_NET_FETCH_BYTES_RESULTS.lock().get(&op_id) {
        Some(entry) => match entry.rc {
            Some(0) => entry.body.len() as isize,
            Some(rc) => rc as isize,
            None => FS_ERR_NOT_FOUND as isize,
        },
        None => FS_ERR_NOT_FOUND as isize,
    }
}

pub(crate) fn cabi_net_fetch_bytes_read_chunk_host(
    op_id: u32,
    offset: usize,
    out: &mut [u8],
) -> isize {
    let mut map = CABI_NET_FETCH_BYTES_RESULTS.lock();
    let Some(entry) = map.get(&op_id) else {
        return FS_ERR_NOT_FOUND as isize;
    };
    let Some(rc) = entry.rc else {
        return FS_ERR_NOT_FOUND as isize;
    };
    if rc != 0 {
        map.remove(&op_id);
        return rc as isize;
    }
    if offset > entry.body.len() {
        return FS_ERR_BAD_PARAM as isize;
    }
    let n = core::cmp::min(out.len(), entry.body.len().saturating_sub(offset));
    if n != 0 {
        out[..n].copy_from_slice(&entry.body[offset..offset + n]);
    }
    if offset.saturating_add(n) >= entry.body.len() {
        map.remove(&op_id);
    }
    n as isize
}

pub(crate) fn cabi_net_fetch_bytes_discard_host(op_id: u32) -> i32 {
    cancel_json_post_operation(op_id);
    CABI_NET_FETCH_BYTES_RESULTS.lock().remove(&op_id);
    0
}

/// Response metadata is non-consuming. Fetch it before the final body read,
/// which retains its existing operation-consuming behavior.
pub(crate) fn cabi_net_fetch_bytes_final_url_read_chunk_host(
    op_id: u32,
    offset: usize,
    out: &mut [u8],
) -> isize {
    let results = CABI_NET_FETCH_BYTES_RESULTS.lock();
    let Some(entry) = results.get(&op_id) else { return FS_ERR_NOT_FOUND as isize; };
    let Some(rc) = entry.rc else { return FS_ERR_NOT_FOUND as isize; };
    if rc != 0 { return rc as isize; }
    let Some(url) = &entry.final_url else { return FS_ERR_BAD_PARAM as isize; };
    if offset > url.len() { return FS_ERR_BAD_PARAM as isize; }
    if out.is_empty() {
        return if offset == 0 { url.len() as isize } else { FS_ERR_BAD_PARAM as isize };
    }
    let count = out.len().min(url.len() - offset);
    out[..count].copy_from_slice(&url.as_bytes()[offset..offset + count]);
    count as isize
}

unsafe fn abi_str<'a>(ptr: *const u8, len: usize) -> Option<&'a str> {
    if ptr.is_null() || len == 0 {
        return None;
    }
    core::str::from_utf8(unsafe { core::slice::from_raw_parts(ptr, len) }).ok()
}

unsafe fn optional_abi_string(ptr: *const u8, len: usize) -> Option<String> {
    if ptr.is_null() || len == 0 {
        None
    } else {
        unsafe { abi_str(ptr, len) }.map(String::from)
    }
}

fn guest_vmcall_op_id(status: u32, value: u64) -> u32 {
    if status != trueos_vm::vmcall::STATUS_OK || value == 0 || value > u64::from(u32::MAX) {
        0
    } else {
        value as u32
    }
}

fn cabi_net_fetch_bytes_start_guest(url: &str, happy_eyeballs: bool) -> u32 {
    if url.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return 0;
    }
    cabi_net_fetch_bytes_start_with_context_guest(url, happy_eyeballs, None)
}
fn cabi_net_fetch_bytes_start_with_context_guest(
    url: &str,
    happy_eyeballs: bool,
    referrer: Option<&str>,
) -> u32 {
    let mut payload = url.as_bytes().to_vec();
    if let Some(referrer) = referrer {
        payload.push(0);
        payload.extend_from_slice(referrer.as_bytes());
    }
    if payload.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return 0;
    }
    let (status, value) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_FETCH_BYTES_START,
        u64::from(happy_eyeballs) | if referrer.is_some() { 2 } else { 0 },
        0,
        &payload,
        &mut [],
    );
    guest_vmcall_op_id(status, value)
}

fn cabi_net_fetch_post_json_bytes_start_guest(
    url: &str,
    body: &str,
    bearer: Option<&str>,
    timeout_ms: u32,
) -> u32 {
    let Ok((payload, packed_lengths)) = pack_post_json_bytes_vm_request(url, body, bearer) else {
        return 0;
    };
    let (status, value) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_FETCH_POST_JSON_BYTES_START,
        u64::from(timeout_ms),
        packed_lengths,
        payload.as_slice(),
        &mut [],
    );
    guest_vmcall_op_id(status, value)
}

fn cabi_net_fetch_bytes_result_len_guest(op_id: u32) -> isize {
    let (status, value) = trueos_vm::vmcall::call(
        trueos_vm::vmcall::OP_BP_FETCH_BYTES_RESULT_LEN,
        u64::from(op_id),
        0,
    );
    if status == trueos_vm::vmcall::STATUS_OK {
        (value as i64) as isize
    } else {
        FS_ERR_BAD_PARAM as isize
    }
}

fn cabi_net_fetch_bytes_read_guest(op_id: u32, out: &mut [u8]) -> isize {
    let available = cabi_net_fetch_bytes_result_len_guest(op_id);
    if available < 0 {
        return available;
    }
    let target = core::cmp::min(out.len(), available as usize);
    let mut copied = 0usize;
    while copied < target {
        let want = core::cmp::min(target - copied, trueos_vm::vmcall::PAYLOAD_CAP);
        let Some(packed_read) = pack_fetch_bytes_vm_read(copied, want) else {
            return FS_ERR_TOO_LARGE as isize;
        };
        let (status, value) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_FETCH_BYTES_READ,
            u64::from(op_id),
            packed_read,
            &[],
            &mut out[copied..copied + want],
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return FS_ERR_BAD_PARAM as isize;
        }
        let rc = (value as i64) as isize;
        if rc < 0 {
            return rc;
        }
        let count = rc as usize;
        if count > want {
            return FS_ERR_BAD_PARAM as isize;
        }
        copied = match copied.checked_add(count) {
            Some(copied) => copied,
            None => return FS_ERR_TOO_LARGE as isize,
        };
        if count < want {
            break;
        }
    }
    isize::try_from(copied).unwrap_or(FS_ERR_TOO_LARGE as isize)
}

fn cabi_net_fetch_bytes_discard_guest(op_id: u32) -> i32 {
    let (status, value) = trueos_vm::vmcall::call(
        trueos_vm::vmcall::OP_BP_FETCH_BYTES_DISCARD,
        u64::from(op_id),
        0,
    );
    if status == trueos_vm::vmcall::STATUS_OK {
        (value as i64) as i32
    } else {
        FS_ERR_BAD_PARAM
    }
}

fn cabi_net_fetch_bytes_final_url_guest(op_id: u32, out: &mut [u8]) -> isize {
    let (status, value) = trueos_vm::vmcall::call(
        trueos_vm::vmcall::OP_BP_FETCH_BYTES_FINAL_URL_V1, u64::from(op_id), 0,
    );
    if status != trueos_vm::vmcall::STATUS_OK { return FS_ERR_BAD_PARAM as isize; }
    let available = (value as i64) as isize;
    if available < 0 || out.is_empty() { return available; }
    if out.len() < available as usize { return FS_ERR_TOO_LARGE as isize; }
    let mut copied = 0;
    while copied < available as usize {
        let want = (available as usize - copied).min(trueos_vm::vmcall::PAYLOAD_CAP);
        let Some(packed) = pack_fetch_bytes_vm_read(copied, want) else { return FS_ERR_TOO_LARGE as isize; };
        let (status, value) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_FETCH_BYTES_FINAL_URL_V1, u64::from(op_id), packed,
            &[], &mut out[copied..copied + want],
        );
        if status != trueos_vm::vmcall::STATUS_OK { return FS_ERR_BAD_PARAM as isize; }
        let count = (value as i64) as isize;
        if count < 0 { return count; }
        if count as usize != want { return FS_ERR_IO as isize; }
        copied += want;
    }
    copied as isize
}

fn guest_monotonic_ms() -> Option<u64> {
    let (status, nanos) = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_MONOTONIC_NANOS, 0, 0);
    (status == trueos_vm::vmcall::STATUS_OK).then_some(nanos / 1_000_000)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_start(
    url_ptr: *const u8,
    url_len: usize,
    path_ptr: *const u8,
    path_len: usize,
) -> u32 {
    let Some(url) = (unsafe { abi_str(url_ptr, url_len) }) else {
        return 0;
    };
    let Some(path) = (unsafe { abi_str(path_ptr, path_len) }) else {
        return 0;
    };
    cabi_net_fetch_start_host(url, path, 45_000, 8 * 1024 * 1024)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_bytes_start(
    url_ptr: *const u8,
    url_len: usize,
) -> u32 {
    let Some(url) = (unsafe { abi_str(url_ptr, url_len) }) else {
        return 0;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        cabi_net_fetch_bytes_start_guest(url, false)
    } else {
        cabi_net_fetch_bytes_start_host(url, 45_000, 8 * 1024 * 1024)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_prewarm_url_start(
    url_ptr: *const u8,
    url_len: usize,
) -> i32 {
    if unsafe { abi_str(url_ptr, url_len) }.is_some() {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_post_json_start(
    url_ptr: *const u8,
    url_len: usize,
    path_ptr: *const u8,
    path_len: usize,
    body_ptr: *const u8,
    body_len: usize,
    bearer_ptr: *const u8,
    bearer_len: usize,
) -> u32 {
    unsafe {
        trueos_cabi_net_fetch_post_json_start_with_timeout(
            url_ptr, url_len, path_ptr, path_len, body_ptr, body_len, bearer_ptr, bearer_len,
            15_000,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_post_json_start_with_timeout(
    url_ptr: *const u8,
    url_len: usize,
    path_ptr: *const u8,
    path_len: usize,
    body_ptr: *const u8,
    body_len: usize,
    bearer_ptr: *const u8,
    bearer_len: usize,
    timeout_ms: u32,
) -> u32 {
    let Some(url) = (unsafe { abi_str(url_ptr, url_len) }) else {
        return 0;
    };
    let Some(path) = (unsafe { abi_str(path_ptr, path_len) }) else {
        return 0;
    };
    let Some(body) = (unsafe { abi_str(body_ptr, body_len) }) else {
        return 0;
    };
    let bearer = unsafe { optional_abi_string(bearer_ptr, bearer_len) };
    let Some(caller) = fetch_caller() else { return 0; };
    let op_id = CABI_NET_FETCH_SEQ.fetch_add(1, Ordering::Relaxed);
    CABI_NET_FETCH_RESULTS.lock().insert(op_id, None);
    let cancellation = register_json_post_cancellation(op_id);
    spawn_post_json_file(
        op_id,
        String::from(url),
        String::from(path),
        String::from(body),
        bearer,
        timeout_ms.max(1),
        4 * 1024 * 1024,
        cancellation,
        caller,
    );
    op_id
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_post_json_bytes_start(
    url_ptr: *const u8,
    url_len: usize,
    body_ptr: *const u8,
    body_len: usize,
    bearer_ptr: *const u8,
    bearer_len: usize,
) -> u32 {
    unsafe {
        trueos_cabi_net_fetch_post_json_bytes_start_with_timeout(
            url_ptr, url_len, body_ptr, body_len, bearer_ptr, bearer_len, 15_000,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_post_json_bytes_start_with_timeout(
    url_ptr: *const u8,
    url_len: usize,
    body_ptr: *const u8,
    body_len: usize,
    bearer_ptr: *const u8,
    bearer_len: usize,
    timeout_ms: u32,
) -> u32 {
    let Some(url) = (unsafe { abi_str(url_ptr, url_len) }) else {
        return 0;
    };
    let Some(body) = (unsafe { abi_str(body_ptr, body_len) }) else {
        return 0;
    };
    let bearer = unsafe { optional_abi_string(bearer_ptr, bearer_len) };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        cabi_net_fetch_post_json_bytes_start_guest(url, body, bearer.as_deref(), timeout_ms)
    } else {
        cabi_net_fetch_post_json_bytes_start_host(
            url,
            body,
            bearer.as_deref(),
            timeout_ms,
            4 * 1024 * 1024,
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_net_fetch_result(op_id: u32) -> i32 {
    cabi_net_fetch_result_host(op_id)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_net_fetch_discard(op_id: u32) -> i32 {
    cabi_net_fetch_discard_host(op_id)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_net_fetch_bytes_result_len(op_id: u32) -> isize {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        cabi_net_fetch_bytes_result_len_guest(op_id)
    } else {
        cabi_net_fetch_bytes_result_len_host(op_id)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_net_fetch_bytes_read(
    op_id: u32,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if out_ptr.is_null() || out_cap == 0 {
        return trueos_cabi_net_fetch_bytes_result_len(op_id);
    }
    let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        cabi_net_fetch_bytes_read_guest(op_id, out)
    } else {
        cabi_net_fetch_bytes_read_chunk_host(op_id, 0, out)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_net_fetch_bytes_discard(op_id: u32) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        cabi_net_fetch_bytes_discard_guest(op_id)
    } else {
        cabi_net_fetch_bytes_discard_host(op_id)
    }
}

/// Copy the final transport URL of a completed GET without consuming its
/// body. A zero capacity queries the required length; a short buffer fails.
#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_net_fetch_bytes_final_url(
    op_id: u32,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if out_cap != 0 && out_ptr.is_null() { return FS_ERR_BAD_PARAM as isize; }
    let out = if out_cap == 0 { &mut [] } else { unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) } };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        cabi_net_fetch_bytes_final_url_guest(op_id, out)
    } else {
        let available = cabi_net_fetch_bytes_final_url_read_chunk_host(op_id, 0, &mut []);
        if available < 0 || out.is_empty() { return available; }
        if out.len() < available as usize { return FS_ERR_TOO_LARGE as isize; }
        cabi_net_fetch_bytes_final_url_read_chunk_host(op_id, 0, out)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_net_fetch_bytes_wait(op_id: u32, timeout_ms: u64) -> i32 {
    if op_id == 0 {
        return FS_ERR_BAD_PARAM;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let Some(start) = guest_monotonic_ms() else {
            return FS_ERR_BAD_PARAM;
        };
        loop {
            let rc = cabi_net_fetch_bytes_result_len_guest(op_id);
            if rc != FS_ERR_NOT_FOUND as isize {
                return if rc < 0 { rc as i32 } else { 0 };
            }
            let Some(now) = guest_monotonic_ms() else {
                return FS_ERR_BAD_PARAM;
            };
            if timeout_ms == 0 || now.saturating_sub(start) >= timeout_ms {
                return FS_ERR_TIMEOUT;
            }
            // Yield the Hull lane to the host. `spin_step()` polls a host
            // per-CPU executor and is never valid from this guest context.
            trueos_vm::vmcall::sleep_ms(1);
        }
    }
    let start = monotonic_ms();
    loop {
        let rc = cabi_net_fetch_bytes_result_len_host(op_id);
        if rc != FS_ERR_NOT_FOUND as isize {
            return if rc < 0 { rc as i32 } else { 0 };
        }
        if timeout_ms == 0 || monotonic_ms().saturating_sub(start) >= timeout_ms {
            return FS_ERR_TIMEOUT;
        }
        crate::wait::spin_step();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_net_fetch_wait(op_id: u32, timeout_ms: u64) -> i32 {
    if op_id == 0 {
        return FS_ERR_BAD_PARAM;
    }
    let start = monotonic_ms();
    loop {
        let rc = cabi_net_fetch_result_host(op_id);
        if rc != FS_ERR_NOT_FOUND {
            return rc;
        }
        if timeout_ms == 0 || monotonic_ms().saturating_sub(start) >= timeout_ms {
            return FS_ERR_TIMEOUT;
        }
        crate::wait::spin_step();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_json_vm_payload_round_trips_documented_order() {
        let url = "http://remoteai/v1/chat/completions";
        let bearer = "test-token";
        let body = r#"{"model":"dobby"}"#;
        let (payload, packed) = pack_post_json_bytes_vm_request(url, body, Some(bearer)).unwrap();

        assert_eq!(packed as u32 as usize, url.len());
        assert_eq!((packed >> 32) as u32 as usize, bearer.len());
        assert_eq!(
            payload.as_slice(),
            [url.as_bytes(), bearer.as_bytes(), body.as_bytes()].concat()
        );
        let decoded = decode_post_json_bytes_vm_request(payload.as_slice(), packed).unwrap();
        assert_eq!(decoded.url, url);
        assert_eq!(decoded.bearer, Some(bearer));
        assert_eq!(decoded.body, body);
    }

    #[test]
    fn post_json_vm_payload_accepts_exact_cap_without_bearer() {
        let url = "u";
        let body = vec![b'x'; trueos_vm::vmcall::PAYLOAD_CAP - url.len()];
        let body = core::str::from_utf8(body.as_slice()).unwrap();
        let (payload, packed) = pack_post_json_bytes_vm_request(url, body, None).unwrap();

        assert_eq!(payload.len(), trueos_vm::vmcall::PAYLOAD_CAP);
        let decoded = decode_post_json_bytes_vm_request(payload.as_slice(), packed).unwrap();
        assert_eq!(decoded.url, url);
        assert_eq!(decoded.bearer, None);
        assert_eq!(decoded.body.len(), body.len());
    }

    #[test]
    fn post_json_vm_payload_rejects_truncation_and_bad_boundaries() {
        let oversized_body = vec![b'x'; trueos_vm::vmcall::PAYLOAD_CAP];
        let oversized_body = core::str::from_utf8(oversized_body.as_slice()).unwrap();
        assert_eq!(
            pack_post_json_bytes_vm_request("u", oversized_body, None).unwrap_err(),
            FS_ERR_TOO_LARGE
        );
        assert_eq!(
            pack_post_json_bytes_vm_request("u", "", None).unwrap_err(),
            FS_ERR_BAD_PARAM
        );

        let over_cap = vec![b'x'; trueos_vm::vmcall::PAYLOAD_CAP + 1];
        assert!(decode_post_json_bytes_vm_request(over_cap.as_slice(), 1).is_none());
        assert!(decode_post_json_bytes_vm_request(b"url", 3).is_none());
        assert!(decode_post_json_bytes_vm_request(b"body", 0).is_none());
        let impossible_lengths = u64::from(u32::MAX) | (u64::from(u32::MAX) << 32);
        assert!(decode_post_json_bytes_vm_request(b"urlbody", impossible_lengths).is_none());
    }

    #[test]
    fn fetch_bytes_vm_read_packing_enforces_chunk_boundaries() {
        let cap = trueos_vm::vmcall::PAYLOAD_CAP;
        let packed = pack_fetch_bytes_vm_read(17, cap).unwrap();
        assert_eq!(decode_fetch_bytes_vm_read(packed), Some((17, cap)));
        assert_eq!(pack_fetch_bytes_vm_read(0, 0), None);
        assert_eq!(pack_fetch_bytes_vm_read(0, cap + 1), None);
        assert_eq!(decode_fetch_bytes_vm_read(0), None);
        assert_eq!(
            decode_fetch_bytes_vm_read((cap as u64 + 1) & u64::from(u32::MAX)),
            None
        );
        #[cfg(target_pointer_width = "64")]
        assert_eq!(pack_fetch_bytes_vm_read(u32::MAX as usize + 1, 1), None);
    }

    #[test]
    fn fetch_bytes_host_result_reads_across_payload_boundary() {
        const OP_ID: u32 = u32::MAX - 19;
        let cap = trueos_vm::vmcall::PAYLOAD_CAP;
        let body = (0..cap + 17).map(|index| index as u8).collect::<Vec<_>>();
        CABI_NET_FETCH_BYTES_RESULTS.lock().insert(
            OP_ID,
            CabiNetFetchBytesResult {
                rc: Some(0),
                body: body.clone(),
                final_url: None,
                ..Default::default()
            },
        );

        let mut first = vec![0u8; cap];
        assert_eq!(
            cabi_net_fetch_bytes_read_chunk_host(OP_ID, 0, first.as_mut_slice()),
            cap as isize
        );
        assert_eq!(first.as_slice(), &body[..cap]);
        assert!(CABI_NET_FETCH_BYTES_RESULTS.lock().contains_key(&OP_ID));

        let mut tail = [0u8; 17];
        assert_eq!(
            cabi_net_fetch_bytes_read_chunk_host(OP_ID, cap, &mut tail),
            tail.len() as isize
        );
        assert_eq!(tail.as_slice(), &body[cap..]);
        assert!(!CABI_NET_FETCH_BYTES_RESULTS.lock().contains_key(&OP_ID));
    }

    #[test]
    fn json_request_contains_auth_length_and_exact_body() {
        let target = parse_fetch_url("https://api.taalas.com:8443/v1/chat/completions").unwrap();
        let body = br#"{"model":"chatjimmy"}"#;
        let request = HttpsRequest {
            method: "POST",
            headers_only: false,
            content_type: Some("application/json"),
            headers: vec![
                (String::from("Accept"), String::from("application/json")),
                (
                    String::from("Authorization"),
                    String::from("Bearer test-token"),
                ),
            ],
            body,
        };

        let encoded = build_http_request(&target, &request).unwrap();
        let header_end = find_http_header_end(encoded.as_slice()).unwrap();
        let headers = core::str::from_utf8(&encoded[..header_end]).unwrap();
        assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert!(headers.contains("Host: api.taalas.com:8443\r\n"));
        assert!(headers.contains("Authorization: Bearer test-token\r\n"));
        assert!(headers.contains("Content-Type: application/json\r\n"));
        assert!(headers.contains(format!("Content-Length: {}\r\n", body.len()).as_str()));
        assert_eq!(&encoded[header_end..], body);
    }

    #[test]
    fn response_preserves_non_success_status_and_body() {
        let bytes = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 6\r\n\r\ndenied";
        let response = complete_http_response(bytes, 64).unwrap().unwrap();
        assert_eq!(response.status, 401);
        assert_eq!(response.body.as_slice(), b"denied");
        assert_eq!(success_body(response).unwrap_err(), "http status 401");
    }

    #[test]
    fn navigation_probe_retries_head_transport_failure_once_without_reading_body() {
        use alloc::collections::VecDeque;
        use core::{
            future::{Future, ready},
            task::{Context, Poll, Waker},
        };
        let scenarios = [
            (Err(String::from("bad response len=0 first=<empty>")), true),
            (
                complete_http_head_response(b"HTTP/1.1 405 Not Allowed\r\n\r\n")
                    .unwrap()
                    .ok_or_else(|| String::from("missing headers")),
                true,
            ),
            (
                complete_http_head_response(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n")
                    .unwrap()
                    .ok_or_else(|| String::from("missing headers")),
                false,
            ),
        ];
        for (head, fallback) in scenarios {
            let mut replies=VecDeque::from([head,complete_http_head_response(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment\r\nContent-Length: 1000000000\r\n\r\n").unwrap().ok_or_else(||String::from("missing headers"))]);
            let calls = core::cell::RefCell::new(Vec::new());
            let mut probe = core::pin::pin!(probe_head_or_get(|get| {
                calls.borrow_mut().push(get);
                ready(replies.pop_front().unwrap())
            }));
            let Poll::Ready(result) = probe.as_mut().poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("unexpected wait")
            };
            let response = result.unwrap();
            assert!(response.body.is_empty());
            drop(probe);
            assert_eq!(
                *calls.borrow(),
                if fallback {
                    vec![false, true]
                } else {
                    vec![false]
                }
            );
        }
        let calls = core::cell::RefCell::new(Vec::new());
        let mut probe = core::pin::pin!(probe_head_or_get(|get| {
            calls.borrow_mut().push(get);
            ready(Err(String::from("closed")))
        }));
        let Poll::Ready(result) = probe.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!()
        };
        let error = result.unwrap_err();
        assert!(error.contains("HEAD: closed; GET headers: closed"));
        drop(probe);
        assert_eq!(*calls.borrow(), vec![false, true]);
    }

    #[test]
    fn head_response_stops_at_headers_and_ignores_representation_length() {
        let bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 987654\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=report.pdf\r\n\r\n";
        let response = complete_http_head_response(bytes).unwrap().unwrap();
        assert_eq!(response.status, 200);
        assert!(response.body.is_empty());
        assert_eq!(response.content_type.as_deref(), Some("application/pdf"));
        assert_eq!(
            response.content_disposition.as_deref(),
            Some("attachment; filename=report.pdf")
        );
    }

    #[test]
    fn head_response_waits_for_complete_headers_only() {
        let partial = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nContent-Type: text/html";
        assert!(complete_http_head_response(partial).unwrap().is_none());
        let complete = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nContent-Type: text/html\r\n\r\n";
        let response = complete_http_head_response(complete).unwrap().unwrap();
        assert_eq!(response.content_type.as_deref(), Some("text/html"));
        assert!(response.body.is_empty());
    }

    #[test]
    fn navigation_probe_accepts_large_github_style_redirect_headers() {
        let headers = format!(
            "HTTP/1.1 302 Found\r\nLocation: https://release-assets.githubusercontent.com/file.exe?sig={}\r\nContent-Security-Policy: {}\r\nContent-Length: 0\r\n\r\n",
            "s".repeat(1200),
            "c".repeat(4400)
        );
        assert!(headers.len() > 4096);
        let mut collected = Vec::new();
        for chunk in headers.as_bytes().chunks(800) {
            let result = append_head_response_headers(&mut collected, chunk).unwrap();
            if collected.len() == headers.len() {
                let response = result.unwrap();
                assert_eq!(response.status, 302);
                assert!(
                    response
                        .location
                        .unwrap()
                        .starts_with("https://release-assets.githubusercontent.com/")
                );
            } else {
                assert!(result.is_none());
            }
        }
    }

    #[test]
    fn navigation_probe_rejects_unbounded_headers() {
        let mut collected = Vec::new();
        let bytes = vec![b'x'; HTTPS_PROBE_HEADER_MAX + 1];
        assert!(append_head_response_headers(&mut collected, &bytes).is_err());
        assert_eq!(collected.len(), HTTPS_PROBE_HEADER_MAX);
    }

    #[test]
    fn headers_only_get_ignores_body_in_the_same_data_event() {
        let headers =
            b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\nContent-Type: application/zip\r\n\r\n";
        let mut data = headers.to_vec();
        data.extend_from_slice(&vec![b'x'; 100_000]);
        let mut response_bytes = Vec::new();
        let response = append_head_response_headers(&mut response_bytes, &data)
            .unwrap()
            .unwrap();
        assert_eq!(response.content_type.as_deref(), Some("application/zip"));
        assert!(response.body.is_empty());
        assert_eq!(response_bytes.as_slice(), headers);
    }

    #[test]
    fn response_body_limit_is_enforced_from_content_length() {
        let bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let err = complete_http_response(bytes, 4).unwrap_err();
        assert!(err.contains("content_length=5"));
    }

    #[test]
    fn closed_truncated_response_is_rejected() {
        let bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhey";
        let err = http_response_from_bytes(bytes, 5).unwrap_err();
        assert!(err.contains("received=3 expected=5"));
    }

    #[test]
    fn chunked_response_is_decoded() {
        let bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let response = complete_http_response(bytes, 5).unwrap().unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body.as_slice(), b"hello");
    }

    #[test]
    fn header_line_injection_is_rejected() {
        assert!(!valid_header_value("token\r\nInjected: yes"));
    }

    #[test]
    fn cancelled_get_stops_before_transport_dispatch() {
        use core::{
            future::Future,
            task::{Context, Waker},
        };

        let cancellation = JsonPostCancellation::new();
        cancellation.cancel();
        let mut request = core::pin::pin!(get_bytes_response_for_caller_cancellable(
            "https://example.com/",
            1_000,
            1_024,
            Some(&cancellation),
            Caller::Kernel,
        ));
        let Poll::Ready(result) = request.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("cancelled GET waited for the transport");
        };
        assert_eq!(result.unwrap_err(), HTTPS_REQUEST_CANCELLED);
    }

    #[test]
    fn bytes_discard_signals_registered_json_post_cancellation() {
        const OP_ID: u32 = u32::MAX - 16;

        finish_json_post_operation(OP_ID);
        CABI_NET_FETCH_BYTES_RESULTS.lock().remove(&OP_ID);
        CABI_NET_FETCH_BYTES_RESULTS
            .lock()
            .insert(OP_ID, CabiNetFetchBytesResult::default());
        let cancellation = register_json_post_cancellation(OP_ID);

        assert_eq!(cabi_net_fetch_bytes_discard_host(OP_ID), 0);
        assert!(cancellation.is_cancelled());
        assert!(!CABI_NET_FETCH_BYTES_RESULTS.lock().contains_key(&OP_ID));
        assert!(!CABI_JSON_POST_CANCELLATIONS.lock().contains_key(&OP_ID));
    }

    #[test]
    fn ordinary_fetch_discard_does_not_cancel_another_json_post() {
        const JSON_OP_ID: u32 = u32::MAX - 17;
        const GET_OP_ID: u32 = u32::MAX - 18;

        finish_json_post_operation(JSON_OP_ID);
        CABI_NET_FETCH_RESULTS.lock().remove(&GET_OP_ID);
        let cancellation = register_json_post_cancellation(JSON_OP_ID);
        CABI_NET_FETCH_RESULTS.lock().insert(GET_OP_ID, None);

        assert_eq!(cabi_net_fetch_discard_host(GET_OP_ID), 0);
        assert!(!cancellation.is_cancelled());
        assert!(
            CABI_JSON_POST_CANCELLATIONS
                .lock()
                .contains_key(&JSON_OP_ID)
        );

        finish_json_post_operation(JSON_OP_ID);
    }
}

#[cfg(test)]
mod http_fetch_tests {
    use super::*;

    #[test]
    fn default_accept_matches_browser_negotiation_and_preserves_explicit_accept() {
        let target = parse_fetch_url("https://crates.io/crates/microfont").unwrap();
        let mut request = HttpsRequest {
            method: "GET",
            headers_only: false,
            content_type: None,
            headers: Vec::new(),
            body: &[],
        };
        let encoded = String::from_utf8(build_http_request(&target, &request).unwrap()).unwrap();
        assert!(encoded.contains(
            "\r\nAccept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8\r\n"
        ));
        request
            .headers
            .push((String::from("Accept"), String::from("application/json")));
        let encoded = String::from_utf8(build_http_request(&target, &request).unwrap()).unwrap();
        assert!(encoded.contains("\r\nAccept: application/json\r\n"));
        assert!(!encoded.contains("text/html"));
    }

    #[test]
    fn redirects_preserve_location_and_resolve_uri_references() {
        let bytes = b"HTTP/1.1 301 Moved\r\nLocation: /wiki/Main_Page\r\nContent-Length: 0\r\n\r\n";
        let response = complete_http_response(bytes, 1024).unwrap().unwrap();
        assert_eq!(response.status, 301);
        assert_eq!(response.location.as_deref(), Some("/wiki/Main_Page"));
        let base = parse_fetch_url("https://example.org:8443/a/b/page?old").unwrap();
        for (location, expected) in [
            ("../next", "https://example.org:8443/a/next"),
            ("child", "https://example.org:8443/a/b/child"),
            ("?new", "https://example.org:8443/a/b/page?new"),
            ("//other.org/x", "https://other.org/x"),
            ("/root", "https://example.org:8443/root"),
            ("#fragment", "https://example.org:8443/a/b/page?old"),
            ("../.", "https://example.org:8443/a/"),
        ] {
            assert_eq!(resolve_fetch_redirect(&base, location).unwrap(), expected);
        }
        assert!(resolve_fetch_redirect(&base, "javascript:alert(1)").is_err());
        assert!(resolve_fetch_redirect(&base, "/x\r\nInjected: yes").is_err());
    }

    #[test]
    fn informational_headers_and_chunk_trailers_are_framed() {
        let response = complete_http_response(b"HTTP/1.1 103 Early Hints\r\nLink: </style.css>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", 10).unwrap().unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"ok");
        assert!(decode_chunked(b"2\r\nok\r\n0\r\n", 2).unwrap().is_none());
        assert_eq!(
            decode_chunked(b"2;ext=yes\r\nok\r\n0\r\nX-Trailer: yes\r\n\r\n", 2)
                .unwrap()
                .unwrap(),
            b"ok"
        );
        assert!(decode_chunked(b"2\r\nokXX0\r\n\r\n", 2).is_err());
        assert!(decode_chunked(b"ffff\r\n", 8).is_err());
    }

    #[test]
    fn truncated_length_delimited_response_is_not_success() {
        assert!(
            http_response_from_bytes(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhey", 16)
                .is_err()
        );
    }
}

/// Opt in to an address-family race for only the initial HTTPS connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_bytes_start_happy_eyeballs(
    url_ptr: *const u8,
    url_len: usize,
) -> u32 {
    let Some(url) = (unsafe { abi_str(url_ptr, url_len) }) else {
        return 0;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        cabi_net_fetch_bytes_start_guest(url, true)
    } else {
        cabi_net_fetch_bytes_start_with_policy_host(url, 45_000, 8 * 1024 * 1024, true)
    }
}

async fn happy_connect(
    target: &FetchTarget,
    device: usize,
    ipv6: bool,
    cmds: &'static Queue<TlsCommand>,
    events: &'static Queue<TlsEvent>,
    timeout_ms: u32,
    ipv6_failed: &AtomicBool,
    caller: Caller,
) -> Result<vnet::NetHandle, String> {
    let config = crate::r::net::dns::DnsConfig::for_device(device)
        .with_timeout_ms((timeout_ms as u64).min(5_000));
    let cfg = TlsClientConfig::new().with_alpn_protocols(&[b"http/1.1"]);
    let roots = TlsRoots::mozilla();
    let timeouts = TlsTimeouts {
        connect_ms: timeout_ms,
        tls_ms: timeout_ms,
        idle_ms: timeout_ms,
    };
    let command = if ipv6 {
        let addr = crate::r::net::dns::resolve_ipv6_for_device(device, &target.host, config)
            .await
            .map_err(|err| format!("dns AAAA {:?}", err))?;
        authorize_peer(caller, core::net::Ipv6Addr::from(addr), target.port)?;
        TlsCommand::OpenTcpConnectV6 {
            caller,
            remote: vnet::EndpointV6::new(addr, target.port),
            server_name: target.host.clone(),
            cfg,
            roots,
            timeouts,
        }
    } else {
        let addr = resolve_https_host(device, &target.host, timeout_ms).await?;
        authorize_peer(caller, core::net::Ipv4Addr::from(addr), target.port)?;
        // DNS lookups run together; the IPv4 connection starts after a short stagger.
        let fallback = Instant::now() + EmbassyDuration::from_millis(250);
        while Instant::now() < fallback && !ipv6_failed.load(Ordering::Relaxed) {
            Timer::after(EmbassyDuration::from_millis(5)).await;
        }
        TlsCommand::OpenTcpConnect {
            caller,
            remote: vnet::EndpointV4::new(addr, target.port),
            server_name: target.host.clone(),
            cfg,
            roots,
            timeouts,
        }
    };
    cmds.push(command)
        .map_err(|_| String::from("tls queue full"))?;
    loop {
        for event in events.drain(HTTPS_EVENT_DRAIN_MAX) {
            match event {
                TlsEvent::Connected { handle } => return Ok(handle),
                TlsEvent::Error { msg } => return Err(String::from(msg)),
                TlsEvent::TlsError { err } => return Err(format!("tls {:?}", err)),
                TlsEvent::Closed { .. } => return Err(String::from("connection closed")),
                _ => {}
            }
        }
        Timer::after(EmbassyDuration::from_millis(5)).await;
    }
}

async fn request_https_happy_eyeballs(
    target: &FetchTarget,
    request: &HttpsRequest<'_>,
    timeout_ms: u32,
    max_bytes: usize,
    cancellation: Option<&JsonPostCancellation>,
    caller: Caller,
) -> Result<HttpsJsonResponse, String> {
    authorize_destination(caller, &target.host, target.port)?;
    let deadline = Instant::now() + EmbassyDuration::from_millis(timeout_ms as u64);
    let readiness = crate::r::readiness::wait_for_timeout(
        crate::r::readiness::NET_ANY_CONFIGURED | crate::r::readiness::TLS_SOCKET_SERVICE_READY,
        EmbassyDuration::from_millis(timeout_ms as u64),
    );
    if let Some(cancellation) = cancellation {
        await_json_post_or_cancel(readiness, cancellation)
            .await
            .map_err(|_| String::from(HTTPS_REQUEST_CANCELLED))?
            .then_some(())
            .ok_or_else(|| String::from("timeout"))?;
    } else {
        readiness
            .await
            .then_some(())
            .ok_or_else(|| String::from("timeout"))?;
    }
    let device = NetProfile::default()
        .resolve_device_index()
        .ok_or_else(|| String::from("no nic"))?;
    let queues = core::array::from_fn::<_, 2, _>(|family| {
        let seq = HTTPS_FETCH_TLS_SEQ.fetch_add(1, Ordering::Relaxed);
        let owner = leak_str(format!("https-race-{}-{}@{}", seq, family, device));
        let cmds = Queue::new_leaked(
            leak_str(format!("{}-cmd", owner)),
            HTTPS_COMMAND_QUEUE_DEPTH,
        );
        let events = Queue::new_leaked(leak_str(format!("{}-evt", owner)), HTTPS_EVENT_QUEUE_DEPTH);
        register_tls_app_queues(owner, cmds, events);
        (cmds, events)
    });
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(u32::MAX as u64) as u32;
    let ipv6_failed = AtomicBool::new(false);
    let ipv6 = async {
        let result = happy_connect(
            target,
            device,
            true,
            queues[0].0,
            queues[0].1,
            remaining,
            &ipv6_failed,
            caller,
        )
        .await;
        if result.is_err() {
            ipv6_failed.store(true, Ordering::Relaxed);
        }
        result
    };
    let race = happy_eyeballs::first_success(
        ipv6,
        happy_connect(
            target,
            device,
            false,
            queues[1].0,
            queues[1].1,
            remaining,
            &ipv6_failed,
            caller,
        ),
    );
    let race = trueos_time::with_timeout(EmbassyDuration::from_millis(remaining as u64), race);
    let winner = if let Some(cancellation) = cancellation {
        match await_json_post_or_cancel(race, cancellation).await {
            Ok(result) => result,
            Err(_) => {
                for (cmds, _) in queues {
                    let _ = fence_https_owner(cmds).await;
                }
                return Err(String::from(HTTPS_REQUEST_CANCELLED));
            }
        }
    } else {
        race.await
    };
    let result = match winner {
        Ok(Ok((index, handle))) => {
            // Cancel the loser before sending any HTTP bytes. Its pending DNS
            // exchange also cancels its TLS owner when the race future drops.
            let _ = fence_https_owner(queues[1 - index].0).await;
            crate::log_info!(target: "net"; "https-fetch: happy-eyeballs host={} winner={}\n", target.host, if index == 0 { "ipv6" } else { "ipv4" });
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u32::MAX as u64) as u32;
            if remaining == 0 {
                for (cmds, _) in queues {
                    let _ = fence_https_owner(cmds).await;
                }
                return Err(String::from("timeout"));
            }
            request_https_response_preconnected(
                target,
                [0; 4],
                queues[index].0,
                queues[index].1,
                request,
                &TlsClientConfig::new(),
                &TlsRoots::mozilla(),
                remaining,
                max_bytes,
                cancellation,
                Some(handle),
                caller,
            )
            .await
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(String::from("timeout")),
    };
    for (cmds, _) in queues {
        let _ = fence_https_owner(cmds).await;
    }
    result
}

/// Host-owned request context for read-only browser subdocument fetches.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_net_fetch_bytes_start_with_referrer(
    url_ptr: *const u8,
    url_len: usize,
    referrer_ptr: *const u8,
    referrer_len: usize,
) -> u32 {
    let Some(url) = (unsafe { abi_str(url_ptr, url_len) }) else {
        return 0;
    };
    let Some(referrer) = (unsafe { abi_str(referrer_ptr, referrer_len) }) else {
        return 0;
    };
    if checked_media_target(url).is_err() || checked_media_target(referrer).is_err() {
        return 0;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        cabi_net_fetch_bytes_start_with_context_guest(url, true, Some(referrer))
    } else {
        cabi_net_fetch_bytes_start_with_context_host(
            url,
            45_000,
            8 * 1024 * 1024,
            true,
            Some(referrer),
        )
    }
}

pub(crate) fn fetch_bytes_request_context(
    payload: &[u8],
    flags: u64,
) -> Option<(&str, Option<&str>, bool)> {
    if flags & !3 != 0 {
        return None;
    }
    let text = core::str::from_utf8(payload).ok()?;
    let (url, referrer) = if flags & 2 != 0 {
        let (u, r) = text.split_once('\0')?;
        if checked_media_target(u).is_err() || checked_media_target(r).is_err() {
            return None;
        }
        (u, Some(r))
    } else {
        if text.contains('\0') || text.trim().is_empty() {
            return None;
        }
        (text, None)
    };
    Some((url, referrer, flags & 1 != 0))
}
