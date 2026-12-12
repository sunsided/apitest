//! The Env tab's state: every variable the configuration uses, where its
//! value comes from, and the result of the variable check that gates runs.

use apitest::redact::{MASK, is_secret_name};
use apitest::runner::{RunConfig, UNTRUSTED_COMMAND, VarSource};

/// What a variable's value is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    /// Set and not empty.
    Set,
    /// Set, but empty.
    Empty,
    /// Not set by any source.
    Missing,
    /// Its `vars:` command was not run: the person has not trusted it.
    Untrusted,
    /// The environment has it, but not as valid UTF-8.
    Unreadable,
}

/// One variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Var {
    /// Its name.
    pub(crate) name: String,
    /// Its value, `***` for a secret; empty unless set.
    pub(crate) value: String,
    /// Where the value comes from, then the sources it hides.
    pub(crate) sources: Vec<String>,
    /// What the value is.
    pub(crate) state: State,
}

/// The Env tab.
#[derive(Debug, Default)]
pub(crate) struct EnvTab {
    /// Every variable the configuration uses, by name.
    pub(crate) vars: Vec<Var>,
    /// The variable check's error, redacted; `None` while it passes. Runs
    /// don't start until it does.
    pub(crate) problem: Option<String>,
    /// The first row shown.
    pub(crate) scroll: u16,
}

impl EnvTab {
    /// Checks the variables of `cfg`, which registers the values of secret
    /// fields with its redactor, then lists them.
    pub(crate) fn check(cfg: &RunConfig) -> Self {
        let problem = cfg.check_variables().err();
        let vars = cfg.used_vars().into_iter();
        Self {
            vars: vars.map(|(name, secret)| var(cfg, name, secret)).collect(),
            problem: problem.map(|e| cfg.redactor.redact(&format!("{e:#}"))),
            scroll: 0,
        }
    }

    /// How many lines the tab has, before wrapping: the problem's, a hint
    /// and a blank line, then a line per variable.
    pub(crate) fn rows(&self) -> u16 {
        let problem = self.problem.as_ref().map_or(0, |p| p.lines().count() + 2);
        u16::try_from(problem + self.vars.len().max(1)).unwrap_or(u16::MAX)
    }
}

/// Variable `name` of `cfg`; `secret` when a secret field uses it.
fn var(cfg: &RunConfig, name: String, secret: bool) -> Var {
    let mut sources: Vec<String> = cfg.var_sources(&name).iter().map(shown).collect();
    let (value, state) = match cfg.lookup_source(&name) {
        Ok(Some((v, _))) if v.is_empty() => (v, State::Empty),
        Ok(Some((v, _))) => {
            let masked = secret || is_secret_name(&name) || cfg.redactor.redact(&v) != v;
            let v = if masked { MASK.to_string() } else { v };
            (v, State::Set)
        }
        Ok(None)
            if cfg.skipped_commands.get(&name).map(String::as_str) == Some(UNTRUSTED_COMMAND) =>
        {
            (String::new(), State::Untrusted)
        }
        Ok(None) => (String::new(), State::Missing),
        Err(_) => (String::new(), State::Unreadable),
    };
    if matches!(state, State::Missing | State::Untrusted) {
        sources.clear();
    }

    Var {
        name,
        value,
        sources,
        state,
    }
}

/// `source` as the tab shows it: a `.env` file relative to the current
/// directory where it is below it.
fn shown(source: &VarSource) -> String {
    let VarSource::EnvFile(Some(path)) = source else {
        return source.to_string();
    };

    let cwd = std::env::current_dir().unwrap_or_default();
    path.strip_prefix(&cwd)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use apitest::auth::Auth;

    use super::*;

    /// Secrets are masked, whether a secret field uses them, their name says
    /// so or the redactor knows the value, even when too short to register;
    /// missing and empty ones are marked, and hidden sources listed.
    #[test]
    fn lists_masks_and_marks_variables() {
        let cfg = RunConfig::default()
            .actor("a", "svc", Auth::basic("${USER_APITEST}", "${PW_APITEST}"))
            .actor("b", "svc", Auth::bearer("${NOPE_APITEST}"))
            .var("PW_APITEST", "pw")
            .var("USER_APITEST", "demo")
            .var_default("USER_APITEST", "nobody")
            .var("EMPTY_APITEST", "")
            .var("API_TOKEN_APITEST", "plain")
            .var("ID_APITEST", "cust-42")
            .redact_pattern("cust-[0-9]+")
            .unwrap();
        let tab = EnvTab::check(&cfg);
        let problem = tab.problem.as_deref().unwrap();
        assert!(problem.contains("NOPE_APITEST"), "{problem}");

        let row = |n: &str| tab.vars.iter().find(|v| v.name == n).unwrap().clone();
        assert_eq!(row("PW_APITEST").value, MASK);
        assert_eq!(row("API_TOKEN_APITEST").value, MASK);
        assert_eq!(row("ID_APITEST").value, MASK);
        let user = row("USER_APITEST");
        assert_eq!((user.value.as_str(), user.state), ("demo", State::Set));
        assert_eq!(user.sources, ["--var", "vars:"]);
        assert_eq!(row("EMPTY_APITEST").state, State::Empty);
        let nope = row("NOPE_APITEST");
        assert_eq!((nope.state, nope.sources.len()), (State::Missing, 0));
    }

    /// A `.env` file below the current directory is shown relative to it.
    #[test]
    fn env_files_relative_to_the_current_directory() {
        let cwd = std::env::current_dir().unwrap();
        let below = VarSource::EnvFile(Some(cwd.join("conf/.env")));
        assert_eq!(shown(&below), Path::new("conf/.env").display().to_string());
        assert_eq!(shown(&VarSource::Env), "environment");
    }

    /// A trusted command's value, as `apitest tui` resolves it into
    /// `command_vars`, shows masked with its source, whatever its name.
    #[test]
    fn command_values_are_masked_with_their_source() {
        let mut cfg = RunConfig::default();
        cfg.command_vars.insert("PLAIN_NAME".into(), "ab".into());
        let tab = EnvTab::check(&cfg);
        let v = tab.vars.iter().find(|v| v.name == "PLAIN_NAME").unwrap();
        assert_eq!(v.value, MASK);
        assert_eq!(v.state, State::Set);
        assert_eq!(v.sources, ["vars: command"]);
    }
}
