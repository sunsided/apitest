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
mod baseline;
mod driver;
mod history;
mod keys;
mod model;
mod run_tab;
#[cfg(test)]
mod sample;
mod terminal;
mod timings;
mod tree;
mod ui;

use std::collections::HashMap;
use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use apitest::config::Regression;
use apitest::events::Event;
use apitest::interactive::{InteractivePolicy, under_agent};
use apitest::runner::RunConfig;
use apitest::suite::Suite;

use app::{Action, App};
use baseline::Thresholds;
use driver::{ActiveRun, Runner};
use terminal::{Console, Screen};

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
    /// The file each suite was loaded from, by suite name, for `e`. A suite
    /// left out (the CLI rejects names that two suites share, but other
    /// callers may not) makes `e` say so instead of guessing a file.
    pub files: HashMap<String, PathBuf>,
    /// The directory finished runs are written to; `None` writes nothing
    /// (`--no-history`).
    pub history: Option<PathBuf>,
    /// The `--tags` expression the suites were loaded with: runs of a
    /// tag-filtered set are recorded as narrowed, never as full runs.
    pub tags: Option<String>,
    /// When a duration counts as changed against its baseline
    /// (`tui.regression` in `apitest.nova`).
    pub regression: Regression,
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
    let (mut app, runner) = prepare(opts)?;
    let mut screen = Screen::enter()?;
    let result = event_loop(&mut screen, &mut app, &runner).await;
    screen.leave()?;
    result
}

/// The UI's first state and the runner of `opts`, the terminal left to the
/// UI: tests that would ask the person at it skip instead.
///
/// # Errors
///
/// Fails on a conflicting selection in the configuration.
fn prepare(opts: Options) -> Result<(App, Runner)> {
    let mut cfg = opts.cfg;
    let base = cfg.selection()?;
    if cfg.interactive == InteractivePolicy::Ask {
        cfg.interactive = InteractivePolicy::Skip;
    }

    let mut app = App::new(base, opts.files);
    if let Some(dir) = opts.history {
        let basis = opts.suites.iter().map(|s| s.name.clone()).collect();
        app.with_history(dir, basis, Thresholds::from(&opts.regression));
    }

    app.tags = opts.tags;
    Ok((app, Runner::new(opts.suites, cfg)))
}

/// Draws, reads keys and run events, and starts runs, until the user quits.
async fn event_loop(screen: &mut impl Console, app: &mut App, runner: &Runner) -> Result<()> {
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
    use std::collections::VecDeque;
    use std::path::Path;

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use apitest::context::Scope;
    use apitest::dsl::step;
    use apitest::events::RunOutcome;
    use apitest::runner::Selection;
    use apitest::suite::TestOpts;

    use super::*;
    use crate::app::tests::{finished, key};

    /// A console that draws on ratatui's `TestBackend` and presses each
    /// scripted key once the screen shows its cue.
    struct Scripted {
        /// The cue to wait for and the key to press then, in order.
        script: VecDeque<(&'static str, KeyEvent)>,
        /// Every screen drawn, one string per frame.
        frames: Vec<String>,
        /// The files `e` asked to open.
        edits: Vec<PathBuf>,
    }

    impl Scripted {
        /// A console that plays `script`; the input ends after it.
        fn new(script: &[(&'static str, KeyEvent)]) -> Self {
            Self {
                script: script.iter().copied().collect(),
                frames: vec![],
                edits: vec![],
            }
        }

        /// Whether any frame drawn so far contains `text`.
        fn showed(&self, text: &str) -> bool {
            self.frames.iter().any(|f| f.contains(text))
        }
    }

    impl Console for Scripted {
        /// Draws `app` 100 by 30 and keeps the frame.
        fn draw(&mut self, app: &App, now: Instant) -> Result<()> {
            self.frames
                .push(crate::ui::tests::screen(app, now, 100, 30));
            Ok(())
        }

        /// The next scripted key once the last frame shows its cue: until
        /// then pending, and polled again after the next redraw.
        async fn next_key(&mut self) -> Option<KeyEvent> {
            let (cue, key) = *self.script.front()?;
            if !self.frames.last().is_some_and(|f| f.contains(cue)) {
                std::future::pending::<()>().await;
            }

            self.script.pop_front();
            Some(key)
        }

        /// Records `path` and fails, as without an editor.
        fn edit(&mut self, path: &Path) -> Result<()> {
            self.edits.push(path.to_path_buf());
            bail!("no editor here")
        }
    }

    /// A key press of `code` without modifiers.
    fn code(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Suite `s`, with a run fixture whose teardown fails, a test with
    /// nested steps, a log line and a failing cleanup, a failing test and
    /// one that asks the person at the terminal; and suite `broken`, whose
    /// setup fails.
    fn suites() -> Vec<Suite> {
        let s = Suite::new("s")
            .fixture_with_teardown(
                "db",
                Scope::Run,
                |_cx| async { Ok(1) },
                |_cx| async { bail!("db gone") },
            )
            .test("ok", |cx| async move {
                cx.log("hello from ok");
                cx.defer("drop", |_| async { bail!("cleanup boom") });
                step("outer", step("inner", async { Ok(()) })).await
            })
            .test("bad", |_cx| async { bail!("boom") })
            .test_with("ask", TestOpts::interactive(), |_cx| async { Ok(()) });
        let broken = Suite::new("broken")
            .setup(|_cx| async { bail!("no db") })
            .test("never", |_cx| async { Ok(()) });
        vec![s, broken]
    }

    /// Options for `suites`, with `s` loaded from `s.rhai`, asking the
    /// person at the terminal as `--interactive ask` would.
    fn options(suites: Vec<Suite>) -> Options {
        let cfg = RunConfig {
            interactive: InteractivePolicy::Ask,
            ..RunConfig::default()
        };
        Options {
            suites,
            cfg,
            files: [("s".to_string(), PathBuf::from("s.rhai"))].into(),
            history: None,
            tags: None,
            regression: Regression::default(),
        }
    }

    /// Runs the event loop on `console` until it ends, or fails the test
    /// after 20 s with the last frame.
    async fn drive(console: &mut Scripted, opts: Options) -> (App, Result<()>) {
        let (mut app, runner) = prepare(opts).unwrap();
        let ended = tokio::time::timeout(
            Duration::from_secs(20),
            event_loop(console, &mut app, &runner),
        )
        .await;
        let result = ended.unwrap_or_else(|_| panic!("stuck at:\n{:?}", console.frames.last()));
        (app, result)
    }

    /// A whole session: the first run, `e` on a suite, walking and
    /// filtering the tree, scrolling the detail, `f` for a second run, `q`.
    #[tokio::test]
    async fn keys_drive_runs_and_the_screen_shows_them() {
        let mut console = Scripted::new(&[
            ("db gone", key('e')),
            ("no editor here", key('j')),
            ("", key('j')),
            ("", key('j')),
            ("", key('j')),
            ("", key('/')),
            ("", key('n')),
            ("", key('x')),
            ("", code(KeyCode::Backspace)),
            ("", code(KeyCode::Tab)),
            ("", code(KeyCode::Enter)),
            ("", code(KeyCode::Tab)),
            ("", code(KeyCode::PageDown)),
            ("", code(KeyCode::Down)),
            ("", code(KeyCode::Up)),
            ("", code(KeyCode::PageUp)),
            ("", code(KeyCode::BackTab)),
            ("", key('k')),
            ("", code(KeyCode::Left)),
            ("", code(KeyCode::Right)),
            ("", key('/')),
            ("", code(KeyCode::Esc)),
            ("", key('x')),
            ("", key('f')),
            ("run #2 · failed", key('q')),
        ]);
        let (app, result) = drive(&mut console, options(suites())).await;
        result.unwrap();

        assert!(app.done());
        assert_eq!(app.run.number, 2);
        assert_eq!(console.edits, [PathBuf::from("s.rhai")]);
        for shown in [
            "run #1 · failed",
            "3 tests: 0 passed, 2 failed, 1 skipped",
            "hello from ok",
            "cleanup failed: cleanup 'drop'",
            "    ✓ inner",
            "skipped:",
            "▸ ✗ broken",
            "Setup",
            "no db",
            " Suites  /n▏ ",
            " Suites  /n ",
            "run #2 · failed · 2/2 · 2 failed",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// `q` while a test still runs waits for the run, then quits.
    #[tokio::test]
    async fn q_during_a_run_quits_once_it_finished() {
        let slow = Suite::new("slow").test("waits", |_cx| async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(())
        });
        // The second cue never shows: the loop must end without that key.
        let mut console = Scripted::new(&[("running", key('q')), ("never", key('x'))]);
        let (app, result) = drive(&mut console, options(vec![slow])).await;
        result.unwrap();

        assert!(app.done());
        assert!(matches!(app.run.ended, Some((_, RunOutcome::Passed))));
        assert!(console.showed("quitting once the run finished"));
    }

    /// `t` cycles the right pane through the timing views of a real run:
    /// the selected test's steps and cleanup on the waterfall, then the
    /// run's slowest steps, then percentiles.
    #[tokio::test]
    async fn t_shows_the_timing_views_of_a_run() {
        let mut console = Scripted::new(&[
            ("run #1 · failed", key('j')),
            ("", key('t')),
            ("Waterfall · s::ok", key('t')),
            ("Slowest", key('t')),
            ("Percentiles", key('q')),
        ]);
        let (_, result) = drive(&mut console, options(suites())).await;
        result.unwrap();

        for shown in [
            "outer  ",
            "  inner  ",
            "cleanup drop",
            "step     outer  s::ok",
            "no requests yet",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// With history on, every finished run is written, the first one says
    /// where, and the files hold only masked text: the failure, its chain
    /// and the step name, never the secret.
    #[tokio::test]
    async fn finished_runs_go_to_the_history_masked() {
        const SECRET: &str = "hunter2-secret";
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("runs");
        let leaky = Suite::new("s").test("leaks", |cx| async move {
            cx.log(format!("pw {SECRET}"));
            step(format!("as {SECRET}"), async { Ok(()) }).await?;
            Err(anyhow::anyhow!("refused {SECRET}").context("login"))
        });
        let mut opts = options(vec![leaky]);
        opts.history = Some(dir.clone());
        opts.cfg.redactor.secret(SECRET);
        let mut console = Scripted::new(&[
            ("runs are kept in", key('a')),
            ("run #2 · failed", key('q')),
        ]);
        let (_, result) = drive(&mut console, opts).await;
        result.unwrap();

        let names = history::run_files(&dir).unwrap();
        assert_eq!(names.len(), 2);
        for name in &names {
            let text = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(!text.contains(SECRET), "{text}");
            assert!(
                text.contains("as ***") && text.contains("refused ***"),
                "{text}"
            );
            let run: history::RunFile = serde_json::from_str(&text).unwrap();
            assert_eq!(run.chains["s"].tests["s::leaks"], ["login", "refused ***"]);
            assert_eq!(run.outcome, RunOutcome::Failed);
        }
    }

    /// With runs in the history: the runs pane lists them newest first,
    /// an unreadable one with its reason; `b` pins the selected run and the
    /// header compares with it, `Enter` opens a run until `Esc`, and a
    /// second `b` unpins. Starting a run closes an opened one, so `q`
    /// during it still waits for it.
    #[tokio::test]
    async fn the_runs_pane_pins_and_opens_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("runs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("20000101T000000.000Z-00000000.json"), "{").unwrap();
        let suite = Suite::new("s").test("slow", |_cx| async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(())
        });
        let mut opts = options(vec![suite]);
        opts.history = Some(dir.clone());
        let tab = code(KeyCode::Tab);
        let mut console = Scripted::new(&[
            ("passed    all", key('a')),
            ("#3   ", tab),
            ("", tab),
            ("", key('j')),
            ("", key('j')),
            ("", code(KeyCode::Enter)),
            ("#1 is unreadable: not JSON", key('k')),
            ("", key('b')),
            ("pinned #2 as the baseline", code(KeyCode::Enter)),
            ("opened, Esc returns", code(KeyCode::Esc)),
            ("vs #2", key('b')),
            ("unpinned #2", code(KeyCode::Enter)),
            ("opened, Esc returns", key('a')),
            ("running", key('q')),
            // Never shown: the loop must end without this key.
            ("never", key('x')),
        ]);
        let (app, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert!(app.done());
        assert!(matches!(app.run.ended, Some((_, RunOutcome::Passed))));
        assert_eq!(app.run.number, 4);
        assert_eq!(history::run_files(&dir).unwrap().len(), 4);
        assert_eq!(history::pinned(&dir), None);
        for shown in [
            "no baseline · no earlier runs",
            "vs median of 1",
            "pinned #2 is this run",
            "#1   01-01 00:00:00 unreadable: not JSON",
            "#2   ",
            "passed    all",
            "● #2",
            "▸ #2",
            "run #2 · passed · 1/1",
            "quitting once the run finished",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// Without more keys the loop stops with an error instead of spinning.
    #[tokio::test]
    async fn the_loop_fails_once_the_input_ended() {
        let mut console = Scripted::new(&[]);
        let (_, result) = drive(&mut console, options(vec![])).await;
        let err = result.unwrap_err().to_string();
        assert_eq!(err, "the terminal's input ended");
    }

    /// `--only` and an explicit selection together fail before the screen
    /// is set up; either alone is fine, whatever the interactive policy.
    #[test]
    fn a_conflicting_selection_fails_before_the_screen() {
        let mut opts = options(vec![]);
        opts.cfg.interactive = InteractivePolicy::Fail;
        opts.cfg.only = vec!["x".into()];
        assert!(prepare(opts).is_ok());

        let mut opts = options(vec![]);
        opts.cfg.only = vec!["x".into()];
        opts.cfg.select = Selection::Exact(["s::x".to_string()].into());
        let err = prepare(opts).err().unwrap().to_string();
        assert!(err.contains("both `only` and `select`"), "{err}");
    }

    /// A closed stream ends the run as crashed; `RunFinished` ends it, and
    /// any other event without a queue behind it does not.
    #[test]
    fn a_stream_that_closed_ends_the_run_as_crashed() {
        let mut app = App::new(Selection::All, HashMap::new());
        app.run_started(Instant::now());
        assert!(fold(&mut app, None, None));
        assert!(matches!(
            app.run.ended,
            Some((_, RunOutcome::Crashed { .. }))
        ));

        let mut app = App::new(Selection::All, HashMap::new());
        app.run_started(Instant::now());
        assert!(fold(&mut app, None, Some(finished(RunOutcome::Passed))));
        assert!(!fold(
            &mut app,
            None,
            Some(Event::TestStarted { id: "x".into() })
        ));
    }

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
