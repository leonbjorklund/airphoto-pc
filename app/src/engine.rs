use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use idevice::afc::AfcClient;
use idevice::pairing_file::PairingFile;
use idevice::usbmuxd::{UsbmuxdAddr, UsbmuxdDevice};
use tauri::{AppHandle, Manager};
use tokio::sync::{mpsc, watch};

use crate::connect::{self, Ended, Found, Pairing};
use crate::device::{self, DeviceError, LABEL, PairStep, Paired, Session, Usb, Via};
use crate::discovery::{self, Browser};
use crate::log::Log;
use crate::shell;
use crate::store::{self, Device, Settings};
use crate::sync::{self, Library, Progress, ScanOptions, SyncError};
use crate::trusted::{self, WindowsDevices};
use crate::ui::{self, Command, Setting, Shared, Syncing, Thumb};

static NATIVE_HEIC: LazyLock<bool> =
    LazyLock::new(|| tokio::task::block_in_place(crate::heif::windows_can_decode));

/// iOS sends no unlock event before a session opens.
const LOCKED_RETRY: Duration = Duration::from_secs(2);
/// Most checks ask only about DCIM and the two folders that changed last.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// Retry pending photos less often because each retry checks every camera folder.
const RETRY_EVERY: Duration = Duration::from_secs(2);
/// Setup retries replacing the executable for three seconds after `--exit` returns.
const QUIT_WAIT: Duration = Duration::from_secs(2);
/// Photos taken longer ago sync without a notification.
const NOTIFY_WITHIN: Duration = Duration::from_secs(60 * 60);

const APPLE_MISSING: &str = "Reinstall the app";
const PLUG_IN: &str = "Plug in iPhone";
const TRUST: &str = "Tap Trust";
const UNLOCK: &str = "Unlock iPhone";
const PAIRING: &str = "Pairing";
const PAIRING_FAILED: &str = "Unplug and try again";

enum UsbSetup {
    Paired(Paired),
    Offer(trusted::Candidate),
}

type Attempt = Pin<Box<dyn Future<Output = Result<UsbSetup, DeviceError>> + Send>>;
type Selection = (Device, Option<Pairing>);

struct Engine {
    app: AppHandle,
    data_dir: PathBuf,
    commands: mpsc::UnboundedReceiver<Command>,
    log: Log,
    settings: Settings,
    library: Library,
    usbmuxd: UsbmuxdAddr,
    browse: Browser,
    windows_devices: WindowsDevices,
    usb: watch::Receiver<Usb>,
    /// Set by a new pairing until its first Wi-Fi session opens.
    awaiting_first_wifi: bool,
    /// Pending announcements survive an interrupted scan.
    copied: Vec<(PathBuf, i64)>,
    /// A failed folder move stays on screen until it succeeds.
    move_error: Option<String>,
    /// "Sync previous photos" includes photos taken at or before this iPhone's cutoff.
    cutoff: i64,
    /// Waiting for the user to keep or delete older photos.
    asking: bool,
    quit: Arc<Quit>,
}

/// The first view is ready before this returns.
pub fn spawn(
    app: AppHandle,
    data_dir: PathBuf,
    commands: mpsc::UnboundedReceiver<Command>,
    log: Log,
    usbmuxd: UsbmuxdAddr,
    browse: Browser,
    windows_devices: WindowsDevices,
) {
    app.manage(log.clone());
    let load = || -> Result<_, (&str, io::Error)> {
        let settings = store::load_settings(&data_dir).map_err(|e| ("settings.json", e))?;
        let mut library = Library::load(&data_dir).map_err(|e| ("library.json", e))?;
        if settings.moving_from.is_none() {
            library.select_folder(None, &settings.folder);
        }
        let paired = match store::load_device(&data_dir).map_err(|e| ("device.json", e))? {
            Some(device) if device.windows_pairing.is_some() => Some((device, None)),
            Some(device) => {
                let pairing = store::load_pairing(&data_dir)
                    .and_then(|pairing| pairing.ok_or(io::ErrorKind::NotFound.into()))
                    .map_err(|e| ("pairing.plist", e))?;
                Some((device, Some(pairing.into())))
            }
            None => None,
        };
        Ok((settings, library, paired))
    };
    let (settings, library, paired) = match load() {
        Ok(loaded) => loaded,
        Err((name, error)) => {
            log.event(&format!("error {error}"));
            let activity = format!("Can't read settings: {}", data_dir.join(name).display());
            return ui::publish(&app, |v| v.activity = Some(activity));
        }
    };
    match &paired {
        Some((device, _)) => show_status(&app, Some(&device.name), None, "", None),
        None => show_status(&app, None, Some(1), PLUG_IN, None),
    }
    show_settings(&app, &settings, Vec::new(), None, true);
    let quit = Arc::<Quit>::default();
    let handle = app.clone();
    let quitting = quit.clone();
    let task = tauri::async_runtime::spawn(async move {
        let usb = device::watch_usb(usbmuxd.clone(), log.clone());
        let engine = Engine {
            app,
            data_dir,
            commands,
            log,
            settings,
            library,
            usbmuxd,
            browse,
            windows_devices,
            usb,
            awaiting_first_wifi: false,
            copied: Vec::new(),
            move_error: None,
            cutoff: 0,
            asking: false,
            quit: quitting.clone(),
        };
        let between_scans = async {
            quitting.wake.notified().await;
            quitting.scan.lock().await
        };
        tokio::select! {
            () = engine.run(paired) => {}
            _ = between_scans => {}
        }
    });
    handle.manage(Running {
        quit,
        task: Mutex::new(Some(task)),
    });
}

/// Waiting for the scan lock lets the transfer close its iPhone file before shutdown.
#[derive(Default)]
struct Quit {
    asked: AtomicBool,
    wake: tokio::sync::Notify,
    scan: tokio::sync::Mutex<()>,
}

struct Running {
    quit: Arc<Quit>,
    task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
}

/// Transfers check for shutdown between chunks and save the copy history on exit.
pub fn quit(app: &AppHandle) {
    let Some(running) = app.try_state::<Running>() else {
        return;
    };
    let Some(task) = running.task.lock().unwrap().take() else {
        return;
    };
    app.state::<Log>().event("quit");
    running.quit.asked.store(true, Ordering::Relaxed);
    running.quit.wake.notify_one();
    // Tokio timers require an active runtime.
    tauri::async_runtime::block_on(async {
        let _ = tokio::time::timeout(QUIT_WAIT, task).await;
    });
}

fn show_status(
    app: &AppHandle,
    iphone: Option<&str>,
    step: Option<u8>,
    status: &str,
    via: Option<Via>,
) {
    ui::publish(app, |v| {
        v.step = step;
        v.via = via;
        v.iphone = iphone.map(str::to_owned);
        v.offer = None;
        v.status = status.into();
    });
}

fn show_settings(
    app: &AppHandle,
    settings: &Settings,
    thumbs: Vec<Thumb>,
    remove_existing: Option<String>,
    clear_progress: bool,
) {
    ui::publish(app, |v| {
        v.folder = settings.folder.display().to_string();
        v.thumbs = thumbs;
        v.remove_existing = remove_existing;
        let previous_pending = settings.copy_existing && !clear_progress;
        // A newly enabled transfer can be waiting before it has a count.
        if previous_pending && !v.copy_existing {
            v.syncing = Some(Syncing::default());
        }
        v.finish_previous(previous_pending);
        v.incoming = false;
        v.moving = None;
        v.clipboard = settings.clipboard;
        v.notifications = settings.notifications;
        v.copy_existing = settings.copy_existing;
    });
}

/// The newest photo taken after `after`, and how many were. A Live Photo counts as its still image.
fn newest_picture(photos: &[(PathBuf, i64)], after: Option<i64>) -> Option<(PathBuf, usize)> {
    let pictured: HashSet<_> = photos
        .iter()
        .filter(|(path, _)| sync::is_picture_path(path))
        .map(|(path, _)| path.file_stem())
        .collect();
    let recent = photos.iter().filter(|(path, taken)| {
        after.is_none_or(|cutoff| *taken > cutoff)
            && (sync::is_picture_path(path) || !pictured.contains(&path.file_stem()))
    });
    let mut count = 0;
    // Photos taken in the same second rank by name, as the thumbnails do.
    let (newest, _) = recent
        .inspect(|_| count += 1)
        .max_by_key(|(path, taken)| (*taken, path.file_name()))?;
    Some((newest.clone(), count))
}

fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut text = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn show_progress(app: &AppHandle, progress: Progress) {
    ui::publish(app, |view| match progress {
        Progress::Checking => {
            view.syncing.get_or_insert_with(Syncing::default).idle = false;
        }
        Progress::Existing(n, total) => {
            view.syncing = Some(Syncing {
                count: Some(format!("{} of {}", grouped(n), grouped(total))),
                idle: false,
            });
        }
        Progress::PreviousScanEnded { pending } => view.finish_previous(pending),
        Progress::New { previous_pending } => {
            view.finish_previous(previous_pending);
            view.incoming = true;
        }
        Progress::Jpeg { path, v, taken } => {
            if path.parent() != Some(Path::new(&view.folder)) {
                return;
            }
            let name = path.file_name().unwrap().to_string_lossy();
            view.thumbs.retain(|thumb| {
                let other = Path::new(&thumb.name);
                thumb.name != name
                    && (sync::is_picture_path(other) || other.file_stem() != path.file_stem())
            });
            view.thumbs.push(Thumb {
                name: name.into_owned(),
                v,
                taken: taken.into(),
                jpeg: false,
            });
            view.thumbs
                .sort_unstable_by(|a, b| (b.taken, &b.name).cmp(&(a.taken, &a.name)));
            view.thumbs.truncate(sync::NEWEST);
            view.incoming = false;
        }
    });
}

fn plain(e: &io::Error) -> String {
    let mut text = e.to_string();
    if let Some(end) = text.rfind(" (os error ") {
        text.truncate(end);
    }
    text
}

impl Engine {
    async fn run(mut self, paired: Option<Selection>) {
        if self.settings.moving_from.is_some() {
            self.finish_move();
        } else {
            self.refresh();
        }
        let app = self.app.clone();
        let shared = app.state::<Shared>();
        let mut refused = Vec::new();
        let (mut device, mut pairing) = match paired {
            Some(paired) => paired,
            None => self.pair(None, &mut refused).await,
        };
        loop {
            let udid = device.udid.clone();
            self.cutoff = device.cutoff;
            let forget = Arc::new(tokio::sync::Notify::new());
            *shared.forget.lock().unwrap() = Some(forget.clone());
            loop {
                (device, pairing) = tokio::select! {
                    () = forget.notified() => break,
                    next = async {
                        let lost = match pairing {
                            Some(record) if !device.trust_lost => self.connect(device, record).await,
                            _ => device,
                        };
                        self.pair(Some(lost), &mut Vec::new()).await
                    } => next,
                };
            }
            *shared.poke.lock().unwrap() = None;
            // Unpair on the iPhone can also revoke Apple's Windows pairing.
            self.library = loop {
                match store::forget(&self.data_dir).and_then(|()| Library::load(&self.data_dir)) {
                    Ok(library) => break library,
                    Err(e) => {
                        self.log.event(&format!("error forgetting iPhone {e}"));
                        self.activity(Some(format!("Can't forget this iPhone: {}", plain(&e))));
                        forget.notified().await;
                    }
                }
            };
            // A forgotten iPhone still on USB must be unplugged before it can pair again.
            if let Some(phone) = self.usb.borrow().attached(&udid) {
                refused.push(phone.device_id);
            }
            self.log.event(&format!("forgot {udid}"));
            *shared.forget.lock().unwrap() = None;
            self.settings.moving_from = None;
            self.move_error = None;
            self.copied.clear();
            self.refresh_photos(true);
            (device, pairing) = self.pair(None, &mut refused).await;
        }
    }

    /// After trust loss, pair only the same iPhone and preserve its cutoff.
    async fn pair(&mut self, lost: Option<Device>, refused: &mut Vec<u32>) -> Selection {
        let name = lost.as_ref().map(|device| device.name.clone());
        let only = lost.as_ref().map(|device| device.udid.as_str());
        let windows = lost
            .as_ref()
            .filter(|d| !d.trust_lost)
            .and_then(|d| d.windows_pairing.as_deref());
        let none = || -> Attempt { Box::pin(std::future::pending()) };
        let mut current: Option<UsbmuxdDevice> = None;
        let mut attempt = none();
        if lost.is_none() {
            self.wait_for_iphone(None);
        }
        self.usb.mark_changed();
        loop {
            tokio::select! {
                Ok(()) = self.usb.changed() => {
                    let (available, devices): (_, Vec<UsbmuxdDevice>) = match &*self.usb.borrow_and_update() {
                        Usb::Devices(devices) => (true, devices
                            .iter()
                            .filter(|d| only.is_none_or(|udid| d.udid.eq_ignore_ascii_case(udid)))
                            .cloned()
                            .collect()),
                        Usb::Unavailable => (false, Vec::new()),
                    };
                    if available && current.is_none()
                        && let (Some(udid), Some(expected)) = (only, windows)
                        && let Some(record) = trusted::restore(&self.usbmuxd, udid, expected).await
                    {
                        return (lost.unwrap(), Some(record.into()));
                    }
                    refused.retain(|id| devices.iter().any(|d| d.device_id == *id));
                    if let Some(active) = &current {
                        if devices.iter().any(|d| d.device_id == active.device_id) {
                            continue;
                        }
                        attempt = none();
                    }
                    let unplugged = current.is_some();
                    current = devices.into_iter().find(|d| !refused.contains(&d.device_id));
                    if current.is_some() || refused.is_empty() || unplugged {
                        self.wait_for_iphone(name.as_deref());
                    }
                    if let Some(iphone) = &current {
                        attempt = self.attempt(iphone, name.clone());
                    } else if available && lost.is_none() {
                        if let Ok(Some(paired)) = self.windows_setup(None, None, refused).await {
                            return paired;
                        }
                        self.usb.mark_changed();
                    }
                }
                result = &mut attempt => {
                    attempt = none();
                    let Some(iphone) = current.take() else { continue };
                    let result = match result {
                        Ok(UsbSetup::Offer(phone)) => {
                            self.windows_setup(Some(phone), lost.as_ref(), refused).await
                        }
                        Ok(UsbSetup::Paired(paired)) => {
                            self.save_device(iphone.udid, paired, lost.as_ref(), None).map(Some)
                        }
                        Err(error) => Err(error),
                    };
                    match result {
                        Ok(Some(paired)) => return paired,
                        Ok(None) => self.wait_for_iphone(name.as_deref()),
                        Err(error) => {
                            refused.push(iphone.device_id);
                            self.show_refusal(error, name.as_deref());
                        }
                    }
                    self.usb.mark_changed();
                }
                Some(command) = self.commands.recv() => {
                    self.command(command);
                }
                () = self.app.state::<Shared>().inner().focused.notified() => {
                    self.refresh();
                    if current.is_none() && windows.is_some() {
                        self.usb.mark_changed();
                    }
                }
            }
        }
    }

    /// An already-trusted phone can be plugged in before AirPhoto starts. Wait
    /// for the same explicit selection as for a phone discovered on Wi-Fi.
    async fn windows_setup(
        &mut self,
        usb: Option<trusted::Candidate>,
        lost: Option<&Device>,
        refused: &[u32],
    ) -> Result<Option<Selection>, DeviceError> {
        let wired = usb.is_some();
        let (_network, net) = if wired {
            None
        } else {
            discovery::network_changes().ok()
        }
        .unzip();
        let mut net = net.unwrap_or_else(|| mpsc::unbounded_channel().1);
        let addr = self.usbmuxd.clone();
        let browse = self.browse.clone();
        let devices = self.windows_devices.clone();
        let attached = self.usb.clone();
        let search = |usb| async {
            if let Some(phone) = usb {
                return phone;
            }
            // A refused or forgotten USB device must not block other iPhones.
            let mut ids = devices();
            ids.retain(|id| attached.borrow().attached(id).is_none());
            trusted::find(addr.clone(), browse.clone(), ids).await
        };
        let mut finding = Box::pin(search(usb));
        let mut candidate: Option<trusted::Candidate> = None;
        let mut save_error = None;
        loop {
            let command = tokio::select! {
                biased;
                Ok(()) = self.usb.changed() => {
                    if candidate.as_ref().is_some_and(|phone| phone.current(&self.usb.borrow(), refused)) {
                        continue;
                    }
                    return Ok(None);
                }
                Some(()) = net.recv() => {
                    while net.try_recv().is_ok() {}
                    Command::Rediscover
                }
                () = async { candidate.as_mut().unwrap().left().await }, if candidate.is_some() => {
                    Command::Rediscover
                }
                phone = &mut finding, if candidate.is_none() => {
                    ui::publish(&self.app, |v| {
                        v.offer = Some(phone.offer.clone());
                        v.activity = save_error.clone().or_else(|| self.move_error.clone());
                    });
                    candidate = Some(phone);
                    continue;
                }
                Some(command) = self.commands.recv() => command,
                () = self.app.state::<Shared>().inner().focused.notified() => {
                    self.refresh();
                    if candidate.is_some() { continue; }
                    Command::Rediscover
                }
            };
            let failure = match command {
                Command::Rediscover if !wired => None,
                Command::Connect(token) => {
                    let Some(mut phone) = candidate.take_if(|phone| phone.offer.token == token)
                    else {
                        continue;
                    };
                    phone.offer.connecting = true;
                    let Some(accepted) = self.accept_offer(&phone, refused).await else {
                        return Ok(None);
                    };
                    let saving = accepted.is_ok();
                    let result = accepted.and_then(|paired| {
                        self.save_device(phone.udid.clone(), paired, lost, Some(&phone))
                    });
                    match result {
                        Ok(pair) => {
                            self.activity(None);
                            return Ok(Some(pair));
                        }
                        Err(error) if wired => return Err(error),
                        Err(error) if saving => {
                            self.log.event(&format!("error pairing {error:?}"));
                            save_error = Some("Can't save the pairing".into());
                            save_error.clone()
                        }
                        Err(_) => {
                            save_error = None;
                            Some("Couldn't connect via Wi-Fi".into())
                        }
                    }
                }
                other => {
                    self.command(other);
                    continue;
                }
            };
            candidate = None;
            ui::publish(&self.app, |v| {
                v.offer = None;
                if failure.is_some() {
                    v.activity = failure;
                }
            });
            finding.set(search(None));
        }
    }

    async fn accept_offer(
        &mut self,
        phone: &trusted::Candidate,
        refused: &[u32],
    ) -> Option<Result<Paired, DeviceError>> {
        ui::publish(&self.app, |v| {
            v.offer = Some(phone.offer.clone());
            v.activity = None;
        });
        let addr = self.usbmuxd.clone();
        let app = self.app.clone();
        let accept = async {
            let mut locked = false;
            loop {
                match phone.accept(&addr).await {
                    Err(DeviceError::Locked) => {
                        if !locked {
                            ui::publish(&app, |v| v.activity = Some(UNLOCK.into()));
                            locked = true;
                        }
                        tokio::time::sleep(LOCKED_RETRY).await;
                    }
                    result => return result,
                }
            }
        };
        tokio::pin!(accept);
        loop {
            tokio::select! {
                biased;
                Ok(()) = self.usb.changed() => {
                    if !phone.current(&self.usb.borrow(), refused) {
                        return None;
                    }
                }
                result = &mut accept => return Some(result),
                Some(command) = self.commands.recv() => { self.command(command); }
            }
        }
    }

    fn wait_for_iphone(&self, lost: Option<&str>) {
        let status = if matches!(*self.usb.borrow(), Usb::Unavailable) {
            APPLE_MISSING
        } else {
            PLUG_IN
        };
        show_status(&self.app, lost, Some(1), status, None);
        self.activity(None);
    }

    /// Report each pairing step once per attachment, even if the phone stays locked.
    fn attempt(&self, iphone: &UsbmuxdDevice, lost: Option<String>) -> Attempt {
        let (app, log, data_dir) = (self.app.clone(), self.log.clone(), self.data_dir.clone());
        let (iphone, addr) = (iphone.clone(), self.usbmuxd.clone());
        Box::pin(async move {
            let mut shown = 0u8;
            let mut step = |step: PairStep| {
                let (bit, name, view) = match step {
                    PairStep::Trust => (1, "trust", Some((2, TRUST))),
                    PairStep::Locked => (2, "locked", (shown & 1 == 0).then_some((2, UNLOCK))),
                    PairStep::Pairing => (4, "pairing", Some((3, PAIRING))),
                };
                if shown & bit == 0 {
                    shown |= bit;
                    log.event(&format!("pair step {name}"));
                    if let Some((number, status)) = view {
                        show_status(&app, lost.as_deref(), Some(number), status, None);
                    }
                }
            };
            let save = |pairing: &PairingFile| store::save_pairing(&data_dir, pairing);
            let provider = iphone.to_provider(addr, LABEL);
            loop {
                // Creating another host for this PC can invalidate the working Windows pairing.
                let result = match trusted::Candidate::usb(&provider).await {
                    Ok(Some(phone)) => return Ok(UsbSetup::Offer(phone)),
                    Ok(None) => {
                        let buid = device::system_buid(&provider.addr).await?;
                        device::pair(&provider, &iphone.udid, buid, &mut step, &save).await
                    }
                    Err(DeviceError::Locked) => {
                        step(PairStep::Locked);
                        Err(DeviceError::Locked)
                    }
                    Err(error) => Err(error),
                };
                match result {
                    Err(DeviceError::Locked) => tokio::time::sleep(LOCKED_RETRY).await,
                    result => break result.map(UsbSetup::Paired),
                }
            }
        })
    }

    fn save_device(
        &mut self,
        udid: String,
        paired: Paired,
        lost: Option<&Device>,
        windows: Option<&trusted::Candidate>,
    ) -> Result<Selection, DeviceError> {
        let device = Device {
            udid,
            name: paired.name,
            cutoff: lost.map_or(paired.cutoff, |lost| lost.cutoff),
            trust_lost: false,
            windows_pairing: windows.map(|phone| phone.fingerprint.clone()),
        };
        store::save_device(&self.data_dir, &device)
            .map_err(|e| DeviceError::Failed(format!("Can't save the pairing: {e}")))?;
        if windows.is_some() {
            self.logged(store::remove_pairing(&self.data_dir));
        }
        self.awaiting_first_wifi = lost.is_none();
        let source = match (lost, paired.cutoff_from_iphone) {
            (Some(_), _) => "kept",
            (None, true) => "iphone",
            (None, false) => "pc",
        };
        self.log.event(&format!(
            "paired {} cutoff={} cutoff_source={source}",
            device.udid, device.cutoff
        ));
        Ok((
            device,
            Some(Pairing {
                record: paired.pairing,
                verified_wifi: windows.and_then(trusted::Candidate::verified_wifi),
            }),
        ))
    }

    fn show_refusal(&self, error: DeviceError, lost: Option<&str>) {
        match error {
            DeviceError::Denied => self.log.event("pair step denied"),
            DeviceError::Failed(text) => self.log.event(&format!("error pairing {text}")),
            error => self.log.event(&format!("error pairing {error:?}")),
        }
        self.wait_for_iphone(lost);
        self.activity(Some(PAIRING_FAILED.into()));
    }

    /// Returns when the iPhone loses trust.
    async fn connect(&mut self, mut device: Device, pairing: Pairing) -> Device {
        let (_network, net) = discovery::network_changes().ok().unzip();
        let mut connector = connect::spawn(
            self.usbmuxd.clone(),
            self.usb.clone(),
            device.udid.clone(),
            pairing,
            self.browse.clone(),
            net.unwrap_or_else(|| mpsc::unbounded_channel().1),
            self.log.clone(),
        );
        *self.app.state::<Shared>().poke.lock().unwrap() = Some(connector.poke.clone());
        self.show_paired(&device);
        loop {
            tokio::select! {
                found = connector.found.recv() => {
                    let Some(Found::Session(session)) = found else { break };
                    if session.via == Via::WiFi {
                        self.awaiting_first_wifi = false;
                    }
                    let ended = self.session(session, &mut device).await;
                    let _ = connector.ended.send(ended).await;
                    self.show_paired(&device);
                }
                Ok(()) = self.usb.changed() => self.show_paired(&device),
                Some(command) = self.commands.recv() => {
                    self.command(command);
                }
                () = self.app.state::<Shared>().inner().focused.notified() => self.refresh(),
            }
        }
        *self.app.state::<Shared>().poke.lock().unwrap() = None;
        self.log.event("trust lost");
        device.trust_lost = true;
        self.logged(store::save_device(&self.data_dir, &device));
        device
    }

    fn show_paired(&self, device: &Device) {
        let via = self.usb.borrow().attached(&device.udid).map(|_| Via::Usb);
        let status = if self.awaiting_first_wifi && via.is_none() {
            "Connecting"
        } else {
            ""
        };
        show_status(&self.app, Some(&device.name), None, status, via);
    }

    async fn session(&mut self, mut session: Session, device: &mut Device) -> Ended {
        let via = session.via;
        let name = match via {
            Via::Usb => "usb",
            Via::WiFi => "wifi",
        };
        self.log.event(&format!("session open via={name}"));
        crate::update::check(&self.log);
        if !session.name.is_empty() && session.name != device.name {
            device.name = session.name;
            self.logged(store::save_device(&self.data_dir, device));
        }
        show_status(&self.app, Some(&device.name), None, "", Some(via));
        let attach = self
            .usb
            .borrow()
            .attached(&device.udid)
            .map(|d| d.device_id);
        self.usb.mark_changed();
        let mut scan = Some("connect");
        let mut next_check = tokio::time::Instant::now();
        let reason = 'session: loop {
            while let Some(why) = scan.take() {
                match self.scan(&mut session.afc, why).await {
                    Ok(again) => scan = again.then_some("command"),
                    Err(()) => break 'session "afc error",
                }
                next_check = self.next_check();
                if let Some(Ok(reason)) = session.heartbeat.try_join_next() {
                    break 'session reason;
                }
            }
            tokio::select! {
                Some(Ok(reason)) = session.heartbeat.join_next() => break reason,
                // Scanning is suspended until the folder move completes.
                () = tokio::time::sleep_until(next_check), if self.settings.moving_from.is_none() => {
                    match self.library.quick_check(&mut session.afc, &self.log).await {
                        Ok(changed) => scan = changed.then_some("tick"),
                        Err(e) => {
                            self.log.event(&format!("error {e}"));
                            break "afc error";
                        }
                    }
                    next_check = self.next_check();
                }
                Ok(()) = self.usb.changed(), if via == Via::Usb => {
                    let now = self.usb.borrow_and_update().attached(&device.udid).map(|d| d.device_id);
                    if now.is_none() || now != attach {
                        break "unplugged";
                    }
                }
                Some(command) = self.commands.recv() => {
                    if self.command(command) {
                        scan = Some("command");
                    }
                }
                () = self.app.state::<Shared>().inner().focused.notified() => self.refresh(),
            }
        };
        self.announce();
        let lasted = session.opened.elapsed();
        self.log.event(&format!(
            "session end lasted={} reason={reason}",
            lasted.as_secs()
        ));
        Ended {
            lasted,
            sleepy: reason == "SleepyTime",
        }
    }

    fn next_check(&self) -> tokio::time::Instant {
        let wait = if self.library.pending() {
            RETRY_EVERY
        } else {
            CHECK_EVERY
        };
        tokio::time::Instant::now() + wait
    }

    /// `Ok(true)` requests a rescan after an interruption. A phone error ends the session.
    async fn scan(&mut self, afc: &mut AfcClient, reason: &str) -> Result<bool, ()> {
        self.finish_move();
        if self.settings.moving_from.is_some() {
            return Ok(false);
        }
        let quit = self.quit.clone();
        let _scanning = quit.scan.lock().await;
        self.log.event(&format!("scan start reason={reason}"));
        let shared = self.app.state::<Shared>();
        if self.settings.copy_existing && shared.view.lock().unwrap().syncing.is_some() {
            show_progress(&self.app, Progress::Checking);
        }
        let quitting = || quit.asked.load(Ordering::Relaxed);
        let options = ScanOptions {
            folder: &self.settings.folder,
            cutoff: self.cutoff,
            copy_existing: self.settings.copy_existing,
            native_heic: *NATIVE_HEIC,
            quit: &quitting,
        };
        let (app, commands) = (&self.app, &self.commands);
        let mut progress = |progress| show_progress(app, progress);
        let stop = || !commands.is_empty() || quitting();
        let scanned = self
            .library
            .scan(
                afc,
                &options,
                &mut progress,
                &stop,
                &self.log,
                &mut self.copied,
            )
            .await;
        let (activity, lost) = match scanned {
            Ok(()) => (None, false),
            Err(SyncError::Stopped) => {
                while let Ok(command) = self.commands.try_recv() {
                    self.command(command);
                }
                self.activity(None);
                return Ok(true);
            }
            Err(SyncError::Folder(e)) => (Some(self.cant_save(&e)), false),
            Err(SyncError::Phone(e)) => {
                self.log.event(&format!("error {e}"));
                (None, true)
            }
        };
        let clear_progress = activity.is_some();
        self.announce();
        self.activity(activity);
        self.refresh_photos(clear_progress);
        if lost { Err(()) } else { Ok(false) }
    }

    /// The clipboard includes older copies. Only photos taken after pairing and within
    /// `NOTIFY_WITHIN` get a notification.
    fn announce(&mut self) {
        let photos = std::mem::take(&mut self.copied);
        if self.settings.clipboard
            && let Some((picture, _)) = newest_picture(&photos, None)
        {
            drop(ui::copy_saved(&self.app, picture));
        }
        if !self.settings.notifications {
            return;
        }
        let notify_after = (SystemTime::now() - NOTIFY_WITHIN)
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as i64);
        let Some((picture, count)) = newest_picture(&photos, Some(self.cutoff.max(notify_after)))
        else {
            return;
        };
        let preview = self
            .library
            .thumbnailed()
            .iter()
            .find(|n| n.path == picture)
            .map(|n| store::thumbnail_path(&self.data_dir, &n.name, &n.v));
        let folder = self.settings.folder.display().to_string();
        let app = self.app.clone();
        let aumid = app.config().identifier.clone();
        let log = self.log.clone();
        tokio::task::spawn_blocking(move || {
            if app
                .get_webview_window("main")
                .is_some_and(|window| window.is_focused().unwrap_or(false))
            {
                return;
            }
            let name = picture.file_name().unwrap_or_default().to_string_lossy();
            let title = match count {
                1 => name.into_owned(),
                n => format!("{name} and {} more", grouped(n - 1)),
            };
            let image = preview
                .as_deref()
                .filter(|path| path.is_file())
                .or_else(|| {
                    (sync::is_picture_path(&picture) && picture.is_file())
                        .then_some(picture.as_path())
                });
            let path = picture.clone();
            let open = move || ui::open_saved(&app, path.clone());
            if let Err(e) = shell::toast(&aumid, &title, &folder, image, open) {
                log.event(&format!("error notification {e}"));
            }
        });
    }

    /// Returns whether the connected iPhone needs an immediate scan.
    fn command(&mut self, command: Command) -> bool {
        match command {
            Command::Connect(_) | Command::Rediscover => false,
            Command::Set(setting, on) => {
                let lift =
                    matches!(setting, Setting::CopyExisting) && on && !self.settings.copy_existing;
                match setting {
                    Setting::Clipboard => self.settings.clipboard = on,
                    Setting::Notifications => self.settings.notifications = on,
                    Setting::CopyExisting => {
                        self.asking = self.settings.copy_existing && !on;
                        self.settings.copy_existing = on;
                    }
                }
                self.save_settings();
                self.refresh();
                lift
            }
            Command::ChangeFolder { to, move_photos } => {
                // Finish the previous move before replacing its source folder.
                if move_photos {
                    self.finish_move();
                    if self.settings.moving_from.is_some() {
                        return false;
                    }
                }
                let from = std::mem::replace(&mut self.settings.folder, to);
                self.settings.moving_from = move_photos.then(|| from.clone());
                self.save_settings();
                if !move_photos {
                    self.library
                        .select_folder(Some(&from), &self.settings.folder);
                    let saved = self.library.checkpoint();
                    self.logged(saved);
                    self.move_error = None;
                    self.activity(None);
                }
                self.refresh_photos(true);
                self.finish_move();
                true
            }
            Command::RemoveExisting(remove) => {
                let photos = if remove && self.asking {
                    self.existing()
                } else {
                    Vec::new()
                };
                if !photos.is_empty() {
                    tokio::task::block_in_place(|| shell::recycle(&photos));
                    let removed = self.library.forget(&self.settings.folder, &photos);
                    let saved = self.library.checkpoint();
                    self.logged(saved);
                    self.copied.retain(|(photo, _)| photo.exists());
                    self.log.event(&format!(
                        "removed existing={removed} left={}",
                        photos.len() - removed
                    ));
                }
                self.asking = false;
                self.refresh();
                // The scan records the removed photos as taken before the cutoff.
                !photos.is_empty()
            }
        }
    }

    fn existing(&self) -> Vec<PathBuf> {
        if self.settings.moving_from.is_some() {
            return Vec::new();
        }
        self.library.existing(&self.settings.folder, self.cutoff)
    }

    fn finish_move(&mut self) {
        let Some(from) = self.settings.moving_from.as_deref() else {
            return;
        };
        let app = &self.app;
        let mut progress = |n: usize, total: usize| {
            ui::publish(app, |v| {
                v.moving = Some(format!("Moving photo {n} of {total}"));
            });
        };
        let moved = tokio::task::block_in_place(|| {
            self.library
                .move_photos(from, &self.settings.folder, &mut progress, &self.log)
        });
        self.move_error = match moved {
            Ok(()) => {
                self.settings.moving_from = None;
                self.save_settings();
                None
            }
            Err(e) => Some(self.cant_save(&e)),
        };
        self.activity(None);
        self.refresh();
    }

    fn cant_save(&self, e: &io::Error) -> String {
        self.log.event(&format!("error {e}"));
        format!("Can't save photos: {}", plain(e))
    }

    fn activity(&self, text: Option<String>) {
        let text = text.or_else(|| self.move_error.clone());
        ui::publish(&self.app, |v| v.activity = text);
    }

    fn save_settings(&self) {
        self.logged(store::save_settings(&self.data_dir, &self.settings));
    }

    fn logged(&self, result: io::Result<()>) {
        if let Err(e) = result {
            self.log.event(&format!("error {e}"));
        }
    }

    fn refresh(&self) {
        self.refresh_photos(false);
    }

    fn refresh_photos(&self, clear_progress: bool) {
        let newest = if self.settings.moving_from.is_some() {
            Vec::new()
        } else {
            self.library.newest(&self.settings.folder)
        };
        let thumbs = newest
            .into_iter()
            .map(|newest| Thumb {
                jpeg: store::thumbnail_path(&self.data_dir, &newest.name, &newest.v).is_file(),
                name: newest.name,
                v: newest.v,
                taken: newest.taken,
            })
            .collect();
        let has_copied = self.library.has_copied();
        let shared = self.app.state::<Shared>();
        shared.has_copied.store(has_copied, Ordering::Relaxed);
        let remove_existing = match self.asking.then(|| self.existing().len()) {
            None | Some(0) => None,
            Some(1) => Some("Remove 1 copied photo?".to_owned()),
            Some(n) => Some(format!("Remove {} copied photos?", grouped(n))),
        };
        show_settings(
            &self.app,
            &self.settings,
            thumbs,
            remove_existing,
            clear_progress,
        );
    }
}
