//! `apitest check` and `apitest contract pin`: what can be said about suites,
//! pinned specs and the lockfile without a running service.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};

use apitest::contract::{Lockfile, Spec};
use apitest::script::{LoadOptions, load_suites};
use apitest::suite::Suite;

/// `apitest check`: loads every suite file, reports suites that share a name,
/// resolves the literal contract calls of script suites against the pinned
/// specs, and compares the lockfile's recorded usage with them. Prints one line per problem.
///
/// Returns whether nothing was found.
///
/// # Errors
///
/// Fails when the lockfile exists but cannot be read.
pub(crate) fn check(files: &[PathBuf], lockfile: Option<&Path>) -> Result<bool> {
    let mut problems = vec![];
    let mut loaded = vec![];
    for file in files {
        match load_suites(file, &LoadOptions::default()) {
            Ok(suites) => {
                problems.extend(unknown_operations(file, &suites));
                loaded.push((file.clone(), suites));
            }
            Err(e) => problems.push(format!("{}  {e:#}", file.display())),
        }
    }

    // Only files that loaded have names to compare; the others are reported above.
    if let Err(e) = crate::unique_names(crate::paired(&loaded)) {
        problems.push(e.to_string());
    }

    let suites: Vec<Suite> = loaded.into_iter().flat_map(|(_, s)| s).collect();
    if let Some(path) = lockfile
        && let Some(lock) = Lockfile::load(path).with_context(|| format!("{}", path.display()))?
    {
        for (name, entry) in &lock.contract {
            let Some(spec) = pinned(&suites, name) else {
                continue;
            };

            if entry.sha256 != spec.sha256 {
                println!(
                    "note: {} pins '{name}' to another spec than the suites do (v{} there, v{} here); `apitest contract pin {name}` moves it",
                    path.display(),
                    entry.version,
                    spec.version
                );
            }

            let stale = entry.stale(spec);
            problems.extend(
                stale
                    .iter()
                    .map(|s| format!("{}  contract '{name}': {s}", path.display())),
            );
        }
    }

    for p in &problems {
        println!("{p}");
    }

    if problems.is_empty() {
        println!(
            "ok: {} suite file(s), {} suite(s)",
            files.len(),
            suites.len()
        );
    } else {
        println!("FAILED: {} problem(s)", problems.len());
    }

    Ok(problems.is_empty())
}

/// The pinned spec of the contract `name`, from the first suite that has it.
fn pinned<'a>(suites: &'a [Suite], name: &str) -> Option<&'a Spec> {
    suites
        .iter()
        .flat_map(|s| &s.contracts)
        .find(|c| c.name == name)
        .map(|c| &c.pinned)
}

/// Problems for the literal `.op("contract", "operation"` and `.call(..` calls
/// in a Rhai or JavaScript suite file whose operation the contract's pinned
/// spec does not have. Calls with computed names, and calls to a contract the
/// file's suites do not pin, are not judged.
fn unknown_operations(file: &Path, suites: &[Suite]) -> Vec<String> {
    let script = matches!(
        file.extension().and_then(|e| e.to_str()),
        Some("rhai" | "js" | "mjs")
    );
    let Some(source) = script.then(|| std::fs::read_to_string(file).ok()).flatten() else {
        return vec![];
    };

    let mut problems = vec![];
    for (number, line) in source.lines().enumerate() {
        for (contract, operation) in literal_calls(line) {
            let Some(spec) = pinned(suites, contract) else {
                continue;
            };

            if !spec.operations.contains_key(operation) {
                let hint = closest(operation, spec.operations.keys())
                    .map(|name| format!(" (did you mean '{name}'?)"))
                    .unwrap_or_default();
                problems.push(format!(
                    "{}:{}  unknown operation '{operation}' in contract '{contract}'{hint}",
                    file.display(),
                    number + 1
                ));
            }
        }
    }

    problems
}

/// The `(contract, operation)` pairs of the calls on `line` that give both as
/// string literals: `.op("api", "login"`, `.call('api', 'login'`. Calls in a
/// `//` line comment are skipped.
fn literal_calls(line: &str) -> Vec<(&str, &str)> {
    let line = without_comment(line);
    let mut calls = vec![];
    for marker in [".op(", ".call("] {
        for (at, _) in line.match_indices(marker) {
            let args = &line[at + marker.len()..];
            if let Some((contract, rest)) = literal(args)
                && let Some(rest) = rest.trim_start().strip_prefix(',')
                && let Some((operation, _)) = literal(rest)
            {
                calls.push((contract, operation));
            }
        }
    }

    calls
}

/// `line` up to its `//` line comment, if any; a `//` inside a string literal
/// (`"http://host"`) does not start one.
fn without_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    let mut chars = line.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match quote {
            _ if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            None if matches!(c, '"' | '\'' | '`') => quote = Some(c),
            None if c == '/' && chars.peek().is_some_and(|&(_, n)| n == '/') => {
                return &line[..at];
            }
            Some(_) | None => {}
        }
    }

    line
}

/// The string literal `text` starts with (after whitespace), and what follows it.
fn literal(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let quote = text
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let body = &text[1..];
    let end = body.find(quote)?;
    Some((&body[..end], &body[end + 1..]))
}

/// The candidate most like `name`, if one is close: it contains `name`, is
/// contained in it, or is within a third of its length in edits.
fn closest<'a>(name: &str, candidates: impl Iterator<Item = &'a String>) -> Option<&'a str> {
    candidates
        .map(|c| {
            let related = c.contains(name) || name.contains(c.as_str());
            (if related { 0 } else { edit_distance(name, c) }, c)
        })
        .filter(|(distance, _)| *distance <= name.chars().count() / 3)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, c)| c.as_str())
}

/// Levenshtein distance between `a` and `b`, in characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = diagonal + usize::from(ca != *cb);
            diagonal = row[j + 1];
            row[j + 1] = substitute.min(row[j] + 1).min(row[j + 1] + 1);
        }
    }

    row[b.len()]
}

/// `apitest contract pin`: rewrites `version` and `sha256` of the lockfile's
/// entries (only `contract`, if given) from the spec files they name, without
/// running a test. Recorded usage the new spec no longer has is listed and
/// stops the command, unless `prune` drops it. Usage is never added.
///
/// Returns whether the lockfile is pinned to the specs now.
///
/// # Errors
///
/// Fails when the lockfile cannot be locked against concurrent updates, is
/// missing or unreadable, `contract` names no entry, a spec file cannot be
/// read, or the lockfile cannot be written.
pub(crate) fn pin(lockfile: &Path, contract: Option<&str>, prune: bool) -> Result<bool> {
    // A test run that updates the lockfile at the same time waits its turn.
    let _turn = Lockfile::turn(lockfile).context("locking the lockfile update")?;
    let mut lock = Lockfile::load(lockfile)?.ok_or_else(|| {
        anyhow!(
            "no lockfile at {} (a test run with --update-lock creates it)",
            lockfile.display()
        )
    })?;
    if let Some(name) = contract
        && !lock.contract.contains_key(name)
    {
        let known: Vec<&str> = lock.contract.keys().map(String::as_str).collect();
        bail!(
            "no contract '{name}' in {} (there: {})",
            lockfile.display(),
            known.join(", ")
        );
    }

    let dir = lockfile.parent().unwrap_or(Path::new("."));
    let mut stale = 0;
    for (name, entry) in &mut lock.contract {
        if contract.is_some_and(|only| only != name) {
            continue;
        }

        let spec = Spec::from_file(&dir.join(&entry.spec))?;
        let dropped = if prune {
            entry.prune(&spec)
        } else {
            entry.stale(&spec)
        };
        for d in &dropped {
            println!("{name}: {d}{}", if prune { " (dropped)" } else { "" });
        }

        stale += dropped.len();
        if entry.sha256 == spec.sha256 {
            println!("{name}: already pinned to v{}", entry.version);
        } else {
            println!("{name}: v{} → v{}", entry.version, spec.version);
        }

        entry.version = spec.version;
        entry.sha256 = spec.sha256;
    }

    if stale > 0 && !prune {
        println!(
            "FAILED: {stale} recorded use(s) the spec no longer has; nothing written (--prune drops them)"
        );
        return Ok(false);
    }

    lock.save(lockfile)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two suites of one name in one file are a problem of `check`, not a
    /// load error that stops it.
    #[test]
    fn suites_of_one_name_in_one_file_are_a_problem() {
        let dir = std::env::temp_dir().join(format!("apitest-check-dupes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("twice.rhai");
        std::fs::write(
            &file,
            "let a = suite(\"x\");\nlet b = suite(\"x\");\n[a, b]\n",
        )
        .unwrap();

        let suites = load_suites(&file, &LoadOptions::default());
        let clean = check(std::slice::from_ref(&file), None);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            suites.unwrap().len(),
            2,
            "the file loads, so only the names fail"
        );
        assert!(!clean.unwrap());
    }

    #[test]
    fn literal_calls_are_found_and_computed_ones_left_alone() {
        assert_eq!(
            literal_calls(r#"let r = cx.op("api", "login", #{ json: body }).expect(200);"#),
            [("api", "login")]
        );
        assert_eq!(
            literal_calls("cx.call('api', `get_me`); cx.op(\"auth\" , \"refresh\")"),
            [("auth", "refresh"), ("api", "get_me")]
        );
        assert_eq!(
            literal_calls(r#"cx.op("api", name)"#),
            [] as [(&str, &str); 0]
        );
        assert_eq!(
            literal_calls(r#"cx.op(contract, "login")"#),
            [] as [(&str, &str); 0]
        );
        assert_eq!(
            literal_calls(r#"cx.http("GET", "/x")"#),
            [] as [(&str, &str); 0]
        );
    }

    #[test]
    fn calls_in_line_comments_are_skipped() {
        assert_eq!(
            literal_calls(r#"  // cx.op("api", "login")  old flow"#),
            [] as [(&str, &str); 0]
        );
        assert_eq!(
            literal_calls(r#"cx.op("api", "me"); // cx.op("api", "login")"#),
            [("api", "me")]
        );
        assert_eq!(
            literal_calls(r#"let u = "http://x"; let q = 'a\' //'; cx.call('api', 'b')"#),
            [("api", "b")]
        );
    }

    #[test]
    fn the_closest_operation_is_suggested_only_when_close() {
        let ops = [
            "login_password".to_string(),
            "logout".to_string(),
            "register".to_string(),
        ];
        assert_eq!(closest("login", ops.iter()), Some("login_password"));
        assert_eq!(closest("logour", ops.iter()), Some("logout"));
        assert_eq!(closest("delete_account", ops.iter()), None);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }
}
