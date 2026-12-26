//! Boot-time hardware replay of the public Intel LibriSpeech GNA 3.0 fixture.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::intel::gna;

static STOCK_REPLAY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/gna-stock-replay.bin"));
static BOOT_PROBE_COMPLETE: AtomicBool = AtomicBool::new(false);
const HEADER_BYTES: usize = 32;
const LAYER_BYTES: usize = 128;
const LAYERS: u16 = 5;
const SCORES: usize = 3312;
const SCORE_BYTES: usize = SCORES * size_of::<i32>();

struct Replay<'a> {
    arena: &'a [u8],
    layer_base: u32,
    output_offset: usize,
    output_scale: f32,
    expected: &'a [u8],
}

impl<'a> Replay<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self, &'static str> {
        let header = bytes.get(..HEADER_BYTES).ok_or("truncated replay header")?;
        let u32_at = |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
        if &header[..8] != b"TOSGNAH1" || u32_at(12) != u32::from(LAYERS) {
            return Err("unexpected GNA replay version or layer count");
        }
        let arena_bytes = u32_at(8) as usize;
        let layer_base = u32_at(16);
        let output_offset = u32_at(20) as usize;
        let output_scale = f32::from_bits(u32_at(24));
        let score_count = u32_at(28) as usize;
        if arena_bytes > gna::MAX_MODEL_BYTES
            || u64::from(layer_base) + u64::from(LAYERS) * LAYER_BYTES as u64 > arena_bytes as u64
            || (layer_base as usize) % LAYER_BYTES != 0
            || score_count != SCORES
            || output_offset % size_of::<i32>() != 0
            || output_offset.saturating_add(SCORE_BYTES) > arena_bytes
            || !output_scale.is_finite()
            || output_scale <= 0.0
        {
            return Err("invalid GNA replay layout");
        }
        let body = &bytes[HEADER_BYTES..];
        if body.len() != arena_bytes + SCORE_BYTES {
            return Err("incorrect GNA replay payload length");
        }
        let (arena, expected) = body.split_at(arena_bytes);
        Ok(Self {
            arena,
            layer_base,
            output_offset,
            output_scale,
            expected,
        })
    }

    async fn run(self, device: &mut gna::Device) -> Result<(), &'static str> {
        let mut arena = Vec::new();
        arena
            .try_reserve_exact(self.arena.len())
            .map_err(|_| "GNA replay staging allocation failed")?;
        arena.extend_from_slice(self.arena);
        let output = self.output_offset..self.output_offset + SCORE_BYTES;
        arena[output.clone()].fill(0);
        crate::log_os::service_important_line(format_args!(
            "gna-hw-replay: start model=lspeech-s5-gna3-int16 layers={LAYERS} frames=1 scores={SCORES} arena_bytes={} limit_bytes={}\n",
            arena.len(),
            gna::MAX_MODEL_BYTES,
        ));
        let start = crate::chronos::monotonic_nanos();
        // SAFETY: the kernel build admits only the pinned public stock fixture;
        // parse also checked the descriptor and output spans within this arena.
        unsafe {
            device
                .score(&mut arena, self.layer_base, LAYERS, output.clone())
                .await?
        };
        let elapsed_us = crate::chronos::monotonic_nanos().saturating_sub(start) / 1000;
        let mismatches = arena[output]
            .chunks_exact(4)
            .zip(self.expected.chunks_exact(4))
            .filter(|(raw, expected)| {
                let score = i32::from_le_bytes((*raw).try_into().unwrap());
                (score as f32 / self.output_scale).to_bits()
                    != u32::from_le_bytes((*expected).try_into().unwrap())
            })
            .count();
        crate::log_os::service_important_line(format_args!(
            "gna-hw-replay: outcome={} frames=1 scores={SCORES} mismatches={mismatches} replay_us={elapsed_us}\n",
            if mismatches == 0 {
                "bit-exact"
            } else {
                "mismatch"
            },
        ));
        Ok(())
    }
}

#[trueos_executor::task]
pub(crate) async fn gna_service_task(preferred_kind: u8) {
    probe_and_replay(preferred_kind).await;
    // The device claim has been released, including when a probe or replay fails.
    BOOT_PROBE_COMPLETE.store(true, Ordering::Release);
}

pub(super) fn boot_probe_complete() -> bool {
    !boot_probe_enabled() || BOOT_PROBE_COMPLETE.load(Ordering::Acquire)
}

pub(super) fn boot_probe_enabled() -> bool {
    !STOCK_REPLAY.is_empty()
}

async fn probe_and_replay(preferred_kind: u8) {
    if !boot_probe_enabled() {
        return;
    }
    let slot = crate::percpu::current_slot();
    let kind = crate::workers::core_kind_for_slot(slot as u32);
    crate::log_os::service_important_line(format_args!(
        "gna-service: cpu_slot={slot} core_kind={kind} preferred_core_kind={preferred_kind}\n",
    ));
    let mut device = match gna::Device::open() {
        Ok(device) => device,
        Err(reason) => {
            crate::log_os::service_important_line(format_args!(
                "gna-service: outcome=unavailable reason={reason}\n",
            ));
            return;
        }
    };
    if STOCK_REPLAY.is_empty() {
        crate::log_os::service_important_line(format_args!(
            "gna-hw-replay: outcome=skipped reason=stock-fixture-not-embedded\n",
        ));
        return;
    }
    let result = match Replay::parse(STOCK_REPLAY) {
        Ok(replay) => replay.run(&mut device).await,
        Err(reason) => Err(reason),
    };
    if let Err(reason) = result {
        crate::log_os::service_important_line(format_args!(
            "gna-hw-replay: outcome=failed reason={reason}\n",
        ));
    }
}
