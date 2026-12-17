#!/usr/bin/env python3
"""Archive the documented Node SDK from an explicit file list."""
import argparse
from pathlib import Path
import zipfile

ROOT = Path(__file__).resolve().parents[1]
SOURCES = ("sdk/node/index.js", "sdk/node/index.d.ts", "sdk/node/package.json",
           "sdk/node/LICENSE", "sdk/node/README.md", "examples/studio/server.js",
           "docs/module-openapi.json")


def package(output):
    output.parent.mkdir(exist_ok=True, parents=True)
    with zipfile.ZipFile(output, "x") as archive:
        for name in SOURCES:
            path = ROOT / name
            if (not path.is_file() or path.is_symlink() or
                    not path.resolve().is_relative_to(ROOT)):
                raise ValueError(f"Unexpected SDK input: {name}")
            raw = path.read_bytes()
            if len(raw) > 1024 * 1024 or any(marker in raw for marker in
                    (b"-----BEGIN PRIVATE KEY", b"/Users/", b"/root/", b"duotest_")):
                raise ValueError(f"Check file {name}")
            info = zipfile.ZipInfo("DuoMusic-SDK/" + name, (2026, 1, 1, 0, 0, 0))
            info.external_attr = 0o100644 << 16
            archive.writestr(info, raw, compress_type=zipfile.ZIP_DEFLATED)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("output", type=Path)
    package(cli.parse_args().output)
