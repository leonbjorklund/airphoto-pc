use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use idevice::pairing_file::PairingFile;
use serde::Serialize;
use serde::de::DeserializeOwned;
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::PCWSTR;

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Settings {
    pub folder: PathBuf,
    pub clipboard: bool,
    pub notifications: bool,
    pub copy_existing: bool,
    pub moving_from: Option<PathBuf>,
}

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Device {
    pub udid: String,
    pub name: String,
    pub cutoff: i64,
    pub trust_lost: bool,
    /// Only the fingerprint is saved for a pairing owned by Windows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_pairing: Option<String>,
}

fn pictures_dir() -> PathBuf {
    match unsafe { SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None) } {
        Ok(path) => unsafe {
            let dir = PathBuf::from(OsString::from_wide(path.as_wide()));
            CoTaskMemFree(Some(path.0 as _));
            dir
        },
        Err(_) => std::env::var_os("USERPROFILE")
            .map(|home| PathBuf::from(home).join("Pictures"))
            .unwrap_or_default(),
    }
}

pub fn load_settings(data_dir: &Path) -> io::Result<Settings> {
    if let Some(settings) = read_json(&data_dir.join("settings.json"))? {
        return Ok(settings);
    }
    let settings = Settings {
        folder: pictures_dir().join("iPhone"),
        clipboard: true,
        notifications: true,
        copy_existing: false,
        moving_from: None,
    };
    fs::create_dir_all(data_dir)?;
    save_settings(data_dir, &settings)?;
    Ok(settings)
}

pub fn save_settings(data_dir: &Path, s: &Settings) -> io::Result<()> {
    write_json(&data_dir.join("settings.json"), s)
}

pub fn load_device(data_dir: &Path) -> io::Result<Option<Device>> {
    read_json(&data_dir.join("device.json"))
}

pub fn save_device(data_dir: &Path, d: &Device) -> io::Result<()> {
    write_json(&data_dir.join("device.json"), d)
}

/// Remove the local selection before removing any app-owned credentials.
pub fn forget(data_dir: &Path) -> io::Result<()> {
    remove_saved(data_dir, "library.json")?;
    remove_saved(data_dir, "device.json")?;
    remove_pairing(data_dir)?;
    let mut settings = load_settings(data_dir)?;
    if settings.moving_from.take().is_some() {
        save_settings(data_dir, &settings)?;
    }
    Ok(())
}

pub fn remove_pairing(data_dir: &Path) -> io::Result<()> {
    remove_saved(data_dir, "pairing.plist")
}

fn remove_saved(data_dir: &Path, name: &str) -> io::Result<()> {
    if_present(fs::remove_file(data_dir.join(format!("{name}.new"))))?;
    if_present(fs::remove_file(data_dir.join(name)))?;
    Ok(())
}

pub fn load_pairing(data_dir: &Path) -> io::Result<Option<PairingFile>> {
    let path = data_dir.join("pairing.plist");
    let Some(bytes) = if_present(fs::read(&path))? else {
        return Ok(None);
    };
    PairingFile::from_bytes(&bytes)
        .map(Some)
        .map_err(|e| unreadable(&path, e))
}

pub fn save_pairing(data_dir: &Path, p: &PairingFile) -> io::Result<()> {
    let bytes = p.clone().serialize().map_err(io::Error::other)?;
    write_atomic(&data_dir.join("pairing.plist"), &bytes)
}

pub fn thumbnails_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("thumbnails")
}

pub fn thumbnail_path(data_dir: &Path, name: &str, v: &str) -> PathBuf {
    thumbnails_dir(data_dir).join(format!("{name}.{v}.jpg"))
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let new = PathBuf::from(new);
    let mut file = File::create(&new)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    move_file(&new, path, true)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let Some(bytes) = if_present(fs::read(path))? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| unreadable(path, e))
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec(value)?)
}

pub fn move_file(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    let flags = if replace {
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
    } else {
        MOVEFILE_WRITE_THROUGH
    };
    let from = wide(&verbatim(from)?);
    let to = wide(&verbatim(to)?);
    unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), flags) }.map_err(os_error)
}

/// Only the parent must exist to obtain a verbatim Windows path.
pub fn verbatim(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let parent = path.parent().unwrap_or(Path::new(""));
    Ok(parent.canonicalize()?.join(name))
}

pub fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Keeps the Win32 error code, so `raw_os_error` and `kind` work.
pub fn os_error(e: windows::core::Error) -> io::Error {
    let code = e.code().0 as u32;
    if code & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((code & 0xFFFF) as i32)
    } else {
        io::Error::other(e)
    }
}

pub fn if_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

fn unreadable(path: &Path, e: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {e}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_clears_orphaned_pairing_and_history() {
        let dir = std::env::temp_dir().join(format!("wps-store-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        for name in [
            "pairing.plist",
            "library.json",
            "pairing.plist.new",
            "device.json.new",
            "library.json.new",
        ] {
            fs::write(dir.join(name), b"orphaned").unwrap();
        }
        forget(&dir).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert!(dir.join("settings.json").is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_start_writes_defaults_and_a_broken_file_is_never_reset() {
        let dir = std::env::temp_dir()
            .join(format!("wps-store-{}", uuid::Uuid::new_v4()))
            .join("data");
        let settings = load_settings(&dir).unwrap();
        assert_eq!(
            read_json::<Settings>(&dir.join("settings.json")).unwrap(),
            Some(settings)
        );

        fs::write(dir.join("settings.json"), b"{\"folder\":").unwrap();
        let error = load_settings(&dir).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            fs::read(dir.join("settings.json")).unwrap(),
            b"{\"folder\":"
        );
        assert!(!dir.join("settings.json.new").exists());
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }
}
