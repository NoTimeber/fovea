//! Main window lifecycle management: restore existing window or dynamically
//! recreate a fresh WebView window after close-to-tray destruction.

use tauri::{AppHandle, Manager, Runtime, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// Canonical label of the primary desktop window configured in `tauri.conf.json`.
pub const MAIN_WINDOW_LABEL: &str = "main";

/// Restores and focuses the main window if it is still open; otherwise dynamically
/// recreates it from `tauri.conf.json` (or default dimensions) so the WebView is
/// instantiated on demand after tray standby.
pub fn show_or_recreate_main_window<R: Runtime>(
    app: &AppHandle<R>,
) -> tauri::Result<WebviewWindow<R>> {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let _ = window.unminimize();
        window.show()?;
        window.set_focus()?;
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

    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
    Ok(window)
}
