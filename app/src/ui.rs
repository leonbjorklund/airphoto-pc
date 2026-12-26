use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{fs, thread};

use tauri::http::{Response, StatusCode, header::CONTENT_TYPE};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::utils::config::{ScrollBarStyle, WindowConfig};
use tauri::window::Color;
use tauri::{
    AppHandle, Builder, Emitter, Manager, Theme, WebviewWindow, WebviewWindowBuilder, WindowEvent,
    Wry,
};
use tokio::sync::mpsc;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_SCROLLBAR_STYLE_FLUENT_OVERLAY, CreateCoreWebView2EnvironmentWithOptions,
    ICoreWebView2EnvironmentOptions,
};
use webview2_com::{CoreWebView2EnvironmentOptions, CreateCoreWebView2EnvironmentCompletedHandler};
use windows::Win32::Foundation::HWND;
use windows::Win32::Globalization::{
    GetUserDefaultUILanguage, LCIDToLocaleName, LOCALE_ALLOW_NEUTRAL_NAMES, MAX_LOCALE_NAME,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
use windows::core::{HSTRING, PCWSTR};

use crate::device::Via;
use crate::{shell, store};

#[derive(Clone, Default, serde::Serialize)]
pub struct View {
    /// USB pairing step (1–3), including re-pairing after trust loss.
    pub step: Option<u8>,
    pub iphone: Option<String>,
    pub offer: Option<Offer>,
    pub via: Option<Via>,
    pub status: String,
    pub activity: Option<String>,
    /// Progress for older photos only.
    pub syncing: Option<Syncing>,
    /// Only photos taken after the cutoff get a loading thumbnail.
    pub incoming: bool,
    pub remove_existing: Option<String>,
    pub moving: Option<String>,
    pub folder: String,
    pub thumbs: Vec<Thumb>,
    pub clipboard: bool,
    pub notifications: bool,
    pub copy_existing: bool,
}

#[derive(Clone, serde::Serialize)]
pub struct Offer {
    pub name: String,
    pub token: String,
    pub via: Via,
    pub connecting: bool,
}

#[derive(Clone, Default, serde::Serialize)]
pub struct Syncing {
    pub count: Option<String>,
    pub idle: bool,
}

impl View {
    pub fn finish_previous(&mut self, pending: bool) {
        if !pending {
            self.syncing = None;
        } else if let Some(syncing) = &mut self.syncing {
            syncing.idle = true;
        }
    }
}

#[derive(Clone, serde::Serialize)]
pub struct Thumb {
    pub name: String,
    pub v: String,
    /// The page retries the thumbnail when the iPhone's JPEG becomes available.
    pub jpeg: bool,
    #[serde(skip)]
    pub taken: i128,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
    Clipboard,
    Notifications,
    CopyExisting,
}

pub enum Command {
    Rediscover,
    Connect(String),
    Set(Setting, bool),
    ChangeFolder {
        to: PathBuf,
        move_photos: bool,
    },
    /// A true response recycles the PC copies of older photos.
    RemoveExisting(bool),
}

pub struct Shared {
    pub view: Mutex<View>,
    pub has_copied: AtomicBool,
    clipboard_request: AtomicU64,
    clipboard_write: Mutex<()>,
    pub data_dir: PathBuf,
    pub install_dir: PathBuf,
    pub commands: mpsc::UnboundedSender<Command>,
    pub forget: Mutex<Option<std::sync::Arc<tokio::sync::Notify>>>,
    /// Opening the window restarts discovery without interrupting a scan.
    pub poke: Mutex<Option<mpsc::UnboundedSender<()>>>,
    /// Refresh thumbnails between scans in case photos were deleted while the window was hidden.
    pub focused: tokio::sync::Notify,
}

impl Shared {
    pub fn request_discovery(&self) {
        if let Some(sender) = &*self.poke.lock().unwrap() {
            let _ = sender.send(());
        } else {
            let _ = self.commands.send(Command::Rediscover);
        }
    }

    pub fn new(
        data_dir: PathBuf,
        install_dir: PathBuf,
        commands: mpsc::UnboundedSender<Command>,
    ) -> Self {
        Self {
            view: Mutex::default(),
            has_copied: AtomicBool::default(),
            clipboard_request: AtomicU64::default(),
            clipboard_write: Mutex::default(),
            data_dir,
            install_dir,
            commands,
            forget: Mutex::default(),
            poke: Mutex::default(),
            focused: Default::default(),
        }
    }
}

/// Emit under the view lock to preserve update order.
pub fn publish(app: &AppHandle, change: impl FnOnce(&mut View)) {
    let shared = app.state::<Shared>();
    let mut view = shared.view.lock().unwrap();
    change(&mut view);
    let _ = app.emit("view", &*view);
}

pub fn register(builder: Builder<Wry>) -> Builder<Wry> {
    builder
        .invoke_handler(tauri::generate_handler![
            get_view,
            connect_iphone,
            forget_iphone,
            choose_folder,
            open_folder,
            open_photo,
            copy_photo,
            set_setting,
            remove_existing
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            } else if let WindowEvent::Focused(true) = event {
                window.state::<Shared>().focused.notify_one();
            }
        })
        .register_asynchronous_uri_scheme_protocol("thumb", |context, request, responder| {
            let app = context.app_handle().clone();
            let uri = request.uri();
            let slot = uri
                .path()
                .strip_prefix('/')
                .and_then(|slot| slot.parse().ok());
            let v = uri
                .query()
                .and_then(|query| query.split('&').next())
                .and_then(|query| query.strip_prefix("v="))
                .map(str::to_owned);
            thread::spawn(move || {
                let image = slot.zip(v).and_then(|(slot, v)| {
                    let path = photo_path(&app, slot, &v)?;
                    if let Some(bmp) = shell::shell_image_bmp(&path) {
                        return Some(("image/bmp", bmp));
                    }
                    let data_dir = &app.state::<Shared>().data_dir;
                    let stored = store::thumbnail_path(data_dir, path.file_name()?.to_str()?, &v);
                    Some(("image/jpeg", fs::read(stored).ok()?))
                });
                let response = match image {
                    Some((kind, bytes)) => {
                        Response::builder().header(CONTENT_TYPE, kind).body(bytes)
                    }
                    None => Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Vec::new()),
                };
                responder.respond(response.expect("static response parts"));
            });
        })
}

/// These flags replace wry's defaults. Keep its `--disable-features` list.
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
    --disable-background-networking --disable-component-update --disable-domain-reliability \
    --no-pings";

/// Tauri needs a custom WebView2 environment to disable crash uploads.
fn build_window(
    app: &AppHandle,
    config: &WindowConfig,
) -> Result<WebviewWindow, Box<dyn std::error::Error>> {
    let options = CoreWebView2EnvironmentOptions::default();
    let (sender, receiver) = std::sync::mpsc::channel();
    unsafe {
        options.set_is_custom_crash_reporting_enabled(true);
        options.set_additional_browser_arguments(BROWSER_ARGS.to_owned());
        if matches!(config.scroll_bar_style, ScrollBarStyle::FluentOverlay) {
            options.set_scroll_bar_style(COREWEBVIEW2_SCROLLBAR_STYLE_FLUENT_OVERLAY);
        }
        let mut language = [0; MAX_LOCALE_NAME as usize];
        let len = LCIDToLocaleName(
            GetUserDefaultUILanguage().into(),
            Some(&mut language),
            LOCALE_ALLOW_NEUTRAL_NAMES,
        );
        if len > 0 {
            options.set_language(String::from_utf16_lossy(&language[..len as usize - 1]));
        }
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &HSTRING::from(app.state::<Shared>().data_dir.as_path()),
            &ICoreWebView2EnvironmentOptions::from(options),
            &CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |status, env| {
                let _ = sender.send(status.map(|()| env));
                Ok(())
            })),
        )?;
    }
    let environment =
        webview2_com::wait_with_pump(receiver)??.ok_or("missing WebView2 environment")?;
    Ok(WebviewWindowBuilder::from_config(app, config)?
        .with_environment(environment)
        .build()?)
}

/// Queue construction outside tray and single-instance callbacks.
pub fn open_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if matches!(window.is_visible(), Ok(false)) {
            let _ = window.show();
            app.state::<Shared>().request_discovery();
        }
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let window_app = app.clone();
        let _ = app.run_on_main_thread(move || show_window(&window_app));
    });
}

fn show_window(app: &AppHandle) {
    static BUILDING: Mutex<()> = Mutex::new(());
    let Ok(_building) = BUILDING.try_lock() else {
        return;
    };
    if app.get_webview_window("main").is_some() {
        return;
    }
    if let Some(config) = app.config().app.windows.first() {
        if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
            return;
        }
        let window = build_window(app, config);
        unsafe { CoUninitialize() };
        // Set the dark background before showing the window to avoid a white flash.
        if let Ok(window) = window {
            if matches!(window.theme(), Ok(Theme::Dark)) {
                let _ = window.set_background_color(Some(Color(10, 10, 10, 255)));
            }
            let _ = window.show();
            let _ = window.set_focus();
        }
    }
}

pub fn add_tray(app: &AppHandle) -> tauri::Result<()> {
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let mut tray = TrayIconBuilder::new()
        .tooltip("AirPhoto PC")
        .menu(&Menu::with_items(app, &[&quit])?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            if event.id().as_ref() == "quit" {
                app.exit(0);
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                open_window(tray.app_handle());
            }
        });
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) } as u32;
    let icon = tauri::image::Image::from_app_icon_resource(size)
        .ok()
        .or_else(|| app.default_window_icon().cloned());
    if let Some(icon) = icon {
        tray = tray.icon(icon);
    }
    tray.build(app)?;
    Ok(())
}

#[tauri::command]
async fn get_view(app: AppHandle) -> View {
    let shared = app.state::<Shared>();
    shared.request_discovery();
    shared.view.lock().unwrap().clone()
}

#[tauri::command]
fn connect_iphone(app: AppHandle, token: String) {
    let _ = app.state::<Shared>().commands.send(Command::Connect(token));
}

#[tauri::command]
async fn forget_iphone(window: WebviewWindow) {
    let Some(forget) = window.state::<Shared>().forget.lock().unwrap().clone() else {
        return;
    };
    if tauri::async_runtime::spawn_blocking(move || {
        window.hwnd().is_ok_and(|owner| {
            shell::ask_yes_no(
                owner,
                "Forget this iPhone?\nYour synced photos will stay in their folder.",
            )
        })
    })
    .await
    .unwrap_or(false)
    {
        forget.notify_one();
    }
}

#[tauri::command]
async fn choose_folder(window: WebviewWindow) {
    static CHOOSING: AtomicBool = AtomicBool::new(false);
    if CHOOSING.swap(true, Ordering::AcqRel) {
        return;
    }
    thread::spawn(move || {
        if let Ok(owner) = window.hwnd() {
            change_folder(window.app_handle(), owner);
        }
        CHOOSING.store(false, Ordering::Release);
    });
}

fn change_folder(app: &AppHandle, owner: HWND) {
    let shared = app.state::<Shared>();
    let current = PathBuf::from(&shared.view.lock().unwrap().folder);
    let Some(to) = shell::pick_folder(owner, &current) else {
        return;
    };
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    let target = lower(&to);
    if target == lower(&current) {
        return;
    }
    if target.starts_with(lower(&shared.data_dir)) || target.starts_with(lower(&shared.install_dir))
    {
        shell::tell(owner, "Choose a folder outside AirPhoto PC's own folders.");
        return;
    }
    let move_photos = shared.has_copied.load(Ordering::Relaxed)
        && shell::ask_yes_no(
            owner,
            &format!("Move the photos already copied to {}?", to.display()),
        );
    let _ = shared
        .commands
        .send(Command::ChangeFolder { to, move_photos });
}

#[tauri::command]
async fn open_folder(app: AppHandle) {
    let folder = PathBuf::from(&app.state::<Shared>().view.lock().unwrap().folder);
    thread::spawn(move || {
        if fs::create_dir_all(&folder).is_ok() {
            shell::open(&folder);
        }
    });
}

#[tauri::command]
async fn open_photo(app: AppHandle, slot: u8, v: String) {
    if let Some(path) = photo_path(&app, slot, &v) {
        open_saved(&app, path);
    }
}

#[tauri::command]
async fn copy_photo(app: AppHandle, slot: u8, v: String) -> bool {
    let Some(path) = photo_path(&app, slot, &v) else {
        return false;
    };
    copy_saved(&app, path).await.unwrap_or(false)
}

pub fn open_saved(app: &AppHandle, path: PathBuf) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if in_photo_folder(&app, &path) {
            shell::open(&path);
        }
    });
}

pub fn copy_saved(app: &AppHandle, path: PathBuf) -> tauri::async_runtime::JoinHandle<bool> {
    let app = app.clone();
    let request = app
        .state::<Shared>()
        .clipboard_request
        .fetch_add(1, Ordering::Relaxed)
        + 1;
    tauri::async_runtime::spawn_blocking(move || {
        let shared = app.state::<Shared>();
        // A newer click or sync takes precedence over a queued clipboard write.
        let _writing = shared.clipboard_write.lock().unwrap();
        if request != shared.clipboard_request.load(Ordering::Relaxed)
            || !in_photo_folder(&app, &path)
        {
            return false;
        }
        shell::set_clipboard(&path)
            .inspect_err(|error| {
                app.state::<crate::log::Log>()
                    .event(&format!("error clipboard {error}"))
            })
            .is_ok()
    })
}

fn in_photo_folder(app: &AppHandle, path: &Path) -> bool {
    let shared = app.state::<Shared>();
    let current = path.parent() == Some(Path::new(&shared.view.lock().unwrap().folder));
    current && path.is_file()
}

#[tauri::command]
async fn set_setting(app: AppHandle, name: Setting, on: bool) -> Result<(), &'static str> {
    app.state::<Shared>()
        .commands
        .send(Command::Set(name, on))
        .map_err(|_| "Sync engine stopped")
}

#[tauri::command]
async fn remove_existing(app: AppHandle, remove: bool) {
    let shared = app.state::<Shared>();
    let _ = shared.commands.send(Command::RemoveExisting(remove));
}

fn photo_path(app: &AppHandle, slot: u8, v: &str) -> Option<PathBuf> {
    let shared = app.state::<Shared>();
    let view = shared.view.lock().unwrap();
    let thumb = view
        .thumbs
        .get(usize::from(slot))
        .filter(|thumb| thumb.v == v)?;
    Some(Path::new(&view.folder).join(&thumb.name))
}
