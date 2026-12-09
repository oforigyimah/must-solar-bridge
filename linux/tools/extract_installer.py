#!/usr/bin/env python3
"""Extract the MSI/CAB payload without running the Windows installer.

This supports the supplied Advanced Installer build, which inverts the first
512 bytes of each payload. 7-Zip is optional and is only used to unpack the CAB.
"""

import argparse
import hashlib
import json
from pathlib import Path
import struct
import subprocess


def recover(data, name, magic):
    encoded = name.encode("utf-16-le")
    name_offset = data.rfind(encoded)
    if name_offset < 20:
        raise ValueError(f"Missing payload record: {name}")
    _, _, size, offset, length = struct.unpack_from("<5I", data, name_offset - 20)
    if length != len(name) or size < 512 or offset + size > len(data):
        raise ValueError(f"Invalid payload record: {name}")
    payload = data[offset:offset + size]
    if not payload.startswith(magic):
        payload = bytes(byte ^ 0xFF for byte in payload[:512]) + payload[512:]
    if not payload.startswith(magic):
        raise ValueError(f"Invalid payload signature: {name}")
    return payload


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("installer", type=Path)
    parser.add_argument("--output", type=Path, default=Path("recovered"))
    parser.add_argument("--sevenzip", help="Optional path to 7z executable")
    args = parser.parse_args()
    data = args.installer.read_bytes()
    if not data.endswith(b"ADVINSTSFX"):
        parser.error("Expected the supplied Advanced Installer executable")
    args.output.mkdir(parents=True, exist_ok=True)
    manifest = {"installer_sha256": hashlib.sha256(data).hexdigest(), "payloads": {}}
    for name, magic in [("msi.msi", bytes.fromhex("d0cf11e0a1b11ae1")), ("msi1.cab", b"MSCF")]:
        payload = recover(data, name, magic)
        (args.output / name).write_bytes(payload)
        manifest["payloads"][name] = hashlib.sha256(payload).hexdigest()
    if args.sevenzip:
        subprocess.run([
            args.sevenzip, "x", "-y", f"-o{args.output / 'files'}",
            str(args.output / "msi1.cab"),
        ], check=True)
    (args.output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(json.dumps(manifest, indent=2))


if __name__ == "__main__":
    main()
