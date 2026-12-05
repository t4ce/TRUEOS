//! Host-owned complete clips and bounded progressive PCM handoff.
use crate::r::services::audio_playback::{
    MAX_SPEECH_TEXT_BYTES, ProducerOwner, SINK, SPEECH_STATE_HEADER_BYTES, monotonic_millis,
    validate_append_size, validate_size,
};
use crate::spirit::lilly_protocol::{self, SpeechCue, SpeechTurn};

const SPIRIT_SPEECH_EVENT: u64 = 6;
const SPIRIT_SPEECH_EVENT_BYTES: usize = 9;
const SPEECH_ANNOUNCE: u64 = 7;
const SPEECH_SEAL: u64 = 8;
pub(crate) const SPEECH_QUERY: u64 = 9;
const PRIVATE_VOICE_BEGIN: u64 = 10;
const SPEECH_FRAME_BYTES: usize = size_of::<u64>();
const SPEECH_QUERY_MAX_BYTES: usize = SPEECH_STATE_HEADER_BYTES + MAX_SPEECH_TEXT_BYTES;

fn submit(owner: ProducerOwner, bytes: &[u8]) -> i32 {
    // The clip must outlive the caller and its VM heap/teardown.
    crate::allocators::with_host_alloc_domain_strong(|| {
        let mut sink = SINK.lock();
        let _ = sink.expire(monotonic_millis());
        sink.submit(owner, bytes).map_or_else(|error| error, |_| 0)
    })
}

/// VMCALL input is restricted to PCM in the calling VM's heap.
/// This avoids large shared-page transfers while the paused caller keeps the
/// complete input allocation alive until we have copied it.
pub(crate) fn submit_guest(vm_id: u8, address: u64, bytes: u64) -> i32 {
    let (Ok(address), Ok(bytes)) = (usize::try_from(address), usize::try_from(bytes)) else {
        return -22;
    };
    if let Err(error) = validate_size(bytes) {
        return error;
    }
    let Some(pcm) = guest_pcm(vm_id, address, bytes) else {
        return -14;
    };
    let Some(generation) = crate::hv::vm_run_generation(vm_id) else {
        return -14;
    };
    submit(
        ProducerOwner::Vm {
            id: vm_id,
            generation,
        },
        pcm,
    )
}

fn guest_pcm<'a>(vm_id: u8, address: usize, bytes: usize) -> Option<&'a [u8]> {
    guest_heap_range(vm_id, address, bytes)?;
    Some(unsafe { core::slice::from_raw_parts(address as *const u8, bytes) })
}

fn guest_heap_range(vm_id: u8, address: usize, bytes: usize) -> Option<()> {
    let (start, end) = crate::allocators::hv_guest_heap_bounds(vm_id)?;
    let limit = address.checked_add(bytes)?;
    if address == 0 || address < start || limit > end {
        return None;
    }
    Some(())
}

/// Submit one complete stereo s16le/48 kHz clip, at most 120 seconds. Returns 0
/// after a host-owned copy, or successful discard if both producer slots are occupied.
/// Negative values reject invalid size (-22), oversize (-27), invalid memory
/// (-14), allocation failure (-12), or transport failure (-5).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_http_audio_clip_submit_v1(
    pcm_ptr: *const u8,
    pcm_bytes: usize,
) -> i32 {
    if let Err(error) = validate_size(pcm_bytes) {
        return error;
    }
    if pcm_ptr.is_null() {
        return -14;
    }
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let (status, value) = trueos_vm::vmcall::call(
            trueos_vm::vmcall::OP_BP_HTTP_AUDIO_CLIP_SUBMIT_V1,
            pcm_ptr as u64,
            pcm_bytes as u64,
        );
        return if status == trueos_vm::vmcall::STATUS_OK {
            value as i64 as i32
        } else {
            -5
        };
    }
    if let Some(vm_id) = crate::hv::current_guest_execution_context_vm_id() {
        return submit_guest(vm_id, pcm_ptr as u64, pcm_bytes as u64);
    }
    let Some(pcm) = crate::native_abi::abi_read_bytes(pcm_ptr, pcm_bytes) else {
        return -14;
    };
    submit(ProducerOwner::Host, pcm)
}

fn validate_stream_request(action: u64, stream: u64, bytes: usize) -> Result<(), i32> {
    match action {
        0 | 5 | PRIVATE_VOICE_BEGIN if stream == 0 && bytes == 0 => Ok(()),
        1 if (1..=i64::MAX as u64).contains(&stream) => validate_append_size(bytes),
        2 | 3 | 4 if (1..=i64::MAX as u64).contains(&stream) && bytes == 0 => Ok(()),
        SPIRIT_SPEECH_EVENT if stream <= i64::MAX as u64 && bytes == SPIRIT_SPEECH_EVENT_BYTES => Ok(()),
        SPEECH_ANNOUNCE if (1..=i64::MAX as u64).contains(&stream)
            && (SPEECH_FRAME_BYTES + 1..=SPEECH_FRAME_BYTES + MAX_SPEECH_TEXT_BYTES).contains(&bytes) => Ok(()),
        SPEECH_SEAL if (1..=i64::MAX as u64).contains(&stream) && bytes == 2 * SPEECH_FRAME_BYTES => Ok(()),
        _ => Err(-22),
    }
}

fn is_blueprint(owner: ProducerOwner, name: &str, filename: &str) -> bool {
    let ProducerOwner::Vm { id, generation } = owner else { return false };
    crate::hv::with_blueprint_network_identity(id, generation, |archive, _| {
        archive.rsplit('/').next().is_some_and(|entry| {
            entry.eq_ignore_ascii_case(name) || entry.eq_ignore_ascii_case(filename)
        })
    }) == Some(true)
}

fn speech_event(owner: ProducerOwner, stream: u64, payload: &[u8]) -> i64 {
    let (cue, turn) = match decode_speech_event(stream, payload) {
        Ok(event) => event,
        Err(error) => return i64::from(error),
    };
    let ProducerOwner::Vm { id: vm_id, generation } = owner else {
        return -13;
    };
    if !is_blueprint(owner, "ptts", "ptts.bp") || (stream != 0 && !SINK.lock().owns_live_pcm(owner, stream)) {
        return -13;
    }
    crate::allocators::with_host_alloc_domain_strong(|| {
        lilly_protocol::speech_event(SpeechTurn { vm_id, generation, turn }, stream, cue);
    });
    0
}

fn decode_speech_event(stream: u64, payload: &[u8]) -> Result<(SpeechCue, u64), i32> {
    let [kind, turn @ ..] = payload else { return Err(-22) };
    let turn = u64::from_le_bytes(turn.try_into().map_err(|_| -22)?);
    let cue = match (*kind, stream) {
        (0, 1..) => SpeechCue::Continue,
        (1, 1..) => SpeechCue::Thought,
        (2, 1..) => SpeechCue::Answer,
        (3, 1..) => SpeechCue::Done,
        (4, 0) => SpeechCue::End,
        (5, 0) => SpeechCue::Abort,
        _ => return Err(-22),
    };
    if turn == 0 {
        return Err(-22);
    }
    Ok((cue, turn))
}

fn stream_for(owner: ProducerOwner, action: u64, stream: u64, pcm: &[u8]) -> i64 {
    if let Err(error) = validate_stream_request(action, stream, pcm.len()) {
        return i64::from(error);
    }
    if action == SPIRIT_SPEECH_EVENT {
        return speech_event(owner, stream, pcm);
    }
    if matches!(action, SPEECH_ANNOUNCE | SPEECH_SEAL) && !is_blueprint(owner, "ptts", "ptts.bp") {
        return -13;
    }
    if action == PRIVATE_VOICE_BEGIN {
        let ProducerOwner::Vm { id, generation } = owner else {
            return -13;
        };
        if crate::access_key_db::principal_for_vm(id).is_none()
            || crate::hv::with_blueprint_network_identity(id, generation, |archive, buildin| {
                !buildin && archive == "codex.bp"
            }) != Some(true)
        {
            return -13;
        }
    }
    crate::allocators::with_host_alloc_domain_strong(|| {
        let mut sink = SINK.lock();
        let now_ms = monotonic_millis();
        let _ = sink.expire(now_ms);
        let result = match action {
            0 => sink.begin(owner, now_ms).map(|id| id as i64),
            1 => sink.append(owner, stream, pcm, now_ms).map(|()| 0),
            2 => sink.finish(owner, stream).map(|()| 0),
            3 => sink.abort(owner, stream).map(|()| 0),
            // Finished streams stay active until their queued samples are
            // consumed. A private stream reports activity only to its owner.
            4 => Ok(i64::from(sink.stream_active(owner, stream))),
            5 => sink.begin_analog_monitor(owner, now_ms).map(|id| id as i64),
            PRIVATE_VOICE_BEGIN => sink.begin_private(owner, now_ms).map(|id| id as i64),
            SPEECH_ANNOUNCE | SPEECH_SEAL => {
                let (start, remaining) = pcm.split_at(SPEECH_FRAME_BYTES);
                let start_frame = u64::from_le_bytes(start.try_into().expect("validated speech frame"));
                if action == SPEECH_ANNOUNCE {
                    sink.announce_speech(owner, stream, start_frame, remaining).map(|()| 0)
                } else {
                    let duration = u64::from_le_bytes(remaining.try_into().expect("validated duration"));
                    sink.seal_speech(owner, stream, start_frame, duration).map(|()| 0)
                }
            }
            _ => unreachable!("validated audio stream action"),
        };
        result.unwrap_or_else(i64::from)
    })
}

pub(crate) fn speech_query_capacity(bytes: u64) -> Option<usize> {
    let bytes = usize::try_from(bytes).ok()?;
    (SPEECH_STATE_HEADER_BYTES..=SPEECH_QUERY_MAX_BYTES).contains(&bytes).then_some(bytes)
}

pub(crate) fn query_speech_guest(vm_id: u8, out: &mut [u8]) -> i64 {
    let Some(generation) = crate::hv::vm_run_generation(vm_id) else { return -14 };
    if !is_blueprint(ProducerOwner::Vm { id: vm_id, generation }, "emomodel", "emomodel.bp") {
        return -13;
    }
    crate::allocators::with_host_alloc_domain_strong(|| {
        let mut sink = SINK.lock();
        let _ = sink.expire(monotonic_millis());
        sink.speech_state(out).map_or_else(i64::from, |len| len as i64)
    })
}

pub(crate) fn stream_guest(vm_id: u8, action: u64, stream: u64, pcm: &[u8]) -> i64 {
    let Some(generation) = crate::hv::vm_run_generation(vm_id) else {
        return -14;
    };
    stream_for(
        ProducerOwner::Vm {
            id: vm_id,
            generation,
        },
        action,
        stream,
        pcm,
    )
}

pub(crate) fn release_vm(id: u8, generation: u64) {
    crate::allocators::with_host_alloc_domain_strong(|| {
        SINK.lock().release(ProducerOwner::Vm { id, generation });
    });
}

/// Begin (0), append (1), finish (2), abort (3), query playing (4), or begin
/// with a shorter analog prebuffer (5) for one stereo s16le/48 kHz stream.
/// Both begin actions return a positive token or -16 if both slots are occupied.
/// The HTTP prebuffer is the same for either begin action.
/// Append accepts complete frames, at most 64 KiB per call. The other actions
/// take an empty payload. Finished PCM remains available as a retained clip.
/// Query returns 1 while that source is queued or playing, otherwise 0. It
/// observes metadata only and never exposes another producer's sample memory.
/// PTTS can report a Spirit speech event (6) with one kind byte and a nonzero
/// little-endian u64 turn ID. Kinds 0–3 identify continuation, thought, answer,
/// and completion PCM on an owned stream. Kinds 4 and 5 end or abort a turn
/// without a stream.
/// PTTS can announce (7) a speech chunk as its start frame (LE u64) followed
/// by UTF-8 text, then seal it (8) with its start and duration (LE u64s).
/// With stream zero, EmoModel can query (9) into a writable payload buffer.
/// The returned length covers four LE u64 fields (stream ID, chunk start,
/// absolute playback frame, chunk duration or zero) followed by UTF-8 text.
/// Zero means no speech is currently playing. Frames refer to 48 kHz PCM.
/// Codex can begin a local-only voice stream (10) with no payload. Finishing
/// it drains queued audio without publishing a clip. Its owner can still abort
/// playback while finished audio is draining.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_http_audio_stream_v1(
    action: u32,
    stream: u64,
    pcm_ptr: *const u8,
    pcm_bytes: usize,
) -> i64 {
    let action = u64::from(action);
    if action == SPEECH_QUERY {
        if stream != 0 || speech_query_capacity(pcm_bytes as u64).is_none() {
            return -22;
        }
        let hull = crate::hv::current_hull_guest_context_vm_id();
        let Some(vm_id) = hull.or_else(crate::hv::current_guest_execution_context_vm_id) else {
            return -13;
        };
        if guest_heap_range(vm_id, pcm_ptr as usize, pcm_bytes).is_none() {
            return -14;
        }
        let out = unsafe { core::slice::from_raw_parts_mut(pcm_ptr.cast_mut(), pcm_bytes) };
        if hull.is_some() {
            let (status, result) = trueos_vm::vmcall::call_with_payload(
                trueos_vm::vmcall::OP_BP_HTTP_AUDIO_STREAM_V1,
                action,
                pcm_bytes as u64,
                &[],
                out,
            );
            return if status == trueos_vm::vmcall::STATUS_OK { result as i64 } else { -5 };
        }
        return query_speech_guest(vm_id, out);
    }
    if let Err(error) = validate_stream_request(action, stream, pcm_bytes) {
        return i64::from(error);
    }
    if let Some(vm_id) = crate::hv::current_hull_guest_context_vm_id() {
        let pcm = if pcm_bytes == 0 {
            &[]
        } else if let Some(pcm) = guest_pcm(vm_id, pcm_ptr as usize, pcm_bytes) {
            pcm
        } else {
            return -14;
        };
        let (status, value) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_HTTP_AUDIO_STREAM_V1,
            action,
            stream,
            pcm,
            &mut [],
        );
        return if status == trueos_vm::vmcall::STATUS_OK {
            value as i64
        } else {
            -5
        };
    }
    if let Some(vm_id) = crate::hv::current_guest_execution_context_vm_id() {
        let pcm = if pcm_bytes == 0 {
            &[]
        } else if let Some(pcm) = guest_pcm(vm_id, pcm_ptr as usize, pcm_bytes) {
            pcm
        } else {
            return -14;
        };
        return stream_guest(vm_id, action, stream, pcm);
    }
    let Some(pcm) = crate::native_abi::abi_read_bytes(pcm_ptr, pcm_bytes) else {
        return -14;
    };
    stream_for(ProducerOwner::Host, action, stream, pcm)
}
