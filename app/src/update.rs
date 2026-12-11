use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::log::Log;

/// Startup and reconnects drive update checks so the idle app needs no timer.
pub fn check(log: &Log) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(24 * 60 * 60)) {
        return;
    }
    let first = last.replace(Instant::now()).is_none();
    if first && std::env::args_os().any(|arg| arg == "--after-update") {
        return;
    }
    let Ok(app) = std::env::current_exe() else {
        return;
    };
    if !app.with_file_name("Uninstall.exe").is_file() {
        return;
    }
    let Some(windows) = std::env::var_os("SystemRoot") else {
        return;
    };
    let shell = Path::new(&windows).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let log = log.clone();
    std::thread::spawn(move || {
        let result = Command::new(shell)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg(include_str!("update.ps1"))
            .env("AIRPHOTO_APP", app)
            // A PowerShell 7 module path makes Windows PowerShell load modules it cannot run.
            .env_remove("PSModulePath")
            .creation_flags(CREATE_NO_WINDOW.0)
            .output();
        match result {
            Ok(out) if !out.status.success() => {
                log.event(&format!(
                    "update: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Err(error) => log.event(&format!("update: {error}")),
            _ => {}
        }
    });
}
