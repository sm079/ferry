"""Share a folder with an iPhone over a USB cable - no apps, no internet.

The iPhone's Personal Hotspot over USB creates a private network link between
the phone and the PC. This script serves a small web page on that link: open
it in Safari to download files from the PC or upload files to it.

Usage:
    python transfer.py [folder] [--port 8000] [--host ADDRESS]

By default it only listens on the iPhone USB link (172.20.10.x), so the folder
is not exposed on Wi-Fi or other networks.
"""

import argparse
import html
import ipaddress
import os
import shutil
import socket
import subprocess
import sys
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

IPHONE_HOTSPOT_NET = ipaddress.ip_network("172.20.10.0/28")
CHUNK = 1024 * 1024


def local_ipv4_addresses():
    """Return this machine's IPv4 addresses (best effort, no extra packages)."""
    addrs = set()
    try:
        for info in socket.getaddrinfo(socket.gethostname(), None, socket.AF_INET):
            addrs.add(info[4][0])
    except socket.gaierror:
        pass
    if sys.platform == "win32":
        # getaddrinfo can miss freshly added adapters; ipconfig never does.
        try:
            out = subprocess.run(["ipconfig"], capture_output=True, text=True,
                                 creationflags=subprocess.CREATE_NO_WINDOW).stdout
            for line in out.splitlines():
                if "IPv4" in line and ":" in line:
                    addrs.add(line.rsplit(":", 1)[1].strip())
        except OSError:
            pass
    return sorted(a for a in addrs if not a.startswith("127."))


def find_iphone_link_address():
    for addr in local_ipv4_addresses():
        try:
            if ipaddress.ip_address(addr) in IPHONE_HOTSPOT_NET:
                return addr
        except ValueError:
            continue
    return None


def human_size(n):
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024 or unit == "GB":
            return f"{n:.0f} {unit}" if unit == "B" else f"{n:.1f} {unit}"
        n /= 1024


def safe_name(name):
    """Reduce a client-supplied file name to a plain base name."""
    name = name.replace("\\", "/").split("/")[-1].strip()
    name = "".join(c for c in name if c not in '<>:"|?*' and ord(c) >= 32)
    return name if name not in ("", ".", "..") else None


def unique_path(folder, name):
    path = folder / name
    stem, suffix = path.stem, path.suffix
    i = 1
    while path.exists():
        path = folder / f"{stem} ({i}){suffix}"
        i += 1
    return path


PAGE = """<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>PC Transfer</title>
<style>
  :root {{ color-scheme: light dark; --accent: #0a84ff; --muted: #8e8e93; }}
  body {{ font: 17px -apple-system, system-ui, sans-serif; margin: 0 auto;
         max-width: 640px; padding: 16px; }}
  h1 {{ font-size: 24px; margin: 8px 0 16px; }}
  h2 {{ font-size: 15px; text-transform: uppercase; color: var(--muted);
        margin: 28px 0 8px; letter-spacing: .04em; }}
  ul {{ list-style: none; padding: 0; margin: 0; }}
  li a {{ display: flex; justify-content: space-between; gap: 12px;
          padding: 14px 4px; border-bottom: 1px solid rgba(128,128,128,.25);
          color: inherit; text-decoration: none; }}
  li a span:first-child {{ color: var(--accent); word-break: break-all; }}
  .size {{ color: var(--muted); white-space: nowrap; }}
  .empty {{ color: var(--muted); padding: 12px 4px; }}
  label.btn {{ display: block; text-align: center; background: var(--accent);
               color: #fff; border-radius: 12px; padding: 14px; font-weight: 600; }}
  input[type=file] {{ display: none; }}
  #status {{ margin-top: 12px; color: var(--muted); min-height: 1.4em; }}
  progress {{ width: 100%; display: none; }}
</style></head><body>
<h1>PC Transfer</h1>
<h2>Download to iPhone</h2>
<ul>{items}</ul>
<h2>Send to PC</h2>
<label class="btn">Choose files<input id="pick" type="file" multiple></label>
<progress id="bar" max="100" value="0"></progress>
<div id="status"></div>
<script>
const pick = document.getElementById('pick');
const bar = document.getElementById('bar');
const status = document.getElementById('status');
function send(file, i, n) {{
  return new Promise((resolve, reject) => {{
    const xhr = new XMLHttpRequest();
    xhr.open('PUT', '/upload?name=' + encodeURIComponent(file.name));
    xhr.upload.onprogress = e => {{
      if (e.lengthComputable) bar.value = 100 * e.loaded / e.total;
    }};
    xhr.onload = () => xhr.status === 201 ? resolve() : reject(xhr.responseText);
    xhr.onerror = () => reject('connection lost');
    status.textContent = `Sending ${{i}}/${{n}}: ${{file.name}}`;
    xhr.send(file);
  }});
}}
pick.onchange = async () => {{
  const files = [...pick.files];
  if (!files.length) return;
  bar.style.display = 'block';
  try {{
    for (let i = 0; i < files.length; i++) await send(files[i], i + 1, files.length);
    status.textContent = `Sent ${{files.length}} file(s).`;
    setTimeout(() => location.reload(), 800);
  }} catch (err) {{
    status.textContent = 'Upload failed: ' + err;
  }}
  pick.value = '';
}};
</script>
</body></html>
"""


def make_handler(folder: Path):
    class Handler(BaseHTTPRequestHandler):
        server_version = "PCTransfer"

        def log_message(self, fmt, *args):
            print(f"  {self.address_string()}  {fmt % args}")

        def _send_text(self, code, text):
            body = text.encode()
            self.send_response(code)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            url = urllib.parse.urlparse(self.path)
            if url.path == "/":
                return self._index()
            if url.path.startswith("/files/"):
                return self._download(urllib.parse.unquote(url.path[len("/files/"):]))
            self._send_text(404, "Not found")

        def _index(self):
            files = sorted(
                (p for p in folder.iterdir() if p.is_file() and not p.name.startswith(".")),
                key=lambda p: p.name.lower(),
            )
            items = "".join(
                '<li><a href="/files/{q}" download="{n}"><span>{n}</span>'
                '<span class="size">{s}</span></a></li>'.format(
                    q=urllib.parse.quote(p.name), n=html.escape(p.name),
                    s=human_size(p.stat().st_size))
                for p in files
            ) or '<li class="empty">No files yet - put some in the shared folder on the PC.</li>'
            body = PAGE.format(items=items).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def _download(self, name):
            name = safe_name(name)
            path = folder / name if name else None
            if not path or not path.is_file():
                return self._send_text(404, "Not found")
            size = path.stat().st_size
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(size))
            self.send_header(
                "Content-Disposition",
                "attachment; filename*=UTF-8''" + urllib.parse.quote(path.name))
            self.end_headers()
            with path.open("rb") as f:
                shutil.copyfileobj(f, self.wfile, CHUNK)

        def do_PUT(self):
            url = urllib.parse.urlparse(self.path)
            if url.path != "/upload":
                return self._send_text(404, "Not found")
            raw = urllib.parse.parse_qs(url.query).get("name", [""])[0]
            name = safe_name(raw)
            length = self.headers.get("Content-Length")
            if not name or length is None:
                return self._send_text(400, "Missing file name or length")
            remaining = int(length)
            dest = unique_path(folder, name)
            tmp = dest.with_name(dest.name + ".part")
            try:
                with tmp.open("wb") as f:
                    while remaining > 0:
                        chunk = self.rfile.read(min(CHUNK, remaining))
                        if not chunk:
                            raise ConnectionError("upload interrupted")
                        f.write(chunk)
                        remaining -= len(chunk)
                tmp.replace(dest)
            except Exception as exc:
                tmp.unlink(missing_ok=True)
                return self._send_text(500, str(exc))
            print(f"  received {dest.name} ({human_size(dest.stat().st_size)})")
            self._send_text(201, dest.name)

    return Handler


def start_server(folder: Path, host: str, port: int) -> ThreadingHTTPServer:
    """Create a server for `folder` and run it on a background thread."""
    folder.mkdir(parents=True, exist_ok=True)
    server = ThreadingHTTPServer((host, port), make_handler(folder))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("folder", nargs="?", default="share",
                        help="folder to share (default: ./share, created if missing)")
    parser.add_argument("--port", type=int, default=8000)
    parser.add_argument("--host", help="address to listen on instead of the iPhone "
                        "USB link, e.g. 0.0.0.0 for every network")
    args = parser.parse_args()

    folder = Path(args.folder).resolve()
    folder.mkdir(parents=True, exist_ok=True)

    host = args.host or find_iphone_link_address()
    if not host:
        print("No iPhone USB link found.\n")
        print("  1. Plug the iPhone into this PC with a cable and unlock it.")
        print("  2. On the iPhone: Settings > Personal Hotspot > Allow Others to Join.")
        print("  3. Tap 'Trust' if asked, then run this script again.\n")
        print("Addresses seen:", ", ".join(local_ipv4_addresses()) or "none")
        print("(Use --host <address> to serve on a different network instead.)")
        sys.exit(1)

    server = ThreadingHTTPServer((host, args.port), make_handler(folder))
    shown = host if host != "0.0.0.0" else (find_iphone_link_address() or "<this PC's IP>")
    print(f"Sharing: {folder}")
    print(f"On the iPhone, open Safari and go to:\n\n    http://{shown}:{args.port}\n")
    print("Downloads land in Files > Downloads. Uploads land in the folder above.")
    print("Press Ctrl+C to stop.\n")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print("\nStopped.")


if __name__ == "__main__":
    main()
