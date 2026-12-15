#![cfg_attr(windows, windows_subsystem = "windows")]

mod client;
mod config;
#[cfg(windows)]
mod win_proc;
#[cfg(windows)]
mod win_sys;
#[cfg(windows)]
mod win_tray;

#[cfg(windows)]
fn main() {
    match config::AppConfig::from_env_and_args() {
        Ok(cfg) => win_tray::run(cfg),
        Err(err) => win_proc::show_error_dialog("AnyMount", &err),
    }
}

#[cfg(not(windows))]
fn main() {
    let _ = config::AppConfig::from_env_and_args();
    eprintln!("anymount-app is currently supported on Windows; use `anymount ui` on this platform.");
}
