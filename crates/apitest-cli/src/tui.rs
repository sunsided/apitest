//! `apitest tui`: the suites of `apitest run`, loaded and checked the same
//! way, run in the full-screen UI of `apitest-tui`.

use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use clap::ColorChoice;

use apitest::config::ProjectConfig;
use apitest::contract::SpecSource;
use apitest::load::Threshold;
use apitest::redact::Redactor;
use apitest::runner::{RunConfig, selects_tests};
use apitest::script::LoadOptions;
use apitest::suite::Suite;
use apitest_tui::{LoadProfile, Loaded, Watch, Watched};

use crate::{
    Common, Profile, drift, executor, extra_project, lifecycle, load_tagged, project_or_below,
    run_config, suite_files, use_color,
};

/// Arguments of `apitest tui`.
#[derive(clap::Args, Clone)]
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
    /// Start in watch mode: rerun when a suite file, apitest.nova, a .env file
    /// or a local spec file changes. `w` turns it on and off.
    #[arg(long)]
    watch: bool,
    /// Leave the mouse to the terminal: no clicks or wheel in the UI, but
    /// plain dragging selects text. With the mouse on, most terminals
    /// select text with Shift-drag.
    #[arg(long)]
    no_mouse: bool,
    /// How the Load tab's runs run, as for `apitest load`. Last: its help
    /// heading holds for the flags after it.
    #[command(flatten)]
    load: Profile,
}

/// The Load tab's profile from the profile flags.
///
/// # Errors
///
/// Fails on a stage, duration or threshold that does not parse.
fn load_profile(p: &Profile) -> Result<LoadProfile> {
    let thresholds = p.thresholds.iter().map(|t| Threshold::parse(t));
    Ok(LoadProfile {
        executor: executor(p)?,
        thresholds: thresholds.collect::<Result<_>>()?,
        validate_every: p.validate_every,
    })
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

/// Loads the project, the run configuration and the suites as `apitest run`
/// does, checks the drift targets, and names the files watch mode watches.
/// Watch mode calls it again on a change. The variables are left to the UI,
/// which shows unresolved ones on its Env tab instead of failing.
///
/// # Errors
///
/// Fails on everything `apitest run` fails on before its first test, except
/// unresolved variables.
fn load(args: &mut Args, redactor: &Redactor) -> Result<(Option<ProjectConfig>, Loaded)> {
    let project = project_or_below(&mut args.common, &args.files)?;
    let mut cfg = run_config(&args.common, project.as_ref(), redactor)?;
    cfg.only.clone_from(&args.only);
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
    let (suites, files) = load_tagged(&args.files, project.as_ref(), &opts, &mut cfg)?;
    drift::check_targets(&cfg, &suites, extra_project(&args.files, project.as_ref()))?;
    let paths = watched(args, project.as_ref(), &cfg, &suites)?;
    Ok((
        project,
        Loaded {
            suites,
            cfg,
            files,
            paths,
        },
    ))
}

/// The files watch mode watches: the suite files; and the project's config
/// file, the `.env` files the configuration reads, and the local spec files
/// of the suites' pinned contracts and of the drift targets.
///
/// # Errors
///
/// Fails without suite files, as loading does.
fn watched(
    args: &Args,
    project: Option<&ProjectConfig>,
    cfg: &RunConfig,
    suites: &[Suite],
) -> Result<Watched> {
    let mut config: Vec<PathBuf> = project
        .map(|p| {
            args.common
                .config
                .clone()
                .unwrap_or_else(|| p.root.join("apitest.nova"))
        })
        .into_iter()
        .collect();
    let env = args.common.request.vars.env_files(project);
    config.extend(env.into_iter().map(|f| f.path));
    let pinned = suites.iter().flat_map(|s| &s.contracts);
    config.extend(
        pinned
            .map(|c| c.spec_path.clone())
            .filter(|p| !p.as_os_str().is_empty()),
    );
    let targets = cfg.drift_targets.values().flat_map(|t| t.specs.values());
    config.extend(targets.filter_map(|s| match s {
        SpecSource::File(p) => Some(p.clone()),
        _ => None,
    }));
    Ok(Watched {
        suites: suite_files(&args.files, project)?,
        config,
    })
}

/// Watch mode's reload: [`load`] again. With `restart`, a load whose
/// variables resolve fails instead, asking for a restart, since the project's
/// steps were skipped at the start.
fn reloader(
    mut args: Args,
    redactor: Redactor,
    restart: bool,
) -> Box<dyn FnMut() -> Result<Loaded>> {
    Box::new(move || {
        let (_, loaded) = load(&mut args, &redactor)?;
        if restart && loaded.cfg.check_variables().is_ok() {
            bail!("the variables resolve now: quit and start again, so the setup: steps run");
        }

        Ok(loaded)
    })
}

/// Loads and checks the suites as `apitest run` does, sets up the project's
/// `setup:` steps once, runs the UI, and tears them down after it. Reruns in
/// the UI reuse that setup, as runs after `apitest setup` do, also after watch
/// mode reloaded the configuration. With unresolved variables, the steps
/// don't run and the UI opens on its Env tab; if the project has steps, a
/// reload that resolves the variables asks for a restart instead of running
/// without them.
///
/// # Errors
///
/// Fails without a terminal or under a coding agent, and on everything
/// `apitest run` fails on before its first test.
pub(crate) async fn run(mut args: Args, redactor: &Redactor, color: ColorChoice) -> Result<bool> {
    let load_profile = load_profile(&args.load)?;
    let (project, loaded) = load(&mut args, redactor)?;
    let history = history_dir(&args, project.as_ref());
    let Loaded {
        suites,
        cfg,
        files,
        paths,
    } = loaded;
    let resolved = cfg.check_variables().is_ok();
    let steps = project
        .as_ref()
        .is_some_and(|p| !p.setup.is_empty() || !p.teardown.is_empty());
    let restart = !resolved && steps;
    let reload = reloader(args.clone(), redactor.clone(), restart);

    let color = use_color(color, &std::io::stdout());
    // Two reasons to skip the project's steps: unresolved variables (the UI
    // opens on its Env tab), or a selection without tests (nothing to run).
    let selected = suites.iter().any(|s| selects_tests(s, &cfg));
    let session = if resolved && selected {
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
        partial: !args.files.is_empty() || args.tags.is_some(),
        tags: args.tags,
        regression: project
            .as_ref()
            .map(|p| p.tui.regression.clone())
            .unwrap_or_default(),
        watch: Some(Watch {
            on: args.watch,
            paths,
            reload,
        }),
        load: load_profile,
        mouse: !args.no_mouse,
    })
    .await;
    let torn_down = match session {
        Some(s) => s.end(&cfg, false).await,
        None => true,
    };

    ui.map(|()| torn_down)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use apitest::load::Executor;

    /// The profile flags of a `tui` command line.
    fn profile(args: &[&str]) -> super::Profile {
        use clap::Parser as _;

        let line = ["apitest", "tui"].iter().chain(args);
        match crate::Cli::try_parse_from(line).map(|cli| cli.cmd) {
            Ok(crate::Cmd::Tui(args)) => args.load,
            Ok(_) => panic!("not a tui command"),
            Err(e) => panic!("{e}"),
        }
    }

    /// `apitest tui` takes `apitest load`'s profile flags for its Load tab,
    /// with the same defaults, and fails on a threshold that doesn't parse.
    #[test]
    fn the_load_tab_takes_the_profile_flags_of_load() {
        let p = super::load_profile(&profile(&[])).unwrap();
        assert!(matches!(
            p.executor,
            Executor::ConstantVus { vus: 10, duration } if duration == Duration::from_secs(10)
        ));
        assert!(p.thresholds.is_empty());
        assert_eq!(p.validate_every, 100);

        let flags = [
            "--vus",
            "3",
            "--iterations",
            "50",
            "--threshold",
            "http.p95 < 300ms",
            "--validate-every",
            "7",
        ];
        let p = super::load_profile(&profile(&flags)).unwrap();
        assert!(matches!(
            p.executor,
            Executor::Iterations {
                vus: 3,
                iterations: 50
            }
        ));
        assert_eq!(p.thresholds[0].expr, "http.p95 < 300ms");
        assert_eq!(p.validate_every, 7);

        assert!(super::load_profile(&profile(&["--threshold", "p95 300"])).is_err());
    }
}
