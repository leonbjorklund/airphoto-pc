//! Optional setup for iPhones that already trust Apple's Windows service.
use std::path::PathBuf;
use std::sync::Arc;

use idevice::pairing_file::PairingFile;
use idevice::provider::UsbmuxdProvider;
use idevice::usbmuxd::UsbmuxdAddr;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::device::{self, DeviceError, Paired, Usb, Via};
use crate::discovery::{Address, Browse, Browser, Seen};
use crate::ui::Offer;

pub type WindowsDevices = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

// Listen and ListDevices can omit wireless phones. Only enumerate record names.
// Read the actual credentials through Apple's service, never from the files.
pub fn windows_devices() -> Vec<String> {
    let Some(root) = std::env::var_os("ProgramData") else {
        return Vec::new();
    };
    let Ok(files) = std::fs::read_dir(PathBuf::from(root).join("Apple").join("Lockdown")) else {
        return Vec::new();
    };
    files
        .flatten()
        .filter_map(|file| {
            let name = file.file_name();
            let id = name.to_str()?.strip_suffix(".plist")?;
            valid_udid(id).then(|| id.to_owned())
        })
        .collect()
}

fn valid_udid(id: &str) -> bool {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    match id.split_once('-') {
        Some((a, b)) => a.len() == 8 && b.len() == 16 && hex(a) && hex(b),
        None => id.len() == 40 && hex(id),
    }
}

/// Bind consent to both ends of this pairing, even when a replacement record reuses a host ID.
pub fn fingerprint(record: &PairingFile) -> String {
    let mut hash = Sha256::new();
    hash.update(&record.host_id);
    hash.update(&record.device_certificate);
    format!("{:x}", hash.finalize())
}

pub async fn restore(addr: &UsbmuxdAddr, udid: &str, expected: &str) -> Option<PairingFile> {
    device::windows_pairing(addr, udid)
        .await
        .ok()?
        .filter(|p| fingerprint(p) == expected)
}

pub struct Candidate {
    pub offer: Offer,
    pub udid: String,
    pub fingerprint: String,
    route: Route,
}

enum Route {
    Usb(UsbmuxdProvider),
    Wifi {
        address: Address,
        instance: String,
        _browse: Browse,
        seen: mpsc::UnboundedReceiver<Seen>,
    },
}

impl Candidate {
    fn new(udid: String, record: &PairingFile, name: String, route: Route) -> Self {
        let via = match route {
            Route::Usb(_) => Via::Usb,
            Route::Wifi { .. } => Via::WiFi,
        };
        Self {
            offer: Offer {
                name,
                via,
                token: uuid::Uuid::new_v4().to_string(),
                connecting: false,
            },
            udid,
            fingerprint: fingerprint(record),
            route,
        }
    }

    pub async fn usb(provider: &UsbmuxdProvider) -> Result<Option<Self>, DeviceError> {
        let Some(record) = device::windows_pairing(&provider.addr, &provider.udid).await? else {
            return Ok(None);
        };
        let Some((_, name)) = device::identify_usb(provider, &record).await? else {
            return Ok(None);
        };
        Ok(Some(Self::new(
            provider.udid.clone(),
            &record,
            name,
            Route::Usb(provider.clone()),
        )))
    }

    /// Keep a USB selection until that attachment leaves. Wi-Fi yields to a new USB device.
    pub fn current(&self, usb: &Usb, refused: &[u32]) -> bool {
        match &self.route {
            Route::Usb(provider) => usb
                .attached(&self.udid)
                .is_some_and(|d| d.device_id == provider.device_id),
            Route::Wifi { .. } => matches!(usb, Usb::Devices(devices)
                if devices.iter().all(|d| refused.contains(&d.device_id))),
        }
    }

    pub async fn left(&mut self) {
        let Route::Wifi {
            address,
            instance: current,
            seen,
            ..
        } = &mut self.route
        else {
            return std::future::pending().await;
        };
        while let Some(event) = seen.recv().await {
            match event {
                Seen::Left(name) if name == *current => return,
                Seen::Resolved {
                    instance,
                    advert,
                    fresh: true,
                } if instance == *current && !advert.addresses.contains(address) => {
                    return;
                }
                _ => {}
            }
        }
    }

    /// The phone, its address or the Windows record may have changed since discovery.
    pub async fn accept(&self, addr: &UsbmuxdAddr) -> Result<Paired, DeviceError> {
        let pairing = restore(addr, &self.udid, &self.fingerprint)
            .await
            .ok_or(DeviceError::TrustLost)?;
        let (mut lockdown, name) = match &self.route {
            Route::Wifi { address, .. } => device::identify(*address, &pairing, &self.udid).await?,
            Route::Usb(provider) => device::identify_usb(provider, &pairing)
                .await?
                .ok_or(DeviceError::TrustLost)?,
        };
        if name != self.offer.name {
            return Err(DeviceError::TrustLost);
        }
        if matches!(self.route, Route::Usb(_)) {
            device::ensure_wifi(&mut lockdown).await?;
        }
        Ok(device::finish_pairing(lockdown, pairing, name).await)
    }

    pub fn verified_wifi(&self) -> Option<(String, Address)> {
        match &self.route {
            Route::Wifi {
                instance, address, ..
            } => Some((instance.clone(), *address)),
            Route::Usb(_) => None,
        }
    }
}

pub async fn find(addr: UsbmuxdAddr, browser: Browser, devices: Vec<String>) -> Candidate {
    // Keep only host IDs while waiting. One browse covers all Windows pairings.
    let mut hosts = Vec::new();
    for udid in devices {
        if let Ok(Some(record)) = device::windows_pairing(&addr, &udid).await {
            hosts.push((udid, record.host_id));
        }
    }
    if hosts.is_empty() {
        return std::future::pending().await;
    }
    let Ok((browse, mut seen)) = browser() else {
        return std::future::pending().await;
    };
    while let Some(event) = seen.recv().await {
        // Windows can return only a cached address after a browse restart. The
        // live, authenticated identity check below decides whether to offer it.
        let Seen::Resolved {
            instance, advert, ..
        } = event
        else {
            continue;
        };
        // Never introduce an unrelated Windows host to a tagless advertisement.
        for (udid, host) in &hosts {
            if !advert.matches(host) {
                continue;
            }
            let Ok(Some(record)) = device::windows_pairing(&addr, udid).await else {
                continue;
            };
            if record.host_id == *host
                && let Some((address, name)) = identify(&record, udid, &advert.addresses).await
            {
                return Candidate::new(
                    udid.clone(),
                    &record,
                    name,
                    Route::Wifi {
                        address,
                        instance,
                        _browse: browse,
                        seen,
                    },
                );
            }
        }
    }
    std::future::pending().await
}

async fn identify(
    pairing: &PairingFile,
    udid: &str,
    addresses: &[Address],
) -> Option<(Address, String)> {
    let mut attempts = JoinSet::new();
    for &address in addresses {
        let (pairing, udid) = (pairing.clone(), udid.to_owned());
        attempts.spawn(async move {
            let (_, name) = device::identify(address, &pairing, &udid).await.ok()?;
            Some((address, name))
        });
    }
    while let Some(result) = attempts.join_next().await {
        if let Ok(Some(found)) = result {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_apple_device_identifiers_are_pairing_candidates() {
        assert!(valid_udid("00008110-00123456789ABCef"));
        assert!(valid_udid(&"a".repeat(40)));
        for id in [
            "SystemConfiguration",
            "00008110-00123456789ABCe",
            "00008110-00123456789ABCeg",
            "../00000-00123456789ABCef",
        ] {
            assert!(!valid_udid(id));
        }
    }
}
