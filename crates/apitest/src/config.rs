//! Project configuration (`apitest.nova`).
//!
//! ```text
//! base_url: http://127.0.0.1:8080
//! services:
//!   hub: http://127.0.0.1:8081
//!   app: http://127.0.0.1:8082
//! lockfile: apitest.lock.nova
//! max_parallel: 8
//! test_timeout: @duration("30s")
//! vars:                       # defaults; --var, the environment and .env files win
//!   API_USER: demo
//!   API_TOKEN:                # a command's stdout, once `apitest trust` allowed it
//!     command: ["./scripts/mint-token", "--audience", "api"]
//!     ttl: @duration("10m")
//! env_files: [.env, .env.ci]  # default: .env and .env.local, if they exist
//! redact:                     # regexes masked in logs, errors and reports
//!   - "cust-[0-9]+"
//! requires:                  # needed from outside; a missing or empty one stops the run
//!   vars: [API_TOKEN]
//!   hint: "run through `task test`, which mints the tokens"
//! suites:
//!   - suites/billing.rhai
//!   - suites/billing.js
//!   - path: suites/admin.rhai # skipped, not failed, without ADMIN_TOKEN
//!     requires: { vars: [ADMIN_TOKEN], hint: "export it from the vault" }
//! user_agent: my-api-tests/1.0
//! interactive: skip           # ask, skip or fail; the flags and APITEST_INTERACTIVE win
//! setup:                      # once per run, before the first suite
//!   - run: ./seed.sh
//!   - pause: plug in the card reader
//! teardown:                   # once after the last suite, last step first
//!   - run: ./drop.sh
//! tui:
//!   regression: { percent: 20, ms: 20 }   # when `apitest tui` flags a duration change
//! tracing:
//!   formats: [w3c, xray]
//!   scope: test
//!   test_baggage: true
//! reports:
//!   junit: target/apitest/junit.xml
//!   json: target/apitest/report.json
//!   html: target/apitest/report.html
//!   markdown: target/apitest/summary.md
//! drift:
//!   against: [live, prod]
//!   targets:
//!     prod:
//!       billing: specs/billing-prod.yaml
//!     dev:
//!       billing: https://billing.dev.example.com/openapi.json
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::runner::{Requires, RunConfig};

/// The NOVA schema of `apitest.nova` (also shipped as `schemas/apitest-config.novs`).
pub const CONFIG_SCHEMA: &str = include_str!("../schemas/apitest-config.novs");

/// The NOVA schema of `apitest.lock.nova` (also shipped as `schemas/apitest-lock.novs`).
pub const LOCK_SCHEMA: &str = include_str!("../schemas/apitest-lock.novs");

/// Parses and resolves `text` against a schema, then deserializes it. Errors list
/// every schema issue with its path (`services.hub: expected string, got int`).
pub(crate) fn from_nova<T: serde::de::DeserializeOwned>(
    text: &str,
    schema_src: &str,
    what: &str,
) -> Result<T> {
    let schema = novafile_schema::parse_schema(schema_src)
        .map_err(|e| anyhow!("built-in schema is invalid: {e}"))?;
    novafile_serde::from_str_with_schema(text, &schema).map_err(|e| {
        let issues = e
            .to_string()
            .split("; ")
            .map(|i| format!("  - {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow!("{what} does not match its schema:\n{issues}")
    })
}

/// `text` with a `@schema apitest-config@0.1.x` line replaced by the current
/// schema's, so configs written for 0.1 still load.
///
/// NOVA lets a 0.y schema read documents of the same minor only. The config
/// schema has only gained optional fields since 0.1, so every 0.1 document is
/// a valid current one.
fn as_current_schema(text: &str) -> std::borrow::Cow<'_, str> {
    let reference = |t: &'static str| t.lines().find(|l| l.starts_with("@schema "));
    let older = text
        .lines()
        .find(|l| l.trim().starts_with("@schema apitest-config@0.1."));
    match (older, reference(CONFIG_SCHEMA)) {
        (Some(line), Some(current)) => text.replacen(line, current, 1).into(),
        _ => text.into(),
    }
}

/// A `Duration` stored as a native NOVA duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NovaDuration(#[serde(with = "novafile_serde::with::duration")] pub Duration);

/// Where to write reports (`reports:`). Relative paths
/// resolve against [`ProjectConfig::root`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Reports {
    /// `JUnit` XML report path.
    pub junit: Option<PathBuf>,
    /// JSON report path.
    pub json: Option<PathBuf>,
    /// Self-contained HTML report path.
    pub html: Option<PathBuf>,
    /// Markdown summary path, for PR comments and `$GITHUB_STEP_SUMMARY`.
    pub markdown: Option<PathBuf>,
}

/// One entry of `suites:`: a suite file, or a suite file with the variables
/// its suites need. Paths are relative to [`ProjectConfig::root`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SuiteEntry {
    /// A suite file.
    Path(PathBuf),
    /// A suite file whose suites are skipped while `requires` is unmet.
    WithRequires {
        /// The suite file.
        path: PathBuf,
        /// The variables its suites need.
        #[serde(default)]
        requires: Requires,
    },
}

impl SuiteEntry {
    /// The suite file, as written.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            SuiteEntry::Path(path) | SuiteEntry::WithRequires { path, .. } => path,
        }
    }
}

/// A variable set from a command's output (`vars: { NAME: { command: [...] } }`).
/// The command runs without a shell in [`ProjectConfig::root`], and only once
/// the person trusted it; `apitest` does that, the library never runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VarCommand {
    /// Program and arguments; never empty once parsed.
    pub command: Vec<String>,
    /// How long a fetched value stays fresh. `None`: once per process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<NovaDuration>,
    /// How long the command may run. `None`: the caller's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<NovaDuration>,
}

/// One entry of `vars:`: a value, or a command that prints it.
#[derive(Deserialize)]
#[serde(untagged)]
enum VarEntry {
    /// A plain value.
    Value(String),
    /// A command whose output is the value.
    Command(VarCommand),
}

/// The plain values of `vars:`, without the commands, which
/// [`ProjectConfig::parse`] reads into [`ProjectConfig::var_commands`].
fn plain_vars<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    let all = BTreeMap::<String, VarEntry>::deserialize(d)?;
    Ok(all
        .into_iter()
        .filter_map(|(k, v)| match v {
            VarEntry::Value(v) => Some((k, v)),
            VarEntry::Command(_) => None,
        })
        .collect())
}

/// The commands of `vars:` (see [`ProjectConfig::var_commands`]).
#[derive(Default, Deserialize)]
#[serde(default)]
struct CommandVars {
    /// Every entry of `vars:`.
    vars: BTreeMap<String, VarEntry>,
}

/// What the contract drift check compares the pins against (`drift:`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Drift {
    /// Targets checked by default (`live`, names from `targets`, `all`).
    /// Empty: `live` only. `--against` on the command line replaces it.
    pub against: Vec<String>,
    /// Named comparison specs: target → contract → file path (relative to
    /// [`ProjectConfig::root`]) or `http(s)://` URL. Never uses the reserved
    /// names `live` or `all` once parsed.
    pub targets: BTreeMap<String, BTreeMap<String, String>>,
}

/// One step of `setup:` or `teardown:`: a shell command, a suite file or a
/// pause for a person. Exactly one of the three fields is set once parsed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunStep {
    /// A shell command, run in [`ProjectConfig::root`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// A suite file, relative to [`ProjectConfig::root`]; it must pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suite: Option<PathBuf>,
    /// A text shown to a person, who then continues, skips, fails or aborts
    /// (see the run's interactive policy).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause: Option<String>,
}

impl std::fmt::Display for RunStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.run, &self.suite, &self.pause) {
            (Some(command), _, _) => write!(f, "run: {command}"),
            (None, Some(file), _) => write!(f, "suite: {}", file.display()),
            (None, None, Some(text)) => write!(f, "pause: {text}"),
            (None, None, None) => f.write_str("empty step"),
        }
    }
}

/// What a run does when it finds the state of a run that was aborted before
/// its teardown (`stale:`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stale {
    /// Run the aborted run's teardown, then start.
    #[default]
    Teardown,
    /// Start as if nothing was left behind.
    Ignore,
    /// Refuse to start.
    Fail,
}

/// Settings of `apitest tui` (`tui:`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    /// When a duration counts as changed against its baseline.
    pub regression: Regression,
}

/// When `apitest tui` shows a duration as changed against its baseline
/// (`tui.regression`): only if it differs by more than `percent` **and** by
/// more than `ms`, so a 3 ms request that takes 5 ms isn't flagged. Unset
/// fields keep the defaults, 20 % and 20 ms.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Regression {
    /// The relative change, in percent of the baseline.
    pub percent: Option<u32>,
    /// The absolute change, in milliseconds.
    pub ms: Option<u32>,
}

/// The contents of `apitest.nova`. Every field is optional; unset fields keep
/// the [`RunConfig`] defaults when applied with [`ProjectConfig::apply`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    /// Base URL requests go to when no named service applies.
    pub base_url: Option<String>,
    /// Named services (`hub`, `app`, `mail`, ...) → base URL.
    pub services: BTreeMap<String, String>,
    /// Lockfile path, relative to [`ProjectConfig::root`] unless absolute.
    pub lockfile: Option<PathBuf>,
    /// Maximum number of tests running at the same time.
    pub max_parallel: Option<usize>,
    /// Time limit for one test.
    pub test_timeout: Option<NovaDuration>,
    /// Time limit for one fixture setup or teardown hook.
    pub hook_timeout: Option<NovaDuration>,
    /// Defaults for variables; `--var`, the environment and `.env` files win
    /// (see [`RunConfig::lookup`]). The commands of `vars:` are in
    /// [`ProjectConfig::var_commands`].
    #[serde(deserialize_with = "plain_vars")]
    pub vars: BTreeMap<String, String>,
    /// Variables of `vars:` whose value is a command's output, at the same
    /// level as [`ProjectConfig::vars`]. Not applied by
    /// [`ProjectConfig::apply`]: the caller runs trusted ones into
    /// [`RunConfig::command_vars`].
    #[serde(skip)]
    pub var_commands: BTreeMap<String, VarCommand>,
    /// `.env` files to read, relative to [`ProjectConfig::root`]; later files
    /// win. `None` reads [`DEFAULT_ENV_FILES`](crate::dotenv::DEFAULT_ENV_FILES)
    /// if they exist; listed files must exist.
    pub env_files: Option<Vec<PathBuf>>,
    /// Regular expressions whose matches are masked in logs, errors and reports.
    pub redact: Vec<String>,
    /// Variables the project needs from outside, checked before a run.
    pub requires: Requires,
    /// Script suite files to run, relative to [`ProjectConfig::root`].
    pub suites: Vec<SuiteEntry>,
    /// Report outputs.
    pub reports: Reports,
    /// JS runtimes per suite for functional runs (load runs use one per VU).
    pub js_workers: Option<usize>,
    /// Default `User-Agent` for the run.
    pub user_agent: Option<String>,
    /// Trace-context propagation; omitted fields keep their defaults.
    pub tracing: Option<crate::trace::TracingConfig>,
    /// Login flow per service.
    pub auth: BTreeMap<String, crate::auth::LoginFlow>,
    /// Named actors; `${VAR}` in credentials and headers is resolved from
    /// `--var`, the environment, `.env` files and `vars:`.
    pub actors: BTreeMap<String, crate::auth::ActorConfig>,
    /// Comparison specs for the contract drift check.
    pub drift: Drift,
    /// Steps run once per run before the first suite; safe to repeat.
    pub setup: Vec<RunStep>,
    /// Steps run once after the last suite, in reverse order.
    pub teardown: Vec<RunStep>,
    /// What to do about an aborted earlier run.
    pub stale: Stale,
    /// Keys response signatures are verified with, by `keyid`; `${VAR}` in a
    /// key is resolved when it is used.
    pub signing_keys: crate::signature::SigningKeys,
    /// URLs of JSON Web Key Sets whose keys verify signatures by `kid`, after
    /// `signing_keys`; `${VAR}` is resolved when they are fetched.
    pub signing_jwks: Vec<String>,
    /// Whether tests may pause for a person. Below the command-line flags and
    /// `APITEST_INTERACTIVE`, so [`ProjectConfig::apply`] leaves it alone.
    /// Callers resolve it with the higher levels, for example
    /// `run.interactive = InteractivePolicy::from_process(flag, project.interactive)?`
    /// (see [`InteractivePolicy::from_process`](crate::interactive::InteractivePolicy::from_process)).
    pub interactive: Option<crate::interactive::InteractivePolicy>,
    /// Settings of `apitest tui`.
    pub tui: TuiConfig,
    /// Directory the file was loaded from; relative paths resolve against it.
    #[serde(skip)]
    pub root: PathBuf,
}

impl ProjectConfig {
    /// Reads and parses the config file at `path` and sets
    /// [`ProjectConfig::root`] to its directory.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be read or does not match [`CONFIG_SCHEMA`].
    pub fn load(path: &Path) -> Result<ProjectConfig> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("reading {}: {e}", path.display()))?;
        let mut cfg = Self::parse(&text, &path.display().to_string())?;
        cfg.root = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(cfg)
    }

    /// Parses `apitest.nova` source text and validates it against [`CONFIG_SCHEMA`].
    /// `what` names the source in error messages. Relative paths resolve against
    /// the current directory until [`ProjectConfig::root`] is set.
    ///
    /// # Errors
    ///
    /// Fails when `text` is not valid NOVA or does not match the schema; the
    /// message lists every issue with its path. Also fails when a drift target
    /// uses a reserved name (`live`, `all`), or a `vars:` command is empty or
    /// has a control character in its name or arguments.
    pub fn parse(text: &str, what: &str) -> Result<ProjectConfig> {
        let text = as_current_schema(text);
        let mut cfg: ProjectConfig = from_nova(&text, CONFIG_SCHEMA, what)?;
        let commands: CommandVars = from_nova(&text, CONFIG_SCHEMA, what)?;
        for (name, entry) in commands.vars {
            if let VarEntry::Command(c) = entry {
                if c.command.is_empty() {
                    bail!("{what}: vars.{name}.command needs a program");
                }

                // Shown when asking for trust: nothing in it may hide or fake a line.
                if name
                    .chars()
                    .chain(c.command.concat().chars())
                    .any(char::is_control)
                {
                    bail!("{what}: vars.{name:?}: control characters are not allowed in a command");
                }

                cfg.var_commands.insert(name, c);
            }
        }

        if let Some(name) = cfg
            .drift
            .targets
            .keys()
            .find(|n| *n == crate::contract::LIVE || *n == crate::contract::ALL)
        {
            bail!("{what}: drift target name '{name}' is reserved");
        }

        for (list, steps) in [("setup", &cfg.setup), ("teardown", &cfg.teardown)] {
            if let Some(i) = steps.iter().position(|s| {
                [s.run.is_some(), s.suite.is_some(), s.pause.is_some()]
                    .iter()
                    .filter(|set| **set)
                    .count()
                    != 1
            }) {
                bail!("{what}: {list}[{i}] needs exactly one of `run`, `suite` and `pause`");
            }
        }

        Ok(cfg)
    }

    /// Looks for `apitest.nova` in `dir` and its parents and loads the
    /// nearest one. Returns `Ok(None)` when there is none up to the root.
    ///
    /// # Errors
    ///
    /// Fails when a found file cannot be loaded (see [`ProjectConfig::load`]).
    pub fn discover(dir: &Path) -> Result<Option<ProjectConfig>> {
        let mut d = Some(dir);
        while let Some(dir) = d {
            let candidate = dir.join("apitest.nova");
            if candidate.is_file() {
                return ProjectConfig::load(&candidate).map(Some);
            }
            d = dir.parent();
        }
        Ok(None)
    }

    /// Resolves `p` against [`ProjectConfig::root`]; absolute paths are
    /// returned unchanged.
    #[must_use]
    pub fn resolve(&self, p: &Path) -> PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root.join(p)
        }
    }

    /// The `.env` files this project reads, in load order (later files win):
    /// `env_files:` resolved against [`ProjectConfig::root`] (each must exist),
    /// else [`DEFAULT_ENV_FILES`](crate::dotenv::DEFAULT_ENV_FILES) next to the
    /// config (read if they exist).
    #[must_use]
    pub fn env_files(&self) -> Vec<crate::dotenv::EnvFile> {
        match &self.env_files {
            Some(files) => files
                .iter()
                .map(|f| crate::dotenv::EnvFile {
                    path: self.resolve(f),
                    required: true,
                })
                .collect(),
            None => crate::dotenv::DEFAULT_ENV_FILES
                .iter()
                .map(|f| crate::dotenv::EnvFile {
                    path: self.root.join(f),
                    required: false,
                })
                .collect(),
        }
    }

    /// Applies this config on top of `base`. Set scalar fields replace the
    /// base value; maps (`services`, `auth`, `actors`, and `vars` into
    /// [`RunConfig::var_defaults`]) are merged, with this config winning on
    /// equal keys; `signing_keys` merges the same way. Drift targets are merged per contract, and a non-empty
    /// `drift.against` replaces the base selection. `redact:` patterns are added
    /// to the base's redactor. `.env` files are not read here (see
    /// [`ProjectConfig::env_files`] and [`RunConfig::load_env_file`]), and
    /// `interactive:` is not applied, since the environment outranks it.
    ///
    /// # Errors
    ///
    /// Fails when a `redact:` pattern is not a valid regular expression.
    pub fn apply(&self, mut base: RunConfig) -> Result<RunConfig> {
        for (i, re) in self.redact.iter().enumerate() {
            base.redactor
                .pattern(re)
                .with_context(|| format!("redact[{i}] in apitest.nova"))?;
        }

        if let Some(u) = &self.base_url {
            base.base_url.clone_from(u);
        }

        if let Some(l) = &self.lockfile {
            base.lockfile = Some(self.resolve(l));
        }

        if let Some(n) = self.max_parallel {
            base.max_parallel = n;
        }

        if let Some(t) = self.test_timeout {
            base.test_timeout = t.0;
        }

        if let Some(t) = self.hook_timeout {
            base.hook_timeout = t.0;
        }

        base.var_defaults.extend(self.vars.clone());
        base.requires
            .vars
            .extend(self.requires.vars.iter().cloned());
        if self.requires.hint.is_some() {
            base.requires.hint.clone_from(&self.requires.hint);
        }

        base.services.extend(self.services.clone());

        if let Some(ua) = &self.user_agent {
            base.user_agent.clone_from(ua);
        }

        if let Some(t) = &self.tracing {
            base.tracing = t.clone();
        }

        base.auth.extend(self.auth.clone());
        base.actors.extend(self.actors.clone());
        base.signing_keys.extend(self.signing_keys.clone());
        base.signing_jwks.extend(self.signing_jwks.iter().cloned());
        self.apply_drift(&mut base);

        Ok(base)
    }

    /// The `requires:` of the `suites:` entries, by the name of each loaded
    /// suite whose file (`suite name → file`) is such an entry or lies below
    /// one; for [`RunConfig::suite_requires`]. Paths are compared canonical, so
    /// a suite file named on the command line still matches its entry.
    #[must_use]
    pub fn suite_requires<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a String, &'a PathBuf)>,
    ) -> BTreeMap<String, Requires> {
        let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let entries: Vec<(PathBuf, &Requires)> = self
            .suites
            .iter()
            .filter_map(|e| match e {
                SuiteEntry::WithRequires { path, requires } => {
                    Some((canonical(&self.resolve(path)), requires))
                }
                SuiteEntry::Path(_) => None,
            })
            .collect();
        let mut out = BTreeMap::new();
        for (name, file) in files {
            let file = canonical(file);
            if let Some((_, r)) = entries.iter().find(|(entry, _)| file.starts_with(entry)) {
                out.insert(name.clone(), (*r).clone());
            }
        }

        out
    }

    /// Merges `drift:` into `base`, resolving file specs against
    /// [`ProjectConfig::root`].
    fn apply_drift(&self, base: &mut RunConfig) {
        for (name, specs) in &self.drift.targets {
            let target = base.drift_targets.entry(name.clone()).or_default();
            for (contract, spec) in specs {
                let source = crate::contract::SpecSource::parse(spec, &self.root);
                target.specs.insert(contract.clone(), source);
            }
        }

        if !self.drift.against.is_empty() {
            base.drift_against.clone_from(&self.drift.against);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_parse() {
        novafile_schema::parse_schema(CONFIG_SCHEMA).unwrap();
        novafile_schema::parse_schema(LOCK_SCHEMA).unwrap();
    }

    #[test]
    fn demo_config_matches_schema() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/apitest.nova");
        let cfg = ProjectConfig::load(&path).unwrap();
        assert_eq!(
            cfg.test_timeout,
            Some(NovaDuration(Duration::from_secs(30)))
        );
        assert_eq!(cfg.vars["API_USER"], "demo");
    }

    #[test]
    fn tracing_and_user_agent_in_config() {
        let cfg: ProjectConfig = from_nova(
            "user_agent: my-tests/2.0\ntracing:\n  formats: [w3c, xray, datadog]\n  scope: suite\n  sampled: false\n  baggage:\n    env: ci\n",
            CONFIG_SCHEMA,
            "apitest.nova",
        )
        .unwrap();
        let run = cfg.apply(RunConfig::default()).unwrap();
        assert_eq!(run.user_agent, "my-tests/2.0");
        assert_eq!(
            run.tracing.formats,
            vec![
                crate::trace::TraceFormat::W3c,
                crate::trace::TraceFormat::Xray,
                crate::trace::TraceFormat::Datadog
            ]
        );
        assert_eq!(run.tracing.scope, crate::trace::TraceScope::Suite);
        assert!(!run.tracing.sampled && run.tracing.enabled);
        assert_eq!(run.tracing.baggage["env"], "ci");
        let off: ProjectConfig =
            from_nova("tracing:\n  enabled: false\n", CONFIG_SCHEMA, "x").unwrap();
        assert!(!off.apply(RunConfig::default()).unwrap().tracing.enabled);
        let bad = from_nova::<ProjectConfig>("tracing:\n  formats: [zipkin]\n", CONFIG_SCHEMA, "x")
            .unwrap_err()
            .to_string();
        assert!(bad.contains("tracing.formats"), "{bad}");
    }

    #[test]
    fn auth_and_actors_in_config() {
        let text = r#"
auth:
  hub:
    operation: login
    body:
      email: "{username}"
      password: "{password}"
    token: /token
actors:
  hub_admin:
    service: hub
    auth:
      type: login
      username: "${HUB_ADMIN_EMAIL}"
      password: "${HUB_ADMIN_PASSWORD}"
  reporting:
    service: reports
    auth:
      type: client_credentials
      token_url: https://idp.example.test/oauth/token
      client_id: reporting
      client_secret: "${REPORTING_SECRET}"
      scope: reports.read
  monitor:
    service: hub
    user_agent: synthetic-monitor/1.0
    auth:
      type: header
      name: X-Api-Key
      value: "${MONITOR_KEY}"
"#;
        let cfg: ProjectConfig = from_nova(text, CONFIG_SCHEMA, "apitest.nova").unwrap();
        let run = cfg.apply(RunConfig::default()).unwrap();
        assert_eq!(run.auth["hub"].body["email"], "{username}");
        assert_eq!(run.auth["hub"].token, "/token");
        assert!(
            matches!(&run.actors["hub_admin"].auth, crate::auth::Auth::Login { username, .. } if username == "${HUB_ADMIN_EMAIL}")
        );
        assert!(
            matches!(&run.actors["reporting"].auth, crate::auth::Auth::ClientCredentials(c) if c.scope.as_deref() == Some("reports.read"))
        );
        assert_eq!(
            run.actors["monitor"].user_agent.as_deref(),
            Some("synthetic-monitor/1.0")
        );
        let bad = from_nova::<ProjectConfig>(
            "actors:\n  x:\n    auth:\n      type: kerberos\n",
            CONFIG_SCHEMA,
            "x",
        )
        .unwrap_err()
        .to_string();
        assert!(bad.contains("actors.x.auth.type"), "{bad}");
    }

    #[test]
    fn ensure_on_an_actor() {
        let text = r#"
actors:
  staff:
    service: hub
    auth: { type: login, username: "${STAFF_EMAIL}", password: "${STAFF_PASSWORD}" }
    ensure:
      as: hub_admin
      method: POST
      path: /users
      json: { email: "${STAFF_EMAIL}", password: "${STAFF_PASSWORD}", roles: [staff] }
"#;
        let cfg: ProjectConfig = from_nova(text, CONFIG_SCHEMA, "apitest.nova").unwrap();
        let ensure = cfg.actors["staff"].ensure.as_ref().unwrap();
        assert_eq!(ensure.as_actor.as_deref(), Some("hub_admin"));
        assert_eq!(
            (ensure.method.as_str(), ensure.path.as_str()),
            ("POST", "/users")
        );
        assert_eq!(ensure.json.as_ref().unwrap()["roles"][0], "staff");

        let err = from_nova::<ProjectConfig>(
            "actors:\n  x:\n    ensure:\n      method: POST\n",
            CONFIG_SCHEMA,
            "x",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("path"), "{err:#}");
    }

    #[test]
    fn mfa_in_a_login_flow() {
        let text = r#"
auth:
  hub:
    path: /auth/login
    mfa:
      type: totp
      secret: "${STAFF_TOTP_SECRET}"
      path: /auth/mfa
      body: { challenge: "{challenge_id}", otp: "{code}" }
      challenge_id: /challenge/id
      token: /access_token
"#;
        let cfg: ProjectConfig = from_nova(text, CONFIG_SCHEMA, "apitest.nova").unwrap();
        let mfa = cfg.auth["hub"].mfa.as_ref().unwrap();
        assert_eq!(
            (mfa.secret.as_str(), mfa.challenge_id.as_str()),
            ("${STAFF_TOTP_SECRET}", "/challenge/id")
        );
        assert_eq!(mfa.body["otp"], "{code}");

        let missing =
            "auth:\n  hub:\n    mfa:\n      type: totp\n      secret: S\n      path: /mfa\n";
        let err = from_nova::<ProjectConfig>(missing, CONFIG_SCHEMA, "x").unwrap_err();
        assert!(format!("{err:#}").contains("challenge_id"), "{err:#}");
    }

    #[test]
    fn drift_targets_in_config() {
        let mut cfg = ProjectConfig::parse(
            "drift:\n  against: [prod, live]\n  targets:\n    prod:\n      billing: specs/billing-prod.yaml\n    dev:\n      billing: https://dev.example.test/openapi.json\n",
            "apitest.nova",
        )
        .unwrap();
        cfg.root = PathBuf::from("/proj");
        let run = cfg.apply(RunConfig::default()).unwrap();
        assert_eq!(
            run.drift_targets["prod"].specs["billing"],
            crate::contract::SpecSource::File("/proj/specs/billing-prod.yaml".into())
        );
        assert_eq!(
            run.drift_targets["dev"].specs["billing"],
            crate::contract::SpecSource::Url("https://dev.example.test/openapi.json".into())
        );
        assert_eq!(run.selected_drift_targets().unwrap(), ["prod", "live"]);

        // Config targets merge into programmatic ones per contract.
        let merged = cfg
            .apply(RunConfig::default().drift_target(
                "prod",
                crate::contract::DriftTarget::new().file("hub", "/hub.yaml"),
            ))
            .unwrap();
        assert_eq!(merged.drift_targets["prod"].specs.len(), 2);
    }

    /// A `vars:` entry is a value or a command; commands are kept apart and
    /// never become defaults, and an empty one is refused.
    #[test]
    fn vars_take_commands() {
        let cfg = ProjectConfig::parse(
            "vars:\n  A: plain\n  TOKEN:\n    command: [\"./mint\", \"--aud\", \"api\"]\n    ttl: @duration(\"10m\")\n    timeout: @duration(\"5s\")\n  B:\n    command: [echo]\n",
            "apitest.nova",
        )
        .unwrap();
        assert_eq!(cfg.vars.len(), 1);
        assert_eq!(cfg.vars["A"], "plain");
        let token = &cfg.var_commands["TOKEN"];
        assert_eq!(token.command, ["./mint", "--aud", "api"]);
        assert_eq!(token.ttl, Some(NovaDuration(Duration::from_secs(600))));
        assert_eq!(token.timeout, Some(NovaDuration(Duration::from_secs(5))));
        assert_eq!(cfg.var_commands["B"].ttl, None);

        let run = cfg.apply(RunConfig::default()).unwrap();
        assert!(!run.var_defaults.contains_key("TOKEN"));
        assert!(run.command_vars.is_empty());

        let empty = ProjectConfig::parse("vars:\n  T: { command: [] }\n", "apitest.nova");
        assert!(format!("{:#}", empty.unwrap_err()).contains("vars.T.command"));

        let escape = "vars:\n  T: { command: [\"echo\", \"\\u001b[2Jok\"] }\n";
        let e = format!(
            "{:#}",
            ProjectConfig::parse(escape, "apitest.nova").unwrap_err()
        );
        assert!(e.contains("control characters are not allowed"), "{e}");
    }

    #[test]
    fn env_files_and_redaction_in_config() {
        let mut cfg = ProjectConfig::parse(
            "vars:\n  A: default\nenv_files: [.env, .env.ci]\nredact:\n  - \"cust-[0-9]+\"\n",
            "apitest.nova",
        )
        .unwrap();
        cfg.root = PathBuf::from("/project");
        let files = cfg.env_files();
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|f| f.required));
        assert_eq!(files[1].path, PathBuf::from("/project/.env.ci"));

        let run = cfg.apply(RunConfig::default()).unwrap();
        // `vars:` are defaults, not overrides.
        assert!(run.vars.is_empty());
        assert_eq!(run.var_defaults["A"], "default");
        assert_eq!(run.redactor.redact("id cust-42"), "id ***");

        let defaults = ProjectConfig {
            root: PathBuf::from("/project"),
            ..Default::default()
        }
        .env_files();
        assert_eq!(
            defaults
                .iter()
                .map(|f| (f.path.clone(), f.required))
                .collect::<Vec<_>>(),
            [
                (PathBuf::from("/project/.env"), false),
                (PathBuf::from("/project/.env.local"), false)
            ]
        );

        let bad = ProjectConfig {
            redact: vec!["(".into()],
            ..Default::default()
        };
        let err = format!("{:#}", bad.apply(RunConfig::default()).unwrap_err());
        assert!(err.contains("redact[0]"), "{err}");
    }

    #[test]
    fn run_steps_are_one_command_or_one_suite() {
        let cfg = ProjectConfig::parse(
            "setup:\n  - run: ./seed.sh\n  - suite: suites/bootstrap.rhai\n  - pause: plug in the reader\nteardown:\n  - run: ./drop.sh\nstale: fail\n",
            "apitest.nova",
        )
        .unwrap();
        assert_eq!(cfg.setup[0].to_string(), "run: ./seed.sh");
        assert_eq!(cfg.setup[1].to_string(), "suite: suites/bootstrap.rhai");
        assert_eq!(cfg.setup[2].to_string(), "pause: plug in the reader");
        assert_eq!((cfg.teardown.len(), cfg.stale), (1, Stale::Fail));
        assert_eq!(ProjectConfig::default().stale, Stale::Teardown);
        assert_eq!(ProjectConfig::default().interactive, None);
        let cfg = ProjectConfig::parse("interactive: fail\n", "apitest.nova").unwrap();
        assert_eq!(
            cfg.interactive,
            Some(crate::interactive::InteractivePolicy::Fail)
        );

        for bad in [
            "setup:\n  - run: a\n    suite: b\n",
            "setup:\n  - run: a\n    pause: b\n",
            "teardown:\n  - {}\n",
        ] {
            let err = ProjectConfig::parse(bad, "apitest.nova").unwrap_err();
            assert!(format!("{err:#}").contains("exactly one of"), "{err:#}");
        }
    }

    #[test]
    fn signing_keys_in_config() {
        let cfg = ProjectConfig::parse(
            "signing_keys:\n  k1:\n    alg: ml-dsa-65\n    key: \"${PUB}\"\n  k2:\n    alg: hmac-sha256\n    key: c2VjcmV0\n",
            "apitest.nova",
        )
        .unwrap();
        let run = cfg.apply(RunConfig::default()).unwrap();
        assert_eq!(
            run.signing_keys["k1"].alg,
            crate::signature::KeyAlgorithm::MlDsa65
        );
        assert_eq!(run.signing_keys["k1"].key, "${PUB}");

        let cfg = ProjectConfig::parse(
            "signing_jwks:\n  - https://idp.test/.well-known/jwks.json\n",
            "apitest.nova",
        )
        .unwrap();
        let run = cfg.apply(run).unwrap();
        assert_eq!(run.signing_jwks, ["https://idp.test/.well-known/jwks.json"]);
        assert_eq!(run.signing_keys.len(), 2);

        let err = ProjectConfig::parse(
            "signing_keys:\n  k:\n    alg: rsa-v1_5-sha1\n    key: x\n",
            "apitest.nova",
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown signature algorithm"),
            "{err:#}"
        );
    }

    /// `tui.regression` reads partly set; what is left out stays unset.
    #[test]
    fn tui_regression_thresholds() {
        let cfg =
            ProjectConfig::parse("tui:\n  regression:\n    ms: 50\n", "apitest.nova").unwrap();
        assert_eq!(
            cfg.tui.regression,
            Regression {
                percent: None,
                ms: Some(50)
            }
        );
        assert_eq!(ProjectConfig::default().tui, TuiConfig::default());
        let err = ProjectConfig::parse("tui:\n  regression:\n    percent: -1\n", "apitest.nova")
            .unwrap_err()
            .to_string();
        assert!(err.contains("tui.regression.percent"), "{err}");
    }

    /// `requires:` and suite entries with their own `requires:` load next to
    /// plain suite paths, and map onto the suites loaded from those files.
    #[test]
    fn requires_and_suite_entries() {
        let text = "requires:\n  vars: [API_TOKEN]\n  hint: run task test\nsuites:\n  - a.rhai\n  - path: admin\n    requires: { vars: [ADMIN_TOKEN] }\n";
        let cfg = ProjectConfig::parse(text, "apitest.nova").unwrap();
        assert_eq!(cfg.requires.vars, ["API_TOKEN"]);
        assert_eq!(cfg.requires.hint.as_deref(), Some("run task test"));
        let paths: Vec<&Path> = cfg.suites.iter().map(SuiteEntry::path).collect();
        assert_eq!(paths, [Path::new("a.rhai"), Path::new("admin")]);

        let run = cfg.apply(RunConfig::default()).unwrap();
        assert_eq!(run.requires, cfg.requires);
        let files = [
            ("plain".to_string(), PathBuf::from("a.rhai")),
            ("admin".to_string(), PathBuf::from("admin/users.rhai")),
        ];
        let by_suite = cfg.suite_requires(files.iter().map(|(n, f)| (n, f)));
        assert_eq!(by_suite.keys().collect::<Vec<_>>(), ["admin"]);
        assert_eq!(by_suite["admin"].vars, ["ADMIN_TOKEN"]);

        let err = ProjectConfig::parse("requires:\n  vars: [\"\"]\n", "apitest.nova").unwrap_err();
        assert!(err.to_string().contains("requires.vars"), "{err}");
    }

    #[test]
    fn older_schema_versions_still_load() {
        for version in [
            "0.1.0", "0.2.0", "0.2.1", "0.2.2", "0.2.3", "0.2.4", "0.2.5", "0.2.6", "0.2.7",
            "0.2.8", "0.2.9", "0.2.10",
        ] {
            let text =
                format!("@schema apitest-config@{version}\nvars:\n  A: x\nsuites: [a.rhai]\n");
            let cfg = ProjectConfig::parse(&text, "apitest.nova").unwrap();
            assert_eq!(cfg.vars["A"], "x");
            assert_eq!(cfg.suites, [SuiteEntry::Path("a.rhai".into())]);
            assert_eq!(cfg.requires, Requires::default());
        }
    }

    #[test]
    fn drift_config_errors() {
        let err = ProjectConfig::parse(
            "drift:\n  targets:\n    live:\n      billing: a.yaml\n",
            "apitest.nova",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("drift target name 'live' is reserved"),
            "{err}"
        );
        let err = ProjectConfig::parse(
            "drift:\n  targets:\n    qa:\n      billing: \"\"\n",
            "apitest.nova",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("drift.targets"), "{err}");
    }

    #[test]
    fn demo_lockfile_matches_schema() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/apitest.lock.nova");
        let lock = crate::contract::Lockfile::load(&path).unwrap().unwrap();
        assert!(
            lock.contract["billing"]
                .used
                .iter()
                .any(|u| u.op == "createInvoice")
        );
    }

    #[test]
    fn schema_errors_name_the_path() {
        let err = from_nova::<ProjectConfig>(
            "max_parallel: 0\nservices:\n  hub: 8080\n",
            CONFIG_SCHEMA,
            "apitest.nova",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("max_parallel"), "{err}");
        let err =
            from_nova::<ProjectConfig>("base_urll: http://x\n", CONFIG_SCHEMA, "apitest.nova")
                .unwrap_err()
                .to_string();
        assert!(err.contains("base_urll"), "{err}");
    }

    #[test]
    fn written_lockfile_round_trips_through_its_schema() {
        let mut lock = crate::contract::Lockfile::default();
        lock.contract.insert(
            "hub".into(),
            crate::contract::LockedContract {
                spec: "hub.yaml".into(),
                version: "1.0.0".into(),
                sha256: "a".repeat(64),
                used: vec![crate::contract::OpUsage {
                    op: "createUser".into(),
                    request_fields: ["email".to_string()].into(),
                    statuses: [201u16].into(),
                    ..Default::default()
                }],
            },
        );
        let path = std::env::temp_dir().join(format!(
            "apitest-lock-roundtrip-{}.nova",
            std::process::id()
        ));
        lock.save(&path).unwrap();
        let back = crate::contract::Lockfile::load(&path).unwrap().unwrap();
        assert_eq!(back.contract["hub"].used[0].statuses, [201u16].into());
        let _ = std::fs::remove_file(path);
    }
}
