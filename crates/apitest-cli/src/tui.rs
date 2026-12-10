//! `apitest tui`: the suites of `apitest run`, loaded and checked the same
//! way, run in the full-screen UI of `apitest-tui`.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use clap::ColorChoice;

use apitest::config::ProjectConfig;
use apitest::redact::Redactor;
use apitest::runner::selects_tests;
use apitest::script::LoadOptions;

use crate::{
    Common, drift, extra_project, lifecycle, load_tagged, project_or_below, run_config, use_color,
};

/// Arguments of `apitest tui`.
#[derive(clap::Args)]
pub(crate) struct Args {
    /// Suite files (.rhai, .js, .feature), directories of them, or a directory holding an apitest.nova, or the file itself. Default: `suites` from the config.
    pub(crate) files: Vec<PathBuf>,
    /// Shared options.
    #[command(flatten)]
    pub(crate) common: Common,
    /// Only run tests whose name contains this (repeatable).
    #[arg(long)]
    only: Vec<String>,
    /// Cucumber tag expression for .feature files, e.g. "@smoke and not @slow".
    /// Scenarios that don't match are left out.
    #[arg(long)]
    tags: Option<String>,
    /// Maximum number of parallel tests (default from config).
    #[arg(long)]
    max_parallel: Option<usize>,
    /// Directory finished runs are kept in, for baselines and opening earlier
    /// runs. Default: .apitest/runs next to apitest.nova, else in the current
    /// directory.
    #[arg(long, value_name = "DIR")]
    history_dir: Option<PathBuf>,
    /// Write no run files.
    #[arg(long, conflicts_with = "history_dir")]
    no_history: bool,
}

/// The directory runs are kept in: `--history-dir`, else `.apitest/runs`
/// next to the project's config, else in the current directory; `None`
/// with `--no-history`.
fn history_dir(args: &Args, project: Option<&ProjectConfig>) -> Option<PathBuf> {
    if args.no_history {
        return None;
    }

    let default = || {
        project
            .map_or_else(PathBuf::new, |p| p.root.clone())
            .join(".apitest/runs")
    };
    Some(args.history_dir.clone().unwrap_or_else(default))
}

/// Loads and checks the suites as `apitest run` does, sets up the project's
/// `setup:` steps once, runs the UI, and tears them down after it. Reruns in
/// the UI reuse that setup, as runs after `apitest setup` do.
///
/// # Errors
///
/// Fails without a terminal or under a coding agent, and on everything
/// `apitest run` fails on before its first test.
pub(crate) async fn run(mut args: Args, redactor: &Redactor, color: ColorChoice) -> Result<bool> {
    let project = project_or_below(&mut args.common, &args.files)?;
    let mut cfg = run_config(&args.common, project.as_ref(), redactor)?;
    cfg.check_variables()?;
    let history = history_dir(&args, project.as_ref());
    cfg.only = args.only;
    if let Some(n) = args.max_parallel {
        cfg.max_parallel = n;
    }

    if let Some(t) = &args.tags {
        apitest::cucumber::TagFilter::parse(t).context("--tags")?;
    }

    let opts = LoadOptions {
        js_workers: project.as_ref().and_then(|p| p.js_workers).unwrap_or(2),
        tags: args.tags.clone(),
    };
    let (suites, files) = load_tagged(&args.files, project.as_ref(), &opts)?;
    drift::check_targets(&cfg, &suites, extra_project(&args.files, project.as_ref()))?;

    let color = use_color(color, &std::io::stdout());
    let session = if suites.iter().any(|s| selects_tests(s, &cfg)) {
        lifecycle::begin(project.as_ref(), &cfg, color).await?
    } else {
        None
    };
    let setup = match &session {
        Some(s) => s.setup(&cfg).await,
        None => Ok(()),
    };
    if let Err(e) = setup {
        if let Some(s) = session {
            s.end(&cfg, false).await;
        }
        return Err(e);
    }

    let ui = apitest_tui::run(apitest_tui::Options {
        suites,
        cfg: cfg.clone(),
        files,
        history,
        tags: args.tags,
        regression: project
            .as_ref()
            .map(|p| p.tui.regression.clone())
            .unwrap_or_default(),
    })
    .await;
    let torn_down = match session {
        Some(s) => s.end(&cfg, false).await,
        None => true,
    };

    ui.map(|()| torn_down)
}
