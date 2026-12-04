//! Pure workspace model. It makes no Win32 calls.
//!
//! Each monitor has its own ordered list of workspaces. A monitor starts with one empty workspace.
//! Invariant: the last workspace is always empty (the "N+1" workspace). Apart from it, only the
//! active workspace can be empty: an empty workspace that is not active is removed at once, and
//! the numbers close the gap. When a window enters the last workspace, a new empty one follows it.
//!
//! Workspace numbers are 1-based in the API and follow the order of the list. They change when a
//! workspace is added in front or removed. A workspace also has a stable id that never changes,
//! for caches (the snapshots of the animation).
//! Each workspace keeps its windows in order of use. The last window is the most recent.

use std::collections::HashSet;

pub type Hwnd = isize;
/// Stable id of a workspace. It is never used again.
pub type WsId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Hide(Hwnd),
    Show(Hwnd),
    Focus(Hwnd),
}

struct Workspace {
    id: WsId,
    windows: Vec<Hwnd>,
}

struct Monitor {
    id: String,
    /// 0-based index of the active workspace.
    active: usize,
    spaces: Vec<Workspace>,
}

/// What a "move to the next workspace" will do. The caller starts the animation with it
/// before it calls `move_to_neighbor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeighborPlan {
    pub monitor: String,
    /// Workspace that is active now.
    pub from: WsId,
    /// Workspace that will be active (it can be a new one).
    pub to: WsId,
    /// +1: the new view is to the right (higher number), -1: to the left.
    pub dir: i32,
}

#[derive(Default)]
pub struct Model {
    monitors: Vec<Monitor>,
    /// Windows that the app hid.
    hidden: HashSet<Hwnd>,
    /// The last workspace id that was used.
    last_id: WsId,
    /// Workspaces that were removed and not yet reported (monitor, id).
    removed: Vec<(String, WsId)>,
}

impl Model {
    pub fn new() -> Self {
        Self::default()
    }

    fn new_workspace(&mut self) -> Workspace {
        self.last_id += 1;
        Workspace { id: self.last_id, windows: Vec::new() }
    }

    fn locate(&self, hwnd: Hwnd) -> Option<(usize, usize, usize)> {
        for (mi, m) in self.monitors.iter().enumerate() {
            for (si, s) in m.spaces.iter().enumerate() {
                if let Some(wi) = s.windows.iter().position(|&w| w == hwnd) {
                    return Some((mi, si, wi));
                }
            }
        }
        None
    }

    fn index(&self, id: &str) -> Option<usize> {
        self.monitors.iter().position(|m| m.id == id)
    }

    /// Keep the invariant. Remove the workspaces that are empty and not active, but keep the
    /// last one. The active index follows the gap. Then, if the last workspace holds a window,
    /// add an empty one after it.
    fn compact(&mut self, mi: usize) {
        let mut i = 0;
        while i + 1 < self.monitors[mi].spaces.len() {
            let m = &mut self.monitors[mi];
            if i != m.active && m.spaces[i].windows.is_empty() {
                let ws = m.spaces.remove(i);
                if i < m.active {
                    m.active -= 1;
                }
                self.removed.push((m.id.clone(), ws.id));
            } else {
                i += 1;
            }
        }
        let m = &mut self.monitors[mi];
        let n = m.spaces.len();
        if n >= 2 && m.spaces[n - 1].windows.is_empty() && m.spaces[n - 2].windows.is_empty() {
            // The active workspace (the only empty one in front) is next to the last one:
            // it is the last one, and the extra empty workspace goes.
            let ws = m.spaces.pop().expect("two workspaces");
            self.removed.push((m.id.clone(), ws.id));
        }
        if self.monitors[mi].spaces.last().is_some_and(|s| !s.windows.is_empty()) {
            let ws = self.new_workspace();
            self.monitors[mi].spaces.push(ws);
        }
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
                for w in m.spaces.iter().flat_map(|s| s.windows.iter()) {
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
            let m = match found {
                Some(m) => m,
                None => Monitor { id: id.clone(), active: 0, spaces: vec![self.new_workspace()] },
            };
            self.monitors.push(m);
        }
        actions
    }

    pub fn monitor_ids(&self) -> Vec<String> {
        self.monitors.iter().map(|m| m.id.clone()).collect()
    }

    /// Number of workspaces of a monitor.
    pub fn workspace_count(&self, monitor: &str) -> usize {
        self.index(monitor).map_or(0, |i| self.monitors[i].spaces.len())
    }

    /// Active workspace number (1-based) of a monitor.
    pub fn active(&self, monitor: &str) -> Option<usize> {
        self.index(monitor).map(|i| self.monitors[i].active + 1)
    }

    /// Id of the active workspace.
    pub fn active_id(&self, monitor: &str) -> Option<WsId> {
        let m = &self.monitors[self.index(monitor)?];
        Some(m.spaces[m.active].id)
    }

    /// Id of workspace number `ws` (1-based).
    pub fn workspace_id(&self, monitor: &str, ws: usize) -> Option<WsId> {
        let m = &self.monitors[self.index(monitor)?];
        m.spaces.get(ws.checked_sub(1)?).map(|s| s.id)
    }

    /// The id that the next new workspace gets.
    pub fn next_workspace_id(&self) -> WsId {
        self.last_id + 1
    }

    /// Workspaces that were removed since the last call, as (monitor, id).
    pub fn take_removed(&mut self) -> Vec<(String, WsId)> {
        std::mem::take(&mut self.removed)
    }

    pub fn monitor_of(&self, hwnd: Hwnd) -> Option<&str> {
        self.locate(hwnd).map(|(mi, _, _)| self.monitors[mi].id.as_str())
    }

    /// Workspace number (1-based) that holds the window.
    pub fn workspace_of(&self, hwnd: Hwnd) -> Option<usize> {
        self.locate(hwnd).map(|(_, si, _)| si + 1)
    }

    /// Id of the workspace that holds the window.
    pub fn workspace_id_of(&self, hwnd: Hwnd) -> Option<WsId> {
        self.locate(hwnd).map(|(mi, si, _)| self.monitors[mi].spaces[si].id)
    }

    #[cfg(test)]
    /// Most recent window of the active workspace of a monitor that is not hidden.
    pub fn active_focus(&self, monitor: &str) -> Option<Hwnd> {
        let m = &self.monitors[self.index(monitor)?];
        m.spaces[m.active].windows.iter().rev().copied().find(|w| !self.hidden.contains(w))
    }

    /// The windows of the active workspace that are not hidden, most recent first.
    pub fn active_candidates(&self, monitor: &str) -> Vec<Hwnd> {
        let Some(i) = self.index(monitor) else { return Vec::new() };
        let m = &self.monitors[i];
        m.spaces[m.active].windows.iter().rev().copied().filter(|w| !self.hidden.contains(w)).collect()
    }

    /// Number of windows of one workspace.
    pub fn window_count(&self, monitor: &str, ws: usize) -> usize {
        match (self.index(monitor), ws.checked_sub(1)) {
            (Some(i), Some(s)) => self.monitors[i].spaces.get(s).map_or(0, |w| w.windows.len()),
            _ => 0,
        }
    }

    /// The windows of one workspace (number from 1), most recent first.
    pub fn workspace_windows(&self, monitor: &str, ws: usize) -> Vec<Hwnd> {
        match (self.index(monitor), ws.checked_sub(1)) {
            (Some(i), Some(s)) => self.monitors[i].spaces.get(s).map_or_else(Vec::new, |w| w.windows.iter().rev().copied().collect()),
            _ => Vec::new(),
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
            .flat_map(|m| m.spaces.iter().flat_map(|s| s.windows.iter().copied()))
            .collect()
    }

    /// Put a window on the active workspace of a monitor.
    /// If the window is on another monitor, move it. If it is on this monitor, do nothing,
    /// except for a window that is visible (not hidden) on an inactive workspace: move it to the active one.
    pub fn assign(&mut self, hwnd: Hwnd, monitor: &str) -> Vec<Action> {
        let Some(target) = self.index(monitor) else {
            return Vec::new();
        };
        let mut old_monitor = None;
        match self.locate(hwnd) {
            // Same monitor: stay, except a visible window on an inactive workspace.
            // That window is not hidden, so it must belong to the active workspace.
            Some((mi, si, _)) if mi == target && (si == self.monitors[mi].active || self.hidden.contains(&hwnd)) => {
                return Vec::new();
            }
            Some((mi, si, wi)) => {
                self.monitors[mi].spaces[si].windows.remove(wi);
                old_monitor = Some(mi);
            }
            None => {}
        }
        let active = self.monitors[target].active;
        self.monitors[target].spaces[active].windows.push(hwnd);
        if let Some(mi) = old_monitor {
            self.compact(mi);
        }
        self.compact(target);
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
                self.monitors[mi].spaces[si].windows.remove(wi);
                self.compact(mi);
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
            let s = &mut self.monitors[mi].spaces[si].windows;
            let w = s.remove(wi);
            s.push(w);
        }
    }

    /// Give up a hide: the window stays tracked but is no longer marked hidden.
    pub fn unmark_hidden(&mut self, hwnd: Hwnd) -> bool {
        self.hidden.remove(&hwnd)
    }

    /// Make workspace index `new` active on monitor `mi`: show its windows, hide the old ones,
    /// focus the most recent window. Then remove the old workspace if it is empty.
    fn activate(&mut self, mi: usize, new: usize, visible: &dyn Fn(Hwnd) -> bool) -> Vec<Action> {
        let mut actions = Vec::new();
        let old = self.monitors[mi].active;
        self.monitors[mi].active = new;
        // Show the new windows first. The desktop never shows between the two steps.
        for &w in &self.monitors[mi].spaces[new].windows {
            if self.hidden.remove(&w) {
                actions.push(Action::Show(w));
            }
        }
        if old != new {
            for &w in &self.monitors[mi].spaces[old].windows {
                if visible(w) && self.hidden.insert(w) {
                    actions.push(Action::Hide(w));
                }
            }
        }
        if let Some(&w) = self.monitors[mi].spaces[new].windows.last() {
            actions.push(Action::Focus(w));
        }
        self.compact(mi);
        actions
    }

    /// Switch the active workspace of one monitor. A number beyond the count does nothing.
    /// If the old workspace is empty, it is removed.
    /// `visible` tells if a window is visible now. The model hides only visible windows.
    /// A window that is not visible (for example a tray app) is never marked hidden. Other monitors do not change.
    pub fn switch(&mut self, monitor: &str, ws: usize, visible: &dyn Fn(Hwnd) -> bool) -> Vec<Action> {
        let Some(mi) = self.index(monitor) else {
            return Vec::new();
        };
        if !(1..=self.monitors[mi].spaces.len()).contains(&ws) || self.monitors[mi].active == ws - 1 {
            return Vec::new();
        }
        self.activate(mi, ws - 1, visible)
    }

    /// Move a window to workspace number `ws` on its own monitor. The view does not change.
    /// A number beyond the count does nothing. A workspace that becomes empty is removed
    /// (unless it is the active one).
    pub fn move_window(&mut self, hwnd: Hwnd, ws: usize, visible: &dyn Fn(Hwnd) -> bool) -> Vec<Action> {
        let Some((mi, si, wi)) = self.locate(hwnd) else {
            return Vec::new();
        };
        if !(1..=self.monitors[mi].spaces.len()).contains(&ws) || si == ws - 1 {
            return Vec::new();
        }
        self.monitors[mi].spaces[si].windows.remove(wi);
        self.monitors[mi].spaces[ws - 1].windows.push(hwnd);
        let mut actions = Vec::new();
        if self.monitors[mi].active == ws - 1 {
            if self.hidden.remove(&hwnd) {
                actions.push(Action::Show(hwnd));
            }
        } else {
            if visible(hwnd) && self.hidden.insert(hwnd) {
                actions.push(Action::Hide(hwnd));
            }
            if let Some(&w) = self.monitors[mi].spaces[self.monitors[mi].active].windows.last() {
                actions.push(Action::Focus(w));
            }
        }
        self.compact(mi);
        actions
    }

    /// What `move_to_neighbor` will do for this window, or None if the model does not know it.
    pub fn neighbor_plan(&self, hwnd: Hwnd, delta: i32) -> Option<NeighborPlan> {
        let (mi, si, _) = self.locate(hwnd)?;
        let m = &self.monitors[mi];
        let target = si as i64 + i64::from(delta.signum());
        // A window that is alone on its workspace and goes to the left edge or to an empty
        // workspace: the move would only swap the two workspaces.
        let empty_target = target >= 0 && m.spaces.get(target as usize).is_some_and(|s| s.windows.is_empty());
        if (target < 0 || target >= m.spaces.len() as i64 || empty_target) && m.spaces[si].windows.len() == 1 {
            return None;
        }
        let to = if target < 0 || target >= m.spaces.len() as i64 {
            self.next_workspace_id()
        } else {
            m.spaces[target as usize].id
        };
        // The index of a new first workspace is -1 here, so compare with the active index.
        let dir = (target - m.active as i64).signum() as i32;
        Some(NeighborPlan { monitor: m.id.clone(), from: m.spaces[m.active].id, to, dir })
    }

    /// Move a window to the previous (`delta` < 0) or next (`delta` > 0) workspace of its monitor.
    /// If there is none, a new one is made at that end (a new first one moves the numbers up).
    /// The view follows the window. The old workspace is removed if it is empty.
    pub fn move_to_neighbor(&mut self, hwnd: Hwnd, delta: i32, visible: &dyn Fn(Hwnd) -> bool) -> Vec<Action> {
        let Some((mi, mut si, wi)) = self.locate(hwnd) else {
            return Vec::new();
        };
        if delta == 0 {
            return Vec::new();
        }
        // A window that is alone on an edge workspace: nothing to do (see `neighbor_plan`).
        if self.neighbor_plan(hwnd, delta).is_none() {
            return Vec::new();
        }
        let target = if delta < 0 {
            if si == 0 {
                let ws = self.new_workspace();
                self.monitors[mi].spaces.insert(0, ws);
                self.monitors[mi].active += 1;
                si += 1;
            }
            si - 1
        } else {
            if si + 1 == self.monitors[mi].spaces.len() {
                let ws = self.new_workspace();
                self.monitors[mi].spaces.push(ws);
            }
            si + 1
        };
        self.monitors[mi].spaces[si].windows.remove(wi);
        self.monitors[mi].spaces[target].windows.push(hwnd);
        self.activate(mi, target, visible)
    }

    #[cfg(test)]
    /// Set the windows of the workspaces of a monitor (test helper). It adds the trailing
    /// empty workspace, as the invariant needs.
    pub fn set_layout(&mut self, monitor: &str, layout: &[&[Hwnd]], active: usize) {
        let mi = self.index(monitor).expect("monitor");
        let spaces: Vec<Workspace> = layout
            .iter()
            .map(|w| {
                let mut ws = self.new_workspace();
                ws.windows = w.to_vec();
                ws
            })
            .collect();
        self.monitors[mi].spaces = spaces;
        self.monitors[mi].active = active;
        self.compact(mi);
    }

    #[cfg(test)]
    pub fn mark_hidden(&mut self, hwnd: Hwnd) {
        self.hidden.insert(hwnd);
    }

    #[cfg(test)]
    /// Show every hidden window and clear the hidden set.
    pub fn show_all(&mut self) -> Vec<Action> {
        let v = self.hidden_windows();
        self.hidden.clear();
        v.into_iter().map(Action::Show).collect()
    }
}

/// Number (1-based) of the neighbor workspace of `active` (1-based) in a list of `count`
/// workspaces, or None at an end. There is no wrap.
pub fn neighbor_number(active: usize, count: usize, delta: i32) -> Option<usize> {
    let n = active as i64 + i64::from(delta.signum());
    (n >= 1 && n <= count as i64 && delta != 0).then_some(n as usize)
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

    /// Monitor A with the given workspaces (the windows of the others are hidden), active 0.
    fn layout_a(layout: &[&[Hwnd]]) -> Model {
        let mut m = two();
        m.set_layout("A", layout, 0);
        for ws in layout.iter().skip(1) {
            for &w in *ws {
                m.mark_hidden(w);
            }
        }
        m
    }

    #[test]
    fn workspace_windows_most_recent_first() {
        let m = layout_a(&[&[1, 2], &[3]]);
        assert_eq!(m.workspace_windows("A", 1), vec![2, 1]);
        assert_eq!(m.workspace_windows("A", 2), vec![3]);
        assert!(m.workspace_windows("A", 3).is_empty());
        assert!(m.workspace_windows("A", 0).is_empty());
        assert!(m.workspace_windows("missing", 1).is_empty());
    }

    #[test]
    fn start_with_one_workspace_per_monitor() {
        let mut m = two();
        assert_eq!(m.workspace_count("A"), 1);
        assert_eq!(m.workspace_count("B"), 1);
        assert_eq!(m.active("A"), Some(1));
        // A new monitor also gets one.
        m.set_monitors(&["A".to_string(), "B".to_string(), "C".to_string()]);
        assert_eq!(m.workspace_count("C"), 1);
        assert_eq!(m.workspace_count("missing"), 0);
    }

    #[test]
    fn switch_hides_old_and_shows_new_on_one_monitor_only() {
        let mut m = layout_a(&[&[1], &[2]]);
        m.assign(10, "B");
        let acts = m.switch("A", 2, &up);
        assert_eq!(acts, vec![Action::Show(2), Action::Hide(1), Action::Focus(2)]);
        assert_eq!(m.active("A"), Some(2));
        assert_eq!(m.active("B"), Some(1));
        assert!(!m.is_hidden(10));
        assert_eq!(m.hidden_windows(), vec![1]);
    }

    #[test]
    fn switch_to_active_or_beyond_count_is_noop() {
        let mut m = layout_a(&[&[1], &[2]]);
        assert!(m.switch("A", 1, &up).is_empty());
        assert!(m.switch("A", 0, &up).is_empty());
        assert!(m.switch("A", 4, &up).is_empty()); // the trailing workspace is number 3
        assert!(m.switch("A", 9, &up).is_empty());
        assert!(m.switch("missing", 2, &up).is_empty());
        assert_eq!(m.active("A"), Some(1));
    }

    #[test]
    fn move_right_goes_to_the_trailing_workspace() {
        let mut m = two();
        m.assign(1, "A");
        m.assign(2, "A");
        // Ids 1 and 2 are the first workspaces of A and B. The trailing workspace of A has id 3.
        assert_eq!(m.next_workspace_id(), 4);
        let plan = m.neighbor_plan(2, 1).expect("plan");
        assert_eq!((plan.dir, plan.from, plan.to), (1, 1, 3));
        let acts = m.move_to_neighbor(2, 1, &up);
        assert_eq!(acts, vec![Action::Hide(1), Action::Focus(2)]);
        // A new trailing workspace follows the one that got the window.
        assert_eq!(m.workspace_count("A"), 3);
        assert_eq!(m.window_count("A", 3), 0);
        assert_eq!(m.active("A"), Some(2));
        assert_eq!(m.workspace_of(2), Some(2));
        assert_eq!(m.workspace_id_of(2), Some(3));
        assert!(m.is_hidden(1));
        assert!(!m.is_hidden(2));
    }

    #[test]
    fn move_left_on_first_creates_and_reindexes() {
        let mut m = layout_a(&[&[1, 2], &[3]]);
        let old_id = m.workspace_id("A", 1).unwrap();
        let plan = m.neighbor_plan(2, -1).expect("plan");
        assert_eq!(plan.dir, -1);
        assert_eq!(plan.from, old_id);
        let acts = m.move_to_neighbor(2, -1, &up);
        assert_eq!(acts, vec![Action::Hide(1), Action::Focus(2)]);
        assert_eq!(m.workspace_count("A"), 4);
        // The new workspace is first. The old numbers moved up.
        assert_eq!(m.active("A"), Some(1));
        assert_eq!(m.workspace_of(2), Some(1));
        assert_eq!(m.workspace_of(1), Some(2));
        assert_eq!(m.workspace_of(3), Some(3));
        assert_eq!(m.workspace_id("A", 2), Some(old_id));
        assert_eq!(m.workspace_id("A", 1), Some(plan.to));
    }

    #[test]
    fn move_to_existing_neighbor_follows_and_removes_empty_old() {
        let mut m = layout_a(&[&[1], &[2]]);
        let acts = m.move_to_neighbor(1, 1, &up);
        assert_eq!(acts, vec![Action::Show(2), Action::Focus(1)]);
        // The old workspace is empty now: removed. Both windows are on one workspace. The
        // trailing workspace stays.
        assert_eq!(m.workspace_count("A"), 2);
        assert_eq!(m.active("A"), Some(1));
        assert_eq!(m.workspace_of(1), Some(1));
        assert_eq!(m.workspace_of(2), Some(1));
        assert!(m.hidden_windows().is_empty());
        assert_eq!(m.take_removed().len(), 1);
    }

    #[test]
    fn empty_workspace_is_removed_on_leave() {
        let mut m = layout_a(&[&[1], &[2]]);
        // Move window 1 away from the active workspace by number: the active one stays, even if empty.
        m.move_window(1, 2, &up);
        assert_eq!(m.workspace_count("A"), 3);
        assert_eq!(m.window_count("A", 1), 0);
        // Leave it: it is removed and the numbers close the gap.
        let acts = m.switch("A", 2, &up);
        assert!(acts.contains(&Action::Focus(1)));
        assert_eq!(m.workspace_count("A"), 2);
        assert_eq!(m.active("A"), Some(1));
        assert_eq!(m.take_removed().len(), 1);
    }

    #[test]
    fn empty_inactive_workspace_after_a_move_is_removed() {
        let mut m = layout_a(&[&[1], &[2], &[3]]);
        m.switch("A", 3, &up); // active is 3, workspaces 1 and 2 hold hidden windows
        m.move_window(2, 3, &up); // workspace 2 is empty and not active
        assert_eq!(m.workspace_count("A"), 3);
        assert_eq!(m.active("A"), Some(2)); // the index follows the gap
        assert_eq!(m.workspace_of(2), Some(2));
        assert_eq!(m.workspace_of(1), Some(1));
    }

    #[test]
    fn never_remove_the_last_or_the_active_workspace() {
        let mut m = two();
        m.assign(1, "A");
        m.remove(1);
        // The active workspace is empty and next to the trailing one: it is the last one.
        assert_eq!(m.workspace_count("A"), 1);
        assert_eq!(m.active("A"), Some(1));
        // Two workspaces, the window of the active one is destroyed: the active one stays.
        let mut m = layout_a(&[&[1], &[2]]);
        m.remove(1);
        assert_eq!(m.workspace_count("A"), 3);
        assert_eq!(m.active("A"), Some(1));
        // The window of the inactive one is destroyed: that workspace goes. The active empty
        // workspace is next to the trailing one, so it is the last one.
        m.remove(2);
        assert_eq!(m.workspace_count("A"), 1);
    }

    #[test]
    fn number_keys_beyond_the_count_do_nothing() {
        let mut m = layout_a(&[&[1], &[2]]);
        assert!(m.move_window(1, 4, &up).is_empty());
        assert!(m.move_window(1, 9, &up).is_empty());
        assert!(m.move_window(1, 0, &up).is_empty());
        assert_eq!(m.workspace_of(1), Some(1));
        assert_eq!(m.workspace_count("A"), 3);
    }

    #[test]
    fn move_window_to_other_workspace() {
        let mut m = layout_a(&[&[1, 2], &[3]]);
        let acts = m.move_window(2, 2, &up);
        assert_eq!(acts, vec![Action::Hide(2), Action::Focus(1)]);
        assert_eq!(m.workspace_of(2), Some(2));
        assert!(m.is_hidden(2));
        // Move it back to the active workspace.
        assert_eq!(m.move_window(2, 1, &up), vec![Action::Show(2)]);
        assert!(!m.is_hidden(2));
        // Same workspace: no-op.
        assert!(m.move_window(2, 1, &up).is_empty());
    }

    #[test]
    fn window_moved_between_monitors() {
        let mut m = layout_a(&[&[1], &[2]]);
        m.set_layout("B", &[&[10], &[11]], 1);
        assert!(m.assign(1, "A").is_empty());
        assert!(m.assign(1, "B").is_empty());
        assert_eq!(m.monitor_of(1), Some("B"));
        assert_eq!(m.workspace_of(1), Some(2));
        assert!(!m.is_hidden(1));
        // Workspace 1 of A is empty but active, so it stays. The trailing one stays too.
        assert_eq!(m.workspace_count("A"), 3);
        assert_eq!(m.workspace_count("B"), 3);
    }

    #[test]
    fn window_leaving_an_inactive_workspace_of_a_monitor_removes_it() {
        let mut m = layout_a(&[&[1], &[2]]);
        m.set_layout("B", &[&[10]], 0);
        // The hidden window 2 is moved to monitor B (assign moves it and shows it).
        assert_eq!(m.assign(2, "B"), vec![Action::Show(2)]);
        assert_eq!(m.workspace_count("A"), 2);
    }

    #[test]
    fn window_destroyed_while_hidden() {
        let mut m = layout_a(&[&[1], &[2]]);
        assert!(m.is_hidden(2));
        assert!(m.remove(2));
        assert!(!m.is_hidden(2));
        assert!(m.switch("A", 3, &up).is_empty()); // the workspace is gone
        assert_eq!(m.workspace_count("A"), 2);
        assert!(!m.remove(2));
    }

    #[test]
    fn prune_removes_dead_windows() {
        let mut m = layout_a(&[&[1], &[2, 3]]);
        assert_eq!(m.prune(|w| w != 2), vec![2]);
        assert_eq!(m.switch("A", 2, &up), vec![Action::Show(3), Action::Hide(1), Action::Focus(3)]);
    }

    #[test]
    fn removed_monitor_shows_its_hidden_windows() {
        let mut m = two();
        m.set_layout("B", &[&[1], &[2]], 0);
        m.mark_hidden(2);
        m.assign(3, "A");
        let acts = m.set_monitors(&["A".to_string()]);
        assert_eq!(acts, vec![Action::Show(2)]);
        assert!(!m.is_tracked(1));
        assert!(!m.is_tracked(2));
        assert!(m.is_tracked(3));
        assert_eq!(m.monitor_ids(), vec!["A".to_string()]);
    }

    #[test]
    fn touch_sets_focus_order() {
        let mut m = layout_a(&[&[1, 2], &[3]]);
        m.touch(1);
        m.switch("A", 2, &up);
        // Window 1 was the most recent, so it gets the focus.
        assert_eq!(
            m.switch("A", 1, &up),
            vec![Action::Show(2), Action::Show(1), Action::Hide(3), Action::Focus(1)]
        );
    }

    #[test]
    fn invisible_windows_are_not_hidden() {
        let mut m = layout_a(&[&[1, 2], &[3]]);
        let acts = m.switch("A", 2, &|w| w != 1);
        assert_eq!(acts, vec![Action::Show(3), Action::Hide(2), Action::Focus(3)]);
        assert!(!m.is_hidden(1));
    }

    #[test]
    fn visible_window_on_inactive_workspace_moves_to_active() {
        let mut m = layout_a(&[&[1], &[2]]);
        m.switch("A", 2, &|_| false); // window 1 not visible: not hidden
        assert_eq!(m.workspace_of(1), Some(1));
        assert!(m.assign(1, "A").is_empty());
        // The window joins the active workspace. The old one is empty and not active: removed.
        // The trailing workspace stays.
        assert_eq!(m.workspace_count("A"), 2);
        assert_eq!(m.workspace_id_of(1), m.workspace_id_of(2));
    }

    #[test]
    fn active_candidates_are_most_recent_first_and_skip_hidden() {
        let mut m = layout_a(&[&[1, 2, 3], &[4]]);
        assert_eq!(m.active_candidates("A"), vec![3, 2, 1]);
        m.mark_hidden(3);
        assert_eq!(m.active_candidates("A"), vec![2, 1]);
        assert!(m.active_candidates("missing").is_empty());
    }

    #[test]
    fn active_focus_is_last_window_that_is_not_hidden() {
        let mut m = layout_a(&[&[1, 2], &[3]]);
        assert_eq!(m.active_focus("A"), Some(2));
        m.mark_hidden(2);
        assert_eq!(m.active_focus("A"), Some(1));
        assert_eq!(m.active_focus("missing"), None);
    }

    #[test]
    fn unmark_hidden_keeps_window_tracked() {
        let mut m = layout_a(&[&[1], &[2]]);
        assert!(m.unmark_hidden(2));
        assert!(m.is_tracked(2));
        assert!(m.hidden_windows().is_empty());
    }

    #[test]
    fn show_all_clears_hidden() {
        let mut m = layout_a(&[&[1], &[2]]);
        assert_eq!(m.show_all(), vec![Action::Show(2)]);
        assert!(m.hidden_windows().is_empty());
    }

    #[test]
    fn neighbor_number_does_not_wrap() {
        assert_eq!(neighbor_number(1, 3, 1), Some(2));
        assert_eq!(neighbor_number(3, 3, -1), Some(2));
        assert_eq!(neighbor_number(3, 3, 1), None);
        assert_eq!(neighbor_number(1, 3, -1), None);
        assert_eq!(neighbor_number(1, 1, 1), None);
        assert_eq!(neighbor_number(1, 3, 0), None);
    }

    #[test]
    fn dead_window_alone_on_the_next_workspace_then_next() {
        // The only window of workspace 2 died. Next must not go to a workspace that is gone.
        let mut m = layout_a(&[&[1], &[2]]);
        let count_before = m.workspace_count("A");
        assert_eq!(count_before, 3);
        assert_eq!(neighbor_number(2, count_before, 1), Some(3)); // a stale read would go there
        m.switch("A", 2, &up);
        m.switch("A", 1, &up);
        assert_eq!(m.prune(|w| w != 2), vec![2]);
        let count = m.workspace_count("A");
        assert_eq!(count, 2);
        // Workspace 2 is the trailing one now. Next from it does nothing.
        assert_eq!(neighbor_number(2, count, 1), None);
        assert!(m.switch("A", 3, &up).is_empty());
    }

    #[test]
    fn a_window_alone_on_an_edge_workspace_does_not_move() {
        let mut m = two();
        m.assign(1, "A");
        // Alone on its workspace, next to the trailing one: both directions are no-ops.
        assert_eq!(m.neighbor_plan(1, 1), None);
        assert_eq!(m.neighbor_plan(1, -1), None);
        assert!(m.move_to_neighbor(1, 1, &up).is_empty());
        assert!(m.move_to_neighbor(1, -1, &up).is_empty());
        assert_eq!(m.workspace_count("A"), 2);
        assert_eq!(m.workspace_id_of(1), Some(1));
        // With a second window on the workspace, the move goes to the trailing one.
        m.assign(2, "A");
        assert!(m.neighbor_plan(1, 1).is_some());
    }

    /// Check the invariant for monitor A: the last workspace is empty. Another empty one can
    /// only be the active one.
    fn assert_invariant(m: &Model, monitor: &str) {
        let n = m.workspace_count(monitor);
        let active = m.active(monitor).unwrap();
        assert_eq!(m.window_count(monitor, n), 0, "the last workspace is empty");
        for i in 1..n {
            assert!(m.window_count(monitor, i) > 0 || i == active, "workspace {i} is empty and not active");
        }
    }

    #[test]
    fn start_state_has_a_trailing_workspace() {
        let mut m = two();
        // A monitor without windows has one empty workspace.
        assert_eq!(m.workspace_count("A"), 1);
        assert_invariant(&m, "A");
        // A monitor with windows has the workspace with the windows and an empty one.
        m.assign(1, "A");
        m.assign(2, "A");
        assert_eq!(m.workspace_count("A"), 2);
        assert_eq!(m.window_count("A", 1), 2);
        assert_invariant(&m, "A");
        assert_eq!(m.workspace_count("B"), 1);
    }

    #[test]
    fn window_in_the_trailing_workspace_adds_a_new_one() {
        let mut m = two();
        m.assign(1, "A");
        assert!(m.switch("A", 2, &up).contains(&Action::Hide(1)));
        // A new window opens while the trailing workspace is active.
        m.assign(2, "A");
        assert_eq!(m.workspace_of(2), Some(2));
        assert_eq!(m.workspace_count("A"), 3);
        assert_invariant(&m, "A");
        // A move into the trailing workspace does the same.
        m.move_window(2, 3, &up);
        assert_eq!(m.window_count("A", 3), 1);
        assert_eq!(m.workspace_count("A"), 4); // workspace 2 is empty and active
        assert_invariant(&m, "A");
        // A window from another monitor does the same.
        m.set_layout("B", &[&[10]], 0);
        m.assign(10, "A");
        assert_invariant(&m, "A");
        assert_invariant(&m, "B");
    }

    #[test]
    fn leaving_the_trailing_workspace_keeps_it() {
        let mut m = two();
        m.assign(1, "A");
        m.switch("A", 2, &up);
        m.switch("A", 1, &up);
        assert_eq!(m.workspace_count("A"), 2);
        assert_eq!(m.window_count("A", 2), 0);
        assert_invariant(&m, "A");
        assert!(m.take_removed().is_empty());
    }

    #[test]
    fn the_last_occupied_workspace_is_removed_when_it_gets_empty() {
        let mut m = layout_a(&[&[1], &[2]]);
        assert_eq!(m.workspace_count("A"), 3);
        // Window 2 closes while workspace 1 is active: workspace 2 goes, one trailing stays.
        m.remove(2);
        assert_eq!(m.workspace_count("A"), 2);
        assert_invariant(&m, "A");
        // The same for a window that moves away.
        let mut m = layout_a(&[&[1], &[2]]);
        m.set_layout("B", &[&[10]], 0);
        m.assign(2, "B");
        assert_eq!(m.workspace_count("A"), 2);
        assert_invariant(&m, "A");
        // An active empty workspace next to the trailing one is the last one.
        let mut m = layout_a(&[&[1]]);
        m.remove(1);
        assert_eq!(m.workspace_count("A"), 1);
        assert_invariant(&m, "A");
    }

    #[test]
    fn leaving_an_empty_middle_workspace_for_the_trailing_one() {
        let mut m = layout_a(&[&[1], &[2]]);
        m.remove(1); // workspace 1 is empty and active, in the middle
        assert_eq!(m.workspace_count("A"), 3);
        m.switch("A", 3, &up);
        // The empty middle workspace goes. The trailing one stays and is active.
        assert_eq!(m.workspace_count("A"), 2);
        assert_eq!(m.active("A"), Some(2));
        assert_eq!(m.window_count("A", 1), 1);
        assert_invariant(&m, "A");
        // Leave the active empty last workspace for the one with the window: it stays.
        m.switch("A", 1, &up);
        assert_eq!(m.workspace_count("A"), 2);
        assert_invariant(&m, "A");
    }

    #[test]
    fn random_operations_keep_the_invariant() {
        let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let names = ["A", "B", "C"];
        let mut m = Model::new();
        let mut mons: Vec<String> = vec!["A".into(), "B".into()];
        m.set_monitors(&mons);
        for step in 0..600 {
            let hw = 1 + next(12) as Hwnd;
            let mon = names[next(3) as usize];
            match next(7) {
                0 | 1 => {
                    m.assign(hw, mon);
                }
                2 => {
                    m.remove(hw);
                }
                3 => {
                    let n = 1 + next(5) as usize;
                    m.switch(mon, n, &up);
                }
                4 => {
                    let delta = if next(2) == 0 { -1 } else { 1 };
                    m.move_to_neighbor(hw, delta, &up);
                }
                5 => {
                    let n = 1 + next(5) as usize;
                    m.move_window(hw, n, &up);
                }
                _ => {
                    mons = names.iter().filter(|_| next(3) != 0).map(|s| s.to_string()).collect();
                    if mons.is_empty() {
                        mons.push("A".into());
                    }
                    m.set_monitors(&mons);
                }
            }
            let tracked = m.tracked_windows();
            let unique: HashSet<Hwnd> = tracked.iter().copied().collect();
            assert_eq!(tracked.len(), unique.len(), "step {step}: a window is twice in the model");
            assert!(m.hidden_windows().iter().all(|w| unique.contains(w)), "step {step}: hidden window is not tracked");
            for id in m.monitor_ids() {
                assert_invariant(&m, &id);
            }
            m.take_removed();
        }
    }

    #[test]
    fn next_from_the_last_occupied_goes_to_the_trailing_workspace() {
        let m = layout_a(&[&[1], &[2]]);
        let count = m.workspace_count("A");
        assert_eq!(count, 3);
        assert_eq!(neighbor_number(2, count, 1), Some(3));
        // On the trailing workspace, next does nothing.
        assert_eq!(neighbor_number(3, count, 1), None);
    }

    #[test]
    fn move_right_from_the_last_occupied_uses_the_trailing_workspace() {
        let mut m = layout_a(&[&[1], &[2, 3]]);
        m.switch("A", 2, &up);
        let trailing = m.workspace_id("A", 3).unwrap();
        let plan = m.neighbor_plan(3, 1).expect("plan");
        assert_eq!(plan.to, trailing);
        m.move_to_neighbor(3, 1, &up);
        assert_eq!(m.workspace_id_of(3), Some(trailing));
        assert_eq!(m.active("A"), Some(3));
        assert_eq!(m.workspace_count("A"), 4);
        assert_invariant(&m, "A");
        // The only window of the last occupied workspace does not move.
        assert_eq!(m.neighbor_plan(3, 1), None);
        // Left at the left edge still makes a new workspace.
        m.switch("A", 1, &up);
        let before = m.workspace_count("A");
        assert!(m.neighbor_plan(1, -1).is_none()); // alone: no move
        m.assign(4, "A");
        m.move_to_neighbor(4, -1, &up);
        assert_eq!(m.workspace_count("A"), before + 1);
        assert_eq!(m.workspace_of(4), Some(1));
        assert_invariant(&m, "A");
    }

    #[test]
    fn workspace_ids_are_stable_and_never_reused() {
        let mut m = two();
        m.assign(1, "A");
        m.assign(2, "A");
        let first = m.active_id("A").unwrap();
        m.move_to_neighbor(2, 1, &up); // a new workspace; window 1 stays on the first one
        let second = m.active_id("A").unwrap();
        assert_ne!(first, second);
        assert_eq!(m.workspace_count("A"), 3);
        // Window 1 closes: the first workspace is empty and not active, so it is removed.
        m.remove(1);
        assert_eq!(m.workspace_count("A"), 2);
        assert_eq!(m.active_id("A"), Some(second));
        assert!(m.next_workspace_id() > second);
        assert!(m.take_removed().iter().any(|(mon, id)| mon == "A" && *id == first));
    }
}
