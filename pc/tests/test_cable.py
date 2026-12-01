import os
import sys
import tempfile
import time
import unittest
from unittest import mock
from datetime import datetime, timedelta
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import apple_usb  # noqa: E402
import cable  # noqa: E402
import ferry  # noqa: E402

T0 = 1_700_000_000 * 10**9


class FakeAFC:
    """An in-memory phone file system answering the AFC calls cable.py makes."""

    def __init__(self):
        self.files = {}  # path -> [bytes, mtime_ns]
        self.dirs = {"/", "/Documents"}

    def _parent(self, path):
        return path.rsplit("/", 1)[0] or "/"

    def _missing(self):
        return apple_usb.AfcError(apple_usb.AFC_ERR_NOT_FOUND, 0)

    def makedirs(self, path):
        while path not in self.dirs:
            self.dirs.add(path)
            path = self._parent(path)

    def listdir(self, path):
        if path not in self.dirs:
            raise self._missing()
        children = [p for p in self.files.keys() | self.dirs if p != path and self._parent(p) == path]
        return [p.rsplit("/", 1)[1] for p in children]

    def stat(self, path):
        if path in self.dirs:
            return {"st_ifmt": "S_IFDIR", "st_size": 0, "st_mtime": 0}
        if path in self.files:
            data, mtime = self.files[path]
            return {"st_ifmt": "S_IFREG", "st_size": len(data), "st_mtime": mtime}
        return None

    def remove(self, path):
        if path in self.files:
            del self.files[path]
        elif path in self.dirs:
            if self.listdir(path):
                raise apple_usb.AfcError(1, 0)
            self.dirs.discard(path)
        else:
            raise self._missing()

    def remove_all(self, path):
        for p in [p for p in self.files if p == path or p.startswith(path + "/")]:
            del self.files[p]
        self.dirs = {d for d in self.dirs if d != path and not d.startswith(path + "/")}

    def rename(self, src, dst):
        if self._parent(dst) not in self.dirs:
            raise self._missing()
        self.files[dst] = self.files.pop(src)

    def set_mtime(self, path, mtime_ns):
        self.files[path][1] = mtime_ns

    def read_bytes(self, path):
        return self.files[path][0]

    def write_bytes(self, path, data):
        self.files[path] = [bytes(data), time.time_ns()]

    def upload(self, local, remote, progress=None):
        if self._parent(remote) not in self.dirs:
            raise self._missing()
        self.files[remote] = [Path(local).read_bytes(), time.time_ns()]
        if progress:
            progress(len(self.files[remote][0]))

    def download(self, remote, local, progress=None):
        Path(local).write_bytes(self.files[remote][0])
        if progress:
            progress(len(self.files[remote][0]))

    # helpers for the tests
    def put(self, rel, data, mtime):
        path = f"{cable.ROOT}/{rel}"
        self.makedirs(self._parent(path))
        self.files[path] = [data, mtime]

    def get(self, rel):
        entry = self.files.get(f"{cable.ROOT}/{rel}")
        return entry and entry[0]


class CableSyncTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.folder = ferry.Folder(self.root)
        self.afc = FakeAFC()
        self.phone = cable.PhoneFolder(self.afc)

    def tearDown(self):
        self.tmp.cleanup()

    def pc_put(self, rel, data, mtime):
        p = self.root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)
        os.utime(p, ns=(mtime, mtime))

    def sync(self):
        return cable.run_sync(self.folder, self.phone)

    def test_copies_both_ways_with_times(self):
        self.pc_put("Documents/a.txt", b"from pc", T0)
        self.afc.put("Other/b.bin", b"from phone", T0 + 10**10)
        summary = self.sync()
        self.assertEqual(self.afc.get("Documents/a.txt"), b"from pc")
        self.assertEqual(self.afc.stat(f"{cable.ROOT}/Documents/a.txt")["st_mtime"], T0)
        self.assertEqual((self.root / "Other/b.bin").read_bytes(), b"from phone")
        self.assertEqual((self.root / "Other/b.bin").stat().st_mtime_ns, T0 + 10**10)
        self.assertEqual((summary["to_phone"], summary["to_pc"], summary["failed"]), (1, 1, 0))
        self.assertFalse(cable.changed(self.sync()))  # a second sync has nothing to do

    def test_folder_id_is_kept_in_the_phone_folder(self):
        first = self.phone.folder_id()
        self.assertEqual(cable.PhoneFolder(self.afc).folder_id(), first)
        self.pc_put("Documents/a.txt", b"x", T0)
        self.sync()
        self.assertTrue(self.folder.state_file(first).exists())
        self.assertNotIn(".ferry", self.phone.scan())

    def test_deletes_are_repeated_and_kept_aside(self):
        self.pc_put("Documents/a.txt", b"x", T0)
        self.sync()
        (self.root / "Documents/a.txt").unlink()  # the PC's last file: its deletion still goes across
        summary = self.sync()
        self.assertIsNone(self.afc.get("Documents/a.txt"))
        self.assertEqual(summary["deleted"], 1)
        kept = [p for p in self.afc.files if p.startswith(f"{cable.ROOT}/.ferry/replaced/")]
        self.assertEqual(len(kept), 1)
        self.assertNotIn(f"{cable.ROOT}/Documents", self.afc.dirs)  # emptied folder pruned

    def test_phone_delete_is_repeated_on_pc(self):
        self.afc.put("Documents/a.txt", b"x", T0)
        self.sync()
        self.afc.remove(f"{cable.ROOT}/Documents/a.txt")
        self.afc.put("Documents/keep.txt", b"longer", T0)  # so the phone side isn't empty
        self.sync()
        self.assertFalse((self.root / "Documents/a.txt").exists())
        self.assertTrue(any((self.root / ferry.REPLACED_DIR).rglob("a.txt")))

    def test_moves_are_repeated(self):
        self.pc_put("Documents/a.txt", b"x", T0)
        self.sync()
        self.afc.rename(f"{cable.ROOT}/Documents/a.txt", f"{cable.ROOT}/Documents/b.txt")
        summary = self.sync()
        self.assertTrue((self.root / "Documents/b.txt").exists())
        self.assertFalse((self.root / "Documents/a.txt").exists())
        self.assertEqual(summary["moved"], 1)
        # and the other way
        (self.root / "Other").mkdir()
        os.replace(self.root / "Documents/b.txt", self.root / "Other/b.txt")
        self.sync()
        self.assertEqual(self.afc.get("Other/b.txt"), b"x")
        self.assertIsNone(self.afc.get("Documents/b.txt"))

    def test_changed_on_both_keeps_both(self):
        self.pc_put("Documents/a.txt", b"base", T0)
        self.sync()
        self.pc_put("Documents/a.txt", b"pc edit!", T0 + 100 * 10**9)
        self.afc.put("Documents/a.txt", b"phone edit", T0 + 200 * 10**9)
        summary = self.sync()
        self.assertEqual(summary["conflicts"], 1)
        for read in (lambda r: (self.root / r).read_bytes(), self.afc.get):
            self.assertEqual(read("Documents/a.txt"), b"pc edit!")
            self.assertEqual(read("Documents/a (iPhone).txt"), b"phone edit")

    def test_loose_files_are_tidied_on_the_phone(self):
        self.afc.put("photo.jpg", b"img", T0)
        self.sync()
        self.assertIsNone(self.afc.get("photo.jpg"))
        self.assertEqual(self.afc.get("Photos & Videos/photo.jpg"), b"img")
        self.assertTrue((self.root / "Photos & Videos/photo.jpg").exists())

    def test_old_replaced_files_are_purged_on_the_phone(self):
        old = (datetime.now() - timedelta(days=31)).strftime("%Y%m%d-%H%M%S")
        new = datetime.now().strftime("%Y%m%d-%H%M%S")
        for stamp in (old, new):
            self.afc.put(f".ferry/replaced/{stamp}/a.txt", b"x", T0)
        self.phone.purge_replaced()
        self.assertIsNone(self.afc.get(f".ferry/replaced/{old}/a.txt"))
        self.assertEqual(self.afc.get(f".ferry/replaced/{new}/a.txt"), b"x")

    def test_one_sync_at_a_time(self):
        self.assertTrue(self.folder.claim("wifi", 60))
        hub = mock.Mock(paused=False, cable_enabled=True)
        self.assertIsNone(cable.sync_device(self.folder, hub, 1, "udid"))  # skipped, Wi-Fi is busy
        self.folder.release("wifi")
        self.assertTrue(self.folder.claim("cable", 60))
        self.assertFalse(self.folder.claim("wifi", 60))
        self.folder.release("cable")
        self.assertTrue(self.folder.claim("wifi", 60))


if __name__ == "__main__":
    unittest.main()
