//! Thin executable entry point for Fovea.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    if let Err(err) = fovea_app::run() {
        eprintln!("Fovea 启动失败：{err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
