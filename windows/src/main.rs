//! Ferry for Windows: keeps a folder on this PC and On My iPhone > Pages > Ferry the same, over
//! Wi-Fi and the USB cable, and shows what it's doing from the notification area.
//!
//! Everything runs in this one program: the sync rules (rules.rs, store.rs), the Wi-Fi server the
//! iPhone app talks to (server.rs), the cable sync through Apple's USB driver (usb.rs, cable.rs),
//! and the tray icon, panel and Settings (here and ui/).

#![windows_subsystem = "windows"]

mod announce;
mod cable;
mod devices;
mod engine;
mod hub;
mod notify;
mod rules;
mod server;
mod store;
mod usb;
mod util;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, PhysicalPosition, Position, Size, WebviewWindow, WindowEvent, Wry};
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

use engine::Engine;

const PANEL_WIDTH: f64 = 360.0;
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

type Shared = Arc<Engine>;

fn single_instance() -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = "Local\\FerryTray\0".encode_utf16().collect();
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        !handle.is_null() && GetLastError() != ERROR_ALREADY_EXISTS
    }
}

// ---------------------------------------------------------------------------- start at login

fn starts_at_login() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .and_then(|k| k.get_value::<String, _>("Ferry"))
        .is_ok()
}

fn set_start_at_login(on: bool) -> Result<(), String> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY).map_err(|e| e.to_string())?;
    if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        key.set_value("Ferry", &format!("\"{}\"", exe.display())).map_err(|e| e.to_string())?;
        // the old Python login item would start a second copy of the sync
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let _ = std::fs::remove_file(Path::new(&appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup\Ferry.lnk"));
        }
    } else if starts_at_login() {
        key.delete_value("Ferry").map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------- tray icon

struct Icons {
    normal: Image<'static>,
    syncing: Image<'static>,
    attention: Image<'static>,
    paused: Image<'static>,
}

fn icons() -> Icons {
    let base = Image::from_bytes(include_bytes!("../icons/tray.png")).expect("tray icon");
    let (w, h) = (base.width(), base.height());
    let rgba = base.rgba().to_vec();
    let with_dot = |color: [u8; 3]| {
        let mut px = rgba.clone();
        let r = w as f32 * 0.2;
        let (cx, cy) = (w as f32 - r - 0.5, h as f32 - r - 0.5);
        for y in 0..h {
            for x in 0..w {
                let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                let i = ((y * w + x) * 4) as usize;
                if d <= r - 1.5 {
                    px[i..i + 4].copy_from_slice(&[color[0], color[1], color[2], 255]);
                } else if d <= r {
                    px[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
        Image::new_owned(px, w, h)
    };
    let mut grey = rgba.clone();
    for p in grey.chunks_mut(4) {
        let l = ((p[0] as u32 * 30 + p[1] as u32 * 59 + p[2] as u32 * 11) / 100) as u8;
        p[0] = l;
        p[1] = l;
        p[2] = l;
        p[3] = (p[3] as u32 * 3 / 4) as u8;
    }
    Icons {
        normal: Image::new_owned(rgba.clone(), w, h),
        syncing: with_dot([0, 97, 240]),
        attention: with_dot([217, 119, 6]),
        paused: Image::new_owned(grey, w, h),
    }
}

/// Which icon and tooltip a status calls for.
fn look(status: &Value) -> (&'static str, String) {
    match status["server"].as_str() {
        Some("no_folder") => return ("attention", "Ferry · Choose a folder to sync".into()),
        Some("stopped") => return ("attention", "Ferry · Not syncing".into()),
        _ => {}
    }
    if let Some(p) = status["pairing"].as_object() {
        let phone = p.get("phone").and_then(|v| v.as_str()).unwrap_or("An iPhone");
        return ("attention", format!("Ferry · {phone} wants to pair"));
    }
    if status["paused"].as_bool() == Some(true) {
        return ("paused", "Ferry · Paused".into());
    }
    if let Some(now) = status["now"].as_object() {
        let done = now.get("files_done").and_then(|v| v.as_u64()).unwrap_or(0);
        let total = now.get("files").and_then(|v| v.as_u64()).unwrap_or(0);
        let route = now.get("route").and_then(|v| v.as_str()).unwrap_or("wifi");
        return ("syncing", format!("Ferry · Syncing {} of {} {}", (done + 1).min(total), total, hub::route_words(route)));
    }
    if matches!(status["cable"]["state"].as_str(), Some("problem") | Some("no_service")) {
        return ("attention", "Ferry · The cable sync needs attention".into());
    }
    ("normal", "Ferry · Up to date".into())
}

/// Keeps the tray icon, its tooltip and the Pause checkmark in step, and opens the panel when a
/// phone asks to pair.
fn watch_status(app: AppHandle, engine: Shared, tray: TrayIcon, pause: CheckMenuItem<Wry>) {
    let icons = icons();
    let mut shown = (String::new(), String::new());
    let mut last_code: Option<String> = None;
    loop {
        let status = engine.status();
        let (kind, tip) = look(&status);
        if (kind.to_string(), tip.clone()) != shown {
            let icon = match kind {
                "syncing" => icons.syncing.clone(),
                "attention" => icons.attention.clone(),
                "paused" => icons.paused.clone(),
                _ => icons.normal.clone(),
            };
            let _ = tray.set_icon(Some(icon));
            let _ = tray.set_tooltip(Some(&tip));
            shown = (kind.to_string(), tip);
        }
        let _ = pause.set_checked(status["paused"].as_bool() == Some(true));
        let code = status["pairing"]["code"].as_str().map(String::from);
        if code.is_some() && code != last_code {
            show_panel(&app, None);
        }
        last_code = code;
        thread::sleep(Duration::from_millis(1000));
    }
}

// ---------------------------------------------------------------------------- windows

fn panel(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("panel")
}

/// Where the panel hangs from: the tray icon (centre), or the corner above the clock.
static ANCHOR: Mutex<Option<(i32, i32)>> = Mutex::new(None);

fn place_panel(app: &AppHandle, window: &WebviewWindow) {
    let scale = window.scale_factor().unwrap_or(1.0);
    let size = window.outer_size().unwrap_or_default();
    let anchor = *ANCHOR.lock().unwrap();
    let monitor = anchor
        .and_then(|(x, y)| app.monitor_from_point(x as f64, y as f64).ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    let Some(monitor) = monitor else { return };
    let area = monitor.work_area();
    let gap = (12.0 * scale) as i32;
    let (left, top) = (area.position.x, area.position.y);
    let (right, bottom) = (left + area.size.width as i32, top + area.size.height as i32);
    let (ax, ay) = anchor.unwrap_or((right, bottom));
    let x = (ax - size.width as i32 / 2).clamp(left + gap, right - size.width as i32 - gap);
    // above a taskbar at the bottom, below one at the top
    let y = if ay < top + area.size.height as i32 / 2 { top + gap } else { bottom - size.height as i32 - gap };
    let _ = window.set_position(Position::Physical(PhysicalPosition::new(x, y)));
}

fn show_panel(app: &AppHandle, anchor: Option<(i32, i32)>) {
    if let Some(a) = anchor {
        *ANCHOR.lock().unwrap() = Some(a);
    }
    if let Some(w) = panel(app) {
        place_panel(app, &w);
        let _ = w.show();
        let _ = w.set_focus();
        let _ = w.eval("window.ferryShown && window.ferryShown()");
    }
}

fn toggle_panel(app: &AppHandle, anchor: (i32, i32)) {
    if let Some(w) = panel(app) {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
            return;
        }
    }
    show_panel(app, Some(anchor));
}

fn show_settings(app: &AppHandle) {
    if let Some(w) = panel(app) {
        let _ = w.hide();
    }
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        let _ = w.eval("window.ferryShown && window.ferryShown()");
    }
}

fn open_folder_in_explorer(engine: &Engine) {
    if let Some(folder) = engine.folder() {
        let _ = Command::new("explorer.exe").arg(folder).spawn();
    }
}

// ---------------------------------------------------------------------------- commands for the UI

#[tauri::command]
fn status(engine: tauri::State<'_, Shared>) -> Value {
    engine.status()
}

#[tauri::command]
fn history(engine: tauri::State<'_, Shared>, limit: usize) -> Value {
    json!({"history": engine.hub.history(limit.clamp(1, 200))})
}

#[tauri::command]
fn change_settings(engine: tauri::State<'_, Shared>, changes: Value) -> Result<Value, String> {
    engine.hub.change(changes["paused"].as_bool(), changes["notifications"].as_str(), changes["cable"].as_bool())?;
    Ok(engine.status())
}

#[tauri::command]
fn forget_phone(engine: tauri::State<'_, Shared>, device_id: String) -> Result<(), String> {
    if engine.devices.forget(&device_id) {
        log::info!("forgot a paired phone");
        Ok(())
    } else {
        Err("no such phone".into())
    }
}

#[tauri::command]
async fn choose_folder(engine: tauri::State<'_, Shared>) -> Result<Option<String>, String> {
    let start = engine.folder();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new().set_title("Choose the folder Ferry syncs");
        if let Some(dir) = start.filter(|d| d.is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        dialog.pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(folder) = picked else { return Ok(None) };
    let engine = engine.inner().clone();
    let path: PathBuf = folder.clone();
    tauri::async_runtime::spawn_blocking(move || engine.change_folder(&path)).await.map_err(|e| e.to_string())??;
    Ok(Some(folder.to_string_lossy().to_string()))
}

#[tauri::command]
fn open_folder(engine: tauri::State<'_, Shared>) {
    open_folder_in_explorer(&engine);
}

#[tauri::command]
fn open_settings(app: AppHandle) {
    show_settings(&app);
}

#[tauri::command]
fn hide_panel(app: AppHandle) {
    if let Some(w) = panel(&app) {
        let _ = w.hide();
    }
}

/// The panel says how tall its content is; it grows upwards from the taskbar.
#[tauri::command]
fn fit_panel(app: AppHandle, height: f64) {
    if let Some(w) = panel(&app) {
        let _ = w.set_size(Size::Logical(tauri::LogicalSize::new(PANEL_WIDTH, height.clamp(200.0, 640.0))));
        place_panel(&app, &w);
    }
}

#[tauri::command]
fn login_item() -> bool {
    starts_at_login()
}

#[tauri::command]
fn set_login_item(on: bool) -> Result<bool, String> {
    set_start_at_login(on)?;
    Ok(starts_at_login())
}

// ---------------------------------------------------------------------------- main

fn main() {
    if !single_instance() {
        return; // already running: its icon is in the tray
    }
    let data = util::data_dir();
    let _ = std::fs::create_dir_all(&data);
    util::start_log(&data);
    notify::register(&data);
    log::info!("Ferry {} starting", env!("CARGO_PKG_VERSION"));
    let engine = Engine::new(&data);

    tauri::Builder::default()
        .manage(engine.clone())
        .invoke_handler(tauri::generate_handler![
            status,
            history,
            change_settings,
            forget_phone,
            choose_folder,
            open_folder,
            open_settings,
            hide_panel,
            fit_panel,
            login_item,
            set_login_item
        ])
        .on_window_event(|window, event| match event {
            WindowEvent::Focused(false) if window.label() == "panel" => {
                let _ = window.hide();
            }
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = window.hide();
            }
            _ => {}
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            let open = MenuItem::with_id(app, "open", "Open Ferry", true, None::<&str>)?;
            let folder = MenuItem::with_id(app, "folder", "Open folder", true, None::<&str>)?;
            let pause = CheckMenuItem::with_id(app, "pause", "Pause syncing", true, false, None::<&str>)?;
            let settings = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit Ferry", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[&open, &folder, &PredefinedMenuItem::separator(app)?, &pause, &settings, &PredefinedMenuItem::separator(app)?, &quit],
            )?;
            let menu_engine = engine.clone();
            let pause_item = pause.clone();
            let tray = TrayIconBuilder::with_id("ferry")
                .icon(icons().normal)
                .tooltip("Ferry")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "open" => show_panel(app, None),
                    "folder" => open_folder_in_explorer(&menu_engine),
                    "pause" => {
                        let paused = pause_item.is_checked().unwrap_or(false);
                        let _ = menu_engine.hub.change(Some(paused), None, None);
                    }
                    "settings" => show_settings(app),
                    "quit" => {
                        menu_engine.stop();
                        log::info!("Ferry quit");
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } = event {
                        let scale = panel(tray.app_handle()).and_then(|w| w.scale_factor().ok()).unwrap_or(1.0);
                        let pos = rect.position.to_physical::<i32>(scale);
                        let size = rect.size.to_physical::<i32>(scale);
                        toggle_panel(tray.app_handle(), (pos.x + size.width / 2, pos.y + size.height / 2));
                    }
                })
                .build(app)?;
            let watched = engine.clone();
            thread::spawn(move || watch_status(handle, watched, tray, pause));
            if engine.folder().is_none() {
                show_panel(app.handle(), None); // first run: ask for a folder
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("couldn't start Ferry")
        .run(|_, _| {});
}
