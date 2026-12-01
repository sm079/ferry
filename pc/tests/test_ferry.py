import json
import os
import sys
import tempfile
import unittest
import urllib.error
import urllib.request
from datetime import datetime, timedelta
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import ferry as w  # noqa: E402

S = 10**9  # one second in ns


def actions_by_op(actions):
    out = {}
    for a in actions:
        out.setdefault(a["op"], []).append(a)
    return out


class PlanTests(unittest.TestCase):
    def test_identical_files_need_nothing_and_are_recorded(self):
        actions, state = w.make_plan({"a": (1, 10 * S)}, {"a": (1, 10 * S + S)}, {})
        self.assertEqual(actions, [])
        self.assertEqual(state, {"a": (1, 10 * S)})

    def test_new_files_copy_both_ways(self):
        actions, _ = w.make_plan({"pc.txt": (1, S)}, {"phone.txt": (2, S)}, {})
        self.assertEqual(actions, [
            {"op": "download", "path": "pc.txt", "size": 1, "mtime": S, "label": "to_phone"},
            {"op": "upload", "path": "phone.txt", "label": "to_pc"},
        ])

    def test_change_on_one_side_replaces_the_other(self):
        old = (1, 10 * S)
        actions, _ = w.make_plan({"a": old}, {"a": (5, 50 * S)}, {"a": old})
        self.assertEqual(actions, [{"op": "upload", "path": "a", "label": "updated"}])
        actions, _ = w.make_plan({"a": (5, 50 * S)}, {"a": old}, {"a": old})
        self.assertEqual(actions, [{"op": "download", "path": "a", "size": 5, "mtime": 50 * S,
                                    "label": "updated"}])

    def test_change_on_both_sides_keeps_both(self):
        old = (1, 10 * S)
        actions, state = w.make_plan({"d/notes.txt": (2, 20 * S)}, {"d/notes.txt": (3, 30 * S)},
                                     {"d/notes.txt": old})
        self.assertEqual(actions, [
            {"op": "rename", "path": "d/notes.txt", "to": "d/notes (iPhone).txt", "label": "conflict"},
            {"op": "upload", "path": "d/notes (iPhone).txt", "label": "conflict"},
            {"op": "download", "path": "d/notes.txt", "size": 2, "mtime": 20 * S, "label": "conflict"},
        ])
        self.assertNotIn("d/notes.txt", state)

    def test_differing_files_never_synced_are_a_conflict(self):
        actions, _ = w.make_plan({"a.txt": (1, S)}, {"a.txt": (2, 9 * S)}, {})
        self.assertEqual(actions_by_op(actions)["rename"][0]["to"], "a (iPhone).txt")

    def test_conflict_name_avoids_existing_names(self):
        taken = {"a (iPhone).txt", "a (iPhone 2).txt"}
        self.assertEqual(w.conflict_name("a.txt", taken), "a (iPhone 3).txt")
        self.assertEqual(w.conflict_name("README", set()), "README (iPhone)")
        self.assertEqual(w.conflict_name("x/b.tar.gz", set()), "x/b.tar (iPhone).gz")

    def test_deleted_on_one_side_is_deleted_on_the_other(self):
        s = {"a": (1, S), "b": (2, S)}
        actions, state = w.make_plan({"a": (1, S), "b": (2, S)}, {"b": (2, S)}, s)
        self.assertEqual(actions, [{"op": "delete_on_pc", "path": "a", "label": "deleted"}])
        self.assertEqual(state, {"b": (2, S)})
        actions, _ = w.make_plan({"b": (2, S)}, {"a": (1, S), "b": (2, S)}, s)
        self.assertEqual(actions, [{"op": "delete", "path": "a", "label": "deleted"}])

    def test_an_empty_phone_deletes_nothing(self):
        s = {"a": (1, S), "b": (2, S)}
        self.assertEqual(w.make_plan({"a": (1, S), "b": (2, S)}, {}, s)[0], [])

    def test_emptying_the_pc_folder_is_passed_on(self):
        s = {"a": (1, S), "b": (2, S)}
        actions = w.make_plan({}, {"a": (1, S), "b": (2, S)}, s)[0]
        self.assertEqual(sorted((a["op"], a["path"]) for a in actions), [("delete", "a"), ("delete", "b")])

    def test_deleted_on_one_side_but_changed_on_other_is_copied_again(self):
        s = {"a": (1, S)}
        self.assertEqual(w.make_plan({"a": (2, 5 * S)}, {}, s)[0][0]["op"], "download")
        self.assertEqual(w.make_plan({}, {"a": (2, 5 * S)}, s)[0][0]["op"], "upload")

    def test_gone_from_both_sides_is_forgotten(self):
        self.assertEqual(w.make_plan({}, {}, {"a": (1, S)})[1], {})


class MoveTests(unittest.TestCase):
    def test_move_on_pc_is_repeated_on_phone(self):
        f = (3, 5 * S)
        on_pc, on_phone = w.detect_moves({"new/a.txt": f}, {"a.txt": f}, {"a.txt": f})
        self.assertEqual((on_pc, on_phone), ([("a.txt", "new/a.txt")], []))

    def test_rename_on_phone_is_repeated_on_pc(self):
        f = (3, 5 * S)
        on_pc, on_phone = w.detect_moves({"a.txt": f}, {"b.txt": f}, {"a.txt": f})
        self.assertEqual((on_pc, on_phone), ([], [("a.txt", "b.txt")]))

    def test_different_file_is_not_a_move(self):
        on_pc, on_phone = w.detect_moves({"b.txt": (4, 5 * S)}, {"a.txt": (3, 5 * S)},
                                         {"a.txt": (3, 5 * S)})
        self.assertEqual((on_pc, on_phone), ([], []))

    def test_changed_file_is_not_a_move(self):
        # gone from the PC, but the phone edited its copy meanwhile: not a plain move
        f = (3, 5 * S)
        on_pc, _ = w.detect_moves({"new/a.txt": f}, {"a.txt": (9, 9 * S)}, {"a.txt": f})
        self.assertEqual(on_pc, [])

    def test_ambiguous_moves_prefer_same_name_or_give_up(self):
        f = (3, 5 * S)
        on_pc, _ = w.detect_moves({"x/a.txt": f, "x/b.txt": f}, {"a.txt": f}, {"a.txt": f})
        self.assertEqual(on_pc, [("a.txt", "x/a.txt")])
        on_pc, _ = w.detect_moves({"x/c.txt": f, "x/d.txt": f}, {"a.txt": f}, {"a.txt": f})
        self.assertEqual(on_pc, [])


class TidyTests(unittest.TestCase):
    def test_loose_files_go_to_their_type_folder(self):
        moves = w.tidy_moves({"IMG_1.HEIC": (1, S), "Docs/x.pdf": (1, S)}, {"a.ipa": (1, S), "m.ckpt": (1, S)})
        self.assertEqual(moves, [("IMG_1.HEIC", "Photos & Videos/IMG_1.HEIC"), ("a.ipa", "Apps/a.ipa"),
                                 ("m.ckpt", "Other/m.ckpt")])

    def test_tidy_avoids_names_already_taken(self):
        moves = w.tidy_moves({"notes.txt": (1, S), "Documents/notes.txt": (2, S)}, {})
        self.assertEqual(moves, [("notes.txt", "Documents/notes 2.txt")])


class PathTests(unittest.TestCase):
    def test_accepts_normal_paths(self):
        for rel in ["a.txt", "dir/sub/a b (1).jpg", "ünïcode.pdf"]:
            self.assertEqual(w.clean_rel(rel), rel)

    def test_rejects_unsafe_or_unstorable_paths(self):
        for rel in ["", "/abs", "../x", "a/../b", "a//b", "a\\b", ".hidden", "d/.git/x",
                    "a.part", "a:b", "what?", "CON", "con.txt", "trailing.", "space ", None, 5]:
            with self.subTest(rel=rel), self.assertRaises(ValueError):
                w.clean_rel(rel)


class FolderTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.folder = w.Folder(self.root)

    def tearDown(self):
        self.tmp.cleanup()

    def test_scan_skips_hidden_and_partial_files(self):
        (self.root / "d").mkdir()
        (self.root / "d" / "a.txt").write_text("x")
        (self.root / ".wifi-state-1.json").write_text("{}")
        (self.root / "b.txt.123.part").write_text("x")
        (self.root / ".replaced" / "20260101-000000").mkdir(parents=True)
        (self.root / ".replaced" / "20260101-000000" / "c.txt").write_text("x")
        self.assertEqual(set(w.scan(self.root)), {"d/a.txt"})

    def test_internal_files_live_in_one_folder(self):
        # loose files from older versions are moved in
        (self.root / ".wifi-state-abc.json").write_text("{}")
        (self.root / ".pctransfer" / "partial").mkdir(parents=True)
        (self.root / ".replaced" / "20260101-000000").mkdir(parents=True)
        folder = w.Folder(self.root)
        self.assertEqual(sorted(p.name for p in self.root.iterdir()), [w.META_DIR])
        self.assertTrue((self.root / w.STATE_DIR / "abc.json").exists())
        self.assertTrue((self.root / w.REPLACED_DIR / "20260101-000000").is_dir())
        self.assertTrue((self.root / w.PARTIAL_DIR).is_dir())  # from the folder's pre-rename name
        self.assertEqual(folder.state_file("x").parent, self.root / w.STATE_DIR)

    def test_chosen_folder_is_saved(self):
        config = self.root / "config.json"
        self.assertIsNone(w.saved_folder(config))
        w.save_folder(Path(r"D:\Any Name\My Sync"), config)
        self.assertEqual(w.saved_folder(config), Path(r"D:\Any Name\My Sync"))

    def test_purge_removes_only_old_replaced_folders(self):
        now = datetime(2026, 12, 1, 12, 0, 0)
        old = (now - timedelta(days=31)).strftime("%Y%m%d-%H%M%S")
        new = (now - timedelta(days=2)).strftime("%Y%m%d-%H%M%S")
        for name in (old, new, "keep-me"):
            (self.root / w.REPLACED_DIR / name).mkdir(parents=True)
        self.folder.purge_replaced(now)
        left = {p.name for p in (self.root / w.REPLACED_DIR).iterdir()}
        self.assertEqual(left, {new, "keep-me"})


class ServerTests(unittest.TestCase):
    tidy = False  # most tests use files in the root; TidyServerTests covers sorting

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        base = Path(self.tmp.name)
        self.root = base / "share"
        self.synced = []
        patcher = mock.patch.object(w, "notify")
        self.notify = patcher.start()
        self.addCleanup(patcher.stop)
        self.server, _ = w.start(self.root, port=0, devices_file=base / "devices.json",
                                 advertise=False, tidy=self.tidy, config_file=base / "config.json",
                                 on_synced=lambda d, s: self.synced.append((d, s)))
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.token = None

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.tmp.cleanup()

    def call(self, method, path, body=None, data=None, headers=None):
        headers = dict(headers or {})
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(self.base + path, data=data, method=method, headers=headers)
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read()
            return resp, (json.loads(raw) if resp.headers.get("Content-Type") == "application/json" else raw)

    def pair(self):
        self.call("POST", "/api/pair/request", {"name": "Test Phone"})
        code = self.server.pairing.code
        _, reply = self.call("POST", "/api/pair/confirm",
                             {"device_id": "dev-1", "name": "Test Phone", "code": code})
        self.token = reply["token"]

    def test_info_is_open_and_reports_pairing(self):
        _, info = self.call("GET", "/api/info")
        self.assertEqual(info["version"], w.PROTOCOL_VERSION)
        self.assertFalse(info["paired"])
        self.pair()
        self.assertTrue(self.call("GET", "/api/info")[1]["paired"])

    def test_requests_need_pairing(self):
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.call("POST", "/api/sync/plan", {"files": {}})
        self.assertEqual(ctx.exception.code, 401)

    def test_pairing_code_shown_and_wrong_codes_lock_out(self):
        self.call("POST", "/api/pair/request", {"name": "Test Phone"})
        code = self.server.pairing.code
        self.assertIn(code, self.notify.call_args[0][1])
        for _ in range(w.PAIR_CODE_TRIES):
            with self.assertRaises(urllib.error.HTTPError) as ctx:
                self.call("POST", "/api/pair/confirm",
                          {"device_id": "x", "code": "wrong", "name": "x"})
            self.assertEqual(ctx.exception.code, 403)
        with self.assertRaises(urllib.error.HTTPError):
            self.call("POST", "/api/pair/confirm", {"device_id": "x", "code": code, "name": "x"})

    def test_state_follows_the_phone_folder_id(self):
        self.pair()
        (self.root / "a.txt").write_bytes(b"x")
        self.call("POST", "/api/sync/plan", {"files": {}, "folder_id": "FOLDER-1234"})
        self.assertEqual(self.server.devices.state_key("dev-1"), "FOLDER-1234")
        self.assertTrue(self.server.folder.state_file("FOLDER-1234").exists())
        self.assertFalse(self.server.folder.state_file("dev-1").exists())

    def test_wifi_waits_while_the_cable_syncs(self):
        self.pair()
        self.assertTrue(self.server.folder.claim("cable", 60))
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.call("POST", "/api/sync/plan", {"files": {}})
        self.assertEqual(ctx.exception.code, 503)
        self.assertIn("cable", json.loads(ctx.exception.read())["error"])
        self.server.folder.release("cable")
        self.call("POST", "/api/sync/plan", {"files": {}})
        self.assertFalse(self.server.folder.claim("cable", 60))  # Wi-Fi now holds it
        self.call("POST", "/api/sync/done", {"received": []})
        self.assertTrue(self.server.folder.claim("cable", 60))  # until it's done

    def test_full_sync_round_trip(self):
        self.pair()
        (self.root / "from-pc.txt").write_bytes(b"hello phone")
        pc_mtime = (self.root / "from-pc.txt").stat().st_mtime_ns

        _, plan = self.call("POST", "/api/sync/plan",
                            {"files": {"sub/from-phone.txt": [9, 7 * S], "bad:name.txt": [1, S]}})
        self.assertEqual(plan["skipped"], ["bad:name.txt"])
        ops = actions_by_op(plan["actions"])
        self.assertEqual(ops["upload"][0]["path"], "sub/from-phone.txt")
        self.assertEqual(ops["download"][0]["path"], "from-pc.txt")

        # phone -> PC
        self.call("PUT", "/api/file?path=sub/from-phone.txt", data=b"hello pc!",
                  headers={"X-Mtime-Ns": str(7 * S)})
        up = self.root / "sub" / "from-phone.txt"
        self.assertEqual(up.read_bytes(), b"hello pc!")
        self.assertEqual(up.stat().st_mtime_ns // S, 7)

        # PC -> phone
        resp, body = self.call("GET", "/api/file?path=from-pc.txt")
        self.assertEqual(body, b"hello phone")
        self.assertEqual(int(resp.headers["X-Mtime-Ns"]), pc_mtime)
        self.call("POST", "/api/sync/done", {"received": [["from-pc.txt", 11, pc_mtime]],
                                             "summary": {"to_phone": 1, "to_pc": 1}})
        self.assertEqual(self.synced, [("Test Phone", {"to_phone": 1, "to_pc": 1})])

        # nothing left to do
        both = {"from-pc.txt": [11, pc_mtime], "sub/from-phone.txt": [9, 7 * S]}
        self.assertEqual(self.call("POST", "/api/sync/plan", {"files": both})[1]["actions"], [])

        # deleted on the phone: deleted on the PC too, kept aside for 30 days
        only_one = {"sub/from-phone.txt": [9, 7 * S]}
        actions = self.call("POST", "/api/sync/plan", {"files": only_one})[1]["actions"]
        self.assertEqual(actions, [{"op": "deleted_on_pc", "path": "from-pc.txt", "label": "deleted"}])
        self.assertFalse((self.root / "from-pc.txt").exists())
        self.assertTrue(list((self.root / w.REPLACED_DIR).rglob("from-pc.txt")))
        self.assertEqual(self.call("POST", "/api/sync/plan", {"files": only_one})[1]["actions"], [])

        # deleted on the PC: the phone is asked to delete its copy
        up.unlink()
        (self.root / "keep.txt").write_bytes(b"k")  # the PC folder isn't empty
        actions = self.call("POST", "/api/sync/plan", {"files": only_one})[1]["actions"]
        self.assertIn({"op": "delete", "path": "sub/from-phone.txt", "label": "deleted"}, actions)

    def test_upload_over_existing_file_sets_old_copy_aside(self):
        self.pair()
        (self.root / "a.txt").write_bytes(b"old")
        self.call("PUT", "/api/file?path=a.txt", data=b"new", headers={"X-Mtime-Ns": str(5 * S)})
        self.assertEqual((self.root / "a.txt").read_bytes(), b"new")
        replaced = list((self.root / w.REPLACED_DIR).rglob("a.txt"))
        self.assertEqual([p.read_bytes() for p in replaced], [b"old"])

    def test_conflict_round_trip(self):
        self.pair()
        f = self.root / "notes.txt"
        f.write_bytes(b"v1")
        os.utime(f, ns=(10 * S, 10 * S))
        self.call("POST", "/api/sync/plan", {"files": {"notes.txt": [2, 10 * S]}})
        # both sides edit
        f.write_bytes(b"pc edit")
        os.utime(f, ns=(20 * S, 20 * S))
        _, plan = self.call("POST", "/api/sync/plan", {"files": {"notes.txt": [11, 30 * S]}})
        self.assertEqual([a["op"] for a in plan["actions"]], ["rename", "upload", "download"])
        self.assertTrue(all(a["label"] == "conflict" for a in plan["actions"]))
        self.call("PUT", "/api/file?path=" + urllib.request.quote("notes (iPhone).txt"),
                  data=b"phone edit", headers={"X-Mtime-Ns": str(30 * S)})
        self.assertEqual((self.root / "notes (iPhone).txt").read_bytes(), b"phone edit")
        self.assertEqual(f.read_bytes(), b"pc edit")

    def test_rename_and_delete(self):
        self.pair()
        (self.root / "a.txt").write_bytes(b"x")
        _, r = self.call("POST", "/api/rename", {"from": "a.txt", "to": "dir/b.txt"})
        self.assertTrue(r["moved"])
        self.assertTrue((self.root / "dir" / "b.txt").exists())
        self.call("POST", "/api/delete", {"path": "dir/b.txt"})
        self.assertFalse((self.root / "dir" / "b.txt").exists())
        self.assertTrue(list((self.root / w.REPLACED_DIR).rglob("b.txt")))

    def test_download_resumes_from_an_offset(self):
        self.pair()
        (self.root / "big.bin").write_bytes(b"0123456789")
        resp, body = self.call("GET", "/api/file?path=big.bin", headers={"Range": "bytes=4-"})
        self.assertEqual(resp.status, 206)
        self.assertEqual(body, b"456789")
        self.assertEqual(resp.headers["Content-Range"], "bytes 4-9/10")
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.call("GET", "/api/file?path=big.bin", headers={"Range": "bytes=10-"})
        self.assertEqual(ctx.exception.code, 416)

    def put_chunk(self, rel, data, offset, total, mtime):
        return self.call("PUT", "/api/file?path=" + rel, data=data, headers={
            "X-Mtime-Ns": str(mtime), "X-Offset": str(offset), "X-Total-Size": str(total)})[1]

    def upload_offset(self, rel, size, mtime):
        return self.call("GET", f"/api/upload?path={rel}&size={size}&mtime={mtime}")[1]["offset"]

    def test_upload_in_chunks_with_pause_and_resume(self):
        self.pair()
        data, mtime = b"abcdefghij", 9 * S
        self.assertEqual(self.upload_offset("v.mov", 10, mtime), 0)
        reply = self.put_chunk("v.mov", data[:4], 0, 10, mtime)
        self.assertEqual((reply["offset"], reply["complete"]), (4, False))
        self.assertFalse((self.root / "v.mov").exists())
        self.assertEqual(w.scan(self.root), {})  # partial uploads aren't synced files
        # paused; later the phone asks where to carry on
        self.assertEqual(self.upload_offset("v.mov", 10, mtime), 4)
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.put_chunk("v.mov", data[2:6], 2, 10, mtime)
        self.assertEqual(ctx.exception.code, 409)
        self.assertEqual(json.loads(ctx.exception.read())["offset"], 4)
        reply = self.put_chunk("v.mov", data[4:], 4, 10, mtime)
        self.assertTrue(reply["complete"])
        self.assertEqual((self.root / "v.mov").read_bytes(), data)
        self.assertEqual((self.root / "v.mov").stat().st_mtime_ns // S, 9)
        self.assertEqual(list((self.root / w.PARTIAL_DIR).iterdir()), [])
        # a newer version of the file starts its own upload
        self.assertEqual(self.upload_offset("v.mov", 10, 10 * S), 0)

    def test_empty_file_upload(self):
        self.pair()
        self.assertTrue(self.put_chunk("empty.txt", b"", 0, 0, S)["complete"])
        self.assertEqual((self.root / "empty.txt").read_bytes(), b"")

    def test_old_partials_are_purged(self):
        part = self.server.folder.partial_path("dev-1", "x.bin", 5, S)
        part.parent.mkdir(parents=True, exist_ok=True)
        part.write_bytes(b"ab")
        old = (datetime.now() - timedelta(days=8)).timestamp()
        os.utime(part, (old, old))
        self.server.folder.purge_replaced()
        self.assertFalse(part.exists())

    def synced_pair(self, rel, data=b"hello", mtime=5 * S):
        """A file that exists on both sides and was synced."""
        f = self.root / rel
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_bytes(data)
        os.utime(f, ns=(mtime, mtime))
        self.call("POST", "/api/sync/plan", {"files": {rel: [len(data), mtime]}})
        return [len(data), mtime]

    def test_folder_moved_on_pc_becomes_a_rename_on_phone(self):
        self.pair()
        meta = self.synced_pair("old/a.txt")
        (self.root / "new").mkdir()
        os.replace(self.root / "old" / "a.txt", self.root / "new" / "a.txt")
        (self.root / "old").rmdir()
        _, plan = self.call("POST", "/api/sync/plan", {"files": {"old/a.txt": meta}})
        self.assertEqual(plan["actions"], [{"op": "rename", "path": "old/a.txt", "to": "new/a.txt",
                                            "label": "moved", "prune": True}])
        # once the phone has renamed it, nothing is left to do
        _, plan = self.call("POST", "/api/sync/plan", {"files": {"new/a.txt": meta}})
        self.assertEqual(plan["actions"], [])

    def test_move_on_phone_is_done_on_pc(self):
        self.pair()
        meta = self.synced_pair("inbox/a.txt")
        _, plan = self.call("POST", "/api/sync/plan", {"files": {"done/b.txt": meta}})
        self.assertEqual(plan["actions"], [{"op": "moved_on_pc", "path": "inbox/a.txt",
                                            "to": "done/b.txt", "label": "moved"}])
        self.assertEqual((self.root / "done" / "b.txt").read_bytes(), b"hello")
        self.assertFalse((self.root / "inbox").exists())  # left empty, so removed
        _, plan = self.call("POST", "/api/sync/plan", {"files": {"done/b.txt": meta}})
        self.assertEqual(plan["actions"], [])

    def test_unsafe_paths_are_refused(self):
        self.pair()
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.call("GET", "/api/file?path=../ferry.py")
        self.assertEqual(ctx.exception.code, 400)
        with self.assertRaises(urllib.error.HTTPError):
            self.call("PUT", "/api/file?path=.hidden", data=b"x", headers={"X-Mtime-Ns": "1"})


class TidyServerTests(unittest.TestCase):
    """Root sorting switched on, as it is by default."""
    tidy = True
    setUp = ServerTests.setUp
    tearDown = ServerTests.tearDown
    call = ServerTests.call
    pair = ServerTests.pair

    def test_loose_files_are_sorted_on_both_sides(self):
        self.pair()
        (self.root / "report.pdf").write_bytes(b"pdf")
        _, plan = self.call("POST", "/api/sync/plan", {"files": {"IMG_9.HEIC": [5, 3 * S]}})
        self.assertTrue((self.root / "Documents" / "report.pdf").exists())
        self.assertFalse((self.root / "report.pdf").exists())
        ops = [(a["op"], a["path"], a.get("to")) for a in plan["actions"]]
        self.assertIn(("rename", "IMG_9.HEIC", "Photos & Videos/IMG_9.HEIC"), ops)
        self.assertIn(("upload", "Photos & Videos/IMG_9.HEIC", None), ops)
        self.assertIn(("download", "Documents/report.pdf", None), ops)


if __name__ == "__main__":
    unittest.main()
