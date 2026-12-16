# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.7](https://github.com/sunsided/apitest/compare/v0.2.6...v0.2.7) - 2026-12-16

### Fixed

- Fix audit findings: secrets, drift, load runs and atomic writes ([#247](https://github.com/sunsided/apitest/pull/247))

## [0.2.6](https://github.com/sunsided/apitest/compare/v0.2.5...v0.2.6) - 2026-12-15

### Changed

- Show suite state in the TUI tree and fold passed suites ([#244](https://github.com/sunsided/apitest/pull/244))
- *(tui)* q during a setup that then fails quits once it failed
- *(tui)* a stopped run leaves its suite unmarked, not failed
- *(tui)* let a second q stop a setup that hangs
- *(tui)* cue the setup pause on the modal, assert the failure notice
- *(tui)* show suite state in the tree and fold passed suites
- *(tui)* stop the run on q, and keep a failed setup's exit code
- *(tui)* run the project's setup steps inside the UI

## [0.2.5](https://github.com/sunsided/apitest/compare/v0.2.4...v0.2.5) - 2026-12-14

### Added

- Add sign, verify and base64url to the script API ([#240](https://github.com/sunsided/apitest/pull/240))

## [0.2.4](https://github.com/sunsided/apitest/compare/v0.2.3...v0.2.4) - 2026-12-14

### Changed

- Skip npm packages that are already published ([#238](https://github.com/sunsided/apitest/pull/238))

## [0.2.3](https://github.com/sunsided/apitest/compare/v0.2.2...v0.2.3) - 2026-12-14

### Changed

- Show a failure's detail lines in the Markdown summary ([#236](https://github.com/sunsided/apitest/pull/236))

## [0.2.2](https://github.com/sunsided/apitest/compare/v0.2.1...v0.2.2) - 2026-12-12

### Changed

- Pin only command lines when trusting vars: commands ([#233](https://github.com/sunsided/apitest/pull/233))
- Take a variable from a command's output, behind a trust step ([#229](https://github.com/sunsided/apitest/pull/229))
- Rerun a selection of tests under --cargo in one cargo invocation ([#227](https://github.com/sunsided/apitest/pull/227))
- Use one run loop so a failed run-fixture teardown fails every report ([#226](https://github.com/sunsided/apitest/pull/226))
- Share cargo's selection flags between tui --cargo and cargo apitest ([#224](https://github.com/sunsided/apitest/pull/224))
- Write the harness lockfile before the last SuiteFinished ([#234](https://github.com/sunsided/apitest/pull/234))

## [0.2.1](https://github.com/sunsided/apitest/compare/v0.2.0...v0.2.1) - 2026-12-11

### Changed

- Show the slowest tests by name in the Markdown report ([#220](https://github.com/sunsided/apitest/pull/220))

### Fixed

- Fix a race in the outlives-cargo kill test ([#221](https://github.com/sunsided/apitest/pull/221))

## [0.2.0](https://github.com/sunsided/apitest/releases/tag/v0.2.0) - 2026-12-11

### Added

- Add cargo apitest, a cargo subcommand for Rust suites ([#193](https://github.com/sunsided/apitest/pull/193))
- Add the Call tab to the TUI ([#175](https://github.com/sunsided/apitest/pull/175))
- Add the Load tab to the TUI, with LoadTick events from load runs ([#173](https://github.com/sunsided/apitest/pull/173))
- Add the Env tab to the TUI ([#166](https://github.com/sunsided/apitest/pull/166))
- Add the Contracts tab to the TUI ([#165](https://github.com/sunsided/apitest/pull/165))
- Add cx.ask and cx.ask_secret ([#155](https://github.com/sunsided/apitest/pull/155))
- Add the Run tab: live tree, timeline, detail and reruns ([#137](https://github.com/sunsided/apitest/pull/137))
- Add the apitest tui shell on the run event stream ([#135](https://github.com/sunsided/apitest/pull/135))
- Add apitest check and apitest contract pin ([#78](https://github.com/sunsided/apitest/pull/78))
- Add --color and colour the result marks
- Add a Gherkin frontend that compiles .feature files into suites
- Add --against and --against-spec to the CLI
- Add apitest call for one-off requests without a spec
- Add strict workspace lints and forbid unsafe code
- Add crate READMEs, metadata and README doctests
- Add supply-chain checks and REUSE licensing

### Changed

- Flag a test id that two cargo test binaries define ([#212](https://github.com/sunsided/apitest/pull/212))
- Record a fingerprint of each RUSTFLAGS variable, not its value ([#214](https://github.com/sunsided/apitest/pull/214))
- Kill cargo's process group when a --cargo cancel times out ([#213](https://github.com/sunsided/apitest/pull/213))
- Show a failed cargo that no red test explains as [cargo]::exit ([#211](https://github.com/sunsided/apitest/pull/211))
- Write the suite file atomically when saving a call as a step ([#208](https://github.com/sunsided/apitest/pull/208))
- Mask lifecycle step secrets in apitest setup and teardown ([#207](https://github.com/sunsided/apitest/pull/207))
- Compare and pin apitest tui --cargo runs ([#205](https://github.com/sunsided/apitest/pull/205))
- Reject duplicate suite names in run_suites ([#196](https://github.com/sunsided/apitest/pull/196))
- Fold apitest-tui into apitest-cli as the tui module ([#195](https://github.com/sunsided/apitest/pull/195))
- Run Rust suites in the TUI with apitest tui --cargo ([#190](https://github.com/sunsided/apitest/pull/190))
- Declare required variables in suite files and honor them in load runs ([#189](https://github.com/sunsided/apitest/pull/189))
- Declare required variables in apitest.nova ([#186](https://github.com/sunsided/apitest/pull/186))
- Click tabs, rows and key hints in the TUI, and scroll with the wheel ([#185](https://github.com/sunsided/apitest/pull/185))
- Send harness events to the listener in APITEST_EVENTS ([#184](https://github.com/sunsided/apitest/pull/184))
- Cancel apitest load with Ctrl-C and stream its events with --events ([#183](https://github.com/sunsided/apitest/pull/183))
- Write an HTML report and a Markdown summary with Mermaid charts ([#174](https://github.com/sunsided/apitest/pull/174))
- Print a run summary after apitest run ([#169](https://github.com/sunsided/apitest/pull/169))
- Rerun the TUI's suites when their files change ([#161](https://github.com/sunsided/apitest/pull/161))
- Ask a person at pause steps of run setup and teardown ([#160](https://github.com/sunsided/apitest/pull/160))
- Reject suites that share a name at load ([#159](https://github.com/sunsided/apitest/pull/159))
- Compare TUI runs with baselines from the history ([#156](https://github.com/sunsided/apitest/pull/156))
- Write each finished TUI run to a history directory ([#154](https://github.com/sunsided/apitest/pull/154))
- Write the lockfile only after a passed run, and merge on partial runs ([#148](https://github.com/sunsided/apitest/pull/148))
- Test the TUI run loop, terminal and apitest tui end to end ([#146](https://github.com/sunsided/apitest/pull/146))
- Cancel a running suite and still run its cleanups ([#139](https://github.com/sunsided/apitest/pull/139))
- Stream run events from the runner and add apitest run --events ndjson ([#134](https://github.com/sunsided/apitest/pull/134))
- Accept directories and apitest.nova as run arguments ([#123](https://github.com/sunsided/apitest/pull/123))
- Set up run-scoped fixtures once per run ([#110](https://github.com/sunsided/apitest/pull/110))
- Skip commented-out calls in apitest check ([#98](https://github.com/sunsided/apitest/pull/98))
- Answer TOTP challenges in configured login flows ([#99](https://github.com/sunsided/apitest/pull/99))
- Use the configured lockfile in check and contract pin ([#96](https://github.com/sunsided/apitest/pull/96))
- Take the load defaults from one place and reword the warning
- Keep failed tests out of the lockfile and note unchecked drift
- Let the last single-value flag win and name ignored load flags
- Document run setup and teardown
- Run setup and teardown steps around CLI runs
- End a fatal error with a newline in every rendering
- Leave boolean flags under credential names unmasked
- Show a rejected service URL without its credentials
- Keep the --against-spec target when --against is given
- Stop quoting malformed --var and -H arguments
- Mask output of suite files while they are loaded
- Report --tags that select no scenario in mixed runs
- Stop script callbacks that timed out
- Fail the load on malformed features instead of guessing
- Keep step credentials on the actor's service and mask literal ones
- Expand the crate READMEs for crates.io
- Catch run-together secret names in the apitest call name test
- Refuse service URLs with a query or fragment in apitest call
- Mask credentials by a shared word-based name test in apitest call
- Name .feature files in the remaining frontend lists
- Treat camelCase secret query names as secrets in apitest call
- Keep masking header credentials and secret query values in apitest call
- Validate apitest call input before reading the body
- Redact credentials passed on the command line in apitest call -v
- Pin the redirect policy of apitest call and report only failures
- Keep the raw response body and write it in apitest call
- Reject percentages as durations
- Test masking in apitest run, drift output and the final CLI error
- Load variables from .env files, check them up front, mask secrets
- Mention drift targets in the CLI README
- Do not follow cross-origin redirects in apitest call
- Render failures with miette on the terminal
- Compile the harness and server doc examples
- Document and lint-clean the CLI, Python bindings and macros
- Apply mechanical clippy fixes
- Raise MSRV to 1.95 and replace serde_yaml_ng with serde-saphyr
- Import apitest

### Fixed

- Resolve an interactive policy for each run
- Correct the API claims in the crate READMEs
- Resolve the login service in apitest call as the library does

### Removed

- Drop unpublished install routes from the CLI README
