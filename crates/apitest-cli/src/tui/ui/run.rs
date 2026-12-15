//! The Run tab: the suite tree and the timeline on the left, the selected
//! suite or test on the right.

use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use apitest::diagnostic::render_chain;
use apitest::events::{RequestEvent, Validation};

use super::scroll;
use crate::tui::app::App;
use crate::tui::baseline::{Counter, Key};
use crate::tui::run_tab::Focus;
use crate::tui::timings::View;
use crate::tui::tree::{Failure, Row, Status, SuiteNode, SuiteState, TestNode};

/// Spinner frames for running tests.
pub(super) const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Width of the test names in the timeline.
const LABEL: usize = 16;

/// Draws the Run tab into `area`.
pub(super) fn draw(f: &mut Frame, area: Rect, app: &App, now: Instant) {
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(area);
    let row = app.tab.current(&app.tree);
    let suite = row.map(|(Row::Suite(s) | Row::Test(s, _))| s);
    let shown = suite.map_or(0, |s| app.tree.suite_ids(s, &app.tab.filter).len());
    let height = u16::try_from(shown + 2)
        .unwrap_or(u16::MAX)
        .clamp(3, (left.height / 3).max(3));
    let runs = if app.tab.runs_pane {
        app.runs.entries.len().clamp(1, super::history::RUNS_ROWS) + 2
    } else {
        0
    };
    let [tree, timeline, runs] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(height),
        Constraint::Length(u16::try_from(runs).unwrap_or(0)),
    ])
    .areas(left);

    draw_tree(f, tree, app, row, now);
    draw_timeline(f, timeline, app, suite, now);
    if app.tab.runs_pane {
        super::history::runs_pane(f, runs, app);
    }
    draw_detail(f, right, app, row, now);
}

/// The suite tree, scrolled so that `row` is visible.
fn draw_tree(f: &mut Frame, area: Rect, app: &App, row: Option<Row>, now: Instant) {
    let width = usize::from(area.width.saturating_sub(2));
    let mut lines = vec![];
    // The row of each line, for clicks; notes are no row.
    let mut rows = vec![];
    let mut at = 0;
    for (i, r) in app.tree.rows(&app.tab.filter).into_iter().enumerate() {
        let mut line = match r {
            Row::Suite(s) => suite_line(app, &app.tree.suites[s], width, now),
            Row::Test(s, t) => test_line(app, &app.tree.suites[s].tests[t], width, now),
        };
        if Some(r) == row {
            at = lines.len();
            line = line.style(if app.tab.focus == Focus::Tree {
                Style::new().reversed()
            } else {
                Style::new().bold()
            });
        }
        lines.push(line);
        rows.push(Some(i));
        if let Row::Suite(s) = r
            && app.tree.suites[s].expanded
        {
            let notes = notes(&app.tree.suites[s]);
            rows.resize(rows.len() + notes.len(), None);
            lines.extend(notes);
        }
    }

    let title = if app.tab.typing || !app.tab.filter.is_empty() {
        let cursor = if app.tab.typing { "▏" } else { "" };
        format!(" Suites  /{}{cursor} ", app.tab.filter)
    } else {
        " Suites ".into()
    };
    let visible = usize::from(area.height.saturating_sub(2));
    let top = &app.tab.tree_top;
    top.set(scroll::follow(
        top.get(),
        at,
        lines.len(),
        visible,
        scroll::MARGIN,
    ));
    let offset = u16::try_from(top.get()).unwrap_or(u16::MAX);
    let first = top.get();
    let pane = crate::tui::mouse::Pane::Tree;
    app.hits
        .list(area, pane, |n| rows.get(first + n).copied().flatten());
    let block = Block::bordered().title(title);
    f.render_widget(Paragraph::new(lines).block(block).scroll((offset, 0)), area);
}

/// `▸ ✓ billing      7/7  4.1 s`: green once it passed, red once it
/// failed, a spinner while it runs.
fn suite_line(app: &App, s: &SuiteNode, width: usize, now: Instant) -> Line<'static> {
    let fold = if s.expanded { '▾' } else { '▸' };
    let passed = s
        .tests
        .iter()
        .filter(|t| t.status == Status::Passed)
        .count();
    let mut right = if s.setup.is_some() {
        "setup failed".to_string()
    } else {
        format!("{passed}/{}", s.tests.len())
    };
    if let Some(ms) = s.ms {
        right.push_str("  ");
        right.push_str(&duration(ms));
    }

    let name = match s.state() {
        SuiteState::Running => {
            right = format!("running · {right}");
            let mark = spinner(app.tree.ms_at(now));
            Span::styled(format!("{fold} {mark} {}", s.name), Style::new().cyan())
        }
        SuiteState::Passed => Span::styled(format!("{fold} ✓ {}", s.name), Style::new().green()),
        SuiteState::Failed => Span::styled(format!("{fold} ✗ {}", s.name), Style::new().red()),
        SuiteState::Idle => Span::raw(format!("{fold} {}", s.name)),
    };
    padded(name, &right, width)
}

/// The spinner frame `ms` into something, one frame per tenth of a second.
fn spinner(ms: f64) -> char {
    let tenths = Duration::from_secs_f64(ms.max(0.0) / 1000.0).as_millis() / 100;
    SPINNER[usize::try_from(tenths % 10).unwrap_or(0)]
}

/// The `[contract]` and `[teardown]` lines under a suite.
fn notes(s: &SuiteNode) -> Vec<Line<'static>> {
    s.notes
        .iter()
        .map(|n| {
            let (mark, style) = match (n.bad, n.text == "ok") {
                (true, _) => ('✗', Style::new().red()),
                (false, true) => ('✓', Style::new().green()),
                (false, false) => ('⚠', Style::new().yellow()),
            };
            Line::from(vec![
                Span::styled(format!("  {mark} {}", n.label), style),
                Span::raw(format!("  {}", n.text)),
            ])
        })
        .collect()
}

/// `  ✓ list_invoices    212 ms ▲`, or a spinner and the elapsed time, or
/// `⏸ waiting for you` at a prompt; `▲` or `▼` where the duration changed
/// against the baseline.
fn test_line(app: &App, t: &TestNode, width: usize, now: Instant) -> Line<'static> {
    let tree = &app.tree;
    let (mark, style, mut right) = match &t.status {
        Status::Queued => ('·', Style::new().dim(), "queued".to_string()),
        Status::Waiting => ('◷', Style::new().yellow(), "waiting".into()),
        Status::Running if app.waiting_on(&t.id) => {
            ('⏸', Style::new().yellow(), "waiting for you".into())
        }
        Status::Running => {
            let ms = tree.ms_at(now) - t.began_at.unwrap_or(0.0);
            (
                spinner(ms),
                Style::new().cyan(),
                format!("{}…", duration(ms)),
            )
        }
        Status::Passed => ('✓', Style::new().green(), ms(t.ms)),
        Status::Failed => ('✗', Style::new().red(), ms(t.ms)),
        Status::Skipped(_) => ('○', Style::new().dim(), "skipped".into()),
        Status::Unfinished => ('?', Style::new().dim(), "unfinished".into()),
    };
    // In the tree only: the detail shows the whole delta instead.
    let marker = ran(t).filter(|_| width > 0);
    if let Some(m) = marker.and_then(|ms| super::history::marker(app, &Key::Test(t.id.clone()), ms))
    {
        right.push(' ');
        right.push(m);
    }

    padded(
        Span::styled(format!("  {mark} {}", t.name), style),
        &right,
        width,
    )
}

/// The timeline of suite `s`: each shown test as a bar on a shared time
/// axis, `▒` while it waits for locks, `█` while it runs.
fn draw_timeline(f: &mut Frame, area: Rect, app: &App, s: Option<usize>, now: Instant) {
    let block = Block::bordered().title(" Timeline ");
    let Some(suite) = s.map(|s| &app.tree.suites[s]) else {
        f.render_widget(block, area);
        return;
    };

    let tests: Vec<&TestNode> = suite
        .tests
        .iter()
        .filter(|t| t.name.contains(&app.tab.filter))
        .collect();
    let now_ms = app.tree.ms_at(now);
    let end = |t: &TestNode| t.ended_at.or(t.began_at.map(|_| now_ms));
    let start = tests
        .iter()
        .filter_map(|t| t.waiting_at.or(t.began_at))
        .fold(f64::INFINITY, f64::min);
    let stop = tests.iter().filter_map(|t| end(t)).fold(start, f64::max);
    let width = usize::from(area.width.saturating_sub(2)).saturating_sub(LABEL + 1);
    let span = (stop - start).max(1.0) / float(width.max(1));

    let lines: Vec<Line> = tests
        .iter()
        .map(|t| {
            let bar: String = (0..width)
                .map(|i| {
                    let at = start + (float(i) + 0.5) * span;
                    let within = |a: Option<f64>, b: Option<f64>| {
                        a.zip(b).is_some_and(|(a, b)| a <= at && at < b)
                    };
                    if within(t.began_at, end(t)) {
                        '█'
                    } else if within(t.waiting_at, t.began_at.or(Some(now_ms))) {
                        '▒'
                    } else {
                        ' '
                    }
                })
                .collect();
            let label = truncate(&t.name, LABEL);
            let pad = LABEL.saturating_sub(label.width());
            Line::from(vec![
                Span::raw(format!("{label}{} ", " ".repeat(pad))),
                Span::styled(bar, status_style(&t.status)),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// The right pane: the detail of the selected test or suite, or a timing
/// view (`t`).
fn draw_detail(f: &mut Frame, area: Rect, app: &App, row: Option<Row>, now: Instant) {
    let width = usize::from(area.width.saturating_sub(2));
    let (title, lines) = match app.tab.view {
        View::Detail => detail(app, row, width, now),
        View::Waterfall => match row {
            Some(Row::Test(s, t)) => {
                let test = &app.tree.suites[s].tests[t];
                let lines = super::timings::waterfall(test, width);
                (format!("Waterfall · {}", test.id), lines)
            }
            _ => (
                "Waterfall".into(),
                vec![Line::from("select a test for its waterfall").dim()],
            ),
        },
        View::Slowest => (
            "Slowest steps and requests".into(),
            super::timings::slowest(app, width),
        ),
        View::Percentiles => (
            "Percentiles per operation".into(),
            super::timings::percentiles(&app.timings, width),
        ),
    };

    app.hits
        .list(area, crate::tui::mouse::Pane::Detail, |_| None);
    let mut block = Block::bordered().title(format!(" {title} "));
    if app.tab.focus == Focus::Detail {
        block = block.border_style(Style::new().cyan());
    }
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((app.tab.scroll, 0)),
        area,
    );
}

/// The title and lines of the detail of the selected test or suite, in a
/// pane `width` columns wide.
fn detail(app: &App, row: Option<Row>, width: usize, now: Instant) -> (String, Vec<Line<'static>>) {
    match row {
        Some(Row::Test(s, t)) => {
            let suite = &app.tree.suites[s];
            let test = &suite.tests[t];
            let lines = test_detail(app, test, suite.setup.as_ref(), width, now);
            (test.id.clone(), lines)
        }
        Some(Row::Suite(s)) => {
            let suite = &app.tree.suites[s];
            (suite.name.clone(), suite_detail(suite))
        }
        None => (String::new(), vec![Line::from("no tests yet").dim()]),
    }
}

/// The lines of a test's detail, in a pane `width` columns wide: its
/// status with the delta to its baseline, steps, failure, cleanups,
/// requests, logs and its history over the kept runs. A test skipped
/// because its suite's setup failed (`setup`) shows that failure in full.
fn test_detail(
    app: &App,
    t: &TestNode,
    setup: Option<&Failure>,
    width: usize,
    now: Instant,
) -> Vec<Line<'static>> {
    let mut first = test_line(app, t, 0, now);
    with_delta(&mut first, app, &Key::Test(t.id.clone()), ran(t));
    let mut lines = vec![first];
    if let Status::Skipped(reason) = &t.status {
        lines.push(Line::from(format!("skipped: {reason}")).dim());
        lines.extend(setup_cause(reason, setup));
    }

    if !t.steps.is_empty() {
        lines.push(heading("Steps"));
        let mut nth = Counter::default();
        lines.extend(t.steps.iter().map(|s| {
            let (mark, style) = match (&s.ms, &s.error) {
                (None, _) => ('…', Style::new().cyan()),
                (Some(_), None) => ('✓', Style::new().green()),
                (Some(_), Some(_)) => ('✗', Style::new().red()),
            };
            let indent = "  ".repeat(s.depth + 1);
            let mut line = Line::from(vec![
                Span::styled(format!("{indent}{mark} {}", s.name), style),
                Span::raw(format!("  {}", ms(s.ms))),
            ]);
            let key = Key::Step(t.id.clone(), s.name.clone(), nth.next(&s.name));
            with_delta(&mut line, app, &key, s.ms);
            line
        }));
    }

    if let Some(failure) = &t.failure {
        lines.push(Line::default());
        lines.extend(diagnostic(failure));
    }

    for e in &t.teardown_errors {
        lines.push(Line::from(format!("cleanup failed: {e}")).red());
    }

    if !t.requests.is_empty() {
        lines.push(heading("Requests"));
        let mut nth = Counter::default();
        lines.extend(t.requests.iter().map(|r| {
            let mut line = request_line(r);
            let what = format!("{} {}", r.method, r.path_template);
            let n = nth.next(&what);
            with_delta(
                &mut line,
                app,
                &Key::Request(t.id.clone(), what, n),
                Some(r.ms),
            );
            line
        }));
    }

    if !t.logs.is_empty() {
        lines.push(heading("Logs"));
        lines.extend(t.logs.iter().map(|l| Line::from(format!("  {l}"))));
    }

    lines.extend(super::history::sparkline(app, &t.id, width));
    lines
}

/// The suite's setup failure under a test skipped with `reason`, if that
/// failure was the cause (`suite setup failed: …`, `vu …`, `runner …`), not
/// for a test the interactive policy held back.
fn setup_cause(reason: &str, setup: Option<&Failure>) -> Vec<Line<'static>> {
    let for_setup = reason
        .split(':')
        .next()
        .is_some_and(|what| what.ends_with("setup failed"));
    match setup {
        Some(failure) if for_setup => {
            let mut lines = vec![heading("Suite setup")];
            lines.extend(diagnostic(failure));
            lines
        }
        _ => vec![],
    }
}

/// The duration of `t` if it ran to its end, passed or failed: a skipped
/// or unfinished test has no duration to compare.
fn ran(t: &TestNode) -> Option<f64> {
    t.ms.filter(|_| matches!(t.status, Status::Passed | Status::Failed))
}

/// Appends the delta of `key`, which took `ms`, to `line`, if it has one.
fn with_delta(line: &mut Line<'static>, app: &App, key: &Key, ms: Option<f64>) {
    if let Some(d) = ms.and_then(|ms| super::history::delta(app, key, ms)) {
        line.spans.push(Span::raw("  "));
        line.spans.push(d);
    }
}

/// The lines of a suite's detail: its tests by status, its setup failure
/// and its suite-level notes.
fn suite_detail(s: &SuiteNode) -> Vec<Line<'static>> {
    let count = |want: fn(&Status) -> bool| s.tests.iter().filter(|t| want(&t.status)).count();
    let mut lines = vec![Line::from(format!(
        "{} tests: {} passed, {} failed, {} skipped",
        s.tests.len(),
        count(|st| *st == Status::Passed),
        count(|st| *st == Status::Failed),
        count(|st| matches!(st, Status::Skipped(_))),
    ))];
    if let Some(failure) = &s.setup {
        lines.push(heading("Setup"));
        lines.extend(diagnostic(failure));
    }

    lines.extend(notes(s));
    lines
}

/// `  POST /invoices/{id}  201  12 ms  billing:create  valid  trace 4bf9…`.
fn request_line(r: &RequestEvent) -> Line<'static> {
    let (status, style) = match r.status {
        Some(code) if code < 400 => (code.to_string(), Style::new().green()),
        Some(code) => (code.to_string(), Style::new().red()),
        None => ("error".to_string(), Style::new().red()),
    };
    let mut spans = vec![
        Span::raw(format!("  {} {}  ", r.method, r.path_template)),
        Span::styled(status, style),
        Span::raw(format!("  {}", duration(r.ms))),
    ];
    if let Some(op) = &r.operation {
        spans.push(Span::raw(format!("  {op}")));
    }

    match &r.validation {
        Validation::NotValidated => {}
        Validation::Ok => spans.push(Span::styled("  valid", Style::new().green())),
        Validation::Violation(v) => spans.push(Span::styled(format!("  {v}"), Style::new().red())),
    }

    if let Some(id) = &r.trace_id {
        spans.push(Span::raw(format!("  trace {id}")).dim());
    }

    Line::from(spans)
}

/// A failure as the console shows it: a miette diagnostic, without colour.
fn diagnostic(failure: &Failure) -> Vec<Line<'static>> {
    // As `SuiteReport::render_terminal`: a chain that disagrees with the
    // message would show other text than the reports, so it is left out.
    let chain: &[String] = if failure.chain.join(": ") == failure.message {
        &failure.chain
    } else {
        &[]
    };
    render_chain(&failure.message, chain, false)
        .trim_end()
        .lines()
        .map(|l| Line::from(l.to_string()).red())
        .collect()
}

/// A section heading in the detail pane.
fn heading(text: &str) -> Line<'static> {
    Line::from(text.to_string()).bold()
}

/// `left` and `right` on one line of `width`, `right` flush right.
/// `left` is cut short with `…` where both don't fit; a `width` of 0
/// means no limit.
fn padded(mut left: Span<'static>, right: &str, width: usize) -> Line<'static> {
    let room = width.saturating_sub(right.width() + 2);
    if width > 0 {
        left.content = truncate(&left.content, room).into();
    }

    let gap = width.saturating_sub(left.width() + right.width()).max(2);
    Line::from(vec![left, Span::raw(format!("{}{right}", " ".repeat(gap)))])
}

/// `s` cut to at most `cols` terminal columns, ending in `…` where it was
/// cut. Columns, not chars: a CJK character or an emoji takes two, a
/// combining mark none.
pub(super) fn truncate(s: &str, cols: usize) -> String {
    if s.width() <= cols {
        return s.to_string();
    }

    let mut used = 0;
    let mut cut: String = s
        .chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used < cols
        })
        .collect();
    cut.push('…');
    cut
}

/// The colour of a timeline bar.
fn status_style(s: &Status) -> Style {
    match s {
        Status::Failed => Style::new().fg(Color::Red),
        Status::Passed => Style::new().fg(Color::Green),
        _ => Style::new().fg(Color::Cyan),
    }
}

/// A duration, or nothing if there is none.
fn ms(ms: Option<f64>) -> String {
    ms.map(duration).unwrap_or_default()
}

/// `212 ms` below a second, `1.92 s` above.
pub(super) fn duration(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

/// `n` as a float, for the few columns of the timeline and waterfall.
pub(super) fn float(n: usize) -> f64 {
    f64::from(u32::try_from(n).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use apitest::Outcome;
    use apitest::contract::{DriftReport, Finding, Severity};
    use apitest::events::{Event, RunOutcome, StepId};
    use apitest::report::{SuiteReport, TestReport};

    use super::*;
    use crate::tui::app::tests::{finished, key};
    use crate::tui::sample::{self, TESTS, id};
    use crate::tui::ui::tests::screen;

    /// A request of `void_invoice` with `status`, `validation`, an
    /// operation and a trace id.
    fn request(status: Option<u16>, validation: Validation, op: Option<&str>) -> Event {
        Event::Request(RequestEvent {
            test: Some(id(TESTS[2])),
            step: Some(StepId(9)),
            method: "POST".into(),
            path_template: "/invoices/{id}/void".into(),
            operation: op.map(Into::into),
            status,
            ms: 5.0,
            at_ms: Some(2400.0),
            trace_id: op.map(|_| "4bf9".into()),
            validation,
            capture: None,
        })
    }

    /// The suite notes of a teardown error and two drift checks.
    fn notes() -> [Event; 2] {
        let report = SuiteReport {
            suite: "billing".into(),
            tests: vec![],
            setup_error: None,
            setup_chain: vec![],
            teardown_errors: vec!["cleanup: 503".into()],
            drift: vec![],
            notes: vec![],
            duration_ms: 1.0,
            not_run: false,
        };
        let drift = |findings| DriftReport {
            contract: "billing".into(),
            target: "qa".into(),
            pinned_version: "1".into(),
            live_version: "2".into(),
            source: "spec.yaml".into(),
            scope: "all".into(),
            findings,
        };
        let warning = Finding {
            severity: Severity::Warning,
            operation: "op".into(),
            location: "-".into(),
            message: "changed".into(),
        };
        [
            Event::SuiteFinished {
                report,
                setup_chain: vec![],
            },
            Event::DriftChecked {
                suite: "billing".into(),
                reports: vec![drift(vec![]), drift(vec![warning])],
            },
        ]
    }

    /// The sample run at `at`, with `refund` waiting, `void_invoice` in a
    /// step with two requests, and the suite's notes.
    fn busy_app(t0: Instant, at: Instant) -> App {
        let mut app = sample::app(t0);
        let started = Event::StepStarted {
            test: id(TESTS[2]),
            step: StepId(9),
            parent: None,
            name: "void it".into(),
        };
        let waiting = Event::TestWaiting {
            id: id(TESTS[3]),
            on: vec![],
        };
        let requests = [
            request(None, Validation::Ok, Some("billing:void")),
            request(Some(409), Validation::Violation("bad body".into()), None),
        ];
        for e in [started, waiting].iter().chain(&requests).chain(&notes()) {
            app.on_event(e, at);
        }

        app
    }

    /// A waiting test, a step still running, every kind of request line
    /// and the suite's notes; then, once the run was cancelled, a test it
    /// left unfinished and a failure whose chain disagrees with its message.
    #[test]
    fn waits_requests_notes_and_a_cancelled_run() {
        let t0 = Instant::now();
        let at = t0 + Duration::from_millis(2400);
        let mut app = busy_app(t0, at);
        for _ in 0..3 {
            app.on_key(key('j'));
        }

        // Later, so that the wait shows on the timeline.
        let shown = screen(&app, at + Duration::from_millis(600), 140, 30);
        for want in [
            "◷ refund",
            "waiting",
            "▒",
            "… void it",
            "POST /invoices/{id}/void  error  5 ms  billing:void  valid  trace 4bf9",
            "POST /invoices/{id}/void  409  5 ms  bad body",
            "✗ [teardown]  cleanup: 503",
            "✓ [contract] ",
            "⚠ [contract] ",
        ] {
            assert!(shown.contains(want), "no {want:?} in\n{shown}");
        }

        let report = TestReport {
            name: TESTS[3].into(),
            id: id(TESTS[3]),
            outcome: Outcome::Failed {
                message: "refund refused".into(),
                chain: vec![],
            },
            duration_ms: 5.0,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![],
        };
        let chain = vec!["something else".into()];
        app.on_event(&Event::TestFinished { report, chain }, at);
        app.on_event(&finished(RunOutcome::Cancelled), at);
        app.on_key(key('j'));

        let shown = screen(&app, at, 140, 30);
        for want in [
            "cancelled",
            "? void_invoice",
            "unfinished",
            "refund refused",
        ] {
            assert!(shown.contains(want), "no {want:?} in\n{shown}");
        }

        assert!(!shown.contains("something else"), "{shown}");
    }

    /// At the bottom of a tree taller than its pane, three rows up moves
    /// the selection, not the view: the rows below it stay on screen.
    #[test]
    fn moving_up_from_the_bottom_keeps_the_rows_below_in_view() {
        use apitest::events::{RunId, SuitePlan, TestPlan};
        use apitest::runner::Selection;
        use apitest::suite::Concurrency;

        let mut app = App::new(Selection::All, std::collections::HashMap::new());
        let t0 = Instant::now();
        app.run_started(t0);
        let tests = (0..30)
            .map(|i| TestPlan {
                id: format!("big::t{i:02}"),
                name: format!("t{i:02}"),
                concurrency: Concurrency::Serial,
                resources: vec![],
            })
            .collect();
        let started = Event::RunStarted {
            version: 1,
            run: RunId("r".into()),
            fingerprint: String::new(),
            fingerprint_inputs: vec![],
            host: "h".into(),
            suites: vec![SuitePlan {
                suite: "big".into(),
                tests,
            }],
        };
        app.on_event(&started, t0);

        for _ in 0..30 {
            app.on_key(key('j'));
            screen(&app, t0, 100, 24);
        }
        assert_eq!(app.tab.current(&app.tree), Some(Row::Test(0, 29)));
        let bottom = app.tab.tree_top.get();
        assert!(bottom > 0);
        for _ in 0..3 {
            app.on_key(key('k'));
        }
        let shown = screen(&app, t0, 100, 24);
        assert_eq!(app.tab.tree_top.get(), bottom);
        assert_eq!(app.tab.current(&app.tree), Some(Row::Test(0, 26)));
        // The tree's rows, not the detail pane's or the timeline's.
        for below in ["t27", "t28", "t29"] {
            assert!(shown.contains(&format!("│  · {below}  ")), "{shown}");
        }
    }

    /// An app whose run of suite `auth` ended with a failed setup that
    /// skipped its test `login`; its interactive test `ask` was held back.
    fn failed_setup_app(t0: Instant) -> App {
        use apitest::events::{RunId, SuitePlan, TestPlan};
        use apitest::runner::Selection;
        use apitest::suite::Concurrency;

        let mut app = App::new(Selection::All, std::collections::HashMap::new());
        app.run_started(t0);
        let plan = |name: &str| TestPlan {
            id: format!("auth::{name}"),
            name: name.into(),
            concurrency: Concurrency::Serial,
            resources: vec![],
        };
        let started = Event::RunStarted {
            version: 1,
            run: RunId("r".into()),
            fingerprint: String::new(),
            fingerprint_inputs: vec![],
            host: "h".into(),
            suites: vec![SuitePlan {
                suite: "auth".into(),
                tests: vec![plan("login"), plan("ask")],
            }],
        };
        let error = "fixture 'token' (suite) setup: variable 'TOKEN' is not set";
        let skipped = |name: &str| TestReport {
            name: name.into(),
            id: format!("auth::{name}"),
            steps: vec![],
            outcome: Outcome::Skipped {
                reason: if name == "ask" {
                    "interactive (non-interactive run)".into()
                } else {
                    format!("suite setup failed: {error}")
                },
            },
            duration_ms: 0.0,
            paused_ms: 0.0,
            teardown_errors: vec![],
        };
        let report = SuiteReport {
            suite: "auth".into(),
            tests: vec![skipped("login"), skipped("ask")],
            setup_error: Some(error.into()),
            setup_chain: vec![],
            teardown_errors: vec![],
            drift: vec![],
            notes: vec![],
            duration_ms: 3.0,
            not_run: false,
        };
        app.on_event(&started, t0);
        let finished = Event::SuiteFinished {
            report,
            setup_chain: vec![],
        };
        app.on_event(&finished, t0);
        app
    }

    /// A suite whose setup failed is marked so on its row; its setup error
    /// shows in the detail of the suite and of each test it skipped, not in
    /// that of a test skipped for another reason.
    #[test]
    fn a_failed_suite_setup_shows_on_the_suite_and_its_skipped_tests() {
        let t0 = Instant::now();
        let mut app = failed_setup_app(t0);
        assert_eq!(app.tab.current(&app.tree), Some(Row::Suite(0)));
        let shown = screen(&app, t0, 160, 24);
        for want in [
            "✗ auth",
            "setup failed",
            "Setup",
            "variable 'TOKEN' is not set",
        ] {
            assert!(shown.contains(want), "no {want:?} in\n{shown}");
        }

        app.on_key(key('j'));
        assert_eq!(app.tab.current(&app.tree), Some(Row::Test(0, 0)));
        let shown = screen(&app, t0, 160, 24);
        for want in [
            "skipped: suite setup failed: fixture 'token'",
            "Suite setup",
            "variable 'TOKEN' is not set",
        ] {
            assert!(shown.contains(want), "no {want:?} in\n{shown}");
        }

        // The held-back test was not skipped for the setup.
        app.on_key(key('j'));
        assert_eq!(app.tab.current(&app.tree), Some(Row::Test(0, 1)));
        let shown = screen(&app, t0, 160, 24);
        assert!(shown.contains("skipped: interactive"), "{shown}");
        assert!(!shown.contains("Suite setup"), "{shown}");
    }

    #[test]
    fn truncate_counts_terminal_columns() {
        assert_eq!(truncate("create_invoice", 16), "create_invoice");
        assert_eq!(truncate("create_invoice_twice", 16), "create_invoice_…");
        // Each of these takes two columns; the third would straddle the cut.
        let cut = truncate("請求書を作成する", 6);
        assert_eq!(cut, "請求…");
        assert!(cut.width() <= 6);
        // `é` as `e` and a combining accent is one column.
        let accented = "cre\u{301}er_la_facture";
        assert_eq!(truncate(accented, 16), accented);
        assert_eq!(truncate(accented, 4), "cre\u{301}…");
    }

    #[test]
    fn padded_fits_wide_names_in_the_width() {
        let line = padded(Span::raw("  ✓ 請求書を作成する請求書"), "212 ms", 20);
        assert_eq!(line.width(), 20, "{line}");
    }
}
