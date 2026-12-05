#!/usr/bin/env python3
"""Exercise the GNA keyword descriptor and signed arithmetic on a host."""

import json
from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
MODEL = ROOT / "src/intel/gna/keyword_affine.rs"
HARNESS = r"""
#![allow(dead_code)]
extern crate alloc;

struct Device;
impl Device {
    async unsafe fn score(&mut self, _: &mut [u8], _: u32, _: u16, _: core::ops::Range<usize>) -> Result<(), &'static str> {
        unreachable!("host tests never invoke the PCI transport")
    }
}

#[path = @MODEL@]
mod keyword_affine;
"""


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="trueos-gna-keyword-") as temp:
        source = Path(temp) / "test.rs"
        binary = Path(temp) / "test"
        source.write_text(HARNESS.replace("@MODEL@", json.dumps(str(MODEL))))
        subprocess.run(
            ["rustc", "--edition=2024", "--test", str(source), "-o", str(binary)],
            check=True,
        )
        subprocess.run([str(binary)], check=True)
