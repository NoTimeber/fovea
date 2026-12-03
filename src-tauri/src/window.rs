//! Main window lifecycle management: restore existing window or dynamically
//! recreate a fresh WebView window after close-to-tray destruction.

use std::sync::Mutex;

use tauri::{AppHandle, Manager, Runtime, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// Canonical label of the primary desktop window configured in `tauri.conf.json`.
pub const MAIN_WINDOW_LABEL: &str = "main";

/// Serializes window restore/recreate attempts across rapid tray clicks and
/// concurrent single-instance activations so two `"main"` windows are never raced.
static WINDOW_RECREATE_LOCK: Mutex<()> = Mutex::new(());

/// Dispatches [`show_or_recreate_main_window`] on a dedicated worker thread.
///
/// On Windows, synchronous system callbacks such as tray icon/menu handlers and
/// `tauri-plugin-single-instance`'s `WM_COPYDATA` handler must never call
/// `WebviewWindowBuilder::build()` inline (nor via `run_on_main_thread`, which
/// runs synchronously when already on the main thread), as doing so can fail with
/// `RPC_E_CANTCALLOUT_ININPUTSYNCCALL` or deadlock the WebView2 message pump.
/// Spawning an OS worker thread routes creation safely through Tauri's event loop proxy.
pub fn spawn_show_or_recreate_main_window<R: Runtime>(app: &AppHandle<R>) {
    let app_handle = app.clone();
    std::thread::spawn(move || {
        if let Err(err) = show_or_recreate_main_window(&app_handle) {
            eprintln!("[fovea::window] failed to show or recreate main window: {err}");
        }
    });
}

/// Restores and focuses the main window if it is still open; otherwise dynamically
/// recreates it from `tauri.conf.json` (or default dimensions) so the WebView is
/// instantiated on demand after tray standby.
///
/// Must only be invoked from a worker thread (via [`spawn_show_or_recreate_main_window`])
/// so that acquiring `WINDOW_RECREATE_LOCK` never blocks the main UI event loop.
pub fn show_or_recreate_main_window<R: Runtime>(
    app: &AppHandle<R>,
) -> tauri::Result<WebviewWindow<R>> {
    let _guard = WINDOW_RECREATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        bring_window_to_front(&window)?;
        return Ok(window);
    }

    let window = if let Some(win_cfg) = app
        .config()
        .app
        .windows
        .iter()
        .find(|cfg| cfg.label == MAIN_WINDOW_LABEL)
    {
        WebviewWindowBuilder::from_config(app, win_cfg)?.build()?
    } else {
        WebviewWindowBuilder::new(app, MAIN_WINDOW_LABEL, WebviewUrl::default())
            .title("Fovea")
            .inner_size(1120.0, 740.0)
            .min_inner_size(820.0, 540.0)
            .resizable(true)
            .build()?
    };

    bring_window_to_front(&window)?;
    Ok(window)
}

fn bring_window_to_front<R: Runtime>(window: &WebviewWindow<R>) -> tauri::Result<()> {
    if let Err(err) = window.unminimize() {
        eprintln!("[fovea::window] failed to unminimize main window: {err}");
    }
    window.show()?;
    window.set_focus()?;
    Ok(())
}
