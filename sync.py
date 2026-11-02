"""Two-way sync between a PC folder and a folder inside an iPhone app.

Rules, per file (matched by relative path):
  * on both sides and identical (size + mtime)  -> nothing to do
  * on both sides but different                 -> the newer copy wins
  * on one side only, never synced before        -> copied to the other side
  * on one side only, synced before, unchanged   -> it was deleted on the other
                                                    side; left alone (never deleted)
  * on one side only, synced before, changed     -> copied again

Nothing is ever deleted. State is kept in a hidden JSON file in the PC folder.
"""

import hashlib
import json
import os
import logging
from dataclasses import dataclass, field
from pathlib import Path

import apple_usb

log = logging.getLogger("sync")

PHONE_DIR = "/Documents/PC Transfer"
# Apple's own apps first, then general-purpose file apps.
PREFERRED_APPS = [
    "com.apple.Pages", "com.apple.Numbers", "com.apple.Keynote",
    "zarchiver.document.explorer", "AsheKube.app.a-Shell", "com.google.chrome.ios",
]
MTIME_SLACK_NS = 2 * 10**9


@dataclass
class Result:
    app_name: str = ""
    to_phone: list = field(default_factory=list)
    to_pc: list = field(default_factory=list)
    errors: list = field(default_factory=list)

    @property
    def changed(self):
        return bool(self.to_phone or self.to_pc or self.errors)

    def summary(self):
        parts = []
        if self.to_phone:
            parts.append(f"{len(self.to_phone)} to iPhone")
        if self.to_pc:
            parts.append(f"{len(self.to_pc)} to PC")
        if self.errors:
            parts.append(f"{len(self.errors)} failed")
        return ", ".join(parts) or "Everything up to date"


def choose_app(apps, wanted=None):
    """Pick the app whose folder to sync into. Returns (bundle_id, name)."""
    if wanted:
        if wanted not in apps:
            raise apple_usb.DeviceError(
                f"app {wanted} isn't installed or doesn't share files with Files")
        return wanted, apps[wanted]
    for bundle in PREFERRED_APPS:
        if bundle in apps:
            return bundle, apps[bundle]
    raise apple_usb.DeviceError(
        "no suitable app on the iPhone - install Apple's free Pages app, "
        "or pass --app with one from --list-apps")


def _skip(name):
    return name.startswith(".") or name.endswith(".part")


def scan_local(root: Path):
    files = {}
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if not _skip(d)]
        for name in filenames:
            if _skip(name):
                continue
            p = Path(dirpath) / name
            st = p.stat()
            files[p.relative_to(root).as_posix()] = (st.st_size, st.st_mtime_ns)
    return files


def scan_remote(afc, root):
    files = {}
    pending = [""]
    while pending:
        rel_dir = pending.pop()
        for name in afc.listdir(f"{root}/{rel_dir}" if rel_dir else root):
            if _skip(name):
                continue
            rel = f"{rel_dir}/{name}" if rel_dir else name
            info = afc.stat(f"{root}/{rel}")
            if not info:
                continue
            if info.get("st_ifmt") == "S_IFDIR":
                pending.append(rel)
            elif info.get("st_ifmt") == "S_IFREG":
                files[rel] = (info["st_size"], int(info["st_mtime"]))
    return files


def _same(a, b):
    return a[0] == b[0] and abs(a[1] - b[1]) <= MTIME_SLACK_NS


def state_path(folder: Path, udid: str, bundle: str):
    key = hashlib.sha256(f"{udid}|{bundle}".encode()).hexdigest()[:12]
    return folder / f".sync-state-{key}.json"


def _load_state(path: Path):
    try:
        return {k: tuple(v) for k, v in json.loads(path.read_text("utf-8")).items()}
    except (OSError, ValueError):
        return {}


def _save_state(path: Path, state):
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(state, indent=0, sort_keys=True), "utf-8")
    tmp.replace(path)


def sync_folder(afc, local_root: Path, remote_root: str, state_file: Path, result: Result):
    local_root.mkdir(parents=True, exist_ok=True)
    afc.makedirs(remote_root)
    state = _load_state(state_file)
    local, remote = scan_local(local_root), scan_remote(afc, remote_root)

    def upload(rel):
        lpath, rpath = local_root / rel, f"{remote_root}/{rel}"
        if "/" in rel:
            afc.makedirs(rpath.rsplit("/", 1)[0])
        log.info("-> iPhone  %s", rel)
        afc.upload(str(lpath), rpath)
        afc.set_mtime(rpath, local[rel][1])
        state[rel] = local[rel]
        result.to_phone.append(rel)

    def download(rel):
        lpath, rpath = local_root / rel, f"{remote_root}/{rel}"
        lpath.parent.mkdir(parents=True, exist_ok=True)
        tmp = lpath.with_name(lpath.name + ".part")
        log.info("<- iPhone  %s", rel)
        try:
            afc.download(rpath, str(tmp))
            os.utime(tmp, ns=(remote[rel][1], remote[rel][1]))
            tmp.replace(lpath)
        finally:
            tmp.unlink(missing_ok=True)
        state[rel] = remote[rel]
        result.to_pc.append(rel)

    for rel in sorted(set(local) | set(remote) | set(state)):
        l, r, s = local.get(rel), remote.get(rel), state.get(rel)
        try:
            if l and r:
                if _same(l, r):
                    state[rel] = l
                elif l[1] > r[1]:
                    upload(rel)
                else:
                    download(rel)
            elif l:
                if s is None or not _same(l, s):
                    upload(rel)
            elif r:
                if s is None or not _same(r, s):
                    download(rel)
            else:
                state.pop(rel, None)
        except (apple_usb.AfcError, OSError) as exc:
            if isinstance(exc, ConnectionError):
                raise
            log.warning("failed: %s (%s)", rel, exc)
            result.errors.append(rel)
        _save_state(state_file, state)


def sync_device(device_id, udid, folder: Path, app=None) -> Result:
    """Connect to the phone and sync `folder` with the chosen app's PC Transfer folder."""
    lockdown = apple_usb.Lockdown(device_id, udid)
    try:
        bundle, name = choose_app(apple_usb.file_sharing_apps(lockdown), app)
        afc = apple_usb.open_app_documents(lockdown, bundle)
    finally:
        lockdown.close()
    result = Result(app_name=name)
    try:
        sync_folder(afc, folder, PHONE_DIR, state_path(folder, udid, bundle), result)
    finally:
        afc.close()
    return result
