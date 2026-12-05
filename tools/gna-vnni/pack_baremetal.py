#!/usr/bin/env python3
"""Pack the prepared GNAM model and input/oracle frame pairs for boot replay."""

import argparse
import hashlib
import struct
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
MODEL_DIR = ROOT / "tgt/gna-acoustic-model/librispeech-s5"
REPLAY_DIR = ROOT / "tgt/gna-vnni-fixtures"
MODEL_SHA256 = "6e7ac42409cffc72137ff83d83355257837e736dadd86d1a8c2d5cabc47c419f"
FEATURE_FRAME_BYTES = 143 * 4
SCORE_FRAME_BYTES = 3312 * 4
REPLAY_FRAMES = 32


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=REPLAY_DIR / "baremetal-replay.bin")
    args = parser.parse_args()
    try:
        model = (MODEL_DIR / "lspeech-s5-gna3-int16.gnam").read_bytes()
        if hashlib.sha256(model).hexdigest() != MODEL_SHA256:
            raise ValueError("unexpected GNAM model SHA-256")
        features = (MODEL_DIR / "first-input.f32").read_bytes()
        scores = (MODEL_DIR / "first-gna-exact-scores.f32").read_bytes()
        frames, remainder = divmod(len(features), FEATURE_FRAME_BYTES)
        if remainder or len(scores) != frames * SCORE_FRAME_BYTES or frames < REPLAY_FRAMES:
            raise ValueError("invalid reference feature and score dimensions")
        header = struct.pack("<8sII", b"TOSGNA01", len(model), REPLAY_FRAMES)
        payload = b"".join((
            header,
            model,
            features[:REPLAY_FRAMES * FEATURE_FRAME_BYTES],
            scores[:REPLAY_FRAMES * SCORE_FRAME_BYTES],
        ))
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_bytes(payload)
    except (OSError, ValueError) as error:
        parser.exit(1, f"pack_baremetal.py: {error}\n")
    print(f"{args.output} ({len(payload)} bytes, {REPLAY_FRAMES} frames)")


if __name__ == "__main__":
    main()
