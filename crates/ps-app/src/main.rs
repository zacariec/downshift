#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod diagnostics;
mod hotkey;
mod ipc;
mod island;
mod runtime;
mod slint_bridge;
mod tray;
mod updater;
mod win32_host;
mod window;

use ps_hw::security::{self, SingleInstanceGuard};
use std::process::ExitCode;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

fn main() -> ExitCode {
    security::harden_dll_search_path();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut smoke = false;
    let mut read_only = false;
    let mut elevated_flag = false;
    let mut after_update = false;
    let mut open_dashboard = false;

    for arg in &args {
        match arg.as_str() {
            "--smoke" => {
                smoke = true;
                read_only = true;
            }
            "--read-only" => read_only = true,
            "--elevated" => elevated_flag = true,
            "--after-update" => after_update = true,
            "--dashboard" => open_dashboard = true,
            _ => return ExitCode::from(2),
        }
    }

    if elevated_flag && !security::is_process_elevated() {
        return ExitCode::from(3);
    }

    let _guard = match SingleInstanceGuard::acquire(smoke, elevated_flag || after_update) {
        Ok(Some(g)) => g,
        Ok(None) => {
            if !smoke {
                tray::summon_existing_instance();
                return ExitCode::SUCCESS;
            }
            return ExitCode::from(15);
        }
        Err(e) => {
            eprintln!("Singleton mutex error: {e}");
            return ExitCode::from(1);
        }
    };

    if !smoke {
        if let Ok(exe) = std::env::current_exe() {
            let updates_dir = ps_core::FileStore::live()
                .ok()
                .map(|s| s.root().join("updates"));
            updater::cleanup_old_binary(&exe, updates_dir.as_deref());
        }
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    // Pass read_only flag through: live GPU control is enabled only when !read_only && !smoke && elevated.
    let start_open = open_dashboard || read_only;
    let code = window::run_app(read_only, smoke, start_open, open_dashboard);

    unsafe {
        CoUninitialize();
    }

    ExitCode::from(code as u8)
}
