#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! A small native shell around the same page served to browser users.
mod download;
mod launch;
mod menu_text;
mod models;
mod peers;

use launch::{Launcher, Progress};
use menu_text::Current;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{
    AppHandle, Manager, WebviewUrl, WebviewWindowBuilder,
    menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

#[tauri::command]
fn begin_setup(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<Launcher>>,
) -> Result<(), String> {
    require_launcher(&window)?;
    state.start();
    Ok(())
}

#[tauri::command]
fn setup_status(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<Launcher>>,
) -> Result<Progress, String> {
    require_launcher(&window)?;
    Ok(state.progress.lock().unwrap().clone())
}

/// Open the music page. A language chosen on the setup page since the page last opened is
/// handed to it, and the page keeps it as its own choice.
#[tauri::command]
fn open_studio(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<Launcher>>,
    language: Option<String>,
) -> Result<(), String> {
    require_launcher(&window)?;
    if !state.progress.lock().unwrap().ready {
        return Err("Service is not ready".into());
    }
    // The page shows the desktop's own settings when it knows it is in the desktop.
    let mut url = state.url.clone();
    url.query_pairs_mut().append_pair("client", "desktop");
    if let Some(language) = language.filter(|code| menu_text::supported(code)) {
        url.query_pairs_mut().append_pair("lang", &language);
    }
    window.navigate(url).map_err(|error| error.to_string())
}

/// The language chosen on the setup page: saved for the next start, and the native menus and
/// dialogs switch to it now.
#[tauri::command]
fn set_language(
    window: tauri::WebviewWindow,
    app: AppHandle,
    language: String,
) -> Result<(), String> {
    require_launcher(&window)?;
    if !menu_text::supported(&language) {
        return Err(format!("Unknown language {language}"));
    }
    acemusic::settings::merge(&serde_json::json!({ menu_text::SETTING: language }))
        .map_err(|error| error.to_string())?;
    let labels = menu_text::for_languages([language]);
    build_menus(&app, &labels).map_err(|error| error.to_string())?;
    *app.state::<Current>().0.lock().unwrap() = labels;
    Ok(())
}

/// The application menu and the tray menu, in the given labels. Their item ids stay the same,
/// so rebuilding them for another language keeps the handlers in `on_menu_event`.
fn build_menus(app: &AppHandle, labels: &HashMap<String, String>) -> tauri::Result<()> {
    let stop = MenuItem::with_id(app, "stop", &labels["stop"], true, None::<&str>)?;
    // Quitting the client quits the service it started — all or nothing. The
    // "close client, keep service running" exits are gone, so every path leads to
    // the same owned-service stop.
    let quit = MenuItem::with_id(app, "quit", &labels["quit"], true, None::<&str>)?;
    let reconnect = MenuItem::with_id(app, "reconnect", &labels["reconnect"], true, None::<&str>)?;
    let reveal = MenuItem::with_id(app, "reveal", &labels["reveal"], true, None::<&str>)?;
    let setup = MenuItem::with_id(app, "setup", &labels["setup"], true, None::<&str>)?;
    let application = Submenu::with_items(
        app,
        "ACE Music",
        true,
        &[&setup, &reconnect, &reveal, &stop, &quit],
    )?;
    // Native Edit items supply the standard macOS copy/paste shortcuts.
    let edit = Submenu::with_items(
        app,
        &labels["edit"],
        true,
        &[
            &PredefinedMenuItem::undo(app, Some(&labels["undo"]))?,
            &PredefinedMenuItem::redo(app, Some(&labels["redo"]))?,
            &PredefinedMenuItem::cut(app, Some(&labels["cut"]))?,
            &PredefinedMenuItem::copy(app, Some(&labels["copy"]))?,
            &PredefinedMenuItem::paste(app, Some(&labels["paste"]))?,
            &PredefinedMenuItem::select_all(app, Some(&labels["select_all"]))?,
        ],
    )?;
    app.set_menu(Menu::with_items(app, &[&application, &edit])?)?;
    // The tray icon's menu shows the window or quits. Its items are handled with the
    // application menu's.
    let tray_menu = Menu::with_items(
        app,
        &[
            &MenuItem::with_id(app, "show", &labels["show"], true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "leave", &labels["quit"], true, None::<&str>)?,
            &MenuItem::with_id(app, "tray-stop", &labels["stop"], true, None::<&str>)?,
        ],
    )?;
    if let Some(tray) = app.tray_by_id("main") {
        tray.set_menu(Some(tray_menu))?;
    }
    Ok(())
}

/// Bring the window back, from the tray or a second launch.
fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Quit the client. The service goes with it when this client started it; a service that
/// was already running when the client connected belongs to whoever started it.
fn leave(app: &AppHandle) {
    let launcher = Arc::clone(app.state::<Arc<Launcher>>().inner());
    if !launcher.owns_service() {
        app.exit(0);
        return;
    }
    // Shutdown takes a few seconds and releases the models' memory; the window is gone
    // meanwhile.
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
    let app = app.clone();
    std::thread::spawn(move || {
        if let Err(error) = launcher.stop() {
            let text = app
                .state::<Current>()
                .text("stop_failed_running", &format!("{error:#}"));
            app.dialog()
                .message(text)
                .title("ACE Music")
                .blocking_show();
        }
        app.exit(0);
    });
}

/// "Minimize to the tray when closed", chosen in the music page's settings.
fn close_to_tray() -> bool {
    acemusic::settings::read()["close_to_tray"] == true
}

/// The computer, the recommended configuration and what is saved, for the setup page.
#[tauri::command]
fn onboarding_state(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<Launcher>>,
) -> Result<serde_json::Value, String> {
    require_launcher(&window)?;
    // Another program on the port is reported when the service is started, not here.
    Ok(launch::onboarding(state.probe().unwrap_or(false)))
}

/// What a models folder holds, and what would be loaded for a wanted precision.
#[tauri::command]
fn inspect_models(
    window: tauri::WebviewWindow,
    path: String,
    precision: Option<String>,
) -> Result<acemusic::models::Inspection, String> {
    require_launcher(&window)?;
    Ok(acemusic::models::inspect(
        std::path::Path::new(path.trim()),
        precision
            .as_deref()
            .and_then(acemusic::plan::Precision::parse),
    ))
}

/// The native folder dialog. Async: the dialog must not block the window's thread.
#[tauri::command]
async fn pick_folder(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
) -> Result<Option<String>, String> {
    require_launcher(&window)?;
    Ok(app
        .dialog()
        .file()
        .blocking_pick_folder()
        .and_then(|folder| folder.into_path().ok())
        .map(|folder| folder.to_string_lossy().into_owned()))
}

/// What a model download would fetch for this computer, and how much of it is missing.
/// Async: the hub is asked over the network.
#[tauri::command]
async fn models_offer(
    window: tauri::WebviewWindow,
    request: models::Request,
) -> Result<serde_json::Value, serde_json::Value> {
    let other = |message: String| serde_json::json!({"kind": "other", "message": message});
    require_launcher(&window).map_err(other)?;
    tauri::async_runtime::spawn_blocking(move || models::offer(&request))
        .await
        .map_err(|error| other(error.to_string()))?
        .map_err(|error| models::failure(&error))
}

#[tauri::command]
fn download_models(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<models::Downloads>>,
    request: models::Request,
) -> Result<(), String> {
    require_launcher(&window)?;
    state.start(request);
    Ok(())
}

#[tauri::command]
fn download_status(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<models::Downloads>>,
) -> Result<models::Status, String> {
    require_launcher(&window)?;
    Ok(state.status.lock().unwrap().clone())
}

#[tauri::command]
fn stop_download(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<models::Downloads>>,
) -> Result<(), String> {
    require_launcher(&window)?;
    state.stop();
    Ok(())
}

/// Save the setup page's choices, then (re)start the service with them.
#[tauri::command]
fn apply_setup(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<Launcher>>,
    models: Option<String>,
    launch: serde_json::Value,
    client: Option<serde_json::Value>,
) -> Result<(), String> {
    require_launcher(&window)?;
    launch::save_setup(models.as_deref(), &launch, client.as_ref())
        .map_err(|error| format!("{error:#}"))?;
    state.restart();
    Ok(())
}

/// App-defined commands also check the caller, independently of plugin permissions.
/// The HTTP music page keeps using its existing API and has no setup/native bridge.
fn require_launcher(window: &tauri::WebviewWindow) -> Result<(), String> {
    let url = window.url().map_err(|error| error.to_string())?;
    if window.label() == "main"
        && (url.scheme() == "tauri" || url.host_str() == Some("tauri.localhost"))
    {
        Ok(())
    } else {
        Err("This action is only available from the bundled setup page".into())
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            show_window(app)
        }))
        .plugin(tauri_plugin_dialog::init())
        // The plugin's own link script would hand a target="_blank" click to IPC, which the
        // served music page may not use (it has no IPC permissions), so the click was dropped.
        // Without it the click reaches on_navigation below, which opens the system browser.
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // On macOS, destroying the last window can leave an invisible
                // single-instance app: the window is hidden or the client exits.
                api.prevent_close();
                if close_to_tray() {
                    // The client and the service stay; the tray icon brings the window back.
                    let _ = window.hide();
                } else {
                    leave(window.app_handle());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            begin_setup,
            setup_status,
            open_studio,
            set_language,
            onboarding_state,
            inspect_models,
            pick_folder,
            apply_setup,
            models_offer,
            download_models,
            download_status,
            stop_download,
            peers::peer_scan,
            peers::peer_catalog,
            peers::peer_copy,
            peers::peer_copy_status
        ])
        .setup(|app| {
            let launcher = Arc::new(Launcher::new()?);
            let origin = launcher.url.origin();
            app.manage(launcher);
            app.manage(download::LastDownload::default());
            app.manage(Arc::new(models::Downloads::default()));
            // The language chosen on the setup page, else the system's.
            let saved = acemusic::settings::read()[menu_text::SETTING]
                .as_str()
                .map(str::to_owned);
            let labels =
                menu_text::for_languages(saved.into_iter().chain(sys_locale::get_locales()));
            // The tray icon: a click shows the window, its menu (from build_menus) shows it
            // or quits.
            let mut tray = TrayIconBuilder::with_id("main")
                .tooltip("ACE Music")
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            build_menus(app.handle(), &labels)?;
            app.manage(Current(Mutex::new(labels)));
            let handle = app.handle().clone();
            let downloads = app.handle().clone();
            let download_origin = origin.clone();
            let links = app.handle().clone();
            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("ACE Music")
                .inner_size(1280.0, 850.0)
                .min_inner_size(800.0, 600.0)
                .on_navigation(move |url| {
                    // Local launcher origins differ between Tauri platforms. Only
                    // the configured music service may replace the launcher page.
                    if url.origin() == origin
                        || matches!(url.scheme(), "tauri" | "about")
                        || matches!(url.host_str(), Some("tauri.localhost"))
                    {
                        return true;
                    }
                    if matches!(url.scheme(), "http" | "https") {
                        let _ = handle.opener().open_url(url.as_str(), None::<&str>);
                    }
                    false
                })
                .on_new_window(move |url, _| {
                    if matches!(url.scheme(), "http" | "https") {
                        let _ = links.opener().open_url(url.as_str(), None::<&str>);
                    }
                    tauri::webview::NewWindowResponse::Deny
                })
                .on_download(move |_webview, event| match event {
                    tauri::webview::DownloadEvent::Requested { url, destination } => {
                        if url.origin() != download_origin {
                            return false;
                        }
                        let name = destination
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("download");
                        // The WebView callback may run on the UI thread. Cancel
                        // its download and save through a worker after Save As.
                        download::save(downloads.clone(), url, name.to_owned());
                        false
                    }
                    tauri::webview::DownloadEvent::Finished { .. } => true,
                    _ => true,
                })
                .build()?;
            Ok(())
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            "reveal" => {
                if let Some(path) = app
                    .state::<download::LastDownload>()
                    .0
                    .lock()
                    .unwrap()
                    .as_ref()
                {
                    let _ = app.opener().reveal_item_in_dir(path);
                }
            }
            // "#setup" opens the setup steps even when setup was completed before.
            id @ ("reconnect" | "setup") => {
                if let Some(window) = app.get_webview_window("main") {
                    let url = format!(
                        "{}/index.html{}",
                        if cfg!(windows) {
                            "http://tauri.localhost"
                        } else {
                            "tauri://localhost"
                        },
                        if id == "setup" { "#setup" } else { "" }
                    );
                    let _ = window.navigate(url.parse().expect("static launcher URL"));
                }
            }
            "show" => show_window(app),
            "leave" => leave(app),
            // Quitting goes through leave(): a service this client started is stopped
            // with it, on every path.
            "quit" | "tray-quit" => leave(app),
            "stop" | "tray-stop" => {
                let app = app.clone();
                let launcher = Arc::clone(app.state::<Arc<Launcher>>().inner());
                std::thread::spawn(move || match launcher.stop() {
                    Ok(()) => app.exit(0),
                    Err(error) => {
                        let text = app
                            .state::<Current>()
                            .text("stop_failed", &format!("{error:#}"));
                        app.dialog()
                            .message(text)
                            .title("ACE Music")
                            .blocking_show();
                    }
                });
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("Could not start ACE Music desktop")
        .run(|app, event| {
            // All or nothing: however the client exits, a service this client started
            // does not outlive it. The normal paths stop it before exiting; this is
            // the net for any path that did not, and it stays silent — a failure here
            // has no UI left to show.
            if let tauri::RunEvent::Exit = event {
                let launcher = app.state::<Arc<Launcher>>().inner();
                if launcher.owns_service() {
                    let _ = launcher.stop();
                }
            }
        });
}
