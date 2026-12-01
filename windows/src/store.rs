//! The synced PC folder, and the sync's own files kept in its hidden ".ferry" folder:
//! the record of the last sync per phone folder (state/), files set aside for 30 days
//! (replaced/) and unfinished uploads (partial/).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use crate::rules::{self, clean_rel, skip_name, Action, Files};
use crate::util;

pub const META_DIR: &str = ".ferry";
pub const KEEP_REPLACED_DAYS: i64 = 30;
const KEEP_PARTIAL: Duration = Duration::from_secs(7 * 24 * 3600);

/// {relative path: (size, mtime ns)} for every synced file under root.
pub fn scan(root: &Path) -> Files {
    let mut files = Files::new();
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel_dir)) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if skip_name(&name) {
                continue;
            }
            let rel = if rel_dir.is_empty() { name } else { format!("{rel_dir}/{name}") };
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                pending.push((entry.path(), rel));
            } else if meta.is_file() {
                let mtime = meta.modified().map(util::to_ns).unwrap_or(0);
                files.insert(rel, (meta.len() as i64, mtime));
            }
        }
    }
    files
}

pub struct Folder {
    pub root: PathBuf,
    /// held for anything that reads and then changes the folder or its records
    lock: Mutex<()>,
    part_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// which connection is syncing ("wifi" or "cable") and until when
    busy: Mutex<Option<(String, Instant)>>,
}

impl Folder {
    pub fn new(root: &Path) -> std::io::Result<Folder> {
        fs::create_dir_all(root.join(META_DIR).join("state"))?;
        util::hide(&root.join(META_DIR));
        Ok(Folder {
            root: root.to_path_buf(),
            lock: Mutex::new(()),
            part_locks: Mutex::new(HashMap::new()),
            busy: Mutex::new(None),
        })
    }

    pub fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ------------------------------------------------------------------ one sync at a time

    /// Marks a sync over `who` as running for `seconds` more. False while the other one runs.
    pub fn claim(&self, who: &str, seconds: u64) -> bool {
        let mut busy = self.busy.lock().unwrap();
        let now = Instant::now();
        if let Some((other, until)) = busy.as_ref() {
            if other != who && *until > now {
                return false;
            }
        }
        *busy = Some((who.to_string(), now + Duration::from_secs(seconds)));
        true
    }

    pub fn release(&self, who: &str) {
        let mut busy = self.busy.lock().unwrap();
        if busy.as_ref().map(|(w, _)| w == who).unwrap_or(false) {
            *busy = None;
        }
    }

    // ------------------------------------------------------------------ records

    pub fn state_file(&self, key: &str) -> PathBuf {
        self.root.join(META_DIR).join("state").join(format!("{}.json", &util::sha256_hex(key)[..12]))
    }

    pub fn load_state(&self, key: &str) -> Files {
        util::read_json(&self.state_file(key)).unwrap_or_default()
    }

    pub fn save_state(&self, key: &str, state: &Files) {
        if let Err(e) = util::write_json(&self.state_file(key), state) {
            log::warn!("couldn't save the sync record: {e}");
        }
    }

    /// Applies {rel: Some((size, mtime)) or None} to the record. The caller holds the lock.
    pub fn update_state_locked(&self, key: &str, changes: &[(String, Option<(i64, i64)>)]) {
        let mut state = self.load_state(key);
        for (rel, value) in changes {
            match value {
                Some(v) => {
                    state.insert(rel.clone(), *v);
                }
                None => {
                    state.remove(rel);
                }
            }
        }
        self.save_state(key, &state);
    }

    pub fn update_state(&self, key: &str, changes: &[(String, Option<(i64, i64)>)]) {
        let _guard = self.lock();
        self.update_state_locked(key, changes);
    }

    // ------------------------------------------------------------------ files

    pub fn path(&self, rel: &str) -> Result<PathBuf, String> {
        Ok(self.root.join(clean_rel(rel)?.replace('/', "\\")))
    }

    /// Moves a file into .ferry/replaced/<timestamp>/ so it can be recovered for 30 days.
    pub fn set_aside(&self, rel: &str) -> std::io::Result<()> {
        let src = self.path(rel).map_err(std::io::Error::other)?;
        if !src.is_file() {
            return Ok(());
        }
        let mut dest = self.root.join(META_DIR).join("replaced").join(util::stamp()).join(rel.replace('/', "\\"));
        fs::create_dir_all(dest.parent().unwrap())?;
        if dest.exists() {
            let stem = dest.file_stem().unwrap_or_default().to_string_lossy().to_string();
            let ext = dest.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
            dest.set_file_name(format!("{stem}-{}{ext}", util::random_hex(6)));
        }
        fs::rename(src, dest)
    }

    /// Moves a file within the folder and drops folders it leaves empty. True if moved.
    pub fn move_file(&self, src_rel: &str, dst_rel: &str) -> bool {
        let (Ok(src), Ok(dst)) = (self.path(src_rel), self.path(dst_rel)) else { return false };
        if !src.is_file() || dst.exists() {
            return false;
        }
        if let Some(parent) = dst.parent() {
            if fs::create_dir_all(parent).is_err() {
                return false;
            }
        }
        if fs::rename(&src, &dst).is_err() {
            return false;
        }
        self.prune_empty_parents(src_rel);
        true
    }

    /// Removes the folders above `rel` that are now empty.
    pub fn prune_empty_parents(&self, rel: &str) {
        let Ok(path) = self.path(rel) else { return };
        let mut parent = path.parent().map(Path::to_path_buf);
        while let Some(dir) = parent {
            if dir == self.root || fs::remove_dir(&dir).is_err() {
                break; // only removes empty folders
            }
            parent = dir.parent().map(Path::to_path_buf);
        }
    }

    /// Where the chunks of one upload (this file, this version, this phone) collect.
    pub fn partial_path(&self, device_id: &str, rel: &str, size: i64, mtime: i64) -> PathBuf {
        let key = util::sha256_hex(&format!("{device_id}|{rel}|{size}|{mtime}"));
        self.root.join(META_DIR).join("partial").join(&key[..24])
    }

    pub fn part_lock(&self, part: &Path) -> Arc<Mutex<()>> {
        let name = part.file_name().unwrap_or_default().to_string_lossy().to_string();
        self.part_locks.lock().unwrap().entry(name).or_default().clone()
    }

    pub fn purge_replaced(&self, now: chrono::NaiveDateTime) {
        let partial = self.root.join(META_DIR).join("partial");
        if let Ok(entries) = fs::read_dir(&partial) {
            for entry in entries.flatten() {
                let old = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > KEEP_PARTIAL)
                    .unwrap_or(false);
                if old {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let cutoff = now - chrono::Duration::days(KEEP_REPLACED_DAYS);
        if let Ok(entries) = fs::read_dir(self.root.join(META_DIR).join("replaced")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if util::parse_stamp(&name).map(|t| t < cutoff).unwrap_or(false) {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}

/// Plans a sync of the PC folder with the phone's files and does the PC's part at once.
///
/// `phone`: {rel: (size, mtime)}; `key`: whose record to use (the phone folder's id). Tidies the
/// root, repeats the phone's moves and deletions here and saves the new record. Returns the
/// actions left for the phone, in order: rename (path, to, prune), delete, upload, download, plus
/// moved_on_pc / deleted_on_pc, which only report what the PC did. `phone` ends up as the phone's
/// files after its renames.
pub fn plan_sync(folder: &Folder, key: &str, phone: &mut Files, tidy: bool) -> Vec<Action> {
    let _guard = folder.lock();
    folder.purge_replaced(chrono::Local::now().naive_local());
    let mut pc = scan(&folder.root);
    let mut state = folder.load_state(key);
    let mut moves = Vec::new();
    if tidy {
        // keep the root free of loose files, on both sides
        for (old, new) in rules::tidy_moves(&pc, phone) {
            if let Some(v) = pc.get(&old).copied() {
                if !folder.move_file(&old, &new) {
                    continue;
                }
                pc.remove(&old);
                pc.insert(new.clone(), v);
                log::info!("tidied {old} -> {new}");
            }
            if let Some(v) = phone.remove(&old) {
                phone.insert(new.clone(), v);
                moves.push(Action { prune: Some(false), ..Action::moving("rename", &old, &new, "moved") });
            }
            if let Some(v) = state.remove(&old) {
                state.insert(new, v);
            }
        }
    }
    let (moved_on_pc, moved_on_phone) = rules::detect_moves(&pc, phone, &state);
    // repeat the phone's moves here
    for (old, new) in moved_on_phone {
        if folder.move_file(&old, &new) {
            if let Some(v) = state.remove(&old) {
                state.insert(new.clone(), v);
            }
            if let Some(v) = pc.remove(&old) {
                pc.insert(new.clone(), v);
            }
            log::info!("moved {old} -> {new} (as on the phone)");
            moves.push(Action::moving("moved_on_pc", &old, &new, "moved"));
        }
    }
    // and ask the phone to repeat the PC's
    for (old, new) in moved_on_pc {
        if let Some(v) = state.remove(&old) {
            state.insert(new.clone(), v);
        }
        if let Some(v) = phone.remove(&old) {
            phone.insert(new.clone(), v);
        }
        let prune = folder.path(&old).ok().and_then(|p| p.parent().map(|d| !d.exists())).unwrap_or(false);
        moves.push(Action { prune: Some(prune), ..Action::moving("rename", &old, &new, "moved") });
    }
    let (mut actions, new_state) = rules::make_plan(&pc, phone, &state);
    for action in actions.iter_mut() {
        if action.op == "delete_on_pc" {
            if let Err(e) = folder.set_aside(&action.path) {
                log::warn!("couldn't delete {}: {e}", action.path);
            }
            folder.prune_empty_parents(&action.path);
            action.op = "deleted_on_pc".into();
            log::info!("deleted {} (as on the phone)", action.path);
        }
    }
    folder.save_state(key, &new_state);
    moves.extend(actions);
    moves
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_skips_hidden_and_partial_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("d")).unwrap();
        fs::write(root.join("d/a.txt"), "x").unwrap();
        fs::write(root.join(".wifi-state-1.json"), "{}").unwrap();
        fs::write(root.join("b.txt.123.part"), "x").unwrap();
        fs::create_dir_all(root.join(".ferry/replaced/20260101-000000")).unwrap();
        fs::write(root.join(".ferry/replaced/20260101-000000/c.txt"), "x").unwrap();
        assert_eq!(scan(root).keys().collect::<Vec<_>>(), vec!["d/a.txt"]);
    }

    #[test]
    fn purge_removes_only_old_replaced_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = Folder::new(tmp.path()).unwrap();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let old = (now - chrono::Duration::days(31)).format("%Y%m%d-%H%M%S").to_string();
        let new = (now - chrono::Duration::days(2)).format("%Y%m%d-%H%M%S").to_string();
        for name in [&old, &new, &"keep-me".to_string()] {
            fs::create_dir_all(tmp.path().join(".ferry/replaced").join(name)).unwrap();
        }
        folder.purge_replaced(now);
        let mut left: Vec<String> = fs::read_dir(tmp.path().join(".ferry/replaced"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(left, vec![new, "keep-me".to_string()]);
    }

    #[test]
    fn records_use_the_same_files_as_before() {
        // existing folders keep their records: .ferry/state/<sha256(key)[:12]>.json, {rel: [size, mtime]}
        let tmp = tempfile::tempdir().unwrap();
        let folder = Folder::new(tmp.path()).unwrap();
        folder.update_state("FOLDER-1", &[("a.txt".into(), Some((3, 5)))]);
        let file = tmp.path().join(".ferry/state").join(format!("{}.json", &util::sha256_hex("FOLDER-1")[..12]));
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(raw, serde_json::json!({"a.txt": [3, 5]}));
    }

    #[test]
    fn one_connection_syncs_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = Folder::new(tmp.path()).unwrap();
        assert!(folder.claim("wifi", 60));
        assert!(!folder.claim("cable", 60));
        folder.release("wifi");
        assert!(folder.claim("cable", 60));
        assert!(folder.claim("cable", 60)); // the same one can extend it
    }

    #[test]
    fn plan_sync_tidies_moves_and_deletes_on_the_pc() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let folder = Folder::new(root).unwrap();
        fs::write(root.join("loose.pdf"), "pdf").unwrap();
        let mut phone = Files::new();
        let actions = plan_sync(&folder, "k", &mut phone, true);
        assert!(root.join("Documents/loose.pdf").exists());
        assert_eq!(actions.len(), 1);
        assert_eq!((actions[0].op.as_str(), actions[0].path.as_str()), ("download", "Documents/loose.pdf"));
        // the phone got it; now it deletes it and keeps another file
        let pdf = (3, util::mtime_ns(&root.join("Documents/loose.pdf")).unwrap());
        folder.update_state("k", &[("Documents/loose.pdf".into(), Some(pdf))]);
        let mut phone: Files = [("Other/x.bin".to_string(), (1, 1))].into_iter().collect();
        let actions = plan_sync(&folder, "k", &mut phone, true);
        assert!(actions.iter().any(|a| a.op == "deleted_on_pc" && a.path == "Documents/loose.pdf"));
        assert!(!root.join("Documents").exists());
        assert!(fs::read_dir(root.join(".ferry/replaced")).unwrap().count() == 1);
    }
}
