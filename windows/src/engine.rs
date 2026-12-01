//! Runs the sync on the chosen folder: the Wi-Fi server, its announcement on the network, and the
//! cable watcher. Switching folders stops them and starts them again on the new one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::announce::Announcer;
use crate::devices::{Devices, Pairing};
use crate::hub::Hub;
use crate::server::{Changes, Shared, WifiServer, DEFAULT_PORT, PROTOCOL_VERSION, WIFI_IDLE_SECONDS};
use crate::store::Folder;
use crate::{cable, notify, util};

#[derive(Clone, PartialEq)]
enum Phase {
    NoFolder,
    Running,
    Stopped(String),
}

struct Running {
    server: WifiServer,
    _watcher: Option<::notify::RecommendedWatcher>,
    announcer: Option<Announcer>,
    stop: Arc<AtomicBool>,
}

pub struct Engine {
    pub hub: Arc<Hub>,
    pub devices: Arc<Devices>,
    pub pairing: Arc<Pairing>,
    pc_name: String,
    phase: Mutex<Phase>,
    running: Mutex<Option<Running>>,
}

impl Engine {
    pub fn new(data_dir: &Path) -> Arc<Engine> {
        let hub = Hub::new(&data_dir.join("config.json"), Box::new(notify::show), WIFI_IDLE_SECONDS as f64);
        let engine = Arc::new(Engine {
            hub: Arc::new(hub),
            devices: Arc::new(Devices::open(&data_dir.join("devices.json"))),
            pairing: Arc::new(Pairing::default()),
            pc_name: util::pc_name(),
            phase: Mutex::new(Phase::NoFolder),
            running: Mutex::new(None),
        });
        engine.start();
        // a folder on a drive that's unplugged: keep checking, and start once it's back
        let watcher = engine.clone();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(10));
            if matches!(*watcher.phase.lock().unwrap(), Phase::Stopped(_)) {
                watcher.start();
            }
        });
        engine
    }

    pub fn folder(&self) -> Option<PathBuf> {
        self.hub.config().folder.map(PathBuf::from)
    }

    fn set_phase(&self, phase: Phase) {
        *self.phase.lock().unwrap() = phase;
    }

    /// Starts syncing the saved folder, if there is one and it's there.
    pub fn start(&self) {
        let mut running = self.running.lock().unwrap();
        if running.is_some() {
            return;
        }
        let Some(root) = self.folder() else {
            self.set_phase(Phase::NoFolder);
            return;
        };
        if !root.is_dir() {
            // don't sync an empty stand-in for a folder that's missing (say, an unplugged drive)
            let msg = format!("Ferry's folder {} isn't there", root.display());
            if *self.phase.lock().unwrap() != Phase::Stopped(msg.clone()) {
                log::error!("the synced folder {} isn't there; not syncing", root.display());
                self.hub.problem("Ferry isn't syncing", &format!("Its folder {} isn't there.", root.display()));
            }
            self.set_phase(Phase::Stopped(msg));
            return;
        }
        let folder = match Folder::new(&root) {
            Ok(f) => Arc::new(f),
            Err(e) => {
                self.set_phase(Phase::Stopped(format!("Can't use {}: {e}", root.display())));
                return;
            }
        };
        self.hub.set_root(Some(root.clone()));
        let changes = Arc::new(Changes::default());
        let shared = Arc::new(Shared {
            changes: changes.clone(),
            folder: folder.clone(),
            devices: self.devices.clone(),
            pairing: self.pairing.clone(),
            hub: self.hub.clone(),
            pc_name: self.pc_name.clone(),
        });
        let server = match WifiServer::start(shared, DEFAULT_PORT) {
            Ok(s) => s,
            Err(e) => {
                self.set_phase(Phase::Stopped(format!("Couldn't start the Wi-Fi sync: {e}")));
                return;
            }
        };
        let announcer = Announcer::start(&self.pc_name, server.port, PROTOCOL_VERSION);
        let stop = Arc::new(AtomicBool::new(false));
        let (to_cable, pc_changes) = mpsc::channel();
        let watcher = watch_folder(&root, to_cable, changes);
        let (hub, flag, name) = (self.hub.clone(), stop.clone(), self.pc_name.clone());
        thread::spawn(move || cable::watch(folder, hub, name, pc_changes, flag));
        log::info!("syncing {} as {:?}", root.display(), self.pc_name);
        *running = Some(Running { server, _watcher: watcher, announcer, stop });
        self.set_phase(Phase::Running);
    }

    pub fn stop(&self) {
        if let Some(r) = self.running.lock().unwrap().take() {
            r.stop.store(true, Ordering::Relaxed);
            r.server.stop();
            if let Some(a) = r.announcer {
                a.stop();
            }
        }
        self.hub.set_cable("none", None, None);
        self.hub.end();
    }

    /// Switches to another PC folder (any name or place). Nothing is moved: the next sync compares
    /// the new folder with the phone.
    pub fn change_folder(&self, folder: &Path) -> Result<(), String> {
        if !folder.is_absolute() {
            return Err("give a full folder path".into());
        }
        if folder.exists() && !folder.is_dir() {
            return Err(format!("{} is a file, not a folder", folder.display()));
        }
        std::fs::create_dir_all(folder).map_err(|e| format!("can't use {}: {e}", folder.display()))?;
        self.stop();
        self.hub.save_folder(folder);
        log::info!("the synced folder is now {}", folder.display());
        self.set_phase(Phase::NoFolder);
        self.start();
        Ok(())
    }

    /// What the panel shows.
    pub fn status(&self) -> Value {
        match self.phase.lock().unwrap().clone() {
            Phase::NoFolder => json!({"server": "no_folder"}),
            Phase::Stopped(msg) => json!({"server": "stopped", "error": msg, "folder": self.folder()}),
            Phase::Running => {
                let mut v = self.hub.status(self.pairing.showing(), self.devices.listing());
                v["server"] = json!("running");
                v
            }
        }
    }
}

/// Tells the cable sync and any open app when something in the PC folder changes, so they sync
/// at once instead of at their next check. Ferry's own files (.ferry) and unfinished copies
/// (.part) don't count.
fn watch_folder(root: &Path, to_cable: mpsc::Sender<()>, changes: Arc<Changes>) -> Option<::notify::RecommendedWatcher> {
    use ::notify::{RecursiveMode, Watcher};
    let ours = |p: &Path| {
        p.components().any(|c| c.as_os_str() == crate::store::META_DIR)
            || p.extension().map(|e| e == "part" || e == "tmp").unwrap_or(false)
    };
    let mut watcher = ::notify::recommended_watcher(move |event: ::notify::Result<::notify::Event>| {
        if let Ok(event) = event {
            if event.paths.iter().any(|p| !ours(p)) {
                let _ = to_cable.send(());
                changes.bump();
            }
        }
    })
    .map_err(|e| log::warn!("can't watch the folder for changes ({e}); the cable checks every few seconds"))
    .ok()?;
    watcher
        .watch(root, RecursiveMode::Recursive)
        .map_err(|e| log::warn!("can't watch the folder for changes ({e}); the cable checks every few seconds"))
        .ok()?;
    Some(watcher)
}
