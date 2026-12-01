//! Runs the sync on the chosen folder: the Wi-Fi server, its announcement on the network, and the
//! cable watcher. Switching folders stops them and starts them again on the new one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde_json::{json, Value};

use crate::devices::{Devices, Pairing};
use crate::hub::Hub;
use crate::server::{Shared, WifiServer, DEFAULT_PORT, PROTOCOL_VERSION, WIFI_IDLE_SECONDS};
use crate::store::Folder;
use crate::{cable, notify, util};

const SERVICE_TYPE: &str = "_ferry._tcp.local.";

#[derive(Clone, PartialEq)]
enum Phase {
    NoFolder,
    Running,
    Stopped(String),
}

struct Running {
    server: WifiServer,
    mdns: Option<ServiceDaemon>,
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
        let shared = Arc::new(Shared {
            folder: folder.clone(),
            devices: self.devices.clone(),
            pairing: self.pairing.clone(),
            hub: self.hub.clone(),
            tidy: true,
            pc_name: self.pc_name.clone(),
        });
        let server = match WifiServer::start(shared, DEFAULT_PORT) {
            Ok(s) => s,
            Err(e) => {
                self.set_phase(Phase::Stopped(format!("Couldn't start the Wi-Fi sync: {e}")));
                return;
            }
        };
        let mdns = advertise(&self.pc_name, server.port);
        let stop = Arc::new(AtomicBool::new(false));
        let (hub, flag) = (self.hub.clone(), stop.clone());
        thread::spawn(move || cable::watch(folder, hub, true, flag));
        log::info!("syncing {} as {:?}", root.display(), self.pc_name);
        *running = Some(Running { server, mdns, stop });
        self.set_phase(Phase::Running);
    }

    pub fn stop(&self) {
        if let Some(r) = self.running.lock().unwrap().take() {
            r.stop.store(true, Ordering::Relaxed);
            r.server.stop();
            if let Some(m) = r.mdns {
                let _ = m.shutdown();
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

/// Announces the server on the local network (_ferry._tcp), so the app finds the PC by itself.
fn advertise(name: &str, port: u16) -> Option<ServiceDaemon> {
    let result = (|| -> Result<ServiceDaemon, mdns_sd::Error> {
        let daemon = ServiceDaemon::new()?;
        let instance: String = name.chars().take(63).collect();
        let host = format!("{}.local.", instance.replace(' ', "-"));
        let version = PROTOCOL_VERSION.to_string();
        let info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, "", port, &[("version", version.as_str())][..])?
            .enable_addr_auto();
        daemon.register(info)?;
        Ok(daemon)
    })();
    match result {
        Ok(d) => Some(d),
        Err(e) => {
            log::warn!("couldn't announce Ferry on the network ({e}); the app will need the PC's address typed in");
            None
        }
    }
}
