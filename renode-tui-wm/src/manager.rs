//! Tabs, focus, and the [`WindowManager`] facade.
//!
//! Each tab owns a split [`tree`](crate::tree) and a focused pane. The
//! manager mints [`PaneId`]s; the application attaches content to them and
//! drops content for ids reported closed.

use std::collections::HashMap;

use ratatui::layout::{Direction, Position, Rect};

use crate::tree::{GroupId, Node, PaneId};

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

    /// Movement sense: right/down place the moved pane second.
    fn positive(self) -> bool {
        match self {
            Self::Right | Self::Down => true,
            Self::Left | Self::Up => false,
        }
    }
}

/// What is selected in a tab: a single pane or a whole split group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// A single pane (receives keystrokes when interactive).
    Pane(PaneId),
    /// A split group; commands apply to the whole subtree.
    Group(GroupId),
}

/// One tab: a named split tree plus the current selection inside it.
#[derive(Debug, Clone)]
pub struct Tab {
    /// Tab title shown in the tab bar.
    pub name: String,
    root: Node,
    focus: Focus,
}

impl Tab {
    /// Returns the current selection of this tab.
    pub fn selection(&self) -> Focus {
        self.focus
    }

    /// Returns the focused pane: the selection itself, or the first leaf
    /// under a selected group (used for input routing and scrolling).
    pub fn focus(&self) -> PaneId {
        match self.focus {
            Focus::Pane(id) => id,
            Focus::Group(gid) => self
                .group_panes(gid)
                .into_iter()
                .next()
                .unwrap_or_else(|| self.panes()[0]),
        }
    }

    /// Returns the tab's split tree.
    pub fn root(&self) -> &Node {
        &self.root
    }

    /// Returns all pane ids in pre-order.
    pub fn panes(&self) -> Vec<PaneId> {
        self.root.leaves()
    }

    /// Returns the member panes of a group in pre-order.
    pub fn group_panes(&self, group: GroupId) -> Vec<PaneId> {
        let Some(path) = self.root.path_to_group(group) else {
            return Vec::new();
        };
        self.root
            .node_at(&path)
            .map_or(Vec::new(), |node| node.leaves())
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
    /// A whole group closed; the tree collapsed around it.
    ClosedGroup {
        /// Contents the application must drop.
        closed: Vec<PaneId>,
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
            focus: Focus::Pane(first),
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

    /// Returns the current selection of the active tab.
    pub fn selection(&self) -> Focus {
        self.active_tab().focus
    }

    /// Returns the focused pane of the active tab: the selection itself,
    /// or the first leaf under a selected group.
    pub fn focused(&self) -> PaneId {
        self.active_tab().focus()
    }

    /// Opens a new tab with a single fresh pane and focuses it.
    /// Returns the new pane id for content creation.
    pub fn new_tab(&mut self, name: String) -> PaneId {
        let opened = self.mint();
        self.tabs.push(Tab {
            name,
            root: Node::leaf(opened),
            focus: Focus::Pane(opened),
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
            let closed = self.tabs[0].focus();
            let opened = self.mint();
            self.tabs[0].root = Node::leaf(opened);
            self.tabs[0].focus = Focus::Pane(opened);
            return CloseOutcome::ReplacedPane { closed, opened };
        }
        let removed = self.tabs.remove(self.active);
        self.active = self.active.min(self.tabs.len() - 1);
        CloseOutcome::ClosedTab {
            closed: removed.root.leaves(),
        }
    }

    /// Splits the selection along `axis`, focusing the new (second) pane.
    /// A selected group is wrapped as a whole. Returns the new pane id.
    pub fn split_focused(&mut self, axis: Direction) -> PaneId {
        let opened = self.mint();
        match self.tabs[self.active].focus {
            Focus::Pane(focused) => {
                let placed = self.split_leaf(focused, axis, opened);
                debug_assert!(placed);
            }
            Focus::Group(group) => {
                let new_group = self.mint_group();
                let tab = &mut self.tabs[self.active];
                if let Some(path) = tab.root.path_to_group(group)
                    && let Some(node) = tab.root.node_at_mut(&path)
                {
                    node.wrap(new_group, axis, 0.5, opened, false);
                }
            }
        }
        self.tabs[self.active].focus = Focus::Pane(opened);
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
        let new_group = self.mint_group();
        let node = Node::Split {
            id: new_group,
            axis,
            ratio: 0.5,
            first: Box::new(Node::leaf(target)),
            second: Box::new(Node::leaf(id)),
        };
        self.tabs[self.active].root.replace(target, node)
    }

    /// Closes `id` wherever it lives, without changing the active tab.
    /// Returns the outcome, or `None` when the id is unknown.
    pub fn close_pane(&mut self, id: PaneId) -> Option<CloseOutcome> {
        let tab_idx = self.tabs.iter().position(|tab| tab.root.contains(id))?;
        if self.tabs[tab_idx].root.leaves().len() == 1 {
            if self.tabs.len() == 1 {
                let opened = self.mint();
                self.tabs[tab_idx].root = Node::leaf(opened);
                self.tabs[tab_idx].focus = Focus::Pane(opened);
                return Some(CloseOutcome::ReplacedPane { closed: id, opened });
            }
            let removed = self.tabs.remove(tab_idx);
            if self.active >= self.tabs.len() {
                self.active = self.tabs.len() - 1;
            } else if tab_idx < self.active {
                self.active -= 1;
            }
            return Some(CloseOutcome::ClosedTab {
                closed: removed.root.leaves(),
            });
        }
        let tab = &mut self.tabs[tab_idx];
        let root = std::mem::replace(&mut tab.root, Node::leaf(id));
        tab.root = Node::remove(root, id).expect("pane is present");
        let hint = self.last_layout.get(&id).copied();
        tab.focus = match tab.focus {
            Focus::Pane(focused) if focused == id => {
                Focus::Pane(nearest_leaf(&tab.root.leaves(), &self.last_layout, hint))
            }
            Focus::Group(group) if !tab.root.contains_group(group) => {
                Focus::Pane(nearest_leaf(&tab.root.leaves(), &self.last_layout, hint))
            }
            focus => focus,
        };
        Some(CloseOutcome::ClosedPane { closed: id })
    }

    /// Closes the current selection, collapsing the tree around it.
    /// Closing the last pane of a tab closes the tab instead.
    pub fn close_focused(&mut self) -> CloseOutcome {
        if let Focus::Group(group) = self.tabs[self.active].focus
            && self.tabs[self.active].root.path_to_group(group).is_none()
        {
            self.fix_focus();
        }
        match self.tabs[self.active].focus {
            Focus::Pane(_) => self.close_focused_pane(),
            Focus::Group(group) => self.close_group(group),
        }
    }

    /// Closes the focused pane, collapsing the tree around it.
    fn close_focused_pane(&mut self) -> CloseOutcome {
        let tab = &mut self.tabs[self.active];
        if tab.root.leaves().len() == 1 {
            return self.close_active_tab();
        }
        let closed = tab.focus();
        let root = std::mem::replace(&mut tab.root, Node::leaf(closed));
        tab.root = Node::remove(root, closed).expect("focused leaf is present");
        // Focus the surviving pane nearest to where the closed one was.
        let hint = self.last_layout.get(&closed).copied();
        tab.focus = Focus::Pane(nearest_leaf(&tab.root.leaves(), &self.last_layout, hint));
        CloseOutcome::ClosedPane { closed }
    }

    /// Closes a whole group, collapsing the tree around it.
    /// Closing the root group closes the tab instead.
    fn close_group(&mut self, group: GroupId) -> CloseOutcome {
        let path = self.tabs[self.active].root.path_to_group(group);
        match path {
            // Unknown or root group: root closes the whole tab.
            None => self.close_active_tab(),
            Some(path) if path.is_empty() => self.close_active_tab(),
            Some(path) => {
                let tab = &mut self.tabs[self.active];
                let removed = tab.root.take_at(&path).expect("group path is valid");
                let closed = removed.leaves();
                tab.focus = Focus::Pane(nearest_leaf(&tab.root.leaves(), &self.last_layout, None));
                CloseOutcome::ClosedGroup { closed }
            }
        }
    }

    /// Moves the nearest border in `dir` by `delta` (fraction of the split).
    /// Returns `false` when nothing could move (e.g. a lone pane).
    pub fn resize_focused(&mut self, dir: NavDir, delta: f32) -> bool {
        let tab = &mut self.tabs[self.active];
        let anchor = tab.focus();
        tab.root.resize(anchor, dir.axis(), dir.sign(), delta)
    }

    /// Moves focus to the nearest pane in `dir`. A selected group moves as
    /// a whole for neighbor search but focus always lands on a pane.
    /// Returns `false` when there is no pane in that direction.
    pub fn focus_direction(&mut self, dir: NavDir) -> bool {
        let (current, exclude) = match self.tabs[self.active].focus {
            Focus::Pane(focused) => match self.last_layout.get(&focused) {
                Some(rect) => (*rect, None),
                None => return false,
            },
            Focus::Group(group) => match self.group_rect(group) {
                Some(rect) => (rect, Some(group)),
                None => return false,
            },
        };
        if let Some(target) = self.neighbor_in_rect(dir, current, exclude) {
            self.tabs[self.active].focus = Focus::Pane(target);
            true
        } else {
            false
        }
    }

    /// Swaps the anchor pane with its nearest neighbor in `dir`.
    /// Focus stays with the moved content. Returns `false` when there is no
    /// neighbor in that direction.
    pub fn swap_focused(&mut self, dir: NavDir) -> bool {
        if let Some(target) = self.neighbor_in(dir) {
            let tab = &mut self.tabs[self.active];
            let focused = tab.focus();
            tab.root.swap_ids(focused, target);
            true
        } else {
            false
        }
    }

    /// Moves the selection i3-style: swaps with a direct sibling, relocates
    /// next to a nested neighbor, or bubbles out when at the edge.
    /// Focus stays with the moved content. Returns `false` when nothing
    /// moved (e.g. a lone pane or the root group).
    pub fn move_focused(&mut self, dir: NavDir) -> bool {
        let new_group = self.mint_group();
        match self.tabs[self.active].focus {
            Focus::Pane(focused) => {
                let neighbor = self.neighbor_in(dir);
                let root = std::mem::replace(&mut self.tabs[self.active].root, Node::leaf(focused));
                let (root, moved) = Node::move_leaf(
                    root,
                    focused,
                    dir.axis(),
                    dir.positive(),
                    new_group,
                    neighbor,
                );
                self.tabs[self.active].root = root;
                moved
            }
            Focus::Group(group) => {
                let path = self.tabs[self.active].root.path_to_group(group);
                let Some(path) = path else {
                    self.fix_focus();
                    return false;
                };
                if path.is_empty() {
                    return false;
                }
                let rect = self.group_rect(group);
                let neighbor = rect.and_then(|rect| self.neighbor_in_rect(dir, rect, Some(group)));
                let root =
                    std::mem::replace(&mut self.tabs[self.active].root, Node::leaf(PaneId::new(0)));
                let (root, moved) = Node::move_subtree(
                    root,
                    &path,
                    dir.axis(),
                    dir.positive(),
                    new_group,
                    neighbor,
                );
                self.tabs[self.active].root = root;
                moved
            }
        }
    }

    /// Focuses `id` when it belongs to the active tab.
    pub fn focus_pane(&mut self, id: PaneId) -> bool {
        if self.active_tab().root.contains(id) {
            self.tabs[self.active].focus = Focus::Pane(id);
            true
        } else {
            false
        }
    }

    /// Focuses the parent group of the current selection, if any.
    /// Returns `false` when already at the top (nothing changed).
    pub fn focus_parent(&mut self) -> bool {
        let path = match self.tabs[self.active].focus {
            Focus::Pane(id) => self.tabs[self.active].root.path_to(id),
            Focus::Group(group) => self.tabs[self.active].root.path_to_group(group),
        };
        let Some(path) = path else {
            self.fix_focus();
            return false;
        };
        if path.is_empty() {
            return false;
        }
        let parent_path = &path[..path.len() - 1];
        let group = self.tabs[self.active].root.group_id_at(parent_path);
        match group {
            Some(gid) => {
                self.tabs[self.active].focus = Focus::Group(gid);
                true
            }
            None => false,
        }
    }

    /// Focuses the first child of the selected group, if a group is selected.
    /// Returns `false` when a pane (not a group) is selected.
    pub fn focus_child(&mut self) -> bool {
        let Focus::Group(group) = self.tabs[self.active].focus else {
            return false;
        };
        let first = self.tabs[self.active].group_panes(group).into_iter().next();
        match first {
            Some(id) => {
                self.tabs[self.active].focus = Focus::Pane(id);
                true
            }
            None => {
                self.fix_focus();
                false
            }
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
        let focused = self.tabs[self.active].focus();
        let current = *self.last_layout.get(&focused)?;
        self.neighbor_in_rect(dir, current, None)
    }

    /// Bounding union of a group's cached leaf areas, if any are laid out.
    fn group_rect(&self, group: GroupId) -> Option<Rect> {
        let panes = self.tabs[self.active].group_panes(group);
        let mut iter = panes.iter().filter_map(|id| self.last_layout.get(id));
        let first = *iter.next()?;
        let mut rect = first;
        for area in iter {
            let right = (rect.x + rect.width).max(area.x + area.width);
            let bottom = (rect.y + rect.height).max(area.y + area.height);
            rect.x = rect.x.min(area.x);
            rect.y = rect.y.min(area.y);
            rect.width = right.saturating_sub(rect.x);
            rect.height = bottom.saturating_sub(rect.y);
        }
        Some(rect)
    }

    /// Finds the nearest pane to `current` in `dir`, excluding `exclude`.
    fn neighbor_in_rect(
        &self,
        dir: NavDir,
        current: Rect,
        exclude: Option<GroupId>,
    ) -> Option<PaneId> {
        let excluded: Vec<PaneId> = exclude
            .map(|group| self.tabs[self.active].group_panes(group))
            .unwrap_or_default();
        let mut best: Option<(PaneId, u16, u16)> = None;
        for (id, rect) in &self.last_layout {
            if excluded.contains(id) {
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
                Some((best_id, best_gap, best_overlap)) => {
                    gap < best_gap
                        || (gap == best_gap && overlap > best_overlap)
                        || (gap == best_gap && overlap == best_overlap && id.get() < best_id.get())
                }
            };
            if replace {
                best = Some((*id, gap, overlap));
            }
        }
        best.map(|(id, _, _)| id)
    }

    /// Repairs a selection left dangling by a structural edit.
    fn fix_focus(&mut self) {
        let valid = match self.tabs[self.active].focus {
            Focus::Pane(id) => self.tabs[self.active].root.contains(id),
            Focus::Group(group) => self.tabs[self.active].root.contains_group(group),
        };
        if !valid {
            let first = self.tabs[self.active].root.leaves()[0];
            self.tabs[self.active].focus = Focus::Pane(first);
        }
    }

    fn mint(&mut self) -> PaneId {
        let id = PaneId::new(self.next_id);
        self.next_id += 1;
        id
    }

    fn mint_group(&mut self) -> GroupId {
        let id = GroupId::new(self.next_id);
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
    fn close_pane_anywhere_keeps_active_tab() {
        let mut wm = manager_with_two_panes();
        let target = wm.active_tab().panes()[0];
        wm.new_tab("other".to_owned());
        assert_eq!(wm.active_index(), 1);
        // Close a pane in the background tab: active tab untouched.
        match wm.close_pane(target) {
            Some(CloseOutcome::ClosedPane { closed }) => assert_eq!(closed, target),
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(wm.active_index(), 1);
        assert_eq!(wm.tabs()[0].panes().len(), 1);
    }

    #[test]
    fn close_unknown_pane_is_noop() {
        let mut wm = manager_with_two_panes();
        assert_eq!(wm.close_pane(PaneId::new(999)), None);
        assert_eq!(wm.active_tab().panes().len(), 2);
    }

    #[test]
    fn close_last_pane_anywhere_resets() {
        let mut wm = WindowManager::new();
        let only = wm.focused();
        match wm.close_pane(only) {
            Some(CloseOutcome::ReplacedPane { closed, .. }) => assert_eq!(closed, only),
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(wm.active_tab().panes().len(), 1);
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
    fn move_sibling_swap_preserves_ratio() {
        let mut wm = WindowManager::new();
        wm.split_focused(Direction::Horizontal);
        wm.focus_pane(wm.active_tab().panes()[0]);
        wm.layout(Rect::new(0, 0, 100, 40));
        // Custom ratio: left pane holds 30%.
        if let Node::Split { ratio, .. } = &mut wm.tabs[0].root {
            *ratio = 0.3;
        }
        assert!(wm.move_focused(NavDir::Right));
        let areas = wm.layout(Rect::new(0, 0, 100, 40));
        // Panes exchanged places, ratio untouched.
        assert_eq!(areas[0].1, Rect::new(0, 0, 30, 40));
        assert_eq!(areas[1].1, Rect::new(30, 0, 70, 40));
        assert_eq!(wm.focused(), areas[1].0);
    }

    #[test]
    fn move_into_nested_split() {
        let mut wm = WindowManager::new();
        wm.layout(Rect::new(0, 0, 100, 40));
        // [A | [B / C]], focus A, move right → [[A | B] / C].
        let right = wm.split_focused(Direction::Horizontal);
        let third = wm.mint_id();
        wm.split_leaf(right, Direction::Vertical, third);
        wm.focus_pane(wm.active_tab().panes()[0]);
        wm.layout(Rect::new(0, 0, 100, 40));
        assert!(wm.move_focused(NavDir::Right));
        let areas = wm.layout(Rect::new(0, 0, 100, 40));
        // Top row holds two panes side by side, bottom one spans full width.
        assert_eq!(areas.len(), 3);
        assert_eq!(areas[2].1, Rect::new(0, 20, 100, 20));
        assert_eq!(areas[0].1.width + areas[1].1.width, 100);
        assert_eq!(areas[0].1.y, 0);
        assert_eq!(areas[1].1.y, 0);
    }

    #[test]
    fn move_at_edge_bubbles_out() {
        let mut wm = WindowManager::new();
        wm.layout(Rect::new(0, 0, 100, 40));
        // [[A | B] / C], focus C, move down → C wraps below everything.
        let right = wm.split_focused(Direction::Horizontal);
        let third = wm.mint_id();
        wm.split_leaf(right, Direction::Vertical, third);
        let panes = wm.active_tab().panes();
        wm.focus_pane(panes[2]);
        wm.layout(Rect::new(0, 0, 100, 40));
        assert!(wm.move_focused(NavDir::Down));
        let areas = wm.layout(Rect::new(0, 0, 100, 40));
        let bottom = areas.iter().find(|(_, r)| r.y == 20).unwrap();
        assert_eq!(*bottom, (panes[2], Rect::new(0, 20, 100, 20)));
    }

    #[test]
    fn move_lone_pane_is_noop() {
        let mut wm = WindowManager::new();
        wm.layout(Rect::new(0, 0, 100, 40));
        assert!(!wm.move_focused(NavDir::Right));
        assert_eq!(wm.active_tab().panes().len(), 1);
    }

    #[test]
    fn focus_parent_selects_group_and_child_descends() {
        let mut wm = manager_with_two_panes();
        // Focus parent of the left pane: selects the root group.
        assert!(wm.focus_parent());
        assert!(matches!(wm.selection(), Focus::Group(_)));
        // Already at the top: no-op.
        assert!(!wm.focus_parent());
        // Child descends back to a pane.
        assert!(wm.focus_child());
        assert!(matches!(wm.selection(), Focus::Pane(_)));
        // Child on a pane is a no-op.
        assert!(!wm.focus_child());
    }

    #[test]
    fn split_selected_group_wraps_it() {
        let mut wm = manager_with_two_panes();
        wm.focus_parent();
        let panes_before = wm.active_tab().panes();
        let opened = wm.split_focused(Direction::Vertical);
        // The whole group moved into the top half; the new pane is below.
        let areas = wm.layout(Rect::new(0, 0, 100, 40));
        let placed = areas.iter().find(|(id, _)| *id == opened).unwrap();
        assert_eq!(placed.1, Rect::new(0, 20, 100, 20));
        assert_eq!(wm.active_tab().panes().len(), panes_before.len() + 1);
        assert_eq!(wm.focused(), opened);
    }

    #[test]
    fn close_selected_group_drops_its_panes() {
        let mut wm = manager_with_two_panes();
        // Build [A | [B / C]], select the right column, close it.
        let right = wm.active_tab().panes()[1];
        wm.focus_pane(right);
        wm.split_focused(Direction::Vertical);
        wm.focus_pane(right);
        assert!(wm.focus_parent());
        let members = wm.active_tab().group_panes(match wm.selection() {
            Focus::Group(gid) => gid,
            Focus::Pane(_) => panic!("expected a group"),
        });
        assert_eq!(members.len(), 2);
        match wm.close_focused() {
            CloseOutcome::ClosedGroup { closed } => assert_eq!(closed.len(), 2),
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(wm.active_tab().panes().len(), 1);
    }

    #[test]
    fn move_selected_group_relocates_subtree() {
        let mut wm = manager_with_two_panes();
        // [A | B], select the right pane's... build nested first.
        let right = wm.active_tab().panes()[1];
        wm.focus_pane(right);
        wm.split_focused(Direction::Vertical);
        // Layout: [A | [B / C]]; select the [B / C] column and move it left.
        wm.focus_pane(right);
        assert!(wm.focus_parent());
        assert!(wm.move_focused(NavDir::Left));
        // Column moved left of A: [[B / C] | A].
        let areas = wm.layout(Rect::new(0, 0, 100, 40));
        let left_half: Vec<_> = areas.iter().filter(|(_, r)| r.x == 0).collect();
        assert_eq!(left_half.len(), 2);
        assert!(left_half.iter().all(|(_, r)| r.width == 50));
    }

    #[test]
    fn close_root_group_closes_tab() {
        let mut wm = manager_with_two_panes();
        wm.new_tab("other".to_owned());
        wm.set_active_tab(0);
        wm.focus_parent();
        assert!(matches!(wm.selection(), Focus::Group(_)));
        match wm.close_focused() {
            CloseOutcome::ClosedTab { closed } => assert_eq!(closed.len(), 2),
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(wm.tabs().len(), 1);
    }

    #[test]
    fn move_group_bubbles_at_edge() {
        let mut wm = manager_with_two_panes();
        // Select the whole tab: moving it is a no-op.
        wm.focus_parent();
        assert!(!wm.move_focused(NavDir::Right));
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
