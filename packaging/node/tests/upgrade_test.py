"""Temporary test identities only. No package is executed or fetched."""
import copy
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, file)
    obj = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(obj)
    return obj


here = Path(__file__).resolve().parents[1]
upgrade = load("upgrade", here/"upgrade.py")
platform=Path(os.environ.get("DUOMUSIC_PLATFORM",here/"tests/no-publisher"))
signing = platform/"prepare_downloads.py"


@unittest.skipUnless(shutil.which("openssl"), "Needs OpenSSL")
class Signatures(unittest.TestCase):
    def setUp(self):
        self.work = tempfile.TemporaryDirectory()
        self.addCleanup(self.work.cleanup)
        self.folder = Path(self.work.name)/'checkout'/'packaging'/'node'
        self.folder.mkdir(parents=True)
        self.key = Path(self.work.name)/"test.pem"
        self.pin = self.folder/"release.pub"
        subprocess.run(["openssl","genpkey","-algorithm","ED25519","-out",str(self.key)],check=True)
        self.key.chmod(0o600)
        subprocess.run(["openssl","pkey","-in",str(self.key),"-pubout","-out",str(self.pin)],check=True)
        self.old = upgrade.ENV
        upgrade.ENV = {"LANG":"C","PATH":os.environ["PATH"]}
        self.addCleanup(setattr,upgrade,"ENV",self.old)
        self.info = {"version":"1.0.0","arch":"amd64","player":"api","service":"music"}
        self.name = "DuoMusic-Server-1.11.0-linux-amd64"
        self.package = self.archive()
        self.item = dict(name=self.name+".tar.gz",size=len(self.package),sha256=hashlib.sha256(self.package).hexdigest(),
                         browser_download_url="https://duomusic.net/releases/server/"+self.name+".tar.gz")
        # Sign a synthetic statement using only the ephemeral test identity.
        msg=self.folder/"statement"
        msg.write_bytes(f"duomusic.server/v1\n1.11.0\namd64\n{self.item['size']}\n{self.item['sha256']}\n".encode())
        import base64
        sig=subprocess.check_output(["openssl","pkeyutl","-sign","-rawin","-inkey",str(self.key),"-in",str(msg)])
        self.item["ed25519"]=base64.b64encode(sig).decode()
        self.manifest = dict(tag_name="v1.11.0",draft=False,prerelease=False,assets=[self.item])

    def archive(self, bad=False):
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode="w:gz") as arch:
            folder = tarfile.TarInfo(self.name)
            folder.type=tarfile.DIRTYPE
            arch.addfile(folder)
            script=tarfile.TarInfo(self.name+"/instalar.sh")
            script.size=4
            arch.addfile(script,io.BytesIO(b"demo"))
            if bad:
                extra=tarfile.TarInfo(self.name+"/unknown")
                extra.type=tarfile.SYMTYPE
                extra.linkname="elsewhere"
                arch.addfile(extra)
        return data.getvalue()

    @unittest.skipUnless(signing.is_file(),"Optional publishing integration")
    def test_signing_key_must_stay_outside_the_checkout(self):
        bad=self.folder.parents[1]/"test.pem"
        shutil.copy2(self.key,bad)
        helper=load("prepare_downloads",signing)
        with self.assertRaises(ValueError):
            helper.sign(bad,self.folder,"1.11.0","amd64",self.item,self.folder)
        helper.verify_signature(self.folder,"1.11.0","amd64",self.item)
        with self.assertRaises(ValueError):
            helper.verify_signature(self.folder,"1.11.0","arm64",self.item)

    def test_publisher_matches_consumer(self):
        verified = upgrade.checked(self.manifest,self.info,self.pin)
        self.assertTrue(verified["available"])
        result = upgrade.extract(self.folder,verified,self.package)
        self.assertEqual((result/"instalar.sh").read_bytes(),b"demo")
        for rev in ("1.11.0","1.11.1","1.12.0","2.0.0"):
            self.assertFalse(upgrade.checked(self.manifest,dict(self.info,version=rev),self.pin)["available"])

    def test_unverified_metadata_is_refused(self):
        for key,value in (("ed25519",""),("size",1),("sha256","c"*64),("browser_download_url","https://example.test/")):
            m=copy.deepcopy(self.manifest)
            m["assets"][0][key]=value
            with self.assertRaises((ValueError,subprocess.CalledProcessError)):
                upgrade.checked(m,self.info,self.pin)
        with self.assertRaises(ValueError):
            upgrade.checked(self.manifest,dict(self.info,player="full"),self.pin)

    def test_unexpected_content_and_links_are_refused(self):
        with self.assertRaises(ValueError):
            upgrade.extract(self.folder,self.item,self.package+b"extra")
        bad=self.archive(True)
        with self.assertRaises(ValueError):
            upgrade.extract(self.folder,dict(self.item,size=len(bad),sha256=hashlib.sha256(bad).hexdigest()),bad)

if __name__=="__main__":
    unittest.main()
