#!/usr/bin/env python3
"""Check that the tag, contract, public sources and executable agree."""
from pathlib import Path
import json
import os
import re
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
CORE = ROOT / "core-rust"


def need(ok, what):
    if not ok:
        raise SystemExit(what)


def main():
    package = tomllib.loads((CORE / "Cargo.toml").read_text())["package"]
    version = package["version"]
    need(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version), "Expected a stable version")
    need(package["license"] == "MIT", "Check the server license")
    need(json.loads((ROOT / "sdk/node/package.json").read_text())["license"] == "MIT", "Check the SDK license")
    need(json.loads((ROOT / "docs/openapi.json").read_text())["info"]["version"] == version, "API version mismatch")
    if len(sys.argv) > 1:
        need(len(sys.argv) == 2 and sys.argv[1] == "v" + version, "Tag does not match Cargo.toml")
    for item in ["src/web", "src/accounts", "src/relay/gateway.rs"]:
        need(not (CORE / item).exists(), "Unexpected service files")
    for item in ("PRIVATE", "src/platform", "deploy", "docs/accounts-openapi.json", "local-admin"):
        need(not (ROOT / item).exists(), "Unexpected distribution inputs")
    templates = ROOT / "packaging/node"
    for path in [CORE / "src", CORE / "protocol/src", ROOT / "sdk/node", templates]:
        for f in path.rglob("*"):
            need(not f.is_symlink(), "Symlink in release inputs")
            if f.is_file():
                need(f.suffix.lower() not in {".pem", ".key", ".sqlite", ".p8", ".jks", ".p12"}, "Unexpected file extension")
                data = f.read_bytes()
                need(not re.search(rb"-----BEGIN (?:[A-Z]+ )?PRIVATE KEY-----\s+[a-zA-Z0-9+/]{20,}",data), "Private key in source")
    binary = os.environ.get("RUST_CORE_BIN")
    if binary:
        info = json.loads(subprocess.check_output([binary, "--capabilities"]))
        need(info.get("version") == version and info.get("service") == "music", "Unexpected executable")
        need(info.get("adminApi") is True and info.get("adminPortal") is False, "Unexpected frontend")
        bad = subprocess.run([binary, "accounts", "--capabilities"],capture_output=True,timeout=10)
        need(bad.returncode != 0, "Server must reject account-service mode")
    print("DuoMusic Server",version,"public inputs verified")


if __name__ == "__main__":
    main()
