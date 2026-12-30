extern crate alloc;

pub use crate::r::cabi_codes::*;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::future::{Future, poll_fn};
use core::pin::{Pin, pin};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use core::task::{Context, Poll};
#[path = "async_fs_progress.rs"]
mod progress;
static PROGRESS: progress::Tracker = progress::Tracker::new();
static REGISTRY_WAITERS: AtomicU32 = AtomicU32::new(0);
fn progress_now_ms() -> u64 {
    crate::r::input_timing::now_ms()
}
use spin::Mutex;

const ASYNC_FS_MAX_OPERATIONS: usize = 64;
// Independent Blueprint owners can progress while another awaits storage.
// Keep one request per owner active, retaining its submission order.
const ASYNC_FS_MAX_ACTIVE: usize = 4;
const ASYNC_FS_MAX_RESULT_BYTES: u64 = 16 * 1024 * 1024;
// File transfers support the WebDAV share's 4 GiB per-file limit. These are
// host-memory admission limits, not guest address-space mappings. Directory
// listings and virtual results retain the smaller result cap above.
const ASYNC_FS_MAX_FILE_READ_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const ASYNC_FS_MAX_FILE_WRITE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const DIR_LIST_MAGIC: [u8; 4] = *b"TDL1";
const DIR_LIST_HEADER_BYTES: usize = 12;
/// Reserved async-FS identifier for a host-provided, one-shot VMX minishell
/// input stream. `vFile:` is deliberately not a TrueOSFS pathname.
const VMX_LAUNCH_SCRIPT_VFILE: &str = "vFile:launch";
const STARTUP_MANIFEST_VFILE: &str = "vFile:startup";
/// Repeatable live terminal presentation, independent of the app's renderer.
const TERMINAL_FRONTEND_VFILE: &str = "vFile:terminal-frontend";
// Virtual read identifiers may carry a 4096-byte URL, unlike disk paths.
const ASYNC_FS_MAX_VIRTUAL_READ_PATH: usize = "vFile:hull-navigation/".len() + 4096;
/// Write one or more newline-separated downloaded archive paths for atomic AppDB import.
/// Completion acknowledges the import; this operation never launches a VM.
pub(crate) fn is_virtual_write(path: &str) -> bool {
    path.starts_with(crate::r::services::hull_download_service::PREFIX)
        || path == "vFile:appdb-install" || path.as_bytes() == trueos_appbundle::RAM_INSTALL_VFILE
        || path == trueos_ide::store_protocol::REQUEST
        || crate::r::services::ide_workspace_service::is_write(path)
}


pub(crate) fn is_virtual_read(path: &str) -> bool {
    matches!(path, VMX_LAUNCH_SCRIPT_VFILE | STARTUP_MANIFEST_VFILE | TERMINAL_FRONTEND_VFILE | "vFile:appdb" | "vFile:appbundle.json")
        || path.starts_with(crate::r::services::hull_download_service::PREFIX)
        || path.starts_with("vFile:hull-navigation/")
        || path.starts_with("vFile:microfont-grid/")
        || path.starts_with("vFile:microfont-mask/")
        || path.starts_with("vFile:hull-image/")
        || path.starts_with(crate::r::services::codex_input_service::VFILE_PREFIX)
        || path.starts_with(crate::r::services::hull_mcp_registry::VFILE_PREFIX)
        || path.starts_with(crate::r::services::audio_http::voice::VMIC_VFILE_PREFIX)
        || crate::r::services::ide_workspace_service::is_read(path)
        || path == trueos_ide::store_protocol::REPLY
}
const LEGACY_VMX_LAUNCH_SCRIPT_PATH: &str = "/.trueos/launch";

#[derive(Clone, Copy, Debug)]
pub(crate) struct CheckedWriteOptions {
    pub create_new: bool,
    pub infer_blob: bool,
    pub reset_blob: bool,
    pub expected_sha256: Option<[u8; 32]>,
}

/// Fixed wire header: flags:u32 LE, expected SHA-256:32, then path.
/// Modes: 0=replace retaining metadata, 1=create-only, 2=checked replace,
/// 6=checked Blob inference, 10=checked empty FFA Blob reset.
/// Both type-changing modes require the digest bit 1.
pub(crate) fn decode_checked_write_payload(
    bytes: &[u8],
) -> Result<(CheckedWriteOptions, &str), i32> {
    if bytes.len() <= 36 || bytes.len() > 36 + BLUEPRINT_ASYNC_FS_MAX_PATH {
        return Err(FS_ERR_BAD_PARAM);
    }
    let flags = u32::from_le_bytes(bytes[..4].try_into().map_err(|_| FS_ERR_BAD_PARAM)?);
    if !matches!(flags, 0 | 1 | 2 | 6 | 10) || (flags & 2 == 0 && bytes[4..36].iter().any(|b| *b != 0)) {
        return Err(FS_ERR_BAD_PARAM);
    }
    let expected_sha256 = if flags & 2 != 0 {
        Some(bytes[4..36].try_into().map_err(|_| FS_ERR_BAD_PARAM)?)
    } else { None };
    let path = core::str::from_utf8(&bytes[36..]).map_err(|_| FS_ERR_BAD_UTF8)?;
    Ok((CheckedWriteOptions { create_new: flags == 1, infer_blob: flags == 6, reset_blob: flags == 10, expected_sha256 }, path))
}

#[derive(Debug)]
enum RequestKind {
    FileObject(crate::r::fs::trueosfs::file_objects::Command),
    Read {
        path: String,
    },
    Write {
        path: String,
        bytes: Vec<u8>,
        content_type: crate::r::fs::trueosfs::ContentTypeId,
        legacy_blob: bool,
        checked: Option<CheckedWriteOptions>,
    },
    CreateDirAll {
        path: String,
    },
    CreateDir { path: String },
    Stat {
        path: String,
    },
    TypedStat {
        path: String,
    },
    Metadata { path: String },
    MetadataV2 { path: String },
    RecordKey {
        path: String,
    },
    ListDir {
        path: String,
    },
    TypedListDir {
        path: String,
    },
    SelectFiles {
        path: String,
        content_type: infer::ContentTypeId,
        max_depth: u8,
    },
    ListMounts,
    Remove {
        path: String,
    },
    RemoveLeaf { path: String, kind: crate::r::fs::trueosfs::NodeKind },
    Rename {
        source: String,
        destination: String,
        replace_file: bool,
    },
}

impl RequestKind {
    fn access_operation(&self) -> (&'static str, bool) {
        match self {
            Self::FileObject(_) => ("file-object", false),
            Self::Read { .. } => ("read", false),
            Self::Write { .. } => ("write", true),
            Self::CreateDirAll { .. } => ("create-dir-all", true),
            Self::CreateDir { .. } => ("create-dir", true),
            Self::Stat { .. } => ("stat", false),
            Self::TypedStat { .. } => ("typed-stat", false),
            Self::Metadata { .. } | Self::MetadataV2 { .. } => ("metadata", false),
            Self::RecordKey { .. } => ("record-key", false),
            Self::ListDir { .. } | Self::TypedListDir { .. } => ("list-dir", false),
            Self::SelectFiles { .. } => ("select-files", false),
            Self::Remove { .. } => ("remove", false),
            Self::RemoveLeaf { .. } => ("remove", false),
            Self::Rename { .. } => ("rename", false),
            Self::ListMounts => ("list-mounts", false),
        }
    }

    // Stable numeric classes; never export paths or request payloads.
    fn progress_class(&self) -> u32 {
        match self {
            Self::FileObject(_) => 17,
            Self::Read { .. } => 1,
            Self::Write { .. } => 2,
            Self::CreateDirAll { .. } => 3,
            Self::CreateDir { .. } => 15,
            Self::Stat { .. } => 4,
            Self::TypedStat { .. } => 5,
            Self::Metadata { .. } => 6,
            Self::MetadataV2 { .. } => 7,
            Self::RecordKey { .. } => 8,
            Self::ListDir { .. } => 9,
            Self::TypedListDir { .. } => 10,
            Self::SelectFiles { .. } => 11,
            Self::ListMounts => 12,
            Self::Remove { .. } => 13,
            Self::RemoveLeaf { .. } => 16,
            Self::Rename { .. } => 14,
        }
    }
}

fn lock_operations() -> spin::MutexGuard<'static, BTreeMap<u32, Operation>> {
    REGISTRY_WAITERS.fetch_add(1, Ordering::Relaxed);
    let guard = ASYNC_FS_OPERATIONS.lock();
    REGISTRY_WAITERS.fetch_sub(1, Ordering::Relaxed);
    guard
}

static SLOW_TRACE_NEXT_MS: AtomicU64 = AtomicU64::new(0);
static SLOW_TRACE_SKIPPED: AtomicU64 = AtomicU64::new(0);
fn trace_slow_progress(s: progress::Snapshot) {
    let queued = s.begun.saturating_sub(s.admitted);
    let service = s.done.saturating_sub(s.begun);
    let consumer = if s.phase == 4 {
        s.observed.saturating_sub(s.done)
    } else {
        0
    };
    if queued.max(service).max(consumer) < 100 {
        return;
    }
    let now = progress_now_ms();
    let next = SLOW_TRACE_NEXT_MS.load(Ordering::Relaxed);
    if now < next
        || SLOW_TRACE_NEXT_MS
            .compare_exchange(next, now.saturating_add(250), Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        SLOW_TRACE_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    crate::log_info!(target: "blueprint";
        "blueprint-async-fs-timing owner={} id={} class={} phase={} queued_ms={} service_ms={} consumer_ms={} skipped={}\n",s.owner,s.id,s.class,s.phase,queued,service,consumer,SLOW_TRACE_SKIPPED.swap(0,Ordering::Relaxed));
}

/// BSP observer: bounded atomic snapshots, never takes FS or registry locks.
pub(crate) fn progress_lines(maximum: usize) -> Vec<String> {
    if maximum == 0 {
        return Vec::new();
    }
    let now = progress_now_ms();
    let waiters = REGISTRY_WAITERS.load(Ordering::Acquire);
    let mut snapshots: Vec<_> = PROGRESS.snapshots().filter(|s| s.phase != 4).collect();
    if snapshots.is_empty() && waiters == 0 {
        return Vec::new();
    }
    snapshots.sort_unstable_by_key(|s| (if s.phase==2 {0} else if s.phase==1 {1} else {2}, s.admitted));
    let mut lines = Vec::new();
    lines.push(alloc::format!("codex-progress-fs registry_waiters={} pending={} missed={}",waiters,snapshots.len(),PROGRESS.missed.load(Ordering::Relaxed)));
    for s in snapshots.into_iter().take(maximum.saturating_sub(1)) {
        lines.push(alloc::format!("codex-progress-fs owner={} id={} class={} phase={} admitted_age_ms={} queued_ms={} service_ms={} unobserved_ms={}",s.owner,s.id,s.class,s.phase,now.saturating_sub(s.admitted),if s.phase==1 {now.saturating_sub(s.admitted)} else {s.begun.saturating_sub(s.admitted)},if s.phase==2 {now.saturating_sub(s.begun)} else if s.phase>=3 {s.done.saturating_sub(s.begun)} else {0},if s.phase==3 {now.saturating_sub(s.done)} else {0}));
    }
    lines
}

#[derive(Debug)]
struct Request {
    id: u32,
    owner: u32,
    actor: crate::r::fs::trueosfs::authorized::Actor,
    kind: RequestKind,
}

#[derive(Debug)]
enum OperationState {
    Pending,
    Upload {
        path: String,
        bytes: Vec<u8>,
        total_len: usize,
        content_type: crate::r::fs::trueosfs::ContentTypeId,
        legacy_blob: bool,
        checked: Option<CheckedWriteOptions>,
    },
    Read(Vec<u8>),
    Unit,
    Failed(i32),
}

#[derive(Debug)]
struct Operation {
    owner: u32,
    actor: crate::r::fs::trueosfs::authorized::Actor,
    state: OperationState,
}

static ASYNC_FS_SEQUENCE: AtomicU32 = AtomicU32::new(1);
static ASYNC_FS_REQUESTS: Mutex<VecDeque<Request>> = Mutex::new(VecDeque::new());
static ASYNC_FS_WAIT: crate::wait::WaitQueue = crate::wait::WaitQueue::new();
// Discarding a result does not cancel an already-running filesystem future.
// Keep its owner visible until that future reaches its commit/abort boundary.
static ASYNC_FS_ACTIVE_REQUESTS: Mutex<[Option<(u32, u32)>; ASYNC_FS_MAX_ACTIVE]> =
    Mutex::new([None; ASYNC_FS_MAX_ACTIVE]);
static ASYNC_FS_OPERATIONS: Mutex<BTreeMap<u32, Operation>> = Mutex::new(BTreeMap::new());

fn pending_in(
    owner: u32,
    requests: &VecDeque<Request>,
    active: &[Option<(u32, u32)>],
    operations: &BTreeMap<u32, Operation>,
) -> usize {
    let queued = requests.iter().filter(|request| request.owner == owner).count();
    let running = active.iter().flatten().filter(|(running_owner, _)| *running_owner == owner).count();
    // Submission publishes Pending before it enters the request queue. Include
    // that short interval without counting queued/running operations twice.
    let submitting = operations.iter().filter(|(id, operation)| {
        operation.owner == owner
            && matches!(operation.state, OperationState::Pending)
            && !requests.iter().any(|request| request.owner == owner && request.id == **id)
            && !active.contains(&Some((owner, **id)))
    }).count();
    queued + running + submitting
}

/// Queued, submitting, or running filesystem work owned by this Blueprint.
/// An Upload contains staged RAM only and can remain intact during pause.
pub(crate) fn pending_for_owner(owner: u32) -> usize {
    // All multi-lock broker paths use requests -> active -> operations.
    let requests = ASYNC_FS_REQUESTS.lock();
    let active = ASYNC_FS_ACTIVE_REQUESTS.lock();
    let operations = lock_operations();
    pending_in(owner, &requests, active.as_slice(), &operations)
}

/// Release staged uploads and completed results after guest admission closes.
/// Pending disk work must finish first; Err leaves all owner state intact.
pub(crate) fn release_owner(owner: u32) -> Result<usize, usize> {
    let requests = ASYNC_FS_REQUESTS.lock();
    let active = ASYNC_FS_ACTIVE_REQUESTS.lock();
    let mut operations = lock_operations();
    let pending = pending_in(owner, &requests, active.as_slice(), &operations);
    if pending != 0 {
        return Err(pending);
    }
    let before = operations.len();
    operations.retain(|id, operation| { if operation.owner == owner {PROGRESS.release(owner,*id);false} else {true} });
    let count = before - operations.len();
    drop(operations); drop(active); drop(requests);
    Ok(count + crate::r::fs::trueosfs::file_objects::release_owner(owner))
}

fn take_request() -> Option<Request> {
    let mut requests = ASYNC_FS_REQUESTS.lock();
    let mut active = ASYNC_FS_ACTIVE_REQUESTS.lock();
    let slot = active.iter().position(Option::is_none)?;
    let index = requests.iter().position(|request| {
        !active.iter().flatten().any(|(owner, _)| *owner == request.owner)
    })?;
    let request = requests.remove(index)?;
    active[slot] = Some((request.owner, request.id));
    Some(request)
}

fn notify_request_arrival() {
    ASYNC_FS_WAIT.notify_one();
    // The filesystem service and its non-Send block futures belong to BSP.
    crate::remote_work_wake::wake_cpu_for_remote_work(0);
}

fn begin_request(request: &Request) -> bool {
    let operations = lock_operations();
    let pending = operations.get(&request.id).is_some_and(|operation| {
        operation.owner == request.owner
            && matches!(operation.state, OperationState::Pending | OperationState::Upload { .. })
    });
    if pending {
        PROGRESS.begin(request.owner, request.id, progress_now_ms());
    }
    pending
}

fn finish_request(request: &Request, state: Option<OperationState>) {
    let mut active = ASYNC_FS_ACTIVE_REQUESTS.lock();
    let slot = active.iter().position(|identity| *identity == Some((request.owner, request.id)))
        .expect("async filesystem request is not active");
    let mut timing = None;
    if let Some(state) = state {
        let mut operations = lock_operations();
        if let Some(operation) = operations
            .get_mut(&request.id)
            .filter(|operation| operation.owner == request.owner)
        {
            operation.state = state;
            timing = PROGRESS.done(request.owner, request.id, progress_now_ms());
        } else {
            // Discarding a consumer does not cancel admitted disk work.
            timing = PROGRESS.done(request.owner, request.id, progress_now_ms());
            PROGRESS.release(request.owner, request.id);
        }
    } else {
        PROGRESS.release(request.owner, request.id);
    }
    active[slot] = None;
    drop(active);
    notify_owner_io_ready(request.owner);
    if let Some(timing) = timing {
        trace_slow_progress(timing);
    }
}

fn notify_owner_io_ready(owner: u32) {
    if let Some(vm_id) = vm_for_owner(owner) {
        crate::wait::platform_wake_blueprint_io_for_vm(vm_id);
    } else {
        crate::wait::platform_wake_all(crate::wait::BLUEPRINT_IO_WAIT_KEY);
    }
}

fn encode_dir_listing(listing: &crate::r::fs::trueosfs::DirListing) -> Option<Vec<u8>> {
    let count = u32::try_from(listing.entries.len()).ok()?;
    let names_bytes = listing.entries.iter().try_fold(0usize, |total, entry| {
        if entry.name.is_empty()
            || entry.name.contains('/')
            || entry.name == "."
            || entry.name == ".."
            || entry.name.len() > u16::MAX as usize
        {
            return None;
        }
        total.checked_add(4)?.checked_add(entry.name.len())
    })?;
    let total_len = DIR_LIST_HEADER_BYTES.checked_add(names_bytes)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(total_len).ok()?;
    bytes.extend_from_slice(&DIR_LIST_MAGIC);
    bytes.push(u8::from(listing.truncated));
    bytes.extend_from_slice(&[0; 3]);
    bytes.extend_from_slice(&count.to_le_bytes());
    for entry in listing.entries.iter() {
        let kind = match entry.kind {
            crate::r::fs::trueosfs::NodeKind::File => 1,
            crate::r::fs::trueosfs::NodeKind::Directory => 2,
        };
        bytes.push(kind);
        bytes.push(0);
        bytes.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        bytes.extend_from_slice(entry.name.as_bytes());
    }
    Some(bytes)
}

pub(crate) fn encode_typed_dir_listing(
    listing: &crate::r::fs::trueosfs::DirListing,
) -> Option<Vec<u8>> {
    let count = u32::try_from(listing.entries.len()).ok()?;
    let mut out = Vec::new();
    out.extend_from_slice(b"TDL2");
    out.push(u8::from(listing.truncated));
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&count.to_le_bytes());
    for entry in &listing.entries {
        if entry.name.is_empty() || entry.name.contains('/') || entry.name.len() > u16::MAX as usize
        {
            return None;
        }
        match entry.kind {
            crate::r::fs::trueosfs::NodeKind::File
                if entry.content_type == crate::r::fs::trueosfs::ContentTypeId::NONE =>
            {
                return None;
            }
            crate::r::fs::trueosfs::NodeKind::Directory
                if entry.content_type != crate::r::fs::trueosfs::ContentTypeId::NONE =>
            {
                return None;
            }
            _ => {}
        }
        out.push(match entry.kind {
            crate::r::fs::trueosfs::NodeKind::File => 1,
            crate::r::fs::trueosfs::NodeKind::Directory => 2,
        });
        out.push(0);
        out.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&entry.content_type.raw().to_le_bytes());
        out.extend_from_slice(entry.name.as_bytes());
    }
    Some(out)
}

#[inline]
pub(crate) const fn owner_for_vm(vm_id: u8) -> u32 {
    0x8000_0000 | vm_id as u32
}

fn vm_for_owner(owner: u32) -> Option<u8> {
    let vm = owner & !0x8000_0000;
    (owner & 0x8000_0000 != 0 && vm <= u8::MAX as u32).then_some(vm as u8)
}

#[inline]
fn map_block_error(error: crate::disc::block::Error) -> i32 {
    match error {
        crate::disc::block::Error::InvalidParam | crate::disc::block::Error::OutOfBounds => {
            FS_ERR_BAD_PARAM
        }
        crate::disc::block::Error::PermissionDenied => FS_ERR_PERMISSION_DENIED,
        crate::disc::block::Error::NotReady => FS_ERR_NOT_FOUND,
        crate::disc::block::Error::NotSupported
        | crate::disc::block::Error::Timeout
        | crate::disc::block::Error::Io
        | crate::disc::block::Error::Corrupted
        | crate::disc::block::Error::DmaUnavailable
        | crate::disc::block::Error::MmioMapFailed => FS_ERR_IO,
    }
}

fn next_operation_id(operations: &BTreeMap<u32, Operation>) -> Option<u32> {
    for _ in 0..ASYNC_FS_MAX_OPERATIONS.saturating_add(1) {
        // Keep operation handles representable as a positive C ABI `i32`, including
        // after the sequence counter eventually wraps.
        let id = (ASYNC_FS_SEQUENCE.fetch_add(1, Ordering::Relaxed) & i32::MAX as u32).max(1);
        if !operations.contains_key(&id) {
            return Some(id);
        }
    }
    None
}

fn start(owner: u32, kind: RequestKind) -> i32 {
    crate::allocators::with_host_alloc_domain_strong(|| start_inner(owner, kind))
}

fn start_inner(owner: u32, kind: RequestKind) -> i32 {
    let actor = match crate::r::fs::trueosfs::authorized::actor_from_owner(owner) { Ok(actor) => actor, Err(error) => return map_block_error(error) };
    let mut operations = lock_operations();
    if operations.len() >= ASYNC_FS_MAX_OPERATIONS {
        return FS_ERR_NO_SPACE;
    }
    let Some(id) = next_operation_id(&operations) else {
        return FS_ERR_NO_SPACE;
    };
    operations.insert(
        id,
        Operation {
            owner,
            actor,
            state: OperationState::Pending,
        },
    );
    PROGRESS.admit(owner, id, kind.progress_class(), progress_now_ms());
    drop(operations);

    let mut requests = ASYNC_FS_REQUESTS.lock();
    if requests.len() >= ASYNC_FS_MAX_OPERATIONS {
        lock_operations().remove(&id);
        PROGRESS.release(owner, id);
        return FS_ERR_NO_SPACE;
    }
    requests.push_back(Request { id, owner, actor, kind });
    drop(requests);
    notify_request_arrival();
    id as i32
}

fn start_ide_workspace_read(owner: u32, path: &str) -> i32 {
    crate::allocators::with_host_alloc_domain_strong(|| {
        // Capacity is reserved before consuming a queued request or reply.
        // A full operation table must leave the broker's message intact.
        let id = start_completed_read_inner(owner, Vec::new());
        if id < 0 {
            return id;
        }
        let result = if path == trueos_ide::store_protocol::REPLY {
            crate::r::services::ide_source_service::read_for_owner(owner)
        } else { crate::r::services::ide_workspace_service::read_for_owner(owner, path) };
        let mut operations = lock_operations();
        let Some(operation) = operations
            .get_mut(&(id as u32))
            .filter(|operation| operation.owner == owner)
        else {
            return FS_ERR_NOT_FOUND;
        };
        match result {
            Ok(bytes) => {
                operation.state = OperationState::Read(bytes);
                id
            }
            Err(error) => {
                operations.remove(&(id as u32));
                error
            }
        }
    })
}

fn start_codex_input_read(owner: u32, path: &str) -> i32 {
    crate::allocators::with_host_alloc_domain_strong(|| {
        // Reserve capacity before touching the one-shot mailbox. Do not
        // hold the operation registry across VM identity/service locks.
        let id = start_completed_read_inner(owner, Vec::new());
        if id < 0 {
            return id;
        }
        let result = crate::r::services::codex_input_service::read_for_owner(owner, path);
        let mut operations = lock_operations();
        let Some(operation) = operations
            .get_mut(&(id as u32))
            .filter(|operation| operation.owner == owner)
        else {
            return FS_ERR_NOT_FOUND;
        };
        match result {
            Ok(bytes) => {
                operation.state = OperationState::Read(bytes);
                id
            }
            Err(error) => {
                operations.remove(&(id as u32));
                error
            }
        }
    })
}

fn start_hull_mcp_read(owner: u32, path: &str) -> i32 {
    crate::allocators::with_host_alloc_domain_strong(|| {
        let id = start_completed_read_inner(owner, Vec::new());
        if id < 0 {
            return id;
        }
        let result = crate::r::services::hull_mcp_registry::read_for_owner(owner, path);
        let mut operations = lock_operations();
        let Some(operation) = operations
            .get_mut(&(id as u32))
            .filter(|operation| operation.owner == owner)
        else {
            return FS_ERR_NOT_FOUND;
        };
        match result {
            Ok(bytes) => {
                operation.state = OperationState::Read(bytes);
                id
            }
            Err(error) => {
                operations.remove(&(id as u32));
                error
            }
        }
    })
}

fn start_vmic_read(owner: u32, path: &str) -> i32 {
    crate::allocators::with_host_alloc_domain_strong(|| {
        let result = crate::r::services::audio_http::voice::read_vmic_for_owner(owner, path);
        match result {
            Ok(bytes) => start_completed_read(owner, bytes),
            Err(error) => error,
        }
    })
}

pub(crate) fn start_object(owner: u32, bytes: &[u8]) -> i32 {
    match crate::r::fs::trueosfs::file_objects::Command::decode(bytes) {
        Ok(command) => start(owner, RequestKind::FileObject(command)),
        Err(code) => code,
    }
}

/// Native open-file objects share the filesystem job authority. The byte header
/// describes the operation; its opaque object token never enters a Unix FD table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_object_start_v1(
    request_ptr: *const u8,
    request_len: usize,
) -> i32 {
    if request_len < 24 || request_len > trueos_vm::vmcall::PAYLOAD_CAP {
        return FS_ERR_BAD_PARAM;
    }
    let Some(bytes) = crate::native_abi::abi_read_bytes(request_ptr, request_len) else {
        return FS_ERR_BAD_PARAM;
    };
    let mut request = Vec::from(bytes);
    if u32::from_le_bytes(request[..4].try_into().unwrap()) == 1 {
        let path = match parse_path(request[24..].as_ptr(), request.len() - 24, false) {
            Ok(path) => path,
            Err(code) => return code,
        };
        request.truncate(24);
        request.extend_from_slice(path.as_bytes());
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, value) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_ASYNC_FS_OBJECT_START_V1,
            0, 0, &request, &mut [],
        );
        if status == trueos_vm::vmcall::STATUS_OK { (value as i64) as i32 }
        else { FS_ERR_BAD_PARAM }
    } else {
        start_object(direct_owner(), &request)
    }
}

pub(crate) fn start_read(owner: u32, path: String) -> i32 {
    if crate::r::services::ide_workspace_service::is_read(&path) || path == trueos_ide::store_protocol::REPLY {
        return start_ide_workspace_read(owner, &path);
    }
    if path.starts_with(crate::r::services::codex_input_service::VFILE_PREFIX) {
        return start_codex_input_read(owner, &path);
    }
    if path.starts_with(crate::r::services::hull_mcp_registry::VFILE_PREFIX) {
        return start_hull_mcp_read(owner, &path);
    }
    if path.starts_with(crate::r::services::audio_http::voice::VMIC_VFILE_PREFIX) {
        return start_vmic_read(owner, &path);
    }
    if path == TERMINAL_FRONTEND_VFILE {
        let vm = owner & !0x8000_0000;
        if owner & 0x8000_0000 == 0 || vm > u8::MAX as u32 {
            return FS_ERR_NOT_FOUND;
        }
        let presentation = if crate::shell3::tui::window_for_vm(vm as u8).is_some() {
            "ui4"
        } else if crate::hv::blueprint_console_target(vm as u8)
            .and_then(|target| crate::shell3::tui::frontend_for_target(&target)).is_some() {
            "remote"
        } else {
            "detached"
        };
        return start_completed_read(owner, presentation.as_bytes().to_vec());
    }
    if path == STARTUP_MANIFEST_VFILE {
        return start_completed_read(owner, crate::r::restart::startup_manifest().to_vec());
    }
    if path == VMX_LAUNCH_SCRIPT_VFILE
        || path == LEGACY_VMX_LAUNCH_SCRIPT_PATH
        || path == &LEGACY_VMX_LAUNCH_SCRIPT_PATH[1..]
    {
        let vm_bits = owner & !0x8000_0000;
        if owner & 0x8000_0000 == 0 || vm_bits > u8::MAX as u32 {
            crate::log!("async-fs: vFile launch rejected owner=0x{:08x}\n", owner);
            return FS_ERR_NOT_FOUND;
        }
        let Some(script) = crate::hv::take_blueprint_launch_script(vm_bits as u8) else {
            crate::log!("async-fs: vFile launch absent vm={}\n", vm_bits);
            return FS_ERR_NOT_FOUND;
        };
        crate::log!("async-fs: vFile launch served vm={} bytes={}\n", vm_bits, script.len());
        return start_completed_read(owner, script.into_bytes());
    }
    start(owner, RequestKind::Read { path })
}

fn start_completed_read(owner: u32, bytes: Vec<u8>) -> i32 {
    crate::allocators::with_host_alloc_domain_strong(|| start_completed_read_inner(owner, bytes))
}

fn start_completed_read_inner(owner: u32, bytes: Vec<u8>) -> i32 {
    let actor = match crate::r::fs::trueosfs::authorized::actor_from_owner(owner) { Ok(actor) => actor, Err(error) => return map_block_error(error) };
    if bytes.len() as u64 > ASYNC_FS_MAX_RESULT_BYTES {
        return FS_ERR_TOO_LARGE;
    }
    let mut operations = lock_operations();
    if operations.len() >= ASYNC_FS_MAX_OPERATIONS {
        return FS_ERR_NO_SPACE;
    }
    let Some(id) = next_operation_id(&operations) else {
        return FS_ERR_NO_SPACE;
    };
    operations.insert(
        id,
        Operation {
            owner,
            actor,
            state: OperationState::Read(bytes),
        },
    );
    id as i32
}

pub(crate) fn start_write(owner: u32, path: String, total_len: usize) -> i32 {
    start_write_inner(owner, path, total_len, crate::r::fs::trueosfs::ContentTypeId::BLOB, true, None)
}

pub(crate) fn start_write_typed(
    owner: u32,
    path: String,
    total_len: usize,
    content_type: crate::r::fs::trueosfs::ContentTypeId,
) -> i32 {
    if content_type == crate::r::fs::trueosfs::ContentTypeId::NONE {
        crate::r::fs::trueosfs::record_type_reject(
            crate::r::fs::trueosfs::ContentIdentityRejectReason::TypeRequired,
        );
        return FS_ERR_TYPE_REQUIRED;
    }
    if !content_type.is_registered() {
        crate::r::fs::trueosfs::record_type_reject(
            crate::r::fs::trueosfs::ContentIdentityRejectReason::UnregisteredType,
        );
        return FS_ERR_BAD_PARAM;
    }
    start_write_inner(owner, path, total_len, content_type, false, None)
}

pub(crate) fn start_write_checked(
    owner: u32,
    path: String,
    total_len: usize,
    content_type: crate::r::fs::trueosfs::ContentTypeId,
    options: CheckedWriteOptions,
) -> i32 {
    if content_type == crate::r::fs::trueosfs::ContentTypeId::NONE {
        return FS_ERR_TYPE_REQUIRED;
    }
    if !content_type.is_registered() || (options.create_new && options.expected_sha256.is_some())
        || (options.infer_blob && (options.create_new || options.expected_sha256.is_none()))
        || (options.reset_blob && (options.create_new || options.infer_blob
            || options.expected_sha256.is_none() || total_len != 0
            || content_type != crate::r::fs::trueosfs::ContentTypeId::BLOB))
        || path.starts_with("vFile:")
    {
        return FS_ERR_BAD_PARAM;
    }
    start_write_inner(owner, path, total_len, content_type, false, Some(options))
}

fn start_write_inner(
    owner: u32,
    path: String,
    total_len: usize,
    content_type: crate::r::fs::trueosfs::ContentTypeId,
    legacy_blob: bool,
    checked: Option<CheckedWriteOptions>,
) -> i32 {
    let actor = match crate::r::fs::trueosfs::authorized::actor_from_owner(owner) { Ok(actor) => actor, Err(error) => return map_block_error(error) };
    crate::allocators::with_host_alloc_domain_strong(|| {
        stage_write(owner, actor, path, total_len, content_type, legacy_blob, checked)
    })
}

fn stage_write(
    owner: u32,
    actor: crate::r::fs::trueosfs::authorized::Actor,
    path: String,
    total_len: usize,
    content_type: crate::r::fs::trueosfs::ContentTypeId,
    legacy_blob: bool,
    checked: Option<CheckedWriteOptions>,
) -> i32 {
    let max_bytes = if path.starts_with(crate::r::services::hull_download_service::PREFIX) {
        crate::r::services::hull_download_service::MAX_FRAME as u64
    } else if path == trueos_ide::store_protocol::REQUEST {
        trueos_ide::store_protocol::MAX_FRAME_BYTES as u64
    } else if path.starts_with(crate::r::services::ide_workspace_service::VFILE_PREFIX) {
        crate::r::services::ide_workspace_service::MAX_FRAME_BYTES as u64
    } else if path.as_bytes() == trueos_appbundle::RAM_INSTALL_VFILE {
        trueos_appbundle::MAX_INSTALL_BYTES as u64
    } else if path.starts_with("vFile:") {
        ASYNC_FS_MAX_RESULT_BYTES
    } else {
        ASYNC_FS_MAX_FILE_WRITE_BYTES
    };
    if total_len as u64 > max_bytes {
        return FS_ERR_TOO_LARGE;
    }

    let mut bytes = Vec::new();
    if bytes.try_reserve_exact(total_len).is_err() {
        return FS_ERR_NO_SPACE;
    }

    let mut operations = lock_operations();
    if operations.len() >= ASYNC_FS_MAX_OPERATIONS {
        return FS_ERR_NO_SPACE;
    }
    let Some(id) = next_operation_id(&operations) else {
        return FS_ERR_NO_SPACE;
    };
    operations.insert(
        id,
        Operation {
            owner,
            actor,
            state: OperationState::Upload {
                path,
                bytes,
                total_len,
                content_type,
                legacy_blob,
                checked,
            },
        },
    );
    id as i32
}

pub(crate) fn write_chunk(owner: u32, id: u32, offset: usize, data: &[u8]) -> i32 {
    let mut operations = lock_operations();
    let Some(operation) = operations
        .get_mut(&id)
        .filter(|operation| operation.owner == owner)
    else {
        return FS_ERR_NOT_FOUND;
    };
    let OperationState::Upload {
        bytes, total_len, ..
    } = &mut operation.state
    else {
        return FS_ERR_BAD_PARAM;
    };
    if offset != bytes.len() || data.len() > total_len.saturating_sub(offset) {
        return FS_ERR_BAD_PARAM;
    }
    bytes.extend_from_slice(data);
    0
}

pub(crate) fn write_commit(owner: u32, id: u32) -> i32 {
    let request = {
        let mut operations = lock_operations();
        let Some(operation) = operations
            .get_mut(&id)
            .filter(|operation| operation.owner == owner)
        else {
            return FS_ERR_NOT_FOUND;
        };
        let state = core::mem::replace(&mut operation.state, OperationState::Pending);
        let request = match state {
            OperationState::Upload {
                path,
                bytes,
                total_len,
                content_type,
                legacy_blob,
                checked,
            } if bytes.len() == total_len => Request {
                id,
                owner,
                actor: operation.actor,
                kind: RequestKind::Write {
                    path,
                    bytes,
                    content_type,
                    legacy_blob,
                    checked,
                },
            },
            state => {
                operation.state = state;
                return FS_ERR_BAD_PARAM;
            }
        };
        PROGRESS.admit(owner, id, request.kind.progress_class(), progress_now_ms());
        request
    };
    let mut requests = ASYNC_FS_REQUESTS.lock();
    if requests.len() >= ASYNC_FS_MAX_OPERATIONS {
        PROGRESS.release(owner, id);
        drop(requests);
        if let Some(operation) = lock_operations().get_mut(&id) {
            operation.state = OperationState::Failed(FS_ERR_NO_SPACE);
        }
        return FS_ERR_NO_SPACE;
    }
    crate::allocators::with_host_alloc_domain_strong(|| requests.push_back(request));
    drop(requests);
    notify_request_arrival();
    0
}

pub(crate) fn start_create_dir_all(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::CreateDirAll { path })
}

pub(crate) fn start_create_dir(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::CreateDir { path })
}

pub(crate) fn start_remove_leaf(
    owner: u32, path: String, kind: crate::r::fs::trueosfs::NodeKind,
) -> i32 {
    start(owner, RequestKind::RemoveLeaf { path, kind })
}

pub(crate) fn start_stat(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::Stat { path })
}

pub(crate) fn start_metadata_v2(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::MetadataV2 { path })
}

pub(crate) fn start_metadata(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::Metadata { path })
}

pub(crate) fn start_typed_stat(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::TypedStat { path })
}

pub(crate) fn start_record_key(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::RecordKey { path })
}

pub(crate) fn start_list_dir(owner: u32, path: String) -> i32 {
    let path_for_log = path.clone();
    let id = start(owner, RequestKind::ListDir { path });
    crate::log_info!(target: "filesystem";
        "blueprint-async-fs: submitted id={} op=list-dir owner={} path={}\n",
        id,
        owner,
        path_for_log
    );
    id
}

pub(crate) fn start_typed_list_dir(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::TypedListDir { path })
}

pub(crate) fn start_select_files(
    owner: u32,
    path: String,
    content_type: u32,
    max_depth: u64,
) -> i32 {
    let content_type = infer::ContentTypeId::from_raw(content_type);
    let Ok(max_depth) = u8::try_from(max_depth) else {
        return FS_ERR_BAD_PARAM;
    };
    if !trueos_fs::selection::valid_query(content_type, max_depth) {
        return FS_ERR_BAD_PARAM;
    }
    start(
        owner,
        RequestKind::SelectFiles {
            path,
            content_type,
            max_depth,
        },
    )
}

pub(crate) fn start_list_mounts(owner: u32) -> i32 {
    start(owner, RequestKind::ListMounts)
}

pub(crate) fn start_remove(owner: u32, path: String) -> i32 {
    start(owner, RequestKind::Remove { path })
}

pub(crate) fn start_rename_with_policy(
    owner: u32,
    source: String,
    destination: String,
    replace_file: bool,
) -> i32 {
    start(
        owner,
        RequestKind::Rename {
            source,
            destination,
            replace_file,
        },
    )
}

pub(crate) fn status(owner: u32, id: u32) -> i32 {
    let operations = lock_operations();
    let Some(operation) = operations
        .get(&id)
        .filter(|operation| operation.owner == owner)
    else {
        return FS_ERR_NOT_FOUND;
    };
    let result = match operation.state {
        OperationState::Pending | OperationState::Upload { .. } => 0,
        OperationState::Read(_) | OperationState::Unit => 1,
        OperationState::Failed(code) => code,
    };
    if result == 0
        && let Some(vm_id) = vm_for_owner(owner)
    {
        // Observe while holding `operations` so a concurrent completion that
        // bumps BLUEPRINT_IO_WAIT_KEY after we release the lock cannot be lost.
        let observed = crate::wait::platform_wait_observe_for_vm(
            vm_id,
            crate::wait::BLUEPRINT_IO_WAIT_KEY,
        );
        crate::r::threads::note_pending_blueprint_io_poll(observed);
    }
    let timing = if result != 0 {
        PROGRESS.observe(owner, id, progress_now_ms())
    } else {
        None
    };
    drop(operations);
    if let Some(timing) = timing {
        trace_slow_progress(timing);
    }
    result
}

pub(crate) fn result_len(owner: u32, id: u32) -> isize {
    let operations = lock_operations();
    let Some(operation) = operations
        .get(&id)
        .filter(|operation| operation.owner == owner)
    else {
        return FS_ERR_NOT_FOUND as isize;
    };
    match &operation.state {
        OperationState::Pending | OperationState::Upload { .. } => FS_ERR_NOT_FOUND as isize,
        OperationState::Read(bytes) => bytes.len() as isize,
        OperationState::Unit => 0,
        OperationState::Failed(code) => *code as isize,
    }
}

pub(crate) fn result_read(owner: u32, id: u32, offset: usize, out: &mut [u8]) -> isize {
    let operations = lock_operations();
    let Some(operation) = operations
        .get(&id)
        .filter(|operation| operation.owner == owner)
    else {
        return FS_ERR_NOT_FOUND as isize;
    };
    match &operation.state {
        OperationState::Pending | OperationState::Upload { .. } => FS_ERR_NOT_FOUND as isize,
        OperationState::Read(bytes) => {
            if offset > bytes.len() {
                return FS_ERR_BAD_PARAM as isize;
            }
            let end = core::cmp::min(offset.saturating_add(out.len()), bytes.len());
            let count = end.saturating_sub(offset);
            out[..count].copy_from_slice(&bytes[offset..end]);
            count as isize
        }
        OperationState::Unit => 0,
        OperationState::Failed(code) => *code as isize,
    }
}

pub(crate) fn discard(owner: u32, id: u32) -> i32 {
    let mut operations = lock_operations();
    if operations.get(&id).map(|operation| operation.owner) != Some(owner) {
        return FS_ERR_NOT_FOUND;
    }
    let unfinished = operations
        .get(&id)
        .is_some_and(|operation| matches!(operation.state, OperationState::Pending));
    operations.remove(&id);
    // A detached request remains observable until the service drains it.
    if !unfinished {
        PROGRESS.release(owner, id);
    }
    0
}

pub(crate) fn selected_disk(path: &str) -> Result<(crate::disc::block::DeviceHandle, &str), i32> {
    const PREFIX: &str = "trueosfs:disc";
    let Some(selector) = path.strip_prefix(PREFIX) else {
        return crate::r::fs::volatile_files::selected_disk(path)
            .map(|disk| (disk, path))
            .ok_or(FS_ERR_NOT_FOUND);
    };
    let (raw, relative) = selector.split_once('/').unwrap_or((selector, ""));
    let raw = raw.parse::<u32>().map_err(|_| FS_ERR_BAD_PATH)?;
    let disk_id = crate::disc::block::DiscId::from_raw(raw);
    if !crate::r::fs::trueosfs::list_roots()
        .iter()
        .any(|root| root.disk_id == disk_id)
    {
        return Err(FS_ERR_NOT_FOUND);
    }
    crate::disc::block::device_handle(disk_id)
        .map(|disk| (disk, relative))
        .ok_or(FS_ERR_NOT_FOUND)
}

/// Stable identity for a resolved pathname, including explicit mount aliases.
/// The file need not exist yet when the IDE reserves its database writer lease.
pub(crate) fn canonical_file_key(path: &str) -> Result<String, i32> {
    let (disk, relative) = selected_disk(path)?;
    Ok(alloc::format!("trueosfs:disc{}/{}", disk.id().raw(), relative))
}

/// Resolve a TRUEOSFS path as a file (`Some(true)`), directory
/// (`Some(false)`), or missing (`None`).
async fn path_kind_async(
    disk: crate::disc::block::DeviceHandle,
    path: &str,
) -> Result<Option<bool>, crate::disc::block::Error> {
    Ok(crate::r::fs::trueosfs::node_info_async(disk, path)
        .await?
        .map(|info| matches!(info.kind, crate::r::fs::trueosfs::NodeKind::File)))
}

fn mounted_roots_text() -> String {
    use core::fmt::Write as _;

    let primary = crate::r::fs::trueosfs::primary_root_id();
    let mut out = String::new();
    for root in crate::r::fs::trueosfs::list_roots() {
        let Some(disk) = crate::disc::block::device_handle(root.disk_id) else {
            continue;
        };
        let info = disk.info();
        let label = info
            .label
            .as_deref()
            .unwrap_or("TRUEOSFS")
            .replace(['\t', '\r', '\n'], " ");
        let _ = writeln!(
            out,
            "trueosfs:disc{}\t{}\t{}\t{}",
            root.disk_id.raw(),
            label,
            u8::from(primary == Some(root.disk_id)),
            u8::from(info.is_read_only()),
        );
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// RAM installs validate the same Blueprint imports as disk installs. Readiness
/// is enforced by each child's normal launcher, never inherited from Apps.
fn install_appdb_ram(request: &Request, bytes: &[u8]) -> OperationState {
    if vm_for_owner(request.owner).is_none() { return OperationState::Failed(FS_ERR_BAD_PATH); }
    let downloads = match trueos_appbundle::decode_ram_install(bytes) {
        Ok(downloads) => downloads,
        Err(_) => return OperationState::Failed(FS_ERR_BAD_PARAM),
    };
    for (_, bytes) in &downloads {
        if crate::hv::blueprint::prebind_required_readiness(bytes).is_err() {
            return OperationState::Failed(FS_ERR_BAD_PARAM);
        }
    }
    match crate::app_db::insert_downloads(&downloads) {
        Ok(()) => OperationState::Unit,
        Err(error) => {
            crate::log_error!(target: "appdb-install"; "RAM AppDB install failed: {}\n", error);
            OperationState::Failed(FS_ERR_IO)
        }
    }
}

/// Validate every downloaded archive before a single AppDB publication.
async fn install_appdb(request: &Request, bytes: &[u8]) -> OperationState {
    let actor = request.actor;
    let vm = request.owner & !0x8000_0000;
    if request.owner & 0x8000_0000 == 0 || vm > u8::MAX as u32 { return OperationState::Failed(FS_ERR_BAD_PATH); }
    let paths = crate::hv::with_guest_broker_context(vm as u8, || {
        let text = core::str::from_utf8(bytes).ok()?;
        if text.len() > trueos_appbundle::MAX_MEMBERS * 4096 { return None; }
        let mut paths = Vec::new();
        for path in text.lines() {
            if paths.len() == trueos_appbundle::MAX_MEMBERS || path.is_empty() { return None; }
            paths.push(super::env::resolve_blueprint_archive_path(path).ok()?);
        }
        (!paths.is_empty()).then_some(paths)
    });
    let Some(paths) = paths else { return OperationState::Failed(FS_ERR_BAD_PATH); };
    let mut downloads = Vec::new();
    let mut total_len = 0u64;
    for path in paths {
        let archive = path.rsplit('/').next().unwrap_or("");
        if !trueos_appbundle::valid_archive(archive) { return OperationState::Failed(FS_ERR_BAD_PATH); }
        let (disk, file) = match selected_disk(&path) { Ok(selected) => selected, Err(code) => return OperationState::Failed(code) };
        crate::access_key_db::audit_path(vm as u8, disk, file, "appdb-install-read", false).await;
        let len = match crate::r::fs::trueosfs::authorized::node_info(actor, disk, file).await {
            Ok(Some(info)) => info.data_len,
            Ok(None) => return OperationState::Failed(FS_ERR_NOT_FOUND),
            Err(error) => return OperationState::Failed(map_block_error(error)),
        };
        total_len = total_len.saturating_add(len);
        if total_len > 512 * 1024 * 1024 { return OperationState::Failed(FS_ERR_TOO_LARGE); }
        let bytes = match crate::r::fs::trueosfs::authorized::read(actor, disk, file, len).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return OperationState::Failed(FS_ERR_NOT_FOUND),
            Err(error) => return OperationState::Failed(map_block_error(error)),
        };
        if crate::hv::blueprint::prebind_required_readiness(&bytes).is_err() { return OperationState::Failed(FS_ERR_BAD_PARAM); }
        downloads.push((String::from(archive), bytes));
    }
    match crate::app_db::insert_downloads(&downloads) {
        Ok(()) => OperationState::Unit,
        Err(error) => {
            crate::log_error!(target: "appdb-install"; "AppDB install failed: {}\n", error);
            OperationState::Failed(FS_ERR_IO)
        }
    }
}

fn appdb_virtual_read(path: &str) -> Option<OperationState> {
    let result = match path {
        "vFile:appdb" => crate::app_db::catalog_json(),
        "vFile:appbundle.json" => crate::app_db::appbundle_json(),
        _ => return None,
    };
    Some(match result {
        Ok(bytes) => OperationState::Read(bytes),
        Err(_) => OperationState::Failed(FS_ERR_IO),
    })
}

async fn process(request: &Request) -> OperationState {
    let actor = request.actor;
    if let Err(error) = crate::r::fs::trueosfs::authorized::authorize_keys(actor, &[]) { return OperationState::Failed(map_block_error(error)); }
    if let RequestKind::FileObject(command) = &request.kind {
        let result = if matches!(command.op, 1 | 14) {
            let path = match core::str::from_utf8(&command.payload) { Ok(path) => path, Err(_) => return OperationState::Failed(FS_ERR_BAD_UTF8) };
            let (disk,path) = match selected_disk(path) { Ok(selected) => selected, Err(code) => return OperationState::Failed(code) };
            if let Some(vm) = vm_for_owner(request.owner) {
                crate::access_key_db::audit_path(vm, disk, path, "file-open", command.flags & 48 != 0).await;
            }
            if command.op == 14 { crate::r::fs::trueosfs::authorized::assert_private_path(actor, disk, path).await.map(|()| Vec::new()).map_err(map_block_error) }
            else { crate::r::fs::trueosfs::file_objects::open_for_actor(request.owner, actor, disk, path, command.flags).await }
        } else { crate::r::fs::trueosfs::file_objects::operate_for_actor(request.owner, actor, command).await };
        return match result { Ok(bytes) => OperationState::Read(bytes), Err(code) => OperationState::Failed(code) };
    }
    if let RequestKind::Read { path } = &request.kind {
        if let Some(state) = appdb_virtual_read(path) {
            return state;
        }
        if path.starts_with(crate::r::services::hull_download_service::PREFIX) {
            return match crate::r::services::hull_download_service::read_for_owner(request.owner, actor, path) {
                Ok(bytes) => OperationState::Read(bytes), Err(code) => OperationState::Failed(code),
            };
        }
        if let Some(url) = path.strip_prefix("vFile:hull-navigation/") {
            if url.len() > 4096 || url.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
                return OperationState::Failed(FS_ERR_BAD_PARAM);
            }
            let Some(caller) = crate::r::net::wall::Caller::from_actor(actor) else {
                return OperationState::Failed(FS_ERR_PERMISSION_DENIED);
            };
            return match crate::surfer::html_shack::probe_navigation_via_pool(url, caller).await {
                Ok(bytes) => OperationState::Read(bytes),
                Err(error) if error == crate::r::net::https::FIREWALL_DENIED => {
                    OperationState::Failed(FS_ERR_PERMISSION_DENIED)
                }
                Err(error) => {
                    crate::log!("hull-navigation: probe failed: {}: {}\n", url, error);
                    OperationState::Failed(FS_ERR_IO)
                },
            };
        }
    }
    if let RequestKind::Write { path, bytes, .. } = &request.kind {
        if path.starts_with(crate::r::services::hull_download_service::PREFIX) {
            return match crate::r::services::hull_download_service::write_for_owner(request.owner, actor, path, bytes) {
                Ok(()) => OperationState::Unit, Err(code) => OperationState::Failed(code),
            };
        }
    }

    // Bounded native Microfont raster service, consumed before a UI4 write lease.
    // Payload: little-endian width/height followed by opaque RGBA8 pixels.
    if let RequestKind::Read { path } = &request.kind
        && let Some(spec) = path.strip_prefix("vFile:microfont-grid/") {
        let mut parts = spec.split('/');
        let scale = parts.next().and_then(|v| v.parse::<u32>().ok());
        let ch = parts.next().and_then(|v| u32::from_str_radix(v, 16).ok()).and_then(char::from_u32);
        if let (Some(scale @ 1..=8), Some(ch), None) = (scale, ch, parts.next()) {
            return match crate::r::services::shell3_font_service::grid_glyph(scale, ch).await {
                Ok(bytes) => OperationState::Read(bytes),
                Err(error) => {
                    crate::log_error!(target: "microfont-mask"; "grid-font: {}\n", error);
                    OperationState::Failed(FS_ERR_IO)
                }
            };
        }
        return OperationState::Failed(FS_ERR_IO);
    }

    if let RequestKind::Read { path } = &request.kind
        && let Some(spec) = path.strip_prefix("vFile:microfont-mask/") {
        let mut parts = spec.split('/');
        let size_q8 = parts.next().and_then(|v| v.parse::<u32>().ok());
        let ch = parts.next().and_then(|v| u32::from_str_radix(v, 16).ok()).and_then(char::from_u32);
        if let (Some(size_q8), Some(ch), None) = (size_q8, ch, parts.next()) {
            return match crate::r::services::hull_font_service::texture_mask(size_q8, ch).await {
                Ok(bytes) => OperationState::Read(bytes),
                Err(error) => {
                    crate::log_error!(target: "hull-font"; "mask-export: {}\n", error);
                    OperationState::Failed(FS_ERR_IO)
                }
            };
        }
        return OperationState::Failed(FS_ERR_IO);
    }

    if let RequestKind::Read { path } = &request.kind
        && let Some(spec) = path.strip_prefix("vFile:hull-image/") {
        let mut parts = spec.split('/');
        let window = parts.next().and_then(|v| v.parse::<u32>().ok());
        let sprite = parts.next().and_then(|v| u32::from_str_radix(v, 16).ok());
        let owner = vm_for_owner(request.owner);
        if let (Some(window), Some(sprite), Some(owner), None) =
            (window, sprite, owner, parts.next())
        {
            return match crate::r::services::hull_image_service::copy_pixels(
                u32::from(owner),
                window,
                sprite,
            ) {
                Ok(bytes) => OperationState::Read(bytes),
                Err(error) => OperationState::Failed(error),
            };
        }
        return OperationState::Failed(FS_ERR_IO);
    }

    if let RequestKind::Write { path, bytes, .. } = &request.kind {
        if path == trueos_ide::store_protocol::REQUEST {
            return match crate::r::services::ide_source_service::write_for_owner(actor, request.owner, bytes).await {
                Ok(()) => OperationState::Unit,
                Err(code) => OperationState::Failed(code),
            };
        }
        if crate::r::services::ide_workspace_service::is_write(path) {
            return match crate::r::services::ide_workspace_service::write_for_owner(request.owner, path, bytes) {
                Ok(()) => OperationState::Unit,
                Err(code) => OperationState::Failed(code),
            };
        }
        if path.as_bytes() == trueos_appbundle::RAM_INSTALL_VFILE {
            return install_appdb_ram(request, bytes);
        }
        if path == "vFile:appdb-install" {
            return install_appdb(request, bytes).await;
        }
    }
    if matches!(request.kind, RequestKind::ListMounts) {
        return OperationState::Read(mounted_roots_text().into_bytes());
    }
    if let RequestKind::Rename {
        source,
        destination,
        replace_file,
    } = &request.kind
    {
        let (source_disk, source_path) = match selected_disk(source) {
            Ok(selected) => selected,
            Err(code) => return OperationState::Failed(code),
        };
        let (destination_disk, destination_path) = match selected_disk(destination) {
            Ok(selected) => selected,
            Err(code) => return OperationState::Failed(code),
        };
        if source_disk.id() != destination_disk.id() {
            return OperationState::Failed(FS_ERR_BAD_PATH);
        }
        if source_path.is_empty() || destination_path.is_empty() {
            return OperationState::Failed(FS_ERR_BAD_PATH);
        }
        if let Some(vm) = vm_for_owner(request.owner) {
            // A rename preserves the source key. Only an existing destination
            // has a second access identity; a missing destination is not a new
            // FFA file. Directory descendants still need a future tree audit.
            crate::access_key_db::audit_path(vm, source_disk, source_path, "rename-source", false).await;
            if source_path != destination_path {
                crate::access_key_db::audit_path(vm, destination_disk, destination_path, "rename-destination", false).await;
            }
        }
        if source_path == destination_path {
            return match crate::r::fs::trueosfs::authorized::node_info(actor, source_disk, source_path).await.map(|info| info.map(|node| node.kind == crate::r::fs::trueosfs::NodeKind::File)) {
                Ok(Some(_)) => OperationState::Unit,
                Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            };
        }
        let destination_is_file = match crate::r::fs::trueosfs::authorized::node_info(actor, destination_disk, destination_path).await.map(|info| info.map(|node| node.kind == crate::r::fs::trueosfs::NodeKind::File)) {
            Ok(Some(true)) if *replace_file => true,
            Ok(Some(_)) => return OperationState::Failed(FS_ERR_ALREADY_EXISTS),
            Ok(None) => false,
            Err(error) => return OperationState::Failed(map_block_error(error)),
        };

        let result = match crate::r::fs::trueosfs::authorized::node_info(actor, source_disk, source_path).await.map(|info| info.map(|node| node.kind == crate::r::fs::trueosfs::NodeKind::File)) {
            Ok(Some(true)) => {
                if *replace_file {
                    crate::r::fs::trueosfs::authorized::rename(actor, source_disk, source_path, destination_path, true, false).await
                } else {
                    crate::r::fs::trueosfs::authorized::rename(actor, source_disk, source_path, destination_path, false, false).await
                }
            }
            Ok(Some(false)) if destination_is_file => {
                return OperationState::Failed(FS_ERR_ALREADY_EXISTS);
            }
            Ok(Some(false)) => {
                crate::r::fs::trueosfs::authorized::rename(actor, source_disk, source_path, destination_path, false, true)
                    .await
            }
            Ok(None) => return OperationState::Failed(FS_ERR_NOT_FOUND),
            Err(error) => return OperationState::Failed(map_block_error(error)),
        };
        return match result {
            Ok(true) => OperationState::Unit,
            Ok(false) => match crate::r::fs::trueosfs::authorized::node_info(actor, destination_disk, destination_path).await.map(|info| info.map(|node| node.kind == crate::r::fs::trueosfs::NodeKind::File)) {
                Ok(Some(_)) => OperationState::Failed(FS_ERR_ALREADY_EXISTS),
                Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            },
            Err(error) => OperationState::Failed(map_block_error(error)),
        };
    }
    let path = match &request.kind {
        RequestKind::Read { path }
        | RequestKind::Write { path, .. }
        | RequestKind::CreateDirAll { path }
        | RequestKind::CreateDir { path }
        | RequestKind::Stat { path }
        | RequestKind::Metadata { path }
        | RequestKind::MetadataV2 { path }
        | RequestKind::TypedStat { path }
        | RequestKind::RecordKey { path }
        | RequestKind::ListDir { path }
        | RequestKind::TypedListDir { path }
        | RequestKind::SelectFiles { path, .. }
        | RequestKind::Remove { path }
        | RequestKind::RemoveLeaf { path, .. } => path.as_str(),
        RequestKind::ListMounts | RequestKind::Rename { .. } | RequestKind::FileObject(_) => unreachable!(),
    };
    let (disk, selected_path) = match selected_disk(path) {
        Ok(selected) => selected,
        Err(code) => return OperationState::Failed(code),
    };
    if let Some(vm) = vm_for_owner(request.owner) {
        let (operation, create) = request.kind.access_operation();
        // Observe the actual selected disk and scoped pathname. The adapter
        // only warns, including on metadata lookup failure, and cannot replace
        // the operation's existing result. Recursive operations currently
        // observe their target, rather than each descendant's record key.
        crate::access_key_db::audit_path(vm, disk, selected_path, operation, create).await;
    }
    match &request.kind {
        RequestKind::Read { path: _ } => {
            let path = selected_path;
            match crate::r::fs::trueosfs::authorized::node_info(actor, disk, path).await {
                Ok(Some(info)) if info.data_len > ASYNC_FS_MAX_FILE_READ_BYTES => {
                    OperationState::Failed(FS_ERR_TOO_LARGE)
                }
                Ok(Some(_)) => match crate::r::fs::trueosfs::authorized::read(actor, disk, path, ASYNC_FS_MAX_FILE_READ_BYTES).await {
                    Ok(Some(bytes)) => OperationState::Read(bytes),
                    Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                    Err(error) => OperationState::Failed(map_block_error(error)),
                },
                Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::Write {
            path,
            bytes,
            content_type,
            legacy_blob,
            checked,
        } => {
            let _ = path;
            if let Some(options) = checked {
                use crate::r::fs::trueosfs::CheckedWriteError;
                let result = if options.reset_blob {
                    crate::r::fs::trueosfs::authorized::write_checked(actor, disk, selected_path, &[], crate::r::fs::trueosfs::ContentTypeId::BLOB, false, options.expected_sha256, false, true).await
                } else {
                    crate::r::fs::trueosfs::authorized::write_checked(actor, disk, selected_path, bytes.as_slice(), *content_type, options.create_new, options.expected_sha256, options.infer_blob, false).await
                };
                return match result {
                    Ok(true) => OperationState::Unit,
                    Ok(false) => OperationState::Failed(FS_ERR_NO_SPACE),
                    Err(CheckedWriteError::AlreadyExists) => OperationState::Failed(FS_ERR_ALREADY_EXISTS),
                    Err(CheckedWriteError::Conflict) => OperationState::Failed(FS_ERR_WRITE_CONFLICT),
                    Err(CheckedWriteError::Device(error)) => OperationState::Failed(map_block_error(error)),
                };
            }
            if *legacy_blob {
                match crate::r::fs::trueosfs::authorized::node_info(actor, disk, selected_path).await {
                    Ok(Some(info))
                        if info.content_type != crate::r::fs::trueosfs::ContentTypeId::BLOB =>
                    {
                        crate::r::fs::trueosfs::record_type_reject(
                            crate::r::fs::trueosfs::ContentIdentityRejectReason::LegacyDowngrade,
                        );
                        return OperationState::Failed(FS_ERR_TYPE_REQUIRED);
                    }
                    Ok(_) => {}
                    Err(error) => return OperationState::Failed(map_block_error(error)),
                }
            }
            let result = if *legacy_blob {
                crate::r::fs::trueosfs::authorized::write(actor, disk, selected_path, bytes.as_slice(), crate::r::fs::trueosfs::ContentTypeId::BLOB, true).await
            } else {
                crate::r::fs::trueosfs::authorized::write(actor, disk, selected_path, bytes.as_slice(), *content_type, false)
                .await
            };
            match result {
                Ok(true) => OperationState::Unit,
                Ok(false) => OperationState::Failed(FS_ERR_NO_SPACE),
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::CreateDirAll { path } => {
            let _ = path;
            match crate::r::fs::trueosfs::authorized::create_dir_all(actor, disk, selected_path).await {
                Ok(true) => OperationState::Unit,
                Ok(false) => OperationState::Failed(FS_ERR_NO_SPACE),
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::CreateDir { .. } => {
            use crate::r::fs::trueosfs::CreateDirectoryError;
            match crate::r::fs::trueosfs::authorized::create_dir(actor, disk, selected_path, true).await {
                Ok(true) => OperationState::Unit,
                Ok(false) => OperationState::Failed(FS_ERR_NO_SPACE),
                Err(CreateDirectoryError::AlreadyExists) => OperationState::Failed(FS_ERR_ALREADY_EXISTS),
                Err(CreateDirectoryError::MissingParent) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(CreateDirectoryError::ParentNotDirectory) => OperationState::Failed(FS_ERR_BAD_PATH),
                Err(CreateDirectoryError::Device(error)) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::Stat { path } => {
            let _ = path;
            let path = selected_path;
            let stat = if path.is_empty() {
                Ok((2u32, 0u64))
            } else {
                match crate::r::fs::trueosfs::authorized::node_info(actor, disk, path).await {
                    Ok(Some(info)) => Ok((
                        match info.kind {
                            crate::r::fs::trueosfs::NodeKind::File => 1,
                            crate::r::fs::trueosfs::NodeKind::Directory => 2,
                        },
                        info.data_len,
                    )),
                    Ok(None) => Err(FS_ERR_NOT_FOUND),
                    Err(error) => Err(map_block_error(error)),
                }
            };
            match stat {
                Ok((kind, len)) => {
                    let mut bytes = Vec::with_capacity(12);
                    bytes.extend_from_slice(&kind.to_le_bytes());
                    bytes.extend_from_slice(&len.to_le_bytes());
                    OperationState::Read(bytes)
                }
                Err(code) => OperationState::Failed(code),
            }
        }
        RequestKind::Metadata { path: _ } | RequestKind::MetadataV2 { path: _ } => {
            let info = if selected_path.is_empty() {
                Ok(Some(crate::r::fs::trueosfs::NodeInfo {
                    revision: 0, file_id: 0, kind: crate::r::fs::trueosfs::NodeKind::Directory,
                    data_len: 0, content_type: crate::r::fs::trueosfs::ContentTypeId::NONE,
                    record_key: crate::r::fs::trueosfs::RecordKey::Ffa,
                }))
            } else { crate::r::fs::trueosfs::authorized::node_info(actor, disk, selected_path).await };
            match info {
                Ok(Some(info)) => {
                    let mut bytes = Vec::with_capacity(24);
                    bytes.extend_from_slice(&(match info.kind {
                        crate::r::fs::trueosfs::NodeKind::File => 1u32,
                        crate::r::fs::trueosfs::NodeKind::Directory => 2u32,
                    }).to_le_bytes());
                    bytes.extend_from_slice(&info.data_len.to_le_bytes());
                    bytes.extend_from_slice(&info.file_id.to_le_bytes());
                    bytes.extend_from_slice(&disk.id().raw().to_le_bytes());
                    if matches!(&request.kind, RequestKind::MetadataV2 { .. }) {
                        bytes.extend_from_slice(&info.revision.to_le_bytes());
                    }
                    OperationState::Read(bytes)
                }
                Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::TypedStat { path: _ } => {
            match crate::r::fs::trueosfs::authorized::node_info(actor, disk, selected_path).await {
                Ok(Some(info)) => {
                    let mut bytes = Vec::with_capacity(16);
                    bytes.extend_from_slice(
                        &(match info.kind {
                            crate::r::fs::trueosfs::NodeKind::File => 1u32,
                            crate::r::fs::trueosfs::NodeKind::Directory => 2,
                        })
                        .to_le_bytes(),
                    );
                    bytes.extend_from_slice(&info.data_len.to_le_bytes());
                    bytes.extend_from_slice(&info.content_type.raw().to_le_bytes());
                    OperationState::Read(bytes)
                }
                Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::RecordKey { path } => {
            let _ = path;
            match crate::r::fs::trueosfs::authorized::node_info(actor, disk, selected_path).await {
                Ok(Some(info)) => {
                    let mut bytes = Vec::with_capacity(56);
                    match info.record_key {
                        crate::r::fs::trueosfs::RecordKey::Ffa => bytes.extend_from_slice(&[0; 56]),
                        crate::r::fs::trueosfs::RecordKey::Key(key) => {
                            bytes.push(1);
                            bytes.extend_from_slice(&[0; 7]);
                            bytes.extend_from_slice(key.provider.as_bytes());
                            bytes.extend_from_slice(key.handle.as_bytes());
                        }
                    }
                    OperationState::Read(bytes)
                }
                Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::ListDir { path: _ } => {
            crate::log_info!(target: "filesystem";
                "blueprint-async-fs: begin id={} op=list-dir owner={} path={}\n",
                request.id,
                request.owner,
                selected_path
            );
            let state = match crate::r::fs::trueosfs::authorized::list(actor, disk, selected_path, 4096).await {
                Ok(Some(listing)) => match encode_dir_listing(&listing) {
                    Some(bytes) if bytes.len() as u64 <= ASYNC_FS_MAX_RESULT_BYTES => {
                        OperationState::Read(bytes)
                    }
                    Some(_) => OperationState::Failed(FS_ERR_TOO_LARGE),
                    None => OperationState::Failed(FS_ERR_IO),
                },
                Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            };
            match &state {
                OperationState::Read(bytes) => crate::log_info!(target: "filesystem";
                    "blueprint-async-fs: done id={} op=list-dir owner={} status=ok bytes={}\n",
                    request.id,
                    request.owner,
                    bytes.len()
                ),
                OperationState::Failed(code) => crate::log_info!(target: "filesystem";
                    "blueprint-async-fs: done id={} op=list-dir owner={} status=error code={}\n",
                    request.id,
                    request.owner,
                    code
                ),
                _ => {}
            }
            state
        }
        RequestKind::TypedListDir { path: _ } => {
            match crate::r::fs::trueosfs::authorized::list(actor, disk, selected_path, 4096).await {
                Ok(Some(listing)) => match encode_typed_dir_listing(&listing) {
                    Some(bytes) => OperationState::Read(bytes),
                    None => OperationState::Failed(FS_ERR_IO),
                },
                Ok(None) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::SelectFiles {
            content_type,
            max_depth,
            ..
        } => {
            match crate::r::fs::trueosfs::authorized::select(
                actor, disk,
                selected_path,
                *content_type,
                *max_depth,
            )
            .await
            {
                Ok(selection) => match trueos_fs::selection::encode(&selection) {
                    Some(bytes) if bytes.len() as u64 <= ASYNC_FS_MAX_RESULT_BYTES => {
                        OperationState::Read(bytes)
                    }
                    _ => OperationState::Failed(FS_ERR_TOO_LARGE),
                },
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::Remove { path } => {
            let _ = path;
            match crate::r::fs::trueosfs::authorized::remove(actor, disk, selected_path, None).await.map_err(|error| match error { crate::r::fs::trueosfs::RemoveNodeError::Device(error) => error, _ => crate::disc::block::Error::InvalidParam }) {
                Ok(true) => OperationState::Unit,
                Ok(false) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(error) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::RemoveLeaf { kind, .. } => {
            use crate::r::fs::trueosfs::RemoveNodeError;
            match crate::r::fs::trueosfs::authorized::remove(actor, disk, selected_path, Some(*kind)).await {
                Ok(true) => OperationState::Unit,
                Ok(false) => OperationState::Failed(FS_ERR_NOT_FOUND),
                Err(RemoveNodeError::KindMismatch) => OperationState::Failed(FS_ERR_BAD_PATH),
                Err(RemoveNodeError::NotEmpty) => OperationState::Failed(FS_ERR_ALREADY_EXISTS),
                Err(RemoveNodeError::NotCommitted) => OperationState::Failed(FS_ERR_IO),
                Err(RemoveNodeError::Device(error)) => OperationState::Failed(map_block_error(error)),
            }
        }
        RequestKind::FileObject(_) => unreachable!(),
        RequestKind::ListMounts => unreachable!(),
        RequestKind::Rename { .. } => unreachable!(),
    }
}

async fn process_owned_request(request: Request) {
    if !begin_request(&request) {
        finish_request(&request, None);
        return;
    }
    let state = process(&request).await;
    finish_request(&request, Some(state));
}

// No Send bound: all filesystem and block futures remain on the BSP executor.
type ActiveRequest = Pin<Box<dyn Future<Output = ()>>>;

fn poll_request_batch(active: &mut Vec<ActiveRequest>, cx: &mut Context<'_>) {
    while let Some(request) = take_request() {
        active.push(Box::pin(process_owned_request(request)));
    }
    let mut index = 0;
    while index < active.len() {
        if active[index].as_mut().poll(cx).is_ready() {
            drop(active.swap_remove(index));
        } else {
            index += 1;
        }
    }
    // Completing an owner exposes its next FIFO request. Backfill the freed
    // slots, then poll them on the next turn instead of waiting for an arrival
    // that may never come. A blocked owner alone never causes a busy poll.
    let mut admitted = false;
    while let Some(request) = take_request() {
        active.push(Box::pin(process_owned_request(request)));
        admitted = true;
    }
    if admitted {
        cx.waker().wake_by_ref();
    }
}

#[trueos_executor::task]
pub async fn service_task() {
    let mut active = Vec::with_capacity(ASYNC_FS_MAX_ACTIVE);
    loop {
        // Observe and register before inspecting requests. Notifications during
        // this gap remain visible through the WaitQueue generation counter.
        let observed = ASYNC_FS_WAIT.observe();
        let mut arrival = pin!(ASYNC_FS_WAIT.wait_after(observed));
        poll_fn(|cx| {
            let notified = arrival.as_mut().poll(cx).is_ready();
            poll_request_batch(&mut active, cx);
            if notified { Poll::Ready(()) } else { Poll::Pending }
        }).await;
    }
}

fn parse_path(path_ptr: *const u8, path_len: usize, allow_empty: bool) -> Result<String, i32> {
    if (path_ptr.is_null() && path_len != 0) || (!allow_empty && path_len == 0) {
        return Err(FS_ERR_BAD_PARAM);
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return Err(FS_ERR_TOO_LARGE);
    }
    let bytes = if path_len == 0 {
        &[][..]
    } else {
        unsafe { core::slice::from_raw_parts(path_ptr, path_len) }
    };
    let path = core::str::from_utf8(bytes).map_err(|_| FS_ERR_BAD_UTF8)?;
    if is_virtual_write(path) { return Ok(String::from(path)); }
    super::env::resolve_fs_path(path, allow_empty).ok_or(FS_ERR_BAD_PATH)
}

#[inline]
fn direct_owner() -> u32 {
    super::runtime_context_key()
}

fn guest_start(op: u32, path: &str) -> i32 {
    let (status, value) = trueos_vm::vmcall::call_with_payload(op, 0, 0, path.as_bytes(), &mut []);
    if status == trueos_vm::vmcall::STATUS_OK {
        (value as i64) as i32
    } else {
        FS_ERR_BAD_PARAM
    }
}

fn guest_write_begin(path: &str, total_len: usize) -> i32 {
    let (status, value) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_ASYNC_FS_WRITE_BEGIN,
        total_len as u64,
        0,
        path.as_bytes(),
        &mut [],
    );
    if status == trueos_vm::vmcall::STATUS_OK {
        (value as i64) as i32
    } else {
        FS_ERR_BAD_PARAM
    }
}

fn guest_typed_write_begin(path: &str, total_len: usize, content_type: u32) -> i32 {
    let (status, value) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_ASYNC_FS_TYPED_WRITE_BEGIN,
        total_len as u64,
        content_type as u64,
        path.as_bytes(),
        &mut [],
    );
    if status == trueos_vm::vmcall::STATUS_OK {
        (value as i64) as i32
    } else {
        FS_ERR_BAD_PARAM
    }
}

fn guest_checked_write_begin(
    path: &str, total_len: usize, content_type: u32, options: CheckedWriteOptions,
) -> i32 {
    let mut payload = Vec::with_capacity(36 + path.len());
    let flags = u32::from(options.create_new) | (u32::from(options.expected_sha256.is_some()) << 1)
        | (u32::from(options.infer_blob) << 2) | (u32::from(options.reset_blob) << 3);
    payload.extend_from_slice(&flags.to_le_bytes());
    payload.extend_from_slice(&options.expected_sha256.unwrap_or([0; 32]));
    payload.extend_from_slice(path.as_bytes());
    if payload.len() > trueos_vm::vmcall::PAYLOAD_CAP { return FS_ERR_TOO_LARGE; }
    let (status, value) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_ASYNC_FS_CHECKED_WRITE_BEGIN_V1,
        total_len as u64, content_type as u64, &payload, &mut [],
    );
    if status == trueos_vm::vmcall::STATUS_OK { (value as i64) as i32 }
    else { FS_ERR_BAD_PARAM }
}

fn guest_rename_start(source: &str, destination: &str, replace_file: bool) -> i32 {
    let Some(payload_len) = 4usize
        .checked_add(source.len())
        .and_then(|len| len.checked_add(destination.len()))
    else {
        return FS_ERR_TOO_LARGE;
    };
    if payload_len > trueos_vm::vmcall::PAYLOAD_CAP || source.len() > u32::MAX as usize {
        return FS_ERR_TOO_LARGE;
    }
    let mut payload = Vec::with_capacity(payload_len);
    payload.extend_from_slice(&(source.len() as u32).to_le_bytes());
    payload.extend_from_slice(source.as_bytes());
    payload.extend_from_slice(destination.as_bytes());
    let (status, value) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_ASYNC_FS_RENAME_START,
        u64::from(replace_file),
        0,
        payload.as_slice(),
        &mut [],
    );
    if status == trueos_vm::vmcall::STATUS_OK {
        (value as i64) as i32
    } else {
        FS_ERR_BAD_PARAM
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_read_start(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    // Virtual files are VM-local host streams, not members of the app's
    // TrueOSFS root. Preserve the namespace before normal path resolution.
    if !path_ptr.is_null() && path_len <= ASYNC_FS_MAX_VIRTUAL_READ_PATH {
        let raw_path = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
        if let Ok(path) = core::str::from_utf8(raw_path)
            && is_virtual_read(path)
        {
            return if crate::hv::current_hull_guest_context_vm_id().is_some() {
                guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_READ_START, path)
            } else {
                start_read(direct_owner(), String::from(path))
            };
        }
    }
    let path = match parse_path(path_ptr, path_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_READ_START, path.as_str())
    } else {
        start_read(direct_owner(), path)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_write_begin(
    path_ptr: *const u8,
    path_len: usize,
    total_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_write_begin(path.as_str(), total_len)
    } else {
        start_write(direct_owner(), path, total_len)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_typed_write_begin(
    path_ptr: *const u8,
    path_len: usize,
    total_len: usize,
    content_type: u32,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    let id = crate::r::fs::trueosfs::ContentTypeId::from_raw(content_type);
    if id == crate::r::fs::trueosfs::ContentTypeId::NONE {
        crate::r::fs::trueosfs::record_type_reject(
            crate::r::fs::trueosfs::ContentIdentityRejectReason::TypeRequired,
        );
        return FS_ERR_TYPE_REQUIRED;
    }
    if !id.is_registered() {
        crate::r::fs::trueosfs::record_type_reject(
            crate::r::fs::trueosfs::ContentIdentityRejectReason::UnregisteredType,
        );
        return FS_ERR_BAD_PARAM;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_typed_write_begin(path.as_str(), total_len, content_type)
    } else {
        start_write_typed(direct_owner(), path, total_len, id)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_checked_write_begin_v1(
    path_ptr: *const u8,
    path_len: usize,
    total_len: usize,
    content_type: u32,
    flags: u32,
    expected_sha256: *const u8,
) -> i32 {
    if !matches!(flags, 0 | 1 | 2 | 6 | 10) || (flags & 2 != 0 && expected_sha256.is_null()) {
        return FS_ERR_BAD_PARAM;
    }
    let path = match parse_path(path_ptr, path_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    let id = crate::r::fs::trueosfs::ContentTypeId::from_raw(content_type);
    if id == crate::r::fs::trueosfs::ContentTypeId::NONE { return FS_ERR_TYPE_REQUIRED; }
    if !id.is_registered() || path.starts_with("vFile:")
        || (flags == 10 && (total_len != 0 || id != crate::r::fs::trueosfs::ContentTypeId::BLOB))
    { return FS_ERR_BAD_PARAM; }
    let hash = if flags & 2 != 0 {
        let mut hash = [0u8; 32];
        hash.copy_from_slice(unsafe { core::slice::from_raw_parts(expected_sha256, 32) });
        Some(hash)
    } else { None };
    let options = CheckedWriteOptions { create_new: flags == 1, infer_blob: flags == 6, reset_blob: flags == 10, expected_sha256: hash };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_checked_write_begin(path.as_str(), total_len, content_type, options)
    } else {
        start_write_checked(direct_owner(), path, total_len, id, options)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_write_chunk(
    id: u32,
    offset: usize,
    data_ptr: *const u8,
    data_len: usize,
) -> i32 {
    if data_ptr.is_null() && data_len != 0 {
        return FS_ERR_BAD_PARAM;
    }
    let data = if data_len == 0 {
        &[][..]
    } else {
        unsafe { core::slice::from_raw_parts(data_ptr, data_len) }
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let mut sent = 0usize;
        while sent < data.len() {
            let end =
                core::cmp::min(sent.saturating_add(trueos_vm::vmcall::PAYLOAD_CAP), data.len());
            let (call_status, value) = trueos_vm::vmcall::call_with_payload(
                trueos_vm::vmcall::OP_BP_ASYNC_FS_WRITE_CHUNK,
                id as u64,
                offset.saturating_add(sent) as u64,
                &data[sent..end],
                &mut [],
            );
            let rc = if call_status == trueos_vm::vmcall::STATUS_OK {
                (value as i64) as i32
            } else {
                FS_ERR_BAD_PARAM
            };
            if rc != 0 {
                return rc;
            }
            sent = end;
        }
        0
    } else {
        write_chunk(direct_owner(), id, offset, data)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_async_fs_write_commit(id: u32) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (call_status, value) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_ASYNC_FS_WRITE_COMMIT, id as u64, 0);
        if call_status == trueos_vm::vmcall::STATUS_OK {
            (value as i64) as i32
        } else {
            FS_ERR_BAD_PARAM
        }
    } else {
        write_commit(direct_owner(), id)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_create_dir_all_start(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, true) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_CREATE_DIR_ALL_START, path.as_str())
    } else {
        start_create_dir_all(direct_owner(), path)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_create_dir_start_v1(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, true) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_CREATE_DIR_START_V1, path.as_str())
    } else {
        start_create_dir(direct_owner(), path)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_remove_leaf_start_v1(
    path_ptr: *const u8,
    path_len: usize,
    expected_kind: u32,
) -> i32 {
    let kind = match expected_kind {
        1 => crate::r::fs::trueosfs::NodeKind::File,
        2 => crate::r::fs::trueosfs::NodeKind::Directory,
        _ => return FS_ERR_BAD_PARAM,
    };
    let path = match parse_path(path_ptr, path_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, value) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_ASYNC_FS_REMOVE_LEAF_START_V1,
            expected_kind as u64, 0, path.as_bytes(), &mut [],
        );
        if status == trueos_vm::vmcall::STATUS_OK { (value as i64) as i32 }
        else { FS_ERR_BAD_PARAM }
    } else {
        start_remove_leaf(direct_owner(), path, kind)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_stat_start(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, true) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_STAT_START, path.as_str())
    } else {
        start_stat(direct_owner(), path)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_typed_stat_start(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, true) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_TYPED_STAT_START, path.as_str())
    } else {
        start_typed_stat(direct_owner(), path)
    }
}

/// Metadata v2: the 24-byte v1 result followed by a committed revision u64.
/// Revision is an append-only record address, not a wall-clock timestamp.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_metadata_start_v2(path_ptr: *const u8, path_len: usize) -> i32 {
    let path = match parse_path(path_ptr, path_len, true) { Ok(path) => path, Err(code) => return code };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_METADATA_START_V2, path.as_str())
    } else { start_metadata_v2(direct_owner(), path) }
}

/// Start a metadata-only read of the `RecordKey` stored in a TRUEOSFS file header.
///
/// The result is a fixed 56-byte wire record: kind (0 = FFA, 1 = key), seven
/// reserved bytes, provider id (16 bytes), and key handle (32 bytes).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_record_key_start(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_RECORD_KEY_START, path.as_str())
    } else {
        start_record_key(direct_owner(), path)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_list_dir_start(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, true) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_LIST_DIR_START, path.as_str())
    } else {
        start_list_dir(direct_owner(), path)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_typed_list_dir_start(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, true) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_TYPED_LIST_DIR_START, path.as_str())
    } else {
        start_typed_list_dir(direct_owner(), path)
    }
}

/// Enumerate every mounted TRUEOSFS root visible to a host-granted explorer.
///
/// The result uses the normal async result functions and contains one UTF-8
/// TSV record per mount: selector, label, primary flag, read-only flag.
#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_async_fs_list_mounts_start() -> i32 {
    if !super::env::trueosfs_scope_granted() {
        return FS_ERR_BAD_PATH;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (call_status, value) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_ASYNC_FS_LIST_MOUNTS_START, 0, 0);
        if call_status == trueos_vm::vmcall::STATUS_OK {
            (value as i64) as i32
        } else {
            FS_ERR_BAD_PARAM
        }
    } else {
        start_list_mounts(direct_owner())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_remove_start(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_start(trueos_vm::vmcall::OP_BP_ASYNC_FS_REMOVE_START, path.as_str())
    } else {
        start_remove(direct_owner(), path)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_rename_start(
    source_ptr: *const u8,
    source_len: usize,
    destination_ptr: *const u8,
    destination_len: usize,
) -> i32 {
    unsafe {
        rename_start_with_policy(source_ptr, source_len, destination_ptr, destination_len, false)
    }
}

/// Native namespace rename policy: bit 0 permits replacing an existing file.
/// Namespace checks and publication remain under the filesystem write lease.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_rename_start_v2(
    source_ptr: *const u8, source_len: usize,
    destination_ptr: *const u8, destination_len: usize,
    flags: u32,
) -> i32 {
    if flags > 1 { return FS_ERR_BAD_PARAM; }
    unsafe { rename_start_with_policy(source_ptr, source_len, destination_ptr, destination_len, flags == 1) }
}

/// POSIX file replacement uses the same operation and ownership transport as
/// ordinary rename. Native no-replace callers retain their existing contract.
pub(crate) unsafe fn rename_replace_start(
    source_ptr: *const u8,
    source_len: usize,
    destination_ptr: *const u8,
    destination_len: usize,
) -> i32 {
    unsafe {
        rename_start_with_policy(source_ptr, source_len, destination_ptr, destination_len, true)
    }
}

unsafe fn rename_start_with_policy(
    source_ptr: *const u8,
    source_len: usize,
    destination_ptr: *const u8,
    destination_len: usize,
    replace_file: bool,
) -> i32 {
    let source = match parse_path(source_ptr, source_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    let destination = match parse_path(destination_ptr, destination_len, false) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rename_start(source.as_str(), destination.as_str(), replace_file)
    } else {
        start_rename_with_policy(direct_owner(), source, destination, replace_file)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_async_fs_status(id: u32) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (call_status, value) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_ASYNC_FS_STATUS, id as u64, 0);
        return if call_status == trueos_vm::vmcall::STATUS_OK {
            (value as i64) as i32
        } else {
            FS_ERR_BAD_PARAM
        };
    }
    status(direct_owner(), id)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_async_fs_result_len(id: u32) -> isize {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (call_status, value) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_ASYNC_FS_RESULT_LEN, id as u64, 0);
        return if call_status == trueos_vm::vmcall::STATUS_OK {
            (value as i64) as isize
        } else {
            FS_ERR_BAD_PARAM as isize
        };
    }
    result_len(direct_owner(), id)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_result_read(
    id: u32,
    offset: usize,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if out_ptr.is_null() && out_cap != 0 {
        return FS_ERR_BAD_PARAM as isize;
    }
    let out = if out_cap == 0 {
        &mut [][..]
    } else {
        unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) }
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let want = core::cmp::min(out.len(), trueos_vm::vmcall::PAYLOAD_CAP);
        let packed = ((offset as u64) << 32) | want as u64;
        let (call_status, value) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_ASYNC_FS_RESULT_READ,
            id as u64,
            packed,
            &[],
            &mut out[..want],
        );
        return if call_status == trueos_vm::vmcall::STATUS_OK {
            (value as i64) as isize
        } else {
            FS_ERR_BAD_PARAM as isize
        };
    }
    result_read(direct_owner(), id, offset, out)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_async_fs_discard(id: u32) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (call_status, value) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_ASYNC_FS_DISCARD, id as u64, 0);
        return if call_status == trueos_vm::vmcall::STATUS_OK {
            (value as i64) as i32
        } else {
            FS_ERR_BAD_PARAM
        };
    }
    discard(direct_owner(), id)
}

/// Versioned, read-only content selection. Results use the TFS1 wire format.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_async_fs_select_files_start_v1(
    path_ptr: *const u8,
    path_len: usize,
    content_type: u32,
    max_depth: u32,
) -> i32 {
    let path = match parse_path(path_ptr, path_len, true) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, value) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_ASYNC_FS_SELECT_FILES_START_V1,
            content_type as u64,
            max_depth as u64,
            path.as_bytes(),
            &mut [],
        );
        if status == trueos_vm::vmcall::STATUS_OK {
            (value as i64) as i32
        } else {
            FS_ERR_BAD_PARAM
        }
    } else {
        start_select_files(direct_owner(), path, content_type, max_depth as u64)
    }
}
