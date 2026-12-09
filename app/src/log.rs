use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const ROTATE_AT: u64 = 1024 * 1024;

#[derive(Clone)]
pub struct Log {
    inner: Arc<Mutex<Option<File>>>,
    path: PathBuf,
}

impl Log {
    pub fn open(data_dir: &Path) -> Log {
        let path = data_dir.join("events.log");
        let file = fs::create_dir_all(data_dir)
            .and_then(|()| append(&path))
            .ok();
        Log {
            inner: Arc::new(Mutex::new(file)),
            path,
        }
    }

    pub fn event(&self, line: &str) {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let mut file = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(f) = file.as_mut() else { return };
        let _ = writeln!(f, "{ms} {line}");
        if f.metadata().is_ok_and(|m| m.len() > ROTATE_AT) {
            *file = None;
            let _ = fs::rename(&self.path, self.path.with_file_name("events.old.log"));
            *file = append(&self.path).ok();
        }
    }
}

fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_timestamped_lines_and_rotates_past_1_mib() {
        let dir = std::env::temp_dir().join(format!("wps-log-{}", uuid::Uuid::new_v4()));
        let log = Log::open(&dir);
        log.event("start 1.0.0");
        let first = fs::read_to_string(dir.join("events.log")).unwrap();
        let (ms, rest) = first.split_once(' ').unwrap();
        assert!(ms.parse::<u64>().unwrap() > 1_700_000_000_000);
        assert_eq!(rest, "start 1.0.0\n");

        let filler = "x".repeat(1000);
        let writer = log.clone();
        for _ in 0..1100 {
            writer.event(&filler);
        }
        log.event("after rotation");
        let old = fs::read_to_string(dir.join("events.old.log")).unwrap();
        let new = fs::read_to_string(dir.join("events.log")).unwrap();
        assert!(old.len() as u64 > ROTATE_AT && (new.len() as u64) < ROTATE_AT);
        assert!(old.starts_with(&first));
        assert!(new.ends_with(" after rotation\n"));
        assert_eq!(old.lines().count() + new.lines().count(), 1102);
        fs::remove_dir_all(&dir).unwrap();
    }
}
