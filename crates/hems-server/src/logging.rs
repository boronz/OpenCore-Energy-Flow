//! Logging naar stderr en een roterend bestand `logs/hems.log`.
//!
//! Port van `configure_logging` in Python: 5 MB per bestand en drie backups.
//! De HA-add-on ziet stderr in het add-on-log; het bestand is voor analyse
//! achteraf.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::EnvFilter;

const MAX_BYTES: u64 = 5_000_000;
const BACKUPS: usize = 3;

#[derive(Debug, Clone)]
struct RollingLog {
    path: PathBuf,
    max_bytes: u64,
    backups: usize,
}

impl RollingLog {
    fn new(path: PathBuf, max_bytes: u64, backups: usize) -> Self {
        Self {
            path,
            max_bytes,
            backups,
        }
    }
}

impl<'a> MakeWriter<'a> for RollingLog {
    type Writer = RollingLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RollingLogWriter::new(self.clone())
    }
}

struct RollingLogWriter {
    log: RollingLog,
    file: Option<File>,
    size: u64,
}

impl RollingLogWriter {
    fn new(log: RollingLog) -> Self {
        let mut writer = Self {
            log,
            file: None,
            size: 0,
        };
        writer.open();
        writer
    }

    fn open(&mut self) {
        if let Some(parent) = self.log.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        self.size = fs::metadata(&self.log.path).map(|meta| meta.len()).unwrap_or(0);
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log.path)
            .ok();
    }

    fn backup_path(&self, index: usize) -> PathBuf {
        let mut name = self.log.path.as_os_str().to_owned();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }

    fn rotate(&mut self) {
        self.file.take();
        for index in (1..=self.log.backups).rev() {
            let source = if index == 1 {
                self.log.path.clone()
            } else {
                self.backup_path(index - 1)
            };
            let target = self.backup_path(index);
            if target.exists() {
                let _ = fs::remove_file(&target);
            }
            if source.exists() {
                let _ = fs::rename(&source, &target);
            }
        }
        self.file = None;
        self.size = 0;
        if let Some(parent) = self.log.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log.path)
            .ok();
    }
}

impl Write for RollingLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.file.is_none() {
            self.open();
        }
        if self.size > 0 && self.size + buf.len() as u64 > self.log.max_bytes {
            self.rotate();
        }
        if let Some(file) = self.file.as_mut() {
            let written = file.write(buf)?;
            self.size += written as u64;
            Ok(written)
        } else {
            // Geen schrijfrechten: loggen naar stderr blijft werken en het
            // bestand wordt stil overgeslagen, zoals Python's OSError-guard.
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.flush()
        } else {
            Ok(())
        }
    }
}

/// Initialiseer stderr-logging en het roterende bestand in `<data>/logs`.
pub fn init(data_dir: &Path, default_filter: &str) {
    let _ = fs::create_dir_all(data_dir.join("logs"));
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_filter));
    let file = RollingLog::new(data_dir.join("logs").join("hems.log"), MAX_BYTES, BACKUPS);
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false);
    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(file)
        .with_ansi(false);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer)
        .with(file_layer)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_writer_rotates_when_full() {
        let dir = std::env::temp_dir().join(format!(
            "opencore-log-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let path = dir.join("hems.log");
        let log = RollingLog::new(path.clone(), 40, 2);
        let mut writer = log.make_writer();
        writer.write_all(&[b'a'; 30]).unwrap();
        writer.write_all(&[b'b'; 30]).unwrap();
        writer.flush().unwrap();
        let backup = dir.join("hems.log.1");
        assert!(backup.exists(), "backup ontbreekt");
        assert!(path.exists());
        assert!(fs::metadata(&backup).unwrap().len() >= 30);
        let _ = fs::remove_dir_all(&dir);
    }
}
