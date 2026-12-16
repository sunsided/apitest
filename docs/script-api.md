# Script API reference

This page lists the API of the Rhai, JavaScript and Python frontends side by side. The JavaScript typings live in [`npm/cli/types/index.d.ts`](https://github.com/sunsided/apitest/blob/main/npm/cli/types/index.d.ts).

All script code is synchronous: a request blocks and returns the response. Every value that crosses into the runner (fixture values, `cx.set` values, request options, responses) is JSON. A cell that says `not available` means the frontend has no such function.

## Declaring a suite

### Suite files

| Topic | Rhai | JavaScript | Python |
|---|---|---|---|
| File | `.rhai`, run with `apitest run` | `.js` or `.mjs`, run with `apitest run` | A normal Python module that imports `apitest`. The CLI does not load it; the script (or pytest) calls `run`, `check` or `load` itself. |
| Create a suite | `let s = suite("billing");` | `const s = suite("billing");` | `s = apitest.Suite("billing")` |
| What the file must produce | The script must evaluate to a suite or an array of suites. End it with `s` or `[a, b]`. | Nothing is exported. Every `suite(..)` call registers a suite. A file with no `suite(..)` call is an error. | Nothing. The `Suite` object is used directly. |
| Several suites per file | Yes, return an array. | Yes, call `suite(..)` several times. | Yes, create several `Suite` objects. |
| Return value of builder methods | Nothing. Write one statement per call. | The builder, so calls can be chained. | `contract` and `requires` return the suite. Decorators return the decorated function. |
| Required variables | `s.requires(["API_TOKEN"]);` | `s.requires(["API_TOKEN"])` | `s.requires(["API_TOKEN"])` |
| Runtime | One shared engine. | Embedded QuickJS, not Node.js. No `require`, no npm packages, no Node built-ins. Each worker evaluates the whole file once. | The CPython interpreter that imported `apitest`. HTTP calls release the GIL. |

- `requires` declares the variables the suite reads (through `cx.env`), adding to the `requires:` of its `suites:` entry in `apitest.nova`. While one is missing or empty, the suite is skipped: each test with `missing required variables: NAME; hint: …` as its reason, the hint being the entry's or else the project's. A load run of one of its tests runs nothing and ends `SKIPPED`, which does not pass. Python has no `apitest.nova`, so its hint is the general one. Gherkin features use the tag `@requires(API_TOKEN,ADMIN_TOKEN)`, Rust suites `Suite::requires`.

### Contracts

| Topic | Rhai | JavaScript | Python |
|---|---|---|---|
| Pin a spec | `s.contract(name, path)` | `s.contract(name, path)` | `s.contract(name, path)` |
| With options | `s.contract(name, path, #{ live_spec: "/openapi.json", mode: "strict" })` | `s.contract(name, path, { liveSpec: "/openapi.json", mode: "strict" })` | `s.contract(name, path, live_spec="/openapi.json", mode="strict")` |
| Live spec option | `live_spec` | `liveSpec` or `live_spec` | `live_spec` (keyword only) |
| Mode option | `mode` | `mode` | `mode` (keyword only) |
| Service option | `service` | `service` | `service` (keyword only) |
| Relative `path` | Resolved against the directory of the suite file. | Resolved against the directory of the suite file. | Resolved against the directory of the file that calls `contract`. |

- `name` is the contract name used in `cx.op` / `cx.call`.
- `live_spec` points at the spec the service serves now; it is compared with the pinned spec before the tests run. It is an absolute URL or a reference resolved against the contract's base URL the way a browser resolves a link: with base `http://h/api`, `/openapi.json` fetches `http://h/openapi.json` (a leading `/` is relative to the origin) and `openapi.json` fetches `http://h/api/openapi.json` (a bare name is relative to the base path).
- `mode` is `"tolerant"` (default, additive changes are fine) or `"strict"` (any change to the used surface is breaking). Any other value is an error.
- `service` names the service (`services:` in the configuration) the contract's calls go to. Without it they go to the service with the contract's name if there is one, and to the base URL otherwise.
- When the pinned spec's first server URL has a path (`/api`), contract calls go to the base URL followed by that path, unless the base URL already ends with it.

### Fixtures

| Topic | Rhai | JavaScript | Python |
|---|---|---|---|
| Register | `s.fixture(name, scope, \|cx\| value)` | `s.fixture(name, scope, (cx) => value)` | `@s.fixture` or `@s.fixture(name=None, scope="test", teardown=None)` on a function `f(cx)` |
| With teardown | `s.fixture(name, scope, \|cx\| value, \|cx\| { .. })` | `s.fixture(name, scope, setup, teardown)` | `yield` the value and put the teardown after the `yield`, or return the value and pass `teardown=`, or use `cx.defer` |
| Name | Required argument. | Required argument. | Defaults to the function name. |
| Scope | Required argument. | Required argument. | Keyword `scope`, default `"test"`. |
| Value | The value of the setup closure. | The return value of `setup` (`undefined` becomes `null`). | The yielded or returned value. |

- Scopes are `"run"` (set up once per run before the first suite, its value visible to every suite of the run; not in load runs), `"suite"` (set up once, shared by all tests and virtual users), `"vu"` (once per virtual user; a functional run has one) and `"test"` (once per test execution). `"iteration"` is accepted as another name for `"test"`. Scope names are not case sensitive.
- The fixture value must be JSON-like. Read it with `cx.get(name)`.
- A teardown runs when the scope of the fixture ends.
- In Python a generator fixture that yields more than once fails in its teardown.

### Tests

| Topic | Rhai | JavaScript | Python |
|---|---|---|---|
| Register | `s.test(name, \|cx\| { .. })` | `s.test(name, (cx) => { .. })` | `@s.test` on a function `f(cx)` |
| With options | `s.test(name, #{ parallel: true }, \|cx\| { .. })` | `s.test(name, { parallel: true }, (cx) => { .. })` | `@s.test(parallel=True)` |
| Name | Required argument. | Required argument. | Keyword `name`. Defaults to the function name with `_` replaced by spaces. |

Test options:

| Option | Rhai | JavaScript | Python |
|---|---|---|---|
| Run concurrently with other parallel tests | `parallel: true` | `parallel: true` | `parallel=True` |
| Run alone (the default) | `serial: true` | `serial: true` | not available (leave `parallel` at `False`) |
| Named locks; parallel tests that share one never overlap | `resources: ["a", "b"]` or `resources: "a"`; `resource` is an alias | `resources: ["a", "b"]` or `resources: "a"`; `resource` is an alias | `resources=["a", "b"]` (an iterable of strings) |
| Timeout in milliseconds | `timeout_ms: 5000`; `timeoutMs` is an alias | `timeoutMs: 5000` or `timeout_ms: 5000` | `timeout_ms=5000` |
| Tags | `tags: ["smoke"]` | `tags: ["smoke"]` | `tags=["smoke"]` |
| Needs a person; the run's interactive policy runs, skips or fails it ([Interactive runs](https://github.com/sunsided/apitest#interactive-runs)) | `interactive: true` | `interactive: true` | `interactive=True` |
| Per-test setup, runs before the body inside the test scope | `setup: \|cx\| { .. }` | `setup: (cx) => { .. }` | `setup=f` |
| Per-test teardown, runs after the body even if it failed | `teardown: \|cx\| { .. }` | `teardown: (cx) => { .. }` | `teardown=f` |

- In Rhai and JavaScript an unknown option key is an error when the file is loaded. So is a value of the wrong type: a `parallel`, `serial` or `interactive` that is not a boolean, a `resources` value that is neither a string nor a list of strings, `tags` that are not a list of strings, and a `timeout_ms` that is not a non-negative integer. A test that is both `parallel` and `serial`, or both `parallel` and `interactive`, is an error too (in Python, registering such a test raises `ValueError`).
- A callback that runs into its timeout is stopped. Requests it makes after that fail with `stopped: this callback timed out`.

### Suite hooks

| Hook | Rhai | JavaScript | Python |
|---|---|---|---|
| Once before the tests, after the suite fixtures | `s.setup(\|cx\| { .. })` or `s.before_all(..)` | `s.setup((cx) => { .. })` or `s.beforeAll(..)` | `@s.setup` |
| Once after the tests, always runs | `s.teardown(..)` or `s.after_all(..)` | `s.teardown(..)` or `s.afterAll(..)` | `@s.teardown` |
| Before each test | `s.before_each(..)` | `s.beforeEach(..)` | `@s.before_each` |
| After each test | `s.after_each(..)` | `s.afterEach(..)` | `@s.after_each` |

`setup` and `before_all` are the same hook, and so are `teardown` and `after_all`. Python has only the `setup` and `teardown` names.

Order of one test: test fixtures, `before_each`, test `setup`, body, test `teardown`, `after_each`, then the deferred cleanups and fixture teardowns in reverse order.

### Running a suite from Python

Rhai and JavaScript files are run by the CLI. A Python suite is run from Python:

| Call | Rhai | JavaScript | Python |
|---|---|---|---|
| Run and return the report | not available | not available | `s.run(base_url, vars=None, lockfile=None, update_lock=False, check_drift=True, only=None, max_parallel=None, junit=None, quiet=False, interactive=None, signing_keys=None, signing_jwks=None)` returns a dict; `report["passed"]` is the verdict. With `update_lock=True`, only a passing run writes the lockfile; a failing one adds `lockfile not updated: <why>` to `report["notes"]`. A call is a run of its own: after a spec change, a passing call without `only` starts the recorded usage over |
| Run and raise on failure | not available | not available | `s.check(base_url, ..)` takes the same arguments and raises `apitest.SuiteFailed` (an `AssertionError`) unless everything passed |
| Run one test as a load scenario | not available | not available | `s.load(test, base_url, vus=10, duration="10s", iterations=None, stages=None, thresholds=None, vars=None, validate_every=100, interactive=None, signing_keys=None, signing_jwks=None)`; `stages` wins over `iterations`, which wins over `duration` |
| Suite name | not available | not available | `s.name` |
| Test names in registration order | not available | not available | `s.tests` |

## The `cx` object

Every fixture, hook, test and cleanup receives `cx`.

### Requests

| Method | Rhai | JavaScript | Python |
|---|---|---|---|
| Raw request | `cx.http(method, path)` or `cx.http(method, path, #{ .. })` | `cx.http(method, path, opts?)` | `cx.http(method, path, opts=None, **kwargs)` |
| Contract call by `operationId` | `cx.op(contract, operation)` or `cx.op(contract, operation, #{ .. })` | `cx.call(contract, operation, opts?)`; `cx.op` is an alias | `cx.call(contract, operation, opts=None, **kwargs)`; `cx.op` is an alias |
| `cx.call` | not available (`call` is reserved in Rhai) | available | available |

- A raw request takes a path relative to the base URL, or an absolute URL. The method is sent in upper case.
- A contract call takes method and path from the pinned spec. Request and response are validated against it.
- Both return a [response](#the-response-object). Both fail on invalid options and on transport errors. A contract call also fails on an unknown contract or operation and on a response that breaks the contract.
- In Python the options can be a dict, keyword arguments, or both. Keyword arguments win on conflicts. The `as` option is a Python keyword, so pass it in the dict: `cx.http("GET", "/me", {"as": "admin"})`.

### Default headers and auth

| Method | Rhai | JavaScript | Python |
|---|---|---|---|
| Default header for every request from this scope and its children that goes to the base URL or a configured service; requests to other hosts do not carry it | `cx.header(name, value)` | `cx.header(name, value)` (the value is converted to a string) | `cx.header(name, value)` |
| `Authorization: Bearer <token>` for the rest of this scope | `cx.bearer(token)` | `cx.bearer(token)` | `cx.bearer(token)` |
| HTTP Basic credentials for the rest of this scope | `cx.basic(username, password)` | `cx.basic(username, password)` | `cx.basic(username, password)` |
| Any credentials for the rest of this scope | `cx.auth(#{ type: "login", .. })` | `cx.auth({ type: "login", .. })` | `cx.auth({"type": "login", ..})` |

Like default headers, the credentials of a scope (`cx.bearer`, `cx.basic`, `cx.auth`) go only to the base URL and configured services. Credentials given on a request itself (`auth`, `bearer`, `as`) go wherever that request goes.

The auth value has a `type` field and the fields of that type:

| `type` | Other fields | Meaning |
|---|---|---|
| `none` | none | No credentials of its own. |
| `bearer` | `token` | `Authorization: Bearer <token>`. |
| `basic` | `username`, `password` | `Authorization: Basic ..`. |
| `header` | `name`, `value` | Any header, for example `X-Api-Key`. |
| `login` | `username`, `password`, optional `service` | Exchanges the credentials for a token through the login flow of the service. |
| `client_credentials` | `token_url`, `client_id`, `client_secret`, optional `scope`, `audience`, `basic_auth` | OAuth 2.0 client-credentials grant. `basic_auth: true` sends the client credentials as HTTP Basic instead of form fields. |

String fields may contain `${NAME}` placeholders. They are resolved from run variables or the environment when a request is sent. A value that does not match one of these shapes fails with `invalid auth: ..`.

### Values, fixtures and variables

| Method | Rhai | JavaScript | Python |
|---|---|---|---|
| Read a fixture or a stored value from this scope or a parent scope | `cx.get(key)`, `()` if missing | `cx.get(key)`, `null` if missing | `cx.get(key)`, `None` if missing |
| Store a JSON value in the current scope | `cx.set(key, value)` | `cx.set(key, value)` (`undefined` is stored as `null`) | `cx.set(key, value)` |
| Read a variable, fail if it is not set | `cx.env(key)` | `cx.env(key)` | `cx.env(key)` |
| Read a variable with a default | `cx.env(key, default)` | `cx.env(key, default)` (the default is converted to a string; a `null` default gives `null`) | `cx.env(key, default)` or `cx.env(key, default=..)` |

Variables come from `--var`, the environment, `.env` files and then `vars:` in the configuration.

### Cleanups, logging, tracing and the rest

| Method | Rhai | JavaScript | Python |
|---|---|---|---|
| Run a callback when the current scope ends, last registered first, even if the test failed | `cx.defer(\|cx\| { .. })` | `cx.defer((cx) => { .. })` | `cx.defer(lambda cx: ..)` |
| Add a line to the log of the current test | `cx.log(value)` (any value, printed as text) | `cx.log(...values)` (strings as they are, other values as JSON, joined with spaces) | `cx.log(msg)` (a string) |
| Trace context of the current test | `cx.trace()` | `cx.trace()` | `cx.trace()` |
| Index of the virtual user, 0 in functional runs | `cx.vu()`, `-1` outside a virtual user (suite fixtures and suite hooks) | `cx.vu()`, `-1` outside a virtual user | `cx.vu()`, `None` outside a virtual user |
| Wait, in milliseconds | `cx.sleep(ms)` or `sleep(ms)` | `cx.sleep(ms)` or `sleep(ms)` | `apitest.sleep(seconds)` |
| Current TOTP code (RFC 6238) for a base32 secret | `cx.totp(secret)` or `cx.totp(secret, #{ digits: 8, period: 60, algorithm: "SHA256", time: 59 })` | `cx.totp(secret, { digits: 8 })` | `cx.totp(secret, digits=8, period=None, algorithm=None, time=None)` |
| TOTP code from an `otpauth://totp/..` URI | `cx.totp_uri(uri)` | `cx.totpUri(uri)` | `cx.totp_uri(uri)` |
| Wait for a person to continue (interactive tests; see [Interactive runs](https://github.com/sunsided/apitest#interactive-runs)) | `cx.pause(msg)` or `cx.pause(msg, #{ timeout_ms: 60000 })` | `cx.pause(msg)` or `cx.pause(msg, { timeoutMs: 60000 })` | `cx.pause(msg, timeout_ms=None)` |
| Ask a person yes/no; no fails the test with their note | `cx.confirm(question)`, options as for `pause` | `cx.confirm(question, opts)` | `cx.confirm(question, timeout_ms=None)` |
| Ask a person for text; returns what they typed | `cx.ask(question)`, options as for `pause` | `cx.ask(question, opts)` | `cx.ask(question, timeout_ms=None)` |
| Ask a person for a secret, read without echo; returns what they typed | `cx.ask_secret(question)`, options as for `pause` | `cx.askSecret(question, opts)` | `cx.ask_secret(question, timeout_ms=None)` |
| Run a named step: logged, timed and listed in the report, inside the step that runs it; returns the function's value | `step(name, \|\| { .. })` (a function, not a `cx` method) | `cx.step(name, () => ..)` | `cx.step(name, lambda: ..)` (re-raises the exception as it was) |
| A step a person can run again after it failed (see [Interactive runs](https://github.com/sunsided/apitest#interactive-runs)); in a run that does not ask, a step | `step_retry(name, \|\| { .. })` | `cx.stepRetry(name, () => ..)` | `cx.step_retry(name, lambda: ..)` |
| Slash-separated path of the current scope, for example `suite/test` | not available | not available | `cx.path` (a property) |

`cx.trace()` returns a map with `trace_id` (32 lowercase hex digits), `sampled`, `tracestate` and `parent_span_id`. The last two are null when not set.

A person's fail, skip or abort at a `step_retry` prompt raises an ordinary error, as at `pause`: an `Error` in JavaScript and a `RuntimeError` in Python. Its message holds the verdict (`not retried: <note>`, `skipped at a pause`, `the run was aborted at a pause`) followed by the step's error. Skip and abort end the test that way even when the error is caught.

Secrets are masked in `cx.log` output. The secret passed to `cx.totp` is registered as a secret too; the code itself is not masked. An `ask_secret` answer is registered as a secret and recorded only as `provided`; an answer under 4 characters is too short to mask, so do not log or send it where it would be written.

## Request options

The options of `cx.http` and `cx.op` / `cx.call` are the same in every frontend: a Rhai map, a JavaScript object, or a Python dict or keyword arguments. All keys are optional.

| Key | Meaning |
|---|---|
| `path` | Values for the `{placeholders}` in the path template. |
| `query` | Query string parameters. Strings are sent as they are, other values as JSON text. |
| `headers` | Request headers. A header given here replaces a run, scope or actor default of the same name. Names are compared without regard to case. |
| `json` | JSON body. It wins over `form` and `body`. For a contract call it is validated against the pinned spec. |
| `form` | `application/x-www-form-urlencoded` body. Used when `json` is not set. |
| `body` | Raw body text. Used when neither `json` nor `form` is set. |
| `bearer` | Shorthand for an `Authorization: Bearer <token>` header. |
| `auth` | Credentials for this request. Same shapes as `cx.auth`. |
| `as` | Send the request as a named actor from the configuration: its service, headers and auth. |
| `service` | Named service for a raw request (`services:` in the configuration). |
| `trace` | `false` suppresses the trace headers of this request. `true` forces them even if tracing is disabled. The default is the tracing setting of the run or suite. |

| Example | Rhai | JavaScript | Python |
|---|---|---|---|
| JSON body | `cx.op("billing", "createInvoice", #{ json: #{ amount: 4200, currency: "EUR" } })` | `cx.call("billing", "createInvoice", { json: { amount: 4200, currency: "EUR" } })` | `cx.call("billing", "createInvoice", json={"amount": 4200, "currency": "EUR"})` |
| Path value | `cx.op("billing", "deleteInvoice", #{ path: #{ id: id } })` | `cx.call("billing", "deleteInvoice", { path: { id: id } })` | `cx.call("billing", "deleteInvoice", path={"id": id})` |
| Another service | `cx.http("GET", "/messages", #{ service: "mail" })` | `cx.http("GET", "/messages", { service: "mail" })` | `cx.http("GET", "/messages", service="mail")` |

## The response object

| Member | Rhai | JavaScript | Python |
|---|---|---|---|
| Type | A map | A plain object | `apitest.Response` (read only) |
| HTTP status code | `r.status` | `r.status` | `r.status` |
| Response headers, a map with lowercase names | `r.headers` | `r.headers` | `r.headers` |
| Body: parsed JSON, the text if it was not JSON, null if empty | `r.body` | `r.body` | `r.body`, or `r.json()` which returns the same |
| Body as text, before JSON parsing | `r.text` | `r.text` | `r.text` |
| Body exactly as received | `r.bytes` (a `Blob`) | `r.bytes` (a `Uint8Array`, not enumerable) | `r.bytes` (`bytes`) |
| Time from sending the request until the whole body arrived, in milliseconds | `r.elapsed_ms` | `r.elapsed_ms` | `r.elapsed_ms` |
| `contract:operationId` for a contract call, otherwise null | `r.operation` | `r.operation` | not available |
| The request as it was sent: `method`, `url`, `headers`, and `query` when it had one | `r.request` | `r.request` | `r.request` |
| The span the request was sent as: `trace_id`, `span_id`, `sampled`; null if tracing was off for it | `r.trace` | `r.trace` | `r.trace` |
| Check the status and return the response for chaining | `r.expect(201)` | `r.expect(201)` | `r.expect(201)` |
| Check the status with a message in front of the error | `r.expect(401, "must be refused")` | `r.expect(401, "must be refused")` | `r.expect(401, "must be refused")` |
| Check the `Content-Digest`, `Repr-Digest`, `Digest` or `Content-MD5` header against the body bytes | `r.verify_digest()` | `r.verifyDigest()` | `r.verify_digest()` |
| Verify the HTTP message signatures (RFC 9421) with the run's `signing_keys` and `signing_jwks` | `r.verify_signature()` | `r.verifySignature()` | `r.verify_signature()` |
| Text form | not available | not available | `repr(r)` gives `<Response 200>` |

- `r.request.headers` holds every header that went out, including the trace headers and `User-Agent`, with the names as sent. `r.request.url` is the absolute URL without the query string; `r.request.query` is the query string as sent, without the `?` (missing when there was none). Reports and error messages never show the query, since it may carry a credential.
- There is no header lookup method in the script frontends. Response header names are lowercase, so index the map with a lowercase name: `r.headers["content-type"]` (Rhai, JavaScript, Python) or `r.headers.location` (Rhai, JavaScript).
- A failed `expect` reads `expected status 401, got 200: <first 300 characters of the body>`. With a message it reads `<message>: expected status 401, got 200: <body>`.
- In Rhai and JavaScript a failed `expect` is a script error. In Python it raises `AssertionError`. Other request failures raise `RuntimeError` in Python.
- In JavaScript, `r.body` holds numbers as JavaScript numbers. An integer larger than 2^53 (9007199254740992) loses its last digits there. Read such a value, for example a 64-bit id, from `r.text`.
- `r.bytes` holds the body before any decoding, also when it is not text. In Rhai, a value that holds a `Blob` becomes an array of byte values when it is stored with `cx.set` or compared with `assert_eq`; in JavaScript, `JSON.stringify(r)` leaves `bytes` out.
- `verify_digest` / `verifyDigest` fails with `Content-Digest sha-256 mismatch: expected …, got …` and when the response carries no digest with a known algorithm (`sha-256`, `sha-512`, `sha`, `md5`), since then nothing was checked. A failure is a script error in Rhai and JavaScript and raises `AssertionError` in Python.
- `verify_signature` / `verifySignature` checks every signature in `Signature-Input` with the key its `keyid` names in `signing_keys:`, or else by `kid` in the JSON Web Key Sets of `signing_jwks:` (both in `apitest.nova`; for Python the `signing_keys=` and `signing_jwks=` arguments of `run`, `check` and `load`). A JWKS is fetched once per run, the first time a signature needs it; that call waits for the fetch. It fails with the reason (no keys configured, an unknown `keyid` with the sources searched, a JWKS that cannot be fetched with its URL, an `alg` that differs from the key's, a time out of range, a missing covered header) or with the signature base an invalid signature was checked over. It works inside fixtures, hooks, tests and cleanups. See the [README](https://github.com/sunsided/apitest/blob/main/README.md#response-signatures) for the covered components and algorithms.

### Hashes, HMACs and signatures

| Helper | Rhai | JavaScript | Python |
|---|---|---|---|
| Hash of the data | `hash("sha-256", data)` (a `Blob`) | `hash("sha-256", data)` (a `Uint8Array`) | `apitest.hash("sha-256", data)` (`bytes`) |
| HMAC of the data under a key | `hmac("sha-256", key, data)` | `hmac("sha-256", key, data)` | `apitest.hmac("sha-256", key, data)` |
| Lowercase hex | `hex(bytes)` | `hex(bytes)` | `apitest.hex(data)` |
| Base64 with padding, as digest headers use it | `base64(bytes)` | `base64(bytes)` | `apitest.base64(data)` |
| Base64url without padding, as JWS and JWT parts use it | `base64url(data)` | `base64url(data)` | `apitest.base64url(data)` |
| Signature of the data under a private key | `sign("ml-dsa-65", key, data)` | `sign("ml-dsa-65", key, data)` | `apitest.sign("ml-dsa-65", key, data)` |
| Whether a signature is valid (`true`/`false`) | `verify("ml-dsa-65", key, data, sig)` | `verify("ml-dsa-65", key, data, sig)` | `apitest.verify("ml-dsa-65", key, data, sig)` |

- The algorithm is always named: `md5`, `sha-1`, `sha-256` or `sha-512`, in any case and with or without the dash. There is no default, since it has to match what the service does. An unknown name is an error.
- `data` and `key` are a string (used as UTF-8) or bytes: a `Blob` in Rhai, a `Uint8Array` in JavaScript, `bytes` or `bytearray` in Python. Rhai `hex` and `base64` take a `Blob` (`"text".to_blob()` for a string); the JavaScript and Python ones take text too.
- An HMAC key that is text of at least 4 characters is registered with the run's redactor, so it is masked in logs, errors and reports. That happens inside fixtures, hooks, tests and cleanups; a key used at the top level of a script file is not registered.
- `sign` takes the algorithm names of `signing_keys:`: `ml-dsa-44`, `ml-dsa-65`, `ml-dsa-87` (FIPS 204, post-quantum), `ed25519`, `ecdsa-p256-sha256`, `ecdsa-p384-sha384`, `rsa-pss-sha512` and `rsa-v1_5-sha256`. `hmac-sha256` is refused; use `hmac`. A text key is a PKCS#8 private key as PEM or base64, or for ML-DSA the 32-byte seed as base64; it is masked like an HMAC key. A bytes key is the PKCS#8 DER or the raw 32-byte seed. ECDSA signatures are fixed-length `r || s`, as JWS wants them. ML-DSA and ECDSA signatures differ on every call; Ed25519 and RSA PKCS#1 v1.5 ones do not.
- `verify` takes the same names and also `hmac-sha256`. A text key is a public key as PEM or base64 (SPKI); for `hmac-sha256` it is the secret as UTF-8, as `hmac` takes it, and is masked. A text signature is base64 or base64url, so the third part of a JWS goes in as it is; bytes are the raw signature. A hex signature, as many webhook headers carry, is not decoded: hex text is valid base64 too and would verify as `false`. Compare `hex(hmac("sha-256", key, data))` with the header instead. A signature that does not verify returns `false`; an unknown algorithm or a key or signature that is not base64 is an error.
- In Python, `hash`, `hex`, `hmac`, `sign`, `verify`, `base64` and `base64url` are not in `apitest.__all__`, so `from apitest import *` does not shadow the builtins `hash` and `hex`. Call them as `apitest.hash(..)`.

## Assertions and data helpers

### Assertions

| Helper | Rhai | JavaScript | Python |
|---|---|---|---|
| Check a condition | `assert(cond)` | `assert(cond)` | `assert cond` |
| Check a condition with a message | `assert(cond, "message")` | `assert(cond, "message")` | `assert cond, "message"` |
| Check equality | `assert_eq(a, b)` | `assertEq(a, b)` | `assert a == b` |
| Check equality with a message | `assert_eq(a, b, "ids differ")` | `assertEq(a, b, "ids differ")` | `assert a == b, "ids differ"` |
| Retry a block until it passes, return its value | `eventually(\|\| { .. })` or `eventually(#{ timeout_ms: 30000, interval_ms: 500 }, \|\| { .. })` | `eventually(() => { .. }, { timeout_ms: 30000, interval_ms: 500 })`; `timeoutMs` and `intervalMs` are aliases | `apitest.eventually(fn, timeout=10.0, interval=None)` (seconds) |
| Fail the test | `fail("message")` | `throw new Error("message")` | `raise AssertionError("message")` |
| Check a status | `r.expect(status)` | `r.expect(status)` | `r.expect(status)` |

- `assert_eq` and `assertEq` compare both sides as JSON values: object members in any order, array elements in order. Numbers compare by value, so `1` and `1.0` are equal. In Rhai, as in the Gherkin steps, two integers compare exactly.
- `eventually` fails on an unknown option key.
- `eventually` retries while the block fails (throws, or a failing assertion or `expect`). The default limit is 10 s; attempts are 50 ms apart at first, growing by 1.5× up to 1 s, unless a fixed interval is given. When the time is up, the last error is reported with the number of attempts. When the test, fixture or hook times out, `sleep` and `eventually` stop within about 50 ms with a `stopped: this callback timed out` error instead of waiting on; in Python, `time.sleep` does not stop, so use `apitest.sleep`.
- Rhai `assert` takes a boolean. JavaScript `assert` takes any value and checks that it is truthy.
- `assert`, `assert_eq`, `assertEq` and `fail` are global functions provided by the frontend. Python uses its own `assert` statement.

### Test data

| Helper | Rhai | JavaScript | Python |
|---|---|---|---|
| Unique value `<prefix>-<run>-<n>` | `unique("user")` | `unique("user")` | `apitest.unique("user")` |
| Unique e-mail address on `example.test` | `unique_email("user")` | `uniqueEmail("user")` | `apitest.unique_email("user")` |
| Regex capture | `re_capture(text, "token=([\\w-]+)")` | not available (use `text.match(/token=([\w-]+)/)?.[1]`) | not available (use `re.search`) |
| Current time in UTC, `2026-12-08T14:30:00Z` | `now()` | not available (use `new Date().toISOString()`) | not available (use `datetime.now(timezone.utc)`) |
| Current date in UTC, `2026-12-08` | `today()` | not available (use `Date`) | not available (use `datetime`) |
| Date arithmetic | `date_add(today(), #{ days: 1 })` | not available (use `Date`) | not available (use `timedelta`) |

- `unique` values differ across runs, parallel tests and processes.
- `re_capture` returns the first capture group of the first match, or the whole match if the pattern has no group. Without a match it returns `()`. An invalid pattern is an error.
- `date_add` takes a date or a date-time as text and a map with any of `days`, `hours`, `minutes` and `seconds`. The amounts are whole numbers and may be negative. Another unit is an error. A date moved by whole days stays a date.
- These helpers use the clock of the runner. When a test needs the service's notion of now, read the `date` header of a response.

### Output

| Helper | Rhai | JavaScript | Python |
|---|---|---|---|
| Print to stderr | `print(value)`, shown with a `[rhai]` prefix | `console.log(...values)`, shown with a `[js]` prefix | `print(..)`, the normal Python function |
| Debug print | `debug(value)`, shown with a `[rhai debug <position>]` prefix | not available | not available |
| Secrets masked | Yes | Yes | No. Use `cx.log` for masked output. |

`console` has only `log` in JavaScript.

## Rust only so far

These helpers exist in the Rust API but not in the script frontends:

- Actors (`Actor`) with their own service, headers and credentials. Scripts can use the `as` and `service` request options instead.
- `rollback` and `undo`, which register the request that reverts a call. Scripts use `cx.defer`.
- Partial JSON matching: `expect_json`, `json_includes` and `assert_json!`.
- Typed body access by JSON pointer: `Response::get`, `Response::pointer` and `Response::json`.
- `Response::header`, the header lookup that ignores case.
- `links` and `link_containing`, which find `http(s)` links in a text, and `visit`, which fetches an absolute URL and follows redirects.

Helpers that exist in some script frontends only:

- `re_capture`, `now`, `today` and `date_add` are Rhai only. JavaScript and Python have their own regular expressions and dates.
- `fail` and `debug` are Rhai only.
- `cx.path`, `Response.json()` and running a suite from the script (`run`, `check`, `load`) are Python only.
- `r.operation` is missing in Python.
- The `serial` test option and the `before_all` / `after_all` hook names are missing in Python.

## Rhai notes

- `call` is a reserved word in Rhai. Contract calls are therefore `cx.op(contract, operation, opts)`. JavaScript and Python accept `cx.op` too, so a suite reads the same in all three.
- The file must end with its suite expression: `s` for one suite or `[a, b]` for several. Without it the load fails with ``a .rhai suite file must evaluate to a suite (end the script with `s`) or an array of suites``.
- Builder methods return nothing, so they cannot be chained.
- A closure passed to `cx.defer` receives its own `cx` argument: `cx.defer(|cx| { .. })`.
- A missing value reads as `()`, for example from `cx.get` or `re_capture`.
- `import "lib/auth" as auth;` resolves the path against the directory of the suite file. An import at the top of the file (one per line, with `as`) is also visible inside test and fixture closures.
- Load errors name the place in the file: `suites/billing.rhai:12:5: ..`.

## JavaScript notes

- A failing test's stack trace names the suite file and its lines; frames inside apitest are left out. Source given to `load_str` is named `inline.js`.

## Troubleshooting

- If a permission granted moments ago still answers 403, the service may cache authorization server-side. Wait out the cache or grant the permission before the run starts.
