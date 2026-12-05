#!/usr/bin/env python3
"""Prepare one public LibriSpeech frame for the GNA 3.0 PCI replay."""

import argparse
from array import array
from bisect import bisect_right
import hashlib
import math
from pathlib import Path
import struct
import sys
from tempfile import NamedTemporaryFile


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_FIXTURE_DIR = ROOT / "tgt/gna-acoustic-model/librispeech-s5"
DEFAULT_OUTPUT = ROOT / "tgt/gna-hardware-replay.bin"
MODEL_NAME = "lspeech-s5-gna3-int16.gnam"
MODEL_SHA256 = "6e7ac42409cffc72137ff83d83355257837e736dadd86d1a8c2d5cabc47c419f"
INPUT_SHA256 = "e76d8d48f7456d85ca0d567324caffa87223e2809385aca3f316f1b8fbecd6ef"
ORACLE_SHA256 = "6dc387b6382811fd721a6b4168b35e0d8f3ee73f7cd70602be90e558acd0a0f2"

FEATURES = 143
PADDED_FEATURES = 144
HIDDEN = 1024
SCORES = 3312
LAYER_COUNT = 5
PAGE_BYTES = 4096
DESCRIPTOR_BYTES = 128
SCRATCH_BYTES = 2 * 1024 * 1024
MAX_MODEL_BYTES = 256 * 1024 * 1024
GNAM_ARENA_OFFSET = 0x920
GNAM_ARENA_BYTES = 0xCCF000
MODEL_BYTES = 13_433_237
HEADER = struct.Struct("<8sIHHIIII")


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def read_fixture(path, size, digest, *, first_frame=False):
    with path.open("rb") as stream:
        data = stream.read(size if first_frame else size + 1)
    if len(data) != size or sha256(data) != digest:
        raise ValueError(f"{path.name} does not match the pinned public fixture")
    return data


def tensor_offset(operation, index, element_type, dimensions):
    start = 8 + index * 64
    rank = struct.unpack_from("<I", operation, start)[0]
    shape = struct.unpack_from(f"<{len(dimensions)}I", operation, start + 4)
    dtype, mode, offset = struct.unpack_from("<IIQ", operation, start + 48)
    if (rank, shape, dtype, mode) != (len(dimensions), dimensions, element_type, 0):
        raise ValueError("unexpected GNAM tensor layout")
    return offset


def model_layers(model):
    arena_size, layer_count = struct.unpack_from("<QQ", model, 0x0E)
    if (
        model[:12] != b"GNAMD\0\0\0\x02\0\x09\0"
        or (arena_size, layer_count) != (GNAM_ARENA_BYTES, LAYER_COUNT)
    ):
        raise ValueError("unexpected GNAM header")

    previous_output = 0
    for index in range(LAYER_COUNT):
        start = 0x14C + index * 400
        operation = memoryview(model)[start : start + 400]
        final = index == LAYER_COUNT - 1
        width = PADDED_FEATURES if index == 0 else HIDDEN
        rows = SCORES if final else HIDDEN
        if (
            struct.unpack_from("<II", operation) != (3, 6)
            or struct.unpack_from("<Q", operation, 392)[0] != 1
        ):
            raise ValueError("unexpected GNAM affine operation")

        input_offset = tensor_offset(operation, 0, 4, (width, 1))
        output_offset = tensor_offset(operation, 1, 5 if final else 4, (rows, 1))
        weights = tensor_offset(operation, 2, 4, (rows, width))
        biases = tensor_offset(operation, 3, 5, (rows,))
        segments = tensor_offset(operation, 4, 0 if final else 13, () if final else (12,))
        if tensor_offset(operation, 5, 0, ()) != 0 or input_offset != previous_output:
            raise ValueError("unexpected GNAM affine wiring")
        previous_output = output_offset
        yield width, rows, input_offset, output_offset, weights, biases, segments


def f32(value):
    return struct.unpack("<f", struct.pack("<f", value))[0]


def quantize(frame, scale):
    samples = []
    for (sample,) in struct.iter_unpack("<f", frame):
        scaled = f32(sample * scale)
        rounded = math.floor(abs(scaled) + 0.5)
        signed = -rounded if scaled < 0 else rounded
        samples.append(max(-32768, min(32767, signed)))
    return struct.pack(f"<{PADDED_FEATURES}h", *samples, 0)


def make_arena(model, input_frame):
    input_scale = struct.unpack_from("<f", model, 0x52)[0]
    output_scale_bits = struct.unpack_from("<I", model, 0xD6)[0]
    scratch = PAGE_BYTES + GNAM_ARENA_BYTES
    arena = bytearray(scratch + SCRATCH_BYTES)
    if len(arena) > MAX_MODEL_BYTES:
        raise ValueError("replay arena exceeds Intel's GNA model limit")

    def copy_parameter(offset, size):
        if offset % 64 or offset + size > GNAM_ARENA_BYTES:
            raise ValueError("invalid GNAM parameter range or alignment")
        begin = GNAM_ARENA_OFFSET + offset
        destination = PAGE_BYTES + offset
        arena[destination : destination + size] = model[begin : begin + size]
        return destination

    # The descriptor allocation comes first, as in Intel HardwareModel.
    # See LayerDescriptor.cpp XnnDescriptorGNA_3 and HardwareLayer.cpp save().
    # Allocate the shared scratch area used by Intel AffineBaseLayer for PWL.
    for index, (width, rows, input_offset, output_offset, weights, biases, segments) in enumerate(
        model_layers(model)
    ):
        final = index == LAYER_COUNT - 1
        for offset, size in ((input_offset, width * 2), (output_offset, rows * (4 if final else 2))):
            if offset % 64 or offset + size > GNAM_ARENA_BYTES:
                raise ValueError("invalid GNAM activation range or alignment")
        input_addr = PAGE_BYTES + input_offset
        output_addr = PAGE_BYTES + output_offset
        sum_addr = output_addr if final else scratch
        weights_addr = copy_parameter(weights, width * rows * 2)
        biases_addr = copy_parameter(biases, rows * 4)
        segments_addr = 0 if final else copy_parameter(segments, 12 * 8)

        descriptor = index * DESCRIPTOR_BYTES
        # Affine opcode 0, 16-bit input and weights, optional 16-bit PWL output.
        flags = 0x0A if final else 0x2A
        # Batch/grouping one, one iteration, and all input elements in that iteration.
        struct.pack_into("<BBHHBBH", arena, descriptor, 0, flags, width, rows, 1, 1, width)
        arena[descriptor + 0x0B] = 3  # Signed 32-bit biases.
        struct.pack_into("<H", arena, descriptor + 0x10, 0 if final else 12)
        struct.pack_into(
            "<8I", arena, descriptor + 0x20, input_addr, output_addr, sum_addr,
            0, weights_addr, biases_addr, 0, segments_addr,
        )

    arena[PAGE_BYTES : PAGE_BYTES + PADDED_FEATURES * 2] = quantize(input_frame, input_scale)
    return arena, output_addr, output_scale_bits


def arithmetic_array(code, data):
    result = array(code, data)
    if sys.byteorder != "little":
        result.byteswap()
    return result


def verify_oracle(arena, output_offset, output_scale_bits, oracle):
    """Score the exact serialized tensors on the host before packaging them."""
    output_scale = struct.unpack("<f", struct.pack("<I", output_scale_bits))[0]
    # Use a copy so the delivered output and scratch stay clear before scoring.
    data = memoryview(bytearray(arena))
    for index in range(LAYER_COUNT):
        descriptor = index * DESCRIPTOR_BYTES
        width, rows = struct.unpack_from("<HH", data, descriptor + 2)
        segments = struct.unpack_from("<H", data, descriptor + 0x10)[0]
        inp, out, accum, _, weight, bias, _, pwl = struct.unpack_from("<8I", data, descriptor + 0x20)
        features = arithmetic_array("h", data[inp : inp + width * 2].tobytes())
        weights = arithmetic_array("h", data[weight : weight + width * rows * 2].tobytes())
        biases = arithmetic_array("i", data[bias : bias + rows * 4].tobytes())
        if segments:
            activation = list(struct.iter_unpack("<ihh", data[pwl : pwl + segments * 8]))
            limits = [x_base & ~3 for x_base, _, _ in activation]
            if sorted(set(limits)) != limits or limits[0] != -(1 << 31):
                raise ValueError("unexpected GNA activation segments")
        for row, bias_value in enumerate(biases):
            start = row * width
            summed = bias_value + sum(w * v for w, v in zip(weights[start : start + width], features))
            score = max(-(1 << 31), min((1 << 31) - 1, summed))
            struct.pack_into("<i", data, accum + row * 4, score)
            if segments:
                x_base, y_base, slope = activation[bisect_right(limits, score) - 1]
                value = (((score - (x_base & ~3)) * slope) >> (8 * ((x_base & 3) + 1))) + y_base
                struct.pack_into("<h", data, out + row * 2, max(-32768, min(32767, value)))

    for index, ((score,), expected) in enumerate(zip(
        struct.iter_unpack("<i", data[output_offset : output_offset + SCORES * 4]),
        range(0, len(oracle), 4),
    )):
        result = struct.pack("<f", f32(score) / output_scale)
        if result != oracle[expected : expected + 4]:
            raise ValueError(f"descriptor arena disagrees with the independent oracle at score {index}")


def write_fixture(path, header, arena, oracle):
    path.parent.mkdir(parents=True, exist_ok=True)
    with NamedTemporaryFile(dir=path.parent, delete=False) as stream:
        temporary = Path(stream.name)
        try:
            digest = hashlib.sha256()
            for block in (header, arena, oracle):
                stream.write(block)
                digest.update(block)
            stream.close()
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture-dir", type=Path, default=DEFAULT_FIXTURE_DIR)
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    args = parser.parse_args()
    try:
        model = read_fixture(args.fixture_dir / MODEL_NAME, MODEL_BYTES, MODEL_SHA256)
        frame = read_fixture(args.fixture_dir / "first-input.f32", FEATURES * 4, INPUT_SHA256, first_frame=True)
        oracle = read_fixture(
            args.fixture_dir / "first-gna-exact-scores.f32", SCORES * 4, ORACLE_SHA256, first_frame=True,
        )
        arena, output_offset, scale_bits = make_arena(model, frame)
        verify_oracle(arena, output_offset, scale_bits, oracle)
        header = HEADER.pack(b"TOSGNAH1", len(arena), LAYER_COUNT, 0, 0, output_offset, scale_bits, SCORES)
        digest = write_fixture(args.output, header, arena, oracle)
    except (OSError, ValueError, struct.error) as error:
        parser.exit(1, f"prepare_replay.py: {error}\n")
    print(f"{args.output} ({len(header) + len(arena) + len(oracle)} bytes, SHA-256 {digest})")
    print(f"GNA 3.0, INT16, 5 layers, 1 frame, {SCORES} scores matched OpenVINO 2023.3 GNA_SW_EXACT")


if __name__ == "__main__":
    main()
