//! Talking to an iPhone over USB through Apple's own driver.
//!
//! Apple's "Apple Mobile Device Service" (installed with the Apple Devices app or iTunes) runs
//! usbmuxd on 127.0.0.1:27015. Through it we open streams to services on the phone:
//!
//!     usbmuxd -> lockdownd (port 62078, TLS with the PC's existing pair record)
//!             -> installation_proxy  (which apps are installed)
//!             -> house_arrest + AFC  (read and write an app's Documents folder)

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use plist::{Dictionary, Value as Plist};

const USBMUXD: &str = "127.0.0.1:27015";
const LOCKDOWN_PORT: u16 = 62078;
const LABEL: &str = "ferry";

#[derive(Debug)]
pub enum UsbError {
    /// the phone said no, or isn't set up (shown to the user)
    Device(String),
    /// an AFC operation failed with this code
    Afc(u64),
    /// the connection went away (unplugged, locked...)
    Lost(String),
    /// a file on the PC couldn't be read or written
    Local(std::io::Error),
}

impl std::fmt::Display for UsbError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            UsbError::Device(m) => write!(f, "{m}"),
            UsbError::Afc(code) => write!(f, "the iPhone refused a file operation (AFC error {code})"),
            UsbError::Lost(m) => write!(f, "lost the connection to the iPhone ({m})"),
            UsbError::Local(e) => write!(f, "{e}"),
        }
    }
}

impl From<std::io::Error> for UsbError {
    fn from(e: std::io::Error) -> Self {
        UsbError::Lost(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, UsbError>;

fn device(msg: impl Into<String>) -> UsbError {
    UsbError::Device(msg.into())
}

pub trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

fn plist_bytes(value: &Plist) -> Vec<u8> {
    let mut out = Vec::new();
    plist::to_writer_xml(&mut out, value).expect("plist");
    out
}

fn dict(pairs: &[(&str, Plist)]) -> Plist {
    Plist::Dictionary(pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<Dictionary>())
}

fn s(text: &str) -> Plist {
    Plist::String(text.to_string())
}

// ---------------------------------------------------------------------------- usbmux

struct Usbmux {
    sock: TcpStream,
    tag: u32,
}

impl Usbmux {
    fn open() -> std::io::Result<Usbmux> {
        let sock = TcpStream::connect_timeout(&USBMUXD.parse().unwrap(), Duration::from_secs(3))?;
        sock.set_read_timeout(Some(Duration::from_secs(30)))?;
        Ok(Usbmux { sock, tag: 0 })
    }

    fn request(&mut self, mut msg: Dictionary) -> Result<Dictionary> {
        self.tag += 1;
        msg.insert("ClientVersionString".into(), s(LABEL));
        msg.insert("ProgName".into(), s(LABEL));
        msg.insert("kLibUSBMuxVersion".into(), Plist::Integer(3.into()));
        let body = plist_bytes(&Plist::Dictionary(msg));
        let mut packet = Vec::with_capacity(16 + body.len());
        for n in [16 + body.len() as u32, 1, 8, self.tag] {
            packet.extend_from_slice(&n.to_le_bytes());
        }
        packet.extend_from_slice(&body);
        self.sock.write_all(&packet)?;
        let mut head = [0u8; 16];
        self.sock.read_exact(&mut head)?;
        let len = u32::from_le_bytes(head[0..4].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len.saturating_sub(16)];
        self.sock.read_exact(&mut body)?;
        plist::from_bytes::<Plist>(&body)
            .ok()
            .and_then(Plist::into_dictionary)
            .ok_or_else(|| device("bad answer from Apple's USB service"))
    }
}

/// (device id, UDID) of iPhones connected by USB. Fails when Apple's USB service isn't there.
pub fn list_devices() -> std::io::Result<Vec<(u64, String)>> {
    let mut mux = Usbmux::open()?;
    let mut msg = Dictionary::new();
    msg.insert("MessageType".into(), s("ListDevices"));
    let reply = mux.request(msg).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut out = Vec::new();
    for d in reply.get("DeviceList").and_then(Plist::as_array).cloned().unwrap_or_default() {
        let Some(d) = d.as_dictionary() else { continue };
        let Some(props) = d.get("Properties").and_then(Plist::as_dictionary) else { continue };
        if props.get("ConnectionType").and_then(Plist::as_string) != Some("USB") {
            continue;
        }
        let id = d.get("DeviceID").and_then(Plist::as_unsigned_integer);
        let udid = props.get("SerialNumber").and_then(Plist::as_string);
        if let (Some(id), Some(udid)) = (id, udid) {
            out.push((id, udid.to_string()));
        }
    }
    Ok(out)
}

struct PairRecord {
    host_id: String,
    system_buid: String,
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
}

fn read_pair_record(udid: &str) -> Result<PairRecord> {
    let mut mux = Usbmux::open()?;
    let mut msg = Dictionary::new();
    msg.insert("MessageType".into(), s("ReadPairRecord"));
    msg.insert("PairRecordID".into(), s(udid));
    let reply = mux.request(msg)?;
    let data = reply.get("PairRecordData").and_then(Plist::as_data).ok_or_else(|| {
        device("this PC isn't trusted by the iPhone yet: unlock it and tap Trust, or open the Apple Devices app once")
    })?;
    let rec = plist::from_bytes::<Plist>(data).ok().and_then(Plist::into_dictionary).ok_or_else(|| device("bad pair record"))?;
    let text = |k: &str| rec.get(k).and_then(Plist::as_string).map(String::from).ok_or_else(|| device(format!("pair record has no {k}")));
    let bytes = |k: &str| rec.get(k).and_then(Plist::as_data).map(<[u8]>::to_vec).ok_or_else(|| device(format!("pair record has no {k}")));
    Ok(PairRecord { host_id: text("HostID")?, system_buid: text("SystemBUID")?, cert_pem: bytes("HostCertificate")?, key_pem: bytes("HostPrivateKey")? })
}

/// Opens a raw stream to `port` on the device.
fn connect(device_id: u64, port: u16) -> Result<TcpStream> {
    let mut mux = Usbmux::open()?;
    let mut msg = Dictionary::new();
    msg.insert("MessageType".into(), s("Connect"));
    msg.insert("DeviceID".into(), Plist::Integer(device_id.into()));
    msg.insert("PortNumber".into(), Plist::Integer((port.to_be() as u64).into()));
    let reply = mux.request(msg)?;
    let number = reply.get("Number").and_then(Plist::as_unsigned_integer).unwrap_or(1);
    if number != 0 {
        return Err(device(format!("couldn't reach the iPhone's port {port} (code {number})")));
    }
    Ok(mux.sock)
}

// ---------------------------------------------------------------------------- TLS

mod tls {
    use super::*;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

    /// The phone's certificate was set up when it trusted this PC; the pair record is the trust.
    #[derive(Debug)]
    struct TrustPairedPhone(Arc<CryptoProvider>);

    impl ServerCertVerifier for TrustPairedPhone {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> std::result::Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    /// Wraps a device stream in TLS, signing in with the PC's certificate from the pair record.
    pub(super) fn wrap(sock: TcpStream, record: &PairRecord) -> Result<Box<dyn Stream>> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut &record.cert_pem[..])
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| device(format!("bad PC certificate: {e}")))?;
        let key = rustls_pemfile::private_key(&mut &record.key_pem[..])
            .map_err(|e| device(format!("bad PC key: {e}")))?
            .ok_or_else(|| device("the pair record has no key"))?;
        let mut config = ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|e| device(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TrustPairedPhone(provider)))
            .with_client_auth_cert(certs, key)
            .map_err(|e| device(format!("can't use the PC's certificate: {e}")))?;
        config.enable_sni = false;
        let name = ServerName::try_from("iphone").unwrap();
        let conn = ClientConnection::new(Arc::new(config), name).map_err(|e| device(e.to_string()))?;
        let mut stream = StreamOwned::new(conn, sock);
        // finish the handshake now, so a refusal shows up here and not mid-request
        while stream.conn.is_handshaking() {
            stream.conn.complete_io(&mut stream.sock).map_err(|e| UsbError::Lost(format!("TLS: {e}")))?;
        }
        Ok(Box::new(stream))
    }
}

// ---------------------------------------------------------------------------- plist services

/// A device service speaking plists, each prefixed with its 4-byte big-endian length.
pub struct PlistService {
    stream: Box<dyn Stream>,
}

impl PlistService {
    fn send(&mut self, msg: &Plist) -> Result<()> {
        let body = plist_bytes(msg);
        let mut packet = (body.len() as u32).to_be_bytes().to_vec();
        packet.extend_from_slice(&body);
        self.stream.write_all(&packet)?;
        self.stream.flush()?;
        Ok(())
    }

    fn recv(&mut self) -> Result<Dictionary> {
        let mut len = [0u8; 4];
        self.stream.read_exact(&mut len)?;
        let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
        self.stream.read_exact(&mut body)?;
        plist::from_bytes::<Plist>(&body).ok().and_then(Plist::into_dictionary).ok_or_else(|| device("bad answer from the iPhone"))
    }

    fn request(&mut self, msg: &Plist) -> Result<Dictionary> {
        self.send(msg)?;
        self.recv()
    }
}

/// An authenticated session with lockdownd, used to start the other services.
pub struct Lockdown {
    device_id: u64,
    record: PairRecord,
    service: PlistService,
}

fn error_of(reply: &Dictionary) -> Option<String> {
    reply.get("Error").and_then(Plist::as_string).map(String::from)
}

impl Lockdown {
    pub fn open(device_id: u64, udid: &str) -> Result<Lockdown> {
        let record = read_pair_record(udid)?;
        let sock = connect(device_id, LOCKDOWN_PORT)?;
        sock.set_read_timeout(Some(Duration::from_secs(30)))?;
        let plain = sock.try_clone()?;
        let mut service = PlistService { stream: Box::new(plain) };
        let reply = service.request(&dict(&[
            ("Label", s(LABEL)),
            ("Request", s("StartSession")),
            ("HostID", s(&record.host_id)),
            ("SystemBUID", s(&record.system_buid)),
        ]))?;
        if let Some(e) = error_of(&reply) {
            let hint = match e.as_str() {
                "InvalidHostID" => " (the iPhone no longer trusts this PC: unplug, plug in again and tap Trust)",
                "PasswordProtected" => " (unlock the iPhone)",
                _ => "",
            };
            return Err(device(format!("the iPhone refused the session: {e}{hint}")));
        }
        if reply.get("EnableSessionSSL").and_then(Plist::as_boolean).unwrap_or(false) {
            service.stream = tls::wrap(sock, &record)?;
        }
        Ok(Lockdown { device_id, record, service })
    }

    pub fn value(&mut self, key: &str) -> Result<Option<Plist>> {
        let reply = self.service.request(&dict(&[("Label", s(LABEL)), ("Request", s("GetValue")), ("Key", s(key))]))?;
        Ok(reply.get("Value").cloned())
    }

    pub fn device_name(&mut self) -> String {
        self.value("DeviceName").ok().flatten().and_then(|v| v.as_string().map(String::from)).unwrap_or_else(|| "iPhone".into())
    }

    /// Starts a service on the phone and connects to it.
    fn start_service(&mut self, name: &str) -> Result<PlistService> {
        let reply = self.service.request(&dict(&[("Label", s(LABEL)), ("Request", s("StartService")), ("Service", s(name))]))?;
        if let Some(e) = error_of(&reply) {
            let hint = if e == "PasswordProtected" { " (unlock the iPhone)" } else { "" };
            return Err(device(format!("couldn't start {name}: {e}{hint}")));
        }
        let port = reply.get("Port").and_then(Plist::as_unsigned_integer).ok_or_else(|| device("no service port"))? as u16;
        let sock = connect(self.device_id, port)?;
        sock.set_read_timeout(Some(Duration::from_secs(60)))?;
        let stream: Box<dyn Stream> = if reply.get("EnableServiceSSL").and_then(Plist::as_boolean).unwrap_or(false) {
            tls::wrap(sock, &self.record)?
        } else {
            Box::new(sock)
        };
        Ok(PlistService { stream })
    }

    /// Bundle IDs of apps whose folder shows in the Files app.
    pub fn file_sharing_apps(&mut self) -> Result<Vec<String>> {
        let mut svc = self.start_service("com.apple.mobile.installation_proxy")?;
        svc.send(&dict(&[
            ("Command", s("Browse")),
            (
                "ClientOptions",
                dict(&[
                    ("ApplicationType", s("Any")),
                    (
                        "ReturnAttributes",
                        Plist::Array(vec![s("CFBundleIdentifier"), s("UIFileSharingEnabled"), s("LSSupportsOpeningDocumentsInPlace")]),
                    ),
                ]),
            ),
        ]))?;
        let mut apps = Vec::new();
        loop {
            let reply = svc.recv()?;
            for app in reply.get("CurrentList").and_then(Plist::as_array).cloned().unwrap_or_default() {
                let Some(app) = app.as_dictionary() else { continue };
                let flag = |k: &str| app.get(k).and_then(Plist::as_boolean).unwrap_or(false);
                if flag("UIFileSharingEnabled") && flag("LSSupportsOpeningDocumentsInPlace") {
                    if let Some(id) = app.get("CFBundleIdentifier").and_then(Plist::as_string) {
                        apps.push(id.to_string());
                    }
                }
            }
            if reply.get("Status").and_then(Plist::as_string) == Some("Complete") || reply.contains_key("Error") {
                break;
            }
        }
        Ok(apps)
    }

    /// AFC rooted at an app's container (its files are under /Documents).
    pub fn app_documents(&mut self, bundle_id: &str) -> Result<DeviceAfc> {
        let mut svc = self.start_service("com.apple.mobile.house_arrest")?;
        let reply = svc.request(&dict(&[("Command", s("VendDocuments")), ("Identifier", s(bundle_id))]))?;
        if reply.get("Status").and_then(Plist::as_string) != Some("Complete") {
            return Err(device(format!("can't open {bundle_id}'s folder: {}", error_of(&reply).unwrap_or_default())));
        }
        Ok(DeviceAfc { stream: svc.stream, packet: 0 })
    }
}

// ---------------------------------------------------------------------------- AFC

#[derive(Clone, Debug, PartialEq)]
pub struct Stat {
    pub is_dir: bool,
    pub is_file: bool,
    pub size: i64,
    pub mtime: i64,
}

/// The file operations the cable sync needs on the phone (AFC, or a stand-in in tests).
pub trait Afc: Send {
    fn listdir(&mut self, path: &str) -> Result<Vec<String>>;
    fn stat(&mut self, path: &str) -> Result<Option<Stat>>;
    fn makedirs(&mut self, path: &str) -> Result<()>;
    fn remove(&mut self, path: &str) -> Result<()>;
    fn remove_all(&mut self, path: &str) -> Result<()>;
    fn rename(&mut self, src: &str, dst: &str) -> Result<()>;
    fn set_mtime(&mut self, path: &str, mtime_ns: i64) -> Result<()>;
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>>;
    fn write_bytes(&mut self, path: &str, data: &[u8]) -> Result<()>;
    /// Copies a PC file to the phone (via a temporary name, so it's never half-written).
    fn upload(&mut self, local: &Path, remote: &str, progress: &mut dyn FnMut(i64)) -> Result<()>;
    fn download(&mut self, remote: &str, local: &Path, progress: &mut dyn FnMut(i64)) -> Result<()>;
}

const MAGIC: &[u8; 8] = b"CFA6LPAA";
const OP_STATUS: u64 = 0x01;
const OP_READ_DIR: u64 = 0x03;
const OP_REMOVE_PATH: u64 = 0x08;
const OP_MAKE_DIR: u64 = 0x09;
const OP_GET_FILE_INFO: u64 = 0x0A;
const OP_FILE_OPEN: u64 = 0x0D;
const OP_FILE_READ: u64 = 0x0F;
const OP_FILE_WRITE: u64 = 0x10;
const OP_FILE_CLOSE: u64 = 0x14;
const OP_RENAME_PATH: u64 = 0x18;
const OP_SET_MTIME: u64 = 0x1E;
const OP_REMOVE_PATH_AND_CONTENTS: u64 = 0x22;
const MODE_RDONLY: u64 = 1;
const MODE_WRONLY: u64 = 3; // create + truncate
const AFC_ERR_NOT_FOUND: u64 = 8;
const CHUNK: usize = 1 << 20;

/// Apple File Conduit: a small file protocol over a device stream.
pub struct DeviceAfc {
    stream: Box<dyn Stream>,
    packet: u64,
}

fn cpath(p: &str) -> Vec<u8> {
    let mut v = p.as_bytes().to_vec();
    v.push(0);
    v
}

impl DeviceAfc {
    fn call(&mut self, op: u64, header: &[u8], data: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
        let this_len = 40 + header.len() as u64;
        let mut packet = Vec::with_capacity(this_len as usize + data.len());
        packet.extend_from_slice(MAGIC);
        for n in [this_len + data.len() as u64, this_len, self.packet, op] {
            packet.extend_from_slice(&n.to_le_bytes());
        }
        packet.extend_from_slice(header);
        packet.extend_from_slice(data);
        self.stream.write_all(&packet)?;
        self.packet += 1;
        let mut head = [0u8; 40];
        self.stream.read_exact(&mut head)?;
        if &head[..8] != MAGIC {
            return Err(UsbError::Lost("bad AFC reply".into()));
        }
        let num = |i: usize| u64::from_le_bytes(head[i..i + 8].try_into().unwrap());
        let (entire, this, rop) = (num(8), num(16), num(32));
        let mut hdr = vec![0u8; (this - 40) as usize];
        self.stream.read_exact(&mut hdr)?;
        let mut body = vec![0u8; (entire - this) as usize];
        self.stream.read_exact(&mut body)?;
        if rop == OP_STATUS {
            let code = u64::from_le_bytes(hdr.get(..8).unwrap_or(&[0; 8]).try_into().unwrap());
            if code != 0 {
                return Err(UsbError::Afc(code));
            }
        }
        Ok((hdr, body))
    }

    fn open(&mut self, path: &str, mode: u64) -> Result<u64> {
        let mut header = mode.to_le_bytes().to_vec();
        header.extend(cpath(path));
        let (hdr, _) = self.call(OP_FILE_OPEN, &header, &[])?;
        Ok(u64::from_le_bytes(hdr[..8].try_into().map_err(|_| UsbError::Lost("bad AFC handle".into()))?))
    }

    fn close(&mut self, handle: u64) -> Result<()> {
        self.call(OP_FILE_CLOSE, &handle.to_le_bytes(), &[]).map(|_| ())
    }

    fn read_all(&mut self, handle: u64, sink: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
        loop {
            let mut header = handle.to_le_bytes().to_vec();
            header.extend((CHUNK as u64).to_le_bytes());
            let (_, body) = self.call(OP_FILE_READ, &header, &[])?;
            if body.is_empty() {
                return Ok(());
            }
            sink(&body)?;
        }
    }
}

impl Afc for DeviceAfc {
    fn listdir(&mut self, path: &str) -> Result<Vec<String>> {
        let (_, body) = self.call(OP_READ_DIR, &cpath(path), &[])?;
        Ok(String::from_utf8_lossy(&body).split('\0').filter(|n| !n.is_empty() && *n != "." && *n != "..").map(String::from).collect())
    }

    fn stat(&mut self, path: &str) -> Result<Option<Stat>> {
        let body = match self.call(OP_GET_FILE_INFO, &cpath(path), &[]) {
            Ok((_, body)) => body,
            Err(UsbError::Afc(AFC_ERR_NOT_FOUND)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let text = String::from_utf8_lossy(&body).to_string();
        let parts: Vec<&str> = text.split('\0').collect();
        let get = |key: &str| parts.chunks(2).find(|kv| kv[0] == key).and_then(|kv| kv.get(1).copied());
        let kind = get("st_ifmt").unwrap_or("");
        Ok(Some(Stat {
            is_dir: kind == "S_IFDIR",
            is_file: kind == "S_IFREG",
            size: get("st_size").and_then(|v| v.parse().ok()).unwrap_or(0),
            mtime: get("st_mtime").and_then(|v| v.parse().ok()).unwrap_or(0),
        }))
    }

    fn makedirs(&mut self, path: &str) -> Result<()> {
        self.call(OP_MAKE_DIR, &cpath(path), &[]).map(|_| ()) // makes parents, fine if it exists
    }

    fn remove(&mut self, path: &str) -> Result<()> {
        self.call(OP_REMOVE_PATH, &cpath(path), &[]).map(|_| ())
    }

    fn remove_all(&mut self, path: &str) -> Result<()> {
        self.call(OP_REMOVE_PATH_AND_CONTENTS, &cpath(path), &[]).map(|_| ())
    }

    fn rename(&mut self, src: &str, dst: &str) -> Result<()> {
        let mut header = cpath(src);
        header.extend(cpath(dst));
        self.call(OP_RENAME_PATH, &header, &[]).map(|_| ())
    }

    fn set_mtime(&mut self, path: &str, mtime_ns: i64) -> Result<()> {
        let mut header = (mtime_ns as u64).to_le_bytes().to_vec();
        header.extend(cpath(path));
        self.call(OP_SET_MTIME, &header, &[]).map(|_| ())
    }

    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>> {
        let handle = self.open(path, MODE_RDONLY)?;
        let mut data = Vec::new();
        let result = self.read_all(handle, &mut |chunk| {
            data.extend_from_slice(chunk);
            Ok(())
        });
        self.close(handle)?;
        result.map(|_| data)
    }

    fn write_bytes(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let handle = self.open(path, MODE_WRONLY)?;
        let result = self.call(OP_FILE_WRITE, &handle.to_le_bytes(), data).map(|_| ());
        self.close(handle)?;
        result
    }

    fn upload(&mut self, local: &Path, remote: &str, progress: &mut dyn FnMut(i64)) -> Result<()> {
        let mut file = fs::File::open(local).map_err(UsbError::Local)?;
        let tmp = format!("{remote}.part");
        let handle = self.open(&tmp, MODE_WRONLY)?;
        let mut buf = vec![0u8; CHUNK];
        let mut sent = 0i64;
        let result: Result<()> = (|| {
            loop {
                let n = file.read(&mut buf).map_err(UsbError::Local)?;
                if n == 0 {
                    return Ok(());
                }
                self.call(OP_FILE_WRITE, &handle.to_le_bytes(), &buf[..n])?;
                sent += n as i64;
                progress(sent);
            }
        })();
        self.close(handle)?;
        result?;
        if self.stat(remote)?.is_some() {
            self.remove(remote)?;
        }
        self.rename(&tmp, remote)
    }

    fn download(&mut self, remote: &str, local: &Path, progress: &mut dyn FnMut(i64)) -> Result<()> {
        let handle = self.open(remote, MODE_RDONLY)?;
        let mut out = fs::File::create(local).map_err(UsbError::Local)?;
        let mut got = 0i64;
        let result = self.read_all(handle, &mut |chunk| {
            out.write_all(chunk).map_err(UsbError::Local)?;
            got += chunk.len() as i64;
            progress(got);
            Ok(())
        });
        self.close(handle)?;
        result
    }
}
