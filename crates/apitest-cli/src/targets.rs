//! What the positional arguments of `run` and `check` name: suite files,
//! directories of suite files, a project directory or its `apitest.nova`;
//! and where to look for a project when none is given.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

/// The config file name a project directory holds.
const CONFIG: &str = "apitest.nova";

/// How many directory levels below the working directory are searched for a
/// project when none is found in it or above it.
const SEARCH_DEPTH: usize = 4;

/// Directories never searched for a project: build output and dependencies.
const SKIPPED: [&str; 2] = ["target", "node_modules"];

/// Sorts the positional arguments into the config to use and the suite files
/// to run. An `apitest.nova` file, or a directory holding one, becomes the
/// config (it must not contradict `--config`) and adds no files: the
/// project's `suites` run. Any other directory stands for the suite files
/// directly in it, in name order; its subdirectories (`lib/` with Rhai
/// modules, for example) are not entered. A directory without suite files
/// stands for the one `apitest.nova` below it (`tests/` for
/// `tests/apitest/apitest.nova`), announced on stderr. Files are kept as they
/// are.
///
/// # Errors
///
/// Fails when two different configs are named, or a directory cannot be read,
/// holds no suite file and has no single `apitest.nova` below it.
pub fn sort(config: &mut Option<PathBuf>, args: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut files = vec![];
    for arg in args {
        let named = if arg.is_dir() {
            Some(arg.join(CONFIG)).filter(|c| c.is_file())
        } else {
            Some(arg.clone()).filter(|a| a.file_name().is_some_and(|n| n == CONFIG))
        };
        let (named, suites) = match named {
            Some(n) => (Some(n), vec![]),
            None if arg.is_dir() => match suites_in(&arg)? {
                found if found.is_empty() => (Some(config_below(&arg)?), vec![]),
                found => (None, found),
            },
            None => (None, vec![]),
        };

        if let Some(named) = named {
            match config {
                Some(c) if !same_file(c, &named) => bail!(
                    "two projects given: {} and {}; run them one at a time",
                    c.display(),
                    named.display()
                ),
                _ => *config = Some(named),
            }
        } else if arg.is_dir() {
            files.extend(suites);
        } else {
            files.push(arg);
        }
    }

    Ok(files)
}

/// The suite files directly in `dir` that a frontend of this build reads,
/// sorted by name.
fn suites_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && apitest::script::is_suite_file(p))
        .collect();
    found.sort();
    Ok(found)
}

/// The one `apitest.nova` below `dir`, which has no suite files of its own,
/// announced on stderr.
fn config_below(dir: &Path) -> Result<PathBuf> {
    match below(dir).as_slice() {
        [one] => {
            eprintln!("using {}", one.display());
            Ok(one.clone())
        }
        [] => bail!(
            "no suite files ({}) in {}, and no {CONFIG} below it",
            apitest::script::enabled_frontends(),
            dir.display()
        ),
        many => bail!(
            "no suite files in {}, and several {CONFIG} below it:\n{}\nhelp: name one of their directories",
            dir.display(),
            many.iter()
                .map(|p| format!("  {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }
}

/// Whether `a` and `b` name the same file (compared canonically when both exist).
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The `apitest.nova` files below `dir`, at most [`SEARCH_DEPTH`] levels
/// deep, skipping hidden directories and [`SKIPPED`], sorted.
#[must_use]
pub fn below(dir: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    collect(dir, SEARCH_DEPTH, &mut found);
    found.sort();
    found
}

/// Adds the configs in the subdirectories of `dir` to `found`, `depth` levels deep.
fn collect(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(".");
        if !path.is_dir() || name.starts_with('.') || SKIPPED.contains(&name) {
            continue;
        }

        let config = path.join(CONFIG);
        if config.is_file() {
            found.push(config);
        } else if depth > 1 {
            collect(&path, depth - 1, found);
        }
    }
}

/// The one project below `dir` when there is exactly one, else an error that
/// says where apitest looked and, for several, lists them.
///
/// # Errors
///
/// Fails when no project or more than one is found.
pub fn single_below(dir: &Path) -> Result<PathBuf> {
    let found = below(dir);
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!(
            "no {CONFIG} in {} or its parents, nor in its subdirectories\n\
             help: run `apitest run <suite files or directory>`, or pass --config <file>",
            dir.display()
        ),
        many => bail!(
            "several projects below {}:\n{}\nhelp: pick one with `apitest run <dir>` or --config <file>",
            dir.display(),
            many.iter()
                .map(|p| format!("  {}", relative(p, dir).display()))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }
}

/// `path` relative to `base` when it lies below it, else `path` itself.
#[must_use]
pub fn relative<'a>(path: &'a Path, base: &Path) -> &'a Path {
    path.strip_prefix(base).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory under the system temp dir, unique to `name`.
    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("apitest-targets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Creates `path` (and its parents) with empty content.
    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    #[test]
    fn project_directories_and_configs_become_the_config() {
        let root = tmp("sort");
        let project = root.join("tests/apitest");
        touch(&project.join(CONFIG));
        touch(&project.join("suites/b.rhai"));
        touch(&project.join("suites/a.rhai"));
        touch(&project.join("suites/lib/helpers.rhai"));
        touch(&project.join("suites/README.md"));

        let none: Vec<PathBuf> = vec![];
        let mut config = None;
        assert_eq!(sort(&mut config, vec![project.clone()]).unwrap(), none);
        assert_eq!(config, Some(project.join(CONFIG)));

        let mut config = None;
        assert_eq!(sort(&mut config, vec![project.join(CONFIG)]).unwrap(), none);
        assert_eq!(config, Some(project.join(CONFIG)));

        let mut config = None;
        let files = sort(&mut config, vec![project.join("suites")]).unwrap();
        assert_eq!(config, None);
        assert_eq!(
            files,
            [project.join("suites/a.rhai"), project.join("suites/b.rhai")]
        );

        let mut config = Some(root.join("other.nova"));
        assert!(sort(&mut config, vec![project.clone()]).is_err());

        // A parent directory without suites stands for the project below it.
        let mut config = None;
        assert_eq!(sort(&mut config, vec![root.join("tests")]).unwrap(), none);
        assert_eq!(config, Some(project.join(CONFIG)));

        touch(&root.join("docs/README.md"));
        let e = sort(&mut None, vec![root.join("docs")])
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("no suite files"), "{e}");
        assert!(e.contains("no apitest.nova below"), "{e}");

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn projects_are_found_below_but_not_in_hidden_or_build_directories() {
        let root = tmp("below");
        touch(&root.join("tests/apitest").join(CONFIG));
        touch(&root.join("target/debug").join(CONFIG));
        touch(&root.join(".git/x").join(CONFIG));
        touch(&root.join("a/b/c/d/e").join(CONFIG));

        assert_eq!(
            single_below(&root).unwrap(),
            root.join("tests/apitest").join(CONFIG)
        );

        touch(&root.join("web/e2e").join(CONFIG));
        let e = single_below(&root).unwrap_err().to_string();
        assert!(e.contains("several projects"), "{e}");
        for listed in [Path::new("tests/apitest"), Path::new("web/e2e")] {
            let listed = listed.join(CONFIG);
            // Compared component-wise: Windows lists them with backslashes.
            let shown = listed
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join(std::path::MAIN_SEPARATOR_STR);
            assert!(e.contains(&shown), "{e}");
        }

        let empty = tmp("below-empty");
        let e = single_below(&empty).unwrap_err().to_string();
        assert!(e.contains("nor in its subdirectories"), "{e}");

        std::fs::remove_dir_all(root).ok();
        std::fs::remove_dir_all(empty).ok();
    }
}
