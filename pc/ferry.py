"""Ferry: keep a PC folder identical to a folder on the iPhone, over Wi-Fi or the cable.

The phone's folder is "Ferry" inside the Pages app (On My iPhone > Pages > Ferry),
so it survives the Ferry app being deleted and the PC can reach it over USB.

Wi-Fi: the PC runs a small HTTP server on the local network and announces it
with Bonjour (_ferry._tcp), so the app finds it without typing an address. The
phone starts every sync: it sends a list of its files, the PC answers with a
plan, and the phone carries it out with plain uploads and downloads.

Cable: while the iPhone is plugged in, the PC makes the same plan and carries
out both sides itself through Apple's USB driver (see cable.py); the app
doesn't need to be open, or even installed. Both ways share the same rules and
the same record of the last sync, and only one runs at a time.

Rules, per file (matched by relative path), against the version both sides had
at the last sync:
  * same on both sides                         -> nothing to do
  * changed on one side only                   -> that version replaces the other
  * changed on both (or differs, never synced) -> both kept; the iPhone's copy
                                                  is renamed "name (iPhone).ext"
  * on one side only, never synced             -> copied to the other side
  * on one side only, synced before, unchanged -> deleted on the other side,
                                                  so deleted here too
  * on one side only, synced before, changed   -> copied again (edits beat deletes)

Deleted and replaced files aren't lost: they go to a hidden folder on that side
for 30 days. If the phone's folder is completely empty, its deletions aren't
passed on, so a folder the app can't read can't empty the PC. (Emptying the PC
folder is passed on: its record of the last sync lives inside it, so a missing
or new folder has none.)

Moves and renames are repeated on the other side: a synced file that vanished
from one place while a file of the same size and modification time appeared
elsewhere on the same side is treated as moved, not deleted and re-added.

Everything the server keeps for itself (sync state, replaced and deleted files,
unfinished uploads) lives in one hidden ".ferry" folder in the root.

The root stays tidy: a file that lands directly in it, on either side, is moved
into a folder for its type ("Photos & Videos", "Documents", "Apps" or "Other",
the same groups the app filters by). --keep-root turns this off.

Transfers can be paused and resumed: downloads honour "Range: bytes=N-", and
uploads arrive in chunks (X-Offset / X-Total-Size) collected in
".ferry/partial" until the file is complete.

Only paired phones can use the server: the app asks to pair, the PC shows a
6-digit code in a notification, and the app trades that code for a token.

Usage:
    python ferry.py FOLDER --install    sync FOLDER, now and at every login
    python ferry.py --uninstall         stop it and remove from login
    python ferry.py [FOLDER]            run in this window
    python ferry.py [FOLDER] --once     sync once over the cable and exit
    python ferry.py --where             show the folder being synced

FOLDER can be any folder, with any name. Giving it saves it as the synced
folder (in ferry-config.json); without it, the saved one is used. To change
it, run --install again with the new folder. Its sync records live inside it
(.ferry), so the folder can also be renamed or moved and pointed to again.

Pairings are kept in ferry-devices.json and activity in ferry.log, both next
to this script.
"""

import argparse
import ctypes
import hashlib
import hmac
import json
import re
import logging
import os
import secrets
import shutil
import socket
import subprocess
import sys
import threading
import time
from datetime import datetime, timedelta
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path, PurePosixPath
from urllib.parse import parse_qs, urlparse

from hub import Hub
from winnotify import notify

HERE = Path(__file__).resolve().parent
SERVICE_TYPE = "_ferry._tcp"
DEFAULT_PORT = 8765
PROTOCOL_VERSION = 1
DEVICES_FILE = HERE / "ferry-devices.json"
CONFIG_FILE = HERE / "ferry-config.json"
# where the tray app finds the running server (its port), while it runs
RUN_FILE = HERE / "ferry-run.json"
OLD_DEVICES_FILE = HERE / "wifi-devices.json"  # before the rename to Ferry
# the server's own files, kept together in one hidden folder so the root stays clean
META_DIR = ".ferry"
OLD_META_DIRS = (".pctransfer",)  # before the rename to Ferry
STATE_DIR = f"{META_DIR}/state"
REPLACED_DIR = f"{META_DIR}/replaced"
PARTIAL_DIR = f"{META_DIR}/partial"
KEEP_PARTIAL = timedelta(days=7)
KEEP_REPLACED = timedelta(days=30)
MTIME_SLACK_NS = 2 * 10**9
PAIR_CODE_SECONDS = 120
PAIR_CODE_TRIES = 5
CHUNK = 1 << 20
# a Wi-Fi sync counts as running until this long after its last request
WIFI_IDLE_SECONDS = 120
BUSY_CABLE = "the iPhone is syncing over the cable right now; try again when it's done"
PAUSED = "syncing is paused on the PC"

log = logging.getLogger("wifi")


# --------------------------------------------------------------------------- paths

def skip_name(name):
    return name.startswith(".") or name.endswith(".part")


WINDOWS_BAD_CHARS = set('<>:"\\|?*') | {chr(c) for c in range(32)}
WINDOWS_RESERVED = {"CON", "PRN", "AUX", "NUL"} | {f"{d}{i}" for d in ("COM", "LPT") for i in range(1, 10)}


def _bad_part(part):
    return (part in ("", ".", "..") or skip_name(part) or part != part.rstrip(". ")
            or any(c in WINDOWS_BAD_CHARS for c in part)
            or part.split(".")[0].upper() in WINDOWS_RESERVED)


def clean_rel(rel):
    """Validate a relative path from the phone; return it or raise ValueError.

    Rejects anything that could leave the folder, hidden names, and names Windows can't store.
    """
    if not isinstance(rel, str) or not rel or rel.startswith("/") or len(rel) > 1000:
        raise ValueError(f"bad path: {rel!r}")
    if any(_bad_part(p) for p in rel.split("/")):
        raise ValueError(f"bad path: {rel!r}")
    return rel


def scan(root: Path):
    """{relative path: (size, mtime_ns)} for every synced file under root."""
    files = {}
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if not skip_name(d)]
        for name in filenames:
            if skip_name(name):
                continue
            p = Path(dirpath) / name
            try:
                st = p.stat()
            except OSError:
                continue
            files[p.relative_to(root).as_posix()] = (st.st_size, st.st_mtime_ns)
    return files


# --------------------------------------------------------------------------- plan

def same(a, b):
    return a is not None and b is not None and a[0] == b[0] and abs(a[1] - b[1]) <= MTIME_SLACK_NS


def conflict_name(rel, taken):
    """'dir/notes.txt' -> 'dir/notes (iPhone).txt', or '(iPhone 2)' and so on if taken."""
    p = PurePosixPath(rel)
    suffix = "".join(p.suffixes[-1:])
    stem = p.name[: len(p.name) - len(suffix)] if suffix else p.name
    n = 1
    while True:
        label = "iPhone" if n == 1 else f"iPhone {n}"
        candidate = str(p.with_name(f"{stem} ({label}){suffix}"))
        if candidate not in taken:
            return candidate
        n += 1


def make_plan(pc, phone, state):
    """Decide what moves where.

    pc, phone: {rel: (size, mtime_ns)}; state: {rel: (size, mtime_ns)} as of the last sync.
    Returns (actions, new_state). Each action is a dict with "op":
      upload   path              phone -> PC
      download path, size, mtime PC -> phone
      rename   path, to          phone renames its copy first (always followed by an upload of `to`)
      delete   path              phone deletes its copy (deleted on the PC)
      delete_on_pc path          the PC deletes its copy (deleted on the phone)
    and "label": to_pc | to_phone | updated | conflict | deleted.
    """
    actions, new_state = [], dict(state)
    taken = set(pc) | set(phone)
    # A phone folder with no files at all is more likely unreadable or swapped than emptied on
    # purpose, so its deletions aren't passed on. The PC's are: the record of the last sync lives
    # inside the PC folder, so an empty stand-in for it has no record and can't delete anything.
    pc_can_delete, phone_can_delete = True, bool(phone) or not state
    for rel in sorted(set(pc) | set(phone) | set(state)):
        l, r, s = pc.get(rel), phone.get(rel), state.get(rel)
        if l and r:
            if same(l, r):
                new_state[rel] = l
            elif same(l, s):
                actions.append({"op": "upload", "path": rel, "label": "updated"})
            elif same(r, s):
                actions.append({"op": "download", "path": rel, "size": l[0], "mtime": l[1],
                                "label": "updated"})
            else:
                to = conflict_name(rel, taken)
                taken.add(to)
                actions.append({"op": "rename", "path": rel, "to": to, "label": "conflict"})
                actions.append({"op": "upload", "path": to, "label": "conflict"})
                actions.append({"op": "download", "path": rel, "size": l[0], "mtime": l[1],
                                "label": "conflict"})
                new_state.pop(rel, None)
        elif l:
            if not same(l, s):
                actions.append({"op": "download", "path": rel, "size": l[0], "mtime": l[1],
                                "label": "to_phone"})
            elif phone_can_delete:
                actions.append({"op": "delete_on_pc", "path": rel, "label": "deleted"})
                new_state.pop(rel, None)
        elif r:
            if not same(r, s):
                actions.append({"op": "upload", "path": rel, "label": "to_pc"})
            elif pc_can_delete:
                actions.append({"op": "delete", "path": rel, "label": "deleted"})
                new_state.pop(rel, None)
        else:
            new_state.pop(rel, None)
    return actions, new_state


def _match_moves(gone, new, before, after):
    """Pair vanished paths with new ones of the same size and mtime.

    gone/new: iterables of paths; before[old] and after[new] give (size, mtime).
    A vanished file only matches when exactly one new file fits (or, among
    several, exactly one with the same file name), and each new file is used once.
    """
    new = sorted(new)
    used, moves = set(), []
    for old in sorted(gone):
        fits = [n for n in new if n not in used and same(before[old], after[n])]
        if len(fits) > 1:
            fits = [n for n in fits if PurePosixPath(n).name == PurePosixPath(old).name]
        if len(fits) == 1:
            used.add(fits[0])
            moves.append((old, fits[0]))
    return moves


TIDY_FOLDERS = {
    "Photos & Videos": {
        "jpg", "jpeg", "png", "heic", "heif", "gif", "webp", "tif", "tiff", "bmp", "dng", "raw",
        "cr2", "cr3", "nef", "arw", "svg", "mov", "mp4", "m4v", "avi", "mkv", "webm", "3gp",
        "mts", "mp3", "m4a", "wav", "aac", "flac", "aiff", "ogg",
    },
    "Documents": {
        "pdf", "txt", "md", "rtf", "doc", "docx", "pages", "numbers", "key", "xls", "xlsx", "csv",
        "ppt", "pptx", "epub", "json", "xml", "html", "htm", "log", "odt", "ods", "odp",
    },
    "Apps": {"ipa", "apk", "exe", "msi", "dmg", "appx", "msix"},
}
OTHER_FOLDER = "Other"


def tidy_folder(name):
    """The folder a loose file of this name belongs in."""
    ext = PurePosixPath(name).suffix.lower().lstrip(".")
    for folder, exts in TIDY_FOLDERS.items():
        if ext in exts:
            return folder
    return OTHER_FOLDER


def free_name(rel, taken):
    """'dir/a.txt' -> 'dir/a 2.txt' and so on until the name isn't taken."""
    if rel not in taken:
        return rel
    p = PurePosixPath(rel)
    suffix = "".join(p.suffixes[-1:])
    stem = p.name[: len(p.name) - len(suffix)] if suffix else p.name
    n = 2
    while True:
        candidate = str(p.with_name(f"{stem} {n}{suffix}"))
        if candidate not in taken:
            return candidate
        n += 1


def tidy_moves(pc, phone):
    """Moves that put every file sitting directly in the root into its type folder."""
    taken = set(pc) | set(phone)
    moves = []
    for rel in sorted(set(pc) | set(phone)):
        if "/" in rel:
            continue
        target = free_name(f"{tidy_folder(rel)}/{rel}", taken)
        taken.add(target)
        moves.append((rel, target))
    return moves


def detect_moves(pc, phone, state):
    """Find files moved or renamed on one side since the last sync.

    Returns (moved_on_pc, moved_on_phone), each a list of (old, new) paths that
    the other side should repeat.
    """
    pc_gone = [p for p, s in state.items() if p not in pc and same(phone.get(p), s)]
    pc_new = [p for p in pc if p not in state and p not in phone]
    phone_gone = [p for p, s in state.items() if p not in phone and same(pc.get(p), s)]
    phone_new = [p for p in phone if p not in state and p not in pc]
    return (_match_moves(pc_gone, pc_new, state, pc),
            _match_moves(phone_gone, phone_new, state, phone))


# --------------------------------------------------------------------------- storage

def _read_json(path: Path, default):
    try:
        return json.loads(path.read_text("utf-8"))
    except (OSError, ValueError):
        return default


def _write_json(path: Path, data):
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(data, indent=1, sort_keys=True), "utf-8")
    tmp.replace(path)


def _hash(token):
    return hashlib.sha256(token.encode()).hexdigest()


class Devices:
    """Paired phones, stored as token hashes."""

    def __init__(self, path: Path):
        if path == DEVICES_FILE and not path.exists() and OLD_DEVICES_FILE.exists():
            os.replace(OLD_DEVICES_FILE, path)  # keep pairings from before the rename
        self.path = path
        self.lock = threading.Lock()
        self.data = _read_json(path, {}).get("devices", {})

    def add(self, device_id, name):
        token = secrets.token_urlsafe(32)
        with self.lock:
            self.data[device_id] = {"name": name, "token_sha256": _hash(token),
                                    "paired": datetime.now().isoformat(timespec="seconds")}
            _write_json(self.path, {"devices": self.data})
        return token

    def set_folder(self, device_id, folder_id):
        """Remember which phone folder this app syncs, so its state is shared with the cable."""
        with self.lock:
            info = self.data.get(device_id)
            if info is not None and info.get("folder_id") != folder_id:
                info["folder_id"] = folder_id
                _write_json(self.path, {"devices": self.data})

    def folder_of(self, device_id):
        with self.lock:
            return (self.data.get(device_id) or {}).get("folder_id")

    def listing(self):
        """Paired phones, for the tray app."""
        with self.lock:
            return [{"id": device_id, "name": info.get("name", "iPhone"), "paired": info.get("paired"),
                     "folder_id": info.get("folder_id")}
                    for device_id, info in self.data.items()]

    def forget(self, device_id):
        with self.lock:
            if self.data.pop(device_id, None) is not None:
                _write_json(self.path, {"devices": self.data})
                return True
            return False

    def state_key(self, device_id):
        """The phone folder's id once the app has reported it; older apps use their device id."""
        with self.lock:
            return (self.data.get(device_id) or {}).get("folder_id") or device_id

    def check(self, token):
        """Return (device_id, name) for a valid token, else None."""
        if not token:
            return None
        h = _hash(token)
        with self.lock:
            for device_id, info in self.data.items():
                if hmac.compare_digest(info.get("token_sha256", ""), h):
                    return device_id, info.get("name", "iPhone")
        return None


def _merge_into(src: Path, dst: Path):
    """Move everything in src into dst (keeping what dst already has), then remove src."""
    dst.mkdir(parents=True, exist_ok=True)
    for child in src.iterdir():
        target = dst / child.name
        if child.is_dir() and target.is_dir():
            _merge_into(child, target)
        elif not target.exists():
            os.replace(child, target)
    shutil.rmtree(src, ignore_errors=True)


class Folder:
    """The synced PC folder plus the per-phone sync state kept inside it."""

    def __init__(self, root: Path):
        self.root = root
        self.lock = threading.RLock()
        self._part_locks = {}
        self.busy = None  # ("wifi" or "cable", monotonic time it lapses)
        root.mkdir(parents=True, exist_ok=True)
        self._make_meta_dir()

    def _make_meta_dir(self):
        """Create the hidden folder for the server's own files, moving in any older loose ones."""
        meta = self.root / META_DIR
        for old in OLD_META_DIRS:
            if (self.root / old).is_dir():
                _merge_into(self.root / old, meta)
        (self.root / STATE_DIR).mkdir(parents=True, exist_ok=True)
        if sys.platform == "win32":
            ctypes.windll.kernel32.SetFileAttributesW(str(meta), 0x2)  # FILE_ATTRIBUTE_HIDDEN
        for old in self.root.glob(".wifi-state-*.json"):
            key = old.name[len(".wifi-state-"):]
            target = self.root / STATE_DIR / key
            if not target.exists():
                os.replace(old, target)
        for old_name, new in ((".replaced", REPLACED_DIR), (".partial", PARTIAL_DIR)):
            old = self.root / old_name
            if old.is_dir() and not (self.root / new).exists():
                os.replace(old, self.root / new)

    def claim(self, who, seconds):
        """Mark a sync over `who` ("wifi" or "cable") as running for `seconds` more.

        Returns False while the other one is running: only one syncs at a time.
        """
        with self.lock:
            now = time.monotonic()
            if self.busy and self.busy[0] != who and self.busy[1] > now:
                return False
            self.busy = (who, now + seconds)
            return True

    def release(self, who):
        with self.lock:
            if self.busy and self.busy[0] == who:
                self.busy = None

    def state_file(self, device_id):
        return self.root / STATE_DIR / f"{_hash(device_id)[:12]}.json"

    def load_state(self, device_id):
        raw = _read_json(self.state_file(device_id), {})
        return {k: tuple(v) for k, v in raw.items()}

    def save_state(self, device_id, state):
        _write_json(self.state_file(device_id), state)

    def update_state(self, device_id, changes):
        """Apply {rel: (size, mtime) or None} to the stored state."""
        with self.lock:
            state = self.load_state(device_id)
            for rel, value in changes.items():
                if value is None:
                    state.pop(rel, None)
                else:
                    state[rel] = tuple(value)
            self.save_state(device_id, state)

    def path(self, rel):
        return self.root / clean_rel(rel)

    def set_aside(self, rel):
        """Move an existing file into .ferry/replaced/<timestamp>/ so it can be recovered."""
        src = self.path(rel)
        if not src.is_file():
            return
        dest = self.root / REPLACED_DIR / datetime.now().strftime("%Y%m%d-%H%M%S") / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        if dest.exists():
            dest = dest.with_name(f"{dest.stem}-{secrets.token_hex(3)}{dest.suffix}")
        os.replace(src, dest)

    def move(self, src_rel, dst_rel):
        """Move a file within the folder; drop folders it leaves empty. Returns True if moved."""
        src, dst = self.path(src_rel), self.path(dst_rel)
        if not src.is_file() or dst.exists():
            return False
        dst.parent.mkdir(parents=True, exist_ok=True)
        os.replace(src, dst)
        self.prune_empty_parents(src_rel)
        return True

    def prune_empty_parents(self, rel):
        """Remove the folders above `rel` that are now empty."""
        parent = self.path(rel).parent
        while parent != self.root:
            try:
                parent.rmdir()  # only succeeds when empty
            except OSError:
                break
            parent = parent.parent

    def partial_path(self, device_id, rel, size, mtime):
        """Where the chunks of one upload (this file, this version, this phone) collect."""
        key = _hash(f"{device_id}|{rel}|{size}|{mtime}")[:24]
        return self.root / PARTIAL_DIR / key

    def part_lock(self, part: Path):
        with self.lock:
            return self._part_locks.setdefault(part.name, threading.Lock())

    def purge_partials(self, now=None):
        base = self.root / PARTIAL_DIR
        if not base.is_dir():
            return
        cutoff = ((now or datetime.now()) - KEEP_PARTIAL).timestamp()
        for entry in base.iterdir():
            try:
                if entry.stat().st_mtime < cutoff:
                    entry.unlink()
            except OSError:
                pass

    def purge_replaced(self, now=None):
        self.purge_partials(now)
        base = self.root / REPLACED_DIR
        if not base.is_dir():
            return
        cutoff = (now or datetime.now()) - KEEP_REPLACED
        for entry in base.iterdir():
            try:
                stamp = datetime.strptime(entry.name, "%Y%m%d-%H%M%S")
            except ValueError:
                continue
            if stamp < cutoff:
                shutil.rmtree(entry, ignore_errors=True)


def plan_sync(folder: Folder, key, phone, tidy=True):
    """Plan a sync of the PC folder with the phone's files, doing the PC's part at once.

    phone: {rel: (size, mtime_ns)}; key: whose sync state to use (the phone folder's id).
    Tidies the root, repeats the phone's moves and deletions here and saves the
    new state. Returns the actions left for the phone side, in order:
      rename   path, to, prune     move the phone's copy (a move, a tidy or a conflict)
      delete   path                delete the phone's copy
      upload   path                phone -> PC (the PC records it when it arrives)
      download path, size, mtime   PC -> phone (recorded once the phone confirms)
    plus moved_on_pc / deleted_on_pc, which only report what the PC did.
    """
    moves = []
    with folder.lock:
        folder.purge_replaced()
        pc, state = scan(folder.root), folder.load_state(key)
        # keep the root free of loose files, on both sides
        for old, new in (tidy_moves(pc, phone) if tidy else []):
            if old in pc:
                if not folder.move(old, new):
                    continue
                pc[new] = pc.pop(old)
                log.info("tidied %s -> %s", old, new)
            if old in phone:
                phone[new] = phone.pop(old)
                moves.append({"op": "rename", "path": old, "to": new, "label": "moved", "prune": False})
            if old in state:
                state[new] = state.pop(old)
        moved_on_pc, moved_on_phone = detect_moves(pc, phone, state)
        # repeat the phone's moves here
        for old, new in moved_on_phone:
            if folder.move(old, new):
                state[new] = state.pop(old)
                pc[new] = pc.pop(old)
                moves.append({"op": "moved_on_pc", "path": old, "to": new, "label": "moved"})
                log.info("moved %s -> %s (as on the phone)", old, new)
        # and ask the phone to repeat the PC's
        for old, new in moved_on_pc:
            state[new] = state.pop(old)
            phone[new] = phone.pop(old)
            prune = not folder.path(old).parent.exists()
            moves.append({"op": "rename", "path": old, "to": new, "label": "moved", "prune": prune})
        actions, new_state = make_plan(pc, phone, state)
        for action in actions:
            if action["op"] == "delete_on_pc":
                folder.set_aside(action["path"])
                folder.prune_empty_parents(action["path"])
                action["op"] = "deleted_on_pc"
                log.info("deleted %s (as on the phone)", action["path"])
        folder.save_state(key, new_state)
    return moves + actions


def summarize(actions, failed=0):
    """Counts for the 'synced' notification, from a plan's actions."""
    counts = {"to_phone": 0, "to_pc": 0, "updated": 0, "conflicts": 0, "moved": 0, "deleted": 0}
    for a in actions:
        label = a.get("label")
        if label == "conflict":
            counts["conflicts"] += a["op"] == "rename"
        elif label in counts:
            counts[label] += 1
    counts["failed"] = failed
    return counts


# --------------------------------------------------------------------------- server

class Pairing:
    """One short-lived 6-digit code at a time, shown on the PC."""

    def __init__(self):
        self.lock = threading.Lock()
        self.code = None
        self.phone = None
        self.expires = 0.0
        self.tries = 0

    def showing(self):
        """The code on show, for the tray app, or None."""
        with self.lock:
            left = self.expires - time.monotonic()
            if not self.code or left <= 0:
                return None
            return {"phone": self.phone, "code": self.code, "expires_in": int(left)}

    def new_code(self, phone=None):
        with self.lock:
            self.phone = phone
            self.code = f"{secrets.randbelow(10**6):06d}"
            self.expires = time.monotonic() + PAIR_CODE_SECONDS
            self.tries = 0
            return self.code

    def take(self, code):
        with self.lock:
            if not self.code or time.monotonic() > self.expires:
                return False
            self.tries += 1
            ok = hmac.compare_digest(self.code, str(code))
            if ok or self.tries >= PAIR_CODE_TRIES:
                self.code = None
            return ok


class SyncServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = False

    def __init__(self, address, folder: Folder, devices: Devices, name, on_synced=None, tidy=True, hub=None):
        super().__init__(address, Handler)
        self.tidy = tidy
        self.folder = folder
        self.devices = devices
        self.pc_name = name
        self.pairing = Pairing()
        self.hub = hub or Hub(folder.root, folder.root / META_DIR / "settings.json", scan, notify)
        self.on_synced = on_synced or (lambda device, summary: None)
        self.on_folder_changed = lambda: None


class HttpError(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status


class Handler(BaseHTTPRequestHandler):
    server: SyncServer
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        log.debug("%s %s", self.address_string(), fmt % args)

    # ---- plumbing

    def _send_json(self, obj, status=HTTPStatus.OK):
        body = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _read_body(self, limit=64 << 20):
        length = int(self.headers.get("Content-Length") or 0)
        if length > limit:
            raise HttpError(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, "request too large")
        return self.rfile.read(length) if length else b""

    def _json_body(self):
        try:
            data = json.loads(self._read_body() or b"{}")
        except ValueError:
            raise HttpError(HTTPStatus.BAD_REQUEST, "invalid JSON")
        if not isinstance(data, dict):
            raise HttpError(HTTPStatus.BAD_REQUEST, "expected a JSON object")
        return data

    def _auth(self):
        header = self.headers.get("Authorization", "")
        token = header[7:] if header.startswith("Bearer ") else ""
        who = self.server.devices.check(token)
        if not who:
            raise HttpError(HTTPStatus.UNAUTHORIZED, "not paired")
        device_id, name = who
        name = self.server.hub.phone_name(self.server.devices.folder_of(device_id), name)
        self.server.hub.seen_wifi(device_id, name)
        return device_id, name

    def _local(self):
        """The tray app's requests: only from this PC, and never from a web page (custom header)."""
        if self.client_address[0] not in ("127.0.0.1", "::1") or self.headers.get("X-Ferry-Local") != "1":
            raise HttpError(HTTPStatus.FORBIDDEN, "only for the Ferry app on this PC")

    def _key(self, device_id):
        return self.server.devices.state_key(device_id)

    def _claim(self):
        """Keep this Wi-Fi sync marked as running; refuse while the cable is syncing."""
        if self.server.hub.paused:
            raise HttpError(HTTPStatus.SERVICE_UNAVAILABLE, PAUSED)
        if not self.server.folder.claim("wifi", WIFI_IDLE_SECONDS):
            raise HttpError(HTTPStatus.SERVICE_UNAVAILABLE, BUSY_CABLE)

    def _query_int(self, name):
        values = parse_qs(urlparse(self.path).query).get(name)
        try:
            return int(values[0])
        except (TypeError, ValueError, IndexError):
            raise HttpError(HTTPStatus.BAD_REQUEST, f"missing {name}")

    def _query_path(self):
        values = parse_qs(urlparse(self.path).query).get("path")
        try:
            return clean_rel(values[0] if values else "")
        except ValueError as exc:
            raise HttpError(HTTPStatus.BAD_REQUEST, str(exc))

    def _dispatch(self, routes):
        route = urlparse(self.path).path
        handler = routes.get(route)
        try:
            if not handler:
                raise HttpError(HTTPStatus.NOT_FOUND, "no such endpoint")
            handler()
        except HttpError as exc:
            self.close_connection = True
            self._send_json({"error": str(exc)}, exc.status)
        except (ConnectionError, TimeoutError):
            self.close_connection = True
        except Exception as exc:  # report, don't kill the server
            log.exception("request failed: %s", route)
            self.close_connection = True
            try:
                self._send_json({"error": str(exc)}, HTTPStatus.INTERNAL_SERVER_ERROR)
            except OSError:
                pass

    def do_GET(self):
        self._dispatch({"/api/info": self.info, "/api/file": self.get_file,
                        "/api/upload": self.upload_status,
                        "/local/status": self.local_status, "/local/history": self.local_history})

    def do_POST(self):
        self._dispatch({
            "/local/settings": self.local_settings,
            "/local/forget": self.local_forget,
            "/local/folder": self.local_folder,
            "/api/pair/request": self.pair_request,
            "/api/pair/confirm": self.pair_confirm,
            "/api/sync/plan": self.plan,
            "/api/sync/done": self.done,
            "/api/rename": self.rename,
            "/api/delete": self.delete,
        })

    def do_PUT(self):
        self._dispatch({"/api/file": self.put_file})

    # ---- endpoints

    def info(self):
        paired = self.server.devices.check(
            self.headers.get("Authorization", "")[7:]) is not None
        self._send_json({"name": self.server.pc_name, "version": PROTOCOL_VERSION,
                         "paired": paired})

    def pair_request(self):
        body = self._json_body()
        code = self.server.pairing.new_code()
        phone = str(body.get("name") or "An iPhone")[:60]
        self.server.pairing.phone = phone
        log.info("pairing requested by %s", phone)
        notify("Pair with Ferry", f"{phone} wants to sync. Code: {code}")
        self._send_json({"ok": True})

    def pair_confirm(self):
        body = self._json_body()
        device_id = str(body.get("device_id") or "")[:100]
        name = str(body.get("name") or "iPhone")[:60]
        if not device_id:
            raise HttpError(HTTPStatus.BAD_REQUEST, "missing device_id")
        if not self.server.pairing.take(body.get("code", "")):
            raise HttpError(HTTPStatus.FORBIDDEN, "wrong or expired code")
        token = self.server.devices.add(device_id, name)
        log.info("paired with %s", name)
        self._send_json({"token": token, "name": self.server.pc_name})

    def plan(self):
        device_id, name = self._auth()
        body = self._json_body()
        files = body.get("files")
        if not isinstance(files, dict):
            raise HttpError(HTTPStatus.BAD_REQUEST, "missing files")
        folder_id = body.get("folder_id")
        if isinstance(folder_id, str) and re.fullmatch(r"[0-9A-Za-z-]{8,64}", folder_id):
            self.server.devices.set_folder(device_id, folder_id)
        phone, skipped = {}, []
        for rel, value in files.items():
            try:
                phone[clean_rel(rel)] = (int(value[0]), int(value[1]))
            except (ValueError, TypeError, IndexError):
                skipped.append(rel)
        self._claim()
        actions = plan_sync(self.server.folder, self._key(device_id), phone, self.server.tidy)
        self.server.hub.wifi_planned(device_id, name, actions, phone)
        self._send_json({"actions": actions, "skipped": skipped})

    def get_file(self):
        self._auth()
        self._claim()
        rel = self._query_path()
        p = self.server.folder.path(rel)
        try:
            f = open(p, "rb")
        except OSError:
            raise HttpError(HTTPStatus.NOT_FOUND, "no such file")
        with f:
            st = os.fstat(f.fileno())
            size, start = st.st_size, 0
            m = re.fullmatch(r"bytes=(\d+)-", (self.headers.get("Range") or "").strip())
            if m:
                start = int(m.group(1))
                if start >= size and size > 0:
                    self.send_response(HTTPStatus.REQUESTED_RANGE_NOT_SATISFIABLE)
                    self.send_header("Content-Range", f"bytes */{size}")
                    self.send_header("Content-Length", "0")
                    self.send_header("X-Mtime-Ns", str(st.st_mtime_ns))
                    self.end_headers()
                    return
            if start:
                self.send_response(HTTPStatus.PARTIAL_CONTENT)
                self.send_header("Content-Range", f"bytes {start}-{size - 1}/{size}")
                f.seek(start)
            else:
                self.send_response(HTTPStatus.OK)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(size - start))
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("X-Mtime-Ns", str(st.st_mtime_ns))
            self.end_headers()
            sent = start
            while chunk := f.read(CHUNK):
                self.wfile.write(chunk)
                sent += len(chunk)
                self.server.hub.progress(rel, sent)

    def upload_status(self):
        """How much of an upload the PC already has, so a paused upload can carry on."""
        device_id, _ = self._auth()
        rel = self._query_path()
        part = self.server.folder.partial_path(device_id, rel, self._query_int("size"),
                                               self._query_int("mtime"))
        try:
            offset = part.stat().st_size
        except OSError:
            offset = 0
        self._send_json({"offset": offset})

    def put_file(self):
        """Receive a whole file, or one chunk of it (X-Offset, X-Total-Size)."""
        device_id, _ = self._auth()
        rel = self._query_path()
        try:
            mtime = int(self.headers.get("X-Mtime-Ns", ""))
            length = int(self.headers.get("Content-Length", ""))
            total = int(self.headers.get("X-Total-Size") or length)
            offset = int(self.headers.get("X-Offset") or 0)
        except ValueError:
            raise HttpError(HTTPStatus.BAD_REQUEST, "missing X-Mtime-Ns or Content-Length")
        if offset < 0 or length < 0 or offset + length > total:
            raise HttpError(HTTPStatus.BAD_REQUEST, "chunk doesn't fit the file")
        self._claim()
        folder = self.server.folder
        dest = folder.path(rel)
        part = folder.partial_path(device_id, rel, total, mtime)
        part.parent.mkdir(parents=True, exist_ok=True)
        with folder.part_lock(part):
            have = part.stat().st_size if part.exists() else 0
            if have != offset:
                self.close_connection = True
                self._send_json({"error": "offset mismatch", "offset": have}, HTTPStatus.CONFLICT)
                return
            remaining = length
            with open(part, "ab") as out:
                while remaining:
                    chunk = self.rfile.read(min(CHUNK, remaining))
                    if not chunk:
                        raise ConnectionError("upload cut short")
                    out.write(chunk)
                    remaining -= len(chunk)
            have = offset + length
            self.server.hub.progress(rel, have)
            complete = have == total
            if complete:
                os.utime(part, ns=(mtime, mtime))
                dest.parent.mkdir(parents=True, exist_ok=True)
                with folder.lock:
                    folder.set_aside(rel)
                    os.replace(part, dest)
                    folder.update_state(self._key(device_id), {rel: (total, mtime)})
                self.server.hub.wifi_received(device_id, rel)
                log.info("<- %s", rel)
        self._send_json({"ok": True, "offset": have, "complete": complete})

    def done(self):
        device_id, name = self._auth()
        body = self._json_body()
        changes = {}
        for item in body.get("received") or []:
            try:
                changes[clean_rel(item[0])] = (int(item[1]), int(item[2]))
            except (ValueError, TypeError, IndexError):
                raise HttpError(HTTPStatus.BAD_REQUEST, "bad received entry")
        if changes:
            self.server.folder.update_state(self._key(device_id), changes)
            for rel in changes:
                log.info("-> %s", rel)
        self.server.folder.release("wifi")
        summary = body.get("summary") or {}
        self.server.hub.wifi_done(device_id, list(changes), summary)
        self.server.hub.forget_stats()
        self.server.on_synced(name, summary)
        self._send_json({"ok": True})

    def rename(self):
        device_id, _ = self._auth()
        body = self._json_body()
        try:
            src_rel, dst_rel = clean_rel(body.get("from")), clean_rel(body.get("to"))
        except ValueError as exc:
            raise HttpError(HTTPStatus.BAD_REQUEST, str(exc))
        folder = self.server.folder
        with folder.lock:
            moved = folder.move(src_rel, dst_rel)
            if moved:
                key = self._key(device_id)
                state = folder.load_state(key)
                if src_rel in state:
                    state[dst_rel] = state.pop(src_rel)
                    folder.save_state(key, state)
                log.info("renamed %s -> %s", src_rel, dst_rel)
        self._send_json({"ok": True, "moved": moved})

    def delete(self):
        device_id, _ = self._auth()
        body = self._json_body()
        try:
            rel = clean_rel(body.get("path"))
        except ValueError as exc:
            raise HttpError(HTTPStatus.BAD_REQUEST, str(exc))
        folder = self.server.folder
        with folder.lock:
            folder.set_aside(rel)
            folder.update_state(self._key(device_id), {rel: None})
        log.info("set aside %s", rel)
        self._send_json({"ok": True})


    # ---- the tray app on this PC

    def local_status(self):
        self._local()
        server = self.server
        self._send_json(server.hub.status(server.pairing.showing(), server.devices.listing()))

    def local_history(self):
        self._local()
        try:
            limit = max(1, min(200, self._query_int("limit")))
        except HttpError:
            limit = 50
        self._send_json({"history": self.server.hub.history(limit)})

    def local_settings(self):
        self._local()
        body = self._json_body()
        try:
            self.server.hub.change(paused=body.get("paused"), notifications=body.get("notifications"),
                                   cable=body.get("cable"))
        except ValueError as exc:
            raise HttpError(HTTPStatus.BAD_REQUEST, str(exc))
        log.info("settings: %s", self.server.hub.settings())
        self._send_json(self.server.hub.settings())

    def local_forget(self):
        self._local()
        device_id = str(self._json_body().get("device_id") or "")
        if not self.server.devices.forget(device_id):
            raise HttpError(HTTPStatus.NOT_FOUND, "no such phone")
        log.info("forgot a paired phone")
        self._send_json({"ok": True})

    def local_folder(self):
        """Switch to another PC folder. The server stops; the tray app starts it again on the new one."""
        self._local()
        raw = self._json_body().get("path")
        folder = Path(raw) if isinstance(raw, str) and raw else None
        if not folder or not folder.is_absolute():
            raise HttpError(HTTPStatus.BAD_REQUEST, "give a full folder path")
        if folder.exists() and not folder.is_dir():
            raise HttpError(HTTPStatus.BAD_REQUEST, f"{folder} is a file, not a folder")
        try:
            folder.mkdir(parents=True, exist_ok=True)
        except OSError as exc:
            raise HttpError(HTTPStatus.BAD_REQUEST, f"can't use {folder}: {exc}")
        save_folder(folder, self.server.hub.config_file)
        log.info("the synced folder is now %s; restarting", folder)
        self._send_json({"ok": True, "folder": str(folder), "restarting": True})
        self.server.on_folder_changed()


# --------------------------------------------------------------------------- bonjour

class Advertisement:
    """Announce the server with Bonjour (dnssd.dll, installed with Apple's software)."""

    def __init__(self, name, port):
        self.ref = ctypes.c_void_p()
        self.dll = None
        if sys.platform != "win32":
            return
        try:
            dll = ctypes.WinDLL("dnssd.dll")
        except OSError:
            log.warning("Bonjour isn't installed; the app will need the PC's address typed in")
            return
        register = dll.DNSServiceRegister
        register.restype = ctypes.c_int32
        register.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_uint32, ctypes.c_uint32,
                             ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p,
                             ctypes.c_uint16, ctypes.c_uint16, ctypes.c_char_p,
                             ctypes.c_void_p, ctypes.c_void_p]
        entry = f"version={PROTOCOL_VERSION}".encode()
        txt = bytes([len(entry)]) + entry
        err = register(ctypes.byref(self.ref), 0, 0, name.encode("utf-8")[:63], SERVICE_TYPE.encode(),
                       None, None, socket.htons(port), len(txt), txt, None, None)
        if err:
            log.warning("Bonjour registration failed (%d)", err)
            return
        self.dll = dll

    def close(self):
        if self.dll and self.ref:
            self.dll.DNSServiceRefDeallocate(self.ref)
            self.dll = None


# --------------------------------------------------------------------------- running

def pc_name():
    return os.environ.get("COMPUTERNAME") or socket.gethostname() or "PC"


def describe(summary):
    """'2 to iPhone, 1 deleted' from a sync's counts; empty when nothing happened."""
    parts = []
    for key, label in (("to_phone", "to iPhone"), ("to_pc", "to PC"),
                       ("updated", "updated"), ("conflicts", "kept both"),
                       ("moved", "moved"), ("deleted", "deleted")):
        n = summary.get(key) or 0
        if n:
            parts.append(f"{n} {label}")
    if summary.get("failed"):
        parts.append(f"{summary['failed']} failed")
    return ", ".join(parts)




def start(folder: Path, port=DEFAULT_PORT, devices_file=DEVICES_FILE, advertise=True,
          on_synced=None, tidy=True, config_file=None):
    """Start the server in a background thread. Returns (server, advertisement)."""
    store = Folder(folder)
    store.purge_replaced()
    name = pc_name()
    hub = Hub(store.root, config_file or CONFIG_FILE, scan, notify, WIFI_IDLE_SECONDS)
    if on_synced is None:
        on_synced = lambda device, summary: hub.synced("wifi", device, summary, describe)  # noqa: E731
    try:
        server = SyncServer(("0.0.0.0", port), store, Devices(devices_file), name, on_synced, tidy, hub)
    except OSError:
        if port == 0:
            raise
        log.warning("port %d is busy; using another one", port)
        server = SyncServer(("0.0.0.0", 0), store, Devices(devices_file), name, on_synced, tidy, hub)
    actual = server.server_address[1]
    threading.Thread(target=server.serve_forever, name="ferry", daemon=True).start()
    ad = Advertisement(name, actual) if advertise else None
    log.info("Wi-Fi sync listening on port %d as %r; sharing %s", actual, name, folder)
    return server, ad


# --------------------------------------------------------------------------- login item

APP_NAME = "Ferry"
LOG_FILE = HERE / "ferry.log"
STARTUP_DIR = Path(os.environ.get("APPDATA", "")) / "Microsoft/Windows/Start Menu/Programs/Startup"
SHORTCUT = STARTUP_DIR / f"{APP_NAME}.lnk"
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)


def acquire_single_instance():
    """Return True if no other copy of the server is running (Windows named mutex)."""
    if sys.platform != "win32":
        return True
    kernel32 = ctypes.windll.kernel32
    acquire_single_instance.handle = kernel32.CreateMutexW(None, False, "Local\\FerrySync")
    return kernel32.GetLastError() != 183  # ERROR_ALREADY_EXISTS


def _powershell(script):
    return subprocess.run(["powershell", "-NoProfile", "-NonInteractive", "-Command", script],
                          capture_output=True, text=True, creationflags=NO_WINDOW)


def stop_running():
    """End background copies of this server (not this process). Returns their process ids."""
    script = str(HERE / "ferry.py").replace("'", "''")
    out = _powershell(
        "Get-CimInstance Win32_Process -Filter \"Name='pythonw.exe' OR Name='python.exe'\" | "
        f"Where-Object {{ $_.CommandLine -like '*{script}*' -and $_.ProcessId -ne {os.getpid()} }} | "
        "ForEach-Object { Stop-Process -Id $_.ProcessId -Force; $_.ProcessId }").stdout
    return out.split()


def pythonw():
    exe = Path(sys.executable)
    candidate = exe.with_name("pythonw.exe")
    return candidate if candidate.exists() else exe


def saved_folder(config_file=None):
    """The folder chosen last time, or None."""
    folder = _read_json(config_file or CONFIG_FILE, {}).get("folder")
    return Path(folder) if isinstance(folder, str) and folder else None


def save_folder(folder: Path, config_file=None):
    config = _read_json(config_file or CONFIG_FILE, {})
    config["folder"] = str(folder)
    _write_json(config_file or CONFIG_FILE, config)


def install(folder: Path, keep_root=False, no_cable=False):
    if sys.platform != "win32":
        sys.exit("--install is only supported on Windows.")
    extra = (["--keep-root"] if keep_root else []) + (["--no-cable"] if no_cable else [])
    # the login item reads the folder from the saved setting, so changing it needs no new shortcut
    args = f'"{HERE / "ferry.py"}"' + "".join(f" {x}" for x in extra)
    esc = lambda s: str(s).replace("'", "''")
    result = _powershell(
        f"$s = (New-Object -ComObject WScript.Shell).CreateShortcut('{esc(SHORTCUT)}');"
        f"$s.TargetPath = '{esc(pythonw())}';"
        f"$s.Arguments = '{esc(args)}';"
        f"$s.WorkingDirectory = '{esc(HERE)}';"
        f"$s.Description = '{APP_NAME}';"
        "$s.Save()")
    if result.returncode:
        sys.exit(f"Couldn't create the login item: {result.stderr.strip()}")
    print(f"Installed: Ferry starts at every login ({SHORTCUT}).")
    if stop_running():
        print("Replaced the copy that was already running.")
    cmd = [str(pythonw()), str(HERE / "ferry.py")] + extra
    subprocess.Popen(cmd, cwd=HERE, creationflags=NO_WINDOW | subprocess.DETACHED_PROCESS, close_fds=True)
    print(f"Started, syncing {folder}. Log: {LOG_FILE}")
    print("If Windows asks, allow Python through the firewall on private networks.")


def uninstall():
    if SHORTCUT.exists():
        SHORTCUT.unlink()
        print("Removed from login startup.")
    else:
        print("Not installed at login.")
    if stop_running():
        print("Stopped the running server.")


def sync_once(folder: Path, tidy=True):
    """Sync once with the plugged-in iPhone over the cable."""
    import apple_usb
    import cable
    devices = apple_usb.list_devices()
    if not devices:
        sys.exit("No iPhone connected by USB.")
    store = Folder(folder)
    hub = Hub(store.root, CONFIG_FILE, scan, notify)
    hub.paused = False  # an explicit --once runs even while paused
    hub.cable_enabled = True
    result = cable.sync_device(store, hub, *devices[0], tidy=tidy)
    if result is None:
        sys.exit("A Wi-Fi sync is running; try again when it's done.")
    name, summary = result
    print(f"{name}: {describe(summary) or 'everything up to date'}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("folder", nargs="?",
                        help="PC folder to sync, any name or place; saved for next time "
                             "(default: the saved one)")
    parser.add_argument("--port", type=int, default=DEFAULT_PORT)
    parser.add_argument("--keep-root", action="store_true",
                        help="leave loose files in the folder's root instead of sorting them into folders")
    parser.add_argument("--no-cable", action="store_true",
                        help="only sync over Wi-Fi, not when the iPhone is plugged in")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--install", action="store_true", help="run now and at every login")
    group.add_argument("--uninstall", action="store_true", help="stop and remove from login")
    group.add_argument("--once", action="store_true", help="sync once over the cable and exit")
    group.add_argument("--where", action="store_true", help="show the folder being synced")
    args = parser.parse_args()

    if args.uninstall:
        return uninstall()
    if args.folder:
        folder = Path(args.folder).resolve()
        if folder.exists() and not folder.is_dir():
            parser.error(f"{folder} is a file, not a folder")
        folder.mkdir(parents=True, exist_ok=True)
        if folder != saved_folder():
            save_folder(folder)
            print(f"Ferry now syncs {folder}")
    else:
        folder = saved_folder()
        if args.where:
            return print(folder or "No folder chosen yet.")
        if not folder:
            parser.error('choose the folder to sync first, e.g. python ferry.py "D:\\Ferry"')
    if args.where:
        return print(folder)
    if args.install:
        return install(folder, args.keep_root, args.no_cable)

    handlers = [logging.FileHandler(LOG_FILE, encoding="utf-8")]
    if sys.stdout is not None:  # pythonw has no console
        handlers.append(logging.StreamHandler(sys.stdout))
    logging.basicConfig(level=logging.INFO, handlers=handlers,
                        format="%(asctime)s %(levelname)s %(message)s")
    if not folder.is_dir():
        # e.g. a drive that isn't plugged in: don't sync an empty stand-in
        log.error("the synced folder %s isn't there; not syncing", folder)
        notify("Ferry isn't syncing", f"Its folder {folder} isn't there.")
        return
    if args.once:
        return sync_once(folder, tidy=not args.keep_root)
    if not acquire_single_instance():
        log.info("another copy is already running; exiting")
        return
    server, ad = start(folder, args.port, tidy=not args.keep_root)
    stop = threading.Event()
    server.on_folder_changed = stop.set
    if args.no_cable:
        server.hub.change(cable=False)
    import cable
    threading.Thread(target=cable.watch, name="cable", daemon=True,
                     args=(server.folder, server.hub, not args.keep_root)).start()
    _write_json(RUN_FILE, {"pid": os.getpid(), "port": server.server_address[1], "folder": str(folder)})
    if sys.stdout is not None:
        print("Open Ferry on the iPhone (same Wi-Fi), or plug it in. Ctrl+C to stop.")
    try:
        stop.wait()
        time.sleep(0.5)  # let the answer to the tray app go out
    except KeyboardInterrupt:
        pass
    finally:
        RUN_FILE.unlink(missing_ok=True)
        if ad:
            ad.close()
        server.shutdown()


if __name__ == "__main__":
    sys.modules.setdefault("ferry", sys.modules["__main__"])  # so cable.py shares this module
    main()
