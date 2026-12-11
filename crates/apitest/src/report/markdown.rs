//! The Markdown summary with Mermaid charts (`apitest run --markdown`), for
//! pull-request comments and `$GITHUB_STEP_SUMMARY`, where GitHub renders
//! Mermaid.

use std::fmt::Write as _;

use super::{Outcome, RunSummary, SuiteReport, duration};

/// How many failures the Markdown summary lists, so a run with many keeps
/// within GitHub's 65,536 characters per comment.
const MAX_FAILURES: usize = 50;

/// Renders suites as a Markdown summary: the run's figures as a table, the
/// slowest tests as a Mermaid `xychart-beta` bar chart, the outcomes as a
/// Mermaid pie chart, and each failure with the first line of its message.
///
/// `wall_ms` is the run's wall time, as for [`RunSummary::render`]. Names
/// and messages are escaped so they cannot break a table, a chart or the
/// code block around it; the reports should come redacted, as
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
    slowest_chart(&mut m, &summary);
    outcome_pie(&mut m, &summary);
    failure_list(&mut m, suites);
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

/// Appends the slowest tests as a horizontal Mermaid bar chart, in
/// milliseconds. Labels carry their rank, so two names that escape alike
/// stay apart.
fn slowest_chart(m: &mut String, s: &RunSummary) {
    if s.slowest.is_empty() {
        return;
    }

    let labels: Vec<String> = s
        .slowest
        .iter()
        .enumerate()
        .map(|(i, t)| {
            format!(
                "\"{}. {}\"",
                i + 1,
                label(&format!("{}::{}", t.suite, t.name))
            )
        })
        .collect();
    let bars: Vec<String> = s.slowest.iter().map(|t| format!("{:.0}", t.ms)).collect();
    let _ = writeln!(
        m,
        "### Slowest tests\n\n```mermaid\nxychart-beta horizontal\n  title \"Slowest tests (ms)\"\n  \
         x-axis [{}]\n  y-axis \"ms\"\n  bar [{}]\n```\n",
        labels.join(", "),
        bars.join(", ")
    );
}

/// Appends the passed, failed and skipped counts as a Mermaid pie chart,
/// leaving out empty slices; nothing if no test was selected.
fn outcome_pie(m: &mut String, s: &RunSummary) {
    let slices: Vec<String> = [
        ("passed", s.passed),
        ("failed", s.failed),
        ("skipped", s.skipped),
    ]
    .iter()
    .filter(|(_, n)| *n > 0)
    .map(|(what, n)| format!("  \"{what}\" : {n}\n"))
    .collect();
    if !slices.is_empty() {
        let _ = writeln!(
            m,
            "```mermaid\npie title Outcomes\n{}```\n",
            slices.concat()
        );
    }
}

/// Appends a list of what failed: suite setup and teardown, tests and
/// their cleanups, each with the first line of its message.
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
        let first = message.lines().next().unwrap_or_default();
        let _ = writeln!(m, "- **{}::{}**: {}", md(suite), md(name), md(first));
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

/// `s` as the inside of a double-quoted Mermaid label. Mermaid has no
/// escape for `"`, so quotes and backticks become `'`, line breaks spaces,
/// and `<` `>` the angle quotes `‹` `›`, so no label ends its string, the chart line or
/// the code block, nor reads as HTML.
fn label(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '"' | '`' => '\'',
            '<' => '‹',
            '>' => '›',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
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

    /// The mermaid code blocks of `m`, without their fences.
    fn mermaid_blocks(m: &str) -> Vec<&str> {
        m.split("```mermaid\n")
            .skip(1)
            .map(|b| b.split_once("```").unwrap().0)
            .collect()
    }

    /// A small run: table, bar chart, pie chart and the failure with its
    /// first line only.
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
             ```mermaid\n\
             xychart-beta horizontal\n\
             \x20 title \"Slowest tests (ms)\"\n\
             \x20 x-axis [\"1. a::slow\", \"2. a::fast\", \"3. b::boom\"]\n\
             \x20 y-axis \"ms\"\n\
             \x20 bar [1200, 50, 10]\n\
             ```\n\n\
             ```mermaid\n\
             pie title Outcomes\n\
             \x20 \"passed\" : 2\n\
             \x20 \"failed\" : 1\n\
             ```\n\n\
             ### Failures\n\n\
             - **b::boom**: bad\n\n"
        );
    }

    /// Names with `|`, backticks, `<` and newlines stay in their table cell
    /// or list item, and in their quoted chart label.
    #[test]
    fn escapes_names_and_labels() {
        let name = "<script>x</script> | `rm` \"q\"\n```\nnext";
        let mut dirty = ok("clean", 1.0);
        dirty.teardown_errors.push("gone | `x`".into());
        let mut s = suite("s|<b>", vec![test(name, failed("<b>|`"), 5.0, 0.0), dirty]);
        s.setup_error = Some("setup *x*\nmore".into());
        s.teardown_errors.push("down $x$".into());
        let m = markdown_report(&[s], 5.0);

        let expected = "\\<script\\>x\\</script\\> \\| \\`rm\\` \"q\" \\`\\`\\` next";
        assert!(
            m.contains(&format!("- **s\\|\\<b\\>::{expected}**: \\<b\\>\\|\\`\n")),
            "{m}"
        );
        assert!(
            m.contains("- **s\\|\\<b\\>::\\[setup\\]**: setup \\*x\\*\n"),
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

        // Two mermaid blocks, closed by their own fences: no label ends one.
        assert_eq!(m.matches("```").count(), 4, "{m}");
        let chart = mermaid_blocks(&m)[0];
        assert!(!chart.contains('`') && !chart.contains('<'), "{chart}");
        let axis = chart.lines().find(|l| l.contains("x-axis")).unwrap();
        assert_eq!(axis.matches('"').count(), 4, "{axis}");
        assert!(
            axis.contains("\"1. s|‹b›::‹script›x‹/script› | 'rm' 'q' ''' next\""),
            "{axis}"
        );
    }

    /// `@name` in a test name or message pings no one once posted: a word
    /// joiner follows every `@` outside the code fences.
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
        let outside_fences: String = m.split("```").step_by(2).collect();
        assert!(
            !outside_fences.contains("@t")
                && !outside_fences.contains("@o")
                && !outside_fences.contains("@a"),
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
            mermaid_blocks(&m).len() == 2 && !m.contains("Failures"),
            "{m}"
        );
    }
}
