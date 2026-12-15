//! The self-contained HTML report (`apitest run --html`).
//!
//! One static file: inline CSS, no scripts, fonts or network fetches.
//! `<details>` collapses suites and tests, failed ones start open, and the
//! slowest tests are CSS bars, so the page works offline in any browser.

use std::fmt::Write as _;

use super::{Outcome, RunSummary, Severity, StepReport, SuiteReport, TestReport, duration, esc};

/// The stylesheet, inlined so the file needs nothing else.
const STYLE: &str = "body{font:14px/1.45 system-ui,sans-serif;margin:2em auto;max-width:60em;padding:0 1em;color:#222}\
table{border-collapse:collapse}td,th{padding:.25em .75em;text-align:left;border-bottom:1px solid #ddd}\
.pass{color:#1a7f37}.fail{color:#cf222e}.skip{color:#9a6700}.ms{color:#666}\
summary{cursor:pointer}details{margin:.3em 0 .3em 1.2em}\
pre{background:#f6f8fa;padding:.5em;white-space:pre-wrap;overflow-wrap:anywhere}\
.bar{background:#0969da;height:.9em;min-width:1px}.bars td:nth-child(2){width:50%}\
ol{margin:.2em 0}";

/// Renders suites as one self-contained HTML page: the run summary, the
/// slowest tests as bars, then every suite and test with its outcome,
/// duration, steps and failure messages.
///
/// `wall_ms` is the run's wall time, as for [`RunSummary::render`]. Every
/// value is escaped; the reports should come redacted, as
/// [`crate::run_suite`] returns them, since the page shows what they hold.
#[must_use]
pub fn html_report(suites: &[SuiteReport], wall_ms: f64) -> String {
    let summary = RunSummary::from(suites);
    let mut h = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
         <title>apitest report</title>\n<style>{STYLE}</style>\n</head>\n<body>\n\
         <h1>apitest report: {}</h1>\n",
        verdict(suites.iter().all(SuiteReport::passed))
    );
    summary_table(&mut h, &summary, wall_ms);
    slowest_bars(&mut h, &summary);
    h.push_str("<h2>Suites</h2>\n");
    for s in suites {
        suite_section(&mut h, s);
    }

    h.push_str("</body>\n</html>\n");
    h
}

/// `PASSED` or `FAILED`, coloured.
fn verdict(passed: bool) -> &'static str {
    if passed {
        "<span class=\"pass\">PASSED</span>"
    } else {
        "<span class=\"fail\">FAILED</span>"
    }
}

/// Appends the run's counts and times as a one-row table.
fn summary_table(h: &mut String, s: &RunSummary, wall_ms: f64) {
    let _ = writeln!(
        h,
        "<table class=\"summary\">\n<tr><th>Tests</th><th>Passed</th><th>Failed</th><th>Skipped</th>\
         <th>Wall time</th><th>Test time</th><th>Paused</th><th>Per test</th></tr>\n\
         <tr><td>{}</td><td class=\"pass\">{}</td><td class=\"fail\">{}</td><td class=\"skip\">{}</td>\
         <td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>\n</table>",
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

/// Appends the slowest tests as horizontal CSS bars, scaled to the slowest.
fn slowest_bars(h: &mut String, s: &RunSummary) {
    let Some(max) = s.slowest.first().map(|t| t.ms) else {
        return;
    };

    h.push_str("<h2>Slowest tests</h2>\n<table class=\"bars\">\n");
    for t in &s.slowest {
        // All slowest at 0 ms would divide by zero.
        let percent = if max > 0.0 { t.ms / max * 100.0 } else { 0.0 };
        let _ = writeln!(
            h,
            "<tr><td>{}::{}</td><td><div class=\"bar\" style=\"width:{percent:.1}%\"></div></td><td class=\"ms\">{}</td></tr>",
            esc(&t.suite),
            esc(&t.name),
            duration(t.ms)
        );
    }

    h.push_str("</table>\n");
}

/// Appends a suite as a `<details>` element, open if it failed, holding
/// its setup error, breaking drift, notes, tests and teardown errors.
fn suite_section(h: &mut String, s: &SuiteReport) {
    let (p, f, sk) = s.counts();
    let (mark, open) = if s.passed() {
        ("<span class=\"pass\">✓</span>", "")
    } else {
        ("<span class=\"fail\">✗</span>", " open")
    };
    let status = if s.not_run {
        "no test selected, not run".to_string()
    } else {
        format!("{p} passed, {f} failed, {sk} skipped")
    };
    let _ = writeln!(
        h,
        "<details{open}><summary>{mark} <strong>{}</strong> <span class=\"ms\">{status} in {}</span></summary>",
        esc(&s.suite),
        duration(s.duration_ms)
    );
    if let Some(e) = &s.setup_error {
        let _ = writeln!(
            h,
            "<p class=\"fail\">setup failed</p>\n<pre>{}</pre>",
            esc(e)
        );
    }

    drift_and_notes(h, s);
    for t in &s.tests {
        test_section(h, t);
    }

    for e in &s.teardown_errors {
        let _ = writeln!(
            h,
            "<p class=\"fail\">teardown failed</p>\n<pre>{}</pre>",
            esc(e)
        );
    }

    h.push_str("</details>\n");
}

/// Appends the breaking findings of each drift report as a list, then the
/// suite's notes.
fn drift_and_notes(h: &mut String, s: &SuiteReport) {
    for d in s.drift.iter().filter(|d| d.is_breaking()) {
        let _ = writeln!(
            h,
            "<p class=\"fail\">breaking contract drift: {}</p>\n<ul>",
            esc(&d.label())
        );
        for f in d
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Breaking)
        {
            let _ = writeln!(
                h,
                "<li>{}</li>",
                esc(&format!("{} @ {}: {}", f.operation, f.location, f.message))
            );
        }

        h.push_str("</ul>\n");
    }

    for n in &s.notes {
        let _ = writeln!(h, "<p class=\"ms\">{}</p>", esc(n));
    }
}

/// Appends a test as a `<details>` element, open if it failed, with its
/// steps, failure message and cleanup errors.
fn test_section(h: &mut String, t: &TestReport) {
    let (mark, note) = match &t.outcome {
        Outcome::Passed if t.teardown_errors.is_empty() => {
            ("<span class=\"pass\">✓</span>", String::new())
        }
        Outcome::Passed => ("<span class=\"fail\">✗</span>", " (cleanup failed)".into()),
        Outcome::Failed { .. } => ("<span class=\"fail\">✗</span>", String::new()),
        Outcome::Skipped { reason } => (
            "<span class=\"skip\">-</span>",
            format!(" (skipped: {})", esc(reason)),
        ),
    };
    let open = if t.passed() { "" } else { " open" };
    let _ = writeln!(
        h,
        "<details{open}><summary>{mark} {}{note} <span class=\"ms\">{}</span></summary>",
        esc(&t.name),
        duration(t.duration_ms)
    );
    if !t.steps.is_empty() {
        h.push_str("<ol>\n");
        t.steps.iter().for_each(|st| step_item(h, st));
        h.push_str("</ol>\n");
    }

    if let Outcome::Failed { message, .. } = &t.outcome {
        let _ = writeln!(h, "<pre>{}</pre>", esc(message));
    }

    for e in &t.teardown_errors {
        let _ = writeln!(
            h,
            "<p class=\"fail\">cleanup failed</p>\n<pre>{}</pre>",
            esc(e)
        );
    }

    h.push_str("</details>\n");
}

/// Appends a step as a list item: mark, name, duration, a person's verdict
/// and the step's error.
fn step_item(h: &mut String, st: &StepReport) {
    let mark = if st.error.is_none() {
        "<span class=\"pass\">✓</span>"
    } else {
        "<span class=\"fail\">✗</span>"
    };
    let verdict = st
        .verdict
        .as_ref()
        .map(|v| format!(" <i>({})</i>", esc(v)))
        .unwrap_or_default();
    let error = st
        .error
        .as_ref()
        .map(|e| format!("<pre>{}</pre>", esc(e)))
        .unwrap_or_default();
    let _ = writeln!(
        h,
        "<li>{mark} {} <span class=\"ms\">{}</span>{verdict}{error}</li>",
        esc(&st.name),
        duration(st.duration_ms)
    );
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

    /// Names and messages are escaped everywhere, so a test named
    /// `<script>` stays text.
    #[test]
    fn escapes_every_value() {
        let mut bad = test(
            "<script>alert(1)</script> | `x`",
            failed("got <b> & \"q\""),
            5.0,
            0.0,
        );
        bad.steps.push(StepReport {
            name: "<img src=x>".into(),
            duration_ms: 1.0,
            error: Some("<err>".into()),
            id: None,
            parent: None,
            verdict: Some("answer: <i>".into()),
        });
        bad.teardown_errors.push("<tt>".into());
        let mut s = suite("<s>", vec![bad]);
        s.setup_error = Some("<setup>".into());
        s.teardown_errors.push("<down>".into());
        let h = html_report(&[s], 5.0);
        assert!(!h.contains("<script"), "{h}");
        for raw in [
            "<img", "<err>", "<i>)", "<tt>", "<s>", "<setup>", "<down>", "<b>",
        ] {
            assert!(!h.contains(raw), "{raw} unescaped:\n{h}");
        }

        assert!(
            h.contains("&lt;script&gt;alert(1)&lt;/script&gt; | `x`"),
            "{h}"
        );
        assert!(h.contains("got &lt;b&gt; &amp; &quot;q&quot;"), "{h}");
    }

    /// The page is self-contained, with balanced `<details>`, failed tests
    /// open, passed ones closed, and bars scaled to the slowest test.
    #[test]
    fn structure() {
        let suites = [
            suite("a", vec![ok("fast", 50.0), ok("slow", 200.0)]),
            suite(
                "b",
                vec![
                    test("boom", failed("bad\nsecond line"), 10.0, 0.0),
                    test("later", Outcome::Skipped { reason: "r".into() }, 0.0, 0.0),
                ],
            ),
        ];
        let h = html_report(&suites, 300.0);
        assert!(h.starts_with("<!DOCTYPE html>\n<html lang=\"en\">"), "{h}");
        assert!(h.contains("<meta charset=\"utf-8\">"));
        assert!(!h.contains("<script") && !h.contains("http") && !h.contains("<link"));
        assert_eq!(
            h.matches("<details").count(),
            h.matches("</details>").count()
        );
        assert!(h.contains("FAILED</span></h1>"));
        assert!(h.contains("<td>4</td><td class=\"pass\">2</td><td class=\"fail\">1</td><td class=\"skip\">1</td><td>300 ms</td>"), "{h}");
        assert!(h.contains("<details open><summary><span class=\"fail\">✗</span> boom"));
        assert!(h.contains("<details><summary><span class=\"pass\">✓</span> slow"));
        assert!(h.contains("later (skipped: r)"));
        assert!(h.contains("<pre>bad\nsecond line</pre>"));
        assert!(
            h.contains("a::slow</td><td><div class=\"bar\" style=\"width:100.0%\">"),
            "{h}"
        );
        assert!(
            h.contains("a::fast</td><td><div class=\"bar\" style=\"width:25.0%\">"),
            "{h}"
        );
    }

    /// A run with no tests has no bars; slowest tests of 0 ms get empty
    /// bars rather than `NaN` widths.
    #[test]
    fn empty_and_instant_runs() {
        let h = html_report(&[suite("a", vec![])], 0.0);
        assert!(!h.contains("Slowest tests") && h.contains("PASSED"), "{h}");
        let h = html_report(&[suite("a", vec![ok("t", 0.0)])], 0.0);
        assert!(h.contains("width:0.0%") && !h.contains("NaN"), "{h}");
    }

    /// Breaking drift findings and suite notes are shown, escaped; other
    /// findings are not.
    #[test]
    fn shows_breaking_drift_and_notes() {
        let mut s = suite("a", vec![ok("t", 1.0)]);
        s.drift.push(crate::report::tests::breaking_drift());
        s.notes.push("contract 'hub' has no <live> spec".into());
        let h = html_report(&[s], 1.0);
        assert!(
            h.contains("<li>getInvoice @ response 200.total: property removed</li>"),
            "{h}"
        );
        assert!(
            h.contains("contract &apos;hub&apos; has no &lt;live&gt; spec"),
            "{h}"
        );
        assert!(!h.contains("format changed"), "{h}");
    }
}
