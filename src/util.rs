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

/// How indi hid a window. An old hidden.json has no method: it counts as `Hide`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    #[default]
    Hide,
    Cloak,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct HiddenEntry {
    pub hwnd: isize,
    pub pid: u32,
    #[serde(default)]
    pub method: Method,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_file_without_method_means_hide() {
        let v: Vec<HiddenEntry> = serde_json::from_str(r#"[{"hwnd":5,"pid":7}]"#).unwrap();
        assert_eq!(v, vec![HiddenEntry { hwnd: 5, pid: 7, method: Method::Hide }]);
    }

    #[test]
    fn method_round_trips() {
        let e = HiddenEntry { hwnd: 1, pid: 2, method: Method::Cloak };
        let s = serde_json::to_string(&[e]).unwrap();
        assert!(s.contains("\"cloak\""));
        assert_eq!(serde_json::from_str::<Vec<HiddenEntry>>(&s).unwrap(), vec![e]);
    }
}
