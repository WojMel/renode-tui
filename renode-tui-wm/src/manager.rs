//! Tabs, focus, and the [`WindowManager`] facade.
//!
//! Each tab owns a split [`tree`](crate::tree) and a focused pane. The
//! manager mints [`PaneId`]s; the application attaches content to them and
//! drops content for ids reported closed.

use std::collections::HashMap;

use ratatui::layout::{Direction, Position, Rect};

use crate::tree::{Node, PaneId};

/// Cardinal direction for focus movement, resizing, and pane swaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDir {
    Left,
    Right,
    Up,
    Down,
}

impl NavDir {
    /// Split axis a border move in this direction applies to.
    fn axis(self) -> Direction {
        match self {
            Self::Left | Self::Right => Direction::Horizontal,
            Self::Up | Self::Down => Direction::Vertical,
        }
    }

    /// Border movement sign: left/up shrink the first child's share.
    fn sign(self) -> f32 {
        match self {
            Self::Left | Self::Up => -1.0,
            Self::Right | Self::Down => 1.0,
        }
    }
}

/// One tab: a named split tree plus the focused pane inside it.
#[derive(Debug, Clone)]
pub struct Tab {
    /// Tab title shown in the tab bar.
    pub name: String,
    root: Node,
    focus: PaneId,
}

impl Tab {
    /// Returns the focused pane of this tab.
    pub fn focus(&self) -> PaneId {
        self.focus
    }

    /// Returns the tab's split tree.
    pub fn root(&self) -> &Node {
        &self.root
    }

    /// Returns all pane ids in pre-order.
    pub fn panes(&self) -> Vec<PaneId> {
        self.root.leaves()
    }
}

/// What happened to pane contents when something closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    /// One pane closed; the tree collapsed around it.
    ClosedPane {
        /// Content the application must drop.
        closed: PaneId,
    },
    /// The whole tab closed with these panes in it.
    ClosedTab {
        /// Contents the application must drop.
        closed: Vec<PaneId>,
    },
    /// The last pane of the last tab was replaced with a fresh one, so the
    /// application always has somewhere to render.
    ReplacedPane {
        /// Content the application must drop.
        closed: PaneId,
        /// Fresh pane the application must create content for.
        opened: PaneId,
    },
}

/// Tabbed tiling window manager.
///
/// Owns structure, focus, and geometry. Pane contents live in the
/// application, keyed by [`PaneId`].
#[derive(Debug)]
pub struct WindowManager {
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    last_layout: HashMap<PaneId, Rect>,
}

impl WindowManager {
    /// Creates a manager with a single tab holding a single pane.
    pub fn new() -> Self {
        let mut manager = Self {
            tabs: Vec::new(),
            active: 0,
            next_id: 0,
            last_layout: HashMap::new(),
        };
        let first = manager.mint();
        manager.tabs.push(Tab {
            name: "1".to_owned(),
            root: Node::leaf(first),
            focus: first,
        });
        manager
    }

    /// Returns the active tab.
    pub fn active_tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    /// Returns all tabs in order.
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    /// Returns the index of the active tab.
    pub fn active_index(&self) -> usize {
        self.active
    }

    /// Returns the focused pane of the active tab.
    pub fn focused(&self) -> PaneId {
        self.active_tab().focus
    }

    /// Opens a new tab with a single fresh pane and focuses it.
    /// Returns the new pane id for content creation.
    pub fn new_tab(&mut self, name: String) -> PaneId {
        let opened = self.mint();
        self.tabs.push(Tab {
            name,
            root: Node::leaf(opened),
            focus: opened,
        });
        self.active = self.tabs.len() - 1;
        opened
    }

    /// Renames the active tab.
    pub fn rename_active_tab(&mut self, name: String) {
        self.tabs[self.active].name = name;
    }

    /// Focuses tab `index`. Returns `false` when out of range.
    pub fn set_active_tab(&mut self, index: usize) -> bool {
        if index < self.tabs.len() {
            self.active = index;
            true
        } else {
            false
        }
    }

    /// Focuses the next tab, wrapping around.
    pub fn next_tab(&mut self) {
        self.active = (self.active + 1) % self.tabs.len();
    }

    /// Focuses the previous tab, wrapping around.
    pub fn prev_tab(&mut self) {
        self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
    }

    /// Closes the active tab, dropping all its panes.
    ///
    /// Closing the only tab resets it to a single fresh pane instead, so
    /// there is always somewhere to render.
    pub fn close_active_tab(&mut self) -> CloseOutcome {
        if self.tabs.len() == 1 {
            let closed = self.tabs[0].focus;
            let opened = self.mint();
            self.tabs[0].root = Node::leaf(opened);
            self.tabs[0].focus = opened;
            return CloseOutcome::ReplacedPane { closed, opened };
        }
        let removed = self.tabs.remove(self.active);
        self.active = self.active.min(self.tabs.len() - 1);
        CloseOutcome::ClosedTab {
            closed: removed.root.leaves(),
        }
    }

    /// Splits the focused pane along `axis`, focusing the new (second) pane.
    /// Returns the new pane id for content creation.
    pub fn split_focused(&mut self, axis: Direction) -> PaneId {
        let focused = self.tabs[self.active].focus;
        let opened = self.mint();
        let placed = self.split_leaf(focused, axis, opened);
        debug_assert!(placed);
        self.tabs[self.active].focus = opened;
        opened
    }

    /// Mints a fresh pane id without attaching it anywhere.
    ///
    /// For asynchronous creation flows: mint first, open the stream, then
    /// attach with [`WindowManager::split_leaf`] once it is ready.
    pub fn mint_id(&mut self) -> PaneId {
        self.mint()
    }

    /// Splits `target` along `axis`, placing the pre-minted `id` as the
    /// second child. Focus is unchanged. Returns `false` when `target` is
    /// not in the active tab.
    pub fn split_leaf(&mut self, target: PaneId, axis: Direction, id: PaneId) -> bool {
        let node = Node::Split {
            axis,
            ratio: 0.5,
            first: Box::new(Node::leaf(target)),
            second: Box::new(Node::leaf(id)),
        };
        self.tabs[self.active].root.replace(target, node)
    }

    /// Closes the focused pane, collapsing the tree around it.
    pub fn close_focused(&mut self) -> CloseOutcome {
        let tab = &mut self.tabs[self.active];
        if tab.root.leaves().len() == 1 {
            return self.close_active_tab();
        }
        let closed = tab.focus;
        let root = std::mem::replace(&mut tab.root, Node::leaf(closed));
        tab.root = Node::remove(root, closed).expect("focused leaf is present");
        // Focus the surviving pane nearest to where the closed one was.
        let hint = self.last_layout.get(&closed).copied();
        tab.focus = nearest_leaf(&tab.root.leaves(), &self.last_layout, hint);
        CloseOutcome::ClosedPane { closed }
    }

    /// Moves the nearest border in `dir` by `delta` (fraction of the split).
    /// Returns `false` when nothing could move (e.g. a lone pane).
    pub fn resize_focused(&mut self, dir: NavDir, delta: f32) -> bool {
        let tab = &mut self.tabs[self.active];
        tab.root.resize(tab.focus, dir.axis(), dir.sign(), delta)
    }

    /// Moves focus to the nearest pane in `dir`. Returns `false` when there
    /// is no pane in that direction.
    pub fn focus_direction(&mut self, dir: NavDir) -> bool {
        if let Some(target) = self.neighbor_in(dir) {
            self.tabs[self.active].focus = target;
            true
        } else {
            false
        }
    }

    /// Swaps the focused pane with its nearest neighbor in `dir`.
    /// Focus stays with the moved content. Returns `false` when there is no
    /// neighbor in that direction.
    pub fn swap_focused(&mut self, dir: NavDir) -> bool {
        if let Some(target) = self.neighbor_in(dir) {
            let tab = &mut self.tabs[self.active];
            let focused = tab.focus;
            tab.root.swap_ids(focused, target);
            true
        } else {
            false
        }
    }

    /// Focuses `id` when it belongs to the active tab.
    pub fn focus_pane(&mut self, id: PaneId) -> bool {
        if self.active_tab().root.contains(id) {
            self.tabs[self.active].focus = id;
            true
        } else {
            false
        }
    }

    /// Lays out the active tab inside `area`, caching leaf areas for
    /// hit-testing ([`WindowManager::pane_at`]) and directional navigation.
    pub fn layout(&mut self, area: Rect) -> Vec<(PaneId, Rect)> {
        let areas = self.tabs[self.active].root.areas(area);
        self.last_layout = areas.iter().copied().collect();
        areas
    }

    /// Returns the cached area of a pane from the last [`WindowManager::layout`].
    pub fn leaf_area(&self, id: PaneId) -> Option<Rect> {
        self.last_layout.get(&id).copied()
    }

    /// Returns all cached leaf areas from the last [`WindowManager::layout`].
    pub fn cached_layout(&self) -> Vec<(PaneId, Rect)> {
        self.last_layout
            .iter()
            .map(|(id, area)| (*id, *area))
            .collect()
    }

    /// Hit-tests a terminal position against the last layout.
    pub fn pane_at(&self, position: Position) -> Option<PaneId> {
        self.last_layout
            .iter()
            .find_map(|(id, area)| area.contains(position).then_some(*id))
    }

    /// Finds the nearest pane to `focused` in `dir` using cached geometry.
    fn neighbor_in(&self, dir: NavDir) -> Option<PaneId> {
        let focused = self.tabs[self.active].focus;
        let current = self.last_layout.get(&focused)?;
        let mut best: Option<(PaneId, u16, u16)> = None;
        for (id, rect) in &self.last_layout {
            if *id == focused {
                continue;
            }
            let (gap, overlap) = match dir {
                NavDir::Left if rect.x + rect.width <= current.x => (
                    current.x - (rect.x + rect.width),
                    overlap(current.y, current.height, rect.y, rect.height),
                ),
                NavDir::Right if rect.x >= current.x + current.width => (
                    rect.x - (current.x + current.width),
                    overlap(current.y, current.height, rect.y, rect.height),
                ),
                NavDir::Up if rect.y + rect.height <= current.y => (
                    current.y - (rect.y + rect.height),
                    overlap(current.x, current.width, rect.x, rect.width),
                ),
                NavDir::Down if rect.y >= current.y + current.height => (
                    rect.y - (current.y + current.height),
                    overlap(current.x, current.width, rect.x, rect.width),
                ),
                _ => continue,
            };
            if overlap == 0 {
                continue;
            }
            let replace = match best {
                None => true,
                Some((_, best_gap, best_overlap)) => {
                    gap < best_gap || (gap == best_gap && overlap > best_overlap)
                }
            };
            if replace {
                best = Some((*id, gap, overlap));
            }
        }
        best.map(|(id, _, _)| id)
    }

    fn mint(&mut self) -> PaneId {
        let id = PaneId::new(self.next_id);
        self.next_id += 1;
        id
    }
}

impl Default for WindowManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Length of the overlap between two 1-D ranges (`start`, `len`).
fn overlap(first_start: u16, first_len: u16, second_start: u16, second_len: u16) -> u16 {
    let end = (first_start + first_len).min(second_start + second_len);
    let start = first_start.max(second_start);
    end.saturating_sub(start)
}

/// Picks the surviving leaf nearest to `hint` (center distance), falling back
/// to the first leaf when there is no cached geometry.
fn nearest_leaf(panes: &[PaneId], layout: &HashMap<PaneId, Rect>, hint: Option<Rect>) -> PaneId {
    let Some(hint) = hint else {
        return panes[0];
    };
    let center = (hint.x + hint.width / 2, hint.y + hint.height / 2);
    panes
        .iter()
        .min_by_key(|id| {
            layout
                .get(id)
                .map_or(u32::MAX, |rect| rect_distance(rect, center))
        })
        .copied()
        .unwrap_or(panes[0])
}

/// Squared center distance between a rect and a point.
fn rect_distance(rect: &Rect, point: (u16, u16)) -> u32 {
    let center = (rect.x + rect.width / 2, rect.y + rect.height / 2);
    let dx = center.0.abs_diff(point.0) as u32;
    let dy = center.1.abs_diff(point.1) as u32;
    dx * dx + dy * dy
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager_with_two_panes() -> WindowManager {
        let mut wm = WindowManager::new();
        wm.layout(Rect::new(0, 0, 100, 40));
        wm.split_focused(Direction::Horizontal);
        wm.layout(Rect::new(0, 0, 100, 40));
        wm
    }

    #[test]
    fn starts_with_one_tab_and_pane() {
        let wm = WindowManager::new();
        assert_eq!(wm.tabs().len(), 1);
        assert_eq!(wm.active_tab().panes().len(), 1);
        assert_eq!(wm.focused(), wm.active_tab().focus());
    }

    #[test]
    fn split_focuses_new_pane_and_halves_area() {
        let mut wm = manager_with_two_panes();
        let panes = wm.active_tab().panes();
        assert_eq!(panes.len(), 2);
        assert_eq!(wm.focused(), panes[1]);
        let areas = wm.layout(Rect::new(0, 0, 100, 40));
        assert_eq!(areas[0].1, Rect::new(0, 0, 50, 40));
        assert_eq!(areas[1].1, Rect::new(50, 0, 50, 40));
    }

    #[test]
    fn directional_focus_moves_between_panes() {
        let mut wm = manager_with_two_panes();
        assert!(wm.focus_direction(NavDir::Left));
        assert_eq!(wm.focused(), wm.active_tab().panes()[0]);
        assert!(!wm.focus_direction(NavDir::Left));
        assert!(wm.focus_direction(NavDir::Right));
    }

    #[test]
    fn close_focused_collapses_and_refocuses() {
        let mut wm = manager_with_two_panes();
        let closed = wm.focused();
        let outcome = wm.close_focused();
        assert_eq!(outcome, CloseOutcome::ClosedPane { closed });
        assert_eq!(wm.active_tab().panes().len(), 1);
    }

    #[test]
    fn close_last_pane_of_last_tab_replaces_it() {
        let mut wm = WindowManager::new();
        let closed = wm.focused();
        match wm.close_focused() {
            CloseOutcome::ReplacedPane { closed: c, opened } => {
                assert_eq!(c, closed);
                assert_eq!(wm.focused(), opened);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(wm.active_tab().panes().len(), 1);
    }

    #[test]
    fn close_last_pane_of_tab_closes_tab() {
        let mut wm = WindowManager::new();
        wm.new_tab("2".to_owned());
        assert_eq!(wm.tabs().len(), 2);
        match wm.close_focused() {
            CloseOutcome::ClosedTab { closed } => assert_eq!(closed.len(), 1),
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(wm.tabs().len(), 1);
    }

    #[test]
    fn tabs_cycle_and_rename() {
        let mut wm = WindowManager::new();
        wm.new_tab("two".to_owned());
        wm.new_tab("three".to_owned());
        assert_eq!(wm.active_index(), 2);
        wm.next_tab();
        assert_eq!(wm.active_index(), 0);
        wm.prev_tab();
        assert_eq!(wm.active_index(), 2);
        wm.rename_active_tab("renamed".to_owned());
        assert_eq!(wm.active_tab().name, "renamed");
        assert!(wm.set_active_tab(1));
        assert!(!wm.set_active_tab(99));
    }

    #[test]
    fn swap_focused_exchanges_positions() {
        let mut wm = manager_with_two_panes();
        let right = wm.focused();
        assert!(wm.swap_focused(NavDir::Left));
        // Focus stays with the moved content…
        assert_eq!(wm.focused(), right);
        // …which is now on the left.
        let areas = wm.layout(Rect::new(0, 0, 100, 40));
        assert_eq!(areas[0].0, right);
    }

    #[test]
    fn resize_moves_border_and_reports_lone_pane() {
        let mut wm = WindowManager::new();
        wm.layout(Rect::new(0, 0, 100, 40));
        assert!(!wm.resize_focused(NavDir::Right, 0.1));
        wm.split_focused(Direction::Horizontal);
        assert!(wm.resize_focused(NavDir::Right, 0.1));
        let areas = wm.layout(Rect::new(0, 0, 100, 40));
        assert_eq!(areas[0].1.width, 60);
        assert_eq!(areas[1].1.width, 40);
    }

    #[test]
    fn split_leaf_places_pre_minted_id() {
        let mut wm = WindowManager::new();
        wm.layout(Rect::new(0, 0, 100, 40));
        let target = wm.focused();
        let id = wm.mint_id();
        assert!(wm.split_leaf(target, Direction::Vertical, id));
        // Focus is unchanged by the targeted split.
        assert_eq!(wm.focused(), target);
        assert_eq!(wm.active_tab().panes(), vec![target, id]);
        // Unknown target fails without touching the tree.
        let spare = wm.mint_id();
        assert!(!wm.split_leaf(PaneId::new(999), Direction::Vertical, spare));
        assert_eq!(wm.active_tab().panes().len(), 2);
    }

    #[test]
    fn cached_layout_matches_last_layout_call() {
        let mut wm = manager_with_two_panes();
        let from_layout = wm.layout(Rect::new(0, 0, 100, 40));
        let mut cached = wm.cached_layout();
        let mut expected = from_layout;
        cached.sort_by_key(|(id, _)| id.get());
        expected.sort_by_key(|(id, _)| id.get());
        assert_eq!(cached, expected);
    }

    #[test]
    fn hit_testing_finds_panes() {
        let wm = manager_with_two_panes();
        let panes = wm.active_tab().panes();
        assert_eq!(wm.pane_at(Position::new(10, 10)), Some(panes[0]));
        assert_eq!(wm.pane_at(Position::new(90, 10)), Some(panes[1]));
        assert_eq!(wm.pane_at(Position::new(200, 200)), None);
    }

    #[test]
    fn focus_pane_rejects_foreign_ids() {
        let mut wm = manager_with_two_panes();
        let foreign = PaneId::new(999);
        assert!(!wm.focus_pane(foreign));
        let first = wm.active_tab().panes()[0];
        assert!(wm.focus_pane(first));
        assert_eq!(wm.focused(), first);
    }
}
