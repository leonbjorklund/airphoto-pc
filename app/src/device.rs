use std::cell::Cell;
use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use idevice::afc::AfcClient;
use idevice::heartbeat::HeartbeatClient;
use idevice::lockdown::LockdownClient;
use idevice::pairing_file::PairingFile;
use idevice::provider::{IdeviceProvider, TcpProvider, UsbmuxdProvider};
use idevice::usbmuxd::{Connection, RawPacket, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice};
use idevice::{HeartbeatError, Idevice, IdeviceError, IdeviceService, ReadWrite};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Services::{
    CloseServiceHandle, NotifyServiceStatusChangeW, OpenSCManagerW, OpenServiceW, SC_HANDLE,
    SC_MANAGER_CONNECT, SERVICE_NOTIFY, SERVICE_NOTIFY_2W, SERVICE_NOTIFY_RUNNING,
    SERVICE_NOTIFY_STATUS_CHANGE, SERVICE_NOTIFY_STOPPED, SERVICE_QUERY_STATUS,
};
use windows::Win32::System::Threading::{INFINITE, QueueUserAPC, SleepEx};
use windows::core::w;

use crate::discovery::Address;
use crate::log::Log;

pub const LABEL: &str = "AirPhoto PC";
const DEADLINE: Duration = Duration::from_secs(15);
const WIFI_DOMAIN: &str = "com.apple.mobile.wireless_lockdown";
static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Port 27015 opens a moment after the Apple service reports RUNNING.
const LISTEN_AFTER_RUNNING: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_secs(1),
    Duration::from_secs(5),
];
/// A short-lived Listen connection signals that the Apple service needs a restart.
const BROKEN_LISTEN: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    Usb,
    WiFi,
}

pub struct Session {
    pub afc: AfcClient,
    pub via: Via,
    /// Empty if the name is unavailable.
    pub name: String,
    /// Wi-Fi only. The task returns the disconnect reason and stops when the session drops.
    pub heartbeat: JoinSet<&'static str>,
    pub opened: Instant,
}

#[derive(Debug)]
pub enum DeviceError {
    TrustLost,
    Locked,
    Denied,
    NotIphone,
    Failed(String),
}

pub enum PairStep {
    Trust,
    Locked,
    Pairing,
}

pub struct Paired {
    pub pairing: PairingFile,
    pub name: String,
    pub cutoff: i64,
    pub cutoff_from_iphone: bool,
}

pub enum Usb {
    Unavailable,
    Devices(Vec<UsbmuxdDevice>),
}

impl Usb {
    pub fn attached(&self, udid: &str) -> Option<&UsbmuxdDevice> {
        match self {
            Self::Devices(devices) => devices.iter().find(|d| d.udid.eq_ignore_ascii_case(udid)),
            Self::Unavailable => None,
        }
    }
}

pub fn watch_usb(addr: UsbmuxdAddr, log: Log) -> watch::Receiver<Usb> {
    let (devices, receiver) = watch::channel(Usb::Devices(Vec::new()));
    tokio::spawn(async move {
        let mut socket = listen(&addr).await.ok();
        loop {
            let mut broken = false;
            if let Some(socket) = socket {
                log.event("usbmuxd available");
                let listened = tokio::time::Instant::now();
                follow(socket, &devices, &log).await;
                broken = listened.elapsed() < BROKEN_LISTEN;
            }
            log.event("usbmuxd unavailable");
            devices.send_replace(Usb::Unavailable);
            socket = Some(relisten(&addr, broken, &log).await);
        }
    });
    receiver
}

async fn mux_request(
    addr: &UsbmuxdAddr,
    fields: &[(&str, &str)],
) -> Result<(Box<dyn ReadWrite>, RawPacket), IdeviceError> {
    io(async {
        let mut socket = addr.to_socket().await?;
        let (version, kind) = (
            UsbmuxdConnection::XML_PLIST_VERSION,
            UsbmuxdConnection::PLIST_MESSAGE_TYPE,
        );
        let fields = fields.iter().copied().collect();
        let request: Vec<u8> = RawPacket::new(fields, version, kind, 0).into();
        socket.write_all(&request).await?;
        let reply = read_packet(&mut socket).await?;
        Ok((socket, reply))
    })
    .await
}

async fn listen(addr: &UsbmuxdAddr) -> Result<Box<dyn ReadWrite>, IdeviceError> {
    let (socket, reply) = mux_request(addr, &[("MessageType", "Listen")]).await?;
    match reply
        .plist
        .get("Number")
        .and_then(|n| n.as_unsigned_integer())
    {
        Some(0) => Ok(socket),
        _ => Err(IdeviceError::UnexpectedResponse(
            "usbmuxd refused Listen".into(),
        )),
    }
}

async fn read_packet(socket: &mut (impl AsyncRead + Unpin)) -> Result<RawPacket, IdeviceError> {
    let mut packet = vec![0; 16];
    socket.read_exact(&mut packet).await?;
    let size = u32::from_le_bytes([packet[0], packet[1], packet[2], packet[3]]) as usize;
    if !(16..=1024 * 1024).contains(&size) {
        return Err(IdeviceError::UnexpectedResponse(
            "usbmuxd packet size out of range".into(),
        ));
    }
    packet.resize(size, 0);
    socket.read_exact(&mut packet[16..]).await?;
    RawPacket::try_from(&packet[..])
        .map_err(|()| IdeviceError::UnexpectedResponse("unreadable usbmuxd packet".into()))
}

async fn follow(mut socket: Box<dyn ReadWrite>, devices: &watch::Sender<Usb>, log: &Log) {
    let mut attached = Vec::<UsbmuxdDevice>::new();
    devices.send_replace(Usb::Devices(Vec::new()));
    while let Ok(packet) = read_packet(&mut socket).await {
        let message = &packet.plist;
        let id = message
            .get("DeviceID")
            .and_then(|v| v.as_unsigned_integer())
            .and_then(|v| u32::try_from(v).ok());
        match (message.get("MessageType").and_then(|v| v.as_string()), id) {
            (Some("Attached"), Some(device_id)) => {
                let Some(properties) = message.get("Properties").and_then(|v| v.as_dictionary())
                else {
                    continue;
                };
                let property = |name: &str| properties.get(name).and_then(|v| v.as_string());
                let (Some("USB"), Some(udid)) =
                    (property("ConnectionType"), property("SerialNumber"))
                else {
                    continue;
                };
                log.event(&format!("usb attach {udid}"));
                attached.push(UsbmuxdDevice {
                    connection_type: Connection::Usb,
                    udid: udid.to_owned(),
                    device_id,
                });
            }
            (Some("Detached"), Some(device_id)) => {
                let Some(i) = attached.iter().position(|d| d.device_id == device_id) else {
                    continue;
                };
                log.event(&format!("usb detach {}", attached.remove(i).udid));
            }
            _ => continue,
        }
        devices.send_replace(Usb::Devices(attached.clone()));
    }
}

async fn relisten(addr: &UsbmuxdAddr, broken: bool, log: &Log) -> Box<dyn ReadWrite> {
    let mut service = AppleService::watch();
    if broken {
        // Discard the current RUNNING notification and wait for an actual restart.
        service.running.recv().await;
    }
    loop {
        if service.running.recv().await.is_none() {
            log.event("error cannot watch Apple Mobile Device Service");
            std::future::pending::<()>().await;
        }
        let running = tokio::time::Instant::now();
        for after in LISTEN_AFTER_RUNNING {
            tokio::time::sleep_until(running + after).await;
            if let Ok(socket) = listen(addr).await {
                return socket;
            }
        }
    }
}

struct AppleService {
    thread: Option<std::thread::JoinHandle<()>>,
    running: mpsc::UnboundedReceiver<()>,
}

impl AppleService {
    fn watch() -> AppleService {
        let (sender, running) = mpsc::unbounded_channel();
        let thread = std::thread::Builder::new()
            .name("amds-watch".into())
            .spawn(move || watch_service(&sender))
            .ok();
        AppleService { thread, running }
    }
}

impl Drop for AppleService {
    fn drop(&mut self) {
        self.running.close();
        if let Some(thread) = &self.thread {
            unsafe { QueueUserAPC(Some(wake), HANDLE(thread.as_raw_handle()), 0) };
        }
    }
}

unsafe extern "system" fn wake(_: usize) {}

fn watch_service(running: &mpsc::UnboundedSender<()>) {
    let Ok(scm) = (unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }) else {
        return;
    };
    let name = w!("Apple Mobile Device Service");
    if let Ok(service) = unsafe { OpenServiceW(scm, name, SERVICE_QUERY_STATUS) } {
        while unsafe { wait_for(service, SERVICE_NOTIFY_RUNNING, running) }
            && running.send(()).is_ok()
            && unsafe { wait_for(service, SERVICE_NOTIFY_STOPPED, running) }
        {}
        let _ = unsafe { CloseServiceHandle(service) };
    }
    let _ = unsafe { CloseServiceHandle(scm) };
}

/// Blocks in an alertable wait until SCM reports `mask`. The caller closes the handle
/// before the thread ends, so a registration left pending never runs its callback.
unsafe fn wait_for(
    handle: SC_HANDLE,
    mask: SERVICE_NOTIFY,
    running: &mpsc::UnboundedSender<()>,
) -> bool {
    let fired = Cell::new(false);
    let mut notify = SERVICE_NOTIFY_2W {
        dwVersion: SERVICE_NOTIFY_STATUS_CHANGE,
        pfnNotifyCallback: Some(notified),
        pContext: fired.as_ptr().cast(),
        ..Default::default()
    };
    if unsafe { NotifyServiceStatusChangeW(handle, mask, &raw mut notify) } != 0 {
        return false;
    }
    while !fired.get() && !running.is_closed() {
        unsafe { SleepEx(INFINITE, true) };
    }
    fired.get() && notify.dwNotificationStatus == 0
}

unsafe extern "system" fn notified(parameter: *const c_void) {
    let notify = unsafe { &*parameter.cast::<SERVICE_NOTIFY_2W>() };
    unsafe { *notify.pContext.cast::<bool>() = true };
}

pub async fn system_buid(addr: &UsbmuxdAddr) -> Result<String, DeviceError> {
    io(async { addr.connect(0).await?.get_buid().await })
        .await
        .map_err(|e| device_error(e, Via::Usb))
}

/// Save the pairing record as soon as Pair succeeds, even if StartSession later fails.
pub async fn pair<P: IdeviceProvider>(
    provider: &P,
    udid: &str,
    system_buid: String,
    step: &mut (dyn FnMut(PairStep) + Send),
    save: &(dyn Fn(&PairingFile) -> io::Result<()> + Sync),
) -> Result<Paired, DeviceError> {
    let fail = |e| device_error(e, Via::Usb);
    let mut lockdown = io(LockdownClient::connect(provider)).await.map_err(fail)?;
    let class = io(lockdown.get_value(Some("DeviceClass"), None))
        .await
        .map_err(fail)?;
    if class.as_string() != Some("iPhone") {
        return Err(DeviceError::NotIphone);
    }
    step(PairStep::Trust);
    let host_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let host_name = std::env::var("COMPUTERNAME").ok();
    let mut pairing = match lockdown
        .pair(host_id, system_buid, host_name.as_deref())
        .await
        .map_err(fail)
    {
        Err(DeviceError::Locked) => {
            step(PairStep::Locked);
            return Err(DeviceError::Locked);
        }
        result => result?,
    };
    pairing.udid = Some(udid.to_owned());
    pairing.escrow_bag = None;
    save(&pairing).map_err(|e| DeviceError::Failed(format!("Can't save the pairing: {e}")))?;
    step(PairStep::Pairing);
    io(lockdown.start_session(&pairing)).await.map_err(fail)?;
    enable_wifi(&mut lockdown).await?;
    let name = io(device_name(&mut lockdown))
        .await
        .unwrap_or_else(|_| "iPhone".into());
    Ok(finish_pairing(lockdown, pairing, name).await)
}

pub async fn finish_pairing(
    mut lockdown: LockdownClient,
    pairing: PairingFile,
    name: String,
) -> Paired {
    let clock = io(lockdown.get_value(Some("TimeIntervalSince1970"), None))
        .await
        .ok()
        .and_then(|v| {
            v.as_real()
                .or_else(|| v.as_signed_integer().map(|s| s as f64))
        });
    let (cutoff, cutoff_from_iphone) = match clock {
        Some(seconds) => ((seconds * 1e9) as i64, true),
        None => (
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as i64),
            false,
        ),
    };
    Paired {
        pairing,
        name,
        cutoff,
        cutoff_from_iphone,
    }
}

pub fn wifi_provider(address: Address, pairing: &PairingFile) -> TcpProvider {
    TcpProvider {
        addr: address.0,
        scope_id: address.1,
        pairing_file: pairing.clone(),
        label: LABEL.into(),
    }
}

/// Apple's service returns Result 2 for a missing record. The crate's
/// get_pair_record merges this reply with other service errors.
pub async fn windows_pairing(
    addr: &UsbmuxdAddr,
    udid: &str,
) -> Result<Option<PairingFile>, DeviceError> {
    // The ID can come from device.json. Apple uses it as a file name.
    if udid.is_empty() || !udid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
        return Err(DeviceError::Failed("Invalid iPhone identifier".into()));
    }
    let fail = |e| device_error(e, Via::Usb);
    let (_, reply) = mux_request(
        addr,
        &[("MessageType", "ReadPairRecord"), ("PairRecordID", udid)],
    )
    .await
    .map_err(fail)?;
    let response = &reply.plist;
    let unreadable = || DeviceError::Failed("Can't read the Windows pairing".into());
    let Some(data) = response.get("PairRecordData") else {
        let kind = response.get("MessageType").and_then(|v| v.as_string());
        let number = response.get("Number").and_then(|v| v.as_unsigned_integer());
        return if (kind, number) == (Some("Result"), Some(2)) {
            Ok(None)
        } else {
            Err(unreadable())
        };
    };
    let mut pairing =
        PairingFile::from_bytes(data.as_data().ok_or_else(unreadable)?).map_err(fail)?;
    if pairing.host_id.is_empty()
        || pairing
            .udid
            .as_ref()
            .is_some_and(|id| !id.eq_ignore_ascii_case(udid))
    {
        return Err(DeviceError::Failed("Unexpected Windows pairing".into()));
    }
    pairing.escrow_bag = None;
    pairing.root_private_key = Vec::new();
    Ok(Some(pairing))
}

async fn wifi_enabled(lockdown: &mut LockdownClient) -> Result<bool, IdeviceError> {
    let wifi = lockdown
        .get_value(Some("EnableWifiConnections"), Some(WIFI_DOMAIN))
        .await?;
    Ok(wifi.as_boolean() == Some(true))
}

pub async fn ensure_wifi(lockdown: &mut LockdownClient) -> Result<(), DeviceError> {
    if io(wifi_enabled(lockdown))
        .await
        .map_err(|e| device_error(e, Via::Usb))?
    {
        return Ok(());
    }
    enable_wifi(lockdown).await
}

async fn enable_wifi(lockdown: &mut LockdownClient) -> Result<(), DeviceError> {
    io(async {
        lockdown
            .set_value("EnableWifiConnections", true.into(), Some(WIFI_DOMAIN))
            .await?;
        if !wifi_enabled(lockdown).await? {
            return Err(IdeviceError::UnexpectedResponse(
                "The iPhone did not enable Wi-Fi connections.".into(),
            ));
        }
        Ok(())
    })
    .await
    .map_err(|e| device_error(e, Via::Usb))
}

async fn identity(lockdown: &mut LockdownClient, udid: &str) -> Result<String, IdeviceError> {
    let id = lockdown.get_value(Some("UniqueDeviceID"), None).await?;
    if !id
        .as_string()
        .is_some_and(|id| id.eq_ignore_ascii_case(udid))
        || lockdown
            .get_value(Some("DeviceClass"), None)
            .await?
            .as_string()
            != Some("iPhone")
    {
        return Err(IdeviceError::DeviceNotFound);
    }
    let name = device_name(lockdown).await?;
    if name.trim().is_empty() {
        return Err(IdeviceError::DeviceNotFound);
    }
    Ok(name)
}

pub async fn identify_usb(
    provider: &UsbmuxdProvider,
    pairing: &PairingFile,
) -> Result<Option<(LockdownClient, String)>, DeviceError> {
    let fail = |e| device_error(e, Via::Usb);
    let mut lockdown = io(LockdownClient::connect(provider)).await.map_err(fail)?;
    match io(lockdown.start_session(pairing)).await {
        Err(IdeviceError::InvalidHostID) => return Ok(None),
        Err(e) => return Err(fail(e)),
        Ok(_) => {}
    }
    let name = io(identity(&mut lockdown, &provider.udid))
        .await
        .map_err(fail)?;
    Ok(Some((lockdown, name)))
}

/// A Bonjour match is only a hint. Read identity over the authenticated session
/// without starting the photo service or changing the phone's Wi-Fi settings.
pub async fn identify(
    address: Address,
    pairing: &PairingFile,
    udid: &str,
) -> Result<(LockdownClient, String), DeviceError> {
    io(async {
        let mut lockdown = LockdownClient::connect(&wifi_provider(address, pairing)).await?;
        lockdown.start_session(pairing).await?;
        let name = identity(&mut lockdown, udid).await?;
        if !wifi_enabled(&mut lockdown).await? {
            return Err(IdeviceError::DeviceNotFound);
        }
        Ok((lockdown, name))
    })
    .await
    .map_err(|e| device_error(e, Via::WiFi))
}

/// Wi-Fi requires a heartbeat and encryption for every service.
pub async fn open_session<P: IdeviceProvider>(
    provider: P,
    pairing: &PairingFile,
    via: Via,
) -> Result<Session, DeviceError> {
    let fail = |e| device_error(e, via);
    let (mut lockdown, name) = io(async {
        let mut lockdown = LockdownClient::connect(&provider).await?;
        lockdown.start_session(pairing).await?;
        let name = device_name(&mut lockdown).await.unwrap_or_default();
        Ok((lockdown, name))
    })
    .await
    .map_err(fail)?;
    let mut heartbeat = JoinSet::new();
    // Routes race up to here. Services open on one route at a time.
    let opening = OPENING.lock().await;
    let afc = io(async {
        if via == Via::WiFi {
            let name = HeartbeatClient::service_name();
            let socket = service(&provider, &mut lockdown, pairing, &name, via).await?;
            heartbeat.spawn(beat(socket));
        }
        service(
            &provider,
            &mut lockdown,
            pairing,
            &AfcClient::service_name(),
            via,
        )
        .await
    })
    .await
    .map_err(fail)?;
    drop(opening);
    Ok(Session {
        afc: AfcClient::new(afc),
        via,
        name,
        heartbeat,
        opened: Instant::now(),
    })
}

async fn service(
    provider: &dyn IdeviceProvider,
    lockdown: &mut LockdownClient,
    pairing: &PairingFile,
    name: &str,
    via: Via,
) -> Result<Idevice, IdeviceError> {
    let (port, encrypted) = lockdown.start_service(name).await?;
    if via == Via::WiFi && !encrypted {
        return Err(IdeviceError::UnexpectedResponse(format!(
            "the iPhone offered {name} unencrypted over Wi-Fi"
        )));
    }
    let mut socket = provider.connect(port).await?;
    if encrypted {
        socket.start_session(pairing, false).await?;
    }
    Ok(socket)
}

async fn beat(socket: Idevice) -> &'static str {
    let mut heartbeat = HeartbeatClient::new(socket);
    let mut interval = 30;
    loop {
        let answered = async {
            let next = heartbeat.get_marco(interval).await?;
            heartbeat.send_polo().await?;
            Ok(next)
        };
        match answered.await {
            Ok(next) => interval = next.saturating_add(10),
            Err(IdeviceError::Heartbeat(HeartbeatError::SleepyTime)) => return "SleepyTime",
            Err(_) => return "heartbeat lost",
        }
    }
}

async fn device_name(lockdown: &mut LockdownClient) -> Result<String, IdeviceError> {
    let name = lockdown.get_value(Some("DeviceName"), None).await?;
    name.as_string()
        .map(str::to_owned)
        .ok_or_else(|| IdeviceError::UnexpectedResponse("DeviceName is not a string".into()))
}

async fn io<T>(request: impl Future<Output = Result<T, IdeviceError>>) -> Result<T, IdeviceError> {
    timeout(DEADLINE, request)
        .await
        .unwrap_or(Err(IdeviceError::Timeout))
}

fn device_error(error: IdeviceError, via: Via) -> DeviceError {
    match error {
        IdeviceError::InvalidHostID if via == Via::Usb => DeviceError::TrustLost,
        IdeviceError::PasswordProtected | IdeviceError::DeviceLocked => DeviceError::Locked,
        IdeviceError::UserDeniedPairing => DeviceError::Denied,
        error => DeviceError::Failed(error.to_string()),
    }
}
