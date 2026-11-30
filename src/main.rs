#![windows_subsystem = "windows"]
//! Framegrab: a fast screenshot, text-grab, scrolling-capture and screen-recording tool.

mod app;
mod autostart;
mod bar;
mod capture;
mod config;
mod dxgi;
mod dragout;
mod editor;
mod feedback;
mod gfx;
mod history;
mod hook;
mod ocr;
mod output;
mod overlay;
mod pin;
mod process;
mod upload;
mod record;
mod scroll;
mod settings;
mod snap;
mod toast;
mod trim;
mod translate;
mod ui;
mod updater;
mod winfo;
mod win;

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows_core::PCWSTR;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    let after = |f: &str| args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).cloned();

    if let Some(p) = after("--edit") {
        editor::run(std::path::PathBuf::from(p), after("--out").map(std::path::PathBuf::from));
        return;
    }
    if let Some(p) = after("--trim") {
        trim::run(std::path::PathBuf::from(p));
        return;
    }
    if has("--settings") {
        settings::run();
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--trigger") {
        let cmd = args[i + 1..].join(" ");
        std::process::exit(if app::send_to_running(&cmd) { 0 } else { 1 });
    }

    let name = win::wide(if config::test_mode() { "Local\\Framegrab-test" } else { "Local\\Framegrab" });
    // After a self-update the old copy is still closing: wait up to 10 s for it instead of seeing it as running.
    let mut waits = if has("--updated") { 100 } else { 0 };
    let _mutex = loop {
        let mutex = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) };
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            break mutex;
        }
        if waits == 0 {
            // Already running: a plain launch opens Settings, background launches do nothing.
            if !has("--background") {
                app::spawn_self(&["--settings"]);
            }
            return;
        }
        waits -= 1;
        // our own handle would keep the name alive after the old copy is gone
        if let Ok(h) = mutex {
            let _ = unsafe { CloseHandle(h) };
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    updater::cleanup();
    app::run(has("--background"));
}
