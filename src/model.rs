//! Pure workspace model. It makes no Win32 calls.
//!
//! Workspace numbers are 1-based in the API. Each monitor has its own active workspace.
//! Each workspace keeps its windows in order of use. The last window is the most recent.

use std::collections::HashSet;

pub type Hwnd = isize;
pub const WORKSPACE_COUNT: usize = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Hide(Hwnd),
    Show(Hwnd),
    Focus(Hwnd),
}

struct Monitor {
    id: String,
    /// 0-based index of the active workspace.
    active: usize,
    spaces: Vec<Vec<Hwnd>>,
}

impl Monitor {
    fn new(id: &str) -> Self {
        Monitor {
            id: id.to_string(),
            active: 0,
            spaces: vec![Vec::new(); WORKSPACE_COUNT],
        }
    }
}

#[derive(Default)]
pub struct Model {
    monitors: Vec<Monitor>,
    /// Windows that the app hid.
    hidden: HashSet<Hwnd>,
}

impl Model {
    pub fn new() -> Self {
        Self::default()
    }

    fn locate(&self, hwnd: Hwnd) -> Option<(usize, usize, usize)> {
        for (mi, m) in self.monitors.iter().enumerate() {
            for (si, s) in m.spaces.iter().enumerate() {
                if let Some(wi) = s.iter().position(|&w| w == hwnd) {
                    return Some((mi, si, wi));
                }
            }
        }
        None
    }

    fn index(&self, id: &str) -> Option<usize> {
        self.monitors.iter().position(|m| m.id == id)
    }

    /// Replace the monitor list. Hidden windows of a removed monitor are shown
    /// and dropped from the model. The caller must scan for them again.
    pub fn set_monitors(&mut self, ids: &[String]) -> Vec<Action> {
        let mut actions = Vec::new();
        let old = std::mem::take(&mut self.monitors);
        let mut kept: Vec<Option<Monitor>> = old.into_iter().map(Some).collect();
        for slot in kept.iter_mut() {
            if slot.as_ref().is_some_and(|m| !ids.contains(&m.id)) {
                let m = slot.take().expect("slot is set");
                for w in m.spaces.iter().flatten() {
                    if self.hidden.remove(w) {
                        actions.push(Action::Show(*w));
                    }
                }
            }
        }
        for id in ids {
            let found = kept
                .iter_mut()
                .find(|s| s.as_ref().is_some_and(|m| &m.id == id))
                .and_then(Option::take);
            self.monitors.push(found.unwrap_or_else(|| Monitor::new(id)));
        }
        actions
    }

    pub fn monitor_ids(&self) -> Vec<String> {
        self.monitors.iter().map(|m| m.id.clone()).collect()
    }

    /// Active workspace number (1-based) of a monitor.
    pub fn active(&self, monitor: &str) -> Option<usize> {
        self.index(monitor).map(|i| self.monitors[i].active + 1)
    }

    pub fn monitor_of(&self, hwnd: Hwnd) -> Option<&str> {
        self.locate(hwnd).map(|(mi, _, _)| self.monitors[mi].id.as_str())
    }

    /// Workspace number (1-based) that holds the window.
    pub fn workspace_of(&self, hwnd: Hwnd) -> Option<usize> {
        self.locate(hwnd).map(|(_, si, _)| si + 1)
    }

    /// Most recent window of the active workspace of a monitor that is not hidden.
    pub fn active_focus(&self, monitor: &str) -> Option<Hwnd> {
        let m = &self.monitors[self.index(monitor)?];
        m.spaces[m.active].iter().rev().copied().find(|w| !self.hidden.contains(w))
    }

    /// Number of windows of one workspace.
    pub fn window_count(&self, monitor: &str, ws: usize) -> usize {
        match self.index(monitor) {
            Some(i) if (1..=WORKSPACE_COUNT).contains(&ws) => self.monitors[i].spaces[ws - 1].len(),
            _ => 0,
        }
    }

    pub fn is_tracked(&self, hwnd: Hwnd) -> bool {
        self.locate(hwnd).is_some()
    }

    pub fn is_hidden(&self, hwnd: Hwnd) -> bool {
        self.hidden.contains(&hwnd)
    }

    pub fn hidden_windows(&self) -> Vec<Hwnd> {
        let mut v: Vec<Hwnd> = self.hidden.iter().copied().collect();
        v.sort_unstable();
        v
    }

    pub fn tracked_windows(&self) -> Vec<Hwnd> {
        self.monitors
            .iter()
            .flat_map(|m| m.spaces.iter().flatten().copied())
            .collect()
    }

    /// Put a window on the active workspace of a monitor.
    /// If the window is on another monitor, move it. If it is on this monitor, do nothing,
    /// except for a window that is visible (not hidden) on an inactive workspace: move it to the active one.
    pub fn assign(&mut self, hwnd: Hwnd, monitor: &str) -> Vec<Action> {
        let Some(target) = self.index(monitor) else {
            return Vec::new();
        };
        match self.locate(hwnd) {
            // Same monitor: stay, except a visible window on an inactive workspace.
            // That window is not hidden, so it must belong to the active workspace.
            Some((mi, si, _)) if mi == target && (si == self.monitors[mi].active || self.hidden.contains(&hwnd)) => {
                return Vec::new();
            }
            Some((mi, si, wi)) => {
                self.monitors[mi].spaces[si].remove(wi);
            }
            None => {}
        }
        let active = self.monitors[target].active;
        self.monitors[target].spaces[active].push(hwnd);
        if self.hidden.remove(&hwnd) {
            vec![Action::Show(hwnd)]
        } else {
            Vec::new()
        }
    }

    /// Forget a window (destroyed). Returns true if the model knew the window.
    pub fn remove(&mut self, hwnd: Hwnd) -> bool {
        self.hidden.remove(&hwnd);
        match self.locate(hwnd) {
            Some((mi, si, wi)) => {
                self.monitors[mi].spaces[si].remove(wi);
                true
            }
            None => false,
        }
    }

    /// Forget all windows that `alive` rejects. Returns the removed windows.
    pub fn prune(&mut self, alive: impl Fn(Hwnd) -> bool) -> Vec<Hwnd> {
        let dead: Vec<Hwnd> = self
            .tracked_windows()
            .into_iter()
            .filter(|&w| !alive(w))
            .collect();
        for &w in &dead {
            self.remove(w);
        }
        dead
    }

    /// Mark a window as the most recently used on its workspace.
    pub fn touch(&mut self, hwnd: Hwnd) {
        if let Some((mi, si, wi)) = self.locate(hwnd) {
            let s = &mut self.monitors[mi].spaces[si];
            let w = s.remove(wi);
            s.push(w);
        }
    }

    /// Give up a hide: the window stays tracked but is no longer marked hidden.
    pub fn unmark_hidden(&mut self, hwnd: Hwnd) -> bool {
        self.hidden.remove(&hwnd)
    }

    /// Switch the active workspace of one monitor.
    /// `visible` tells if a window is visible now. The model hides only visible windows.
    /// A window that is not visible (for example a tray app) is never marked hidden. Other monitors do not change.
    pub fn switch(&mut self, monitor: &str, ws: usize, visible: &dyn Fn(Hwnd) -> bool) -> Vec<Action> {
        let Some(mi) = self.index(monitor) else {
            return Vec::new();
        };
        if !(1..=WORKSPACE_COUNT).contains(&ws) || self.monitors[mi].active == ws - 1 {
            return Vec::new();
        }
        let mut actions = Vec::new();
        let old = self.monitors[mi].active;
        self.monitors[mi].active = ws - 1;
        // Show the new windows first. The desktop never shows between the two steps.
        for &w in &self.monitors[mi].spaces[ws - 1] {
            if self.hidden.remove(&w) {
                actions.push(Action::Show(w));
            }
        }
        for &w in &self.monitors[mi].spaces[old] {
            if visible(w) && self.hidden.insert(w) {
                actions.push(Action::Hide(w));
            }
        }
        if let Some(&w) = self.monitors[mi].spaces[ws - 1].last() {
            actions.push(Action::Focus(w));
        }
        actions
    }

    /// Move a window to workspace `ws` on its own monitor.
    pub fn move_window(&mut self, hwnd: Hwnd, ws: usize, visible: &dyn Fn(Hwnd) -> bool) -> Vec<Action> {
        if !(1..=WORKSPACE_COUNT).contains(&ws) {
            return Vec::new();
        }
        let Some((mi, si, wi)) = self.locate(hwnd) else {
            return Vec::new();
        };
        if si == ws - 1 {
            return Vec::new();
        }
        self.monitors[mi].spaces[si].remove(wi);
        self.monitors[mi].spaces[ws - 1].push(hwnd);
        let mut actions = Vec::new();
        if self.monitors[mi].active == ws - 1 {
            if self.hidden.remove(&hwnd) {
                actions.push(Action::Show(hwnd));
            }
        } else {
            if visible(hwnd) && self.hidden.insert(hwnd) {
                actions.push(Action::Hide(hwnd));
            }
            if let Some(&w) = self.monitors[mi].spaces[self.monitors[mi].active].last() {
                actions.push(Action::Focus(w));
            }
        }
        actions
    }

    #[cfg(test)]
    /// Show every hidden window and clear the hidden set.
    pub fn show_all(&mut self) -> Vec<Action> {
        let v = self.hidden_windows();
        self.hidden.clear();
        v.into_iter().map(Action::Show).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(_: Hwnd) -> bool {
        true
    }

    fn two() -> Model {
        let mut m = Model::new();
        m.set_monitors(&["A".to_string(), "B".to_string()]);
        m
    }

    #[test]
    fn switch_hides_old_and_shows_new_on_one_monitor_only() {
        let mut m = two();
        m.assign(1, "A");
        m.assign(2, "A");
        m.assign(10, "B");
        m.move_window(2, 2, &up); // hidden on A
        assert_eq!(m.hidden_windows(), vec![2]);
        let acts = m.switch("A", 2, &up);
        assert_eq!(acts, vec![Action::Show(2), Action::Hide(1), Action::Focus(2)]);
        assert_eq!(m.active("A"), Some(2));
        assert_eq!(m.active("B"), Some(1));
        assert!(!m.is_hidden(10));
        assert_eq!(m.hidden_windows(), vec![1]);
    }

    #[test]
    fn switch_to_active_is_noop() {
        let mut m = two();
        m.assign(1, "A");
        assert!(m.switch("A", 1, &up).is_empty());
        assert!(m.switch("A", 0, &up).is_empty());
        assert!(m.switch("A", 10, &up).is_empty());
        assert!(m.switch("missing", 2, &up).is_empty());
    }

    #[test]
    fn switch_to_empty_workspace_has_no_focus() {
        let mut m = two();
        m.assign(1, "A");
        assert_eq!(m.switch("A", 3, &up), vec![Action::Hide(1)]);
    }

    #[test]
    fn move_window_to_other_workspace() {
        let mut m = two();
        m.assign(1, "A");
        m.assign(2, "A");
        let acts = m.move_window(2, 4, &up);
        assert_eq!(acts, vec![Action::Hide(2), Action::Focus(1)]);
        assert_eq!(m.workspace_of(2), Some(4));
        assert!(m.is_hidden(2));
        // Move it back to the active workspace.
        assert_eq!(m.move_window(2, 1, &up), vec![Action::Show(2)]);
        assert!(!m.is_hidden(2));
        // Same workspace: no-op.
        assert!(m.move_window(2, 1, &up).is_empty());
    }

    #[test]
    fn window_moved_between_monitors() {
        let mut m = two();
        m.assign(1, "A");
        m.switch("B", 3, &up);
        assert!(m.assign(1, "A").is_empty());
        assert!(m.assign(1, "B").is_empty());
        assert_eq!(m.monitor_of(1), Some("B"));
        assert_eq!(m.workspace_of(1), Some(3));
        assert!(!m.is_hidden(1));
    }

    #[test]
    fn window_destroyed_while_hidden() {
        let mut m = two();
        m.assign(1, "A");
        m.switch("A", 2, &up);
        assert!(m.is_hidden(1));
        assert!(m.remove(1));
        assert!(!m.is_hidden(1));
        assert!(m.switch("A", 1, &up).is_empty());
        assert!(!m.remove(1));
    }

    #[test]
    fn prune_removes_dead_windows() {
        let mut m = two();
        m.assign(1, "A");
        m.assign(2, "A");
        m.switch("A", 2, &up);
        assert_eq!(m.prune(|w| w != 1), vec![1]);
        assert_eq!(m.switch("A", 1, &up), vec![Action::Show(2), Action::Focus(2)]);
    }

    #[test]
    fn removed_monitor_shows_its_hidden_windows() {
        let mut m = two();
        m.assign(1, "B");
        m.assign(2, "B");
        m.assign(3, "A");
        m.move_window(2, 5, &up);
        m.switch("A", 2, &up);
        assert_eq!(m.hidden_windows(), vec![2, 3]);
        let acts = m.set_monitors(&["A".to_string()]);
        assert_eq!(acts, vec![Action::Show(2)]);
        assert!(!m.is_tracked(1));
        assert!(!m.is_tracked(2));
        assert_eq!(m.hidden_windows(), vec![3]);
        assert_eq!(m.active("A"), Some(2));
        assert_eq!(m.monitor_ids(), vec!["A".to_string()]);
    }

    #[test]
    fn added_monitor_starts_on_workspace_one() {
        let mut m = two();
        m.switch("A", 4, &up);
        m.set_monitors(&["A".to_string(), "B".to_string(), "C".to_string()]);
        assert_eq!(m.active("A"), Some(4));
        assert_eq!(m.active("C"), Some(1));
    }

    #[test]
    fn touch_sets_focus_order() {
        let mut m = two();
        m.assign(1, "A");
        m.assign(2, "A");
        m.touch(1);
        m.switch("A", 2, &up);

        // Window 1 was the most recent, so it gets the focus.
        assert_eq!(
            m.switch("A", 1, &up),
            vec![Action::Show(2), Action::Show(1), Action::Focus(1)]
        );
    }

    #[test]
    fn invisible_windows_are_not_hidden() {
        let mut m = two();
        m.assign(1, "A");
        m.assign(2, "A");
        let acts = m.switch("A", 2, &|w| w != 1);
        assert_eq!(acts, vec![Action::Hide(2)]);
        assert!(!m.is_hidden(1));
        assert!(m.move_window(1, 3, &|_| false).is_empty());
        assert!(!m.is_hidden(1));
    }

    #[test]
    fn visible_window_on_inactive_workspace_moves_to_active() {
        let mut m = two();
        m.assign(1, "A");
        m.switch("A", 2, &|_| false); // window 1 not visible: not hidden
        assert_eq!(m.workspace_of(1), Some(1));
        assert!(m.assign(1, "A").is_empty());
        assert_eq!(m.workspace_of(1), Some(2));
        // A hidden window stays where it is.
        m.assign(2, "A");
        m.switch("A", 3, &up);
        assert!(m.assign(2, "A").is_empty());
        assert_eq!(m.workspace_of(2), Some(2));
    }

    #[test]
    fn active_focus_is_last_window_that_is_not_hidden() {
        let mut m = two();
        m.assign(1, "A");
        m.assign(2, "A");
        assert_eq!(m.active_focus("A"), Some(2));
        m.switch("A", 2, &up);
        assert_eq!(m.active_focus("A"), None);
        m.switch("A", 1, &up);
        m.unmark_hidden(2);
        m.switch("A", 3, &|w| w == 1);
        // Window 2 is not marked hidden but is on workspace 1: not active now.
        assert_eq!(m.active_focus("A"), None);
        assert_eq!(m.active_focus("missing"), None);
    }

    #[test]
    fn unmark_hidden_keeps_window_tracked() {
        let mut m = two();
        m.assign(1, "A");
        m.switch("A", 2, &up);
        assert!(m.unmark_hidden(1));
        assert!(m.is_tracked(1));
        assert!(m.hidden_windows().is_empty());
        assert!(m.switch("A", 1, &up).iter().all(|a| !matches!(a, Action::Show(_))));
    }

    #[test]
    fn show_all_clears_hidden() {
        let mut m = two();
        m.assign(1, "A");
        m.switch("A", 2, &up);
        assert_eq!(m.show_all(), vec![Action::Show(1)]);
        assert!(m.hidden_windows().is_empty());
    }
}
