"""Sync a PC folder with the iPhone automatically whenever it's plugged in.

Runs quietly in the background. When an iPhone is connected by USB, the PC
folder is synced both ways with a "PC Transfer" folder that shows up in the
iPhone's Files app (On My iPhone > <app> > PC Transfer). While the phone stays
plugged in, it re-syncs every few seconds. Only Apple's own USB driver is used:
no hotspot, mobile data, Wi-Fi or internet.

Usage:
    python autostart.py --install [folder] [--app ID]   run now + at every login
    python autostart.py --uninstall                     stop it and remove from login
    python autostart.py --once [folder] [--app ID]      sync once now and exit
    python autostart.py --list-apps                     apps that can hold the folder
    python autostart.py [folder] [--app ID]             run the watcher in this window
"""

import argparse
import ctypes
import logging
import os
import subprocess
import sys
import time
from pathlib import Path

import apple_usb
import sync

APP_NAME = "PC iPhone Transfer"
HERE = Path(__file__).resolve().parent
LOG_FILE = HERE / "autostart.log"
POLL_SECONDS = 3
RESYNC_SECONDS = 10
STARTUP_DIR = Path(os.environ.get("APPDATA", "")) / "Microsoft/Windows/Start Menu/Programs/Startup"
SHORTCUT = STARTUP_DIR / f"{APP_NAME}.lnk"
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)

log = logging.getLogger("autostart")


def acquire_single_instance():
    """Return True if no other watcher is running (Windows named mutex)."""
    if sys.platform != "win32":
        return True
    kernel32 = ctypes.windll.kernel32
    acquire_single_instance.handle = kernel32.CreateMutexW(None, False, "Local\\PCiPhoneTransferWatcher")
    return kernel32.GetLastError() != 183  # ERROR_ALREADY_EXISTS


def notify(title, message):
    """Show a Windows toast notification using only built-in PowerShell."""
    if sys.platform != "win32":
        return
    esc = lambda s: s.replace("&", "&amp;").replace("<", "&lt;").replace("'", "''")
    script = f"""
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml('<toast><visual><binding template="ToastGeneric"><text>{esc(title)}</text><text>{esc(message)}</text></binding></visual></toast>')
$app = '{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\WindowsPowerShell\\v1.0\\powershell.exe'
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($app).Show([Windows.UI.Notifications.ToastNotification]::new($xml))
"""
    try:
        subprocess.Popen(["powershell", "-NoProfile", "-NonInteractive", "-Command", script],
                         creationflags=NO_WINDOW, stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL)
    except OSError as exc:
        log.warning("notification failed: %s", exc)


def describe(result: sync.Result):
    lines = [result.summary()]
    lines.append(f"On My iPhone > {result.app_name} > PC Transfer")
    return "\n".join(lines)


def watch(folder: Path, app=None):
    log.info("watching for iPhone over USB; sharing %s", folder)
    connected = None        # udid of the phone we've synced with this session
    last_sync = 0.0
    problem = None          # last error shown to the user for this connection
    service_down = False
    while True:
        try:
            devices = apple_usb.list_devices()
            service_down = False
        except OSError:
            if not service_down:
                log.warning("Apple Mobile Device Service not reachable; is the Apple Devices app installed?")
                service_down = True
            time.sleep(10)
            continue

        if not devices:
            if connected:
                log.info("iPhone disconnected")
            connected, problem = None, None
            time.sleep(POLL_SECONDS)
            continue

        device_id, udid = devices[0]
        first = connected != udid
        if first or time.monotonic() - last_sync >= RESYNC_SECONDS:
            try:
                result = sync.sync_device(device_id, udid, folder, app)
                last_sync = time.monotonic()
                if first:
                    log.info("iPhone connected; %s", result.summary())
                    notify("iPhone synced", describe(result))
                elif result.changed:
                    log.info("%s", result.summary())
                    notify("iPhone synced", describe(result))
                connected, problem = udid, None
            except (apple_usb.DeviceError, OSError) as exc:
                msg = str(exc)
                if msg != problem:
                    log.warning("sync failed: %s", msg)
                    if isinstance(exc, apple_usb.DeviceError):
                        notify("iPhone not synced", msg[:200])
                    problem = msg
        time.sleep(POLL_SECONDS)


def sync_once(folder: Path, app=None):
    devices = apple_usb.list_devices()
    if not devices:
        sys.exit("No iPhone connected by USB.")
    result = sync.sync_device(*devices[0], folder, app)
    print(describe(result))
    for rel in result.to_phone:
        print(f"  -> iPhone  {rel}")
    for rel in result.to_pc:
        print(f"  <- iPhone  {rel}")
    for rel in result.errors:
        print(f"  failed    {rel}")


def list_apps():
    devices = apple_usb.list_devices()
    if not devices:
        sys.exit("No iPhone connected by USB.")
    lockdown = apple_usb.Lockdown(*devices[0])
    try:
        apps = apple_usb.file_sharing_apps(lockdown)
    finally:
        lockdown.close()
    try:
        default = sync.choose_app(apps)[0]
    except apple_usb.DeviceError:
        default = None
    for bundle, name in sorted(apps.items(), key=lambda kv: kv[1].lower()):
        print(f"{'*' if bundle == default else ' '} {name:<30} {bundle}")
    print("\n* = used by default. Choose another with --app <ID>.")


def stop_running_watchers():
    """End background watchers started from this folder (not this process)."""
    script = HERE / "autostart.py"
    ps = (
        "Get-CimInstance Win32_Process -Filter \"Name='pythonw.exe' OR Name='python.exe'\" | "
        f"Where-Object {{ $_.CommandLine -like '*{str(script).replace(chr(39), chr(39) * 2)}*' "
        f"-and $_.ProcessId -ne {os.getpid()} }} | "
        "ForEach-Object { Stop-Process -Id $_.ProcessId -Force; $_.ProcessId }"
    )
    out = subprocess.run(["powershell", "-NoProfile", "-NonInteractive", "-Command", ps],
                         capture_output=True, text=True, creationflags=NO_WINDOW).stdout
    return [line for line in out.split() if line.strip()]


def pythonw():
    exe = Path(sys.executable)
    candidate = exe.with_name("pythonw.exe")
    return candidate if candidate.exists() else exe


def install(folder: Path, app=None):
    if sys.platform != "win32":
        sys.exit("--install is only supported on Windows.")
    extra = f' --app "{app}"' if app else ""
    args = f'"{HERE / "autostart.py"}" "{folder}"{extra}'
    esc = lambda s: str(s).replace("'", "''")
    script = (
        f"$s = (New-Object -ComObject WScript.Shell).CreateShortcut('{esc(SHORTCUT)}');"
        f"$s.TargetPath = '{esc(pythonw())}';"
        f"$s.Arguments = '{esc(args)}';"
        f"$s.WorkingDirectory = '{esc(HERE)}';"
        f"$s.Description = '{APP_NAME}';"
        "$s.Save()"
    )
    subprocess.run(["powershell", "-NoProfile", "-NonInteractive", "-Command", script],
                   check=True, creationflags=NO_WINDOW)
    print(f"Installed: watcher will start at every login ({SHORTCUT}).")
    if stop_running_watchers():
        print("Replaced the watcher that was already running.")
    cmd = [str(pythonw()), str(HERE / "autostart.py"), str(folder)] + (["--app", app] if app else [])
    subprocess.Popen(cmd, cwd=HERE, creationflags=NO_WINDOW | subprocess.DETACHED_PROCESS,
                     close_fds=True)
    print("Watcher started. Plug in the iPhone (unlocked) to sync.")
    print(f"PC folder: {folder}\nLog: {LOG_FILE}")


def uninstall():
    if SHORTCUT.exists():
        SHORTCUT.unlink()
        print("Removed from login startup.")
    else:
        print("Not installed at login.")
    if stop_running_watchers():
        print("Stopped the running watcher.")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("folder", nargs="?", default=str(HERE / "share"),
                        help="PC folder to sync (default: ./share next to this script)")
    parser.add_argument("--app", help="bundle ID of the iPhone app to sync into (see --list-apps)")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--install", action="store_true", help="run now and at every login")
    group.add_argument("--uninstall", action="store_true", help="stop and remove from login")
    group.add_argument("--once", action="store_true", help="sync once and exit")
    group.add_argument("--list-apps", action="store_true", help="list usable iPhone apps")
    args = parser.parse_args()
    folder = Path(args.folder).resolve()

    if args.install:
        return install(folder, args.app)
    if args.uninstall:
        return uninstall()

    handlers = [logging.FileHandler(LOG_FILE, encoding="utf-8")]
    if sys.stdout is not None:  # pythonw has no console
        handlers.append(logging.StreamHandler(sys.stdout))
    logging.basicConfig(level=logging.INFO, handlers=handlers,
                        format="%(asctime)s %(levelname)s %(message)s")

    if args.list_apps:
        return list_apps()
    if args.once:
        return sync_once(folder, args.app)
    if not acquire_single_instance():
        log.info("another watcher is already running; exiting")
        return
    try:
        watch(folder, args.app)
    except KeyboardInterrupt:
        log.info("stopped")


if __name__ == "__main__":
    main()
