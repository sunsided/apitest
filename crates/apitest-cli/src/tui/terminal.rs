//! The terminal: raw mode on the alternate screen, mouse capture, a thread
//! that reads keys and clicks, and a panic hook that gives the terminal back.

use std::io::{Stdout, Write, stdout};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use tokio::sync::mpsc;

use crate::tui::app::App;

/// How long the key reader waits for input before it checks whether to stop.
const POLL: Duration = Duration::from_millis(100);

/// What the event loop needs of a terminal: drawing, key presses and
/// clicks, and handing it to an editor. [`Screen`] is the real one; the tests drive
/// the loop through one on ratatui's `TestBackend`.
pub(crate) trait Console {
    /// Draws `app` as of `now`.
    ///
    /// # Errors
    ///
    /// Fails when writing to the terminal fails.
    fn draw(&mut self, app: &App, now: Instant) -> Result<()>;

    /// The next key press, click or wheel turn; `None` once the input ended.
    async fn next_input(&mut self) -> Option<Event>;

    /// Opens `path` in the user's editor until it exits.
    ///
    /// # Errors
    ///
    /// Fails when the editor fails or the terminal can't be taken back.
    fn edit(&mut self, path: &Path) -> Result<()>;
}

/// The terminal while the UI owns it. Dropping it gives the terminal back.
pub(crate) struct Screen {
    /// The ratatui terminal on stdout.
    term: Terminal<CrosstermBackend<Stdout>>,
    /// Key presses and clicks from the reader thread.
    keys: mpsc::UnboundedReceiver<Event>,
    /// The reader thread's end of `keys`.
    tx: mpsc::UnboundedSender<Event>,
    /// Whether the mouse is captured (not `--no-mouse`).
    mouse: bool,
    /// Tells the reader thread to stop.
    stop: Arc<AtomicBool>,
    /// The reader thread.
    reader: Option<JoinHandle<()>>,
}

impl Screen {
    /// Switches to raw mode on the alternate screen, captures the mouse if
    /// `mouse`, and starts reading keys. From here, a panic on this thread restores the terminal before its
    /// message is printed, and panics on other threads print nothing.
    ///
    /// # Errors
    ///
    /// Fails when the terminal can't be set up.
    pub(crate) fn enter(mouse: bool) -> Result<Self> {
        install_panic_hook(std::thread::current().id());
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen)?;
        capture(mouse)?;
        let term = Terminal::new(CrosstermBackend::new(stdout()))?;

        let (tx, keys) = mpsc::unbounded_channel();
        let mut screen = Self {
            term,
            keys,
            tx,
            mouse,
            stop: Arc::default(),
            reader: None,
        };
        screen.start_reader();
        Ok(screen)
    }

    /// Starts a key reader thread with a stop flag of its own.
    fn start_reader(&mut self) {
        let (tx, stop) = (self.tx.clone(), Arc::new(AtomicBool::new(false)));
        self.stop = stop.clone();
        self.reader = Some(std::thread::spawn(move || read_keys(&tx, &stop, poll_key)));
    }
}

impl Console for Screen {
    /// Opens `path` in `$VISUAL`, else `$EDITOR`, else `vi`, with the
    /// terminal handed over until it exits. The run goes on meanwhile.
    fn edit(&mut self, path: &Path) -> Result<()> {
        self.stop_reader();
        restore()?;
        let edited = run_editor(&editor(|v| std::env::var(v).ok()), path);
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen, Clear(ClearType::All))?;
        capture(self.mouse)?;
        // A new terminal draws every cell again; `Terminal::clear` can wait
        // for a cursor position report that never comes.
        self.term = Terminal::new(CrosstermBackend::new(stdout()))?;
        self.start_reader();
        edited
    }

    /// Draws `app` on stdout.
    fn draw(&mut self, app: &App, now: Instant) -> Result<()> {
        self.term.draw(|f| crate::tui::ui::draw(f, app, now))?;
        Ok(())
    }

    /// The next key press or click from the reader thread.
    async fn next_input(&mut self) -> Option<Event> {
        self.keys.recv().await
    }
}

impl Screen {
    /// Gives the terminal back.
    ///
    /// # Errors
    ///
    /// Fails when the terminal can't be restored.
    pub(crate) fn leave(mut self) -> Result<()> {
        self.stop_reader();
        restore()?;
        drop(std::panic::take_hook());
        Ok(())
    }

    /// Stops the key reader and waits for it.
    fn stop_reader(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

/// The editor command: `$VISUAL`, else `$EDITOR`, else `vi`, read through
/// `var`. Blank values count as unset.
fn editor(var: impl Fn(&str) -> Option<String>) -> String {
    ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|v| var(v).filter(|e| !e.trim().is_empty()))
        .unwrap_or_else(|| "vi".into())
}

/// Runs `editor` on `path` and waits for it to exit.
///
/// # Errors
///
/// Fails when the editor can't be started or exits with an error.
fn run_editor(editor: &str, path: &Path) -> Result<()> {
    // `code -w` and the like: the command, then its arguments.
    let mut words = editor.split_whitespace();
    let program = words.next().unwrap_or("vi");
    let status = std::process::Command::new(program)
        .args(words)
        .arg(path)
        .status()
        .with_context(|| format!("starting {program}"))?;
    anyhow::ensure!(status.success(), "{program} exited with {status}");
    Ok(())
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.reader.is_some() {
            self.stop_reader();
            let _ = restore();
        }
    }
}

/// Captures the mouse, if `on`.
fn capture(on: bool) -> std::io::Result<()> {
    if on {
        execute!(stdout(), EnableMouseCapture)?;
    }
    Ok(())
}

/// Leaves raw mode, the mouse capture and the alternate screen, and shows
/// the cursor.
fn restore() -> std::io::Result<()> {
    disable_raw_mode()?;
    leave(&mut stdout())
}

/// Writes to `out` what releases the mouse, leaves the alternate screen and
/// shows the cursor. Releasing a mouse that was never captured is harmless.
fn leave(out: &mut impl Write) -> std::io::Result<()> {
    execute!(
        out,
        DisableMouseCapture,
        LeaveAlternateScreen,
        ratatui::crossterm::cursor::Show
    )
}

/// A panic hook for the UI on thread `ui`: there it restores the terminal,
/// then reports the panic as before. Elsewhere it stays silent, since a
/// test body's panic becomes its failure and a runner panic a crashed run,
/// and a message on stderr would only smear the screen.
fn install_panic_hook(ui: ThreadId) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            let _ = restore();
            previous(info);
        }
    }));
}

/// The terminal's next input event, or `None` when none arrived within
/// [`POLL`].
fn poll_key() -> std::io::Result<Option<event::Event>> {
    if event::poll(POLL)? {
        event::read().map(Some)
    } else {
        Ok(None)
    }
}

/// Sends the key presses, left clicks and wheel turns `next` reads to `tx`
/// until `stop` is set, the receiver is gone or the input fails. Mouse
/// moves and drags are dropped: the capture reports every motion, and each
/// would cost a redraw.
fn read_keys(
    tx: &mpsc::UnboundedSender<Event>,
    stop: &AtomicBool,
    mut next: impl FnMut() -> std::io::Result<Option<Event>>,
) {
    while !stop.load(Ordering::Relaxed) {
        let wanted = match next() {
            Ok(Some(e @ Event::Key(k))) if k.kind == KeyEventKind::Press => e,
            Ok(Some(e @ Event::Mouse(m)))
                if matches!(
                    m.kind,
                    MouseEventKind::Down(MouseButton::Left)
                        | MouseEventKind::ScrollUp
                        | MouseEventKind::ScrollDown
                ) =>
            {
                e
            }
            Ok(_) => continue,
            Err(_) => return,
        };
        if tx.send(wanted).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};

    use super::*;

    /// A key event of `kind` for `c`.
    fn key(c: char, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char(c),
            KeyModifiers::NONE,
            kind,
        ))
    }

    /// A mouse event of `kind`.
    fn mouse(kind: MouseEventKind) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: 3,
            row: 4,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// What `read_keys` forwards from `input`, which ends with an error.
    fn forwarded(input: Vec<io::Result<Option<Event>>>) -> Vec<Event> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut input = VecDeque::from(input);
        read_keys(&tx, &AtomicBool::new(false), || {
            input
                .pop_front()
                .unwrap_or_else(|| Err(io::Error::other("end")))
        });

        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn the_editor_is_visual_then_editor_then_vi() {
        let vars = |visual: &'static str, editor: &'static str| {
            move |v: &str| Some(if v == "VISUAL" { visual } else { editor }.to_string())
        };
        assert_eq!(editor(vars("code -w", "nano")), "code -w");
        assert_eq!(editor(vars("  ", "nano")), "nano");
        assert_eq!(editor(vars("", " ")), "vi");
        assert_eq!(editor(|_| None), "vi");
    }

    /// An editor that isn't installed fails to start, named in the error.
    #[test]
    fn a_missing_editor_is_an_error() {
        let err = run_editor("apitest-no-such-editor -w", Path::new("s.rhai")).unwrap_err();
        assert_eq!(err.to_string(), "starting apitest-no-such-editor");
    }

    /// The editor's exit status decides; its arguments come before the path.
    #[cfg(unix)]
    #[test]
    fn the_editor_status_decides() {
        run_editor("true --wait", Path::new("s.rhai")).unwrap();
        let err = run_editor("false", Path::new("s.rhai")).unwrap_err();
        assert!(err.to_string().starts_with("false exited with"), "{err}");
    }

    /// Key releases, mouse moves, drags, releases and other buttons, and
    /// other events are dropped; an input error ends the reader.
    #[test]
    fn only_key_presses_clicks_and_the_wheel_reach_the_ui_until_the_input_fails() {
        let input = vec![
            Ok(None),
            Ok(Some(key('a', KeyEventKind::Press))),
            Ok(Some(key('b', KeyEventKind::Release))),
            Ok(Some(Event::FocusGained)),
            Ok(Some(mouse(MouseEventKind::Moved))),
            Ok(Some(mouse(MouseEventKind::Drag(MouseButton::Left)))),
            Ok(Some(mouse(MouseEventKind::Up(MouseButton::Left)))),
            Ok(Some(mouse(MouseEventKind::Down(MouseButton::Right)))),
            Ok(Some(mouse(MouseEventKind::Down(MouseButton::Left)))),
            Ok(Some(mouse(MouseEventKind::ScrollDown))),
            Ok(Some(mouse(MouseEventKind::ScrollUp))),
            Ok(Some(key('c', KeyEventKind::Press))),
        ];
        assert_eq!(
            forwarded(input),
            [
                key('a', KeyEventKind::Press),
                mouse(MouseEventKind::Down(MouseButton::Left)),
                mouse(MouseEventKind::ScrollDown),
                mouse(MouseEventKind::ScrollUp),
                key('c', KeyEventKind::Press),
            ]
        );
    }

    /// Giving the terminal back releases the mouse, on every path: `leave`,
    /// `Drop` and the panic hook all go through `restore`, which writes this.
    /// Unix only: on Windows crossterm calls the console API instead.
    #[cfg(unix)]
    #[test]
    fn leaving_releases_the_mouse() {
        let mut out = vec![];
        leave(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("\x1b[?1000l"), "{out:?}");
        assert!(out.contains("\x1b[?1049l"), "{out:?}");
    }

    /// A set stop flag ends the reader before it reads; a dropped receiver
    /// ends it at the first key.
    #[test]
    fn the_reader_stops_when_told_or_when_the_ui_is_gone() {
        let (tx, rx) = mpsc::unbounded_channel();
        read_keys(&tx, &AtomicBool::new(true), || unreachable!("stopped"));

        drop(rx);
        let mut reads = 0;
        read_keys(&tx, &AtomicBool::new(false), || {
            reads += 1;
            Ok(Some(key('a', KeyEventKind::Press)))
        });
        assert_eq!(reads, 1);
    }
}
