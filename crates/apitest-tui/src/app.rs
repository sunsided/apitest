//! The UI's state and what keys and events do to it, without a terminal.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use apitest::events::{Event, RunOutcome};
use apitest::runner::Selection;

use crate::driver::RunResult;
use crate::history::{History, RecordedSelection, Recorder};
use crate::model::RunInfo;
use crate::run_tab::{Request, RunTab};
use crate::timings::Timings;
use crate::tree::Tree;

/// What the event loop does after a key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Nothing beyond the state change.
    None,
    /// Start a run of these tests.
    Run(Selection),
    /// Open this file in the editor.
    Edit(PathBuf),
}

/// The UI's state.
#[derive(Debug)]
pub(crate) struct App {
    /// The selection the command line asked for: `All`, or `--only`.
    pub(crate) base: Selection,
    /// The selection of the current or last run.
    selection: Selection,
    /// Where finished runs are written; `None` with `--no-history`.
    pub(crate) history: Option<History>,
    /// The `--tags` expression the suites were loaded with, if any.
    pub(crate) tags: Option<String>,
    /// Builds the current run's file, while history is on.
    recorder: Option<Recorder>,
    /// The current or last run.
    pub(crate) run: RunInfo,
    /// Every suite and test seen, as of its latest run.
    pub(crate) tree: Tree,
    /// The current or last run's step and request timings.
    pub(crate) timings: Timings,
    /// The Run tab's selection, focus and filter.
    pub(crate) tab: RunTab,
    /// The file each suite was loaded from, by name; names that several
    /// files use are missing.
    files: HashMap<String, PathBuf>,
    /// Whether the help screen is open.
    pub(crate) help: bool,
    /// Set by `q` during a run: quit once it finished.
    pub(crate) quitting: bool,
    /// A notice for the status line.
    pub(crate) notice: Option<String>,
    /// Set once the user quit.
    quit: bool,
}

impl App {
    /// The state before the first run, which runs `base`, of suites
    /// loaded from `files`.
    pub(crate) fn new(base: Selection, files: HashMap<String, PathBuf>) -> Self {
        Self {
            selection: base.clone(),
            base,
            history: None,
            tags: None,
            recorder: None,
            run: RunInfo::default(),
            tree: Tree::default(),
            timings: Timings::default(),
            tab: RunTab::default(),
            files,
            help: false,
            quitting: false,
            notice: None,
            quit: false,
        }
    }

    /// Whether the UI should close.
    pub(crate) fn done(&self) -> bool {
        self.quit
    }

    /// Handles a key press.
    pub(crate) fn on_key(&mut self, key: KeyEvent) -> Action {
        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if self.help {
            self.help = false;
            return Action::None;
        }

        if ctrl_c {
            self.request_quit();
            return Action::None;
        }

        match self.tab.on_key(key, &mut self.tree) {
            Request::None => {}
            Request::Run(select) => return self.rerun(select),
            Request::Edit(suite) => return self.edit(&suite),
            Request::Notice(n) => self.notice = Some(n.into()),
            Request::Unhandled => match key.code {
                KeyCode::Char('q') => self.request_quit(),
                KeyCode::Char('?') => self.help = true,
                KeyCode::Char('a') => return self.rerun(self.base.clone()),
                _ => {}
            },
        }

        Action::None
    }

    /// `e`: the file of `suite`, if it came from exactly one.
    fn edit(&mut self, suite: &str) -> Action {
        if let Some(path) = self.files.get(suite) {
            return Action::Edit(path.clone());
        }

        self.notice = Some(format!("suite {suite} has no single file to open"));
        Action::None
    }

    /// `q`: quits, or during a run quits once the run finished.
    fn request_quit(&mut self) {
        if self.run.running() {
            self.quitting = true;
            self.notice = Some("quitting once the run finished".into());
        } else {
            self.quit = true;
        }
    }

    /// A run of `select`, unless one is in progress.
    pub(crate) fn rerun(&mut self, select: Selection) -> Action {
        if self.run.running() {
            self.notice = Some("a run is in progress".into());
            return Action::None;
        }

        self.selection = select.clone();
        Action::Run(select)
    }

    /// A run was started `at`.
    pub(crate) fn run_started(&mut self, at: Instant) {
        self.run.start(at);
        self.tree.start(at);
        self.timings = Timings::default();
        self.notice = None;
    }

    /// Folds a run event, received `at`, in.
    pub(crate) fn on_event(&mut self, event: &Event, at: Instant) {
        if matches!(event, Event::RunStarted { .. }) && self.history.is_some() {
            let selection = RecordedSelection::of(&self.selection, self.tags.as_deref());
            self.recorder = Some(Recorder::new(selection));
        }

        if let Some(r) = &mut self.recorder {
            r.on_event(event);
        }

        self.run.on_event(event, at);
        self.tree.on_event(event, at);
        self.timings.on_event(event);
        if let Event::RunFinished { outcome, .. } = event {
            self.tree.end();
            if let RunOutcome::Crashed { message } = outcome {
                self.notice = Some(format!("the run crashed: {message}"));
            }
        }
    }

    /// The run's stream closed: without `RunFinished`, the run crashed.
    pub(crate) fn stream_closed(&mut self, at: Instant) {
        self.run.end(
            at,
            RunOutcome::Crashed {
                message: "stream ended without RunFinished".into(),
            },
        );
        self.tree.end();
    }

    /// The run task ended with `result`, after its stream.
    pub(crate) fn run_done(&mut self, result: RunResult) {
        match result {
            Ok(errors) if !errors.is_empty() => {
                self.notice = Some(format!(
                    "run fixture teardown failed: {}",
                    errors.join("; ")
                ));
            }
            // A panic's message arrived with `RunFinished { crashed }`.
            Ok(_) | Err(_) => {}
        }

        self.save_run();
        if self.quitting {
            self.quit = true;
        }
    }

    /// Writes the finished run to the history, if it is on and the run's
    /// stream ended with `RunFinished`. Says where on the first run, so
    /// the directory isn't a hidden location.
    fn save_run(&mut self) {
        let file = self.recorder.take().and_then(Recorder::finish);
        let (Some(history), Some(file)) = (&self.history, file) else {
            return;
        };

        let said = match history.record(file, SystemTime::now()) {
            Ok(true) => format!(
                "runs are kept in {} (--no-history turns this off)",
                history.shown().display()
            ),
            Ok(false) => return,
            Err(e) => format!("history not written: {e}"),
        };
        self.notice = Some(match self.notice.take() {
            Some(n) => format!("{n}; {said}"),
            None => said,
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A key press without modifiers.
    pub(crate) fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    /// The `RunFinished` of a run that ended with `outcome`.
    pub(crate) fn finished(outcome: RunOutcome) -> Event {
        Event::RunFinished {
            run: apitest::events::RunId("r".into()),
            outcome,
            ms: 1.0,
        }
    }

    #[test]
    fn a_runs_everything_again_once_the_run_finished() {
        let mut app = App::new(Selection::All, HashMap::new());
        let now = Instant::now();
        app.run_started(now);
        assert_eq!(app.on_key(key('a')), Action::None);
        assert_eq!(app.notice.as_deref(), Some("a run is in progress"));

        app.on_event(&finished(RunOutcome::Passed), now);
        assert_eq!(app.on_key(key('a')), Action::Run(Selection::All));
    }

    #[test]
    fn q_during_a_run_waits_for_it() {
        let mut app = App::new(Selection::All, HashMap::new());
        let now = Instant::now();
        app.run_started(now);
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quitting && !app.done());

        app.on_event(&finished(RunOutcome::Failed), now);
        app.run_done(Ok(vec![]));
        assert!(app.done());
    }

    #[test]
    fn q_without_a_run_quits_and_help_takes_the_next_key() {
        let mut app = App::new(Selection::All, HashMap::new());
        app.on_key(key('?'));
        assert!(app.help);
        app.on_key(key('q'));
        assert!(!app.help && !app.done());
        app.on_key(key('q'));
        assert!(app.done());
    }

    /// `e` on a suite without a single file and `f` without failures leave
    /// a notice; keys that need a row do nothing without one.
    #[test]
    fn keys_without_a_target_leave_a_notice_or_nothing() {
        let mut app = crate::sample::app(Instant::now());
        assert_eq!(app.on_key(key('e')), Action::None);
        assert_eq!(
            app.notice.as_deref(),
            Some("suite billing has no single file to open")
        );
        app.on_key(key('j'));
        assert_eq!(app.on_key(KeyEvent::from(KeyCode::Right)), Action::None);

        let mut app = App::new(Selection::All, HashMap::new());
        for k in [key('e'), key('r'), KeyEvent::from(KeyCode::Left)] {
            assert_eq!(app.on_key(k), Action::None);
        }

        assert_eq!(app.notice, None);
        assert_eq!(app.on_key(key('f')), Action::None);
        assert_eq!(
            app.notice.as_deref(),
            Some("no test failed in its latest run")
        );
    }

    #[test]
    fn a_stream_without_run_finished_is_a_crash() {
        let mut app = App::new(Selection::All, HashMap::new());
        let now = Instant::now();
        app.run_started(now);
        app.stream_closed(now);
        assert!(matches!(
            &app.run.ended,
            Some((_, RunOutcome::Crashed { message })) if message.contains("without RunFinished")
        ));
    }
}
