//! The Contracts tab's state: the pinned contracts, the drift targets, the
//! latest drift report of each pair, and what its keys do.
//!
//! The reports come from the runs' `DriftChecked` events, the same
//! [`check_drift`](apitest::runner::check_drift) that
//! `apitest contract check` calls, masked by the run. A watch-mode reload
//! reruns, so its check replaces the shown one.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use apitest::contract::{DriftReport, LockedContract, Lockfile};
use apitest::events::Event;
use apitest::runner::RunConfig;
use apitest::suite::Suite;

use crate::tui::app::{Action, App};

/// One pinned contract: a row of the matrix.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    /// The contract's name, masked.
    pub(crate) name: String,
    /// The path of its pinned spec, masked.
    pub(crate) spec: String,
    /// The spec's version and SHA-256 as loaded; `None` for a contract
    /// only the lockfile has.
    pub(crate) loaded: Option<(String, String)>,
    /// The operation ids the spec offers; `None` as for `loaded`.
    pub(crate) ops: Option<Vec<String>>,
    /// Its lockfile entry, masked, if there is one.
    pub(crate) lock: Option<LockedContract>,
}

impl Row {
    /// The lockfile's pin: `3f9a0c1e`, with `stale` when the spec file
    /// changed since, or `not locked`.
    pub(crate) fn pin(&self) -> String {
        match &self.lock {
            None => "not locked".into(),
            Some(l) if self.stale() => format!("{} stale", short(&l.sha256)),
            Some(l) => short(&l.sha256).into(),
        }
    }

    /// Whether the spec file changed since the lockfile pinned it.
    pub(crate) fn stale(&self) -> bool {
        match (&self.lock, &self.loaded) {
            (Some(l), Some((_, sha))) => l.sha256 != *sha,
            _ => false,
        }
    }

    /// The version of the spec: as loaded, else as locked.
    pub(crate) fn version(&self) -> &str {
        match (&self.loaded, &self.lock) {
            (Some((v, _)), _) => v,
            (None, Some(l)) => &l.version,
            (None, None) => "?",
        }
    }

    /// The operations the lockfile records as used, of those the spec
    /// offers: `3/12`, `—/12` without usage, `3/?` without the spec.
    pub(crate) fn coverage(&self) -> String {
        let used = self.lock.as_ref().map(|l| l.used.len().to_string());
        let ops = self.ops.as_ref().map(|o| o.len().to_string());
        format!(
            "{}/{}",
            used.as_deref().unwrap_or("—"),
            ops.as_deref().unwrap_or("?")
        )
    }

    /// The operations the spec offers that the lockfile records no use of.
    pub(crate) fn unused(&self) -> Vec<&str> {
        let used = |op: &str| {
            self.lock
                .as_ref()
                .is_some_and(|l| l.used.iter().any(|u| u.op == op))
        };
        self.ops
            .iter()
            .flatten()
            .map(String::as_str)
            .filter(|op| !used(op))
            .collect()
    }
}

/// The first 8 characters of a hash.
pub(crate) fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

/// The verdict of a drift report: `breaking`, `compatible` (findings, none
/// breaking) or `ok`.
pub(crate) fn verdict(d: &DriftReport) -> &'static str {
    if d.is_breaking() {
        "breaking"
    } else if d.findings.is_empty() {
        "ok"
    } else {
        "compatible"
    }
}

/// The Contracts tab's state.
#[derive(Debug, Default)]
pub(crate) struct Contracts {
    /// The pinned contracts: those of the loaded suites, then those only
    /// the lockfile has.
    pub(crate) rows: Vec<Row>,
    /// The selected drift targets, masked: the columns.
    pub(crate) targets: Vec<String>,
    /// The latest drift report of each contract and target, masked.
    pub(crate) reports: BTreeMap<(String, String), DriftReport>,
    /// Whether runs check drift at all (not `--no-drift-check`).
    pub(crate) checked: bool,
    /// The lockfile, if the configuration names one.
    pub(crate) lockfile: Option<PathBuf>,
    /// What could not be loaded, masked.
    pub(crate) problems: Vec<String>,
    /// The selected row.
    pub(crate) row: usize,
    /// The first shown row of the matrix; updated while drawing.
    pub(crate) top: Cell<usize>,
    /// The selected target.
    pub(crate) col: usize,
    /// How far the detail pane is scrolled.
    pub(crate) scroll: u16,
    /// Set by `u`: the next key confirms (`y`) or cancels the update.
    pub(crate) confirm: bool,
}

impl Contracts {
    /// Takes the contracts of `suites` and the lockfile and drift targets
    /// of `cfg`, at the start and after every run and reload. The reports
    /// and the selection stay.
    pub(crate) fn load(&mut self, suites: &[Suite], cfg: &RunConfig) {
        let mask = |s: &str| cfg.redactor.redact(s);
        let mut problems = vec![];
        let lock = cfg.lockfile.as_deref().map(Lockfile::load);
        let mut locked = match lock {
            Some(Ok(lock)) => lock.unwrap_or_default().contract,
            Some(Err(e)) => {
                problems.push(format!("lockfile: {e:#}"));
                BTreeMap::new()
            }
            None => BTreeMap::new(),
        };

        let mut rows: Vec<Row> = vec![];
        for c in suites.iter().flat_map(|s| &s.contracts) {
            if rows.iter().any(|r| r.name == c.name) {
                continue;
            }

            rows.push(Row {
                name: c.name.clone(),
                spec: c.spec_path.display().to_string(),
                loaded: Some((c.pinned.version.clone(), c.pinned.sha256.clone())),
                ops: Some(c.pinned.operations.keys().cloned().collect()),
                lock: locked.remove(&c.name),
            });
        }
        rows.extend(locked.into_iter().map(|(name, l)| Row {
            name,
            spec: l.spec.clone(),
            loaded: None,
            ops: None,
            lock: Some(l),
        }));
        for r in &mut rows {
            r.name = mask(&r.name);
            r.spec = mask(&r.spec);
            if let Some((v, _)) = &mut r.loaded {
                *v = mask(v);
            }
            if let Some(l) = &mut r.lock {
                l.spec = mask(&l.spec);
                l.version = mask(&l.version);
                l.used.iter_mut().for_each(|u| u.op = mask(&u.op));
            }
        }

        self.targets = match cfg.selected_drift_targets() {
            Ok(t) => t.into_iter().map(mask).collect(),
            Err(e) => {
                problems.push(format!("drift targets: {e:#}"));
                vec![]
            }
        };
        self.rows = rows;
        self.checked = cfg.check_drift;
        self.lockfile.clone_from(&cfg.lockfile);
        self.problems = problems.iter().map(|p| mask(p)).collect();
    }

    /// Keeps the reports of a `DriftChecked` event, replacing earlier ones
    /// of the same contract and target: a rerun of one suite checks only
    /// its contracts, and the others stay as they were.
    pub(crate) fn on_event(&mut self, event: &Event) {
        if let Event::DriftChecked { reports, .. } = event {
            for d in reports {
                let key = (d.contract.clone(), d.target.clone());
                self.reports.insert(key, d.clone());
            }
        }
    }

    /// The selected row and target, kept within the matrix.
    pub(crate) fn selected(&self) -> (Option<&Row>, Option<&str>) {
        let row = self
            .rows
            .get(self.row.min(self.rows.len().saturating_sub(1)));
        let col = self.col.min(self.targets.len().saturating_sub(1));
        (row, self.targets.get(col).map(String::as_str))
    }

    /// The report of `row` against `target`, if a run checked it.
    pub(crate) fn report(&self, row: &Row, target: &str) -> Option<&DriftReport> {
        self.reports.get(&(row.name.clone(), target.to_string()))
    }

    /// Moves the selection by `rows` and `cols`, within the matrix.
    fn step(&mut self, rows: isize, cols: isize) {
        let within = |at: usize, by: isize, len: usize| {
            at.min(len.saturating_sub(1))
                .saturating_add_signed(by)
                .min(len.saturating_sub(1))
        };
        self.row = within(self.row, rows, self.rows.len());
        self.col = within(self.col, cols, self.targets.len());
        self.scroll = 0;
    }
}

impl App {
    /// A key on the Contracts tab; `None` for the keys every tab shares
    /// (`q`, `?`, `a`, `w`, the tab numbers).
    pub(crate) fn contracts_key(&mut self, key: KeyEvent) -> Option<Action> {
        let c = &mut self.contracts;
        if c.confirm {
            c.confirm = false;
            if key.code != KeyCode::Char('y') {
                self.notice = Some("lockfile not changed".into());
                return Some(Action::None);
            }

            return Some(match self.rerun(self.base.clone()) {
                Action::Run(select) => Action::UpdateLock(select),
                other => other,
            });
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => c.step(-1, 0),
            KeyCode::Down | KeyCode::Char('j') => c.step(1, 0),
            KeyCode::Left | KeyCode::Char('h') => c.step(0, -1),
            KeyCode::Right | KeyCode::Char('l') => c.step(0, 1),
            KeyCode::PageUp => c.scroll = c.scroll.saturating_sub(10),
            KeyCode::PageDown => c.scroll = c.scroll.saturating_add(10),
            KeyCode::Char('u') => self.ask_update_lock(),
            KeyCode::Char('q' | '?' | 'a' | 'w' | '1'..='9') => return None,
            _ => {}
        }

        Some(Action::None)
    }

    /// `u`: asks before a run that writes the lockfile; refuses without a
    /// lockfile and during a run.
    fn ask_update_lock(&mut self) {
        self.notice = Some(if self.contracts.lockfile.is_none() {
            "no lockfile: pass --lockfile or run inside a project".into()
        } else if self.run.running() {
            "a run is in progress".into()
        } else {
            self.contracts.confirm = true;
            "update the lockfile? y runs everything and writes it if the run passes; any other key cancels".into()
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeSet, HashMap};
    use std::time::Instant;

    use apitest::contract::{Contract, Finding, OpUsage, Severity, Spec};
    use apitest::redact::Redactor;
    use apitest::runner::Selection;
    use ratatui::crossterm::event::KeyModifiers;

    use super::*;
    use crate::tui::app::tests::key;

    /// A spec `version` with the operations `ops`.
    pub(crate) fn spec(version: &str, ops: &[&str]) -> serde_json::Value {
        let paths: serde_json::Map<String, serde_json::Value> = ops
            .iter()
            .map(|op| {
                let get = serde_json::json!({ "get": {
                    "operationId": op,
                    "responses": { "200": { "description": "ok" } },
                }});
                (format!("/{op}"), get)
            })
            .collect();
        serde_json::json!({
            "openapi": "3.0.3",
            "info": { "title": "billing", "version": version },
            "paths": paths,
        })
    }

    /// A report of `contract` against `target` with findings of `severities`.
    pub(crate) fn report(contract: &str, target: &str, severities: &[Severity]) -> DriftReport {
        DriftReport {
            contract: contract.into(),
            target: target.into(),
            pinned_version: "1.0.0".into(),
            live_version: "2.0.0".into(),
            source: "specs/billing-qa.yaml".into(),
            scope: "used surface (2 operations)".into(),
            findings: severities
                .iter()
                .map(|&severity| Finding {
                    severity,
                    operation: "getInvoice".into(),
                    location: "response 200.total".into(),
                    message: format!("{severity:?} change"),
                })
                .collect(),
        }
    }

    /// A locked entry for the spec whose hash starts with `sha256`, using
    /// `used`.
    pub(crate) fn locked(sha256: &str, used: &[&str]) -> LockedContract {
        LockedContract {
            spec: "specs/billing.yaml".into(),
            version: "1.0.0".into(),
            // The schema wants a whole hash.
            sha256: format!("{sha256:0<64}"),
            used: used
                .iter()
                .map(|op| OpUsage {
                    op: (*op).into(),
                    params: BTreeSet::new(),
                    request_fields: BTreeSet::new(),
                    statuses: BTreeSet::new(),
                })
                .collect(),
        }
    }

    /// The contracts of a suite pinning `billing` (three operations) and of
    /// a lockfile with `billing` using two and `old` that no suite pins;
    /// `secret` is masked.
    #[test]
    fn rows_join_the_suites_contracts_with_the_lockfile_masked() {
        let dir = tempfile::tempdir().unwrap();
        let pinned = Spec::from_value(&spec("1.0.0", &["a", "b", "c"]), "abcdef0123".into());
        let billing = Contract::from_spec("billing", pinned.unwrap());
        let suite = Suite::new("s").contract(billing);
        let path = dir.path().join("apitest.lock.nova");
        let mut lock = Lockfile::default();
        lock.contract
            .insert("billing".into(), locked("0123456789", &["a", "b"]));
        let mut old = locked("fedcba9876", &["x"]);
        old.spec = "specs/secret.yaml".into();
        lock.contract.insert("old".into(), old);
        lock.save(&path).unwrap();

        let redactor = Redactor::default();
        redactor.secret("secret");
        let cfg = RunConfig {
            lockfile: Some(path),
            redactor,
            drift_against: vec!["live".into()],
            ..RunConfig::default()
        };
        let mut c = Contracts::default();
        c.load(&[suite], &cfg);

        assert_eq!(c.targets, ["live"]);
        let [billing, old] = &c.rows[..] else {
            panic!("{:?} {:?}", c.rows, c.problems)
        };
        assert_eq!(
            (billing.name.as_str(), billing.version(), billing.pin()),
            ("billing", "1.0.0", "01234567 stale".to_string())
        );
        assert_eq!(billing.coverage(), "2/3");
        assert_eq!(billing.unused(), ["c"]);
        assert_eq!((old.name.as_str(), old.version()), ("old", "1.0.0"));
        assert_eq!(
            (old.pin(), old.coverage()),
            ("fedcba98".into(), "1/?".into())
        );
        assert!(!old.spec.contains("secret"), "{}", old.spec);
        assert_eq!(old.unused(), Vec::<&str>::new());
    }

    /// An unreadable lockfile and an unknown target are named, not fatal.
    #[test]
    fn what_cannot_be_loaded_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("apitest.lock.nova");
        std::fs::write(&path, "not = [nova").unwrap();
        let cfg = RunConfig {
            lockfile: Some(path),
            drift_against: vec!["nowhere".into()],
            ..RunConfig::default()
        };
        let mut c = Contracts::default();
        c.load(&[], &cfg);
        assert!(c.rows.is_empty() && c.targets.is_empty());
        assert_eq!(c.problems.len(), 2, "{:?}", c.problems);
        assert!(c.problems[1].contains("unknown drift target 'nowhere'"));

        let row = Row {
            name: "x".into(),
            spec: String::new(),
            loaded: Some(("2".into(), "aa".into())),
            ops: None,
            lock: None,
        };
        assert_eq!(
            (row.pin(), row.coverage()),
            ("not locked".into(), "—/?".into())
        );
    }

    /// A rerun's check replaces that pair's report and keeps the others.
    #[test]
    fn a_check_replaces_only_its_own_pairs() {
        let mut c = Contracts::default();
        let checked = |reports| Event::DriftChecked {
            suite: "s".into(),
            reports,
        };
        c.on_event(&checked(vec![
            report("billing", "live", &[]),
            report("billing", "qa", &[Severity::Breaking]),
        ]));
        c.on_event(&checked(vec![report("billing", "qa", &[Severity::Info])]));
        let shown: Vec<&str> = c.reports.values().map(verdict).collect();
        assert_eq!(shown, ["ok", "compatible"]);
    }

    /// The selection stays in the matrix; `u` asks first, refuses without a
    /// lockfile, and `y` starts a run that updates the lockfile.
    #[test]
    fn keys_move_in_the_matrix_and_u_asks_before_writing() {
        let mut app = App::new(Selection::All, HashMap::new());
        let c = &mut app.contracts;
        c.rows = vec![
            Row {
                name: "a".into(),
                spec: String::new(),
                loaded: None,
                ops: None,
                lock: None,
            };
            2
        ];
        c.targets = vec!["live".into(), "qa".into()];
        for k in ['j', 'j', 'l', 'l', 'k', 'h'] {
            assert_eq!(app.contracts_key(key(k)), Some(Action::None));
        }
        assert_eq!((app.contracts.row, app.contracts.col), (0, 0));
        app.contracts_key(KeyEvent::from(KeyCode::PageDown));
        assert_eq!(app.contracts.scroll, 10);
        app.contracts_key(KeyEvent::from(KeyCode::PageUp));
        assert_eq!(app.contracts_key(key('q')), None);

        app.contracts_key(key('u'));
        assert!(!app.contracts.confirm);
        assert_eq!(
            app.notice.as_deref(),
            Some("no lockfile: pass --lockfile or run inside a project")
        );

        app.contracts.lockfile = Some("apitest.lock.nova".into());
        app.contracts_key(key('u'));
        assert!(app.contracts.confirm);
        app.contracts_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(app.notice.as_deref(), Some("lockfile not changed"));

        app.contracts_key(key('u'));
        assert_eq!(
            app.contracts_key(key('y')),
            Some(Action::UpdateLock(Selection::All))
        );

        app.run_started(Instant::now());
        app.contracts_key(key('u'));
        assert_eq!(app.notice.as_deref(), Some("a run is in progress"));
    }
}
