//! The Windows DNS Client owns the mDNS socket.
use std::cell::UnsafeCell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use windows::Win32::Foundation::{DNS_REQUEST_PENDING, ERROR_CANCELLED, ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::Dns::{
    DNS_QUERY_REQUEST_VERSION1, DNS_RECORDW, DNS_SERVICE_BROWSE_REQUEST,
    DNS_SERVICE_BROWSE_REQUEST_0, DNS_SERVICE_CANCEL, DNS_SERVICE_INSTANCE,
    DNS_SERVICE_RESOLVE_REQUEST, DNS_TYPE_PTR, DnsFree, DnsFreeRecordList, DnsServiceBrowse,
    DnsServiceBrowseCancel, DnsServiceFreeInstance, DnsServiceResolve, DnsServiceResolveCancel,
};
use windows::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, NotifyIpInterfaceChange,
};
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::core::{PCWSTR, PWSTR};

const SERVICE: &str = "_apple-mobdev2._tcp.local";
/// A restarted browse can return cached PTR records with a reduced TTL.
const FRESH_SLACK: u32 = 10;
/// A waking iPhone repeats its announcement while the first resolve still runs.
const RESOLVE_WAIT: Duration = Duration::from_secs(3);

pub type Address = (IpAddr, Option<u32>);

#[derive(Clone, Debug)]
pub enum Seen {
    /// A live answer started a resolve of this instance.
    Announced(String),
    Resolved {
        instance: String,
        addresses: Vec<Address>,
        fresh: bool,
    },
    /// The instance said goodbye.
    Left(String),
}

/// The argument is the paired HostID.
pub type Browser =
    Arc<dyn Fn(&str) -> io::Result<(Browse, mpsc::UnboundedReceiver<Seen>)> + Send + Sync>;

pub struct Browse(pub(crate) JoinHandle<()>);

impl Drop for Browse {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn browse(host_id: &str) -> io::Result<(Browse, mpsc::UnboundedReceiver<Seen>)> {
    let (events, results) = mpsc::unbounded_channel();
    let browse = Query::start(SERVICE, &events)?;
    let (seen, receiver) = mpsc::unbounded_channel();
    let host_id = host_id.to_owned();
    let task = tokio::spawn(async move {
        let _browse = browse;
        resolve_instances(&host_id, results, seen, |name| Query::start(name, &events)).await;
    });
    Ok((Browse(task), receiver))
}

#[derive(Default)]
struct Advertisement {
    addresses: Vec<Address>,
    identifier: Option<String>,
    tags: Vec<String>,
}

impl Advertisement {
    // The resolver owns all pointed-to data until DnsServiceFreeInstance.
    unsafe fn from_instance(instance: &DNS_SERVICE_INSTANCE) -> Self {
        let mut service = Advertisement::default();
        if let Some(ip) = unsafe { instance.ip4Address.as_ref() } {
            service
                .addresses
                .push((Ipv4Addr::from(ip.to_ne_bytes()).into(), None));
        }
        if let Some(ip) = unsafe { instance.ip6Address.as_ref() } {
            service.addresses.push((
                Ipv6Addr::from(unsafe { ip.IP6Byte }).into(),
                Some(instance.dwInterfaceIndex),
            ));
        }
        if !instance.keys.is_null() && !instance.values.is_null() {
            for i in 0..instance.dwPropertyCount as usize {
                let Some(key) = (unsafe { text(*instance.keys.add(i)) }) else {
                    continue;
                };
                if key.eq_ignore_ascii_case("identifier") {
                    service.identifier = unsafe { text(*instance.values.add(i)) };
                } else if key.eq_ignore_ascii_case("authTag")
                    || key.to_ascii_lowercase().starts_with("authtag#")
                {
                    let tag = unsafe { text(*instance.values.add(i)) }.unwrap_or_default();
                    // DnsServiceResolve can strip the base64 padding from the eight-byte tag.
                    let value = tag.trim_ascii();
                    service.tags.push(if value.len() == 11 {
                        format!("{value}=")
                    } else {
                        tag
                    });
                }
            }
        }
        service
    }

    fn matches(&self, host_id: &str) -> bool {
        // Older iPhones omit the tags. The USB-paired certificate authenticates every connection.
        self.tags.is_empty()
            || self.identifier.as_ref().is_some_and(|identifier| {
                let tags: Vec<_> = self.tags.iter().map(String::as_bytes).collect();
                idevice::mdns::txt_record_matches(host_id.as_bytes(), identifier.as_bytes(), &tags)
            })
    }
}

enum Event {
    /// PTR name and TTL. Zero signals a goodbye.
    Instance(String, u32),
    Resolved(Option<Advertisement>),
    Stopped,
}

/// Keep the TTL baseline across browse restarts.
static LARGEST_TTL: Mutex<BTreeMap<String, u32>> = Mutex::new(BTreeMap::new());

async fn resolve_instances(
    host_id: &str,
    mut results: mpsc::UnboundedReceiver<(usize, Event)>,
    seen: mpsc::UnboundedSender<Seen>,
    mut start: impl FnMut(&str) -> io::Result<Query>,
) {
    // A timestamp means this query started from a live answer, not the cache.
    let mut pending = BTreeMap::<usize, (Query, Option<Instant>)>::new();
    while let Some((id, event)) = results.recv().await {
        match event {
            Event::Stopped => return,
            Event::Instance(name, 0) => {
                pending.retain(|_, (query, ..)| query.name != name);
                let _ = seen.send(Seen::Left(name));
            }
            Event::Instance(name, ttl) => {
                let is_fresh = {
                    let mut largest = LARGEST_TTL.lock().unwrap();
                    let largest = largest.entry(name.clone()).or_default();
                    *largest = ttl.max(*largest);
                    ttl.saturating_add(FRESH_SLACK) >= *largest
                };
                // A resolve started from a stale cache entry may never complete.
                if is_fresh {
                    pending.retain(|_, (query, live)| {
                        query.name != name || live.is_some_and(|at| at.elapsed() < RESOLVE_WAIT)
                    });
                }
                // A later answer may carry a new address or follow an empty result.
                if !pending.values().any(|(query, ..)| query.name == name)
                    && let Ok(query) = start(&name)
                {
                    pending.insert(query.id, (query, is_fresh.then(Instant::now)));
                    if is_fresh {
                        let _ = seen.send(Seen::Announced(name));
                    }
                }
            }
            Event::Resolved(advert) => {
                let (Some((query, live)), Some(advert)) = (pending.remove(&id), advert) else {
                    continue;
                };
                if !advert.matches(host_id) || advert.addresses.is_empty() {
                    continue;
                }
                let _ = seen.send(Seen::Resolved {
                    instance: query.name.clone(),
                    addresses: advert.addresses,
                    fresh: live.is_some(),
                });
            }
        }
    }
}

// Windows can deliver callbacks after cancellation. It gets an integer subscription ID,
// never a pointer into the task, and callbacks copy the data before returning it to Windows.
type Events = mpsc::UnboundedSender<(usize, Event)>;
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
// Windows needs the cancel handle until cancellation, including after a resolve result.
static SUBSCRIBERS: Mutex<BTreeMap<usize, Arc<QueryStorage>>> = Mutex::new(BTreeMap::new());

fn notify(context: *const c_void, event: Event) {
    let id = context as usize;
    if let Some(subscriber) = SUBSCRIBERS.lock().unwrap().get(&id) {
        let _ = subscriber.events.send((id, event));
    }
}

// Windows supplies null-terminated UTF-16 strings, valid for the duration of its callback.
unsafe fn text(value: PWSTR) -> Option<String> {
    if value.is_null() {
        return None;
    }
    unsafe { value.to_string() }.ok()
}

unsafe extern "system" fn browsed(
    status: u32,
    context: *const c_void,
    records: *const DNS_RECORDW,
) {
    let mut next = records;
    while status == ERROR_SUCCESS.0
        && let Some(record) = unsafe { next.as_ref() }
    {
        next = record.pNext;
        if record.wType != DNS_TYPE_PTR.0 {
            continue;
        }
        let owner = unsafe { text(record.pName) }.unwrap_or_default();
        if !owner.trim_end_matches('.').eq_ignore_ascii_case(SERVICE) {
            continue;
        }
        if let Some(name) = unsafe { text(record.Data.PTR.pNameHost) } {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            if name
                .strip_suffix(SERVICE)
                .is_some_and(|instance| instance.ends_with('.'))
            {
                notify(context, Event::Instance(name, record.dwTtl));
            }
        }
    }
    if !records.is_null() {
        unsafe { DnsFree(Some(records.cast()), DnsFreeRecordList) };
    }
    if status != ERROR_SUCCESS.0 {
        notify(context, Event::Stopped);
    }
    if status == ERROR_CANCELLED.0 {
        SUBSCRIBERS.lock().unwrap().remove(&(context as usize));
    }
}

unsafe extern "system" fn resolved(
    status: u32,
    context: *const c_void,
    result: *const DNS_SERVICE_INSTANCE,
) {
    let mut advert = None;
    if status == ERROR_SUCCESS.0
        && let Some(instance) = unsafe { result.as_ref() }
    {
        advert = Some(unsafe { Advertisement::from_instance(instance) });
    }
    if !result.is_null() {
        unsafe { DnsServiceFreeInstance(result) };
    }
    notify(context, Event::Resolved(advert));
}

struct QueryStorage {
    events: Events,
    wide_name: Vec<u16>,
    cancel: UnsafeCell<DNS_SERVICE_CANCEL>,
}
// Windows writes the opaque cancel handle when starting a query. Only its owner
// calls the cancel API. Callback threads hold the allocation without accessing it.
unsafe impl Send for QueryStorage {}
unsafe impl Sync for QueryStorage {}

struct Query {
    id: usize,
    name: String,
}

impl Query {
    fn start(name: &str, events: &Events) -> io::Result<Self> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let storage = Arc::new(QueryStorage {
            events: events.clone(),
            wide_name: name.encode_utf16().chain([0]).collect(),
            cancel: UnsafeCell::new(DNS_SERVICE_CANCEL::default()),
        });
        SUBSCRIBERS.lock().unwrap().insert(id, storage.clone());
        let status = if name == SERVICE {
            let request = DNS_SERVICE_BROWSE_REQUEST {
                Version: DNS_QUERY_REQUEST_VERSION1.0,
                QueryName: PCWSTR(storage.wide_name.as_ptr()),
                Anonymous: DNS_SERVICE_BROWSE_REQUEST_0 {
                    pBrowseCallback: Some(browsed),
                },
                pQueryContext: id as *mut c_void,
                ..Default::default()
            };
            unsafe { DnsServiceBrowse(&request, storage.cancel.get()) }
        } else {
            let request = DNS_SERVICE_RESOLVE_REQUEST {
                Version: DNS_QUERY_REQUEST_VERSION1.0,
                QueryName: PWSTR(storage.wide_name.as_ptr().cast_mut()),
                pResolveCompletionCallback: Some(resolved),
                pQueryContext: id as *mut c_void,
                ..Default::default()
            };
            unsafe { DnsServiceResolve(&request, storage.cancel.get()) }
        };
        if status != DNS_REQUEST_PENDING {
            SUBSCRIBERS.lock().unwrap().remove(&id);
            return Err(io::Error::from_raw_os_error(status));
        }
        Ok(Self {
            id,
            name: name.into(),
        })
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // Drop the registry lock before cancellation can invoke a callback.
        let storage = SUBSCRIBERS.lock().unwrap().get(&self.id).cloned();
        if let Some(storage) = storage {
            unsafe {
                if self.name == SERVICE {
                    DnsServiceBrowseCancel(storage.cancel.get());
                } else if DnsServiceResolveCancel(storage.cancel.get()) == ERROR_SUCCESS.0 as i32 {
                    // ResolveCancel does not promise a final callback. Late results use only the ID.
                    SUBSCRIBERS.lock().unwrap().remove(&self.id);
                }
            }
        }
    }
}

pub struct NetworkChanges {
    handle: HANDLE,
    _sender: Arc<mpsc::UnboundedSender<()>>,
}

// Windows permits cancelling the handle on another thread.
unsafe impl Send for NetworkChanges {}

pub fn network_changes() -> io::Result<(NetworkChanges, mpsc::UnboundedReceiver<()>)> {
    let (sender, receiver) = mpsc::unbounded_channel();
    let sender = Arc::new(sender);
    let mut handle = HANDLE::default();
    let status = unsafe {
        NotifyIpInterfaceChange(
            AF_UNSPEC,
            Some(changed),
            Some(Arc::as_ptr(&sender).cast()),
            false,
            &mut handle,
        )
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    Ok((
        NetworkChanges {
            handle,
            _sender: sender,
        },
        receiver,
    ))
}

unsafe extern "system" fn changed(
    context: *const c_void,
    _row: *const MIB_IPINTERFACE_ROW,
    _kind: MIB_NOTIFICATION_TYPE,
) {
    let sender = unsafe { &*context.cast::<mpsc::UnboundedSender<()>>() };
    let _ = sender.send(());
}

impl Drop for NetworkChanges {
    fn drop(&mut self) {
        // CancelMibChangeNotify2 returns after every running callback has finished.
        unsafe {
            let _ = CancelMibChangeNotify2(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::NetworkManagement::Dns::IP6_ADDRESS;
    use windows::core::w;

    fn wide(text: PCWSTR) -> PWSTR {
        PWSTR(text.0.cast_mut())
    }

    #[test]
    fn advertisement_matches_auth_tag_and_keeps_ipv6_scope() {
        let mut ipv4 = u32::from_ne_bytes([192, 0, 2, 44]);
        let ipv6: Ipv6Addr = "fe80::1234".parse().unwrap();
        let mut ipv6_bytes = IP6_ADDRESS {
            IP6Byte: ipv6.octets(),
        };
        let mut keys = [w!("identifier"), w!("authTag"), w!("authtag#1")].map(wide);
        let mut values = [
            w!("identifier from phone"),
            w!("invalid"),
            w!("+6kA+/3xfJQ="),
        ]
        .map(wide);
        let instance = DNS_SERVICE_INSTANCE {
            ip4Address: &mut ipv4,
            ip6Address: &mut ipv6_bytes,
            dwInterfaceIndex: 17,
            dwPropertyCount: keys.len() as u32,
            keys: keys.as_mut_ptr(),
            values: values.as_mut_ptr(),
            ..Default::default()
        };
        let service = unsafe { Advertisement::from_instance(&instance) };
        assert!(service.matches("trusted host"));
        assert!(!service.matches("other host"));
        assert_eq!(
            service.addresses,
            [
                (Ipv4Addr::new(192, 0, 2, 44).into(), None),
                (ipv6.into(), Some(17))
            ]
        );
        for (tag, expected) in [(w!("+6kA+/3xfJQ"), true), (w!("+6kA+/3xfJA"), false)] {
            values[2] = wide(tag);
            let resolved = DNS_SERVICE_INSTANCE {
                values: values.as_mut_ptr(),
                ..instance
            };
            assert_eq!(
                unsafe { Advertisement::from_instance(&resolved) }.matches("trusted host"),
                expected
            );
        }
    }

    const PHONE: Address = (IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)), None);

    fn phone() -> Event {
        Event::Resolved(Some(Advertisement {
            addresses: vec![PHONE],
            ..Default::default()
        }))
    }

    /// Inject PTR answers without registering queries with Windows.
    fn resolver(
        answers: impl Fn(usize) -> Option<Event> + Send + 'static,
    ) -> (impl Fn(u32), mpsc::UnboundedReceiver<Seen>) {
        let (events, results) = mpsc::unbounded_channel();
        let (seen, adverts) = mpsc::unbounded_channel();
        let resolver = events.clone();
        let mut resolves = 0;
        let start = move |name: &str| {
            resolves += 1;
            let query = Query {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                name: name.into(),
            };
            if let Some(event) = answers(resolves) {
                let _ = resolver.send((query.id, event));
            }
            Ok(query)
        };
        tokio::spawn(resolve_instances("host", results, seen, start));
        let instance = format!("{}.{SERVICE}", uuid::Uuid::new_v4());
        let answer = move |ttl| {
            let _ = events.send((0, Event::Instance(instance.clone(), ttl)));
        };
        (answer, adverts)
    }

    async fn next(adverts: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
        tokio::time::timeout(Duration::from_secs(5), adverts.recv())
            .await
            .expect("timed out waiting for a discovery event")
            .expect("discovery stopped")
    }

    async fn next_answer_is_fresh(adverts: &mut mpsc::UnboundedReceiver<Seen>) -> bool {
        loop {
            if let Seen::Resolved {
                addresses, fresh, ..
            } = next(adverts).await
            {
                assert_eq!(addresses, [PHONE]);
                return fresh;
            }
        }
    }

    #[tokio::test]
    async fn ttl_marks_fresh() {
        let (answer, mut adverts) = resolver(|_| Some(phone()));
        answer(4500);
        assert!(next_answer_is_fresh(&mut adverts).await);
        for (ttl, fresh) in [(1967, false), (4500, true), (4491, true), (4489, false)] {
            answer(ttl);
            assert_eq!(next_answer_is_fresh(&mut adverts).await, fresh, "TTL {ttl}");
        }
    }

    #[tokio::test]
    async fn failed_resolve_does_not_make_a_cached_answer_fresh() {
        let (answer, mut adverts) = resolver(|n| {
            Some(if n == 1 {
                Event::Resolved(None)
            } else {
                phone()
            })
        });
        answer(4500);
        assert!(matches!(next(&mut adverts).await, Seen::Announced(_)));
        answer(1967);
        assert!(!next_answer_is_fresh(&mut adverts).await);
    }

    #[tokio::test]
    async fn live_answer_replaces_a_resolve_that_never_completes() {
        // The second resolve starts from a stale cache entry while the iPhone is away.
        let (answer, mut adverts) = resolver(|resolve| (resolve != 2).then(phone));
        answer(4500);
        assert!(next_answer_is_fresh(&mut adverts).await);
        answer(1967);
        answer(4500);
        assert!(next_answer_is_fresh(&mut adverts).await);
    }

    #[tokio::test]
    async fn live_answer_and_goodbye_are_reported_without_a_resolve() {
        // No resolve completes.
        let (answer, mut adverts) = resolver(|_| None);
        answer(4500);
        assert!(matches!(next(&mut adverts).await, Seen::Announced(_)));
        answer(0);
        assert!(matches!(next(&mut adverts).await, Seen::Left(_)));
    }

    #[tokio::test]
    async fn repeated_live_answer_keeps_the_running_resolve() {
        // Only the first resolve completes, after the waking iPhone repeats its announcement.
        let (answer, mut adverts) = resolver(|resolve| (resolve == 1).then(phone));
        answer(4500);
        answer(4500);
        assert!(next_answer_is_fresh(&mut adverts).await);
    }
}
