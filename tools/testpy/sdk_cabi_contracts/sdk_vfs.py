"""TRUEOS-V async filesystem ownership and error-code contract."""

from __future__ import annotations

from .support import SDK_ROOT, item


HARNESS = r'''
#![allow(dead_code)]
use core::future::{Future, poll_fn};
use core::task::{Context, Poll, Waker};
use std::cell::RefCell;
use std::collections::VecDeque;

struct Boundary {
    start: i32, commit: i32, statuses: VecDeque<i32>, len: isize, read: isize,
    bytes: [u8; 32], events: Vec<&'static str>, paths: Vec<Vec<u8>>, discards: Vec<u32>,
}
impl Default for Boundary {
    fn default() -> Self {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&1u32.to_le_bytes());
        bytes[4..12].copy_from_slice(&0xfedc_ba98_7654_3210u64.to_le_bytes());
        bytes[12..20].copy_from_slice(&0x8765_4321_fedc_ba98u64.to_le_bytes());
        bytes[20..24].copy_from_slice(&0xfedc_ba98u32.to_le_bytes());
        bytes[24..32].copy_from_slice(&0x9876_5432_fedc_ba10u64.to_le_bytes());
        Self { start: 17, commit: 0, statuses: VecDeque::new(), len: 32, read: 32,
            bytes, events: Vec::new(), paths: Vec::new(), discards: Vec::new() }
    }
}
thread_local! { static BOUNDARY: RefCell<Boundary> = RefCell::new(Boundary::default()); }
fn boundary<T>(f: impl FnOnce(&mut Boundary) -> T) -> T {
    BOUNDARY.with(|state| f(&mut state.borrow_mut()))
}
fn reset() { boundary(|state| *state = Boundary::default()); }

const ERR_IO: i32 = -2;
const ERR_BAD_PARAM: i32 = -4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ContentTypeId(u32);
impl ContentTypeId {
    const BLOB: Self = Self(1);
    const fn raw(self) -> u32 { self.0 }
}

mod vcabi {
    use super::{boundary, ContentTypeId};
    pub unsafe fn trueos_cabi_async_fs_metadata_start_v2(path: *const u8, len: usize) -> i32 {
        boundary(|state| {
            state.events.push("start");
            state.paths.push(unsafe { core::slice::from_raw_parts(path, len) }.to_vec());
            state.start
        })
    }
    pub unsafe fn trueos_cabi_async_fs_create_dir_start_v1(path: *const u8, len: usize) -> i32 {
        boundary(|state| {
            state.events.push("create");
            state.paths.push(unsafe { core::slice::from_raw_parts(path, len) }.to_vec());
            state.start
        })
    }
    pub unsafe fn trueos_cabi_async_fs_remove_leaf_start_v1(
        path: *const u8, len: usize, kind: u32,
    ) -> i32 {
        boundary(|state| {
            state.events.push(match kind { 1 => "file", 2 => "empty-dir", _ => panic!("invalid kind") });
            state.paths.push(unsafe { core::slice::from_raw_parts(path, len) }.to_vec());
            state.start
        })
    }
    pub unsafe fn trueos_cabi_async_fs_checked_write_begin_v1(
        path: *const u8, len: usize, total: usize, kind: u32, flags: u32, hash: *const u8,
    ) -> i32 {
        assert_eq!((total, kind, flags), (0, ContentTypeId::BLOB.raw(), 10));
        assert_eq!(unsafe { core::slice::from_raw_parts(hash, 32) }, &[7; 32]);
        boundary(|state| {
            state.events.push("reset-start");
            state.paths.push(unsafe { core::slice::from_raw_parts(path, len) }.to_vec());
            state.start
        })
    }
    pub unsafe fn trueos_cabi_async_fs_write_chunk(
        _: u32, _: usize, _: *const u8, _: usize,
    ) -> i32 {
        panic!("empty reset cannot send chunks")
    }
    pub unsafe fn trueos_cabi_async_fs_write_commit(id: u32) -> i32 {
        assert_eq!(id, 17);
        boundary(|state| { state.events.push("commit"); state.commit })
    }
    pub fn trueos_cabi_async_fs_status(id: u32) -> i32 {
        assert_eq!(id, 17);
        boundary(|state| {
            state.events.push("status");
            state.statuses.pop_front().unwrap_or(1)
        })
    }
    pub fn trueos_cabi_async_fs_result_len(id: u32) -> isize {
        assert_eq!(id, 17);
        boundary(|state| { state.events.push("length"); state.len })
    }
    pub unsafe fn trueos_cabi_async_fs_result_read(
        id: u32, offset: usize, out: *mut u8, cap: usize,
    ) -> isize {
        assert_eq!((id, offset, cap), (17, 0, 32));
        boundary(|state| {
            state.events.push("read");
            let count = usize::try_from(state.read).unwrap_or(0).min(cap);
            unsafe { core::ptr::copy_nonoverlapping(state.bytes.as_ptr(), out, count); }
            state.read
        })
    }
    pub fn trueos_cabi_async_fs_discard(id: u32) -> i32 {
        boundary(|state| { state.events.push("discard"); state.discards.push(id); });
        0
    }
}

// @PRODUCTION@

fn complete<T>(future: impl Future<Output = Result<T, i32>>) -> Result<T, i32> {
    let mut future = core::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    for _ in 0..8 {
        if let Poll::Ready(result) = future.as_mut().poll(&mut context) { return result; }
    }
    panic!("operation stayed pending");
}

#[test]
fn decodes_exact_record_fields_and_preserves_utf8_selector_path() {
    reset();
    let path = "trueosfs:disc7/dir/Größe.txt".as_bytes();
    let metadata = complete(metadata_v2(path)).unwrap();
    assert_eq!(metadata, MetadataV2 { kind: NodeKind::File, len: 0xfedc_ba98_7654_3210,
        file_id: 0x8765_4321_fedc_ba98, root_id: 0xfedc_ba98, revision: 0x9876_5432_fedc_ba10 });
    assert!(metadata.is_file());
    assert!(!metadata.is_dir());
    assert_eq!(metadata.len(), 0xfedc_ba98_7654_3210);
    boundary(|state| {
        assert_eq!(state.paths, [path.to_vec()]);
        assert_eq!(state.discards, [17]);
        assert_eq!(state.events, ["start", "status", "length", "read", "discard"]);
    });
    reset();
    boundary(|state| { state.bytes = [0; 32]; state.bytes[..4].copy_from_slice(&2u32.to_le_bytes()); });
    assert_eq!(complete(metadata_v2(b"/")), Ok(MetadataV2 {
        kind: NodeKind::Directory, len: 0, file_id: 0, root_id: 0, revision: 0,
    }));
    boundary(|state| assert_eq!(state.discards, [17]));
}

#[test]
fn malformed_payload_lengths_and_kinds_fail_and_release_operation() {
    for len in [0, 12, 16, 31, 33, isize::MAX, -17] {
        reset(); boundary(|state| state.len = len);
        assert_eq!(complete(metadata_v2(b"file")), Err(if len < 0 { len as i32 } else { ERR_IO }));
        boundary(|state| {
            assert_eq!(state.discards, [17]);
            assert!(!state.events.contains(&"read"));
        });
    }
    for kind in [0u32, 3, u32::MAX] {
        reset(); boundary(|state| state.bytes[..4].copy_from_slice(&kind.to_le_bytes()));
        assert_eq!(complete(metadata_v2(b"file")), Err(ERR_IO));
        boundary(|state| assert_eq!(state.discards, [17]));
    }
}

#[test]
fn rejects_partial_oversized_and_failed_result_reads() {
    for count in [0, 1, 31, 33, -8, -17] {
        reset(); boundary(|state| state.read = count);
        assert_eq!(complete(metadata_v2(b"file")), Err(if count < 0 { count as i32 } else { ERR_IO }));
        boundary(|state| assert_eq!(state.discards, [17]));
    }
}

#[test]
fn rejected_starts_do_not_discard_an_unowned_operation() {
    for start in [0, -8, -17] {
        reset(); boundary(|state| state.start = start);
        assert_eq!(complete(metadata_v2(b"file")), Err(if start == 0 { ERR_BAD_PARAM } else { start }));
        boundary(|state| {
            assert_eq!(state.events, ["start"]);
            assert!(state.discards.is_empty());
        });
    }
}

#[test]
fn ready_failures_release_once_and_pending_operations_can_finish() {
    for status in [-2, -8, -17] {
        reset(); boundary(|state| state.statuses.push_back(status));
        assert_eq!(complete(metadata_v2(b"file")), Err(status));
        boundary(|state| {
            assert_eq!(state.discards, [17]);
            assert!(!state.events.contains(&"length"));
        });
    }
    reset(); boundary(|state| state.statuses.extend([0, 0, 1]));
    assert!(complete(metadata_v2(b"file")).is_ok());
    boundary(|state| {
        assert_eq!(state.discards, [17]);
        assert_eq!(state.events.iter().filter(|event| **event == "status").count(), 3);
    });
}

#[test]
fn unpolled_and_cancelled_futures_respect_operation_ownership() {
    reset();
    drop(metadata_v2(b"file"));
    boundary(|state| assert!(state.events.is_empty()));
    boundary(|state| state.statuses.push_back(0));
    let mut future = Box::pin(metadata_v2(b"file"));
    assert!(future.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    boundary(|state| assert!(state.discards.is_empty()));
    drop(future);
    boundary(|state| {
        assert_eq!(state.events, ["start", "status", "discard"]);
        assert_eq!(state.discards, [17]);
    });
}

#[test]
fn zero_and_oversized_paths_cross_the_boundary_without_inventing_bytes() {
    reset();
    assert!(complete(metadata_v2(&[])).is_ok());
    boundary(|state| assert_eq!(state.paths, [Vec::<u8>::new()]));

    reset(); boundary(|state| state.start = -7);
    let oversized = vec![b'a'; 4097];
    assert_eq!(complete(metadata_v2(&oversized)), Err(-7));
    boundary(|state| {
        assert_eq!(state.paths, [oversized]);
        assert_eq!(state.events, ["start"]);
        assert!(state.discards.is_empty());
    });

    reset(); boundary(|state| state.start = -7);
    assert_eq!(complete(create_dir(&vec![b'b'; 4097])), Err(-7));
    assert_eq!(complete(remove_file(&vec![b'c'; 4097])), Err(-7));
}

#[test]
fn operations_discard_idempotently_across_zeroed_and_repeated_calls() {
    reset();
    let mut operation = Operation { id: 17 };
    operation.discard();
    operation.discard();
    boundary(|state| {
        assert_eq!(state.discards, [17]);
        assert_eq!(state.events, ["discard"]);
    });
}

#[test]
fn native_create_preserves_selector_and_utf8_and_discards_after_commit() {
    reset();
    let path = "trueosfs:disc7/Größe/new".as_bytes();
    assert_eq!(complete(create_dir(path)), Ok(()));
    boundary(|state| {
        assert_eq!(state.paths, [path.to_vec()]);
        assert_eq!(state.events, ["create", "status", "discard"]);
        assert_eq!(state.discards, [17]);
    });
}

#[test]
fn native_create_rejections_pending_and_cancellation_preserve_ownership() {
    for start in [0, -9, -8, -7, -4] {
        reset(); boundary(|state| state.start = start);
        assert_eq!(complete(create_dir(b"p/new")), Err(if start == 0 { ERR_BAD_PARAM } else { start }));
        boundary(|state| {
            assert_eq!(state.events, ["create"]);
            assert!(state.discards.is_empty());
        });
    }
    for status in [-2, -3, -7, -8, -9] {
        reset(); boundary(|state| state.statuses.push_back(status));
        assert_eq!(complete(create_dir(b"p/new")), Err(status));
        boundary(|state| assert_eq!(state.discards, [17]));
    }
    reset(); boundary(|state| state.statuses.extend([0, 0, 1]));
    assert_eq!(complete(create_dir(b"p/new")), Ok(()));
    boundary(|state| {
        assert_eq!(state.events, ["create", "status", "status", "status", "discard"]);
        assert_eq!(state.discards, [17]);
    });
    reset(); drop(create_dir(b"p/new"));
    boundary(|state| assert!(state.events.is_empty()));
    boundary(|state| state.statuses.push_back(0));
    let mut future = Box::pin(create_dir(b"p/new"));
    assert!(future.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    boundary(|state| assert!(state.discards.is_empty()));
    drop(future);
    boundary(|state| {
        assert_eq!(state.events, ["create", "status", "discard"]);
        assert_eq!(state.discards, [17]);
    });
}

#[test]
fn remove_leaf_preserves_kind_utf8_statuses_and_single_release() {
    for directory in [false, true] {
        reset();
        let path = "trueosfs:disc7/Größe/leaf".as_bytes();
        let result = if directory { complete(remove_empty_dir(path)) } else { complete(remove_file(path)) };
        assert_eq!(result, Ok(()));
        boundary(|state| {
            assert_eq!(state.paths, [path.to_vec()]);
            assert_eq!(state.events, [if directory { "empty-dir" } else { "file" }, "status", "discard"]);
            assert_eq!(state.discards, [17]);
        });
    }
    for start in [0, -7, -8, -9] {
        reset(); boundary(|state| state.start = start);
        assert_eq!(complete(remove_file(b"leaf")), Err(if start == 0 { ERR_BAD_PARAM } else { start }));
        boundary(|state| {
            assert_eq!(state.events, ["file"]);
            assert!(state.discards.is_empty());
        });
    }
    for status in [-2, -3, -7, -8, -9] {
        reset(); boundary(|state| state.statuses.push_back(status));
        assert_eq!(complete(remove_empty_dir(b"leaf")), Err(status));
        boundary(|state| assert_eq!(state.discards, [17]));
    }
    reset(); boundary(|state| state.statuses.extend([0, 0, 1]));
    assert_eq!(complete(remove_file(b"leaf")), Ok(()));
    boundary(|state| {
        assert_eq!(state.events, ["file", "status", "status", "status", "discard"]);
        assert_eq!(state.discards, [17]);
    });
    reset(); drop(remove_empty_dir(b"leaf"));
    boundary(|state| assert!(state.events.is_empty()));
    boundary(|state| state.statuses.push_back(0));
    let mut future = Box::pin(remove_empty_dir(b"leaf"));
    assert!(future.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    drop(future);
    boundary(|state| {
        assert_eq!(state.events, ["empty-dir", "status", "discard"]);
        assert_eq!(state.discards, [17]);
    });
}

#[test]
fn empty_reset_waits_for_commit_then_discards_exactly_once() {
    reset(); boundary(|state| state.statuses.extend([0, 1]));
    let path = "trueosfs:disc7/Größe.txt".as_bytes();
    assert_eq!(complete(reset_blob_checked(path, [7; 32])), Ok(()));
    boundary(|state| {
        assert_eq!(state.paths, [path.to_vec()]);
        assert_eq!(state.events, ["reset-start", "commit", "status", "status", "discard"]);
        assert_eq!(state.discards, [17]);
    });
}

#[test]
fn reset_failures_cancellation_zero_path_and_rejected_start_preserve_ownership() {
    let path = "trueosfs:disc7/Größe.txt";
    for code in [-4, -17] {
        reset(); boundary(|state| state.start = code);
        assert_eq!(complete(reset_blob_checked(path.as_bytes(), [7; 32])), Err(code));
        boundary(|state| {
            assert_eq!(state.events, ["reset-start"]);
            assert!(state.discards.is_empty());
        });
    }
    reset(); boundary(|state| state.commit = -2);
    assert_eq!(complete(reset_blob_checked(path.as_bytes(), [7; 32])), Err(-2));
    boundary(|state| assert_eq!(state.events, ["reset-start", "commit", "discard"]));
    reset(); boundary(|state| state.statuses.push_back(-17));
    assert_eq!(complete(reset_blob_checked(path.as_bytes(), [7; 32])), Err(-17));
    boundary(|state| assert_eq!(state.events, ["reset-start", "commit", "status", "discard"]));
    reset(); drop(reset_blob_checked(path.as_bytes(), [7; 32]));
    boundary(|state| assert!(state.events.is_empty()));
    boundary(|state| state.statuses.push_back(0));
    let mut future = Box::pin(reset_blob_checked(path.as_bytes(), [7; 32]));
    assert!(future.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    drop(future);
    boundary(|state| {
        assert_eq!(state.events, ["reset-start", "commit", "status", "discard"]);
    });
    reset(); boundary(|state| state.statuses.push_back(1));
    assert_eq!(complete(reset_blob_checked(&[], [7; 32])), Ok(()));
    boundary(|state| assert_eq!(state.paths, [Vec::<u8>::new()]));
}
'''


def build() -> str:
    source = (SDK_ROOT / "src/vfs_async.rs").read_text()
    production = "\n".join(
        [
            "#[derive(Clone, Copy, Debug, Eq, PartialEq)]\n"
            + item(source, "pub enum NodeKind"),
            "#[derive(Clone, Copy, Debug, Eq, PartialEq)]\n"
            + item(source, "pub struct MetadataV2"),
            *[
                item(source, signature)
                for signature in (
                    "impl MetadataV2",
                    "struct Operation",
                    "pub struct TypedWrite",
                    "impl TypedWrite",
                    "impl Operation",
                    "impl Drop for Operation",
                    "pub async fn reset_blob_checked(",
                    "pub async fn create_dir(",
                    "pub async fn metadata_v2(",
                    "pub async fn remove_file(",
                    "pub async fn remove_empty_dir(",
                    "async fn remove_leaf(",
                )
            ],
        ]
    )
    return HARNESS.replace("// @PRODUCTION@", production)
