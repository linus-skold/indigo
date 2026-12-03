//! Data folder, file logger and the persisted list of hidden windows.

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("indi");
    let _ = fs::create_dir_all(&dir);
    dir
}

struct FileLogger(Mutex<File>);

impl log::Log for FileLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Ok(mut f) = self.0.lock() {
                let _ = writeln!(f, "[{secs}] {:5} {}", r.level(), r.args());
            }
        }
    }
    fn flush(&self) {}
}

pub fn init_logger() {
    let path = data_dir().join("indi.log");
    // Start a new file when the old file is large.
    if fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        let _ = fs::remove_file(&path);
    }
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(path) {
        let logger = Box::leak(Box::new(FileLogger(Mutex::new(f))));
        if log::set_logger(logger).is_ok() {
            log::set_max_level(log::LevelFilter::Info);
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct HiddenEntry {
    pub hwnd: isize,
    pub pid: u32,
}

fn hidden_path() -> PathBuf {
    data_dir().join("hidden.json")
}

pub fn save_hidden(entries: &[HiddenEntry]) {
    match serde_json::to_string(entries) {
        Ok(s) => {
            if let Err(e) = fs::write(hidden_path(), s) {
                log::error!("cannot write hidden.json: {e}");
            }
        }
        Err(e) => log::error!("cannot encode hidden.json: {e}"),
    }
}

pub fn load_hidden() -> Vec<HiddenEntry> {
    fs::read_to_string(hidden_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
