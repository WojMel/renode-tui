//! Binary split tree: the geometry half of the window manager.
//!
//! [`Node::Split`] divides its area between two children: `ratio` (0–1) goes
//! to `first`, the rest to `second`. [`Direction::Horizontal`] lays children
//! out side by side (left, right); [`Direction::Vertical`] stacks them
//! (top, bottom) — matching ratatui's [`Layout`](ratatui::layout::Layout)
//! semantics.

use ratatui::layout::{Direction, Rect};

/// Clamp bounds for split ratios, so no pane can be resized to zero.
const MIN_RATIO: f32 = 0.05;
/// Clamp bounds for split ratios, so no pane can be resized to zero.
const MAX_RATIO: f32 = 0.95;

/// Unique identifier for a split node (a tile group). Minted on creation;
/// stable across edits until the group itself is closed.
///
/// The manager mints these; the application owns the content behind each id
/// (terminal state, scrollback, …) and drops it when an operation reports
/// the id as closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GroupId(u64);

impl GroupId {
    /// Creates an id from a raw counter value.
    pub fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the raw counter value.
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Unique identifier for a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneId(u64);

impl PaneId {
    /// Creates an id from a raw counter value.
    pub fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the raw counter value.
    pub fn get(self) -> u64 {
        self.0
    }
}

/// A node in the tiling tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// A visible pane.
    Leaf(PaneId),
    /// A split of the area between two children.
    Split {
        /// Stable identity of this group (for selection).
        id: GroupId,
        /// [`Direction::Horizontal`] = side by side, [`Direction::Vertical`] = stacked.
        axis: Direction,
        /// Share of the area (0–1) given to `first`; the rest goes to `second`.
        ratio: f32,
        /// Left (horizontal) or top (vertical) child.
        first: Box<Node>,
        /// Right (horizontal) or bottom (vertical) child.
        second: Box<Node>,
    },
}

impl Node {
    /// Creates a leaf node.
    pub fn leaf(id: PaneId) -> Self {
        Self::Leaf(id)
    }

    /// Returns `true` when the subtree contains `target`.
    pub fn contains(&self, target: PaneId) -> bool {
        match self {
            Self::Leaf(id) => *id == target,
            Self::Split { first, second, .. } => first.contains(target) || second.contains(target),
        }
    }

    /// Returns all leaf ids in pre-order.
    pub fn leaves(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<PaneId>) {
        match self {
            Self::Leaf(id) => out.push(*id),
            Self::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    /// Replaces the leaf `target` with `node`. Returns `false` when `target`
    /// is not in the subtree (then nothing changes).
    pub fn replace(&mut self, target: PaneId, node: Node) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                *self = node;
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                if first.contains(target) {
                    first.replace(target, node)
                } else {
                    second.replace(target, node)
                }
            }
        }
    }

    /// Removes the leaf `target`, collapsing splits left with a single child.
    ///
    /// Returns `None` when the whole subtree was the target leaf (the caller
    /// decides what an empty tree means: fresh pane, closed tab, …).
    pub fn remove(self, target: PaneId) -> Option<Node> {
        match self {
            Self::Leaf(id) if id == target => None,
            Self::Leaf(_) => Some(self),
            Self::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => match (first.remove(target), second.remove(target)) {
                (None, None) => None,
                (None, second) => second,
                (first, None) => first,
                (Some(first), Some(second)) => Some(Self::Split {
                    id,
                    axis,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
            },
        }
    }

    /// Swaps the positions of two leaves. No-op when either id is missing.
    pub fn swap_ids(&mut self, first_id: PaneId, second_id: PaneId) {
        match self {
            Node::Leaf(id) if *id == first_id => *id = second_id,
            Node::Leaf(id) if *id == second_id => *id = first_id,
            Node::Leaf(_) => {}
            Node::Split { first, second, .. } => {
                first.swap_ids(first_id, second_id);
                second.swap_ids(first_id, second_id);
            }
        }
    }

    /// Path from the root to the leaf `target`: one entry per level,
    /// `true` = descend into `first`. `None` when absent.
    pub fn path_to(&self, target: PaneId) -> Option<Vec<bool>> {
        match self {
            Self::Leaf(id) if *id == target => Some(Vec::new()),
            Self::Leaf(_) => None,
            Self::Split { first, second, .. } => first
                .path_to(target)
                .map(|mut path| {
                    path.insert(0, true);
                    path
                })
                .or_else(|| {
                    second.path_to(target).map(|mut path| {
                        path.insert(0, false);
                        path
                    })
                }),
        }
    }

    /// Path from the root to the split group `target`, or `None`.
    pub fn path_to_group(&self, target: GroupId) -> Option<Vec<bool>> {
        match self {
            Self::Leaf(_) => None,
            Self::Split {
                id, first, second, ..
            } => {
                if *id == target {
                    return Some(Vec::new());
                }
                first
                    .path_to_group(target)
                    .map(|mut path| {
                        path.insert(0, true);
                        path
                    })
                    .or_else(|| {
                        second.path_to_group(target).map(|mut path| {
                            path.insert(0, false);
                            path
                        })
                    })
            }
        }
    }

    /// Returns `true` when a group with this id exists in the subtree.
    pub fn contains_group(&self, target: GroupId) -> bool {
        self.path_to_group(target).is_some()
    }

    /// Returns the group id at `path`, if the node there is a split.
    pub fn group_id_at(&self, path: &[bool]) -> Option<GroupId> {
        match self.node_at(path) {
            Some(Node::Split { id, .. }) => Some(*id),
            _ => None,
        }
    }

    /// Returns the node at `path`, or `None` for an invalid path.
    pub(crate) fn node_at(&self, path: &[bool]) -> Option<&Node> {
        let mut node = self;
        for &go_first in path {
            node = match node {
                Node::Split { first, second, .. } => {
                    if go_first {
                        first
                    } else {
                        second
                    }
                }
                Node::Leaf(_) => return None,
            };
        }
        Some(node)
    }

    /// Replaces the subtree at `path` with `node`. Returns `false` for an
    /// invalid path (then nothing changes).
    pub fn replace_at(&mut self, path: &[bool], node: Node) -> bool {
        match path.split_first() {
            None => {
                *self = node;
                true
            }
            Some((&go_first, rest)) => match self {
                Node::Split { first, second, .. } => {
                    if go_first {
                        first.replace_at(rest, node)
                    } else {
                        second.replace_at(rest, node)
                    }
                }
                Node::Leaf(_) => false,
            },
        }
    }

    /// Removes the subtree at `path`, collapsing its parent around the
    /// surviving sibling. Returns the removed subtree, or `None` for an
    /// empty path (callers decide what an empty tree means).
    pub fn take_at(&mut self, path: &[bool]) -> Option<Node> {
        let (&last, prefix) = path.split_last()?;
        let parent = self.node_at_mut(prefix)?;
        match parent {
            Node::Split { first, second, .. } => {
                // Dummy leaves never escape: one is dropped, the other is
                // immediately overwritten below.
                let (taken, kept): (&mut Node, &mut Node) = if last {
                    (first, second)
                } else {
                    (second, first)
                };
                let taken = std::mem::replace(taken, Node::Leaf(PaneId::new(u64::MAX)));
                let kept = std::mem::replace(kept, Node::Leaf(PaneId::new(u64::MAX)));
                *parent = kept;
                Some(taken)
            }
            Node::Leaf(_) => None,
        }
    }

    /// Wraps the whole subtree in a new split holding `new_leaf`.
    /// `new_first` puts the new leaf left/top, otherwise right/bottom.
    pub fn wrap(
        &mut self,
        id: GroupId,
        axis: Direction,
        ratio: f32,
        new_leaf: PaneId,
        new_first: bool,
    ) {
        // Dummy leaf never escapes: it is consumed by the new split below.
        let old = std::mem::replace(self, Node::Leaf(PaneId::new(u64::MAX)));
        *self = if new_first {
            Node::Split {
                id,
                axis,
                ratio,
                first: Box::new(Node::leaf(new_leaf)),
                second: Box::new(old),
            }
        } else {
            Node::Split {
                id,
                axis,
                ratio,
                first: Box::new(old),
                second: Box::new(Node::leaf(new_leaf)),
            }
        };
    }

    pub(crate) fn node_at_mut(&mut self, path: &[bool]) -> Option<&mut Node> {
        let mut node = self;
        for &go_first in path {
            node = match node {
                Node::Split { first, second, .. } => {
                    if go_first {
                        first
                    } else {
                        second
                    }
                }
                Node::Leaf(_) => return None,
            };
        }
        Some(node)
    }

    /// Moves the subtree at `path` one step in `axis` direction
    /// (`positive` = right/down).
    ///
    /// i3-style: swaps with a direct sibling leaf (preserving ratios),
    /// relocates next to a nested `neighbor` inside its own split, or — with
    /// no neighbor — bubbles out by wrapping the remainder. Returns the new
    /// tree and whether anything moved.
    pub fn move_subtree(
        mut root: Node,
        path: &[bool],
        axis: Direction,
        positive: bool,
        new_group: GroupId,
        neighbor: Option<PaneId>,
    ) -> (Node, bool) {
        if path.is_empty() {
            return (root, false);
        }
        // Sibling swap: the other child is exactly the neighbor leaf.
        if let Some(other) = neighbor {
            let parent_path = &path[..path.len() - 1];
            let slot = path[path.len() - 1];
            let sibling_is_neighbor = matches!(
                root.node_at(parent_path),
                Some(Node::Split { first, second, .. }) if {
                    let other_child: &Node = if slot { second } else { first };
                    matches!(other_child, Node::Leaf(found) if *found == other)
                }
            );
            if sibling_is_neighbor {
                if let Some(Node::Split { first, second, .. }) = root.node_at_mut(parent_path) {
                    std::mem::swap(first, second);
                }
                return (root, true);
            }
        }
        // Relocate next to a nested neighbor inside its own split.
        if let Some(other) = neighbor.filter(|&other| root.contains(other)) {
            let taken = root.take_at(path).expect("path was just validated");
            let other_path = root.path_to(other).expect("neighbor survives removal");
            let placed = if positive {
                Node::Split {
                    id: new_group,
                    axis,
                    ratio: 0.5,
                    first: Box::new(taken),
                    second: Box::new(Node::leaf(other)),
                }
            } else {
                Node::Split {
                    id: new_group,
                    axis,
                    ratio: 0.5,
                    first: Box::new(Node::leaf(other)),
                    second: Box::new(taken),
                }
            };
            assert!(
                root.replace_at(&other_path, placed),
                "neighbor path was just computed"
            );
            return (root, true);
        }
        // No neighbor: bubble out by wrapping the remainder.
        // A lone pane has nowhere to go.
        match root.take_at(path) {
            None => (root, false),
            Some(taken) => {
                let wrapped = if positive {
                    Node::Split {
                        id: new_group,
                        axis,
                        ratio: 0.5,
                        first: Box::new(root),
                        second: Box::new(taken),
                    }
                } else {
                    Node::Split {
                        id: new_group,
                        axis,
                        ratio: 0.5,
                        first: Box::new(taken),
                        second: Box::new(root),
                    }
                };
                (wrapped, true)
            }
        }
    }

    /// Moves `id` one step in `axis` direction (`positive` = right/down).
    ///
    /// i3-style: swaps with a direct sibling (preserving ratios), relocates
    /// next to a nested `neighbor` inside its own split, or — with no
    /// neighbor — bubbles out by wrapping the remainder. Returns the new
    /// tree and whether anything moved. `new_group` ids the split created
    /// by a relocate/bubble (unused on a plain swap).
    pub fn move_leaf(
        root: Node,
        id: PaneId,
        axis: Direction,
        positive: bool,
        new_group: GroupId,
        neighbor: Option<PaneId>,
    ) -> (Node, bool) {
        if !root.contains(id) {
            return (root, false);
        }
        let path = root.path_to(id).expect("leaf is present");
        Self::move_subtree(root, &path, axis, positive, new_group, neighbor)
    }

    /// Moves the nearest border in `sign` direction (`-1` = left/up, `+1` =
    /// right/down) for splits on `axis` that contain `target`.
    ///
    /// The deepest matching split on the path to `target` wins. Returns
    /// `false` when no split on the path matches (e.g. a lone pane).
    pub fn resize(&mut self, target: PaneId, axis: Direction, sign: f32, delta: f32) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                axis: node_axis,
                ratio,
                first,
                second,
                ..
            } => {
                if !first.contains(target) && !second.contains(target) {
                    return false;
                }
                if first.resize(target, axis, sign, delta)
                    || second.resize(target, axis, sign, delta)
                {
                    return true;
                }
                if *node_axis == axis {
                    *ratio = (*ratio + sign * delta).clamp(MIN_RATIO, MAX_RATIO);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Computes one area per leaf inside `area`.
    pub fn areas(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.collect_areas(area, &mut out);
        out
    }

    fn collect_areas(&self, area: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Self::Leaf(id) => out.push((*id, area)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
                ..
            } => {
                let ratio = ratio.clamp(0.0, 1.0);
                match axis {
                    Direction::Horizontal => {
                        let first_width =
                            ((area.width as f32 * ratio).floor() as u16).min(area.width);
                        first.collect_areas(
                            Rect {
                                width: first_width,
                                ..area
                            },
                            out,
                        );
                        second.collect_areas(
                            Rect {
                                x: area.x.saturating_add(first_width),
                                width: area.width.saturating_sub(first_width),
                                ..area
                            },
                            out,
                        );
                    }
                    Direction::Vertical => {
                        let first_height =
                            ((area.height as f32 * ratio).floor() as u16).min(area.height);
                        first.collect_areas(
                            Rect {
                                height: first_height,
                                ..area
                            },
                            out,
                        );
                        second.collect_areas(
                            Rect {
                                y: area.y.saturating_add(first_height),
                                height: area.height.saturating_sub(first_height),
                                ..area
                            },
                            out,
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(id: u64) -> Node {
        Node::Leaf(PaneId::new(id))
    }

    #[test]
    fn split_divides_area_by_ratio() {
        let tree = Node::Split {
            id: GroupId::new(101),
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(leaf(2)),
        };
        let areas = tree.areas(Rect::new(0, 0, 100, 40));
        assert_eq!(
            areas,
            vec![
                (PaneId::new(1), Rect::new(0, 0, 50, 40)),
                (PaneId::new(2), Rect::new(50, 0, 50, 40)),
            ]
        );
    }

    #[test]
    fn nested_splits_nest_areas() {
        let tree = Node::Split {
            id: GroupId::new(102),
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(Node::Split {
                id: GroupId::new(103),
                axis: Direction::Vertical,
                ratio: 0.25,
                first: Box::new(leaf(2)),
                second: Box::new(leaf(3)),
            }),
        };
        let areas = tree.areas(Rect::new(0, 0, 100, 40));
        assert_eq!(
            areas,
            vec![
                (PaneId::new(1), Rect::new(0, 0, 50, 40)),
                (PaneId::new(2), Rect::new(50, 0, 50, 10)),
                (PaneId::new(3), Rect::new(50, 10, 50, 30)),
            ]
        );
    }

    #[test]
    fn remove_collapses_single_child_splits() {
        let tree = || Node::Split {
            id: GroupId::new(104),
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(leaf(2)),
        };
        assert_eq!(tree().remove(PaneId::new(1)), Some(leaf(2)));
        assert_eq!(tree().remove(PaneId::new(2)), Some(leaf(1)));
        // Unknown id leaves the tree untouched.
        assert_eq!(tree().remove(PaneId::new(9)), Some(tree()));
    }

    #[test]
    fn remove_last_leaf_empties_tree() {
        assert_eq!(leaf(1).remove(PaneId::new(1)), None);
    }

    #[test]
    fn resize_moves_deepest_matching_border() {
        let mut tree = Node::Split {
            id: GroupId::new(105),
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(Node::Split {
                id: GroupId::new(106),
                axis: Direction::Horizontal,
                ratio: 0.5,
                first: Box::new(leaf(2)),
                second: Box::new(leaf(3)),
            }),
        };
        // Deepest horizontal split on 3's path moves; the root stays put.
        assert!(tree.resize(PaneId::new(3), Direction::Horizontal, 1.0, 0.1));
        let areas = tree.areas(Rect::new(0, 0, 100, 40));
        assert_eq!(areas[0].1, Rect::new(0, 0, 50, 40));
        assert_eq!(areas[1].1, Rect::new(50, 0, 30, 40));
        assert_eq!(areas[2].1, Rect::new(80, 0, 20, 40));
        // Wrong axis is a no-op for a lone pane.
        assert!(!leaf(1).resize(PaneId::new(1), Direction::Vertical, 1.0, 0.1));
    }

    #[test]
    fn resize_clamps_ratio() {
        let mut tree = Node::Split {
            id: GroupId::new(107),
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(leaf(2)),
        };
        assert!(tree.resize(PaneId::new(1), Direction::Horizontal, -1.0, 10.0));
        let areas = tree.areas(Rect::new(0, 0, 100, 40));
        assert_eq!(areas[0].1.width, 5);
        assert_eq!(areas[1].1.width, 95);
    }

    #[test]
    fn swap_ids_exchanges_leaves() {
        let mut tree = Node::Split {
            id: GroupId::new(108),
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(leaf(2)),
        };
        tree.swap_ids(PaneId::new(1), PaneId::new(2));
        assert_eq!(tree.leaves(), vec![PaneId::new(2), PaneId::new(1)]);
    }
}
