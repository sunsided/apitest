//! `apitest tui`: the suites of `apitest run`, loaded and checked the same
//! way, run in the full-screen UI of `apitest-tui`.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use clap::ColorChoice;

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
    // Before any work: a refusal shouldn't wait for suites to load.
    apitest_tui::preflight()?;
    let project = project_or_below(&mut args.common, &args.files)?;
    let mut cfg = run_config(&args.common, project.as_ref(), redactor)?;
    cfg.check_variables()?;
    cfg.only = args.only;
    if let Some(n) = args.max_parallel {
        cfg.max_parallel = n;
    }

    if let Some(t) = &args.tags {
        apitest::cucumber::TagFilter::parse(t).context("--tags")?;
    }

    let opts = LoadOptions {
        js_workers: project.as_ref().and_then(|p| p.js_workers).unwrap_or(2),
        tags: args.tags,
    };
    let suites = load_tagged(&args.files, project.as_ref(), &opts)?;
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
    })
    .await;
    let torn_down = match session {
        Some(s) => s.end(&cfg, false).await,
        None => true,
    };

    ui.map(|()| torn_down)
}
