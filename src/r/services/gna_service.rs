//! Runs the GNA probe and CPU keyword detection on a background executor.

use alloc::collections::VecDeque;
use core::arch::x86_64::{__cpuid, __cpuid_count};
use trueos_time::Timer;

use super::audio_http::rtp_mic;
use crate::intel::gna_vnni::enrollment::{self, Persisted};
use crate::intel::gna_vnni::keyword::Detector;
use crate::intel::gna_vnni::{FEATURES, Model, PADDED_FEATURES, SCORES};

const REPLAY_MODULE: &[u8] = b"trueos.gna-vnni-replay.v1";
const KEYWORD_MODULE: &[u8] = b"trueos.keyword.trueos.v1";
const ENROLLMENT_MODULE: &[u8] = b"trueos.keyword.enroll.v1";

#[trueos_executor::task]
pub(crate) async fn gna_service_task(preferred_kind: u8) {
    let slot = crate::percpu::current_slot();
    let kind = crate::workers::core_kind_for_slot(slot as u32);
    crate::log_os::service_important_line(format_args!(
        "gna-service: cpu_slot={} core_kind={} preferred_core_kind={} background_ap_fallback={}\n",
        slot,
        kind,
        preferred_kind,
        u8::from(kind != preferred_kind),
    ));
    crate::intel::gna::probe_enumerated();
    let seed = crate::limine::module_bytes_by_string(ENROLLMENT_MODULE);
    let local_template;
    let (template, source) = if let Some(template) = seed {
        (template, "boot-enrollment")
    } else if let Some(template) = crate::limine::module_bytes_by_string(KEYWORD_MODULE) {
        (template, "boot-template")
    } else if let Some(replay) = crate::limine::module_bytes_by_string(REPLAY_MODULE) {
        if let Err(reason) = cpu_replay(replay, slot, kind).await {
            crate::log_os::service_important_line(format_args!(
                "gna-cpu-replay: outcome=failed reason={reason}\n",
            ));
        }
        return;
    } else {
        match enrollment::load().await {
            Ok(Some(template)) => {
                local_template = template;
                (local_template.as_slice(), "local-enrollment")
            }
            Ok(None) => {
                crate::log_os::service_important_line(format_args!(
                    "wake-keyword: state=disabled keyword=TrueOS reason=no-enrollment\n",
                ));
                return;
            }
            Err(reason) => {
                crate::log_os::service_important_line(format_args!(
                    "wake-keyword: state=failed keyword=TrueOS reason={reason}\n",
                ));
                return;
            }
        }
    };
    if let Err(reason) = listen_for_keyword(template, source, seed.is_some(), slot, kind).await {
        crate::log_os::service_important_line(format_args!(
            "wake-keyword: state=failed keyword=TrueOS reason={reason}\n",
        ));
    }
}

async fn listen_for_keyword(
    template: &[u8],
    enrollment_source: &str,
    persist: bool,
    slot: usize,
    kind: u8,
) -> Result<(), &'static str> {
    const MAX_BRIDGED_GAP: u64 = (rtp_mic::CAPTURE_SAMPLE_RATE / 50) as u64;
    if !cpu_vnni_ready() {
        return Err("AVX-VNNI or YMM state unavailable on selected AP");
    }
    let mut detector = Detector::load(template)?;
    if persist {
        let outcome = match enrollment::persist(template).await {
            Ok(Persisted::Stored) => "stored",
            Ok(Persisted::AlreadyStored) => "already-stored",
            Ok(Persisted::DifferentEnrollment) => "existing-enrollment-preserved",
            Err(reason) => reason,
        };
        crate::log_os::service_important_line(format_args!(
            "wake-keyword: enrollment={outcome} keyword=TrueOS\n",
        ));
    }
    let threshold = detector.threshold();
    let tap = rtp_mic::start_tap()?;
    let mut pcm = [[0i16; 2]; rtp_mic::CAPTURE_SAMPLE_RATE / 100];
    let mut generation = None;
    let mut next_sample = 0u64;
    let mut gaps = VecDeque::with_capacity(128);
    let mut work_blocks = 0;
    crate::log_os::service_important_line(format_args!(
        "wake-keyword: state=armed keyword=TrueOS source=rtp-mic backend=avx-vnni model=personal-template-v1 slot={slot} core_kind={kind} sample_rate={} threshold={threshold} enrollment_source={enrollment_source}\n",
        rtp_mic::CAPTURE_SAMPLE_RATE,
    ));

    loop {
        let Some(block) = tap.drain(&mut pcm) else {
            work_blocks = 0;
            Timer::after_millis(5).await;
            continue;
        };
        let (first, gap) = if generation != Some(block.stream_generation) {
            generation = Some(block.stream_generation);
            crate::log_os::service_important_line(format_args!(
                "wake-keyword: state=listening keyword=TrueOS generation={} ssrc={:08x} first_rtp_timestamp={}\n",
                block.stream_generation, block.ssrc, block.first_timestamp,
            ));
            detector.reset();
            gaps.clear();
            (u64::from(block.first_timestamp), 0)
        } else {
            let delta = block.first_timestamp.wrapping_sub(next_sample as u32) as i32;
            let first = next_sample
                .checked_add_signed(i64::from(delta))
                .unwrap_or(u64::from(block.first_timestamp));
            let gap = if delta > 0 && u64::from(delta as u32) <= MAX_BRIDGED_GAP {
                if gaps.len() == 128 {
                    gaps.pop_front();
                }
                gaps.push_back((next_sample, first));
                delta as usize
            } else if block.discontinuity || delta != 0 {
                detector.reset();
                gaps.clear();
                0
            } else {
                0
            };
            (first, gap)
        };
        next_sample = first + block.frames as u64;

        let frames =
            core::iter::repeat_n([0i16; 2], gap).chain(pcm[..block.frames].iter().copied());
        for (offset, frame) in frames.enumerate() {
            // SAFETY: admission checked this executor's VNNI and YMM state.
            let sample = first - gap as u64 + offset as u64;
            let detection = unsafe { detector.push_pcm48(frame, sample) };
            if let Some(detection) = detection {
                let emitted_ns = crate::chronos::monotonic_nanos();
                let bridged_gap = gaps.iter().any(|&(start, end)| {
                    start < detection.end_sample && end > detection.start_sample
                });
                crate::log_os::service_important_line(format_args!(
                    "wake-keyword: event=detected keyword=TrueOS generation={} ssrc={:08x} start_sample={} end_sample={} score_distance={} threshold={threshold} bridged_gap={bridged_gap} emitted_monotonic_ns={emitted_ns}\n",
                    block.stream_generation,
                    block.ssrc,
                    detection.start_sample,
                    detection.end_sample,
                    detection.distance,
                ));
                crate::ui4::request_voice_notice();
            }
        }
        work_blocks += 1;
        if work_blocks == 4 {
            work_blocks = 0;
            Timer::after_millis(1).await;
        }
    }
}

async fn cpu_replay(bytes: &[u8], slot: usize, kind: u8) -> Result<(), &'static str> {
    if !cpu_vnni_ready() {
        return Err("AVX-VNNI or YMM state unavailable on selected AP");
    }
    let header = bytes.get(..16).ok_or("truncated replay header")?;
    if &header[..8] != b"TOSGNA01" {
        return Err("invalid replay format");
    }
    let model_bytes = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let frames = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
    if !(1..=64).contains(&frames) {
        return Err("replay frame count outside the boot diagnostic budget");
    }
    let body = &bytes[16..];
    let feature_bytes = frames * FEATURES * 4;
    let score_bytes = frames * SCORES * 4;
    if model_bytes.checked_add(feature_bytes + score_bytes) != Some(body.len()) {
        return Err("invalid replay payload sizes");
    }
    let (model, rows) = body.split_at(model_bytes);
    let model = Model::load(model)?;
    let (features, expected) = rows.split_at(feature_bytes);
    crate::log_os::service_important_line(format_args!(
        "gna-cpu-replay: start slot={slot} core_kind={kind} backend=avx-vnni model=lspeech-s5-gna3-int16 source=public-fixture first_frame=0 frames={frames} features={FEATURES} scores_per_frame={SCORES}\n",
    ));

    let mut total_ns = 0u64;
    let mut worst_ns = 0u64;
    let mut mismatches = 0;
    for (index, (input, reference)) in features
        .chunks_exact(FEATURES * 4)
        .zip(expected.chunks_exact(SCORES * 4))
        .enumerate()
    {
        let (elapsed, frame_mismatches) = replay_frame(&model, input, reference)?;
        if frame_mismatches != 0 && mismatches == 0 {
            crate::log_os::service_important_line(format_args!(
                "gna-cpu-replay: first mismatch frame={index} mismatches={frame_mismatches}\n",
            ));
        }
        total_ns = total_ns.saturating_add(elapsed);
        worst_ns = worst_ns.max(elapsed);
        mismatches += frame_mismatches;
        if (index + 1).is_multiple_of(4) && index + 1 < frames {
            Timer::after_millis(1).await;
        }
    }
    crate::log_os::service_important_line(format_args!(
        "gna-cpu-replay: outcome={} frames={frames} scores={} mismatches={mismatches} mean_score_us={} max_score_us={}\n",
        if mismatches == 0 {
            "bit-exact"
        } else {
            "mismatch"
        },
        frames * SCORES,
        total_ns / (frames as u64 * 1000),
        worst_ns / 1000,
    ));
    Ok(())
}

fn replay_frame(
    model: &Model,
    input: &[u8],
    reference: &[u8],
) -> Result<(u64, usize), &'static str> {
    let mut values = [0f32; FEATURES];
    for (value, bytes) in values.iter_mut().zip(input.chunks_exact(4)) {
        *value = f32::from_le_bytes(bytes.try_into().unwrap());
        if !value.is_finite() {
            return Err("non-finite replay input feature");
        }
    }
    let mut features = [0i16; PADDED_FEATURES];
    let mut scores = [0i32; SCORES];
    model.quantize(&values, &mut features);
    let start = crate::chronos::monotonic_nanos();
    // SAFETY: admission tested the actual executor AP's CPU features and
    // XCR0. Each synchronous batch of SIMD rows has its own interrupt guard.
    unsafe { model.score(&features, &mut scores) };
    let elapsed = crate::chronos::monotonic_nanos().saturating_sub(start);
    let mismatches = scores
        .iter()
        .zip(reference.chunks_exact(4))
        .filter(|(score, bytes)| {
            model.dequantize(**score).to_bits() != u32::from_le_bytes((*bytes).try_into().unwrap())
        })
        .count();
    Ok((elapsed, mismatches))
}

fn cpu_vnni_ready() -> bool {
    const XSAVE_OSXSAVE_AVX: u32 = (1 << 26) | (1 << 27) | (1 << 28);
    const AVX2: u32 = 1 << 5;
    const AVX_VNNI: u32 = 1 << 4;
    if __cpuid(0).eax < 7 || __cpuid(1).ecx & XSAVE_OSXSAVE_AVX != XSAVE_OSXSAVE_AVX {
        return false;
    }
    let leaf = __cpuid_count(7, 0);
    leaf.eax >= 1
        && leaf.ebx & AVX2 != 0
        && __cpuid_count(7, 1).eax & AVX_VNNI != 0
        && crate::cpu::vmx_xsave_mask() & 0b110 == 0b110
}
