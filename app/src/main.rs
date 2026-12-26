#![windows_subsystem = "windows"]

mod connect;
mod device;
mod discovery;
mod engine;
mod heif;
mod log;
mod shell;
mod store;
mod sync;
mod trusted;
mod ui;
mod update;

use std::path::Path;
use std::sync::Arc;

use idevice::usbmuxd::UsbmuxdAddr;
use tauri::{Manager, RunEvent};
use tokio::sync::mpsc;
use windows::Win32::System::Com::CoIncrementMTAUsage;

fn main() {
    // Keep the MTA alive so Windows never unloads the WinRT factories the windows crate caches.
    let _ = unsafe { CoIncrementMTAUsage() };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("the async runtime could not start");
    tauri::async_runtime::set(runtime.handle().clone());
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|a| a == "--exit") {
                app.exit(0);
            } else if !args.iter().any(|a| a == "--background") {
                ui::open_window(app);
            }
        }))
        .setup(|app| {
            if std::env::args().any(|a| a == "--exit") {
                std::process::exit(0);
            }
            shell::register_restart();
            let data_dir = app.path().app_local_data_dir()?;
            let install_dir = std::env::current_exe()?
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let log = log::Log::open(&data_dir);
            log.event(&format!("start {}", env!("CARGO_PKG_VERSION")));
            update::check(&log);
            let (commands, receiver) = mpsc::unbounded_channel();
            app.manage(ui::Shared::new(data_dir.clone(), install_dir, commands));
            engine::spawn(
                app.handle().clone(),
                data_dir,
                receiver,
                log,
                UsbmuxdAddr::default(),
                Arc::new(discovery::browse),
                Arc::new(trusted::windows_devices),
            );
            ui::add_tray(app.handle())?;
            let shared = app.state::<ui::Shared>();
            let paired = shared.view.lock().unwrap().iphone.is_some();
            if !paired || !std::env::args().any(|a| a == "--background") {
                ui::open_window(app.handle());
            }
            Ok(())
        });
    ui::register(builder)
        .build(tauri::generate_context!())
        .expect("Tauri could not start")
        .run(|app, event| match event {
            RunEvent::ExitRequested {
                code: None, api, ..
            } => api.prevent_exit(),
            // Tao waits for WM_PAINT to exit, but non-interactive sessions never receive it.
            RunEvent::ExitRequested {
                code: Some(code), ..
            } => {
                engine::quit(app);
                app.cleanup_before_exit();
                std::process::exit(code);
            }
            RunEvent::Exit => engine::quit(app),
            _ => {}
        });
}
