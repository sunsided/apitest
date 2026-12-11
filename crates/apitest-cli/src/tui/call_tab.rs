//! The Call tab's state: an interactive `apitest call`. A form picks a
//! service, an actor and an operation of a pinned spec, or a method and
//! path, and takes the query, headers and a JSON body; the response shows
//! as a JSON tree that folds, and earlier calls stay in a history.
//!
//! The request follows `apitest call`'s rules ([`apitest::call`]) and is
//! sent on a task of its own ([`send::send`]), so the UI keeps drawing.
//! Only masked text comes back from it.

pub(crate) mod send;
pub(crate) mod step;

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::task::{JoinError, JoinHandle};

use apitest::Redactor;
use apitest::call::summary::{hide, is_sensitive};
use apitest::call::{parse_header, path_query};
use apitest::runner::RunConfig;
use apitest::suite::Suite;

use crate::tui::app::{Action, App};
use crate::tui::json_tree::{self, Folds};
use send::{Outcome, Request};

/// The most calls the history keeps; the oldest go first.
const HISTORY: usize = 100;

/// An operation of a pinned spec, as the form offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Op {
    /// The contract's name.
    pub(crate) contract: String,
    /// The operation id.
    pub(crate) id: String,
    /// Its method.
    pub(crate) method: String,
    /// Its path below the service: the spec's server path and the template.
    pub(crate) path: String,
    /// The service it is sent to: the contract's, else its name.
    pub(crate) service: String,
}

/// What the form's choices offer, from the configuration and the suites.
#[derive(Debug, Default)]
pub(crate) struct Choices {
    /// The services under `services:`.
    pub(crate) services: Vec<String>,
    /// The actors under `actors:`, with the service each is bound to.
    pub(crate) actors: Vec<(String, Option<String>)>,
    /// The operations of the loaded contracts.
    pub(crate) ops: Vec<Op>,
}

/// The form: what the next call sends, as typed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Form {
    /// The service.
    pub(crate) service: String,
    /// The actor, if any.
    pub(crate) actor: Option<String>,
    /// The contract and operation, if one was picked.
    pub(crate) op: Option<(String, String)>,
    /// The method.
    pub(crate) method: String,
    /// The path.
    pub(crate) path: String,
    /// The query, as `a=1&b=2`.
    pub(crate) query: String,
    /// One `Name: value` per header.
    pub(crate) headers: Vec<String>,
    /// The JSON body; empty for none.
    pub(crate) body: String,
}

impl Form {
    /// The request the form describes.
    ///
    /// # Errors
    ///
    /// Fails without a service, and on a header that doesn't parse.
    pub(crate) fn request(&self) -> Result<Request, String> {
        let f = self;
        if f.service.is_empty() {
            return Err("no service to call: add one under `services:` in apitest.nova".into());
        }

        let headers = f.headers.iter().map(|h| parse_header(h));
        Ok(Request {
            service: f.service.clone(),
            actor: f.actor.clone(),
            op: f.op.clone(),
            method: f.method.trim().to_ascii_uppercase(),
            path: f.path.trim().to_string(),
            query: path_query(&format!("/?{}", f.query.trim())),
            headers: headers.collect::<Result<_, _>>()?,
            body: f.body.clone(),
        })
    }
}

/// A row of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    /// The service, a choice.
    Service,
    /// The actor, a choice.
    Actor,
    /// The operation, a choice.
    Operation,
    /// The method, typed.
    Method,
    /// The path, typed.
    Path,
    /// The query, typed.
    Query,
    /// Header `n`, typed; one past the last adds a header.
    Header(usize),
    /// The body, edited in the editor.
    Body,
    /// The suite `S` saves the shown call to, a choice.
    SaveTo,
}

/// The pane that takes the keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Pane {
    /// The form.
    #[default]
    Form,
    /// The response.
    Response,
    /// The history.
    History,
}

/// An earlier call.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    /// `GET /path`, masked.
    pub(crate) label: String,
    /// The form it was sent from.
    pub(crate) form: Form,
    /// How it ended, masked.
    pub(crate) outcome: Outcome,
}

/// The Call tab.
#[derive(Debug, Default)]
pub(crate) struct CallTab {
    /// What the choices offer.
    pub(crate) choices: Choices,
    /// The next call.
    pub(crate) form: Form,
    /// The selected row of the form.
    pub(crate) row: usize,
    /// While a text row is typed into: its text before, which `Esc`
    /// brings back.
    pub(crate) typing: Option<String>,
    /// The pane that takes the keys.
    pub(crate) pane: Pane,
    /// The call in flight: since when, its label and the form it was
    /// sent from.
    pub(crate) sending: Option<(Instant, String, Form)>,
    /// The task of the call in flight.
    pub(crate) task: Option<JoinHandle<Outcome>>,
    /// The calls so far, oldest first.
    pub(crate) history: Vec<Entry>,
    /// The call whose response is shown, an index into `history`.
    pub(crate) shown: Option<usize>,
    /// The response tree's folds and selection.
    pub(crate) folds: Folds,
    /// The selected row of the history, newest first.
    pub(crate) history_row: usize,
    /// The first history row shown; drawing keeps the selection in view.
    pub(crate) history_top: Cell<usize>,
    /// The first response line shown; drawing keeps the selected body row
    /// in view.
    pub(crate) response_top: Cell<usize>,
    /// Masks what the tab shows; the run configuration's.
    pub(crate) redactor: Redactor,
    /// The suites `S` can save to, by name, and their files: those loaded
    /// from one Rhai, JavaScript or Gherkin file.
    pub(crate) targets: Vec<(String, PathBuf)>,
    /// The suite `S` saves to, an index into `targets`.
    pub(crate) target: usize,
}

impl CallTab {
    /// Takes the services and actors of `cfg` and the operations of the
    /// contracts of `suites`, at the start and after every reload. The form
    /// and the history stay.
    pub(crate) fn load(&mut self, suites: &[Suite], cfg: &RunConfig) {
        let mut ops: Vec<Op> = vec![];
        for c in suites.iter().flat_map(|s| &s.contracts) {
            if ops.iter().any(|o| o.contract == c.name) {
                continue;
            }

            let service = c.service.clone().unwrap_or_else(|| c.name.clone());
            ops.extend(c.pinned.operations.values().map(|o| Op {
                contract: c.name.clone(),
                id: o.id.clone(),
                method: o.method.clone(),
                path: format!("{}{}", c.pinned.server_path, o.path),
                service: service.clone(),
            }));
        }

        self.choices = Choices {
            services: cfg.services.keys().cloned().collect(),
            actors: (cfg.actors.iter())
                .map(|(n, a)| (n.clone(), a.service.clone()))
                .collect(),
            ops,
        };
        self.redactor = cfg.redactor.clone();
        if !self.choices.services.contains(&self.form.service) {
            self.form.service = self.choices.services.first().cloned().unwrap_or_default();
        }

        if self.form.method.is_empty() {
            self.form.method = "GET".into();
            self.form.path = "/".into();
        }
    }

    /// The rows of the form, in order.
    pub(crate) fn fields(&self) -> Vec<Field> {
        let mut f = vec![
            Field::Service,
            Field::Actor,
            Field::Operation,
            Field::Method,
            Field::Path,
            Field::Query,
        ];
        f.extend((0..=self.form.headers.len()).map(Field::Header));
        f.push(Field::Body);
        f.push(Field::SaveTo);
        f
    }

    /// Takes the suites `S` can save to from `files`, the file of each
    /// suite by name; the chosen one stays if it still can.
    pub(crate) fn save_targets(&mut self, files: &HashMap<String, PathBuf>) {
        let chosen = self.targets.get(self.target).map(|(n, _)| n.clone());
        let ok = files.iter().filter(|(_, p)| step::Lang::of(p).is_some());
        self.targets = ok.map(|(n, p)| (n.clone(), p.clone())).collect();
        self.targets.sort();
        let at = chosen.and_then(|c| self.targets.iter().position(|(n, _)| *n == c));
        self.target = at.unwrap_or(0);
    }

    /// The selected row.
    pub(crate) fn field(&self) -> Field {
        let fields = self.fields();
        fields[self.row.min(fields.len() - 1)]
    }

    /// The actors the service may use: those bound to it or to none.
    fn actors(&self) -> Vec<Option<String>> {
        let ok = |s: &Option<String>| s.as_ref().is_none_or(|s| *s == self.form.service);
        let named = self.choices.actors.iter().filter(|(_, s)| ok(s));
        std::iter::once(None)
            .chain(named.map(|(n, _)| Some(n.clone())))
            .collect()
    }

    /// The operations sent to the service.
    fn ops(&self) -> Vec<Option<&Op>> {
        let ops = self.choices.ops.iter();
        std::iter::once(None)
            .chain(ops.filter(|o| o.service == self.form.service).map(Some))
            .collect()
    }

    /// Moves the choice in the selected row by `by`; a new service drops
    /// an actor and an operation it doesn't offer, and an operation fills
    /// in its method and path.
    fn choose(&mut self, by: isize) {
        let next = |at: Option<usize>, len: usize| {
            let at = at.map_or(0, |a| a.cast_signed() + by);
            at.rem_euclid(len.max(1).cast_signed()).cast_unsigned()
        };
        match self.field() {
            Field::Service => {
                let all = &self.choices.services;
                let at = all.iter().position(|s| *s == self.form.service);
                if let Some(s) = all.get(next(at, all.len())) {
                    self.form.service.clone_from(s);
                }

                if !self.actors().contains(&self.form.actor) {
                    self.form.actor = None;
                }

                self.form.op = None;
            }
            Field::Actor => {
                let all = self.actors();
                let at = all.iter().position(|a| *a == self.form.actor);
                self.form.actor.clone_from(&all[next(at, all.len())]);
            }
            Field::Operation => {
                let all = self.ops();
                let key = |o: Option<&Op>| o.map(|o| (o.contract.clone(), o.id.clone()));
                let at = all.iter().position(|o| key(*o) == self.form.op);
                let op = all[next(at, all.len())].cloned();
                self.form.op = key(op.as_ref());
                if let Some(op) = op {
                    self.form.method = op.method;
                    self.form.path = op.path;
                }
            }
            Field::SaveTo => self.target = next(Some(self.target), self.targets.len()),
            _ => {}
        }
    }

    /// The text of the selected row, if it is typed into.
    fn text(&mut self) -> Option<&mut String> {
        Some(match self.field() {
            Field::Method => &mut self.form.method,
            Field::Path => &mut self.form.path,
            Field::Query => &mut self.form.query,
            Field::Header(n) => {
                if n == self.form.headers.len() {
                    self.form.headers.push(String::new());
                }
                &mut self.form.headers[n]
            }
            _ => return None,
        })
    }

    /// Ends typing: `keep` keeps the text, else the text before comes
    /// back. A header left empty goes.
    fn end_typing(&mut self, keep: bool) {
        let Some(before) = self.typing.take() else {
            return;
        };
        if !keep && let Some(text) = self.text() {
            *text = before;
        }

        self.form.headers.retain(|h| !h.trim().is_empty());
    }

    /// Stops the call in flight, if any; it goes nowhere.
    pub(crate) fn cancel(&mut self) {
        self.sending = None;
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }

    /// The task of the call in flight ended: with its outcome, or with a
    /// panic, whose message may quote what was sent and is not shown.
    pub(crate) fn ended(&mut self, task: Result<Outcome, JoinError>) {
        self.task = None;
        self.received(task.unwrap_or_else(|_| Err("the call panicked".into())));
    }

    /// The call in flight ended with `outcome`: it goes to the history and
    /// shows.
    pub(crate) fn received(&mut self, outcome: Outcome) {
        let Some((_, label, form)) = self.sending.take() else {
            return;
        };
        if self.history.len() == HISTORY {
            self.history.remove(0);
        }

        self.history.push(Entry {
            label,
            form,
            outcome,
        });
        self.shown = Some(self.history.len() - 1);
        self.history_row = 0;
        self.folds = Folds::default();
        self.response_top.set(0);
    }

    /// Header row `text` as shown: a credential by its name
    /// (`Authorization`, `Cookie`, `X-Api-Key`, …) hidden, also while it
    /// is typed, and the rest masked.
    pub(crate) fn shown_header(&self, text: &str) -> String {
        let shown = match text.split_once(':') {
            Some((k, v)) if is_sensitive(k.trim()) && !v.trim().is_empty() => {
                format!("{k}: {}", hide(k.trim(), v.trim()))
            }
            _ => text.to_string(),
        };
        self.redactor.redact(&shown)
    }

    /// A query (`a=1&token=x`) as shown: the values of credentials by
    /// their name hidden, and the rest masked.
    pub(crate) fn shown_query(&self, query: &str) -> String {
        // Judged by the key as sent, decoded: `access%5Ftoken` is `access_token`.
        let decoded = |k: &str| path_query(&format!("/?{k}=")).pop().map(|(k, _)| k);
        let pairs = query.split('&').map(|pair| match pair.split_once('=') {
            Some((k, _)) if decoded(k).is_some_and(|k| is_sensitive(&k)) => format!("{k}=***"),
            _ => pair.to_string(),
        });
        self.redactor.redact(&pairs.collect::<Vec<_>>().join("&"))
    }

    /// A path as shown: its inline query as [`CallTab::shown_query`] does.
    pub(crate) fn shown_path(&self, path: &str) -> String {
        match path.split_once('?') {
            Some((p, q)) => format!("{}?{}", self.redactor.redact(p), self.shown_query(q)),
            None => self.redactor.redact(path),
        }
    }

    /// The rows of the shown response's body tree.
    pub(crate) fn rows(&self) -> Vec<json_tree::Row> {
        match self.shown.and_then(|i| self.history.get(i)) {
            Some(Entry {
                outcome: Ok(sent), ..
            }) => json_tree::rows(&sent.body, &self.folds.folded),
            _ => vec![],
        }
    }
}

impl App {
    /// A key on the Call tab; `None` leaves it to the keys every tab
    /// shares. While a row is typed into, it takes every key.
    pub(crate) fn call_key(&mut self, key: KeyEvent) -> Option<Action> {
        if self.call.typing.is_some() {
            self.call_typing(key);
            return Some(Action::None);
        }

        match (key.code, self.call.pane) {
            (KeyCode::Tab, p) => self.call.pane = cycle(p, 1),
            (KeyCode::BackTab, p) => self.call.pane = cycle(p, 2),
            (KeyCode::Char('s'), _) => return Some(self.send()),
            (KeyCode::Char('S'), _) => self.save_step(),
            (KeyCode::Esc, _) if self.call.sending.is_some() => {
                self.call.cancel();
                self.notice = Some("call cancelled".into());
            }
            (_, Pane::Form) => return self.form_key(key),
            (_, Pane::Response) => return self.response_key(key),
            (_, Pane::History) => return self.history_key(key),
        }

        Some(Action::None)
    }

    /// A key in the form.
    fn form_key(&mut self, key: KeyEvent) -> Option<Action> {
        let call = &mut self.call;
        let last = call.fields().len() - 1;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => call.row = call.row.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => call.row = (call.row + 1).min(last),
            KeyCode::Left | KeyCode::Char('h') => call.choose(-1),
            KeyCode::Right | KeyCode::Char('l') => call.choose(1),
            KeyCode::Enter if call.field() == Field::Body => return Some(Action::EditBody),
            KeyCode::Enter => match call.text() {
                Some(text) => call.typing = Some(text.clone()),
                None => call.choose(1),
            },
            _ => return None,
        }

        Some(Action::None)
    }

    /// A key while a row is typed into: text, Backspace, Enter keeps it,
    /// Esc brings back the text before.
    fn call_typing(&mut self, key: KeyEvent) {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter => self.call.end_typing(true),
            KeyCode::Esc => self.call.end_typing(false),
            KeyCode::Backspace => {
                self.call.text().map(String::pop);
            }
            KeyCode::Char(c) if plain => {
                if let Some(t) = self.call.text() {
                    t.push(c);
                }
            }
            _ => {}
        }
    }

    /// A key in the response: move, fold and unfold the body tree.
    fn response_key(&mut self, key: KeyEvent) -> Option<Action> {
        let rows = self.call.rows();
        let folds = &mut self.call.folds;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => folds.step(-1, rows.len()),
            KeyCode::Down | KeyCode::Char('j') => folds.step(1, rows.len()),
            KeyCode::PageUp => folds.step(-10, rows.len()),
            KeyCode::PageDown => folds.step(10, rows.len()),
            KeyCode::Left | KeyCode::Char('h') => folds.fold(&rows, Some(true)),
            KeyCode::Right | KeyCode::Char('l') => folds.fold(&rows, Some(false)),
            KeyCode::Enter => folds.fold(&rows, None),
            _ => return None,
        }

        Some(Action::None)
    }

    /// A key in the history: move, and `Enter` brings a call back into the
    /// form and shows its response.
    fn history_key(&mut self, key: KeyEvent) -> Option<Action> {
        let call = &mut self.call;
        let last = call.history.len().saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                call.history_row = call.history_row.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                call.history_row = (call.history_row + 1).min(last);
            }
            KeyCode::Enter if !call.history.is_empty() => {
                let at = last - call.history_row.min(last);
                call.form = call.history[at].form.clone();
                call.shown = Some(at);
                call.folds = Folds::default();
                call.response_top.set(0);
            }
            _ => return None,
        }

        Some(Action::None)
    }

    /// `s`: sends the form's request, unless one is in flight or the form
    /// is incomplete.
    fn send(&mut self) -> Action {
        if self.call.sending.is_some() {
            self.notice = Some("a call is in progress; Esc cancels it".into());
            return Action::None;
        }

        match self.call.form.request() {
            Ok(req) => {
                let method = self.call.redactor.redact(&req.method);
                let label = format!("{method} {}", self.call.shown_path(&req.path));
                let form = self.call.form.clone();
                self.call.sending = Some((Instant::now(), label, form));
                self.notice = None;
                Action::Send(Box::new(req))
            }
            Err(e) => {
                self.notice = Some(self.call.redactor.redact(&e));
                Action::None
            }
        }
    }
}

impl App {
    /// `S`: writes the shown call into the chosen suite's file, as a test
    /// with the call as its step, expecting the status it got.
    fn save_step(&mut self) {
        let call = &self.call;
        let shown = call.shown.and_then(|i| call.history.get(i));
        let said = match (call.targets.get(call.target), shown) {
            (None, _) => {
                "nothing to save to: no suite comes from one .rhai, .js or .feature file".into()
            }
            (
                _,
                None
                | Some(Entry {
                    outcome: Err(_), ..
                }),
            ) => "nothing to save: send a call that gets a response first".into(),
            (
                Some((suite, path)),
                Some(Entry {
                    form,
                    outcome: Ok(sent),
                    ..
                }),
            ) => {
                let saved = (form.request()).and_then(|req| {
                    let bound = call.choices.actors.iter().any(|(n, s)| {
                        Some(n) == req.actor.as_ref() && s.as_ref() == Some(&req.service)
                    });
                    step::save(path, suite, &req, sent.status, bound, &call.redactor)
                        .map_err(|e| format!("{e:#}"))
                });
                match saved {
                    Ok(name) => format!(
                        "saved as test '{name}' of suite {suite} in {}",
                        path.display()
                    ),
                    Err(e) => e,
                }
            }
        };
        self.notice = Some(self.call.redactor.redact(&said));
    }
}

/// The pane `by` steps after `p`, round.
fn cycle(p: Pane, by: usize) -> Pane {
    let all = [Pane::Form, Pane::Response, Pane::History];
    let at = all.iter().position(|x| *x == p).unwrap_or(0);
    all[(at + by) % all.len()]
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use apitest::auth::Auth;
    use apitest::runner::Selection;
    use ratatui::crossterm::event::KeyEvent;

    use super::*;
    use crate::tui::app::Tab;
    use crate::tui::app::tests::key;

    /// An app on the Call tab of services `hub` and `mail`, actors `admin`
    /// on `hub` and `any` on none, and contract `hub` with `GET /a` and
    /// `GET /b`.
    fn app() -> App {
        let doc = crate::tui::contracts::tests::spec("1.0.0", &["a", "b"]);
        let spec = apitest::contract::Spec::from_value(&doc, String::new()).unwrap();
        let suite = Suite::new("s").contract(apitest::Contract::from_spec("hub", spec));
        let mut cfg = RunConfig::default()
            .service("hub", "http://127.0.0.1:1")
            .service("mail", "http://127.0.0.1:2")
            .actor("admin", "hub", Auth::bearer("t"));
        cfg.actors.insert(
            "any".into(),
            apitest::auth::ActorConfig {
                service: None,
                auth: Auth::None,
                headers: std::collections::BTreeMap::default(),
                user_agent: None,
                ensure: None,
            },
        );
        let mut app = App::new(Selection::All, HashMap::new());
        app.call.load(&[suite], &cfg);
        app.on_key(key('2'));
        app
    }

    /// Presses `keys` in order.
    fn press(app: &mut App, keys: &[KeyEvent]) {
        for k in keys {
            app.on_key(*k);
        }
    }

    /// Types `text` into the selected row and keeps it.
    fn typed(app: &mut App, text: &str) {
        app.on_key(KeyEvent::from(KeyCode::Enter));
        for c in text.chars() {
            app.on_key(key(c));
        }
        app.on_key(KeyEvent::from(KeyCode::Enter));
    }

    #[test]
    fn choices_follow_the_service() {
        let mut app = app();
        assert_eq!(app.screen, Tab::Call);
        assert_eq!(app.call.form.service, "hub");
        let (down, right, left) = (key('j'), key('l'), key('h'));

        press(&mut app, &[down, right, right]);
        assert_eq!(app.call.form.actor.as_deref(), Some("any"));
        press(&mut app, &[down, left]);
        assert_eq!(app.call.form.op, Some(("hub".into(), "b".into())));
        assert_eq!(
            (app.call.form.method.as_str(), app.call.form.path.as_str()),
            ("GET", "/b")
        );

        // `mail` offers only the unbound actor and no operation.
        press(&mut app, &[key('k'), key('k'), right]);
        assert_eq!(app.call.form.service, "mail");
        assert_eq!(
            (app.call.form.actor.as_deref(), &app.call.form.op),
            (Some("any"), &None)
        );
        press(&mut app, &[down, right]);
        assert_eq!(app.call.form.actor, None);
        press(&mut app, &[down, right]);
        assert_eq!(app.call.form.op, None);
    }

    #[test]
    fn rows_are_typed_and_undone() {
        let mut app = app();
        press(&mut app, &[key('j'), key('j'), key('j'), key('j')]);
        assert_eq!(app.call.field(), Field::Path);
        typed(&mut app, "x?a=1");
        assert_eq!(app.call.form.path, "/x?a=1");

        // While typing, `a` and `q` are text, Backspace takes one back and
        // Esc brings back the text before.
        press(
            &mut app,
            &[KeyEvent::from(KeyCode::Enter), key('a'), key('q')],
        );
        assert_eq!(app.call.form.path, "/x?a=1aq");
        assert!(!app.done() && !app.run.running());
        press(
            &mut app,
            &[
                KeyEvent::from(KeyCode::Backspace),
                KeyEvent::from(KeyCode::Esc),
            ],
        );
        assert_eq!(app.call.form.path, "/x?a=1");

        // A header row: an empty one goes, an `Esc` on a new one adds none.
        press(&mut app, &[key('j'), key('j')]);
        assert_eq!(app.call.field(), Field::Header(0));
        typed(&mut app, "X-A: 1");
        typed(&mut app, "");
        assert_eq!(app.call.form.headers, ["X-A: 1"]);
        press(
            &mut app,
            &[key('j'), KeyEvent::from(KeyCode::Enter), key('z')],
        );
        app.on_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.call.form.headers, ["X-A: 1"]);
        app.on_key(KeyEvent::from(KeyCode::Up));
        app.on_key(KeyEvent::from(KeyCode::Enter));
        for _ in 0..6 {
            app.on_key(KeyEvent::from(KeyCode::Backspace));
        }
        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.call.form.headers, Vec::<String>::new());

        // The body goes to the editor.
        press(&mut app, &[key('j')]);
        assert_eq!(app.call.field(), Field::Body);
        assert_eq!(app.on_key(KeyEvent::from(KeyCode::Enter)), Action::EditBody);
    }

    #[test]
    fn the_form_becomes_a_request_or_says_why_not() {
        let mut app = app();
        app.call.form.method = " post ".into();
        app.call.form.query = "q=a%20b&page=2".into();
        app.call.form.headers = vec!["X-A: 1".into()];
        let Action::Send(req) = app.on_key(key('s')) else {
            panic!("not sent")
        };
        assert_eq!(req.method, "POST");
        assert_eq!(
            req.query,
            [("q".into(), "a b".into()), ("page".into(), "2".into())]
        );
        assert_eq!(req.headers, [("X-A".into(), "1".into())]);
        assert_eq!(app.on_key(key('s')), Action::None);
        assert_eq!(
            app.notice.as_deref(),
            Some("a call is in progress; Esc cancels it")
        );
        assert_eq!(app.on_key(KeyEvent::from(KeyCode::Esc)), Action::None);
        app.call.received(Err("late".into()));
        assert!(app.call.history.is_empty());

        app.call.form.headers = vec!["nope".into()];
        assert_eq!(app.on_key(key('s')), Action::None);
        assert_eq!(app.notice.as_deref(), Some("expected 'Name: value'"));
        app.call.form.service.clear();
        assert!(app.call.form.request().unwrap_err().contains("`services:`"));
    }

    #[test]
    fn credentials_never_show_in_the_form() {
        let mut app = app();
        app.call.redactor.secret("reg-istered");
        let call = &app.call;
        assert_eq!(
            call.shown_header("Authorization: Bearer abc"),
            "Authorization: Bearer ***"
        );
        assert_eq!(call.shown_header("Cookie: sid=1; b=2"), "Cookie: ***");
        assert_eq!(call.shown_header("X-Api-Key"), "X-Api-Key");
        assert_eq!(call.shown_header("X-Note: reg-istered"), "X-Note: ***");
        assert_eq!(
            call.shown_query("a=1&access_token=x&b"),
            "a=1&access_token=***&b"
        );
        assert_eq!(
            call.shown_path("/p/reg-istered?token=t"),
            "/p/***?token=***"
        );
        assert_eq!(call.shown_path("/p"), "/p");

        app.call.form.headers = vec!["Authorization: Bearer abc".into()];
        let shown = crate::tui::ui::tests::screen(&app, Instant::now(), 100, 20);
        assert!(
            shown.contains("Authorization: Bearer ***") && !shown.contains("abc"),
            "{shown}"
        );
    }

    #[test]
    fn the_history_brings_calls_back() {
        let mut app = app();
        for (path, status) in [("/one", 200), ("/two?token=t0k", 404)] {
            app.call.form.path = path.into();
            app.on_key(key('s'));
            let sent = send::Sent {
                status,
                ms: 3.0,
                lines: vec![],
                body: serde_json::json!({ "n": 1 }),
                validation: None,
            };
            app.call.received(Ok(sent));
        }
        app.call.form.path = "/three".into();
        assert_eq!(app.call.rows().len(), 2);

        press(
            &mut app,
            &[KeyEvent::from(KeyCode::BackTab), key('j'), key('j')],
        );
        assert_eq!(app.call.pane, Pane::History);
        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(
            (app.call.shown, app.call.form.path.as_str()),
            (Some(0), "/one")
        );
        let shown = crate::tui::ui::tests::screen(&app, Instant::now(), 100, 20);
        assert!(shown.contains("•200") && shown.contains(" 404 "), "{shown}");
        assert!(
            shown.contains("/two?token=***") && !shown.contains("t0k"),
            "{shown}"
        );

        // The response pane folds the body.
        press(
            &mut app,
            &[KeyEvent::from(KeyCode::Tab), KeyEvent::from(KeyCode::Tab)],
        );
        press(&mut app, &[key('j'), key('k'), key('h')]);
        assert_eq!(app.call.rows().len(), 1);
        press(&mut app, &[key('l')]);
        assert_eq!(app.call.rows().len(), 2);
        press(
            &mut app,
            &[
                KeyEvent::from(KeyCode::Enter),
                KeyEvent::from(KeyCode::PageDown),
            ],
        );
        assert_eq!(app.call.rows().len(), 1);
        app.on_key(KeyEvent::from(KeyCode::PageUp));
        assert_eq!(app.call.folds.cursor, 0);
    }

    /// `S` says why it saves nothing: no suite file to save to comes
    /// first, then no response to save.
    #[test]
    fn s_says_why_it_saves_nothing() {
        let mut app = app();
        app.on_key(key('S'));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("nothing to save to:")
        );
        let files = [("r".to_string(), PathBuf::from("r.rhai"))].into();
        app.call.save_targets(&files);
        app.on_key(key('S'));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("nothing to save: send")
        );
        app.on_key(key('s'));
        app.call.received(Err("down".into()));
        app.on_key(key('S'));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("nothing to save: send")
        );
    }

    #[test]
    fn the_history_keeps_the_latest_calls() {
        let mut app = app();
        for _ in 0..=HISTORY {
            app.on_key(key('s'));
            app.call.received(Err("down".into()));
        }
        assert_eq!(app.call.history.len(), HISTORY);
        let shown = crate::tui::ui::tests::screen(&app, Instant::now(), 100, 20);
        assert!(shown.contains("down") && shown.contains("error"), "{shown}");
    }

    /// A refused request comes back as a masked error, before anything is
    /// sent.
    #[tokio::test]
    async fn refusals_are_errors() {
        let cfg = RunConfig::default().service("hub", "http://127.0.0.1:1");
        cfg.redactor.secret("sec-ret-path");
        let req = |path: &str, service: &str| send::Request {
            service: service.into(),
            method: "GET".into(),
            path: path.into(),
            ..send::Request::default()
        };
        let e = send::send(cfg.clone(), vec![], req("nope/sec-ret-path", "hub")).await;
        let e = e.unwrap_err();
        assert!(
            e.contains("must start with '/'") && !e.contains("sec-ret"),
            "{e}"
        );
        let e = send::send(cfg.clone(), vec![], req("/", "mail")).await;
        assert!(e.unwrap_err().contains("unknown service 'mail'"));
        let bad = send::Request {
            body: "{".into(),
            ..req("/", "hub")
        };
        let e = send::send(cfg, vec![], bad).await;
        assert!(e.unwrap_err().contains("not valid JSON"));
    }
}
