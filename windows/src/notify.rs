//! Windows notifications shown as "Ferry" with its icon (not "Windows PowerShell").
//!
//! An app that isn't from the Store can still have its own name in notifications: it registers an
//! app ID under HKCU\Software\Classes\AppUserModelId with a display name and icon, and claims that
//! ID for its process.

use std::path::Path;

use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

pub const APP_ID: &str = "app.ferry.windows";
/// earlier builds registered under this ID
const OLD_APP_ID: &str = "dev.pctransfer.ferry";

/// Registers Ferry's app ID (once per start; cheap) with an icon saved in the data folder.
pub fn register(data_dir: &Path) {
    let icon = data_dir.join("ferry.png");
    let _ = std::fs::write(&icon, include_bytes!("../ui/logo.png")); // refreshed, in case the icon changed
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\AppUserModelId\{OLD_APP_ID}"));
    if let Ok((key, _)) = hkcu.create_subkey(format!(r"Software\Classes\AppUserModelId\{APP_ID}")) {
        let _ = key.set_value("DisplayName", &"Ferry");
        let _ = key.set_value("IconUri", &icon.to_string_lossy().to_string());
        let _ = key.set_value("IconBackgroundColor", &"0");
    }
    let wide: Vec<u16> = APP_ID.encode_utf16().chain(Some(0)).collect();
    unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(wide.as_ptr());
    }
}

pub fn show(title: &str, text: &str) {
    let result = tauri_winrt_notification::Toast::new(APP_ID).title(title).text1(text).show();
    if let Err(e) = result {
        log::warn!("notification failed: {e}");
    }
}
