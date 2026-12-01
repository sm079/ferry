"""Minimal client for talking to an iPhone over USB using Apple's own driver.

Apple's "Apple Mobile Device Service" (installed with the Apple Devices app or
iTunes) runs usbmuxd on 127.0.0.1:27015. Through it we can open TCP-like
streams to services on the phone:

    usbmuxd  ->  lockdownd (port 62078, TLS with the existing pair record)
             ->  installation_proxy  (list installed apps)
             ->  house_arrest + AFC  (read/write an app's Documents folder)

Only the Python standard library is used.
"""

import os
import plistlib
import socket
import ssl
import struct
import tempfile

USBMUXD_ADDR = ("127.0.0.1", 27015)
LOCKDOWN_PORT = 62078
LABEL = "ferry"


class DeviceError(Exception):
    pass


def _recv_exact(sock, n):
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(min(n - len(buf), 1 << 20))
        if not chunk:
            raise ConnectionError("connection closed by device")
        buf += chunk
    return bytes(buf)


# --------------------------------------------------------------------------- usbmux

class Usbmux:
    """One connection to usbmuxd. Most requests use a fresh connection."""

    def __init__(self, timeout=10):
        self.sock = socket.create_connection(USBMUXD_ADDR, timeout=timeout)
        self.tag = 0

    def close(self):
        self.sock.close()

    def send(self, msg):
        self.tag += 1
        body = plistlib.dumps(dict(msg, ClientVersionString=LABEL, ProgName=LABEL,
                                   kLibUSBMuxVersion=3))
        self.sock.sendall(struct.pack("<IIII", 16 + len(body), 1, 8, self.tag) + body)

    def recv(self):
        length = struct.unpack("<IIII", _recv_exact(self.sock, 16))[0]
        return plistlib.loads(_recv_exact(self.sock, length - 16))

    def request(self, msg):
        self.send(msg)
        return self.recv()


def list_devices():
    """Return [(device_id, udid)] for iPhones connected by USB."""
    mux = Usbmux()
    try:
        devices = mux.request({"MessageType": "ListDevices"}).get("DeviceList", [])
    finally:
        mux.close()
    return [(d["DeviceID"], d["Properties"]["SerialNumber"]) for d in devices
            if d["Properties"].get("ConnectionType") == "USB"]


def read_pair_record(udid):
    mux = Usbmux()
    try:
        reply = mux.request({"MessageType": "ReadPairRecord", "PairRecordID": udid})
    finally:
        mux.close()
    if "PairRecordData" not in reply:
        raise DeviceError("this PC isn't trusted by the iPhone yet - unlock it, tap "
                          "'Trust', or open the Apple Devices app once")
    return plistlib.loads(reply["PairRecordData"])


def connect(device_id, port):
    """Open a raw stream to `port` on the device."""
    mux = Usbmux()
    reply = mux.request({"MessageType": "Connect", "DeviceID": device_id,
                         "PortNumber": socket.htons(port)})
    if reply.get("Number", 0) != 0:
        mux.close()
        raise DeviceError(f"could not connect to device port {port} (code {reply.get('Number')})")
    return mux.sock


# --------------------------------------------------------------------------- TLS

def _tls_wrap(sock, pair_record):
    """Wrap a device stream in TLS using the host certificate from the pair record."""
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    # Device-generated certificates are old-style; allow them.
    ctx.set_ciphers("ALL:@SECLEVEL=0")
    ctx.minimum_version = ssl.TLSVersion.MINIMUM_SUPPORTED
    # ssl can only load certificates from files.
    fd, path = tempfile.mkstemp(suffix=".pem")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(pair_record["HostCertificate"])
            f.write(b"\n")
            f.write(pair_record["HostPrivateKey"])
        ctx.load_cert_chain(path)
    finally:
        os.unlink(path)
    return ctx.wrap_socket(sock, server_side=False)


# --------------------------------------------------------------------------- plist service

class PlistService:
    """A device service speaking 4-byte-big-endian-length-prefixed plists."""

    def __init__(self, sock):
        self.sock = sock

    def send(self, msg):
        body = plistlib.dumps(msg)
        self.sock.sendall(struct.pack(">I", len(body)) + body)

    def recv(self):
        length = struct.unpack(">I", _recv_exact(self.sock, 4))[0]
        return plistlib.loads(_recv_exact(self.sock, length))

    def request(self, msg):
        self.send(msg)
        return self.recv()

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


class Lockdown(PlistService):
    """Authenticated session with lockdownd, used to start other services."""

    def __init__(self, device_id, udid):
        self.device_id = device_id
        self.pair_record = read_pair_record(udid)
        super().__init__(connect(device_id, LOCKDOWN_PORT))
        reply = self.request({"Label": LABEL, "Request": "StartSession",
                              "HostID": self.pair_record["HostID"],
                              "SystemBUID": self.pair_record["SystemBUID"]})
        if "Error" in reply:
            self.close()
            hint = {"InvalidHostID": "the iPhone no longer trusts this PC - unplug, "
                                     "replug and tap 'Trust'",
                    "PasswordProtected": "unlock the iPhone"}.get(reply["Error"], "")
            raise DeviceError(f"lockdown StartSession failed: {reply['Error']} {hint}".strip())
        if reply.get("EnableSessionSSL"):
            self.sock = _tls_wrap(self.sock, self.pair_record)

    def get_value(self, key=None):
        msg = {"Label": LABEL, "Request": "GetValue"}
        if key:
            msg["Key"] = key
        return self.request(msg).get("Value")

    def start_service(self, name):
        """Start a service on the device and return a connected socket."""
        reply = self.request({"Label": LABEL, "Request": "StartService", "Service": name})
        if "Error" in reply:
            hint = " - unlock the iPhone" if reply["Error"] == "PasswordProtected" else ""
            raise DeviceError(f"could not start {name}: {reply['Error']}{hint}")
        sock = connect(self.device_id, reply["Port"])
        if reply.get("EnableServiceSSL"):
            sock = _tls_wrap(sock, self.pair_record)
        return sock


def file_sharing_apps(lockdown):
    """Return {bundle_id: display_name} of apps whose shared folder shows in Files."""
    svc = PlistService(lockdown.start_service("com.apple.mobile.installation_proxy"))
    apps = {}
    try:
        svc.send({"Command": "Browse", "ClientOptions": {
            "ApplicationType": "Any",
            "ReturnAttributes": ["CFBundleIdentifier", "CFBundleDisplayName",
                                 "CFBundleName", "UIFileSharingEnabled",
                                 "LSSupportsOpeningDocumentsInPlace"]}})
        while True:
            reply = svc.recv()
            for app in reply.get("CurrentList", []):
                if app.get("UIFileSharingEnabled") and app.get("LSSupportsOpeningDocumentsInPlace"):
                    apps[app["CFBundleIdentifier"]] = (app.get("CFBundleDisplayName")
                                                       or app.get("CFBundleName")
                                                       or app["CFBundleIdentifier"])
            if reply.get("Status") == "Complete" or "Error" in reply:
                break
    finally:
        svc.close()
    return apps


# --------------------------------------------------------------------------- AFC

AFC_MAGIC = b"CFA6LPAA"
AFC_HEADER = struct.Struct("<8sQQQQ")
OP_STATUS, OP_DATA, OP_READ_DIR = 0x01, 0x02, 0x03
OP_REMOVE_PATH, OP_MAKE_DIR, OP_GET_FILE_INFO = 0x08, 0x09, 0x0A
OP_FILE_OPEN, OP_FILE_OPEN_RES, OP_FILE_READ, OP_FILE_WRITE = 0x0D, 0x0E, 0x0F, 0x10
OP_FILE_CLOSE, OP_RENAME_PATH, OP_SET_MTIME = 0x14, 0x18, 0x1E
OP_REMOVE_PATH_AND_CONTENTS = 0x22
MODE_RDONLY, MODE_WRONLY = 1, 3          # WRONLY = create + truncate
AFC_ERR_NOT_FOUND = 8
CHUNK = 1 << 20


class AfcError(DeviceError):
    def __init__(self, code, op):
        super().__init__(f"AFC error {code} for operation {op:#x}")
        self.code = code


class AFC:
    """Apple File Conduit: a small file protocol over a device stream."""

    def __init__(self, sock):
        self.sock = sock
        self.packet = 0

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass

    def _call(self, op, header_payload=b"", data=b""):
        this_len = AFC_HEADER.size + len(header_payload)
        self.sock.sendall(AFC_HEADER.pack(AFC_MAGIC, this_len + len(data), this_len,
                                          self.packet, op) + header_payload + data)
        self.packet += 1
        magic, entire, this, _, rop = AFC_HEADER.unpack(_recv_exact(self.sock, AFC_HEADER.size))
        if magic != AFC_MAGIC:
            raise DeviceError("bad AFC reply")
        hdr = _recv_exact(self.sock, this - AFC_HEADER.size)
        body = _recv_exact(self.sock, entire - this)
        if rop == OP_STATUS:
            code = struct.unpack("<Q", hdr[:8])[0]
            if code != 0:
                raise AfcError(code, op)
        return rop, hdr, body

    @staticmethod
    def _path(p):
        return p.encode("utf-8") + b"\0"

    def listdir(self, path):
        _, _, body = self._call(OP_READ_DIR, self._path(path))
        return [n for n in body.decode("utf-8").split("\0") if n and n not in (".", "..")]

    def stat(self, path):
        """Return {'st_size': int, 'st_ifmt': str, ...} or None if missing."""
        try:
            _, _, body = self._call(OP_GET_FILE_INFO, self._path(path))
        except AfcError as e:
            if e.code == AFC_ERR_NOT_FOUND:
                return None
            raise
        parts = body.decode("utf-8").split("\0")
        info = dict(zip(parts[0::2], parts[1::2]))
        for key in ("st_size", "st_mtime"):
            if key in info:
                info[key] = int(info[key])
        return info

    def makedirs(self, path):
        self._call(OP_MAKE_DIR, self._path(path))   # creates parents, ok if exists

    def remove(self, path):
        self._call(OP_REMOVE_PATH, self._path(path))

    def remove_all(self, path):
        """Remove a file or a folder with everything in it."""
        self._call(OP_REMOVE_PATH_AND_CONTENTS, self._path(path))

    def rename(self, src, dst):
        self._call(OP_RENAME_PATH, self._path(src) + self._path(dst))

    def set_mtime(self, path, mtime_ns):
        self._call(OP_SET_MTIME, struct.pack("<Q", mtime_ns) + self._path(path))

    def _open(self, path, mode):
        _, hdr, _ = self._call(OP_FILE_OPEN, struct.pack("<Q", mode) + self._path(path))
        return struct.unpack("<Q", hdr[:8])[0]

    def _close(self, handle):
        self._call(OP_FILE_CLOSE, struct.pack("<Q", handle))

    def upload(self, local_path, remote_path, progress=None):
        """Copy a local file to the device (via a temp name, so it's never half-written).

        progress(bytes_sent) is called after each chunk, when given.
        """
        tmp = remote_path + ".part"
        handle = self._open(tmp, MODE_WRONLY)
        sent = 0
        try:
            with open(local_path, "rb") as f:
                while chunk := f.read(CHUNK):
                    self._call(OP_FILE_WRITE, struct.pack("<Q", handle), chunk)
                    sent += len(chunk)
                    if progress:
                        progress(sent)
        finally:
            self._close(handle)
        if self.stat(remote_path):
            self.remove(remote_path)
        self.rename(tmp, remote_path)

    def read_bytes(self, remote_path):
        handle = self._open(remote_path, MODE_RDONLY)
        try:
            data = bytearray()
            while True:
                _, _, body = self._call(OP_FILE_READ, struct.pack("<QQ", handle, CHUNK))
                if not body:
                    return bytes(data)
                data += body
        finally:
            self._close(handle)

    def write_bytes(self, remote_path, data):
        handle = self._open(remote_path, MODE_WRONLY)
        try:
            self._call(OP_FILE_WRITE, struct.pack("<Q", handle), data)
        finally:
            self._close(handle)

    def download(self, remote_path, local_path, progress=None):
        handle = self._open(remote_path, MODE_RDONLY)
        got = 0
        try:
            with open(local_path, "wb") as f:
                while True:
                    _, _, body = self._call(OP_FILE_READ, struct.pack("<QQ", handle, CHUNK))
                    if not body:
                        break
                    f.write(body)
                    got += len(body)
                    if progress:
                        progress(got)
        finally:
            self._close(handle)


def open_app_documents(lockdown, bundle_id):
    """Return an AFC client rooted at an app's container (files live under /Documents)."""
    svc = PlistService(lockdown.start_service("com.apple.mobile.house_arrest"))
    reply = svc.request({"Command": "VendDocuments", "Identifier": bundle_id})
    if reply.get("Status") != "Complete":
        svc.close()
        raise DeviceError(f"can't open {bundle_id} documents: {reply.get('Error', reply)}")
    return AFC(svc.sock)
