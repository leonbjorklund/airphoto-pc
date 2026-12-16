use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::mem::offset_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use idevice::IdeviceError;
use idevice::afc::AfcClient;
use idevice::afc::errors::AfcError;
use idevice::afc::opcode::AfcFopenMode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_LOCK_VIOLATION, ERROR_NOT_SAME_DEVICE, ERROR_SHARING_VIOLATION,
    GENERIC_READ, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO,
    FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_INFO_BY_HANDLE_CLASS,
    FILE_RENAME_INFO, FILE_SHARE_READ, FILE_WRITE_ATTRIBUTES, FileBasicInfo, FileDispositionInfo,
    FileRenameInfo, FindClose, FindFirstFileW, GetDiskFreeSpaceExW, SetFileInformationByHandle,
    WIN32_FIND_DATAW,
};
use windows::core::PCWSTR;

use crate::log::Log;
use crate::{heif, shell, store};

const DCIM: &str = "/DCIM";
const THUMBNAILS: &str = "/PhotoData/Thumbnails/V2";
const DEADLINE: Duration = Duration::from_secs(15);
const RECENT_SECS: i64 = 30 * 60;
const CHUNK: u64 = 512 * 1024;
const SPARE_BYTES: u64 = 64 * 1024 * 1024;
const SAVE_EVERY: Duration = Duration::from_secs(30);
/// Check every camera folder once per 60 idle checks, roughly every 30 seconds.
const FULL_EVERY: u32 = 60;
/// The iPhone can finish saving a photo several minutes after taking it.
/// Windows reads the date taken in the PC's time zone.
/// A gap beyond this limit means another time zone, since nearly all differ by 30 minutes or more,
/// or a photo saved from elsewhere.
const DATE_TAKEN_SLACK: Duration = Duration::from_secs(20 * 60);
/// Three thumbnails plus the photo behind the folder tile.
pub const NEWEST: usize = 4;
const PICTURES: [&str; 10] = [
    "jpg", "jpeg", "heic", "heif", "png", "gif", "dng", "tif", "tiff", "webp",
];
const VIDEOS: [&str; 3] = ["mov", "mp4", "m4v"];
const DEVICES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    dcim_mtime: i64,
    folders: BTreeMap<String, Folder>,
    /// Base folder for the records' `saved` names.
    folder: PathBuf,
    /// Whether the scan already cleared `skip:"cutoff"` records for "Sync previous photos".
    copy_existing: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Folder {
    mtime: i64,
    files: BTreeMap<String, Record>,
    /// Source versions the JPEG decoder rejected. Retry when the file changes or the app restarts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    invalid_heif: BTreeMap<String, (u64, i64)>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Record {
    Skip { skip: Skip },
    Copied(Copied),
}

impl Record {
    const DELETED: Self = Self::Skip {
        skip: Skip::Deleted,
    };

    fn keep_when_absent(&self) -> bool {
        matches!(
            self,
            Self::Copied(_)
                | Self::Skip {
                    skip: Skip::Deleted
                }
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Skip {
    Cutoff,
    First,
    Deleted,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Copied {
    size: u64,
    mtime: i64,
    saved: String,
    /// Converted JPEGs have a different size on disk than the file on the iPhone.
    #[serde(skip_serializing_if = "Option::is_none")]
    saved_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    copied_at: Option<i64>,
    /// The earlier version's capture time, else the date taken when it is near the iPhone time.
    #[serde(skip_serializing_if = "Option::is_none")]
    taken: Option<i64>,
}

impl Copied {
    fn capture_time(&self) -> i64 {
        self.taken.unwrap_or(self.mtime)
    }

    fn saved_size(&self) -> u64 {
        self.saved_size.unwrap_or(self.size)
    }
}

pub struct Library {
    stored: Stored,
    next_invalid_heif: usize,
    subfolders: Option<Vec<String>>,
    pending: bool,
    checks: u32,
    /// Limit the next scan to the folders that changed during a quick check.
    changed: Option<Vec<String>>,
    dirty: bool,
    recovered: Option<PathBuf>,
    last_save: Instant,
    /// Destination, required free bytes and last error for a blocked copy.
    blocked: Option<(PathBuf, u64, String)>,
    thumbnailed: Vec<Newest>,
    data_dir: PathBuf,
}

pub struct ScanOptions<'a> {
    pub folder: &'a Path,
    pub cutoff: i64,
    pub copy_existing: bool,
    pub native_heic: bool,
    /// Only quitting interrupts a download mid-file.
    pub quit: &'a (dyn Fn() -> bool + Sync),
}

pub enum Progress {
    /// Checking for photos taken at or before the cutoff.
    Checking,
    /// One-based index and total for photos at or before the cutoff.
    Existing(usize, usize),
    /// `pending` means older photos still need a retry.
    PreviousScanEnded { pending: bool },
    /// Saving a photo taken after the cutoff.
    New { previous_pending: bool },
    /// A converted photo is ready to open even if the scan is still downloading.
    Jpeg {
        path: PathBuf,
        v: String,
        taken: i64,
    },
}

#[derive(Debug)]
pub enum SyncError {
    Phone(IdeviceError),
    Folder(io::Error),
    Stopped,
}

impl From<IdeviceError> for SyncError {
    fn from(e: IdeviceError) -> Self {
        SyncError::Phone(e)
    }
}

impl From<io::Error> for SyncError {
    fn from(e: io::Error) -> Self {
        SyncError::Folder(e)
    }
}

#[derive(PartialEq)]
pub struct Newest {
    pub name: String,
    pub v: String,
    pub taken: i128,
    pub path: PathBuf,
    /// iPhone path used for thumbnails. A first version uses the final version's path.
    iphone: Option<String>,
    /// Without a copy record, the name and size must match before using the iPhone thumbnail.
    size: Option<u64>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Ordinary,
    First,
    Final,
    Revision,
}

struct Candidate {
    folder: String,
    name: String,
    size: u64,
    mtime: i64,
    kind: Kind,
}

struct Conversion<'a> {
    photo: &'a Candidate,
    // Keep the downloaded input until the JPEG has been published.
    task: tokio::task::JoinHandle<io::Result<(Partial, Partial)>>,
}

impl Library {
    pub fn load(data_dir: &Path) -> io::Result<Library> {
        let mut stored: Stored =
            store::read_json(&data_dir.join("library.json"))?.unwrap_or_default();
        for folder in stored.folders.values_mut() {
            // Keep the names so a failed revision can be retried as well as a new photo.
            folder
                .invalid_heif
                .values_mut()
                .for_each(|version| *version = (0, 0));
        }
        Ok(Library {
            stored,
            next_invalid_heif: 0,
            subfolders: None,
            pending: false,
            checks: 0,
            changed: None,
            dirty: false,
            recovered: None,
            last_save: Instant::now(),
            blocked: None,
            thumbnailed: Vec::new(),
            data_dir: data_dir.to_owned(),
        })
    }

    /// The last scan left a photo waiting, so the next idle check starts another scan.
    pub fn pending(&self) -> bool {
        self.pending
    }

    pub async fn quick_check(
        &mut self,
        afc: &mut AfcClient,
        log: &Log,
    ) -> Result<bool, IdeviceError> {
        let phone = &mut Phone { afc, requests: 0 };
        self.checks += 1;
        self.changed = None;
        let change = 'check: {
            if let Some((folder, size, error)) = self.blocked.clone() {
                match self.check_folder(&folder, size) {
                    Err(e) if e.to_string() == error => break 'check None,
                    _ => break 'check Some("pending"),
                }
            }
            if self.pending {
                break 'check Some("pending");
            }
            let dcim = match phone.stat(DCIM).await? {
                Probe::Found(s) => s.mtime,
                Probe::Gone => 0,
                Probe::Pending => break 'check Some("dcim"),
            };
            if dcim != self.stored.dcim_mtime {
                break 'check Some("dcim");
            }
            // A new photo can appear in any camera folder without changing DCIM's timestamp.
            // Check two active folders so an edit elsewhere doesn't displace the camera folder.
            let full = self.checks.is_multiple_of(FULL_EVERY);
            let mut folders: Vec<_> = self
                .stored
                .folders
                .iter()
                .filter(|(_, f)| f.mtime != 0)
                .map(|(key, f)| (f.mtime, key))
                .collect();
            if !full {
                folders.sort_unstable_by(|a, b| b.cmp(a));
                folders.truncate(2);
            }
            let mut changed = Vec::new();
            for (mtime, key) in folders {
                if !matches!(phone.stat(key).await?, Probe::Found(s) if s.mtime == mtime) {
                    if full {
                        break 'check Some("folder");
                    }
                    changed.push(key.clone());
                }
            }
            if !changed.is_empty() {
                self.changed = Some(changed);
                break 'check Some("folder");
            }
            // Keep the two-second cadence for revisions to files we already found.
            if !self.checks.is_multiple_of(4) {
                break 'check None;
            }
            let mut versions = self.recent(4, unix_now());
            // Check one damaged file per tick so a batch of them cannot delay discovery.
            let invalid_count: usize = self
                .stored
                .folders
                .values()
                .map(|f| f.invalid_heif.len())
                .sum();
            if invalid_count > 0 {
                let index = self.next_invalid_heif % invalid_count;
                versions.extend(self.invalid_versions().nth(index));
                self.next_invalid_heif = index + 1;
            }
            for (key, name, size, mtime) in versions {
                match phone.stat(&format!("{key}/{name}")).await? {
                    Probe::Found(s) if (s.size, s.mtime) == (size, mtime) => {}
                    Probe::Gone => {}
                    _ => break 'check Some("recent"),
                }
            }
            None
        };
        if let Some(change) = change {
            log.event(&format!("tick change={change}"));
        }
        Ok(change.is_some())
    }

    /// Reports each published photo's path and capture time, including copies before a stop.
    pub async fn scan(
        &mut self,
        afc: &mut AfcClient,
        o: &ScanOptions<'_>,
        progress: &mut (dyn FnMut(Progress) + Send),
        stop: &(dyn Fn() -> bool + Sync),
        log: &Log,
        new_photos: &mut Vec<(PathBuf, i64)>,
    ) -> Result<(), SyncError> {
        let mut phone = Phone { afc, requests: 0 };
        let mut pass = Pass {
            cutoff: o.cutoff,
            ..Pass::default()
        };
        let mut result = self
            .sync(&mut phone, &mut pass, o, progress, stop, log)
            .await;
        if result.is_ok() {
            if o.copy_existing {
                progress(Progress::PreviousScanEnded {
                    pending: pass.previous_pending,
                });
            }
            result = self.thumbnails(&mut phone, o, log).await;
        }
        self.pending = !pass.waiting.is_empty() || result.is_err();
        if let Err(SyncError::Folder(e)) = &result {
            self.blocked = Some((o.folder.to_owned(), pass.needed, e.to_string()));
        }
        if let Err(e) = self.checkpoint() {
            log.event(&format!("error {e}"));
        }
        log.event(&format!(
            "scan end copied={} pending={} requests={}",
            pass.copied, pass.pending, phone.requests
        ));
        new_photos.append(&mut pass.new_photos);
        result?;
        pass.conversion_error
            .map_or(Ok(()), |error| Err(error.into()))
    }

    async fn sync(
        &mut self,
        phone: &mut Phone<'_>,
        pass: &mut Pass,
        o: &ScanOptions<'_>,
        progress: &mut (dyn FnMut(Progress) + Send),
        stop: &(dyn Fn() -> bool + Sync),
        log: &Log,
    ) -> Result<(), SyncError> {
        if let Some((_, size, _)) = self.blocked {
            pass.needed = size;
            self.check_folder(o.folder, size)?;
            self.blocked = None;
        }
        let changed = self.changed.take();
        self.select_folder(None, o.folder);
        self.expire(unix_now());
        if o.copy_existing && !self.stored.copy_existing {
            for folder in self.stored.folders.values_mut() {
                folder.mtime = 0;
                folder
                    .files
                    .retain(|_, r| !matches!(r, Record::Skip { skip: Skip::Cutoff }));
            }
        }
        self.dirty |= self.stored.copy_existing != o.copy_existing;
        self.stored.copy_existing = o.copy_existing;
        let dcim = phone.stat(DCIM).await?;
        if let Probe::Pending = dcim {
            pass.wait(DCIM, None);
            return Ok(());
        }
        let dcim_mtime = if let Probe::Found(s) = &dcim {
            s.mtime
        } else {
            0
        };
        let relist = self.subfolders.is_none() || dcim_mtime != self.stored.dcim_mtime;
        if relist {
            let names = match dcim {
                Probe::Found(_) => match phone.list(DCIM).await? {
                    Some(names) => names,
                    None => {
                        pass.wait(DCIM, None);
                        return Ok(());
                    }
                },
                _ => Vec::new(),
            };
            let present: Vec<String> = names.iter().map(|n| format!("{DCIM}/{n}")).collect();
            self.stored.folders.retain(|key, folder| {
                if present.contains(key) {
                    return true;
                }
                folder.mtime = 0;
                folder.files.retain(|_, r| r.keep_when_absent());
                !folder.files.is_empty()
            });
            self.stored.dcim_mtime = dcim_mtime;
            self.subfolders = Some(present);
            self.dirty = true;
        }

        let first_scan = self.stored.folders.is_empty() && !o.copy_existing;
        let mut listed = Vec::new();
        let keys = match changed {
            Some(keys) if !relist => keys,
            _ => self.subfolders.clone().unwrap_or_default(),
        };
        for key in keys {
            let s = match phone.stat(&key).await? {
                Probe::Found(s) => s,
                Probe::Gone => continue,
                Probe::Pending => {
                    pass.wait(&key, None);
                    continue;
                }
            };
            match self.stored.folders.get(&key) {
                _ if !s.dir => continue,
                Some(f) if f.mtime == s.mtime && f.invalid_heif.is_empty() => continue,
                None if !o.copy_existing && s.mtime <= o.cutoff => {
                    self.stored.folders.entry(key).or_default().mtime = s.mtime;
                    self.dirty = true;
                    continue;
                }
                _ => {}
            }
            let Some(names) = phone.list(&key).await? else {
                pass.wait(&key, None);
                continue;
            };
            self.classify(phone, pass, &key, &names, o, progress, stop)
                .await?;
            listed.push((key, s.mtime));
        }

        // Cache old names in the newest folder so the first new photo skips per-file checks.
        if first_scan && listed.is_empty()
            && let Some((key, folder)) = self.stored.folders.iter_mut().max_by_key(|(_, f)| f.mtime)
            && let Some(names) = phone.list(key).await?
            // A photo taken during the listing must go through the normal scan.
            && matches!(phone.stat(key).await?, Probe::Found(s) if s.mtime == folder.mtime)
        {
            for name in names.into_iter().filter(|n| is_photo(n)) {
                folder
                    .files
                    .insert(name, Record::Skip { skip: Skip::Cutoff });
            }
        }

        for (key, name, size, mtime) in self.recent(16, unix_now()) {
            match phone.stat(&format!("{key}/{name}")).await? {
                Probe::Found(s) if s.file && s.size == 0 => pass.wait(&key, Some(s.mtime)),
                Probe::Found(s) if s.file && (s.size, s.mtime) != (size, mtime) => {
                    pass.work.push(Candidate {
                        folder: key,
                        name,
                        size: s.size,
                        mtime: s.mtime,
                        kind: Kind::Revision,
                    });
                }
                Probe::Pending => pass.wait(&key, Some(mtime)),
                _ => {}
            }
        }

        let mut work = std::mem::take(&mut pass.work);
        work.sort_by_key(|c| c.mtime);
        let existing = work.partition_point(|c| c.mtime <= o.cutoff);
        // Keep the counter across reconnects. A revision in this scan counts only once.
        let already_saved = if existing == 0 {
            0
        } else {
            let saved = self
                .copied_records()
                .filter(|(.., c)| c.mtime <= o.cutoff)
                .count();
            let revisited = work[..existing]
                .iter()
                .filter(|c| self.previous(c).is_some_and(|p| p.mtime <= o.cutoff))
                .count();
            saved.saturating_sub(revisited)
        };
        let mut converting = None;
        let transfers = async {
            for (i, c) in work.iter().enumerate() {
                if stop() {
                    return Err(SyncError::Stopped);
                }
                if self.dirty && self.last_save.elapsed() >= SAVE_EVERY {
                    let _ = self.checkpoint();
                }
                if i < existing {
                    progress(Progress::Existing(
                        already_saved + i + 1,
                        already_saved + existing,
                    ));
                } else if matches!(c.kind, Kind::Ordinary | Kind::First) {
                    progress(Progress::New {
                        previous_pending: pass.previous_pending,
                    });
                }
                pass.needed = c.size;
                self.prepare(o.folder, c.size)?;
                // A revision keeps its saved format even if the Windows codec changed.
                let make_jpeg = match c.kind {
                    Kind::Revision | Kind::Final => {
                        let Some(record) = self.previous(c) else {
                            continue;
                        };
                        let path = o.folder.join(&record.saved);
                        match hold(&path)? {
                            Held::Missing => {
                                self.missing(c);
                                continue;
                            }
                            Held::Locked => {
                                pass.wait(&c.folder, Some(c.mtime));
                                continue;
                            }
                            Held::File(_) => {}
                        }
                        is_converted_jpeg(&c.name, &record.saved)
                    }
                    _ => !o.native_heic && is_heif(&c.name),
                };
                let (saved, downloaded) = tokio::join!(
                    self.finish_jpeg(converting.take(), o.folder, pass, log, progress),
                    phone.download(o, c),
                );
                saved?;
                match downloaded? {
                    Probe::Found(source) if make_jpeg => {
                        let folder = o.folder.to_owned();
                        converting = Some(Conversion {
                            photo: c,
                            task: tokio::task::spawn_blocking(move || {
                                let mut jpeg = Partial::create(&folder)?;
                                heif::convert(&source.path, &jpeg.path)?;
                                jpeg.size = jpeg.file.metadata()?.len();
                                jpeg.sha256 = digest(&jpeg.file)?;
                                jpeg.file.sync_all()?;
                                Ok((source, jpeg))
                            }),
                        });
                    }
                    Probe::Found(source) => {
                        self.save_photo(o.folder, c, source, extension(&c.name), pass, log)?;
                    }
                    Probe::Pending => pass.wait(&c.folder, Some(c.mtime)),
                    Probe::Gone => {}
                }
            }
            Ok(())
        }
        .await;
        let saved = self
            .finish_jpeg(converting, o.folder, pass, log, progress)
            .await;
        transfers?;
        saved?;

        for (key, mtime) in listed {
            if !pass.waiting.contains(&key) {
                self.stored.folders.entry(key).or_default().mtime = mtime;
                self.dirty = true;
            }
        }
        Ok(())
    }

    async fn classify(
        &mut self,
        phone: &mut Phone<'_>,
        pass: &mut Pass,
        key: &str,
        names: &[String],
        o: &ScanOptions<'_>,
        progress: &mut (dyn FnMut(Progress) + Send),
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), SyncError> {
        let listed: HashSet<&str> = names.iter().map(String::as_str).collect();
        let mut skips = Vec::new();
        for name in names {
            let rejected = self
                .stored
                .folders
                .get(key)
                .and_then(|f| f.invalid_heif.get(name));
            if !is_photo(name) || (self.record(key, name).is_some() && rejected.is_none()) {
                continue;
            }
            if let Some(final_name) = final_name(name).as_deref()
                && (listed.contains(final_name) || self.record(key, final_name).is_some())
            {
                skips.push((name.clone(), Skip::First));
                continue;
            }
            if stop() {
                return Err(SyncError::Stopped);
            }
            let s = match phone.stat(&format!("{key}/{name}")).await? {
                Probe::Found(s) => s,
                Probe::Gone => continue,
                Probe::Pending => {
                    pass.wait(key, None);
                    continue;
                }
            };
            if !s.file {
                continue;
            }
            if s.size == 0 {
                pass.wait(key, Some(s.mtime));
                continue;
            }
            let kind = self.kind(key, name);
            if !o.copy_existing
                && s.mtime <= o.cutoff
                && matches!(kind, Kind::Ordinary | Kind::First)
            {
                skips.push((name.clone(), Skip::Cutoff));
                continue;
            }
            if rejected == Some(&(s.size, s.mtime)) {
                continue;
            }
            if s.mtime <= o.cutoff && !pass.checking {
                pass.checking = true;
                progress(Progress::Checking);
            }
            pass.work.push(Candidate {
                folder: key.to_owned(),
                name: name.clone(),
                size: s.size,
                mtime: s.mtime,
                kind,
            });
        }
        let folder = self.stored.folders.entry(key.to_owned()).or_default();
        let before_invalid = folder.invalid_heif.len();
        folder.invalid_heif.retain(|name, _| {
            listed.contains(name.as_str()) && !skips.iter().any(|(skip, _)| skip == name)
        });
        self.dirty |= before_invalid != folder.invalid_heif.len();
        let before = folder.files.len();
        folder
            .files
            .retain(|name, r| r.keep_when_absent() || listed.contains(name.as_str()));
        self.dirty |= !skips.is_empty() || folder.files.len() != before;
        for (name, skip) in skips {
            folder.files.insert(name, Record::Skip { skip });
        }
        Ok(())
    }

    fn kind(&self, key: &str, name: &str) -> Kind {
        if self.copied(key, name).is_some() {
            Kind::Revision
        } else if final_name(name).is_some() {
            Kind::First
        } else if first_name(name)
            .and_then(|f| self.copied(key, &f))
            .is_some_and(|c| c.sha256.is_some())
        {
            Kind::Final
        } else {
            Kind::Ordinary
        }
    }

    fn check_folder(&mut self, folder: &Path, size: u64) -> io::Result<()> {
        self.prepare(folder, size)?;
        Partial::create(folder).map(drop)
    }

    fn prepare(&mut self, folder: &Path, size: u64) -> io::Result<()> {
        fs::create_dir_all(folder)?;
        if self.recovered.as_deref() != Some(folder) {
            recover_partials(folder)?;
            self.recovered = Some(folder.to_owned());
        }
        let mut free = 0;
        let path = store::wide(&folder.canonicalize()?.join(""));
        unsafe { GetDiskFreeSpaceExW(PCWSTR(path.as_ptr()), Some(&raw mut free), None, None) }
            .map_err(store::os_error)?;
        if free < size + SPARE_BYTES {
            return Err(io::Error::other(
                "Not enough free space in the photo folder",
            ));
        }
        Ok(())
    }

    async fn finish_jpeg(
        &mut self,
        conversion: Option<Conversion<'_>>,
        folder: &Path,
        pass: &mut Pass,
        log: &Log,
        progress: &mut (dyn FnMut(Progress) + Send),
    ) -> io::Result<()> {
        let Some(Conversion { photo, task }) = conversion else {
            return Ok(());
        };
        match task.await.map_err(io::Error::other)? {
            Ok((_source, jpeg)) => {
                if let Some(saved) = self.save_photo(folder, photo, jpeg, "jpg", pass, log)? {
                    let record = self.copied(&photo.folder, &photo.name).unwrap();
                    let path = folder.join(&saved);
                    if let Ok(modified) = fs::metadata(&path).and_then(|m| m.modified()) {
                        let time = modified
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_nanos();
                        progress(Progress::Jpeg {
                            path,
                            v: thumb_version(&saved, time, Some((&photo.name, record))),
                            taken: record.capture_time(),
                        });
                    }
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                self.stored
                    .folders
                    .entry(photo.folder.clone())
                    .or_default()
                    .invalid_heif
                    .insert(photo.name.clone(), (photo.size, photo.mtime));
                self.dirty = true;
                let message = format!("Can't convert {}: {error}", photo.name);
                log.event(&format!("error {message}"));
                pass.conversion_error
                    .get_or_insert_with(|| io::Error::new(error.kind(), message));
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn previous(&self, c: &Candidate) -> Option<&Copied> {
        match c.kind {
            Kind::Final => self.copied(&c.folder, &first_name(&c.name)?),
            Kind::Revision => self.copied(&c.folder, &c.name),
            _ => None,
        }
    }

    fn save_photo(
        &mut self,
        folder: &Path,
        c: &Candidate,
        tmp: Partial,
        ext: &str,
        pass: &mut Pass,
        log: &Log,
    ) -> io::Result<Option<String>> {
        let saved = if let Some(record) = self.previous(c) {
            let path = folder.join(&record.saved);
            let held = match hold(&path)? {
                Held::Missing => {
                    self.missing(c);
                    return Ok(None);
                }
                Held::Locked => {
                    pass.wait(&c.folder, Some(c.mtime));
                    return Ok(None);
                }
                Held::File(file) => file,
            };
            let unchanged = held.metadata()?.is_file() && Some(digest(&held)?) == record.sha256;
            let previous = record.saved.clone();
            drop(held);
            if unchanged {
                match tmp.publish(&path, true) {
                    Ok(()) => {
                        self.record_copy(c, &tmp, &previous);
                        log.event(&format!("replaced {previous}"));
                        previous
                    }
                    Err(_) if exists(&path) => self.place(folder, c, &tmp, ext)?,
                    Err(error) => return Err(error),
                }
            } else {
                let saved = self.place(folder, c, &tmp, ext)?;
                log.event(&format!("kept-edit {previous} -> {saved}"));
                saved
            }
        } else {
            let saved = self.place(folder, c, &tmp, ext)?;
            let path = folder.join(&saved);
            // Windows reads the date taken only after the download's write handle closes.
            drop(tmp);
            let taken = shell::date_taken(&path)
                .filter(|taken| taken.abs_diff(c.mtime) <= DATE_TAKEN_SLACK.as_nanos() as u64);
            if let Some(Record::Copied(record)) = self
                .stored
                .folders
                .get_mut(&c.folder)
                .and_then(|folder| folder.files.get_mut(&c.name))
            {
                record.taken = taken;
            }
            pass.new_photos.push((path, taken.unwrap_or(c.mtime)));
            saved
        };
        pass.copied += 1;
        log_copy(log, c, &saved);
        if matches!(c.kind, Kind::Final | Kind::Revision) {
            self.checkpoint()?;
        }
        Ok(Some(saved))
    }

    /// Respect local deletions when a later iPhone version arrives.
    fn missing(&mut self, c: &Candidate) {
        let folder = self.stored.folders.entry(c.folder.clone()).or_default();
        folder.invalid_heif.remove(&c.name);
        let files = &mut folder.files;
        if let (Kind::Revision, Some(Record::Copied(record))) = (c.kind, files.get_mut(&c.name)) {
            (record.size, record.mtime) = (c.size, c.mtime);
        } else {
            files.insert(c.name.clone(), Record::DELETED);
        }
        self.dirty = true;
    }

    fn record_copy(&mut self, c: &Candidate, tmp: &Partial, saved: &str) {
        let taken = self.previous(c).map(Copied::capture_time);
        let record = Copied {
            size: c.size,
            saved_size: (tmp.size != c.size).then_some(tmp.size),
            mtime: c.mtime,
            saved: saved.to_owned(),
            sha256: Some(tmp.sha256.clone()),
            copied_at: (c.kind != Kind::First).then(unix_now),
            taken,
        };
        self.insert_copy(&c.folder, &c.name, record);
    }

    fn insert_copy(&mut self, key: &str, name: &str, record: Copied) {
        let folder = self.stored.folders.entry(key.to_owned()).or_default();
        folder.invalid_heif.remove(name);
        let files = &mut folder.files;
        if let Some(first) = first_name(name) {
            files.remove(&first);
        }
        files.insert(name.to_owned(), Record::Copied(record));
        self.dirty = true;
    }

    /// Reuse the family's saved stem or reserve the first free numbered stem.
    fn place(
        &mut self,
        folder: &Path,
        c: &Candidate,
        tmp: &Partial,
        ext: &str,
    ) -> io::Result<String> {
        let (key, family) = (&c.folder, family(&c.name));
        let own = self.family_stem(key, family);
        let base = safe(family);
        let stems = (1..=u32::MAX).map(|n| numbered(&base, n));
        for stem in own.clone().into_iter().chain(stems) {
            let ours = own.as_deref() == Some(stem.as_str());
            if !ours && self.used_by_other(&stem, key, family) {
                continue;
            }
            let saved = format!("{stem}.{ext}");
            let target = folder.join(&saved);
            if !exists(&target)
                && (ours || !stem_taken(folder, &stem)?)
                && !self
                    .copied_records()
                    .any(|(.., c)| c.saved.eq_ignore_ascii_case(&saved))
            {
                match tmp.publish(&target, false) {
                    Ok(()) => {
                        self.record_copy(c, tmp, &saved);
                        return Ok(saved);
                    }
                    Err(e) if !exists(&target) => return Err(e),
                    Err(_) => {}
                }
            }
        }
        Err(io::Error::other("No free file name in the photo folder"))
    }

    pub fn has_copied(&self) -> bool {
        self.copied_records().next().is_some()
    }

    /// Copied photos in `folder` taken at or before `cutoff`.
    pub fn existing(&self, folder: &Path, cutoff: i64) -> Vec<PathBuf> {
        self.copied_records()
            .filter(|(.., c)| c.mtime <= cutoff)
            .map(|(.., c)| folder.join(&c.saved))
            .filter(|path| exists(path))
            .collect()
    }

    /// Returns how many files are gone. Their camera folders are rescanned on the next pass.
    pub fn forget(&mut self, folder: &Path, removed: &[PathBuf]) -> usize {
        let gone: HashSet<&Path> = removed
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| !exists(path))
            .collect();
        for camera in self.stored.folders.values_mut() {
            let before = camera.files.len();
            camera.files.retain(|_, r| {
                !matches!(r, Record::Copied(c) if gone.contains(folder.join(&c.saved).as_path()))
            });
            if camera.files.len() != before {
                camera.mtime = 0;
                self.dirty = true;
            }
        }
        gone.len()
    }

    /// Keep the iPhone names we've seen, but leave the copies in the old photo folder.
    pub fn select_folder(&mut self, from: Option<&Path>, to: &Path) {
        let from = from.unwrap_or(&self.stored.folder);
        if from == to {
            return;
        }
        for folder in self.stored.folders.values_mut() {
            folder.invalid_heif.clear();
            for record in folder.files.values_mut() {
                if matches!(record, Record::Copied(_)) {
                    *record = Record::DELETED;
                }
            }
        }
        self.stored.folder = to.to_owned();
        self.dirty = true;
    }

    /// Ranks by capture time, or file modification time for untracked photos.
    /// A Live Photo's picture takes precedence over its movie.
    pub fn newest(&self, folder: &Path) -> Vec<Newest> {
        let copied: HashMap<_, _> = self
            .copied_records()
            .map(|(key, name, c)| (c.saved.as_str(), (key, name, c)))
            .collect();
        let mut photos = Vec::new();
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let record = copied.get(name.as_str());
            // Windows lists each file with its metadata, so this opens no file.
            if is_photo(&name)
                && let Ok(metadata) = entry.metadata()
                && metadata.is_file()
                && let Ok(modified) = metadata.modified()
                && let Ok(modified) = modified.duration_since(UNIX_EPOCH)
            {
                let modified = modified.as_nanos();
                let taken = record.map(|&(.., c)| c.capture_time().into());
                let size = metadata.len();
                photos.push((taken.unwrap_or(modified as i128), name, modified, size));
            }
        }
        photos.sort_unstable_by(|a, b| b.cmp(a));
        let pictured: HashSet<&str> = photos
            .iter()
            .filter(|(_, name, ..)| is_picture(extension(name)))
            .map(|(_, name, ..)| stem(name))
            .collect();
        photos
            .iter()
            .filter(|(_, name, ..)| is_picture(extension(name)) || !pictured.contains(stem(name)))
            .take(NEWEST)
            .map(|(taken, saved, modified, size)| {
                let record = copied.get(saved.as_str());
                Newest {
                    size: record.is_none().then_some(*size),
                    name: saved.clone(),
                    v: thumb_version(saved, *modified, record.map(|&(_, name, c)| (name, c))),
                    path: folder.join(saved),
                    taken: *taken,
                    iphone: record
                        .map(|(key, name, _)| {
                            format!("{key}/{}", final_name(name).as_deref().unwrap_or(name))
                        })
                        .or_else(|| {
                            let (key, _) = self.stored.folders.iter().find(|(_, folder)| {
                                matches!(folder.files.get(saved), Some(Record::Skip { .. }))
                            })?;
                            Some(format!("{key}/{saved}"))
                        }),
                }
            })
            .collect()
    }

    pub fn thumbnailed(&self) -> &[Newest] {
        &self.thumbnailed
    }

    /// Caches iPhone previews for the newest photos when Windows has no thumbnail.
    async fn thumbnails(
        &mut self,
        phone: &mut Phone<'_>,
        o: &ScanOptions<'_>,
        log: &Log,
    ) -> Result<(), SyncError> {
        let newest = self.newest(o.folder);
        if newest == self.thumbnailed {
            return Ok(());
        }
        let dir = store::thumbnails_dir(&self.data_dir);
        let mut keep = HashSet::new();
        for newest in &newest {
            let target = store::thumbnail_path(&self.data_dir, &newest.name, &newest.v);
            keep.insert(target.clone());
            let Some(iphone) = &newest.iphone else {
                continue;
            };
            if exists(&target) {
                continue;
            }
            let photo = newest.path.clone();
            let windows =
                tokio::task::spawn_blocking(move || shell::shell_image_bmp(&photo).is_some());
            // Only a "no thumbnail" answer within the deadline leads to a fetch.
            if !matches!(tokio::time::timeout(DEADLINE, windows).await, Ok(Ok(false))) {
                continue;
            }
            if let Some(size) = newest.size
                && !matches!(phone.stat(iphone).await?, Probe::Found(s) if s.size == size)
            {
                continue;
            }
            let path = format!("{THUMBNAILS}{iphone}/5005.JPG");
            let stored = match phone.small_file(&path).await {
                Ok(Some(jpeg)) => {
                    fs::create_dir_all(&dir).and_then(|()| store::write_atomic(&target, &jpeg))
                }
                Ok(None) => Ok(()),
                // The iPhone refused this one file, and the session still works.
                Err(e @ IdeviceError::Afc(_)) => Err(io::Error::other(e)),
                Err(e) => return Err(e.into()),
            };
            if let Err(e) = stored {
                log.event(&format!("error {e}"));
            }
        }
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if !keep.contains(&path) {
                let _ = fs::remove_file(path);
            }
        }
        self.thumbnailed = newest;
        Ok(())
    }

    pub fn move_photos(
        &mut self,
        from: &Path,
        to: &Path,
        progress: &mut dyn FnMut(usize, usize),
        log: &Log,
    ) -> io::Result<()> {
        // Keep the move pending while the drive holding the photos is offline.
        fs::metadata(from)?;
        recover_partials(from)?;
        fs::create_dir_all(to)?;
        recover_partials(to)?;
        let mut families: BTreeMap<(String, String), Vec<(String, Copied)>> = BTreeMap::new();
        let mut missing = Vec::new();
        for (key, name, c) in self.copied_records().filter(|_| from != to) {
            let source = store::if_present(fs::symlink_metadata(from.join(&c.saved)))?;
            if source.is_some_and(|m| m.is_file() && m.len() == c.saved_size()) {
                families
                    .entry((key.to_owned(), family(name).to_owned()))
                    .or_default()
                    .push((name.to_owned(), c.clone()));
            } else {
                missing.push((key.to_owned(), name.to_owned()));
            }
        }
        // A missing source never establishes ownership of a namesake at the destination.
        for (key, name) in missing {
            let files = &mut self.stored.folders.get_mut(&key).unwrap().files;
            if let Some(final_name) = final_name(&name) {
                files.entry(final_name).or_insert(Record::DELETED);
            }
            files.insert(name, Record::DELETED);
            self.dirty = true;
        }
        let total = families.values().map(Vec::len).sum();
        let result = self.move_families(from, to, families, total, progress);
        if result.is_ok() {
            self.stored.folder = to.to_owned();
            self.dirty = true;
        }
        let saved = self.checkpoint();
        result?;
        saved?;
        log.event(&format!("move {total} photos"));
        Ok(())
    }

    fn move_families(
        &mut self,
        from: &Path,
        to: &Path,
        families: BTreeMap<(String, String), Vec<(String, Copied)>>,
        total: usize,
        progress: &mut dyn FnMut(usize, usize),
    ) -> io::Result<()> {
        let mut moved = 0;
        for ((key, family_stem), todo) in families {
            // A converted HEIC and an iPhone JPG can share a source stem.
            // Keep each distinct saved stem with its Live Photo movie.
            let multiple_pictures = todo
                .iter()
                .filter(|(_, c)| is_picture(extension(&c.saved)))
                .nth(1)
                .is_some();
            let first = stem(&todo[0].1.saved).to_owned();
            let mut groups = BTreeMap::<String, Vec<_>>::new();
            for (name, c) in todo {
                let saved_stem = if multiple_pictures {
                    stem(&c.saved)
                } else {
                    &first
                };
                groups
                    .entry(saved_stem.to_owned())
                    .or_default()
                    .push((name, c));
            }
            for (mut stem, todo) in groups {
                if stem_taken(to, &stem)? {
                    let base = safe(&family_stem);
                    for n in 1.. {
                        stem = numbered(&base, n);
                        if !self.used_by_other(&stem, &key, &family_stem) && !stem_taken(to, &stem)?
                        {
                            break;
                        }
                    }
                }
                for (name, mut c) in todo {
                    moved += 1;
                    progress(moved, total);
                    let saved = format!("{stem}.{}", extension(&c.saved));
                    let renamed = saved != c.saved;
                    let source = guard(&from.join(&c.saved))?;
                    move_guarded(source, &to.join(&saved), c.saved_size(), to)?;
                    c.saved = saved;
                    self.insert_copy(&key, &name, c);
                    if moved % 25 == 0 || renamed {
                        self.checkpoint()?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn checkpoint(&mut self) -> io::Result<()> {
        if self.dirty {
            store::write_json(&self.data_dir.join("library.json"), &self.stored)?;
            self.dirty = false;
        }
        self.last_save = Instant::now();
        Ok(())
    }

    fn expire(&mut self, now: i64) {
        for folder in self.stored.folders.values_mut() {
            for (name, record) in &mut folder.files {
                if let Record::Copied(c) = record
                    && !folder.invalid_heif.contains_key(name)
                    && c.copied_at.is_some_and(|t| !is_recent(now, t))
                {
                    c.copied_at = None;
                    c.sha256 = None;
                    self.dirty = true;
                }
            }
        }
    }

    fn recent(&self, n: usize, now: i64) -> Vec<(String, String, u64, i64)> {
        let mut recent: Vec<_> = self
            .copied_records()
            .filter(|(key, name, c)| {
                c.copied_at.is_some_and(|t| is_recent(now, t))
                    && !self.stored.folders[*key].invalid_heif.contains_key(*name)
            })
            .map(|(key, name, c)| (key.to_owned(), name.to_owned(), c.size, c.mtime))
            .collect();
        recent.sort_by_key(|r| Reverse(r.3));
        recent.truncate(n);
        recent
    }

    fn invalid_versions(&self) -> impl Iterator<Item = (String, String, u64, i64)> {
        self.stored.folders.iter().flat_map(|(key, folder)| {
            folder
                .invalid_heif
                .iter()
                .map(move |(name, &(size, mtime))| (key.clone(), name.clone(), size, mtime))
        })
    }

    fn copied_records(&self) -> impl Iterator<Item = (&str, &str, &Copied)> {
        self.stored.folders.iter().flat_map(|(key, folder)| {
            folder.files.iter().filter_map(move |(name, r)| match r {
                Record::Copied(c) => Some((key.as_str(), name.as_str(), c)),
                _ => None,
            })
        })
    }

    fn record(&self, key: &str, name: &str) -> Option<&Record> {
        self.stored.folders.get(key)?.files.get(name)
    }

    fn copied(&self, key: &str, name: &str) -> Option<&Copied> {
        match self.record(key, name)? {
            Record::Copied(c) => Some(c),
            _ => None,
        }
    }

    fn family_stem(&self, key: &str, family_stem: &str) -> Option<String> {
        let files = &self.stored.folders.get(key)?.files;
        files.iter().find_map(|(name, r)| match r {
            Record::Copied(c) if family(name) == family_stem => Some(stem(&c.saved).to_owned()),
            _ => None,
        })
    }

    fn used_by_other(&self, saved_stem: &str, key: &str, family_stem: &str) -> bool {
        self.copied_records().any(|(k, name, c)| {
            stem(&c.saved).eq_ignore_ascii_case(saved_stem)
                && !(k == key && family(name) == family_stem)
        })
    }
}

fn recover_partials(folder: &Path) -> io::Result<()> {
    let Some(entries) = store::if_present(fs::read_dir(folder))? else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(".wps-") && name.ends_with(".partial") {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

#[derive(Default)]
struct Pass {
    conversion_error: Option<io::Error>,
    work: Vec<Candidate>,
    waiting: HashSet<String>,
    cutoff: i64,
    previous_pending: bool,
    new_photos: Vec<(PathBuf, i64)>,
    copied: usize,
    pending: usize,
    /// The free space the copy in progress needs.
    needed: u64,
    /// Whether this pass has emitted `Progress::Checking`.
    checking: bool,
}

impl Pass {
    fn wait(&mut self, key: &str, mtime: Option<i64>) {
        self.previous_pending |= mtime.is_none_or(|t| t <= self.cutoff);
        self.pending += 1;
        self.waiting.insert(key.to_owned());
    }
}

enum Probe<T> {
    Found(T),
    Gone,
    Pending,
}

struct Stat {
    dir: bool,
    file: bool,
    size: u64,
    mtime: i64,
}

/// Apply the timeout and count every AFC request in the scan log.
struct Phone<'a> {
    afc: &'a mut AfcClient,
    requests: usize,
}

impl Phone<'_> {
    async fn stat(&mut self, path: &str) -> Result<Probe<Stat>, IdeviceError> {
        self.requests += 1;
        Ok(match ask(self.afc.get_file_info_raw(path)).await? {
            Probe::Found(info) => Probe::Found(parse_stat(&info)?),
            Probe::Gone => Probe::Gone,
            Probe::Pending => Probe::Pending,
        })
    }

    async fn list(&mut self, path: &str) -> Result<Option<Vec<String>>, IdeviceError> {
        self.requests += 1;
        let Probe::Found(mut names) = ask(self.afc.list_dir(path)).await? else {
            return Ok(None);
        };
        names.retain(|n| n != "." && n != "..");
        if names.iter().any(|n| n.contains('/')) {
            return Err(IdeviceError::UnexpectedResponse(
                "The iPhone listed an invalid file name.".into(),
            ));
        }
        Ok(Some(names))
    }

    async fn download(
        &mut self,
        o: &ScanOptions<'_>,
        c: &Candidate,
    ) -> Result<Probe<Partial>, SyncError> {
        let path = format!("{}/{}", c.folder, c.name);
        let mut tmp = Partial::create(o.folder)?;
        match self.stat(&path).await? {
            Probe::Found(s) if s.file && (s.size, s.mtime) == (c.size, c.mtime) => {}
            Probe::Gone => return Ok(Probe::Gone),
            _ => return Ok(Probe::Pending),
        }
        self.requests += 1;
        let mut fd = match ask(self.afc.open(path.clone(), AfcFopenMode::RdOnly)).await? {
            Probe::Found(fd) => fd,
            Probe::Gone => return Ok(Probe::Gone),
            Probe::Pending => return Ok(Probe::Pending),
        };
        let transfer = async {
            while tmp.size < c.size {
                if (o.quit)() {
                    return Err(SyncError::Stopped);
                }
                let want = (c.size - tmp.size).min(CHUNK) as usize;
                self.requests += 1;
                let bytes = match ask(fd.read_n(want)).await? {
                    Probe::Found(bytes) if !bytes.is_empty() => bytes,
                    _ => return Ok(false),
                };
                if bytes.len() > want {
                    let e =
                        IdeviceError::UnexpectedResponse("The iPhone sent too many bytes.".into());
                    return Err(SyncError::Phone(e));
                }
                tmp.write_all(&bytes)?;
            }
            Ok(true)
        }
        .await;
        self.requests += 1;
        let closed = ask(fd.close()).await;
        let complete = transfer?;
        closed?;
        if !complete {
            return Ok(Probe::Pending);
        }
        match self.stat(&path).await? {
            Probe::Found(s) if (s.size, s.mtime) == (c.size, c.mtime) => {}
            Probe::Gone => return Ok(Probe::Gone),
            _ => return Ok(Probe::Pending),
        }
        tmp.finish()?;
        Ok(Probe::Found(tmp))
    }

    /// Returns only complete files that fit in one chunk.
    async fn small_file(&mut self, path: &str) -> Result<Option<Vec<u8>>, IdeviceError> {
        let size = match self.stat(path).await? {
            Probe::Found(s) if s.file && (1..=CHUNK).contains(&s.size) => s.size as usize,
            _ => return Ok(None),
        };
        self.requests += 1;
        let Probe::Found(mut fd) = ask(self.afc.open(path, AfcFopenMode::RdOnly)).await? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        let transfer = async {
            while bytes.len() < size {
                self.requests += 1;
                match ask(fd.read_n(size - bytes.len())).await? {
                    Probe::Found(more) if !more.is_empty() => bytes.extend(more),
                    _ => break,
                }
            }
            Ok::<(), IdeviceError>(())
        }
        .await;
        let closed = ask(fd.close()).await;
        self.requests += 1;
        transfer.and(closed)?;
        Ok((bytes.len() == size).then_some(bytes))
    }
}

async fn ask<T>(
    request: impl Future<Output = Result<T, IdeviceError>>,
) -> Result<Probe<T>, IdeviceError> {
    match tokio::time::timeout(DEADLINE, request).await {
        Err(_) => Err(IdeviceError::Timeout),
        Ok(Err(IdeviceError::Afc(AfcError::ObjectNotFound))) => Ok(Probe::Gone),
        Ok(Err(IdeviceError::Afc(
            AfcError::EndOfData
            | AfcError::ObjectBusy
            | AfcError::OpWouldBlock
            | AfcError::OpInProgress,
        ))) => Ok(Probe::Pending),
        Ok(result) => result.map(Probe::Found),
    }
}

fn parse_stat(info: &HashMap<String, String>) -> Result<Stat, IdeviceError> {
    let kind = info.get("st_ifmt").map(String::as_str);
    let size = info.get("st_size").and_then(|v| v.parse().ok());
    let mtime = info.get("st_mtime").and_then(|v| v.parse().ok());
    match (size, mtime) {
        (Some(size), Some(mtime)) => Ok(Stat {
            dir: kind == Some("S_IFDIR"),
            file: kind == Some("S_IFREG"),
            size,
            mtime,
        }),
        _ => Err(IdeviceError::UnexpectedResponse(
            "The iPhone returned incomplete file information.".into(),
        )),
    }
}

/// Unpublished downloads are deleted on drop.
struct Partial {
    path: PathBuf,
    file: File,
    hasher: Sha256,
    size: u64,
    sha256: String,
}

impl Partial {
    fn create(folder: &Path) -> io::Result<Partial> {
        let path = folder.join(format!(".wps-{}.partial", uuid::Uuid::new_v4()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN.0)
            .open(&path)?;
        Ok(Partial {
            path,
            file,
            hasher: Sha256::new(),
            size: 0,
            sha256: String::new(),
        })
    }

    fn finish(&mut self) -> io::Result<()> {
        self.file.sync_all()?;
        self.sha256 = format!("{:x}", std::mem::take(&mut self.hasher).finalize());
        Ok(())
    }

    fn publish(&self, target: &Path, replace: bool) -> io::Result<()> {
        clear_attributes(&self.file, FILE_ATTRIBUTE_HIDDEN.0)?;
        store::move_file(&self.path, target, replace)
    }
}

impl Write for Partial {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.write_all(bytes)?;
        self.hasher.update(bytes);
        self.size += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

enum Held {
    File(File),
    Missing,
    Locked,
}

/// Opens a photo so nobody can write, rename or delete it while the app holds it.
fn hold(path: &Path) -> io::Result<Held> {
    let locked = [ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION].map(|code| code.0 as i32);
    match guard(path) {
        Ok(file) => Ok(Held::File(file)),
        Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32) => Ok(Held::Missing),
        Err(e) if e.raw_os_error().is_some_and(|n| locked.contains(&n)) => Ok(Held::Locked),
        Err(e) => Err(e),
    }
}

fn guard(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(GENERIC_READ.0 | DELETE.0 | FILE_WRITE_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
}

fn move_guarded(source: File, to: &Path, size: u64, root: &Path) -> io::Result<()> {
    if source.metadata()?.len() != size {
        return Err(io::Error::other("The photo changed while it was moved"));
    }
    match rename_handle(&source, to) {
        Err(e) if e.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE.0 as i32) => {
            move_across(source, to, size, root)
        }
        result => result,
    }
}

fn move_across(mut source: File, to: &Path, size: u64, root: &Path) -> io::Result<()> {
    let mut tmp = Partial::create(root)?;
    io::copy(&mut source, &mut tmp)?;
    tmp.file.set_modified(source.metadata()?.modified()?)?;
    tmp.finish()?;
    if tmp.size != size {
        return Err(io::Error::other("The photo changed while it was moved"));
    }
    let sha256 = std::mem::take(&mut tmp.sha256);
    tmp.publish(to, false)?;
    drop(tmp);
    let target = guard(to)?;
    if digest(&target)? != sha256 {
        return Err(io::Error::other(
            "The photo in the new folder could not be checked",
        ));
    }
    delete_handle(&source)
}

fn set_info<T>(
    file: &File,
    class: FILE_INFO_BY_HANDLE_CLASS,
    info: *const T,
    size: usize,
) -> io::Result<()> {
    let handle = HANDLE(file.as_raw_handle());
    unsafe { SetFileInformationByHandle(handle, class, info.cast(), size as u32) }
        .map_err(store::os_error)
}

/// Fails if the destination exists.
fn rename_handle(file: &File, to: &Path) -> io::Result<()> {
    let name: Vec<u16> = store::verbatim(to)?.as_os_str().encode_wide().collect();
    let bytes = name.len() * 2;
    let size =
        (offset_of!(FILE_RENAME_INFO, FileName) + bytes + 2).max(size_of::<FILE_RENAME_INFO>());
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    unsafe {
        (*info).FileNameLength = bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast(),
            name.len(),
        );
    }
    set_info(file, FileRenameInfo, info, size)
}

/// Call only after verifying the destination copy. The source is deleted when the handle closes.
fn delete_handle(file: &File) -> io::Result<()> {
    clear_attributes(file, FILE_ATTRIBUTE_READONLY.0)?;
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    let size = size_of::<FILE_DISPOSITION_INFO>();
    set_info(file, FileDispositionInfo, &info, size)
}

fn clear_attributes(file: &File, remove: u32) -> io::Result<()> {
    let attributes = file.metadata()?.file_attributes() & !(FILE_ATTRIBUTE_NORMAL.0 | remove);
    let info = FILE_BASIC_INFO {
        FileAttributes: if attributes == 0 {
            FILE_ATTRIBUTE_NORMAL.0
        } else {
            attributes
        },
        ..Default::default()
    };
    set_info(file, FileBasicInfo, &info, size_of::<FILE_BASIC_INFO>())
}

fn digest(mut file: &File) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// A picture and its Live Photo movie reserve the same stem.
fn stem_taken(folder: &Path, stem: &str) -> io::Result<bool> {
    let path = store::wide(&folder.canonicalize()?.join(format!("{stem}.*")));
    let mut data = WIN32_FIND_DATAW::default();
    let find = unsafe { FindFirstFileW(PCWSTR(path.as_ptr()), &mut data) };
    if let Some(find) = store::if_present(find.map_err(store::os_error))? {
        let _ = unsafe { FindClose(find) };
        return Ok(true);
    }
    Ok(false)
}

fn thumb_version(saved: &str, modified: u128, record: Option<(&str, &Copied)>) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    if let Some((source, copied)) = record
        && is_converted_jpeg(source, saved)
    {
        let mut hash = DefaultHasher::new();
        (saved, modified, copied.mtime, copied.size).hash(&mut hash);
        return format!("h{:x}", hash.finish());
    }
    modified.to_string()
}

fn log_copy(log: &Log, c: &Candidate, saved: &str) {
    let kind = match c.kind {
        Kind::Ordinary => "ordinary",
        Kind::First => "first",
        Kind::Final => "final",
        Kind::Revision => "revision",
    };
    log.event(&format!(
        "copied {}/{} -> {saved} bytes={} kind={kind}",
        c.folder, c.name, c.size
    ));
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Exclude future timestamps if the PC clock moves back.
fn is_recent(now: i64, t: i64) -> bool {
    (0..RECENT_SECS).contains(&(now - t))
}

fn split(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once('.')
        .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
}

fn stem(name: &str) -> &str {
    split(name).map_or(name, |(stem, _)| stem)
}

fn extension(name: &str) -> &str {
    split(name).map_or("", |(_, ext)| ext)
}

fn is_heif(name: &str) -> bool {
    let ext = extension(name);
    ext.eq_ignore_ascii_case("heic") || ext.eq_ignore_ascii_case("heif")
}

fn is_converted_jpeg(source: &str, saved: &str) -> bool {
    is_heif(source) && extension(saved).eq_ignore_ascii_case("jpg")
}

fn is_picture(ext: &str) -> bool {
    PICTURES.iter().any(|p| p.eq_ignore_ascii_case(ext))
}

pub fn is_picture_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(is_picture)
}

fn is_photo(name: &str) -> bool {
    split(name).is_some_and(|(_, ext)| {
        is_picture(ext) || VIDEOS.iter().any(|v| v.eq_ignore_ascii_case(ext))
    })
}

/// The iPhone adds a trailing D to the first version, e.g. `IMG_1234D`.
fn first_version_base(stem: &str) -> Option<&str> {
    let base = stem.strip_suffix('D')?;
    numbered_image(base).then_some(base)
}

fn numbered_image(stem: &str) -> bool {
    stem.strip_prefix("IMG_")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn final_name(name: &str) -> Option<String> {
    let (stem, ext) = split(name)?;
    Some(format!("{}.{ext}", first_version_base(stem)?))
}

fn first_name(name: &str) -> Option<String> {
    let (stem, ext) = split(name)?;
    numbered_image(stem).then(|| format!("{stem}D.{ext}"))
}

fn family(name: &str) -> &str {
    let stem = stem(name);
    first_version_base(stem).unwrap_or(stem)
}

fn numbered(base: &str, n: u32) -> String {
    if n == 1 {
        base.to_owned()
    } else {
        format!("{base} ({n})")
    }
}

fn safe(stem: &str) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || " _-().".contains(c);
    let mut safe: String = stem
        .chars()
        .map(|c| if allowed(c) { c } else { '_' })
        .take(100)
        .collect();
    let kept = safe.trim_end_matches(['.', ' ']).len();
    let trailing = safe.len() - kept;
    safe.replace_range(kept.., &"_".repeat(trailing));
    let device = safe.split('.').next().unwrap_or_default();
    if DEVICES
        .iter()
        .any(|d| d.eq_ignore_ascii_case(device.trim_end()))
    {
        safe.insert(0, '_');
    }
    safe
}
