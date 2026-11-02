"""Start the transfer server automatically whenever an iPhone is connected.

Runs quietly in the background, polling for the iPhone's Personal Hotspot USB
link. When it appears the server starts on it and a Windows notification shows
the address to open in Safari; when the cable is unplugged the server stops.

Usage:
    python autostart.py --install [folder] [--port 8000]   start now + at every login
    python autostart.py --uninstall                        stop starting at login
    python autostart.py [folder] [--port 8000]             run the watcher in this window
"""

import argparse
import ctypes
import logging
import os
import subprocess
import sys
import time
from pathlib import Path

import transfer

APP_NAME = "PC iPhone Transfer"
HERE = Path(__file__).resolve().parent
LOG_FILE = HERE / "autostart.log"
POLL_SECONDS = 3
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


def watch(folder: Path, port: int):
    server = None
    host = None
    log.info("watching for iPhone USB link; sharing %s", folder)
    while True:
        found = transfer.find_iphone_link_address()
        if found != host and server:
            log.info("iPhone link gone (%s); stopping server", host)
            server.shutdown()
            server.server_close()
            server, host = None, None
        if found and not server:
            try:
                server = transfer.start_server(folder, found, port)
                host = found
                url = f"http://{found}:{port}"
                log.info("iPhone connected; serving at %s", url)
                notify("iPhone connected", f"Open {url} in Safari")
            except OSError as exc:
                # The adapter can take a moment to accept binds; retry next poll.
                log.warning("could not start on %s:%s: %s", found, port, exc)
        time.sleep(POLL_SECONDS)


def pythonw():
    exe = Path(sys.executable)
    candidate = exe.with_name("pythonw.exe")
    return candidate if candidate.exists() else exe


def install(folder: Path, port: int):
    if sys.platform != "win32":
        sys.exit("--install is only supported on Windows.")
    args = f'"{HERE / "autostart.py"}" "{folder}" --port {port}'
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
    # Start it now too, detached and windowless.
    subprocess.Popen([str(pythonw()), str(HERE / "autostart.py"), str(folder), "--port", str(port)],
                     cwd=HERE, creationflags=NO_WINDOW | subprocess.DETACHED_PROCESS,
                     close_fds=True)
    print("Watcher started. Plug in the iPhone with Personal Hotspot on.")
    print(f"Sharing: {folder}\nLog: {LOG_FILE}")


def uninstall():
    if SHORTCUT.exists():
        SHORTCUT.unlink()
        print("Removed from login startup.")
    else:
        print("Not installed at login.")
    print("A watcher that is already running keeps going until you sign out,")
    print("or end 'pythonw.exe' running autostart.py in Task Manager.")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("folder", nargs="?", default=str(HERE / "share"),
                        help="folder to share (default: ./share next to this script)")
    parser.add_argument("--port", type=int, default=8000)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--install", action="store_true", help="run now and at every login")
    group.add_argument("--uninstall", action="store_true", help="stop running at login")
    args = parser.parse_args()
    folder = Path(args.folder).resolve()

    if args.install:
        return install(folder, args.port)
    if args.uninstall:
        return uninstall()

    handlers = [logging.FileHandler(LOG_FILE, encoding="utf-8")]
    if sys.stdout is not None:  # pythonw has no console
        handlers.append(logging.StreamHandler(sys.stdout))
    logging.basicConfig(level=logging.INFO, handlers=handlers,
                        format="%(asctime)s %(levelname)s %(message)s")
    if not acquire_single_instance():
        log.info("another watcher is already running; exiting")
        return
    # The HTTP handler logs requests to stdout, which doesn't exist under pythonw.
    if sys.stdout is None:
        sys.stdout = sys.stderr = open(os.devnull, "w")
    try:
        watch(folder, args.port)
    except KeyboardInterrupt:
        log.info("stopped")


if __name__ == "__main__":
    main()
