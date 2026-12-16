# apitest

[![CI](https://github.com/sunsided/apitest/actions/workflows/ci.yml/badge.svg)](https://github.com/sunsided/apitest/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/sunsided/apitest/graph/badge.svg)](https://codecov.io/gh/sunsided/apitest)
[![License](https://img.shields.io/badge/license-EUPL--1.2%20OR%20MIT%20OR%20Apache--2.0-blue)](#license)

| Crate | |
|---|---|
| [`apitest`](https://crates.io/crates/apitest) | [![crates.io](https://img.shields.io/crates/v/apitest.svg)](https://crates.io/crates/apitest) [![docs.rs](https://img.shields.io/docsrs/apitest)](https://docs.rs/apitest) |
| [`apitest-macros`](https://crates.io/crates/apitest-macros) | [![crates.io](https://img.shields.io/crates/v/apitest-macros.svg)](https://crates.io/crates/apitest-macros) |
| [`apitest-cli`](https://crates.io/crates/apitest-cli) | [![crates.io](https://img.shields.io/crates/v/apitest-cli.svg)](https://crates.io/crates/apitest-cli) |

API testing and load testing in Rust, with:

- **Reliable setup/teardown at every level.** Suite, virtual user, test, fixture and per-test hooks, plus `cx.defer(...)` cleanups. Cleanups run in LIFO order **even when a test fails, panics or times out**.
- **Contract pinning.** Suites bind to a checked-in OpenAPI document via `operationId`. Requests and responses are validated against it. Before any test runs, the service's *live* spec is diffed against the pin, limited to the operations and fields the suites actually use (recorded in `apitest.lock.nova`). Instead of, or besides, the live spec you can pick named comparison specs (files or URLs, e.g. what dev, QA and prod run, or your local branch), so the check doesn't need a running service. Incompatible changes fail loudly, reported per target.
- **One core, five frontends.** Suites can be written in **Rust, Rhai, JavaScript (QuickJS) or Python**, or as **Gherkin `.feature` files** with a generic step library. Every frontend gets the same semantics and the same runner, and the scripting ones the same `cx` API. Fixture values are JSON, so a Rust fixture can feed a JS test.
- **Functional and load runs from the same tests.** Any test can be a load scenario: constant VUs, a shared iteration budget, or ramping stages. You get HDR latency histograms and k6-style thresholds (`http.p95 < 300ms`).
- **Library or standalone.** Use it from `cargo test` (libtest-mimic harness, with `#[apitest::test]` attribute macros if you like), with nextest (process-per-test aware), from your own code, from pytest, via the `apitest` CLI, or via `npx @sunsided/apitest`.
- **In-process servers over real TCP.** `TestServer::axum(router)` (or `TestServer::spawn` for any framework) serves your app on an ephemeral port. Tests go through the whole ingress path: socket, HTTP, middleware, routing, extractors. Handlers are never called directly.
- **Post-quantum cryptography.** TLS offers the hybrid ML-KEM key exchange first, response signatures verify with ML-DSA, and scripts can `sign` and `verify` with ML-DSA keys, e.g. to test OAuth2 client assertions and tokens under PQC. See [Post-quantum cryptography](#post-quantum-cryptography).
- **Standard reports.** JUnit XML (GitHub, GitLab, Jenkins, IDEs) and JSON, plus a self-contained HTML page and a Markdown summary for pull requests. Contract drift and suite setup/teardown failures show up as their own test cases.
- **NOVA for config.** `apitest.nova` (project config) and `apitest.lock.nova` use [NOVA](https://novafile.dev/), with schemas in [`crates/apitest/schemas/`](https://github.com/sunsided/apitest/tree/main/crates/apitest/schemas) (`apitest-config.novs`, `apitest-lock.novs`). Both files are validated against them on load, with every issue reported by path. OpenAPI documents stay YAML/JSON because that's their standard format.

<!-- START doctoc generated TOC please keep comment here to allow auto update -->
<!-- DON'T EDIT THIS SECTION, INSTEAD RE-RUN doctoc TO UPDATE -->

- [Layout](#layout)
- [Lifecycle](#lifecycle)
  - [Run setup and teardown](#run-setup-and-teardown)
- [Writing tests](#writing-tests)
- [Authentication](#authentication)
  - [Response signatures](#response-signatures)
  - [Response digests](#response-digests)
  - [Post-quantum cryptography](#post-quantum-cryptography)
  - [Second factor: TOTP codes](#second-factor-totp-codes)
  - [Variables, `.env` files and redaction](#variables-env-files-and-redaction)
- [Tracing and headers](#tracing-and-headers)
- [The same suite in four languages](#the-same-suite-in-four-languages)
  - [Rust suite](#rust-suite)
  - [Rhai suite](#rhai-suite)
  - [JavaScript suite](#javascript-suite)
  - [Python suite](#python-suite)
  - [Assertion messages](#assertion-messages)
  - [Test data helpers](#test-data-helpers)
  - [Contracts for several services](#contracts-for-several-services)
  - [Waiting for something to happen](#waiting-for-something-to-happen)
  - [Per-test setup and teardown](#per-test-setup-and-teardown)
- [Gherkin (Cucumber)](#gherkin-cucumber)
- [Contract pinning](#contract-pinning)
- [Using it as a library (axum example)](#using-it-as-a-library-axum-example)
  - [Native-feeling Rust tests: attribute macros](#native-feeling-rust-tests-attribute-macros)
  - [nextest](#nextest)
  - [`cargo apitest`](#cargo-apitest)
  - [Interactive runs](#interactive-runs)
- [CLI](#cli)
  - [Run summary](#run-summary)
  - [HTML and Markdown reports](#html-and-markdown-reports)
  - [Cancelling a run](#cancelling-a-run)
  - [Terminal diagnostics](#terminal-diagnostics)
  - [Live progress: `--events ndjson`](#live-progress---events-ndjson)
  - [Terminal UI: `apitest tui`](#terminal-ui-apitest-tui)
  - [One-off requests: `apitest call`](#one-off-requests-apitest-call)
- [Load testing](#load-testing)
- [Python bindings](#python-bindings)
- [Tests](#tests)
- [npm](#npm)
- [GitHub Actions](#github-actions)
- [Open questions / next steps](#open-questions--next-steps)
- [License](#license)

<!-- END doctoc -->

## Layout

Four crates: the library, its proc macros, the CLI and the Python bindings. Library users don't pull in CLI dependencies. The npm package (`npm/`) wraps the CLI binary.

```
crates/apitest      the library
  features: load, axum (default) · rhai, js, cucumber, harness, macros, diagnostics (opt-in) · full (all of them)
            --no-default-features = core only (runner, contracts, HTTP, reports, NOVA config)
  src/context.rs    scope chain (run → suite → vu → test), values, default headers, defer/unwind, guarded execution
  src/suite.rs      Suite / Fixture / TestCase / TestOpts (concurrency, resources, timeout, setup, teardown)
  src/runner.rs     drift check → setup → serial/parallel scheduler → teardown → lockfile
  src/contract.rs   OpenAPI loading ($ref inlining, 3.0 `nullable`), validation, usage recording, drift diff, lockfile
  src/http.rs       language-neutral RequestOpts / Response, contract-aware send
  src/load.rs       executors, metrics, thresholds
  src/script/       SyncCtx (blocking facade) + rhai.rs + js.rs
  src/cucumber/     .feature files → suites: Gherkin parsing, tag expressions, step registry, built-in steps, per-scenario World
  src/serve.rs      TestServer (in-process, real TCP)
  src/harness.rs    cargo test / nextest integration
  src/registry.rs   collects #[apitest::test|fixture|suite] registrations (linkme)
  src/report.rs     console, JUnit XML
  src/diagnostic.rs miette rendering for the terminal (feature diagnostics)
  src/config.rs     apitest.nova
crates/apitest-macros  #[apitest::test], #[apitest::fixture], #[apitest::suite]
crates/apitest-cli  the `apitest` binary (clap); depends on apitest with rhai, js, cucumber, load, diagnostics
crates/apitest-py   pyo3 extension (`apitest._native`) + the `apitest` Python package (maturin)
npm/                @sunsided/apitest: launcher + per-platform binary packages + TypeScript types for JS suites
demo/               billing service specs (v1.0 pinned, v1.1 compatible, v2.0 breaking), suites in Rhai/JS/Gherkin, apitest.nova
```

`apitest`, `apitest-macros` and `apitest-cli` publish to crates.io with one shared version. The Python bindings build in CI but are not on PyPI yet.

As a library you'd typically add it as a dev-dependency:

```toml
[dev-dependencies]
apitest = { version = "…", features = ["harness", "macros"] }   # + "rhai" / "js" / "cucumber" for script suites
```

`harness` brings in clap transitively (libtest-mimic parses `cargo test` arguments with it). That's why it's opt-in and belongs in `[dev-dependencies]`.

## Lifecycle

```text
run setup                                         (once per run, see below)
  per suite:
    contract drift check (live spec vs pinned, limited to the used surface)
    suite fixtures (setup) → before_all / setup
      vu fixtures                                 (one VU in functional runs, N under load)
        per test:
          test fixtures → before_each → test setup → body
          → test teardown → after_each → test cleanups + fixture teardowns (LIFO)
      vu cleanups
    after_all / teardown → suite cleanups + fixture teardowns (LIFO)
run teardown                                      (LIFO)
```

- Teardown steps run even if their setup counterpart, the body or another teardown failed. A fixture's teardown is registered only after its setup succeeded.
- A fixture setup that fails partway leaves no teardown, but it does not have to leave half-built state: a cleanup registered inside the setup (`cx.defer(..)`, `undo(..)`, a request's rollback) belongs to the fixture's scope and runs when that scope ends, also when a later step of the same setup fails. So register the cleanup of each thing right after creating it, and keep the fixture's teardown for what only makes sense once the whole setup stood.

  ```rhai
  s.fixture("account", "suite", |cx| {
    let id = cx.http("POST", "/accounts", #{ json: #{ email: unique_email("a") } }).expect(201).body.id;
    cx.defer(|cx| { cx.http("DELETE", `/accounts/${id}`).expect(204); });   // runs even if the next line fails
    cx.http("POST", `/accounts/${id}/confirm`).expect(204);
    id
  });
  ```
- A failed cleanup fails the test (`passed with cleanup errors` is not a pass).
- Bodies run on their own task with a timeout, so a panic or hang becomes a reported failure and the cleanups still run.
- A suite in which a filter (`--only`, a libtest filter) selects no test does not run at all: no drift check, no fixtures, no hooks. The console says `no test selected, suite not run` instead of a verdict, and the JSON report marks the suite with `"not_run": true`. It still counts as passed, since a filter that leaves a suite out is not a failure.

**Concurrency.** Tests are `serial` by default: a serial test waits for running tests to finish and runs alone. `parallel` tests overlap up to `max_parallel`. Parallel tests that name the same **resource** (`resources: ["db"]`) never overlap. The report always lists tests in declaration order.

### Run setup and teardown

Suites assume that the world they test exists: the users the actors log in as, a tenant, reference data. On an empty database it doesn't. Run setup creates it once, before the first suite, and run teardown removes it after the last one.

```yaml
# apitest.nova
setup:
  - run: ./scripts/seed-admin.sh       # a shell command, run in the directory of apitest.nova
  - suite: suites/bootstrap.rhai       # a suite file; every test of it must pass
  - pause: "plug in the card reader"   # waits for a person (see below)
teardown:
  - run: ./scripts/drop-test-users.sh
  - pause: "unplug the card reader"
stale: teardown                        # teardown (default) | ignore | fail
```

- A `run:` command sees the variables of the run (`vars:`, `.env` files, `--var`) and `APITEST_BASE_URL` in its environment. Its output is printed when it ends, with secrets masked like everywhere else. A non-zero exit fails the step.
- A failing setup step skips every test (each suite reports the failure as its setup error) and the teardown steps still run.
- Teardown steps run last one first, and each of them runs even if another failed. A failed step fails the run.
- Nothing is set up when a run selects no test.
- A `pause:` step shows its text to a person through the same prompt as [`cx.pause`](https://github.com/sunsided/apitest#interactive-runs), redacted, and waits. Continue (Enter) and skip (`s`) go on past the step. Fail (`f`, with an optional note) fails the step like a failing command: in setup no test runs, the teardown still runs and the run exits 1; in teardown the other steps still run and the state stays for the next start. Abort (`a`) does the same and also cancels the run. `run:` commands get no stdin, so a person can only be asked through `pause:`.
- A run that does not ask never prompts. Under the interactive policy `skip`, a setup with a `pause:` step runs none of its steps and no test: each suite reports its tests as skipped with the note `interactive setup skipped: …`, and the run passes (exit 0), as a suite of interactive tests only does. Under `fail` the setup fails, the tests are skipped and the run exits 1. In both, a teardown `pause:` is passed over, so the cleanup goes on; this also holds for the recorded teardown of an aborted run and for `apitest teardown`. `apitest load` never asks: a setup pause stops it. `apitest tui` asks a setup pause in its modal and a teardown pause on the terminal after it ends; under `skip` a setup pause runs no step, and the UI says so and runs nothing. Plans of the Rust harness (`cargo test`, nextest) have no `pause:` steps.

**Aborted runs.** Before its first step, a run records itself and its teardown steps in `.apitest/state.json` next to `apitest.nova` (the directory ignores itself in git). A run that is killed never removes that record. The next start finds it and, as `stale:` says, first runs the recorded teardown steps (`teardown`), starts over without them (`ignore`), or stops with exit code 2 (`fail`). Setup and teardown steps must therefore be safe to repeat, and a teardown step must cope with a setup that got only half-way. Two runs of one project at the same time are refused.

```mermaid
stateDiagram-v2
    direction LR
    state "check .apitest/state.json" as check
    state "stale: decides" as stale
    state "recorded teardown" as teardown_old
    state "setup steps" as setup
    state "suites" as tests
    state "teardown steps" as teardown
    [*] --> check: apitest run
    check --> setup: no record, record written
    check --> stale: record of an aborted run
    stale --> teardown_old: stale teardown (default)
    stale --> setup: stale ignore
    stale --> [*]: stale fail, exit 2
    teardown_old --> setup
    setup --> tests
    tests --> teardown
    teardown --> [*]: record removed
    tests --> [*]: killed, record stays
```

**Splitting the cycle.** `apitest setup` runs the setup steps and leaves them in place, and so does `apitest run --keep`. Later runs then reuse that setup: they neither set up nor tear down. `apitest teardown` runs the recorded teardown steps (or the configured ones when nothing is recorded), which is also the way out after an aborted run.

```bash
apitest setup             # seed once
apitest run               # as often as you like, against the seeded state
apitest teardown          # remove it again
```

**Rust.** A `harness = false` target registers closures instead:

```rust,ignore
Plan::new(cfg)
    .setup("seed admin", || async { seed_admin().await })
    .teardown("drop test users", || async { drop_test_users().await })
    .registered()
```

They follow the same rules, with the state in `.apitest/` of the package (`Plan::state_dir` moves it, `Plan::stale` sets the policy). Closures can't be recorded, so cleaning up after an aborted run uses the plan's current teardown steps. `APITEST_PHASE=setup cargo test --test api` and `APITEST_PHASE=teardown cargo test --test api` run one half on their own. For nextest see [below](#nextest).

Limits: rollbacks registered inside suites are not replayed after an abort, so run teardown is the safety net for them. Ctrl-C in `apitest run` cancels the run's suites but still runs the teardown steps (see [Cancelling a run](https://github.com/sunsided/apitest#cancelling-a-run)); a killed run is cleaned up by the next start.

**Run fixtures** hand a value to every suite, which run setup does not. `#[apitest::fixture(scope = "run")]` (or `Suite::fixture(name, Scope::Run, ..)`, or scope `"run"` in a script suite) is set up once per run, after the run setup and before the first suite, and its value sits on the run frame of every suite: tests take it as a parameter or read it with `cx.get(name)`. Its teardown runs after the last suite and the `finally` checks. A failing run fixture skips every test, like a failing setup step, but the `finally` checks still run: the run setup they check against is in place. A failing teardown fails the last suite of the run: its report carries the error as a suite teardown failure, in the terminal, the JUnit, JSON, HTML and Markdown reports, the event stream, the TUI and the exit code alike.

```rust,ignore
#[apitest::fixture(scope = "run")]
async fn admin_token() -> Result<String> { /* one login for all suites */ }
```

- With `cargo test` and `apitest run` the whole run is one process, so a run fixture runs once. Under nextest every test is a process of its own: each process sets up every run fixture of the binary once, and tears it down when it ends.
- The value is kept in memory only and never written to `.apitest/`, so a token from a run fixture does not end up on disk.
- Run fixtures see the run's services, variables and actors, but no contracts: they use raw requests or actors.
- `run_suite` on its own counts as a run of one suite; `run_suites` sets the run fixtures up once for all its suites.

## Writing tests

The regular case should read like the scenario it tests. Here is a multi-actor, multi-service flow, condensed from [`crates/apitest/tests/care_flow.rs`](https://github.com/sunsided/apitest/blob/main/crates/apitest/tests/care_flow.rs):

1. An existing Hub admin creates a Social Service user in the global setup.
2. A patient registers on the app as a demo user and confirms their e-mail by opening the link from the mail mock.
3. The patient creates an activation code.
4. The social worker uses the code to identify the patient, records therapy data and moves the case to "in progress".
5. Everything is rolled back at the end.

```rust
/// Global setup: the admin creates a Social Service user, removed after the suite.
#[apitest::fixture(scope = "suite")]
async fn social_worker(hub_admin: Actor) -> Result<Actor> {
    let email = unique_email("social");

    hub_admin
        .call("createUser")
        .json(json!({ "email": email, "password": PASSWORD, "role": "social_service" }))
        .expect(201)
        .rollback(|user| hub_admin.call("deleteUser").path("id", &user["id"]).expect(204))
        .await?;

    Ok(Actor::on("hub").login(email, PASSWORD)) // logs in lazily on first use
}

#[apitest::test]
async fn patient_onboarding(social_worker: Actor) -> Result<()> {
    let (app, mail) = (Actor::on("app"), Actor::on("mail"));
    let email = unique_email("patient");

    step(
        "patient registers as a demo user",
        app.call("registerPatient")
            .json(json!({ "email": email, "password": PASSWORD, "demo": true }))
            .expect(201),
    )
    .await?;
    undo(mail.delete("/messages").query("to", &email))?;

    step("patient confirms the e-mail by opening the link", async {
        let message: Mail = eventually!(
            mail.get("/messages")
                .query("to", &email)
                .expect(200)
                .await?
                .get("/0")
        )?;

        visit(&link_containing(&message.html, "/confirm")?).await
    })
    .await?;

    let patient = step(
        "patient logs in",
        Actor::on("app").login(&email, PASSWORD).signed_in(),
    )
    .await?;
    undo(patient.call("deletePatient").expect(204))?;

    let code: String = step(
        "patient creates an activation code",
        patient.call("createActivationCode").expect(201),
    )
    .await?
    .get("/code")?;

    let case = step(
        "social worker identifies the patient by code",
        social_worker
            .call("identifyPatient")
            .json(json!({ "activation_code": code }))
            .expect(201)
            .rollback(|case| social_worker.call("deleteCase").path("id", &case["id"]).expect(204)),
    )
    .await?;

    step(
        "social worker records therapy data",
        social_worker
            .call("putTherapy")
            .path("id", &case["id"])
            .json(json!({ "plan": "CBT", "sessions_per_week": 2 }))
            .expect(200),
    )
    .await?;

    step(
        "case moves to in progress",
        social_worker
            .call("updateCase")
            .path("id", &case["id"])
            .json(json!({ "status": "in_progress" }))
            .expect(200),
    )
    .await?;

    let current = social_worker
        .call("getCase")
        .path("id", &case["id"])
        .expect(200)
        .await?;

    assert_json!(current, { "status": "in_progress", "therapy": { "plan": "CBT" } });
    Ok(())
}
```

When a step fails, the step trail leads the failure message, and rollback still runs. The harness's `finally` check below confirms that nothing was left behind even though the test failed half-way:

```text
---- onboarding::patient_onboarding ----
steps:
  ✓ patient registers as a demo user [2 ms]
  ✓ patient confirms the e-mail by opening the link [420 ms]
  ✓ patient logs in [1 ms]
  ✓ patient creates an activation code [1 ms]
  ✓ social worker identifies the patient by code [1 ms]
  ✗ social worker records therapy data [0 ms]

step 'social worker records therapy data' failed: contract violation: request body of putTherapy does not match pinned 'hub' v1.0.0:
  - /sessions_per_week: 0 is less than the minimum of 1

test apitest::[finally] everything was rolled back ... ok
```

**What changed, compared with the builder style:**

```rust
// before
let inv = cx
    .call("billing", "createInvoice")?
    .json(body)
    .send()
    .await?
    .expect(201)?;
let id = inv.pointer("/id").cloned().context("no id")?;

cx.defer("delete invoice", move |cx| async move {
    cx.call("billing", "deleteInvoice")?
        .path("id", id)
        .send()
        .await?
        .expect(204)?;
    Ok(())
});

// after
user.call("createInvoice")
    .json(body)
    .expect(201)
    .rollback(|inv| user.call("deleteInvoice").path("id", &inv["id"]).expect(204))
    .await?;
```

**Cheat sheet** (everything is in `apitest::prelude`):

| Need | Write |
|---|---|
| someone calling an API | `Actor::on("hub")` plus `.login(user, pw)`, `.bearer(t)`, `.basic(u, p)`, `.api_key(h, k)`, `.client_credentials(..)`, or `actor("hub_admin")?` from config. Actors are serializable, so fixtures return them and tests take them as parameters |
| auth for a whole scope | `cx.bearer(token)`, `cx.basic(u, p)`, `cx.auth(Auth::login("hub", u, p))` |
| trace / headers sent | `cx.trace()` / `current_trace()?`, `resp.trace`, `resp.request.header("traceparent")`, `.no_trace()`, `.user_agent(..)` |
| a contract call / raw request | `actor.call("createUser")` / `actor.get("/messages")`. Await it directly; `.expect(201)` and `.expect_json(json!({..}))` are checked on await |
| a value from a response | `resp.get::<String>("/id")?` (JSON pointer plus deserialize, with an error showing the body); `resp["id"]` (like `serde_json::Value`) |
| create, then clean up | `.rollback(\|r\| actor.call("deleteX").path("id", &r["id"]))` registers the cleanup only once the creation succeeded |
| clean up later | `undo(request)?` for a prepared request; `defer("label", \|\| async { .. })?` for anything else |
| wait for an async effect | `eventually!(expr)?`, `eventually!(within: Duration::from_secs(60), { .. })?` |
| readable reports | `step("what happens", future_or_request).await?` |
| check part of a body | `assert_json!(resp, { "status": "in_progress" })` (partial match, error names the path) |
| test data | `unique("case")`, `unique_email("patient")` (unique across runs and parallel tests) |
| e-mail links | `link_containing(&mail.html, "/confirm")?`, then `visit(&link).await?` |
| several services | `RunConfig::new(..).service("hub", url)` or `services:` in `apitest.nova`. A contract uses the service named like it unless `.service(..)` says otherwise; with no services configured, everything uses `base_url` |
| the context after all | add a `cx: Ctx` parameter (any position) or call `cx()` |
| a check after all suites | `Plan::finally("nothing left behind", \|\| async { .. })` |

These helpers find the current context through a tokio task-local, which the runner installs for every fixture, hook, test and cleanup. Tasks you `tokio::spawn` yourself don't inherit it; pass `cx` there. `eventually!` is a macro on purpose: a closure-based `eventually(async || ..)` runs into rustc's "`Send` is not general enough" limitation inside `Send` test futures, while the macro inlines the retried block into the test's own future.

## Authentication

Auth is data on an actor (or a scope), resolved when a request is sent:

```rust
Actor::on("hub").bearer(token)                         // Authorization: Bearer …
Actor::on("hub").basic("user", "pw")                   // Authorization: Basic …
Actor::on("hub").api_key("X-Api-Key", key)             // any header
Actor::on("hub").login("admin@hub.test", "secret")     // via the service's login flow, lazily
let creds = ClientCredentials::new(token_url, id, secret).scope("reports.read");
Actor::on("reports").client_credentials(creds)         // OAuth2 client credentials grant
actor("hub_admin")?                                    // named actor from apitest.nova / RunConfig
cx.bearer(token);                                      // default auth for requests without one
```

- **Logins are lazy and cached.** `.login(..)` makes no request. The first request logs in, and concurrent first requests share that single login. The token is cached per service and identity for the run, refreshed before `expires_in`, and re-acquired once if the service answers `401` (for example after a test revoked it). Failures say who and where: `login as 'mallory' on 'svc' failed: status 401: {"error":"bad credentials"}`.
- **Login flows are configured once per service.** The default is to `POST` the contract operation `login` with `{username, password}` and read the token from `/token` or `/access_token`.
- **Accounts that may not exist yet:** an actor in `apitest.nova` can carry `ensure:`, a raw request that creates its account (`as`, `method`, `path`, `json` / `form` / `body`, `headers`; `${NAME}` is resolved in path, header values and body strings). When the actor's first login fails, the request is sent once, as the actor named in `as` (without `as`, unauthenticated to the actor's service), and the login is tried once more. It succeeds at most once per actor and process (a failed `ensure` is sent again by the next login), and a re-login after a `401` never triggers it. Accounts it creates are not removed afterwards, so later runs against the same database find them.
- **Second factor:** a login flow with `mfa:` answers a TOTP challenge. When the login response has a value at the `challenge_id` pointer, whatever its status, the current code goes to the `mfa.path` endpoint and the token is read from that response; without it, the login response is used as before. The secret is masked in all output. Each code is used once per process: a second sign-in with the same secret within one 30 s step waits for the next step, so a re-login can take up to 30 s. Separate processes (nextest) do not see each other's codes.
- **OAuth2 client credentials** use form or Basic client authentication, `scope` and `audience`, and are cached until shortly before they expire.
- **Precedence:** an explicit `Authorization` header (or `bearer`) on the request, then the request's `.auth(..)`, then the actor, then the named actor in `{ as }`, then the scope.
- **Scripts:** `cx.bearer(..)`, `cx.basic(..)`, `cx.auth({ type: "login", … })`, plus `{ as: "hub_admin" }` or `{ auth: { type: "basic", … } }` per request.

```text
# apitest.nova
auth:
  hub:
    operation: login
    body:
      email: "{username}"
      password: "{password}"
  staff:
    path: /auth/login
    mfa:
      type: totp
      secret: "${STAFF_TOTP_SECRET}"
      path: /auth/mfa                      # challenge endpoint
      body: { challenge_id: "{challenge_id}", code: "{code}" }
      challenge_id: /challenge/id          # JSON pointer into the login response
      token: /access_token                 # JSON pointer into the challenge response
actors:
  hub_admin:
    service: hub
    auth:
      type: login
      username: "${HUB_ADMIN_EMAIL}"
      password: "${HUB_ADMIN_PASSWORD}"
  staff:
    service: hub
    auth:
      type: login
      username: "${STAFF_EMAIL}"
      password: "${STAFF_PASSWORD}"
    ensure:                              # creates the account if the first login fails
      as: hub_admin
      method: POST
      path: /users
      json: { email: "${STAFF_EMAIL}", password: "${STAFF_PASSWORD}", role: staff }
  reporting:
    service: reports
    auth:
      type: client_credentials
      token_url: https://idp.example.test/oauth/token
      client_id: reporting
      client_secret: "${REPORTING_SECRET}"
```

### Response signatures

Suites can check HTTP message signatures (RFC 9421) on responses. The keys go into `apitest.nova` by the `keyid` the service signs with:

```yaml
signing_keys:
  5c99a490:
    alg: ed25519
    key: "MCowBQYDK2VwAyEA…"          # PEM, or base64 of the SPKI DER or the raw public key
  webhooks:
    alg: hmac-sha256
    key: "${WEBHOOK_SIGNING_SECRET}"  # the shared secret in base64, here from a variable
```

Keys a service publishes as a JSON Web Key Set go into `signing_jwks:`, a list of URLs (`${NAME}` allowed). A signature's `keyid` is looked up in `signing_keys:` first, then in each JWKS by `kid`:

```yaml
signing_jwks:
  - "${IDP_URL}/.well-known/jwks.json"
```

Each JWKS is fetched once per run, when a signature first needs a key, and a failed fetch fails every verification of the run with its URL (without the query) and the reason. The algorithm follows from the JWK: `OKP`/`Ed25519` is `ed25519`, `EC` with `P-256` or `P-384` is `ecdsa-p256-sha256` or `ecdsa-p384-sha384`, `RSA` with `alg: PS512` or `RS256` is `rsa-pss-sha512` or `rsa-v1_5-sha256` (an RSA JWK without `alg` cannot be used, since the key does not say which padding it signs with), and `oct` (with `alg: HS256` or none; other `HS*` algorithms are refused) is `hmac-sha256`. An `oct` secret is masked in logs and reports as soon as its JWKS is fetched, whether or not a signature uses it. ML-DSA has no finished JWK form yet, so ML-DSA keys go into `signing_keys:`. A `keyid` found nowhere is reported with the sources searched (`unknown keyid 'x': not in signing_keys or the JWKS at https://…`), and a JWK that cannot be used says why.

Then `r.verify_signature()` (Rhai, Python), `r.verifySignature()` (JavaScript) or `resp.verify_signature_with_run_keys().await?` (Rust) reads `Signature-Input` and `Signature`, rebuilds the signature base from the covered components and verifies each signature with the key its `keyid` names. Python passes the keys as `s.run(base_url, signing_keys={"webhooks": {"alg": "hmac-sha256", "key": "${WEBHOOK_SIGNING_SECRET}"}}, signing_jwks=["https://idp.example/.well-known/jwks.json"])`, and Rust code with keys at hand calls `resp.verify_signature(&keys)?` with an `apitest::signature::SigningKeys` map. `${NAME}` in a key is resolved like in actors: a run whose keys name an unset variable stops before the first test, and an `hmac-sha256` secret is masked in logs and reports.

The covered components can be `@status`, header fields of the response, header fields of the request with `;req`, and the request's `@method`, `@scheme`, `@authority`, `@path`, `@query`, `@query-param;name=..`, `@target-uri` and `@request-target`. Request components are accepted with or without `;req`, since some services leave it out. The query is the one the request was sent with; it is recorded in `r.request.query` (`Response::request.query`) and, as before, never shown in reports or error messages.

The algorithms are `ed25519`, `ecdsa-p256-sha256`, `ecdsa-p384-sha384`, `rsa-pss-sha512`, `rsa-v1_5-sha256` and `hmac-sha256`, and the post-quantum ML-DSA (FIPS 204) as `ml-dsa-44`, `ml-dsa-65` and `ml-dsa-87`, which are not in the RFC 9421 registry yet and so are named by the key. A signature whose `alg` differs from the key's, a `created` time in the future, a passed `expires` time, an unknown `keyid` and a missing covered header fail with the reason; an invalid signature fails with the signature base it was checked over. `nonce` is not checked, so a replayed response verifies. A signature only protects the body if it covers `content-digest`; check that digest as in [Response digests](#response-digests).

### Response digests

Suites can check the digest a service sends with its response. `resp.verify_digest()?` in Rust (`r.verify_digest()` in Rhai and Python, `r.verifyDigest()` in JavaScript) recomputes `Content-Digest` and `Repr-Digest` (RFC 9530), the older `Digest`, and `Content-MD5` over the body bytes as received. Every listed algorithm apitest knows (`sha-256`, `sha-512`, and for legacy headers `sha` and `md5`) must match; a response without any such digest fails too, since nothing was checked:

```text
Content-Digest sha-512 mismatch: expected 37SFv8q3…, got WZDPaVn/…
```

For custom signature headers, `apitest::digest` has the pieces: `hash(Algorithm::Sha256, &resp.bytes)`, `hmac(Algorithm::Sha256, key, data)`, and `hex(..)` / `base64(..)` for the text form. Scripts have the same, on the body bytes as `r.bytes` (a Rhai `Blob`, a JavaScript `Uint8Array`, Python `bytes`):

```js
const r = cx.http("GET", "/orders/42").expect(200);
const sig = base64(hmac("sha-256", cx.env("WEBHOOK_SECRET"), r.bytes));
assertEq(r.headers["x-signature"], sig);
```

The algorithm is always named (`md5`, `sha-1`, `sha-256`, `sha-512`); `data` and `key` are text (as UTF-8) or bytes. A text HMAC key is masked in logs and reports. See the [script API reference](https://github.com/sunsided/apitest/blob/main/docs/script-api.md#hashes-hmacs-and-signatures) for each frontend.

### Post-quantum cryptography

apitest can test services that have moved to post-quantum cryptography (PQC), and the classical algorithms stay available for those that haven't:

| Where | Post-quantum | Classical |
|---|---|---|
| TLS key exchange | hybrid X25519MLKEM768 (ML-KEM, FIPS 203), offered first | X25519, ECDHE |
| Response signatures (RFC 9421), `signing_keys:` | ML-DSA-44/65/87 (FIPS 204) | Ed25519, ECDSA P-256/P-384, RSA-PSS, RSA PKCS#1 v1.5, HMAC-SHA-256 |
| Scripts: `sign(alg, key, data)`, `verify(alg, key, data, sig)` | ML-DSA-44/65/87 | Ed25519, ECDSA P-256/P-384, RSA-PSS, RSA PKCS#1 v1.5 (`verify` also HMAC-SHA-256) |

All of it runs through `aws-lc-rs`, the crypto provider of the TLS stack. ML-DSA keys go into `signing_keys:` only, since ML-DSA has no finished JWK form yet. JWS and JOSE names for ML-DSA (such as `"alg": "ML-DSA-65"`) are IETF drafts too, so a script writes whichever name its authorization server expects.

A typical case is OAuth2 with ML-DSA: the suite authenticates as a client with a `private_key_jwt` client assertion (RFC 7523) or a DPoP proof (RFC 9449) signed with its ML-DSA key, and checks the signature of the token the server issues:

```mermaid
sequenceDiagram
    participant S as Suite (client)
    participant AS as Authorization server
    participant API as API under test
    S->>S: sign("ml-dsa-65", CLIENT_KEY, header.claims)
    S->>AS: POST /token, client_assertion=header.claims.signature
    AS->>AS: verify with the client's ML-DSA public key
    AS-->>S: access_token (JWS signed with the server's ML-DSA key)
    S->>S: verify("ml-dsa-65", AS_PUBLIC_KEY, token header.payload, token signature)
    S->>API: GET /resource, Authorization: Bearer access_token
    API-->>S: 200
```

`sign` takes the algorithm names of `signing_keys:` (`ml-dsa-65`, `ed25519`, `ecdsa-p256-sha256`, …) and a PKCS#8 private key (PEM or base64), or for ML-DSA the 32-byte seed. `base64url` encodes the JWS parts, and a text key is masked in logs and reports:

```js
const header = base64url(JSON.stringify({ alg: "ML-DSA-65", typ: "JWT", kid: "client-1" }));
const now = Math.floor(Date.now() / 1000);
const claims = base64url(JSON.stringify({ iss: "client", sub: "client", aud: cx.env("TOKEN_URL"), jti: unique("jti"), iat: now, exp: now + 60 }));
const assertion = `${header}.${claims}.${base64url(sign("ml-dsa-65", cx.env("CLIENT_KEY"), `${header}.${claims}`))}`;
```

`verify(alg, public_key, data, signature)` returns whether a signature is valid. The public key is PEM or base64 (SPKI), and the third JWS part goes in as it is:

```js
const [h, p, s] = cx.http("POST", "/token", { form: { grant_type: "client_credentials", client_assertion: assertion } }).expect(200).body.access_token.split(".");
assert(verify("ml-dsa-65", cx.env("AS_PUBLIC_KEY"), `${h}.${p}`, s), "access token signature");
```

Rhai and Python have the same functions; see the [script API reference](https://github.com/sunsided/apitest/blob/main/docs/script-api.md#hashes-hmacs-and-signatures). Ed25519, ECDSA and RSA are broken by Shor's algorithm once large quantum computers exist; they are here because services use them today.

### Second factor: TOTP codes

For accounts that sign in with an authenticator, `cx.totp(secret)` gives the current code for the base32 secret the enrollment returned (RFC 6238: 6 digits, 30 s, SHA-1 unless told otherwise):

```rhai
let challenge = cx.http("POST", "/auth/login", #{ json: #{ email: email, password: pw } }).expect(200).body;
let session = cx.http("POST", "/auth/mfa", #{ json: #{
    challenge_id: challenge.id,
    code: cx.totp(cx.env("STAFF_TOTP_SECRET")),
} }).expect(200).body;
```

| Rust | Rhai | JavaScript | Python |
|---|---|---|---|
| `totp::code(secret, &Options::default())?` | `cx.totp(secret)` | `cx.totp(secret)` | `cx.totp(secret)` |
| `Options { digits: 8, ..Options::default() }` | `cx.totp(secret, #{ digits: 8, period: 60, algorithm: "SHA256" })` | `cx.totp(secret, { digits: 8 })` | `cx.totp(secret, digits=8)` |
| `totp::from_uri(uri)?` | `cx.totp_uri(uri)` | `cx.totpUri(uri)` | `cx.totp_uri(uri)` |

`totp_uri` reads secret, digits, period and algorithm from an `otpauth://totp/…` enrollment URI; other parameters (`issuer`, …) are ignored, and an `otpauth://hotp/…` URI, a URI without `secret` or a value that cannot be read is an error. `time` (Unix seconds) computes the code for another moment. In scripts the secret is registered with the run's redactor; the code itself is not masked. A server accepts each code once, so a second sign-in with the same secret within one period has to wait for the next. `cx.totp` does not track that; a login flow with `mfa:` (see [Authentication](#authentication)) does.

### Variables, `.env` files and redaction

`${NAME}` works in every auth field and actor header, and `env("NAME")` / `cx.env("NAME")` read the same variables. A name is looked up in this order, highest first:

1. `--var NAME=…` (`RunConfig::var`)
2. the process environment
3. `.env` files, a later file winning over an earlier one (`.env.local` over `.env`)
4. `vars:` in `apitest.nova` (`RunConfig::var_default`), as defaults, or the output of a trusted command there

- **`.env` files** are parsed with [`dotenvy`](https://docs.rs/dotenvy) into the run's own variables; the process environment is never changed. Without `env_files:`, `.env` and `.env.local` next to `apitest.nova` are read if they exist. Files listed in `env_files:` (relative to `apitest.nova`) or passed with `--env-file` (repeatable, relative to the current directory, replacing the project's list) must exist. `--no-env-file` reads none. Errors name the file and a position, never its content. Keep `.env.local` out of git (this repository's [`.gitignore`](https://github.com/sunsided/apitest/blob/main/.gitignore) lists it); a dedicated test OAuth client's `client_id` and `client_secret` belong there or in CI secrets.
- **Checked up front.** Every `${NAME}` in the configured actors must resolve before any test starts. All missing names are reported at once, with the fields that use them, and `apitest run` / `load` exit with code 2. There is no fallback value. A set-but-empty variable counts as set (an empty `FOO` in the environment hides `FOO` in `.env`), but an empty variable anywhere in an actor (auth fields and headers, also inside `"Bearer ${TOKEN}"`) is an error; write a literal `""` for an intentionally empty value. A non-UTF-8 environment value is an error, not a fall-through.
- **Declared variables.** Scripts read variables through `cx.env` that no `${NAME}` mentions, so the check above can't see them. `requires:` in `apitest.nova` declares them, with a hint on where this project gets them (a wrapper task that mints tokens, CI secrets, a vault). `run`, `tui`, `load` and `setup` check them before anything runs. A missing variable stops them with code 2, as an unresolved `${NAME}` does, naming every missing one and printing the hint: `missing required variables: API_TOKEN; hint: run through task test`. A declared variable that is set but empty counts as missing. A `suites:` entry can declare its own `requires:`. Then only the suites of that file (or of the files below a directory entry) are skipped while its variables are missing, each test with the same message as its reason, and the run goes on. A suite file can also declare what it reads, next to the code: `s.requires(["API_TOKEN"])` in Rhai, JavaScript and Python, `Suite::new("admin").requires(["API_TOKEN"])` in Rust, and a feature tag `@requires(API_TOKEN,ADMIN_TOKEN)` in Gherkin (commas only: a tag ends at whitespace). Its variables are added to those of its `suites:` entry, and a miss skips that suite the same way, with the entry's hint or else the project's. `apitest load` and the TUI's Load tab skip a scenario whose suite misses a variable instead of running it; nothing is measured, the verdict is `SKIPPED` with the reason, and the run does not pass (exit code 1). Without a hint, the message says how to set variables in general. `apitest call` ignores `requires:`. The value of a declared variable whose name looks secret (`API_TOKEN`, `ADMIN_PASSWORD`) is masked like the secrets below.
- **Variables from commands.** A short-lived token can come from a command instead of a wrapper script, so `apitest tui` can start directly: `API_TOKEN: { command: ["./scripts/mint-token", "--audience", "api"], ttl: @duration("10m") }` under `vars:`. The command runs without a shell (`command` is the argv), in the directory of `apitest.nova` (a program given with a path is relative to it, a bare name is looked up in `PATH`), without input, and is stopped after `timeout:` (default 30 s). Its stdout, trimmed, is the value. A non-zero exit, a timeout (which also bounds waiting for anything the command left running with its output open) or output that is not UTF-8 stops the run with an error that names the variable and shows the command's stderr, masked and cut short. The precedence above holds: a variable set by `--var`, the environment or a `.env` file wins, and its command doesn't run at all, so wrappers keep working. A command runs once per process; with `ttl:`, the TUI fetches the value again before the next run once it is older (a run in progress keeps its value). The TUI waits for that fetch, up to the command's `timeout:`, before the run starts. The value is a secret: masked like the ones below, shown as `***` on the Env tab, and never written to reports, the history or the run's fingerprint. `setup:` and `teardown:` steps get it in their environment like the other variables.
- **Trust.** `apitest run`, `setup` and `teardown` run the project's code: its suites, the `run:` steps of `setup:` and `teardown:`, and once trusted its `vars:` commands. That is the same boundary as `cargo test` or npm scripts: run them only in a project whose code you trust. Trust for `vars:` commands exists for one thing: merely *loading* a config (the TUI's Env tab, `apitest load`) must not run commands from a freshly cloned repository. So a command runs only once you trusted it, the way direnv and mise handle `.envrc` and `mise.toml`. `apitest trust` lists the project's commands and asks once (`y/N`; without a terminal it refuses unless you pass `--yes`). `apitest trust --list` shows which are trusted, and `apitest trust --revoke` forgets them. Trust is kept per config file: trusting or revoking `--config ci.nova` leaves the trust of `apitest.nova` in the same directory alone. Names and arguments with spaces, control, bidi or zero-width characters are shown quoted and escaped, and `apitest.nova` may not put control characters into a command at all. The record lives outside the repository, in `$XDG_CONFIG_HOME/apitest/trust.json` (else `~/.config/apitest/trust.json`; `%APPDATA%\apitest\trust.json` on Windows). It holds a SHA-256 per command over its command line as written (the argv), the project's canonical directory and the path of the config file that declares it.

  ```mermaid
  flowchart LR
      cmd["vars: command"] --> ci{"APITEST_TRUST_COMMANDS=1?"}
      ci -->|yes| run["runs, stdout<br/>becomes the variable"]
      ci -->|no| pinned{"pin in trust.json<br/>matches?"}
      pinned -->|yes| run
      pinned -->|no| missing["not run, variable missing<br/>(untrusted command)"]
      trust["apitest trust"] -.->|records the pin| pinned
  ```
  - **Pinned:** the command lines, the project directory and the config file's path. Nothing else.
  - **Not pinned:** the scripts and programs the commands call, and anything they read. An edited `./scripts/mint-token` (after a `git pull`, say) runs without asking again, so review changes to it as you would any code of the project. A program given with a path is relative to the project directory; a bare name is looked up in the absolute directories of `PATH` (with `.exe` on Windows) each time it runs.
  - Editing a URL or a suite needs no new trust; a changed command line, or the same one in another directory or config file, does. Trust is checked again right before each command runs, so `apitest trust --revoke` also stops the TUI's next refresh. A trust file written by an older apitest, whose pins covered more, still reads, but its pins no longer match: the commands count as untrusted until you run `apitest trust` again.
  - An untrusted command is not run, and its variable counts as missing. `run`, `tui`, `load` and `setup` stop with ``missing required variables: API_TOKEN (untrusted command: run `apitest trust`)``, and the TUI's Env tab marks it `(untrusted command)`. `apitest call`, which ignores `requires:`, treats it as any unset variable. In CI, `APITEST_TRUST_COMMANDS=1` trusts every command without the file. A command whose program is missing never runs: its variable counts as missing the same way, with `command not runnable: program ./scripts/mint-token not found` as the reason.
- **Secrets are masked.** Passwords, client secrets, bearer tokens, API keys and header values of actors and `Auth`s, and every token a login or client-credentials grant returns, are replaced with `***` in `cx.log`, Rhai `print` / `debug` and JS `console.log`, errors and reports (console, JUnit, JSON). Python's own `print` writes straight to stdout and is not masked; use `cx.log` there. Values shorter than 4 characters are not masked, so that a one-letter test password does not garble every line.
- **Redaction patterns** mask anything else that must never be printed: `redact:` in `apitest.nova` (see the [schema](https://github.com/sunsided/apitest/blob/main/crates/apitest/schemas/apitest-config.novs)) and `--redact` (repeatable) take regular expressions, and every match becomes `***`. An invalid pattern is a configuration error.
- Actors stay templates: serialized or written anywhere, they keep `${SECRET}`, never the value, and nothing from `.env` reaches the lockfile.

```text
# apitest.nova
vars:
  REPORTING_CLIENT_ID: reporting-test   # default; .env, the environment or --var win
  ADMIN_TOKEN:                          # a command's stdout, once `apitest trust` allowed it
    command: ["./scripts/mint-token", "--audience", "admin"]
    ttl: @duration("10m")               # the TUI fetches it again after this
env_files: [.env, .env.local]           # optional; the default list, but listed files must exist
redact:
  - "cust-[0-9]+"
requires:                               # checked before anything runs
  vars: [REPORTING_CLIENT_SECRET]
  hint: "copy .env.local.example to .env.local and fill in the secret"
suites:
  - suites/reports.rhai
  - path: suites/admin.rhai             # skipped, not failed, without ADMIN_TOKEN
    requires: { vars: [ADMIN_TOKEN], hint: "export it from the vault" }
actors:
  reporting:
    service: reports
    auth:
      type: client_credentials
      token_url: https://idp.example.test/oauth/token
      client_id: "${REPORTING_CLIENT_ID}"
      client_secret: "${REPORTING_CLIENT_SECRET}"
```

```bash
# .env.local (not committed)
REPORTING_CLIENT_SECRET=…
```

The same from Rust:

```rust
let cfg = RunConfig::new(base_url)
    .var_default("REPORTING_CLIENT_ID", "reporting-test")
    .env_file(".env")?
    .env_file(".env.local")?
    .redact_pattern("cust-[0-9]+")?
    .actor(
        "reporting",
        "reports",
        Auth::ClientCredentials(ClientCredentials::new(
            token_url,
            "${REPORTING_CLIENT_ID}",
            "${REPORTING_CLIENT_SECRET}",
        )),
    );
```

## Tracing and headers

Every request carries trace context unless you opt out. W3C Trace Context is the default; other formats can be added or used instead:

| `formats:` | Headers |
|---|---|
| `w3c` (default; also Azure Monitor) | `traceparent: 00-<trace-id>-<span-id>-01`, plus `tracestate` and `baggage` if configured |
| `b3` / `b3multi` | `b3: <trace>-<span>-1` / `X-B3-TraceId`, `X-B3-SpanId`, `X-B3-Sampled` |
| `xray` | `X-Amzn-Trace-Id: Root=1-<time>-<rest>;Parent=<span>;Sampled=1` |
| `gcp` | `X-Cloud-Trace-Context: <trace>/<span decimal>;o=1` |
| `datadog` | `x-datadog-trace-id`, `x-datadog-parent-id`, `x-datadog-sampling-priority`, `x-datadog-tags: _dd.p.tid=…` |

- **One trace per test by default** (`scope: request | test | suite | run`), and a new span for every request. All formats carry the same 128-bit ID, so a failing test's requests can be found in any backend.
- **Opt out** globally (`tracing: { enabled: false }` or `--no-trace`), per suite (`.no_tracing()`) or per request (`.no_trace()` or `{ trace: false }`). `.trace(true)` forces trace headers even when tracing is off. A `traceparent` you set yourself is never replaced.
- **Read it in tests:** `cx.trace()` returns the test's trace. Every response has `resp.trace` (the span that was sent) and `resp.request` (method, URL and all sent headers), so you can check what a service echoes or logs. `Traceparent::parse(..)` validates echoed values. The same works in Rhai, JS and Python.
- **Parent traces:** `tracing: { parent: "00-…-01" }` makes every request join that trace. `inherit_env: true` uses `TRACEPARENT`/`TRACESTATE` from the environment (OpenTelemetry's environment-carrier convention). This is off by default because CI platforms often export a `TRACEPARENT` of their own, which would put every test into a single trace.
- **Baggage:** static `baggage:` entries, and `test_baggage: true` adds `apitest.suite` and `apitest.test`, so a service's logs can name the test.

**Scope headers and credentials stay home.** Headers set on a scope (`cx.header(..)` / `cx.default_header(..)`, `Suite::header`) often carry a tenant id or an API key. They are added only to requests that go to the origin (scheme, host and port) of `base_url` or of a configured service. A request to any other origin, such as an absolute URL in a Gherkin step, a link followed with `visit()` or an `Actor::anywhere()` request, goes without them, as it goes without the actor's credentials. The same holds for a scope's credentials (`cx.bearer(..)`, `cx.basic(..)`, `cx.auth(..)`). A header or credentials given on the request itself are always sent.

**User-Agent** defaults to `apitest/<version>`. Override it globally (`RunConfig::user_agent`, `user_agent:` in `apitest.nova`, `--user-agent`), per suite (`Suite::user_agent`), per scope (`cx.default_header("User-Agent", ..)`), per actor (`.user_agent(..)`) or per request (`.user_agent(..)`). The innermost one wins.

## The same suite in four languages

The [script API reference](https://github.com/sunsided/apitest/blob/main/docs/script-api.md) lists every function of the Rhai, JavaScript and Python frontends side by side.

### Rust suite

Attribute macros and actors; the builder API also exists.

```rust
#[apitest::suite]
fn billing() -> Result<Suite> {
    Suite::new("billing").pinned("billing", "specs/billing-1.0.yaml")
}

/// One login per suite; revoked when the suite ends.
#[apitest::fixture(scope = "suite")]
async fn user() -> Result<Actor> {
    let anon = Actor::on("billing");
    let token: String = anon
        .call("issueToken")
        .form(&[("user", "demo"), ("pass", "secret")])
        .expect(200)
        .await?
        .get("/access_token")?;

    let user = anon.with_bearer(token);
    undo(user.call("revokeToken").expect(204))?;
    Ok(user)
}

#[apitest::test(parallel)]
async fn create_invoice(user: Actor) -> Result<()> {
    user.call("createInvoice")
        .json(json!({ "amount": 4200, "currency": "EUR" }))
        .expect(201)
        .rollback(|inv| user.call("deleteInvoice").path("id", &inv["id"]).expect(204))
        .await?;
    Ok(())
}
```

### Rhai suite

`cx.op` instead of `cx.call`, because `call` is reserved in Rhai.

Three things to know about Rhai suite files:

- **Reserved words.** Rhai reserves more words than it uses, among them `call`, `case`, `match`, `new`, `default`, `public`, `static`, `go` and `spawn`. A variable named like one fails to compile (`'case' is a reserved keyword`).
- **The file ends with its suite.** A suite file evaluates to its suite (the final `s`) or to an array of suites. Tests added after that line produce a load error, which names the file and position: `suites/patient.rhai:92:1: Expecting ';' to terminate this statement`, with a hint about the final expression.
- **Imports.** `import "lib/signup" as signup;` looks for `lib/signup.rhai` next to the suite file, whatever directory apitest runs from; imports inside a module are relative to the suite file's directory too. A module imported at the top of the file can be used inside the suite's tests, fixtures and hooks. For that, write the import on its own unindented line with an alias, as above.

```rhai
let s = suite("billing");
s.contract("billing", "../specs/billing-1.0.yaml",
           #{ live_spec: "/openapi.json" });

s.fixture("token", "suite",
  |cx| {
    let r = cx.op("billing", "issueToken",
      #{ form: #{ user: "demo", pass: "secret" } }).expect(200);
    cx.header("Authorization", `Bearer ${r.body.access_token}`);
    r.body.access_token
  },
  |cx| { cx.op("billing", "revokeToken").expect(204); });

s.test("create invoice", #{ parallel: true }, |cx| {
  let id = cx.op("billing", "createInvoice",
    #{ json: #{ amount: 4200, currency: "EUR" } }).expect(201).body.id;
  cx.defer(|cx| {
    cx.op("billing", "deleteInvoice", #{ path: #{ id: id } }).expect(204);
  });
});
s
```

### JavaScript suite

Synchronous like k6, with one QuickJS runtime per worker or VU. `r.body`
holds JavaScript numbers, so an integer above 2^53 (a 64-bit id, say)
loses digits; read such values from `r.text`.

```js
const s = suite("billing");
s.contract("billing", "../specs/billing-1.0.yaml",
           { liveSpec: "/openapi.json" });

s.fixture("token", "vu",
  (cx) => {
    const r = cx.call("billing", "issueToken",
      { form: { user: "demo", pass: "secret" } }).expect(200);
    cx.header("Authorization", `Bearer ${r.body.access_token}`);
    return r.body.access_token;
  },
  (cx) => cx.call("billing", "revokeToken").expect(204));

s.test("create invoice", { parallel: true }, (cx) => {
  const inv = cx.call("billing", "createInvoice",
    { json: { amount: 4200, currency: "EUR" } }).expect(201).body;
  cx.defer(() => cx.call("billing", "deleteInvoice",
    { path: { id: inv.id } }).expect(204));
});
```

A failing test reports the suite file's own lines, innermost call first; apitest's runtime frames are left out:

```text
GET http://localhost:8080/profile failed: error sending request
    at fetchProfile (suites/account.js:3:13)
    at <anonymous> (suites/account.js:6:3)
```

### Python suite

pytest-style `yield` fixtures.

```python
s = apitest.Suite("billing")
s.contract("billing", "specs/billing-1.0.yaml",
           live_spec="/openapi.json")

@s.fixture(scope="suite")
def token(cx):
    r = cx.call("billing", "issueToken",
                form={"user": "demo", "pass": "secret"}).expect(200)
    cx.header("Authorization", f"Bearer {r.body['access_token']}")
    yield r.body["access_token"]
    cx.call("billing", "revokeToken").expect(204)

@s.test(parallel=True)
def create_invoice(cx):
    inv = cx.call("billing", "createInvoice",
                  json={"amount": 4200, "currency": "EUR"}).expect(201).body
    cx.defer(lambda cx: cx.call("billing", "deleteInvoice",
                                path={"id": inv["id"]}).expect(204))

report = s.run("http://127.0.0.1:8080")
```

### Assertion messages

A failed status check reads `expected status 401, got 200: <body>`. Every frontend can put the intent in front of it:

| | Status | Equality |
|---|---|---|
| Rust | `resp.expect(401).context("unconfirmed sign-in must be refused")?` | `ensure!(a == b, "ids differ")` |
| Rhai | `resp.expect(401, "unconfirmed sign-in must be refused")` | `assert_eq(a, b, "ids differ")` |
| JavaScript | `resp.expect(401, "unconfirmed sign-in must be refused")` | `assertEq(a, b, "ids differ")` |
| Python | `resp.expect(401, "unconfirmed sign-in must be refused")` | `assert a == b, "ids differ"` |

The failure then reads `unconfirmed sign-in must be refused: expected status 401, got 200: <body>`.

### Test data helpers

| | Rust (`apitest::dsl`) | Rhai | JavaScript | Python |
|---|---|---|---|---|
| Unique value | `unique("user")` | `unique("user")` | `unique("user")` | `apitest.unique("user")` |
| Unique e-mail | `unique_email("user")` | `unique_email("user")` | `uniqueEmail("user")` | `apitest.unique_email("user")` |
| Regex capture | `capture(text, r"token=([\w-]+)")?` | `re_capture(text, "token=([\\w-]+)")` | `text.match(/token=([\w-]+)/)?.[1]` | `re.search(...)` |
| Now, today (UTC) | `now()`, `today()` | `now()`, `today()` | `new Date().toISOString()` | `datetime.now(timezone.utc)` |
| Date arithmetic | `date_add("2026-12-08", 86_400)?` | `date_add(today(), #{ days: 1 })` | `Date` | `timedelta` |

- `unique` gives `user-<run>-<n>`, different across runs, parallel tests and processes; `unique_email` puts it on the reserved `example.test` domain.
- The capture helpers return the first capture group of the first match (the whole match if the pattern has no group), and nothing (`None`, `()`) without a match.
- Dates are text in UTC: `2026-12-08` and `2026-12-08T14:30:00Z`. `date_add` takes `days`, `hours`, `minutes` and `seconds` (negative moves back); a date moved by whole days stays a date. This is the runner's clock: when a test needs the service's notion of now, read the `Date` header of a response.
- JavaScript and Python bring their own regular expressions and dates, so only `unique` was added there.

### Contracts for several services

A suite can pin one contract per service. A contract's calls go to the service with the contract's name if `services:` has one, and to `base_url` otherwise. The `service` option names another one:

```rhai
let s = suite("signup");
s.contract("auth", "../docs/openapi-auth.json");                     // → services.auth
s.contract("api", "../docs/openapi.json", #{ service: "backend" });  // → services.backend

s.test("sign up and read the profile", |cx| {
    let token = cx.op("auth", "login", #{ json: #{ email: "a@b.test", password: "pw" } }).expect(200).body.token;
    cx.op("api", "get_profile", #{ bearer: token }).expect(200);
});
s
```

JavaScript takes `{ service: "backend" }`, Python `service="backend"`, Rust `Contract::pinned(..)?.service("backend")`. Calls to both services are validated against their own spec and recorded in the lockfile.

### Waiting for something to happen

For effects that arrive later (a mail in a mailbox, a flag a background job sets), retry a block until it passes instead of sleeping for a guessed time:

| Rust | Rhai | JavaScript | Python |
|---|---|---|---|
| `eventually!(within: Duration::from_secs(30), { .. })?` | `eventually(#{ timeout_ms: 30000 }, \|\| { .. })` | `eventually(() => { .. }, { timeoutMs: 30000 })` | `apitest.eventually(fn, timeout=30)` |

```js
const profile = eventually(() => {
  const p = cx.http("GET", "/v1/profile").expect(200).body;
  assert(p.verified, "not verified yet");
  return p;
}, { timeoutMs: 30000 });
```

The block is retried while it fails (throws, or a failing `expect`/`assert`), and its value is the result. The default limit is 10 s; attempts are 50 ms apart at first, growing by 1.5× up to 1 s, or a fixed `interval_ms` / `intervalMs` / `interval` apart. When the time is up, the last error is reported together with the number of attempts. For a plain wait there is `sleep(ms)` in Rhai and JavaScript (also as `cx.sleep(ms)`) and `apitest.sleep(seconds)` in Python. Both stop with an error, as `eventually` does, once the test times out.

### Per-test setup and teardown

Per-test setup/teardown and resource locks look like this in Rhai (other languages are equivalent):

```rhai
s.test("per-test setup and teardown", #{
    parallel: true, resources: ["invoices"], timeout_ms: 5000,
    setup: |cx| {
        let invoice = cx.op("billing", "createInvoice", #{ json: #{ amount: 1, currency: "USD" } })
            .expect(201);
        cx.set("invoice_id", invoice.body.id)
    },
    teardown: |cx| {
        cx.op("billing", "deleteInvoice", #{ path: #{ id: cx.get("invoice_id") } })
            .expect(204)
    },
}, |cx| { /* body */ });
```

## Gherkin (Cucumber)

`.feature` files run on the same runner as the other frontends, so a Gherkin spec that is reviewed as documentation gets contract pinning, drift checks, validation, cleanups and the same reports. A feature becomes a suite, each scenario (and each row of a `Scenario Outline`) a test, a `Background:` the leading steps of every scenario, and a `Rule:` a prefix of its scenarios' names. The contract is declared with feature tags, and the generic steps cover actors, contract and raw calls, cleanups (`afterwards …`), remembered values, waiting (`within 10 seconds, …`), pauses for a person (`I pause: "…"`, see [Interactive runs](https://github.com/sunsided/apitest#interactive-runs)) and JSON, status and header checks. [`demo/suites/billing.feature`](https://github.com/sunsided/apitest/blob/main/demo/suites/billing.feature) is the billing suite above:

```gherkin
@contract:billing=../specs/billing-1.0.yaml @live_spec:billing=/openapi.json
Feature: billing-feature

  Background:
    Given "anon" is an anonymous actor on "billing"
    And "anon" calls "issueToken" expecting 200 with:
      | form | user | ${API_USER} |
      | form | pass | ${API_PASS} |
    And "user" is an actor on "billing" with the bearer token "{{response:/access_token}}"
    And afterwards "user" calls "revokeToken" expecting 204

  @parallel
  Scenario: create and fetch invoice
    When "user" calls "createInvoice" expecting 201 with the JSON body:
      """json
      { "amount": 4200, "currency": "EUR" }
      """
    And afterwards "user" calls "deleteInvoice" expecting 204 with:
      | path | id | {{response:/id}} |
    And the response contains:
      """json
      { "amount": 4200, "currency": "EUR", "status": "open" }
      """
```

- **Tags.** `@contract:NAME=PATH`, `@live_spec:NAME=URL` and `@mode:NAME=MODE` on the feature declare contracts, and `@requires(NAME,NAME2)` the variables the feature needs (see [Variables, `.env` files and redaction](#variables-env-files-and-redaction)). `@parallel`, `@serial`, `@resource:NAME` and `@timeout:5s` on a feature, rule, scenario or `Examples:` block become test options (the innermost `@parallel`/`@serial` wins); other tags become test tags. `apitest run --tags "@smoke and not @slow"` selects scenarios.
- **Values.** `${NAME}` is a variable (`--var`, the environment, `.env` files, `vars:`), `{{name}}` a value remembered with `I remember the response at "/id" as "name"`, and `{{response:/ptr}}` the latest response. Unresolved ones fail the step. Login and basic-auth steps keep `${NAME}` for the actor's credentials, so they are resolved and masked like configured actors; bearer tokens, credential headers and header values that come from a variable or a response are masked from the step that sets them. JSON is parsed before values are inserted into its strings, values in a raw request path are percent-encoded (`..` fails the step), the host of an absolute URL must be written out, and `with options:` can't pick another service or identity, so a response can neither restructure a body nor send a request (and its credentials) to another host. Headers set on the scope and redirects the service answers with are not limited to its origin yet; that is core behaviour of every frontend.
- **Undefined or ambiguous steps** fail the load, with their lines, before anything is sent.

Custom steps are Rust functions, registered next to the built-in ones:

```rust
let steps = Steps::builtin()
    .step(r#""([^"]+)" is paid"#, |w, a| async move {
        let id = w.interpolate(a.get(1)?)?;
        w.actor("user")?
            .call("payInvoice")
            .path("id", &id)
            .expect(200)
            .await?;
        Ok(())
    })?;
let suites = apitest::cucumber::load_with(
    Path::new("suites/billing.feature"),
    &FeatureOptions::default(),
    Arc::new(steps),
)?;
```

The step reference, the mapping onto suites and tests, and why this uses the `gherkin` parser rather than the `cucumber` crate's runner are in [`docs/design/cucumber.md`](https://github.com/sunsided/apitest/blob/main/docs/design/cucumber.md).

## Contract pinning

```text
suite billing-rust
  contract billing: pinned v1.0.0 vs live v2.0.0 (http://127.0.0.1:42523/openapi.json) → BREAKING
    ✗ breaking createInvoice @ request.amount_cents: field is now required but this suite does not send it
    ! warning  createInvoice @ request.amount: field we send is no longer documented (may be ignored)
    ✗ breaking createInvoice @ response 201.amount: property removed
    ✗ breaking createInvoice @ response 201.id: type changed from integer to string
    ! warning  createInvoice @ response 201.status: enum gained values "draft"
    · info     createInvoice @ response 201.amount_cents: new property
    ✗ breaking getInvoice @ path param 'id': type changed from integer to string
    ...
  ✗ setup failed: live API is incompatible with pinned contract(s): billing
  - create and fetch invoice [0 ms] (skipped: contract drift)
```

How the pieces fit together: the pinned spec and the lockfile live in the repository, the live spec or named comparison specs come from outside, and the drift check between them decides whether the suite runs at all. Without a live spec or a drift target to compare against, or with `--no-drift-check` and a live spec that cannot be fetched, the check is skipped and the tests run.

```mermaid
flowchart LR
    pin["pinned spec<br/>(checked in)"] --> drift
    lock["apitest.lock.nova<br/>(used surface)"] --> drift
    live["live spec or<br/>drift targets"] --> drift
    drift{"drift check"} -->|compatible| tests["tests run,<br/>calls validated<br/>against the pin"]
    drift -->|breaking| skip["suite setup fails,<br/>tests skipped"]
    drift -->|skipped| tests
    tests -->|"all passed and --update-lock"| lock
```

- **Calls are checked before and after sending.** A contract call fails before it is sent when a required path, query or header parameter is missing (`missing required query parameter 'start_time' for get_events`), when a parameter value does not match its schema (`"5"` passes for an integer, since parameters travel as text), or when the JSON body does not match the request schema. The response status must be documented and its JSON body must match. Cookie parameters and array or object parameters are not checked. To send a request the spec forbids on purpose, use a raw request (`cx.request` / `cx.http`).
- **Direction matters.** For requests, the live API must still accept what *we send*: new required fields are breaking, and so are narrowed types or removed enum values. For responses, the live API must not produce anything *we don't expect*: removed or no-longer-required properties are breaking, as are widened types (including newly `nullable`) and dropped statuses.
- **Two modes.** `tolerant` (default) treats additive response changes (new optional properties, new operations) as info and new enum values as a warning. `strict` treats any change to the used surface as breaking.
- **Lockfile.** `--update-lock` / `RunConfig::update_lock` records, per operation, the parameters, request fields and statuses the suites used. The drift check then only looks at that surface. The lockfile is written only after a run in which every test passed and no suite setup or teardown failed; otherwise it stays as it is and the run says why (`lockfile not updated: 1 test failed`), with the failing run's exit code. If the pinned spec's hash changes, the next passing full run discards the recorded usage and starts it over; until then every pinned operation is checked again. A run of only part of the suites or tests (`--only`, `--tags`, suite files named on the command line, a filtered or nextest harness run) merges into the recorded usage instead, also after a hash change, so it cannot shrink the lock. What it keeps that the new spec no longer has is reported by `apitest check` until `apitest contract pin --prune` drops it.

  ```text
  contract:
    billing:
      spec: specs/billing-1.0.yaml
      version: 1.0.0
      sha256: 23f81c9d…
      used:
        - op: createInvoice
          request_fields: [amount, currency]
          statuses: [201]
        - op: getInvoice
          params: [id]
          statuses: [200, 404]
  ```
- **Only passing tests are recorded.** What a failed test called shows what went wrong, not what the suite depends on, so it stays out of the lockfile: a 500 from a misconfigured server does not become part of the recorded surface. Calls made by suite fixtures, hooks and suite-level cleanups are recorded when the suite's setup and teardown succeeded.
- **Which directory a path is relative to.** A spec path in a script suite (`s.contract("api", "../docs/openapi.json")`) is relative to the suite file; in Python, to the file that calls `contract`. Paths in `apitest.nova` (suites, lockfile, drift targets, reports, setup suites) are relative to the config. The `spec:` a lockfile records is relative to the lockfile's directory, so the same file can read `../../docs/openapi.json` in a suite and `../docs/openapi.json` in the lockfile. In Rust, `Contract::pinned` takes the path as it is, relative to the working directory, which under cargo is the package directory.
- **The spec's server path is part of the call.** When the pinned spec's first server has a path (`servers: [{ url: "http://localhost:{port}/api" }]`), contract calls go to base URL + `/api` + operation path; server variables take their defaults. Scheme, host and port always come from the base URL, never from the spec. A base URL that already ends with that path is used as it is, so `/api` is not added twice. Raw requests are not affected, so `base_url` can stay at the server root and serve both.
- **The live spec is a link.** `live_spec` is an absolute URL or a reference that is resolved against the base URL of the contract's service the way a browser resolves a link: with `http://localhost:8081/api` as base, `/api-docs/openapi.json` is fetched from `http://localhost:8081/api-docs/openapi.json` and `openapi.json` from `http://localhost:8081/api/openapi.json`. Suite files therefore need no host in them.
- **A contract that is not compared says so.** Without a live spec (and without a spec in the selected drift targets) the suite header prints `! contract auth: pinned v1.18.0, no live spec (drift check skipped)`; the JSON report lists it under `notes`. With `--no-drift-check` (`RunConfig::check_drift = false`) a live spec that cannot be fetched becomes such a note as well, and the tests run.
- **A response without a schema says so.** When a 2xx response comes with a JSON object or array but the pinned spec documents that status without a JSON schema (generated specs often give only an `example`), nothing can be validated. The suite prints `! contract api: response 200 of create_event has no schema; body not validated` once per operation and status, and the JSON report lists it under `notes`. It never fails the run.
- **Runtime validation** still catches drift when the live spec lies or isn't published: `contract violation: response 200 of getInvoice does not match pinned 'billing' v1.0.0: /id: "2" is not of type "integer"`. Under load it is sampled (`validate_every`).
- **utoipa:** pass the generated document directly, with no HTTP fetch: `Contract::pinned("api", "contracts/api-3.2.yaml")?.live_document(serde_json::to_value(ApiDoc::openapi())?)`.
- **CI without a running service:** `apitest contract diff pinned.yaml candidate.yaml` exits 1 on breaking changes.
- **Moving to a new spec without a running service.** Two commands cover it:

  ```text
  $ apitest check
  suites/account.rhai:14  unknown operation 'login' in contract 'api' (did you mean 'login_password'?)
  apitest.lock.nova  contract 'api': op 'register' records status 500, not documented in the pinned spec
  FAILED: 2 problem(s)
  ```

  `apitest check` loads every suite file (syntax errors, unreadable specs), looks up the operations that Rhai and JavaScript suites call with literal names (`cx.op("api", "login", ..)`) in the pinned spec, and compares what the lockfile records as used (operations, parameters, request fields, statuses) with it. It exits 0, 1 (problems) or 2 (config error). Calls with computed names and Python or Rust suites are not scanned.

  `apitest contract pin [CONTRACT]` rewrites `version` and `sha256` in the lockfile from the spec file, so the pin moves without `apitest run --update-lock` against a live service. The recorded usage stays. If it names something the new spec no longer has, the command lists it and writes nothing; `--prune` drops those entries instead. It never adds usage: only test runs do.
- **Comparison specs (drift targets).** The live spec is one target, `live`. Name others in `apitest.nova`, one spec per contract, as a file path (relative to the config) or an `http(s)://` URL:

  ```text
  drift:
    against: [live, prod]          # default selection; omitted = [live]
    targets:
      dev:
        billing: https://billing.dev.example.com/openapi.json
      qa:
        billing: https://billing.qa.example.com/openapi.json
      prod:
        billing: specs/billing-prod.yaml
      branch:
        billing: ../billing-service/openapi.yaml
  ```

  `--against dev,prod` (or `RunConfig::drift_against`) picks targets for one run and replaces `drift.against`. `all` means `live` plus every named target. A selection without `live` fetches nothing from the service, so `apitest contract check --against prod` works offline. `--against-spec billing=path/or/url` checks a one-off spec (target `cli`) without touching the config: alone by default, and in addition to the targets of `--against` when both are given.

  Each contract is diffed against each selected target with the same lockfile-limited diff. Each pair gets its own report line, JSON entry and `[contract] billing @ prod` case in JUnit and the harness (`live` keeps the plain `[contract] billing` name). A breaking result from any selected target fails the suite. Targets without a spec for a contract skip it. A selected target naming a contract that no project suite has is an error in the CLI, since it is almost always a typo. In Rust:

  ```rust
  let cfg = RunConfig::new(url)
      .drift_target(
          "prod",
          DriftTarget::new().file("billing", "specs/billing-prod.yaml"),
      )
      .drift_against(["live", "prod"]);
  ```

## Using it as a library (axum example)

```rust
// tests/api.rs, with `harness = false` in Cargo.toml
fn main() {
    apitest::harness::main(|| async {
        // real TCP on an ephemeral port
        let server = apitest::TestServer::axum(my_app::router(test_state())).await?;
        let cfg = apitest::RunConfig::new(server.base_url()).var("API_USER", "demo");
        let scripts =
            apitest::script::load_suites("tests/api/billing.js".as_ref(), &Default::default())?;

        Ok(apitest::harness::Plan::new(cfg)
            .suite(my_suites::billing()?) // Rust
            .suites(scripts)              // and/or scripts
            .keep(server))
    })
}
```

```text
$ cargo test -p apitest --features full --test billing_harness
test billing-rust::[contract] billing                          ... ok
test billing-rust::create and fetch invoice                    ... ok
test billing-rust::listing sees exactly what this test created ... ok
test billing-js::per-test setup and teardown                   ... ok
...
test result: ok. 17 passed; 0 failed
```

Filters (`cargo test -- create`) are applied before the run, so suite fixtures still run exactly once. `APITEST_SELECT` (test ids, one per line) runs only those tests in place of the filter; `apitest tui --cargo` reruns a selection with it. Set `APITEST_JUNIT=path.xml` to also get a JUnit report (ignored under nextest, which writes its own). Inside `#[tokio::test]`, `run_suite(&suite, &cfg).await.assert_passed()` works too. For frameworks other than axum, use `TestServer::spawn(|listener, shutdown| async move { … })`.

### Native-feeling Rust tests: attribute macros

With the `macros` feature, suites can be written as plain annotated functions (see `crates/apitest/tests/macro_harness.rs`):

```rust
mod billing {                                   // the module is the suite
    use apitest::prelude::*;

    #[apitest::suite]                           // optional: contracts, hooks, …
    fn billing() -> Result<Suite> {
        let contract = Contract::pinned("billing", "specs/billing-1.0.yaml")?
            .live_spec("/openapi.json");

        Ok(Suite::new("billing").contract(contract))
    }

    #[apitest::fixture(scope = "suite", teardown = logout)]
    async fn session(cx: Ctx) -> Result<Session> { … }
    async fn logout(cx: Ctx) -> Result<()> { … }

    #[apitest::fixture]                         // test-scoped, depends on `session` by name
    async fn usd_invoice(cx: Ctx, session: Session) -> Result<u64> { … }

    #[apitest::test(parallel, resources = ["invoices"], timeout_ms = 5000)]
    async fn fixture_injection(cx: Ctx, usd_invoice: u64) -> Result<()> { … }

    #[apitest::test(serial)]
    async fn listing_sees_exactly_what_this_test_created(cx: Ctx) -> Result<()> { … }
}

fn main() {
    apitest::harness::main(|| async {
        let server = apitest::TestServer::axum(app()).await?;
        let cfg = apitest::RunConfig::new(server.base_url());

        Ok(apitest::harness::Plan::new(cfg).registered()?.keep(server))
    })
}
```

- Registrations go into `linkme` distributed slices; `Plan::registered()` collects them. There's no life-before-main code and no central list to maintain.
- Parameters after `cx` are fixtures, resolved **by name** and deserialized into the parameter type. Fixtures can depend on fixtures the same way.
- Test ids are module paths (`billing::fixture_injection`). rust-analyzer recognises tests by a `#[test]`-like attribute on the *expanded* item, so the macro also emits a `#[cfg(test)] #[test] fn <name>()` marker with the original span. `harness = false` targets aren't compiled with `--test`, so the marker is removed there. rust-analyzer then shows ▶ Run and "test-mod billing" and runs `cargo test --test <target> -- billing::fixture_injection --exact --nocapture --include-ignored`, which the harness resolves to exactly that test, including the fixtures it needs. This was verified against rust-analyzer 1.97 over LSP. If such a test ends up in a regular libtest target by mistake, the marker panics with an explanation instead of passing silently.
- Why not expand to real `#[test]` functions? libtest has no "after all tests" hook and no serial/parallel control, so suite teardown and the concurrency rules couldn't be guaranteed.

### nextest

nextest runs every test in its own process (`--exact <id>`). The harness detects it (`NEXTEST_RUN_ID`) and adapts:

| | `cargo test` | `cargo nextest run` |
|---|---|---|
| suite / VU fixtures | once per suite | once per test process |
| `serial` | runs alone in the suite | exclusive file lock shared by all apitest processes of the run |
| `parallel` + `resources` | in-process semaphore + mutexes | shared lock + one exclusive lock per resource |
| drift check | once per suite | cached for the run (keyed by pin, live URL, used surface) |
| suite-level failures (drift, setup, teardown) | own `[contract]` / `[setup]` / `[teardown]` entries | folded into every affected test's failure, since nextest only runs listed tests |
| run setup (`Plan::setup`) | once, before the first suite | once per run: the first test process sets up, the others wait for it and reuse it |
| run teardown (`Plan::teardown`) | once, after the last suite and the `finally` checks | at the start of the next run, or with `APITEST_PHASE=teardown cargo test --test <target>` |
| run fixtures (`scope = "run"`) | once, before the first suite; torn down after the `finally` checks | once per test process (every run fixture of the binary), torn down when the process ends |

No nextest process knows that it is the last one, which is why the run teardown waits. Two nextest runs of the same package at the same time can mistake each other's setup for a leftover; give them separate state directories with `Plan::state_dir`.

The locks live in `$TMPDIR/apitest-<run id>/`. `tests/nextest_locks.rs` checks the guarantees across processes. With `APITEST_NEXTEST_LOCKS=0` (escape hatch) the same tests fail, which shows that they really test the locks. With in-process servers, each nextest process has its own server and port, so each checks its own live spec. Against a shared service, the cache makes it one check per run.

### `cargo apitest`

`cargo apitest` runs a crate's Rust suites (test targets on `harness::main` or `#[apitest::test]`) the way the CLI runs suite files. Without a subcommand, or with `tui`, it opens the [terminal UI](#terminal-ui-apitest-tui) on them, as `apitest tui --cargo` does. `cargo apitest run` runs them without the UI and prints each suite, the [run summary](#run-summary) and the exit code of `apitest run`; `--junit`, `--json`, `--html` and `--markdown` write the reports. It takes cargo's selection and passes it on to `cargo test`, or `cargo nextest run` with `--nextest`: `-p`/`--package`, `--test`, `-F`/`--features`, `--all-features`, `--release` and `--manifest-path`. A filter and the arguments after `--` go to the test binaries, as with `cargo test`. The directory of `--manifest-path`, else the current one, is the root: watch mode watches the crate there, and the TUI keeps its runs in `.apitest/runs` under it unless `--history-dir DIR` or `--no-history` says otherwise:

```bash
cargo apitest                                   # the TUI
cargo apitest run --test api create --json target/api.json
cargo apitest run --nextest -p billing --release -- --include-ignored
```

It doesn't parse libtest's output: it collects the event streams the test processes send to `APITEST_EVENTS` and merges them into one run, as the TUI does (see [Live progress](#live-progress---events-ndjson)). `run` exits 1 when a test failed, a test process crashed or cargo failed. When cargo failed but every apitest test passed (say a unit test of the crate failed, or a test binary whose harness setup failed and so never connected), the reports get the failed test `[cargo]::exit` and it prints cargo's last 500 output lines. It exits 2 when the run couldn't be carried out: when cargo failed before any test process connected (a build error; cargo's output goes to stderr), and when no test process connected at all, because no test target is an apitest harness. Other cargo flags (`--target`, `--profile`, `-j`) aren't passed on, and suite files from `apitest.nova` don't run in the same invocation.

### Interactive runs

Some checks need a person: reading an inbox, clicking a magic link, approving something. Each run has one interactive policy, `ask`, `skip` or `fail` (`RunConfig::interactive`), which says what happens to such tests. The first match wins:

1. `--interactive` (forces `ask`, and fails without a terminal), or `--skip-interactive` / `--non-interactive`; `interactive="ask"|"skip"|"fail"` in Python's `Suite.run`.
2. `APITEST_INTERACTIVE=ask|skip|fail`.
3. `interactive:` in `apitest.nova`.
4. Detection: `ask` only if stdin and stderr are terminals, no CI variable is set (`CI` other than empty, `0` or `false`, `GITHUB_ACTIONS`, `GITLAB_CI`, `BUILDKITE`, `JENKINS_URL`, `TF_BUILD`) and `APITEST_AGENT` is not set to a true value; otherwise `skip`.

Under nextest the policy is always `skip`.

A test that needs a person is marked interactive: `#[apitest::test(interactive)]` or `TestOpts::interactive()` in Rust, `interactive: true` in Rhai and JavaScript, `@s.test(interactive=True)` in Python, and `@interactive` (or `@manual`) in Gherkin. Under `skip` such a test is reported as skipped with the reason `interactive (non-interactive run)`, in the console, JSON and JUnit; under `fail` it fails; under `ask` it runs. A suite whose selected tests are all held back runs no fixtures and no setup. Interactive tests are serial, so `parallel` together with `interactive` is an error, and `apitest load` refuses an interactive scenario. Inside an interactive test, `cx.pause("check the inbox")` waits for a person, `cx.confirm("invoice ok?")` asks a yes/no question, and `cx.ask("enter the code")` and `cx.ask_secret("password")` return the text the person typed (`cx.askSecret` in JavaScript). In Gherkin the steps are `Then I pause: "check the inbox"`, `Then a person confirms "invoice ok?"`, `Given I ask "enter the code" as "otp"` and `Given I ask secretly "password" as "pw"`; the answer is remembered for `{{otp}}` in later steps:

```text
⏸  billing::refund_flow · step 'finalize'
   Check the inbox for the refund mail.
   [Enter] continue  [f] fail…  [s] skip  [r] re-ask  [l] last response  [a] abort run
```

The prompt goes to stderr, also with `--quiet`, and is redacted. Only one prompt is shown at a time. `f` (or `n` for a confirm) fails the test with an optional note, `s` ends it as skipped, `l` shows the last response the test received, and `a` fails the test and cancels the run: the other tests stop after `cancel_grace` and are skipped as `cancelled` (see [Cancelling a run](https://github.com/sunsided/apitest#cancelling-a-run)). Cleanups run in every case. Time spent paused extends the test's timeout, and is reported as `paused_ms` next to `duration_ms`. Each pause is a step `pause: <message>` with its verdict. A pause can have its own `timeout_ms`, after which the test fails. In a run that does not ask, a pause fails with "mark the test interactive". A UI can replace the terminal prompt through `RunConfig::prompter`, as `apitest tui` does with a modal (see [Terminal UI](https://github.com/sunsided/apitest#terminal-ui-apitest-tui)). Run setup and teardown can pause too, with a [`pause:` step](https://github.com/sunsided/apitest#run-setup-and-teardown) in `apitest.nova`.

At an ask, the line typed is the answer. An empty line shows the keys instead (`[Enter] back to the answer  [f] fail…  [s] skip  [r] re-ask  [l] last response  [a] abort run`), so a person can still skip, fail or abort; an empty answer cannot be given. `cx.ask_secret` turns the terminal's echo off while the answer is typed, and fails when it cannot. Its answer is registered as a secret of the run, masked as `***` from then on, and recorded only as `provided`; an answer under 4 characters is too short to mask, so the test must not log or send it where it would be written. A `cx.ask` answer is recorded as `answer: <text>`, redacted. The echo comes back when the prompt ends, also by its `timeout_ms`, so characters typed after a timeout are shown. If the process is killed while it reads a secret (also a second Ctrl-C), the echo stays off; `stty echo` or `reset` turns it back on.

A step that a person may be able to fix, such as a mail that has not arrived or a device that is not plugged in, can be run with `step_retry` instead of `step`. It takes a closure, so the step can run again:

```rust
let mail = step_retry("refund mail arrived", || async move {
    mailbox.get("/messages").query("to", &email).expect(200).await
})
.await?;
```

When the step fails in a run that asks, the person sees its error and chooses:

```text
?  billing::refund_flow · step 'refund mail arrived'
   step 'refund mail arrived' failed: GET /messages returned 404 …
   [Enter/r] retry  [f] fail…  [s] skip  [l] last response  [a] abort run
```

Retry runs the step again as `refund mail arrived (attempt 2)`, and so on until it passes or the person stops. `f` lets the step fail with its own error and the person's note, while `s` and `a` act as they do at a pause. Each attempt is a step record, and each prompt is a step `retry: <error>` with its verdict (`retry`, `fail: <note>`, `skip` or `abort`). The prompt is redacted, and the time spent at it counts as paused. Under `skip` or `fail`, and in `apitest load`, nobody is asked: the step fails at its first error, like `step`. The script frontends have it too: `step_retry(name, || ..)` in Rhai, `cx.stepRetry(name, () => ..)` in JavaScript and `cx.step_retry(name, fn)` in Python, next to their `step` (see the [script API](https://github.com/sunsided/apitest/blob/main/docs/script-api.md)).

## CLI

Install with `cargo install --path crates/apitest-cli`, or use `cargo run -p apitest-cli --` as below. It installs two binaries: `apitest`, and `cargo-apitest`, the [`cargo apitest`](#cargo-apitest) subcommand for Rust suites (built with the default `tui` feature; `--no-default-features` installs `apitest` alone).

```bash
cargo run -p apitest --example demo_server -- 8080 1.0      # or 1.1 / 2.0
```

```bash
cd demo && cargo run -p apitest-cli -- run --update-lock   # uses demo/apitest.nova
```

```bash
cargo run -p apitest-cli -- load demo/suites/billing.js -t "create and fetch invoice" \
  --stages "10s:20,30s:20,10s:0" --threshold "http.p95 < 50ms" --threshold "iterations.error_rate < 1%"
```

```bash
cd demo && cargo run -p apitest-cli -- run suites/billing.feature --tags "@parallel"   # Gherkin scenarios by tag
```

```bash
cargo run -p apitest-cli -- contract check demo/suites/billing.rhai -u http://127.0.0.1:8080
```

```bash
cd demo && cargo run -p apitest-cli -- setup      # run the `setup:` steps and keep them; `teardown` removes them
```

```bash
cargo run -p apitest-cli -- contract diff demo/specs/billing-1.0.yaml demo/specs/billing-2.0.yaml
```

```bash
cd demo && cargo run -p apitest-cli -- contract check --against qa,next   # drift targets from apitest.nova, no server needed
```

`demo/apitest.nova`:

```text
base_url: http://127.0.0.1:8080
lockfile: apitest.lock.nova
max_parallel: 8
test_timeout: @duration("30s")
vars:
  API_USER: demo
suites:
  - suites/billing.rhai
  - suites/billing.js
reports:
  junit: ../target/apitest/junit.xml
drift:
  targets:
    qa:
      billing: specs/billing-1.1.yaml
    next:
      billing: specs/billing-2.0.yaml
```

Suite names must be unique. Reports, `JUnit`, the event stream, harness ids (`suite::test`) and the TUI tell suites apart by name alone, so `run`, `tui`, `check`, `contract check` and `load` refuse two loaded suites of one name, naming both files: rename one (a `.feature` file's `Feature:` title, or the name given to `suite(...)`). A file named twice, such as `suites/` and `suites/a.rhai`, is loaded once. The Rust harness refuses a plan with two suites of one name in the same way, and `apitest::run_suites` returns an error naming the shared names before anything runs.

Exit codes: 0 passed, 1 tests or thresholds failed or the run was cancelled, 2 usage or config error, 130 after a second Ctrl-C.

### Run summary

After the last suite, `apitest run` prints a summary of the whole run:

```text
Summary: 42 tests (40 passed, 1 failed, 1 skipped) in 12.40 s (tests 20.10 s, paused 41.00 s)
  per test: 490 ms ± 154 ms
  slowest:
    1.   2.10 s  billing::refund settles after the webhook
    2.   1.84 s  signup::confirm email link
    3.   920 ms  billing::create and fetch invoice
```

The headline gives the counts over all suites and the run's wall time, from the run fixtures' setup to their teardown (the `setup:` and `teardown:` steps of `apitest.nova` are not part of it). In parentheses follow the summed test time when it differs from the wall time (tests running in parallel), and the time tests spent waiting for a person at a [pause](https://github.com/sunsided/apitest#interactive-runs). Test times leave that waiting out: the mean, the standard deviation and the up to five slowest tests use `duration_ms - paused_ms`, so a test that waited for an answer does not top the list. Skipped tests never ran and count in no time. The standard deviation is the population one, over the tests that ran; with a single test, no `±` is shown. Ties keep run order. `--quiet` keeps the headline only, and `--color` applies as for the suite lines. The figures come from `apitest::RunSummary::from(&reports[..])`; the JSON report does not carry them yet, since its top level is the array of suites.

### HTML and Markdown reports

Besides `--junit` and `--json`, `apitest run` writes two reports for people. Both are built from the same masked reports as `--json`, so all formats agree, and neither holds response bodies.

- `--html report.html` (or `reports.html` in `apitest.nova`): one self-contained page with no scripts, fonts or network fetches. It shows the run summary, the slowest tests as bars, and every suite and test with its outcome, duration, steps and failure messages. Suites and tests collapse with `<details>`, and failed ones start open.
- `--markdown summary.md` (or `reports.markdown`): the run summary as a table, the slowest tests with their times as a second table, and each failure (up to 50) with the first line of its message and up to five more lines, such as a contract violation's findings, as a sub-list. It is plain Markdown, for pull-request comments and the job summary.

```text
reports:
  junit: ../target/apitest/junit.xml
  html: ../target/apitest/report.html
  markdown: ../target/apitest/summary.md
```

The renderers are `apitest::report::html_report` and `markdown_report`, next to `junit_xml`. Every value is escaped: HTML escapes all text, Markdown backslash-escapes the characters that would end a table cell or open markup (strikethrough included), code or math, and turns line breaks into spaces. An `@` is followed by an invisible word joiner, so a test named `@someone` mentions no one when the summary is posted as a comment.

apitest only writes the file. To show it in a GitHub Actions run, append it to the job summary, and to post it on the pull request, use `gh pr comment`:

```yaml
permissions:
  contents: read
  pull-requests: write
steps:
  - run: apitest run --markdown summary.md
  - name: Show the summary
    if: ${{ !cancelled() }}
    run: cat summary.md >> "$GITHUB_STEP_SUMMARY"
  - name: Comment on the pull request
    if: ${{ !cancelled() && github.event_name == 'pull_request' }}
    env:
      GH_TOKEN: ${{ github.token }}
    run: gh pr comment "${{ github.event.pull_request.number }}" --repo "$GITHUB_REPOSITORY" --body-file summary.md
```

The `if:` lines matter: a failed run exits 1, and that is when the summary is most useful.

### Cancelling a run

The first Ctrl-C in `apitest run` cancels the run: no further test starts, running tests get 5 seconds to finish their fixtures, `before_each` hooks, setup and body and are then dropped (a script callback stops at its next `sleep` or request), and every cleanup of every open scope runs as usual, each bounded by `hook_timeout`. A fixture dropped during its setup registers no teardown, as on a timeout; suite and run setup are not dropped and run to `hook_timeout`. Tests that did not run or were dropped report `Skipped { reason: "cancelled" }`, `--events` ends with `RunFinished { outcome: cancelled }`, and the exit code is 1. A Ctrl-C that comes after the last test ended changes neither. Answering `a` at a [pause prompt](https://github.com/sunsided/apitest#interactive-runs) cancels the run the same way, after failing the test that paused, so the run exits 1 even when that was the last test. A second Ctrl-C exits at once with 130, leaving the cleanups that did not run yet. In Rust, keep a clone of `RunConfig::cancel` and call `cancel()` on it; `RunConfig::cancel_grace` sets the grace period. The same token stops `load::run_load`: no new iteration or scenario starts, running iterations get the grace period, and the teardowns run; iterations it dropped are not counted. `apitest load` wires Ctrl-C the same way: the first stops the scenario, its teardowns and the project teardown run, the partial report ends with `CANCELLED` (`"cancelled": true` in `--json`) and the exit code is 1; a second exits at once with 130.

### Terminal diagnostics

With the `diagnostics` feature (part of `full`, and always on in the CLI), `SuiteReport::render_terminal(color)` renders failures as [miette](https://docs.rs/miette) diagnostics with their whole cause chain:

```text
  ✗ sign in [3 ms]
      ✗ as mallory [3 ms]
        × step 'as mallory' failed
        ├─▶ login as 'mallory' on 'svc' failed
        ╰─▶ status 401: {"error":"bad credentials"}
```

The CLI uses it for suite output and for its own errors. `--color auto|always|never` decides about colour, in the diagnostics and in the pass, fail and skip marks of the results; `auto` is the default. With `auto`, colour is off unless the stream is a terminal, `CLICOLOR_FORCE` turns it on anyway, and `NO_COLOR`, `CLICOLOR` and `TERM=dumb` turn it off (`apitest::diagnostic::use_color`). `render`, JUnit, JSON, `assert_passed` and the libtest harness messages stay plain text, because CI and IDE tooling parses them. The cause chain is kept on `Outcome::Failed` and `SuiteReport::setup_chain`, but it is not serialized.

### Live progress: `--events ndjson`

`apitest run --events ndjson` streams what the run does as newline-delimited JSON on stderr, one event per line: `run_started`, `suite_started`, `drift_checked`, `scope_started`/`scope_finished` (fixtures, hooks, test setup and teardown), `test_waiting`, `test_started`, `step_started`/`step_finished`, `request`, `log`, `cleanup_finished`, `test_finished`, `suite_finished`, `dropped`, `truncated` and `run_finished`. `--events ndjson=PATH` writes them to a file instead. Stdout keeps the usual report, and JUnit and JSON reports don't change, except that steps in the JSON report gain `id` and `parent` while events are on. Events with a duration (`step_finished`, `scope_finished`, `cleanup_finished`, `request`) also say when the thing began, as `at_ms` since `run_started`.

```bash
cd demo && cargo run -p apitest-cli -- run --events ndjson=../target/apitest/events.ndjson
```

- **Complete only with `run_finished`.** It is the last event of every run, also when the runner panics (`"outcome": {"status": "crashed", "message": "..."}`); a stream that ends without it is incomplete. Every event before it is in order.
- **Logs move into the stream.** With events on, `cx.log` and script `print`, `debug` and `console.log` become `log` events instead of stderr lines. `--quiet` still silences `cx.log`. On stderr, CLI messages such as warnings or `wrote …` can appear before and after the stream; use `ndjson=PATH` for a file with nothing else in it.
- **Masked like everything else.** Every string goes through the run's redactor before it leaves the runner.
- **Bounded.** The runner never waits for a slow reader. `request` and `log` events beyond 8 MiB of unread events are dropped and counted, and lifecycle events stop at 64 MiB with one `truncated` event. `dropped` carries the cumulative counts, at most once a second and once more before `run_finished`.
- **Load runs too.** `apitest load --events ndjson[=PATH]` streams the scenario's iterations the same way, masked the same way, plus a `load_tick` about once a second (see [Load testing](#load-testing)). A load stream has no `run_started` or `run_finished`: it ends when the run does.
- **Rust suites too: `APITEST_EVENTS`.** A test binary on `harness::main` or `#[apitest::test]` sends the same stream, under `cargo test` and nextest, when `APITEST_EVENTS` is set to `unix:<path>#<token>` (Unix) or `tcp:127.0.0.1:<port>#<token>`, where the token is 32 lowercase hex characters after the last `#`. Each test process connects on its own, sends the token as the first line and then its own `run_started` … `run_finished`, masked and bounded as above. The harness reads the variable once at startup and removes it from its environment, so processes the tests start don't connect too. If nothing listens there, the process fails before any test runs, naming the variable and the address; if the listener goes away during the run, the process logs one line to stderr and goes on without events, and no test fails because of it. `--list` and `APITEST_PHASE` don't connect. This is the test-process half of `apitest tui --cargo`, which sets the variable itself (see [Terminal UI](#terminal-ui-apitest-tui)).
- **Versioned.** `run_started.version` is 1. It goes up only for changes that break readers, so a reader ignores event types and fields it doesn't know. The reports in `test_finished` and `suite_finished` are the JSON report's, with the failure's cause chain next to them (`chain`, `setup_chain`).

In Rust, set `RunConfig::events` to an `apitest::events::EventSink` and read `apitest::events::Event`s from its receiver; `run_suite` and `run_suites` send the run boundaries, and `apitest::events::observe_run` wraps a run that drives `run_suite_in` or `run_suites_reporting` (the loop of `run_suites`, with a callback per finished suite report) itself. `harness::main` sends them too, when `RunConfig::events` or `APITEST_EVENTS` is set; `apitest::events::write_ndjson` writes a receiver's events as ndjson.

### Terminal UI: `apitest tui`

A prototype of the full-screen runner from the [design](https://github.com/sunsided/apitest/blob/main/docs/design/tui.md). It is part of the CLI by default; the `tui` feature can be left out with `--no-default-features`:

```bash
cargo run -p apitest --example demo_server &
cd demo && cargo run -p apitest-cli -- tui
```

It takes the files, config, variable, drift and `--only`/`--tags` flags of `apitest run`, loads and checks the same way, starts a run and follows it through the event stream. The project's `setup:` steps run once, inside the UI: the screen is up while they work, the status line shows each step and its output, and the first run starts once they passed. A failed setup is shown there and starts no run until you quit; its output is printed on the terminal once the UI closed. `q` during setup waits for it to end; a second `q` stops it, killing a command that still runs, and the UI closes with that as its error. The steps are torn down after the UI closes.

The Run tab shows the suites as a live tree (queued, waiting, running with its elapsed time, passed, failed, skipped), with `[contract]` and `[teardown]` lines under each suite. A suite line has a spinner while any of its tests waits or runs, and turns green with `✓` once its run passed or red with `✗` once a test, its setup or a note failed. A suite that passed folds into that one line, and one that failed unfolds, so failures stay in view; `→` unfolds a suite again, and `r` on a suite line reruns that suite. Below the tree is a timeline of the selected suite: each test as a bar on a shared time axis, `▒` while it waits for locks. The right pane shows the selected test's step trail with timings, its failure as the console renders it, its requests (method, path template, status, duration, operation, validation, trace id) and its log lines, or the selected suite's setup failure. A suite whose setup failed is marked `setup failed` in the tree, and each test it skipped shows that failure in full, under its short reason `suite setup failed: <first line of the error>`.

`t` cycles the right pane through three timing views and back. The **waterfall** puts the selected test's steps, the requests inside them, its fixture setups, hooks and cleanups on one time axis. **Slowest** lists the run's 20 slowest steps and requests. **Percentiles** shows count, p50, p90, p99 and max per `contract:operationId`, or per `METHOD path-template` for requests without a contract, never per sent URL. All of them use the durations and start offsets the runner measured, the same numbers as the JSON and JUnit reports.

| Key | Action |
|---|---|
| `r` | Rerun the selected test, or the shown tests of the selected suite |
| `f` | Rerun the tests that failed in their latest run |
| `a` | Run everything again |
| `x` | Stop the current run; cleanups still run (under `--cargo`, cargo is interrupted) |
| `w` | Watch mode on or off (see below) |
| `/` | Filter the tree by test name, like `--only` (Enter keeps it, Esc clears it) |
| `t` | Cycle the right pane: detail, waterfall, slowest, percentiles per operation |
| `b` | Pin the shown run as the baseline (in the runs pane: the selected run); again unpins |
| `e` | Open the selected suite's file in `$VISUAL` or `$EDITOR` |
| `↑` `↓`, `Tab`, `←` `→` `Enter` | Move in the tree or the runs pane or scroll the detail pane, switch panes, fold suites; `Enter` in the runs pane opens a run |
| `Esc` | Back from an opened run to the live one |
| `1` `2` `3` `4` `5` | Switch to the Run tab, the Call tab, the Contracts tab, the Load tab or the Env tab |
| `?` | Help |
| `q` | Quit; a run or load run is stopped first, as `x` stops it (cleanups still run), and the UI closes once it ended |

**Mouse.** A click on a tab switches to it, a click on a row of the tree, the runs pane, the Call tab's form, response or history, the Contracts matrix or the Load list selects it (and gives that pane the keys), and a click on the row already selected in the pane with the keys does what `Enter` does. A click on a key hint in the key bar presses that key, so `u` still asks first. The wheel scrolls the pane under the pointer as its `↑` `↓` do (the Contracts findings: `PgUp` `PgDn`), and gives it the keys. A click never answers a prompt or the lockfile question; a click outside the help screen closes it. With the mouse captured, most terminals still select text with Shift-drag (Option-drag in some macOS terminals); `--no-mouse` leaves the mouse to the terminal altogether.

**Rust suites: `--cargo`.** `cargo apitest` (see [`cargo apitest`](#cargo-apitest)) opens the same UI with cargo's own flags. `apitest tui --cargo` runs test targets built on [`harness::main` or `#[apitest::test]`](#native-feeling-rust-tests-attribute-macros) under `cargo test`, or `cargo nextest run` with `--nextest`, and follows them as it follows an in-process run. It takes the selection flags of `cargo apitest` (`-p`, `--test`, `-F`, `--all-features`, `--release`, `--manifest-path`, `--nextest`, `--socket-dir`), and the directory of `--manifest-path` is the root and history location as there. Further arguments after `--` go to cargo, and after a second `--` to the test binaries. The test processes load their own configuration, so `--cargo` refuses the flags it would ignore: suite files, `--only`, `--tags`, `--max-parallel`, `-c`, `-u`, `--lockfile`, the drift, variable and redaction flags (`--var`, `--env-file`, `--redact`, …), `-q`, `--interactive`, `--skip-interactive`, the tracing flags and the Load tab's flags:

```bash
apitest tui --cargo --test api
apitest tui --cargo --nextest -p billing --release -- --workspace -- --include-ignored
```

Before it starts cargo, the TUI listens on a Unix socket in a private directory (mode 0700) under `--socket-dir`, else the first of `$XDG_RUNTIME_DIR`, `$TMPDIR` and `/tmp` that is set, or on Windows on a port of 127.0.0.1, and passes it to the test processes as `APITEST_EVENTS` with a random token; a connection that doesn't send the token first is closed. A socket path longer than the OS allows (107 bytes on Linux, 103 on macOS) is an error that names the path and suggests a shorter `--socket-dir`. Leftover socket directories of TUIs that are gone are removed at the start, and ones without an owner file once they are a day old. Every test process (one per target under `cargo test`, one per test under nextest) sends its own events, and the TUI merges them into one run: suites by name, tests by id, one history file per run. Under `cargo test`, where each test binary runs once, a test id that two binaries define fails the test `[cargo]::duplicate_ids`, which names the id and the tests each process planned in its suite (only one of its results is kept); under nextest, which runs every test in its own process, there is no such check. The run is `crashed` if a process crashed, or ended without `RunFinished` (`test process exited without RunFinished (tests: …)`), else `cancelled` if you stopped it, else `failed` if a process or cargo failed, else `passed`. After cargo exits, the TUI waits up to 2 s for the last events. A build that fails before any test process connected shows as the failed test `[cargo]::build`, with cargo's output under Logs, and is not recorded. When cargo fails after a test process connected but no apitest test failed (a test binary whose harness setup failed never connects, or a test target that doesn't report to apitest failed), the run gets the failed test `[cargo]::exit`, with cargo's last 500 output lines under Logs. The TUI adds `--no-fail-fast` unless you pass `--fail-fast`, `--no-fail-fast` or `--max-fail`, so a failure doesn't hide the tests after it. `r` and `f` rerun the chosen tests in one cargo invocation: under nextest as `-- --exact <id>…`, under `cargo test` with the ids in `APITEST_SELECT` (one per line), which the harness runs in place of its filter, and `--exact <first id>` as the filter, so test binaries without apitest run next to nothing. A selection of more than 16 KiB of ids is split into several invocations. `x` interrupts cargo (on Unix with `SIGINT` to its process group); a test process that then ends without `RunFinished` counts as cancelled. On Unix, whatever of that group still runs 5 s later, cargo or a test process that ignores `SIGINT`, gets `SIGKILL`; on Windows cargo itself is killed then. In `cargo apitest run`, the first Ctrl-C does the same, and a second one kills cargo's process group (Unix) before it exits with 130. Watch mode (`w`, `--watch`) watches the `.rs` files and `Cargo.toml`s under the root, the directory of `--manifest-path` or else the current one (not `target/`, hidden directories or `Cargo.lock`) and reruns, which rebuilds. Before the tests run, the TUI builds and lists them (`cargo test --no-run` and each binary's `--list`, or `cargo nextest list`); a failing list step shows like a failed build. Runs under `--cargo` are recorded with `mode: cargo`, the compiled tests, the build profile, the target and a SHA-256 fingerprint of each `RUSTFLAGS` variable (never its value), a narrowed selection as `external`, and processes that disagree on the fingerprint or host as `fingerprints` and `hosts`. They are compared like other runs: a full run is one with the same compiled tests, and `--release`, `--features`, `--all-features`, `--no-default-features`, `--profile`, `--cargo-profile`, `--target` and nextest's `--config-file` go into the fingerprint (`no baseline · cargo.profile dev → release`) rather than narrowing the run. `-p`, `--workspace` and `--manifest-path` show in the compiled tests. Any other cargo or test-binary argument, a nextest profile whose `default-filter` leaves tests out, and `--tool-config-file` make the run `external`. Watch mode also watches the path dependencies outside the root.

**Call tab.** `2` is an interactive [`apitest call`](#one-off-requests-apitest-call). A form on the left picks a service from `services:`, an actor (as `--as`) and an operation of a pinned spec, which fills in its method and path (fill in the `{placeholders}` yourself), and takes the method, the path, the query (`a=1&b=2`), one `Name: value` header per row and a JSON body. `↑` `↓` move between the rows, `←` `→` pick a service, actor or operation, and `Enter` types into a row (`Enter` keeps it, `Esc` undoes) or opens the body in `$VISUAL` or `$EDITOR`. `s` sends the request on a task of its own, with a spinner and the time so far, and `Esc` cancels it; a call gives up after 30 s. The response pane shows the status, the time, and with an operation whether the response matches the pinned spec, then the request and response headers and the body as a JSON tree that `←` `→` `Enter` fold. The history below the form keeps the last 100 calls of the session; `Enter` there brings one back into the form and shows its response. `Tab` moves between the form, the response and the history. `S` adds the shown call to the suite picked in the form's last row (`S saves to`, one of the suites loaded from a single `.rhai`, `.js` or `.feature` file): a new test, named after the method and path, whose one step sends the call and expects the status it got. In Rhai it goes before the file's result expression (`s`, or `[a, b]` for several suites), in JavaScript and Gherkin at the end; Rhai and JavaScript send `cx.http(..)` with the service, `as` the actor and the query, headers and body, Gherkin declares the actor (`is the configured actor`, or anonymous on the service) and sends the same options as a JSON docstring. An operation's validation is not carried over: the step is a raw request. No secret is written: an actor's credentials stay in `apitest.nova`, and a call with a credential header or query parameter (by its name, as `apitest call` hides them: `X-Api-Key`, `access_token`, `clientkey`, `X-Amz-Signature`, also `Idempotency-Key`), or anything else the redactor masks, is refused with a notice and the file is left alone. The rules are those of `apitest call`: only listed services, an actor only when picked and configured, no default login, and a project without `services:` can't call anything. Everything shown passes through the redactor: credentials by their name (`Authorization`, `Cookie`, `X-Api-Key`, `access_token`, …) are hidden in the form, also while typed, and in the request lines, and their values and the actor's credentials are masked in the response.

**Contracts tab.** `3` shows a matrix of the pinned contracts (rows) against the selected drift targets (columns: the targets the drift check compares against, `live` unless `--against` or `drift.against` choose others), with `ok`, `compatible` or `breaking` in each cell, or `—` where the contract has no spec for that target. Each row also shows the pinned spec's version, the lockfile's pin (`stale` once the spec file changed since, until `apitest contract pin`) and the coverage: how many of the spec's operations the lockfile records as used. The pane below shows the selected cell: where the spec and its pin are, the drift findings grouped by severity, with the scope they were judged on (the used surface, or every operation without recorded usage), and which operations are used and which are not. The findings are the drift check of the latest run, the same check `apitest contract check` runs, already masked; a rerun of some suites replaces only their contracts' cells, and in watch mode a changed spec reruns and updates the tab. `↑` `↓` `←` `→` select a cell, `PgUp` `PgDn` scroll the findings, and `u` runs everything and writes the lockfile if the run passes, as `apitest run --update-lock` does, after asking (`y` goes ahead, any other key cancels).

**Load tab.** `4` lists every loaded test, and `Enter` runs the selected one as a load scenario, as `apitest load -t` does: quiet, never asking (an interactive test is refused with `apitest load`'s message), with its own suite fixtures and hooks. `apitest tui` takes the profile flags of `apitest load` for it (`--vus`, `--duration`, `--iterations`, `--stages`, `--threshold`, `--validate-every`, with the same defaults), so it runs 10 VUs for 10 s unless told otherwise. While it runs, the tab refreshes about once a second from the run's `LoadTick` events: count, failures, rate and p50, p95, p99 and max for HTTP requests and iterations, a throughput sparkline (requests per second in each interval), a latency sparkline (p95 so far), the failed iterations and requests with up to five error samples, and each threshold with ✓ or ✗ against the numbers so far. Once it ends, the thresholds, setup and teardown errors and the `PASSED` or `FAILED` verdict are the ones `apitest load` prints. `x` stops it: no new iteration starts, running ones get the cancel grace period, the VU and suite teardowns run, and iterations the stop dropped are not counted. No run starts while a load run goes on; a file change in watch mode reruns once it ended. A JS suite runs its VUs on the runtimes it was loaded with (`js_workers`), so more VUs than runtimes wait for one; `apitest load` gives each VU its own. A test whose suite misses a variable it declares (`requires`, in the suite file or its `suites:` entry) runs nothing and ends as `SKIPPED` with the reason.

**Env tab.** `5` shows every variable the configuration uses: each `${NAME}` in the actors, signing keys and JWKS URLs, and every name set by `--var`, a `.env` file or `vars:`. Each row has the value, where it comes from (`--var`, `environment`, the `.env` file, `vars:`, `vars: command`) and the sources it hides, such as `--var  hides .env, vars:`. Values pass through the redactor, and a secret is shown as `***`: a value used by a secret field (a password, token, client secret or HMAC key), a name such as `API_TOKEN`, or a match of a `redact:` pattern. Missing and empty variables are red, and so is one whose `vars:` command is not trusted yet, marked `(untrusted command)`; run `apitest trust` outside the TUI. The variables declared under `requires:`, also those of `suites:` entries, are listed too, and a missing one is red like the others. The tab is read-only.

If the variable check fails at the start, the TUI opens on the Env tab instead of failing: the check's message (the same one `apitest run` prints, with the `requires:` hint for a missing declared variable) above the variables, the missing names in red, and no run starts. Set them and start again, or turn on watch mode (`w`): the next saved `.env` file or `apitest.nova` reloads, refreshes the tab and, once the variables resolve, runs. A project with `setup:` or `teardown:` steps skips them while variables are unresolved, so there the reload asks for a restart instead of running without them.

**Interactive tests.** Under the interactive policy `ask` (see [Interactive runs](https://github.com/sunsided/apitest#interactive-runs)), interactive tests run in the TUI too. Each `cx.pause`, `cx.confirm`, `cx.ask`, `cx.ask_secret` and `step_retry` prompt opens a modal over the Run tab with the test, its step and the redacted message, and the tree shows the test as `⏸ waiting for you`. The modal has the terminal prompt's keys: `Enter` (or `c`, `y`) continues or answers yes, `f` (or `n`) fails the test with an optional note, `s` skips it, `a` fails it and stops the run, and `l` shows or hides the last response. At a retry, `Enter` or `r` runs the step again. At an ask, the answer is typed in the modal and `Enter` sends it; `Esc` switches to the keys and back. An `ask_secret` answer is shown as `•` only and is never drawn, logged or recorded. While a prompt is open it takes every key, so `q` and Ctrl-C don't quit: answer the prompt, or press `a` and then `q`. When watch mode cancels a run, an open prompt closes, its test ends as `cancelled` and its cleanups run. Each prompt is a step `<kind>: <message>` in the event stream, the step trail and the history, with its verdict in the report. A `pause:` step of the project's setup asks in the same modal; those of the teardown ask on the plain terminal after the UI closed.

A rerun is a fresh run of exactly the chosen tests (by harness id, so `create` doesn't also rerun `create_invoice_twice`), with suite fixtures, hooks and the drift check run again, as `apitest run` would.

Every finished run, cancelled ones included, is written to the history directory as one JSON file named for its UTC end time, such as `20261119T145306.123Z-3f9a0c1e.json`. The default directory is `.apitest/runs/` next to `apitest.nova` (or in the current directory without one); `--history-dir DIR` moves it and `--no-history` writes nothing. The first run says where the files go, and the directory belongs in `.gitignore`. A file holds what `--json` would write, already masked, the request timings without headers or bodies, the failures' cause chains, and what makes two runs comparable: the run's fingerprint (a SHA-256 over endpoints, pinned spec hashes, timeouts, parallelism, tracing and variables, with secret variables counted by name only) with its readable inputs, the host, the selection and the set of suite names. A run with `--tags` is recorded as narrowed. The 50 newest files are kept; the file named in `pinned` is never pruned.

**Baselines.** Durations are compared with earlier runs. By default a test's baseline is the median of its durations in the last 5 comparable runs where it passed, and steps and requests work the same way. A comparable run is a full run (every test of the same set of suite names, no `--only`, no `--tags`, no rerun of picked tests) that wasn't cancelled, didn't crash and has the same fingerprint and host. Reruns and narrowed runs are compared with baselines but never become one. `b` pins one run as the baseline instead. It refuses a run that can't be one and says why, and `b` on the pinned run unpins it. The header says what the shown run is compared with: `vs median of 5`, `vs #13` (with what differs, such as `max_parallel 8 → 4` or `host ci-3`), or why there is no baseline (`no baseline · suite set changed`). A change shows only when it is more than 20 % **and** more than 20 ms. Both limits can be set in `apitest.nova`:

```yaml
# apitest.nova
tui:
  regression:
    percent: 20
    ms: 20
```

A changed test is marked `▲` or `▼` in the tree. The detail pane shows the whole delta of the test, its steps and its requests, as does the slowest view: `▲ +1.10 s (n=5)`, where `n` is how many runs the baseline rests on. A test that failed or was skipped in the pinned run shows `— failed in #13` instead.

The **runs pane** below the timeline lists the run files, newest first, with their number, time, outcome, selection, fingerprint and host. `●` marks the pinned run, and unreadable files are listed with their reason. `Enter` opens a run in place of the live one, with its tree, failures and timings, until `Esc`. The test detail ends with the test's **history**: its durations over the kept runs as a sparkline, with its outcomes below.

**Watch mode.** `--watch` starts it, and `w` turns it on and off; the key bar shows `w watch: on` or `off`. It watches the suite files, `apitest.nova`, the `.env` files the configuration reads, and the local spec files of pinned contracts and drift targets. Once the files have been quiet for 300 ms, it loads the configuration and the suites again as at the start and checks the variables. A changed suite file then reruns the suites loaded from it, and any other change reruns everything selected. `--only` and `--tags` still apply. If the reload fails, the status line says why and nothing runs; if a variable no longer resolves, the Env tab opens with it in red and nothing runs. A run that is still going is cancelled first, and its cleanups and the run fixtures' teardown finish before the rerun starts. The project's `setup:` steps are not run again. A rerun of some suites covers fewer than all of them, so it never becomes a baseline. Rust suites are not watched.

Not built yet: a stop key. It needs a terminal on stdin and stdout and refuses to start under a coding agent (`APITEST_AGENT` set): use `apitest run --events ndjson` there. Tests that need a person are skipped, since the UI owns the terminal.

### One-off requests: `apitest call`

`apitest call <service> <method> <path>` sends a single request without a suite or an OpenAPI spec. It reads the same `apitest.nova`, so services, named actors, vars, the User-Agent and tracing all apply.

```bash
apitest call hub GET /users/me --as hub_admin \
  --var HUB_ADMIN_EMAIL=admin@hub.test --var HUB_ADMIN_PASSWORD=...
apitest call hub POST /users --as hub_admin --json '{"email":"a@b.test"}'    # or --json @user.json / @- for stdin
apitest call hub PUT /notes/7 --data @note.md -H 'Content-Type: text/markdown'
apitest call mail GET /messages --query to=a@b.test -i                      # -i: status code and headers first
apitest call hub DELETE /users/7 --as hub_admin --expect 204 -v             # -v: request/response summary on stderr
```

- **Bodies** are UTF-8 text of at most 16 MiB: `--json`, `--data` (inline, `@file`, `@-` for stdin; `@@` starts a literal `@`) or `--form k=v`.
- **Variables and redaction** work as in `run` (see [Variables, `.env` files and redaction](#variables-env-files-and-redaction)): `.env` / `.env.local` next to `apitest.nova` (or `--env-file`, `--no-env-file`), `--var`, and `redact:` / `--redact`. Only the actor in `--as` must have all its variables; another actor's missing secret doesn't block a one-off call.
- **Output.** The response body goes to stdout as received, byte for byte, so it pipes into `jq` and binary downloads work. Known secrets and redaction patterns are masked as `***` there too (in the body and, with `-i`, the headers), so a token endpoint's answer doesn't end up in a terminal or CI log; that is the one case a body is changed. `-i` puts `HTTP <status>` and the response headers before it (a header sent on several lines shows them joined with `, `, and each `set-cookie` line is printed on its own). `-v` writes the request as sent (including the query) and the response to stderr. Besides known secrets and patterns, it redacts any header or query parameter whose name contains `auth`, `cookie`, `token`, `key`, `secret`, `session`, `password` or `credential` (a `-H` or query value — from `--query` or written inline in the path — is masked everywhere else too when its name is a credential's: the name, split into words at `-`, `_`, `.` and camelCase, contains `token`, `secret`, `password`, `passwd`, `credential`, `credentials`, `signature`, `sig`, `session`, `cookie`, `auth`, `authorization` or `apikey`, or ends in the word `key` and isn't an idempotency key; so `accessToken`, `oauth_signature` and `X-Api-Key` count, and so do run-together names ending in `token`, `secret`, `password`, `passwd`, `signature` or `apikey` such as `accesstoken`; a value that is `true`, `false` or `null` is a flag and is left alone; `keyword` and `Idempotency-Key` don't), plus the header a login flow or API key uses and the actor's configured `headers:`, and drops `user:password@` from the URL (error messages drop it too, along with the query). Errors go to stderr as [terminal diagnostics](#terminal-diagnostics). `--timeout` (default 30s, including a login) stops a hanging call; it starts once the body is read, so it does not cover waiting for `@-` on stdin.
- **Exit codes.** 0 for a 2xx status (or the `--expect` status), 1 for any other status, 2 for usage, config, login, connection or redirect-limit errors and for `--timeout`.
- **Nothing is guessed, especially not auth.** The service must be listed under `services:` (`base_url` is not a fallback), and the path, like a login flow's `path`, must start with `/`, so credentials can't be sent to another host. Without `--as`, no credentials are taken from the config: the request carries only what you pass with `-H`. An actor that logs in needs a service to log in on (its `service:` or `auth.service`) and a login flow with a `path` under `auth:`, because there is no spec to find a `login` operation in. If it's missing, the call fails before sending anything:

  ```text
    × actor 'hub_admin' logs in as '${HUB_ADMIN_EMAIL}' on 'hub', but there is no login flow for 'hub'
    │ help: `apitest call` has no OpenAPI spec and doesn't guess a login endpoint; configure it in /srv/billing/apitest.nova, e.g.
    │   auth:
    │     hub:
    │       path: /login
    │       body:
    │         username: "{username}"
    │         password: "{password}"
    │       token: /token
  ```

- **Actors stay intact.** An actor must belong to the service it's sent to, and a `-H` for a header the actor sets (its credentials, `headers:` or `user_agent:`) is refused: the two would conflict, and one of them would be dropped without a word (an `Authorization` replaces the actor's credentials, while an API key or login-flow header overwrites yours).
- **Redirects stay on the service.** Redirects are followed only within the service's origin (scheme, host and port), at most 10 times (more is an error, exit 2). A redirect to another origin is not followed, so an API key, an actor's `headers:` or a `-H` value never reach another host: the 3xx is the result, which exits 1 unless `--expect` names that status, and stderr then names the `Location` it pointed to. An `http://` to `https://` upgrade of the same host counts as another origin too (the HTTP client would drop `Authorization` but keep an API key), so configure the service's `https://` URL.

## Load testing

```text
load billing-js
  scenario create and fetch invoice (test 'create and fetch invoice', 2.6s)
    http       n=7729  failed=0  rate= 3017.2/s  avg= 1.22ms p50= 1.12ms p90= 1.93ms p95= 2.21ms p99= 2.91ms
    iterations n=2571  failed=0  rate= 1003.7/s  avg= 5.57ms p50= 5.56ms p90= 7.33ms p95= 7.90ms p99= 9.71ms
    ✓ http.p95 < 50ms  (actual 2.207)
    ✓ iterations.error_rate < 1%  (actual 0.000)
```

- `suite` fixtures run once, `vu` fixtures once per VU (for example a login per simulated user), `test` fixtures once per iteration.
- The JS frontend gives every worker its own QuickJS runtime, and the load runner sizes the pool to the VU count, so JS VUs run in parallel (k6's model). Python releases the GIL during HTTP. Rhai shares one engine (`sync` feature) across blocking threads.
- `http.error_rate` counts transport errors and 5xx; `iterations.error_rate` counts failed iterations.
- A scenario whose suite misses a declared variable (`requires`) does not run: the report has `skipped` with the reason, the verdict is `SKIPPED`, and the run fails.
- With an event sink (`RunConfig::events`, or `apitest load --events ndjson[=PATH]`), `load::run_load` sends a `LoadTick` (`load_tick` in the stream) once a second per scenario, counted from its start: `scenario`, `elapsed_ms`, `requests`, `failed_requests`, `iterations`, `failed_iterations`, `http_stats` and `iteration_stats` (the `count`, `failed`, `error_rate`, `rate_per_s`, `mean_ms`, `p50_ms`, `p90_ms`, `p95_ms`, `p99_ms` and `max_ms` of the report), and `errors`, up to five error samples, masked. Every number is cumulative since the scenario started. One more tick follows when the scenario ended, with the same statistics as its report, and with `"cancelled": true` when a cancel (Ctrl-C in `apitest load`) stopped the scenario. Requests send no events of their own under load. The [TUI's Load tab](#terminal-ui-apitest-tui) reads the ticks too.

## Python bindings

```bash
cargo build -p apitest --example demo_server
```

```bash
cd crates/apitest-py && maturin develop && pytest -v
```

`Suite.run(...)` returns the report as a dict, `Suite.check(...)` raises `SuiteFailed`, and `Suite.load(...)` runs a scenario. Tracebacks from Python callbacks end up in the failure messages.

## Tests

| | |
|---|---|
| `cargo test -p apitest --features full --test scenarios` | drift (compatible/breaking/in-process doc), runtime validation, cleanup after failure/panic/timeout, serial vs parallel vs resources, lockfile, JUnit, Rhai/JS suites, Rust and JS load (ramping) |
| `cargo test -p apitest --features full --test billing_harness` | the libtest harness with Rust, Rhai and JS suites against an in-process axum app |
| `cargo test -p apitest --features full --test headers` | trace formats and correlation, opt-out at every level, parent traces, User-Agent precedence, all auth kinds, single-flight cached logins with 401 re-login, client-credentials expiry, named actors from Rust, JS and Rhai, `.env` files, up-front variable checks and masked secrets |
| `cargo test -p apitest --features full --test it cucumber` | the Gherkin demo feature (passes, cleans up, skips on breaking drift), tag selection, failure location with cleanups, unresolved variables, masked secrets in step errors, `within` retries, custom Rust steps |
| `cargo test -p apitest --features full --test it diagnostics` | miette cause chains in `render_terminal`, plain text in `render`, JUnit, JSON and `assert_passed` |
| `cargo test -p apitest --features full --test care_flow` | the multi-actor, multi-service onboarding flow (Hub, App, mail mock) with step reports, rollback and a `finally` leftover check |
| `cargo test -p apitest --features full --test macro_harness` | the same suite via `#[apitest::test]` / `#[apitest::fixture]` / `#[apitest::suite]` (`DEMO_VARIANT=2.0` shows drift) |
| `cargo nextest run -p apitest --features full` | all harness targets process-per-test; `nextest_locks` checks the cross-process serial/resource rules |
| `npx -p typescript tsc -p demo/suites/jsconfig.json` | type-checks the JS demo suite against `npm/cli/types/index.d.ts` |
| `pytest crates/apitest-py/tests` | Python suite against v1.0 and v2.0, cleanup, load |

Each scenario checks `GET /_stats` afterwards to prove that no tokens or invoices were left behind.

## npm

`npx @sunsided/apitest run suites/` or `npm i -D @sunsided/apitest`. It's the native binary, delivered the way esbuild, Biome and SWC do it: a launcher package plus per-platform packages selected through `optionalDependencies` (`os`/`cpu`/`libc`), with no postinstall script and no download at runtime. It also ships `types/index.d.ts`, so JS suites get autocompletion and type checking (`// @ts-check` + `/// <reference types="@sunsided/apitest" />`). Suites still run in QuickJS, not Node. Details, local testing and the release flow are in [`npm/README.md`](https://github.com/sunsided/apitest/blob/main/npm/README.md).

## GitHub Actions

Two composite actions in this repository, released with the same `v0.x.y` tags as the binaries (available from the first release after v0.2.1):

- [`sunsided/apitest/setup`](https://github.com/sunsided/apitest/blob/main/setup/action.yml) downloads the release archive for the runner on every run (there is no cache), checks its build provenance with `gh attestation verify` (built by this repository's release workflow from that tag) and puts `apitest` and `cargo-apitest` on `PATH`.
- [`sunsided/apitest`](https://github.com/sunsided/apitest/blob/main/action.yml) does the same, then runs `apitest run` (or `cargo apitest run` with `cargo: true`). It appends the Markdown report to the job summary and fails the step with apitest's exit code (1: tests failed, 2: error). The report paths (`markdown`, `junit`, `json`, `html`) and `exit-code` are outputs.

`version` defaults to the action's own tag, else `latest`. When you pin the action by commit SHA, set `version` as well.

```yaml
jobs:
  api:
    runs-on: ubuntu-latest
    permissions:
      contents: read
    steps:
      - uses: actions/checkout@<sha> # v6
        with:
          persist-credentials: false
      # ... start the service under test ...
      - uses: sunsided/apitest@<sha> # v0.x.y
        with:
          version: v0.x.y
          working-directory: api-tests # holds apitest.nova
          vars: |
            API_USER=ci
            API_PASS=${{ secrets.API_PASS }}
```

With the reports kept as an artifact:

```yaml
      - id: apitest
        uses: sunsided/apitest@<sha> # v0.x.y
        with:
          version: v0.x.y
          only: |
            invoices
          tags: '@smoke'
      - if: ${{ !cancelled() }}
        uses: actions/upload-artifact@<sha> # v7
        with:
          name: apitest-reports
          path: |
            ${{ steps.apitest.outputs.junit }}
            ${{ steps.apitest.outputs.html }}
```

Other inputs: `files` (suite files, one per line), `env-files`, `args` (further arguments, one per line) and `token`. Failed tests are not emitted as `::error` annotations; use the JUnit report with a test-report action for that.

The action does not post PR comments itself. Steps of one job share the runner, so a write token in any step after the suites would be reachable from the code under test. To comment on a PR, also from forks, keep the test workflow read-only, upload the report, and post it from a separate `workflow_run` workflow that runs no PR code:

```yaml
# In the test workflow (named "API tests"), after the apitest step:
      - if: ${{ !cancelled() && github.event_name == 'pull_request' }}
        run: |
          mkdir apitest-comment
          cp "$MD" apitest-comment/report.md
          echo "$PR" > apitest-comment/pr
        env:
          MD: ${{ steps.apitest.outputs.markdown }}
          PR: ${{ github.event.pull_request.number }}
      - if: ${{ !cancelled() && github.event_name == 'pull_request' }}
        uses: actions/upload-artifact@<sha> # v7
        with:
          name: apitest-comment
          path: apitest-comment
```

```yaml
name: API test comment
on:
  workflow_run:
    workflows: [API tests]
    types: [completed]

permissions: {}

jobs:
  comment:
    if: github.event.workflow_run.event == 'pull_request'
    runs-on: ubuntu-latest
    permissions:
      actions: read
      pull-requests: write
    steps:
      - uses: actions/download-artifact@<sha> # v8
        with:
          name: apitest-comment
          run-id: ${{ github.event.workflow_run.id }}
          github-token: ${{ github.token }}
      # The artifact comes from PR code: use it as comment text only.
      - run: |
          pr="$(cat pr)"
          case "$pr" in '' | *[!0-9]*) exit 1 ;; esac
          gh pr comment "$pr" --repo "$GITHUB_REPOSITORY" --body-file report.md --edit-last --create-if-none
        env:
          GH_TOKEN: ${{ github.token }}
```

## Open questions / next steps

- **Source spans in diagnostics.** Failures render with miette on the terminal (see [Terminal diagnostics](#terminal-diagnostics)), but without source spans yet. In order of effort:
  - Rhai errors already carry line and column, so failures can point at the `cx.op(..)` call in the `.rhai` file.
  - NOVA config errors get spans through `novafile-text`'s `miette` feature.
  - JS frames name the suite file and line, so the same is possible for `.js` files.
  - Rust tests need the caller's location recorded on the request.
  - Pointing into the OpenAPI document needs a position-preserving YAML parser.
- **Ergonomics in Rhai, JS and Python.** Actors, `step`, `eventually`, `rollback` and partial JSON matching exist in Rust only so far. Scripts can already target other services with `{ service: "mail" }` in the request options.
- **Schema normalisation.** OpenAPI 3.0 `nullable` next to `allOf`/`$ref` isn't rewritten yet; only `nullable` with a plain `type` is.

- **Scripts are synchronous.** That's simple and k6-like, but a JS `async` API on rquickjs's async runtime would allow fan-out inside one test.
- **Rhai `before_request` hooks** aren't possible yet: a hook would re-enter the worker that's blocked on the request. Default headers cover auth for now. A Rust-side `RequestHook` trait would be easy to add.
- **Drift diff coverage.** It handles types, properties, required, enums, items, params, statuses and bodies. Not yet: `oneOf`/`anyOf`/`allOf`, discriminators, headers, content types other than JSON, security schemes, and recursive `$ref`s beyond depth 32.
- **Report-only drift targets.** Every selected target gates the suite today. A per-target `fail: false` would let `dev` report drift without blocking the run.
- **Per-test contract usage.** The lockfile records usage per contract; recording it per test would make "which tests depend on X" queries possible.
- **Reports.** JUnit and JSON exist; CTRF, TAP or a live event stream (JSON lines) for dashboards would be next.
- **Type-safe Rust clients.** Generating progenitor clients from the pinned spec would add compile-time pinning on top of the runtime check.
- **Agent exploration over MCP.** An optional `apitest mcp` session where an agent explores the live API as authenticated actors, with journalled rollback, and exports what it did as a `.rs` or `.rhai` test. See the [design doc](https://github.com/sunsided/apitest/blob/main/docs/design/mcp-exploration.md).
- **Terminal UI.** `apitest tui` is a prototype with the Run tab and its timing views (see above). It keeps a history of runs and compares durations with a baseline from it. It reruns on file changes in watch mode, and asks the prompts of interactive tests in a modal. It has a Call tab that sends one-off requests like `apitest call`, a Contracts tab with the drift matrix and coverage, a Load tab that runs a test as a load scenario with live charts, and an Env tab with the variables and their sources. With `--cargo` it runs Rust suites under `cargo test` or nextest and merges their test processes' events into one run. See the [design doc](https://github.com/sunsided/apitest/blob/main/docs/design/tui.md).
- **NOVA schemas.** Ship `.novs` schemas for `apitest.nova` and the lockfile so editors can validate them.

## License

Licensed under any of

- European Union Public Licence, Version 1.2 ([LICENSES/EUPL-1.2.txt](https://github.com/sunsided/apitest/blob/main/LICENSES/EUPL-1.2.txt))
- MIT license ([LICENSES/MIT.txt](https://github.com/sunsided/apitest/blob/main/LICENSES/MIT.txt))
- Apache License, Version 2.0 ([LICENSES/Apache-2.0.txt](https://github.com/sunsided/apitest/blob/main/LICENSES/Apache-2.0.txt))

at your option. The examples (`crates/*/examples/`) and the demo project (`demo/`) are public domain
([CC0-1.0](https://github.com/sunsided/apitest/blob/main/LICENSES/CC0-1.0.txt)), so you can copy them into anything.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work by you
shall be licensed as above, without any additional terms or conditions.
