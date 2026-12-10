# apitest-cli

[![crates.io](https://img.shields.io/crates/v/apitest-cli.svg)](https://crates.io/crates/apitest-cli)
[![CI](https://github.com/sunsided/apitest/actions/workflows/ci.yml/badge.svg)](https://github.com/sunsided/apitest/actions/workflows/ci.yml)
[![MSRV](https://img.shields.io/crates/msrv/apitest-cli)](https://crates.io/crates/apitest-cli)
[![License](https://img.shields.io/crates/l/apitest-cli)](https://github.com/sunsided/apitest#license)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-success.svg)](https://github.com/rust-secure-code/safety-dance/)

The `apitest` command: runs [`apitest`](https://crates.io/crates/apitest) suites written in Rhai, JavaScript or Gherkin,
as functional tests or load tests, checks OpenAPI contracts for drift, and sends one-off requests with the
same services and credentials your suites use.

## Install

```bash
cargo install apitest-cli
```

`apitest tui` is built in by default. `cargo install apitest-cli --no-default-features` leaves it out, along with
its terminal UI dependencies.

## Commands

| Command | Does |
|---|---|
| `apitest run [suites…]` | Runs suites functionally; without arguments, the suites of the project (see below) |
| `apitest load <file> -t <test>` | Runs one test as a load scenario with VUs, stages and thresholds |
| `apitest setup` | Runs the `setup:` steps of `./apitest.nova` and leaves them in place for later runs |
| `apitest teardown` | Runs the `teardown:` steps: after `apitest setup`, `run --keep` or an aborted run |
| `apitest contract check` | Diffs the pinned specs against the live service or named comparison specs |
| `apitest check` | Checks suites, pinned specs and the lockfile against each other; no service needed |
| `apitest contract pin [CONTRACT]` | Moves the lockfile's version and hash to the spec files as they are now, keeping the recorded usage |
| `apitest contract diff <old> <new>` | Compares two OpenAPI documents; exits 1 on breaking changes |
| `apitest call <service> <method> <path>` | Sends one request, no suite or spec needed |
| `apitest tui [suites…]` | Runs suites in a full-screen terminal UI: follow them live, rerun one test, the failed ones or all |

**Which suites run.** Arguments may be suite files, directories of suite files (the files directly in them; subdirectories such as `lib/` with Rhai modules are not entered), or a project: its directory or its `apitest.nova`, whose `suites` then run. Without arguments, apitest uses the `apitest.nova` in the current directory or the nearest parent; if there is none, the one `apitest.nova` in a subdirectory (up to four levels down, skipping hidden directories, `target` and `node_modules`), and it says which. With several below, it lists them and asks for one. Any `apitest.nova` counts, so keep templates or fixtures under another name. A directory argument without suite files of its own stands for the one `apitest.nova` below it, so `apitest run tests` works too.

```bash
apitest run                                                # the project here, above or (the only one) below
apitest run tests/apitest                                  # a project directory, or tests/apitest/apitest.nova
apitest run tests/apitest/suites                           # every suite file in a directory
apitest run --update-lock                                  # suites from ./apitest.nova; only a passing run writes the lock
apitest load suites/billing.js -t "create and fetch invoice" \
  --stages "10s:20,30s:20,10s:0" --threshold "http.p95 < 50ms"
apitest contract check suites/billing.rhai -u http://127.0.0.1:8080
apitest contract diff specs/billing-1.0.yaml specs/billing-2.0.yaml
apitest contract check --against qa,next                   # drift vs targets from apitest.nova, no server
apitest call hub GET /users/me --as hub_admin              # one request, no suite or spec
apitest tui                                                # the project's suites, live in a terminal UI
apitest run --env-file .env.ci --redact 'cust-[0-9]+'      # variables from a .env file, extra masking
```

Tests that need a person follow one policy per run: `--interactive` asks at the terminal (and fails without
one), `--skip-interactive` (alias `--non-interactive`) skips them. Without a flag, `APITEST_INTERACTIVE=ask|skip|fail`
decides, then `interactive:` in `apitest.nova`, then detection: ask only in a terminal outside CI and coding
agents. See [Interactive runs](https://github.com/sunsided/apitest#interactive-runs).

A flag that takes one value may be repeated, and the last one wins, so a task runner can set defaults and pass
the caller's flags after them (`apitest load --duration 30s {{.CLI_ARGS}}`). Repeatable flags such as `--var`,
`--only` and `--threshold` collect every value. `apitest load` picks its load profile from `--stages`, else
`--iterations`, else `--duration`, and warns about the flags the chosen one makes it ignore.

## Suites

Suites are synchronous scripts, like k6, or Gherkin `.feature` files with a generic step library. JavaScript
runs in QuickJS with one runtime per worker or virtual user:

```js
const s = suite("billing");
s.contract("billing", "../specs/billing-1.0.yaml", { liveSpec: "/openapi.json" });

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
  cx.defer(() => cx.call("billing", "deleteInvoice", { path: { id: inv.id } }).expect(204));
});
```

Fixture teardowns and `cx.defer` cleanups run even when a test fails or times out. The `vu` fixture above
runs once per virtual user, so under `apitest load` every simulated user logs in once.

## Configuration

`apitest.nova` describes the project: where the services live, who calls them, and which suites to run.

```text
base_url: http://127.0.0.1:8080
lockfile: apitest.lock.nova
max_parallel: 8
suites:
  - suites/billing.js
reports:
  junit: target/apitest/junit.xml
actors:
  hub_admin:
    service: hub
    auth:
      type: login
      username: "${HUB_ADMIN_EMAIL}"
      password: "${HUB_ADMIN_PASSWORD}"
drift:
  targets:
    qa:
      billing: specs/billing-1.1.yaml
```

`setup:` and `teardown:` list steps that run once around a whole run, such as seeding the users the actors
log in as on an empty database:

```text
setup:
  - run: ./scripts/seed-admin.sh       # shell command, run next to apitest.nova
  - suite: suites/bootstrap.rhai       # suite file, must pass
teardown:
  - run: ./scripts/drop-test-users.sh
stale: teardown                        # after an aborted run: teardown (default) | ignore | fail
```

A run that is killed is cleaned up by the next start. See
[Run setup and teardown](https://github.com/sunsided/apitest#run-setup-and-teardown).

Variables for `${NAME}` come from `--var`, the environment, `.env` and `.env.local` next to the config, then
`vars:`; every one the actors use must resolve before a run starts. Credentials, fetched tokens and
`--redact` / `redact:` matches are masked as `***` in all output. See
[Variables, `.env` files and redaction](https://github.com/sunsided/apitest#variables-env-files-and-redaction).

## Output

Contract drift fails a suite before any test runs, reported per operation and field:

```text
suite billing
  contract billing: pinned v1.0.0 vs live v2.0.0 (http://127.0.0.1:8080/openapi.json) → BREAKING
    ✗ breaking createInvoice @ request.amount_cents: field is now required but this suite does not send it
    ✗ breaking createInvoice @ response 201.id: type changed from integer to string
    ! warning  createInvoice @ response 201.status: enum gained values "draft"
    ...
  ✗ setup failed: live API is incompatible with pinned contract(s): billing
```

Load runs report HDR latency percentiles and check thresholds:

```text
load billing-js
  scenario create and fetch invoice (test 'create and fetch invoice', 2.6s)
    http       n=7729  failed=0  rate= 3017.2/s  avg= 1.22ms p50= 1.12ms p90= 1.93ms p95= 2.21ms p99= 2.91ms
    iterations n=2571  failed=0  rate= 1003.7/s  avg= 5.57ms p50= 5.56ms p90= 7.33ms p95= 7.90ms p99= 9.71ms
    ✓ http.p95 < 50ms  (actual 2.207)
    ✓ iterations.error_rate < 1%  (actual 0.000)
```

Failures render as diagnostics with their whole cause chain on a terminal (`NO_COLOR` and friends are
respected); JUnit XML and JSON reports stay plain text for CI.

Exit codes: 0 passed, 1 tests or thresholds failed (for `apitest call`: a status other
than 2xx or `--expect`), 2 when the run could not be carried out: a usage or config
error, and for `apitest call` also a failed login, a connection error, too many
redirects or `--timeout`.

The [repository README](https://github.com/sunsided/apitest#readme) covers authentication, trace propagation,
drift targets, the lockfile and `apitest call` in depth.

## License

Licensed under EUPL-1.2, MIT or Apache-2.0, at your option. See the [repository](https://github.com/sunsided/apitest#license) for details.
