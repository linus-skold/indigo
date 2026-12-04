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
    let dir = base.join("indigo");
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
    let path = data_dir().join("indigo.log");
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

/// How indigo hid a window. An old hidden.json has no method: it counts as `Hide`.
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
    /// indigo removed the taskbar button of the window (ITaskbarList::DeleteTab). It must add it again.
    /// An old file has no such field: it counts as false.
    #[serde(default)]
    pub tab_removed: bool,
}

fn hidden_path() -> PathBuf {
    data_dir().join("hidden.json")
}

/// One lock for every write of hidden.json (the main thread is the only writer in normal
/// operation. The exit paths run on other threads).
static FILE_LOCK: Mutex<()> = Mutex::new(());

pub fn save_hidden(entries: &[HiddenEntry]) {
    try_save_hidden(entries);
}

/// Same as `save_hidden`. It returns true only if the file was written.
pub fn try_save_hidden(entries: &[HiddenEntry]) -> bool {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match serde_json::to_string(entries) {
        Ok(s) => {
            if let Err(e) = fs::write(hidden_path(), s) {
                log::error!("cannot write hidden.json: {e}");
                return false;
            }
            true
        }
        Err(e) => {
            log::error!("cannot encode hidden.json: {e}");
            false
        }
    }
}

pub fn load_hidden() -> Vec<HiddenEntry> {
    fs::read_to_string(hidden_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Add the legacy entries to the current entries. An entry of the current list wins for the same HWND and PID.
pub fn merge_legacy(current: Vec<HiddenEntry>, legacy: Vec<HiddenEntry>) -> Vec<HiddenEntry> {
    let mut all = current;
    for e in legacy {
        if !all.iter().any(|c| c.hwnd == e.hwnd && c.pid == e.pid) {
            all.push(e);
        }
    }
    all
}

/// The old name of the app was "indi". If `%LOCALAPPDATA%\indi\hidden.json` exists, move its
/// entries into the current hidden.json, so windows that an old build hid are not lost.
/// Call this once at start, before the restore of stale windows.
pub fn migrate_legacy_hidden() {
    let Some(base) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else { return };
    let legacy_path = base.join("indi").join("hidden.json");
    let Ok(text) = fs::read_to_string(&legacy_path) else { return };
    let Ok(legacy) = serde_json::from_str::<Vec<HiddenEntry>>(&text) else {
        log::error!("cannot read legacy hidden.json: the file stays");
        return;
    };
    if !try_save_hidden(&merge_legacy(load_hidden(), legacy)) {
        log::error!("cannot save the merged hidden.json: the legacy file stays");
        return;
    }
    if let Err(e) = fs::remove_file(&legacy_path) {
        log::error!("cannot remove legacy hidden.json: {e}");
    }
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

/// What the main thread does when a shell call finishes after its caller gave up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LateAction {
    /// Nothing to do.
    Nothing,
    /// A late cloak of a window that the model hides: the record stays as it is. A restore
    /// uncloaks a window that is still cloaked, whatever the method says.
    KeepHidden,
    /// A late cloak of a window that must be visible: it becomes pending (record in hidden.json)
    /// and the retry uncloaks it.
    MakePending,
    /// A late uncloak of a window that the model hides: check at once if it shows.
    Verify,
}

/// Set the method of the record of a window (or add a record). Returns true if the list changed.
/// The cloak fallback calls this and saves the list BEFORE it hides the window with SWP, so a
/// panic or a kill during the hide leaves a record that says Hide.
pub fn set_entry_method(entries: &mut Vec<HiddenEntry>, hwnd: isize, method: Method, pid: u32, tab_removed: bool) -> bool {
    match entries.iter_mut().find(|e| e.hwnd == hwnd) {
        Some(e) if e.method == method => false,
        Some(e) => {
            e.method = method;
            true
        }
        None => {
            entries.push(HiddenEntry { hwnd, pid, method, tab_removed });
            true
        }
    }
}

/// Does the restore show a window with SWP without any COM (phase 1)? Only a window that was hidden with SWP.
pub fn restore_uses_swp(method: Method) -> bool {
    method == Method::Hide
}

/// What the foreground window is, for the focus decision after a user switch.
#[derive(Debug, Clone, Copy)]
pub struct FgInfo<'a> {
    /// The monitor of the window (None if unknown).
    pub monitor: Option<&'a str>,
    /// indigo hid this window.
    pub hidden: bool,
    /// The window covers its whole monitor.
    pub fullscreen: bool,
    /// The desktop or the taskbar.
    pub shell: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    /// Do not change the foreground window.
    Nothing,
    /// Focus this window.
    Window(isize),
    /// Focus the desktop (only for a window that indigo just hid on the switched monitor).
    Shell,
}

/// Decide the focus after a switch or a move that the user started on `switched`.
/// `candidate` is the most recent visible window of the active workspace of that monitor.
/// The foreground window of another monitor, and a window that covers its monitor, are not
/// taken away: this would make the taskbar show over a fullscreen window.
pub fn focus_target(fg: Option<FgInfo>, switched: &str, candidate: Option<isize>) -> FocusTarget {
    let window = |c: Option<isize>| c.map_or(FocusTarget::Nothing, FocusTarget::Window);
    let Some(f) = fg else { return window(candidate) };
    if f.shell {
        return window(candidate);
    }
    let same = f.monitor == Some(switched);
    if f.hidden {
        // The window that had the focus is hidden now. Only on the switched monitor we move the focus.
        return if same { candidate.map_or(FocusTarget::Shell, FocusTarget::Window) } else { FocusTarget::Nothing };
    }
    if !same || f.fullscreen {
        return FocusTarget::Nothing;
    }
    window(candidate)
}

/// Does a window rectangle cover a whole monitor rectangle? (left, top, right, bottom)
pub fn covers(window: (i32, i32, i32, i32), monitor: (i32, i32, i32, i32)) -> bool {
    window.0 <= monitor.0 && window.1 <= monitor.1 && window.2 >= monitor.2 && window.3 >= monitor.3
}

/// Why a show of a window is not complete, or None if it is. A window with a cloak call that
/// still runs is never complete: the call can land after the show.
pub fn show_problem(still_cloaked: bool, cloak_call_in_flight: bool) -> Option<&'static str> {
    if still_cloaked {
        Some("still cloaked")
    } else if cloak_call_in_flight {
        Some("a cloak call is still running")
    } else {
        None
    }
}

/// Decide what to do for a late finished call. `cloak` is true for a cloak call, false for an uncloak call.
pub fn late_action(window_alive: bool, model_hides_it: bool, cloak: bool) -> LateAction {
    match (window_alive, cloak, model_hides_it) {
        (false, _, _) => LateAction::Nothing,
        (true, true, true) => LateAction::KeepHidden,
        (true, true, false) => LateAction::MakePending,
        (true, false, true) => LateAction::Verify,
        (true, false, false) => LateAction::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_cloak_fallback_writes_hide_before_the_swp_hide() {
        // The record says Cloak when the cloak call fails.
        let mut list = vec![HiddenEntry { hwnd: 7, pid: 70, method: Method::Cloak, tab_removed: true }];
        assert!(!restore_uses_swp(list[0].method)); // a restore now would skip the SWP show
        // The fallback updates the record first (and saves it), then it hides the window.
        assert!(set_entry_method(&mut list, 7, Method::Hide, 70, true));
        assert!(restore_uses_swp(list[0].method)); // a restore at any later time shows it
        assert_eq!(list.len(), 1);
        // No change if the method is the same. A missing record is added.
        assert!(!set_entry_method(&mut list, 7, Method::Hide, 70, true));
        assert!(set_entry_method(&mut list, 8, Method::Hide, 80, false));
        assert_eq!(list.len(), 2);
    }

    fn fg<'a>(monitor: &'a str, hidden: bool, fullscreen: bool, shell: bool) -> Option<FgInfo<'a>> {
        Some(FgInfo { monitor: Some(monitor), hidden, fullscreen, shell })
    }

    #[test]
    fn focus_is_not_taken_from_another_monitor() {
        // A fullscreen window on monitor B keeps the focus when the user switches monitor A.
        assert_eq!(focus_target(fg("B", false, true, false), "A", Some(5)), FocusTarget::Nothing);
        // A normal window on monitor B too.
        assert_eq!(focus_target(fg("B", false, false, false), "A", Some(5)), FocusTarget::Nothing);
        // Also if the window on B is hidden by indigo: nothing for monitor A to do.
        assert_eq!(focus_target(fg("B", true, false, false), "A", Some(5)), FocusTarget::Nothing);
        // A foreground window with an unknown monitor is left alone.
        let unknown = Some(FgInfo { monitor: None, hidden: false, fullscreen: false, shell: false });
        assert_eq!(focus_target(unknown, "A", Some(5)), FocusTarget::Nothing);
    }

    #[test]
    fn focus_moves_on_the_switched_monitor() {
        // The window on A is not hidden and not fullscreen: focus the MRU candidate.
        assert_eq!(focus_target(fg("A", false, false, false), "A", Some(5)), FocusTarget::Window(5));
        assert_eq!(focus_target(fg("A", false, false, false), "A", None), FocusTarget::Nothing);
        // A fullscreen window on A that indigo did not hide keeps the focus.
        assert_eq!(focus_target(fg("A", false, true, false), "A", Some(5)), FocusTarget::Nothing);
        // The desktop or no foreground window: focus the candidate, never the shell.
        assert_eq!(focus_target(fg("B", false, false, true), "A", Some(5)), FocusTarget::Window(5));
        assert_eq!(focus_target(fg("A", false, false, true), "A", None), FocusTarget::Nothing);
        assert_eq!(focus_target(None, "A", Some(5)), FocusTarget::Window(5));
        assert_eq!(focus_target(None, "A", None), FocusTarget::Nothing);
    }

    #[test]
    fn shell_is_only_the_last_resort_for_a_window_that_indigo_hid_on_the_same_monitor() {
        // The window that had the focus on A is hidden: a visible window first, the desktop last.
        assert_eq!(focus_target(fg("A", true, false, false), "A", Some(5)), FocusTarget::Window(5));
        assert_eq!(focus_target(fg("A", true, false, false), "A", None), FocusTarget::Shell);
        // A hidden fullscreen window on A: same.
        assert_eq!(focus_target(fg("A", true, true, false), "A", None), FocusTarget::Shell);
    }

    #[test]
    fn a_window_covers_a_monitor_only_if_all_four_sides_do() {
        let mon = (0, 0, 1920, 1080);
        assert!(covers((0, 0, 1920, 1080), mon));
        assert!(covers((-8, -8, 1928, 1088), mon));
        // A maximized window above the taskbar does not cover the monitor.
        assert!(!covers((0, 0, 1920, 1040), mon));
        assert!(!covers((100, 0, 1920, 1080), mon));
    }

    #[test]
    fn a_show_is_not_complete_while_a_cloak_call_runs() {
        assert_eq!(show_problem(false, false), None);
        assert_eq!(show_problem(true, false), Some("still cloaked"));
        // The window is not cloaked yet, but a cloak call has started: not complete.
        assert_eq!(show_problem(false, true), Some("a cloak call is still running"));
        assert!(show_problem(true, true).is_some());
    }

    #[test]
    fn late_call_decisions() {
        // A late cloak: the model hides the window -> keep. The model shows it -> pending.
        assert_eq!(late_action(true, true, true), LateAction::KeepHidden);
        assert_eq!(late_action(true, false, true), LateAction::MakePending);
        // A late uncloak: the model hides the window -> verify. Otherwise nothing.
        assert_eq!(late_action(true, true, false), LateAction::Verify);
        assert_eq!(late_action(true, false, false), LateAction::Nothing);
        // A dead window: nothing.
        for cloak in [true, false] {
            for hidden in [true, false] {
                assert_eq!(late_action(false, hidden, cloak), LateAction::Nothing);
            }
        }
    }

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
    fn legacy_entries_are_added_and_current_entries_win() {
        let e = |hwnd, pid| HiddenEntry { hwnd, pid, method: Method::Hide, tab_removed: false };
        // Same HWND and PID: the current entry wins. Same HWND, other PID: both stay.
        let v = merge_legacy(vec![e(1, 10)], vec![e(1, 10), e(1, 99), e(2, 20)]);
        assert_eq!(v, vec![e(1, 10), e(1, 99), e(2, 20)]);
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
