//! The Load tab: the tests to start a load run of, and the current or
//! last load run's statistics, throughput and latency charts, thresholds
//! and errors.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph, Sparkline, Wrap};

use apitest::events::{LoadSnapshot, Stats};

use super::run::truncate;
use crate::tui::load_tab::{LoadRun, LoadTab};
use crate::tui::mouse::{Hits, Pane};

/// Draws the Load tab `tab` as of `now` into `area`, its list into `hits`.
pub(super) fn draw(f: &mut Frame, area: Rect, tab: &LoadTab, hits: &Hits, now: Instant) {
    let [tests, right] =
        Layout::horizontal([Constraint::Percentage(30), Constraint::Min(0)]).areas(area);
    draw_list(f, tests, tab, hits);
    let Some(run) = &tab.run else {
        let text = vec![
            Line::from(format!(
                "Enter starts a load run of the selected test: {}.",
                tab.profile.describe()
            )),
            Line::from("apitest tui takes the profile flags of apitest load.").dim(),
        ];
        let block = Block::bordered().title(" Load ");
        let text = Paragraph::new(text).block(block).wrap(Wrap { trim: false });
        f.render_widget(text, right);
        return;
    };

    let [stats, throughput, latency, rest] = Layout::vertical([
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Min(0),
    ])
    .areas(right);
    draw_stats(f, stats, tab, run, now);
    let rates = tab.throughput();
    let title = format!(" Throughput {} req/s ", rates.last().copied().unwrap_or(0));
    draw_sparkline(f, throughput, &title, &rates, Color::Cyan);
    let p95 = tab.last().map_or(0.0, |s| s.http_stats.p95_ms);
    let title = format!(" Latency p95 {p95:.2} ms ");
    draw_sparkline(f, latency, &title, &tab.latency(), Color::Magenta);
    draw_outcome(f, rest, tab, run);
}

/// The tests, the selected one marked, interactive ones flagged.
fn draw_list(f: &mut Frame, area: Rect, tab: &LoadTab, hits: &Hits) {
    let width = usize::from(area.width.saturating_sub(4));
    let mut lines: Vec<Line> = tab
        .scenarios
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mark = if i == tab.row { "▸ " } else { "  " };
            let label = truncate(&s.label, width);
            let line = Line::from(format!("{mark}{label}"));
            match (i == tab.row, s.interactive) {
                (_, true) => line.dim(),
                (true, false) => line.bold(),
                (false, false) => line,
            }
        })
        .collect();
    if tab.scenarios.is_empty() {
        lines.push(Line::from("No tests loaded.").dim());
    }

    let rows = usize::from(area.height.saturating_sub(2)).max(1);
    let first = tab.row.saturating_sub(rows - 1);
    let len = tab.scenarios.len();
    hits.list(area, Pane::Load, |n| Some(first + n).filter(|r| *r < len));
    let scroll = u16::try_from(first).unwrap_or(u16::MAX);
    let block = Block::bordered().title(" Tests ");
    f.render_widget(Paragraph::new(lines).block(block).scroll((scroll, 0)), area);
}

/// The run's label, state, time and profile, and its statistics so far.
fn draw_stats(f: &mut Frame, area: Rect, tab: &LoadTab, run: &LoadRun, now: Instant) {
    let (state, color) = state(run);
    let secs = run.ended.unwrap_or(now).duration_since(run.started);
    let title = Line::from(vec![
        format!(" {} · ", run.label).into(),
        state.fg(color).bold(),
        format!(
            " · {:.1} s · {} ",
            secs.as_secs_f64(),
            tab.profile.describe()
        )
        .into(),
    ]);
    let lines = match (tab.last(), &run.end) {
        (Some(s), _) => stats_lines(s),
        (None, Some(Ok(r))) if r.skipped.is_some() => vec![Line::from("nothing ran").dim()],
        (None, _) => vec![Line::from("waiting for the first tick").dim()],
    };
    let block = Block::bordered().title(title);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// What the run is doing or how it ended, and its colour.
fn state(run: &LoadRun) -> (&'static str, Color) {
    match (&run.end, run.stopping) {
        (None, false) => ("running", Color::Cyan),
        (None, true) => ("stopping", Color::Yellow),
        (Some(Ok(_)), true) => ("stopped", Color::Yellow),
        (Some(Ok(r)), false) if r.skipped.is_some() => ("skipped", Color::Yellow),
        (Some(Ok(r)), false) if r.passed() => ("passed", Color::Green),
        (Some(Ok(_)), false) => ("failed", Color::Red),
        (Some(Err(_)), _) => ("crashed", Color::Red),
    }
}

/// A header and a row each for HTTP requests and iterations.
fn stats_lines(s: &LoadSnapshot) -> Vec<Line<'static>> {
    let header = format!(
        "{:<5} {:>7} {:>6} {:>9} {:>8} {:>8} {:>8} {:>8}",
        "", "n", "failed", "rate", "p50", "p95", "p99", "max"
    );
    vec![
        Line::from(header).dim(),
        Line::from(stats_row("http", &s.http_stats)),
        Line::from(stats_row("iters", &s.iteration_stats)),
    ]
}

/// One row of [`stats_lines`].
fn stats_row(label: &str, st: &Stats) -> String {
    let ms = |v: f64| format!("{v:.2}ms");
    format!(
        "{label:<5} {:>7} {:>6} {:>7.1}/s {:>8} {:>8} {:>8} {:>8}",
        st.count,
        st.failed,
        st.rate_per_s,
        ms(st.p50_ms),
        ms(st.p95_ms),
        ms(st.p99_ms),
        ms(st.max_ms)
    )
}

/// A sparkline of `data` titled `title`, its latest values in view.
fn draw_sparkline(f: &mut Frame, area: Rect, title: &str, data: &[u64], color: Color) {
    let width = usize::from(area.width.saturating_sub(2));
    let shown = &data[data.len().saturating_sub(width)..];
    let spark = Sparkline::default()
        .block(Block::bordered().title(title.to_string()))
        .data(shown)
        .style(Style::new().fg(color));
    f.render_widget(spark, area);
}

/// The thresholds as they stand, the errors so far, and once the run
/// ended its setup and teardown errors and verdict, as `apitest load`
/// reports them.
fn draw_outcome(f: &mut Frame, area: Rect, tab: &LoadTab, run: &LoadRun) {
    let red = Style::new().fg(Color::Red);
    let so_far = if run.end.is_none() { " so far" } else { "" };
    let mut lines: Vec<Line> = tab
        .thresholds()
        .iter()
        .map(|t| {
            let (mark, color) = if t.passed {
                ("✓", Color::Green)
            } else {
                ("✗", Color::Red)
            };
            Line::styled(
                format!("{mark} {}  (actual {:.3}{so_far})", t.expr, t.actual),
                Style::new().fg(color),
            )
        })
        .collect();
    if let Some(s) = tab.last() {
        lines.push(Line::from(format!(
            "{} failed iterations, {} failed requests",
            s.failed_iterations, s.failed_requests
        )));
        lines.extend(
            s.errors
                .iter()
                .map(|e| Line::styled(format!("error sample: {e}"), red)),
        );
    }

    match &run.end {
        Some(Ok(report)) => {
            let errors = report
                .setup_error
                .iter()
                .map(|e| format!("✗ setup failed: {e}"));
            let teardown = report
                .teardown_errors
                .iter()
                .map(|e| format!("✗ teardown: {e}"));
            lines.extend(errors.chain(teardown).map(|e| Line::styled(e, red)));
            lines.push(match &report.skipped {
                Some(reason) => Line::from(format!("SKIPPED  {reason}")).yellow(),
                None if report.passed() => Line::from("PASSED").green().bold(),
                None => Line::from("FAILED").red().bold(),
            });
        }
        Some(Err(message)) => lines.push(Line::styled(message.clone(), red)),
        None => {}
    }

    let block = Block::bordered().title(" Thresholds and errors ");
    let text = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false });
    f.render_widget(text, area);
}
