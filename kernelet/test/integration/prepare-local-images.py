#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Prepare invalid CPU-local metadata images for loader rejection tests."""

import argparse
import runpy
from pathlib import Path
import struct
import subprocess
import sys


DT_RELA = 7
DT_RELASZ = 8
ELF64_RELA = struct.Struct("<QQq")
ELF64_RELA_ADDEND_OFFSET = struct.calcsize("<QQ")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    checker = Path(__file__).resolve().parents[2] / "tools/check-image.py"
    subprocess.run([sys.executable, str(checker), str(args.image)], check=True)
    entry_offsets = runpy.run_path(str(checker))["ENTRY_OFFSETS"]
    original = args.image.read_bytes()
    entry, phoff = struct.unpack_from("<QQ", original, 24)
    phentsize, phnum = struct.unpack_from("<HH", original, 54)
    headers = [struct.unpack_from("<IIQQQQQQ", original, phoff + i * phentsize)
               for i in range(phnum)]

    def file_offset(address):
        for kind, _, offset, va, _, size, _, _ in headers:
            if kind == 1 and va <= address < va + size:
                return offset + address - va
        raise ValueError("address is not file-backed")

    dynamic = next(header for header in headers if header[0] == 2)
    tags = dict(struct.unpack_from("<qQ", original, off)
                for off in range(dynamic[2], dynamic[2] + dynamic[5], 16))
    relocation_positions = {}
    for i in range(tags[DT_RELASZ] // ELF64_RELA.size):
        pos = file_offset(tags[DT_RELA]) + i * ELF64_RELA.size
        target, _, _ = ELF64_RELA.unpack_from(original, pos)
        relocation_positions[target] = pos + ELF64_RELA_ADDEND_OFFSET
    start_pos = relocation_positions[entry + entry_offsets["cpu_local_start"]]
    end_pos = relocation_positions[entry + entry_offsets["cpu_local_end"]]
    start = struct.unpack_from("<q", original, start_pos)[0]
    mutations = {
        "local-unaligned.image": [(start_pos, start + 1)],
        "local-reversed.image": [(end_pos, start - 1)],
        "local-text.image": [(start_pos, 0), (end_pos, 32)],
    }
    args.output.mkdir(parents=True, exist_ok=True)
    for name, edits in mutations.items():
        image = bytearray(original)
        for pos, value in edits:
            struct.pack_into("<q", image, pos, value)
        path = args.output / name
        path.write_bytes(image)
        result = subprocess.run([sys.executable, str(checker), str(path)],
                                capture_output=True, text=True)
        if result.returncode == 0:
            raise RuntimeError(f"checker accepted {name}")
        print(f"rejected {name}: {result.stderr.strip()}")


if __name__ == "__main__":
    main()
