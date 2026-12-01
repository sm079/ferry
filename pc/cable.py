"""Ferry over the USB cable.

While the iPhone is plugged in, the PC syncs its folder with On My iPhone >
Pages > Ferry through Apple's own USB driver (apple_usb.py). The PC plays both
parts: it makes the same plan a Wi-Fi sync gets (ferry.plan_sync) and then
carries out the phone's part itself, so the rules, the record of the last sync
and the 30-day safety net are the same either way. The Ferry app doesn't need
to be open, or even installed.

The phone folder carries its own id in a hidden ".ferry/id" file. The sync
state on the PC is kept per phone folder, so a sync over the cable and one over
Wi-Fi (the app reads the same id) pick up from each other.
"""

import logging
import os
import secrets
import time
import uuid
from datetime import datetime
from pathlib import Path, PurePosixPath

import apple_usb
import ferry
from hub import _history_file as history_file

log = logging.getLogger("cable")

PAGES = "com.apple.Pages"
ROOT = "/Documents/Ferry"
POLL_SECONDS = 3
RESYNC_SECONDS = 15
# how long one cable sync may hold the folder before a Wi-Fi sync may take over
CLAIM_SECONDS = 6 * 3600


class PhoneFolder:
    """The Ferry folder inside Pages, reached over AFC."""

    def __init__(self, afc, root=ROOT):
        self.afc = afc
        self.root = root
        self.meta = f"{root}/.ferry"
        afc.makedirs(self.meta)

    def path(self, rel):
        return f"{self.root}/{ferry.clean_rel(rel)}"

    def folder_id(self):
        """The id of this folder, created the first time."""
        id_file = f"{self.meta}/id"
        if self.afc.stat(id_file):
            text = self.afc.read_bytes(id_file).decode("utf-8", "replace").strip()
            if text:
                return text
        text = str(uuid.uuid4()).upper()
        self.afc.write_bytes(id_file, text.encode())
        return text

    def scan(self):
        """{rel: (size, mtime_ns)} for every synced file, like ferry.scan on the PC."""
        files, pending = {}, [""]
        while pending:
            rel_dir = pending.pop()
            for name in self.afc.listdir(f"{self.root}/{rel_dir}" if rel_dir else self.root):
                if ferry.skip_name(name):
                    continue
                rel = f"{rel_dir}/{name}" if rel_dir else name
                info = self.afc.stat(f"{self.root}/{rel}")
                if not info:
                    continue
                if info.get("st_ifmt") == "S_IFDIR":
                    pending.append(rel)
                elif info.get("st_ifmt") == "S_IFREG":
                    files[rel] = (info["st_size"], info["st_mtime"])
        return files

    def info(self, rel):
        st = self.afc.stat(self.path(rel))
        return (st["st_size"], st["st_mtime"]) if st and st.get("st_ifmt") == "S_IFREG" else None

    def _make_parent(self, rel):
        if "/" in rel:
            self.afc.makedirs(self.path(rel).rsplit("/", 1)[0])

    def move(self, old, new, prune=True):
        self._make_parent(new)
        self.afc.rename(self.path(old), self.path(new))
        if prune:
            self.prune_empty_parents(old)

    def prune_empty_parents(self, rel):
        parts = ferry.clean_rel(rel).split("/")[:-1]
        while parts:
            folder = f"{self.root}/{'/'.join(parts)}"
            try:
                if self.afc.listdir(folder):
                    return
                self.afc.remove(folder)
            except apple_usb.AfcError:
                return
            parts.pop()

    def set_aside(self, rel, stamp):
        """Move the phone's copy into .ferry/replaced/<stamp>/ so it can be recovered for 30 days."""
        if not self.info(rel):
            return
        dest = f"{self.meta}/replaced/{stamp}/{rel}"
        self.afc.makedirs(dest.rsplit("/", 1)[0])
        if self.afc.stat(dest):
            p = PurePosixPath(dest)
            dest = str(p.with_name(f"{p.stem}-{secrets.token_hex(3)}{p.suffix}"))
        self.afc.rename(self.path(rel), dest)

    def purge_replaced(self, now=None):
        base = f"{self.meta}/replaced"
        if not self.afc.stat(base):
            return
        cutoff = (now or datetime.now()) - ferry.KEEP_REPLACED
        for name in self.afc.listdir(base):
            try:
                stamp = datetime.strptime(name, "%Y%m%d-%H%M%S")
            except ValueError:
                continue
            if stamp < cutoff:
                self.afc.remove_all(f"{base}/{name}")

    def send(self, local: Path, rel, mtime_ns, progress=None):
        """Copy a PC file to the phone with the PC's modification time."""
        self._make_parent(rel)
        self.afc.upload(str(local), self.path(rel), progress)
        self.afc.set_mtime(self.path(rel), mtime_ns)

    def receive(self, rel, local: Path, progress=None):
        self.afc.download(self.path(rel), str(local), progress)


def run_sync(folder: ferry.Folder, phone: PhoneFolder, hub=None, name="iPhone", tidy=True):
    """One sync of the PC folder with the phone folder. Returns the summary counts.

    The caller holds the folder's "cable" claim. A lost connection (ConnectionError)
    ends the sync; a file that fails on its own is counted and skipped. Progress
    and the history entry go to `hub` (the tray app's view), when given.
    """
    key = phone.folder_id()
    if hub:
        hub.name_phone(key, name)
    phone.purge_replaced()
    files = phone.scan()
    actions = ferry.plan_sync(folder, key, files, tidy)
    transfers = {a["path"]: ("down", a.get("size") or 0) for a in actions if a["op"] == "download"}
    transfers.update({a["path"]: ("up", (files.get(a["path"]) or (0,))[0])
                      for a in actions if a["op"] == "upload"})
    if hub and transfers:
        hub.begin("cable", name, transfers)
    report = (lambda rel: (lambda done: hub.progress(rel, done))) if hub else (lambda rel: None)
    stamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    failed, done = 0, [history_file(a) for a in actions if a["op"] in ("moved_on_pc", "deleted_on_pc")]
    # first the moves and deletions, as the app does, then the copies
    ordered = ([a for a in actions if a["op"] in ("rename", "delete")]
               + [a for a in actions if a["op"] in ("upload", "download")])
    try:
        for action in ordered:
            rel = action["path"]
            try:
                if action["op"] == "rename":
                    phone.move(rel, action["to"], action.get("prune", True))
                    log.info("moved on the iPhone: %s -> %s", rel, action["to"])
                elif action["op"] == "delete":
                    phone.set_aside(rel, stamp)
                    phone.prune_empty_parents(rel)
                    log.info("deleted on the iPhone: %s", rel)
                elif action["op"] == "upload":
                    _phone_to_pc(folder, phone, key, rel, report(rel))
                elif action["op"] == "download":
                    _pc_to_phone(folder, phone, key, rel, stamp, report(rel))
                if hub and action["op"] in ("upload", "download"):
                    hub.file_done(rel)
                done.append(history_file(action))
            except ConnectionError:
                raise
            except (apple_usb.DeviceError, OSError, ValueError) as exc:
                failed += 1
                log.warning("failed: %s %s (%s)", action["op"], rel, exc)
    finally:
        summary = ferry.summarize(actions, failed)
        if hub:
            hub.end()
            hub.record("cable", name, summary, done)
            if done:
                hub.forget_stats()
    return summary


def _phone_to_pc(folder: ferry.Folder, phone: PhoneFolder, key, rel, progress=None):
    info = phone.info(rel)
    if not info:
        raise FileNotFoundError(f"{rel} is gone from the iPhone")
    size, mtime = info
    dest = folder.path(rel)
    part = folder.root / ferry.PARTIAL_DIR / f"cable-{ferry._hash(f'{key}|{rel}')[:24]}"
    part.parent.mkdir(parents=True, exist_ok=True)
    try:
        phone.receive(rel, part, progress)
        if part.stat().st_size != size:
            raise OSError(f"{rel} changed while it was copied")
        os.utime(part, ns=(mtime, mtime))
        dest.parent.mkdir(parents=True, exist_ok=True)
        with folder.lock:
            folder.set_aside(rel)
            os.replace(part, dest)
            folder.update_state(key, {rel: (size, mtime)})
    finally:
        part.unlink(missing_ok=True)
    log.info("<- %s", rel)


def _pc_to_phone(folder: ferry.Folder, phone: PhoneFolder, key, rel, stamp, progress=None):
    src = folder.path(rel)
    st = src.stat()
    phone.set_aside(rel, stamp)
    phone.send(src, rel, st.st_mtime_ns, progress)
    folder.update_state(key, {rel: (st.st_size, st.st_mtime_ns)})
    log.info("-> %s", rel)


# --------------------------------------------------------------------------- device

def open_phone(device_id, udid):
    """Connect to the plugged-in iPhone. Returns (PhoneFolder, phone name)."""
    lockdown = apple_usb.Lockdown(device_id, udid)
    try:
        name = lockdown.get_value("DeviceName") or "iPhone"
        if PAGES not in apple_usb.file_sharing_apps(lockdown):
            raise apple_usb.DeviceError("install Apple's free Pages app on the iPhone; "
                                        "Ferry keeps its folder inside it")
        afc = apple_usb.open_app_documents(lockdown, PAGES)
    finally:
        lockdown.close()
    return PhoneFolder(afc), name


def sync_device(folder: ferry.Folder, hub, device_id, udid, tidy=True):
    """Sync with the plugged-in iPhone, unless syncing is paused or a Wi-Fi sync is running.

    Returns (phone name, summary), or None when it didn't sync.
    """
    if hub.paused or not hub.cable_enabled:
        return None
    if not folder.claim("cable", CLAIM_SECONDS):
        return None
    try:
        phone, name = open_phone(device_id, udid)
        try:
            hub.set_cable("syncing", name)
            return name, run_sync(folder, phone, hub, name, tidy)
        finally:
            phone.afc.close()
            hub.set_cable("plugged", name)
    finally:
        folder.release("cable")


def changed(summary):
    return any(v for v in summary.values())


def watch(folder: ferry.Folder, hub, tidy=True):
    """Sync whenever an iPhone is plugged in, and every few seconds while it stays plugged in."""
    connected, name, last_sync, problem, service_down = None, None, 0.0, None, False
    while True:
        if not hub.cable_enabled:
            hub.set_cable("off")
            connected = None
            time.sleep(POLL_SECONDS)
            continue
        try:
            devices = apple_usb.list_devices()
            service_down = False
        except OSError:
            if not service_down:
                log.warning("Apple Mobile Device Service not reachable; cable sync is off "
                            "until the Apple Devices app is installed")
                service_down = True
            hub.set_cable("no_service")
            time.sleep(10)
            continue
        if not devices:
            if connected:
                log.info("iPhone unplugged")
            connected, name, problem = None, None, None
            hub.set_cable("none")
            time.sleep(POLL_SECONDS)
            continue
        device_id, udid = devices[0]
        first = connected != udid
        if first:
            hub.set_cable("plugged", name)
        if first or time.monotonic() - last_sync >= RESYNC_SECONDS:
            try:
                result = sync_device(folder, hub, device_id, udid, tidy)
                if result is not None:
                    name, summary = result
                    last_sync = time.monotonic()
                    if first:
                        log.info("%s plugged in", name)
                    if changed(summary):
                        hub.synced("cable", name, summary, ferry.describe)
                    connected, problem = udid, None
            except (apple_usb.DeviceError, OSError) as exc:
                msg = str(exc)
                hub.set_cable("problem", name, msg)
                if msg != problem:
                    log.warning("cable sync failed: %s", msg)
                    problem = msg
                    if isinstance(exc, apple_usb.DeviceError):
                        hub.problem("Ferry couldn't sync over the cable", msg[:200])
        time.sleep(POLL_SECONDS)
