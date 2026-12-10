---
title: Contracts and drift
applyTo: "crates/apitest/src/contract.rs,crates/apitest/src/contract/**,crates/apitest/src/runner/drift.rs,crates/apitest/src/runner/lock.rs,crates/apitest-cli/src/drift.rs,crates/apitest/src/http.rs,crates/apitest/src/runner.rs,crates/apitest/schemas/**,demo/specs/**"
summary: OpenAPI loading treats specs as untrusted, drift is judged from the client's side, the lockfile records only the used surface.
---

# Contracts and drift

- Specs come from the network (`live_spec`) and are untrusted. Loading must not panic or
  recurse without bound (`$ref` inlining is depth-limited); the `spec_from_bytes` and
  `drift_diff` fuzz targets cover this. A change to loading or diffing runs them
  (`task fuzz:smoke`).
- Drift is judged from the client's side: a request must still be accepted by the live spec,
  and a response must not produce anything the client does not expect. A change that flips
  a severity (`Info`/`Warning`/`Breaking`) needs a test that shows the case.
- With a lockfile, only operations and fields the suites used are compared. Without one, all
  pinned operations are. Do not widen the used-surface diff silently.
- The lockfile is written once per run, and only after a passed run
  (`runner::update_lockfile`). A partial run (`--only`, `--tags`, named suite files, a filtered
  or nextest harness run) merges into the recorded usage even after a hash change; only a
  passed full run starts it over. Every frontend goes through that function.
- A spec never drifts from itself (property test and fuzz assertion). Keep it that way.
- Lockfile and config formats change only together with their NOVA schemas in
  `crates/apitest/schemas/` and a schema version bump.
