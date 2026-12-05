#!/usr/bin/env python3
"""Rebuild the tested JGINYUE JI760D514 (12C) GNA menu image offline."""

import argparse
from hashlib import sha256
import lzma
from pathlib import Path
import struct
import sys


STOCK_SHA256 = "2ec5725547317805cb0886a87e7a99a17669ca29f7857f117b172e686f0d5901"
TESTED_SHA256 = "f411f5cf035a0becb337cb89575cf5af58249e70e9490781fa3fce745900a860"
IMAGE_SIZE = 16 * 1024 * 1024
FFS_HEADER_SIZE = 24
GUID_SECTION_HEADER_SIZE = 24
LZMA_HEADER_SIZE = 13

# Offsets in the exact stock image and its decompressed DXE firmware volume.
DXE_FILE = 0x4910C0
DXE_VOLUME_END = 0x990000
STOCK_PAD = 0x990078
SETUP_PE32 = 0x38A1D4
TSE_SETUP_FILE = 0xF2FB68
TSE_NEXT_FILE = 0xF46220

# Offsets within the Setup PE32 and the AMITSESetupData payload.
FORM_PACKAGE = 0x2F394
GNA_QUESTION = 0x40E1F
GNA_QUESTION_END = 0x40E40
SUPPRESSION_START = 0x40DD1
SUPPRESSION_END = 0x40E84
TSE_TABLE = 0x14


def file_end(image: bytes | bytearray, start: int) -> int:
    size = int.from_bytes(image[start + 20:start + 23], "little")
    return start + size


def decompress_file(image: bytes | bytearray, start: int) -> bytes:
    payload = start + FFS_HEADER_SIZE + GUID_SECTION_HEADER_SIZE
    return lzma.decompress(image[payload:file_end(image, start)], format=lzma.FORMAT_ALONE)


def resize_file_header(header: bytes | bytearray, body_size: int) -> bytes:
    updated = bytearray(header)
    updated[20:23] = (len(updated) + body_size).to_bytes(3, "little")
    # The FFS header checksum excludes the file data checksum and state bytes.
    updated[16] = 0
    updated[16] = -sum(updated[:17] + updated[18:23]) % 256
    return bytes(updated)


def rebuild_lzma_file(image: bytes, start: int, decoded: bytes | bytearray) -> bytes:
    section_start = start + FFS_HEADER_SIZE
    payload_start = section_start + GUID_SECTION_HEADER_SIZE
    original_section = image[section_start:payload_start]
    # These are the encoder settings that produced the hardware-tested image.
    filters = [{
        "id": lzma.FILTER_LZMA1,
        "dict_size": IMAGE_SIZE,
        "lc": 3,
        "lp": 0,
        "pb": 2,
        "mode": lzma.MODE_NORMAL,
        "mf": lzma.MF_BT4,
        "nice_len": 40,
    }]
    packed = lzma.compress(decoded, format=lzma.FORMAT_ALONE, filters=filters)
    if packed[:5] != image[payload_start:payload_start + 5]:
        raise ValueError("unexpected LZMA properties")
    # UEFI stores a known unpacked length in the LZMA header.
    packed = packed[:5] + struct.pack("<Q", len(decoded)) + packed[LZMA_HEADER_SIZE:]
    if lzma.decompress(packed, format=lzma.FORMAT_ALONE) != decoded:
        raise ValueError("firmware section failed the LZMA round trip")
    section_size = GUID_SECTION_HEADER_SIZE + len(packed)
    section = section_size.to_bytes(3, "little") + original_section[3:]
    header = resize_file_header(image[start:section_start], section_size)
    return header + section + packed


def move_gna_question(dxe: bytearray) -> None:
    start = SETUP_PE32 + GNA_QUESTION
    end = SETUP_PE32 + GNA_QUESTION_END
    after_suppression = SETUP_PE32 + SUPPRESSION_END
    # Move only GNA after the common SuppressIf. Keep its original choices and defaults.
    dxe[start:after_suppression] = dxe[end:after_suppression] + dxe[start:end]


def update_menu_references(dxe: bytearray, tse: bytearray) -> None:
    question_size = GNA_QUESTION_END - GNA_QUESTION
    # AMITSE tracks question offsets and relative condition offsets separately from HII.
    # CRID and WRC still point at the same suppression expression after they move.
    for record, question_id, old, new in (
        (0x31318, 0x580, GNA_QUESTION, SUPPRESSION_END - question_size),
        (0x31360, 0x2786, GNA_QUESTION_END, GNA_QUESTION),
        (0x313A8, 0x2787, GNA_QUESTION_END + question_size, GNA_QUESTION_END),
    ):
        record += TSE_TABLE
        original_id = struct.unpack_from("<H", tse, record)[0]
        original_offset = struct.unpack_from("<I", tse, record + 28)[0]
        original_condition = struct.unpack_from("<i", tse, record + 36)[0]
        moved_id = struct.unpack_from("<H", dxe, SETUP_PE32 + new + 6)[0]
        if (
            original_id != question_id
            or moved_id != question_id
            or original_offset != old - FORM_PACKAGE
            or original_condition != SUPPRESSION_START - old
        ):
            raise ValueError(f"unexpected AMI setup record for question 0x{question_id:X}")
        condition = 0 if question_id == 0x580 else SUPPRESSION_START - new
        struct.pack_into("<I", tse, record + 28, new - FORM_PACKAGE)
        struct.pack_into("<i", tse, record + 36, condition)


def rebuild(stock: bytes) -> bytes:
    if len(stock) != IMAGE_SIZE or sha256(stock).hexdigest() != STOCK_SHA256:
        raise ValueError(f"input must be the exact JI760D514 (12C) image, SHA-256 {STOCK_SHA256}")

    original_dxe = decompress_file(stock, DXE_FILE)
    dxe = bytearray(original_dxe)
    tse = bytearray(decompress_file(original_dxe, TSE_SETUP_FILE))
    move_gna_question(dxe)
    update_menu_references(dxe, tse)

    menu_file = rebuild_lzma_file(original_dxe, TSE_SETUP_FILE, tse)
    aligned_menu_size = (len(menu_file) + 7) & ~7
    pad_size = TSE_NEXT_FILE - TSE_SETUP_FILE - aligned_menu_size
    if pad_size < FFS_HEADER_SIZE:
        raise ValueError("rebuilt AMI file leaves insufficient room for the padding file")
    # Use a standard erased FFS padding file to keep subsequent DXE file offsets fixed.
    pad_body_size = pad_size - FFS_HEADER_SIZE
    pad = resize_file_header(stock[STOCK_PAD:STOCK_PAD + FFS_HEADER_SIZE], pad_body_size)
    dxe[TSE_SETUP_FILE:TSE_NEXT_FILE] = (
        menu_file.ljust(aligned_menu_size, b"\xff") + pad + b"\xff" * pad_body_size
    )

    dxe_file = rebuild_lzma_file(stock, DXE_FILE, dxe)
    if len(dxe_file) > DXE_VOLUME_END - DXE_FILE:
        raise ValueError("rebuilt DXE file exceeds the original firmware volume")
    image = (
        stock[:DXE_FILE]
        + dxe_file.ljust(DXE_VOLUME_END - DXE_FILE, b"\xff")
        + stock[DXE_VOLUME_END:]
    )
    digest = sha256(image).hexdigest()
    if digest != TESTED_SHA256:
        raise ValueError(f"rebuilt digest {digest} differs from tested image {TESTED_SHA256}")
    return image


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", type=Path, help="original 16 MiB JI760D514.bin (12C)")
    parser.add_argument("output", type=Path, help="new output path")
    args = parser.parse_args()
    try:
        if args.stock.stat().st_size != IMAGE_SIZE:
            raise ValueError(f"stock image must be exactly {IMAGE_SIZE} bytes")
        image = rebuild(args.stock.read_bytes())
        with args.output.open("xb") as output:
            output.write(image)
    except (OSError, ValueError, lzma.LZMAError) as error:
        print(f"biosGNA: {error}", file=sys.stderr)
        return 1
    print(f"{TESTED_SHA256}  {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
