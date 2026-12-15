//! The Run tab's own state: which row is selected, which pane has the
//! focus, the filter, and what its keys ask for.

use std::cell::Cell;

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use apitest::runner::Selection;

use crate::tui::timings::View;
use crate::tui::tree::{Row, Tree};

/// The pane that arrow keys move in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Focus {
    /// The suite tree.
    #[default]
    Tree,
    /// The detail pane, which then scrolls.
    Detail,
    /// The runs pane, with history on.
    Runs,
}

/// What a key on the Run tab asks the app for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Request {
    /// Nothing beyond the tab's own state.
    None,
    /// A run of these tests.
    Run(Selection),
    /// Opening the file of this suite.
    Edit(String),
    /// A notice for the status line.
    Notice(&'static str),
    /// Not a key of this tab.
    Unhandled,
}

/// The Run tab's state.
#[derive(Debug, Default)]
pub(crate) struct RunTab {
    /// The selected row; the first visible one when unset or hidden.
    pub(crate) selected: Option<Row>,
    /// The pane arrow keys move in.
    pub(crate) focus: Focus,
    /// How far the detail pane is scrolled.
    pub(crate) scroll: u16,
    /// Tests whose name contains this are shown.
    pub(crate) filter: String,
    /// Whether keys go into the filter.
    pub(crate) typing: bool,
    /// What the right pane shows.
    pub(crate) view: View,
    /// Whether the runs pane is shown, with history on.
    pub(crate) runs_pane: bool,
    /// The selected row of the runs pane, from the newest run.
    pub(crate) run_row: usize,
    /// The first shown line of the suite tree; updated while drawing.
    pub(crate) tree_top: Cell<usize>,
    /// The first shown row of the runs pane; updated while drawing.
    pub(crate) runs_top: Cell<usize>,
}

impl RunTab {
    /// The selected row, if it is visible, else the first visible row.
    pub(crate) fn current(&self, tree: &Tree) -> Option<Row> {
        let rows = tree.rows(&self.filter);
        // A test of a suite that folded keeps its suite selected.
        let shown = |r: Row| match r {
            r if rows.contains(&r) => Some(r),
            Row::Test(s, _) => Some(Row::Suite(s)).filter(|r| rows.contains(r)),
            Row::Suite(_) => None,
        };
        self.selected
            .and_then(shown)
            .or_else(|| rows.first().copied())
    }

    /// Handles `key`.
    pub(crate) fn on_key(&mut self, key: KeyEvent, tree: &mut Tree) -> Request {
        if self.typing {
            self.type_key(key);
            return Request::None;
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.up_down(tree, -1),
            KeyCode::Down | KeyCode::Char('j') => self.up_down(tree, 1),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::Tab => self.focus = self.next_pane(),
            KeyCode::BackTab => {
                // Two steps forward is one back, with two or three panes.
                self.focus = self.next_pane();
                if self.runs_pane {
                    self.focus = self.next_pane();
                }
            }
            KeyCode::Left => self.left(tree),
            KeyCode::Right => self.expand(tree, Some(true)),
            KeyCode::Enter => self.expand(tree, None),
            KeyCode::Char('/') => self.typing = true,
            KeyCode::Char('t') => {
                self.view = self.view.next();
                self.scroll = 0;
            }
            KeyCode::Char('r') => return self.rerun(tree),
            KeyCode::Char('f') => return failed(tree),
            KeyCode::Char('e') => {
                return match self.current(tree) {
                    Some(Row::Suite(s) | Row::Test(s, _)) => {
                        Request::Edit(tree.suites[s].name.clone())
                    }
                    None => Request::None,
                };
            }
            _ => return Request::Unhandled,
        }

        Request::None
    }

    /// The pane after the focused one: tree, detail, runs (if shown).
    fn next_pane(&self) -> Focus {
        match self.focus {
            Focus::Tree => Focus::Detail,
            Focus::Detail if self.runs_pane => Focus::Runs,
            Focus::Detail | Focus::Runs => Focus::Tree,
        }
    }

    /// A key while typing the filter: text, Backspace, Enter keeps it, Esc
    /// clears it.
    fn type_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c) => self.filter.push(c),
            KeyCode::Backspace => {
                self.filter.pop();
            }
            KeyCode::Enter => self.typing = false,
            KeyCode::Esc => {
                self.filter.clear();
                self.typing = false;
            }
            _ => {}
        }
    }

    /// Up or down by `delta`: the selection in the tree, or the scroll of
    /// the detail pane.
    fn up_down(&mut self, tree: &Tree, delta: isize) {
        if self.focus == Focus::Detail {
            self.scroll = if delta < 0 {
                self.scroll.saturating_sub(1)
            } else {
                self.scroll.saturating_add(1)
            };
            return;
        }

        let rows = tree.rows(&self.filter);
        let at = self
            .current(tree)
            .and_then(|r| rows.iter().position(|x| *x == r))
            .unwrap_or(0);
        let next = at
            .saturating_add_signed(delta)
            .min(rows.len().saturating_sub(1));
        self.select(rows.get(next).copied());
    }

    /// Selects `row` and scrolls the detail pane back to the top.
    pub(crate) fn select(&mut self, row: Option<Row>) {
        if row != self.selected {
            self.scroll = 0;
        }
        self.selected = row;
    }

    /// `←`: collapses a suite, or from a test goes to its suite.
    fn left(&mut self, tree: &mut Tree) {
        match self.current(tree) {
            Some(Row::Test(s, _)) => self.select(Some(Row::Suite(s))),
            Some(Row::Suite(_)) => self.expand(tree, Some(false)),
            None => {}
        }
    }

    /// Expands (`Some(true)`), collapses or toggles (`None`) the selected
    /// suite.
    fn expand(&mut self, tree: &mut Tree, to: Option<bool>) {
        if let Some(Row::Suite(s)) = self.current(tree) {
            let e = &mut tree.suites[s].expanded;
            *e = to.unwrap_or(!*e);
            self.select(Some(Row::Suite(s)));
        }
    }

    /// `r`: the selected test, or the shown tests of the selected suite.
    fn rerun(&self, tree: &Tree) -> Request {
        let ids = match self.current(tree) {
            Some(Row::Test(s, t)) => vec![tree.suites[s].tests[t].id.clone()],
            Some(Row::Suite(s)) => tree.suite_ids(s, &self.filter),
            None => vec![],
        };
        if ids.is_empty() {
            return Request::None;
        }

        Request::Run(Selection::Exact(ids.into_iter().collect()))
    }
}

/// `f`: the tests whose latest run failed.
fn failed(tree: &Tree) -> Request {
    let ids = tree.failed();
    if ids.is_empty() {
        return Request::Notice("no test failed in its latest run");
    }

    Request::Run(Selection::Exact(ids.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::tui::app::tests::key;
    use crate::tui::sample::{self, TESTS, id};

    /// `Selection::Exact` of the sample tests `names`.
    fn exact(names: &[&str]) -> Request {
        Request::Run(Selection::Exact(names.iter().map(|n| id(n)).collect()))
    }

    /// A key without a character.
    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    /// A selected test whose suite folds leaves its suite selected, so `r`
    /// then reruns that suite.
    #[test]
    fn a_folded_suite_keeps_the_selection_on_it() {
        let mut app = sample::app(Instant::now());
        let (tab, tree) = (&mut app.tab, &mut app.tree);
        tab.on_key(key('j'), tree);
        tab.on_key(key('j'), tree);
        assert_eq!(tab.current(tree), Some(Row::Test(0, 1)));

        tree.suites[0].expanded = false;
        assert_eq!(tab.current(tree), Some(Row::Suite(0)));
        assert_eq!(tab.on_key(key('r'), tree), exact(&TESTS));
    }

    #[test]
    fn r_reruns_the_selected_test_or_suite_and_f_the_failed() {
        let mut app = sample::app(Instant::now());
        let (tab, tree) = (&mut app.tab, &mut app.tree);
        assert_eq!(tab.current(tree), Some(Row::Suite(0)));
        assert_eq!(tab.on_key(key('r'), tree), exact(&TESTS));

        tab.on_key(code(KeyCode::Down), tree);
        tab.on_key(key('j'), tree);
        assert_eq!(tab.current(tree), Some(Row::Test(0, 1)));
        assert_eq!(tab.on_key(key('r'), tree), exact(&[TESTS[1]]));
        assert_eq!(tab.on_key(key('f'), tree), exact(&[TESTS[1]]));
        assert_eq!(tab.on_key(key('e'), tree), Request::Edit("billing".into()));
    }

    #[test]
    fn the_filter_narrows_the_tree_and_the_suite_rerun() {
        let mut app = sample::app(Instant::now());
        let (tab, tree) = (&mut app.tab, &mut app.tree);
        tab.on_key(key('/'), tree);
        for c in "invoice".chars() {
            assert_eq!(tab.on_key(key(c), tree), Request::None);
        }
        tab.on_key(code(KeyCode::Enter), tree);
        assert_eq!(tree.rows(&tab.filter).len(), 4);
        assert_eq!(tab.on_key(key('r'), tree), exact(&TESTS[..3]));

        tab.on_key(key('/'), tree);
        tab.on_key(code(KeyCode::Esc), tree);
        assert_eq!(tree.rows(&tab.filter).len(), 5);
    }

    #[test]
    fn arrows_fold_suites_and_tab_scrolls_the_detail() {
        let mut app = sample::app(Instant::now());
        let (tab, tree) = (&mut app.tab, &mut app.tree);
        tab.on_key(code(KeyCode::Down), tree);
        tab.on_key(code(KeyCode::Left), tree);
        assert_eq!(tab.current(tree), Some(Row::Suite(0)));
        tab.on_key(code(KeyCode::Left), tree);
        assert_eq!(tree.rows(&tab.filter), [Row::Suite(0)]);
        tab.on_key(code(KeyCode::Enter), tree);
        assert_eq!(tree.rows(&tab.filter).len(), 5);

        tab.on_key(code(KeyCode::Tab), tree);
        tab.on_key(code(KeyCode::Down), tree);
        tab.on_key(code(KeyCode::Down), tree);
        assert_eq!((tab.focus, tab.scroll), (Focus::Detail, 2));
        assert_eq!(tab.current(tree), Some(Row::Suite(0)));
    }

    #[test]
    fn f_without_failures_says_so() {
        let mut tree = Tree::default();
        assert!(matches!(
            RunTab::default().on_key(key('f'), &mut tree),
            Request::Notice(_)
        ));
    }
}
