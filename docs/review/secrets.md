---
title: Variables and secrets
applyTo: "crates/apitest/src/redact.rs,crates/apitest/src/dotenv.rs,crates/apitest/src/runner/vars.rs,crates/apitest/src/auth.rs,crates/apitest/src/call.rs,crates/apitest/src/call/**,crates/apitest/src/dsl/actor.rs,crates/apitest/src/report.rs,crates/apitest/src/report/**,crates/apitest/src/context.rs,crates/apitest/src/script/**,crates/apitest/src/cucumber/world.rs,crates/apitest/src/cucumber/builtin.rs,crates/apitest-cli/src/lib.rs,crates/apitest-cli/src/vars.rs,crates/apitest-cli/src/command_vars.rs,crates/apitest-cli/src/trust.rs,crates/apitest-cli/src/call.rs,crates/apitest-cli/src/call/**,crates/apitest-cli/src/tui/call_tab.rs,crates/apitest-cli/src/tui/call_tab/**,crates/apitest-cli/src/tui/ui/call.rs"
summary: Secrets never reach output unmasked, errors never quote templates or .env content, the process environment is only read.
---

# Variables and secrets

- Secrets never reach output unmasked. Anything written to a terminal, a log or a report
  (`cx.log`, script `print`, `SuiteReport`, `LoadReport`, drift messages, CLI output and
  errors) goes through the run's `Redactor`, or `redact::console` where no run is at hand.
  A new output path needs a test that a registered secret comes out as `***`.
- A credential is registered with the redactor as soon as it is known: the variables behind
  secret fields before interpolation can fail, the resolved value, and the header a login or
  token request returns (also on a cache hit).
- Errors never quote what may hold a secret: `${NAME}` templates (give a byte position),
  `.env` lines or values (give the kind of error and a position), response bodies of a login
  only through a report or the CLI, which mask them.
- The process environment is only read. Variables from `.env` files live in
  `RunConfig::env_file_vars`; never call `std::env::set_var` (it is `unsafe` in edition 2024).
- The lookup order is `--var`, the environment, `.env` files, `vars:`. A change to it, or to
  the up-front `check_variables`, updates the README section on variables.
- `vars:` commands run only when trusted (`crates/apitest-cli/src/trust.rs`): the trust
  hash covers the argv as written, the project directory and the config file's path, and
  nothing the command calls (direnv/mise model); prompts show names and argv escaped. Their
  output is a secret: registered with the redactor, never in reports, history or the
  run fingerprint (`RunConfig::command_vars` stays out of it).
- `.env` parsing and redaction handle untrusted input: keep the property tests in
  `tests/it/props.rs` (no registered secret survives, redaction is idempotent, errors quote
  no value) and the `dotenv` fuzz target passing.
