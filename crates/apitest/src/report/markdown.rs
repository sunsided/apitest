//! The Markdown summary (`apitest run --markdown`), for pull-request
//! comments and `$GITHUB_STEP_SUMMARY`. Plain tables and lists only: GitHub
//! renders Mermaid charts too large and drops long axis labels.

use std::fmt::Write as _;

use super::{Outcome, RunSummary, Severity, SuiteReport, duration};

/// How many failures the Markdown summary lists, so a run with many keeps
/// within GitHub's 65,536 characters per comment.
const MAX_FAILURES: usize = 50;

/// How many lines after the first of a failure's message the Markdown
/// summary lists, for the same reason.
const MAX_DETAIL_LINES: usize = 5;

/// Renders suites as a Markdown summary: the run's figures as a table, the
/// slowest tests as a table, each failure with its message's first line
/// and up to [`MAX_DETAIL_LINES`] more as a sub-list, then breaking drift
/// findings and suite notes.
///
/// `wall_ms` is the run's wall time, as for [`RunSummary::render`]. Names
/// and messages are escaped so they cannot break a table or a list; the
/// reports should come redacted, as
/// [`crate::run_suite`] returns them.
#[must_use]
pub fn markdown_report(suites: &[SuiteReport], wall_ms: f64) -> String {
    let summary = RunSummary::from(suites);
    let verdict = if suites.iter().all(SuiteReport::passed) {
        "passed"
    } else {
        "failed"
    };
    let mut m = format!("## apitest: {verdict}\n\n");
    summary_table(&mut m, &summary, wall_ms);
    slowest_table(&mut m, &summary);
    failure_list(&mut m, suites);
    drift_and_notes(&mut m, suites);
    m
}

/// Appends the run's counts and times as a one-row table.
fn summary_table(m: &mut String, s: &RunSummary, wall_ms: f64) {
    let _ = writeln!(
        m,
        "| Tests | Passed | Failed | Skipped | Wall time | Test time | Paused | Per test |\n\
         |---:|---:|---:|---:|---:|---:|---:|---:|\n\
         | {} | {} | {} | {} | {} | {} | {} | {} |\n",
        s.passed + s.failed + s.skipped,
        s.passed,
        s.failed,
        s.skipped,
        duration(wall_ms),
        duration(s.test_ms),
        duration(s.paused_ms),
        s.per_test().unwrap_or_else(|| "–".into())
    );
}

/// Appends the slowest tests as a table, slowest first.
fn slowest_table(m: &mut String, s: &RunSummary) {
    if s.slowest.is_empty() {
        return;
    }

    m.push_str("### Slowest tests\n\n| # | Test | Time |\n|---:|---|---:|\n");
    for (i, t) in s.slowest.iter().enumerate() {
        let _ = writeln!(
            m,
            "| {} | {}::{} | {} |",
            i + 1,
            md(&t.suite),
            md(&t.name),
            duration(t.ms)
        );
    }

    m.push('\n');
}

/// Appends a list of what failed: suite setup and teardown, tests and
/// their cleanups, each with its message's first line and details.
fn failure_list(m: &mut String, suites: &[SuiteReport]) {
    let mut items = vec![];
    for s in suites {
        if let Some(e) = &s.setup_error {
            items.push((&s.suite, "[setup]", e));
        }

        for t in &s.tests {
            match &t.outcome {
                Outcome::Failed { message, .. } => items.push((&s.suite, &t.name, message)),
                Outcome::Passed if !t.teardown_errors.is_empty() => {
                    items.push((&s.suite, &t.name, &t.teardown_errors[0]));
                }
                _ => {}
            }
        }

        if let Some(e) = s.teardown_errors.first() {
            items.push((&s.suite, "[teardown]", e));
        }
    }

    if items.is_empty() {
        return;
    }

    m.push_str("### Failures\n\n");
    for (suite, name, message) in items.iter().take(MAX_FAILURES) {
        let mut lines = message.lines().map(str::trim).filter(|l| !l.is_empty());
        let first = lines.next().unwrap_or_default();
        let _ = writeln!(m, "- **{}::{}**: {}", md(suite), md(name), md(first));

        // The detail lines, such as a contract violation's findings, as a
        // sub-list; the first line alone often ends in a bare colon.
        let rest: Vec<_> = lines.collect();
        for line in rest.iter().take(MAX_DETAIL_LINES) {
            let line = line.strip_prefix("- ").unwrap_or(line);
            let _ = writeln!(m, "  - {}", md(line));
        }

        if rest.len() > MAX_DETAIL_LINES {
            let _ = writeln!(m, "  - and {} more", rest.len() - MAX_DETAIL_LINES);
        }
    }

    if items.len() > MAX_FAILURES {
        let _ = writeln!(m, "- and {} more", items.len() - MAX_FAILURES);
    }

    m.push('\n');
}

/// Appends a list of the breaking drift findings and the suites' notes, one
/// item each, nothing if there are none.
fn drift_and_notes(m: &mut String, suites: &[SuiteReport]) {
    let mut items = vec![];
    for s in suites {
        for d in &s.drift {
            let name = format!("{}::[contract] {}", s.suite, d.label());
            items.extend(
                d.findings
                    .iter()
                    .filter(|f| f.severity == Severity::Breaking)
                    .map(|f| {
                        (
                            name.clone(),
                            format!("{} @ {}: {}", f.operation, f.location, f.message),
                        )
                    }),
            );
        }

        items.extend(s.notes.iter().map(|n| (s.suite.clone(), n.clone())));
    }

    if items.is_empty() {
        return;
    }

    m.push_str("### Contract drift and notes\n\n");
    for (name, text) in items.iter().take(MAX_FAILURES) {
        let _ = writeln!(m, "- **{}**: {}", md(name), md(text));
    }

    if items.len() > MAX_FAILURES {
        let _ = writeln!(m, "- and {} more", items.len() - MAX_FAILURES);
    }

    m.push('\n');
}

/// `s` as inline Markdown text that stays on one line and in its table
/// cell: line breaks become spaces, control characters go, and characters
/// that start markup, end a cell, form an HTML tag or entity, or open math
/// on GitHub get a backslash. An `@` is followed by U+2060 WORD JOINER, so
/// posting the summary as a comment pings no one.
fn md(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\r' | '\t' => o.push(' '),
            '\\' | '`' | '*' | '_' | '~' | '[' | ']' | '<' | '>' | '|' | '&' | '$' | '#' | '!' => {
                o.push('\\');
                o.push(c);
            }
            // GitHub links `@name` in comments; a word joiner after the `@`
            // breaks the mention but renders as nothing.
            '@' => o.push_str("@\u{2060}"),
            c if c.is_control() => {}
            c => o.push(c),
        }
    }

    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::tests::{ok, suite, test};

    /// A failed outcome with `message`.
    fn failed(message: &str) -> Outcome {
        Outcome::Failed {
            message: message.into(),
            chain: vec![],
        }
    }

    /// A small run: summary table, slowest tests and the failure with its
    /// first line and the next as a sub-list.
    #[test]
    fn small_run() {
        let suites = [
            suite("a", vec![ok("fast", 50.0), ok("slow", 1_200.0)]),
            suite(
                "b",
                vec![test("boom", failed("bad\nsecond line"), 10.0, 0.0)],
            ),
        ];
        let m = markdown_report(&suites, 1_300.0);
        assert_eq!(
            m,
            "## apitest: failed\n\n\
             | Tests | Passed | Failed | Skipped | Wall time | Test time | Paused | Per test |\n\
             |---:|---:|---:|---:|---:|---:|---:|---:|\n\
             | 3 | 2 | 1 | 0 | 1.30 s | 1.26 s | 0 ms | 420 ms ± 552 ms |\n\n\
             ### Slowest tests\n\n\
             | # | Test | Time |\n\
             |---:|---|---:|\n\
             | 1 | a::slow | 1.20 s |\n\
             | 2 | a::fast | 50 ms |\n\
             | 3 | b::boom | 10 ms |\n\n\
             ### Failures\n\n\
             - **b::boom**: bad\n\
             \x20 - second line\n\n"
        );
    }

    /// A contract violation lists its findings under the first line, without
    /// doubling their dashes, and stops after `MAX_DETAIL_LINES`.
    #[test]
    fn lists_contract_findings() {
        let findings: Vec<_> = (0..MAX_DETAIL_LINES + 2)
            .map(|i| format!("  - /items/{i}/x: \"x\" is a required property"))
            .collect();
        let message = format!(
            "contract violation: response 200 of get_items does not match pinned 'api' v1.0.0:\n{}",
            findings.join("\n")
        );
        let m = markdown_report(
            &[suite("a", vec![test("t", failed(&message), 1.0, 0.0)])],
            1.0,
        );
        assert!(
            m.contains(
                "- **a::t**: contract violation: response 200 of get\\_items does not match pinned 'api' v1.0.0:\n\
                 \x20 - /items/0/x: \"x\" is a required property\n"
            ),
            "{m}"
        );
        assert_eq!(m.matches("  - /items/").count(), MAX_DETAIL_LINES, "{m}");
        assert!(m.contains("  - and 2 more\n"), "{m}");
        assert!(!m.contains("- - "), "{m}");
    }

    /// Names with `|`, backticks, `<` and newlines stay in their table cell
    /// or list item.
    #[test]
    fn escapes_names() {
        let name = "<script>x</script> | `rm` \"q\"\n```\nnext";
        let mut dirty = ok("clean", 1.0);
        dirty.teardown_errors.push("gone | `x`".into());
        let mut s = suite("s|<b>", vec![test(name, failed("<b>|`"), 5.0, 0.0), dirty]);
        s.setup_error = Some("setup *x*\n`*more*`".into());
        s.teardown_errors.push("down $x$".into());
        let m = markdown_report(&[s], 5.0);

        let expected = "\\<script\\>x\\</script\\> \\| \\`rm\\` \"q\" \\`\\`\\` next";
        assert!(
            m.contains(&format!("- **s\\|\\<b\\>::{expected}**: \\<b\\>\\|\\`\n")),
            "{m}"
        );
        assert!(
            m.contains("- **s\\|\\<b\\>::\\[setup\\]**: setup \\*x\\*\n  - \\`\\*more\\*\\`\n"),
            "{m}"
        );
        assert!(
            m.contains("- **s\\|\\<b\\>::clean**: gone \\| \\`x\\`\n"),
            "{m}"
        );
        assert!(
            m.contains("- **s\\|\\<b\\>::\\[teardown\\]**: down \\$x\\$\n"),
            "{m}"
        );
        // Every `<` is escaped, so none opens a tag.
        assert!(
            m.match_indices('<').all(|(i, _)| m[..i].ends_with('\\')),
            "{m}"
        );

        // The slowest-tests row keeps the name in its cell, and nothing
        // opens a code block.
        assert!(
            m.contains(&format!("| 1 | s\\|\\<b\\>::{expected} | 5 ms |\n")),
            "{m}"
        );
        assert!(!m.contains("```"), "{m}");
    }

    /// `@name` in a test name or message pings no one once posted: a word
    /// joiner follows every `@`.
    #[test]
    fn breaks_mentions() {
        let m = markdown_report(
            &[suite(
                "@team",
                vec![test("ping @octocat", failed("by @admin"), 1.0, 0.0)],
            )],
            1.0,
        );
        assert!(
            m.contains("- **@\u{2060}team::ping @\u{2060}octocat**: by @\u{2060}admin\n"),
            "{m}"
        );
        assert!(
            !m.contains("@t") && !m.contains("@o") && !m.contains("@a"),
            "{m}"
        );
    }

    /// The failure list stops after `MAX_FAILURES` and counts the rest.
    #[test]
    fn caps_the_failure_list() {
        let tests = (0..MAX_FAILURES + 3)
            .map(|i| test(&format!("t{i}"), failed("x"), 1.0, 0.0))
            .collect();
        let m = markdown_report(&[suite("a", tests)], 1.0);
        assert_eq!(m.matches(": x\n").count(), MAX_FAILURES, "{m}");
        assert!(m.ends_with("- and 3 more\n\n"), "{m}");
    }

    /// A run without tests has the table only; a passing one no failures.
    #[test]
    fn empty_and_passing_runs() {
        let m = markdown_report(&[suite("a", vec![])], 0.0);
        assert!(m.starts_with("## apitest: passed\n"), "{m}");
        assert!(
            m.contains("| 0 | 0 | 0 | 0 | 0 ms | 0 ms | 0 ms | – |"),
            "{m}"
        );
        assert!(!m.contains("```") && !m.contains("Failures"), "{m}");

        let m = markdown_report(&[suite("a", vec![ok("t", 3.0)])], 3.0);
        assert!(
            m.contains("| 1 | a::t | 3 ms |") && !m.contains("Failures"),
            "{m}"
        );
    }

    /// Breaking drift findings and suite notes are listed, escaped; other
    /// findings are not.
    #[test]
    fn lists_breaking_drift_and_notes() {
        let mut s = suite("a", vec![ok("t", 1.0)]);
        s.drift.push(crate::report::tests::breaking_drift());
        s.notes.push("contract 'hub' has no <live> spec".into());
        let m = markdown_report(&[s], 1.0);
        assert!(
            m.contains("- **a::\\[contract\\] billing**: getInvoice @\u{2060} response 200.total: property removed\n"),
            "{m}"
        );
        assert!(
            m.contains("- **a**: contract 'hub' has no \\<live\\> spec\n"),
            "{m}"
        );
        assert!(!m.contains("format changed"), "{m}");
    }

    /// Past `MAX_FAILURES` drift findings and notes, the rest are counted.
    #[test]
    fn caps_drift_and_notes() {
        let mut s = suite("s", vec![ok("t", 1.0)]);
        s.notes = (0..MAX_FAILURES + 3).map(|i| format!("note {i}")).collect();
        let m = markdown_report(&[s], 1.0);
        assert_eq!(m.matches("- **s**: note ").count(), MAX_FAILURES, "{m}");
        assert!(m.contains("- and 3 more\n"), "{m}");
    }
}
