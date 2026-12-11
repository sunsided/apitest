//! The Contracts tab: a matrix of the pinned contracts against the drift
//! targets, and below it the selected pair's pin, findings and coverage.

use std::fmt::Write as _;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use apitest::contract::{DriftReport, Severity};

use super::scroll;
use crate::tui::contracts::{Contracts, Row, short, verdict};
use crate::tui::mouse::{Hits, Pane};

/// Draws the matrix and the selected pair's detail into `area`, and both
/// into `hits`.
pub(super) fn draw(f: &mut Frame, area: Rect, c: &Contracts, hits: &Hits) {
    // Borders and the header row, at most half the screen.
    let rows = u16::try_from(c.rows.len().max(1) + 3).unwrap_or(u16::MAX);
    let [top, bottom] = Layout::vertical([
        Constraint::Length(rows.min(area.height / 2)),
        Constraint::Min(0),
    ])
    .areas(area);
    let block = Block::bordered().title(" Contracts × drift targets ");
    let mut lines = matrix(c);
    if !c.rows.is_empty() {
        // The header stays; the rows under it scroll.
        let visible = usize::from(top.height.saturating_sub(3));
        let row = c.row.min(c.rows.len() - 1);
        let first = scroll::follow(c.top.get(), row, c.rows.len(), visible, scroll::MARGIN);
        c.top.set(first);
        lines.drain(1..=first);
    }
    // Under the header line, the rows from `top` on.
    let (first, len) = (c.top.get(), c.rows.len());
    hits.list(top, Pane::Matrix, |n| {
        n.checked_sub(1).map(|r| first + r).filter(|r| *r < len)
    });
    f.render_widget(Paragraph::new(lines).block(block), top);

    let (title, lines) = detail(c);
    let block = Block::bordered().title(title);
    let detail = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((c.scroll, 0));
    hits.list(bottom, Pane::Findings, |_| None);
    f.render_widget(detail, bottom);
}

/// The matrix: a header row, then one row per contract with its version,
/// pin, coverage and a verdict per target.
fn matrix(c: &Contracts) -> Vec<Line<'static>> {
    if c.rows.is_empty() {
        return vec![
            Line::from("no contracts: no loaded suite pins one, and the lockfile has none").dim(),
        ];
    }

    let width = |head: &str, cell: fn(&Row) -> String| {
        let cells = c.rows.iter().map(|r| cell(r).chars().count());
        cells.chain([head.chars().count()]).max().unwrap_or(0)
    };
    let name = width("Contract", |r| r.name.clone());
    let version = width("Version", |r| r.version().to_string());
    let pin = width("Lock", Row::pin);
    let used = width("Used", Row::coverage);
    let cell = |t: &String| t.chars().count().max("compatible".len());

    let mut head = format!(
        "  {:name$}  {:version$}  {:pin$}  {:used$}",
        "Contract", "Version", "Lock", "Used"
    );
    for t in &c.targets {
        let _ = write!(head, "  {t:w$}", w = cell(t));
    }
    let mut lines = vec![Line::from(head).bold()];

    let (_, target) = c.selected();
    let selected = c.row.min(c.rows.len() - 1);
    for (i, r) in c.rows.iter().enumerate() {
        let here = i == selected;
        let mut spans = vec![Span::raw(format!(
            "{}{:name$}  {:version$}  {:pin$}  {:used$}",
            if here { "▸ " } else { "  " },
            r.name,
            r.version(),
            r.pin(),
            r.coverage(),
        ))];
        for t in &c.targets {
            let (word, color) = match c.report(r, t) {
                Some(d) => (verdict(d), color(d)),
                None => ("—", Color::DarkGray),
            };
            let mut style = Style::new().fg(color);
            if here && target == Some(t.as_str()) {
                style = style.reversed();
            }
            spans.push(Span::raw("  "));
            spans.push(Span::styled(format!("{word:w$}", w = cell(t)), style));
        }
        lines.push(Line::from(spans));
    }

    lines
}

/// The colour of a report's verdict.
fn color(d: &DriftReport) -> Color {
    match verdict(d) {
        "breaking" => Color::Red,
        "compatible" => Color::Yellow,
        _ => Color::Green,
    }
}

/// The detail pane's title and lines for the selected contract and target.
fn detail(c: &Contracts) -> (String, Vec<Line<'static>>) {
    let mut lines: Vec<Line> = c
        .problems
        .iter()
        .map(|p| Line::from(p.clone()).red())
        .collect();
    if !c.checked {
        lines.push(
            Line::from("the drift check is off (--no-drift-check): runs check no target").yellow(),
        );
    }

    let (Some(row), target) = c.selected() else {
        return (" Detail ".into(), lines);
    };

    lines.extend(pin_lines(row, c.lockfile.is_some()));
    // With the drift check off, the line above already says why nothing is checked.
    if c.checked {
        lines.push(Line::default());
        lines.extend(match target {
            Some(t) => drift_lines(c.report(row, t), t),
            None => vec![Line::from("no drift target is selected").dim()],
        });
    }
    lines.push(Line::default());
    let title = match target {
        Some(t) => format!(" {} @ {t} ", row.name),
        None => format!(" {} ", row.name),
    };
    lines.extend(coverage_lines(row));
    (title, lines)
}

/// Where `row` is pinned: its spec, and its lockfile entry.
fn pin_lines(row: &Row, lockfile: bool) -> Vec<Line<'static>> {
    let mut spec = format!("Spec      {}", row.spec);
    if let Some((version, sha)) = &row.loaded {
        let _ = write!(spec, " · v{version} · sha256 {}", short(sha));
    }

    let lock = match (&row.lock, lockfile) {
        (Some(l), _) => {
            let mut s = format!(
                "Lockfile  v{} · sha256 {} · {}",
                l.version,
                row.pin(),
                l.spec
            );
            if row.stale() {
                s.push_str(" · the spec changed since it was pinned (apitest contract pin)");
            }
            s
        }
        (None, true) => "Lockfile  not in the lockfile: a passing run with u records it".into(),
        (None, false) => "Lockfile  none: pass --lockfile or run inside a project".into(),
    };
    vec![Line::from(spec), Line::from(lock)]
}

/// The report of the pair, its findings grouped by severity, worst first.
fn drift_lines(report: Option<&DriftReport>, target: &str) -> Vec<Line<'static>> {
    let Some(d) = report else {
        return vec![
            Line::from(format!(
                "not checked against {target}: the contract has no spec there, or no run checked it yet"
            ))
            .dim(),
        ];
    };

    let mut lines = vec![
        Line::from(vec![
            Span::raw(format!(
                "Drift     pinned v{} vs {} v{} ({}) → ",
                d.pinned_version, d.target, d.live_version, d.source
            )),
            Span::styled(verdict(d), Style::new().fg(color(d)).bold()),
        ]),
        Line::from(format!("          {}", d.scope)).dim(),
    ];
    for (severity, color) in [
        (Severity::Breaking, Color::Red),
        (Severity::Warning, Color::Yellow),
        (Severity::Info, Color::Gray),
    ] {
        let found: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.severity == severity)
            .collect();
        if found.is_empty() {
            continue;
        }

        lines.push(
            Line::from(format!("{severity:?} ({})", found.len()))
                .fg(color)
                .bold(),
        );
        lines.extend(
            found
                .iter()
                .map(|f| Line::from(format!("  {} @ {}: {}", f.operation, f.location, f.message))),
        );
    }

    lines
}

/// Which of the spec's operations the lockfile records as used.
fn coverage_lines(row: &Row) -> Vec<Line<'static>> {
    let mut lines =
        vec![Line::from(format!("Coverage  {} operations used", row.coverage())).bold()];
    if let Some(l) = &row.lock {
        let used: Vec<&str> = l.used.iter().map(|u| u.op.as_str()).collect();
        lines.push(Line::from(format!("  used    {}", used.join(", "))));
    }

    let unused = row.unused();
    if !unused.is_empty() {
        lines.push(Line::from(format!("  unused  {}", unused.join(", "))).dim());
    }

    lines
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Instant;

    use apitest::runner::Selection;

    use crate::tui::app::App;
    use crate::tui::app::tests::key;
    use crate::tui::contracts::tests::{locked, report};
    use crate::tui::ui::tests::screen;

    use super::*;

    /// A row named `name` whose spec's hash starts with `sha`, locked to
    /// `aaaaaaaa…` and using `a` of the operations `a`, `b`.
    fn row(name: &str, sha: &str) -> Row {
        Row {
            name: name.into(),
            spec: "specs/billing.yaml".into(),
            loaded: Some(("1.0.0".into(), format!("{sha:0<64}"))),
            ops: Some(vec!["a".into(), "b".into()]),
            lock: Some(locked("aaaaaaaa", &["a"])),
        }
    }

    /// The tab of two contracts against `live` and `qa`, the second pair
    /// selected: the matrix, its findings by severity and the coverage.
    #[test]
    fn the_matrix_and_the_selected_pairs_findings() {
        let mut app = App::new(Selection::All, HashMap::new());
        app.on_key(key('3'));
        let c = &mut app.contracts;
        c.rows = vec![row("billing", "aaaaaaaa"), row("hub", "bbbbbbbbbbbbbbbb")];
        c.targets = vec!["live".into(), "qa".into()];
        c.lockfile = Some("apitest.lock.nova".into());
        c.checked = true;
        for d in [
            report("billing", "live", &[]),
            report("billing", "qa", &[Severity::Info, Severity::Breaking]),
            report("hub", "live", &[Severity::Warning]),
        ] {
            c.reports.insert((d.contract.clone(), d.target.clone()), d);
        }
        app.on_key(key('l'));

        let shown = screen(&app, Instant::now(), 110, 24);
        assert_eq!(shown, SAMPLE.trim_matches('\n'));

        // `hub` has no `qa` report; back on the Run tab, `3` returns here.
        for k in ['j', '1', '3'] {
            app.on_key(key(k));
        }
        let shown = screen(&app, Instant::now(), 110, 24);
        assert!(shown.contains("not checked against qa"), "{shown}");
        assert!(shown.contains("aaaaaaaa stale"), "{shown}");
        assert!(shown.contains("apitest contract pin"), "{shown}");
    }

    /// Without contracts, without a lockfile and with the drift check off,
    /// the tab says so; `?` shows its keys.
    #[test]
    fn an_empty_tab_says_why() {
        let mut app = App::new(Selection::All, HashMap::new());
        app.on_key(key('3'));
        app.contracts.problems = vec!["lockfile: bad".into()];
        let shown = screen(&app, Instant::now(), 100, 20);
        assert!(
            shown.contains("no contracts: no loaded suite pins one"),
            "{shown}"
        );
        assert!(shown.contains("the drift check is off"), "{shown}");
        assert!(shown.contains("lockfile: bad"), "{shown}");
        assert!(
            shown.contains(" u update lock · a all · ? help · q quit"),
            "{shown}"
        );

        app.contracts.rows = vec![Row {
            lock: None,
            ..row("billing", "aa")
        }];
        let shown = screen(&app, Instant::now(), 100, 20);
        assert!(!shown.contains("no drift target is selected"), "{shown}");
        app.contracts.checked = true;
        let shown = screen(&app, Instant::now(), 100, 20);
        assert!(shown.contains("no drift target is selected"), "{shown}");
        assert!(shown.contains("Lockfile  none"), "{shown}");
        app.contracts.lockfile = Some("apitest.lock.nova".into());
        let shown = screen(&app, Instant::now(), 100, 20);
        assert!(shown.contains("not in the lockfile"), "{shown}");

        app.on_key(key('?'));
        let shown = screen(&app, Instant::now(), 120, 20);
        assert!(
            shown.contains("Switch tabs: 1 Run, 2 Call, 3 Contracts"),
            "{shown}"
        );
        assert!(shown.contains("like --update-lock; asks first"), "{shown}");
    }

    /// The matrix scrolls its rows under a fixed header, and moving up
    /// from the bottom leaves the view where it is.
    #[test]
    fn the_matrix_scrolls_with_a_margin() {
        let mut app = App::new(Selection::All, HashMap::new());
        app.on_key(key('3'));
        app.contracts.rows = (0..20).map(|i| row(&format!("c{i:02}"), "aa")).collect();
        for _ in 0..20 {
            app.on_key(key('j'));
            screen(&app, Instant::now(), 100, 20);
        }
        assert_eq!(app.contracts.row, 19);
        for _ in 0..3 {
            app.on_key(key('k'));
        }
        let shown = screen(&app, Instant::now(), 100, 20);
        assert!(shown.contains("Contract  Version"), "{shown}");
        assert!(shown.contains("▸ c16") && shown.contains("c19"), "{shown}");
        assert!(!shown.contains("c13"), "{shown}");
        assert_eq!(app.contracts.top.get(), 14);
    }

    /// The Contracts tab of two contracts, `billing @ qa` selected.
    const SAMPLE: &str = r"
 apitest   Run   Call  [Contracts]  Load   Env
┌ Contracts × drift targets ─────────────────────────────────────────────────────────────────────────────────┐
│  Contract  Version  Lock            Used  live        qa                                                   │
│▸ billing   1.0.0    aaaaaaaa        1/2   ok          breaking                                             │
│  hub       1.0.0    aaaaaaaa stale  1/2   compatible  —                                                    │
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
┌ billing @ qa ──────────────────────────────────────────────────────────────────────────────────────────────┐
│Spec      specs/billing.yaml · v1.0.0 · sha256 aaaaaaaa                                                     │
│Lockfile  v1.0.0 · sha256 aaaaaaaa · specs/billing.yaml                                                     │
│                                                                                                            │
│Drift     pinned v1.0.0 vs qa v2.0.0 (specs/billing-qa.yaml) → breaking                                     │
│          used surface (2 operations)                                                                       │
│Breaking (1)                                                                                                │
│  getInvoice @ response 200.total: Breaking change                                                          │
│Info (1)                                                                                                    │
│  getInvoice @ response 200.total: Info change                                                              │
│                                                                                                            │
│Coverage  1/2 operations used                                                                               │
│  used    a                                                                                                 │
│  unused  b                                                                                                 │
│                                                                                                            │
│                                                                                                            │
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
 u update lock · a all · ? help · q quit
";
}
