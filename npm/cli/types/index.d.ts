// Ambient declarations for apitest JavaScript suites.
//
// Suites run inside apitest's embedded QuickJS runtime, NOT in Node.js: there is no
// `require`, no `import` of npm packages and no Node built-ins. All calls are
// synchronous (like k6): `cx.http(...)` blocks and returns the response.
//
// Enable in a suite file:
//   // @ts-check
//   /// <reference types="@sunsided/apitest" />
// or with a jsconfig.json: { "compilerOptions": { "checkJs": true, "lib": ["es2023"], "types": ["@sunsided/apitest"] } }

declare namespace apitest {
  /** Lifetime of a fixture value. */
  type Scope = "run" | "suite" | "vu" | "test";

  type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

  /** Request options shared by `cx.http` and `cx.call`. */
  interface RequestOpts {
    /** Values for `{placeholders}` in the path template. */
    path?: Record<string, string | number>;
    query?: Record<string, string | number | boolean>;
    headers?: Record<string, string>;
    /** JSON body (validated against the pinned spec for contract calls). */
    json?: unknown;
    /** `application/x-www-form-urlencoded` body. */
    form?: Record<string, string | number | boolean>;
    /** Raw body. */
    body?: string;
    /** Shorthand for `Authorization: Bearer <token>`. */
    bearer?: string;
    /** Credentials for this request. */
    auth?: Auth;
    /** Send as a named actor from apitest.nova (`actors:`): its service, headers and auth. */
    as?: string;
    /** Named service for raw requests (`services:` in apitest.nova). */
    service?: string;
    /** `false` suppresses trace headers, `true` forces them. */
    trace?: boolean;
  }

  type Auth =
    | { type: "none" }
    | { type: "bearer"; token: string }
    | { type: "basic"; username: string; password: string }
    | { type: "header"; name: string; value: string }
    | { type: "login"; service?: string; username: string; password: string }
    | {
        type: "client_credentials";
        token_url: string;
        client_id: string;
        client_secret: string;
        scope?: string;
        audience?: string;
        basic_auth?: boolean;
      };

  interface TraceContext {
    /** 32 lowercase hex digits. */
    trace_id: string;
    sampled: boolean;
    tracestate: string | null;
    parent_span_id: string | null;
  }

  interface SpanContext {
    trace_id: string;
    /** 16 lowercase hex digits, new for every request. */
    span_id: string;
    sampled: boolean;
  }

  /** The request as it was sent (after defaults, auth and trace headers). */
  interface SentRequest {
    method: string;
    url: string;
    headers: Record<string, string>;
    /** The query string as sent, without the `?`; absent without one. */
    query?: string;
  }

  interface Response<T = any> {
    status: number;
    headers: Record<string, string>;
    /** Parsed JSON body, the text if it was not JSON, `null` if empty. */
    body: T;
    text: string;
    /** The body exactly as received. Not enumerable, so `JSON.stringify` leaves it out. */
    readonly bytes: Uint8Array;
    elapsed_ms: number;
    /** `contract:operationId` for contract calls, otherwise `null`. */
    operation: string | null;
    /** What was sent: method, URL and all headers (traceparent, User-Agent, ...). */
    request: SentRequest;
    /** The span this request was sent as; `null` if tracing was off for it. */
    trace: SpanContext | null;
    /**
     * Throws unless the status matches; returns the response for chaining.
     * `message` leads the error: `"<message>: expected status 401, got 200: <body>"`.
     */
    expect(status: number, message?: string): Response<T>;
    /**
     * Recomputes `Content-Digest` / `Repr-Digest` (RFC 9530), `Digest` and `Content-MD5` over `bytes`;
     * throws on a mismatch or when the response carries no digest with a known algorithm.
     */
    verifyDigest(): void;
    /**
     * Verifies the HTTP message signatures (RFC 9421) with the key each `keyid` names in the run's
     * `signing_keys`, or else by `kid` in the JSON Web Key Sets of `signing_jwks` (fetched once per
     * run, on first use; this call waits for the fetch). Throws with the reason (no key source
     * configured, an unknown `keyid`, a JWKS that cannot be fetched, ...), or with the signature
     * base an invalid signature was checked over.
     */
    verifySignature(): void;
  }

  /** The context passed to fixtures, hooks, tests and cleanups. */
  interface Ctx {
    /** A fixture or value from this scope or a parent scope (`null` if missing). */
    get<T = any>(key: string): T;
    /** Stores a JSON-serializable value in the current scope. */
    set(key: string, value: unknown): void;
    /** A variable (`--var`, the environment, `.env` files, then `vars:`); throws if missing and no default is given. */
    env(key: string, defaultValue?: string): string;
    /** With a `null` default, an unset variable gives `null`. */
    env(key: string, defaultValue: null): string | null;
    /** Default header for every request from this scope and its children that goes to a configured service or the base URL. Requests to other hosts do not carry it. */
    header(name: string, value: string | number): void;
    log(...args: unknown[]): void;
    /** Virtual-user index (0 in functional runs). */
    vu(): number;
    /** The current test's trace (W3C trace id etc.). */
    trace(): TraceContext;
    /** `Authorization: Bearer <token>` for the rest of this scope. */
    bearer(token: string): void;
    /** HTTP Basic auth for the rest of this scope. */
    basic(username: string, password: string): void;
    /**
     * The current TOTP code (RFC 6238) for a base32 secret, as a string with leading zeros.
     * Defaults: 6 digits, 30 s period, SHA1, now. The secret is masked in the run's output.
     */
    totp(secret: string, opts?: { digits?: number; period?: number; algorithm?: "SHA1" | "SHA256" | "SHA512"; time?: number }): string;
    /** The current TOTP code for an `otpauth://totp/…?secret=…` enrollment URI. */
    totpUri(uri: string): string;
    /** Waits until a person continues (tests marked `interactive`). Throws when they fail, skip or abort (which also cancels the run), or without an answer within `timeoutMs`. */
    pause(message: string, opts?: { timeoutMs?: number; timeout_ms?: number }): void;
    /** Asks a person a yes/no question; no throws with their note. */
    confirm(question: string, opts?: { timeoutMs?: number; timeout_ms?: number }): void;
    /** Asks a person `question` and returns the text they typed (recorded, redacted). At the terminal an empty line shows the keys to skip, fail or abort; throws like `pause`. */
    ask(question: string, opts?: { timeoutMs?: number; timeout_ms?: number }): string;
    /** Like `ask`, read without echo. The answer is masked as a secret and recorded only as "provided"; a value under 4 characters is not masked where the test itself writes it. */
    askSecret(question: string, opts?: { timeoutMs?: number; timeout_ms?: number }): string;
    /** Runs `fn` as a named step: logged, timed and listed in the report, inside the step that runs it. Returns what `fn` returns; throws `step '<name>' failed: …` with the error as `cause`. */
    step<T>(name: string, fn: () => T): T;
    /** Like `step`, but when `fn` throws in a run that asks, a person can run it again (as `<name> (attempt n)`), fail it with a note, skip the test or abort the run. In other runs it is `step`. As at `pause`, fail, skip and abort throw a plain `Error` whose message holds the verdict and the step's error; skip and abort end the test that way even if caught. */
    stepRetry<T>(name: string, fn: () => T): T;
    /** Any credentials for the rest of this scope. */
    auth(auth: Auth): void;
    /** Raw request. Relative paths are resolved against the base URL. */
    http<T = any>(method: string, path: string, opts?: RequestOpts): Response<T>;
    /** Contract call by operationId; request and response are validated against the pinned spec. */
    call<T = any>(contract: string, operationId: string, opts?: RequestOpts): Response<T>;
    /** Alias of `call` (the Rhai frontend's name). */
    op<T = any>(contract: string, operationId: string, opts?: RequestOpts): Response<T>;
    /** Runs `fn` when the current scope ends (LIFO), even if the test failed. */
    defer(fn: (cx: Ctx) => unknown): void;
    /** Blocks the script for `ms` milliseconds; the same as the global `sleep`. */
    sleep(ms: number): void;
  }

  interface ContractOpts {
    /** URL of the service's current spec, or a reference resolved against the service's base URL like a link: `/openapi.json` is relative to its origin, `openapi.json` to its path. */
    liveSpec?: string;
    /** Service the contract's operations are sent to. Default: the service named like the contract if one is configured, else the base URL. */
    service?: string;
    /** `tolerant` (default): additive changes are fine. `strict`: any change to the used surface is breaking. */
    mode?: "tolerant" | "strict";
  }

  interface TestOpts {
    /** Run concurrently with other parallel tests. Default: serial (runs alone). */
    parallel?: boolean;
    serial?: boolean;
    /** Named locks; parallel tests sharing one never overlap. */
    resources?: string | string[];
    timeoutMs?: number;
    timeout_ms?: number;
    tags?: string[];
    /** Needs a person: the run's interactive policy runs, skips or fails it. Cannot be combined with `parallel`. */
    interactive?: boolean;
    /** Runs before the body, inside the test scope. */
    setup?: (cx: Ctx) => unknown;
    /** Runs after the body, even if it failed. */
    teardown?: (cx: Ctx) => unknown;
  }

  type Callback = (cx: Ctx) => unknown;

  interface SuiteBuilder {
    /** Variables the suite needs; while one is missing or empty, the suite is skipped with the project's hint. */
    requires(vars: string[]): SuiteBuilder;
    contract(name: string, specPath: string, opts?: ContractOpts): SuiteBuilder;
    /** The setup's return value becomes `cx.get(name)`; `teardown` runs when the scope ends. */
    fixture<T>(name: string, scope: Scope, setup: (cx: Ctx) => T, teardown?: Callback): SuiteBuilder;
    test(name: string, body: Callback): SuiteBuilder;
    test(name: string, opts: TestOpts, body: Callback): SuiteBuilder;
    /** Suite setup (alias of `beforeAll`). */
    setup(fn: Callback): SuiteBuilder;
    /** Suite teardown (alias of `afterAll`); always runs. */
    teardown(fn: Callback): SuiteBuilder;
    beforeAll(fn: Callback): SuiteBuilder;
    afterAll(fn: Callback): SuiteBuilder;
    beforeEach(fn: Callback): SuiteBuilder;
    afterEach(fn: Callback): SuiteBuilder;
  }
}

/** Declares a suite. A file may declare several. */
declare function suite(name: string): apitest.SuiteBuilder;
/** Blocks the script for `ms` milliseconds. */
declare function sleep(ms: number): void;
/**
 * Calls `fn` until it returns without throwing and passes its value on. By default it tries for 10 s
 * and waits 50 ms, growing by 1.5× up to 1 s, between attempts; `intervalMs` waits a fixed time instead.
 * When the time is up it throws the last error (as `cause`) with the number of attempts.
 */
declare function eventually<T>(fn: () => T, opts?: { timeoutMs?: number; timeout_ms?: number; intervalMs?: number; interval_ms?: number }): T;
declare function assert(condition: unknown, message?: string): asserts condition;
/** A value unique across this run and concurrent runs: `"<prefix>-<run>-<n>"`. */
declare function unique(prefix: string): string;
/** A unique e-mail address on the reserved `.test` TLD: `"<prefix>-<run>-<n>@example.test"`. */
declare function uniqueEmail(prefix: string): string;
/** Hash algorithm names, in any case, with or without the dash. */
type HashAlgorithm = "md5" | "sha-1" | "sha-256" | "sha-512" | (string & {});
/** The hash of `data` (a string is hashed as UTF-8). There is no default algorithm. */
declare function hash(alg: HashAlgorithm, data: string | Uint8Array): Uint8Array;
/** The HMAC of `data` under `key` (strings as UTF-8). A text key is masked in logs and reports. */
declare function hmac(alg: HashAlgorithm, key: string | Uint8Array, data: string | Uint8Array): Uint8Array;
/** Lowercase hex of the bytes (a string as UTF-8). */
declare function hex(bytes: string | Uint8Array): string;
/** Base64 with padding of the bytes (a string as UTF-8), the form digest headers use. */
declare function base64(bytes: string | Uint8Array): string;
/** Base64url without padding of the bytes (a string as UTF-8), the form JWS and JWT parts use. */
declare function base64url(bytes: string | Uint8Array): string;
/** Signature algorithm names, as `signing_keys:` names them, in any case. */
type SignatureAlgorithm = "ml-dsa-44" | "ml-dsa-65" | "ml-dsa-87" | "ed25519" | "ecdsa-p256-sha256" | "ecdsa-p384-sha384" | "rsa-pss-sha512" | "rsa-v1_5-sha256" | (string & {});
/**
 * The signature of `data` (a string as UTF-8) under a private key. A string key is a PEM or base64
 * PKCS#8 key, or for ML-DSA the base64 32-byte seed, and is masked in logs and reports; a
 * `Uint8Array` key is PKCS#8 DER or the raw seed. ECDSA signatures are fixed-length `r || s`.
 */
declare function sign(alg: SignatureAlgorithm, key: string | Uint8Array, data: string | Uint8Array): Uint8Array;
/**
 * Whether `signature` is valid for `data` (a string as UTF-8). A string key is a PEM or base64
 * public key, or for `hmac-sha256` the secret as UTF-8 (then masked); a string signature is base64
 * or base64url, as in a JWS. `Uint8Array`s are taken as they are.
 */
declare function verify(alg: SignatureAlgorithm | "hmac-sha256", key: string | Uint8Array, data: string | Uint8Array, signature: string | Uint8Array): boolean;
/** Deep equality of the JSON values: object members in any order, array elements in order. */
declare function assertEq(actual: unknown, expected: unknown, message?: string): void;

// Same shape as lib.dom / @types/node, so these declarations merge instead of clashing.
interface Console {
  log(...data: any[]): void;
}
declare var console: Console;
