mod app_state;
mod commands;
mod desktop_actions;
mod shortcuts;
mod tray;
mod webview_scripts;
mod window_manager;

use app_state::{sanitize_profile_name, AppState, UserSettings, WindowMode};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tauri::webview::{DownloadEvent, NewWindowResponse, PageLoadEvent};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_store::StoreExt;
use window_manager::WindowManager;

pub fn bundled_app_url(app: &AppHandle) -> tauri::Url {
    if cfg!(dev) {
        if let Some(dev_url) = app.config().build.dev_url.clone() {
            return dev_url;
        }
    }
    #[cfg(any(target_os = "windows", target_os = "android"))]
    {
        "http://tauri.localhost/".parse().unwrap()
    }
    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    {
        "tauri://localhost/".parse().unwrap()
    }
}

pub fn can_reach_gemini() -> bool {
    for var in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let candidate = if trimmed.contains("://") {
                    trimmed.to_string()
                } else {
                    format!("http://{}", trimmed)
                };
                if let Ok(url) = tauri::Url::parse(&candidate) {
                    if let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) {
                        let addr_str = format!("{}:{}", host, port);
                        if let Ok(addrs) = addr_str.to_socket_addrs() {
                            for addr in addrs.take(3) {
                                if TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).is_ok() {
                                    return true;
                                }
                            }
                            return false;
                        }
                    }
                }
                return true;
            }
        }
    }

    if let Ok(addrs) = "gemini.google.com:443".to_socket_addrs() {
        for addr in addrs.take(3) {
            if TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).is_ok() {
                return true;
            }
        }
    }
    false
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                decoded.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_end_matches(|c| c == ' ' || c == '.');
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed.to_string()
    }
}

static POPUP_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_allowed_navigation_url(url: &tauri::Url) -> bool {
    let scheme = url.scheme();
    if scheme == "about" || scheme == "data" || scheme == "blob" || scheme == "javascript" || scheme == "tauri" {
        return true;
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let path = url.path();
    let download_host = host == "googleusercontent.com"
        || host.ends_with(".googleusercontent.com")
        || host == "usercontent.google.com"
        || host.ends_with(".usercontent.google.com")
        || host == "clients6.google.com"
        || host == "gstatic.com"
        || host.ends_with(".gstatic.com")
        || host == "googleapis.com"
        || host.ends_with(".googleapis.com")
        || host == "drive.google.com"
        || host == "docs.google.com"
        || host == "storage.googleapis.com"
        || host == "contribution.usercontent.google.com";
    host == "gemini.google.com"
        || host == "bard.google.com"
        || host == "accounts.google.com"
        || host == "myaccount.google.com"
        || host == "consent.google.com"
        || host == "ogs.google.com"
        || host == "accounts.youtube.com"
        || host == "gds.google.com"
        || host == "passkeys.google.com"
        || host == "tauri.localhost"
        || download_host
        || (cfg!(dev) && (host == "localhost" || host == "127.0.0.1"))
        || (host == "www.google.com"
            && (path.starts_with("/recaptcha")
                || path.starts_with("/sorry")
                || path.starts_with("/accounts")))
}

fn is_download_url(url: &tauri::Url) -> bool {
    let scheme = url.scheme();
    if scheme == "blob" || scheme == "data" {
        return true;
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "contribution.usercontent.google.com"
        || host.ends_with(".usercontent.google.com")
        || host.ends_with(".googleusercontent.com")
    {
        return true;
    }
    let path = url.path().to_ascii_lowercase();
    if path.contains("/download") || path.contains("/export") {
        return true;
    }
    url.query()
        .map(|q| q.contains("filename=") || q.contains("export=download"))
        .unwrap_or(false)
}

fn download_filename(url: &tauri::Url, suggested_path: &Path) -> String {
    if let Some(name) = suggested_path.file_name().and_then(|n| n.to_str()) {
        let sanitized = sanitize_filename(name);
        if !sanitized.is_empty() && sanitized != "." && sanitized != ".." {
            return sanitized;
        }
    }
    if let Some(raw) = url
        .path_segments()
        .and_then(|mut seg| seg.next_back())
        .filter(|s| !s.is_empty())
    {
        let sanitized = sanitize_filename(&percent_decode(raw));
        if !sanitized.is_empty() {
            return sanitized;
        }
    }
    "download".to_string()
}

fn on_download_event(app: &AppHandle, event: DownloadEvent<'_>) -> bool {
    match event {
        DownloadEvent::Requested { url, destination } => {
            let filename = download_filename(&url, destination);
            let dir = app
                .path()
                .download_dir()
                .ok()
                .or_else(|| app.path().home_dir().ok().map(|h| h.join("Downloads")))
                .unwrap_or_else(|| {
                    app.path()
                        .app_data_dir()
                        .unwrap_or_else(|_| std::path::PathBuf::from("."))
                });
            let _ = std::fs::create_dir_all(&dir);
            let mut candidate = filename.clone();
            if dir.join(&candidate).exists() {
                let (stem, ext) = match filename.rfind('.') {
                    Some(idx) if idx > 0 => (&filename[..idx], &filename[idx..]),
                    _ => (filename.as_str(), ""),
                };
                let mut n = 1u32;
                loop {
                    candidate = format!("{} ({}){}", stem, n, ext);
                    if !dir.join(&candidate).exists() {
                        break;
                    }
                    n += 1;
                }
            }
            *destination = dir.join(&candidate);
            tauri_plugin_log::log::info!(
                "[gemini] Download requested: {} -> {}",
                url,
                destination.display()
            );
            true
        }
        DownloadEvent::Finished { url, path, success } => {
            if success {
                tauri_plugin_log::log::info!("[gemini] Download finished: {} -> {:?}", url, path);
            } else {
                tauri_plugin_log::log::warn!("[gemini] Download failed: {}", url);
            }
            true
        }
        _ => true,
    }
}

pub fn create_main_window(app: &AppHandle, profile_override: Option<&str>) -> tauri::Result<WebviewWindow> {
    let (active_profile, settings_snapshot) = {
        let state = app.state::<AppState>();
        let settings = state.settings.lock().unwrap();
        let profile = profile_override
            .map(sanitize_profile_name)
            .unwrap_or_else(|| sanitize_profile_name(&settings.active_profile));
        (profile, settings.clone())
    };

    let initial_url = if can_reach_gemini() {
        WebviewUrl::External("https://gemini.google.com".parse().unwrap())
    } else {
        WebviewUrl::App("index.html".into())
    };

    let handle_nav = app.clone();
    let app_for_nav = app.clone();
    let app_for_load = app.clone();
    let app_for_dl = app.clone();
    let app_for_new_window = app.clone();
    let mut builder = WebviewWindowBuilder::new(
        app,
        "main",
        initial_url,
    )
    .title("Gemini")
    .inner_size(1000.0, 650.0)
    .decorations(true)
    .resizable(true)
    .always_on_top(false)
    .disable_drag_drop_handler()
    .initialization_script(webview_scripts::INIT_SCRIPT)
    .on_download(move |_webview, event| on_download_event(&app_for_dl, event))
    .on_new_window(move |url, features| {
        let scheme = url.scheme();
        if (scheme == "http" || scheme == "https") && !is_allowed_navigation_url(&url) {
            use tauri_plugin_opener::OpenerExt;
            let _ = app_for_new_window
                .opener()
                .open_url(url.as_str(), None::<&str>);
            return NewWindowResponse::Deny;
        }
        if !matches!(scheme, "http" | "https" | "about" | "blob" | "data" | "tauri") {
            return NewWindowResponse::Deny;
        }
        let label = format!("popup-{}", POPUP_SEQ.fetch_add(1, Ordering::Relaxed));
        let download_popup = is_download_url(&url);
        let app_dl = app_for_new_window.clone();
        let popup_label = label.clone();
        let app_nav = app_for_new_window.clone();
        let builder = WebviewWindowBuilder::new(
            &app_for_new_window,
            &label,
            WebviewUrl::External(url.clone()),
        )
        .title("Gemini")
        .inner_size(900.0, 650.0)
        .visible(!download_popup)
        .window_features(features)
        .disable_drag_drop_handler()
        .on_download(move |_webview, event| {
            let is_finished = matches!(&event, DownloadEvent::Finished { .. });
            let result = on_download_event(&app_dl, event);
            if is_finished && download_popup {
                if let Some(w) = app_dl.get_webview_window(&popup_label) {
                    let _ = w.close();
                }
            }
            result
        })
        .on_navigation(move |u: &tauri::Url| {
            if is_allowed_navigation_url(u) {
                true
            } else {
                use tauri_plugin_opener::OpenerExt;
                let _ = app_nav.opener().open_url(u.as_str(), None::<&str>);
                false
            }
        })
        .on_document_title_changed(|window, title| {
            let _ = window.set_title(&title);
        });
        match builder.build() {
            Ok(window) => NewWindowResponse::Create { window },
            Err(e) => {
                tauri_plugin_log::log::warn!("[gemini] Failed to create popup window: {}", e);
                if scheme == "http" || scheme == "https" {
                    use tauri_plugin_opener::OpenerExt;
                    let _ = app_for_new_window
                        .opener()
                        .open_url(url.as_str(), None::<&str>);
                }
                NewWindowResponse::Deny
            }
        }
    })
    .on_navigation(move |url: &tauri::Url| {
        let scheme = url.scheme();
        if scheme == "chrome-error"
            || scheme == "edge-error"
            || scheme == "safari-resource"
            || url.as_str().starts_with("about:neterror")
        {
            let app_c = app_for_nav.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(w) = app_c.get_webview_window("main") {
                    let _ = w.navigate(bundled_app_url(&app_c));
                }
            });
            return false;
        }
        if is_allowed_navigation_url(url) {
            true
        } else {
            use tauri_plugin_opener::OpenerExt;
            let _ = handle_nav.opener().open_url(url.as_str(), None::<&str>);
            false
        }
    })
    .on_page_load(move |window, payload| {
        if payload.event() == PageLoadEvent::Finished {
            let url = payload.url();
            let scheme = url.scheme();
            if scheme == "chrome-error"
                || scheme == "edge-error"
                || url.host_str() == Some("chromewebdata")
                || url.as_str().starts_with("about:neterror")
            {
                let _ = window.navigate(bundled_app_url(&app_for_load));
            }
        }
    });

    if active_profile != "default" {
        if let Ok(data_dir) = app.path().app_data_dir() {
            let profile_dir = data_dir.join("profiles").join(&active_profile);
            let _ = std::fs::create_dir_all(&profile_dir);
            builder = builder.data_directory(profile_dir);
        }
    }

    let window = builder.build()?;

    let mode = {
        let state = app.state::<AppState>();
        let m = *state.window_mode.lock().unwrap();
        m
    };
    match mode {
        WindowMode::App => {
            let _ = WindowManager::apply_app_mode(&window, &settings_snapshot);
        }
        WindowMode::Mini => {
            let _ = WindowManager::apply_mini_mode(&window, &settings_snapshot);
        }
    }
    let _ = WindowManager::apply_zoom(&window, settings_snapshot.zoom_level);

    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            let state = handle.state::<AppState>();
            if state.replacing_main_window.load(Ordering::SeqCst) {
                return;
            }
            let (close_to_tray, settings_to_save) = {
                let mode = *state.window_mode.lock().unwrap();
                let mut settings = state.settings.lock().unwrap();
                if let Some(w) = handle.get_webview_window("main") {
                    WindowManager::save_current_bounds(&w, mode, &mut settings);
                }
                (settings.close_to_tray, settings.clone())
            };
            let _ = commands::persist_settings(&handle, &settings_to_save);

            if close_to_tray {
                if let Some(w) = handle.get_webview_window("main") {
                    let _ = w.hide();
                }
                api.prevent_close();
            }
        }
    });

    Ok(window)
}

struct ReplaceMainWindowGuard<'a>(&'a AppState);

impl<'a> Drop for ReplaceMainWindowGuard<'a> {
    fn drop(&mut self) {
        self.0.replacing_main_window.store(false, Ordering::SeqCst);
    }
}

pub async fn replace_main_window_for_profile(
    app: &AppHandle,
    target_profile: &str,
    fallback_profile: &str,
) -> Result<(), String> {
    let state = app.state::<AppState>();
    state.replacing_main_window.store(true, Ordering::SeqCst);
    let _guard = ReplaceMainWindowGuard(&state);

    if let Some(w) = app.get_webview_window("main") {
        WindowManager::save_and_persist_bounds(app, &w);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        w.on_window_event(move |event| {
            if let WindowEvent::Destroyed = event {
                let _ = tx.send(());
            }
        });
        w.destroy().map_err(|e| format!("Failed to destroy main window: {}", e))?;

        let app_c = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _ = rx.recv_timeout(Duration::from_secs(2));
            for _ in 0..20 {
                if app_c.get_webview_window("main").is_none() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if app_c.get_webview_window("main").is_some() {
                Err("Main window did not close in time".to_string())
            } else {
                Ok(())
            }
        })
        .await
        .map_err(|e| e.to_string())??;
    }

    if let Err(e) = create_main_window(app, Some(target_profile)) {
        let _ = create_main_window(app, Some(fallback_profile));
        return Err(e.to_string());
    }

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "linux")]
    {
        // Disable DMABUF renderer on Linux to prevent white screen issues caused by GPU driver incompatibilities.
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }

    tauri::Builder::default()
        .manage(AppState::default())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_log::Builder::default().build())
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![]),
        ))
        .invoke_handler(tauri::generate_handler![
            commands::toggle_mini_mode,
            commands::close_to_tray,
            commands::exit_app,
            commands::get_settings,
            commands::update_settings,
            commands::update_shortcut,
            commands::update_toggle_shortcut,
            commands::update_settings_hotkey_command,
            commands::update_new_chat_shortcut,
            commands::open_settings_window,
            commands::close_settings_window,
            commands::adjust_zoom,
            commands::reset_zoom,
            commands::hide_if_mini_esc,
            commands::toggle_always_on_top_command,
            commands::reload_main_window,
            commands::retry_gemini_connection,
            commands::switch_profile,
            commands::create_profile,
            commands::delete_profile,
            commands::check_for_updates,
            commands::install_update
        ])
        .setup(|app| {
            let app_handle = app.handle().clone();

            {
                let state = app_handle.state::<AppState>();
                let mut settings_lock = state.settings.lock().unwrap();

                if let Ok(store) = app_handle.store("settings.json") {
                    if let Some(val) = store.get("config") {
                        if let Ok(s) = serde_json::from_value::<UserSettings>(val) {
                            *settings_lock = s;
                        }
                    }
                }
            }

            create_main_window(&app_handle, None)?;
            tray::setup_tray(&app_handle)?;
            shortcuts::setup_shortcuts(&app_handle)?;

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
