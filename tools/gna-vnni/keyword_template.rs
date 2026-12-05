//! Enroll and replay a private 48 kHz stereo WAV with the kernel's keyword spotter.

use std::{
    env,
    error::Error,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

extern crate alloc;

#[path = "../../src/intel/gna_vnni/keyword.rs"]
mod keyword;
#[allow(dead_code)]
#[path = "../../src/turbo/vnni.rs"]
mod vnni;

const DEFAULT_THRESHOLD: u32 = 2_500;
const RATE: u32 = 48_000;
const USAGE: &str = "usage:\n  keyword-template enroll POSITIVE.wav TEMPLATE.bin [DISTANCE_THRESHOLD]\n  keyword-template replay TEMPLATE.bin INPUT.wav [INPUT.wav ...]";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd, input, output, rest @ ..] if cmd == "enroll" && rest.len() <= 1 => {
            let threshold = rest
                .first()
                .map(|value| {
                    value
                        .to_str()
                        .ok_or("invalid threshold")?
                        .parse()
                        .map_err(|_| "invalid threshold")
                })
                .transpose()?
                .unwrap_or(DEFAULT_THRESHOLD);
            let template = keyword::enroll(&read_wav(Path::new(input))?, threshold)?;
            // Refuse to overwrite an existing file or follow an output symlink.
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(output)?;
            file.write_all(&template)?;
            file.sync_all()?;
            println!(
                "enrolled {} feature frames with distance threshold {}",
                u32::from_le_bytes(template[8..12].try_into().unwrap()),
                threshold,
            );
        }
        [cmd, template, inputs @ ..] if cmd == "replay" && !inputs.is_empty() => {
            if !std::is_x86_feature_detected!("avx2") || !std::is_x86_feature_detected!("avxvnni") {
                return Err("replay requires enabled AVX2 and AVX-VNNI".into());
            }
            let mut detector = keyword::Detector::load(&fs::read(template)?)?;
            for input in inputs {
                replay(&mut detector, Path::new(input))?;
            }
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn replay(detector: &mut keyword::Detector, path: &Path) -> Result<(), Box<dyn Error>> {
    let pcm = read_wav(path)?;
    detector.reset();
    let mut hits = 0;
    for (sample, frame) in pcm
        .into_iter()
        .chain([[0; 2]; RATE as usize / 5])
        .enumerate()
    {
        // SAFETY: the host runtime feature checks admitted AVX2 and AVX-VNNI.
        if let Some(hit) = unsafe { detector.push_pcm48(frame, sample as u64) } {
            hits += 1;
            println!(
                "{}: TrueOS source_samples={}..{} start_ms={} end_ms={} distance={}",
                path.display(),
                hit.start_sample,
                hit.end_sample,
                hit.start_sample * 1000 / u64::from(RATE),
                hit.end_sample * 1000 / u64::from(RATE),
                hit.distance,
            );
        }
    }
    println!(
        "{}: hits={} threshold={} best_distance={}",
        path.display(),
        hits,
        detector.threshold(),
        detector
            .best_distance()
            .map_or_else(|| "none".into(), |score| score.to_string()),
    );
    Ok(())
}

fn read_wav(path: &Path) -> Result<Vec<[i16; 2]>, Box<dyn Error>> {
    let file = fs::read(path)?;
    if file.get(..4) != Some(b"RIFF") || file.get(8..12) != Some(b"WAVE") {
        return Err("expected RIFF PCM WAV".into());
    }
    let size = u32::from_le_bytes(file[4..8].try_into().unwrap()) as usize;
    let mut remaining = file
        .get(12..size.checked_add(8).ok_or("invalid RIFF size")?)
        .ok_or("truncated RIFF WAV")?;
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
            b"fmt " => format = Some(&chunk[..size]),
            b"data" => data = Some(&chunk[..size]),
            _ => {}
        }
        remaining = tail;
    }
    let format = format
        .and_then(|bytes| bytes.get(..16))
        .ok_or("missing PCM format")?;
    let tag = u16::from_le_bytes(format[..2].try_into().unwrap());
    let channels = u16::from_le_bytes(format[2..4].try_into().unwrap());
    let sample_rate = u32::from_le_bytes(format[4..8].try_into().unwrap());
    let frame_bytes = u16::from_le_bytes(format[12..14].try_into().unwrap());
    let bits = u16::from_le_bytes(format[14..16].try_into().unwrap());
    if (tag, channels, sample_rate, frame_bytes, bits) != (1, 2, RATE, 4, 16) {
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
