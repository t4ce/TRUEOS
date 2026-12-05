#!/usr/bin/env python3
"""Exercise the wake-word service's RTP block assembly and utterance gating."""

from pathlib import Path
import subprocess
import tempfile


SERVICES = Path(__file__).resolve().parents[2] / "src/r/services"
HARNESS = r"""
use std::{cell::RefCell, collections::VecDeque, ops::Range};

const CAPTURE_SAMPLE_RATE: usize = 48_000;

#[derive(Default)]
struct Tap(RefCell<VecDeque<(TapBlock, i16)>>);

impl Tap {
    fn add(&self, first: usize, blocks: usize, amplitude: i16, generation: u64) {
        let mut timestamp = first * BLOCK_FRAMES;
        let mut remaining = blocks * BLOCK_FRAMES;
        while remaining != 0 {
            // Partial RTP spans deliberately cross the 10 ms block boundaries.
            let frames = remaining.min(191);
            self.0.borrow_mut().push_back((TapBlock {
                frames,
                first_timestamp: timestamp as u32,
                ssrc: generation as u32,
                stream_generation: generation,
                discontinuity: false,
            }, amplitude));
            timestamp += frames;
            remaining -= frames;
        }
    }

    fn drain(&self, out: &mut [Frame]) -> Option<TapBlock> {
        let (block, amplitude) = self.0.borrow_mut().pop_front()?;
        out[..block.frames].fill([amplitude; 2]);
        Some(block)
    }
}

fn drain(tap: &Tap, audio: &mut AudioBlocks, enrollment: &mut Enrollment) -> Vec<Utterance> {
    let mut utterances = Vec::new();
    while let Some(block) = audio.next(tap) {
        if let Some(utterance) = block.segment(enrollment).unwrap() {
            utterances.push(utterance);
        }
    }
    utterances
}

fn collect(tap: &Tap) -> (Enrollment, Vec<Utterance>) {
    let mut audio = AudioBlocks::new();
    let mut enrollment = Enrollment::new().unwrap();
    let utterances = drain(tap, &mut audio, &mut enrollment);
    (enrollment, utterances)
}

#[test]
fn calibrated_ambient_sound_does_not_form_an_utterance() {
    let tap = Tap::default();
    // Power 1,600 exceeds the detector's old absolute floor of 900.
    tap.add(0, 100, 40, 1);
    let (enrollment, found) = collect(&tap);
    assert!(enrollment.ready());
    assert_eq!(enrollment.release_floor(), 6400);
    assert!(found.is_empty());
}

#[test]
fn one_utterance_closes_after_quiet_with_the_original_sample_position() {
    let tap = Tap::default();
    let mut audio = AudioBlocks::new();
    let mut enrollment = Enrollment::new().unwrap();
    tap.add(0, 50, 40, 1);
    tap.add(50, 29, 300, 1);
    tap.add(79, QUIET_BLOCKS - 1, 40, 1);
    assert!(drain(&tap, &mut audio, &mut enrollment).is_empty());

    tap.add(79 + QUIET_BLOCKS - 1, 40, 40, 1);
    let found = drain(&tap, &mut audio, &mut enrollment);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].start_sample, (50 * BLOCK_FRAMES - PRE_ROLL_FRAMES) as u64);
    assert_eq!(found[0].frames.len(), PRE_ROLL_FRAMES + (29 + TRAILING_QUIET_BLOCKS) * BLOCK_FRAMES);
    assert_eq!(found[0].ssrc, 1);
}

#[test]
fn new_rtp_source_cannot_complete_the_previous_sources_utterance() {
    let tap = Tap::default();
    tap.add(0, 50, 40, 1);
    tap.add(50, 29, 300, 1);
    tap.add(0, 50, 40, 2);
    tap.add(50, 29, 300, 2);
    tap.add(79, 70, 40, 2);
    let (_, found) = collect(&tap);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].start_sample, (129 * BLOCK_FRAMES - PRE_ROLL_FRAMES) as u64);
    assert_eq!(found[0].ssrc, 2);
}

#[test]
fn a_short_loud_noise_is_rejected() {
    let tap = Tap::default();
    tap.add(0, 50, 40, 1);
    tap.add(50, 8, 300, 1);
    tap.add(58, 70, 40, 1);
    let (_, found) = collect(&tap);
    assert!(found.is_empty());
}
"""


def between(source, first, last):
    start = source.index(first)
    return source[start : source.index(last, start)]


def main():
    service = (SERVICES / "voice_keyword_service.rs").read_text()
    receiver = (SERVICES / "audio_http/rtp_mic.rs").read_text()
    source = "\n".join((
        HARNESS,
        between(receiver, "#[derive(Clone, Copy)]\npub(crate) struct TapBlock", "pub(crate) fn start_tap"),
        between(service, "type Frame =", "const SAMPLES:"),
        between(service, "#[derive(Default)]\nstruct StreamPosition", "async fn enroll("),
        service[service.index("struct Enrollment {") :],
    ))
    with tempfile.TemporaryDirectory(prefix="trueos-wake-segment-") as temp:
        harness = Path(temp) / "test.rs"
        binary = Path(temp) / "test"
        harness.write_text(source)
        subprocess.run(
            ["rustc", "--edition=2024", "--test", str(harness), "-o", str(binary)],
            check=True,
        )
        subprocess.run([str(binary)], check=True)


if __name__ == "__main__":
    main()
