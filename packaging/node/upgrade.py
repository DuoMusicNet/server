#!/usr/bin/python3 -I
"""Optional systemd broker. No URLs, paths, commands or keys from the node."""
import base64
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import time

BASE = Path("/opt/duomusic-node")
CURRENT = BASE / "current"
PIN = Path("/etc/duomusic-node/release.pub")
LOCK = Path("/run/duomusic-upgrade.lock")
HOST = "duomusic.net"
MAX = 40 * 1024**2
VERSION = r"(?:0|[1-9][0-9]{0,5})(?:\.(?:0|[1-9][0-9]{0,5})){2}"
ENV = {"LANG":"C", "PATH":"/usr/sbin:/usr/bin:/sbin:/bin", "HOME":"/root"}
SYSTEMD = ("duomusic-upgrade.socket", "duomusic-upgrade@.service")


def require(ok):
    if not ok:
        raise ValueError("unverified release")


def trusted(path):
    item = path.lstat()
    require(stat.S_ISREG(item.st_mode) and not item.st_mode & 0o022 and item.st_uid == 0)


def version(value):
    require(re.fullmatch(VERSION, value))
    return tuple(map(int, value.split(".")))


def get(path, limit):
    # No redirect following, alternate ports, proxies, or user-specified targets.
    conn = http.client.HTTPSConnection(HOST, timeout=10)
    try:
        conn.request("GET", "/releases/" + path, headers={"Accept-Encoding": "identity"})
        response = conn.getresponse()
        require(response.status == 200 and not response.getheader("Content-Encoding"))
        data = response.read(limit + 1)
        require(0 < len(data) <= limit)
        return data
    finally:
        conn.close()


def public(pin):
    der = subprocess.run(["openssl", "pkey", "-pubin", "-in", str(pin), "-outform", "DER"],
                         env=ENV, check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                         stdin=subprocess.DEVNULL, timeout=4).stdout
    require(len(der) == 44 and der[:12].hex() == "302a300506032b6570032100")
    return der


def checked(manifest, info, pin):
    require(info["player"]=="api" and info["service"]=="music")
    require(manifest["draft"] is False and manifest["prerelease"] is False)
    arch = info["arch"]
    require(arch in ("amd64","arm64"))
    tag = manifest["tag_name"]
    require(tag.startswith("v"))
    target = tag[1:]
    available = version(target)>version(info["version"])
    name = f"DuoMusic-Server-{target}-linux-{arch}.tar.gz"
    items = [i for i in manifest["assets"] if i["name"] == name]
    require(len(items)==1)
    item = items[0]
    digest, size = item["sha256"], item["size"]
    require(re.fullmatch("[0-9a-f]{64}", digest) and type(size) is int and 0 < size <= MAX)
    require(item["browser_download_url"] == f"https://{HOST}/releases/server/{name}")
    public(pin)
    signature = base64.b64decode(item["ed25519"], validate=True)
    require(len(signature)==64)
    with tempfile.TemporaryDirectory() as work:
        data, sig = Path(work)/"statement", Path(work)/"signature"
        data.write_bytes(f"duomusic.server/v1\n{target}\n{arch}\n{size}\n{digest}\n".encode("ascii"))
        sig.write_bytes(signature)
        subprocess.run(["openssl", "pkeyutl", "-verify", "-rawin", "-pubin", "-inkey", str(pin),
                        "-in", str(data), "-sigfile", str(sig)], env=ENV, check=True, timeout=4,
                       stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return dict(name=name, version=target, size=size, sha256=digest, available=available)


def extract(work, item, data):
    require(len(data)==item["size"] and hashlib.sha256(data).hexdigest()==item["sha256"])
    archive = work / "server.tgz"
    archive.write_bytes(data)
    prefix = item["name"][:-7]
    total, seen = 0, set()
    with tarfile.open(archive, mode="r:gz") as src:
        for entry in src:
            path = PurePosixPath(entry.name)
            require(path.parts and path.parts[0]==prefix and ".." not in path.parts
                    and str(path)==entry.name and path not in seen and len(seen)<2000)
            seen.add(path)
            dest = work / path
            if entry.isdir():
                dest.mkdir(parents=True, exist_ok=True)
                continue
            total += entry.size
            require(entry.isreg() and not entry.issparse() and entry.size>=0 and total<=80*1024**2)
            dest.parent.mkdir(parents=True,exist_ok=True)
            with dest.open("xb") as target,src.extractfile(entry) as source:
                shutil.copyfileobj(source,target)
    require((work/prefix/"instalar.sh").is_file())
    return work / prefix


def release():
    current = CURRENT.resolve(strict=True)
    require(current.parent==BASE/"releases" and re.fullmatch("[0-9a-f]{16}",current.name))
    trusted(current/"build.json")
    return current, json.loads((current/"build.json").read_bytes())


def execute(*args, **kwargs):
    subprocess.run(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, env=ENV, check=True, **kwargs)


def configure(enable):
    if not enable:
        execute("systemctl", "disable", "--now", SYSTEMD[0])
        return
    root, info = release()
    require(info["player"]=="api")
    key = root / "release.pub"
    trusted(key)
    public(key)
    if PIN.exists():
        trusted(PIN)
        require(public(key)==public(PIN))
    else:
        with PIN.open("xb") as f:
            f.write(key.read_bytes())
    for name in SYSTEMD:
        trusted(root/name)
        execute("install","-m","644",str(root/name),"/etc/systemd/system/"+name)
    execute("systemctl","daemon-reload")
    execute("systemctl","enable","--now",SYSTEMD[0])


def send(**fields):
    print(json.dumps(fields, separators=(",",":")),flush=True)


def serve():
    signal.alarm(12)
    request = sys.stdin.buffer.readline(128).decode("ascii")
    require(re.fullmatch(rf"(check|install {VERSION} [a-f0-9]{{64}})\n",request))
    signal.alarm(0)
    with LOCK.open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        current,info = release()
        trusted(PIN)
        item = checked(json.loads(get("server.json", 16384)),info,PIN)
        if request=="check\n":
            send(**item)
            return
        require(item["available"] and request==f"install {item['version']} {item['sha256']}\n")
        with tempfile.TemporaryDirectory(dir=BASE) as folder:
            kit = extract(Path(folder),item,get("server/"+item["name"],item["size"]))
            # Recheck the installed version under the same lock before applying.
            require(release()[0]==current and public(PIN)==public(kit/"release.pub"))
            require(json.loads((kit/"build.json").read_bytes())["version"]==item["version"])
            execute("sha256sum","--quiet","-c","SHA256SUMS",cwd=kit)
            send(starting=True,version=item["version"])
            time.sleep(2)  # let the player display the expected interruption
            execute("/bin/bash","instalar.sh",cwd=kit)
            print("DuoMusic upgrade verified and installed.",file=sys.stderr)


if __name__=="__main__":
    os.umask(0o077)
    try:
        require(os.geteuid()==0)
        if sys.argv[1:] in (["enable"],["disable"]):
            configure(sys.argv[1]=="enable")
        else:
            require(len(sys.argv)==1)
            serve()
    except Exception:
        print("DuoMusic could not verify or install the requested release.",file=sys.stderr)
        if len(sys.argv)==1:
            try: send(error="UPDATE_NOT_VERIFIED")
            except OSError: pass
        raise SystemExit(1)
