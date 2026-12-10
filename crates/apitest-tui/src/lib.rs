//! The full-screen runner behind `apitest tui`, a prototype of the
//! [TUI design](https://github.com/sunsided/apitest/blob/main/docs/design/tui.md).
//!
//! It follows each run through the library's event stream
//! ([`apitest::events`]): the run runs on a task of its own, and the UI
//! folds its events into its state as they arrive.
//!
//! ```mermaid
//! flowchart LR
//!     keys[key reader thread] -->|KeyEvent| loop[event loop]
//!     run[run task: observe_run] -->|Event| loop
//!     loop -->|Action::Run| run
//!     loop -->|draw| screen[terminal]
//! ```

mod app;
mod driver;
mod keys;
mod model;
mod run_tab;
#[cfg(test)]
mod sample;
mod terminal;
mod tree;
mod ui;

use std::collections::HashMap;
use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use apitest::events::Event;
use apitest::interactive::{InteractivePolicy, under_agent};
use apitest::runner::RunConfig;
use apitest::suite::Suite;

use app::{Action, App};
use driver::{ActiveRun, Runner};
use terminal::Screen;

/// How often the screen redraws without an event, for spinners and
/// elapsed times.
const TICK: Duration = Duration::from_millis(250);

/// Events folded in before the next redraw, so a burst of them doesn't
/// cost a frame each.
const BATCH: usize = 512;

/// Where every refusal to start points instead.
const USE_RUN: &str = "use `apitest run` (add `--events ndjson` for live progress)";

/// What `apitest tui` runs.
pub struct Options {
    /// The loaded suites.
    pub suites: Vec<Suite>,
    /// The run configuration, its variables already checked. Each run
    /// gets its own event sink in place of [`RunConfig::events`].
    pub cfg: RunConfig,
    /// The file each suite was loaded from, by suite name, for `e`. A name
    /// that suites of several files share is best left out: `e` then says
    /// so instead of opening one of them.
    pub files: HashMap<String, PathBuf>,
}

/// Fails unless stdin and stdout are terminals and no coding agent runs
/// this process (see [`under_agent`]).
///
/// # Errors
///
/// Names the reason and points to `apitest run`.
pub fn preflight() -> Result<()> {
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    refusal(terminal, under_agent(|n| std::env::var(n).ok()))
}

/// [`preflight`] for a given terminal and agent state.
fn refusal(terminal: bool, agent: bool) -> Result<()> {
    if !terminal {
        bail!("apitest tui needs a terminal; {USE_RUN}");
    }

    if agent {
        bail!("apitest tui is not for coding agents (APITEST_AGENT is set); {USE_RUN}");
    }

    Ok(())
}

/// Runs the UI until the user quits, starting with a run of the selected
/// tests. Call it on the thread that drives the runtime (`block_on`): a
/// panic there restores the terminal, panics elsewhere become test
/// failures or a crashed run and stay off the screen.
///
/// # Errors
///
/// Fails without a terminal or under a coding agent ([`preflight`]), on a
/// conflicting selection in `cfg`, or when the terminal fails.
pub async fn run(opts: Options) -> Result<()> {
    preflight()?;
    let mut cfg = opts.cfg;
    let base = cfg.selection()?;
    // The terminal belongs to the UI: a test can't ask the person at it.
    if cfg.interactive == InteractivePolicy::Ask {
        cfg.interactive = InteractivePolicy::Skip;
    }

    let runner = Runner::new(opts.suites, cfg);
    let mut screen = Screen::enter()?;
    let result = event_loop(&mut screen, &mut App::new(base, opts.files), &runner).await;
    screen.leave()?;
    result
}

/// Draws, reads keys and run events, and starts runs, until the user quits.
async fn event_loop(screen: &mut Screen, app: &mut App, runner: &Runner) -> Result<()> {
    let mut active = Some(runner.start(app.base.clone()));
    app.run_started(Instant::now());
    let mut tick = tokio::time::interval(TICK);
    while !app.done() {
        screen.draw(app, Instant::now())?;
        tokio::select! {
            key = screen.next_key() => {
                let Some(key) = key else { bail!("the terminal's input ended") };
                match app.on_key(key) {
                    Action::None => {}
                    Action::Run(select) => {
                        active = Some(runner.start(select));
                        app.run_started(Instant::now());
                    }
                    Action::Edit(path) => {
                        if let Err(e) = screen.edit(&path) {
                            app.notice = Some(format!("{e:#}"));
                        }
                    }
                }
            }
            event = next_event(active.as_mut()) => {
                if fold(app, active.as_mut(), event) && let Some(run) = active.take() {
                    app.run_done(run.task.await);
                }
            }
            _ = tick.tick() => {}
        }
    }

    Ok(())
}

/// The next event of the active run; never resolves without one.
async fn next_event(active: Option<&mut ActiveRun>) -> Option<Event> {
    match active {
        Some(run) => run.rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Folds `event` and whatever else is queued (up to [`BATCH`]) into `app`.
/// Returns whether the stream ended: with `RunFinished`, or closed without.
fn fold(app: &mut App, mut active: Option<&mut ActiveRun>, event: Option<Event>) -> bool {
    let mut next = event;
    for _ in 0..BATCH {
        let Some(event) = next else {
            app.stream_closed(Instant::now());
            return true;
        };
        let last = matches!(event, Event::RunFinished { .. });
        app.on_event(&event, Instant::now());
        if last {
            return true;
        }

        match active.as_deref_mut().map(|run| run.rx.try_recv()) {
            Some(Some(e)) => next = Some(e),
            _ => return false,
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_without_a_terminal_or_under_an_agent() {
        let no_tty = refusal(false, false).unwrap_err().to_string();
        assert!(
            no_tty.starts_with("apitest tui needs a terminal"),
            "{no_tty}"
        );
        assert!(no_tty.contains("--events ndjson"), "{no_tty}");

        let agent = refusal(true, true).unwrap_err().to_string();
        assert!(agent.contains("APITEST_AGENT"), "{agent}");
        assert!(refusal(true, false).is_ok());
    }
}
