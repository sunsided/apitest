//! The UI's state and what keys and events do to it, without a terminal.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use apitest::events::{Event, RunOutcome};
use apitest::load::LoadReport;
use apitest::runner::Selection;

use crate::tui::baseline::{Baselines, Basis, Shown, Thresholds, unusable};
use crate::tui::call_tab::CallTab;
use crate::tui::call_tab::send::Request as CallRequest;
use crate::tui::cargo::Record;
use crate::tui::contracts::Contracts;
use crate::tui::driver::RunResult;
use crate::tui::env_tab::EnvTab;
use crate::tui::history::{self, Entry, History, RecordedSelection, Recorder, Runs};
use crate::tui::load_tab::LoadTab;
use crate::tui::model::RunInfo;
use crate::tui::mouse::Hits;
use crate::tui::prompt::{Asked, Modal, Mode};
use crate::tui::run_tab::{Focus, Request, RunTab};
use crate::tui::timings::Timings;
use crate::tui::tree::Tree;

/// What the event loop does after a key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Nothing beyond the state change.
    None,
    /// Start a run of these tests.
    Run(Selection),
    /// Stop the current run; its cleanups still run.
    Stop,
    /// Stop the setup steps where they are: a command of theirs is killed.
    AbortSetup,
    /// Open this file in the editor.
    Edit(PathBuf),
    /// Watch mode went on or off.
    Watch,
    /// Start a run of these tests that updates the lockfile if it passes.
    UpdateLock(Selection),
    /// Send this request from the Call tab.
    Send(Box<CallRequest>),
    /// Edit the Call tab's body in the editor.
    EditBody,
    /// Start a load run of test `test` of suite `suite`.
    Load {
        /// The suite's name.
        suite: String,
        /// The test's name.
        test: String,
    },
}

/// The tab on screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Tab {
    /// The Run tab.
    #[default]
    Run,
    /// The Call tab.
    Call,
    /// The Contracts tab.
    Contracts,
    /// The Load tab.
    Load,
    /// The Env tab.
    Env,
}

/// Where the project's `setup:` steps stand, which the UI runs before its
/// first run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Setup {
    /// Done, or there are none: runs may start.
    #[default]
    Done,
    /// Still running: runs wait for it.
    Running,
    /// Failed with this (redacted) error: nothing runs.
    Failed(String),
}

/// The UI's state.
#[derive(Debug)]
pub(crate) struct App {
    /// The Env tab: the variables and their check.
    pub(crate) env: EnvTab,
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
    /// The history's run files; none while history is off.
    pub(crate) runs: Runs,
    /// What a full run covers: the loaded suites, or under `--cargo` the
    /// tests the last list step compiled.
    pub(crate) basis: Basis,
    /// Under `--cargo`, the rustflags variables cargo gets.
    pub(crate) rustflags: BTreeMap<String, String>,
    /// When a duration counts as changed.
    pub(crate) thresholds: Thresholds,
    /// What the shown run is compared with.
    pub(crate) baselines: Baselines,
    /// The run file of the live run, once it is written.
    live_file: Option<String>,
    /// The run file shown instead of the live run, and the live run's
    /// state meanwhile.
    opened: Option<(String, Box<Live>)>,
    /// The current or last run.
    pub(crate) run: RunInfo,
    /// Every suite and test seen, as of its latest run.
    pub(crate) tree: Tree,
    /// The current or last run's step and request timings.
    pub(crate) timings: Timings,
    /// The Run tab's selection, focus and filter.
    pub(crate) tab: RunTab,
    /// The tab on screen.
    pub(crate) screen: Tab,
    /// The Contracts tab: pins, drift and coverage.
    pub(crate) contracts: Contracts,
    /// The Call tab: one request at a time, and those before.
    pub(crate) call: CallTab,
    /// The Load tab: the tests to load, and the current or last load run.
    pub(crate) load: LoadTab,
    /// The file each suite was loaded from, by name; names that several
    /// files use are missing.
    files: HashMap<String, PathBuf>,
    /// Whether the help screen is open.
    pub(crate) help: bool,
    /// The prompt of an interactive test, waiting for the person; it takes
    /// every key while it is open.
    pub(crate) modal: Option<Modal>,
    /// Set by `q` during a run: quit once it finished.
    pub(crate) quitting: bool,
    /// A notice for the status line.
    pub(crate) notice: Option<String>,
    /// Whether watch mode is on; `None` without it.
    pub(crate) watch: Option<bool>,
    /// Why no run has a baseline yet, if none has: under `--cargo`, until
    /// the first list step said which tests are compiled.
    pub(crate) no_baseline: Option<&'static str>,
    /// The project's setup steps.
    pub(crate) setup: Setup,
    /// What the setup steps printed, line by line, for the terminal once
    /// the UI closed (where the UI's error then says why they failed).
    pub(crate) setup_log: Vec<String>,
    /// Set once the user quit.
    quit: bool,
    /// What the last frame drew where, for the mouse.
    pub(crate) hits: Hits,
}

/// The live run's state while an opened run replaces it on screen.
#[derive(Debug)]
struct Live {
    /// Its status.
    run: RunInfo,
    /// Its suites and tests.
    tree: Tree,
    /// Its timings.
    timings: Timings,
}

impl App {
    /// The state before the first run, which runs `base`, of suites
    /// loaded from `files`.
    pub(crate) fn new(base: Selection, files: HashMap<String, PathBuf>) -> Self {
        let mut call = CallTab::default();
        call.save_targets(&files);
        Self {
            env: EnvTab::default(),
            selection: base.clone(),
            base,
            history: None,
            tags: None,
            recorder: None,
            runs: Runs::default(),
            basis: Basis::default(),
            rustflags: BTreeMap::new(),
            thresholds: Thresholds::default(),
            baselines: Baselines::default(),
            live_file: None,
            opened: None,
            run: RunInfo::default(),
            tree: Tree::default(),
            timings: Timings::default(),
            tab: RunTab::default(),
            screen: Tab::Run,
            contracts: Contracts::default(),
            call,
            load: LoadTab::default(),
            files,
            help: false,
            modal: None,
            quitting: false,
            notice: None,
            watch: None,
            no_baseline: None,
            setup: Setup::Done,
            setup_log: vec![],
            quit: false,
            hits: Hits::default(),
        }
    }

    /// Turns history on: runs are written to `dir` and compared with the
    /// full runs there of `basis`, by `thresholds`.
    pub(crate) fn with_history(&mut self, dir: PathBuf, basis: Basis, thresholds: Thresholds) {
        self.runs = Runs::load(&dir);
        self.history = Some(History { dir });
        self.basis = basis;
        self.thresholds = thresholds;
        self.tab.runs_pane = true;
    }

    /// Whether the UI should close.
    pub(crate) fn done(&self) -> bool {
        self.quit
    }

    /// Handles a key press.
    pub(crate) fn on_key(&mut self, key: KeyEvent) -> Action {
        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if self.modal.is_some() {
            self.modal_key(key, ctrl_c);
            return Action::None;
        }

        if self.help {
            self.help = false;
            return Action::None;
        }

        if ctrl_c {
            return self.request_quit();
        }

        let run_tab = self.screen == Tab::Run;
        if run_tab && self.tab.focus == Focus::Runs && !self.tab.typing && self.runs_key(key) {
            return Action::None;
        }

        let request = match self.screen {
            Tab::Run => self.tab.on_key(key, &mut self.tree),
            Tab::Call => match self.call_key(key) {
                Some(action) => return action,
                None => Request::Unhandled,
            },
            Tab::Contracts => match self.contracts_key(key) {
                Some(action) => return action,
                None => Request::Unhandled,
            },
            Tab::Load => match self.load_key(key) {
                Some(action) => return action,
                None => Request::Unhandled,
            },
            Tab::Env => match self.env_key(key) {
                Some(action) => return action,
                None => Request::Unhandled,
            },
        };
        match request {
            Request::None => {}
            Request::Run(select) => return self.rerun(select),
            Request::Edit(suite) => return self.edit(&suite),
            Request::Notice(n) => self.notice = Some(n.into()),
            Request::Unhandled => match key.code {
                KeyCode::Char('q') => return self.request_quit(),
                KeyCode::Char('?') => self.help = true,
                KeyCode::Char('a') => return self.rerun(self.base.clone()),
                KeyCode::Char('x') => return self.stop_run(),
                KeyCode::Char('b') => self.pin(self.shown_file().as_deref()),
                KeyCode::Char('w') => return self.toggle_watch(),
                KeyCode::Esc => self.close(),
                KeyCode::Char('1') => self.screen = Tab::Run,
                KeyCode::Char('2') => self.screen = Tab::Call,
                KeyCode::Char('3') => self.screen = Tab::Contracts,
                KeyCode::Char('4') => self.screen = Tab::Load,
                KeyCode::Char('5') => self.screen = Tab::Env,
                _ => {}
            },
        }

        Action::None
    }

    /// A key on the Env tab: `↑` `↓` scroll; `None` leaves the key to
    /// the keys every tab shares.
    fn env_key(&mut self, key: KeyEvent) -> Option<Action> {
        let last = self.env.rows().saturating_sub(1);
        let scroll = &mut self.env.scroll;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(last),
            _ => return None,
        }

        Some(Action::None)
    }

    /// A key on the Load tab: `↑` `↓` select a test, `Enter` starts a load
    /// run of it, `x` stops the load run; `None` leaves the key to the keys
    /// every tab shares.
    fn load_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.load.select(-1),
            KeyCode::Down | KeyCode::Char('j') => self.load.select(1),
            KeyCode::Enter => return Some(self.start_load()),
            KeyCode::Char('x') => return Some(self.stop_load()),
            _ => return None,
        }

        Some(Action::None)
    }

    /// `Enter` on the Load tab: a load run of the selected test, unless the
    /// variables don't resolve or a run or load run is in progress.
    fn start_load(&mut self) -> Action {
        if let Some(why) = self.setup_blocks() {
            self.notice = Some(why);
            return Action::None;
        }

        if self.env.problem.is_some() {
            self.screen = Tab::Env;
            self.notice = Some("unresolved variables: nothing runs until they are set".into());
            return Action::None;
        }

        if self.run.running() || self.load.running() {
            self.notice = Some("a run is in progress".into());
            return Action::None;
        }

        let Some(s) = self.load.selected() else {
            self.notice = Some("no test to load".into());
            return Action::None;
        };
        let action = Action::Load {
            suite: s.suite.clone(),
            test: s.test.clone(),
        };
        self.notice = None;
        self.load.started(Instant::now());
        action
    }

    /// `x` on the Load tab: marks the load run as stopping, if one is in
    /// progress; the event loop then cancels it.
    fn stop_load(&mut self) -> Action {
        self.notice = Some(if self.load.running() {
            self.load.stopping();
            "stopping the load run; its cleanups still run".into()
        } else {
            "no load run to stop".into()
        });
        Action::None
    }

    /// The load run ended with `end`, `at`: once it did, `q` quits.
    pub(crate) fn load_done(&mut self, end: Result<LoadReport, String>, at: Instant) {
        self.load.done(end, at);
        if self.quitting {
            self.quit = true;
        }
    }

    /// The variables were checked again, into `env`: a failed check shows
    /// the Env tab, and one that passes again returns to the Run tab.
    pub(crate) fn checked(&mut self, env: EnvTab) {
        if env.problem.is_some() {
            self.screen = Tab::Env;
        } else if self.env.problem.is_some() {
            self.screen = Tab::Run;
        }

        self.env = env;
    }

    /// A key while a prompt is open: it goes to the prompt. Quitting would
    /// leave the test waiting, so `q` at the keys and Ctrl-C only say how
    /// to end the prompt.
    fn modal_key(&mut self, key: KeyEvent, ctrl_c: bool) {
        let Some(modal) = &mut self.modal else {
            return;
        };

        let q = modal.mode == Mode::Menu && key.code == KeyCode::Char('q');
        if ctrl_c || q {
            self.notice = Some("answer the prompt first; a aborts the run".into());
            return;
        }

        if let Some(verdict) = modal.on_key(key)
            && let Some(modal) = self.modal.take()
        {
            modal.answer(verdict);
        }
    }

    /// A test asks the person: its prompt opens over everything else.
    pub(crate) fn prompt(&mut self, asked: Asked) {
        self.help = false;
        self.modal = Some(Modal::new(asked));
    }

    /// Closes the open prompt unanswered; the test's prompt fails.
    pub(crate) fn withdraw_prompt(&mut self) {
        self.modal = None;
    }

    /// Closes the open prompt if its test no longer waits for it.
    pub(crate) fn drop_withdrawn_prompt(&mut self) {
        if self.modal.as_ref().is_some_and(Modal::withdrawn) {
            self.modal = None;
        }
    }

    /// Whether test `id` waits for the person at the open prompt.
    pub(crate) fn waiting_on(&self, id: &str) -> bool {
        self.modal.as_ref().is_some_and(|m| m.prompt.test == id)
    }

    /// `e`: the file of `suite`, if it came from exactly one.
    fn edit(&mut self, suite: &str) -> Action {
        if let Some(path) = self.files.get(suite) {
            return Action::Edit(path.clone());
        }

        self.notice = Some(format!("suite {suite} has no single file to open"));
        Action::None
    }

    /// `w`: turns watch mode on or off.
    fn toggle_watch(&mut self) -> Action {
        let Some(on) = &mut self.watch else {
            self.notice = Some("watch mode is not available".into());
            return Action::None;
        };

        *on = !*on;
        self.notice = Some(format!("watch mode {}", if *on { "on" } else { "off" }));
        Action::Watch
    }

    /// Watch mode loaded the suites `basis` again, from `files`: in
    /// process they are what a full run covers from now on.
    pub(crate) fn reloaded(&mut self, basis: BTreeSet<String>, files: HashMap<String, PathBuf>) {
        if self.basis.mode == history::Mode::InProcess {
            self.basis.set = basis;
        }
        self.call.save_targets(&files);
        self.files = files;
    }

    /// Why no run may start because of the setup steps, if they keep it.
    fn setup_blocks(&self) -> Option<String> {
        match &self.setup {
            Setup::Done => None,
            Setup::Running => Some("setting up: runs start once setup finished".into()),
            Setup::Failed(e) => Some(format!("setup failed, nothing runs: {e}")),
        }
    }

    /// The setup steps started: runs wait for them.
    pub(crate) fn setting_up(&mut self) {
        self.setup = Setup::Running;
        self.notice = Some("setup: starting".into());
    }

    /// Output of the setup steps: kept for the terminal, and its last line
    /// shown in the status line.
    pub(crate) fn setup_output(&mut self, text: &str) {
        let lines = text.lines().filter(|l| !l.trim().is_empty());
        self.setup_log.extend(lines.map(str::to_string));
        if let Some(last) = self.setup_log.last() {
            self.notice = Some(if last.starts_with("setup") {
                last.clone()
            } else {
                format!("setup: {last}")
            });
        }
    }

    /// The setup steps ended with `done` (the error redacted). Returns
    /// whether the first run may start: they passed and the user is not
    /// quitting, which they now do if they asked to.
    pub(crate) fn setup_done(&mut self, done: Result<(), String>) -> bool {
        self.quit |= self.quitting;
        match done {
            Ok(()) => {
                self.setup = Setup::Done;
                self.notice = None;
                !self.quit
            }
            Err(e) => {
                self.notice = Some(format!("setup failed, nothing runs: {e}"));
                self.setup = Setup::Failed(e);
                false
            }
        }
    }

    /// `q`: quits. A run or a load run is stopped first, as `x` stops it
    /// (its cleanups still run), and the UI quits once it ended. Setup
    /// steps are waited for, unless `q` comes again: then they stop.
    fn request_quit(&mut self) -> Action {
        if self.load.running() {
            self.load.stopping();
            self.quitting = true;
            self.notice = Some("stopping the load run to quit".into());
        } else if self.setup == Setup::Running {
            if self.quitting {
                return Action::AbortSetup;
            }

            self.quitting = true;
            self.notice = Some("quitting once setup finished; q again stops it".into());
        } else if self.run.running() {
            self.withdraw_prompt();
            self.quitting = true;
            self.notice = Some("stopping the run to quit; its cleanups still run".into());
            return Action::Stop;
        } else {
            self.quit = true;
        }

        Action::None
    }

    /// A run of `select`, unless the variables don't resolve or a run is
    /// in progress.
    pub(crate) fn rerun(&mut self, select: Selection) -> Action {
        if let Some(why) = self.setup_blocks() {
            self.notice = Some(why);
            return Action::None;
        }

        if self.env.problem.is_some() {
            self.screen = Tab::Env;
            self.notice = Some("unresolved variables: nothing runs until they are set".into());
            return Action::None;
        }

        if self.run.running() || self.load.running() {
            self.notice = Some("a run is in progress".into());
            return Action::None;
        }

        self.selection = select.clone();
        Action::Run(select)
    }

    /// `x`: stops the current run, if there is one; the event loop then
    /// cancels it.
    fn stop_run(&mut self) -> Action {
        if !self.run.running() {
            self.notice = Some("no run to stop".into());
            return Action::None;
        }

        self.withdraw_prompt();
        self.notice = Some("stopping the run; its cleanups still run".into());
        Action::Stop
    }

    /// A run was started `at`. An opened run makes room for it, and so
    /// does the test that showed a failed `--cargo` build.
    pub(crate) fn run_started(&mut self, at: Instant) {
        self.close();
        self.tree
            .suites
            .retain(|s| s.name != crate::tui::cargo::BUILD_SUITE);
        self.run.start(at);
        if self.history.is_some() {
            self.run.number = self.runs.next_number();
        }

        self.live_file = None;
        self.tree.start(at);
        self.timings = Timings::default();
        self.notice = None;
    }

    /// Folds a run event, received `at`, in.
    pub(crate) fn on_event(&mut self, event: &Event, at: Instant) {
        // A merged `--cargo` run has one `RunStarted` per test process.
        if matches!(event, Event::RunStarted { .. })
            && self.history.is_some()
            && self.recorder.is_none()
        {
            let selection = RecordedSelection::of(&self.selection, self.tags.as_deref());
            self.recorder = Some(Recorder::new(selection));
        }

        if let Some(r) = &mut self.recorder {
            r.on_event(event);
        }

        self.run.on_event(event, at);
        self.tree.on_event(event, at);
        self.timings.on_event(event);
        self.contracts.on_event(event);
        if matches!(event, Event::RunStarted { .. }) {
            self.compare();
        }

        if let Event::RunFinished { outcome, .. } = event {
            self.tree.end();
            if let RunOutcome::Crashed { message } = outcome {
                self.notice = Some(format!("the run crashed: {message}"));
            }
        }
    }

    /// The run's stream closed: without `RunFinished`, the run crashed.
    pub(crate) fn stream_closed(&mut self, at: Instant) {
        self.withdraw_prompt();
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
        self.withdraw_prompt();
        let mut cargo = None;
        // A panic's message arrived with `RunFinished { crashed }`.
        if let Ok(mut done) = result {
            cargo = done.cargo.take();
            if let Some(lock) = done.lock {
                self.notice = Some(match self.notice.take() {
                    Some(n) => format!("{n}; {lock}"),
                    None => lock,
                });
            }
        }

        self.save_run(cargo);
        if self.quitting {
            self.quit = true;
        }
    }

    /// Writes the finished run to the history, if it is on and the run's
    /// stream ended with `RunFinished`; a `--cargo` run as `cargo` says,
    /// and not at all if no test process connected. Says where on the
    /// first run, so the directory isn't a hidden location.
    fn save_run(&mut self, cargo: Option<Record>) {
        let mut file = self.recorder.take().and_then(Recorder::finish);
        if let Some(c) = cargo {
            if let Some(compiled) = c.compiled() {
                // The list step said what a full run covers.
                self.basis.set.clone_from(compiled);
                self.no_baseline = None;
                self.compare();
            }
            if !c.connected() {
                self.notice = Some("no test process connected; the run is not recorded".into());
                return;
            }
            file = file.map(|f| c.apply(f));
        }

        let (Some(history), Some(file)) = (&self.history, file) else {
            return;
        };

        let said = match history.record(file, SystemTime::now()) {
            Ok(w) => {
                self.runs.refresh(&history.dir);
                if let Some(e) = self.runs.get(&w.name) {
                    self.run.number = e.number;
                }

                self.live_file = Some(w.name);
                if !w.created {
                    return;
                }

                format!(
                    "runs are kept in {} (--no-history turns this off)",
                    history.shown().display()
                )
            }
            Err(e) => format!("history not written: {e}"),
        };
        self.notice = Some(match self.notice.take() {
            Some(n) => format!("{n}; {said}"),
            None => said,
        });
    }

    /// A key in the runs pane: `↑` `↓` select a run, `Enter` opens it,
    /// `b` pins or unpins it. Returns whether the key was one of these.
    fn runs_key(&mut self, key: KeyEvent) -> bool {
        let last = self.runs.entries.len().saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.tab.run_row = self.tab.run_row.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.tab.run_row = (self.tab.run_row + 1).min(last);
            }
            KeyCode::Enter => {
                if let Some(name) = self.run_at_row() {
                    self.open(&name);
                }
            }
            KeyCode::Char('b') => self.pin(self.run_at_row().as_deref()),
            _ => return false,
        }

        true
    }

    /// The file of the runs pane's selected row; the pane lists the newest
    /// first.
    fn run_at_row(&self) -> Option<String> {
        let e = self.runs.entries.iter().rev().nth(self.tab.run_row)?;
        Some(e.name.clone())
    }

    /// The file of the shown run: the opened one, or the live run's once
    /// it is written.
    fn shown_file(&self) -> Option<String> {
        match &self.opened {
            Some((name, _)) => Some(name.clone()),
            None => self.live_file.clone(),
        }
    }

    /// `Enter` in the runs pane: shows run file `name` in place of the
    /// live run, until `Esc`. Not during a run, and not an unreadable file.
    fn open(&mut self, name: &str) {
        if self.run.running() {
            self.notice = Some("a run is in progress".into());
            return;
        }

        let Some(Entry {
            number, run: file, ..
        }) = self.runs.get(name)
        else {
            return;
        };
        let file = match file {
            Ok(f) => f,
            Err(why) => {
                self.notice = Some(format!("#{number} is unreadable: {why}"));
                return;
            }
        };

        let (mut run, mut tree, mut timings) =
            (RunInfo::default(), Tree::default(), Timings::default());
        let at = Instant::now();
        run.start(at);
        run.number = *number;
        tree.start(at);
        for e in file.events() {
            // The header shows the run's duration.
            let at = match &e {
                Event::RunFinished { ms, .. } => at + Duration::from_secs_f64(ms.max(0.0) / 1000.0),
                _ => at,
            };
            run.on_event(&e, at);
            tree.on_event(&e, at);
            timings.on_event(&e);
        }
        tree.end();

        let live = Live {
            run: std::mem::replace(&mut self.run, run),
            tree: std::mem::replace(&mut self.tree, tree),
            timings: std::mem::replace(&mut self.timings, timings),
        };
        // Opening another run keeps the live run stashed, not the first one.
        let live = match self.opened.take() {
            Some((_, first)) => first,
            None => Box::new(live),
        };
        self.opened = Some((name.to_string(), live));
        self.compare();
    }

    /// `Esc`: back from an opened run to the live one.
    fn close(&mut self) {
        if let Some((_, live)) = self.opened.take() {
            let Live { run, tree, timings } = *live;
            (self.run, self.tree, self.timings) = (run, tree, timings);
            self.compare();
        }
    }

    /// The name of the opened run file, if one is shown.
    pub(crate) fn opened(&self) -> Option<&str> {
        self.opened.as_ref().map(|(name, _)| name.as_str())
    }

    /// `b`: pins run file `name` as the baseline, or unpins it if it is
    /// pinned; refuses a run that can't be one and says why.
    fn pin(&mut self, name: Option<&str>) {
        let Some(history) = &self.history else {
            self.notice = Some("history is off (--no-history)".into());
            return;
        };
        let Some(Entry { number, run, .. }) = name.and_then(|n| self.runs.get(n)) else {
            self.notice = Some("this run has no file yet".into());
            return;
        };

        let number = *number;
        let unpin = self.runs.pinned.as_deref() == name;
        let refused = match run {
            _ if unpin => None,
            Err(why) => Some(format!("it is unreadable: {why}")),
            Ok(run) => self
                .no_baseline
                .map(String::from)
                .or_else(|| unusable(run, &self.basis)),
        };
        if let Some(why) = refused {
            self.notice = Some(format!("#{number} can't be the baseline: {why}"));
            return;
        }

        let target = if unpin { None } else { name };
        let said = match history::pin(&history.dir, target) {
            Ok(()) if unpin => format!("unpinned #{number}"),
            Ok(()) => format!("pinned #{number} as the baseline"),
            Err(e) => format!("pin not changed: {e}"),
        };
        self.runs.refresh(&history.dir);
        self.notice = Some(said);
        self.compare();
    }

    /// Picks the shown run's baselines anew.
    fn compare(&mut self) {
        if self.history.is_none() {
            return;
        }

        let opened = self.opened().and_then(|n| self.runs.get(n));
        let shown = match opened {
            Some(Entry {
                name, run: Ok(f), ..
            }) => Shown {
                name: Some(name),
                fingerprint: f.fingerprint.as_deref(),
                inputs: &f.fingerprint_inputs,
                host: f.host.as_deref(),
                rustflags: &f.rustflags_env,
            },
            _ => Shown {
                name: self.live_file.as_deref(),
                fingerprint: self.run.fingerprint.as_deref(),
                inputs: &self.run.fingerprint_inputs,
                host: self.run.host.as_deref(),
                rustflags: &self.rustflags,
            },
        };
        self.baselines = Baselines::of(&self.runs, &self.basis, &shown);
        if let Some(why) = self.no_baseline {
            self.baselines = Baselines::default();
            self.baselines.label = format!("no baseline · {why}");
        }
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
    fn q_during_a_run_stops_it_and_quits_once_it_ended() {
        let mut app = App::new(Selection::All, HashMap::new());
        let now = Instant::now();
        app.run_started(now);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.on_key(ctrl_c), Action::Stop);
        assert!(app.quitting && !app.done());

        app.on_event(&finished(RunOutcome::Failed), now);
        app.run_done(Ok(crate::tui::driver::Done::default()));
        assert!(app.done());
    }

    #[test]
    fn w_toggles_watch_mode_where_there_is_one() {
        let mut app = App::new(Selection::All, HashMap::new());
        assert_eq!(app.on_key(key('w')), Action::None);
        assert_eq!(app.notice.as_deref(), Some("watch mode is not available"));

        app.watch = Some(false);
        assert_eq!(app.on_key(key('w')), Action::Watch);
        assert_eq!(
            (app.watch, app.notice.as_deref()),
            (Some(true), Some("watch mode on"))
        );
        assert_eq!(app.on_key(key('w')), Action::Watch);
        assert_eq!(app.watch, Some(false));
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

    /// A prompt closes the help screen and takes the next key; it closes
    /// by itself once its test stops waiting.
    #[test]
    fn a_prompt_takes_the_keys_until_its_test_stops_waiting() {
        let mut app = App::new(Selection::All, HashMap::new());
        app.on_key(key('?'));
        let (reply, rx) = tokio::sync::oneshot::channel();
        let prompt = apitest::prompt::Prompt {
            kind: apitest::prompt::PromptKind::Pause,
            test: "s::t".into(),
            step: None,
            message: "look".into(),
            last_response: None,
        };
        app.prompt(Asked { prompt, reply });
        assert!(!app.help && app.waiting_on("s::t") && !app.waiting_on("s::u"));
        app.on_key(key('?'));
        assert!(!app.help);
        app.drop_withdrawn_prompt();
        assert!(app.modal.is_some());

        drop(rx);
        app.drop_withdrawn_prompt();
        assert!(app.modal.is_none());
    }

    /// `e` on a suite without a single file and `f` without failures leave
    /// a notice; keys that need a row do nothing without one.
    #[test]
    fn keys_without_a_target_leave_a_notice_or_nothing() {
        let mut app = crate::tui::sample::app(Instant::now());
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

    /// `b` without history, without a run file, and on a run that can't be
    /// a baseline each leave a notice and pin nothing.
    #[test]
    fn b_refuses_what_it_cannot_pin() {
        let mut app = App::new(Selection::All, HashMap::new());
        app.on_key(key('b'));
        assert_eq!(app.notice.as_deref(), Some("history is off (--no-history)"));

        let tmp = tempfile::tempdir().unwrap();
        let mut partial = crate::tui::baseline::tests::run("4", 1.0);
        partial.selection = RecordedSelection::Exact(BTreeSet::new());
        let history = History {
            dir: tmp.path().to_path_buf(),
        };
        history.record(partial, SystemTime::now()).unwrap();
        app.with_history(
            history.dir,
            crate::tui::baseline::tests::basis(),
            Thresholds::default(),
        );
        app.on_key(key('b'));
        assert_eq!(app.notice.as_deref(), Some("this run has no file yet"));

        app.on_key(KeyEvent::from(KeyCode::Tab));
        app.on_key(KeyEvent::from(KeyCode::Tab));
        app.on_key(key('b'));
        assert_eq!(
            app.notice.as_deref(),
            Some("#1 can't be the baseline: not a full run: selected tests only")
        );
        assert_eq!(app.runs.pinned, None);

        // Back to the tree; `Esc` without an opened run does nothing.
        app.on_key(KeyEvent::from(KeyCode::BackTab));
        app.on_key(KeyEvent::from(KeyCode::BackTab));
        assert_eq!(app.tab.focus, Focus::Tree);
        app.on_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.opened(), None);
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
