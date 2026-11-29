use crate::commands::{AppState, CmdResult, api_error};
use tauri::{AppHandle, Manager, Window, WindowEvent};

pub const CLOSE_ACTION: &str = "window_close_action";
pub const MINIMIZE_ACTION: &str = "window_minimize_action";

#[derive(Clone, Copy, Default)]
enum MinimizeAction {
    #[default]
    Tray,
    Taskbar,
    Both,
}

#[derive(Default)]
pub struct WindowBehavior {
    exit_on_close: bool,
    minimize: MinimizeAction,
}

impl WindowBehavior {
    pub fn set(&mut self, key: &str, value: &str) {
        match key {
            CLOSE_ACTION => self.exit_on_close = value == "exit",
            MINIMIZE_ACTION => {
                self.minimize = match value {
                    "taskbar" => MinimizeAction::Taskbar,
                    "both" => MinimizeAction::Both,
                    _ => MinimizeAction::Tray,
                };
            }
            _ => {}
        }
    }
}

pub async fn load_settings(state: &AppState, db: &truemail_core::storage::Db) {
    let close = db.setting(CLOSE_ACTION).await.ok().flatten();
    let minimize = match db.setting(MINIMIZE_ACTION).await.ok().flatten() {
        Some(value) => value,
        None => {
            let legacy = db.setting("minimize_to_tray").await.ok().flatten();
            if legacy.as_deref() == Some("0") {
                "both".into()
            } else {
                "tray".into()
            }
        }
    };
    if let Ok(mut behavior) = state.window_behavior.lock() {
        behavior.set(CLOSE_ACTION, close.as_deref().unwrap_or("tray"));
        behavior.set(MINIMIZE_ACTION, &minimize);
    }
}

fn set_tray_visible(app: &AppHandle, visible: bool) {
    if let Some(tray) = app.tray_by_id("main-tray")
        && let Err(error) = tray.set_visible(visible)
    {
        tracing::warn!(%error, "не удалось изменить видимость значка программы");
    }
}

fn hide_in_tray(window: &Window) -> tauri::Result<()> {
    set_tray_visible(window.app_handle(), true);
    window.hide()
}

fn minimize_action(window: &Window) -> MinimizeAction {
    window
        .state::<AppState>()
        .window_behavior
        .lock()
        .map_or(MinimizeAction::default(), |behavior| behavior.minimize)
}

#[tauri::command]
pub fn minimize_main_window(window: Window) -> CmdResult<()> {
    if window.label() != "main" {
        return Ok(());
    }
    match minimize_action(&window) {
        MinimizeAction::Tray => hide_in_tray(&window)
            .or_else(|_| window.minimize())
            .map_err(|error| api_error(error.to_string()))?,
        action => {
            window
                .minimize()
                .map_err(|error| api_error(error.to_string()))?;
            set_tray_visible(window.app_handle(), matches!(action, MinimizeAction::Both));
        }
    }
    Ok(())
}

pub fn on_window_event(window: &Window, event: &WindowEvent) {
    if window.label() != "main" {
        return;
    }
    let app = window.app_handle();
    let state = app.state::<AppState>();
    match event {
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            if state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            let exit = state
                .window_behavior
                .lock()
                .is_ok_and(|behavior| behavior.exit_on_close);
            if exit {
                crate::quit_application(app);
            } else {
                crate::save_main_window_state(app);
                if let Err(error) = hide_in_tray(window) {
                    tracing::warn!(%error, "не удалось скрыть окно программы");
                }
            }
        }
        WindowEvent::Focused(true) => {
            if matches!(minimize_action(window), MinimizeAction::Taskbar) {
                set_tray_visible(app, true);
            }
        }
        WindowEvent::Focused(false) | WindowEvent::Resized(_) => {
            if !window.is_visible().unwrap_or(false) || !window.is_minimized().unwrap_or(false) {
                return;
            }
            match minimize_action(window) {
                MinimizeAction::Tray => {
                    if let Err(error) = hide_in_tray(window) {
                        tracing::warn!(%error, "не удалось скрыть свёрнутое окно");
                    }
                }
                MinimizeAction::Taskbar => set_tray_visible(app, false),
                MinimizeAction::Both => {}
            }
        }
        _ => {}
    }
}
