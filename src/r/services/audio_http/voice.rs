//! Device microphone capture for a running voice session.
use alloc::vec::Vec;
use spin::Mutex;

use super::{FRAME_BYTES, monotonic_millis, rtp_mic};
use crate::r::cabi_codes::{
    FS_ERR_ALREADY_EXISTS, FS_ERR_BAD_PARAM, FS_ERR_IO, FS_ERR_NO_SPACE, FS_ERR_NOT_FOUND,
    FS_ERR_PERMISSION_DENIED,
};

const READ_FRAMES: usize = rtp_mic::CAPTURE_SAMPLE_RATE / 50;
// A stopped or paused guest ceases to own the shared recorder even if it
// cannot issue its normal close request.
const READ_LEASE_MS: u64 = 1_000;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Owner {
    vm: u8,
    generation: u64,
}

impl Owner {
    fn is_live(self) -> bool {
        let state = crate::hv::vm_state(self.vm);
        self.generation != 0
            && state.running
            && !state.starting
            && !state.stop_requested
            && !state.pause_requested
            && !state.paused
            && !state.restore_inflight
            && crate::hv::vm_run_generation(self.vm) == Some(self.generation)
            && crate::access_key_db::principal_for_vm(self.vm).is_some()
    }

    fn is_voice_owner(self) -> bool {
        self.is_live()
            && crate::hv::with_blueprint_network_identity(
                self.vm,
                self.generation,
                |archive, buildin| !buildin && matches!(archive, "callex.bp" | "codex.bp"),
            ) == Some(true)
    }

    fn is_vmic_owner(self) -> bool {
        self.is_live()
            && crate::hv::with_blueprint_network_identity(
                self.vm,
                self.generation,
                |_archive, buildin| !buildin,
            ) == Some(true)
    }
}

pub(crate) const VMIC_VFILE_PREFIX: &str = "vFile:vmic/";

struct Session {
    owner: Owner,
    capture: rtp_mic::Capture,
    read_until_ms: u64,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

fn expire_session(session: &mut Option<Session>, now: u64) {
    if session
        .as_ref()
        .is_some_and(|session| now >= session.read_until_ms || !session.owner.is_live())
    {
        *session = None;
    }
}

pub(super) fn expire(now: u64) {
    expire_session(&mut SESSION.lock(), now);
}

/// Called only through the VM-local voice vFile broker. Open and close return
/// no bytes. Each read returns up to 20 ms of 48 kHz stereo signed 16-bit
/// little-endian PCM. A failed or disconnected input needs a new session.
/// Address returns the four octets of the active primary IPv4 interface.
pub(crate) fn read(vm: u8, generation: u64, command: &str) -> Result<Vec<u8>, i32> {
    let owner = Owner { vm, generation };
    if !owner.is_voice_owner() {
        return Err(FS_ERR_PERMISSION_DENIED);
    }
    if command == "address" {
        return crate::net::adapter::ipv4_at(crate::net::primary_device_index())
            .map(|ipv4| Vec::from(ipv4))
            .ok_or(FS_ERR_NOT_FOUND);
    }
    session_command(owner, command)
}

/// Neutral VM-local microphone broker (`vFile:vmic/{list,open,read,close}`).
/// Shares the exclusive capture lease with `voice::read` while leaving the
/// GNA3 wake-word tap untouched.
pub(crate) fn read_vmic_for_owner(owner_id: u32, path: &str) -> Result<Vec<u8>, i32> {
    let Some(command) = path.strip_prefix(VMIC_VFILE_PREFIX) else {
        return Err(FS_ERR_BAD_PARAM);
    };
    let vm = owner_id & !0x8000_0000;
    if owner_id & 0x8000_0000 == 0 || vm > u8::MAX as u32 {
        return Err(FS_ERR_NOT_FOUND);
    }
    let vm = vm as u8;
    let generation = crate::hv::vm_run_generation(vm).ok_or(FS_ERR_NOT_FOUND)?;
    let owner = Owner { vm, generation };
    if !owner.is_vmic_owner() {
        return Err(FS_ERR_PERMISSION_DENIED);
    }
    match command {
        "list" => {
            let state = if rtp_mic::status().is_some() {
                "online"
            } else {
                "offline"
            };
            let line = alloc::format!("esp32-rtp {state} {} 2 s16le\n", rtp_mic::CAPTURE_SAMPLE_RATE);
            Ok(line.into_bytes())
        }
        "open" | "open/default" | "open/esp32-rtp" => session_command(owner, "open"),
        "read" => session_command(owner, "read"),
        "close" => session_command(owner, "close"),
        _ => Err(FS_ERR_BAD_PARAM),
    }
}

fn session_command(owner: Owner, command: &str) -> Result<Vec<u8>, i32> {
    let now = monotonic_millis();
    let mut slot = SESSION.lock();
    expire_session(&mut slot, now);
    if slot.as_ref().is_some_and(|session| session.owner != owner) {
        return Err(FS_ERR_PERMISSION_DENIED);
    }
    match command {
        "open" => {
            if let Some(session) = slot.as_mut() {
                if session.capture.input_error().is_some() {
                    *slot = None;
                    return Err(FS_ERR_IO);
                }
                session.read_until_ms = now.saturating_add(READ_LEASE_MS);
                return Ok(Vec::new());
            }
            let capture = rtp_mic::start_live_capture().map_err(|error| match error {
                rtp_mic::LiveCaptureError::Disconnected => FS_ERR_NOT_FOUND,
                rtp_mic::LiveCaptureError::Busy => FS_ERR_ALREADY_EXISTS,
                rtp_mic::LiveCaptureError::NoSpace => FS_ERR_NO_SPACE,
            })?;
            *slot = Some(Session {
                owner,
                capture,
                read_until_ms: now.saturating_add(READ_LEASE_MS),
            });
            Ok(Vec::new())
        }
        "read" => {
            let session = slot.as_mut().ok_or(FS_ERR_NOT_FOUND)?;
            let mut out = Vec::new();
            out.try_reserve_exact(READ_FRAMES * FRAME_BYTES)
                .map_err(|_| FS_ERR_NO_SPACE)?;
            let mut frames = [[0i16; 2]; READ_FRAMES];
            let Ok(count) = session.capture.drain_live(&mut frames) else {
                *slot = None;
                return Err(FS_ERR_IO);
            };
            if !owner.is_live() {
                *slot = None;
                return Err(FS_ERR_PERMISSION_DENIED);
            }
            for &[left, right] in &frames[..count] {
                out.extend_from_slice(&left.to_le_bytes());
                out.extend_from_slice(&right.to_le_bytes());
            }
            session.read_until_ms = now.saturating_add(READ_LEASE_MS);
            Ok(out)
        }
        "close" => {
            *slot = None;
            Ok(Vec::new())
        }
        _ => Err(FS_ERR_BAD_PARAM),
    }
}
