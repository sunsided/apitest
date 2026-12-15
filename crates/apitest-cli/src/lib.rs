//! `apitest` command-line runner, behind the `apitest` binary.
//!
//! Exit codes: `0` when everything passed, `1` when a test, threshold or
//! contract check failed (or `apitest call` got an unexpected status, or
//! `apitest run` or `apitest load` was cancelled with Ctrl-C), `2` when the
//! run itself could not be carried out. A second Ctrl-C exits at once with
//! `130`.

#![forbid(unsafe_code)]

mod call;
#[cfg(feature = "tui")]
mod cargo_apitest;
mod check;
mod command_vars;
mod drift;
mod events;
mod lifecycle;
mod targets;
mod trust;
#[cfg(feature = "tui")]
mod tui;
mod vars;

#[cfg(feature = "tui")]
pub use cargo_apitest::main as cargo_main;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Args, ColorChoice, Parser, Subcommand};

use apitest::config::{ProjectConfig, Reports};
use apitest::contract::{Contract, DriftReport, Spec};
use apitest::diagnostic;
use apitest::events::observe_run;
use apitest::interactive::InteractivePolicy;
use apitest::load::{Executor, LoadPlan, Scenario, Stage, Threshold, parse_duration, run_load};
use apitest::redact::Redactor;
use apitest::report::{html_report, junit_xml, markdown_report};
use apitest::runner::{
    RunConfig, check_drift, run_suites_reporting, selects_tests, skip_suite, skip_suite_unasked,
    update_lockfile,
};
use apitest::script::{LoadOptions, load_suites};
use apitest::suite::Suite;

/// Top-level command line.
#[derive(Parser)]
#[command(
    name = "apitest",
    version,
    about = "API tests, load tests and contract pinning",
    long_about = None,
    // The last occurrence of a single-value flag wins, so a wrapper can set
    // defaults and its caller override them. Repeatable flags still collect.
    args_override_self = true
)]
struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    cmd: Cmd,
    /// Colour in test results and errors: `auto` colours a terminal and
    /// follows `NO_COLOR`, `CLICOLOR` and `CLICOLOR_FORCE`.
    #[arg(long, global = true, value_name = "WHEN", default_value_t = ColorChoice::Auto)]
    color: ColorChoice,
}

/// Whether output to `stream` is coloured under `choice`.
fn use_color(choice: ColorChoice, stream: &impl std::io::IsTerminal) -> bool {
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => diagnostic::use_color(stream),
    }
}

/// Options shared by every subcommand that runs suites.
#[derive(Args, Clone)]
struct Common {
    /// Project config (default: apitest.nova in the current directory or a parent).
    #[arg(long, short = 'c')]
    config: Option<PathBuf>,
    /// Base URL for relative request paths.
    #[arg(long, short = 'u')]
    base_url: Option<String>,
    /// Lockfile path (default from config, else apitest.lock.nova next to the config).
    #[arg(long)]
    lockfile: Option<PathBuf>,
    /// Do not fail when a compared spec is incompatible with the pinned one,
    /// or cannot be fetched: the tests run either way.
    #[arg(long)]
    no_drift_check: bool,
    /// Drift targets to compare against.
    #[command(flatten)]
    drift: drift::Flags,
    /// Suppress `cx.log()` output.
    #[arg(long, short = 'q')]
    quiet: bool,
    /// What to do with tests that need a person.
    #[command(flatten)]
    interactive: InteractiveFlags,
    /// Variables, redaction, User-Agent and tracing.
    #[command(flatten)]
    request: RequestFlags,
}

/// `--interactive` / `--skip-interactive`.
#[derive(Args, Clone)]
struct InteractiveFlags {
    /// Ask at the terminal in tests that need a person, even where a run
    /// would skip them (CI, coding agent). Fails without a terminal.
    #[arg(long, conflicts_with = "skip_interactive")]
    interactive: bool,
    /// Skip tests that need a person instead of asking.
    #[arg(long, visible_alias = "non-interactive")]
    skip_interactive: bool,
}

impl InteractiveFlags {
    /// The policy the flags force, if any.
    fn policy(&self) -> Option<InteractivePolicy> {
        if self.interactive {
            Some(InteractivePolicy::Ask)
        } else if self.skip_interactive {
            Some(InteractivePolicy::Skip)
        } else {
            None
        }
    }
}

/// Request-level options shared by every subcommand that sends requests.
#[derive(Args, Clone)]
struct RequestFlags {
    /// Variables, `.env` files and redaction.
    #[command(flatten)]
    vars: vars::Flags,
    /// User-Agent for every request (default: from the config, else `apitest/<version>`).
    #[arg(long)]
    user_agent: Option<String>,
    /// Do not send trace-context headers.
    #[arg(long)]
    no_trace: bool,
    /// Trace header formats, comma-separated: w3c, b3, b3multi, xray, gcp, datadog.
    #[arg(long, value_delimiter = ',')]
    trace_format: Vec<String>,
}

impl RequestFlags {
    /// Layers the flags over `cfg`: variables, `.env` files and redaction
    /// patterns are added (see [`vars::Flags::apply`]), the rest replace the config.
    ///
    /// # Errors
    ///
    /// Fails on an invalid `--redact` pattern, a broken `.env` file or an
    /// unknown `--trace-format`.
    fn apply(
        &self,
        cfg: &mut RunConfig,
        project: Option<&ProjectConfig>,
        config: Option<&Path>,
    ) -> Result<()> {
        self.vars.apply(cfg, project, config)?;
        if let Some(ua) = &self.user_agent {
            cfg.user_agent.clone_from(ua);
        }

        if self.no_trace {
            cfg.tracing.enabled = false;
        }

        if !self.trace_format.is_empty() {
            cfg.tracing.formats = self
                .trace_format
                .iter()
                .map(|f| f.parse())
                .collect::<Result<_>>()?;
        }

        Ok(())
    }
}

/// Subcommands.
#[derive(Subcommand)]
enum Cmd {
    /// Run suites functionally.
    Run(RunArgs),
    /// Run suites in a full-screen terminal UI: follow them live and rerun
    /// single tests, the failed ones or all.
    #[cfg(feature = "tui")]
    Tui(tui::Args),
    /// Run one test of a suite as a load scenario.
    Load(LoadArgs),
    /// Run the `setup` steps of apitest.nova and leave them in place: later
    /// runs reuse them and skip their own setup and teardown.
    Setup {
        /// Shared options (boxed: they dwarf the other commands).
        #[command(flatten)]
        common: Box<Common>,
    },
    /// Run the `teardown` steps: after `apitest setup`, a run with --keep,
    /// or a run that was aborted.
    Teardown {
        /// Shared options (boxed: they dwarf the other commands).
        #[command(flatten)]
        common: Box<Common>,
    },
    /// Send one request to a configured service, no `OpenAPI` spec needed.
    ///
    /// Prints the response body to stdout. Exits 0 for a 2xx status (or the
    /// --expect status), 1 for any other status, 2 for errors.
    Call(call::Args),
    /// Check suites, pinned specs and the lockfile against each other without
    /// a running service: every suite file loads, the operations script suites
    /// call exist, and the usage recorded in the lockfile is still documented.
    ///
    /// Exits 0 when nothing was found, 1 for problems, 2 for config errors.
    Check {
        /// Suite files (.rhai, .js, .feature), directories of them, or a directory holding an apitest.nova, or the file itself. Default: `suites` from the config.
        files: Vec<PathBuf>,
        /// Shared options (boxed: they dwarf the other commands).
        #[command(flatten)]
        common: Box<Common>,
    },
    /// Trust the commands of `vars:` in apitest.nova, which don't run before.
    ///
    /// Lists them and asks once; records a hash of each command line, as
    /// written, with the project's directory and config file in the user's
    /// config directory. A changed command line needs trust again. Scripts
    /// and programs the commands call are not pinned: an edited script runs
    /// without asking again. `APITEST_TRUST_COMMANDS=1` trusts every command
    /// (CI).
    Trust(trust::Args),
    /// Contract operations.
    Contract {
        /// The contract operation to run.
        #[command(subcommand)]
        cmd: ContractCmd,
    },
}

/// Arguments of `apitest run`.
#[derive(Args)]
struct RunArgs {
    /// Suite files (.rhai, .js, .feature), directories of them, or a directory holding an apitest.nova, or the file itself. Default: `suites` from the config.
    files: Vec<PathBuf>,
    /// Shared options.
    #[command(flatten)]
    common: Common,
    /// Only run tests whose name contains this (repeatable).
    #[arg(long)]
    only: Vec<String>,
    /// Cucumber tag expression for .feature files, e.g. "@smoke and not @slow".
    /// Scenarios that don't match are left out.
    #[arg(long)]
    tags: Option<String>,
    /// Report files to write.
    #[command(flatten)]
    reports: ReportArgs,
    /// Record the used API surface into the lockfile. Only a run in which
    /// everything passed writes it; a run of part of the suites or tests
    /// (`--only`, `--tags`, suite files) keeps the usage it did not reach.
    #[arg(long)]
    update_lock: bool,
    /// Maximum number of parallel tests (default from config).
    #[arg(long)]
    max_parallel: Option<usize>,
    /// Leave the run setup in place: no teardown, and later runs reuse it
    /// until `apitest teardown`.
    #[arg(long)]
    keep: bool,
    /// Stream run events as newline-delimited JSON: `ndjson` to stderr,
    /// `ndjson=PATH` to a file.
    #[arg(long, value_name = "ndjson[=PATH]", value_parser = events::parse)]
    events: Option<events::EventsOut>,
}

/// Report files of `apitest run`; each falls back to `reports:` in the
/// project config.
#[derive(Args)]
struct ReportArgs {
    /// Write a `JUnit` XML report.
    #[arg(long)]
    junit: Option<PathBuf>,
    /// Write a JSON report.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Write a self-contained HTML report.
    #[arg(long)]
    html: Option<PathBuf>,
    /// Write a Markdown summary, for PR comments and
    /// `$GITHUB_STEP_SUMMARY`.
    #[arg(long)]
    markdown: Option<PathBuf>,
}

/// `--vus` when it is not given.
const DEFAULT_VUS: usize = 10;

/// `--duration` when it is not given.
const DEFAULT_DURATION: &str = "10s";

/// Arguments of `apitest load`.
#[derive(Args)]
struct LoadArgs {
    /// Suite file (.rhai, .js, .feature) that defines the scenario test.
    file: PathBuf,
    /// Shared options.
    #[command(flatten)]
    common: Common,
    /// Suite name (if the file defines several).
    #[arg(long)]
    suite: Option<String>,
    /// Test to use as the scenario.
    #[arg(long, short = 't')]
    test: String,
    /// Write a JSON report.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Leave the run setup in place: no teardown, and later runs reuse it
    /// until `apitest teardown`.
    #[arg(long)]
    keep: bool,
    /// Stream the scenario's events, `load_tick` once a second among them,
    /// as newline-delimited JSON: `ndjson` to stderr, `ndjson=PATH` to a file.
    #[arg(long, value_name = "ndjson[=PATH]", value_parser = events::parse)]
    events: Option<events::EventsOut>,
    /// How the scenario runs. Last: its help heading holds for the flags after it.
    #[command(flatten)]
    profile: Profile,
}

/// How a load run runs: its executor, thresholds and contract sampling.
/// `apitest load` and the Load tab of `apitest tui` share these flags.
#[derive(Args, Clone)]
#[command(next_help_heading = "Load profile")]
pub(crate) struct Profile {
    /// Virtual users for constant-VU and iteration runs.
    // No clap default, so that a given flag can be told from a defaulted one
    // (see `ignored_flags`); the help names the fallback of `executor`.
    #[arg(long, help = format!("Virtual users for constant-VU and iteration runs [default: {DEFAULT_VUS}]"))]
    pub(crate) vus: Option<usize>,
    /// Constant-VU duration, e.g. 30s.
    #[arg(long, help = format!("Constant-VU duration, e.g. 30s [default: {DEFAULT_DURATION}]"))]
    pub(crate) duration: Option<String>,
    /// Shared iteration budget instead of a duration.
    #[arg(long)]
    pub(crate) iterations: Option<u64>,
    /// Ramping stages, e.g. "10s:20,30s:20,10s:0" (duration:target).
    #[arg(long)]
    pub(crate) stages: Option<String>,
    /// Pass/fail criteria, e.g. "http.p95 < 300ms" (repeatable).
    #[arg(long = "threshold")]
    pub(crate) thresholds: Vec<String>,
    /// Validate every n-th contract call of a load run.
    #[arg(long, default_value_t = 100)]
    pub(crate) validate_every: u64,
}

/// Subcommands of `apitest contract`.
#[derive(Subcommand)]
enum ContractCmd {
    /// Diff the suites' contracts against their pins (no tests run): the live
    /// specs, or the drift targets chosen with --against.
    Check {
        /// Suite files (.rhai, .js, .feature), directories of them, or a directory holding an apitest.nova, or the file itself. Default: `suites` from the config.
        files: Vec<PathBuf>,
        /// Shared options (boxed: they dwarf `Diff`).
        #[command(flatten)]
        common: Box<Common>,
    },
    /// Move the lockfile's pins (version and sha256) to the spec files as
    /// they are now, without running a test. Recorded usage is kept.
    Pin {
        /// Pin only this contract. Default: every contract in the lockfile.
        contract: Option<String>,
        /// Drop recorded usage the spec no longer has, instead of failing on it.
        #[arg(long)]
        prune: bool,
        /// Shared options (boxed: they dwarf `Diff`).
        #[command(flatten)]
        common: Box<Common>,
    },
    /// Diff two spec files (pinned → candidate), e.g. in CI before deploying.
    Diff {
        /// The pinned spec file.
        pinned: PathBuf,
        /// The candidate spec file to check against the pin.
        candidate: PathBuf,
        /// Compatibility mode: tolerant or strict.
        #[arg(long, default_value = "tolerant")]
        mode: String,
    },
}

/// Parses a `--var KEY=VALUE` argument; the value may itself contain `=`.
fn parse_kv(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
        // The argument is not quoted: it may be the value half of a secret.
        .ok_or_else(|| "expected KEY=VALUE".to_string())
}

/// Parses the command line, runs it on a multi-threaded runtime and maps the
/// outcome to the exit codes documented on the crate.
///
/// # Panics
///
/// Panics when the tokio runtime cannot be built.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let choice = cli.color;
    execute(choice, |redactor| async move {
        Box::pin(run(cli, &redactor)).await
    })
}

/// Runs `cmd` on a multi-threaded runtime and maps its outcome to the exit
/// codes documented on the crate; errors are coloured as `choice` says.
///
/// `cmd` gets a clone of the run's redactor, already activated: what it
/// masks with it, the final error is masked with too. A command without
/// secrets (`cargo apitest`) may ignore it.
///
/// # Panics
///
/// Panics when the tokio runtime cannot be built.
fn execute<F>(choice: ColorChoice, cmd: impl FnOnce(Redactor) -> F) -> ExitCode
where
    F: Future<Output = Result<bool>>,
{
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    // Shared with every run config, so the final error is masked with all the
    // secrets and patterns the run learned.
    let redactor = Redactor::default();
    // Before any suite file is loaded: its top-level `print` is output too.
    redactor.activate();
    let outcome = rt.block_on(cmd(redactor.clone()));
    // A script callback stuck on a blocking thread must not keep the process alive.
    rt.shutdown_background();
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            let color = use_color(choice, &std::io::stderr());
            // The plain-text fallback of the renderer has no trailing newline.
            eprintln!("{}", render_error(&e, &redactor, color).trim_end());
            ExitCode::from(2)
        }
    }
}

/// An error and its causes as a miette diagnostic, each link masked.
fn render_error(e: &anyhow::Error, redactor: &Redactor, color: bool) -> String {
    let chain: Vec<String> = e.chain().map(|c| redactor.redact(&c.to_string())).collect();

    diagnostic::render_chain(&redactor.redact(&format!("{e:#}")), &chain, color)
}

/// Loads the project config from `--config`, or discovers `apitest.nova`
/// upwards from the current directory (`None` when there is none).
fn project(common: &Common) -> Result<Option<ProjectConfig>> {
    match &common.config {
        Some(p) => ProjectConfig::load(p).map(Some),
        None => ProjectConfig::discover(&std::env::current_dir()?),
    }
}

/// [`project`], and when there is none and no suite file is given either, the
/// one project below the current directory, announced on stderr.
///
/// # Errors
///
/// As [`project`]; also fails when nothing is given and below the current
/// directory there is no project or more than one.
fn project_or_below(common: &mut Common, files: &[PathBuf]) -> Result<Option<ProjectConfig>> {
    if let Some(p) = project(common)? {
        return Ok(Some(p));
    }

    if !files.is_empty() {
        return Ok(None);
    }

    let cwd = std::env::current_dir()?;
    let found = targets::single_below(&cwd)?;
    eprintln!("using {}", targets::relative(&found, &cwd).display());
    common.config = Some(found);
    project(common)
}

/// The lockfile to use: `--lockfile`, else the project's configured
/// `lockfile:` (resolved against the config), else `apitest.lock.nova` next to
/// the config, else none. Matches what [`run_config`] picks.
fn lockfile(common: &Common, project: Option<&ProjectConfig>) -> Option<PathBuf> {
    common.lockfile.clone().or_else(|| {
        project.map(|p| match &p.lockfile {
            Some(l) => p.resolve(l),
            None => p.root.join("apitest.lock.nova"),
        })
    })
}

/// Builds the run configuration: defaults, then the project config, then the
/// command-line flags, each layer overriding the previous one. The config
/// masks output with `redactor`.
fn run_config(
    common: &Common,
    project: Option<&ProjectConfig>,
    redactor: &Redactor,
) -> Result<RunConfig> {
    let mut cfg = RunConfig {
        redactor: redactor.clone(),
        ..RunConfig::default()
    };
    if let Some(p) = project {
        cfg = p.apply(cfg)?;
        if cfg.lockfile.is_none() {
            cfg.lockfile = Some(p.root.join("apitest.lock.nova"));
        }
    }

    if let Some(u) = &common.base_url {
        cfg.base_url.clone_from(u);
    }

    if let Some(l) = &common.lockfile {
        cfg.lockfile = Some(l.clone());
    }

    cfg.check_drift = !common.no_drift_check;
    common.drift.apply(&mut cfg)?;
    cfg.quiet = common.quiet;
    cfg.interactive = InteractivePolicy::from_process(
        common.interactive.policy(),
        project.and_then(|p| p.interactive),
    )?;
    common
        .request
        .apply(&mut cfg, project, common.config.as_deref())?;

    Ok(cfg)
}

/// The suite files to run: the ones given on the command line, else the
/// project's `suites`. A file named twice (`suites/` and `suites/a.rhai`)
/// is kept once, where it first appears: loading it twice would run its
/// suites twice under the same names.
fn suite_files(files: &[PathBuf], project: Option<&ProjectConfig>) -> Result<Vec<PathBuf>> {
    let files = match project {
        _ if !files.is_empty() => files.to_vec(),
        Some(p) if !p.suites.is_empty() => p.suites.iter().map(|s| p.resolve(s.path())).collect(),
        _ => bail!("no suite files given and no `suites` in apitest.nova"),
    };

    let mut seen = HashSet::new();
    Ok(files
        .into_iter()
        .filter(|f| seen.insert(std::fs::canonicalize(f).unwrap_or_else(|_| f.clone())))
        .collect())
}

/// Fails when two of the `loaded` suites, each paired with its file, share a
/// name. Suites are known by name alone (in reports, events, harness ids and
/// the TUI tree), so two of one name would be mixed up.
///
/// # Errors
///
/// Names the first shared name and the files of both suites.
fn unique_names<'a>(loaded: impl IntoIterator<Item = (&'a str, &'a Path)>) -> Result<()> {
    let mut first: HashMap<&str, &Path> = HashMap::new();
    for (name, file) in loaded {
        let Some(other) = first.insert(name, file) else {
            continue;
        };

        let place = if other == file {
            format!("in {}", file.display())
        } else {
            format!("in {} and {}", other.display(), file.display())
        };
        bail!(
            "two suites are named '{name}', {place}; suites are told apart by name, so rename one (its `Feature:` title, or the name given to `suite(...)`)"
        );
    }

    Ok(())
}

/// Each suite name of `loaded` with the file it came from, for [`unique_names`].
fn paired(loaded: &[(PathBuf, Vec<Suite>)]) -> impl Iterator<Item = (&str, &Path)> {
    loaded
        .iter()
        .flat_map(|(f, s)| s.iter().map(move |s| (s.name.as_str(), f.as_path())))
}

/// Loads every suite of the files to run (see [`suite_files`]), each paired
/// with its file.
///
/// # Errors
///
/// Fails when a file cannot be loaded or two suites share a name (see
/// [`unique_names`]).
fn load_files(
    files: &[PathBuf],
    project: Option<&ProjectConfig>,
    opts: &LoadOptions,
) -> Result<Vec<(PathBuf, Vec<Suite>)>> {
    let mut loaded = vec![];
    for f in suite_files(files, project)? {
        let suites = load_suites(&f, opts)?;
        loaded.push((f, suites));
    }

    unique_names(paired(&loaded))?;
    Ok(loaded)
}

/// Loads every suite of the files to run (see [`load_files`]).
fn load_all(
    files: &[PathBuf],
    project: Option<&ProjectConfig>,
    opts: &LoadOptions,
) -> Result<Vec<Suite>> {
    Ok(load_files(files, project, opts)?
        .into_iter()
        .flat_map(|(_, s)| s)
        .collect())
}

/// [`load_all`] for a run, which also warns on stderr when `--tags` selected
/// no scenario, or when no `.feature` file was there to apply it to. Also
/// returns the file each suite came from, by suite name, and puts the
/// `requires:` of the project's `suites:` entries on `cfg` by suite name.
fn load_tagged(
    files: &[PathBuf],
    project: Option<&ProjectConfig>,
    opts: &LoadOptions,
    cfg: &mut RunConfig,
) -> Result<(Vec<Suite>, HashMap<String, PathBuf>)> {
    let loaded = load_files(files, project, opts)?;
    // Scenarios selected from `.feature` files, once one was loaded.
    let mut scenarios = None;
    for (f, suites) in &loaded {
        if f.extension().is_some_and(|e| e == "feature") {
            *scenarios.get_or_insert(0) += suites.iter().map(|s| s.tests.len()).sum::<usize>();
        }
    }

    match (&opts.tags, scenarios) {
        (Some(t), Some(0)) => eprintln!("warning: --tags \"{t}\" selected no scenario"),
        (Some(t), None) => eprintln!(
            "warning: --tags \"{t}\" has no effect: it applies to .feature files, and none was loaded"
        ),
        _ => {}
    }

    let mut origins = HashMap::new();
    let mut suites = vec![];
    for (f, loaded) in loaded {
        origins.extend(loaded.iter().map(|s| (s.name.clone(), f.clone())));
        suites.extend(loaded);
    }

    if let Some(p) = project {
        cfg.suite_requires = p.suite_requires(&origins);
    }

    Ok((suites, origins))
}

/// The project whose other suites [`drift::check_targets`] must also look at:
/// only when files were given, since otherwise every project suite is loaded.
fn extra_project<'a>(
    files: &[PathBuf],
    project: Option<&'a ProjectConfig>,
) -> Option<&'a ProjectConfig> {
    project.filter(|_| !files.is_empty())
}

/// Writes `content` to `path`, creating missing parent directories.
fn write(path: &Path, content: &str) -> Result<()> {
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(d)?;
    }

    std::fs::write(path, content).with_context(|| format!("writing {}", path.display()))
}

/// Runs a subcommand; `Ok(false)` means it ran but something failed. Output
/// is masked with `redactor`.
async fn run(cli: Cli, redactor: &Redactor) -> Result<bool> {
    match cli.cmd {
        Cmd::Run(mut args) => {
            args.files = targets::sort(&mut args.common.config, args.files)?;
            run_tests(args, redactor, cli.color).await
        }
        #[cfg(feature = "tui")]
        Cmd::Tui(mut args) => {
            args.files = targets::sort(&mut args.common.config, args.files)?;
            tui::run(args, redactor, cli.color).await
        }
        Cmd::Load(args) => run_load_test(args, redactor, cli.color).await,
        Cmd::Setup { common } => run_setup(&common, redactor, cli.color).await,
        Cmd::Teardown { common } => run_teardown(&common, redactor, cli.color).await,
        Cmd::Call(args) => call::call(args, redactor).await,
        Cmd::Trust(args) => trust::trust(&args),
        Cmd::Check { files, mut common } => {
            let files = targets::sort(&mut common.config, files)?;
            let project = project_or_below(&mut common, &files)?;
            let files = suite_files(&files, project.as_ref())?;
            check::check(&files, lockfile(&common, project.as_ref()).as_deref())
        }
        Cmd::Contract {
            cmd: ContractCmd::Check { files, mut common },
        } => {
            let files = targets::sort(&mut common.config, files)?;
            let project = project_or_below(&mut common, &files)?;
            contract_check(&files, &common, project, redactor).await
        }
        Cmd::Contract {
            cmd:
                ContractCmd::Pin {
                    contract,
                    prune,
                    common,
                },
        } => {
            let lockfile = lockfile(&common, project(&common)?.as_ref())
                .ok_or_else(|| anyhow!("no lockfile: pass --lockfile or run inside a project"))?;
            check::pin(&lockfile, contract.as_deref(), prune)
        }
        Cmd::Contract {
            cmd:
                ContractCmd::Diff {
                    pinned,
                    candidate,
                    mode,
                },
        } => contract_diff(&pinned, &candidate, &mode),
    }
}

/// `apitest run`: runs every suite, prints the reports and writes the
/// requested `JUnit`/JSON files. Every variable the configured actors use must
/// resolve before any suite starts.
async fn run_tests(mut args: RunArgs, redactor: &Redactor, color: ColorChoice) -> Result<bool> {
    // Before the config: it holds the sink, which must go first for the
    // writer to see the end of the queue.
    let (writer, sink) = events::Writer::start(args.events.as_ref())?;
    let project = project_or_below(&mut args.common, &args.files)?;
    let mut cfg = run_config(&args.common, project.as_ref(), redactor)?;
    cfg.events = sink;
    cfg.check_variables()?;
    cfg.only = args.only;
    cfg.update_lock = args.update_lock;
    if let Some(n) = args.max_parallel {
        cfg.max_parallel = n;
    }

    // Checked up front: only `.feature` files read it, so a run without one
    // would never report a typo in it.
    if let Some(t) = &args.tags {
        apitest::cucumber::TagFilter::parse(t).context("--tags")?;
    }

    // Explicit suite files or tags run part of the project: the lockfile
    // update must not drop the usage of the rest.
    let partial = !args.files.is_empty() || args.tags.is_some();
    let opts = LoadOptions {
        js_workers: project.as_ref().and_then(|p| p.js_workers).unwrap_or(2),
        tags: args.tags,
    };
    let (suites, _) = load_tagged(&args.files, project.as_ref(), &opts, &mut cfg)?;
    drift::check_targets(&cfg, &suites, extra_project(&args.files, project.as_ref()))?;

    cancel_on_ctrl_c(cfg.cancel.clone(), || {});
    let color = use_color(color, &std::io::stdout());
    // No test selected: nothing to set up for.
    let selected = suites.iter().any(|s| selects_tests(s, &cfg));
    let session = if selected {
        lifecycle::begin(project.as_ref(), &cfg, color).await?
    } else {
        None
    };
    let setup = match &session {
        Some(s) => s.setup(&cfg).await,
        None => Ok(()),
    };
    let (owned, c) = (suites.clone(), cfg.clone());
    let started = Instant::now();
    let (reports, setup) = observe_run(&suites, &cfg, async move {
        let out = run_and_print(&owned, &c, setup, color).await;
        let passed = out.0.iter().all(apitest::SuiteReport::passed);
        (out, passed)
    })
    .await;
    // Measured here, so the report files agree with the printed summary.
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    // Nothing selected: the suites already say so, a summary of zeros adds nothing.
    if selected {
        print_summary(&reports, wall_ms, cfg.quiet, color);
    }

    // A setup that failed half-way is never kept.
    let torn_down = match session {
        Some(s) => s.end(&cfg, args.keep && setup.is_ok()).await,
        None => true,
    };

    // Reports and lockfile first: a failed events file must not cost them.
    let written = write_reports(&reports, wall_ms, args.reports, project.as_ref())
        .and_then(|()| update_lock(&cfg, &suites, &reports, partial));
    if let Some(w) = writer {
        w.finish()?;
    }

    written?;

    // Agrees with `RunFinished`: a Ctrl-C after the last test does not fail the run.
    let cancelled = cfg.cancel.cut_short();
    Ok(torn_down && !cancelled && reports.iter().all(apitest::SuiteReport::passed))
}

/// Prints the run summary of `reports` after the last suite, with the
/// run's wall time `wall_ms`; `brief` (`--quiet`) keeps its headline only.
fn print_summary(reports: &[apitest::SuiteReport], wall_ms: f64, brief: bool, color: bool) {
    print!(
        "{}",
        apitest::RunSummary::from(reports).render(wall_ms, brief, color)
    );
}

/// With `--update-lock`, writes the run's usage to the lockfile if the run
/// passed and says whether it did. `partial` runs keep the recorded usage of
/// what they did not run.
///
/// # Errors
///
/// Fails if the lockfile cannot be read or written.
fn update_lock(
    cfg: &RunConfig,
    suites: &[Suite],
    reports: &[apitest::SuiteReport],
    partial: bool,
) -> Result<()> {
    let Some(path) = cfg.lockfile.as_ref().filter(|_| cfg.update_lock) else {
        return Ok(());
    };

    match update_lockfile(cfg, suites, reports, partial)? {
        None => eprintln!("updated {}", path.display()),
        Some(reason) => eprintln!("lockfile not updated: {reason}"),
    }

    Ok(())
}

/// Cancels the run on the first Ctrl-C, so its cleanups still run, and
/// on the second calls `before_exit` and exits at once with `130`.
fn cancel_on_ctrl_c(cancel: apitest::Cancel, before_exit: fn()) {
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }

        cancel.cancel();
        eprintln!("cancelled: finishing cleanups (press Ctrl-C again to exit at once)");
        if tokio::signal::ctrl_c().await.is_ok() {
            before_exit();
            std::process::exit(130);
        }
    });
}

/// Runs the suites of `apitest run` after the run setup, printing each report,
/// or skips them when `setup` failed. The run fixtures are set up before the
/// first suite and torn down after the last, whose report carries their
/// teardown failures ([`run_suites_reporting`]). Returns the reports and the
/// setup outcome including the run fixtures.
async fn run_and_print(
    suites: &[Suite],
    cfg: &RunConfig,
    setup: Result<()>,
    color: bool,
) -> (Vec<apitest::SuiteReport>, Result<()>) {
    // miette on the terminal; the JUnit and JSON reports stay plain.
    let print = |r: &apitest::SuiteReport| print!("{}", r.render_terminal(color));
    let e = match setup {
        Ok(()) => return run_suites_reporting(suites, cfg, print).await,
        Err(e) => e,
    };

    let reports = suites
        .iter()
        .map(|s| {
            if e.is::<lifecycle::SetupSkipped>() {
                skip_suite_unasked(s, cfg, &e.to_string())
            } else {
                skip_suite(s, cfg, &e)
            }
        })
        .inspect(print)
        .collect();
    (reports, Err(e))
}

/// Writes the `JUnit`, JSON, HTML and Markdown reports of a run, to the
/// paths given on the command line or else the project's `reports`.
/// `wall_ms` is the run's wall time, for the summaries in HTML and Markdown.
fn write_reports(
    reports: &[apitest::SuiteReport],
    wall_ms: f64,
    args: ReportArgs,
    project: Option<&ProjectConfig>,
) -> Result<()> {
    let path = |flag: Option<PathBuf>, configured: fn(&Reports) -> Option<&PathBuf>| {
        flag.or_else(|| project.and_then(|p| configured(&p.reports).map(|f| p.resolve(f))))
    };
    // Renders a report only when it is asked for.
    let emit = |path: Option<PathBuf>, render: &dyn Fn() -> Result<String>| -> Result<()> {
        if let Some(p) = path {
            write(&p, &render()?)?;
            eprintln!("wrote {}", p.display());
        }

        Ok(())
    };
    emit(path(args.junit, |r| r.junit.as_ref()), &|| {
        Ok(junit_xml(reports))
    })?;
    emit(path(args.json, |r| r.json.as_ref()), &|| {
        Ok(serde_json::to_string_pretty(reports)?)
    })?;
    emit(path(args.html, |r| r.html.as_ref()), &|| {
        Ok(html_report(reports, wall_ms))
    })?;
    emit(path(args.markdown, |r| r.markdown.as_ref()), &|| {
        Ok(markdown_report(reports, wall_ms))
    })?;
    Ok(())
}

/// `apitest setup`: runs the `setup:` steps and leaves them in place for
/// later runs, until `apitest teardown`. A failed step tears down again. The
/// project's `requires:` must be met first.
async fn run_setup(common: &Common, redactor: &Redactor, color: ColorChoice) -> Result<bool> {
    let project = project(common)?;
    let cfg = run_config(common, project.as_ref(), redactor)?;
    // Registers every secret that resolves, for the steps' output; only
    // `requires:` must be met to set up.
    let _ = cfg.check_variables();
    cfg.check_required()?;
    let color = use_color(color, &std::io::stdout());
    let Some(session) = lifecycle::begin(project.as_ref(), &cfg, color).await? else {
        bail!("no `setup` or `teardown` in apitest.nova");
    };
    match session.setup(&cfg).await {
        Ok(()) => Ok(session.end(&cfg, true).await),
        Err(e) => {
            eprintln!("{}", render_error(&e, redactor, color).trim_end());
            session.end(&cfg, false).await;
            Ok(false)
        }
    }
}

/// `apitest teardown`: runs the teardown steps an earlier command recorded,
/// or the configured ones when nothing is recorded.
async fn run_teardown(common: &Common, redactor: &Redactor, color: ColorChoice) -> Result<bool> {
    let project = project(common)?;
    let cfg = run_config(common, project.as_ref(), redactor)?;
    // Registers every secret that resolves, for the steps' output; a
    // teardown runs even when some variables don't.
    let _ = cfg.check_variables();
    let color = use_color(color, &std::io::stdout());
    let Some(session) = lifecycle::open(project.as_ref(), color)? else {
        bail!("no `setup` or `teardown` in apitest.nova");
    };

    session.teardown_left(&cfg).await
}

/// The scenario of `apitest load`: test `test` under `profile`.
///
/// # Errors
///
/// Fails on an invalid executor flag or threshold.
fn scenario(test: &str, profile: &Profile) -> Result<Scenario> {
    let mut scenario = Scenario::new(test, executor(profile)?);
    for t in &profile.thresholds {
        scenario.thresholds.push(Threshold::parse(t)?);
    }

    Ok(scenario)
}

/// The suite of `apitest load` that holds the scenario's test, after the
/// drift check, with the `requires:` of its `suites:` entry put on `cfg`.
fn load_suite(
    args: &LoadArgs,
    project: Option<&ProjectConfig>,
    cfg: &mut RunConfig,
    scenario: &Scenario,
) -> Result<Suite> {
    let suites = load_suites(
        &args.file,
        &LoadOptions {
            js_workers: max_vus(&scenario.executor).max(1),
            ..LoadOptions::default()
        },
    )?;
    unique_names(
        suites
            .iter()
            .map(|s| (s.name.as_str(), args.file.as_path())),
    )?;
    drift::check_targets(cfg, &suites, project)?;
    let s = pick_suite(suites, args.suite.as_deref())?;
    if let Some(p) = project {
        cfg.suite_requires = p.suite_requires([(&s.name, &args.file)]);
    }

    Ok(s)
}

/// `apitest load`: runs one test as a load scenario and checks its thresholds.
/// Every variable the configured actors use must resolve first. A suite that
/// misses a variable it needs (`requires:`) is skipped, which fails the run. The first
/// Ctrl-C stops the scenario as in `apitest run` and fails the run.
async fn run_load_test(args: LoadArgs, redactor: &Redactor, color: ColorChoice) -> Result<bool> {
    // Before the config: it holds the sink, which must go first for the
    // writer to see the end of the queue.
    let (writer, sink) = events::Writer::start(args.events.as_ref())?;
    let project = project(&args.common)?;
    let mut cfg = run_config(&args.common, project.as_ref(), redactor)?;
    cfg.events = sink;
    cfg.check_variables()?;
    cfg.validate_every = args.profile.validate_every;
    cfg.quiet = true;
    // A load run never asks: a `pause:` step in setup stops it, one in teardown is passed over.
    cfg.interactive = InteractivePolicy::Skip;

    let scenario = scenario(&args.test, &args.profile)?;

    let s = load_suite(&args, project.as_ref(), &mut cfg, &scenario)?;

    cancel_on_ctrl_c(cfg.cancel.clone(), || {});
    let color = use_color(color, &std::io::stdout());
    // A suite that misses a variable is skipped by `run_load`; nothing to set up for it.
    let session = match cfg.suite_unmet(&s) {
        Some(_) => None,
        None => lifecycle::begin(project.as_ref(), &cfg, color).await?,
    };
    let setup = match &session {
        Some(session) => session.setup(&cfg).await,
        None => Ok(()),
    };
    if let Err(mut e) = setup {
        if e.is::<lifecycle::SetupSkipped>() {
            e = e.context(
                "load runs cannot pause for a person; set up first with `apitest setup`, which can ask",
            );
        }

        eprintln!("{}", render_error(&e, redactor, color).trim_end());
        if let Some(session) = session {
            session.end(&cfg, false).await;
        }

        return Ok(false);
    }

    let report = run_load(&LoadPlan::new(s).scenario(scenario), &cfg).await;
    print!("{}", report.render());
    let torn_down = match session {
        Some(session) => session.end(&cfg, args.keep).await,
        None => true,
    };
    // A load run sends no `RunFinished`: the stream ends with the last sink.
    drop(cfg);
    // The report first: a failed events file must not cost it.
    let written = match args.json {
        Some(p) => serde_json::to_string_pretty(&report)
            .map_err(anyhow::Error::from)
            .and_then(|json| write(&p, &json)),
        None => Ok(()),
    };
    if let Some(w) = writer {
        w.finish()?;
    }

    written?;

    Ok(torn_down && !report.cancelled && report.passed())
}

/// Chooses the executor: `--stages` wins over `--iterations`, which wins over
/// a constant-VU `--duration`. Flags the chosen executor does not read are
/// named on stderr (see [`ignored_flags`]).
pub(crate) fn executor(args: &Profile) -> Result<Executor> {
    let ignored = ignored_flags(args);
    if !ignored.is_empty() {
        let by = if args.stages.is_some() {
            "--stages"
        } else {
            "--iterations"
        };
        eprintln!(
            "warning: {by} sets the load profile; ignoring {}",
            ignored.join(" and ")
        );
    }

    let vus = args.vus.unwrap_or(DEFAULT_VUS);
    if let Some(st) = &args.stages {
        return Ok(Executor::RampingVus {
            stages: parse_stages(st)?,
        });
    }

    if let Some(n) = args.iterations {
        return Ok(Executor::Iterations { vus, iterations: n });
    }

    Ok(Executor::ConstantVus {
        vus,
        duration: parse_duration(args.duration.as_deref().unwrap_or(DEFAULT_DURATION))?,
    })
}

/// The executor flags that were given but have no effect: next to `--stages`
/// all the others, next to `--iterations` the `--duration`.
fn ignored_flags(args: &Profile) -> Vec<&'static str> {
    let given = [
        ("--vus", args.vus.is_some() && args.stages.is_some()),
        (
            "--iterations",
            args.iterations.is_some() && args.stages.is_some(),
        ),
        (
            "--duration",
            args.duration.is_some() && (args.stages.is_some() || args.iterations.is_some()),
        ),
    ];

    given
        .into_iter()
        .filter_map(|(flag, ignored)| ignored.then_some(flag))
        .collect()
}

/// Parses `--stages` such as `10s:20,30s:20,10s:0` (`duration:target VUs`).
fn parse_stages(spec: &str) -> Result<Vec<Stage>> {
    spec.split(',')
        .map(|s| {
            let (d, t) = s
                .trim()
                .split_once(':')
                .ok_or_else(|| anyhow!("stage '{s}' must be duration:target"))?;
            Ok(Stage {
                duration: parse_duration(d)?,
                target: t.parse()?,
            })
        })
        .collect()
}

/// Peak number of concurrent VUs the executor will run (one JS runtime each).
fn max_vus(executor: &Executor) -> usize {
    match executor {
        Executor::RampingVus { stages } => stages.iter().map(|s| s.target).max().unwrap_or(1),
        Executor::ConstantVus { vus, .. } | Executor::Iterations { vus, .. } => *vus,
    }
}

/// Picks the suite called `name`, or the first one when no name is given.
fn pick_suite(mut suites: Vec<Suite>, name: Option<&str>) -> Result<Suite> {
    match name {
        Some(name) => {
            let i = suites
                .iter()
                .position(|s| s.name == name)
                .ok_or_else(|| anyhow!("no suite '{name}'"))?;
            Ok(suites.swap_remove(i))
        }
        None => suites
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("no suites in file")),
    }
}

/// `apitest contract check`: diffs each suite's live specs against their pins.
/// Target URLs, versions and findings are masked like reports.
async fn contract_check(
    files: &[PathBuf],
    common: &Common,
    project: Option<ProjectConfig>,
    redactor: &Redactor,
) -> Result<bool> {
    let cfg = run_config(common, project.as_ref(), redactor)?;
    let suites = load_all(files, project.as_ref(), &LoadOptions::default())?;
    drift::check_targets(&cfg, &suites, extra_project(files, project.as_ref()))?;

    let mut ok = true;
    for s in &suites {
        let name = redactor.redact(&s.name);
        for mut d in check_drift(&s.contracts, &cfg).await? {
            d.redact(redactor);
            println!(
                "{} / {}: pinned v{} vs {} v{} ({}) → {}",
                name,
                d.contract,
                d.pinned_version,
                d.target,
                d.live_version,
                d.source,
                verdict(&d)
            );
            print_findings(&d);
            ok &= !d.is_breaking();
        }
    }

    Ok(ok)
}

/// `apitest contract diff`: diffs a candidate spec file against a pinned one
/// under compatibility `mode`.
fn contract_diff(pinned: &Path, candidate: &Path, mode: &str) -> Result<bool> {
    let c = Contract::pinned("pinned", pinned)?.mode(mode.parse()?);
    let live = Spec::from_file(candidate)?;
    let d = c.diff(&live, None, &candidate.display().to_string());
    println!(
        "pinned v{} → candidate v{}: {}",
        d.pinned_version,
        d.live_version,
        verdict(&d)
    );
    print_findings(&d);

    Ok(!d.is_breaking())
}

/// One-word verdict for a drift report.
fn verdict(d: &DriftReport) -> &'static str {
    if d.is_breaking() {
        "BREAKING"
    } else {
        "compatible"
    }
}

/// Prints each finding of `d` on its own indented line.
fn print_findings(d: &DriftReport) {
    for f in &d.findings {
        println!(
            "  {:?} {} @ {}: {}",
            f.severity, f.operation, f.location, f.message
        );
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use clap::CommandFactory as _;

    /// An events file that cannot be written does not cost a run or a load
    /// run its report files: they are written, then the error comes back.
    /// `/dev/full` takes the file but fails every write.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_events_write_keeps_the_reports() {
        use clap::Parser as _;

        let dir =
            std::env::temp_dir().join(format!("apitest-cli-events-full-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let suite = dir.join("s.rhai");
        std::fs::write(&suite, r#"let s = suite("s"); s.test("t", |cx| {}); s"#).unwrap();
        let (suite, junit, json) = (
            suite.display().to_string(),
            dir.join("junit.xml"),
            dir.join("load.json"),
        );
        let run = |args: &[&str]| {
            let cli = super::Cli::try_parse_from(args).unwrap();
            Box::pin(async move { Box::pin(super::run(cli, &super::Redactor::default())).await })
        };

        let events = ["--events", "ndjson=/dev/full"];
        let junit_arg = ["--junit", junit.to_str().unwrap()];
        let ran = run(&[&["apitest", "run", &suite][..], &events, &junit_arg].concat()).await;
        let json_arg = ["--json", json.to_str().unwrap()];
        let load = [
            "apitest",
            "load",
            &suite,
            "--test",
            "t",
            "--iterations",
            "1",
        ];
        let loaded = run(&[&load[..], &events, &json_arg].concat()).await;
        let files = (junit.exists(), json.exists());
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(ran.is_err() && loaded.is_err(), "{ran:?} {loaded:?}");
        assert_eq!(files, (true, true));
    }

    #[test]
    fn suites_of_one_name_are_rejected_with_both_files() {
        let names = |pairs: &'static [(&'static str, &'static str)]| {
            pairs.iter().map(|&(n, f)| (n, Path::new(f)))
        };

        assert!(super::unique_names(names(&[("a", "a.rhai"), ("b", "a.rhai")])).is_ok());

        let e = super::unique_names(names(&[
            ("billing", "billing.rhai"),
            ("Checkout", "a.feature"),
            ("Checkout", "b.feature"),
        ]))
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("two suites are named 'Checkout', in a.feature and b.feature"),
            "{e}"
        );
        assert!(e.contains("rename one"), "{e}");

        let e = super::unique_names(names(&[("s", "s.js"), ("s", "s.js")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("named 's', in s.js;"), "{e}");
    }

    #[test]
    fn a_file_named_twice_is_loaded_once() {
        let files = ["a.rhai", "b.rhai", "a.rhai"].map(PathBuf::from);
        let kept = super::suite_files(&files, None).unwrap();
        assert_eq!(kept, ["a.rhai", "b.rhai"].map(PathBuf::from));
    }

    #[test]
    fn flags_of_every_subcommand_are_consistent() {
        // Catches clashing flag and group names, which clap only reports at runtime.
        super::Cli::command().debug_assert();
    }

    /// The `load` arguments of a command line.
    fn load_args(args: &[&str]) -> super::LoadArgs {
        use clap::Parser as _;

        let line = ["apitest", "load", "s.js", "-t", "t"].iter().chain(args);
        match super::Cli::try_parse_from(line).map(|cli| cli.cmd) {
            Ok(super::Cmd::Load(args)) => args,
            Ok(_) => panic!("not a load command"),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn the_last_single_value_flag_wins_and_repeatable_flags_collect() {
        // A wrapper's defaults first, the caller's overrides after them.
        let args = load_args(&[
            "--duration",
            "30s",
            "--vus",
            "5",
            "--threshold",
            "http.p95 < 1s",
            "--duration",
            "2m",
            "--vus",
            "50",
            "--threshold",
            "iterations.error_rate < 1%",
            "-t",
            "other",
        ]);

        assert_eq!(args.profile.duration.as_deref(), Some("2m"));
        assert_eq!(args.profile.vus, Some(50));
        assert_eq!(args.test, "other");
        assert_eq!(
            args.profile.thresholds,
            ["http.p95 < 1s", "iterations.error_rate < 1%"]
        );
    }

    #[test]
    fn executor_flags_without_effect_are_named() {
        assert_eq!(super::ignored_flags(&load_args(&[]).profile), [""; 0]);
        assert_eq!(
            super::ignored_flags(&load_args(&["--vus", "5", "--duration", "1m"]).profile),
            [""; 0]
        );
        // Iterations run on the VUs, but not for a duration.
        assert_eq!(
            super::ignored_flags(
                &load_args(&["--vus", "5", "--iterations", "9", "--duration", "1m"]).profile
            ),
            ["--duration"]
        );
        assert_eq!(
            super::ignored_flags(
                &load_args(&[
                    "--stages",
                    "1s:2",
                    "--vus",
                    "5",
                    "--iterations",
                    "9",
                    "--duration",
                    "1m"
                ])
                .profile
            ),
            ["--vus", "--iterations", "--duration"]
        );
    }
}
