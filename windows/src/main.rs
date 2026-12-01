//! Ferry for Windows: the tray icon that runs the Ferry sync server and shows what it's doing.
//!
//! The sync itself stays in the Python server (`pc/ferry.py`). This program starts it in the
//! background (or uses one that's already running), restarts it if it stops, and shows its state
//! from the server's local-only `/local/...` endpoints: in the tray icon, a panel and Settings.

#![windows_subsystem = "windows"]

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, PhysicalPosition, Position, Size, WebviewWindow, WindowEvent, Wry};

const NO_WINDOW: u32 = 0x0800_0000;
const PANEL_WIDTH: f64 = 360.0;
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

// ---------------------------------------------------------------------------- the server

#[derive(Clone, PartialEq)]
enum Phase {
    Starting,
    Running,
    NoFolder,
    Stopped(String),
}

struct Server {
    pc_dir: PathBuf,
    python: PathBuf,
    port: Option<u16>,
    /// the server this app started (None when it uses one started some other way)
    child: Option<Child>,
    phase: Phase,
    restarts: u32,
}

type Shared = Arc<Mutex<Server>>;

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(4)).build()
}

impl Server {
    fn url(&self, path: &str) -> Option<String> {
        self.port.map(|p| format!("http://127.0.0.1:{p}{path}"))
    }

    fn run_file_port(&self) -> Option<u16> {
        let text = std::fs::read_to_string(self.pc_dir.join("ferry-run.json")).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        v["port"].as_u64().map(|p| p as u16)
    }

    fn python_command(&self) -> Command {
        let mut cmd = Command::new(&self.python);
        cmd.arg(self.pc_dir.join("ferry.py")).current_dir(&self.pc_dir).creation_flags(NO_WINDOW);
        cmd
    }

    fn folder_chosen(&self) -> bool {
        match self.python_command().arg("--where").output() {
            Ok(out) => !String::from_utf8_lossy(&out.stdout).contains("No folder chosen yet"),
            Err(_) => true,
        }
    }
}

fn get(server: &Shared, path: &str) -> Result<Value, String> {
    let url = server.lock().unwrap().url(path).ok_or("Ferry isn't running yet")?;
    agent()
        .get(&url)
        .set("X-Ferry-Local", "1")
        .call()
        .map_err(|e| describe(e))?
        .into_json::<Value>()
        .map_err(|e| e.to_string())
}

fn post(server: &Shared, path: &str, body: Value) -> Result<Value, String> {
    let url = server.lock().unwrap().url(path).ok_or("Ferry isn't running yet")?;
    agent()
        .post(&url)
        .set("X-Ferry-Local", "1")
        .send_json(body)
        .map_err(|e| describe(e))?
        .into_json::<Value>()
        .map_err(|e| e.to_string())
}

fn describe(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(_, resp) => resp
            .into_json::<Value>()
            .ok()
            .and_then(|v| v["error"].as_str().map(String::from))
            .unwrap_or_else(|| "Ferry answered with an error".into()),
        other => other.to_string(),
    }
}

/// Keeps a server running: uses one that answers, otherwise starts one, and restarts it if it stops.
fn supervise(server: Shared) {
    loop {
        let port = server.lock().unwrap().port;
        if port.is_some() && get(&server, "/local/status").is_ok() {
            let mut s = server.lock().unwrap();
            s.phase = Phase::Running;
            s.restarts = 0;
            drop(s);
            thread::sleep(Duration::from_secs(2));
            continue;
        }
        // not answering: one started earlier, a stale port, or none at all
        let candidate = server.lock().unwrap().run_file_port();
        if candidate.is_some() && candidate != port {
            server.lock().unwrap().port = candidate;
            if get(&server, "/local/status").is_ok() {
                continue;
            }
        }
        let still_starting = {
            let mut s = server.lock().unwrap();
            match s.child.as_mut().map(|c| c.try_wait()) {
                Some(Ok(None)) => true,
                Some(_) => {
                    s.child = None;
                    false
                }
                None => false,
            }
        };
        if still_starting {
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        let chosen = server.lock().unwrap().folder_chosen();
        if !chosen {
            let mut s = server.lock().unwrap();
            s.phase = Phase::NoFolder;
            s.port = None;
            drop(s);
            thread::sleep(Duration::from_secs(2));
            continue;
        }
        let mut s = server.lock().unwrap();
        if s.restarts > 0 {
            // something keeps stopping it (say, a folder on a drive that's unplugged): back off
            let wait = Duration::from_secs((2u64 << s.restarts.min(5)).min(60));
            s.phase = Phase::Stopped("Ferry's sync stopped; starting it again".into());
            drop(s);
            thread::sleep(wait);
            s = server.lock().unwrap();
        }
        s.port = None;
        match s.python_command().spawn() {
            Ok(child) => {
                s.child = Some(child);
                s.phase = Phase::Starting;
            }
            Err(e) => s.phase = Phase::Stopped(format!("Couldn't start Python: {e}")),
        }
        s.restarts += 1;
        drop(s);
        // give it time to write its port
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(300));
            let mut s = server.lock().unwrap();
            if let Some(p) = s.run_file_port() {
                s.port = Some(p);
                drop(s);
                if get(&server, "/local/status").is_ok() {
                    break;
                }
            }
        }
    }
}

/// The server's status, or what this app knows when there's no server to ask.
fn current_status(server: &Shared) -> Value {
    let phase = server.lock().unwrap().phase.clone();
    match phase {
        Phase::NoFolder => json!({ "server": "no_folder" }),
        Phase::Starting => json!({ "server": "starting" }),
        Phase::Stopped(msg) => json!({ "server": "stopped", "error": msg }),
        Phase::Running => match get(server, "/local/status") {
            Ok(mut v) => {
                v["server"] = json!("running");
                v
            }
            Err(e) => json!({ "server": "stopped", "error": e }),
        },
    }
}

// ---------------------------------------------------------------------------- finding things

/// The `pc` folder with ferry.py: next to this program or above it (it's built inside the repo).
fn find_pc_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("FERRY_PC") {
        return Some(PathBuf::from(dir));
    }
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().skip(1).map(|d| d.join("pc")).find(|d| d.join("ferry.py").is_file())
}

/// pythonw.exe (no console window) from PATH, else python.exe beside it.
fn find_python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        if dir.to_string_lossy().contains("WindowsApps") {
            continue; // the Store's "python" stubs
        }
        for name in ["pythonw.exe", "python.exe"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return if name == "python.exe" && dir.join("pythonw.exe").is_file() {
                    dir.join("pythonw.exe")
                } else {
                    candidate
                };
            }
        }
    }
    PathBuf::from("pythonw.exe")
}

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

fn reg(args: &[&str]) -> bool {
    Command::new("reg")
        .args(args)
        .creation_flags(NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn starts_at_login() -> bool {
    reg(&["query", RUN_KEY, "/v", "Ferry"])
}

fn set_start_at_login(on: bool) -> Result<(), String> {
    let ok = if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let value = format!("\"{}\"", exe.display());
        // the Python-only login item from `ferry.py --install` would start a second copy
        if let Some(startup) = std::env::var_os("APPDATA") {
            let _ = std::fs::remove_file(
                Path::new(&startup).join(r"Microsoft\Windows\Start Menu\Programs\Startup\Ferry.lnk"),
            );
        }
        reg(&["add", RUN_KEY, "/v", "Ferry", "/t", "REG_SZ", "/d", &value, "/f"])
    } else {
        !starts_at_login() || reg(&["delete", RUN_KEY, "/v", "Ferry", "/f"])
    };
    if ok { Ok(()) } else { Err("Couldn't change the Windows start-up setting".into()) }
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
        let l = (p[0] as u32 * 30 + p[1] as u32 * 59 + p[2] as u32 * 11) / 100;
        p[0] = l as u8;
        p[1] = l as u8;
        p[2] = l as u8;
        p[3] = (p[3] as u32 * 3 / 4) as u8;
    }
    Icons {
        normal: Image::new_owned(rgba.clone(), w, h),
        syncing: with_dot([0, 97, 240]),
        attention: with_dot([217, 119, 6]),
        paused: Image::new_owned(grey, w, h),
    }
}

fn route_name(route: &str) -> &'static str {
    if route == "cable" { "over the cable" } else { "over Wi-Fi" }
}

/// Which icon and tooltip a status calls for.
fn look(status: &Value) -> (&'static str, String) {
    match status["server"].as_str() {
        Some("no_folder") => return ("attention", "Ferry · Choose a folder to sync".into()),
        Some("starting") => return ("normal", "Ferry · Starting…".into()),
        Some("stopped") => return ("attention", "Ferry · Not running".into()),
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
        return ("syncing", format!("Ferry · Syncing {} of {} {}", (done + 1).min(total), total, route_name(route)));
    }
    if matches!(status["cable"]["state"].as_str(), Some("problem") | Some("no_service")) {
        return ("attention", "Ferry · The cable sync needs attention".into());
    }
    ("normal", "Ferry · Up to date".into())
}

/// Keeps the tray icon, its tooltip and the Pause checkmark in step with the server, and opens
/// the panel when a phone asks to pair.
fn watch_status(app: AppHandle, server: Shared, tray: TrayIcon, pause: CheckMenuItem<Wry>) {
    let icons = icons();
    let mut shown = (String::new(), String::new());
    let mut last_code: Option<String> = None;
    loop {
        let status = current_status(&server);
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
        thread::sleep(Duration::from_millis(1200));
    }
}

// ---------------------------------------------------------------------------- windows

fn panel(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("panel")
}

/// The point the panel hangs from: the tray icon (bottom centre), or the corner above the clock.
static ANCHOR: Mutex<Option<(i32, i32)>> = Mutex::new(None);

fn place_panel(app: &AppHandle, window: &WebviewWindow) {
    let scale = window.scale_factor().unwrap_or(1.0);
    let size = window.outer_size().unwrap_or_default();
    let anchor = *ANCHOR.lock().unwrap();
    let monitor = match anchor {
        Some((x, y)) => app.monitor_from_point(x as f64, y as f64).ok().flatten(),
        None => None,
    }
    .or_else(|| app.primary_monitor().ok().flatten());
    let Some(monitor) = monitor else { return };
    let area = monitor.work_area();
    let gap = (12.0 * scale) as i32;
    let (left, top) = (area.position.x, area.position.y);
    let (right, bottom) = (left + area.size.width as i32, top + area.size.height as i32);
    let (ax, ay) = anchor.unwrap_or((right, bottom));
    let mut x = ax - size.width as i32 / 2;
    x = x.clamp(left + gap, right - size.width as i32 - gap);
    // above a taskbar at the bottom, below one at the top
    let y = if ay < top + (area.size.height as i32) / 2 { top + gap } else { bottom - size.height as i32 - gap };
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

fn open_folder_in_explorer(server: &Shared) {
    if let Some(folder) = current_status(server)["folder"].as_str() {
        let _ = Command::new("explorer.exe").arg(folder).spawn();
    }
}

fn quit(app: &AppHandle, server: &Shared) {
    if let Some(mut child) = server.lock().unwrap().child.take() {
        let _ = child.kill();
    }
    app.exit(0);
}

// ---------------------------------------------------------------------------- commands for the UI

#[tauri::command]
async fn status(server: tauri::State<'_, Shared>) -> Result<Value, String> {
    Ok(current_status(&server))
}

#[tauri::command]
async fn history(server: tauri::State<'_, Shared>, limit: u32) -> Result<Value, String> {
    get(&server, &format!("/local/history?limit={limit}"))
}

#[tauri::command]
async fn change_settings(server: tauri::State<'_, Shared>, changes: Value) -> Result<Value, String> {
    post(&server, "/local/settings", changes)
}

#[tauri::command]
async fn forget_phone(server: tauri::State<'_, Shared>, device_id: String) -> Result<Value, String> {
    post(&server, "/local/forget", json!({ "device_id": device_id }))
}

#[tauri::command]
async fn choose_folder(server: tauri::State<'_, Shared>) -> Result<Option<String>, String> {
    let start = current_status(&server)["folder"].as_str().map(PathBuf::from);
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new().set_title("Choose the folder Ferry syncs");
        if let Some(dir) = start {
            dialog = dialog.set_directory(dir);
        }
        dialog.pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(folder) = picked else { return Ok(None) };
    let path = folder.to_string_lossy().to_string();
    let running = server.lock().unwrap().phase == Phase::Running;
    if running {
        // the server saves it and stops; the supervisor starts it again on the new folder
        post(&server, "/local/folder", json!({ "path": path }))?;
        let mut s = server.lock().unwrap();
        s.port = None;
        s.restarts = 0;
        s.phase = Phase::Starting;
    } else {
        let out = server.lock().unwrap().python_command().arg(&path).arg("--where").output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => return Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
            Err(e) => return Err(e.to_string()),
        }
        let mut s = server.lock().unwrap();
        s.restarts = 0;
        s.phase = Phase::Starting;
    }
    Ok(Some(path))
}

#[tauri::command]
fn open_folder(server: tauri::State<'_, Shared>) {
    open_folder_in_explorer(&server);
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

/// The panel tells how tall its content is; it grows upwards from the taskbar.
#[tauri::command]
fn fit_panel(app: AppHandle, height: f64) {
    if let Some(w) = panel(&app) {
        let h = height.clamp(200.0, 640.0);
        let _ = w.set_size(Size::Logical(tauri::LogicalSize::new(PANEL_WIDTH, h)));
        place_panel(&app, &w);
    }
}

#[tauri::command]
async fn login_item() -> Result<bool, String> {
    Ok(starts_at_login())
}

#[tauri::command]
async fn set_login_item(on: bool) -> Result<bool, String> {
    set_start_at_login(on)?;
    Ok(starts_at_login())
}

// ---------------------------------------------------------------------------- main

fn main() {
    if !single_instance() {
        return; // already running: its icon is in the tray
    }
    let Some(pc_dir) = find_pc_dir() else {
        rfd::MessageDialog::new()
            .set_title("Ferry")
            .set_description("Ferry couldn't find its sync service (pc\\ferry.py) next to Ferry.exe.")
            .show();
        return;
    };
    let server: Shared = Arc::new(Mutex::new(Server {
        pc_dir,
        python: find_python(),
        port: None,
        child: None,
        phase: Phase::Starting,
        restarts: 0,
    }));

    tauri::Builder::default()
        .manage(server.clone())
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
            let quit_item = MenuItem::with_id(app, "quit", "Quit Ferry", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &open,
                    &folder,
                    &PredefinedMenuItem::separator(app)?,
                    &pause,
                    &settings,
                    &PredefinedMenuItem::separator(app)?,
                    &quit_item,
                ],
            )?;
            let menu_server = server.clone();
            let pause_item = pause.clone();
            let tray = TrayIconBuilder::with_id("ferry")
                .icon(icons().normal)
                .tooltip("Ferry · Starting…")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "open" => show_panel(app, None),
                    "folder" => open_folder_in_explorer(&menu_server),
                    "pause" => {
                        let paused = pause_item.is_checked().unwrap_or(false);
                        let _ = post(&menu_server, "/local/settings", json!({ "paused": paused }));
                    }
                    "settings" => show_settings(app),
                    "quit" => quit(app, &menu_server),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        rect,
                        ..
                    } = event
                    {
                        let scale = panel(tray.app_handle()).and_then(|w| w.scale_factor().ok()).unwrap_or(1.0);
                        let pos = rect.position.to_physical::<i32>(scale);
                        let size = rect.size.to_physical::<i32>(scale);
                        toggle_panel(tray.app_handle(), (pos.x + size.width / 2, pos.y + size.height / 2));
                    }
                })
                .build(app)?;

            let supervised = server.clone();
            thread::spawn(move || supervise(supervised));
            let watched = server.clone();
            thread::spawn(move || watch_status(handle, watched, tray, pause));
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("couldn't start Ferry")
        .run(|_, _| {});
}
