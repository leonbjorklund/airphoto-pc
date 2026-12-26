use std::collections::BTreeMap;
use std::time::Duration;

use idevice::pairing_file::PairingFile;
use idevice::provider::IdeviceProvider;
use idevice::usbmuxd::{UsbmuxdAddr, UsbmuxdDevice};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::device::{self, DeviceError, LABEL, Session, Usb, Via};
use crate::discovery::{Address, Browse, Browser, Seen};
use crate::log::Log;

/// Longer than the first heartbeat timeout, so a missed first heartbeat counts as a failure.
const SHORT_SESSION: Duration = Duration::from_secs(45);
const FIRST_RETRY: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(30);
/// Limit timed Wi-Fi retries after the first failure.
const STREAK: Duration = Duration::from_secs(600);

pub enum Found {
    Session(Session),
    TrustLost,
}

pub struct Ended {
    pub lasted: Duration,
    pub sleepy: bool,
}

pub struct Pairing {
    pub record: PairingFile,
    /// Just authenticated during setup. The phone may not announce itself again.
    pub verified_wifi: Option<(String, Address)>,
}

impl From<PairingFile> for Pairing {
    fn from(record: PairingFile) -> Self {
        Self {
            record,
            verified_wifi: None,
        }
    }
}

pub struct Connector {
    pub found: mpsc::Receiver<Found>,
    pub ended: mpsc::Sender<Ended>,
    pub poke: mpsc::UnboundedSender<()>,
    task: JoinHandle<()>,
}

impl Drop for Connector {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The engine must send `Ended` before the connector can deliver another session.
pub fn spawn(
    usb_addr: UsbmuxdAddr,
    usb: watch::Receiver<Usb>,
    udid: String,
    pairing: Pairing,
    browser: Browser,
    net: mpsc::UnboundedReceiver<()>,
    log: Log,
) -> Connector {
    let (found_sender, found) = mpsc::channel(1);
    let (ended, ended_receiver) = mpsc::channel(1);
    let (poke, pokes) = mpsc::unbounded_channel();
    let mut pacing = Pacing {
        usb_addr,
        udid,
        pairing: pairing.record,
        browser,
        log,
        browse: None,
        instances: BTreeMap::new(),
        attach: None,
        attempts: JoinSet::new(),
        session: None,
    };
    if let Some((instance, address)) = pairing.verified_wifi {
        let state = pacing.instances.entry(instance.clone()).or_default();
        state.last.push(address);
        pacing.attempt_wifi(instance, vec![address]);
    }
    let task = tokio::spawn(pacing.run(found_sender, ended_receiver, pokes, usb, net));
    Connector {
        found,
        ended,
        poke,
        task,
    }
}

#[derive(Default)]
struct Backoff {
    next_try: Option<Instant>,
    streak: Option<Instant>,
    retry: Option<Instant>,
}

impl Backoff {
    fn ready(&self, now: Instant) -> bool {
        self.next_try.is_none_or(|next| next <= now)
    }

    /// Let the next live announcement connect immediately. Keep the limit on timed retries.
    fn cancel_wait(&mut self) {
        self.next_try = None;
        self.retry = None;
    }

    fn fail(&mut self, now: Instant) {
        let wait = if self.streak.is_none() {
            FIRST_RETRY
        } else {
            RETRY
        };
        let streak = *self.streak.get_or_insert(now);
        let next = now + wait;
        self.next_try = Some(next);
        self.retry = (next < streak + STREAK).then_some(next);
    }
}

enum Route {
    Usb(u32),
    WiFi(String, Address),
}

/// Separate backoffs keep another device's failures from delaying the paired iPhone.
#[derive(Default)]
struct Instance {
    backoff: Backoff,
    trying: usize,
    /// Keep a fresh advert during backoff. The iPhone may announce only once on waking.
    waiting: Option<Vec<Address>>,
    last: Vec<Address>,
    /// An attempt using `last` started before Windows finished the address lookup.
    early: bool,
    /// After a goodbye, wait for a live announcement before trying again.
    left: bool,
}

impl Instance {
    fn ready(&self, now: Instant) -> bool {
        self.trying == 0 && self.backoff.ready(now)
    }
}

struct Attach {
    device: UsbmuxdDevice,
    backoff: Backoff,
    trying: bool,
}

struct Pacing {
    usb_addr: UsbmuxdAddr,
    udid: String,
    pairing: PairingFile,
    browser: Browser,
    log: Log,
    browse: Option<(Browse, mpsc::UnboundedReceiver<Seen>)>,
    instances: BTreeMap<String, Instance>,
    attach: Option<Attach>,
    attempts: JoinSet<(Route, Result<Session, DeviceError>)>,
    session: Option<Route>,
}

impl Pacing {
    async fn run(
        mut self,
        found: mpsc::Sender<Found>,
        mut ended: mpsc::Receiver<Ended>,
        mut pokes: mpsc::UnboundedReceiver<()>,
        mut usb: watch::Receiver<Usb>,
        mut net: mpsc::UnboundedReceiver<()>,
    ) {
        self.restart_browse();
        usb.mark_changed();
        loop {
            let retry = self.next_retry();
            tokio::select! {
                Ok(()) = usb.changed() => {
                    let device = usb.borrow_and_update().attached(&self.udid).cloned();
                    self.update_usb(device);
                    self.try_usb();
                }
                seen = next_seen(&mut self.browse) => self.seen(seen),
                Some(()) = net.recv() => {
                    while net.try_recv().is_ok() {}
                    self.reset_wifi();
                }
                Some(()) = pokes.recv() => self.reset_wifi(),
                Some(session) = ended.recv() => self.ended(session),
                Some(Ok((route, result))) = self.attempts.join_next() => {
                    if let Some(result) = self.attempted(route, result) {
                        let trust_lost = matches!(result, Found::TrustLost);
                        if found.send(result).await.is_err() || trust_lost {
                            return;
                        }
                    }
                }
                () = tokio::time::sleep_until(retry.unwrap_or_else(Instant::now)), if retry.is_some() => {
                    self.retry();
                }
            }
        }
    }

    fn restart_browse(&mut self) {
        self.browse = None;
        match (self.browser)() {
            Ok(browse) => self.browse = Some(browse),
            Err(e) => self.log.event(&format!("error browse {e}")),
        }
    }

    fn reset_wifi(&mut self) {
        if self.session.is_some() {
            return;
        }
        for instance in self.instances.values_mut() {
            instance.backoff = Backoff::default();
        }
        self.restart_browse();
    }

    fn seen(&mut self, seen: Option<Seen>) {
        let now = Instant::now();
        let (instance, addresses) = match seen {
            None => {
                self.log.event("error browse stopped");
                self.browse = None;
                return;
            }
            Some(Seen::Left(instance)) => {
                if let Some(state) = self.instances.get_mut(&instance) {
                    // Windows repeats a goodbye many times.
                    if !state.left {
                        self.log.event(&format!("goodbye {instance}"));
                    }
                    state.left = true;
                    state.waiting = None;
                    state.early = false;
                    state.backoff.cancel_wait();
                }
                return;
            }
            Some(Seen::Announced(instance)) => {
                let Some(state) = self.instances.get_mut(&instance) else {
                    return;
                };
                if self.session.is_some() || state.last.is_empty() || !state.ready(now) {
                    return;
                }
                state.early = true;
                (instance, state.last.clone())
            }
            Some(Seen::Resolved {
                instance,
                advert,
                fresh,
            }) => {
                // Older paired iPhones omit the tags. The certificate authenticates every session.
                if !advert.tags.is_empty() && !advert.matches(&self.pairing.host_id) {
                    return;
                }
                let mut addresses = advert.addresses;
                self.log.event(&format!("advert {instance} fresh={fresh}"));
                let state = self.instances.entry(instance.clone()).or_default();
                let last = std::mem::replace(&mut state.last, addresses.clone());
                if !fresh {
                    return;
                }
                if let Some(route) = &self.session {
                    // The phone may return before the engine finishes closing the old session.
                    if state.left && matches!(route, Route::WiFi(name, _) if *name == instance) {
                        state.waiting = Some(addresses);
                    }
                    return;
                }
                if std::mem::take(&mut state.early) {
                    // The early attempt already covers an address the iPhone kept.
                    addresses.retain(|a| !last.contains(a));
                } else if !state.ready(now) {
                    state.waiting = Some(addresses);
                    return;
                }
                (instance, addresses)
            }
        };
        self.attempt_wifi(instance, addresses);
    }

    fn attempt_wifi(&mut self, instance: String, addresses: Vec<Address>) {
        let trying = addresses.len();
        for address in addresses {
            self.log.event(&format!("attempt {}", address.0));
            let provider = device::wifi_provider(address, &self.pairing);
            self.spawn_attempt(Route::WiFi(instance.clone(), address), provider);
        }
        let state = self.instances.entry(instance).or_default();
        state.trying += trying;
        state.waiting = None;
        state.left = false;
    }

    fn spawn_attempt<P: IdeviceProvider + 'static>(&mut self, route: Route, provider: P) {
        let via = match route {
            Route::Usb(_) => Via::Usb,
            Route::WiFi(..) => Via::WiFi,
        };
        let pairing = self.pairing.clone();
        self.attempts.spawn(async move {
            let result = device::open_session(provider, &pairing, via).await;
            (route, result)
        });
    }

    fn update_usb(&mut self, ours: Option<UsbmuxdDevice>) {
        if self.attach.as_ref().map(|a| a.device.device_id) != ours.as_ref().map(|d| d.device_id) {
            // The user can unplug after pairing, before a USB session opens.
            if ours.is_none() {
                self.reset_wifi();
            }
            self.attach = ours.map(|device| Attach {
                device,
                backoff: Backoff::default(),
                trying: false,
            });
        }
    }

    fn try_usb(&mut self) {
        if self.session.is_some() {
            return;
        }
        let Some(attach) = &mut self.attach else {
            return;
        };
        if attach.trying || !attach.backoff.ready(Instant::now()) {
            return;
        }
        attach.trying = true;
        let id = attach.device.device_id;
        let provider = attach.device.to_provider(self.usb_addr.clone(), LABEL);
        self.log.event("attempt usb");
        self.spawn_attempt(Route::Usb(id), provider);
    }

    fn next_retry(&self) -> Option<Instant> {
        if self.session.is_some() {
            return None;
        }
        let usb = self.attach.as_ref().filter(|a| !a.trying);
        self.instances
            .values()
            .filter_map(|instance| {
                if instance.waiting.is_some() && instance.trying == 0 {
                    Some(instance.backoff.next_try.unwrap_or_else(Instant::now))
                } else {
                    instance.backoff.retry
                }
            })
            .chain(usb.and_then(|attach| attach.backoff.next_try))
            .min()
    }

    fn retry(&mut self) {
        let now = Instant::now();
        let mut due = false;
        let mut waiting = Vec::new();
        for (name, instance) in &mut self.instances {
            if instance.ready(now)
                && let Some(addresses) = instance.waiting.take()
            {
                instance.backoff.retry = None;
                waiting.push((name.clone(), addresses));
            } else if instance.backoff.retry.is_some_and(|at| at <= now) {
                instance.backoff.retry = None;
                due = true;
            }
        }
        if due {
            self.restart_browse();
        }
        for (name, addresses) in waiting {
            self.attempt_wifi(name, addresses);
        }
        self.try_usb();
    }

    fn attempted(&mut self, route: Route, result: Result<Session, DeviceError>) -> Option<Found> {
        let now = Instant::now();
        let error = match result {
            Ok(session) => {
                self.attempts = JoinSet::new();
                for instance in self.instances.values_mut() {
                    instance.trying = 0;
                    instance.waiting = None;
                    instance.early = false;
                }
                if let Some(attach) = &mut self.attach {
                    attach.trying = false;
                }
                self.session = Some(route);
                return Some(Found::Session(session));
            }
            Err(error) => error,
        };
        match route {
            Route::Usb(_) if matches!(error, DeviceError::TrustLost) => {
                return Some(Found::TrustLost);
            }
            Route::Usb(id) => {
                self.log.event(&format!("attempt failed usb {error:?}"));
                if let Some(attach) = self.attach.as_mut().filter(|a| a.device.device_id == id) {
                    attach.trying = false;
                    attach.backoff.fail(now);
                }
            }
            Route::WiFi(name, address) => {
                self.log
                    .event(&format!("attempt failed {} {error:?}", address.0));
                let instance = self.instances.entry(name).or_default();
                instance.trying = instance.trying.saturating_sub(1);
                if instance.trying == 0 && !instance.left {
                    if std::mem::take(&mut instance.early) {
                        // The remembered addresses failed. The resolve brings the ones to try.
                        instance.last.clear();
                    } else {
                        instance.backoff.fail(now);
                    }
                }
            }
        }
        None
    }

    fn ended(&mut self, Ended { lasted, sleepy }: Ended) {
        let Some(route) = self.session.take() else {
            return;
        };
        let now = Instant::now();
        let long = lasted >= SHORT_SESSION && !sleepy;
        match route {
            Route::WiFi(name, ..) => {
                let instance = self.instances.entry(name).or_default();
                if !long {
                    instance.backoff.fail(now);
                    // A goodbye can arrive before the engine reports the session end.
                    if instance.left {
                        instance.backoff.cancel_wait();
                    }
                } else if !instance.left {
                    self.reset_wifi();
                }
            }
            Route::Usb(id) => {
                if let Some(attach) = self.attach.as_mut().filter(|a| a.device.device_id == id) {
                    if long {
                        attach.backoff = Backoff::default();
                    } else {
                        attach.backoff.fail(now);
                    }
                }
                self.reset_wifi();
            }
        }
        self.try_usb();
    }
}

async fn next_seen(browse: &mut Option<(Browse, mpsc::UnboundedReceiver<Seen>)>) -> Option<Seen> {
    match browse {
        Some((_, seen)) => seen.recv().await,
        None => std::future::pending().await,
    }
}
