//! Where variables come from, and the up-front check of every `${NAME}` the
//! configured actors use.
//!
//! A name is looked up in this order, highest first: [`RunConfig::vars`]
//! (`--var`), the process environment, [`RunConfig::env_file_vars`] (`.env`
//! files), [`RunConfig::var_defaults`] and [`RunConfig::command_vars`] (`vars:`
//! in `apitest.nova`). The process environment is only read, never written.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use super::RunConfig;
use crate::auth::{TemplateField, interpolate_with, references};
use crate::dotenv::EnvFile;

impl RunConfig {
    /// A default for a variable, like `vars:` in `apitest.nova`: used only when
    /// no other source has the name.
    #[must_use]
    pub fn var_default(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.var_defaults.insert(k.into(), v.into());
        self
    }

    /// Reads a `.env` file into [`RunConfig::env_file_vars`]. Later files win
    /// over earlier ones.
    ///
    /// # Errors
    ///
    /// Fails when the file does not exist, cannot be read or does not parse
    /// (see [`crate::dotenv::read`]).
    pub fn env_file(mut self, path: impl AsRef<Path>) -> Result<Self> {
        self.load_env_file(&EnvFile {
            path: path.as_ref().to_path_buf(),
            required: true,
        })?;

        Ok(self)
    }

    /// Reads a `.env` file into [`RunConfig::env_file_vars`], over the values
    /// already there. Returns `false` when an optional file does not exist.
    ///
    /// # Errors
    ///
    /// Fails when a required file does not exist, or any file cannot be read or
    /// does not parse.
    pub fn load_env_file(&mut self, file: &EnvFile) -> Result<bool> {
        let vars = if file.required {
            crate::dotenv::read(&file.path)?
        } else {
            match crate::dotenv::read_if_exists(&file.path)? {
                Some(vars) => vars,
                None => return Ok(false),
            }
        };

        for name in vars.keys() {
            let files = self.env_file_origins.entry(name.clone()).or_default();
            files.push(file.path.clone());
        }

        self.env_file_vars.extend(vars);
        Ok(true)
    }

    /// Masks every match of the regular expression `re` in logs, errors and
    /// reports (see [`crate::redact`]).
    ///
    /// # Errors
    ///
    /// Fails when `re` is not a valid regular expression.
    pub fn redact_pattern(self, re: &str) -> Result<Self> {
        self.redactor.pattern(re)?;
        Ok(self)
    }

    /// The value of a variable, highest source first: [`RunConfig::vars`]
    /// (`--var`), the process environment, [`RunConfig::env_file_vars`] (`.env`
    /// files), [`RunConfig::var_defaults`] and [`RunConfig::command_vars`] (`vars:`).
    ///
    /// A variable that is set but empty counts as set in every source: an empty
    /// `FOO` in the environment hides `FOO` in `.env`. An environment value that
    /// is not valid UTF-8 reads as unset here; [`RunConfig::try_lookup`] reports it.
    #[must_use]
    pub fn lookup(&self, key: &str) -> Option<String> {
        self.try_lookup(key).ok().flatten()
    }

    /// Like [`RunConfig::lookup`], but an environment value that is not valid
    /// UTF-8 is an error instead of falling through to the next source.
    ///
    /// # Errors
    ///
    /// Fails when the process environment has `key` with a non-UTF-8 value.
    pub fn try_lookup(&self, key: &str) -> Result<Option<String>> {
        Ok(self.lookup_source(key)?.map(|(v, _)| v))
    }

    /// Like [`RunConfig::try_lookup`], with the source the value comes from.
    ///
    /// # Errors
    ///
    /// Fails when `key` is not set by `--var` and the process environment has
    /// it with a non-UTF-8 value.
    pub fn lookup_source(&self, key: &str) -> Result<Option<(String, VarSource)>> {
        if let Some(v) = self.vars.get(key) {
            return Ok(Some((v.clone(), VarSource::Var)));
        }

        if let Some(v) = process_env(key)? {
            return Ok(Some((v, VarSource::Env)));
        }

        if let Some(v) = self.env_file_vars.get(key) {
            let file = self.env_file_origins.get(key).and_then(|f| f.last());
            return Ok(Some((v.clone(), VarSource::EnvFile(file.cloned()))));
        }

        if let Some(v) = self.var_defaults.get(key) {
            return Ok(Some((v.clone(), VarSource::Default)));
        }

        Ok(self
            .command_vars
            .get(key)
            .map(|v| (v.clone(), VarSource::Command)))
    }

    /// Every source that has `key`, highest first: the first gives the value
    /// ([`RunConfig::lookup_source`]) and hides the others. Each `.env` file
    /// that sets the name counts, the last one read first. An environment
    /// value that is not valid UTF-8 counts as there.
    #[must_use]
    pub fn var_sources(&self, key: &str) -> Vec<VarSource> {
        let mut out = vec![];
        if self.vars.contains_key(key) {
            out.push(VarSource::Var);
        }

        if env_name(key) && std::env::var_os(key).is_some() {
            out.push(VarSource::Env);
        }

        if self.env_file_vars.contains_key(key) {
            match self.env_file_origins.get(key) {
                Some(files) => out.extend(
                    files
                        .iter()
                        .rev()
                        .cloned()
                        .map(Some)
                        .map(VarSource::EnvFile),
                ),
                None => out.push(VarSource::EnvFile(None)),
            }
        }

        if self.var_defaults.contains_key(key) {
            out.push(VarSource::Default);
        }

        if self.command_vars.contains_key(key) {
            out.push(VarSource::Command);
        }

        out
    }

    /// The variables the configuration uses, each with whether a secret field
    /// uses it: every `${NAME}` in the configured actors, signing keys and
    /// JWKS URLs, every name `--var`, `.env` files and `vars:` set, and every
    /// declared one ([`RunConfig::requires`], [`RunConfig::suite_requires`]).
    /// Scripts can read others through `cx.env`; those show only when used.
    /// Malformed templates are left out; [`RunConfig::check_variables`]
    /// reports them.
    #[must_use]
    pub fn used_vars(&self) -> BTreeMap<String, bool> {
        let set = self.vars.keys().chain(self.env_file_vars.keys());
        let mut out: BTreeMap<String, bool> = set
            .chain(self.var_defaults.keys())
            .map(|k| (k.clone(), false))
            .collect();
        // A command's output is a secret, run or not.
        for name in self.command_vars.keys().chain(self.skipped_commands.keys()) {
            out.insert(name.clone(), true);
        }

        for (_, field) in self.template_fields() {
            for name in references(field.template).unwrap_or_default() {
                *out.entry(name).or_default() |= field.secret;
            }
        }

        let declared = self.suite_requires.values().chain([&self.requires]);
        for name in declared.flat_map(|r| &r.vars) {
            out.entry(name.clone()).or_default();
        }

        out
    }

    /// Checks that every `${NAME}` in the configured actors and signing keys
    /// resolves, and registers their secret values (`hmac-sha256` keys among
    /// them) with the [`RunConfig::redactor`].
    ///
    /// All problems are reported at once: missing variables with every field
    /// that uses them, malformed templates, and variables that are set but empty
    /// (once per field). A literal empty value is fine. Runs call this before any
    /// test starts.
    ///
    /// # Errors
    ///
    /// Fails when any of the problems above occurs. The message names variables
    /// and fields, never values or templates.
    ///
    /// The project's declared [`RunConfig::requires`] are checked first (see
    /// [`RunConfig::check_required`]); both kinds of problem are reported together.
    pub fn check_variables(&self) -> Result<()> {
        let mut problems = Problems::default();
        for (place, field) in self.template_fields() {
            self.check_field(&place, &field, &mut problems);
        }

        match (self.check_required(), problems.into_result()) {
            (Err(required), Err(templates)) => Err(anyhow!("{required}\n{templates}")),
            (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    /// Checks that every variable of [`RunConfig::requires`] is set and not
    /// empty, and registers the values of those whose names look secret
    /// ([`crate::redact::is_secret_name`]) with the [`RunConfig::redactor`].
    ///
    /// # Errors
    ///
    /// Fails naming the missing variables, with the project's hint.
    pub fn check_required(&self) -> Result<()> {
        match self.unmet(&self.requires) {
            Some(problem) => Err(anyhow!(problem)),
            None => Ok(()),
        }
    }

    /// What is wrong with `requires` under this configuration: the variables
    /// that are unset, empty or not valid UTF-8, with the hint. `None` when all
    /// are set.
    #[must_use]
    pub fn unmet(&self, requires: &Requires) -> Option<String> {
        let mut missing = vec![];
        for name in &requires.vars {
            match self.try_lookup(name) {
                Ok(Some(v)) if !v.is_empty() => {
                    if crate::redact::is_secret_name(name) {
                        self.redactor.secret(&v);
                    }
                }
                Err(_) => missing.push(format!("{name} (not valid UTF-8)")),
                Ok(_) if self.skipped_commands.contains_key(name) => {
                    missing.push(format!("{name} ({})", self.skipped_commands[name]));
                }
                Ok(_) => missing.push(name.clone()),
            }
        }

        if missing.is_empty() {
            return None;
        }

        let hint = requires.hint.as_deref().unwrap_or(
            "set them with --var, the environment, .env.local, .env or `vars:` in apitest.nova",
        );
        Some(format!(
            "missing required variables: {}; hint: {hint}",
            missing.join(", ")
        ))
    }

    /// What is wrong with the variables `suite` needs: those of its
    /// [`RunConfig::suite_requires`] entry and those its file declares
    /// ([`Suite::requires`](field@crate::suite::Suite::requires)), see
    /// [`RunConfig::unmet`]. The hint is the entry's, else the project's.
    #[must_use]
    pub fn suite_unmet(&self, suite: &crate::suite::Suite) -> Option<String> {
        let entry = self.suite_requires.get(&suite.name);
        let mut vars: Vec<String> = entry.map(|r| r.vars.clone()).unwrap_or_default();
        for name in &suite.requires {
            if !vars.contains(name) {
                vars.push(name.clone());
            }
        }

        let hint = entry
            .and_then(|r| r.hint.clone())
            .or_else(|| self.requires.hint.clone());
        self.unmet(&Requires { vars, hint })
    }

    /// Every field that may hold `${NAME}`, with its place in the
    /// configuration: the configured actors, signing keys and JWKS URLs.
    fn template_fields(&self) -> Vec<(String, TemplateField<'_>)> {
        let mut out = vec![];
        for (name, actor) in &self.actors {
            for field in actor.template_fields() {
                out.push((format!("actors.{name}.{}", field.path), field));
            }
        }

        for (keyid, key) in &self.signing_keys {
            let secret = key.alg == crate::signature::KeyAlgorithm::HmacSha256;
            let field = TemplateField::new("key", &key.key, secret);
            out.push((format!("signing_keys.{keyid}.key"), field));
        }

        for (i, url) in self.signing_jwks.iter().enumerate() {
            let field = TemplateField::new(format!("[{i}]"), url, false);
            out.push((format!("signing_jwks[{i}]"), field));
        }

        out
    }

    /// Checks one template field at `place` (see [`RunConfig::check_variables`]),
    /// registering the values of a secret field.
    fn check_field(&self, place: &str, field: &TemplateField<'_>, problems: &mut Problems) {
        // Once per name, however often the template repeats it.
        let names: BTreeSet<String> = match references(field.template) {
            Ok(names) => names.into_iter().collect(),
            Err(e) => return problems.error(place, &e),
        };

        let mut complete = true;
        for name in &names {
            match self.try_lookup(name) {
                Ok(Some(v)) => {
                    if v.is_empty() {
                        problems.error(place, &format!("variable {name} is empty"));
                    }

                    if field.secret {
                        // Each part on its own too: `KEY` of "prefix ${KEY}".
                        self.redactor.secret(&v);
                    }
                }
                Ok(None) => {
                    complete = false;
                    problems.missing(name, place);
                }
                Err(e) => {
                    complete = false;
                    problems.error(place, &e);
                }
            }
        }

        if complete && field.secret {
            self.register_resolved(field.template);
        }
    }

    /// Registers the resolved value of a secret template whose variables all exist.
    fn register_resolved(&self, template: &str) {
        if let Ok(v) = interpolate_with(template, |k| Ok(self.lookup(k).unwrap_or_default())) {
            self.redactor.secret(&v);
        }
    }
}

/// A process environment variable. Names no platform accepts (empty, or with
/// `=` or NUL, as `${A=B}` would give) are simply unset.
///
/// # Errors
///
/// Fails when the value is not valid UTF-8.
fn process_env(key: &str) -> Result<Option<String>> {
    if !env_name(key) {
        return Ok(None);
    }

    match std::env::var(key) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(anyhow!("environment variable '{key}' is not valid UTF-8"))
        }
    }
}

/// Whether some platform accepts `key` as an environment variable's name:
/// not empty, without `=` or NUL.
fn env_name(key: &str) -> bool {
    !key.is_empty() && !key.contains(['=', '\0'])
}

/// Why a `vars:` command was not run when the person has not trusted it
/// (see [`RunConfig::skipped_commands`]).
pub const UNTRUSTED_COMMAND: &str = "untrusted command: run `apitest trust`";

/// Variables a project or suite file needs (`requires:` in `apitest.nova`),
/// with where to get them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Requires {
    /// Variable names; one that is set but empty counts as missing.
    pub vars: Vec<String>,
    /// Where this project gets them, shown when one is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Where a variable's value comes from (see [`RunConfig::lookup_source`]),
/// highest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VarSource {
    /// `--var` ([`RunConfig::vars`]).
    Var,
    /// The process environment.
    Env,
    /// A `.env` file ([`RunConfig::env_file_vars`]); `None` for a value put
    /// there without reading a file.
    EnvFile(Option<PathBuf>),
    /// `vars:` in `apitest.nova` ([`RunConfig::var_defaults`]).
    Default,
    /// A command of `vars:` in `apitest.nova` ([`RunConfig::command_vars`]).
    Command,
}

impl fmt::Display for VarSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VarSource::Var => f.write_str("--var"),
            VarSource::Env => f.write_str("environment"),
            VarSource::EnvFile(Some(path)) => write!(f, "{}", path.display()),
            VarSource::EnvFile(None) => f.write_str(".env"),
            VarSource::Default => f.write_str("vars:"),
            VarSource::Command => f.write_str("vars: command"),
        }
    }
}

/// What [`RunConfig::check_variables`] found.
#[derive(Default)]
struct Problems {
    /// Unset variable → the fields that use it, in order.
    missing: BTreeMap<String, Vec<String>>,
    /// `  - <field>: <problem>` lines.
    errors: Vec<String>,
}

impl Problems {
    /// Records that `name`, used at `place`, is not set anywhere.
    fn missing(&mut self, name: &str, place: &str) {
        self.missing
            .entry(name.to_string())
            .or_default()
            .push(place.to_string());
    }

    /// Records a problem with the field at `place`.
    fn error(&mut self, place: &str, problem: &dyn std::fmt::Display) {
        self.errors.push(format!("  - {place}: {problem}"));
    }

    /// `Ok` without problems, else one error listing them all.
    fn into_result(mut self) -> Result<()> {
        for (name, places) in &self.missing {
            self.errors
                .push(format!("  - {name} (used by {})", places.join(", ")));
        }

        if self.errors.is_empty() {
            return Ok(());
        }

        Err(anyhow!(
            "unresolved variables in configured actors (set them with --var, the environment, \
             .env.local, .env or `vars:` in apitest.nova):\n{}",
            self.errors.join("\n")
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::auth::{ActorConfig, Auth};

    use super::*;

    #[test]
    fn variable_precedence() {
        // PATH is set wherever tests run; it stands in for "the environment".
        let path = std::env::var("PATH").unwrap();
        let mut c = RunConfig::default()
            .var_default("PATH", "from-vars")
            .var_default("ONLY_DEFAULT_APITEST", "d");
        c.env_file_vars.insert("PATH".into(), "from-file".into());
        c.env_file_vars
            .insert("ONLY_FILE_APITEST".into(), "f".into());
        c.var_defaults
            .insert("ONLY_FILE_APITEST".into(), "d".into());
        assert_eq!(c.lookup("PATH").unwrap(), path);
        assert_eq!(c.lookup("ONLY_FILE_APITEST").unwrap(), "f");
        assert_eq!(c.lookup("ONLY_DEFAULT_APITEST").unwrap(), "d");
        assert_eq!(c.lookup("NOT_SET_ANYWHERE_APITEST"), None);
        assert_eq!(c.lookup("A=B"), None);

        let c = c.var("PATH", "from-cli");
        assert_eq!(c.lookup("PATH").unwrap(), "from-cli");
    }

    /// `lookup_source` names the source that wins, `var_sources` every
    /// source in order, each `.env` file on its own, last read first.
    #[test]
    fn sources_of_variables() {
        let dir = std::env::temp_dir().join(format!("apitest-sources-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (env, local) = (dir.join(".env"), dir.join(".env.local"));
        std::fs::write(&env, "A_APITEST=env\nB_APITEST=env\nPATH=file\n").unwrap();
        std::fs::write(&local, "A_APITEST=local\n").unwrap();
        let mut c = RunConfig::default()
            .env_file(&env)
            .and_then(|c| c.env_file(&local))
            .unwrap()
            .var_default("A_APITEST", "d")
            .var_default("C_APITEST", "d")
            .var("D_APITEST", "cli")
            .var_default("D_APITEST", "d");
        std::fs::remove_dir_all(&dir).unwrap();

        let file = |p: &PathBuf| VarSource::EnvFile(Some(p.clone()));
        let source = |c: &RunConfig, k| c.lookup_source(k).unwrap();
        assert_eq!(
            source(&c, "A_APITEST"),
            Some(("local".into(), file(&local)))
        );
        assert_eq!(source(&c, "B_APITEST"), Some(("env".into(), file(&env))));
        assert_eq!(
            source(&c, "C_APITEST"),
            Some(("d".into(), VarSource::Default))
        );
        assert_eq!(
            source(&c, "D_APITEST"),
            Some(("cli".into(), VarSource::Var))
        );
        assert_eq!(source(&c, "PATH").unwrap().1, VarSource::Env);
        assert_eq!(source(&c, "NOT_SET_ANYWHERE_APITEST"), None);
        assert_eq!(
            c.var_sources("A_APITEST"),
            [file(&local), file(&env), VarSource::Default]
        );
        assert_eq!(c.var_sources("PATH"), [VarSource::Env, file(&env)]);
        assert_eq!(
            c.var_sources("D_APITEST"),
            [VarSource::Var, VarSource::Default]
        );
        assert_eq!(c.var_sources("A=B"), []);

        // A value put in without a file has no path.
        c.env_file_vars.insert("E_APITEST".into(), "e".into());
        assert_eq!(c.var_sources("E_APITEST"), [VarSource::EnvFile(None)]);
        let shown: Vec<String> = [
            VarSource::Var,
            VarSource::Env,
            VarSource::EnvFile(None),
            VarSource::Default,
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(shown, ["--var", "environment", ".env", "vars:"]);
        assert_eq!(file(&env).to_string(), env.display().to_string());
    }

    /// The used variables are the templates' and the sources' names, each
    /// marked when a secret field uses it.
    #[test]
    fn used_variables() {
        let c = RunConfig::default()
            .actor("a", "svc", Auth::basic("${U}", "${P}"))
            .actor("b", "svc", Auth::bearer("${UNTERMINATED"))
            .var_default("U", "user")
            .var("OTHER", "x");
        let used: Vec<(String, bool)> = c.used_vars().into_iter().collect();
        let want = [("OTHER", false), ("P", true), ("U", false)];
        assert_eq!(used, want.map(|(k, v)| (k.to_string(), v)));
    }

    /// Declared variables that are unset or empty are missing, named with the
    /// hint before the template problems; set ones with a secret name are masked.
    #[test]
    fn required_variables() {
        let mut c = RunConfig::default()
            .actor("a", "svc", Auth::bearer("${NOPE_APITEST}"))
            .var("API_TOKEN_APITEST", "tok-123456")
            .var("EMPTY_APITEST", "");
        c.requires = Requires {
            vars: ["API_TOKEN_APITEST", "EMPTY_APITEST", "UNSET_APITEST"]
                .map(Into::into)
                .into(),
            hint: Some("run `task test`".into()),
        };
        let err = c.check_variables().unwrap_err().to_string();
        assert!(
            err.starts_with(
                "missing required variables: EMPTY_APITEST, UNSET_APITEST; hint: run `task test`\n"
            ),
            "{err}"
        );
        assert!(err.contains("NOPE_APITEST (used by"), "{err}");
        assert_eq!(c.redactor.redact("tok-123456"), "***");
        // The names the README and the tests declare count as secret.
        for name in [
            "REPORTING_CLIENT_SECRET",
            "API_TOKEN_APITEST",
            "ADMIN_TOKEN_APITEST",
        ] {
            assert!(crate::redact::is_secret_name(name), "{name}");
        }
        assert!(c.used_vars().contains_key("UNSET_APITEST"));

        c.requires = Requires {
            vars: vec!["API_TOKEN_APITEST".into()],
            hint: None,
        };
        c.check_required().unwrap();
        assert_eq!(c.unmet(&Requires::default()), None);
    }

    #[test]
    fn missing_env_files() {
        let mut c = RunConfig::default();
        let path = std::env::temp_dir().join("apitest-definitely-missing.env");
        let optional = EnvFile {
            path: path.clone(),
            required: false,
        };
        assert!(!c.load_env_file(&optional).unwrap());
        assert!(RunConfig::default().env_file(&path).is_err());
    }

    #[test]
    fn registers_secrets_and_never_echoes_templates() {
        let c = RunConfig::default()
            .actor("a", "svc", Auth::basic("${U}", "${P}"))
            .var("U", "user")
            .var("P", "hunter22");
        c.check_variables().unwrap();
        assert_eq!(c.redactor.redact("user:hunter22"), "user:***");

        let bad = RunConfig::default()
            .actor("a", "svc", Auth::bearer("${UNTERMINATED"))
            .check_variables()
            .unwrap_err()
            .to_string();
        assert!(bad.contains("actors.a.auth.token: unterminated"), "{bad}");
        assert!(!bad.contains("UNTERMINATED"), "template echoed: {bad}");

        // Parts of composite secrets are registered on their own as well.
        let c = RunConfig::default()
            .actor("a", "svc", Auth::header("X-Key", "key=${K}"))
            .var("K", "abcdef123");
        c.check_variables().unwrap();
        assert_eq!(c.redactor.redact("abcdef123 key=abcdef123"), "*** ***");
    }

    #[test]
    fn signing_keys_are_checked_and_hmac_secrets_registered() {
        let key = |alg, key: &str| crate::signature::SigningKey {
            alg,
            key: key.into(),
        };
        let mut c = RunConfig::default().var("SECRET", "c2lnbmluZy1zZWNyZXQ=");
        c.signing_keys.insert(
            "h".into(),
            key(crate::signature::KeyAlgorithm::HmacSha256, "${SECRET}"),
        );
        c.signing_keys.insert(
            "e".into(),
            key(crate::signature::KeyAlgorithm::Ed25519, "${PUBLIC_KEY}"),
        );
        let e = c.check_variables().unwrap_err().to_string();
        assert!(
            e.contains("PUBLIC_KEY") && e.contains("signing_keys.e.key"),
            "{e}"
        );
        assert_eq!(c.redactor.redact("c2lnbmluZy1zZWNyZXQ="), "***");
    }

    #[test]
    fn empty_variables_are_reported_once_per_field() {
        let err = |auth: Auth| {
            RunConfig::default()
                .actor("a", "svc", auth)
                .var("E", "")
                .check_variables()
                .unwrap_err()
                .to_string()
        };

        let e = err(Auth::bearer("${E}"));
        assert!(
            e.contains("actors.a.auth.token: variable E is empty"),
            "{e}"
        );
        let e = err(Auth::header("Authorization", "Bearer ${E}"));
        assert!(
            e.contains("actors.a.auth.value: variable E is empty"),
            "{e}"
        );
        let e = err(Auth::basic("${E}", "${E}-${E}"));
        assert_eq!(e.matches("variable E is empty").count(), 2, "{e}");
        assert!(
            e.contains("actors.a.auth.username: variable E is empty"),
            "{e}"
        );

        // A literal empty header is intentional and allowed.
        let mut literal = RunConfig::default();
        literal.actors.insert(
            "a".into(),
            ActorConfig {
                headers: [("X-Optional".to_string(), String::new())].into(),
                ..Default::default()
            },
        );
        literal.check_variables().unwrap();
    }

    #[test]
    fn missing_variables_are_listed_with_their_fields() {
        let e = RunConfig::default()
            .actor(
                "a",
                "svc",
                Auth::login("svc", "${NOPE_USER_APITEST}", "${NOPE_PW_APITEST}"),
            )
            .actor("b", "svc", Auth::bearer("${NOPE_PW_APITEST}"))
            .check_variables()
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("NOPE_PW_APITEST (used by actors.a.auth.password, actors.b.auth.token)"),
            "{e}"
        );
        assert!(
            e.contains("NOPE_USER_APITEST (used by actors.a.auth.username)"),
            "{e}"
        );
    }
}
