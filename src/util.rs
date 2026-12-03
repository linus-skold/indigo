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
    /// indi removed the taskbar button of the window (ITaskbarList::DeleteTab). It must add it again.
    /// An old file has no such field: it counts as false.
    #[serde(default)]
    pub tab_removed: bool,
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

/// Build the list for hidden.json. It holds the hidden windows and the pending ones
/// (windows that stay cloaked and must be uncloaked). The first recorded PID is kept.
pub fn merge_entries(
    list: &[isize],
    pending: &[isize],
    old: &[HiddenEntry],
    pid_of: impl Fn(isize) -> u32,
    method_of: impl Fn(isize) -> Option<Method>,
    tab_of: impl Fn(isize) -> bool,
) -> Vec<HiddenEntry> {
    let mut all = list.to_vec();
    for p in pending {
        if !all.contains(p) {
            all.push(*p);
        }
    }
    all.iter()
        .map(|&h| {
            let prev = old.iter().find(|e| e.hwnd == h);
            let method = if pending.contains(&h) {
                Method::Cloak
            } else {
                method_of(h).or(prev.map(|e| e.method)).unwrap_or(Method::Hide)
            };
            let tab_removed = tab_of(h) || prev.is_some_and(|e| e.tab_removed);
            HiddenEntry { hwnd: h, pid: prev.map_or_else(|| pid_of(h), |e| e.pid), method, tab_removed }
        })
        .collect()
}

/// May a focus change on a hidden window switch the workspace? Only if the user
/// caused it (recent input), no own switch ran just now, and the last automatic
/// switch on that monitor is at least one second old.
pub fn auto_switch_allowed(
    user_input: bool,
    since_switch: Option<std::time::Duration>,
    since_auto: Option<std::time::Duration>,
) -> bool {
    use std::time::Duration;
    user_input
        && since_switch.is_none_or(|d| d >= Duration::from_millis(500))
        && since_auto.is_none_or(|d| d >= Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn merge_keeps_pending_and_first_pid() {
        let old = [HiddenEntry { hwnd: 1, pid: 10, method: Method::Cloak, tab_removed: true }];
        let v = merge_entries(&[1, 2], &[3, 2], &old, |h| h as u32 + 100, |_| Some(Method::Hide), |h| h == 2);
        assert_eq!(v.len(), 3);
        // The tab flag of an old entry is kept.
        assert_eq!(v[0], HiddenEntry { hwnd: 1, pid: 10, method: Method::Hide, tab_removed: true });
        // 2 is hidden and pending: it counts as cloak.
        assert_eq!(v[1], HiddenEntry { hwnd: 2, pid: 102, method: Method::Cloak, tab_removed: true });
        assert_eq!(v[2], HiddenEntry { hwnd: 3, pid: 103, method: Method::Cloak, tab_removed: false });
    }

    #[test]
    fn auto_switch_needs_user_input_and_no_recent_switch() {
        let ms = Duration::from_millis;
        assert!(!auto_switch_allowed(false, None, None));
        assert!(auto_switch_allowed(true, None, None));
        assert!(!auto_switch_allowed(true, Some(ms(100)), None));
        assert!(auto_switch_allowed(true, Some(ms(600)), None));
        assert!(!auto_switch_allowed(true, None, Some(ms(900))));
        assert!(auto_switch_allowed(true, None, Some(ms(1100))));
    }

    #[test]
    fn old_file_without_method_means_hide() {
        let v: Vec<HiddenEntry> = serde_json::from_str(r#"[{"hwnd":5,"pid":7}]"#).unwrap();
        assert_eq!(v, vec![HiddenEntry { hwnd: 5, pid: 7, method: Method::Hide, tab_removed: false }]);
    }

    #[test]
    fn method_round_trips() {
        let e = HiddenEntry { hwnd: 1, pid: 2, method: Method::Cloak, tab_removed: true };
        let s = serde_json::to_string(&[e]).unwrap();
        assert!(s.contains("\"cloak\""));
        assert_eq!(serde_json::from_str::<Vec<HiddenEntry>>(&s).unwrap(), vec![e]);
    }
}
