//! Drawing the state: header with tabs and run status, the tab, the key
//! bar, and the help screen and an open prompt on top.

use std::fmt::Write as _;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

use apitest::events::RunOutcome;
use apitest::prompt::PromptKind;

use crate::tui::app::{App, Tab};
use crate::tui::keys;
use crate::tui::model::RunInfo;
use crate::tui::mouse::Hit;
use crate::tui::prompt::{Modal, Mode};

mod call;
mod contracts;
mod env;
mod history;
mod load;
mod run;
mod scroll;
mod timings;

/// Draws `app` as of `now` into `f`.
pub(crate) fn draw(f: &mut Frame, app: &App, now: Instant) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(f.area());

    app.hits.clear();
    draw_header(f, header, app, now);
    match app.screen {
        Tab::Run => run::draw(f, body, app, now),
        Tab::Call => call::draw(f, body, &app.call, &app.hits, now),
        Tab::Contracts => contracts::draw(f, body, &app.contracts, &app.hits),
        Tab::Load => load::draw(f, body, &app.load, &app.hits, now),
        Tab::Env => env::draw(f, body, app),
    }
    draw_footer(f, footer, app);
    if app.help {
        app.hits.push(draw_help(f, body, app.screen), Hit::Help);
    }

    if let Some(m) = &app.modal {
        draw_prompt(f, body, m);
    }
}

/// The open prompt, centred over `area`: the test and step, the message,
/// the last response if asked for, what is typed (an `ask_secret` answer as
/// `•` only) and the keys.
fn draw_prompt(f: &mut Frame, area: Rect, m: &Modal) {
    let p = &m.prompt;
    let (title, color) = match p.kind {
        PromptKind::Pause => (" ⏸ waiting for you ", Color::Yellow),
        PromptKind::Retry => (" step failed: retry? ", Color::Red),
        _ => (" ? waiting for you ", Color::Yellow),
    };
    let mut lines = vec![
        Line::from(match &p.step {
            Some(step) => format!("{} · step '{step}'", p.test),
            None => p.test.clone(),
        })
        .bold(),
    ];
    lines.push(Line::default());
    lines.extend(p.message.lines().map(|l| Line::from(l.to_string())));
    if m.last {
        lines.push(Line::default());
        lines.push(Line::from("Last response").bold());
        let last = p.last_response.as_deref().unwrap_or("(no response yet)");
        lines.extend(last.lines().map(|l| Line::from(l.to_string()).dim()));
    }

    lines.push(Line::default());
    match m.mode {
        Mode::Answer if p.kind == PromptKind::AskSecret => {
            let hidden = "•".repeat(m.answer.chars().count());
            lines.push(Line::from(format!("> {hidden}▏")));
        }
        Mode::Answer => lines.push(Line::from(format!("> {}▏", m.answer))),
        Mode::Note => lines.push(Line::from(format!("note (optional): {}▏", m.note))),
        Mode::Menu => {}
    }

    let width = area.width.saturating_sub(4).min(80);
    let inner = usize::from(width.saturating_sub(2)).max(1);
    let rows = |l: &Line| l.width().max(1).div_ceil(inner);
    let keys = Line::from(m.keys()).cyan();
    let key_rows = u16::try_from(rows(&keys)).unwrap_or(u16::MAX);
    let text_rows: usize = lines.iter().map(rows).sum();
    let height = u16::try_from(text_rows + 2)
        .unwrap_or(u16::MAX)
        .saturating_add(key_rows)
        .min(area.height);
    let popup = area.centered(Constraint::Length(width), Constraint::Length(height));
    f.render_widget(Clear, popup);
    let block = Block::bordered()
        .title(title)
        .border_style(Style::new().fg(color));
    // The keys get rows of their own: a message that wraps more than
    // estimated, or a narrow terminal, cuts the message, never the keys.
    let [text, below] = Layout::vertical([Constraint::Min(0), Constraint::Length(key_rows)])
        .areas(block.inner(popup));
    f.render_widget(block, popup);
    let wrap = Wrap { trim: false };
    f.render_widget(Paragraph::new(lines).wrap(wrap), text);
    f.render_widget(Paragraph::new(keys).wrap(wrap), below);
}

/// The tab bar on the left; on the right the shown run's status, what it
/// is compared with, and whether it is an opened one.
fn draw_header(f: &mut Frame, area: Rect, app: &App, now: Instant) {
    let mut tabs = vec![" apitest ".bold()];
    let all = [
        (Tab::Run, "Run"),
        (Tab::Call, "Call"),
        (Tab::Contracts, "Contracts"),
        (Tab::Load, "Load"),
        (Tab::Env, "Env"),
    ];
    for (tab, name) in all {
        tabs.push(" ".into());
        let x = area.x.saturating_add(width(&tabs));
        tabs.push(if tab == app.screen {
            format!("[{name}]").reversed()
        } else {
            format!(" {name} ").into()
        });
        let label = Rect::new(x, area.y, width(&tabs[tabs.len() - 1..]), 1);
        app.hits.push(label.intersection(area), Hit::Tab(tab));
    }
    let tabs = Line::from(tabs);
    f.render_widget(Paragraph::new(tabs), area);
    let mut status = run_status(&app.run, now);
    if !app.baselines.label.is_empty() {
        status.push(Span::raw(format!("· {} ", app.baselines.label)).dim());
    }

    if app.opened().is_some() {
        status.push(Span::raw("· opened, Esc returns ").yellow());
    }

    f.render_widget(Paragraph::new(Line::from(status).right_aligned()), area);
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

/// The columns `spans` take.
fn width(spans: &[Span]) -> u16 {
    u16::try_from(spans.iter().map(Span::width).sum::<usize>()).unwrap_or(u16::MAX)
}

/// The key bar, and a notice on the right if there is one. A key hint is
/// clickable where the notice leaves it whole.
fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let notice = app
        .notice
        .as_ref()
        .map(|n| Line::from(format!("{n} ").yellow()));
    let free = area
        .width
        .saturating_sub(notice.as_ref().map_or(0, |n| width(&n.spans)));
    let mut bar = vec![Span::raw(" ")];
    for (code, text) in keys::bar(map(app.screen), app.watch) {
        if bar.len() > 1 {
            bar.push(" · ".into());
        }
        let x = width(&bar);
        bar.push(text.into());
        let end = width(&bar);
        if let Some(code) = code.filter(|_| end <= free) {
            let hint = Rect::new(area.x.saturating_add(x), area.y, end - x, 1);
            app.hits.push(hint.intersection(area), Hit::Key(code));
        }
    }
    f.render_widget(Paragraph::new(Line::from(bar).dim()), area);
    if let Some(notice) = notice {
        f.render_widget(Paragraph::new(notice.right_aligned()), area);
    }
}

/// The key map of `tab`.
fn map(tab: Tab) -> &'static [keys::Binding] {
    match tab {
        Tab::Run => keys::RUN_TAB,
        Tab::Call => keys::CALL_TAB,
        Tab::Contracts => keys::CONTRACTS_TAB,
        Tab::Load => keys::LOAD_TAB,
        Tab::Env => keys::ENV_TAB,
    }
}

/// The help screen's lines on the mouse.
const MOUSE: [&str; 3] = [
    "Click a tab, a row or a key hint; click the selected row again for Enter.",
    "The wheel scrolls the pane under it. A prompt takes no clicks.",
    "Shift-drag selects text in most terminals; --no-mouse leaves the mouse to the terminal.",
];

/// The help screen, centred over `area`: the keys of `tab`, then the
/// prompt's and the mouse. Returns where it is.
fn draw_help(f: &mut Frame, area: Rect, tab: Tab) -> Rect {
    let mut lines: Vec<Line> = keys::help(map(tab)).into_iter().map(Line::from).collect();
    lines.push(Line::default());
    lines.push(Line::from("At the prompt of an interactive test").bold());
    lines.extend(keys::help(keys::PROMPT).into_iter().map(Line::from));
    lines.push(Line::default());
    lines.push(Line::from("Mouse").bold());
    lines.extend(MOUSE.iter().map(|l| Line::from(*l)));
    let width = lines.iter().map(Line::width).max().unwrap_or(0) + 2;
    let height = lines.len() + 2;
    let popup = area.centered(
        Constraint::Length(u16::try_from(width).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(height).unwrap_or(u16::MAX)),
    );
    f.render_widget(Clear, popup);
    let block = Block::bordered()
        .title(" Keys ")
        .title_bottom(" any key or a click outside closes ");
    f.render_widget(Paragraph::new(lines).block(block), popup);
    popup
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tui::app::tests::{finished, key};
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
        let mut app = App::new(Selection::All, std::collections::HashMap::new());
        let t0 = Instant::now();
        app.run_started(t0);
        let later = t0 + Duration::from_millis(1250);
        let shown = screen(&app, later, 100, 12);
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            lines[0],
            " apitest  [Run]  Call   Contracts   Load   Env                       run #1 · running · 0/0 · 1.2 s"
        );
        assert_eq!(
            lines[11],
            " r rerun · f failed · a all · x stop · / filter · t timings · b baseline · e edit · ? help · q quit"
        );

        app.on_event(&finished(RunOutcome::Passed), later);
        app.on_key(key('?'));
        let shown = screen(&app, later + Duration::from_secs(9), 100, 20);
        assert!(shown.contains("run #1 · passed · 0/0 · 1.2 s"), "{shown}");
        assert!(
            shown.contains("│q          Quit. A run is stopped first; its cleanups still run"),
            "{shown}"
        );
    }

    /// Before the first run the header shows no status; a crash shows in the
    /// header and the footer, and a stream that closes after it changes
    /// nothing.
    #[test]
    fn no_status_before_a_run_and_a_crash_after_one() {
        let mut app = App::new(Selection::All, std::collections::HashMap::new());
        let now = Instant::now();
        assert_eq!(run_status(&app.run, now), []);

        app.run_started(now);
        let crash = RunOutcome::Crashed {
            message: "oops".into(),
        };
        app.on_event(&finished(crash.clone()), now);
        app.stream_closed(now + Duration::from_secs(1));
        assert_eq!(app.run.ended.as_ref().map(|(_, o)| o), Some(&crash));
        let shown = screen(&app, now, 100, 5);
        assert!(shown.contains("run #1 · crashed"), "{shown}");
        assert!(shown.contains("the run crashed: oops"), "{shown}");
    }

    /// The keys of a prompt stay whole on an 80-column terminal and in a
    /// narrow split, also under a message too long for the popup.
    #[test]
    fn a_prompt_shows_all_its_keys_when_narrow() {
        use apitest::prompt::{Prompt, PromptKind};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for (kind, width) in [(PromptKind::Ask, 80), (PromptKind::Pause, 60)] {
            let mut app = App::new(Selection::All, std::collections::HashMap::new());
            let (reply, _rx) = tokio::sync::oneshot::channel();
            let prompt = Prompt {
                kind,
                test: "s::t".into(),
                step: None,
                message: "check the inbox ".repeat(60),
                last_response: None,
            };
            app.prompt(crate::tui::prompt::Asked { prompt, reply });
            app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            let shown = screen(&app, Instant::now(), width, 24);
            // Wrapped where needed: `a abort` and `run` may sit on two rows.
            let whole = shown.contains("a abort run") || shown.contains("│run ");
            assert!(shown.contains("a abort") && whole, "{kind}: {shown}");
        }
    }

    #[test]
    fn run_tab_of_a_sample_run() {
        let t0 = Instant::now();
        let mut app = crate::tui::sample::app(t0);
        for c in ['j', 'j'] {
            app.on_key(key(c));
        }
        let shown = screen(&app, t0 + Duration::from_millis(2500), 100, 24);
        assert_eq!(shown, SAMPLE.trim_matches('\n'));
    }

    /// The Run tab of the sample run at 2.5 s, `create_invoice` selected.
    const SAMPLE: &str = r"
 apitest  [Run]  Call   Contracts   Load   Env            run #1 · running · 2/4 · 1 failed · 2.5 s
┌ Suites ───────────────────────────────────┐┌ billing::create_invoice ────────────────────────────┐
│▾ ⠴ billing                   running · 1/4││  ✗ create_invoice  1.92 s                           │
│  ✓ list_invoices                    212 ms││Steps                                                │
│  ✗ create_invoice                   1.92 s││  ✓ create draft  240 ms                             │
│  ⠹ void_invoice                    250 ms…││  ✗ finalize  1.49 s                                 │
│  · refund                           queued││    ✗ post  1.44 s                                   │
│                                           ││                                                     │
│                                           ││  × step 'finalize' failed                           │
│                                           ││  ╰─▶ expected 201, got 500                          │
│                                           ││Requests                                             │
│                                           ││  POST /invoices/{id}/finalize  500  1.43 s          │
│                                           ││                                                     │
│                                           ││                                                     │
│                                           ││                                                     │
│                                           ││                                                     │
└───────────────────────────────────────────┘│                                                     │
┌ Timeline ─────────────────────────────────┐│                                                     │
│list_invoices    ██                        ││                                                     │
│create_invoice      ████████████████████   ││                                                     │
│void_invoice                            ███││                                                     │
│refund                                     ││                                                     │
└───────────────────────────────────────────┘└─────────────────────────────────────────────────────┘
 r rerun · f failed · a all · x stop · / filter · t timings · b baseline · e edit · ? help · q quit
";
}
