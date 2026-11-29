//! `renode-tui-wm` — a tabbed tiling window manager for ratatui apps.
//!
//! The crate owns window-management state only: a binary split tree per tab,
//! focus, and layout geometry. Pane *contents* (terminal parsers, widgets,
//! …) stay in the application, keyed by [`PaneId`].
//!
//! ```text
//! Tab { name, root: Node, focus }
//! Node = Leaf(PaneId) | Split { axis, ratio, first, second }
//! ```
//!
//! Typical flow per frame:
//!
//! ```ignore
//! let areas = wm.layout(viewport); // Vec<(PaneId, Rect)>, cached for hit-testing
//! for (id, area) in areas {
//!     render_pane_content(id, area);
//! }
//! ```
//!
//! Splits divide the focused leaf (`ratio` share goes to the first child);
//! closing a leaf collapses the tree; resizing moves the nearest border in
//! the given direction; focus and pane swaps use geometric navigation.

pub mod manager;
pub mod tree;

pub use manager::{CloseOutcome, Focus, NavDir, Tab, WindowManager};
pub use tree::{GroupId, Node, PaneId};
