//! Optional host replay of the same streaming detector as TRUEOS.

use std::{
    env,
    error::Error,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

extern crate alloc;

#[path = "../../src/intel/voice_keyword.rs"]
mod keyword;
#[allow(dead_code)]
#[path = "../../src/turbo/vnni.rs"]
mod vnni;

const RATE: u32 = 48_000;
const USAGE: &str = "usage:
  voice-keyword enroll DISTANCE_THRESHOLD BANK.bin EXAMPLE.wav [EXAMPLE.wav ...]
  voice-keyword score BANK.bin INPUT.wav [INPUT.wav ...]
  voice-keyword replay BANK.bin INPUT.wav [INPUT.wav ...]";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd, threshold, output, inputs @ ..] if cmd == "enroll" && !inputs.is_empty() => {
            if inputs.len() > keyword::MAX_TEMPLATES {
                return Err("keyword enrollment requires one to eight distinct examples".into());
            }
            let threshold = threshold.to_str().ok_or("invalid threshold")?.parse()?;
            let mut templates = Vec::new();
            for input in inputs {
                let input = Path::new(input);
                let pcm = read_wav(input)?;
                let template = keyword::enroll(&pcm, threshold)
                    .map_err(|error| format!("{}: {error}", input.display()))?;
                templates.push(template);
            }
            let bank = keyword::pack_bank(&templates)?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(output)?;
            file.write_all(&bank)?;
            file.sync_all()?;
            println!(
                "enrolled {} distinct examples, threshold={threshold}",
                templates.len()
            );
        }
        [cmd, bank, inputs @ ..] if (cmd == "score" || cmd == "replay") && !inputs.is_empty() => {
            let report = cmd == "replay";
            let bytes = read_bounded(Path::new(bank), keyword::MAX_ENROLLMENT_BYTES)?;
            let mut detector = keyword::Detector::load(&bytes)?;
            let vnni =
                std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("avxvnni");
            println!(
                "templates={} backend={}",
                detector.template_count(),
                if vnni { "avx-vnni" } else { "scalar" },
            );
            for input in inputs {
                replay(&mut detector, Path::new(input), report, vnni)?;
            }
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn replay(
    detector: &mut keyword::Detector,
    path: &Path,
    report: bool,
    vnni: bool,
) -> Result<(), Box<dyn Error>> {
    let pcm = read_wav(path)?;
    detector.reset();
    let mut hits = 0;
    for (sample, frame) in pcm
        .into_iter()
        .chain([[0; 2]; RATE as usize / 5])
        .enumerate()
    {
        let sample = sample as u64;
        let hit = match (vnni, report) {
            // SAFETY: the host runtime feature checks admitted AVX2 and AVX-VNNI.
            (true, true) => unsafe { detector.push_pcm48(frame, sample) },
            (true, false) => {
                // SAFETY: the same runtime checks admit calibration scoring.
                unsafe { detector.score_pcm48(frame, sample) };
                None
            }
            (false, _) => detector.replay_scalar(frame, sample, report),
        };
        if let Some(hit) = hit {
            hits += 1;
            println!(
                "{}: source_samples={}..{} start_ms={} end_ms={} distance={} threshold={} template={}",
                path.display(),
                hit.start_sample,
                hit.end_sample,
                hit.start_sample * 1000 / u64::from(RATE),
                hit.end_sample * 1000 / u64::from(RATE),
                hit.distance,
                hit.threshold,
                hit.template_index + 1,
            );
        }
    }
    let scores = detector
        .best_distances()
        .map(|score| score.map_or_else(|| "none".into(), |score| score.to_string()))
        .collect::<Vec<_>>()
        .join(",");
    if report {
        println!("{}: hits={hits} best_distances={scores}", path.display());
    } else {
        println!("{}: best_distances={scores}", path.display());
    }
    Ok(())
}

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(format!("{} exceeds {limit} bytes", path.display()).into());
    }
    Ok(bytes)
}

fn read_wav(path: &Path) -> Result<Vec<[i16; 2]>, Box<dyn Error>> {
    let file = read_bounded(path, RATE as usize * 4 * 120 + 65_536)?;
    if file.get(..4) != Some(b"RIFF") || file.get(8..12) != Some(b"WAVE") {
        return Err("expected RIFF PCM WAV".into());
    }
    let size = u32::from_le_bytes(file[4..8].try_into().unwrap()) as usize;
    let mut remaining = file
        .get(12..size.checked_add(8).ok_or("invalid RIFF size")?)
        .filter(|_| size + 8 == file.len())
        .ok_or("RIFF size does not match the file")?;
    let mut format = None;
    let mut data = None;
    while let Some(header) = remaining.get(..8) {
        let size = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let padded = size
            .checked_add(size % 2)
            .ok_or("invalid RIFF chunk size")?;
        let (chunk, tail) = remaining[8..]
            .split_at_checked(padded)
            .ok_or("truncated RIFF chunk")?;
        match &header[..4] {
            b"fmt " if format.is_none() => format = Some(&chunk[..size]),
            b"data" if data.is_none() => data = Some(&chunk[..size]),
            b"fmt " | b"data" => return Err("duplicate WAV format or data chunk".into()),
            _ => {}
        }
        remaining = tail;
    }
    if !remaining.is_empty() {
        return Err("incomplete WAV chunk header".into());
    }
    let format = format
        .and_then(|bytes| bytes.get(..16))
        .ok_or("missing PCM format")?;
    let tag = u16::from_le_bytes(format[..2].try_into().unwrap());
    let channels = u16::from_le_bytes(format[2..4].try_into().unwrap());
    let sample_rate = u32::from_le_bytes(format[4..8].try_into().unwrap());
    let byte_rate = u32::from_le_bytes(format[8..12].try_into().unwrap());
    let frame_bytes = u16::from_le_bytes(format[12..14].try_into().unwrap());
    let bits = u16::from_le_bytes(format[14..16].try_into().unwrap());
    if (tag, channels, sample_rate, byte_rate, frame_bytes, bits) != (1, 2, RATE, RATE * 4, 4, 16) {
        return Err("expected 48 kHz stereo signed 16-bit PCM WAV from aud".into());
    }
    let data = data
        .filter(|data| !data.is_empty() && data.len().is_multiple_of(4))
        .ok_or("missing or truncated PCM frames")?;
    Ok(data
        .chunks_exact(4)
        .map(|frame| {
            [
                i16::from_le_bytes(frame[..2].try_into().unwrap()),
                i16::from_le_bytes(frame[2..].try_into().unwrap()),
            ]
        })
        .collect())
}
