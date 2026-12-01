//! Ferry over the USB cable.
//!
//! While the iPhone is plugged in, the PC syncs its folder with On My iPhone > Pages > Ferry
//! through Apple's USB driver. The PC plays both parts: it makes the same plan a Wi-Fi sync gets
//! and carries out the phone's part itself, so the rules, the record of the last sync and the
//! 30-day safety net are the same either way. The Ferry app doesn't need to be open, or installed.
//!
//! The phone folder carries its own id in a hidden ".ferry/id" file; the record on the PC is kept
//! per phone folder, so cable and Wi-Fi syncs (the app reads the same id) pick up from each other.

use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::hub::{Hub, HistoryFile};
use crate::rules::{clean_rel, skip_name, summarize, Files, Summary};
use crate::store::{plan_sync, Folder, META_DIR};
use crate::usb::{self, Afc, Lockdown, UsbError};
use crate::util;

pub const PAGES: &str = "com.apple.Pages";
pub const ROOT: &str = "/Documents/Ferry";
/// how often to look for a phone being plugged in
const POLL: Duration = Duration::from_secs(2);
/// how often to look for changes on a plugged-in phone (changes on the PC sync at once)
const PHONE_POLL: Duration = Duration::from_secs(2);
/// how often to tell the app on the phone that it's connected by cable
const STATUS_EVERY: Duration = Duration::from_secs(4);
/// how long one cable sync may hold the folder before a Wi-Fi sync may take over
const CLAIM_SECONDS: u64 = 6 * 3600;

/// The Ferry folder inside Pages, reached over AFC.
pub struct PhoneFolder {
    pub afc: Box<dyn Afc>,
    root: String,
    meta: String,
    /// the PC named in the note for the app, once the cable watcher has written one
    note_pc: Option<String>,
}

impl PhoneFolder {
    pub fn new(mut afc: Box<dyn Afc>) -> usb::Result<PhoneFolder> {
        let meta = format!("{ROOT}/{META_DIR}");
        afc.makedirs(&meta)?;
        Ok(PhoneFolder { afc, root: ROOT.into(), meta, note_pc: None })
    }

    fn path(&self, rel: &str) -> usb::Result<String> {
        clean_rel(rel).map_err(UsbError::Device)?;
        Ok(format!("{}/{rel}", self.root))
    }

    /// The id of this folder, made the first time.
    pub fn folder_id(&mut self) -> usb::Result<String> {
        let file = format!("{}/id", self.meta);
        if self.afc.stat(&file)?.is_some() {
            let text = String::from_utf8_lossy(&self.afc.read_bytes(&file)?).trim().to_string();
            if !text.is_empty() {
                return Ok(text);
            }
        }
        let id = new_uuid();
        self.afc.write_bytes(&file, id.as_bytes())?;
        Ok(id)
    }

    /// Leaves a note for the Ferry app: this PC is connected by cable. The app takes it as "still
    /// connected" for a few seconds, or for a few minutes when it says files are being copied
    /// (the PC can't refresh it in the middle of a long copy).
    pub fn write_status(&mut self, pc_name: &str, copying: bool) -> usb::Result<()> {
        self.note_pc = Some(pc_name.to_string());
        let note = serde_json::json!({"pc": pc_name, "at": util::now_epoch(), "copying": copying});
        let file = format!("{}/cable.json", self.meta);
        self.afc.write_bytes(&format!("{file}.part"), note.to_string().as_bytes())?;
        if self.afc.stat(&file)?.is_some() {
            self.afc.remove(&file)?;
        }
        self.afc.rename(&format!("{file}.part"), &file)
    }

    /// {rel: (size, mtime)} for every synced file, like scan() on the PC.
    pub fn scan(&mut self) -> usb::Result<Files> {
        let mut files = Files::new();
        let mut pending = vec![String::new()];
        while let Some(rel_dir) = pending.pop() {
            let dir = if rel_dir.is_empty() { self.root.clone() } else { format!("{}/{rel_dir}", self.root) };
            for name in self.afc.listdir(&dir)? {
                if skip_name(&name) {
                    continue;
                }
                let rel = if rel_dir.is_empty() { name } else { format!("{rel_dir}/{name}") };
                match self.afc.stat(&format!("{}/{rel}", self.root))? {
                    Some(st) if st.is_dir => pending.push(rel),
                    Some(st) if st.is_file => {
                        files.insert(rel, (st.size, st.mtime));
                    }
                    _ => {}
                }
            }
        }
        Ok(files)
    }

    pub fn info(&mut self, rel: &str) -> usb::Result<Option<(i64, i64)>> {
        let path = self.path(rel)?;
        Ok(self.afc.stat(&path)?.filter(|s| s.is_file).map(|s| (s.size, s.mtime)))
    }

    fn make_parent(&mut self, rel: &str) -> usb::Result<()> {
        if let Some((parent, _)) = self.path(rel)?.rsplit_once('/') {
            self.afc.makedirs(parent)?;
        }
        Ok(())
    }

    pub fn move_file(&mut self, old: &str, new: &str, prune: bool) -> usb::Result<()> {
        self.make_parent(new)?;
        let (from, to) = (self.path(old)?, self.path(new)?);
        self.afc.rename(&from, &to)?;
        if prune {
            self.prune_empty_parents(old);
        }
        Ok(())
    }

    pub fn prune_empty_parents(&mut self, rel: &str) {
        let mut parts: Vec<&str> = rel.split('/').collect();
        parts.pop();
        while !parts.is_empty() {
            let folder = format!("{}/{}", self.root, parts.join("/"));
            match self.afc.listdir(&folder) {
                Ok(children) if children.is_empty() => {
                    if self.afc.remove(&folder).is_err() {
                        return;
                    }
                }
                _ => return,
            }
            parts.pop();
        }
    }

    /// Moves the phone's copy into .ferry/replaced/<stamp>/ so it can be recovered for 30 days.
    pub fn set_aside(&mut self, rel: &str, stamp: &str) -> usb::Result<()> {
        if self.info(rel)?.is_none() {
            return Ok(());
        }
        let mut dest = format!("{}/replaced/{stamp}/{rel}", self.meta);
        if let Some((parent, _)) = dest.rsplit_once('/') {
            self.afc.makedirs(parent)?;
        }
        if self.afc.stat(&dest)?.is_some() {
            let (base, name) = dest.rsplit_once('/').unwrap();
            let (stem, ext) = match name.rfind('.') {
                Some(i) if i > 0 => (&name[..i], &name[i..]),
                _ => (name, ""),
            };
            dest = format!("{base}/{stem}-{}{ext}", util::random_hex(6));
        }
        let from = self.path(rel)?;
        self.afc.rename(&from, &dest)
    }

    pub fn purge_replaced(&mut self, now: chrono::NaiveDateTime) -> usb::Result<()> {
        let base = format!("{}/replaced", self.meta);
        if self.afc.stat(&base)?.is_none() {
            return Ok(());
        }
        let cutoff = now - chrono::Duration::days(crate::store::KEEP_REPLACED_DAYS);
        for name in self.afc.listdir(&base)? {
            if util::parse_stamp(&name).map(|t| t < cutoff).unwrap_or(false) {
                self.afc.remove_all(&format!("{base}/{name}"))?;
            }
        }
        Ok(())
    }
}

fn new_uuid() -> String {
    let h = util::random_hex(32).to_uppercase();
    format!("{}-{}-4{}-{}-{}", &h[0..8], &h[8..12], &h[13..16], &h[16..20], &h[20..32])
}

/// One sync of the PC folder with the phone folder; returns its counts. A lost connection ends
/// it; a file that fails on its own is counted and skipped. Progress and history go to the hub.
pub fn run_sync(folder: &Folder, phone: &mut PhoneFolder, hub: &Hub, name: &str) -> usb::Result<Summary> {
    let key = phone.folder_id()?;
    hub.name_phone(&key, name);
    phone.purge_replaced(chrono::Local::now().naive_local())?;
    let mut files = phone.scan()?;
    let actions = plan_sync(folder, &key, &mut files);
    let mut transfers = BTreeMap::new();
    for a in &actions {
        match a.op.as_str() {
            "download" => {
                transfers.insert(a.path.clone(), ("down".to_string(), a.size.unwrap_or(0)));
            }
            "upload" => {
                transfers.insert(a.path.clone(), ("up".to_string(), files.get(&a.path).map(|f| f.0).unwrap_or(0)));
            }
            _ => {}
        }
    }
    if !transfers.is_empty() {
        hub.begin("cable", name, transfers);
        if let Some(pc) = phone.note_pc.clone() {
            phone.write_status(&pc, true)?;
        }
    }
    let stamp = util::stamp();
    let mut failed = 0;
    let mut done: Vec<HistoryFile> =
        actions.iter().filter(|a| a.op == "moved_on_pc" || a.op == "deleted_on_pc").map(HistoryFile::from_action).collect();
    // first the moves and deletions, as the app does, then the copies
    let ordered = actions
        .iter()
        .filter(|a| a.op == "rename" || a.op == "delete")
        .chain(actions.iter().filter(|a| a.op == "upload" || a.op == "download"));
    let mut outcome = Ok(());
    for action in ordered {
        let rel = action.path.as_str();
        let result = match action.op.as_str() {
            "rename" => {
                let to = action.to.clone().unwrap_or_default();
                phone.move_file(rel, &to, action.prune.unwrap_or(true)).map(|_| log::info!("moved on the iPhone: {rel} -> {to}"))
            }
            "delete" => phone.set_aside(rel, &stamp).map(|_| {
                phone.prune_empty_parents(rel);
                log::info!("deleted on the iPhone: {rel}");
            }),
            "upload" => phone_to_pc(folder, phone, hub, &key, rel),
            _ => pc_to_phone(folder, phone, hub, &key, rel, &stamp),
        };
        match result {
            Ok(()) => {
                if action.op == "upload" || action.op == "download" {
                    hub.file_done(rel);
                }
                done.push(HistoryFile::from_action(action));
            }
            Err(UsbError::Lost(e)) => {
                outcome = Err(UsbError::Lost(e));
                break;
            }
            Err(e) => {
                failed += 1;
                log::warn!("failed: {} {rel} ({e})", action.op);
            }
        }
    }
    let summary = summarize(&actions, failed);
    hub.end();
    hub.record("cable", name, &summary, &done);
    if !done.is_empty() {
        hub.forget_stats();
    }
    outcome.map(|_| summary)
}

fn phone_to_pc(folder: &Folder, phone: &mut PhoneFolder, hub: &Hub, key: &str, rel: &str) -> usb::Result<()> {
    let (size, mtime) = phone.info(rel)?.ok_or_else(|| UsbError::Device(format!("{rel} is gone from the iPhone")))?;
    let dest = folder.path(rel).map_err(UsbError::Device)?;
    let part = folder.root.join(META_DIR).join("partial").join(format!("cable-{}", &util::sha256_hex(&format!("{key}|{rel}"))[..24]));
    fs::create_dir_all(part.parent().unwrap()).map_err(UsbError::Local)?;
    let result = (|| {
        let from = phone.path(rel)?;
        phone.afc.download(&from, &part, &mut |n| hub.progress(rel, n))?;
        if fs::metadata(&part).map_err(UsbError::Local)?.len() as i64 != size {
            return Err(UsbError::Device(format!("{rel} changed while it was copied")));
        }
        util::set_mtime_ns(&part, mtime).map_err(UsbError::Local)?;
        fs::create_dir_all(dest.parent().unwrap()).map_err(UsbError::Local)?;
        let _guard = folder.lock();
        folder.set_aside(rel).map_err(UsbError::Local)?;
        fs::rename(&part, &dest).map_err(UsbError::Local)?;
        folder.update_state_locked(key, &[(rel.to_string(), Some((size, mtime)))]);
        Ok(())
    })();
    let _ = fs::remove_file(&part);
    result.map(|_| log::info!("<- {rel}"))
}

fn pc_to_phone(folder: &Folder, phone: &mut PhoneFolder, hub: &Hub, key: &str, rel: &str, stamp: &str) -> usb::Result<()> {
    let src = folder.path(rel).map_err(UsbError::Device)?;
    let meta = fs::metadata(&src).map_err(UsbError::Local)?;
    let mtime = meta.modified().map(util::to_ns).map_err(UsbError::Local)?;
    phone.set_aside(rel, stamp)?;
    phone.make_parent(rel)?;
    let to = phone.path(rel)?;
    phone.afc.upload(&src, &to, &mut |n| hub.progress(rel, n))?;
    phone.afc.set_mtime(&to, mtime)?;
    folder.update_state(key, &[(rel.to_string(), Some((meta.len() as i64, mtime)))]);
    log::info!("-> {rel}");
    Ok(())
}

// ---------------------------------------------------------------------------- the device

/// Connects to the plugged-in iPhone: (its Ferry folder in Pages, its name).
pub fn open_phone(device_id: u64, udid: &str) -> usb::Result<(PhoneFolder, String)> {
    let mut lockdown = Lockdown::open(device_id, udid)?;
    let name = lockdown.device_name();
    if !lockdown.file_sharing_apps()?.iter().any(|a| a == PAGES) {
        return Err(UsbError::Device("install Apple's free Pages app on the iPhone; Ferry keeps its folder inside it".into()));
    }
    let afc = lockdown.app_documents(PAGES)?;
    Ok((PhoneFolder::new(Box::new(afc))?, name))
}

/// Syncs with a connected phone unless syncing is paused, the cable is off or Wi-Fi is syncing.
pub fn sync_with(folder: &Folder, hub: &Hub, phone: &mut PhoneFolder, name: &str) -> usb::Result<Option<Summary>> {
    if hub.paused() || !hub.cable_enabled() || !folder.claim("cable", CLAIM_SECONDS) {
        return Ok(None);
    }
    hub.set_cable("syncing", Some(name), None);
    let result = run_sync(folder, phone, hub, name);
    hub.set_cable("plugged", Some(name), None);
    folder.release("cable");
    result.map(Some)
}

fn changed(summary: &Summary) -> bool {
    summary.values().any(|n| *n != 0)
}

/// The phone that's plugged in, kept connected while it stays plugged in: connecting (a lockdown
/// session and finding Pages) takes about a second, a sync of an unchanged folder much less.
struct Session {
    udid: String,
    phone: PhoneFolder,
    name: String,
    last_status: Option<Instant>,
}

/// Syncs whenever an iPhone is plugged in, then every couple of seconds while it stays plugged
/// in, and at once when something changes in the PC folder (`pc_changes`).
pub fn watch(folder: Arc<Folder>, hub: Arc<Hub>, pc_name: String, pc_changes: Receiver<()>, stop: Arc<AtomicBool>) {
    let mut session: Option<Session> = None;
    let mut problem: Option<String> = None;
    let mut service_down = false;
    let wait = |timeout: Duration| -> bool {
        // true when the PC folder changed; drains a burst of changes into one sync
        let changed = pc_changes.recv_timeout(timeout).is_ok();
        while pc_changes.try_recv().is_ok() {}
        changed
    };
    while !stop.load(Ordering::Relaxed) {
        if !hub.cable_enabled() {
            hub.set_cable("off", None, None);
            session = None;
            wait(POLL);
            continue;
        }
        let devices = match usb::list_devices() {
            Ok(d) => {
                service_down = false;
                d
            }
            Err(_) => {
                if !service_down {
                    log::warn!("Apple Mobile Device Service not reachable; the cable sync is off until the Apple Devices app is installed");
                    service_down = true;
                }
                hub.set_cable("no_service", None, None);
                session = None;
                thread::sleep(Duration::from_secs(10));
                continue;
            }
        };
        let Some((device_id, udid)) = devices.into_iter().next() else {
            if session.take().is_some() {
                log::info!("iPhone unplugged");
            }
            problem = None;
            hub.set_cable("none", None, None);
            wait(POLL);
            continue;
        };
        if session.as_ref().map(|s| s.udid != udid).unwrap_or(true) {
            match open_phone(device_id, &udid) {
                Ok((phone, name)) => {
                    log::info!("{name} plugged in");
                    hub.set_cable("plugged", Some(&name), None);
                    session = Some(Session { udid: udid.clone(), phone, name, last_status: None });
                }
                Err(e) => {
                    report(&hub, &mut problem, None, &e);
                    wait(POLL);
                    continue;
                }
            }
        }
        let s = session.as_mut().unwrap();
        let mut ok = true;
        match sync_with(&folder, &hub, &mut s.phone, &s.name) {
            Ok(Some(summary)) => {
                if changed(&summary) {
                    hub.synced("cable", &s.name, &summary);
                }
                problem = None;
            }
            Ok(None) => {}
            Err(e) => {
                report(&hub, &mut problem, Some(&s.name), &e);
                ok = false;
            }
        }
        // tell the app on the phone it's connected by cable, even without Wi-Fi
        if ok && s.last_status.map(|t| t.elapsed() >= STATUS_EVERY).unwrap_or(true) {
            match s.phone.write_status(&pc_name, false) {
                Ok(()) => s.last_status = Some(Instant::now()),
                Err(_) => ok = false,
            }
        }
        if !ok {
            session = None; // connect afresh next time
        }
        wait(PHONE_POLL);
    }
}

fn report(hub: &Hub, problem: &mut Option<String>, name: Option<&str>, e: &UsbError) {
    let msg = e.to_string();
    hub.set_cable("problem", name, Some(&msg));
    if problem.as_deref() != Some(msg.as_str()) {
        log::warn!("cable sync failed: {msg}");
        if matches!(e, UsbError::Device(_)) {
            hub.problem("Ferry couldn't sync over the cable", &msg);
        }
        *problem = Some(msg);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::usb::Stat;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;
    use std::sync::Mutex;

    pub const T0: i64 = 1_700_000_000_000_000_000;

    /// An in-memory phone answering the AFC calls the cable sync makes.
    #[derive(Clone, Default)]
    pub struct FakeAfc {
        pub files: Arc<Mutex<BTreeMap<String, (Vec<u8>, i64)>>>,
        pub dirs: Arc<Mutex<BTreeSet<String>>>,
    }

    fn parent(p: &str) -> String {
        match p.rfind('/') {
            Some(0) | None => "/".into(),
            Some(i) => p[..i].to_string(),
        }
    }

    fn missing() -> UsbError {
        UsbError::Afc(8)
    }

    impl FakeAfc {
        pub fn new() -> FakeAfc {
            let f = FakeAfc::default();
            f.dirs.lock().unwrap().extend(["/".to_string(), "/Documents".to_string()]);
            f
        }

        pub fn put(&self, rel: &str, data: &[u8], mtime: i64) {
            let path = format!("{ROOT}/{rel}");
            let mut me = self.clone();
            me.makedirs(&parent(&path)).unwrap();
            self.files.lock().unwrap().insert(path, (data.to_vec(), mtime));
        }

        pub fn get(&self, rel: &str) -> Option<Vec<u8>> {
            self.files.lock().unwrap().get(&format!("{ROOT}/{rel}")).map(|f| f.0.clone())
        }

        pub fn mtime(&self, rel: &str) -> Option<i64> {
            self.files.lock().unwrap().get(&format!("{ROOT}/{rel}")).map(|f| f.1)
        }

        pub fn has_dir(&self, path: &str) -> bool {
            self.dirs.lock().unwrap().contains(path)
        }

        pub fn paths(&self) -> Vec<String> {
            self.files.lock().unwrap().keys().cloned().collect()
        }
    }

    fn now_ns() -> i64 {
        util::to_ns(std::time::SystemTime::now())
    }

    impl Afc for FakeAfc {
        fn listdir(&mut self, path: &str) -> usb::Result<Vec<String>> {
            if !self.dirs.lock().unwrap().contains(path) {
                return Err(missing());
            }
            let files = self.files.lock().unwrap();
            let dirs = self.dirs.lock().unwrap();
            Ok(files
                .keys()
                .chain(dirs.iter())
                .filter(|p| p.as_str() != path && parent(p) == path)
                .map(|p| p.rsplit('/').next().unwrap().to_string())
                .collect())
        }

        fn stat(&mut self, path: &str) -> usb::Result<Option<Stat>> {
            if self.dirs.lock().unwrap().contains(path) {
                return Ok(Some(Stat { is_dir: true, is_file: false, size: 0, mtime: 0 }));
            }
            Ok(self.files.lock().unwrap().get(path).map(|(d, m)| Stat { is_dir: false, is_file: true, size: d.len() as i64, mtime: *m }))
        }

        fn makedirs(&mut self, path: &str) -> usb::Result<()> {
            let mut dirs = self.dirs.lock().unwrap();
            let mut p = path.to_string();
            while !dirs.contains(&p) {
                dirs.insert(p.clone());
                p = parent(&p);
            }
            Ok(())
        }

        fn remove(&mut self, path: &str) -> usb::Result<()> {
            if self.files.lock().unwrap().remove(path).is_some() {
                return Ok(());
            }
            if self.dirs.lock().unwrap().contains(path) {
                if !self.listdir(path)?.is_empty() {
                    return Err(UsbError::Afc(1));
                }
                self.dirs.lock().unwrap().remove(path);
                return Ok(());
            }
            Err(missing())
        }

        fn remove_all(&mut self, path: &str) -> usb::Result<()> {
            let prefix = format!("{path}/");
            self.files.lock().unwrap().retain(|p, _| p != path && !p.starts_with(&prefix));
            self.dirs.lock().unwrap().retain(|p| p != path && !p.starts_with(&prefix));
            Ok(())
        }

        fn rename(&mut self, src: &str, dst: &str) -> usb::Result<()> {
            if !self.dirs.lock().unwrap().contains(&parent(dst)) {
                return Err(missing());
            }
            let mut files = self.files.lock().unwrap();
            let f = files.remove(src).ok_or_else(missing)?;
            files.insert(dst.to_string(), f);
            Ok(())
        }

        fn set_mtime(&mut self, path: &str, mtime_ns: i64) -> usb::Result<()> {
            self.files.lock().unwrap().get_mut(path).ok_or_else(missing)?.1 = mtime_ns;
            Ok(())
        }

        fn read_bytes(&mut self, path: &str) -> usb::Result<Vec<u8>> {
            self.files.lock().unwrap().get(path).map(|f| f.0.clone()).ok_or_else(missing)
        }

        fn write_bytes(&mut self, path: &str, data: &[u8]) -> usb::Result<()> {
            self.files.lock().unwrap().insert(path.to_string(), (data.to_vec(), now_ns()));
            Ok(())
        }

        fn upload(&mut self, local: &Path, remote: &str, progress: &mut dyn FnMut(i64)) -> usb::Result<()> {
            if !self.dirs.lock().unwrap().contains(&parent(remote)) {
                return Err(missing());
            }
            let data = fs::read(local).map_err(UsbError::Local)?;
            progress(data.len() as i64);
            self.files.lock().unwrap().insert(remote.to_string(), (data, now_ns()));
            Ok(())
        }

        fn download(&mut self, remote: &str, local: &Path, progress: &mut dyn FnMut(i64)) -> usb::Result<()> {
            let data = self.read_bytes(remote)?;
            fs::write(local, &data).map_err(UsbError::Local)?;
            progress(data.len() as i64);
            Ok(())
        }
    }

    pub struct Rig {
        pub _tmp: tempfile::TempDir,
        pub root: std::path::PathBuf,
        pub folder: Folder,
        pub hub: Hub,
        pub afc: FakeAfc,
        pub phone: PhoneFolder,
    }

    pub fn rig() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("pc");
        let folder = Folder::new(&root).unwrap();
        let hub = Hub::new(&tmp.path().join("config.json"), Box::new(|_, _| {}), 60.0);
        hub.set_root(Some(root.clone()));
        let afc = FakeAfc::new();
        let phone = PhoneFolder::new(Box::new(afc.clone())).unwrap();
        Rig { _tmp: tmp, root, folder, hub, afc, phone }
    }

    impl Rig {
        fn pc_put(&self, rel: &str, data: &[u8], mtime: i64) {
            let p = self.root.join(rel.replace('/', "\\"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, data).unwrap();
            util::set_mtime_ns(&p, mtime).unwrap();
        }

        fn sync(&mut self) -> Summary {
            run_sync(&self.folder, &mut self.phone, &self.hub, "Test iPhone").unwrap()
        }
    }

    #[test]
    fn copies_both_ways_with_times() {
        let mut r = rig();
        r.pc_put("Documents/a.txt", b"from pc", T0);
        r.afc.put("Other/b.bin", b"from phone", T0 + 10_000_000_000);
        let s = r.sync();
        assert_eq!(r.afc.get("Documents/a.txt").unwrap(), b"from pc");
        assert_eq!(r.afc.mtime("Documents/a.txt"), Some(T0));
        assert_eq!(fs::read(r.root.join("Other\\b.bin")).unwrap(), b"from phone");
        assert_eq!(util::mtime_ns(&r.root.join("Other\\b.bin")).unwrap(), T0 + 10_000_000_000);
        assert_eq!((s["to_phone"], s["to_pc"], s["failed"]), (1, 1, 0));
        assert!(!changed(&r.sync())); // nothing left to do
        let entry = &r.hub.history(1)[0];
        assert_eq!((entry["route"].as_str(), entry["phone"].as_str()), (Some("cable"), Some("Test iPhone")));
    }

    #[test]
    fn folder_id_is_kept_in_the_phone_folder() {
        let mut r = rig();
        let first = r.phone.folder_id().unwrap();
        assert_eq!(PhoneFolder::new(Box::new(r.afc.clone())).unwrap().folder_id().unwrap(), first);
        r.pc_put("Documents/a.txt", b"x", T0);
        r.sync();
        assert!(r.folder.state_file(&first).exists());
        assert!(r.phone.scan().unwrap().keys().all(|k| !k.starts_with(".ferry")));
        assert_eq!(r.hub.phone_name(Some(&first), "?"), "Test iPhone");
    }

    #[test]
    fn deletes_are_repeated_and_kept_aside() {
        let mut r = rig();
        r.pc_put("Documents/a.txt", b"x", T0);
        r.sync();
        fs::remove_file(r.root.join("Documents\\a.txt")).unwrap(); // the PC's last file
        let s = r.sync();
        assert!(r.afc.get("Documents/a.txt").is_none());
        assert_eq!(s["deleted"], 1);
        assert_eq!(r.afc.paths().iter().filter(|p| p.contains("/.ferry/replaced/")).count(), 1);
        assert!(!r.afc.has_dir(&format!("{ROOT}/Documents"))); // emptied folder pruned
    }

    #[test]
    fn phone_delete_is_repeated_on_pc() {
        let mut r = rig();
        r.afc.put("Documents/a.txt", b"x", T0);
        r.sync();
        r.afc.files.lock().unwrap().remove(&format!("{ROOT}/Documents/a.txt"));
        r.afc.put("Documents/keep.txt", b"longer", T0); // the phone side isn't empty
        r.sync();
        assert!(!r.root.join("Documents\\a.txt").exists());
        assert!(fs::read_dir(r.root.join(".ferry\\replaced")).unwrap().count() == 1);
    }

    #[test]
    fn moves_are_repeated_both_ways() {
        let mut r = rig();
        r.pc_put("Documents/a.txt", b"x", T0);
        r.sync();
        r.afc.clone().rename(&format!("{ROOT}/Documents/a.txt"), &format!("{ROOT}/Documents/b.txt")).unwrap();
        assert_eq!(r.sync()["moved"], 1);
        assert!(r.root.join("Documents\\b.txt").exists() && !r.root.join("Documents\\a.txt").exists());
        fs::create_dir_all(r.root.join("Other")).unwrap();
        fs::rename(r.root.join("Documents\\b.txt"), r.root.join("Other\\b.txt")).unwrap();
        r.sync();
        assert_eq!(r.afc.get("Other/b.txt").unwrap(), b"x");
        assert!(r.afc.get("Documents/b.txt").is_none());
    }

    #[test]
    fn changed_on_both_keeps_both() {
        let mut r = rig();
        r.pc_put("Documents/a.txt", b"base", T0);
        r.sync();
        r.pc_put("Documents/a.txt", b"pc edit!", T0 + 100 * 1_000_000_000);
        r.afc.put("Documents/a.txt", b"phone edit", T0 + 200 * 1_000_000_000);
        assert_eq!(r.sync()["conflicts"], 1);
        assert_eq!(fs::read(r.root.join("Documents\\a.txt")).unwrap(), b"pc edit!");
        assert_eq!(fs::read(r.root.join("Documents\\a (iPhone).txt")).unwrap(), b"phone edit");
        assert_eq!(r.afc.get("Documents/a.txt").unwrap(), b"pc edit!");
        assert_eq!(r.afc.get("Documents/a (iPhone).txt").unwrap(), b"phone edit");
    }

    #[test]
    fn loose_files_stay_in_the_root() {
        let mut r = rig();
        r.afc.put("photo.jpg", b"img", T0);
        r.sync();
        assert_eq!(r.afc.get("photo.jpg").unwrap(), b"img");
        assert!(r.root.join("photo.jpg").exists());
    }

    #[test]
    fn old_replaced_files_are_purged_on_the_phone() {
        let mut r = rig();
        let now = chrono::Local::now().naive_local();
        let old = (now - chrono::Duration::days(31)).format("%Y%m%d-%H%M%S").to_string();
        let new = now.format("%Y%m%d-%H%M%S").to_string();
        for stamp in [&old, &new] {
            r.afc.put(&format!(".ferry/replaced/{stamp}/a.txt"), b"x", T0);
        }
        r.phone.purge_replaced(now).unwrap();
        assert!(r.afc.get(&format!(".ferry/replaced/{old}/a.txt")).is_none());
        assert!(r.afc.get(&format!(".ferry/replaced/{new}/a.txt")).is_some());
    }

    #[test]
    fn progress_is_reported_and_cleared() {
        let mut r = rig();
        r.pc_put("Documents/a.txt", b"0123456789", T0);
        r.sync();
        assert!(r.hub.status(None, vec![])["now"].is_null());
        let files = r.hub.history(1)[0]["files"].clone();
        assert_eq!(files, serde_json::json!([{"op": "to_phone", "path": "Documents/a.txt"}]));
    }

    #[test]
    fn no_sync_while_paused_off_or_wifi_busy() {
        let mut r = rig();
        r.pc_put("a.txt", b"x", T0);
        r.hub.change(Some(true), None, None).unwrap();
        assert!(sync_with(&r.folder, &r.hub, &mut r.phone, "Test iPhone").unwrap().is_none());
        r.hub.change(Some(false), None, Some(false)).unwrap();
        assert!(sync_with(&r.folder, &r.hub, &mut r.phone, "Test iPhone").unwrap().is_none());
        r.hub.change(None, None, Some(true)).unwrap();
        assert!(r.folder.claim("wifi", 60));
        assert!(sync_with(&r.folder, &r.hub, &mut r.phone, "Test iPhone").unwrap().is_none());
        assert!(r.afc.get("a.txt").is_none());
        r.folder.release("wifi");
        assert_eq!(sync_with(&r.folder, &r.hub, &mut r.phone, "Test iPhone").unwrap().unwrap()["to_phone"], 1);
    }

    #[test]
    fn leaves_a_status_note_for_the_app() {
        let mut r = rig();
        r.phone.write_status("Test PC", false).unwrap();
        r.phone.write_status("Test PC", false).unwrap(); // replaces the last one
        let note: serde_json::Value = serde_json::from_slice(&r.afc.get(".ferry/cable.json").unwrap()).unwrap();
        assert_eq!((note["pc"].as_str(), note["copying"].as_bool()), (Some("Test PC"), Some(false)));
        assert!(note["at"].as_f64().unwrap() > 1.7e9);
        assert!(r.phone.scan().unwrap().is_empty()); // it's hidden from the sync
        // a sync that copies files says so first, since the note can't be refreshed mid-copy
        r.pc_put("a.txt", b"x", T0);
        r.sync();
        let note: serde_json::Value = serde_json::from_slice(&r.afc.get(".ferry/cable.json").unwrap()).unwrap();
        assert_eq!(note["copying"], true);
    }
}
