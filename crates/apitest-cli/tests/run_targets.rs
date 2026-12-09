//! `apitest run` with a project in a subdirectory: found below the working
//! directory, named by its directory or its `apitest.nova`, or its suite
//! directory run directly. The suites send no requests.

use std::path::{Path, PathBuf};
use std::process::Output;

/// A temporary repository directory, removed when the test ends.
struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes `content` to `path` below `root`, creating directories.
fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// A repository with its project in `tests/apitest`: two suites in `suites/`
/// and a Rhai module in `suites/lib/` that is not a suite.
fn repo(name: &str) -> Repo {
    let root = std::env::temp_dir().join(format!("apitest-targets-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    write(
        &root,
        "tests/apitest/apitest.nova",
        "suites:\n  - suites/account.rhai\n  - suites/public.rhai\n",
    );
    for suite in ["account", "public"] {
        write(
            &root,
            &format!("tests/apitest/suites/{suite}.rhai"),
            &format!("let s = suite(\"{suite}\");\ns.test(\"runs\", |cx| {{}});\ns\n"),
        );
    }
    write(
        &root,
        "tests/apitest/suites/lib/helpers.rhai",
        "fn greet() { \"hi\" }\n",
    );
    write(&root, "README.md", "a repository\n");

    Repo(root)
}

/// Runs `apitest run <args>` in `dir` without colours.
fn apitest_run(dir: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .arg("run")
        .args(args)
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

/// Fails with both streams unless `o` succeeded and ran both suites.
fn assert_ran_both(o: &Output, how: &str) {
    let (out, err) = (
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr),
    );
    assert!(o.status.success(), "{how}: {out}\n{err}");
    assert!(
        out.contains("account") && out.contains("public"),
        "{how}: {out}\n{err}"
    );
}

#[test]
fn a_project_in_a_subdirectory_is_found_and_can_be_named() {
    let r = repo("sub");

    let found = apitest_run(&r.0, &[]);
    assert_ran_both(&found, "found below");
    let err = String::from_utf8_lossy(&found.stderr);
    let config = Path::new("tests").join("apitest").join("apitest.nova");
    assert!(
        err.contains(&format!("using {}", config.display())),
        "{err}"
    );

    assert_ran_both(&apitest_run(&r.0, &["tests/apitest"]), "project directory");
    assert_ran_both(&apitest_run(&r.0, &["tests/apitest/"]), "with a slash");
    assert_ran_both(&apitest_run(&r.0, &["tests"]), "a parent directory");
    assert_ran_both(
        &apitest_run(&r.0, &["tests/apitest/apitest.nova"]),
        "config file",
    );
    // The suite directory: its files, not `lib/`, which holds a module.
    assert_ran_both(
        &apitest_run(&r.0, &["tests/apitest/suites"]),
        "suite directory",
    );
}

#[test]
fn several_projects_below_are_listed() {
    let r = repo("several");
    write(&r.0, "web/e2e/apitest.nova", "suites: []\n");

    let o = apitest_run(&r.0, &[]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "{err}");
    assert!(err.contains("several projects"), "{err}");
    let (a, b) = (
        Path::new("tests").join("apitest").join("apitest.nova"),
        Path::new("web").join("e2e").join("apitest.nova"),
    );
    assert!(
        err.contains(&a.display().to_string()) && err.contains(&b.display().to_string()),
        "{err}"
    );
}
