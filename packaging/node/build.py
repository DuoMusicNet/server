#!/usr/bin/env python3
"""Package a standalone DuoMusic music API, CLI and public configuration."""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import tarfile


def digest(path):
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


def build():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", required=True, choices=("amd64", "arm64"))
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--info", type=Path, required=True)
    parser.add_argument("--licenses", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    base = Path(__file__).parent
    try:
        timestamp = int(os.environ.get("SOURCE_DATE_EPOCH", "0"))
        if not 0 <= timestamp < 2**32:
            raise ValueError
    except ValueError:
        parser.error("SOURCE_DATE_EPOCH must fit the gzip timestamp field")
    with args.binary.open("rb") as f:
        header = f.read(20)
    if (
        header[:6] != b"\x7fELF\x02\x01"
        or struct.unpack("<H", header[18:])[0] != {"arm64": 183, "amd64": 62}[args.arch]
    ):
        parser.error("Wrong ELF format or architecture")
    info = json.loads(args.info.read_text())
    if (
        info.get("service") != "music"
        or info.get("catalog") != "rust"
        or info.get("runtime") != "rust"
        or info.get("adminApi") is not True
        or info.get("adminPortal") is not False
    ):
        parser.error("Expected native music server capabilities")
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", info.get("version", "")) or not re.fullmatch(
        r"[0-9a-f]{64}", info.get("buildId", "")
    ):
        parser.error("Expected a stable version and a native build identifier")
    if any((args.binary.parent/marker).exists() for marker in ("web","PRIVATE")):
        parser.error("Choose a public native-output build")
    # Reject an accidental swap of the panel binary for the API, even when a
    # cached build.json from another compilation is supplied.
    binary = args.binary.read_bytes()
    if any(marker in binary for marker in
           (b"/_dm/admin.js",b"social_moderators",b"ACCOUNTS_PLAYER_DIR",b"accounts/community/schema.sql")):
        parser.error("Refusing private components in a public release")
    if info["buildId"].encode() not in binary:
        parser.error("Build identifier does not match the binary")
    name = "DuoMusic-Server-" + info["version"] + "-linux-" + args.arch
    dest = args.out / name
    dest.mkdir(parents=True, exist_ok=False)
    for n in (
        "node.env",
        "instalar.sh",
        "duomusic",
        "LEEME.md",
        "direct.py",
        "upgrade.py",
        "release.pub",
        "duomusic-upgrade.socket",
        "duomusic-upgrade@.service",
        "duomusic-node.service",
        "duomusic-direct.service",
    ):
        shutil.copyfile(base / n, dest / n)
    shutil.copyfile(args.binary, dest / "duomusic-core")
    (dest / "ARCH").write_text(args.arch + "\n")
    info.update(sha256=digest(args.binary),arch=args.arch,player="api")
    (dest / "build.json").write_text(json.dumps(info, indent=2) + "\n")
    for folder, label in [(args.licenses, "licenses")]:
        if folder is None:
            continue
        for f in folder.rglob("*"):
            if f.is_symlink():
                raise ValueError("Symlink in input")
            if not f.is_file() or f.name == ".DS_Store":
                continue
            if f.name.startswith(".") or f.suffix in (
                ".map",
                ".key",
                ".jks",
                ".pem",
                ".keystore",
                ".log",
                ".sqlite",
                ".db",
                ".env",
                ".ipa",
                ".apk",
            ):
                raise ValueError("Unexpected file in static distribution")
            relative = f.relative_to(folder).as_posix()
            if relative not in {"LICENSE","rust/dependencies.json","rust/MUSL-COPYRIGHT"} and not re.fullmatch(
                r"rust/[a-zA-Z0-9._+-]+/(?:LICENSE|LICENCE|COPYING|NOTICE|UNLICENSE)[a-zA-Z0-9._+-]*",relative,re.I):
                raise ValueError(f"Unexpected license entry: {relative}")
            path = dest / label / f.relative_to(folder)
            path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(f, path)
    if not (dest/"licenses/LICENSE").is_file() or not (dest/"licenses/rust/dependencies.json").is_file():
        parser.error("Missing license notices")
    lines = []
    for f in sorted(dest.rglob("*")):
        if f.is_file():
            f.chmod(0o755 if f.name in ("instalar.sh", "duomusic", "duomusic-core") else 0o644)
            lines.append(digest(f) + "  " + str(f.relative_to(dest)))
    (dest / "SHA256SUMS").write_text("\n".join(lines) + "\n")

    def clean(entry):
        entry.uid = entry.gid = entry.mtime = 0
        entry.uname = entry.gname = ""
        entry.pax_headers = {}
        entry.mode = 0o755 if entry.isdir() or entry.mode & stat.S_IXUSR else 0o644
        return entry

    bundle = dest.with_name(name + ".tar.gz")
    # Normalize gzip as well as tar so a repeat build of the same files
    # keeps the published checksum, regardless of timestamp or directory.
    with (
        bundle.open("xb") as raw,
        gzip.GzipFile(
            filename=bundle.name, fileobj=raw, mode="wb", mtime=timestamp, compresslevel=5
        ) as gz,
        tarfile.open(fileobj=gz, mode="w") as z,
    ):
        z.add(dest, arcname=dest.name, filter=clean)
    print(bundle.name, digest(bundle))


if __name__ == "__main__":
    build()
