"""Exercise the same HTTP and CLI operations as the SSH assistant on loopback.
No production credentials, public DNS or router are involved.
"""

from contextlib import ExitStack, contextmanager
import http.client
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import secrets
import socket
import sqlite3
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch

loader = SourceFileLoader("wizard", str(Path(__file__).resolve().parents[1] / "duomusic"))
wizard = module_from_spec(spec_from_loader(loader.name, loader))
loader.exec_module(wizard)


def address():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return "127.0.0.1:" + str(sock.getsockname()[1])


@contextmanager
def process(base, args, settings):
    base.mkdir()
    env = dict(PATH=os.environ["PATH"], DATA_DIR=str(base), **settings)
    child = subprocess.Popen(args, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(150):
            if child.poll() is not None:
                raise RuntimeError("Local fixture stopped")
            try:
                if (
                    request(settings.get("CORE_LISTEN") or settings["ACCOUNTS_LISTEN"], "/health")[
                        0
                    ]
                    == 200
                ):
                    break
            except OSError:
                pass
            time.sleep(0.1)
        else:
            raise RuntimeError("Local fixture did not become ready")
        yield env
    finally:
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=6)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def request(addr, path, body=None, token=None, origin=None):
    c = http.client.HTTPConnection(addr, timeout=12)
    try:
        headers = {"content-type": "application/json"}
        if token:
            headers["Authorization"] = "Bearer " + token
        if origin:
            headers["Origin"] = origin
        c.request(
            "POST" if body is not None else "GET",
            path,
            headers=headers,
            body=json.dumps(body) if body is not None else None,
        )
        response = c.getresponse()
        return response.status, json.loads(response.read())
    finally:
        c.close()


class WizardTest(unittest.TestCase):
    def test_existing_link_is_not_replaced(self):
        node = object.__new__(wizard.Node)
        with (
            patch.object(node, "api", return_value={"state": "active"}) as api,
            patch.object(wizard, "output"),
        ):
            node.pair()
            api.assert_called_once_with("/admin/link")

    def test_mismatch_never_confirms_or_enables_remote(self):
        node = object.__new__(wizard.Node)
        node.meta = {
            "accounts": {
                "origin": "https://api.duomusic.net",
                "webOrigin": "https://web.duomusic.net",
            }
        }
        with patch.object(
            node,
            "api",
            return_value={"state": "pending", "approval": {"subject": "123", "username": "other"}},
        ) as api:
            with self.assertRaises(wizard.Problem):
                node.pair("owner")
            api.assert_called_once_with("/admin/link")

    @unittest.skipUnless(os.environ.get("RUST_CORE_BIN"), "Set RUST_CORE_BIN to test local setup")
    def test_api_only_with_no_directory(self):
        binary = os.environ["RUST_CORE_BIN"]
        addr = address()
        with tempfile.TemporaryDirectory() as work, ExitStack() as stack:
            root = Path(work).resolve()
            config = root / "node.env"
            config.write_text(f"DATA_DIR={root}/state\nCORE_LISTEN={addr}\n")
            storage = root / "storage"
            music, extra = storage / "music", storage / "libraries"
            music.mkdir(parents=True)
            extra.mkdir()
            env = stack.enter_context(process(root / "state", [binary], {
                "CORE_LISTEN": addr, "PUBLIC_URL": "http://" + addr,
                "MUSIC_DIR": str(music), "LIBRARY_BASE_DIR": str(extra),
                "DUOMUSIC_LIBRARY_HOME": str(storage),
            }))
            stack.enter_context(patch.object(wizard, "CONFIG", config))
            stack.enter_context(patch.object(wizard, "DATA", root / "state"))
            stack.enter_context(patch.object(wizard, "CORE", Path(binary)))
            node, admins, state, remote = wizard.local_state()
            self.assertEqual((admins, state, remote), ([], "local", False))
            self.assertFalse(node.meta["capabilities"]["adminPortal"])
            self.assertTrue(node.meta["capabilities"]["adminApi"])
            self.assertEqual(request(addr, "/manage")[0], 404)
            self.assertEqual(request(addr, "/_dm/admin.js")[0], 404)
            auth = secrets.token_urlsafe(27)
            code = subprocess.check_output([binary, "setup-code"], env=env, text=True).strip()
            node.login("admin", auth, code)
            with patch.object(wizard, "output") as messages:
                for cmd, value in [("nombre","Cabina"), ("crear-biblioteca","Conciertos"),
                                   ("bibliotecas",None), ("escanear",None), ("usuarios",None)]:
                    wizard.configure(node,cmd,value)
                all_text = str(messages.call_args_list)
                self.assertIn("admin",all_text)
                self.assertIn("Conciertos",all_text)
                self.assertNotIn(node.token,all_text)
                self.assertNotIn(auth,all_text)
            self.assertTrue((extra / "Conciertos").is_dir())
            node.logout()
            self.assertEqual(request(addr,"/api/v1")[1]["serverName"],"Cabina")
            with self.assertRaises(wizard.Problem):
                wizard.configure(node,"usuarios",None)

    @unittest.skipUnless(
        os.environ.get("ACCOUNTS_CORE_BIN") and os.environ.get("RUST_CORE_BIN"), "Set RUST_CORE_BIN for native integration"
    )
    def test_first_boot_then_pair(self):
        binary = os.environ["RUST_CORE_BIN"]
        accounts = os.environ["ACCOUNTS_CORE_BIN"]
        addr, portal, relay = address(), address(), address()
        with tempfile.TemporaryDirectory() as temp, ExitStack() as stack:
            root = Path(temp)
            stack.enter_context(
                process(
                    root / "accounts",
                    [accounts, "accounts"],
                    dict(
                        ACCOUNTS_PUBLIC_URL="http://" + portal,
                        ACCOUNTS_LISTEN=portal,
                        ACCOUNTS_REGISTRATION="true",
                        ACCOUNTS_RELAY_LISTEN=relay,
                        ACCOUNTS_RELAY_DOMAIN="localhost:" + relay.split(":")[1],
                    ),
                )
            )
            env = stack.enter_context(
                process(
                    root / "music",
                    [binary],
                    dict(
                        PUBLIC_URL="http://127.0.0.1:3000",
                        CORE_LISTEN=addr,
                        MUSIC_DIR=str(root / "library"),
                        ACCOUNTS_ORIGIN="http://" + portal,
                    ),
                )
            )

            def generate():
                return subprocess.check_output([binary, "setup-code"], env=env, text=True).strip()

            old = generate()
            initial = generate()
            self.assertTrue(len(initial) == 24 and initial != old)
            local_pw = secrets.token_urlsafe(27)
            first = dict(username="admin", password=local_pw, code=initial)
            self.assertEqual(
                request(addr, "/api/v1/setup", first, origin="http://127.0.0.1:13000")[0], 403
            )
            self.assertEqual(
                request(
                    addr, "/api/v1/setup", {**first, "code": old}, origin="http://127.0.0.1:3000"
                )[0],
                403,
            )
            meta = request(addr, "/api/v1")[1]
            self.assertTrue(meta["needsSetup"])
            config = root / "node.env"
            config.write_text("DATA_DIR=" + str(root / "music") + "\nCORE_LISTEN=" + addr + "\n")
            with (
                patch.object(wizard, "CONFIG", config),
                patch.object(wizard, "DATA", root / "music"),
                patch.object(wizard, "CORE", Path(binary)),
            ):
                node, admins, state, enabled = wizard.local_state()
            self.assertFalse(admins or enabled)
            self.assertEqual(state, "local")
            with self.assertRaises(wizard.Problem):
                wizard.Node(node.port, "wrong")
            self.assertEqual(
                request(addr, "/api/v1/setup", first, origin="http://127.0.0.1:3000")[0], 200
            )
            node.login("admin", local_pw)
            self.assertEqual(node.api("/admin/link")["state"], "local")
            user = dict(username="owner", password=secrets.token_urlsafe(25))
            self.assertEqual(request(portal, "/v1/auth/register", user)[0], 201)
            auth = request(portal, "/v1/auth/login", {**user, "transport": "bearer"})[1]["session"][
                "token"
            ]

            def owner(path, body=None):
                return request(portal, "/v1/" + path, body, auth)

            self.assertEqual(owner("links/inspect", {"code": initial})[0], 404)
            self.assertFalse(owner("me/servers")[1]["items"])
            seen = []

            def approve(text):
                self.assertNotIn(initial, text)
                self.assertNotIn(local_pw, text)
                self.assertNotIn(node.token, text)
                if "/#link=" not in text:
                    return
                code = text.split("/#link=")[1]
                self.assertTrue(wizard.LINK_RE.fullmatch(code) is not None)
                status, proposal = owner("links/inspect", {"code": code})
                self.assertEqual(status, 200)
                self.assertEqual(proposal["serverId"], meta["serverId"])
                self.assertEqual(owner("links/approve", {**proposal, "code": code})[0], 200)
                seen.append(True)

            with patch.object(wizard, "output", side_effect=approve):
                node.pair("owner")
                self.assertFalse(node.api("/admin/remote")["enabled"])
                node.enable()
            self.assertEqual(seen, [True])
            self.assertTrue(owner("me/servers")[1]["items"][0]["relayed"])
            self.assertFalse(node.api("")["needsSetup"])
            node.logout()
            with self.assertRaises(wizard.Problem):
                node.api("/admin/link")
            with sqlite3.connect(root / "music/core.sqlite") as db:
                self.assertFalse(
                    db.execute("SELECT 1 FROM metadata WHERE key='setup_code'").fetchone()
                )


if __name__ == "__main__":
    unittest.main()
