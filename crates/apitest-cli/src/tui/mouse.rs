//! The mouse: what the last frame drew where, and what a click or a wheel
//! turn there does. Clicks and the wheel go through the same paths as the
//! keys: a key hint presses its key, a click on the selected row presses
//! `Enter`, and the wheel presses `↑` or `↓` in the pane under it.

use std::cell::RefCell;

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Margin, Position, Rect};

use crate::tui::app::{Action, App, Tab};
use crate::tui::call_tab;
use crate::tui::run_tab::Focus;

/// A pane the wheel scrolls, or whose rows a click selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pane {
    /// The Run tab's suite tree.
    Tree,
    /// The Run tab's right pane: the detail or a timing view.
    Detail,
    /// The Run tab's runs pane.
    Runs,
    /// The Call tab's form.
    Form,
    /// The Call tab's response.
    Response,
    /// The Call tab's history.
    History,
    /// The Contracts tab's matrix.
    Matrix,
    /// The Contracts tab's findings.
    Findings,
    /// The Load tab's tests.
    Load,
    /// The Env tab's variables.
    Env,
}

/// What a region of the last frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hit {
    /// A tab's name in the header.
    Tab(Tab),
    /// A key hint in the key bar.
    Key(KeyCode),
    /// A pane, outside its rows.
    Pane(Pane),
    /// Row `n` of a pane, counted as its keys count.
    Row(Pane, usize),
    /// The help screen.
    Help,
}

/// The regions of the last frame, written while drawing; later ones lie on
/// top of earlier ones.
#[derive(Debug, Default)]
pub(crate) struct Hits(RefCell<Vec<(Rect, Hit)>>);

impl Hits {
    /// Forgets the last frame.
    pub(crate) fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    /// Records `hit` at `area`.
    pub(crate) fn push(&self, area: Rect, hit: Hit) {
        self.0.borrow_mut().push((area, hit));
    }

    /// Records `pane`, drawn with a border in `area`, and its rows: `row`
    /// gives the row shown on the `n`th line inside the border, if any.
    pub(crate) fn list(&self, area: Rect, pane: Pane, row: impl Fn(usize) -> Option<usize>) {
        let inner = area.inner(Margin::new(1, 1));
        self.push(inner, Hit::Pane(pane));
        for n in 0..inner.height {
            if let Some(r) = row(usize::from(n)) {
                let line = Rect::new(inner.x, inner.y + n, inner.width, 1);
                self.push(line, Hit::Row(pane, r));
            }
        }
    }

    /// The topmost region at column `x`, row `y`.
    pub(crate) fn at(&self, x: u16, y: u16) -> Option<Hit> {
        let at = Position::new(x, y);
        let hits = self.0.borrow();
        hits.iter().rev().find(|(r, _)| r.contains(at)).map(|h| h.1)
    }
}

impl App {
    /// Handles a left click or a wheel turn, at the regions of the last
    /// frame. A click never answers a prompt or the lockfile question, and
    /// never lands in text being typed; a click outside the help screen
    /// closes it.
    pub(crate) fn on_mouse(&mut self, m: MouseEvent) -> Action {
        let hit = self.hits.at(m.column, m.row);
        let click = m.kind == MouseEventKind::Down(MouseButton::Left);
        if self.help {
            self.help = !(click && hit != Some(Hit::Help));
            return Action::None;
        }

        let typing = self.tab.typing || self.call.typing.is_some();
        if self.modal.is_some() || self.contracts.confirm || typing {
            return Action::None;
        }

        match (m.kind, hit) {
            (MouseEventKind::ScrollUp, Some(Hit::Pane(p) | Hit::Row(p, _))) => self.wheel(p, false),
            (MouseEventKind::ScrollDown, Some(Hit::Pane(p) | Hit::Row(p, _))) => {
                self.wheel(p, true)
            }
            (_, Some(Hit::Tab(tab))) if click => {
                self.screen = tab;
                Action::None
            }
            (_, Some(Hit::Key(code))) if click => self.on_key(press(code)),
            (_, Some(Hit::Pane(p))) if click => {
                self.focus(p);
                Action::None
            }
            (_, Some(Hit::Row(p, n))) if click => self.click_row(p, n),
            _ => Action::None,
        }
    }

    /// The wheel over `p`: it takes the keys, and gets `↑` or `↓`, or for
    /// the findings, which only page, `PgUp` or `PgDn`.
    fn wheel(&mut self, p: Pane, down: bool) -> Action {
        let code = match (p, down) {
            (Pane::Findings, false) => KeyCode::PageUp,
            (Pane::Findings, true) => KeyCode::PageDown,
            (_, false) => KeyCode::Up,
            (_, true) => KeyCode::Down,
        };
        self.focus(p);
        self.on_key(press(code))
    }

    /// A click on row `n` of `p`: it takes the keys and selects the row;
    /// on the row it already had selected it gets `Enter`. A first click
    /// in a pane only selects, since some panes don't show their selection
    /// until they have the keys.
    fn click_row(&mut self, p: Pane, n: usize) -> Action {
        let had = self.focus(p);
        let was = if p == Pane::Tree {
            let rows = self.tree.rows(&self.tab.filter);
            let current = self.tab.current(&self.tree);
            let was = rows.iter().position(|r| Some(*r) == current);
            if let Some(row) = rows.get(n) {
                self.tab.select(Some(*row));
            }
            was
        } else {
            self.row(p).map(|r| std::mem::replace(r, n))
        };
        if p == Pane::Matrix && was != Some(n) {
            // As the arrow keys do: a new contract's findings start at the top.
            self.contracts.scroll = 0;
        }
        if had && was == Some(n) {
            return self.on_key(press(KeyCode::Enter));
        }

        Action::None
    }

    /// The selected row of `p`, for the panes that keep it as a number.
    fn row(&mut self, p: Pane) -> Option<&mut usize> {
        match p {
            Pane::Runs => Some(&mut self.tab.run_row),
            Pane::Form => Some(&mut self.call.row),
            Pane::History => Some(&mut self.call.history_row),
            Pane::Response => Some(&mut self.call.folds.cursor),
            Pane::Matrix => Some(&mut self.contracts.row),
            Pane::Load => Some(&mut self.load.row),
            Pane::Tree | Pane::Detail | Pane::Findings | Pane::Env => None,
        }
    }

    /// Gives `p` the keys, on a tab whose panes take turns at them; returns
    /// whether it had them already.
    fn focus(&mut self, p: Pane) -> bool {
        let run = match p {
            Pane::Tree => Some(Focus::Tree),
            Pane::Detail => Some(Focus::Detail),
            Pane::Runs => Some(Focus::Runs),
            _ => None,
        };
        let call = match p {
            Pane::Form => Some(call_tab::Pane::Form),
            Pane::Response => Some(call_tab::Pane::Response),
            Pane::History => Some(call_tab::Pane::History),
            _ => None,
        };
        let had =
            run.is_none_or(|f| self.tab.focus == f) && call.is_none_or(|c| self.call.pane == c);
        if let Some(f) = run {
            self.tab.focus = f;
        }
        if let Some(c) = call {
            self.call.pane = c;
        }
        had
    }
}

/// A press of `code` without modifiers.
fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tui::app::tests::key;
    use crate::tui::sample;
    use crate::tui::tree::Row;

    /// Draws `app` `width` by `height`, which records its hits; returns the
    /// rows of the screen.
    fn draw(app: &App, width: u16, height: u16) -> Vec<String> {
        let shown = crate::tui::ui::tests::screen(app, Instant::now(), width, height);
        shown.lines().map(String::from).collect()
    }

    /// Where the first `text` on `screen` starts.
    fn find(screen: &[String], text: &str) -> (u16, u16) {
        let (y, row, i) = screen
            .iter()
            .enumerate()
            .find_map(|(y, row)| row.find(text).map(|i| (y, row, i)))
            .unwrap_or_else(|| panic!("{text} not shown:\n{}", screen.join("\n")));
        let x = row[..i].chars().count();
        (u16::try_from(x).unwrap(), u16::try_from(y).unwrap())
    }

    /// A mouse event of `kind` at `at`.
    fn mouse(kind: MouseEventKind, (column, row): (u16, u16)) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// A left click at `at`.
    fn click(at: (u16, u16)) -> MouseEvent {
        mouse(MouseEventKind::Down(MouseButton::Left), at)
    }

    /// The name of tree row `n`.
    fn name(app: &App, n: usize) -> String {
        match app.tree.rows("")[n] {
            Row::Suite(s) => app.tree.suites[s].name.clone(),
            Row::Test(s, t) => app.tree.suites[s].tests[t].name.clone(),
        }
    }

    /// Every tab, key hint and tree row is recorded where the frame drew it.
    #[test]
    fn the_hit_map_matches_what_was_drawn() {
        let app = sample::app(Instant::now());
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| crate::tui::ui::draw(f, &app, Instant::now()))
            .unwrap();
        let buf = term.backend().buffer();
        let text =
            |r: Rect| -> String { (r.x..r.right()).map(|x| buf[(x, r.y)].symbol()).collect() };

        let hits = app.hits.0.borrow();
        let (mut tabs, mut keys, mut rows) = (0, 0, 0);
        for (r, hit) in hits.iter() {
            match hit {
                Hit::Tab(tab) => {
                    tabs += 1;
                    assert_eq!(text(*r).trim_matches([' ', '[', ']']), format!("{tab:?}"));
                }
                Hit::Key(KeyCode::Char(c)) => {
                    keys += 1;
                    assert!(text(*r).starts_with(&format!("{c} ")), "{c}: {}", text(*r));
                }
                Hit::Row(Pane::Tree, n) => {
                    rows += 1;
                    assert!(text(*r).contains(&name(&app, *n)), "{n}: {}", text(*r));
                }
                _ => {}
            }
        }
        assert_eq!((tabs, keys, rows), (5, 10, 5));
    }

    /// A click on a tab's name switches to it.
    #[test]
    fn a_click_on_a_tab_switches_to_it() {
        let mut app = sample::app(Instant::now());
        let screen = draw(&app, 100, 24);
        assert_eq!(
            app.on_mouse(click(find(&screen, "Contracts"))),
            Action::None
        );
        assert_eq!(app.screen, Tab::Contracts);
    }

    /// In a scrolled tree a click selects the row under the pointer, not
    /// the row as many lines from the top of the list.
    #[test]
    fn a_click_selects_the_row_under_it_in_a_scrolled_list() {
        let mut app = sample::app(Instant::now());
        for _ in 0..4 {
            app.on_key(key('j'));
        }
        let screen = draw(&app, 100, 10);
        assert_eq!(app.tab.tree_top.get(), 2, "{}", screen.join("\n"));

        let (_, y) = find(&screen, "create_invoice");
        app.on_mouse(click((5, y)));
        assert_eq!(app.tab.current(&app.tree), Some(Row::Test(0, 1)));
    }

    /// The Load list scrolls by its own rule; a click maps through it, and
    /// a second click on the row starts a load run of it, as `Enter` does.
    #[test]
    fn a_click_in_the_scrolled_load_list() {
        let mut app = App::new(
            apitest::runner::Selection::All,
            std::collections::HashMap::new(),
        );
        app.load.scenarios = (0..20)
            .map(|n| crate::tui::load_tab::Scenario {
                suite: "s".into(),
                test: format!("t{n}"),
                label: format!("s::t{n}"),
                interactive: false,
            })
            .collect();
        app.load.row = 15;
        app.on_key(key('4'));
        let screen = draw(&app, 100, 10);
        let at = find(&screen, "s::t10");
        app.on_mouse(click(at));
        assert_eq!(app.load.row, 10);
        let started = app.on_mouse(click(at));
        assert_eq!(
            started,
            Action::Load {
                suite: "s".into(),
                test: "t10".into()
            }
        );
    }

    /// A click on the selected row of the pane with the keys is `Enter`;
    /// in a pane without the keys it only selects.
    #[test]
    fn a_second_click_on_the_selected_row_is_enter() {
        let mut app = sample::app(Instant::now());
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let screen = draw(&app, 100, 24);
        let suite = find(&screen, "billing                   running");
        app.on_mouse(click(suite));
        assert_eq!(app.tab.focus, Focus::Tree);
        assert_eq!(app.tree.rows("").len(), 5);

        app.on_mouse(click(suite));
        assert_eq!(app.tree.rows("").len(), 1, "collapsed");
    }

    /// A key hint presses its key; a click outside the help screen closes
    /// it and does nothing else, one inside leaves it open.
    #[test]
    fn a_key_hint_presses_its_key() {
        let mut app = sample::app(Instant::now());
        let screen = draw(&app, 100, 24);
        app.on_mouse(click(find(&screen, "? help")));
        assert!(app.help);

        let screen = draw(&app, 100, 24);
        app.on_mouse(click(find(&screen, "Keys")));
        assert!(app.help);
        app.on_mouse(click(find(&screen, "Call")));
        assert!(!app.help);
        assert_eq!(app.screen, Tab::Run);

        let screen = draw(&app, 100, 24);
        // The sample run is still going: `q` stops it and waits, as the key does.
        app.on_mouse(click(find(&screen, "q quit")));
        assert!(app.quitting);
    }

    /// The header's run status lies outside every tab: a click there does
    /// nothing, and with the help screen open it only closes it. The help
    /// screen sits over the body, never over the header or the key bar, so
    /// a click anywhere in it keeps it open.
    #[test]
    fn the_status_is_no_tab_and_the_help_screen_covers_no_hint() {
        let mut app = sample::app(Instant::now());
        let screen = draw(&app, 100, 24);
        let status = find(&screen, "run #1");
        assert_eq!(app.hits.at(status.0, status.1), None);
        app.on_mouse(click(status));
        assert_eq!(app.screen, Tab::Run);

        app.on_key(key('?'));
        let screen = draw(&app, 100, 24);
        let (top, bottom) = (find(&screen, "Keys").1, find(&screen, "any key").1);
        assert!(top > 0 && usize::from(bottom) < screen.len() - 1);
        for y in top..=bottom {
            app.on_mouse(click((50, y)));
            assert!(app.help, "row {y}");
        }
        app.on_mouse(click(status));
        assert!(!app.help);
        assert_eq!(app.screen, Tab::Run);
    }

    /// The wheel scrolls the pane under it, not the one with the keys, as
    /// that pane's keys do.
    #[test]
    fn the_wheel_scrolls_the_pane_under_it() {
        let mut app = sample::app(Instant::now());
        let screen = draw(&app, 100, 24);
        let detail = find(&screen, "4 tests");
        app.on_mouse(mouse(MouseEventKind::ScrollDown, detail));
        app.on_mouse(mouse(MouseEventKind::ScrollDown, detail));
        assert_eq!(app.tab.scroll, 2);
        assert_eq!(app.tab.current(&app.tree), Some(Row::Suite(0)));

        let tree = find(&screen, "refund");
        app.on_mouse(mouse(MouseEventKind::ScrollDown, tree));
        assert_eq!(app.tab.current(&app.tree), Some(Row::Test(0, 0)));
        assert_eq!(app.tab.scroll, 0);
    }

    /// Neither a click nor the wheel answers the lockfile question.
    #[test]
    fn the_mouse_never_answers_a_question() {
        let mut app = sample::app(Instant::now());
        app.on_key(key('3'));
        app.contracts.confirm = true;
        let screen = draw(&app, 100, 24);
        let matrix = find(&screen, "Contracts ×");
        app.on_mouse(mouse(MouseEventKind::ScrollDown, (matrix.0, matrix.1 + 1)));
        app.on_mouse(click(find(&screen, "Run")));
        app.on_mouse(click(find(&screen, "u update lock")));
        assert!(app.contracts.confirm);
        assert_eq!(app.screen, Tab::Contracts);
    }
}
