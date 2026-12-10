use crate::{
    audio,
    engine::{Config, Controller, Status},
    protocol,
};
use std::sync::Mutex;
use tauri::{
    Manager,
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
};

struct AppState {
    controller: Controller,
    last_config: Option<Config>,
}

#[tauri::command]
fn status(state: tauri::State<'_, Mutex<AppState>>) -> Status {
    state.lock().unwrap().controller.status()
}

#[tauri::command]
fn pairing_key() -> Result<String, String> {
    protocol::new_key()
}

#[tauri::command]
async fn start(app: tauri::AppHandle, config: Config) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        state.controller.start(config.clone())?;
        state.last_config = Some(config);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn stop(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<Mutex<AppState>>()
            .lock()
            .unwrap()
            .controller
            .stop()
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

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show(app)))
        .invoke_handler(tauri::generate_handler![status, pairing_key, start, stop])
        .setup(|app| {
            let controller =
                Controller::new(audio::journal_path()?).map_err(std::io::Error::other)?;
            app.manage(Mutex::new(AppState {
                controller,
                last_config: None,
            }));
            let open = MenuItem::with_id(app, "open", "Open Audio Sync", true, None::<&str>)?;
            let toggle = MenuItem::with_id(app, "toggle", "Toggle ON / OFF", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit (restore audio)", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &toggle, &quit])?;
            TrayIconBuilder::new()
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
                            let status = state.controller.status();
                            let result = if status.active || status.recovery_required {
                                state.controller.stop()
                            } else if let Some(config) = state.last_config.clone() {
                                state.controller.start(config)
                            } else {
                                show(&handle);
                                return;
                            };
                            if result.is_err() {
                                show(&handle);
                            }
                        });
                    }
                    "quit" => {
                        let result = app
                            .state::<Mutex<AppState>>()
                            .lock()
                            .unwrap()
                            .controller
                            .stop();
                        if result.is_ok() {
                            app.exit(0);
                        } else {
                            show(app);
                        }
                    }
                    _ => {}
                })
                .build(app)?;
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
