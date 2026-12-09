//! The terminal: raw mode on the alternate screen, a thread that reads
//! keys, and a panic hook that gives the terminal back.

use std::io::{Stdout, stdout};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, KeyEvent, KeyEventKind};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use tokio::sync::mpsc;

use crate::app::App;

/// How long the key reader waits for input before it checks whether to stop.
const POLL: Duration = Duration::from_millis(100);

/// The terminal while the UI owns it. Dropping it gives the terminal back.
pub(crate) struct Screen {
    /// The ratatui terminal on stdout.
    term: Terminal<CrosstermBackend<Stdout>>,
    /// Key presses from the reader thread.
    keys: mpsc::UnboundedReceiver<KeyEvent>,
    /// Tells the reader thread to stop.
    stop: Arc<AtomicBool>,
    /// The reader thread.
    reader: Option<JoinHandle<()>>,
}

impl Screen {
    /// Switches to raw mode on the alternate screen and starts reading keys.
    /// From here, a panic on this thread restores the terminal before its
    /// message is printed, and panics on other threads print nothing.
    ///
    /// # Errors
    ///
    /// Fails when the terminal can't be set up.
    pub(crate) fn enter() -> Result<Self> {
        install_panic_hook(std::thread::current().id());
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen)?;
        let term = Terminal::new(CrosstermBackend::new(stdout()))?;

        let (tx, keys) = mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let reader = std::thread::spawn(move || read_keys(&tx, &flag));
        Ok(Self {
            term,
            keys,
            stop,
            reader: Some(reader),
        })
    }

    /// Draws `app` as of `now`.
    ///
    /// # Errors
    ///
    /// Fails when writing to the terminal fails.
    pub(crate) fn draw(&mut self, app: &App, now: Instant) -> Result<()> {
        self.term.draw(|f| crate::ui::draw(f, app, now))?;
        Ok(())
    }

    /// The next key press; `None` once the input ended.
    pub(crate) async fn next_key(&mut self) -> Option<KeyEvent> {
        self.keys.recv().await
    }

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

impl Drop for Screen {
    fn drop(&mut self) {
        if self.reader.is_some() {
            self.stop_reader();
            let _ = restore();
        }
    }
}

/// Leaves raw mode and the alternate screen, and shows the cursor.
fn restore() -> std::io::Result<()> {
    disable_raw_mode()?;
    execute!(
        stdout(),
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

/// Sends key presses to `tx` until `stop` is set, the receiver is gone or
/// the input fails.
fn read_keys(tx: &mpsc::UnboundedSender<KeyEvent>, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        match event::poll(POLL) {
            Ok(false) => {}
            Ok(true) => match event::read() {
                Ok(event::Event::Key(k)) if k.kind == KeyEventKind::Press => {
                    if tx.send(k).is_err() {
                        return;
                    }
                }
                Ok(_) => {}
                Err(_) => return,
            },
            Err(_) => return,
        }
    }
}
