//! Drawing the state: header with tabs and run status, the tab, the key
//! bar, and the help screen on top.

use std::fmt::Write as _;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

use apitest::events::RunOutcome;

use crate::app::App;
use crate::keys;
use crate::model::RunInfo;

/// Draws `app` as of `now` into `f`.
pub(crate) fn draw(f: &mut Frame, app: &App, now: Instant) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(f.area());

    draw_header(f, header, &app.run, now);
    draw_run_tab(f, body, &app.run);
    draw_footer(f, footer, app);
    if app.help {
        draw_help(f, body);
    }
}

/// The tab bar on the left, the run's status on the right.
fn draw_header(f: &mut Frame, area: Rect, run: &RunInfo, now: Instant) {
    let tabs = Line::from(vec![" apitest  ".bold(), "[Run]".reversed()]);
    f.render_widget(Paragraph::new(tabs), area);
    let status = Line::from(run_status(run, now)).right_aligned();
    f.render_widget(Paragraph::new(status), area);
}

/// `run #2 · failed · 7/7 · 1 failed · 4.1 s`, coloured by how it ended.
fn run_status(run: &RunInfo, now: Instant) -> Vec<Span<'static>> {
    if run.started.is_none() {
        return vec![];
    }

    let (word, color) = match run.ended.as_ref().map(|(_, o)| o) {
        None => ("running", Color::Cyan),
        Some(RunOutcome::Passed) => ("passed", Color::Green),
        Some(RunOutcome::Failed) => ("failed", Color::Red),
        Some(RunOutcome::Cancelled) => ("cancelled", Color::Yellow),
        Some(RunOutcome::Crashed { .. }) => ("crashed", Color::Red),
    };
    let mut text = format!(" · {}/{}", run.finished, run.planned);
    if run.failed > 0 {
        let _ = write!(text, " · {} failed", run.failed);
    }
    let _ = write!(text, " · {:.1} s ", run.elapsed(now).as_secs_f64());

    vec![
        Span::raw(format!("run #{} · ", run.number)),
        Span::styled(word, Style::new().fg(color).bold()),
        Span::raw(text),
    ]
}

/// The Run tab: how far the run got, and why it crashed if it did.
fn draw_run_tab(f: &mut Frame, area: Rect, run: &RunInfo) {
    let mut lines = vec![Line::from(format!(
        "{} of {} tests finished, {} failed, {} skipped",
        run.finished, run.planned, run.failed, run.skipped
    ))];
    if let Some((_, RunOutcome::Crashed { message })) = &run.ended {
        lines.push(Line::from(format!("the run crashed: {message}")).red());
    }

    let block = Block::bordered().title(" Run ");
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The key bar, and a notice on the right if there is one.
fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let bar = format!(" {}", keys::bar(keys::RUN_TAB));
    f.render_widget(Paragraph::new(bar.dim()), area);
    if let Some(n) = &app.notice {
        let notice = Line::from(format!("{n} ").yellow()).right_aligned();
        f.render_widget(Paragraph::new(notice), area);
    }
}

/// The help screen, centred over `area`.
fn draw_help(f: &mut Frame, area: Rect) {
    let lines: Vec<Line> = keys::help(keys::RUN_TAB)
        .into_iter()
        .map(Line::from)
        .collect();
    let width = lines.iter().map(Line::width).max().unwrap_or(0) + 2;
    let height = lines.len() + 2;
    let popup = area.centered(
        Constraint::Length(u16::try_from(width).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(height).unwrap_or(u16::MAX)),
    );
    f.render_widget(Clear, popup);
    let block = Block::bordered()
        .title(" Keys ")
        .title_bottom(" any key closes ");
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::app::tests::{finished, key};
    use apitest::runner::Selection;

    /// The screen `app` draws at `now`, `width` by `height`, one string per
    /// row with trailing blanks removed.
    pub(crate) fn screen(app: &App, now: Instant, width: u16, height: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| draw(f, app, now)).unwrap();
        let buf = t.backend().buffer();
        (0..height)
            .map(|y| {
                let row: String = (0..width).map(|x| buf[(x, y)].symbol()).collect();
                row.trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn shell_while_running_and_after() {
        let mut app = App::new(Selection::All);
        let t0 = Instant::now();
        app.run_started(t0);
        let later = t0 + Duration::from_millis(1250);
        assert_eq!(
            screen(&app, later, 60, 4),
            [
                " apitest  [Run]              run #1 · running · 0/0 · 1.2 s",
                "┌ Run ─────────────────────────────────────────────────────┐",
                "└──────────────────────────────────────────────────────────┘",
                " a all · ? help · q quit",
            ]
            .join("\n")
        );

        app.on_event(&finished(RunOutcome::Passed), later);
        app.on_key(key('?'));
        let shown = screen(&app, later + Duration::from_secs(9), 60, 12);
        assert!(shown.contains("run #1 · passed · 0/0 · 1.2 s"), "{shown}");
        assert!(
            shown.contains("│q  Quit. During a run it waits for the run to finish│"),
            "{shown}"
        );
    }
}
