#!/usr/bin/env python3
"""Run real HTTP listener state, segmented upload manager, and JS SHA-256 checks."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]


def item(source, signature):
    start = source.index(signature)
    opening = source.index("{", start)
    depth = 1
    end = opening + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    return source[start:end]


def verify_js_sha256(source: str) -> None:
    if not shutil.which("node"):
        return
    m_k = re.search(r"var SHA256_K=new Int32Array\(\[[^\]]+\]\);", source)
    assert m_k, "missing SHA256_K in script"
    fn_code = item(source, "function createSha256()")
    vectors = [
        b"",
        b"abc",
        b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
        bytes(range(256)) * 4099 + b"tail-12345",
    ]
    expected = [hashlib.sha256(v).hexdigest() for v in vectors]
    node_script = (
        m_k.group(0)
        + "\n"
        + fn_code
        + "\n"
        + """
const assert = require("assert");
const vectors = [
  Buffer.alloc(0),
  Buffer.from("abc"),
  Buffer.from("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
  Buffer.concat([Buffer.from(Array.from({length: 256 * 4099}, (_, i) => i & 255)), Buffer.from("tail-12345")]),
];
const expected = JSON.parse(process.argv[1]);
for (let i = 0; i < vectors.length; i++) {
  const h1 = createSha256();
  h1.update(new Uint8Array(vectors[i]));
  assert.strictEqual(h1.hex(), expected[i], "one-shot mismatch at " + i);

  // Also test chunked odd-sized streaming updates across 64-byte block boundaries.
  const h2 = createSha256();
  let off = 0;
  for (const step of [1, 3, 61, 64, 127, 4096]) {
    if (off >= vectors[i].length) break;
    const end = Math.min(off + step, vectors[i].length);
    h2.update(new Uint8Array(vectors[i].subarray(off, end)));
    off = end;
  }
  if (off < vectors[i].length) {
    h2.update(new Uint8Array(vectors[i].subarray(off)));
  }
  assert.strictEqual(h2.hex(), expected[i], "chunked mismatch at " + i);
}
"""
    )
    subprocess.run(["node", "-e", node_script, json.dumps(expected)], check=True)


def main():
    source = (ROOT / "src/r/fs/http_trueosfs.rs").read_text()
    verify_js_sha256(source)

    hooks = "\n".join([
        item(source, "fn http_submit_server_command("),
        item(source, "fn http_poll_listener("),
        item(source, "fn http_wifi_observe_body("),
        item(source, "struct MultipartPart"),
        item(source, "enum HttpBodyPlan"),
        item(source, "struct HttpResponsePlan"),
        item(source, "fn http_plain_response("),
        item(source, "fn http_parse_explicit_blob_override("),
        item(source, "fn http_upload_content_type("),
        item(source, "fn http_root_tree_script("),
    ])
    harness = r'''
#![allow(dead_code)]
extern crate alloc;
use alloc::string::String;
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
#[cfg(test)]
use sha2::{Digest, Sha256};
#[path="@ROOT@/crates/trueos-v/src/vnet.rs"] mod vnet;
#[path="@ROOT@/crates/trueos-v/src/vhttp_srv.rs"] mod vhttp_srv;
#[path="@ROOT@/src/r/fs/content_type_boundary.rs"] pub(crate) mod content_type_boundary;
#[path="@ROOT@/src/r/fs/http_trueosfs_upload.rs"] mod upload;
use content_type_boundary::verify_named_bytes;
use vnet as api;
#[derive(Clone, Copy, Debug)] struct DeviceHandle;
#[macro_export] macro_rules! log_warn {
    (target: $target:literal; $($args:tt)*) => { let _ = format_args!($($args)*); };
}
#[macro_export] macro_rules! log_important {
    (target: $target:literal; $($args:tt)*) => { let _ = format_args!($($args)*); };
}
mod trueos_time {
    pub static NOW: super::AtomicU64 = super::AtomicU64::new(0);
    pub struct Instant(u64);
    impl Instant {
        pub fn now() -> Self { Self(NOW.load(super::Ordering::Acquire)) }
        pub fn as_millis(&self) -> u64 { self.0 }
    }
}
mod net { pub mod wifi {
    pub static CALLS: super::super::AtomicUsize = super::super::AtomicUsize::new(0);
    pub fn diagnostic_snapshot_text() -> alloc::string::String {
        CALLS.fetch_add(1, super::super::Ordering::Relaxed);
        alloc::string::String::from("wifi-state=Connected\n")
    }
} }
mod r { pub mod fs {
    pub(crate) use crate::content_type_boundary;
    pub mod trueosfs {
        pub static REJECTS: super::super::super::AtomicUsize = super::super::super::AtomicUsize::new(0);
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum ContentIdentityRejectReason { Other }
        pub fn record_type_reject(_reason: ContentIdentityRejectReason) {
            REJECTS.fetch_add(1, super::super::super::Ordering::Relaxed);
        }
    }
} }
struct VNet { accept: Cell<bool>, accepted: RefCell<Vec<api::Command>> }
impl VNet {
    fn submit(&self, cmd: api::Command) -> Result<(), ()> {
        if !self.accept.get() { return Err(()); }
        self.accepted.borrow_mut().push(cmd);
        Ok(())
    }
}
@HOOKS@
#[test]
fn service_rejects_then_retries_without_socket_events_and_retains_pending_ack() {
    let mut server = vhttp_srv::HttpServer::new(80, 1024);
    server.on_event(api::Event::Opened { handle: api::NetHandle(1), kind: api::SocketKind::Tcp });
    let vnet = VNet { accept: Cell::new(false), accepted: RefCell::new(Vec::new()) };
    if let vhttp_srv::HttpServerEvent::Submit(cmd) = server.on_event(api::Event::TcpEstablished {
        handle: api::NetHandle(1), peer: None, peer6: None,
    }) { http_submit_server_command(&vnet, &mut server, cmd); } else { panic!("expected listen"); }
    trueos_time::NOW.store(10, Ordering::Release);
    http_poll_listener(&vnet, &mut server);
    vnet.accept.set(true);
    trueos_time::NOW.store(1_009, Ordering::Release);
    http_poll_listener(&vnet, &mut server);
    assert!(vnet.accepted.borrow().is_empty());
    trueos_time::NOW.store(1_010, Ordering::Release);
    http_poll_listener(&vnet, &mut server);
    assert!(matches!(vnet.accepted.borrow().as_slice(), [api::Command::OpenTcpListen { port: 80 }]));
    trueos_time::NOW.store(u64::MAX, Ordering::Release);
    http_poll_listener(&vnet, &mut server);
    assert_eq!(vnet.accepted.borrow().len(), 1, "accepted listen keeps its token until acknowledgement");
}
#[test]
fn wifi_observe_is_an_exact_read_only_get_route_without_storage_services() {
    assert!(http_wifi_observe_body("POST", "/wifi/observe").is_none());
    assert!(http_wifi_observe_body("GET", "/wifi/observe/other").is_none());
    assert_eq!(net::wifi::CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(http_wifi_observe_body("GET", vhttp_srv::path_only("/wifi/observe?fresh=1")).as_deref(), Some("wifi-state=Connected\n"));
    assert_eq!(net::wifi::CALLS.load(Ordering::Relaxed), 1);
}
#[test]
fn uploads_default_to_blob_without_confirmation_when_unproven() {
    let png = b"\x89PNG\r\n\x1a\nrest";
    assert_eq!(http_upload_content_type("/up/1?name=image.png", "image.png", png).ok(), Some(infer::ContentTypeId::PNG));
    assert_eq!(http_upload_content_type("/up/1?name=opaque.bin", "opaque.bin", b"opaque").ok(), Some(infer::ContentTypeId::BLOB));
    assert_eq!(http_upload_content_type("/up/1?name=noext", "noext", b"opaque").ok(), Some(infer::ContentTypeId::BLOB));
    assert_eq!(http_upload_content_type("/up/1?name=wrong.jpg", "wrong.jpg", png).ok(), Some(infer::ContentTypeId::BLOB));
    assert_eq!(http_upload_content_type("/up/1?name=image.png&content=blob", "image.png", png).ok(), Some(infer::ContentTypeId::BLOB));
    assert_eq!(r::fs::trueosfs::REJECTS.load(Ordering::Relaxed), 0);
    let err = http_upload_content_type("/up/1?name=image.png&content=other", "image.png", png).err().unwrap();
    assert!(err.status.starts_with("HTTP/1.1 400 "));
    assert_eq!(r::fs::trueosfs::REJECTS.load(Ordering::Relaxed), 1);
    let script = http_root_tree_script();
    assert!(!script.contains("up-confirm") && !script.contains("up-discard"));
    assert!(!script.contains("Store this file explicitly as Blob"));
    assert!(script.contains("/up-resume") && script.contains("/up-forget"));
}
#[test]
fn segmented_upload_manager_tracks_parts_verifies_resume_hash_and_forgets() {
    let seg = upload::HTTP_UPLOAD_SEGMENT_BYTES as u64;
    assert_eq!(seg, 256 * 1024 * 1024);
    assert_eq!(upload::HTTP_UPLOAD_RAM_BUDGET_BYTES, 512 * 1024 * 1024);
    assert_eq!(upload::HTTP_UPLOAD_SOFTCAP_BYTES, 16 * 1024 * 1024 * 1024);

    let mut mgr = upload::UploadManager::new();
    assert!(mgr.start_new_upload(1, "disc001".into(), "small.bin".into(), "small.bin".into(), seg, false, "t0".into()).is_err());
    assert!(mgr.start_new_upload(1, "disc001".into(), "too-big.bin".into(), "too-big.bin".into(), upload::HTTP_UPLOAD_SOFTCAP_BYTES + 1, false, "t0".into()).is_err());

    let total = seg * 2 + 1234;
    let (id, stale) = mgr.start_new_upload(1, "disc001".into(), "movies/big.bin".into(), "big.bin".into(), total, false, "t1".into()).unwrap();
    assert!(stale.is_empty());
    assert_eq!(mgr.next_segment_part_path(id), Some((0, "movies/big.bin.part001".into())));

    let seg0 = b"segment-zero-sample-bytes";
    let seg1 = b"segment-one-sample-bytes";
    assert!(mgr.record_segment_committed(id, 0, seg0, "t2".into()));
    assert_eq!(mgr.next_segment_part_path(id), Some((1, "movies/big.bin.part002".into())));
    assert!(mgr.record_segment_committed(id, 1, seg1, "t3".into()));
    assert!(mgr.interrupt_upload(id, "t4".into()));

    let mut hasher = Sha256::new();
    hasher.update(seg0);
    hasher.update(seg1);
    let expected_digest: [u8; 32] = hasher.finalize().into();
    let expected_hex = upload::hex_encode_32(&expected_digest);
    let wrong_hex = "0".repeat(64);

    // Wrong hash, offset, and size must all fail without activating the upload.
    assert_eq!(mgr.prepare_resume(id, seg * 2, total, &wrong_hex).unwrap_err(), upload::ResumeError::HashMismatch);
    assert_eq!(mgr.prepare_resume(id, seg, total, &expected_hex).unwrap_err(), upload::ResumeError::OffsetOrSizeMismatch);
    assert_eq!(mgr.prepare_resume(id, seg * 2, total + 1, &expected_hex).unwrap_err(), upload::ResumeError::OffsetOrSizeMismatch);

    // Matching SHA-256 activates resume with exact remaining tail and part paths in the directory.
    let plan = mgr.prepare_resume(id, seg * 2, total, &expected_hex).unwrap();
    assert_eq!(plan.remaining_bytes, 1234);
    assert_eq!(plan.part_paths, vec!["movies/big.bin.part001", "movies/big.bin.part002"]);

    // Interrupt again and test forget returning all incomplete segment paths for deletion.
    assert!(mgr.interrupt_upload(id, "t5".into()));
    let html = mgr.render_html();
    assert!(html.contains("Partial Uploads (1)") && html.contains("movies/big.bin"));
    let (forgot_root, forgot_parts) = mgr.forget_upload(id).unwrap();
    assert_eq!(forgot_root, 1);
    assert_eq!(forgot_parts, vec!["movies/big.bin.part001", "movies/big.bin.part002"]);
    assert!(mgr.render_html().is_empty());
}
#[test]
fn segmented_detector_handles_split_utf8_and_large_blueprints_and_ten_partials_render() {
    // 4-byte UTF-8 emoji split 2+2 across a segment boundary.
    let emoji = "hello 🌍 world".as_bytes();
    let split = 8; // inside the 4-byte 🌍 sequence (bytes 6..10)
    let mut det = upload::SegmentedContentDetector::new("notes.txt", emoji.len() as u64, false);
    det.observe_chunk(&emoji[..split]);
    det.observe_chunk(&emoji[split..]);
    assert_eq!(det.finish(), infer::ContentTypeId::UTF8_TEXT);

    // Invalid UTF-8 in a later segment falls back to BLOB.
    let mut bad = upload::SegmentedContentDetector::new("notes.txt", 10, false);
    bad.observe_chunk(b"valid");
    bad.observe_chunk(&[0xff, 0xfe]);
    assert_eq!(bad.finish(), infer::ContentTypeId::BLOB);

    // >256 MiB TRBP v1 Blueprint recognizes payload length against total_bytes.
    let total_bp = 300 * 1024 * 1024u64;
    let payload_len = (total_bp - 24) as u32;
    let mut hdr = [0u8; 32];
    hdr[..4].copy_from_slice(b"TRBP");
    hdr[4..6].copy_from_slice(&1u16.to_le_bytes());
    hdr[16..20].copy_from_slice(&payload_len.to_le_bytes());
    let mut bp_det = upload::SegmentedContentDetector::new("heavy.bp", total_bp, false);
    bp_det.observe_chunk(&hdr);
    assert_eq!(bp_det.finish(), infer::ContentTypeId::TRUEOS_BLUEPRINT);

    // Tracking 10 incomplete partial uploads keeps top 3 primary and remaining 7 in details.
    let mut mgr = upload::UploadManager::new();
    let seg = upload::HTTP_UPLOAD_SEGMENT_BYTES as u64;
    for idx in 0..10u32 {
        let name = format!("arc{idx}.bin");
        let path = format!("dir/{name}");
        let (id, _) = mgr.start_new_upload(1, "disc001".into(), path, name, seg * 2, false, "now".into()).unwrap();
        mgr.record_segment_committed(id, 0, b"x", "now".into());
        mgr.interrupt_upload(id, "now".into());
    }
    let html = mgr.render_html();
    assert!(html.contains("Partial Uploads (10)"));
    assert!(html.contains("older partial uploads (7)"));
}
'''.replace("@ROOT@", str(ROOT)).replace("@HOOKS@", hooks)
    channel = re.search(r'channel\s*=\s*"([^"]+)"',
                        (ROOT / "rust-toolchain.toml").read_text()).group(1)
    with tempfile.TemporaryDirectory(prefix="http-listener-recovery-") as directory:
        project = Path(directory)
        src_dir = project / "src"
        src_dir.mkdir()
        (src_dir / "lib.rs").write_text(harness)
        (project / "Cargo.toml").write_text(f'''[package]
name = "trueos-http-trueosfs-tests"
version = "0.1.0"
edition = "2024"
[workspace]
[dependencies]
infer = {{ path = {json.dumps(str(ROOT.parent / "TRUEOS-V/vendor/infer"))}, default-features = false, features = ["alloc"] }}
sha2 = {{ version = "=0.10.9", default-features = false }}
''')
        env = dict(os.environ)
        env["CARGO_TARGET_DIR"] = str(ROOT / "tgt/http-trueosfs-host-tests")
        env["RUSTUP_TOOLCHAIN"] = channel
        subprocess.run(["cargo", "test", "--offline", "--manifest-path", str(project / "Cargo.toml")],
                       cwd=project, env=env, check=True)


if __name__ == "__main__":
    main()
