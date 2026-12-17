#!/usr/bin/env python3
"""Sign a public connector catalog with a locally held Ed25519 key."""
import argparse
from base64 import urlsafe_b64encode
import json
from pathlib import Path
import subprocess
import tempfile


def encode(data):
    return urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def sign(key, catalog, dest):
    if not key.is_file() or key.is_symlink() or key.stat().st_mode & 0o077:
        raise ValueError("Protect the private key file with mode 600.")
    if not catalog.is_file() or catalog.stat().st_size>190000:
        raise ValueError("Expected a catalog of at most 190000 bytes.")
    payload=catalog.read_bytes()
    data=json.loads(payload)
    common={"id","name","version","origin","description","icon","capabilities","timeoutMs"}
    if (set(data)!={"name","version","plugins"} or data["version"]!=1 or
            not isinstance(data["plugins"],list) or not 1<=len(data["plugins"])<=64 or
            any(not isinstance(item,dict) or set(item)-common for item in data["plugins"])):
        raise ValueError("Expected a v1 public descriptor, without credentials or additional properties.")
    if any("@" in item.get("origin","") for item in data["plugins"]):
        raise ValueError("Do not include credentials in a module origin.")
    public=subprocess.check_output(["openssl","pkey","-in",str(key),"-pubout","-outform","DER"])
    if len(public)!=44 or public[:12].hex()!="302a300506032b6570032100":
        raise ValueError("Expected an Ed25519 key.")
    with tempfile.TemporaryDirectory() as work:
        source=Path(work)/"payload"
        source.write_bytes(payload)
        signature=subprocess.check_output(["openssl","pkeyutl","-sign","-rawin","-inkey",str(key),"-in",str(source)])
    if len(signature)!=64:
        raise ValueError("Unexpected signature")
    with dest.open("x",encoding="utf-8") as file:
        json.dump({"payload":encode(payload),"signature":encode(signature)},file)
        file.write("\n")
    return encode(public[-32:])


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    for name in ("key","input","out"):
        parser.add_argument("--"+name,type=Path,required=True)
    args=parser.parse_args()
    print("DUOMUSIC_PLUGIN_KEYS="+sign(args.key,args.input,args.out))
