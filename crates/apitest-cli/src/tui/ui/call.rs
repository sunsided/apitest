//! The Call tab: the form and the history on the left, the response on the
//! right. Every text shown is masked; credentials typed into the form are
//! hidden by their name.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use super::run::{SPINNER, duration, truncate};
use super::scroll;
use crate::tui::call_tab::send::Sent;
use crate::tui::call_tab::{CallTab, Field, Pane};
use crate::tui::mouse::{self, Hits};

/// The width of the form's labels.
const LABEL: usize = 10;

/// Draws the Call tab of `call` as of `now` into `area`, its panes into
/// `hits`.
pub(super) fn draw(f: &mut Frame, area: Rect, call: &CallTab, hits: &Hits, now: Instant) {
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(45), Constraint::Min(0)]).areas(area);
    let fields = call.fields().len();
    let rows = u16::try_from(fields + 2).unwrap_or(u16::MAX);
    let [top, bottom] =
        Layout::vertical([Constraint::Length(rows), Constraint::Min(0)]).areas(left);

    let width = usize::from(top.width.saturating_sub(2));
    let block = pane(" Request ", call.pane == Pane::Form);
    hits.list(top, mouse::Pane::Form, |n| (n < fields).then_some(n));
    f.render_widget(Paragraph::new(form(call, width)).block(block), top);
    let block = pane(" History ", call.pane == Pane::History);
    let lines = history(call);
    let height = usize::from(bottom.height.saturating_sub(2));
    let row = call.history_row;
    let first = scroll::follow(
        call.history_top.get(),
        row,
        lines.len(),
        height,
        scroll::MARGIN,
    );
    call.history_top.set(first);
    let calls = call.history.len();
    hits.list(bottom, mouse::Pane::History, |n| {
        Some(first + n).filter(|r| *r < calls)
    });
    f.render_widget(scrolled(lines, first).block(block), bottom);

    let cols = usize::from(right.width.saturating_sub(2));
    let (title, lines, body) = response(call, now, cols);
    let cursor = body.filter(|_| call.pane == Pane::Response);
    let cursor = cursor.map(|b| b + call.folds.cursor);
    let inner = usize::from(right.height.saturating_sub(2));
    let top = call.response_top.get();
    // Unfocused, the view stays where it was left.
    let first = match cursor {
        Some(c) => scroll::follow(top, c, lines.len(), inner, scroll::MARGIN),
        None => top.min(lines.len().saturating_sub(inner)),
    };
    call.response_top.set(first);
    let end = lines.len();
    hits.list(right, mouse::Pane::Response, |n| {
        let line = Some(first + n).filter(|l| *l < end);
        line.zip(body).and_then(|(l, b)| l.checked_sub(b))
    });
    let block = pane(&title, call.pane == Pane::Response);
    f.render_widget(scrolled(lines, first).block(block), right);
}

/// `lines` shown from line `first` on.
fn scrolled(lines: Vec<Line<'static>>, first: usize) -> Paragraph<'static> {
    Paragraph::new(lines).scroll((u16::try_from(first).unwrap_or(u16::MAX), 0))
}

/// A bordered pane titled `title`, its border highlighted while it takes
/// the keys.
fn pane(title: &str, focused: bool) -> Block<'static> {
    let block = Block::bordered().title(title.to_string());
    if focused {
        block.border_style(Style::new().fg(Color::Cyan))
    } else {
        block
    }
}

/// The form's rows, `width` columns wide, the selected one highlighted.
fn form(call: &CallTab, width: usize) -> Vec<Line<'static>> {
    let selected = call.field();
    let mask = |s: &str| call.redactor.redact(s);
    let f = &call.form;
    call.fields()
        .into_iter()
        .map(|field| {
            let (label, value) = match field {
                Field::Service if f.service.is_empty() => ("service", "(none configured)".into()),
                Field::Service => ("service", mask(&f.service)),
                Field::Actor => ("actor", f.actor.as_deref().map_or("(none)".into(), mask)),
                Field::Operation => ("operation", operation(call)),
                Field::Method => ("method", mask(&f.method)),
                Field::Path => ("path", call.shown_path(&f.path)),
                Field::Query => ("query", call.shown_query(&f.query)),
                Field::Header(n) => match f.headers.get(n) {
                    Some(h) => ("header", call.shown_header(h)),
                    None => ("header", "+ add".into()),
                },
                Field::Body => ("body", body(&f.body, &mask)),
                Field::SaveTo => match call.targets.get(call.target) {
                    Some((suite, _)) => ("S saves to", mask(suite)),
                    None => ("S saves to", "(no suite file)".into()),
                },
            };
            let at = field == selected;
            let typing = at && call.typing.is_some();
            let value = if typing { format!("{value}▏") } else { value };
            let text = truncate(&format!(" {label:LABEL$} {value}"), width);
            let style = match (at, call.pane == Pane::Form) {
                (true, true) => Style::new().reversed(),
                (true, false) => Style::new().bold(),
                _ => Style::new(),
            };
            Line::styled(text, style)
        })
        .collect()
}

/// The picked operation, `contract:operation`, or `(none)`.
fn operation(call: &CallTab) -> String {
    match &call.form.op {
        Some((c, op)) => call.redactor.redact(&format!("{c}:{op}")),
        None => "(none)".into(),
    }
}

/// The body in one line: `(none)`, or its first line and how many there
/// are, masked.
fn body(text: &str, mask: &dyn Fn(&str) -> String) -> String {
    let lines = text.trim().lines().count();
    match text.trim().lines().next() {
        None => "(none, Enter edits)".into(),
        Some(first) if lines == 1 => mask(first),
        Some(first) => format!("{} … {lines} lines", mask(first)),
    }
}

/// The history, newest first, the selected call highlighted and the shown
/// one marked.
fn history(call: &CallTab) -> Vec<Line<'static>> {
    if call.history.is_empty() {
        return vec![Line::from(" No calls yet").dim()];
    }

    let focused = call.pane == Pane::History;
    let newest = call.history.len() - 1;
    call.history
        .iter()
        .enumerate()
        .rev()
        .map(|(i, e)| {
            let mark = if call.shown == Some(i) { '•' } else { ' ' };
            let (status, style) = match &e.outcome {
                Ok(s) => (
                    format!("{} {:>8}", s.status, duration(s.ms)),
                    status_style(s.status),
                ),
                Err(_) => ("error       ".into(), Style::new().fg(Color::Red)),
            };
            let row = newest - i;
            let style = if focused && row == call.history_row {
                style.reversed()
            } else {
                style
            };
            Line::from(vec![
                Span::raw(format!("{mark}")),
                Span::styled(status, style),
                Span::raw(format!("  {}", e.label)),
            ])
        })
        .collect()
}

/// The colour of a status code.
fn status_style(status: u16) -> Style {
    match status {
        200..=299 => Style::new().fg(Color::Green),
        300..=399 => Style::new().fg(Color::Yellow),
        _ => Style::new().fg(Color::Red),
    }
}

/// The response pane's title and lines, and the line of the first body
/// row: a spinner while a call is in flight, a hint before the first, an
/// error, or the status, timing, validation, headers and body. Errors are
/// wrapped at `cols`.
fn response(
    call: &CallTab,
    now: Instant,
    cols: usize,
) -> (String, Vec<Line<'static>>, Option<usize>) {
    if let Some((since, label, _)) = &call.sending {
        let ms = now.saturating_duration_since(*since).as_secs_f64() * 1000.0;
        let tenths = now.saturating_duration_since(*since).as_millis() / 100;
        let spin = SPINNER[usize::try_from(tenths % 10).unwrap_or(0)];
        let title = format!(" Response {spin} {} ", duration(ms));
        let text = format!("sending {label}; Esc cancels");
        return (title, vec![Line::from(text).cyan()], None);
    }

    let Some(entry) = call.shown.and_then(|i| call.history.get(i)) else {
        let mut lines = vec![Line::from("s sends the request").dim()];
        if call.choices.services.is_empty() {
            lines.push(Line::from(
                "No services: calls go only to services under `services:` in apitest.nova.",
            ));
        }
        return (" Response ".into(), lines, None);
    };

    let title = format!(" Response · {} ", entry.label);
    match &entry.outcome {
        Err(e) => {
            let red = Style::new().fg(Color::Red);
            let lines = wrap(e, cols).into_iter().map(|l| Line::styled(l, red));
            (title, lines.collect(), None)
        }
        Ok(sent) => {
            let (lines, body) = sent_lines(call, sent, cols);
            (title, lines, Some(body))
        }
    }
}

/// The lines of response `sent`, its validation error wrapped at `cols`,
/// and the line of the first body row.
fn sent_lines(call: &CallTab, sent: &Sent, cols: usize) -> (Vec<Line<'static>>, usize) {
    let mut head = vec![
        Span::styled(
            format!("HTTP {}", sent.status),
            status_style(sent.status).bold(),
        ),
        Span::raw(format!(" · {}", duration(sent.ms))),
    ];
    match &sent.validation {
        Some(Ok(op)) => head.push(Span::raw(format!(" · valid against {op}")).green()),
        Some(Err(_)) => head.push(Span::raw(" · does not match the spec").red()),
        None => {}
    }

    let mut lines = vec![Line::from(head)];
    if let Some(Err(e)) = &sent.validation {
        lines.extend(wrap(e, cols).into_iter().map(|l| Line::from(l).red()));
    }

    lines.extend(sent.lines.iter().map(|l| Line::from(l.clone()).dim()));
    lines.push(Line::default());
    let focused = call.pane == Pane::Response;
    let top = lines.len();
    for (i, row) in call.rows().iter().enumerate() {
        let mark = match row.folded {
            Some(true) => "▸ ",
            Some(false) => "▾ ",
            None => "  ",
        };
        let text = format!("{}{mark}{}", "  ".repeat(row.depth), row.text);
        let style = if focused && i == call.folds.cursor {
            Style::new().reversed()
        } else {
            Style::new()
        };
        lines.push(Line::styled(text, style));
    }

    (lines, top)
}

/// `text` cut into lines of at most `cols` characters, at its own line
/// breaks too. The response pane doesn't wrap, so that the selected body
/// row's line is known.
// shortcut: counts chars, not terminal columns; wide characters overflow
// and are cut at the border.
fn wrap(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut out = vec![];
    for line in text.lines() {
        let chars: Vec<char> = line.chars().collect();
        out.extend(chars.chunks(cols).map(|c| c.iter().collect::<String>()));
        if chars.is_empty() {
            out.push(String::new());
        }
    }
    out
}
