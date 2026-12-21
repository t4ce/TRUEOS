extern crate alloc;

pub use crate::r::cabi_codes::*;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::{
    fmt,
    sync::atomic::{AtomicU32, Ordering},
};
use log_os_core::LogLevel;

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsoleStream {
    Out = 1,
    Err = 2,
}

struct StreamTextBuffers {
    stdout: String,
    stderr: String,
}

impl StreamTextBuffers {
    fn new() -> Self {
        Self {
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn pending_mut(&mut self, stream: ConsoleStream) -> &mut String {
        match stream {
            ConsoleStream::Out => &mut self.stdout,
            ConsoleStream::Err => &mut self.stderr,
        }
    }
}

static CABI_TEXT_BUFFERS: spin::Mutex<BTreeMap<u32, StreamTextBuffers>> =
    spin::Mutex::new(BTreeMap::new());

const CABI_LOG_TARGET_MAX: usize = 256;
const CABI_LOG_MESSAGE_MAX: usize = 64 * 1024;

fn current_cpu_key() -> u32 {
    super::runtime_context_key()
}

fn level_from_tag(level: &str) -> Option<LogLevel> {
    match level {
        "ERROR" => Some(LogLevel::Error),
        "IMPORTANT" => Some(LogLevel::Important),
        "WARN" => Some(LogLevel::Warn),
        "ONCE" => Some(LogLevel::Once),
        "INFO" => Some(LogLevel::Info),
        "DEBUG" => Some(LogLevel::Debug),
        "TRACE" => Some(LogLevel::Trace),
        _ => None,
    }
}

fn parse_structured_guest_log(line: &str) -> Option<(&str, LogLevel, &str)> {
    let rest = line.strip_prefix('[')?;
    let end = rest.find(']')?;
    let header = &rest[..end];
    let message = rest[end + 1..].trim_start();
    let split = header.rfind(':')?;
    let source = &header[..split];
    let level = level_from_tag(&header[split + 1..])?;
    if source.is_empty() {
        return None;
    }
    Some((source, level, message))
}

fn emit_guest_log_line(source: &str, level: LogLevel, message: &str) {
    crate::log_os::log_with_area_purpose(
        crate::log_os::flags::LogArea::Blueprint,
        level,
        Some(crate::log_os::purpose_for_level(level)),
        format_args!("{}: {}\n", source, message),
    );
}

fn plain_stream_level(stream: ConsoleStream, line: &str) -> LogLevel {
    if stream != ConsoleStream::Err {
        return LogLevel::Info;
    }

    let line = line.trim_start();
    if line.starts_with("error[") || line.starts_with("error:") {
        LogLevel::Error
    } else if line.starts_with("warning[") || line.starts_with("warning:") {
        LogLevel::Warn
    } else {
        LogLevel::Info
    }
}

fn emit_plain_stream_line(stream: ConsoleStream, line: &str) {
    crate::log_os::log_with_area_level(
        crate::log_os::flags::LogArea::Global,
        plain_stream_level(stream, line),
        format_args!("{}\n", line),
    );
}



fn process_text_stream_impl(
    stream: ConsoleStream,
    text: &str,
    mut emit_line: impl FnMut(ConsoleStream, &str),
) {
    let cpu = current_cpu_key();
    let mut lines = VecDeque::new();

    {
        let mut buffers = CABI_TEXT_BUFFERS.lock();
        let pending = buffers
            .entry(cpu)
            .or_insert_with(StreamTextBuffers::new)
            .pending_mut(stream);
        pending.push_str(text);

        while let Some(newline_idx) = pending.find('\n') {
            let mut line = String::from(&pending[..newline_idx]);
            if line.ends_with('\r') {
                line.pop();
            }
            lines.push_back(line);
            pending.drain(..=newline_idx);
        }
    }

    for line in lines {
        emit_line(stream, line.as_str());
    }
}

fn process_text_stream(stream: ConsoleStream, text: &str) {
    process_text_stream_impl(stream, text, |stream, line| {
        if let Some((source, level, message)) = parse_structured_guest_log(line) {
            emit_guest_log_line(source, level, message);
        } else {
            emit_plain_stream_line(stream, line);
        }
    });
}

fn guest_shell_attached_write(data: &[u8]) -> usize {
    guest_shell_write_op(trueos_vm::vmcall::OP_BP_SHELL_ATTACHED_WRITE, data)
}



fn guest_shell_write_op(op: u32, data: &[u8]) -> usize {
    let mut written = 0usize;
    while written < data.len() {
        let end = core::cmp::min(written + trueos_vm::vmcall::PAYLOAD_CAP, data.len());
        let chunk = &data[written..end];
        let (status, count) = trueos_vm::vmcall::call_with_payload(op, 0, 0, chunk, &mut []);
        if status != trueos_vm::vmcall::STATUS_OK {
            break;
        }
        let count = core::cmp::min(count as usize, chunk.len());
        if count == 0 {
            break;
        }
        written = written.saturating_add(count);
    }
    written
}

#[inline]
pub fn write_console_bytes(stream: ConsoleStream, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }

    if crate::hv::current_guest_execution_context_vm_id().is_some() {
        let _ = unsafe { trueos_cabi_shell_attached_write(bytes.as_ptr(), bytes.len()) };
        return;
    }

    match core::str::from_utf8(bytes) {
        Ok(text) => process_text_stream(stream, text),
        Err(_) => {
            let text = alloc::string::String::from_utf8_lossy(bytes);
            process_text_stream(stream, text.as_ref());
        }
    }
}

pub fn write_raw_console_bytes(bytes: &[u8]) -> usize {
    konsole_write_bytes(bytes)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_write(stream: u32, bytes: *const u8, len: usize) {
    if bytes.is_null() || len == 0 {
        return;
    }

    let stream = match stream {
        1 => ConsoleStream::Out,
        2 => ConsoleStream::Err,
        _ => ConsoleStream::Out,
    };
    let slice = unsafe { core::slice::from_raw_parts(bytes, len) };
    write_console_bytes(stream, slice);
}

/// Structured runtime log entry from a dynamically loaded blueprint.
///
/// This is intentionally separate from `trueos_cabi_write`: application log
/// records belong in the global `log_os` router and must not be mixed into a
/// rich terminal's byte stream. The numeric levels match `trueos::logl`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_log(
    level_code: u32,
    target_ptr: *const u8,
    target_len: usize,
    message_ptr: *const u8,
    message_len: usize,
) -> i32 {
    let query = level_code & v::vsys::LOG_FLAG_QUERY_ENABLED != 0;
    let level = match level_code & !v::vsys::LOG_FLAG_QUERY_ENABLED {
        trueos_vm::vmcall::BP_LOG_LEVEL_ERROR => LogLevel::Error,
        trueos_vm::vmcall::BP_LOG_LEVEL_WARN => LogLevel::Warn,
        trueos_vm::vmcall::BP_LOG_LEVEL_INFO => LogLevel::Info,
        trueos_vm::vmcall::BP_LOG_LEVEL_DEBUG => LogLevel::Debug,
        trueos_vm::vmcall::BP_LOG_LEVEL_TRACE => LogLevel::Trace,
        trueos_vm::vmcall::BP_LOG_LEVEL_IMPORTANT => LogLevel::Important,
        trueos_vm::vmcall::BP_LOG_LEVEL_ONCE => LogLevel::Once,
        _ => return -1,
    };
    if target_ptr.is_null()
        || target_len == 0
        || target_len > CABI_LOG_TARGET_MAX
        || message_len > CABI_LOG_MESSAGE_MAX
        || (message_ptr.is_null() && message_len != 0)
    {
        return -1;
    }

    let target_bytes = unsafe { core::slice::from_raw_parts(target_ptr, target_len) };
    let message_bytes = if message_len == 0 {
        &[][..]
    } else {
        unsafe { core::slice::from_raw_parts(message_ptr, message_len) }
    };
    let Ok(target) = core::str::from_utf8(target_bytes) else {
        return -1;
    };
    let Ok(message) = core::str::from_utf8(message_bytes) else {
        return -1;
    };
    let message = message.trim_end_matches(&['\r', '\n'][..]);
    if query && message_len != 0 { return -1; }
    let purpose = crate::log_os::purpose_for_level(level);

    // A Hull owns a private copy of kernel static state. Routing a structured
    // Blueprint record through the guest's local LogOs instance therefore
    // cannot publish it to the BSP diagnostic stream. Use one atomic, typed
    // VMCall record so the host is the sole LogOs owner and the message never
    // enters the attached terminal data plane.
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let target_len = target_bytes.len().min(trueos_vm::vmcall::PAYLOAD_CAP);
        let mut message_len = message
            .len()
            .min(trueos_vm::vmcall::PAYLOAD_CAP.saturating_sub(target_len));
        while !message.is_char_boundary(message_len) {
            message_len = message_len.saturating_sub(1);
        }
        let mut record = Vec::with_capacity(target_len.saturating_add(message_len));
        record.extend_from_slice(&target_bytes[..target_len]);
        record.extend_from_slice(&message.as_bytes()[..message_len]);
        let (status, accepted) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_LOG_RECORD_V1,
            u64::from(level_code),
            target_len as u64,
            record.as_slice(),
            &mut [],
        );
        if query {
            return if status == trueos_vm::vmcall::STATUS_OK { i32::from(accepted != 0) } else { -1 };
        }
        return if status == trueos_vm::vmcall::STATUS_OK && accepted as usize == record.len() {
            0
        } else {
            -1
        };
    }

    if query {
        return i32::from(crate::log_os::flags::area_log_enabled(
            crate::log_os::flags::LogArea::Apps, level));
    }

    crate::log_os::log_with_area_purpose(
        crate::log_os::flags::LogArea::Apps,
        level,
        Some(purpose),
        format_args!("{}: {}\n", target, message),
    );
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_poll_once() {
    if crate::r::threads::yield_now() {
        return;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        crate::hv::vmcall::guest_yield();
        return;
    }
    if crate::hv::current_guest_execution_context_vm_id().is_some() {
        crate::wait::spin_step_no_exec();
        return;
    }
    crate::wait::spin_step();
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_sleep_ms(ms: u64) {
    if crate::r::threads::sleep(ms) {
        return;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        for chunk in sleep_chunks(ms) {
            trueos_vm::vmcall::sleep_ms(chunk);
        }
        return;
    }
    let native_guest = crate::hv::current_guest_execution_context_vm_id().is_some();
    for chunk in sleep_chunks(ms) {
        if native_guest {
            let _ = crate::wait::spin_until_timeout_no_exec(chunk, || false);
        } else {
            let _ = crate::wait::spin_until_timeout(chunk, || false);
        }
    }
}

fn sleep_chunks(mut remaining: u64) -> impl Iterator<Item = u64> {
    core::iter::from_fn(move || {
        if remaining == 0 {
            return None;
        }
        let chunk = remaining.min(crate::hv::vmcall::MAX_GUEST_SLEEP_MS);
        remaining -= chunk;
        Some(chunk)
    })
}

#[cfg(test)]
mod native_sleep_tests {
    use super::sleep_chunks;

    #[test]
    fn sleep_keeps_the_remainder_after_the_hull_request_limit() {
        assert_eq!(sleep_chunks(0).next(), None);
        assert_eq!(sleep_chunks(1).next(), Some(1));
        let mut chunks = sleep_chunks(11_001);
        assert_eq!(chunks.next(), Some(10_000));
        assert_eq!(chunks.next(), Some(1_001));
        assert_eq!(chunks.next(), None);
        assert_eq!(sleep_chunks(20_000).sum::<u64>(), 20_000);
        assert!(sleep_chunks(u64::MAX).take(3).all(|chunk| chunk == 10_000));
    }
}

#[inline]
pub(crate) fn fs_error_to_code(err: super::kfs::FsError) -> i32 {
    use super::kfs::FsError;
    match err {
        FsError::NoRoot => FS_ERR_NOT_FOUND,
        FsError::BadPath => FS_ERR_BAD_PATH,
        FsError::NoSpace => FS_ERR_NO_SPACE,
        FsError::NotFound => FS_ERR_NOT_FOUND,
        FsError::AlreadyExists => FS_ERR_ALREADY_EXISTS,
        FsError::TypeRequired => FS_ERR_TYPE_REQUIRED,
        FsError::TypeMismatch => FS_ERR_TYPE_MISMATCH,
        FsError::PermissionDenied => FS_ERR_PERMISSION_DENIED,
        FsError::Device(e) => match e {
            crate::disc::block::Error::PermissionDenied => FS_ERR_PERMISSION_DENIED,
            crate::disc::block::Error::InvalidParam => FS_ERR_BAD_PARAM,
            crate::disc::block::Error::OutOfBounds => FS_ERR_BAD_PARAM,
            crate::disc::block::Error::NotReady => FS_ERR_NOT_FOUND,
            crate::disc::block::Error::NotSupported => FS_ERR_IO,
            crate::disc::block::Error::Timeout => FS_ERR_IO,
            crate::disc::block::Error::Io => FS_ERR_IO,
            crate::disc::block::Error::Corrupted => FS_ERR_IO,
            crate::disc::block::Error::DmaUnavailable => FS_ERR_IO,
            crate::disc::block::Error::MmioMapFailed => FS_ERR_IO,
        },
    }
}

#[inline]
fn fs_rc_name(rc: i32) -> &'static str {
    core::str::from_utf8(cabi_rc_name(rc)).unwrap_or("UNKNOWN")
}

#[inline]
fn should_log_fs_cabi_path_fail(op: &str, rc: i32) -> bool {
    if rc >= 0 {
        return false;
    }

    if rc == FS_ERR_NOT_FOUND && matches!(op, "read_len" | "read_chunk") {
        return false;
    }

    true
}

fn log_fs_cabi_path_fail(op: &str, raw: &str, resolved: Option<&str>, detail: &str, rc: i32) {
    if !should_log_fs_cabi_path_fail(op, rc) {
        return;
    }
    match resolved {
        Some(resolved) => crate::log!(
            "fs-cabi: {op} failed raw={raw} resolved={resolved} {detail} rc={rc} {}\n",
            fs_rc_name(rc)
        ),
        None => crate::log!(
            "fs-cabi: {op} failed raw={raw} resolved=<none> {detail} rc={rc} {}\n",
            fs_rc_name(rc)
        ),
    }
}

fn log_fs_cabi_handle_fail(op: &str, handle: u32, detail: &str, rc: i32) {
    if rc >= 0 {
        return;
    }
    crate::log!("fs-cabi: {op} failed handle={handle} {detail} rc={rc} {}\n", fs_rc_name(rc));
}

#[inline]
fn vmcall_signed(data: u64) -> isize {
    (data as i64) as isize
}

#[inline]
fn vmcall_signed_i32(data: u64) -> i32 {
    (data as i64) as i32
}

pub(crate) fn fs_read_file_len_host(path: &str) -> isize {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "read_len",
            path,
            None,
            "reason=raw-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE as isize;
    }
    let Some(path) = super::env::resolve_fs_path(path, false) else {
        log_fs_cabi_path_fail("read_len", path, None, "reason=resolve-failed", FS_ERR_BAD_PATH);
        return FS_ERR_BAD_PATH as isize;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "read_len",
            path.as_str(),
            Some(path.as_str()),
            "reason=resolved-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE as isize;
    }
    match super::kfs::read_file_len(path.as_str()) {
        Ok(len) => {
            if path.contains("ggml-tiny") {
                crate::log!("fs-cabi: read_len ok resolved={} len={}\n", path.as_str(), len);
            }
            len as isize
        }
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_path_fail("read_len", path.as_str(), Some(path.as_str()), "", rc);
            rc as isize
        }
    }
}

const MODEL_READ_PROGRESS_STEP: usize = 4 * 1024 * 1024;

fn should_log_model_read_chunk(path: &str, offset: usize, cap: usize, got: usize) -> bool {
    if !path.contains("ggml-tiny") {
        return false;
    }
    if offset == 0 || got == 0 {
        return true;
    }
    if cap < trueos_vm::vmcall::PAYLOAD_CAP {
        return true;
    }
    let end = offset.saturating_add(got);
    (offset / MODEL_READ_PROGRESS_STEP) != (end / MODEL_READ_PROGRESS_STEP)
}

pub(crate) fn fs_read_file_chunk_host(path: &str, offset: usize, out: &mut [u8]) -> isize {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "read_chunk",
            path,
            None,
            "reason=raw-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE as isize;
    }
    let Some(path) = super::env::resolve_fs_path(path, false) else {
        log_fs_cabi_path_fail("read_chunk", path, None, "reason=resolve-failed", FS_ERR_BAD_PATH);
        return FS_ERR_BAD_PATH as isize;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "read_chunk",
            path.as_str(),
            Some(path.as_str()),
            "reason=resolved-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE as isize;
    }
    match super::kfs::read_file_range(path.as_str(), offset as u64, out) {
        Ok(got) => {
            if should_log_model_read_chunk(path.as_str(), offset, out.len(), got) {
                let end = offset.saturating_add(got);
                crate::log!(
                    "fs-cabi: read_chunk progress resolved={} offset={} end={} cap={} got={} mib={}\n",
                    path.as_str(),
                    offset,
                    end,
                    out.len(),
                    got,
                    end / (1024 * 1024)
                );
            }
            got as isize
        }
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_path_fail("read_chunk", path.as_str(), Some(path.as_str()), "", rc);
            rc as isize
        }
    }
}

pub(crate) fn fs_write_begin_host(path: &str, total_len: u64) -> i64 {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "write_begin",
            path,
            None,
            "reason=raw-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE as i64;
    }
    let raw = path;
    let Some(path) = super::env::resolve_fs_path(path, false) else {
        log_fs_cabi_path_fail("write_begin", raw, None, "reason=resolve-failed", FS_ERR_BAD_PATH);
        return FS_ERR_BAD_PATH as i64;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "write_begin",
            raw,
            Some(path.as_str()),
            "reason=resolved-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE as i64;
    }
    match super::kfs::write_file_begin(path.as_str(), total_len) {
        Ok(h) => {
            if path.starts_with("apps/") {
                crate::log!(
                    "fs-cabi: write_begin ok resolved={} len={} handle={}\n",
                    path.as_str(),
                    total_len,
                    h
                );
            }
            h as i64
        }
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_path_fail(
                "write_begin",
                raw,
                Some(path.as_str()),
                alloc::format!("len={total_len}").as_str(),
                rc,
            );
            rc as i64
        }
    }
}

pub(crate) fn fs_typed_write_begin_host(
    path: &str,
    total_len: u64,
    content_type: crate::r::fs::trueosfs::ContentTypeId,
) -> i64 {
    if content_type == crate::r::fs::trueosfs::ContentTypeId::NONE {
        crate::r::fs::trueosfs::record_type_reject(
            crate::r::fs::trueosfs::ContentIdentityRejectReason::TypeRequired,
        );
        return FS_ERR_TYPE_REQUIRED as i64;
    }
    if !content_type.is_registered() {
        crate::r::fs::trueosfs::record_type_reject(
            crate::r::fs::trueosfs::ContentIdentityRejectReason::UnregisteredType,
        );
        return FS_ERR_BAD_PARAM as i64;
    }
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE as i64;
    }
    let Some(path) = super::env::resolve_fs_path(path, false) else {
        return FS_ERR_BAD_PATH as i64;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE as i64;
    }
    match super::kfs::write_file_begin_typed(path.as_str(), total_len, content_type) {
        Ok(handle) => handle as i64,
        Err(error) => fs_error_to_code(error) as i64,
    }
}

pub(crate) fn fs_write_chunk_host(handle: u32, data: &[u8]) -> i32 {
    match super::kfs::write_file_chunk(handle, data) {
        Ok(()) => 0,
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_handle_fail(
                "write_chunk",
                handle,
                alloc::format!("len={}", data.len()).as_str(),
                rc,
            );
            rc
        }
    }
}

pub(crate) fn fs_write_finish_host(handle: u32) -> i32 {
    match super::kfs::write_file_finish(handle) {
        Ok(()) => 0,
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_handle_fail("write_finish", handle, "", rc);
            rc
        }
    }
}

pub(crate) fn fs_write_abort_host(handle: u32) -> i32 {
    match super::kfs::write_file_abort(handle) {
        Ok(()) => 0,
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_handle_fail("write_abort", handle, "", rc);
            rc
        }
    }
}

pub(crate) fn fs_create_dir_all_host(path: &str) -> i32 {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "create_dir_all",
            path,
            None,
            "reason=raw-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE;
    }
    let raw = path;
    let Some(path) = super::env::resolve_fs_path(path, true) else {
        log_fs_cabi_path_fail(
            "create_dir_all",
            raw,
            None,
            "reason=resolve-failed",
            FS_ERR_BAD_PATH,
        );
        return FS_ERR_BAD_PATH;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "create_dir_all",
            raw,
            Some(path.as_str()),
            "reason=resolved-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE;
    }
    match super::kfs::create_dir_all(path.as_str()) {
        Ok(()) => 0,
        Err(error) => {
            let rc = fs_error_to_code(error);
            log_fs_cabi_path_fail("create_dir_all", raw, Some(path.as_str()), "", rc);
            rc
        }
    }
}

fn wait_for_guest_create_dir_all(path: &str) -> i32 {
    let operation = unsafe {
        super::async_fs_cabi::trueos_cabi_async_fs_create_dir_all_start(path.as_ptr(), path.len())
    };
    if operation <= 0 {
        return operation;
    }
    let operation = operation as u32;

    loop {
        match super::async_fs_cabi::trueos_cabi_async_fs_status(operation) {
            0 => {
                let _ = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_YIELD, 0, 0);
            }
            1 => {
                return super::async_fs_cabi::trueos_cabi_async_fs_discard(operation);
            }
            rc => {
                let _ = super::async_fs_cabi::trueos_cabi_async_fs_discard(operation);
                return rc;
            }
        }
    }
}

pub(crate) fn fs_exists_host(path: &str) -> i32 {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail("exists", path, None, "reason=raw-path-too-large", FS_ERR_TOO_LARGE);
        return FS_ERR_TOO_LARGE;
    }
    let raw = path;
    let Some(path) = super::env::resolve_fs_path(path, false) else {
        log_fs_cabi_path_fail("exists", raw, None, "reason=resolve-failed", FS_ERR_BAD_PATH);
        return FS_ERR_BAD_PATH;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "exists",
            raw,
            Some(path.as_str()),
            "reason=resolved-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE;
    }
    match super::kfs::exists(path.as_str()) {
        Ok(true) => 1,
        Ok(false) => 0,
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_path_fail("exists", raw, Some(path.as_str()), "", rc);
            rc
        }
    }
}

pub(crate) fn fs_stat_host(path: &str, out_kind: &mut u32, out_len: &mut u64) -> i32 {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail("stat", path, None, "reason=raw-path-too-large", FS_ERR_TOO_LARGE);
        return FS_ERR_TOO_LARGE;
    }
    let raw = path;
    let Some(path) = super::env::resolve_fs_path(path, true) else {
        log_fs_cabi_path_fail("stat", raw, None, "reason=resolve-failed", FS_ERR_BAD_PATH);
        return FS_ERR_BAD_PATH;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "stat",
            raw,
            Some(path.as_str()),
            "reason=resolved-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE;
    }
    match super::kfs::stat(path.as_str()) {
        Ok(stat) => {
            *out_kind = match stat.kind {
                super::kfs::FsNodeKind::File => 1,
                super::kfs::FsNodeKind::Directory => 2,
            };
            *out_len = stat.len;
            if path.contains("ggml-tiny") {
                crate::log!(
                    "fs-cabi: stat ok resolved={} kind={} len={}\n",
                    path.as_str(),
                    *out_kind,
                    *out_len
                );
            }
            0
        }
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_path_fail("stat", raw, Some(path.as_str()), "", rc);
            rc
        }
    }
}

pub(crate) fn fs_typed_stat_host(
    path: &str,
    out_kind: &mut u32,
    out_len: &mut u64,
    out_content_type: &mut u32,
) -> i32 {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
    let Some(path) = super::env::resolve_fs_path(path, true) else {
        return FS_ERR_BAD_PATH;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
    match super::kfs::typed_stat(path.as_str()) {
        Ok(stat) => {
            *out_kind = match stat.kind {
                super::kfs::FsNodeKind::File => 1,
                super::kfs::FsNodeKind::Directory => 2,
            };
            *out_len = stat.len;
            *out_content_type = stat.content_type.raw();
            0
        }
        Err(error) => fs_error_to_code(error),
    }
}

pub(crate) fn fs_list_dir_host_text(path: &str) -> core::result::Result<String, i32> {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "list_dir",
            path,
            None,
            "reason=raw-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return Err(FS_ERR_TOO_LARGE);
    }
    let raw = path;
    let Some(path) = super::env::resolve_fs_path(path, true) else {
        log_fs_cabi_path_fail("list_dir", raw, None, "reason=resolve-failed", FS_ERR_BAD_PATH);
        return Err(FS_ERR_BAD_PATH);
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "list_dir",
            raw,
            Some(path.as_str()),
            "reason=resolved-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return Err(FS_ERR_TOO_LARGE);
    }
    match super::kfs::list_dir(path.as_str()) {
        Ok(text) => Ok(text),
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_path_fail("list_dir", raw, Some(path.as_str()), "", rc);
            Err(rc)
        }
    }
}

pub(crate) fn fs_list_dir_host(path: &str, out_ptr: *mut u8, out_cap: usize) -> isize {
    match fs_list_dir_host_text(path) {
        Ok(text) => unsafe { copy_text(text.as_bytes(), out_ptr, out_cap) },
        Err(rc) => rc as isize,
    }
}

pub(crate) fn fs_typed_list_dir_host_bytes(path: &str) -> core::result::Result<Vec<u8>, i32> {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return Err(FS_ERR_TOO_LARGE);
    }
    let Some(path) = super::env::resolve_fs_path(path, true) else {
        return Err(FS_ERR_BAD_PATH);
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return Err(FS_ERR_TOO_LARGE);
    }
    let listing = super::kfs::list_dir_typed(path.as_str()).map_err(fs_error_to_code)?;
    super::async_fs_cabi::encode_typed_dir_listing(&listing).ok_or(FS_ERR_IO)
}

pub(crate) fn fs_typed_list_dir_host(path: &str, out_ptr: *mut u8, out_cap: usize) -> isize {
    match fs_typed_list_dir_host_bytes(path) {
        Ok(bytes) => unsafe { copy_text(bytes.as_slice(), out_ptr, out_cap) },
        Err(rc) => rc as isize,
    }
}

pub(crate) fn fs_remove_host(path: &str) -> i32 {
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail("remove", path, None, "reason=raw-path-too-large", FS_ERR_TOO_LARGE);
        return FS_ERR_TOO_LARGE;
    }
    let raw = path;
    let Some(path) = super::env::resolve_fs_path(path, false) else {
        log_fs_cabi_path_fail("remove", raw, None, "reason=resolve-failed", FS_ERR_BAD_PATH);
        return FS_ERR_BAD_PATH;
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        log_fs_cabi_path_fail(
            "remove",
            raw,
            Some(path.as_str()),
            "reason=resolved-path-too-large",
            FS_ERR_TOO_LARGE,
        );
        return FS_ERR_TOO_LARGE;
    }
    match super::kfs::remove(path.as_str()) {
        Ok(()) => 0,
        Err(e) => {
            let rc = fs_error_to_code(e);
            log_fs_cabi_path_fail("remove", raw, Some(path.as_str()), "", rc);
            rc
        }
    }
}

// Keep the large VMcall scratch buffer off the native filesystem caller's stack.
#[inline(never)]
unsafe fn guest_fs_read_file(path_bytes: &[u8], out_ptr: *mut u8, out_cap: usize) -> isize {
    if path_bytes.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return FS_ERR_TOO_LARGE as isize;
    }
    let mut bytes = [0u8; trueos_vm::vmcall::PAYLOAD_CAP];
    let (status, len) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_FS_READ_FILE,
        0,
        0,
        path_bytes,
        &mut bytes,
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return FS_ERR_BAD_PARAM as isize;
    }
    let len = vmcall_signed(len);
    if len < 0 || out_ptr.is_null() || out_cap == 0 {
        return len;
    }
    let len = len as usize;
    if out_cap < len {
        return FS_ERR_NO_SPACE as isize;
    }
    let Some(out) = crate::native_abi::abi_write_bytes(out_ptr, len) else {
        return FS_ERR_BAD_PARAM as isize;
    };

    let mut offset = 0usize;
    while offset < len {
        let want = core::cmp::min(trueos_vm::vmcall::PAYLOAD_CAP, len - offset);
        let (status, got) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_FS_READ_FILE,
            offset as u64,
            want as u64,
            path_bytes,
            &mut bytes,
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return FS_ERR_BAD_PARAM as isize;
        }
        let got = vmcall_signed(got);
        if got < 0 {
            return got;
        }
        let got = got as usize;
        if got == 0 || got > want {
            return FS_ERR_IO as isize;
        }
        out[offset..offset + got].copy_from_slice(&bytes[..got]);
        offset += got;
    }
    len as isize
}

fn guest_fs_write_begin(path_bytes: &[u8], total_len: u64, out_handle: *mut u32) -> i32 {
    if path_bytes.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return FS_ERR_TOO_LARGE;
    }
    let mut out = [0u8; 1];
    let (status, data) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_FS_WRITE_BEGIN,
        total_len,
        0,
        path_bytes,
        &mut out,
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return FS_ERR_BAD_PARAM;
    }
    let rc = data as i64;
    if rc <= 0 {
        return rc as i32;
    }
    unsafe {
        *out_handle = rc as u32;
    }
    0
}

fn guest_fs_typed_write_begin(
    path_bytes: &[u8],
    total_len: u64,
    content_type: u32,
    out_handle: *mut u32,
) -> i32 {
    if path_bytes.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return FS_ERR_TOO_LARGE;
    }
    let (status, data) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_FS_TYPED_WRITE_BEGIN,
        total_len,
        u64::from(content_type),
        path_bytes,
        &mut [],
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return FS_ERR_BAD_PARAM;
    }
    let rc = data as i64;
    if rc <= 0 {
        return rc as i32;
    }
    unsafe {
        *out_handle = rc as u32;
    }
    0
}

fn guest_fs_write_chunk(handle: u32, data: &[u8]) -> i32 {
    let mut offset = 0usize;
    while offset < data.len() {
        let end = core::cmp::min(offset + trueos_vm::vmcall::PAYLOAD_CAP, data.len());
        let mut out = [0u8; 1];
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_FS_WRITE_CHUNK,
            handle as u64,
            0,
            &data[offset..end],
            &mut out,
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return FS_ERR_BAD_PARAM;
        }
        let rc = vmcall_signed_i32(rc);
        if rc != 0 {
            return rc;
        }
        offset = end;
    }
    0
}

fn guest_fs_simple_path_op(op: u32, path_bytes: &[u8]) -> i32 {
    if path_bytes.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return FS_ERR_TOO_LARGE;
    }
    let mut out = [0u8; 1];
    let (status, rc) = trueos_vm::vmcall::call_with_payload(op, 0, 0, path_bytes, &mut out);
    if status != trueos_vm::vmcall::STATUS_OK {
        return FS_ERR_BAD_PARAM;
    }
    vmcall_signed_i32(rc)
}

fn guest_fs_stat(path_bytes: &[u8], out_kind: *mut u32, out_len: *mut u64) -> i32 {
    if out_kind.is_null() || out_len.is_null() {
        return FS_ERR_BAD_PARAM;
    }
    if path_bytes.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return FS_ERR_TOO_LARGE;
    }
    let mut out = [0u8; 12];
    let (status, data) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_FS_STAT,
        0,
        0,
        path_bytes,
        &mut out,
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return FS_ERR_BAD_PARAM;
    }
    let rc = vmcall_signed_i32(data);
    if rc != 0 {
        return rc;
    }
    unsafe {
        let payload_kind = u32::from_le_bytes([out[0], out[1], out[2], out[3]]);
        if payload_kind != 0 {
            *out_kind = payload_kind;
            *out_len = u64::from_le_bytes([
                out[4], out[5], out[6], out[7], out[8], out[9], out[10], out[11],
            ]);
        } else {
            *out_kind = (data >> 32) as u32;
            *out_len = 0;
        }
    }
    0
}

fn guest_fs_typed_stat(
    path_bytes: &[u8],
    out_kind: *mut u32,
    out_len: *mut u64,
    out_content_type: *mut u32,
) -> i32 {
    if out_kind.is_null() || out_len.is_null() || out_content_type.is_null() {
        return FS_ERR_BAD_PARAM;
    }
    if path_bytes.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return FS_ERR_TOO_LARGE;
    }
    let mut out = [0u8; 16];
    let (status, data) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_FS_TYPED_STAT,
        0,
        0,
        path_bytes,
        &mut out,
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return FS_ERR_BAD_PARAM;
    }
    let rc = vmcall_signed_i32(data);
    if rc != 0 {
        return rc;
    }
    unsafe {
        *out_kind = u32::from_le_bytes(out[0..4].try_into().unwrap());
        *out_len = u64::from_le_bytes(out[4..12].try_into().unwrap());
        *out_content_type = u32::from_le_bytes(out[12..16].try_into().unwrap());
    }
    0
}

unsafe fn guest_fs_list_dir_with_op(
    op: u32,
    path_bytes: &[u8],
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if path_bytes.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return FS_ERR_TOO_LARGE as isize;
    }

    let mut probe = [0u8; trueos_vm::vmcall::PAYLOAD_CAP];
    let (status, len) = trueos_vm::vmcall::call_with_payload(op, 0, 0, path_bytes, &mut probe);
    if status != trueos_vm::vmcall::STATUS_OK {
        return FS_ERR_BAD_PARAM as isize;
    }
    let len = vmcall_signed(len);
    if len < 0 || out_ptr.is_null() || out_cap == 0 {
        return len;
    }

    let len = len as usize;
    if out_cap < len {
        return FS_ERR_NO_SPACE as isize;
    }
    let Some(out) = crate::native_abi::abi_write_bytes(out_ptr, len) else {
        return FS_ERR_BAD_PARAM as isize;
    };

    let mut offset = 0usize;
    while offset < len {
        let mut bytes = [0u8; trueos_vm::vmcall::PAYLOAD_CAP];
        let want = core::cmp::min(trueos_vm::vmcall::PAYLOAD_CAP, len - offset);
        let (status, got) = trueos_vm::vmcall::call_with_payload(
            op,
            offset as u64,
            want as u64,
            path_bytes,
            &mut bytes,
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return FS_ERR_BAD_PARAM as isize;
        }
        let got = vmcall_signed(got);
        if got < 0 {
            return got;
        }
        let got = got as usize;
        if got == 0 {
            break;
        }
        out[offset..offset + got].copy_from_slice(&bytes[..got]);
        offset = offset.saturating_add(got);
    }

    offset as isize
}

unsafe fn guest_fs_list_dir(path_bytes: &[u8], out_ptr: *mut u8, out_cap: usize) -> isize {
    unsafe {
        guest_fs_list_dir_with_op(
            trueos_vm::vmcall::OP_BP_FS_LIST_DIR,
            path_bytes,
            out_ptr,
            out_cap,
        )
    }
}

unsafe fn guest_fs_typed_list_dir(path_bytes: &[u8], out_ptr: *mut u8, out_cap: usize) -> isize {
    unsafe {
        guest_fs_list_dir_with_op(
            trueos_vm::vmcall::OP_BP_FS_TYPED_LIST_DIR,
            path_bytes,
            out_ptr,
            out_cap,
        )
    }
}

fn guest_resolved_fs_path(path: &str, allow_empty: bool) -> Result<String, i32> {
    let Some(path) = super::env::resolve_fs_path(path, allow_empty) else {
        return Err(FS_ERR_BAD_PATH);
    };
    if path.len() > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return Err(FS_ERR_TOO_LARGE);
    }
    Ok(path)
}

// Legacy synchronous filesystem entry point retained only for kernel shims.
// Its internal export name deliberately cannot satisfy a Blueprint CABI import.
#[unsafe(export_name = "trueos_kernel_sync_fs_read_file")]
pub unsafe extern "C" fn trueos_cabi_fs_read_file(
    path_ptr: *const u8,
    path_len: usize,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if path_ptr.is_null() && path_len != 0 {
        return FS_ERR_BAD_PARAM as isize;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE as isize;
    }
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8 as isize;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, false) {
            Ok(path) => path,
            Err(rc) => return rc as isize,
        };
        return unsafe { guest_fs_read_file(path.as_bytes(), out_ptr, out_cap) };
    }

    if out_ptr.is_null() || out_cap == 0 {
        return fs_read_file_len_host(path);
    }

    let len = fs_read_file_len_host(path);
    if len < 0 {
        return len;
    }
    if out_cap < len as usize {
        return FS_ERR_NO_SPACE as isize;
    }
    unsafe {
        fs_read_file_chunk_host(path, 0, core::slice::from_raw_parts_mut(out_ptr, len as usize))
    }
}

#[unsafe(export_name = "trueos_kernel_sync_fs_write_begin")]
pub unsafe extern "C" fn trueos_cabi_fs_write_begin(
    path_ptr: *const u8,
    path_len: usize,
    total_len: u64,
    out_handle: *mut u32,
) -> i32 {
    if out_handle.is_null() || (path_ptr.is_null() && path_len != 0) {
        return FS_ERR_BAD_PARAM;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, false) {
            Ok(path) => path,
            Err(rc) => return rc,
        };
        return guest_fs_write_begin(path.as_bytes(), total_len, out_handle);
    }
    let rc = fs_write_begin_host(path, total_len);
    if rc <= 0 {
        return rc as i32;
    }
    unsafe {
        *out_handle = rc as u32;
    }
    0
}

#[unsafe(export_name = "trueos_kernel_sync_fs_typed_write_begin")]
pub unsafe extern "C" fn trueos_cabi_fs_typed_write_begin(
    path_ptr: *const u8,
    path_len: usize,
    total_len: u64,
    content_type: u32,
    out_handle: *mut u32,
) -> i32 {
    if out_handle.is_null() || (path_ptr.is_null() && path_len != 0) {
        return FS_ERR_BAD_PARAM;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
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
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, false) {
            Ok(path) => path,
            Err(rc) => return rc,
        };
        return guest_fs_typed_write_begin(path.as_bytes(), total_len, content_type, out_handle);
    }
    let rc = fs_typed_write_begin_host(path, total_len, id);
    if rc <= 0 {
        return rc as i32;
    }
    unsafe {
        *out_handle = rc as u32;
    }
    0
}

#[unsafe(export_name = "trueos_kernel_sync_fs_create_dir_all")]
pub unsafe extern "C" fn trueos_cabi_fs_create_dir_all(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    if path_ptr.is_null() && path_len != 0 {
        return FS_ERR_BAD_PARAM;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        return wait_for_guest_create_dir_all(path);
    }
    fs_create_dir_all_host(path)
}

#[unsafe(export_name = "trueos_kernel_sync_fs_write_chunk")]
pub unsafe extern "C" fn trueos_cabi_fs_write_chunk(
    handle: u32,
    data_ptr: *const u8,
    data_len: usize,
) -> i32 {
    if data_ptr.is_null() && data_len != 0 {
        return FS_ERR_BAD_PARAM;
    }
    let data = if data_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(data_ptr, data_len) }
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        return guest_fs_write_chunk(handle, data);
    }
    fs_write_chunk_host(handle, data)
}

#[unsafe(export_name = "trueos_kernel_sync_fs_write_finish")]
pub unsafe extern "C" fn trueos_cabi_fs_write_finish(handle: u32) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, rc) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_FS_WRITE_FINISH, handle as u64, 0);
        return if status == trueos_vm::vmcall::STATUS_OK {
            vmcall_signed_i32(rc)
        } else {
            FS_ERR_BAD_PARAM
        };
    }
    fs_write_finish_host(handle)
}

#[unsafe(export_name = "trueos_kernel_sync_fs_write_abort")]
pub unsafe extern "C" fn trueos_cabi_fs_write_abort(handle: u32) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, rc) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_FS_WRITE_ABORT, handle as u64, 0);
        return if status == trueos_vm::vmcall::STATUS_OK {
            vmcall_signed_i32(rc)
        } else {
            FS_ERR_BAD_PARAM
        };
    }
    fs_write_abort_host(handle)
}

#[unsafe(export_name = "trueos_kernel_sync_fs_exists")]
pub unsafe extern "C" fn trueos_cabi_fs_exists(path_ptr: *const u8, path_len: usize) -> i32 {
    if path_ptr.is_null() && path_len != 0 {
        return FS_ERR_BAD_PARAM;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, false) {
            Ok(path) => path,
            Err(rc) => return rc,
        };
        return guest_fs_simple_path_op(trueos_vm::vmcall::OP_BP_FS_EXISTS, path.as_bytes());
    }
    fs_exists_host(path)
}

#[unsafe(export_name = "trueos_kernel_sync_fs_stat")]
pub unsafe extern "C" fn trueos_cabi_fs_stat(
    path_ptr: *const u8,
    path_len: usize,
    out_kind: *mut u32,
    out_len: *mut u64,
) -> i32 {
    if out_kind.is_null() || out_len.is_null() || (path_ptr.is_null() && path_len != 0) {
        return FS_ERR_BAD_PARAM;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, true) {
            Ok(path) => path,
            Err(rc) => return rc,
        };
        return guest_fs_stat(path.as_bytes(), out_kind, out_len);
    }
    unsafe { fs_stat_host(path, &mut *out_kind, &mut *out_len) }
}

#[unsafe(export_name = "trueos_kernel_sync_fs_typed_stat")]
pub unsafe extern "C" fn trueos_cabi_fs_typed_stat(
    path_ptr: *const u8,
    path_len: usize,
    out_kind: *mut u32,
    out_len: *mut u64,
    out_content_type: *mut u32,
) -> i32 {
    if out_kind.is_null()
        || out_len.is_null()
        || out_content_type.is_null()
        || (path_ptr.is_null() && path_len != 0)
    {
        return FS_ERR_BAD_PARAM;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
    let bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(bytes) else {
        return FS_ERR_BAD_UTF8;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, true) {
            Ok(path) => path,
            Err(rc) => return rc,
        };
        return guest_fs_typed_stat(path.as_bytes(), out_kind, out_len, out_content_type);
    }
    unsafe { fs_typed_stat_host(path, &mut *out_kind, &mut *out_len, &mut *out_content_type) }
}

#[unsafe(export_name = "trueos_kernel_sync_fs_list_dir")]
pub unsafe extern "C" fn trueos_cabi_fs_list_dir(
    path_ptr: *const u8,
    path_len: usize,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if path_ptr.is_null() && path_len != 0 {
        return FS_ERR_BAD_PARAM as isize;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE as isize;
    }
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8 as isize;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, true) {
            Ok(path) => path,
            Err(rc) => return rc as isize,
        };
        return unsafe { guest_fs_list_dir(path.as_bytes(), out_ptr, out_cap) };
    }
    fs_list_dir_host(path, out_ptr, out_cap)
}

#[unsafe(export_name = "trueos_kernel_sync_fs_typed_list_dir")]
pub unsafe extern "C" fn trueos_cabi_fs_typed_list_dir(
    path_ptr: *const u8,
    path_len: usize,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if path_ptr.is_null() && path_len != 0 {
        return FS_ERR_BAD_PARAM as isize;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE as isize;
    }
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8 as isize;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, true) {
            Ok(path) => path,
            Err(rc) => return rc as isize,
        };
        return unsafe { guest_fs_typed_list_dir(path.as_bytes(), out_ptr, out_cap) };
    }
    fs_typed_list_dir_host(path, out_ptr, out_cap)
}

#[unsafe(export_name = "trueos_kernel_sync_fs_remove")]
pub unsafe extern "C" fn trueos_cabi_fs_remove(path_ptr: *const u8, path_len: usize) -> i32 {
    if path_ptr.is_null() && path_len != 0 {
        return FS_ERR_BAD_PARAM;
    }
    if path_len > BLUEPRINT_ASYNC_FS_MAX_PATH {
        return FS_ERR_TOO_LARGE;
    }
    let path_bytes = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return FS_ERR_BAD_UTF8;
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let path = match guest_resolved_fs_path(path, false) {
            Ok(path) => path,
            Err(rc) => return rc,
        };
        return guest_fs_simple_path_op(trueos_vm::vmcall::OP_BP_FS_REMOVE, path.as_bytes());
    }
    fs_remove_host(path)
}

#[unsafe(export_name = "trueos_kernel_sync_trueosfs_primary_html_tree")]
pub unsafe extern "C" fn trueos_cabi_trueosfs_primary_html_tree(
    max_entries: u32,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    let limit = if max_entries == 0 {
        64usize
    } else {
        max_entries as usize
    };

    match super::kfs::html_tree(limit) {
        Ok(html) => copy_text(html.as_bytes(), out_ptr, out_cap),
        Err(e) => fs_error_to_code(e) as isize,
    }
}

#[unsafe(export_name = "trueos_kernel_sync_trueosfs_primary_json_all")]
pub unsafe extern "C" fn trueos_cabi_trueosfs_primary_json_all(
    max_entries: u32,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    let limit = if max_entries == 0 {
        256usize
    } else {
        max_entries as usize
    };

    match super::kfs::json_all(limit) {
        Ok(json) => copy_text(json.as_bytes(), out_ptr, out_cap),
        Err(e) => fs_error_to_code(e) as isize,
    }
}

#[unsafe(export_name = "trueos_kernel_sync_trueosfs_json_all")]
pub unsafe extern "C" fn trueos_cabi_trueosfs_json_all(
    max_entries: u32,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    unsafe { trueos_cabi_trueosfs_primary_json_all(max_entries, out_ptr, out_cap) }
}

unsafe fn copy_text(bytes: &[u8], out_ptr: *mut u8, out_cap: usize) -> isize {
    if out_ptr.is_null() || out_cap == 0 {
        return bytes.len() as isize;
    }
    if bytes.len() > out_cap {
        return FS_ERR_NO_SPACE as isize;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), out_ptr, bytes.len());
    }
    bytes.len() as isize
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_env_args_count() -> usize {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, count) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_ENV_ARGS_COUNT, 0, 0);
        return if status == trueos_vm::vmcall::STATUS_OK {
            count as usize
        } else {
            0
        };
    }
    super::env::arg_count()
}

fn copy_guest_text_response(
    status: u32,
    len: u64,
    bytes: &[u8],
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if status != trueos_vm::vmcall::STATUS_OK {
        return -1;
    }
    let len = len as usize;
    if out_ptr.is_null() || out_cap == 0 || out_cap < len {
        return len as isize;
    }
    if len > bytes.len() {
        return -1;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), out_ptr, len);
    }
    len as isize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_env_arg(
    index: usize,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let mut bytes = [0u8; trueos_vm::vmcall::PAYLOAD_CAP];
        let (status, length, copied) = trueos_vm::vmcall::call_with_payload_reported_len(
            trueos_vm::vmcall::OP_BP_ENV_ARG,
            index as u64,
            0,
            &[],
            &mut bytes,
        );
        let Ok(length) = usize::try_from(length) else { return -1; };
        if status != trueos_vm::vmcall::STATUS_OK || length > isize::MAX as usize { return -1; }
        if out_ptr.is_null() || out_cap == 0 || out_cap < length { return length as isize; }
        let Some(output) = crate::native_abi::abi_write_bytes(out_ptr, length) else { return -1; };
        let mut offset = 0;
        let mut copied = copied;
        loop {
            if copied > bytes.len() || copied > length - offset || (copied == 0 && offset < length) { return -1; }
            output[offset..offset + copied].copy_from_slice(&bytes[..copied]);
            offset += copied;
            if offset == length { return length as isize; }
            let (status, observed_length, next) = trueos_vm::vmcall::call_with_payload_reported_len(
                trueos_vm::vmcall::OP_BP_ENV_ARG, index as u64, offset as u64, &[], &mut bytes,
            );
            if status != trueos_vm::vmcall::STATUS_OK || observed_length != length as u64 { return -1; }
            copied = next;
        }
    }
    let Some(arg) = super::env::arg(index) else {
        return -1;
    };
    unsafe { copy_text(arg.as_bytes(), out_ptr, out_cap) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_env_var(
    key_ptr: *const u8,
    key_len: usize,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if key_ptr.is_null() {
        return -1;
    }
    let key_bytes = unsafe { core::slice::from_raw_parts(key_ptr, key_len) };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        if key_bytes.len() > trueos_vm::vmcall::PAYLOAD_CAP {
            return -1;
        }
        let mut bytes = [0u8; trueos_vm::vmcall::PAYLOAD_CAP];
        let (status, len) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_ENV_VAR,
            0,
            0,
            key_bytes,
            &mut bytes,
        );
        return copy_guest_text_response(status, len, &bytes, out_ptr, out_cap);
    }
    let Ok(key) = core::str::from_utf8(key_bytes) else {
        return -1;
    };
    let Some(value) = super::env::var(key) else {
        return -1;
    };
    unsafe { copy_text(value.as_bytes(), out_ptr, out_cap) }
}

/// Current native filesystem scope, without a terminator. A null output or
/// zero capacity queries the required length, as with the other environment
/// accessors. This is the same launch scope exposed by the Unix getcwd adapter.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_env_current_dir(
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    let root = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        // Launch-context pointers belong to VMX root. Read the reserved native
        // environment through its existing payload transport in a Hull.
        let key = b"TRUEOS_APP_FS_ROOT";
        let mut bytes = [0u8; trueos_vm::vmcall::PAYLOAD_CAP];
        let len = unsafe {
            trueos_cabi_env_var(key.as_ptr(), key.len(), bytes.as_mut_ptr(), bytes.len())
        };
        if len < 0 {
            None
        } else {
            let Ok(len) = usize::try_from(len) else { return -1; };
            let Some(bytes) = bytes.get(..len) else { return -1; };
            let Ok(root) = core::str::from_utf8(bytes) else { return -1; };
            Some(String::from(root))
        }
    } else {
        super::env::current_app_fs_root()
    };
    let cwd = root
        .map(|root| alloc::format!("/{}", root.trim_matches('/')))
        .unwrap_or_else(|| String::from("/"));
    unsafe { copy_text(cwd.as_bytes(), out_ptr, out_cap) }
}

static SHELL_ATTACHED_REJECTS: AtomicU32 = AtomicU32::new(0);

const KONSOLE_FRAME_FLAG_TERMINAL_HANDOFF: u32 = 1 << 31;

fn konsole_write_bytes(data: &[u8]) -> usize {
    if crate::hv::current_hull_guest_context_vm_id().is_some() { return guest_shell_write_op(trueos_vm::vmcall::OP_BP_SHELL_RAW_WRITE, data); }
    crate::hv::current_guest_execution_context_vm_id().map(|vm| crate::hv::blueprint_console_raw_write(vm, data)).unwrap_or(0)
}

fn konsole_write_fmt(args: fmt::Arguments<'_>) -> usize {
    let text = alloc::format!("{}", args);
    konsole_write_bytes(text.as_bytes())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_shell_attached_write(
    data_ptr: *const u8,
    data_len: usize,
) -> usize {
    if data_ptr.is_null() || data_len == 0 {
        return 0;
    }
    let data = unsafe { core::slice::from_raw_parts(data_ptr, data_len) };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        return guest_shell_attached_write(data);
    }
    // Tokio/pthread carriers run on host service-lane stacks, but retain the
    // owning Blueprint process in KernelTaskDomain. Route them through the
    // same VM console without pretending that a host carrier may vmcall.
    if let Some(vm_id) = crate::hv::current_guest_execution_context_vm_id() {
        return crate::hv::blueprint_console_write(vm_id, data);
    }
    if SHELL_ATTACHED_REJECTS.fetch_add(1, Ordering::Relaxed) == 0 {
        crate::log!("fs-cabi: shell attached write has no route\n");
    }
    0
}












pub(crate) fn blueprint_img_open_payload(vm_id: u8, payload: &[u8]) -> i32 {
    crate::r::services::image_open_service::enqueue(vm_id, payload)
}

/// Queue one new resident img Blueprint. The payload is a non-empty,
/// NUL-separated list of at most 32 UTF-8 TRUEOSFS paths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_img_open_v1(paths_ptr: *const u8, paths_len: usize) -> i32 {
    if paths_ptr.is_null() || paths_len == 0 || paths_len > trueos_vm::vmcall::PAYLOAD_CAP {
        return -1;
    }
    let payload = unsafe { core::slice::from_raw_parts(paths_ptr, paths_len) };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_IMG_OPEN_V1,
            0,
            0,
            payload,
            &mut [],
        );
        return if status == trueos_vm::vmcall::STATUS_OK {
            vmcall_signed(rc) as i32
        } else {
            -3
        };
    }
    let Some(vm_id) = crate::hv::current_guest_execution_context_vm_id() else {
        return -3;
    };
    blueprint_img_open_payload(vm_id, payload)
}

unsafe fn video_open(path_ptr: *const u8, path_len: usize, qualified: bool) -> i32 {
    if path_ptr.is_null() || path_len == 0 || path_len > trueos_vm::vmcall::PAYLOAD_CAP { return -1; }
    let payload = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let op = if qualified { trueos_vm::vmcall::OP_BP_VID_OPEN_V2 } else { trueos_vm::vmcall::OP_BP_VID_OPEN_V1 };
        let (status, rc) = trueos_vm::vmcall::call_with_payload(op, 0, 0, payload, &mut []);
        return if status == trueos_vm::vmcall::STATUS_OK { vmcall_signed(rc) as i32 } else { -3 };
    }
    let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else { return -3; };
    crate::r::services::video_open_service::enqueue(vm, payload, qualified)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vid_open_v2(path_ptr: *const u8, path_len: usize) -> i32 {
    unsafe { video_open(path_ptr, path_len, true) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vid_open_v1(path_ptr: *const u8, path_len: usize) -> i32 {
    unsafe { video_open(path_ptr, path_len, false) }
}

/// Spawn this Blueprint archive in a hidden child Hull.  The child receives
/// `--trueos-child-worker` in argv and `initial_*` as its first parent message.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_child_spawn_v1(
    initial_ptr: *const u8,
    initial_len: usize,
    out_handle: *mut u64,
) -> i32 {
    if out_handle.is_null()
        || initial_len > trueos_vm::vmcall::PAYLOAD_CAP
        || (initial_len != 0 && initial_ptr.is_null())
    {
        return -1;
    }
    let native_vm = if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else { return -1; };
        Some(vm)
    } else {
        None
    };
    let initial = if initial_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(initial_ptr, initial_len) }
    };
    if let Some(vm) = native_vm {
        let result = crate::allocators::with_host_alloc_domain_strong(|| {
            crate::hv::blueprint_child_spawn(vm, initial)
        });
        let Ok(handle) = result else { return -1; };
        unsafe { out_handle.write(handle) };
        return 0;
    }
    let (status, handle) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_CHILD_SPAWN_V1,
        0,
        0,
        initial,
        &mut [],
    );
    if status != trueos_vm::vmcall::STATUS_OK || (handle as i64) <= 0 {
        return -1;
    }
    unsafe { out_handle.write(handle) };
    0
}

/// Launch a named Blueprint as an independent VMX application with raw stdio.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_child_spawn_program_v1(
    request_ptr: *const u8, request_len: usize, out_handle: *mut u64,
) -> i32 {
    if request_ptr.is_null() || out_handle.is_null() || request_len > trueos_vm::vmcall::PAYLOAD_CAP
        { return -1; }
    let native_vm = if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else { return -1; };
        Some(vm)
    } else {
        None
    };
    let request = unsafe { core::slice::from_raw_parts(request_ptr, request_len) };
    if let Some(vm) = native_vm {
        let result = crate::allocators::with_host_alloc_domain_strong(|| {
            crate::hv::blueprint_child_spawn_program(vm, request)
        });
        let handle = match result {
            Ok(handle) => handle,
            Err(code) => return code,
        };
        unsafe { out_handle.write(handle) };
        return 0;
    }
    let (status, handle) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_CHILD_SPAWN_V1, 1, 0, request, &mut []);
    if status != trueos_vm::vmcall::STATUS_OK { return -4; }
    if (handle as i64) <= 0 { return (handle as i64) as i32; }
    unsafe { out_handle.write(handle) }; 0
}

/// Read at most out_cap bytes without losing the remainder of a queued frame.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_child_read_v1(handle: u64, out_ptr: *mut u8, out_cap: usize) -> isize {
    if out_ptr.is_null() || out_cap == 0 { return -1; }
    let cap = out_cap.min(trueos_vm::vmcall::PAYLOAD_CAP);
    if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else { return -1; };
        let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, cap) };
        return crate::allocators::with_host_alloc_domain_strong(|| {
            crate::hv::blueprint_child_receive_stream(vm, handle, out)
        })
            .map(|length| length as isize).unwrap_or_else(|error| error as isize);
    }
    let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, cap) };
    let (status, result) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_CHILD_RECEIVE_V1, handle, cap as u64, &[], out);
    if status == trueos_vm::vmcall::STATUS_OK { vmcall_signed(result) } else { -1 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_child_send_v1(
    handle: u64,
    data_ptr: *const u8,
    data_len: usize,
) -> isize {
    if data_len > trueos_vm::vmcall::PAYLOAD_CAP
        || (data_len != 0 && data_ptr.is_null())
    {
        return -1;
    }
    let native_vm = if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else { return -1; };
        Some(vm)
    } else {
        None
    };
    let data = if data_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(data_ptr, data_len) }
    };
    // Native std/Tokio workers retain their owning Blueprint identity, but
    // execute on host stacks. Use the same generation-checked child broker
    // directly there; only the Hull entry stack may issue a VMCALL. Queued
    // bytes and child launch state must outlive the caller's guest heap.
    if let Some(vm) = native_vm {
        return crate::allocators::with_host_alloc_domain_strong(|| {
            crate::hv::blueprint_child_send(vm, handle, data)
        })
            .map(|length| length as isize).unwrap_or_else(|error| error as isize);
    }
    let (status, result) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_CHILD_SEND_V1,
        handle,
        0,
        data,
        &mut [],
    );
    if status == trueos_vm::vmcall::STATUS_OK {
        vmcall_signed(result)
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_child_receive_v1(
    handle: u64,
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    let native_vm = if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else { return -1; };
        Some(vm)
    } else {
        None
    };
    let mut response = alloc::vec![0u8; trueos_vm::vmcall::PAYLOAD_CAP];
    let length = if let Some(vm) = native_vm {
        crate::allocators::with_host_alloc_domain_strong(|| {
            crate::hv::blueprint_child_receive(vm, handle, response.as_mut_slice())
        })
            .map(|length| length as isize).unwrap_or_else(|error| error as isize)
    } else {
        let (status, result) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_CHILD_RECEIVE_V1,
            handle,
            0,
            &[],
            response.as_mut_slice(),
        );
        if status != trueos_vm::vmcall::STATUS_OK { return -1; }
        vmcall_signed(result)
    };
    if length <= 0 {
        return length;
    }
    let length = length as usize;
    if out_ptr.is_null() || out_cap < length || length > response.len() {
        return length as isize;
    }
    unsafe { core::ptr::copy_nonoverlapping(response.as_ptr(), out_ptr, length) };
    length as isize
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_blueprint_child_status_v1(handle: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else { return -1; };
        return crate::allocators::with_host_alloc_domain_strong(|| {
            crate::hv::blueprint_child_status(vm, handle)
        })
            .map(i32::from).unwrap_or_else(|error| error);
    }
    let (status, result) =
        trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_CHILD_STATUS_V1, handle, 0);
    if status == trueos_vm::vmcall::STATUS_OK {
        vmcall_signed_i32(result)
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_blueprint_child_terminate_v1(handle: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else { return -1; };
        return crate::allocators::with_host_alloc_domain_strong(|| {
            crate::hv::blueprint_child_terminate(vm, handle)
        })
            .map(|()| 0).unwrap_or_else(|error| error);
    }
    let (status, result) =
        trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_CHILD_TERMINATE_V1, handle, 0);
    if status == trueos_vm::vmcall::STATUS_OK {
        vmcall_signed_i32(result)
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_exit_reason(
    data_ptr: *const u8,
    data_len: usize,
) -> i32 {
    if data_ptr.is_null() || data_len == 0 {
        return -1;
    }
    let data = unsafe { core::slice::from_raw_parts(data_ptr, data_len.min(512)) };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, _) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_EXIT_REASON,
            0,
            0,
            data,
            &mut [],
        );
        return if status == trueos_vm::vmcall::STATUS_OK {
            0
        } else {
            -1
        };
    }
    let reason = core::str::from_utf8(data).unwrap_or("non-utf8-exit-reason");
    crate::log!("blueprint-exit-reason: {}\n", reason);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_blueprint_stop_control_v1(operation: u32) -> i32 {
    // Registration belongs to the Hull cleanup owner. Native guest threads
    // can observe the request, but cannot transfer ownership of cleanup.
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, result) = trueos_vm::vmcall::call(
            trueos_vm::vmcall::OP_BP_STOP_CONTROL_V1, operation as u64, 0,
        );
        return if status == trueos_vm::vmcall::STATUS_OK { result as i32 } else { -1 };
    }
    if operation == 1 {
        if let Some(vm_id) = crate::r::threads::current_vm_id() {
            return crate::hv::blueprint_stop_control(vm_id, operation);
        }
    }
    -1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_lifecycle_poll(
    out: *mut v::bp_abi::TrueosLifecyclePreparePause,
) -> i32 {
    if out.is_null() || crate::hv::current_hull_guest_context_vm_id().is_none() {
        return -1;
    }
    let mut payload = [0u8; 16];
    let (status, operation) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_LIFECYCLE_POLL,
        0,
        0,
        &[],
        &mut payload,
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return -1;
    }
    if operation == 0 {
        unsafe {
            out.write(v::bp_abi::TrueosLifecyclePreparePause::default());
        }
        return 0;
    }
    let deadline_ms = u64::from_le_bytes(payload[..8].try_into().unwrap_or([0; 8]));
    let reason = u32::from_le_bytes(payload[8..12].try_into().unwrap_or([0; 4]));
    unsafe {
        out.write(v::bp_abi::TrueosLifecyclePreparePause {
            operation,
            deadline_ms,
            reason,
            reserved: 0,
        });
    }
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_lifecycle_ready(operation: u64, checkpoint_version: u64) -> i32 {
    if operation == 0 || crate::hv::current_hull_guest_context_vm_id().is_none() {
        return -1;
    }
    // A successful call does not return until this VM instance is resumed:
    // the host snapshots at the VMCALL boundary after writing the response.
    let (status, _) = trueos_vm::vmcall::call(
        trueos_vm::vmcall::OP_BP_LIFECYCLE_READY,
        operation,
        checkpoint_version,
    );
    if status == trueos_vm::vmcall::STATUS_OK {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_lifecycle_ready_with_checkpoint(
    operation: u64,
    checkpoint_version: u64,
    checkpoint_ptr: *const u8,
    checkpoint_len: usize,
) -> i32 {
    if operation == 0
        || checkpoint_version == 0
        || checkpoint_ptr.is_null()
        || checkpoint_len == 0
        || checkpoint_len > trueos_vm::vmcall::PAYLOAD_CAP
        || crate::hv::current_hull_guest_context_vm_id().is_none()
    {
        return -1;
    }
    let checkpoint = unsafe { core::slice::from_raw_parts(checkpoint_ptr, checkpoint_len) };
    let (status, _) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_LIFECYCLE_READY,
        operation,
        checkpoint_version,
        checkpoint,
        &mut [],
    );
    if status == trueos_vm::vmcall::STATUS_OK {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_lifecycle_checkpoint_restore(
    out_ptr: *mut u8,
    out_cap: usize,
    out_version: *mut u64,
) -> isize {
    if out_ptr.is_null()
        || out_version.is_null()
        || out_cap == 0
        || out_cap > trueos_vm::vmcall::PAYLOAD_CAP
        || crate::hv::current_hull_guest_context_vm_id().is_none()
    {
        return -1;
    }
    let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) };
    let (status, data) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_LIFECYCLE_CHECKPOINT_RESTORE,
        out_cap as u64,
        0,
        &[],
        out,
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return -1;
    }
    unsafe { out_version.write(data >> 32) };
    core::cmp::min(data as u32 as usize, out_cap) as isize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_lifecycle_identity(
    out: *mut v::bp_abi::TrueosLifecycleIdentity,
) -> i32 {
    if out.is_null() || crate::hv::current_hull_guest_context_vm_id().is_none() {
        return -1;
    }
    let mut payload = [0u8; 40];
    let (status, generation) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_LIFECYCLE_IDENTITY,
        0,
        0,
        &[],
        &mut payload,
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return -1;
    }
    let mut instance = [0u8; 16];
    instance.copy_from_slice(&payload[..16]);
    let mut lineage = [0u8; 16];
    lineage.copy_from_slice(&payload[16..32]);
    let flags = u32::from_le_bytes(payload[32..36].try_into().unwrap_or([0; 4]));
    unsafe {
        out.write(v::bp_abi::TrueosLifecycleIdentity {
            instance,
            lineage,
            generation,
            flags,
            reserved: 0,
        });
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_shutdown(
    data_ptr: *const u8,
    data_len: usize,
) -> i32 {
    let data = if data_ptr.is_null() || data_len == 0 {
        b"blueprint shutdown requested".as_slice()
    } else {
        unsafe { core::slice::from_raw_parts(data_ptr, data_len.min(512)) }
    };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, _) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHUTDOWN,
            0,
            0,
            data,
            &mut [],
        );
        return if status == trueos_vm::vmcall::STATUS_OK {
            0
        } else {
            -1
        };
    }
    let reason = core::str::from_utf8(data).unwrap_or("non-utf8-shutdown-reason");
    crate::log!("blueprint-shutdown: {}\n", reason);
    // The SDK's abort/default panic handler reaches this terminal ABI rather
    // than libc sys_halt. Native continuations must leave through their saved
    // carrier too; returning success would strand them in the SDK spin fallback.
    // All logging and borrowed-message access finishes before the transfer.
    if unsafe { crate::r::threads::terminate_current_guest() } {
        unreachable!("terminal native shutdown resumed");
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_blueprint_return_to_cli() -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, _) = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_RETURN_TO_CLI, 0, 0);
        return if status == trueos_vm::vmcall::STATUS_OK {
            0
        } else {
            -1
        };
    }
    -1
}

const TERMINAL_LEASE_CABI_TRANSPORT_ERROR: i32 = -6;

unsafe fn blueprint_terminal_lease_v1(
    operation: u32,
    value: u64,
    out_value: *mut u64,
    pending_is_success: bool,
) -> i32 {
    if out_value.is_null() {
        return TERMINAL_LEASE_CABI_TRANSPORT_ERROR;
    }
    // Native std/Tokio carriers retain the Blueprint's execution context but
    // must call the host lease implementation directly, rather than vmcall.
    if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else {
            return TERMINAL_LEASE_CABI_TRANSPORT_ERROR;
        };
        let result = match operation {
            trueos_vm::vmcall::OP_BP_TERMINAL_LEASE_CURRENT_V1 => {
                crate::hv::blueprint_terminal_lease_current(vm, value).map(Some)
            }
            trueos_vm::vmcall::OP_BP_TERMINAL_LEASE_RELEASE_V1 => {
                crate::hv::blueprint_terminal_lease_release(vm, value).map(Some)
            }
            trueos_vm::vmcall::OP_BP_TERMINAL_LEASE_POLL_REENTRY_V1 => {
                crate::hv::blueprint_terminal_lease_poll_reentry(vm, value).map(|poll| match poll {
                    crate::hv::BlueprintTerminalReentryPoll::Pending => None,
                    crate::hv::BlueprintTerminalReentryPoll::Ready(epoch) => Some(epoch),
                })
            }
            _ => return TERMINAL_LEASE_CABI_TRANSPORT_ERROR,
        };
        return match result {
            Ok(Some(epoch)) if epoch != 0 => {
                unsafe { out_value.write(epoch) };
                0
            }
            Ok(None) if pending_is_success => 1,
            Ok(_) => TERMINAL_LEASE_CABI_TRANSPORT_ERROR,
            Err(error) => -(error.code() as i32),
        };
    }
    let (status, data) = trueos_vm::vmcall::call(operation, value, 0);
    if status != trueos_vm::vmcall::STATUS_OK {
        let code = i32::try_from(data).unwrap_or(-TERMINAL_LEASE_CABI_TRANSPORT_ERROR);
        return -code.max(1);
    }
    if data == 0 {
        return if pending_is_success {
            1
        } else {
            TERMINAL_LEASE_CABI_TRANSPORT_ERROR
        };
    }
    unsafe { out_value.write(data) };
    0
}

/// Observe the active terminal epoch (`ready_epoch == 0`) or acknowledge that
/// the app has restored its TUI for an already-issued epoch.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_terminal_lease_current_v1(
    ready_epoch: u64,
    out_epoch: *mut u64,
) -> i32 {
    unsafe {
        blueprint_terminal_lease_v1(
            trueos_vm::vmcall::OP_BP_TERMINAL_LEASE_CURRENT_V1,
            ready_epoch,
            out_epoch,
            false,
        )
    }
}

/// Release one exact active epoch and return its opaque parking ticket.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_terminal_lease_release_v1(
    expected_epoch: u64,
    out_ticket: *mut u64,
) -> i32 {
    unsafe {
        blueprint_terminal_lease_v1(
            trueos_vm::vmcall::OP_BP_TERMINAL_LEASE_RELEASE_V1,
            expected_epoch,
            out_ticket,
            false,
        )
    }
}

/// Nonblocking reentry poll. `1` means Shell2 still owns the terminal; `0`
/// returns the newly acknowledged active epoch. Negative values are errors.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_terminal_lease_poll_reentry_v1(
    ticket: u64,
    out_epoch: *mut u64,
) -> i32 {
    unsafe {
        blueprint_terminal_lease_v1(
            trueos_vm::vmcall::OP_BP_TERMINAL_LEASE_POLL_REENTRY_V1,
            ticket,
            out_epoch,
            true,
        )
    }
}

/// Snapshot the active terminal presentation. The generation changes when the
/// underlying surface identity changes (including a same-size direct TCP
/// reconnect); columns and rows are returned from the same host snapshot.
/// A guest event-loop poll also acknowledges an explicit Shell3 reentry
/// request. Polling a merely parked lease never transfers ownership.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_terminal_surface_snapshot_v1(
    out_generation: *mut u64,
    out_cols: *mut u32,
    out_rows: *mut u32,
) -> i32 {
    if out_generation.is_null()
        || out_cols.is_null()
        || out_rows.is_null()
    {
        return TERMINAL_LEASE_CABI_TRANSPORT_ERROR;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_none() {
        let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else {
            return TERMINAL_LEASE_CABI_TRANSPORT_ERROR;
        };
        let snapshot = match crate::hv::blueprint_terminal_surface_snapshot(vm) {
            Ok(snapshot) => snapshot,
            Err(error) => return -(error.code() as i32),
        };
        unsafe {
            out_generation.write(snapshot.generation);
            out_cols.write(snapshot.cols);
            out_rows.write(snapshot.rows);
        }
        return 0;
    }

    let mut record = [0u8; 16];
    let (status, data) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_TERMINAL_SURFACE_SNAPSHOT_V1,
        0,
        0,
        &[],
        &mut record,
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        let code = i32::try_from(data).unwrap_or(-TERMINAL_LEASE_CABI_TRANSPORT_ERROR);
        return -code.max(1);
    }

    let generation = u64::from_le_bytes(record[..8].try_into().unwrap_or([0; 8]));
    let cols = u32::from_le_bytes(record[8..12].try_into().unwrap_or([0; 4]));
    let rows = u32::from_le_bytes(record[12..16].try_into().unwrap_or([0; 4]));
    if generation == 0 || cols == 0 || rows == 0 {
        return TERMINAL_LEASE_CABI_TRANSPORT_ERROR;
    }
    unsafe {
        out_generation.write(generation);
        out_cols.write(cols);
        out_rows.write(rows);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_konsole_size(out_cols: *mut u32, out_rows: *mut u32) -> i32 {
    if out_cols.is_null() || out_rows.is_null() { return -1; }
    let size = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, packed) = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_SHELL_KONSOLE_SIZE, 0, 0);
        if status != trueos_vm::vmcall::STATUS_OK { return -3; }
        ((packed >> 32) as u32, packed as u32)
    } else if let Some(vm) = crate::hv::current_guest_execution_context_vm_id() { crate::hv::blueprint_console_konsole_size(vm) }
    else { return -3; };
    if size.0 == 0 || size.1 == 0 { return -3; }
    unsafe { out_cols.write(size.0); out_rows.write(size.1); } 0
}

fn konsole_begin_frame_size(cols: u32, rows: u32, terminal_handoff: bool) -> Option<(u32, u32)> {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let flags = u64::from(rows) | if terminal_handoff { 1 << 63 } else { 0 };
        let (status, packed) = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_SHELL_KONSOLE_BEGIN_FRAME, u64::from(cols), flags);
        return (status == trueos_vm::vmcall::STATUS_OK).then_some(((packed >> 32) as u32, packed as u32)).filter(|(c,r)| *c > 0 && *r > 0);
    }
    let vm = crate::hv::current_guest_execution_context_vm_id()?;
    let size = crate::hv::blueprint_console_konsole_begin_frame(vm, cols as usize, rows as usize, terminal_handoff);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_konsole_begin_frame(
    cols: u32,
    rows: u32,
    reserved_top_rows: u32,
) -> i32 {
    if cols == 0 || rows == 0 {
        return -1;
    }

    let terminal_handoff = (reserved_top_rows & KONSOLE_FRAME_FLAG_TERMINAL_HANDOFF) != 0;
    if terminal_handoff {
        // Beginning a handoff frame is the native Konsole equivalent of a
        // Crossterm/raw-stdin boundary.  Claim before asking the host to begin
        // the frame; prelease guests have their terminal output suppressed.
        claim_attached_console_for_terminal_io();
    }
    let Some(_) = konsole_begin_frame_size(cols, rows, terminal_handoff)
    else {
        return -1;
    };
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_shell_attached_read_byte() -> i32 {
    let mut byte = [0u8; 1];
    if read_attached_console_bytes(&mut byte) == 1 {
        i32::from(byte[0])
    } else {
        -1
    }
}

/// Nonblocking, batched input from the launch-attached terminal. Hull input
/// crosses the VM boundary once per payload rather than once per byte.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_shell_attached_read_v1(
    out_ptr: *mut u8,
    out_cap: usize,
) -> isize {
    if out_cap == 0 {
        return 0;
    }
    if out_ptr.is_null() {
        return -1;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let cap = out_cap.min(trueos_vm::vmcall::PAYLOAD_CAP);
        let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, cap) };
        let (status, count) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHELL_ATTACHED_READ,
            cap as u64,
            0,
            &[],
            out,
        );
        return if status == trueos_vm::vmcall::STATUS_OK && count <= cap as u64 {
            count as isize
        } else {
            -3
        };
    }
    let Some(vm) = crate::hv::current_guest_execution_context_vm_id() else {
        return -2;
    };
    let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) };
    crate::hv::blueprint_console_read(vm, out) as isize
}

/// Observe before probing input AND the terminal surface snapshot, then pass
/// this generation to wait_after. Resize/reentry and input use the same native
/// queue, so a producer between the probes and parking cannot be lost.
#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_shell_attached_observe_v1() -> u32 {
    crate::r::platform::trueos_tokio_platform_wait_observe(crate::wait::BLUEPRINT_IO_WAIT_KEY)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_shell_attached_wait_after_v1(observed: u32, timeout_ms: u64) -> i32 {
    if crate::hv::current_guest_execution_context_vm_id().is_none() {
        return -2;
    }
    i32::from(crate::r::platform::trueos_tokio_platform_wait_after(
        crate::wait::BLUEPRINT_IO_WAIT_KEY,
        observed,
        timeout_ms,
    ))
}

/// Wake the attached terminal's native generation queue, including an event
/// stream that is parked without an input byte. The key remains VM scoped.
#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_shell_attached_wake_v1() -> i32 {
    if crate::hv::current_guest_execution_context_vm_id().is_none() {
        return -2;
    }
    crate::r::platform::trueos_tokio_platform_wake_all(crate::wait::BLUEPRINT_IO_WAIT_KEY);
    1
}

pub fn read_attached_console_bytes(out: &mut [u8]) -> usize {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let cap = out.len().min(trueos_vm::vmcall::PAYLOAD_CAP);
        let (status, count) = trueos_vm::vmcall::call_with_payload(trueos_vm::vmcall::OP_BP_SHELL_ATTACHED_READ, cap as u64, 0, &[], &mut out[..cap]);
        return if status == trueos_vm::vmcall::STATUS_OK { (count as usize).min(cap) } else { 0 };
    }
    crate::hv::current_guest_execution_context_vm_id().map(|vm| crate::hv::blueprint_console_read(vm, out)).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_shell_attached_readable_len() -> usize {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, count) = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_SHELL_ATTACHED_READABLE_LEN, 0, 0);
        return if status == trueos_vm::vmcall::STATUS_OK { count as usize } else { 0 };
    }
    crate::hv::current_guest_execution_context_vm_id().map(crate::hv::blueprint_console_readable_len).unwrap_or(0)
}

/// Claim a reserved Blueprint terminal when a conventional Unix stdin user
/// first crosses into terminal I/O.
///
/// Explicit lease users still claim before initialization and therefore make
/// this an idempotent observation.  This fallback is for unmodified terminal
/// programs (Crossterm, `poll(2)` loops, and direct `read(2)` users), which do
/// not know about the TrueOS lease ABI but have already declared their intent
/// by operating on the terminal stdin descriptor.
pub(crate) fn claim_attached_console_for_terminal_io() {
    if crate::hv::current_guest_execution_context_vm_id().is_none() {
        return;
    }

    let mut epoch = 0;
    // A failure means that the process has no terminal surface, is parked, or
    // is already being torn down.  Preserve the Unix operation's own result;
    // the lease API remains authoritative for callers that need diagnostics.
    // The lease is already idempotent. A process-global success cache becomes
    // stale after release/reentry or VM reuse and cannot represent ownership.
    let _ = unsafe { trueos_cabi_blueprint_terminal_lease_current_v1(0, &mut epoch) };
}

/// Wait for attached terminal input or a typed terminal-surface change.
///
/// Hull callers park in VMX root and are resumed by the producer itself; this
/// is the event-driven primitive used by the TRUEOS terminal-only `poll(2)`
/// path. Native Blueprints wait on their VM-local I/O generation; ordinary
/// kernel callers retain a bounded compatibility wait.
pub(crate) fn wait_attached_console_readable(timeout_ms: u64) -> bool {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, woke) = trueos_vm::vmcall::call(
            trueos_vm::vmcall::OP_BP_SHELL_ATTACHED_WAIT_READABLE,
            timeout_ms,
            0,
        );
        return status == trueos_vm::vmcall::STATUS_OK && woke != 0;
    }
    if let Some(vm) = crate::hv::current_guest_execution_context_vm_id() {
        let observed = crate::r::platform::trueos_tokio_platform_wait_observe(
            crate::wait::BLUEPRINT_IO_WAIT_KEY,
        );
        // Observe before probing, and include typed reentry in the predicate.
        // No stdin byte is produced by `tui`, so byte readiness alone would
        // sleep through the handoff or lose a request just before observation.
        if trueos_cabi_shell_attached_readable_len() != 0
            || crate::hv::blueprint_terminal_reentry_requested(vm)
        {
            return true;
        }
        return crate::r::platform::trueos_tokio_platform_wait_after(
            crate::wait::BLUEPRINT_IO_WAIT_KEY,
            observed,
            timeout_ms,
        );
    }
    crate::wait::spin_until_timeout(timeout_ms.max(1), || {
        trueos_cabi_shell_attached_readable_len() != 0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_shell_attached_retarget_slot(
    slot_ptr: *const u8,
    slot_len: usize,
) -> i32 {
    if slot_ptr.is_null() || slot_len == 0 {
        return -1;
    }
    let slot = unsafe { core::slice::from_raw_parts(slot_ptr, slot_len) };
    let Ok(slot) = core::str::from_utf8(slot) else {
        return -1;
    };
    if super::env::retarget_console_slot(slot) {
        0
    } else {
        -1
    }
}

#[path = "launch_request.rs"]
mod launch_request;

/// Submit app name, NUL, script, and optionally NUL plus a launch destination.
pub(crate) fn blueprint_launch_script_payload(vm_id: u8, payload: &[u8]) -> i32 {
    crate::hv::with_guest_broker_context(vm_id, || launch_script_request(vm_id, payload))
}
fn launch_script_request(vm_id: u8, payload: &[u8]) -> i32 {
    let launch_request::Request { app, script, destination } = match launch_request::parse(payload) {
        Ok(request) => request, Err(code) => return code,
    };
    let frontend = if destination == launch_request::Destination::CurrentShell {
        let Some(target) = crate::hv::blueprint_console_target(vm_id) else { return -3; };
        let Some(frontend) = crate::shell3::tui::frontend_for_target(&target) else { return -3; };
        Some(frontend)
    } else { None };
    let path = if app.contains('/') {
        match super::env::resolve_blueprint_archive_path(app) {
            Ok(path) => Some(path),
            Err(code) => return code,
        }
    } else { None };
    let archive = app.rsplit('/').next().unwrap_or(app);
    let archive = if archive.ends_with(".bp") { String::from(archive) } else { alloc::format!("{archive}.bp") };
    // Report absent AppDB entries before admitting the asynchronous launch.
    // Callers can use the normal Apps downloader and retry without losing
    // their startup script or confusing queue admission with app availability.
    if path.is_none() {
        match crate::app_db::list() {
            Ok(apps) if !apps.iter().any(|entry| entry.archive == archive) => return -2,
            Err(_) => return -5,
            _ => {},
        }
    }
    let script = (!script.is_empty()).then(|| String::from(script));
    let Some(worker) = crate::workers::pick_background_spawner() else { return -3; };
    let access_account = crate::access_key_db::principal_for_vm(vm_id);
    match launch_archive_task(frontend, archive, path, script, destination, access_account) {
        Ok(task) => { worker.spawn(task); 0 }
        Err(_) => -16,
    }
}
#[trueos_executor::task(pool_size = 4)]
async fn launch_archive_task(frontend: Option<crate::shell3::tui::Frontend>, archive: String, path: Option<String>, script: Option<String>, destination: launch_request::Destination, access_account: Option<trueos_crypto::AccountId>) {
    let result = (|| {
        let bytes = match path {
            Some(path) => {
                let len = super::kfs::read_file_len(&path).map_err(|error| alloc::format!("apps: {error:?}"))?;
                if len > 512 * 1024 * 1024 { return Err("apps: archive too large".into()); }
                let bytes = super::kfs::read_file(&path).map_err(|error| alloc::format!("apps: {error:?}"))?;
                bytes
            }
            None => crate::app_db::get(&archive)?.ok_or_else(|| alloc::format!("apps: missing {archive}"))?,
        };
        match destination {
            launch_request::Destination::CurrentShell => {
                let frontend = frontend.ok_or("apps: missing launch frontend")?;
                let app = crate::shell3::service::launch_bytes_with_script_for_account(archive, bytes, frontend, script, access_account)?;
                crate::shell3::tui::queue_launch(frontend.id, app);
                Ok(())
            }
            launch_request::Destination::NewShell3 => {
                crate::shell3::service::request_shell3_with_startup(Some(crate::shell3::startup::Startup::Blueprint { archive, bytes, script, access_account }))
                    .map(|_| ()).map_err(|error| alloc::format!("apps: Shell3 launch failed: {error:?}"))
            }
            launch_request::Destination::Headless => {
                let mut request = crate::hv::launcher::LaunchRequest::new(archive, bytes);
                request.script = script;
                request.access_account = access_account;
                crate::hv::launcher::enqueue(request, None).map(|_| ())
            }
        }
    })();
    match result {
        Ok(()) => {},
        Err(error) => {
            crate::shell3::service::report_launch_error(error.clone());
            crate::log_os::blueprint_important_line(format_args!("{error}\n"));
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_blueprint_launch_script_v1(
    payload_ptr: *const u8,
    payload_len: usize,
) -> i32 {
    if payload_ptr.is_null() || payload_len == 0 || payload_len > trueos_vm::vmcall::PAYLOAD_CAP {
        return -1;
    }
    let payload = unsafe { core::slice::from_raw_parts(payload_ptr, payload_len) };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_LAUNCH_SCRIPT_V1,
            0,
            0,
            payload,
            &mut [],
        );
        return if status == trueos_vm::vmcall::STATUS_OK {
            vmcall_signed(rc) as i32
        } else {
            -3
        };
    }
    let Some(vm_id) = crate::hv::current_guest_execution_context_vm_id() else {
        return -3;
    };
    blueprint_launch_script_payload(vm_id, payload)
}

/// Queue a Shell3, poll with zero geometry, close the returned ID in `x`
/// with `y = 1` and zero width and height, or dock the returned ID in `x`
/// into quadrant 1..=4 with `y = 2`, `width = 0`, and `height = quadrant`.
#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_shell3_window_v1(x: i32, y: i32, width: u32, height: u32) -> i64 {
    let close = width == 0 && height == 0 && y == 1;
    let dock = width == 0 && y == 2 && (1..=4).contains(&height);
    let geometry = (width != 0).then_some(crate::shell3::service::WindowGeometry { x, y, width, height });
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        if close {
            let (status, rc) = trueos_vm::vmcall::call_with_payload(
                trueos_vm::vmcall::OP_BP_SHELL3_WINDOW_V1, 2, u64::from(x as u32), &[], &mut [],
            );
            return if status == trueos_vm::vmcall::STATUS_OK { rc as i64 } else { -3 };
        }
        if dock {
            let arg1 = u64::from(x as u32) | (u64::from(height) << 32);
            let (status, rc) = trueos_vm::vmcall::call_with_payload(
                trueos_vm::vmcall::OP_BP_SHELL3_WINDOW_V1, 3, arg1, &[], &mut [],
            );
            return if status == trueos_vm::vmcall::STATUS_OK { rc as i64 } else { -3 };
        }
        let mut payload = [0u8; 16];
        payload[0..4].copy_from_slice(&x.to_le_bytes());
        payload[4..8].copy_from_slice(&y.to_le_bytes());
        payload[8..12].copy_from_slice(&width.to_le_bytes());
        payload[12..16].copy_from_slice(&height.to_le_bytes());
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHELL3_WINDOW_V1, u64::from(width != 0), 0,
            &payload, &mut [],
        );
        return if status == trueos_vm::vmcall::STATUS_OK { rc as i64 } else { -3 };
    }
    let Some(vm_id) = crate::hv::current_guest_execution_context_vm_id() else { return -3; };
    if close {
        crate::shell3::service::blueprint_window_close(vm_id, x as u32)
    } else if dock {
        crate::shell3::service::blueprint_window_dock_quadrant(vm_id, x as u32, height as u8)
    } else {
        crate::shell3::service::blueprint_window_spawn(vm_id, geometry)
    }
}
