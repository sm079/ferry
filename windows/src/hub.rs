//! What the tray panel shows and Settings changes: the saved settings, the sync in progress,
//! how the phone can be reached, and the history of recent syncs. It never decides anything about
//! files; it only records what the Wi-Fi server and the cable sync do.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::rules::{describe, Action, Files, Summary};
use crate::store::{scan, META_DIR};
use crate::util;

const HISTORY_KEEP: usize = 200;
const FILES_PER_ENTRY: usize = 100;
const STATS_SECONDS: u64 = 30;
const SPEED_WINDOW: f64 = 8.0;
pub const NOTIFY_CHOICES: [&str; 3] = ["needed", "every", "never"];

/// Everything saved in config.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default = "needed")]
    pub notifications: String,
    #[serde(default = "yes")]
    pub cable: bool,
    /// phone folder id -> the phone's own name (the cable reports it), shown for Wi-Fi syncs too
    #[serde(default)]
    pub phone_names: BTreeMap<String, String>,
}

fn needed() -> String {
    "needed".into()
}

fn yes() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Config { folder: None, paused: false, notifications: needed(), cable: true, phone_names: BTreeMap::new() }
    }
}

/// One file in a history entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryFile {
    pub op: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub to: Option<String>,
}

impl HistoryFile {
    /// How an action reads in the history: to_phone, to_pc, updated, conflict, moved or deleted.
    pub fn from_action(a: &Action) -> HistoryFile {
        let kind = match a.op.as_str() {
            "delete" | "deleted_on_pc" => "deleted".to_string(),
            "rename" | "moved_on_pc" if a.label == "conflict" => "conflict".to_string(),
            "rename" | "moved_on_pc" => "moved".to_string(),
            _ if !a.label.is_empty() => a.label.clone(),
            _ => a.op.clone(),
        };
        let to = if kind == "moved" { a.to.clone() } else { None };
        HistoryFile { op: kind, path: a.path.clone(), to }
    }
}

struct Now {
    route: String,
    phone: String,
    /// rel -> (direction, size, bytes moved)
    files: BTreeMap<String, (String, i64, i64)>,
    done: std::collections::BTreeSet<String>,
    current: Option<String>,
}

struct WifiSession {
    phone: String,
    files: Vec<HistoryFile>,
    labels: HashMap<String, String>,
}

struct Live {
    config: Config,
    root: Option<PathBuf>,
    wifi_seen: HashMap<String, (String, f64)>,
    cable: Value,
    now: Option<Now>,
    last_activity: Instant,
    speed: Vec<(Instant, i64)>,
    sessions: HashMap<String, WifiSession>,
    stats: Option<(Instant, i64, i64)>,
}

pub struct Hub {
    config_path: PathBuf,
    notify: Box<dyn Fn(&str, &str) + Send + Sync>,
    idle_seconds: f64,
    live: Mutex<Live>,
}

impl Hub {
    pub fn new(config_path: &Path, notify: Box<dyn Fn(&str, &str) + Send + Sync>, idle_seconds: f64) -> Hub {
        let config: Config = util::read_json(config_path).unwrap_or_default();
        Hub {
            config_path: config_path.to_path_buf(),
            notify,
            idle_seconds,
            live: Mutex::new(Live {
                config,
                root: None,
                wifi_seen: HashMap::new(),
                cable: json!({"state": "none", "phone": null, "problem": null}),
                now: None,
                last_activity: Instant::now(),
                speed: Vec::new(),
                sessions: HashMap::new(),
                stats: None,
            }),
        }
    }

    fn live(&self) -> std::sync::MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, config: &Config) {
        if let Err(e) = util::write_json(&self.config_path, config) {
            log::warn!("couldn't save the settings: {e}");
        }
    }

    // ------------------------------------------------------------------ settings

    pub fn config(&self) -> Config {
        self.live().config.clone()
    }

    pub fn paused(&self) -> bool {
        self.live().config.paused
    }

    pub fn cable_enabled(&self) -> bool {
        self.live().config.cable
    }

    pub fn change(&self, paused: Option<bool>, notifications: Option<&str>, cable: Option<bool>) -> Result<(), String> {
        let mut live = self.live();
        if let Some(n) = notifications {
            if !NOTIFY_CHOICES.contains(&n) {
                return Err(format!("notifications must be one of {}", NOTIFY_CHOICES.join(", ")));
            }
            live.config.notifications = n.to_string();
        }
        if let Some(p) = paused {
            live.config.paused = p;
        }
        if let Some(c) = cable {
            live.config.cable = c;
        }
        let config = live.config.clone();
        drop(live);
        self.save(&config);
        log::info!("settings: paused {}, notifications {}, cable {}", config.paused, config.notifications, config.cable);
        Ok(())
    }

    /// The folder being synced (where the history lives), set when the sync starts on it.
    pub fn set_root(&self, root: Option<PathBuf>) {
        let mut live = self.live();
        live.root = root;
        live.stats = None;
    }

    pub fn save_folder(&self, folder: &Path) {
        let mut live = self.live();
        live.config.folder = Some(folder.to_string_lossy().to_string());
        let config = live.config.clone();
        drop(live);
        self.save(&config);
    }

    pub fn name_phone(&self, folder_id: &str, name: &str) {
        let mut live = self.live();
        if !folder_id.is_empty() && !name.is_empty() && live.config.phone_names.get(folder_id).map(String::as_str) != Some(name) {
            live.config.phone_names.insert(folder_id.to_string(), name.to_string());
            let config = live.config.clone();
            drop(live);
            self.save(&config);
        }
    }

    pub fn phone_name(&self, folder_id: Option<&str>, fallback: &str) -> String {
        folder_id.and_then(|id| self.live().config.phone_names.get(id).cloned()).unwrap_or_else(|| fallback.to_string())
    }

    // ------------------------------------------------------------------ notifications

    pub fn synced(&self, route: &str, phone: &str, summary: &Summary) {
        let text = describe(summary);
        if text.is_empty() {
            return;
        }
        log::info!("synced with {phone} {}: {text}", route_words(route));
        if self.live().config.notifications == "every" {
            (self.notify)(&format!("{phone} synced"), &text);
        }
    }

    pub fn problem(&self, title: &str, text: &str) {
        if self.live().config.notifications != "never" {
            (self.notify)(title, text);
        }
    }

    pub fn pairing_code(&self, phone: &str, code: &str) {
        (self.notify)("Pair with Ferry", &format!("{phone} wants to sync. Code: {code}"));
    }

    // ------------------------------------------------------------------ routes

    pub fn seen_wifi(&self, device_id: &str, name: &str) {
        self.live().wifi_seen.insert(device_id.to_string(), (name.to_string(), util::now_epoch()));
    }

    pub fn set_cable(&self, state: &str, phone: Option<&str>, problem: Option<&str>) {
        self.live().cable = json!({"state": state, "phone": phone, "problem": problem});
    }

    // ------------------------------------------------------------------ the sync in progress

    /// transfers: rel -> (direction "up"/"down", size) still to move in this sync.
    pub fn begin(&self, route: &str, phone: &str, transfers: BTreeMap<String, (String, i64)>) {
        let mut live = self.live();
        live.now = Some(Now {
            route: route.into(),
            phone: phone.into(),
            files: transfers.into_iter().map(|(rel, (dir, size))| (rel, (dir, size, 0))).collect(),
            done: Default::default(),
            current: None,
        });
        live.speed.clear();
        live.last_activity = Instant::now();
    }

    /// Bytes of `rel` moved so far in this sync.
    pub fn progress(&self, rel: &str, done: i64) {
        let mut live = self.live();
        let Some(now) = live.now.as_mut() else { return };
        let Some(entry) = now.files.get_mut(rel) else { return };
        entry.2 = done.min(entry.1);
        now.current = Some(rel.to_string());
        let total: i64 = now.files.values().map(|e| e.2).sum();
        let t = Instant::now();
        live.last_activity = t;
        if live.speed.last().map(|(at, _)| t.duration_since(*at).as_secs_f64() >= 0.5).unwrap_or(true) {
            live.speed.push((t, total));
            live.speed.retain(|(at, _)| t.duration_since(*at).as_secs_f64() <= SPEED_WINDOW);
        }
    }

    pub fn file_done(&self, rel: &str) {
        let mut live = self.live();
        if let Some(now) = live.now.as_mut() {
            if let Some(entry) = now.files.get_mut(rel) {
                entry.2 = entry.1;
                now.done.insert(rel.to_string());
            }
        }
        live.last_activity = Instant::now();
    }

    pub fn end(&self) {
        self.live().now = None;
    }

    fn now_snapshot(&self, live: &mut Live) -> Value {
        let stale = live.now.as_ref().map(|n| n.route == "wifi").unwrap_or(false)
            && live.last_activity.elapsed().as_secs_f64() > self.idle_seconds;
        if stale {
            live.now = None; // the phone stopped (paused, or went away) without saying so
        }
        let Some(now) = live.now.as_ref() else { return Value::Null };
        let total: i64 = now.files.values().map(|e| e.1).sum();
        let done: i64 = now.files.values().map(|e| e.2).sum();
        let current = now
            .current
            .as_ref()
            .filter(|c| !now.done.contains(*c))
            .and_then(|c| now.files.get(c).map(|e| json!({"path": c, "direction": e.0, "done": e.2, "size": e.1})));
        let speed = match (live.speed.first(), live.speed.last()) {
            (Some(a), Some(b)) if b.0.duration_since(a.0).as_secs_f64() >= 1.0 => {
                Some((b.1 - a.1) as f64 / b.0.duration_since(a.0).as_secs_f64())
            }
            _ => None,
        };
        json!({"route": now.route, "phone": now.phone, "files": now.files.len(), "files_done": now.done.len(),
               "bytes": total, "bytes_done": done, "current": current, "speed": speed})
    }

    // ------------------------------------------------------------------ Wi-Fi sessions

    /// A Wi-Fi plan was handed out: start counting its transfers and keep its other changes.
    pub fn wifi_planned(&self, device_id: &str, phone: &str, actions: &[Action], phone_files: &Files) {
        let mut transfers = BTreeMap::new();
        for a in actions {
            match a.op.as_str() {
                "download" => {
                    transfers.insert(a.path.clone(), ("down".to_string(), a.size.unwrap_or(0)));
                }
                "upload" => {
                    transfers.insert(a.path.clone(), ("up".to_string(), phone_files.get(&a.path).map(|f| f.0).unwrap_or(0)));
                }
                _ => {}
            }
        }
        let session = WifiSession {
            phone: phone.to_string(),
            files: actions.iter().filter(|a| a.op != "upload" && a.op != "download").map(HistoryFile::from_action).collect(),
            labels: actions
                .iter()
                .filter(|a| a.op == "upload" || a.op == "download")
                .map(|a| (a.path.clone(), a.label.clone()))
                .collect(),
        };
        self.live().sessions.insert(device_id.to_string(), session);
        if !transfers.is_empty() {
            self.begin("wifi", phone, transfers);
        }
    }

    /// The PC has a whole file from the phone.
    pub fn wifi_received(&self, device_id: &str, rel: &str) {
        self.file_done(rel);
        let mut live = self.live();
        if let Some(s) = live.sessions.get_mut(device_id) {
            let op = s.labels.get(rel).cloned().unwrap_or_else(|| "to_pc".into());
            s.files.push(HistoryFile { op, path: rel.to_string(), to: None });
        }
    }

    /// The phone finished a sync; `received` are the files it downloaded.
    pub fn wifi_done(&self, device_id: &str, received: &[String], summary: &Summary) {
        let session = {
            let mut live = self.live();
            if live.now.as_ref().map(|n| n.route == "wifi").unwrap_or(false) {
                live.now = None;
            }
            live.stats = None;
            live.sessions.remove(device_id)
        };
        let mut s = session.unwrap_or(WifiSession { phone: "iPhone".into(), files: vec![], labels: HashMap::new() });
        for rel in received {
            let op = s.labels.get(rel).cloned().unwrap_or_else(|| "to_phone".into());
            s.files.push(HistoryFile { op, path: rel.clone(), to: None });
        }
        self.record("wifi", &s.phone, summary, &s.files);
    }

    // ------------------------------------------------------------------ history

    fn history_file(&self) -> Option<PathBuf> {
        self.live().root.as_ref().map(|r| r.join(META_DIR).join("history.jsonl"))
    }

    pub fn record(&self, route: &str, phone: &str, summary: &Summary, files: &[HistoryFile]) {
        if summary.values().all(|n| *n == 0) && files.is_empty() {
            return;
        }
        let Some(path) = self.history_file() else { return };
        let entry = json!({
            "when": chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            "route": route, "phone": phone, "summary": summary,
            "files": &files[..files.len().min(FILES_PER_ENTRY)],
            "more_files": files.len().saturating_sub(FILES_PER_ENTRY),
        });
        let _guard = self.live(); // one writer at a time
        let mut lines: Vec<String> =
            fs::read_to_string(&path).map(|t| t.lines().map(String::from).collect()).unwrap_or_default();
        lines.push(entry.to_string());
        let keep = &lines[lines.len().saturating_sub(HISTORY_KEEP)..];
        let tmp = path.with_file_name("history.tmp");
        let written = fs::write(&tmp, keep.join("\n") + "\n").and_then(|_| fs::rename(&tmp, &path));
        if let Err(e) = written {
            log::warn!("couldn't write the history: {e}");
        }
    }

    pub fn history(&self, limit: usize) -> Vec<Value> {
        let Some(path) = self.history_file() else { return vec![] };
        let text = fs::read_to_string(path).unwrap_or_default();
        text.lines().rev().filter_map(|l| serde_json::from_str(l).ok()).take(limit).collect()
    }

    // ------------------------------------------------------------------ status

    pub fn forget_stats(&self) {
        self.live().stats = None;
    }

    fn folder_stats(&self) -> (i64, i64) {
        let (root, cached) = {
            let live = self.live();
            (live.root.clone(), live.stats)
        };
        if let Some((at, files, bytes)) = cached {
            if at.elapsed().as_secs() < STATS_SECONDS {
                return (files, bytes);
            }
        }
        let Some(root) = root else { return (0, 0) };
        let files = scan(&root);
        let stats = (files.len() as i64, files.values().map(|f| f.0).sum());
        self.live().stats = Some((Instant::now(), stats.0, stats.1));
        stats
    }

    pub fn status(&self, pairing: Option<Value>, devices: Vec<Value>) -> Value {
        let (files, bytes) = self.folder_stats();
        let last = self.history(1).into_iter().next();
        let mut live = self.live();
        let now = self.now_snapshot(&mut live);
        let wifi = live
            .wifi_seen
            .values()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(name, seen)| json!({"phone": name, "seen": seen}));
        let devices: Vec<Value> = devices
            .into_iter()
            .map(|mut d| {
                let id = d["id"].as_str().unwrap_or("").to_string();
                if let Some(name) = d["folder_id"].as_str().and_then(|f| live.config.phone_names.get(f)) {
                    d["name"] = json!(name);
                }
                d["seen"] = live.wifi_seen.get(&id).map(|s| json!(s.1)).unwrap_or(Value::Null);
                d
            })
            .collect();
        json!({
            "folder": live.root.as_ref().map(|r| r.to_string_lossy().to_string()),
            "files": files, "bytes": bytes,
            "paused": live.config.paused, "notifications": live.config.notifications, "cable_enabled": live.config.cable,
            "wifi": wifi, "cable": live.cable, "now": now,
            "last": last.map(|l| json!({"when": l["when"], "route": l["route"]})),
            "pairing": pairing, "devices": devices,
        })
    }
}

pub fn route_words(route: &str) -> &'static str {
    if route == "cable" {
        "over the cable"
    } else {
        "over Wi-Fi"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn hub(dir: &Path) -> (Hub, Arc<Mutex<Vec<(String, String)>>>) {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let sink = shown.clone();
        let hub = Hub::new(
            &dir.join("config.json"),
            Box::new(move |t, m| sink.lock().unwrap().push((t.to_string(), m.to_string()))),
            60.0,
        );
        std::fs::create_dir_all(dir.join("sync/.ferry")).unwrap();
        hub.set_root(Some(dir.join("sync")));
        (hub, shown)
    }

    fn summary(pairs: &[(&str, i64)]) -> Summary {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn settings_are_saved_and_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let (h, _) = hub(tmp.path());
        h.change(Some(true), Some("every"), Some(false)).unwrap();
        let again = Hub::new(&tmp.path().join("config.json"), Box::new(|_, _| {}), 60.0);
        let c = again.config();
        assert_eq!((c.paused, c.notifications.as_str(), c.cable), (true, "every", false));
        assert!(h.change(None, Some("loud"), None).is_err());
    }

    #[test]
    fn sync_notifications_follow_the_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let (h, shown) = hub(tmp.path());
        let s = summary(&[("to_phone", 2)]);
        h.synced("wifi", "Test iPhone", &s);
        assert!(shown.lock().unwrap().is_empty()); // default: only when needed
        h.change(None, Some("every"), None).unwrap();
        h.synced("wifi", "Test iPhone", &s);
        assert_eq!(shown.lock().unwrap()[0], ("Test iPhone synced".to_string(), "2 to iPhone".to_string()));
        h.change(None, Some("never"), None).unwrap();
        h.problem("Ferry couldn't sync", "x");
        assert_eq!(shown.lock().unwrap().len(), 1);
    }

    #[test]
    fn progress_counts_bytes_and_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (h, _) = hub(tmp.path());
        let t: BTreeMap<String, (String, i64)> =
            [("a".to_string(), ("down".to_string(), 100)), ("b".to_string(), ("up".to_string(), 300))].into_iter().collect();
        h.begin("cable", "Test iPhone", t);
        h.progress("a", 40);
        let now = h.status(None, vec![])["now"].clone();
        assert_eq!((now["files"].as_i64(), now["files_done"].as_i64(), now["bytes"].as_i64(), now["bytes_done"].as_i64()),
                   (Some(2), Some(0), Some(400), Some(40)));
        assert_eq!(now["current"], json!({"path": "a", "direction": "down", "done": 40, "size": 100}));
        h.file_done("a");
        assert_eq!(h.status(None, vec![])["now"]["bytes_done"], json!(100));
        h.end();
        assert!(h.status(None, vec![])["now"].is_null());
    }

    #[test]
    fn history_keeps_newest_first_and_skips_empty_syncs() {
        let tmp = tempfile::tempdir().unwrap();
        let (h, _) = hub(tmp.path());
        h.record("cable", "Test iPhone", &summary(&[("to_phone", 0)]), &[]);
        assert!(h.history(10).is_empty());
        for n in 1..=3 {
            let f = HistoryFile { op: "to_pc".into(), path: format!("f{n}"), to: None };
            h.record("wifi", "Test iPhone", &summary(&[("to_pc", n)]), &[f]);
        }
        let got: Vec<i64> = h.history(2).iter().map(|e| e["summary"]["to_pc"].as_i64().unwrap()).collect();
        assert_eq!(got, vec![3, 2]);
        assert_eq!(h.status(None, vec![])["last"]["route"], json!("wifi"));
    }

    #[test]
    fn wifi_sync_lands_in_history_with_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (h, _) = hub(tmp.path());
        let actions = vec![
            Action { size: Some(11), mtime: Some(1), ..Action::new("download", "from-pc.txt", "to_phone") },
            Action::new("upload", "from-phone.txt", "to_pc"),
            Action::new("deleted_on_pc", "gone.txt", "deleted"),
        ];
        let phone: Files = [("from-phone.txt".to_string(), (9, 1))].into_iter().collect();
        h.wifi_planned("dev", "Test iPhone", &actions, &phone);
        assert_eq!(h.status(None, vec![])["now"]["bytes"], json!(20));
        h.wifi_received("dev", "from-phone.txt");
        h.wifi_done("dev", &["from-pc.txt".to_string()], &summary(&[("to_phone", 1), ("to_pc", 1)]));
        let entry = &h.history(1)[0];
        let mut files: Vec<(String, String)> = entry["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["op"].as_str().unwrap().to_string(), f["path"].as_str().unwrap().to_string()))
            .collect();
        files.sort();
        assert_eq!(files, vec![
            ("deleted".to_string(), "gone.txt".to_string()),
            ("to_pc".to_string(), "from-phone.txt".to_string()),
            ("to_phone".to_string(), "from-pc.txt".to_string()),
        ]);
        assert!(h.status(None, vec![])["now"].is_null());
    }

    #[test]
    fn phone_names_from_the_cable_name_wifi_syncs() {
        let tmp = tempfile::tempdir().unwrap();
        let (h, _) = hub(tmp.path());
        h.name_phone("FOLDER-1", "Test iPhone");
        let again = Hub::new(&tmp.path().join("config.json"), Box::new(|_, _| {}), 60.0);
        assert_eq!(again.phone_name(Some("FOLDER-1"), "iPhone"), "Test iPhone");
        assert_eq!(again.phone_name(Some("OTHER"), "iPhone"), "iPhone");
    }
}
