//! Host-side AVX-VNNI replay of the prepared GNA 3.0 acoustic model.

use std::{
    arch::x86_64::__cpuid,
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

extern crate alloc;

#[path = "../../src/intel/gna_vnni/mod.rs"]
mod gna_vnni;
#[allow(dead_code)]
#[path = "../../src/turbo/vnni.rs"]
mod vnni;

use gna_vnni::{FEATURES, Model, SCORES};

const DEFAULT_FIXTURES: &str = "tgt/gna-acoustic-model/librispeech-s5";

fn main() -> Result<(), Box<dyn Error>> {
    if !std::is_x86_feature_detected!("avx2") || !std::is_x86_feature_detected!("avxvnni") {
        return Err("this demo requires enabled AVX2 and AVX-VNNI".into());
    }
    let [model_path, input_path, expected_path] = paths()?;
    let model = Model::load(&fs::read(model_path)?)?;
    let input = read_f32(&input_path)?;
    let expected = read_f32(&expected_path)?;
    let frames = input.len() / FEATURES;
    if input.len() % FEATURES != 0 || frames.checked_mul(SCORES) != Some(expected.len()) {
        return Err("input and expected score frame counts differ".into());
    }

    let mut features = [0i16; gna_vnni::PADDED_FEATURES];
    let mut scores = [0i32; SCORES];
    let mut raw_checks = 0;
    let mut mismatches = 0;
    let mut raw_mismatches = 0;
    let profile = core_profile();
    let started = Instant::now();
    for (frame_number, (frame, reference)) in input
        .chunks_exact(FEATURES)
        .zip(expected.chunks_exact(SCORES))
        .enumerate()
    {
        model.quantize(frame.try_into().unwrap(), &mut features);
        // SAFETY: host CPUID and XMM/YMM checks above admit VNNI.
        unsafe { model.score(&features, &mut scores) };
        for (state, (&raw, &expected_score)) in scores.iter().zip(reference).enumerate() {
            let score = model.dequantize(raw);
            if score.to_bits() != expected_score.to_bits() {
                if mismatches == 0 {
                    eprintln!(
                        "first mismatch on frame {frame_number}, state {state}: {score} vs {expected_score}"
                    );
                }
                mismatches += 1;
            }
        }
        if features == model.captured_input.as_slice() {
            raw_checks += SCORES;
            raw_mismatches += scores
                .iter()
                .zip(&model.captured_scores)
                .filter(|(a, b)| a != b)
                .count();
        }
    }
    let elapsed = started.elapsed();
    println!(
        "{profile} | AVX-VNNI VPDPWSSD | {} affine layers",
        model.layer_count()
    );
    println!(
        "{frames} frames in {:.3} s ({:.0} frames/s), {} of {} scores bit-exact",
        elapsed.as_secs_f64(),
        frames as f64 / elapsed.as_secs_f64(),
        expected.len() - mismatches,
        expected.len()
    );
    if raw_checks > 0 {
        println!(
            "{} of {raw_checks} raw i32 scores match the GNAM arena capture",
            raw_checks - raw_mismatches
        );
    }
    if mismatches != 0 || raw_mismatches != 0 {
        return Err("VNNI output differs from the Intel GNA reference".into());
    }
    Ok(())
}

fn core_profile() -> &'static str {
    if __cpuid(0).eax >= 0x1a {
        match __cpuid(0x1a).eax >> 24 {
            0x20 => return "Intel E-core at entry",
            0x40 => return "Intel P-core at entry",
            _ => {}
        }
    }
    "hybrid core type unavailable"
}

fn paths() -> Result<[PathBuf; 3], Box<dyn Error>> {
    let paths = env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok([
            "lspeech-s5-gna3-int16.gnam",
            "first-input.f32",
            "first-gna-exact-scores.f32",
        ]
        .map(|name| Path::new(DEFAULT_FIXTURES).join(name)));
    }
    paths
        .try_into()
        .map_err(|_| "usage: gna-vnni [MODEL.gnam INPUT.f32 EXPECTED.f32]".into())
}

fn read_f32(path: &Path) -> Result<Vec<f32>, Box<dyn Error>> {
    let bytes = fs::read(path)?;
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return Err(format!("invalid little-endian f32 file {}", path.display()).into());
    }
    let data: Vec<_> = bytes
        .chunks_exact(4)
        .map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap()))
        .collect();
    if data.iter().any(|value| !value.is_finite()) {
        return Err(format!("non-finite sample in {}", path.display()).into());
    }
    Ok(data)
}
