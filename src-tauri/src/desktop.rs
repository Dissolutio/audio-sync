use crate::{
    audio, config,
    engine::{Config, Controller, NetworkState, Role, Status},
    network::{self, NetworkId},
    protocol,
};
use serde::Serialize;
use std::{sync::Mutex, thread, time::Duration};
use tauri::{
    Manager,
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
};

struct AppState {
    controller: Controller,
    startup: Option<Config>,
    startup_error: Option<String>,
}

struct SettingsLock(Mutex<()>);

#[tauri::command]
fn status(state: tauri::State<'_, Mutex<AppState>>) -> Status {
    current_status(&state.lock().unwrap())
}

fn current_status(state: &AppState) -> Status {
    let mut status = state.controller.status();
    if let Some(config) = &state.startup {
        status.active = true;
        status.role = Some(config.role);
        status.network_state = if config.role == Role::Sender {
            NetworkState::Searching
        } else {
            NetworkState::Listening
        };
        status.error.clone_from(&state.startup_error);
    }
    status
}

#[derive(Serialize)]
struct SavedConfig {
    config: config::Settings,
    remember_key: bool,
    autostart: bool,
}

#[tauri::command]
fn load_config(lock: tauri::State<'_, SettingsLock>) -> Result<SavedConfig, String> {
    let _guard = lock.0.lock().unwrap();
    let settings = config::load()?;
    Ok(SavedConfig {
        remember_key: settings.key.is_some(),
        autostart: settings.start_on_login,
        config: settings,
    })
}

#[tauri::command]
fn save_config(
    config: Config,
    remember_key: bool,
    lock: tauri::State<'_, SettingsLock>,
) -> Result<(), String> {
    let _guard = lock.0.lock().unwrap();
    if remember_key {
        protocol::Wire::new(&config.key)?;
    }
    let mut settings = config::load()?;
    settings.role = Some(config.role);
    settings.key = remember_key.then_some(config.key);
    settings.host = config.host;
    config::save(&settings)
}

#[tauri::command]
fn forget_key(lock: tauri::State<'_, SettingsLock>) -> Result<(), String> {
    let _guard = lock.0.lock().unwrap();
    config::forget_key().map(|_| ())
}

#[tauri::command]
fn set_autostart(enabled: bool, lock: tauri::State<'_, SettingsLock>) -> Result<(), String> {
    let _guard = lock.0.lock().unwrap();
    let mut settings = config::load()?;
    let previous = settings.start_on_login;
    config::set_autostart(enabled)?;
    settings.start_on_login = enabled;
    if let Err(error) = config::save(&settings) {
        let _ = config::set_autostart(previous);
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
fn pairing_key() -> Result<String, String> {
    protocol::new_key()
}

#[tauri::command]
async fn start(app: tauri::AppHandle, mut config: Config) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        config.trusted_networks = {
            let settings_lock = app.state::<SettingsLock>();
            let _guard = settings_lock.0.lock().unwrap();
            config::load()?.trusted_network_ids()
        };
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        state.startup = None;
        state.startup_error = None;
        state.controller.start(config)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn stop(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        state.startup = None;
        state.startup_error = None;
        state.controller.stop()
    })
    .await
    .map_err(|e| e.to_string())?
}

fn show(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn saved_engine_config(settings: &config::Settings) -> Option<Config> {
    let key = settings.key.clone()?;
    protocol::Wire::new(&key).ok()?;
    Some(Config {
        role: settings.role?,
        key,
        host: settings.host,
        trusted_networks: settings.trusted_network_ids(),
    })
}

#[derive(Serialize)]
struct NetworkInfo {
    /// The network this laptop is on now, if it can be identified.
    current: Option<NetworkId>,
    current_trusted: bool,
    trusted: Vec<NetworkId>,
    allow_any_network: bool,
}

#[tauri::command]
fn network_info(lock: tauri::State<'_, SettingsLock>) -> Result<NetworkInfo, String> {
    let current = network::current_named();
    let settings = {
        let _guard = lock.0.lock().unwrap();
        let mut settings = config::load()?;
        // Refresh the saved label of the current trusted network once its name is known
        // (e.g. entries trusted before names were shown).
        if let Some(current) = current.as_ref().filter(|n| n.name.is_some())
            && let Some(saved) = settings
                .trusted_networks
                .iter_mut()
                .find(|t| t.id == current.id)
            && saved != current
        {
            *saved = current.clone();
            config::save(&settings)?;
        }
        settings
    };
    Ok(NetworkInfo {
        current_trusted: current
            .as_ref()
            .is_some_and(|n| settings.trusted_networks.iter().any(|t| t.id == n.id)),
        current,
        trusted: settings.trusted_networks,
        allow_any_network: settings.allow_any_network,
    })
}

/// Saves a change to the network policy, then restarts a running Host so the change
/// applies now (a paused Host starts listening once its network is trusted).
fn update_network_policy(
    app: &tauri::AppHandle,
    change: impl FnOnce(&mut config::Settings) -> Result<(), String>,
) -> Result<(), String> {
    let settings = {
        let settings_lock = app.state::<SettingsLock>();
        let _guard = settings_lock.0.lock().unwrap();
        let mut settings = config::load()?;
        change(&mut settings)?;
        config::save(&settings)?;
        settings
    };
    let state = app.state::<Mutex<AppState>>();
    let mut state = state.lock().unwrap();
    let status = current_status(&state);
    if status.active && status.role == Some(Role::Host) && state.startup.is_none() {
        let Some(config) = saved_engine_config(&settings) else {
            return Err("Saved. Turn the Host OFF and ON to apply it.".into());
        };
        state.controller.stop()?;
        state.controller.start(config)?;
    }
    Ok(())
}

#[tauri::command]
async fn trust_current_network(app: tauri::AppHandle) -> Result<NetworkId, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let network = network::current_named().ok_or(
            "This network can't be identified (no router found). Connect to a network \
             with a router, or allow any network.",
        )?;
        let trusted = network.clone();
        update_network_policy(&app, move |settings| {
            settings.trust(trusted);
            Ok(())
        })?;
        Ok(network)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn forget_trusted_networks(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        update_network_policy(&app, |settings| {
            settings.trusted_networks.clear();
            Ok(())
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn set_allow_any_network(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        update_network_policy(&app, move |settings| {
            settings.allow_any_network = enabled;
            Ok(())
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show(app)))
        .invoke_handler(tauri::generate_handler![
            status,
            pairing_key,
            start,
            stop,
            load_config,
            save_config,
            forget_key,
            set_autostart,
            network_info,
            trust_current_network,
            forget_trusted_networks,
            set_allow_any_network
        ])
        .setup(|app| {
            let controller =
                Controller::new(audio::journal_path()?).map_err(std::io::Error::other)?;
            let saved = config::load();
            let startup = if config::is_autostart_launch() {
                saved.as_ref().ok().and_then(saved_engine_config)
            } else {
                None
            };
            let show_window = !config::is_autostart_launch() || startup.is_none();
            app.manage(Mutex::new(AppState {
                controller,
                startup,
                startup_error: saved.err(),
            }));
            app.manage(SettingsLock(Mutex::new(())));
            if show_window {
                show(app.handle());
            }
            let open = MenuItem::with_id(app, "open", "Open Audio Sync", true, None::<&str>)?;
            let tray_status = MenuItem::with_id(app, "status", "OFF", false, None::<&str>)?;
            let toggle = MenuItem::with_id(app, "toggle", "Toggle ON / OFF", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit (restore audio)", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &tray_status, &toggle, &quit])?;
            let tray = TrayIconBuilder::new()
                .icon(
                    app.default_window_icon()
                        .ok_or("Missing application icon")?
                        .clone(),
                )
                .tooltip("Audio Sync — open to check ON / OFF status")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show(app),
                    "toggle" => {
                        let handle = app.clone();
                        tauri::async_runtime::spawn_blocking(move || {
                            let state = handle.state::<Mutex<AppState>>();
                            let mut state = state.lock().unwrap();
                            let status = current_status(&state);
                            let result = if status.active || status.recovery_required {
                                state.startup = None;
                                state.startup_error = None;
                                state.controller.stop()
                            } else {
                                let settings_lock = handle.state::<SettingsLock>();
                                let _guard = settings_lock.0.lock().unwrap();
                                match config::load()
                                    .ok()
                                    .and_then(|saved| saved_engine_config(&saved))
                                {
                                    Some(config) => state.controller.start(config),
                                    None => {
                                        show(&handle);
                                        return;
                                    }
                                }
                            };
                            if result.is_err() {
                                show(&handle);
                            }
                        });
                    }
                    "quit" => {
                        let state = app.state::<Mutex<AppState>>();
                        let mut state = state.lock().unwrap();
                        state.startup = None;
                        let result = state.controller.stop();
                        drop(state);
                        if result.is_ok() {
                            app.exit(0);
                        } else {
                            show(app);
                        }
                    }
                    _ => {}
                })
                .build(app)?;
            let handle = app.handle().clone();
            thread::spawn(move || {
                loop {
                    let state = handle.state::<Mutex<AppState>>();
                    let mut state = state.lock().unwrap();
                    if let Some(config) = state.startup.clone() {
                        match state.controller.start(config) {
                            Ok(()) => {
                                state.startup = None;
                                state.startup_error = None;
                            }
                            Err(error) => state.startup_error = Some(error),
                        }
                    }
                    let status = current_status(&state);
                    drop(state);
                    let label = if status.recovery_required {
                        "Recovery required"
                    } else if !status.active {
                        "OFF"
                    } else {
                        match status.network_state {
                            NetworkState::Searching => "Sender searching",
                            NetworkState::Connected => "Sender streaming",
                            NetworkState::Reconnecting => "Sender reconnecting",
                            NetworkState::Listening => "Host listening",
                            NetworkState::Untrusted => "Host paused (untrusted network)",
                            NetworkState::Idle => "ON",
                        }
                    };
                    let _ = tray.set_tooltip(Some(format!("Audio Sync — {label}")));
                    let _ = tray_status.set_text(label);
                    thread::sleep(Duration::from_secs(1));
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("Unable to initialize Audio Sync");
    app.run(|app, event| {
        if let tauri::RunEvent::Exit = event
            && let Some(state) = app.try_state::<Mutex<AppState>>()
        {
            let _ = state.lock().unwrap().controller.stop();
        }
    });
}
