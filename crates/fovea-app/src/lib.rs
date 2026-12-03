//! Pure Rust + CPUI immediate-mode desktop interface layer for Fovea.
//!
//! `fovea-app` owns the Simplified Chinese 3-pane GTD layout (navigation sidebar,
//! central task stage with native IME quick-capture input, and right-hand inspector),
//! desktop keyboard shortcuts, and platform-appropriate SQLite database path resolution.
//! Core domain rules and SQLite WAL persistence are invoked directly in-process from
//! `fovea-core` with zero IPC overhead.

pub mod app;
pub mod error;
pub mod paths;
pub mod views;

use cpui::{Appearance, BaseColor, Color, Locale, Options, Theme};

pub use app::FoveaApp;
pub use error::{AppError, AppResult};
pub use paths::{DATABASE_FILENAME, default_data_dir, default_database_path};
pub use views::{AppCommand, BuiltInView, default_keymap};

/// Default logical window dimensions `(width, height)` for the Fovea desktop shell.
pub const DEFAULT_WINDOW_SIZE: (f32, f32) = (1120.0, 740.0);

/// Minimum logical window dimensions `(width, height)` preserving usable 3-pane geometry.
pub const MIN_WINDOW_SIZE: (f32, f32) = (840.0, 560.0);

/// Builds the default [`cpui::Options`] for Fovea's main desktop window.
pub fn window_options() -> Options {
    let light = Theme::light()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x0284c7));
    let dark = Theme::dark()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x38bdf8));

    Options::new("Fovea")
        .size(DEFAULT_WINDOW_SIZE.0, DEFAULT_WINDOW_SIZE.1)
        .min_size(MIN_WINDOW_SIZE.0, MIN_WINDOW_SIZE.1)
        .appearance(Appearance::System)
        .themes(light, dark)
        .keymap(default_keymap())
        .locale(Locale::zh_cn())
}

/// Resolves the platform local database path, opens SQLite WAL storage, and launches
/// Fovea's native CPUI window until closed.
pub fn run() -> AppResult<()> {
    let db_path = default_database_path()?;
    let app = FoveaApp::open(&db_path)?;
    cpui::run(window_options(), app)?;
    Ok(())
}
