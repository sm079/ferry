//! Paired phones (stored as token hashes) and the short-lived 6-digit pairing code.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::util;

const PAIR_CODE_SECONDS: u64 = 120;
const PAIR_CODE_TRIES: u32 = 5;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Device {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub token_sha256: String,
    #[serde(default)]
    pub paired: String,
    /// the phone folder this app syncs, once it has said (shares the record with the cable)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct DevicesFile {
    #[serde(default)]
    devices: BTreeMap<String, Device>,
}

pub struct Devices {
    path: PathBuf,
    data: Mutex<BTreeMap<String, Device>>,
}

impl Devices {
    pub fn open(path: &Path) -> Devices {
        let data = util::read_json::<DevicesFile>(path).unwrap_or_default().devices;
        Devices { path: path.to_path_buf(), data: Mutex::new(data) }
    }

    fn save(&self, data: &BTreeMap<String, Device>) {
        let file = DevicesFile { devices: data.clone() };
        if let Err(e) = util::write_json(&self.path, &file) {
            log::warn!("couldn't save the paired phones: {e}");
        }
    }

    /// Pairs a phone and returns its new token (only its hash is kept).
    pub fn add(&self, device_id: &str, name: &str) -> String {
        let token = util::random_token();
        let mut data = self.data.lock().unwrap();
        data.insert(
            device_id.to_string(),
            Device {
                name: name.to_string(),
                token_sha256: util::sha256_hex(&token),
                paired: chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                folder_id: None,
            },
        );
        self.save(&data);
        token
    }

    /// (device id, name) for a valid token.
    pub fn check(&self, token: &str) -> Option<(String, String)> {
        if token.is_empty() {
            return None;
        }
        let hash = util::sha256_hex(token);
        let data = self.data.lock().unwrap();
        data.iter()
            .find(|(_, d)| util::same_secret(&d.token_sha256, &hash))
            .map(|(id, d)| (id.clone(), if d.name.is_empty() { "iPhone".into() } else { d.name.clone() }))
    }

    pub fn set_folder(&self, device_id: &str, folder_id: &str) {
        let mut data = self.data.lock().unwrap();
        if let Some(d) = data.get_mut(device_id) {
            if d.folder_id.as_deref() != Some(folder_id) {
                d.folder_id = Some(folder_id.to_string());
                self.save(&data);
            }
        }
    }

    pub fn folder_of(&self, device_id: &str) -> Option<String> {
        self.data.lock().unwrap().get(device_id).and_then(|d| d.folder_id.clone())
    }

    /// Whose sync record to use: the phone folder's id once known; older apps use their device id.
    pub fn state_key(&self, device_id: &str) -> String {
        self.folder_of(device_id).unwrap_or_else(|| device_id.to_string())
    }

    pub fn forget(&self, device_id: &str) -> bool {
        let mut data = self.data.lock().unwrap();
        let gone = data.remove(device_id).is_some();
        if gone {
            self.save(&data);
        }
        gone
    }

    pub fn listing(&self) -> Vec<Value> {
        self.data
            .lock()
            .unwrap()
            .iter()
            .map(|(id, d)| json!({"id": id, "name": d.name, "paired": d.paired, "folder_id": d.folder_id}))
            .collect()
    }
}

/// One short-lived 6-digit code at a time, shown on the PC.
#[derive(Default)]
pub struct Pairing {
    inner: Mutex<PairingState>,
}

#[derive(Default)]
struct PairingState {
    code: Option<String>,
    phone: Option<String>,
    expires: Option<Instant>,
    tries: u32,
}

impl Pairing {
    pub fn new_code(&self, phone: &str) -> String {
        let mut s = self.inner.lock().unwrap();
        let code = format!("{:06}", util::random_below(1_000_000));
        *s = PairingState {
            code: Some(code.clone()),
            phone: Some(phone.to_string()),
            expires: Some(Instant::now() + Duration::from_secs(PAIR_CODE_SECONDS)),
            tries: 0,
        };
        code
    }

    /// True for the right code before it expires. Five wrong tries and the code is gone.
    pub fn take(&self, code: &str) -> bool {
        let mut s = self.inner.lock().unwrap();
        let live = s.code.is_some() && s.expires.map(|e| Instant::now() < e).unwrap_or(false);
        if !live {
            return false;
        }
        s.tries += 1;
        let ok = util::same_secret(s.code.as_deref().unwrap_or(""), code);
        if ok || s.tries >= PAIR_CODE_TRIES {
            s.code = None;
        }
        ok
    }

    /// The code on show, for the panel.
    pub fn showing(&self) -> Option<Value> {
        let s = self.inner.lock().unwrap();
        let left = s.expires?.checked_duration_since(Instant::now())?;
        let code = s.code.as_ref()?;
        Some(json!({"phone": s.phone, "code": code, "expires_in": left.as_secs()}))
    }

    #[cfg(test)]
    pub fn current(&self) -> Option<String> {
        self.inner.lock().unwrap().code.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_existing_file_and_checks_tokens() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("devices.json");
        // the format the Python server wrote
        let token = "abc";
        std::fs::write(
            &path,
            json!({"devices": {"dev-1": {"name": "iPhone", "token_sha256": util::sha256_hex(token), "paired": "2026-12-01T16:25:25", "folder_id": "F-1"}}}).to_string(),
        )
        .unwrap();
        let devices = Devices::open(&path);
        assert_eq!(devices.check(token), Some(("dev-1".into(), "iPhone".into())));
        assert_eq!(devices.check("nope"), None);
        assert_eq!(devices.state_key("dev-1"), "F-1");
        let new_token = devices.add("dev-2", "Other");
        assert_eq!(Devices::open(&path).check(&new_token).unwrap().0, "dev-2");
        assert!(devices.forget("dev-1"));
        assert_eq!(Devices::open(&path).check(token), None);
    }

    #[test]
    fn wrong_codes_lock_out() {
        let p = Pairing::default();
        assert!(!p.take("123456"));
        let code = p.new_code("Phone");
        for _ in 0..PAIR_CODE_TRIES {
            assert!(!p.take("wrong"));
        }
        assert!(!p.take(&code));
        let code = p.new_code("Phone");
        assert!(p.showing().is_some());
        assert!(p.take(&code));
        assert!(p.showing().is_none());
    }
}
