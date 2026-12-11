//! `apitest tui`: the suites of `apitest run`, loaded and checked the same
//! way, run in the full-screen UI of [`event_loop`].

mod app;
mod baseline;
mod call_tab;
pub(crate) mod cargo;
mod contracts;
mod driver;
mod env_tab;
mod event_loop;
mod history;
mod json_tree;
mod keys;
mod load_tab;
mod model;
mod mouse;
mod prompt;
mod run_tab;
#[cfg(test)]
mod sample;
mod terminal;
mod timings;
mod tree;
mod ui;
mod watch;

pub(crate) use event_loop::preflight;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use clap::ColorChoice;

use apitest::config::{ProjectConfig, Regression};
use apitest::contract::SpecSource;
use apitest::load::Threshold;
use apitest::redact::Redactor;
use apitest::runner::{RunConfig, selects_tests};
use apitest::script::LoadOptions;
use apitest::suite::Suite;

use cargo::Cargo;
use event_loop::{Loaded, Watch};
use load_tab::LoadProfile;
use watch::Watched;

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
    /// `--cargo` and the flags that go with it.
    #[command(flatten)]
    cargo: CargoArgs,
    /// How the Load tab's runs run, as for `apitest load`. Last: its help
    /// heading holds for the flags after it.
    #[command(flatten)]
    load: Profile,
}

/// The flags of `apitest tui --cargo`.
#[derive(clap::Args, Clone)]
struct CargoArgs {
    /// Run Rust suites (`apitest::harness` test targets) under `cargo test`
    /// instead of loading suite files, following each test process's
    /// events. Arguments after `--` go to cargo; after a second `--`, to
    /// the test binaries.
    #[arg(long = "cargo", conflicts_with_all = ["files", "only", "tags", "max_parallel"])]
    on: bool,
    /// With --cargo: run this test target, as `cargo test --test`
    /// (repeatable).
    #[arg(long = "test", value_name = "NAME", requires = "on")]
    targets: Vec<String>,
    /// With --cargo: run under `cargo nextest run` instead of `cargo test`.
    #[arg(long, requires = "on")]
    nextest: bool,
    /// With --cargo, on Unix: the directory the event socket's private
    /// directory goes in. Default: `$XDG_RUNTIME_DIR`, else `$TMPDIR`, else
    /// /tmp.
    #[arg(long, value_name = "DIR", requires = "on")]
    socket_dir: Option<PathBuf>,
    /// With --cargo: arguments for cargo, then after `--` for the test
    /// binaries.
    #[arg(last = true, value_name = "CARGO ARGS", requires = "on")]
    trailing: Vec<String>,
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

/// `apitest tui`: Rust suites under cargo with `--cargo` ([`run_cargo`]),
/// else suite files ([`run_suites`]).
///
/// # Errors
///
/// As those fail.
pub(crate) async fn run(args: Args, redactor: &Redactor, color: ColorChoice) -> Result<bool> {
    if args.cargo.on {
        let c = &args.cargo;
        let mut parts = c.trailing.splitn(2, |a| a == "--");
        let cargo_args = parts.next().unwrap_or_default().to_vec();
        let test_args = parts.next().unwrap_or_default().to_vec();
        let mut cargo = Cargo::new(c.nextest, c.targets.clone(), cargo_args, test_args);
        cargo.socket_dir.clone_from(&c.socket_dir);
        let ui = CargoUi {
            root: std::env::current_dir()?,
            history: history_dir(&args, None),
            watch: args.watch,
            mouse: !args.no_mouse,
        };
        run_cargo(cargo, ui).await
    } else {
        run_suites(args, redactor, color).await
    }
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
async fn run_suites(mut args: Args, redactor: &Redactor, color: ColorChoice) -> Result<bool> {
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

    let ui = event_loop::run(event_loop::Options {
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
        cargo: None,
    })
    .await;
    let torn_down = match session {
        Some(s) => s.end(&cfg, false).await,
        None => true,
    };

    ui.map(|()| torn_down)
}

/// How the UI of a `--cargo` run is set up besides the cargo command.
pub(crate) struct CargoUi {
    /// The directory whose crate sources watch mode watches.
    pub(crate) root: PathBuf,
    /// Where runs are kept, if anywhere.
    pub(crate) history: Option<PathBuf>,
    /// Whether to start in watch mode.
    pub(crate) watch: bool,
    /// Whether the UI takes the mouse.
    pub(crate) mouse: bool,
}

/// `apitest tui --cargo` and `cargo apitest`: no suites to load and no
/// project steps; `cargo` builds and runs the test targets, and watch mode
/// watches the crate sources under the root of `ui` and those of the path
/// dependencies outside it.
///
/// # Errors
///
/// Fails as the UI does, when the listener can't be bound, and when the
/// sources can't be listed.
pub(crate) async fn run_cargo(cargo: Cargo, ui: CargoUi) -> Result<bool> {
    cargo::check_listener(cargo.socket_dir.clone())?;

    let mut roots = vec![ui.root];
    roots.extend(path_deps(&cargo.program, &roots[0]));
    let paths = sources(&roots)?;
    let reload = move || {
        Ok(Loaded {
            suites: vec![],
            cfg: RunConfig::default(),
            files: HashMap::new(),
            paths: sources(&roots)?,
        })
    };
    event_loop::run(event_loop::Options {
        suites: vec![],
        cfg: RunConfig::default(),
        files: HashMap::new(),
        history: ui.history,
        tags: None,
        partial: false,
        regression: Regression::default(),
        watch: Some(Watch {
            on: ui.watch,
            paths,
            reload: Box::new(reload),
        }),
        load: LoadProfile::default(),
        mouse: ui.mouse,
        cargo: Some(cargo),
    })
    .await?;
    Ok(true)
}

/// The directories of the path dependencies outside `root` that the
/// packages of its workspace declare, from `cargo metadata --no-deps`;
/// none when that fails.
///
/// shortcut: path dependencies of path dependencies are not followed;
/// drop `--no-deps` and walk the resolve if they turn up.
fn path_deps(program: &std::ffi::OsStr, root: &Path) -> Vec<PathBuf> {
    let out = std::process::Command::new(program)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => outside(&o.stdout, root),
        _ => vec![],
    }
}

/// The `path` of each dependency in the `cargo metadata` output `json`
/// that lies outside `root`, once each.
fn outside(json: &[u8], root: &Path) -> Vec<PathBuf> {
    let Ok(meta) = serde_json::from_slice::<serde_json::Value>(json) else {
        return vec![];
    };
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let packages = meta["packages"].as_array().into_iter().flatten();
    let mut dirs: Vec<PathBuf> = packages
        .flat_map(|p| p["dependencies"].as_array().into_iter().flatten())
        .filter_map(|d| d["path"].as_str().map(PathBuf::from))
        .filter(|d| !d.starts_with(&root))
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// The crate sources under `roots` that watch mode watches under --cargo:
/// every `.rs` file and `Cargo.toml`, outside hidden directories and
/// cargo's target directories (they hold a `CACHEDIR.TAG`). `Cargo.lock`
/// is left out: cargo rewrites it while it builds.
///
/// # Errors
///
/// Fails when a root can't be read.
fn sources(roots: &[PathBuf]) -> Result<Watched> {
    let mut config = vec![];
    let mut dirs = roots.to_vec();
    while let Some(dir) = dirs.pop() {
        if dir.join("CACHEDIR.TAG").exists() {
            continue;
        }

        let entries = std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()));
        for entry in entries?.flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let name = name.to_string_lossy();
            match entry.file_type() {
                Ok(t) if t.is_dir() && !name.starts_with('.') => dirs.push(path),
                Ok(t) if t.is_file() && (name.ends_with(".rs") || name == "Cargo.toml") => {
                    config.push(path);
                }
                _ => {}
            }
        }
    }

    Ok(Watched {
        suites: vec![],
        config,
    })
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

    /// The `--cargo` flags of a `tui` command line, or its parse error.
    fn cargo(args: &[&str]) -> Result<super::CargoArgs, String> {
        use clap::Parser as _;

        let line = ["apitest", "tui"].iter().chain(args);
        match crate::Cli::try_parse_from(line).map(|cli| cli.cmd) {
            Ok(crate::Cmd::Tui(args)) => Ok(args.cargo),
            Ok(_) => panic!("not a tui command"),
            Err(e) => Err(e.to_string()),
        }
    }

    /// `--cargo` takes test targets, nextest, a socket directory and
    /// arguments for cargo and the test binaries after `--`; its flags need
    /// it, and suite files, `--only` and `--tags` conflict with it.
    #[test]
    fn cargo_flags_parse_and_need_cargo() {
        let c = cargo(&[
            "--cargo",
            "--test",
            "api",
            "--nextest",
            "--socket-dir",
            "/s",
            "--",
            "--release",
            "--",
            "--skip",
            "x",
        ])
        .unwrap();
        assert!(c.on && c.nextest);
        assert_eq!(c.targets, ["api"]);
        assert_eq!(c.socket_dir.as_deref(), Some(std::path::Path::new("/s")));
        assert_eq!(c.trailing, ["--release", "--", "--skip", "x"]);

        assert!(cargo(&["--test", "api"]).is_err());
        assert!(cargo(&["--socket-dir", "/s"]).is_err());
        assert!(cargo(&["--cargo", "suite.rhai"]).is_err());
        assert!(cargo(&["--cargo", "--only", "x"]).is_err());
    }

    /// Watch mode under `--cargo` watches `.rs` files and manifests, not
    /// target directories, hidden ones or the lockfile.
    #[test]
    fn the_sources_leave_out_targets_and_the_lockfile() {
        let root = &std::env::temp_dir().join(format!("apitest-sources-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(root);
        for (path, text) in [
            ("Cargo.toml", ""),
            ("Cargo.lock", ""),
            ("src/lib.rs", ""),
            ("tests/api.rs", ""),
            ("target/CACHEDIR.TAG", ""),
            ("target/debug/build.rs", ""),
            (".git/hook.rs", ""),
        ] {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }

        let mut found: Vec<String> = super::sources(std::slice::from_ref(root))
            .unwrap()
            .config
            .iter()
            .map(|p| {
                p.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        found.sort();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(found, ["Cargo.toml", "src/lib.rs", "tests/api.rs"]);
    }

    /// Path dependencies outside the root are watched too; those inside
    /// it and registry ones are not added again.
    #[test]
    fn path_dependencies_outside_the_root_are_watched() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let inside = root.join("crate/inner");
        let json = serde_json::json!({ "packages": [
            { "dependencies": [
                { "name": "shared", "path": "/elsewhere/shared" },
                { "name": "inner", "path": inside },
                { "name": "serde" },
            ] },
            { "dependencies": [{ "name": "shared", "path": "/elsewhere/shared" }] },
        ] });
        let dirs = super::outside(json.to_string().as_bytes(), &root);
        assert_eq!(dirs, [std::path::PathBuf::from("/elsewhere/shared")]);
        assert_eq!(
            super::outside(b"not json", &root),
            Vec::<std::path::PathBuf>::new()
        );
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
