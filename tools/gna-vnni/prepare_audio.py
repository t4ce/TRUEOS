#!/usr/bin/env python3
"""Prepare mono 16 kHz WAV features for the LibriSpeech GNA acoustic model.

Uses Kaldi's standard LibriSpeech MFCC profile with dithering disabled for
reproducibility. The Intel distribution's referenced mfcc.conf was unavailable.
Requires FFmpeg for local PCM conversion and writes frame-major little-endian f32.
"""

import argparse
import cmath
import math
import re
import struct
import subprocess
import sys
from array import array
from pathlib import Path


SAMPLE_RATE = 16_000
FRAME_LENGTH = 400
FRAME_SHIFT = 160
FFT_SIZE = 512
MEL_BINS = 23
CEPSTRA = 13
FEATURES = 143
DEFAULT_TRANSFORM = (
    Path(__file__).resolve().parents[2]
    / "tgt/gna-acoustic-model/librispeech-s5/lspeech_s5_ext.feature_transform"
)


def read_pcm(path):
    raw = subprocess.check_output([
        "ffmpeg", "-nostdin", "-v", "error", "-i", str(path), "-map", "0:a:0",
        "-ac", "1", "-ar", str(SAMPLE_RATE), "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1",
    ])
    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder == "big":
        samples.byteswap()
    if len(samples) < FRAME_LENGTH:
        raise ValueError("audio is shorter than one 25 ms MFCC frame")
    return samples


def fft_power(frame, window, permutation, roots):
    mean = sum(frame) / FRAME_LENGTH
    dc_free = [sample - mean for sample in frame]
    previous = [dc_free[0], *dc_free[:-1]]
    signal = [
        (sample - 0.97 * prior) * taper
        for sample, prior, taper in zip(dc_free, previous, window, strict=True)
    ]
    signal.extend([0.0] * (FFT_SIZE - FRAME_LENGTH))
    spectrum = [signal[index] for index in permutation]
    for twiddles in roots:
        half = len(twiddles)
        for offset in range(0, FFT_SIZE, 2 * half):
            for index, twiddle in enumerate(twiddles, offset):
                even = spectrum[index]
                odd = spectrum[index + half] * twiddle
                spectrum[index] = even + odd
                spectrum[index + half] = even - odd
    return [value.real ** 2 + value.imag ** 2 for value in spectrum[:FFT_SIZE // 2]]


def mfcc_frames(samples):
    window = [
        (0.5 - 0.5 * math.cos(math.tau * index / (FRAME_LENGTH - 1))) ** 0.85
        for index in range(FRAME_LENGTH)
    ]
    bits = FFT_SIZE.bit_length() - 1
    permutation = [int(f"{index:0{bits}b}"[::-1], 2) for index in range(FFT_SIZE)]
    roots = [
        [cmath.exp(-1j * math.pi * index / half) for index in range(half)]
        for half in (1 << bit for bit in range(bits))
    ]

    def mel(hz):
        return 1127.0 * math.log1p(hz / 700.0)

    mel_start = mel(20.0)
    spacing = (mel(SAMPLE_RATE / 2) - mel_start) / (MEL_BINS + 1)
    frequencies = [mel(index * SAMPLE_RATE / FFT_SIZE) for index in range(FFT_SIZE // 2)]
    filters = []
    for center in range(1, MEL_BINS + 1):
        band = []
        for index, frequency in enumerate(frequencies):
            distance = abs((frequency - mel_start) / spacing - center)
            if distance < 1.0:
                band.append((index, 1.0 - distance))
        filters.append(band)

    coefficients = []
    for cepstrum in range(CEPSTRA):
        normalizer = math.sqrt((1.0 if cepstrum == 0 else 2.0) / MEL_BINS)
        lifter = 1.0 + 11.0 * math.sin(math.pi * cepstrum / 22.0)
        angle = math.pi * cepstrum / MEL_BINS
        coefficients.append([
            normalizer * lifter * math.cos(angle * (bin_ + 0.5))
            for bin_ in range(MEL_BINS)
        ])

    frames = []
    for start in range(0, len(samples) - FRAME_LENGTH + 1, FRAME_SHIFT):
        power = fft_power(samples[start:start + FRAME_LENGTH], window, permutation, roots)
        energies = [sum(power[index] * weight for index, weight in band) for band in filters]
        log_mel = [math.log(max(2.0 ** -23, energy)) for energy in energies]
        frames.append([
            sum(value * coefficient for value, coefficient in zip(log_mel, row, strict=True))
            for row in coefficients
        ])
    return frames


def read_transform(path):
    contents = path.read_text(encoding="utf-8")

    def component(name, output_width, input_width, convert):
        match = re.search(
            rf"<{name}>\s+{output_width}\s+{input_width}\s+"
            r"(?:<LearnRateCoef>\s+\S+\s+)?\[([^\]]+)\]",
            contents,
        )
        if match is None:
            raise ValueError(f"missing or incompatible {name} component in {path}")
        return [convert(value) for value in match[1].split()]

    offsets = component("Splice", FEATURES, CEPSTRA, int)
    shifts = component("AddShift", FEATURES, FEATURES, float)
    scales = component("Rescale", FEATURES, FEATURES, float)
    if len(offsets) * CEPSTRA != FEATURES or len(shifts) != FEATURES or len(scales) != FEATURES:
        raise ValueError(f"incorrect transform coefficient count in {path}")
    if not all(math.isfinite(value) for value in shifts + scales):
        raise ValueError(f"non-finite transform coefficient in {path}")
    return offsets, shifts, scales


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wav", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--transform", type=Path, default=DEFAULT_TRANSFORM)
    args = parser.parse_args()
    try:
        if args.output.resolve() in (args.wav.resolve(), args.transform.resolve()):
            raise ValueError("output must differ from the audio and transform paths")
        offsets, shifts, scales = read_transform(args.transform)
        frames = mfcc_frames(read_pcm(args.wav))
        packed = struct.Struct(f"<{FEATURES}f")
        with args.output.open("wb") as output:
            for index in range(len(frames)):
                context = []
                for offset in offsets:
                    neighbor = min(max(0, index + offset), len(frames) - 1)
                    context.extend(frames[neighbor])
                features = [
                    (value + shift) * scale
                    for value, shift, scale in zip(context, shifts, scales, strict=True)
                ]
                output.write(packed.pack(*features))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"prepare_audio: {error}\n")
    print(f"Wrote {len(frames)} x {FEATURES} f32 features to {args.output}")


if __name__ == "__main__":
    main()
