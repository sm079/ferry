"""What the tray app shows and changes: settings, the sync in progress, routes and history.

One Hub is shared by the Wi-Fi server and the cable watcher. It never decides
anything about files; it only records what they do, so it's safe to read at
any time from another thread.
"""

import json
import logging
import threading
import time
from datetime import datetime
from pathlib import Path

log = logging.getLogger("hub")

NOTIFY_CHOICES = ("needed", "every", "never")
HISTORY_KEEP = 200
FILES_PER_ENTRY = 100
STATS_SECONDS = 30
SPEED_WINDOW = 8.0


def _read_json(path: Path, default):
    try:
        return json.loads(path.read_text("utf-8"))
    except (OSError, ValueError):
        return default


def _write_json(path: Path, data):
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(data, indent=1, sort_keys=True), "utf-8")
    tmp.replace(path)


class Hub:
    def __init__(self, root: Path, config_file: Path, scan, notify, idle_seconds=120):
        self.root = root
        self.config_file = config_file
        self.history_file = root / ".ferry" / "history.jsonl"
        self._scan = scan
        self._notify = notify
        self.idle_seconds = idle_seconds
        self.lock = threading.RLock()
        config = _read_json(config_file, {})
        self.paused = bool(config.get("paused", False))
        self.notifications = config.get("notifications") if config.get("notifications") in NOTIFY_CHOICES else "needed"
        self.cable_enabled = bool(config.get("cable", True))
        self.phone_names = dict(config.get("phone_names") or {})  # phone folder id -> the phone's own name
        self.wifi_seen = {}   # device id -> (name, epoch seconds)
        self.cable = {"state": "none", "phone": None, "problem": None}
        self.now = None
        self._last_activity = 0.0
        self._speed = []
        self._sessions = {}   # device id -> what a Wi-Fi sync did so far, for its history entry
        self._stats = (0.0, None)

    # ------------------------------------------------------------------ settings

    def settings(self):
        with self.lock:
            return {"paused": self.paused, "notifications": self.notifications, "cable": self.cable_enabled}

    def change(self, paused=None, notifications=None, cable=None):
        with self.lock:
            if paused is not None:
                self.paused = bool(paused)
            if notifications is not None:
                if notifications not in NOTIFY_CHOICES:
                    raise ValueError(f"notifications must be one of {', '.join(NOTIFY_CHOICES)}")
                self.notifications = notifications
            if cable is not None:
                self.cable_enabled = bool(cable)
            self._save()

    def _save(self):
        config = _read_json(self.config_file, {})
        config.update(paused=self.paused, notifications=self.notifications, cable=self.cable_enabled,
                      phone_names=self.phone_names)
        _write_json(self.config_file, config)

    def name_phone(self, folder_id, name):
        """Remember a phone's own name (the cable reports it), shown for its Wi-Fi syncs too."""
        with self.lock:
            if folder_id and name and self.phone_names.get(folder_id) != name:
                self.phone_names[folder_id] = name
                self._save()

    def phone_name(self, folder_id, fallback):
        with self.lock:
            return self.phone_names.get(folder_id) or fallback

    # ------------------------------------------------------------------ notifications

    def synced(self, route, phone, summary, describe):
        text = describe(summary)
        if not text:
            return
        log.info("synced with %s over %s: %s", phone, "the cable" if route == "cable" else "Wi-Fi", text)
        if self.notifications == "every":
            self._notify(f"{phone} synced", text)

    def problem(self, title, text):
        if self.notifications != "never":
            self._notify(title, text)

    # ------------------------------------------------------------------ routes

    def seen_wifi(self, device_id, name):
        with self.lock:
            self.wifi_seen[device_id] = (name, time.time())

    def set_cable(self, state, phone=None, problem=None):
        with self.lock:
            self.cable = {"state": state, "phone": phone, "problem": problem}

    # ------------------------------------------------------------------ the sync in progress

    def begin(self, route, phone, transfers):
        """transfers: {rel: (direction "up"/"down", size)} still to move in this sync."""
        with self.lock:
            self.now = {"route": route, "phone": phone, "started": time.time(),
                        "files": {rel: [direction, size, 0] for rel, (direction, size) in transfers.items()},
                        "done": set(), "current": None}
            self._speed = []
            self._last_activity = time.monotonic()

    def progress(self, rel, done):
        """Bytes of `rel` moved so far in this sync."""
        with self.lock:
            if not self.now or rel not in self.now["files"]:
                return
            entry = self.now["files"][rel]
            entry[2] = min(done, entry[1])
            self.now["current"] = rel
            self._last_activity = time.monotonic()
            now = time.monotonic()
            if not self._speed or now - self._speed[-1][0] >= 0.5:
                self._speed.append((now, self._bytes_done()))
                self._speed = [s for s in self._speed if now - s[0] <= SPEED_WINDOW]

    def file_done(self, rel):
        with self.lock:
            if self.now and rel in self.now["files"]:
                entry = self.now["files"][rel]
                entry[2] = entry[1]
                self.now["done"].add(rel)
                self._last_activity = time.monotonic()

    def end(self):
        with self.lock:
            self.now = None

    def _bytes_done(self):
        return sum(e[2] for e in self.now["files"].values())

    def _now_snapshot(self):
        now = self.now
        if not now:
            return None
        if now["route"] == "wifi" and time.monotonic() - self._last_activity > self.idle_seconds:
            self.now = None  # the phone stopped (paused, or went away) without saying so
            return None
        files = now["files"]
        total = sum(e[1] for e in files.values())
        done = self._bytes_done()
        current = None
        if now["current"] in files and now["current"] not in now["done"]:
            direction, size, moved = files[now["current"]]
            current = {"path": now["current"], "direction": direction, "done": moved, "size": size}
        speed = None
        if len(self._speed) >= 2 and self._speed[-1][0] - self._speed[0][0] >= 1:
            speed = (self._speed[-1][1] - self._speed[0][1]) / (self._speed[-1][0] - self._speed[0][0])
        return {"route": now["route"], "phone": now["phone"], "files": len(files),
                "files_done": len(now["done"]), "bytes": total, "bytes_done": done,
                "current": current, "speed": speed}

    # ------------------------------------------------------------------ Wi-Fi sessions

    def wifi_planned(self, device_id, phone, actions, phone_sizes):
        """A Wi-Fi plan was handed out: start counting its transfers and keep its other changes."""
        transfers = {}
        for a in actions:
            if a["op"] == "download":
                transfers[a["path"]] = ("down", a.get("size") or 0)
            elif a["op"] == "upload":
                transfers[a["path"]] = ("up", (phone_sizes.get(a["path"]) or (0,))[0])
        with self.lock:
            self._sessions[device_id] = {
                "phone": phone,
                "files": [_history_file(a) for a in actions if a["op"] not in ("upload", "download")],
                "labels": {a["path"]: a.get("label") for a in actions if a["op"] in ("upload", "download")},
            }
            if transfers:
                self.begin("wifi", phone, transfers)

    def wifi_received(self, device_id, rel):
        """The PC got a whole file from the phone."""
        with self.lock:
            self.file_done(rel)
            session = self._sessions.get(device_id)
            if session:
                session["files"].append({"op": session["labels"].get(rel) or "to_pc", "path": rel})

    def wifi_done(self, device_id, received, summary):
        """The phone finished a sync; `received` are the files it downloaded."""
        with self.lock:
            session = self._sessions.pop(device_id, None) or {"phone": "iPhone", "files": [], "labels": {}}
            for rel in received:
                session["files"].append({"op": session["labels"].get(rel) or "to_phone", "path": rel})
            if self.now and self.now["route"] == "wifi":
                self.now = None
            self.record("wifi", session["phone"], summary, session["files"])

    # ------------------------------------------------------------------ history

    def record(self, route, phone, summary, files):
        if not any(summary.get(k) for k in summary) and not files:
            return
        entry = {"when": datetime.now().isoformat(timespec="seconds"), "route": route, "phone": phone,
                 "summary": summary, "files": files[:FILES_PER_ENTRY], "more_files": max(0, len(files) - FILES_PER_ENTRY)}
        with self.lock:
            try:
                self.history_file.parent.mkdir(parents=True, exist_ok=True)
                lines = self.history_file.read_text("utf-8").splitlines() if self.history_file.exists() else []
                lines.append(json.dumps(entry))
                tmp = self.history_file.with_name("history.tmp")
                tmp.write_text("\n".join(lines[-HISTORY_KEEP:]) + "\n", "utf-8")
                tmp.replace(self.history_file)
            except OSError as exc:
                log.warning("couldn't write the history: %s", exc)

    def history(self, limit=50):
        try:
            lines = self.history_file.read_text("utf-8").splitlines()
        except OSError:
            return []
        out = []
        for line in reversed(lines):
            try:
                out.append(json.loads(line))
            except ValueError:
                continue
            if len(out) >= limit:
                break
        return out

    # ------------------------------------------------------------------ status

    def folder_stats(self):
        with self.lock:
            at, stats = self._stats
            if stats is None or time.monotonic() - at > STATS_SECONDS:
                files = self._scan(self.root)
                stats = {"files": len(files), "bytes": sum(v[0] for v in files.values())}
                self._stats = (time.monotonic(), stats)
            return stats

    def forget_stats(self):
        with self.lock:
            self._stats = (0.0, None)

    def status(self, pairing=None, devices=()):
        with self.lock:
            wifi = None
            if self.wifi_seen:
                device_id, (name, seen) = max(self.wifi_seen.items(), key=lambda kv: kv[1][1])
                wifi = {"phone": name, "seen": seen}
            last = self.history(1)
            return {
                "folder": str(self.root),
                **self.folder_stats(),
                "paused": self.paused,
                "notifications": self.notifications,
                "cable_enabled": self.cable_enabled,
                "wifi": wifi,
                "cable": dict(self.cable),
                "now": self._now_snapshot(),
                "last": {"when": last[0]["when"], "route": last[0]["route"]} if last else None,
                "pairing": pairing,
                "devices": [dict(d, name=self.phone_names.get(d.get("folder_id")) or d["name"],
                                 seen=self.wifi_seen.get(d["id"], (None, None))[1]) for d in devices],
            }


def _history_file(action):
    op, label = action["op"], action.get("label")
    if op in ("delete", "deleted_on_pc"):
        kind = "deleted"
    elif op in ("rename", "moved_on_pc"):
        kind = "conflict" if label == "conflict" else "moved"
    else:
        kind = label or op
    entry = {"op": kind, "path": action["path"]}
    if action.get("to") and kind == "moved":
        entry["to"] = action["to"]
    return entry
