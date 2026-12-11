//! What the history adds to the Run tab: the runs pane, deltas against
//! the baseline, and a test's outcomes and durations over the kept runs.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use apitest::Outcome;
use apitest::events::RunOutcome;

use super::run::{duration, float, truncate};
use super::scroll;
use crate::tui::app::App;
use crate::tui::baseline::{Key, Value};
use crate::tui::history::{Entry, Mode, RecordedSelection};
use crate::tui::run_tab::Focus;

/// Sparkline bars, lowest first.
const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// How many rows the runs pane shows at most.
pub(super) const RUNS_ROWS: usize = 6;

/// The runs pane: every run file, newest first, with its display number,
/// time, outcome, selection, fingerprint and host; `●` marks the pinned
/// run, `▸` the opened one.
pub(super) fn runs_pane(f: &mut Frame, area: Rect, app: &App) {
    let width = usize::from(area.width.saturating_sub(2));
    let focused = app.tab.focus == Focus::Runs;
    let lines: Vec<Line> = app
        .runs
        .entries
        .iter()
        .rev()
        .enumerate()
        .map(|(i, e)| {
            let line = Line::from(truncate(&run_row(app, e), width));
            match (i == app.tab.run_row, focused) {
                (true, true) => line.reversed(),
                (true, false) => line.bold(),
                _ => line,
            }
        })
        .collect();
    let lines = if lines.is_empty() {
        vec![Line::from("no runs yet").dim()]
    } else {
        lines
    };

    let visible = usize::from(area.height.saturating_sub(2));
    let top = &app.tab.runs_top;
    let len = app.runs.entries.len();
    top.set(scroll::follow(
        top.get(),
        app.tab.run_row,
        len,
        visible,
        scroll::MARGIN,
    ));
    let offset = u16::try_from(top.get()).unwrap_or(u16::MAX);
    let first = top.get();
    let pane = crate::tui::mouse::Pane::Runs;
    app.hits
        .list(area, pane, |n| Some(first + n).filter(|r| *r < len));
    let mut block = Block::bordered().title(" Runs ");
    if focused {
        block = block.border_style(Style::new().cyan());
    }
    f.render_widget(Paragraph::new(lines).block(block).scroll((offset, 0)), area);
}

/// `● #14 11-19 14:53:06 passed  all  3f9a0c1e  host`, or the reason a
/// file is unreadable.
fn run_row(app: &App, e: &Entry) -> String {
    let pin = if app.runs.pinned.as_deref() == Some(e.name.as_str()) {
        '●'
    } else if app.opened() == Some(e.name.as_str()) {
        '▸'
    } else {
        ' '
    };
    // `20261119T145306.123Z-…`: month, day, and the time of day.
    let n = &e.name;
    let at = format!(
        "{}-{} {}:{}:{}",
        &n[4..6],
        &n[6..8],
        &n[9..11],
        &n[11..13],
        &n[13..15]
    );
    let head = format!("{pin} #{:<3} {at}", e.number);
    let run = match &e.run {
        Ok(run) => run,
        Err(why) => return format!("{head} unreadable: {why}"),
    };

    let outcome = match &run.outcome {
        RunOutcome::Passed => "passed",
        RunOutcome::Failed => "failed",
        RunOutcome::Cancelled => "cancelled",
        RunOutcome::Crashed { .. } => "crashed",
    };
    let selection = match &run.selection {
        // A watch-mode rerun of some of the loaded suites.
        RecordedSelection::All
            if app.basis.mode == Mode::InProcess
                && run.suites.is_subset(&app.basis.set)
                && run.suites != app.basis.set =>
        {
            let n = run.suites.len();
            format!("{n} suite{}", if n == 1 { "" } else { "s" })
        }
        RecordedSelection::All => "all".to_string(),
        RecordedSelection::Matching(_) => "--only".into(),
        RecordedSelection::Exact(ids) => format!("{} picked", ids.len()),
        RecordedSelection::External { filter, .. } => {
            filter.clone().unwrap_or_else(|| "narrowed".into())
        }
    };
    let fingerprint: String = run
        .fingerprint
        .as_deref()
        .unwrap_or("mixed")
        .chars()
        .take(8)
        .collect();
    let host = run.host.as_deref().unwrap_or("mixed");
    format!("{head} {outcome:<9} {selection}  {fingerprint}  {host}")
}

/// The change of `key`, which took `ms`, against its baseline:
/// `▲ +1.10 s (n=5)`, `▼ −250 ms (n=3)`, or `— failed in #13` where the
/// pinned run has no comparable value; nothing within the thresholds or
/// without a baseline.
pub(super) fn delta(app: &App, key: &Key, ms: f64) -> Option<Span<'static>> {
    match app.baselines.get(key)? {
        Value::Not(why) => Some(Span::raw(format!("— {why}")).dim()),
        Value::Ms { ms: base, runs } => {
            let d = app.thresholds.delta(ms, *base)?;
            let text = format!("{} (n={runs})", duration(d.abs()));
            Some(if d > 0.0 {
                Span::raw(format!("▲ +{text}")).red()
            } else {
                Span::raw(format!("▼ −{text}")).green()
            })
        }
    }
}

/// `▲` or `▼` where `key`, which took `ms`, changed against its baseline.
pub(super) fn marker(app: &App, key: &Key, ms: f64) -> Option<char> {
    match app.baselines.get(key)? {
        Value::Ms { ms: base, .. } => {
            let d = app.thresholds.delta(ms, *base)?;
            Some(if d > 0.0 { '▲' } else { '▼' })
        }
        Value::Not(_) => None,
    }
}

/// Test `id` over the kept runs, oldest first, in a pane `width` columns
/// wide: its durations as a sparkline and its outcomes below, `·` where a
/// run didn't have it. Nothing if no kept run has it.
pub(super) fn sparkline(app: &App, id: &str, width: usize) -> Vec<Line<'static>> {
    let points: Vec<Option<(f64, char)>> = app
        .runs
        .entries
        .iter()
        .filter_map(|e| e.run.as_ref().ok())
        .map(|run| {
            let t = run
                .reports
                .iter()
                .flat_map(|s| &s.tests)
                .find(|t| t.id == id)?;
            let mark = match t.outcome {
                Outcome::Skipped { .. } => '○',
                _ if t.passed() => '✓',
                _ => '✗',
            };
            Some((t.duration_ms, mark))
        })
        .collect();
    let points = &points[points.len().saturating_sub(width.saturating_sub(2).max(1))..];
    let ms: Vec<f64> = points.iter().flatten().map(|(ms, _)| *ms).collect();
    let Some(lo) = ms.iter().copied().reduce(f64::min) else {
        return vec![];
    };

    let hi = ms.iter().copied().fold(lo, f64::max);
    let bars: String = points
        .iter()
        .map(|p| p.map_or(' ', |(ms, _)| bar(ms, lo, hi)))
        .collect();
    let marks: String = points.iter().map(|p| p.map_or('·', |(_, m)| m)).collect();
    vec![
        Line::from("History").bold(),
        Line::from(vec![
            Span::raw(format!("  {bars}")).cyan(),
            Span::raw(format!("  {} – {}", duration(lo), duration(hi))).dim(),
        ]),
        Line::from(format!("  {marks}")),
    ]
}

/// The bar of `ms` between `lo` and `hi`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the index is rounded from 0.0..=7.0 and clamped"
)]
fn bar(ms: f64, lo: f64, hi: f64) -> char {
    if hi <= lo {
        return BARS[3];
    }

    let i = ((ms - lo) / (hi - lo) * float(BARS.len() - 1)).round() as usize;
    BARS[i.min(BARS.len() - 1)]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use apitest::events::{RequestEvent, Validation};
    use apitest::report::{StepReport, SuiteReport, TestReport};

    use super::*;
    use crate::tui::app::tests::key;
    use crate::tui::baseline::tests::runs;
    use crate::tui::baseline::{Baselines, Basis, Shown};
    use crate::tui::history::tests::run_file;
    use crate::tui::history::{History, RunFile};
    use crate::tui::sample::{self, TESTS, id};
    use crate::tui::ui::tests::screen;

    /// A full, passed run of the sample suite: `list_invoices` took 100 ms
    /// (its step `list` too, its request 50 ms), `create_invoice` 1 s (its
    /// step `create draft` 100 ms); `list_invoices` failed if `failed`.
    fn earlier(failed: bool) -> RunFile {
        let test = |name: &str, ms: f64, step: &str| TestReport {
            name: name.into(),
            id: id(name),
            outcome: Outcome::Passed,
            duration_ms: ms,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![StepReport {
                name: step.into(),
                duration_ms: 100.0,
                error: None,
                id: None,
                parent: None,
                verdict: None,
            }],
        };
        let mut list = test(TESTS[0], 100.0, "list");
        if failed {
            list.outcome = Outcome::Failed {
                message: "x".into(),
                chain: vec![],
            };
        }

        let mut f = run_file(RunOutcome::Passed);
        f.fingerprint = Some(String::new());
        f.host = Some("h".into());
        f.suites = BTreeSet::from(["billing".to_string()]);
        f.reports = vec![SuiteReport {
            suite: "billing".into(),
            tests: vec![list, test(TESTS[1], 1000.0, "create draft")],
            setup_error: None,
            setup_chain: vec![],
            teardown_errors: vec![],
            drift: vec![],
            notes: vec![],
            duration_ms: 1100.0,
            not_run: false,
        }];
        f.requests = vec![RequestEvent {
            test: Some(id(TESTS[0])),
            step: None,
            method: "GET".into(),
            path_template: "/invoices".into(),
            operation: None,
            status: Some(200),
            ms: 50.0,
            at_ms: None,
            trace_id: None,
            validation: Validation::NotValidated,
            capture: None,
        }];
        f
    }

    /// The sample run compared with `files`, the last one pinned if `pin`.
    fn app(files: Vec<RunFile>, pin: bool, t0: Instant) -> App {
        let mut app = sample::app(t0);
        app.history = Some(History {
            dir: PathBuf::new(),
        });
        app.runs = runs(files);
        if pin {
            app.runs.pinned = app.runs.entries.last().map(|e| e.name.clone());
        }

        let shown = Shown {
            name: None,
            fingerprint: Some(""),
            inputs: &[],
            host: Some("h"),
            rustflags: &std::collections::BTreeMap::new(),
        };
        let basis = Basis::suites(BTreeSet::from(["billing".into()]));
        app.baselines = Baselines::of(&app.runs, &basis, &shown);
        app
    }

    /// Slower tests get `▲` in the tree and the whole delta, with how many
    /// runs it rests on, in the detail and the slowest view; the detail
    /// ends with the test's history.
    #[test]
    fn deltas_and_history_of_the_sample_run() {
        let t0 = Instant::now();
        let at = t0 + Duration::from_millis(2500);
        let mut app = app(vec![earlier(false), earlier(false)], false, t0);
        for c in ['j', 'j'] {
            app.on_key(key(c));
        }

        let shown = screen(&app, at, 120, 30);
        for want in [
            "vs median of 2",
            "212 ms ▲",
            "1.92 s ▲",
            "✗ create_invoice  1.92 s  ▲ +920 ms (n=2)",
            "✓ create draft  240 ms  ▲ +140 ms (n=2)",
            "History",
            "  ▄▄  1.00 s – 1.00 s",
            "  ✓✓",
        ] {
            assert!(shown.contains(want), "no {want:?} in\n{shown}");
        }

        app.on_key(key('t'));
        app.on_key(key('t'));
        let shown = screen(&app, at, 120, 30);
        for want in [
            "  190 ms  ▲ +90 ms (n=2)    step     list",
            "  180 ms  ▲ +130 ms (n=2)   request  GET /invoices",
            "  1.43 s                    request  POST",
        ] {
            assert!(shown.contains(want), "no {want:?} in\n{shown}");
        }
    }

    /// A pinned run where a test failed gives it no delta, but says so.
    #[test]
    fn a_test_that_failed_in_the_pinned_run_says_so() {
        let t0 = Instant::now();
        let mut app = app(vec![earlier(false), earlier(true)], true, t0);
        app.on_key(key('j'));
        let shown = screen(&app, t0 + Duration::from_millis(2500), 120, 30);
        assert!(shown.contains("vs #2"), "{shown}");
        assert!(shown.contains("212 ms  — failed in #2"), "{shown}");
    }

    /// A test skipped in this run is not compared: no `▼` for its 0 ms.
    #[test]
    fn a_skipped_test_has_no_delta() {
        let t0 = Instant::now();
        let mut app = app(vec![earlier(false)], false, t0);
        let report = TestReport {
            name: TESTS[0].into(),
            id: id(TESTS[0]),
            outcome: Outcome::Skipped {
                reason: "setup failed".into(),
            },
            duration_ms: 0.0,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![],
        };
        app.on_event(
            &apitest::events::Event::TestFinished {
                report,
                chain: vec![],
            },
            t0,
        );
        app.on_key(key('j'));
        let shown = screen(&app, t0 + Duration::from_millis(2500), 120, 30);
        assert!(shown.contains("○ list_invoices"), "{shown}");
        assert!(!shown.contains('▼'), "{shown}");
    }

    #[test]
    fn bars_scale_between_the_extremes() {
        assert_eq!(bar(1.0, 1.0, 1.0), '▄');
        assert_eq!(bar(1.0, 1.0, 9.0), '▁');
        assert_eq!(bar(9.0, 1.0, 9.0), '█');
        assert_eq!(bar(5.0, 1.0, 9.0), '▅');
    }
}
