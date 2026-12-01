import json
import os
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import cable  # noqa: E402
import ferry as w  # noqa: E402
from hub import Hub  # noqa: E402
from test_cable import T0, FakeAFC  # noqa: E402

S = 10**9


class HubTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.config = self.root / "config.json"
        self.notify = mock.Mock()
        self.hub = Hub(self.root, self.config, w.scan, self.notify, idle_seconds=60)

    def tearDown(self):
        self.tmp.cleanup()

    def test_settings_are_saved_and_checked(self):
        self.hub.change(paused=True, notifications="every", cable=False)
        again = Hub(self.root, self.config, w.scan, self.notify)
        self.assertEqual(again.settings(), {"paused": True, "notifications": "every", "cable": False})
        with self.assertRaises(ValueError):
            self.hub.change(notifications="loud")

    def test_sync_notifications_follow_the_setting(self):
        summary = {"to_phone": 2}
        self.hub.synced("wifi", "Test iPhone", summary, w.describe)
        self.notify.assert_not_called()  # default: only when needed
        self.hub.change(notifications="every")
        self.hub.synced("wifi", "Test iPhone", summary, w.describe)
        self.notify.assert_called_once_with("Test iPhone synced", "2 to iPhone")
        self.hub.change(notifications="never")
        self.hub.problem("Ferry couldn't sync", "x")
        self.assertEqual(self.notify.call_count, 1)

    def test_progress_counts_bytes_and_files(self):
        self.hub.begin("cable", "Test iPhone", {"a": ("down", 100), "b": ("up", 300)})
        self.hub.progress("a", 40)
        now = self.hub.status()["now"]
        self.assertEqual((now["files"], now["files_done"], now["bytes"], now["bytes_done"]), (2, 0, 400, 40))
        self.assertEqual(now["current"], {"path": "a", "direction": "down", "done": 40, "size": 100})
        self.hub.file_done("a")
        now = self.hub.status()["now"]
        self.assertEqual((now["files_done"], now["bytes_done"]), (1, 100))
        self.hub.end()
        self.assertIsNone(self.hub.status()["now"])

    def test_a_silent_wifi_sync_stops_showing(self):
        self.hub.idle_seconds = 0.02
        self.hub.begin("wifi", "Test iPhone", {"a": ("down", 100)})
        time.sleep(0.1)  # Windows clocks tick every ~15 ms
        self.assertIsNone(self.hub.status()["now"])

    def test_history_keeps_newest_first_and_skips_empty_syncs(self):
        self.hub.record("cable", "Test iPhone", {"to_phone": 0}, [])
        self.assertEqual(self.hub.history(), [])
        for n in range(3):
            self.hub.record("wifi", "Test iPhone", {"to_pc": n + 1}, [{"op": "to_pc", "path": f"f{n}"}])
        history = self.hub.history(2)
        self.assertEqual([h["summary"]["to_pc"] for h in history], [3, 2])
        self.assertEqual(self.hub.status()["last"]["route"], "wifi")

    def test_phone_names_from_the_cable_name_wifi_syncs(self):
        self.hub.name_phone("FOLDER-1", "Test iPhone")
        self.assertEqual(Hub(self.root, self.config, w.scan, self.notify).phone_name("FOLDER-1", "iPhone"), "Test iPhone")
        self.assertEqual(self.hub.phone_name("OTHER", "iPhone"), "iPhone")

    def test_cable_sync_reports_progress_and_history(self):
        folder = w.Folder(self.root / "pc")
        afc = FakeAFC()
        phone = cable.PhoneFolder(afc)
        (folder.root / "Documents").mkdir()
        (folder.root / "Documents" / "a.txt").write_bytes(b"x" * 10)
        afc.put("Other/b.bin", b"y" * 20, T0)
        seen = []
        real = self.hub.progress
        self.hub.progress = lambda rel, done: (seen.append((rel, done)), real(rel, done))
        cable.run_sync(folder, phone, self.hub, "Test iPhone")
        entry = self.hub.history()[0]
        self.assertEqual((entry["route"], entry["phone"]), ("cable", "Test iPhone"))
        self.assertEqual(sorted((f["op"], f["path"]) for f in entry["files"]),
                         [("to_pc", "Other/b.bin"), ("to_phone", "Documents/a.txt")])
        self.assertIn(("Documents/a.txt", 10), seen)
        self.assertIsNone(self.hub.status()["now"])
        self.assertEqual(self.hub.phone_name(phone.folder_id(), "?"), "Test iPhone")

    def test_cable_doesnt_sync_while_paused_or_off(self):
        folder = w.Folder(self.root / "pc")
        for change in ({"paused": True}, {"paused": False, "cable": False}):
            self.hub.change(**change)
            with mock.patch.object(cable, "open_phone") as opened:
                self.assertIsNone(cable.sync_device(folder, self.hub, 1, "udid"))
                opened.assert_not_called()


class LocalApiTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        base = Path(self.tmp.name)
        self.root = base / "share"
        self.config = base / "config.json"
        patcher = mock.patch.object(w, "notify")
        patcher.start()
        self.addCleanup(patcher.stop)
        self.server, _ = w.start(self.root, port=0, devices_file=base / "devices.json", advertise=False,
                                 tidy=False, config_file=self.config)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.token = None

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.tmp.cleanup()

    def call(self, method, path, body=None, local=True, data=None, headers=None):
        headers = dict(headers or {})
        if local:
            headers["X-Ferry-Local"] = "1"
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if body is not None:
            data = json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=data, method=method, headers=headers)
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read()
            return json.loads(raw) if resp.headers.get("Content-Type") == "application/json" else raw

    def pair(self):
        self.call("POST", "/api/pair/request", {"name": "Test Phone"})
        self.assertEqual(self.call("GET", "/local/status")["pairing"]["phone"], "Test Phone")
        code = self.server.pairing.code
        self.token = self.call("POST", "/api/pair/confirm",
                               {"device_id": "dev-1", "name": "Test Phone", "code": code})["token"]

    def test_local_calls_need_the_header(self):
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.call("GET", "/local/status", local=False)
        self.assertEqual(ctx.exception.code, 403)

    def test_status_shows_folder_settings_and_phones(self):
        (self.root / "a.txt").write_bytes(b"12345")
        self.pair()
        status = self.call("GET", "/local/status")
        self.assertEqual((status["folder"], status["files"], status["bytes"]), (str(self.root), 1, 5))
        self.assertEqual((status["notifications"], status["cable_enabled"], status["paused"]), ("needed", True, False))
        self.assertIsNone(status["pairing"])
        self.assertEqual([d["name"] for d in status["devices"]], ["Test Phone"])
        self.call("POST", "/api/sync/plan", {"files": {}})
        self.assertEqual(self.call("GET", "/local/status")["wifi"]["phone"], "Test Phone")

    def test_wifi_sync_shows_progress_and_lands_in_history(self):
        self.pair()
        (self.root / "from-pc.txt").write_bytes(b"hello phone")
        mtime = (self.root / "from-pc.txt").stat().st_mtime_ns
        self.call("POST", "/api/sync/plan", {"files": {"from-phone.txt": [9, 7 * S]}})
        now = self.call("GET", "/local/status")["now"]
        self.assertEqual((now["route"], now["files"], now["bytes"]), ("wifi", 2, 20))
        self.call("PUT", "/api/file?path=from-phone.txt", data=b"hello pc!", headers={"X-Mtime-Ns": str(7 * S)})
        self.call("GET", "/api/file?path=from-pc.txt")
        self.assertEqual(self.call("GET", "/local/status")["now"]["bytes_done"], 20)
        self.call("POST", "/api/sync/done", {"received": [["from-pc.txt", 11, mtime]],
                                             "summary": {"to_phone": 1, "to_pc": 1}})
        status = self.call("GET", "/local/status")
        self.assertIsNone(status["now"])
        entry = self.call("GET", "/local/history?limit=5")["history"][0]
        self.assertEqual(sorted((f["op"], f["path"]) for f in entry["files"]),
                         [("to_pc", "from-phone.txt"), ("to_phone", "from-pc.txt")])

    def test_pausing_stops_wifi_syncs(self):
        self.pair()
        self.assertTrue(self.call("POST", "/local/settings", {"paused": True})["paused"])
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.call("POST", "/api/sync/plan", {"files": {}})
        self.assertEqual(ctx.exception.code, 503)
        self.assertIn("paused", json.loads(ctx.exception.read())["error"])
        self.call("POST", "/local/settings", {"paused": False})
        self.call("POST", "/api/sync/plan", {"files": {}})

    def test_forget_a_phone(self):
        self.pair()
        self.call("POST", "/local/forget", {"device_id": "dev-1"})
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.call("POST", "/api/sync/plan", {"files": {}})
        self.assertEqual(ctx.exception.code, 401)

    def test_changing_the_folder_saves_it_and_restarts(self):
        changed = mock.Mock()
        self.server.on_folder_changed = changed
        new = Path(self.tmp.name) / "Somewhere Else" / "My Sync"
        before = w.CONFIG_FILE.read_bytes() if w.CONFIG_FILE.exists() else None
        reply = self.call("POST", "/local/folder", {"path": str(new)})
        self.assertTrue(reply["restarting"])
        self.assertEqual(w.saved_folder(self.config), new)
        # the server's own settings file, never the real one
        self.assertEqual(w.CONFIG_FILE.read_bytes() if w.CONFIG_FILE.exists() else None, before)
        self.assertTrue(new.is_dir())
        changed.assert_called_once()
        with self.assertRaises(urllib.error.HTTPError):
            self.call("POST", "/local/folder", {"path": "relative/path"})


if __name__ == "__main__":
    unittest.main()
