#!/usr/bin/env python3
"""Run the bare-metal RTP microphone state tests on the host."""
import json
from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
HARNESS = r'''
#![allow(dead_code)]
extern crate alloc;
extern crate self as spin;
extern crate self as v;

#[path = @VNET@] pub mod vnet;

#[macro_export]
macro_rules! log_info { (target: $target:expr; $($args:tt)*) => {{ let _ = format_args!($($args)*); }}; }

pub struct Mutex<T>(std::sync::Mutex<T>);
impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self { Self(std::sync::Mutex::new(value)) }
    pub fn lock(&self) -> std::sync::MutexGuard<'_, T> { self.0.lock().unwrap() }
}

mod r {
    #[path = @CABI@] pub mod cabi_codes;
}

use std::sync::atomic::{AtomicU64, Ordering};
static GENERATION: AtomicU64 = AtomicU64::new(1);

mod hv {
    pub struct State {
        pub running: bool,
        pub starting: bool,
        pub stop_requested: bool,
        pub pause_requested: bool,
        pub paused: bool,
        pub restore_inflight: bool,
    }

    pub fn vm_state(vm: u8) -> State {
        State { running: vm < 5, starting: false, stop_requested: false,
            pause_requested: false, paused: false, restore_inflight: false }
    }

    pub fn vm_run_generation(vm: u8) -> Option<u64> {
        (vm < 5).then(|| super::GENERATION.load(super::Ordering::SeqCst))
    }

    pub fn with_blueprint_network_identity<T>(
        vm: u8, generation: u64, check: impl FnOnce(&str, bool) -> T,
    ) -> Option<T> {
        let archive = match vm {
            0 => "codex.bp",
            1 | 3 | 4 => "callex.bp",
            _ => "other.bp",
        };
        (vm_run_generation(vm) == Some(generation)).then(|| check(archive, vm == 4))
    }
}

mod access_key_db {
    pub fn principal_for_vm(vm: u8) -> Option<u8> { (vm < 5 && vm != 3).then_some(vm) }
}

mod net {
    pub fn primary_device_index() -> usize { 3 }
    pub mod adapter {
        pub fn ipv4_at(index: usize) -> Option<[u8; 4]> {
            (index == 3).then_some([192, 0, 2, 1])
        }
    }
}

mod audio_http {
    use super::{AtomicU64, GENERATION, Ordering};
    use crate::r::cabi_codes::{FS_ERR_IO, FS_ERR_NOT_FOUND, FS_ERR_PERMISSION_DENIED};

    const SAMPLE_RATE: usize = 48_000;
    const FRAME_BYTES: usize = 4;
    static TIME: AtomicU64 = AtomicU64::new(0);
    fn monotonic_millis() -> u64 { TIME.load(Ordering::SeqCst) }
    #[path = @MIC@] mod rtp_mic;
    #[path = @VOICE@] mod voice;

    fn send(sequence: u16, stamp: u32, frames: usize) {
        let mut bytes = vec![0x80, 96];
        bytes.extend_from_slice(&sequence.to_be_bytes());
        bytes.extend_from_slice(&stamp.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend([0x12, 0x34, 0xff, 0xfe].repeat(frames));
        rtp_mic::receive(crate::vnet::EndpointV4::new([192, 0, 2, 5], 5004), &bytes);
    }

    #[test]
    fn native_codex_capture_is_bounded_and_expires_without_a_reader() {
        assert_eq!(voice::read(2, 1, "address"), Err(FS_ERR_PERMISSION_DENIED));
        assert_eq!(voice::read(3, 1, "address"), Err(FS_ERR_PERMISSION_DENIED));
        assert_eq!(voice::read(4, 1, "address"), Err(FS_ERR_PERMISSION_DENIED));
        assert_eq!(voice::read(0, 1, "address"), Ok(vec![192, 0, 2, 1]));
        assert_eq!(voice::read(1, 1, "address"), Ok(vec![192, 0, 2, 1]));
        assert_eq!(voice::read(0, 1, "open"), Err(FS_ERR_NOT_FOUND));

        let tap = rtp_mic::start_tap().unwrap();
        send(0, 0, 8);
        assert_eq!(voice::read(0, 1, "open"), Ok(vec![]));
        assert_eq!(voice::read(1, 1, "read"), Err(FS_ERR_PERMISSION_DENIED));
        assert_eq!(voice::read(0, 1, "read"), Ok(vec![]));
        for packet in 0..4 {
            send(packet + 1, 8 + u32::from(packet) * 250, 250);
        }
        assert_eq!(voice::read(0, 1, "read"), Ok([0x34, 0x12, 0xfe, 0xff].repeat(960)));
        assert_eq!(voice::read(0, 1, "read"), Ok([0x34, 0x12, 0xfe, 0xff].repeat(40)));
        assert_eq!(tap.drain(&mut [[0; 2]; 16]).unwrap().frames, 16);

        send(5, 200_000, 8);
        assert_eq!(voice::read(0, 1, "read"), Err(FS_ERR_IO));
        assert_eq!(voice::read(0, 1, "open"), Ok(vec![]));
        TIME.store(1_001, Ordering::SeqCst);
        voice::expire(1_001);
        assert_eq!(voice::read(0, 1, "read"), Err(FS_ERR_NOT_FOUND));

        assert_eq!(voice::read(0, 1, "open"), Ok(vec![]));
        GENERATION.store(2, Ordering::SeqCst);
        assert_eq!(voice::read(0, 1, "read"), Err(FS_ERR_PERMISSION_DENIED));
        assert_eq!(voice::read(0, 2, "read"), Err(FS_ERR_NOT_FOUND));
        assert_eq!(voice::read(0, 2, "open"), Ok(vec![]));
        assert_eq!(voice::read(0, 2, "close"), Ok(vec![]));
        assert_eq!(voice::read(1, 2, "open"), Ok(vec![]));
        send(6, 200_008, 1);
        assert_eq!(voice::read(1, 2, "read"), Ok(vec![0x34, 0x12, 0xfe, 0xff]));
        assert_eq!(voice::read(0, 2, "close"), Err(FS_ERR_PERMISSION_DENIED));
        assert_eq!(voice::read(1, 2, "close"), Ok(vec![]));
        assert!(rtp_mic::start_capture().is_ok());
    }

    #[test]
    fn vmic_vfile_allows_non_codex_blueprints_and_shares_lease() {
        GENERATION.store(1, Ordering::SeqCst);
        TIME.store(10_000, Ordering::SeqCst);
        let other_vm = 0x8000_0000 | 2;
        let codex_vm = 0x8000_0000 | 0;
        let buildin_vm = 0x8000_0000 | 4;

        // Buildin VMs and missing VM bit are denied.
        assert_eq!(voice::read_vmic_for_owner(buildin_vm, "vFile:vmic/list"), Err(FS_ERR_PERMISSION_DENIED));
        assert_eq!(voice::read_vmic_for_owner(2, "vFile:vmic/list"), Err(FS_ERR_NOT_FOUND));

        // Any live non-buildin Blueprint can list sources.
        assert_eq!(
            voice::read_vmic_for_owner(other_vm, "vFile:vmic/list"),
            Ok(b"esp32-rtp offline 48000 2 s16le\n".to_vec())
        );

        send(1, 0, 1);
        assert_eq!(
            voice::read_vmic_for_owner(other_vm, "vFile:vmic/list"),
            Ok(b"esp32-rtp online 48000 2 s16le\n".to_vec())
        );

        // Open/read/close works for other.bp and shares the exclusive lease with voice::read.
        assert_eq!(voice::read_vmic_for_owner(other_vm, "vFile:vmic/open/esp32-rtp"), Ok(vec![]));
        assert_eq!(voice::read_vmic_for_owner(codex_vm, "vFile:vmic/open"), Err(FS_ERR_PERMISSION_DENIED));
        assert_eq!(voice::read(0, 1, "open"), Err(FS_ERR_PERMISSION_DENIED));
        send(2, 1, 1);
        assert_eq!(voice::read_vmic_for_owner(other_vm, "vFile:vmic/read"), Ok(vec![0x34, 0x12, 0xfe, 0xff]));
        assert_eq!(voice::read_vmic_for_owner(other_vm, "vFile:vmic/close"), Ok(vec![]));
        assert_eq!(voice::read_vmic_for_owner(codex_vm, "vFile:vmic/open"), Ok(vec![]));
        assert_eq!(voice::read_vmic_for_owner(codex_vm, "vFile:vmic/close"), Ok(vec![]));
    }
}
'''


def main():
    harness = HARNESS.replace('@VNET@', json.dumps(str(ROOT.parent / 'TRUEOS-V/src/vnet.rs')))
    harness = harness.replace('@MIC@', json.dumps(str(ROOT / 'src/r/services/audio_http/rtp_mic.rs')))
    harness = harness.replace('@VOICE@', json.dumps(str(ROOT / 'src/r/services/audio_http/voice.rs')))
    harness = harness.replace('@CABI@', json.dumps(str(ROOT / 'src/r/cabi_codes.rs')))
    with tempfile.TemporaryDirectory() as directory:
        source = Path(directory) / 'rtp_mic.rs'
        binary = Path(directory) / 'test_rtp_mic'
        source.write_text(harness)
        subprocess.run(['rustc', '--edition=2024', '--test', str(source), '-o', str(binary)], check=True)
        subprocess.run([str(binary), '--test-threads=1'], check=True)


if __name__ == '__main__':
    main()
