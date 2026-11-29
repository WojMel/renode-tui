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

/// Unique identifier for a pane.
///
/// The manager mints these; the application owns the content behind each id
/// (terminal state, scrollback, …) and drops it when an operation reports
/// the id as closed.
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
                axis,
                ratio,
                first,
                second,
            } => match (first.remove(target), second.remove(target)) {
                (None, None) => None,
                (None, second) => second,
                (first, None) => first,
                (Some(first), Some(second)) => Some(Self::Split {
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
            Self::Leaf(id) if *id == first_id => *id = second_id,
            Self::Leaf(id) if *id == second_id => *id = first_id,
            Self::Leaf(_) => {}
            Self::Split { first, second, .. } => {
                first.swap_ids(first_id, second_id);
                second.swap_ids(first_id, second_id);
            }
        }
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
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(Node::Split {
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
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(Node::Split {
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
            axis: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf(1)),
            second: Box::new(leaf(2)),
        };
        tree.swap_ids(PaneId::new(1), PaneId::new(2));
        assert_eq!(tree.leaves(), vec![PaneId::new(2), PaneId::new(1)]);
    }
}
