//! The Wi-Fi server the iPhone app talks to (same protocol as before).
//!
//! The phone starts every sync: it sends a list of its files, the PC answers with a plan, and the
//! phone carries it out with plain uploads and downloads. Downloads honour "Range: bytes=N-" and
//! uploads arrive in chunks (X-Offset / X-Total-Size), so transfers can pause and resume. Only
//! paired phones get in: the app asks to pair, the PC shows a 6-digit code, and the app trades the
//! code for a token.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, StatusCode};

use crate::devices::{Devices, Pairing};
use crate::hub::Hub;
use crate::rules::{clean_rel, Files, Summary};
use crate::store::{plan_sync, Folder};
use crate::util;

pub const DEFAULT_PORT: u16 = 8765;
pub const PROTOCOL_VERSION: i64 = 1;
/// a Wi-Fi sync counts as running until this long after its last request
pub const WIFI_IDLE_SECONDS: u64 = 120;
const BUSY_CABLE: &str = "the iPhone is syncing over the cable right now; try again when it's done";
const PAUSED: &str = "syncing is paused on the PC";
const CHUNK: usize = 1 << 20;
const JSON_LIMIT: u64 = 64 << 20;

/// Counts changes in the PC folder, so an open app can wait for the next one (/api/changes).
#[derive(Default)]
pub struct Changes {
    version: Mutex<u64>,
    bumped: Condvar,
}

impl Changes {
    pub fn bump(&self) {
        *self.version.lock().unwrap() += 1;
        self.bumped.notify_all();
    }

    pub fn current(&self) -> u64 {
        *self.version.lock().unwrap()
    }

    /// The version once it differs from `since`, or after `wait` at the latest.
    pub fn wait(&self, since: u64, wait: Duration) -> u64 {
        let deadline = Instant::now() + wait;
        let mut version = self.version.lock().unwrap();
        while *version == since {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            version = self.bumped.wait_timeout(version, left).unwrap().0;
        }
        *version
    }
}

/// What a running sync shares between the Wi-Fi server, the cable and the panel.
pub struct Shared {
    pub folder: Arc<Folder>,
    pub devices: Arc<Devices>,
    pub pairing: Arc<Pairing>,
    pub hub: Arc<Hub>,
    pub pc_name: String,
    pub changes: Arc<Changes>,
}

pub struct WifiServer {
    server: Arc<tiny_http::Server>,
    pub port: u16,
}

impl WifiServer {
    /// Listens on the usual port, or any free one when it's taken (Bonjour tells the app which).
    pub fn start(shared: Arc<Shared>, port: u16) -> Result<WifiServer, String> {
        let server = match tiny_http::Server::http(("0.0.0.0", port)) {
            Ok(s) => s,
            Err(_) if port != 0 => {
                log::warn!("port {port} is busy; using another one");
                tiny_http::Server::http(("0.0.0.0", 0)).map_err(|e| e.to_string())?
            }
            Err(e) => return Err(e.to_string()),
        };
        let server = Arc::new(server);
        let port = server.server_addr().to_ip().map(|a| a.port()).unwrap_or(0);
        let accepting = server.clone();
        thread::spawn(move || {
            for request in accepting.incoming_requests() {
                let shared = shared.clone();
                thread::spawn(move || handle(&shared, request));
            }
        });
        log::info!("Wi-Fi sync listening on port {port}");
        Ok(WifiServer { server, port })
    }

    pub fn stop(&self) {
        self.server.unblock();
    }
}

struct HttpError(u16, String, Option<Value>);

fn err(code: u16, msg: impl Into<String>) -> HttpError {
    HttpError(code, msg.into(), None)
}

type Reply = Result<Response<Box<dyn Read + Send>>, HttpError>;

fn json_reply(status: u16, value: &Value) -> Response<Box<dyn Read + Send>> {
    let body = value.to_string().into_bytes();
    let len = body.len();
    Response::new(
        StatusCode(status),
        vec![Header::from_bytes("Content-Type", "application/json").unwrap()],
        Box::new(std::io::Cursor::new(body)) as Box<dyn Read + Send>,
        Some(len),
        None,
    )
}

fn ok(value: Value) -> Reply {
    Ok(json_reply(200, &value))
}

fn handle(shared: &Shared, mut request: Request) {
    let method = request.method().clone();
    let url = request.url().to_string();
    let (route, query) = url.split_once('?').unwrap_or((&url, ""));
    let ctx = Ctx { shared, query: query.to_string() };
    let result = match (&method, route) {
        (Method::Get, "/api/info") => ctx.info(&request),
        (Method::Get, "/api/file") => ctx.get_file(&request),
        (Method::Get, "/api/upload") => ctx.upload_status(&request),
        (Method::Get, "/api/changes") => ctx.changes(&request),
        (Method::Post, "/api/pair/request") => ctx.pair_request(&mut request),
        (Method::Post, "/api/pair/confirm") => ctx.pair_confirm(&mut request),
        (Method::Post, "/api/sync/plan") => ctx.plan(&mut request),
        (Method::Post, "/api/sync/done") => ctx.done(&mut request),
        (Method::Post, "/api/rename") => ctx.rename(&mut request),
        (Method::Post, "/api/delete") => ctx.delete(&mut request),
        (Method::Put, "/api/file") => ctx.put_file(&mut request),
        _ => Err(err(404, "no such endpoint")),
    };
    let response = match result {
        Ok(r) => r,
        Err(HttpError(code, msg, extra)) => {
            if code >= 500 && code != 503 {
                log::warn!("request failed: {route}: {msg}");
            }
            let mut body = extra.unwrap_or_else(|| json!({}));
            body["error"] = json!(msg);
            json_reply(code, &body)
        }
    };
    let _ = request.respond(response);
}

struct Ctx<'a> {
    shared: &'a Shared,
    query: String,
}

fn header<'r>(request: &'r Request, name: &str) -> Option<&'r str> {
    request.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str())
}

/// Decodes a query value: %XX escapes and "+" for a space; raw UTF-8 passes through.
fn percent_decode(text: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn read_json(request: &mut Request) -> Result<Value, HttpError> {
    if request.body_length().map(|n| n as u64 > JSON_LIMIT).unwrap_or(false) {
        return Err(err(413, "request too large"));
    }
    let mut body = Vec::new();
    request.as_reader().take(JSON_LIMIT).read_to_end(&mut body).map_err(|e| err(400, e.to_string()))?;
    if body.is_empty() {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_slice(&body).map_err(|_| err(400, "invalid JSON"))?;
    if !value.is_object() {
        return Err(err(400, "expected a JSON object"));
    }
    Ok(value)
}

/// Streams a file while telling the hub how far it got.
struct Counting<R: Read> {
    inner: R,
    sent: i64,
    report: Box<dyn Fn(i64) + Send>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.sent += n as i64;
        (self.report)(self.sent);
        Ok(n)
    }
}

impl Ctx<'_> {
    fn query_value(&self, name: &str) -> Option<String> {
        self.query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == name).then(|| percent_decode(v))
        })
    }

    fn query_path(&self) -> Result<String, HttpError> {
        let rel = self.query_value("path").unwrap_or_default();
        clean_rel(&rel).map_err(|e| err(400, e))?;
        Ok(rel)
    }

    fn query_int(&self, name: &str) -> Result<i64, HttpError> {
        self.query_value(name).and_then(|v| v.parse().ok()).ok_or_else(|| err(400, format!("missing {name}")))
    }

    /// (device id, name shown) for a paired phone.
    fn auth(&self, request: &Request) -> Result<(String, String), HttpError> {
        let token = header(request, "Authorization").and_then(|h| h.strip_prefix("Bearer ")).unwrap_or("");
        let (id, name) = self.shared.devices.check(token).ok_or_else(|| err(401, "not paired"))?;
        let name = self.shared.hub.phone_name(self.shared.devices.folder_of(&id).as_deref(), &name);
        self.shared.hub.seen_wifi(&id, &name);
        Ok((id, name))
    }

    /// Keeps this Wi-Fi sync marked as running; refuses while paused or while the cable syncs.
    fn claim(&self) -> Result<(), HttpError> {
        if self.shared.hub.paused() {
            return Err(err(503, PAUSED));
        }
        if !self.shared.folder.claim("wifi", WIFI_IDLE_SECONDS) {
            return Err(err(503, BUSY_CABLE));
        }
        Ok(())
    }

    fn key(&self, device_id: &str) -> String {
        self.shared.devices.state_key(device_id)
    }

    // ---- endpoints

    fn info(&self, request: &Request) -> Reply {
        let token = header(request, "Authorization").and_then(|h| h.strip_prefix("Bearer ")).unwrap_or("");
        let paired = self.shared.devices.check(token).is_some();
        ok(json!({"name": self.shared.pc_name, "version": PROTOCOL_VERSION, "paired": paired}))
    }

    fn pair_request(&self, request: &mut Request) -> Reply {
        let body = read_json(request)?;
        let phone: String = body["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("An iPhone").chars().take(60).collect();
        let code = self.shared.pairing.new_code(&phone);
        log::info!("pairing requested by {phone}");
        self.shared.hub.pairing_code(&phone, &code);
        ok(json!({"ok": true}))
    }

    fn pair_confirm(&self, request: &mut Request) -> Reply {
        let body = read_json(request)?;
        let device_id: String = body["device_id"].as_str().unwrap_or("").chars().take(100).collect();
        let name: String = body["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("iPhone").chars().take(60).collect();
        if device_id.is_empty() {
            return Err(err(400, "missing device_id"));
        }
        let code = match &body["code"] {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if !self.shared.pairing.take(&code) {
            return Err(err(403, "wrong or expired code"));
        }
        let token = self.shared.devices.add(&device_id, &name);
        log::info!("paired with {name}");
        ok(json!({"token": token, "name": self.shared.pc_name}))
    }

    fn plan(&self, request: &mut Request) -> Reply {
        let (device_id, name) = self.auth(request)?;
        let body = read_json(request)?;
        let Some(files) = body["files"].as_object() else { return Err(err(400, "missing files")) };
        if let Some(folder_id) = body["folder_id"].as_str() {
            let valid = (8..=64).contains(&folder_id.len()) && folder_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
            if valid {
                self.shared.devices.set_folder(&device_id, folder_id);
            }
        }
        let mut phone = Files::new();
        let mut skipped = Vec::new();
        for (rel, value) in files {
            let parsed = (|| Some((value.get(0)?.as_i64()?, value.get(1)?.as_i64()?)))();
            match (clean_rel(rel), parsed) {
                (Ok(_), Some(v)) => {
                    phone.insert(rel.clone(), v);
                }
                _ => skipped.push(rel.clone()),
            }
        }
        self.claim()?;
        let actions = plan_sync(&self.shared.folder, &self.key(&device_id), &mut phone);
        self.shared.hub.wifi_planned(&device_id, &name, &actions, &phone);
        ok(json!({"actions": actions, "skipped": skipped}))
    }

    fn get_file(&self, request: &Request) -> Reply {
        self.auth(request)?;
        self.claim()?;
        let rel = self.query_path()?;
        let path = self.shared.folder.path(&rel).map_err(|e| err(400, e))?;
        let mut file = fs::File::open(&path).map_err(|_| err(404, "no such file"))?;
        let meta = file.metadata().map_err(|_| err(404, "no such file"))?;
        let size = meta.len() as i64;
        let mtime = meta.modified().map(util::to_ns).unwrap_or(0);
        let mut start = 0i64;
        if let Some(range) = header(request, "Range").map(str::trim) {
            if let Some(n) = range.strip_prefix("bytes=").and_then(|r| r.strip_suffix('-')).and_then(|n| n.parse::<i64>().ok()) {
                start = n;
            }
        }
        let mut headers = vec![
            Header::from_bytes("X-Mtime-Ns", mtime.to_string()).unwrap(),
            Header::from_bytes("Accept-Ranges", "bytes").unwrap(),
        ];
        if start >= size && size > 0 {
            headers.push(Header::from_bytes("Content-Range", format!("bytes */{size}")).unwrap());
            return Ok(Response::new(StatusCode(416), headers, Box::new(std::io::empty()), Some(0), None));
        }
        let status = if start > 0 {
            headers.push(Header::from_bytes("Content-Range", format!("bytes {start}-{}/{size}", size - 1)).unwrap());
            file.seek(SeekFrom::Start(start as u64)).map_err(|e| err(500, e.to_string()))?;
            206
        } else {
            200
        };
        headers.push(Header::from_bytes("Content-Type", "application/octet-stream").unwrap());
        let hub = self.shared.hub.clone();
        let counted = Counting { inner: file, sent: start, report: Box::new(move |sent| hub.progress(&rel, sent)) };
        Ok(Response::new(StatusCode(status), headers, Box::new(counted), Some((size - start) as usize), None))
    }

    /// Waits (up to `wait` seconds, at most 30) until the PC folder changes after version
    /// `since`, so the app, while open, syncs as soon as something changes on the PC. Without
    /// `since` it answers at once with the current version.
    fn changes(&self, request: &Request) -> Reply {
        self.auth(request)?;
        let changes = &self.shared.changes;
        let version = match self.query_value("since").and_then(|v| v.parse::<u64>().ok()) {
            Some(since) => {
                let wait = self.query_value("wait").and_then(|v| v.parse::<u64>().ok()).unwrap_or(25).min(30);
                changes.wait(since, Duration::from_secs(wait))
            }
            None => changes.current(),
        };
        ok(json!({"version": version}))
    }

    /// How much of an upload the PC already has, so a paused upload can carry on.
    fn upload_status(&self, request: &Request) -> Reply {
        let (device_id, _) = self.auth(request)?;
        let rel = self.query_path()?;
        let part = self.shared.folder.partial_path(&device_id, &rel, self.query_int("size")?, self.query_int("mtime")?);
        let offset = fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        ok(json!({"offset": offset}))
    }

    /// Receives a whole file, or one chunk of it (X-Offset, X-Total-Size).
    fn put_file(&self, request: &mut Request) -> Reply {
        let (device_id, _) = self.auth(request)?;
        let rel = self.query_path()?;
        let int = |name: &str| header(request, name).and_then(|v| v.trim().parse::<i64>().ok());
        let (Some(mtime), Some(length)) = (int("X-Mtime-Ns"), request.body_length().map(|n| n as i64)) else {
            return Err(err(400, "missing X-Mtime-Ns or Content-Length"));
        };
        let total = int("X-Total-Size").unwrap_or(length);
        let offset = int("X-Offset").unwrap_or(0);
        if offset < 0 || length < 0 || offset + length > total {
            return Err(err(400, "chunk doesn't fit the file"));
        }
        self.claim()?;
        let folder = &self.shared.folder;
        let dest = folder.path(&rel).map_err(|e| err(400, e))?;
        let part = folder.partial_path(&device_id, &rel, total, mtime);
        fs::create_dir_all(part.parent().unwrap()).map_err(|e| err(500, e.to_string()))?;
        let lock = folder.part_lock(&part);
        let _guard = lock.lock().unwrap();
        let have = fs::metadata(&part).map(|m| m.len() as i64).unwrap_or(0);
        if have != offset {
            return Err(HttpError(409, "offset mismatch".into(), Some(json!({"offset": have}))));
        }
        let mut out = fs::OpenOptions::new().create(true).append(true).open(&part).map_err(|e| err(500, e.to_string()))?;
        let mut reader = request.as_reader().take(length as u64);
        let mut buf = vec![0u8; CHUNK];
        let mut got = 0i64;
        loop {
            let n = reader.read(&mut buf).map_err(|e| err(400, e.to_string()))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(|e| err(500, e.to_string()))?;
            got += n as i64;
            self.shared.hub.progress(&rel, offset + got);
        }
        drop(out);
        if got != length {
            return Err(err(400, "upload cut short"));
        }
        let have = offset + length;
        let complete = have == total;
        if complete {
            util::set_mtime_ns(&part, mtime).map_err(|e| err(500, e.to_string()))?;
            fs::create_dir_all(dest.parent().unwrap()).map_err(|e| err(500, e.to_string()))?;
            {
                let _folder_guard = folder.lock();
                folder.set_aside(&rel).map_err(|e| err(500, e.to_string()))?;
                fs::rename(&part, &dest).map_err(|e| err(500, e.to_string()))?;
                folder.update_state_locked(&self.key(&device_id), &[(rel.clone(), Some((total, mtime)))]);
            }
            self.shared.hub.wifi_received(&device_id, &rel);
            log::info!("<- {rel}");
        }
        ok(json!({"ok": true, "offset": have, "complete": complete}))
    }

    fn done(&self, request: &mut Request) -> Reply {
        let (device_id, name) = self.auth(request)?;
        let body = read_json(request)?;
        let mut changes = Vec::new();
        for item in body["received"].as_array().cloned().unwrap_or_default() {
            let parsed = (|| Some((item.get(0)?.as_str()?.to_string(), item.get(1)?.as_i64()?, item.get(2)?.as_i64()?)))();
            let Some((rel, size, mtime)) = parsed else { return Err(err(400, "bad received entry")) };
            clean_rel(&rel).map_err(|_| err(400, "bad received entry"))?;
            changes.push((rel, Some((size, mtime))));
        }
        if !changes.is_empty() {
            self.shared.folder.update_state(&self.key(&device_id), &changes);
            for (rel, _) in &changes {
                log::info!("-> {rel}");
            }
        }
        self.shared.folder.release("wifi");
        let summary: Summary = body["summary"]
            .as_object()
            .map(|m| m.iter().filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n))).collect())
            .unwrap_or_default();
        let received: Vec<String> = changes.into_iter().map(|(rel, _)| rel).collect();
        self.shared.hub.wifi_done(&device_id, &received, &summary);
        self.shared.hub.synced("wifi", &name, &summary);
        ok(json!({"ok": true}))
    }

    fn rename(&self, request: &mut Request) -> Reply {
        let (device_id, _) = self.auth(request)?;
        let body = read_json(request)?;
        let (from, to) = (body["from"].as_str().unwrap_or(""), body["to"].as_str().unwrap_or(""));
        clean_rel(from).map_err(|e| err(400, e))?;
        clean_rel(to).map_err(|e| err(400, e))?;
        let folder = &self.shared.folder;
        let _guard = folder.lock();
        let moved = folder.move_file(from, to);
        if moved {
            let key = self.key(&device_id);
            let mut state = folder.load_state(&key);
            if let Some(v) = state.remove(from) {
                state.insert(to.to_string(), v);
                folder.save_state(&key, &state);
            }
            log::info!("renamed {from} -> {to}");
        }
        ok(json!({"ok": true, "moved": moved}))
    }

    fn delete(&self, request: &mut Request) -> Reply {
        let (device_id, _) = self.auth(request)?;
        let body = read_json(request)?;
        let rel = body["path"].as_str().unwrap_or("").to_string();
        clean_rel(&rel).map_err(|e| err(400, e))?;
        let folder = &self.shared.folder;
        let _guard = folder.lock();
        folder.set_aside(&rel).map_err(|e| err(500, e.to_string()))?;
        folder.update_state_locked(&self.key(&device_id), &[(rel.clone(), None)]);
        log::info!("set aside {rel}");
        ok(json!({"ok": true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const S: i64 = 1_000_000_000;

    struct Rig {
        _tmp: tempfile::TempDir,
        root: std::path::PathBuf,
        shared: Arc<Shared>,
        server: WifiServer,
        token: Option<String>,
        shown: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.server.stop();
        }
    }

    fn rig() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("share");
        let shown = Arc::new(Mutex::new(Vec::new()));
        let sink = shown.clone();
        let hub = Arc::new(Hub::new(
            &tmp.path().join("config.json"),
            Box::new(move |t, m| sink.lock().unwrap().push((t.to_string(), m.to_string()))),
            120.0,
        ));
        let folder = Arc::new(Folder::new(&root).unwrap());
        hub.set_root(Some(root.clone()));
        let shared = Arc::new(Shared {
            folder,
            devices: Arc::new(Devices::open(&tmp.path().join("devices.json"))),
            pairing: Arc::new(Pairing::default()),
            hub,
            pc_name: "Test PC".into(),
            changes: Arc::new(Changes::default()),
        });
        let server = WifiServer::start(shared.clone(), 0).unwrap();
        Rig { _tmp: tmp, root, shared, server, token: None, shown }
    }

    impl Rig {
        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.server.port)
        }

        fn req(&self, method: &str, path: &str) -> ureq::Request {
            let r = ureq::request(method, &self.url(path));
            match &self.token {
                Some(t) => r.set("Authorization", &format!("Bearer {t}")),
                None => r,
            }
        }

        fn post(&self, path: &str, body: Value) -> Result<Value, (u16, Value)> {
            match self.req("POST", path).send_json(body) {
                Ok(r) => Ok(r.into_json().unwrap()),
                Err(ureq::Error::Status(code, r)) => Err((code, r.into_json().unwrap_or(Value::Null))),
                Err(e) => panic!("{e}"),
            }
        }

        fn pair(&mut self) {
            self.post("/api/pair/request", json!({"name": "Test Phone"})).unwrap();
            let code = self.shared.pairing.current().unwrap();
            let reply = self.post("/api/pair/confirm", json!({"device_id": "dev-1", "name": "Test Phone", "code": code})).unwrap();
            self.token = Some(reply["token"].as_str().unwrap().to_string());
        }

        fn put(&self, rel: &str, data: &[u8], mtime: i64, extra: &[(&str, String)]) -> Result<Value, (u16, Value)> {
            let mut r = self.req("PUT", &format!("/api/file?path={}", rel.replace(' ', "%20"))).set("X-Mtime-Ns", &mtime.to_string());
            for (k, v) in extra {
                r = r.set(k, v);
            }
            match r.send_bytes(data) {
                Ok(r) => Ok(r.into_json().unwrap()),
                Err(ureq::Error::Status(code, r)) => Err((code, r.into_json().unwrap_or(Value::Null))),
                Err(e) => panic!("{e}"),
            }
        }

        fn write(&self, rel: &str, data: &[u8]) -> std::path::PathBuf {
            let p = self.root.join(rel.replace('/', "\\"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, data).unwrap();
            p
        }
    }

    fn ops(actions: &Value) -> Vec<(String, String)> {
        actions.as_array().unwrap().iter().map(|a| (a["op"].as_str().unwrap().into(), a["path"].as_str().unwrap().into())).collect()
    }

    #[test]
    fn info_is_open_and_requests_need_pairing() {
        let mut r = rig();
        let info: Value = ureq::get(&r.url("/api/info")).call().unwrap().into_json().unwrap();
        assert_eq!((info["paired"].as_bool(), info["version"].as_i64()), (Some(false), Some(1)));
        assert_eq!(r.post("/api/sync/plan", json!({"files": {}})).unwrap_err().0, 401);
        r.pair();
        let info: Value = r.req("GET", "/api/info").call().unwrap().into_json().unwrap();
        assert_eq!(info["paired"], json!(true));
    }

    #[test]
    fn pairing_code_is_shown_and_wrong_codes_lock_out() {
        let r = rig();
        r.post("/api/pair/request", json!({"name": "Test Phone"})).unwrap();
        let code = r.shared.pairing.current().unwrap();
        assert!(r.shown.lock().unwrap()[0].1.contains(&code)); // pairing codes always show
        for _ in 0..5 {
            assert_eq!(r.post("/api/pair/confirm", json!({"device_id": "x", "code": "wrong", "name": "x"})).unwrap_err().0, 403);
        }
        assert!(r.post("/api/pair/confirm", json!({"device_id": "x", "code": code, "name": "x"})).is_err());
    }

    #[test]
    fn full_sync_round_trip() {
        let mut r = rig();
        r.pair();
        let pc_file = r.write("from-pc.txt", b"hello phone");
        let pc_mtime = util::mtime_ns(&pc_file).unwrap();
        let plan = r.post("/api/sync/plan", json!({"files": {"sub/from-phone.txt": [9, 7 * S], "bad:name.txt": [1, S]}})).unwrap();
        assert_eq!(plan["skipped"], json!(["bad:name.txt"]));
        assert_eq!(ops(&plan["actions"]), vec![("download".into(), "from-pc.txt".into()), ("upload".into(), "sub/from-phone.txt".into())]);

        // phone -> PC
        r.put("sub/from-phone.txt", b"hello pc!", 7 * S, &[]).unwrap();
        let up = r.root.join("sub\\from-phone.txt");
        assert_eq!(fs::read(&up).unwrap(), b"hello pc!");
        assert_eq!(util::mtime_ns(&up).unwrap() / S, 7);
        // PC -> phone
        let resp = r.req("GET", "/api/file?path=from-pc.txt").call().unwrap();
        assert_eq!(resp.header("X-Mtime-Ns").unwrap().parse::<i64>().unwrap(), pc_mtime);
        let mut body = Vec::new();
        resp.into_reader().read_to_end(&mut body).unwrap();
        assert_eq!(body, b"hello phone");
        r.post("/api/sync/done", json!({"received": [["from-pc.txt", 11, pc_mtime]], "summary": {"to_phone": 1, "to_pc": 1}})).unwrap();
        let entry = &r.shared.hub.history(1)[0];
        assert_eq!(entry["summary"]["to_pc"], json!(1));

        // nothing left to do
        let both = json!({"from-pc.txt": [11, pc_mtime], "sub/from-phone.txt": [9, 7 * S]});
        assert_eq!(r.post("/api/sync/plan", json!({"files": both})).unwrap()["actions"], json!([]));

        // deleted on the phone: deleted on the PC too, kept aside
        let only_one = json!({"sub/from-phone.txt": [9, 7 * S]});
        let actions = r.post("/api/sync/plan", json!({"files": only_one})).unwrap()["actions"].clone();
        assert_eq!(actions, json!([{"op": "deleted_on_pc", "path": "from-pc.txt", "label": "deleted"}]));
        assert!(!pc_file.exists());
        // deleted on the PC (its last file): the phone is asked to delete its copy
        fs::remove_file(&up).unwrap();
        let actions = r.post("/api/sync/plan", json!({"files": only_one})).unwrap()["actions"].clone();
        assert_eq!(ops(&actions), vec![("delete".into(), "sub/from-phone.txt".into())]);
    }

    #[test]
    fn conflicts_keep_both() {
        let mut r = rig();
        r.pair();
        r.write("a.txt", b"pc version");
        let plan = r.post("/api/sync/plan", json!({"files": {"a.txt": [3, 5 * S]}})).unwrap();
        assert_eq!(
            ops(&plan["actions"]),
            vec![("rename".into(), "a.txt".into()), ("upload".into(), "a (iPhone).txt".into()), ("download".into(), "a.txt".into())]
        );
    }

    #[test]
    fn uploads_resume_in_chunks() {
        let mut r = rig();
        r.pair();
        let data = b"0123456789";
        let have = || -> i64 {
            let v: Value = r.req("GET", &format!("/api/upload?path=big.bin&size=10&mtime={}", 3 * S)).call().unwrap().into_json().unwrap();
            v["offset"].as_i64().unwrap()
        };
        assert_eq!(have(), 0);
        let total = ("X-Total-Size", "10".to_string());
        let first = r.put("big.bin", &data[..4], 3 * S, &[total.clone(), ("X-Offset", "0".into())]).unwrap();
        assert_eq!((first["offset"].as_i64(), first["complete"].as_bool()), (Some(4), Some(false)));
        assert_eq!(have(), 4);
        // a stale chunk is refused with where to carry on
        let (code, body) = r.put("big.bin", &data[..4], 3 * S, &[total.clone(), ("X-Offset", "0".into())]).unwrap_err();
        assert_eq!((code, body["offset"].as_i64()), (409, Some(4)));
        let last = r.put("big.bin", &data[4..], 3 * S, &[total, ("X-Offset", "4".into())]).unwrap();
        assert_eq!(last["complete"], json!(true));
        assert_eq!(fs::read(r.root.join("big.bin")).unwrap(), data);
    }

    #[test]
    fn downloads_resume_from_an_offset() {
        let mut r = rig();
        r.pair();
        r.write("d.txt", b"abcdef");
        let resp = r.req("GET", "/api/file?path=d.txt").set("Range", "bytes=2-").call().unwrap();
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.header("Content-Range"), Some("bytes 2-5/6"));
        assert_eq!(resp.into_string().unwrap(), "cdef");
        match r.req("GET", "/api/file?path=d.txt").set("Range", "bytes=6-").call() {
            Err(ureq::Error::Status(416, _)) => {}
            other => panic!("expected 416, got {:?}", other.map(|r| r.status())),
        }
    }

    #[test]
    fn rename_and_delete_from_the_app() {
        let mut r = rig();
        r.pair();
        r.write("Docs/a.txt", b"x");
        assert_eq!(r.post("/api/rename", json!({"from": "Docs/a.txt", "to": "Docs/b.txt"})).unwrap()["moved"], json!(true));
        assert!(r.root.join("Docs\\b.txt").exists());
        r.post("/api/delete", json!({"path": "Docs/b.txt"})).unwrap();
        assert!(!r.root.join("Docs\\b.txt").exists());
        assert_eq!(r.post("/api/rename", json!({"from": "../x", "to": "y"})).unwrap_err().0, 400);
    }

    #[test]
    fn paths_with_spaces_and_unicode_arrive_intact() {
        let mut r = rig();
        r.pair();
        r.write("Photos & Videos/ünï cödé.txt", b"u");
        let path = "/api/file?path=Photos%20%26%20Videos/%C3%BCn%C3%AF%20c%C3%B6d%C3%A9.txt";
        assert_eq!(r.req("GET", path).call().unwrap().into_string().unwrap(), "u");
    }

    #[test]
    fn paused_or_cable_busy_refuses_wifi() {
        let mut r = rig();
        r.pair();
        r.shared.hub.change(Some(true), None, None).unwrap();
        let (code, body) = r.post("/api/sync/plan", json!({"files": {}})).unwrap_err();
        assert_eq!(code, 503);
        assert!(body["error"].as_str().unwrap().contains("paused"));
        r.shared.hub.change(Some(false), None, None).unwrap();
        assert!(r.shared.folder.claim("cable", 60));
        let (code, body) = r.post("/api/sync/plan", json!({"files": {}})).unwrap_err();
        assert_eq!(code, 503);
        assert!(body["error"].as_str().unwrap().contains("cable"));
        r.shared.folder.release("cable");
        r.post("/api/sync/plan", json!({"files": {}})).unwrap();
        assert!(!r.shared.folder.claim("cable", 60)); // Wi-Fi holds it until done
        r.post("/api/sync/done", json!({"received": []})).unwrap();
        assert!(r.shared.folder.claim("cable", 60));
    }

    #[test]
    fn state_follows_the_phone_folder_id() {
        let mut r = rig();
        r.pair();
        r.write("a.txt", b"x");
        r.post("/api/sync/plan", json!({"files": {}, "folder_id": "FOLDER-1234"})).unwrap();
        assert_eq!(r.shared.devices.state_key("dev-1"), "FOLDER-1234");
        assert!(r.shared.folder.state_file("FOLDER-1234").exists());
        assert!(!r.shared.folder.state_file("dev-1").exists());
    }

    #[test]
    fn an_open_app_hears_about_changes_at_once() {
        let mut r = rig();
        r.pair();
        let get = |path: &str| -> i64 { r.req("GET", path).call().unwrap().into_json::<Value>().unwrap()["version"].as_i64().unwrap() };
        assert_eq!(get("/api/changes"), 0); // without `since`: at once
        let started = Instant::now();
        assert_eq!(get("/api/changes?since=0&wait=1"), 0); // nothing changed: after the wait
        assert!(started.elapsed() >= Duration::from_millis(900));
        let changes = r.shared.changes.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            changes.bump();
        });
        let started = Instant::now();
        assert_eq!(get("/api/changes?since=0&wait=10"), 1); // a change: right away
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(r.req("GET", "/api/changes").set("Authorization", "Bearer nope").call().unwrap_err().kind(), ureq::ErrorKind::HTTP);
    }

    #[test]
    fn loose_files_stay_in_the_root() {
        let mut r = rig();
        r.pair();
        r.write("pc.pdf", b"x");
        let plan = r.post("/api/sync/plan", json!({"files": {"IMG_1.HEIC": [5, S]}})).unwrap();
        assert!(r.root.join("pc.pdf").exists());
        assert_eq!(ops(&plan["actions"]), vec![("upload".into(), "IMG_1.HEIC".into()), ("download".into(), "pc.pdf".into())]);
    }
}
