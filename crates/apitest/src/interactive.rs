//! Whether a run may pause for a person (human-in-the-loop tests).
//!
//! One [`InteractivePolicy`] holds for a whole run. [`InteractivePolicy::resolve`]
//! picks it from, first match wins: the command-line flag, `APITEST_INTERACTIVE`,
//! `interactive:` in `apitest.nova`, then detection (a terminal, no CI, no
//! coding agent).

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// The environment variable that selects the policy (`ask`, `skip`, `fail`).
pub const ENV_VAR: &str = "APITEST_INTERACTIVE";

/// Variables whose truthy value marks a CI run.
const CI_VARS: [&str; 6] = [
    "CI",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "BUILDKITE",
    "JENKINS_URL",
    "TF_BUILD",
];

/// Variable whose truthy value marks a run started by a coding agent.
const AGENT_VAR: &str = "APITEST_AGENT";

/// What a run does with tests that need a person.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractivePolicy {
    /// Pause and ask the person at the terminal.
    Ask,
    /// Skip interactive tests, visibly. Never blocks.
    #[default]
    Skip,
    /// Fail interactive tests, for runs that must prove full coverage.
    Fail,
}

impl std::str::FromStr for InteractivePolicy {
    type Err = anyhow::Error;

    /// Parses `ask`, `skip` or `fail`, ignoring case and surrounding blanks.
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "skip" => Ok(Self::Skip),
            "fail" => Ok(Self::Fail),
            other => bail!("unknown interactive policy '{other}', expected ask, skip or fail"),
        }
    }
}

impl std::fmt::Display for InteractivePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Ask => "ask",
            Self::Skip => "skip",
            Self::Fail => "fail",
        })
    }
}

impl InteractivePolicy {
    /// Picks the policy, first match wins: `flag` (a forced `Ask` needs a
    /// terminal), `env` (the value of [`ENV_VAR`]; empty counts as unset),
    /// `config`, then detection: `Ask` only if `terminal` (stdin and stderr
    /// are terminals) and `var` reports no CI and no coding agent.
    ///
    /// Pure: `var` looks up environment variables, so tests pass a map.
    ///
    /// # Errors
    ///
    /// Fails when `flag` is `Ask` without a terminal, or `env` is not
    /// `ask`, `skip` or `fail`.
    pub fn resolve(
        flag: Option<Self>,
        env: Option<&str>,
        config: Option<Self>,
        terminal: bool,
        var: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        if let Some(policy) = flag {
            if policy == Self::Ask && !terminal {
                bail!(
                    "forcing interactive mode (`--interactive`) needs a terminal on stdin and stderr"
                );
            }
            return Ok(policy);
        }

        if let Some(value) = env.filter(|v| !v.trim().is_empty()) {
            return value.parse().map_err(|e| anyhow::anyhow!("{ENV_VAR}: {e}"));
        }

        if let Some(policy) = config {
            return Ok(policy);
        }

        let truthy = |name: &str| var(name).is_some_and(|v| is_truthy(&v));
        let unattended = CI_VARS.iter().any(|n| truthy(n)) || under_agent(&var);
        Ok(if terminal && !unattended {
            Self::Ask
        } else {
            Self::Skip
        })
    }

    /// [`InteractivePolicy::resolve`] against the real process: its
    /// environment, and whether stdin and stderr are terminals.
    ///
    /// # Errors
    ///
    /// As [`InteractivePolicy::resolve`].
    pub fn from_process(flag: Option<Self>, config: Option<Self>) -> Result<Self> {
        use std::io::IsTerminal as _;

        let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        // Set but not UTF-8 is a bad value, not an unset one.
        let env = match std::env::var(ENV_VAR) {
            Ok(v) => Some(v),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                bail!("{ENV_VAR} is not valid UTF-8, expected ask, skip or fail")
            }
        };
        Self::resolve(flag, env.as_deref(), config, terminal, |n| {
            std::env::var(n).ok()
        })
    }
}

/// Whether a coding agent runs this process: `APITEST_AGENT` is on (set,
/// not empty, not `0` or `false`). `var` looks up environment variables.
#[must_use]
pub fn under_agent(var: impl Fn(&str) -> Option<String>) -> bool {
    var(AGENT_VAR).is_some_and(|v| is_truthy(&v))
}

/// Whether a flag-like variable is on: set, not empty, not `0` or `false`.
fn is_truthy(value: &str) -> bool {
    let v = value.trim();
    !(v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false"))
}

#[cfg(test)]
mod tests {
    use super::InteractivePolicy::{Ask, Fail, Skip};
    use super::*;

    /// Resolves with `vars` as the whole environment.
    fn resolve(
        flag: Option<InteractivePolicy>,
        env: Option<&str>,
        config: Option<InteractivePolicy>,
        terminal: bool,
        vars: &[(&str, &str)],
    ) -> Result<InteractivePolicy> {
        InteractivePolicy::resolve(flag, env, config, terminal, |n| {
            vars.iter()
                .find(|(k, _)| *k == n)
                .map(|(_, v)| (*v).to_string())
        })
    }

    #[test]
    fn precedence() {
        let ci = [("CI", "true")];
        let rows = [
            (Some(Skip), Some("ask"), Some(Ask), true, &[][..], Skip),
            (Some(Ask), Some("skip"), Some(Fail), true, &ci[..], Ask),
            (None, Some("fail"), Some(Ask), true, &[][..], Fail),
            (None, Some("ask"), None, false, &ci[..], Ask),
            (None, Some(" "), Some(Fail), true, &[][..], Fail),
            (None, None, Some(Ask), false, &ci[..], Ask),
            (None, None, Some(Skip), true, &[][..], Skip),
            (None, None, None, true, &[][..], Ask),
            (None, None, None, false, &[][..], Skip),
            (None, None, None, true, &ci[..], Skip),
            (None, None, None, true, &[("APITEST_AGENT", "1")][..], Skip),
            (None, None, None, true, &[("APITEST_AGENT", "0")][..], Ask),
        ];
        for (i, (flag, env, config, terminal, vars, want)) in rows.into_iter().enumerate() {
            let got = resolve(flag, env, config, terminal, vars).unwrap();
            assert_eq!(got, want, "row {i}");
        }
    }

    #[test]
    fn forced_ask_needs_a_terminal() {
        let err = resolve(Some(Ask), None, None, false, &[]).unwrap_err();
        assert!(err.to_string().contains("terminal"), "{err}");
        assert_eq!(resolve(Some(Fail), None, None, false, &[]).unwrap(), Fail);
    }

    #[test]
    fn env_value_parses_or_names_the_variable() {
        assert_eq!(
            resolve(None, Some(" FAIL "), None, false, &[]).unwrap(),
            Fail
        );
        let err = resolve(None, Some("maybe"), None, true, &[]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(ENV_VAR) && msg.contains("maybe"), "{msg}");
    }

    #[test]
    fn ci_variables() {
        let detected = |name: &str, value: &str| {
            resolve(None, None, None, true, &[(name, value)]).unwrap() == Skip
        };
        for value in ["", "0", "false", "FALSE", " "] {
            assert!(!detected("CI", value), "CI={value:?}");
        }

        for value in ["true", "1", "yes"] {
            assert!(detected("CI", value), "CI={value:?}");
        }

        assert!(detected("JENKINS_URL", "http://jenkins.example.com/"));
        for name in CI_VARS {
            assert!(detected(name, "true"), "{name}");
        }
    }

    #[test]
    fn displays_as_it_parses() {
        for p in [Ask, Skip, Fail] {
            assert_eq!(p.to_string().parse::<InteractivePolicy>().unwrap(), p);
        }
    }
}
