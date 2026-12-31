"""Assemble the kernel-side CABI and storage-publication fixtures."""

from __future__ import annotations

from .support import ROOT, TESTPY, item


def _fixture(name: str) -> str:
    return (TESTPY / "fixtures" / name).read_text()


def create_dir() -> str:
    source = (ROOT / "src/r/fs/trueosfs.rs").read_text()
    production = "\n".join(
        [
            "#[derive(Clone, Copy, Debug, Eq, PartialEq)]\n"
            + item(source, "pub enum CreateDirectoryError"),
            item(source, "impl From<block::Error> for CreateDirectoryError"),
            item(source, "pub async fn create_directory_new_async("),
            item(source, "async fn create_directory_with_policy_async("),
            item(source, "fn validate_indexed_directory_target("),
        ]
    )
    return _fixture("native_create_dir.rs").replace("// @PRODUCTION@", production)


def remove_leaf() -> str:
    source = (ROOT / "src/r/fs/trueosfs.rs").read_text()
    production = "\n".join(
        [
            "#[derive(Clone, Copy, Debug, Eq, PartialEq)]\n"
            + item(source, "pub enum RemoveNodeError"),
            item(source, "impl From<block::Error> for RemoveNodeError"),
            item(source, "pub async fn remove_recursive_async("),
            item(source, "pub async fn remove_leaf_async("),
            item(source, "fn indexed_directory_is_empty("),
            item(source, "async fn remove_node_with_policy_async("),
            item(source, "fn indexed_removal_entry("),
            item(source, "fn normalized_dir_prefix("),
            item(source, "fn update_root_index_delete("),
            item(source, "fn remove_index_subtree("),
            item(source, "fn update_root_index_delete_tree("),
        ]
    )
    return _fixture("native_remove_leaf.rs").replace("// @PRODUCTION@", production)


def http_request() -> str:
    kernel = (ROOT / "src/r/net/http_request_cabi.rs").read_text().replace(
        "#[trueos_executor::task]\n", ""
    )
    kernel = "\n".join(
        line for line in kernel.splitlines() if not line.startswith("//!")
    )
    tests = _fixture("native_http_request_tests.rs")
    sdk = ROOT.parent / "TRUEOS-V/src/http_request.rs"
    inline_kernel = (
        "pub mod http_request_cabi {\n" + kernel + "\n" + tests + "\n}"
    )
    fixture = _fixture("native_http_request.rs").replace("@SDK@", str(sdk))
    marker = '        #[path="@KERNEL@"] pub mod http_request_cabi;'
    if marker not in fixture:
        raise RuntimeError("native HTTP fixture kernel marker missing")
    return fixture.replace(
        marker,
        "        " + inline_kernel.replace("\n", "\n        "),
    )


_BLOB_RESET_ADMISSION = r'''
#![allow(dead_code)]
use std::string::String;
const FS_ERR_BAD_PARAM: i32 = -4;
const FS_ERR_TYPE_REQUIRED: i32 = -15;
#[derive(Clone, Copy, PartialEq)]
pub struct ContentTypeId(u32);
impl ContentTypeId {
    const NONE: Self = Self(0);
    const BLOB: Self = Self(1);
    fn is_registered(self) -> bool { (1..=2).contains(&self.0) }
}
mod r { pub mod fs { pub mod trueosfs { pub use crate::ContentTypeId; } } }
// @PRODUCTION@
fn start_write_inner(
    _: u32, _: String, total: usize, kind: ContentTypeId, legacy: bool,
    options: Option<CheckedWriteOptions>,
) -> i32 {
    assert!(!legacy);
    let options = options.unwrap();
    assert!(options.reset_blob);
    assert_eq!(total, 0);
    assert!(kind == ContentTypeId::BLOB);
    17
}
#[test]
fn reset_requires_empty_blob_digest_and_exclusive_mode() {
    for create in [false, true] {
        for infer in [false, true] {
            for digest in [None, Some([7; 32])] {
                for len in [0, 1] {
                    for kind in [0, 1, 2, 99] {
                        let options = CheckedWriteOptions {
                            create_new: create, infer_blob: infer, reset_blob: true,
                            expected_sha256: digest,
                        };
                        let rc = start_write_checked(
                            7, "a.txt".into(), len, ContentTypeId(kind), options,
                        );
                        assert_eq!(rc, if kind == 0 { -15 } else if
                            !create && !infer && digest.is_some() && len == 0 && kind == 1
                            { 17 } else { -4 });
                    }
                }
            }
        }
    }
    assert_eq!(
        start_write_checked(
            7, "vFile:startup".into(), 0, ContentTypeId::BLOB,
            CheckedWriteOptions {
                create_new: false, infer_blob: false, reset_blob: true,
                expected_sha256: Some([7; 32]),
            },
        ),
        -4,
    );
}
'''


def blob_reset_admission() -> str:
    source = (ROOT / "src/r/io/async_fs_cabi.rs").read_text()
    production = "\n".join(
        (
            item(source, "pub(crate) struct CheckedWriteOptions"),
            item(source, "pub(crate) fn start_write_checked("),
        )
    )
    return _BLOB_RESET_ADMISSION.replace("// @PRODUCTION@", production)
