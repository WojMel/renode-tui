//! Command palette: VS Code-style quick-pick over app commands.
//!
//! `Ctrl-B p` opens a popup; typing filters the registry with a lightweight
//! fuzzy matcher, `Enter` runs the selected command. Commands that need
//! follow-up input (UART selection) hand off to the existing picker flow.

/// A runnable app command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Open the machine → UART picker and connect.
    UartConnect,
    /// Split the focused pane side by side.
    SplitHorizontal,
    /// Split the focused pane stacked.
    SplitVertical,
    /// Close the focused pane.
    ClosePane,
    /// Focus the next pane, cycling the active tab.
    FocusNext,
    /// Open a new tab with a fresh Monitor view.
    NewTab,
    /// Close the active tab.
    CloseTab,
    /// Focus the next tab, wrapping around.
    NextTab,
    /// Focus the previous tab, wrapping around.
    PrevTab,
}

impl Command {
    /// All commands in display order (used when the query is empty).
    pub fn all() -> Vec<Command> {
        vec![
            Command::UartConnect,
            Command::SplitHorizontal,
            Command::SplitVertical,
            Command::ClosePane,
            Command::FocusNext,
            Command::NewTab,
            Command::CloseTab,
            Command::NextTab,
            Command::PrevTab,
        ]
    }

    /// Display title, matched against the query.
    pub fn title(self) -> &'static str {
        match self {
            Command::UartConnect => "UART: Connect to…",
            Command::SplitHorizontal => "Pane: Split Right",
            Command::SplitVertical => "Pane: Split Down",
            Command::ClosePane => "Pane: Close",
            Command::FocusNext => "Pane: Focus Next",
            Command::NewTab => "Tab: New",
            Command::CloseTab => "Tab: Close",
            Command::NextTab => "Tab: Next",
            Command::PrevTab => "Tab: Previous",
        }
    }

    /// Equivalent `Ctrl-B` key, shown as a hint.
    pub fn hint(self) -> &'static str {
        match self {
            Command::UartConnect => "",
            Command::SplitHorizontal => "Ctrl-B %",
            Command::SplitVertical => "Ctrl-B \"",
            Command::ClosePane => "Ctrl-B x",
            Command::FocusNext => "Ctrl-B o",
            Command::NewTab => "Ctrl-B c",
            Command::CloseTab => "Ctrl-B &",
            Command::NextTab => "Ctrl-B n",
            Command::PrevTab => "Ctrl-B P",
        }
    }
}

/// Palette input state.
#[derive(Debug, Clone, Default)]
pub struct PaletteState {
    /// Current filter text.
    pub query: String,
    /// Index into the current match list.
    pub selected: usize,
}

/// Fuzzy match score; higher ranks first. `None` means no match.
///
/// Case-insensitive subsequence match that rewards consecutive runs and
/// word-boundary hits (`' ' | ':' | '-' | '/' | '_' | '.'`) and penalizes
/// gaps. An empty query matches everything with score 0.
pub fn fuzzy_score(query: &str, target: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let target: Vec<char> = target.to_lowercase().chars().collect();
    let mut score = 0i32;
    let mut from = 0usize;
    let mut prev: Option<usize> = None;
    for qc in query.to_lowercase().chars() {
        let mut found = None;
        while from < target.len() {
            if target[from] == qc {
                found = Some(from);
                from += 1;
                break;
            }
            from += 1;
        }
        let pos = found?;
        score += 1;
        if let Some(p) = prev {
            if pos == p + 1 {
                score += 5;
            } else {
                score -= (pos - p - 1) as i32;
            }
        }
        if pos == 0 || matches!(target[pos - 1], ' ' | ':' | '-' | '/' | '_' | '.') {
            score += 8;
        }
        prev = Some(pos);
    }
    Some(score)
}

/// Filters [`Command::all`] by `query`, best match first.
/// An empty query returns everything in registry order.
pub fn match_commands(query: &str) -> Vec<(Command, i32)> {
    let mut matches: Vec<(Command, i32)> = Command::all()
        .into_iter()
        .filter_map(|command| fuzzy_score(query, command.title()).map(|score| (command, score)))
        .collect();
    // Stable: ties keep registry order.
    matches.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_matches_everything_in_order() {
        let matches = match_commands("");
        assert_eq!(matches.len(), Command::all().len());
        assert_eq!(matches[0].0, Command::UartConnect);
    }

    #[test]
    fn substring_and_prefix_matches() {
        assert!(fuzzy_score("uart", "UART: Connect to…").is_some());
        assert!(fuzzy_score("tab", "Tab: New").is_some());
        assert!(fuzzy_score("xyz", "Tab: New").is_none());
        assert!(fuzzy_score("tn", "Tab: New").is_some());
        assert!(fuzzy_score("newtab", "Tab: New").is_none());
    }

    #[test]
    fn word_boundary_hits_rank_higher() {
        let boundary = fuzzy_score("new", "Tab: New").unwrap();
        let middle = fuzzy_score("new", "Renew Tab").unwrap();
        assert!(boundary > middle);
    }

    #[test]
    fn uart_command_found_by_abbreviation() {
        let matches = match_commands("uart");
        assert_eq!(matches[0].0, Command::UartConnect);
        let matches = match_commands("uc");
        assert!(matches.iter().any(|(c, _)| *c == Command::UartConnect));
    }
}
