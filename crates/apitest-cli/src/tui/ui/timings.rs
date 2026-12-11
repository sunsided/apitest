//! The timing views of the Run tab's right pane: the selected test's
//! waterfall, the run's slowest steps and requests, and percentiles per
//! operation.

use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::run::{duration, float, truncate};
use crate::tui::app::App;
use crate::tui::timings::Timings;
use crate::tui::tree::TestNode;

/// How many rows the slowest view lists.
const SLOWEST: usize = 20;

/// The widest the waterfall's label column gets.
const LABEL: usize = 28;

/// Width of a duration column: `1234 ms`, `12.34 s`.
const DURATION: usize = 8;

/// Width of the delta column: `▲ +1.10 s (n=5)`.
const DELTA: usize = 16;

/// One bar of the waterfall.
struct Bar {
    /// How deep it nests: steps by their depth, requests under their step.
    depth: usize,
    /// What it is.
    label: String,
    /// When it began, in ms since the run started.
    at: f64,
    /// How long it took.
    ms: f64,
    /// Its colour.
    style: Style,
}

/// The waterfall of test `t` in a pane `width` columns wide: its steps,
/// requests and phases in the order they began, each a bar on one time
/// axis from the first start to the last end.
pub(super) fn waterfall(t: &TestNode, width: usize) -> Vec<Line<'static>> {
    let (mut bars, missing) = bars(t);
    let mut lines = vec![];
    if bars.is_empty() {
        lines.push(Line::from("no timings yet").dim());
    } else {
        bars.sort_by(|a, b| a.at.total_cmp(&b.at));
        let start = bars.iter().map(|b| b.at).fold(f64::INFINITY, f64::min);
        let stop = bars.iter().map(|b| b.at + b.ms).fold(start, f64::max);
        let label = LABEL.min(width / 3);
        let cols = width.saturating_sub(label + DURATION + 2).max(1);
        let axis = Axis {
            start,
            per_col: (stop - start).max(1.0) / float(cols),
            cols,
        };
        let total = duration(stop - start);
        let gap = cols.saturating_sub(1 + total.width());
        lines.push(Line::from(format!("{} 0{}{total}", " ".repeat(label), " ".repeat(gap))).dim());
        lines.extend(bars.iter().map(|b| bar_line(b, label, &axis)));
    }

    if missing > 0 {
        lines.push(Line::from(format!("{missing} without a start time, not shown")).dim());
    }

    lines
}

/// The finished steps, requests and phases of `t` as bars, and how many
/// finished ones have no start time (from an older stream, or steps only
/// its report had).
fn bars(t: &TestNode) -> (Vec<Bar>, usize) {
    let mut bars = vec![];
    let mut missing = 0;
    let mut add = |at: Option<f64>, bar: Bar| match at {
        Some(at) => bars.push(Bar { at, ..bar }),
        None => missing += 1,
    };
    for p in &t.phases {
        let style = if p.failed {
            Style::new().red()
        } else {
            Style::new().magenta()
        };
        add(p.at, bar(0, &p.label, p.ms, style));
    }

    for s in &t.steps {
        let Some(ms) = s.ms else { continue };
        let style = if s.error.is_some() {
            Style::new().red()
        } else {
            Style::new().green()
        };
        add(s.at, bar(s.depth, &s.name, ms, style));
    }

    for r in &t.requests {
        let depth = t
            .steps
            .iter()
            .find(|s| Some(s.id) == r.step)
            .map_or(0, |s| s.depth + 1);
        let ok = r.status.is_some_and(|c| c < 400);
        let style = if ok {
            Style::new().cyan()
        } else {
            Style::new().red()
        };
        let label = format!("{} {}", r.method, r.path_template);
        add(r.at_ms, bar(depth, &label, r.ms, style));
    }

    (bars, missing)
}

/// A bar not yet placed on the axis.
fn bar(depth: usize, label: &str, ms: f64, style: Style) -> Bar {
    Bar {
        depth,
        label: label.to_string(),
        at: 0.0,
        ms,
        style,
    }
}

/// The waterfall's time axis.
struct Axis {
    /// The first start, in ms since the run started.
    start: f64,
    /// Milliseconds per column.
    per_col: f64,
    /// Columns of the bars.
    cols: usize,
}

impl Axis {
    /// The column `ms` since the run started falls in, rounded `up` or
    /// down, within the axis.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a column index of a few hundred at most; the cast saturates and is clamped"
    )]
    fn col(&self, ms: f64, up: bool) -> usize {
        let x = (ms - self.start) / self.per_col;
        let x = if up { x.ceil() } else { x.floor() };
        (x as usize).min(self.cols)
    }
}

/// `  post            ████     1.44 s`: the bar of `b` under a label
/// `label` columns wide; a bar is at least one column.
fn bar_line(b: &Bar, label: usize, axis: &Axis) -> Line<'static> {
    let from = axis.col(b.at, false).min(axis.cols - 1);
    let to = axis.col(b.at + b.ms, true).clamp(from + 1, axis.cols);
    let name = truncate(&format!("{}{}", "  ".repeat(b.depth), b.label), label);
    let pad = label.saturating_sub(name.width());
    Line::from(vec![
        Span::raw(format!("{name}{} ", " ".repeat(pad))),
        Span::raw(" ".repeat(from)),
        Span::styled("█".repeat(to - from), b.style),
        Span::raw(format!(
            "{} {:>DURATION$}",
            " ".repeat(axis.cols - to),
            duration(b.ms)
        )),
    ])
}

/// The run's slowest steps and requests, slowest first: duration, with
/// history on the delta to the baseline, kind, name and, where the pane
/// `width` leaves room, the test it ran in.
pub(super) fn slowest(app: &App, width: usize) -> Vec<Line<'static>> {
    let rows = app.timings.slowest(SLOWEST);
    if rows.is_empty() {
        return vec![Line::from("no steps or requests yet").dim()];
    }

    rows.into_iter()
        .map(|r| {
            let mut spans = vec![Span::raw(format!("{:>DURATION$}  ", duration(r.ms)))];
            if app.history.is_some() {
                let d = super::history::delta(app, &Timings::key(r), r.ms);
                let d = d.unwrap_or_default();
                let pad = DELTA.saturating_sub(d.width());
                spans.extend([d, Span::raw(" ".repeat(pad + 2))]);
            }

            let what = format!("{:<7}  {}", r.kind, r.name);
            let used: usize = spans.iter().map(Span::width).sum::<usize>() + what.width();
            let room = width.saturating_sub(used + 2);
            let owner = if room > 1 {
                truncate(&r.owner, room)
            } else {
                String::new()
            };
            spans.extend([Span::raw(what), Span::raw(format!("  {owner}")).dim()]);
            Line::from(spans)
        })
        .collect()
}

/// Count, p50, p90, p99 and max of each operation, the slowest p99
/// first. The operation comes last; where it doesn't fit the pane
/// `width`, it gets a line of its own above its numbers.
pub(super) fn percentiles(t: &Timings, width: usize) -> Vec<Line<'static>> {
    let rows = t.percentiles();
    if rows.is_empty() {
        return vec![Line::from("no requests yet").dim()];
    }

    let row = |count: &str, cells: [&str; 4]| {
        let [p50, p90, p99, max] = cells;
        format!("{count:>5} {p50:>DURATION$} {p90:>DURATION$} {p99:>DURATION$} {max:>DURATION$}  ")
    };
    let header = row("count", ["p50", "p90", "p99", "max"]) + "operation";
    let mut lines = vec![Line::from(header).bold()];
    for r in &rows {
        let cells = [r.p50, r.p90, r.p99, r.max].map(duration);
        let numbers = row(&r.count.to_string(), cells.each_ref().map(String::as_str));
        if numbers.width() + r.key.width() <= width {
            lines.push(Line::from(numbers + r.key.as_str()));
        } else {
            lines.push(Line::from(r.key.clone()));
            lines.push(Line::from(numbers));
        }
    }

    lines
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use std::collections::HashMap;

    use apitest::Outcome;
    use apitest::context::Scope;
    use apitest::events::{Event, ScopeEvent};
    use apitest::report::{StepReport, TestReport};
    use apitest::runner::Selection;

    use crate::tui::app::App;
    use crate::tui::app::tests::key;
    use crate::tui::sample::{self, TESTS, id};
    use crate::tui::ui::tests::screen;

    /// The sample run with a fixture setup and a failed cleanup of
    /// `create_invoice`, `create_invoice` selected, after `presses` of `t`.
    fn app(t0: Instant, presses: usize) -> App {
        let mut app = sample::app(t0);
        let scope = format!("billing/vu-0/{}", TESTS[1]);
        let fixture = Event::ScopeFinished {
            path: scope.clone(),
            kind: ScopeEvent::Fixture {
                name: "db".into(),
                scope: Scope::Test,
            },
            ms: 8.0,
            at_ms: Some(301.0),
            error: None,
        };
        let cleanup = Event::CleanupFinished {
            scope,
            label: "drop".into(),
            ms: 150.0,
            at_ms: Some(2060.0),
            error: Some("gone".into()),
        };
        for e in [fixture, cleanup] {
            app.on_event(&e, t0);
        }

        for c in ['j', 'j'] {
            app.on_key(key(c));
        }

        for _ in 0..presses {
            app.on_key(key('t'));
        }

        app
    }

    /// The right pane's rows of `shown`, a 100-column screen, from the
    /// title down `rows` lines, borders left out.
    fn pane(shown: &str, rows: usize) -> Vec<String> {
        shown
            .lines()
            .skip(1)
            .take(rows)
            .map(|l| {
                let inner: String = l.chars().skip(46).collect();
                inner.trim_end_matches(['│', '┐']).trim_end().to_string()
            })
            .collect()
    }

    /// Steps nest, requests sit under their step, and the fixture and the
    /// cleanup get bars of their own, on one axis in run time.
    #[test]
    fn waterfall_of_a_test() {
        let t0 = Instant::now();
        let shown = screen(&app(t0, 1), t0 + Duration::from_millis(2500), 100, 24);
        assert_eq!(
            pane(&shown, 9),
            [
                " Waterfall · billing::create_invoice ────────────────",
                "                  0                   1.91 s",
                "fixture db        █                              8 ms",
                "create draft      ████                         240 ms",
                "finalize             █████████████████████     1.49 s",
                "  post               █████████████████████     1.44 s",
                "    POST /invoic…    █████████████████████     1.43 s",
                "cleanup drop                             ███   150 ms",
                "",
            ],
            "{shown}"
        );
    }

    /// A suite row has no waterfall; a test without timings says so, and
    /// steps without a start time are counted instead of drawn.
    #[test]
    fn waterfall_without_bars() {
        let t0 = Instant::now();
        let mut app = sample::app(t0);
        app.on_key(key('t'));
        let at = t0 + Duration::from_millis(2500);
        assert!(screen(&app, at, 100, 24).contains("select a test for its waterfall"));

        for _ in 0..4 {
            app.on_key(key('j'));
        }
        assert!(screen(&app, at, 100, 24).contains("no timings yet"));

        let report = TestReport {
            name: TESTS[3].into(),
            id: id(TESTS[3]),
            outcome: Outcome::Passed,
            duration_ms: 5.0,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![StepReport {
                name: "old".into(),
                duration_ms: 4.0,
                error: None,
                id: None,
                parent: None,
                verdict: None,
            }],
        };
        let chain = vec![];
        app.on_event(&Event::TestFinished { report, chain }, at);
        let shown = screen(&app, at, 100, 24);
        assert!(shown.contains("no timings yet"), "{shown}");
        assert!(
            shown.contains("1 without a start time, not shown"),
            "{shown}"
        );
    }

    /// Slowest lists steps and requests across tests, slowest first, with
    /// the test where there is room; percentiles group requests, and an
    /// operation that doesn't fit gets a line of its own.
    #[test]
    fn slowest_and_percentiles_of_the_run() {
        let t0 = Instant::now();
        let at = t0 + Duration::from_millis(2500);
        let shown = screen(&app(t0, 2), at, 100, 24);
        assert_eq!(
            pane(&shown, 7)[1..],
            [
                "  1.49 s  step     finalize  billing::create_invoice",
                "  1.44 s  step     post  billing::create_invoice",
                "  1.43 s  request  POST /invoices/{id}/finalize  bil…",
                "  240 ms  step     create draft  billing::create_inv…",
                "  190 ms  step     list  billing::list_invoices",
                "  180 ms  request  GET /invoices  billing::list_invo…",
            ],
            "{shown}"
        );

        let shown = screen(&app(t0, 3), at, 100, 24);
        assert_eq!(
            pane(&shown, 6)[1..],
            [
                "count      p50      p90      p99      max  operation",
                "POST /invoices/{id}/finalize",
                "    1   1.43 s   1.43 s   1.43 s   1.43 s",
                "GET /invoices",
                "    1   180 ms   180 ms   180 ms   180 ms",
            ],
            "{shown}"
        );

        let wide = screen(&app(t0, 3), at, 200, 24);
        assert!(
            wide.contains("    1   180 ms   180 ms   180 ms   180 ms  GET /invoices"),
            "{wide}"
        );
    }

    /// Before any step or request, slowest and percentiles say so; a
    /// fourth `t` is back at the detail.
    #[test]
    fn empty_views_and_back_to_the_detail() {
        let mut app = App::new(Selection::All, HashMap::new());
        let now = Instant::now();
        app.run_started(now);
        app.on_key(key('t'));
        app.on_key(key('t'));
        assert!(screen(&app, now, 100, 10).contains("no steps or requests yet"));
        app.on_key(key('t'));
        assert!(screen(&app, now, 100, 10).contains("no requests yet"));
        app.on_key(key('t'));
        assert!(screen(&app, now, 100, 10).contains("no tests yet"));
    }
}
