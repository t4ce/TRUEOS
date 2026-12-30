#!/usr/bin/env python3
"""Run the production Conway reference tests; optionally time its CPU fallback.

No graphics hardware or Cargo dependencies are needed. Timing is a local host
measurement, not a native Intel GPU or baremetal performance result.
"""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile

from .scenarios import EDIT_LIFE_SCENARIOS, INVALID_SCENARIOS


ROOT = Path(__file__).resolve().parents[3]


def compile_fixture(directory: Path, body: str, name: str, test: bool = False) -> Path:
    source = directory / (name + ".rs")
    source.write_text("extern crate alloc;\n"
        + "mod r { pub mod services { pub mod shell3_font_service {\n#[path="
        + json.dumps(str(ROOT / "src/r/services/shell3_hex_font.rs")) + "] pub mod hex;\n}}}\n#[path="
        + json.dumps(str(ROOT / "src/ui4/edit_life_model.rs"))
        + "] mod model;\n" + body)
    binary = directory / name
    command = ["rustc", "--edition=2024", "--target=x86_64-unknown-linux-gnu", "-O",
        "-Adead_code", "-C", "linker=" + str(ROOT / "tools/rust-host-ld"), str(source), "-o", str(binary)]
    if test:
        command.append("--test")
    subprocess.run(command, cwd=ROOT, check=True)
    return binary


def adversarial_tests() -> str:
    valid = "\n".join(
        f"    check({scenario.width}, {scenario.height}, {scenario.cell_width}, {scenario.cell_height});"
        for scenario in EDIT_LIFE_SCENARIOS
    )
    invalid = "\n".join(
        f"    reject({scenario.width}, {scenario.height}, {scenario.cell_width}, {scenario.cell_height});"
        for scenario in INVALID_SCENARIOS
    )
    return r'''
#[cfg(test)]
mod adversarial_viewport_matrix {
    fn check(width: u32, height: u32, cell_width: u32, cell_height: u32) {
        let columns = width.div_ceil(cell_width);
        let rows = height.div_ceil(cell_height);
        let cells: Vec<[u32; 4]> = (0..columns * rows)
            .map(|index| [if index % 17 == 0 { 0x80_0000_41 } else { 0x80_0000_20 }, 0xffff_ffff, 0xff00_0000, 0])
            .collect();
        let mut life = crate::model::Life::new(width, height).unwrap();
        assert!(life.snapshot_hex(&cells, columns, cell_width, cell_height, true, true));
        assert_eq!(life.extent(), (width, height));
        for (x, y) in [(0, 0), (width / 2, height / 2), (width - 1, height - 1)] {
            assert_ne!(life.hex_pixel(x, y)[3], 0);
        }
    }
    fn reject(width: u32, height: u32, cell_width: u32, cell_height: u32) {
        if let Some(mut life) = crate::model::Life::new(width, height) {
            let columns = width.div_ceil(cell_width.max(1));
            let rows = height.div_ceil(cell_height.max(1));
            let cells = vec![[0; 4]; columns as usize * rows as usize];
            assert!(!life.snapshot_hex(&cells, columns, cell_width, cell_height, true, true));
        }
    }
    #[test]
    fn cpu_model_accepts_every_encoder_and_division_scenario_and_rejects_invalid_extents() {
@VALID@
@INVALID@
    }
}
'''.replace("@VALID@", valid).replace("@INVALID@", invalid)


def run(*, benchmark: bool = False, adversarial: bool = False, only_adversarial: bool = False) -> None:
    with tempfile.TemporaryDirectory(prefix="trueos-edit-life-model-") as temporary:
        directory = Path(temporary)
        tests = compile_fixture(directory, adversarial_tests() if adversarial else "", "tests", test=True)
        command = [str(tests)]
        if only_adversarial:
            command += ["--exact", "adversarial_viewport_matrix::cpu_model_accepts_every_encoder_and_division_scenario_and_rejects_invalid_extents"]
        subprocess.run(command, check=True)
        if benchmark:
            _run_benchmark(directory)


def _run_benchmark(directory: Path) -> None:
    benchmark = compile_fixture(directory, r'''
fn main() {
    let (width, height) = (1280u32, 720u32);
    let (cell_width, cell_height) = (12u32, 22u32);
    let columns = width.div_ceil(cell_width);
    let mut life = model::Life::new(width, height).unwrap();
    let cells: Vec<[u32; 4]> = (0..columns * height.div_ceil(cell_height)).map(|i| {
        let (glyph, fg) = r::services::shell3_font_service::hex::resolve(
            if i % 17 < 3 { 'A' } else { ' ' }, [200, 220, 240, 255]);
        [glyph, u32::from_le_bytes(fg), 0xff000000, 0]
    }).collect();
    let start = std::time::Instant::now();
    assert!(life.snapshot_hex(&cells, columns, cell_width, cell_height, false, true));
    println!("host_cpu_hex_snapshot_us={} input_bytes={}", start.elapsed().as_micros(), cells.len() * 16);
    let start = std::time::Instant::now();
    for _ in 0..10 { life.step(); }
    println!("host_cpu_step_us={}", start.elapsed().as_micros() / 10);
    let start = std::time::Instant::now();
    let mut checksum = 0u64;
    for y in 0..height {
        for x in 0..width {
            checksum += life.hex_pixel(x, y)[0] as u64;
        }
    }
    println!("host_cpu_display_us={} checksum={checksum}", start.elapsed().as_micros());
}
''', "benchmark")
    subprocess.run([str(benchmark)], check=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--benchmark", action="store_true")
    args = parser.parse_args()
    run(benchmark=args.benchmark)


if __name__ == "__main__":
    main()
