---
title: Crates and releases
applyTo: "**/Cargo.toml,release-plz.toml,.github/workflows/release-plz.yml,.github/workflows/publish-crates-io.yml,.github/workflows/release-binaries.yml,npm/**,crates/apitest-py/pyproject.toml,deny.toml"
summary: One shared version managed by release-plz, crate metadata, deny policy, trusted publishing for crates.io and npm.
---

# Crates and releases

- Versions are SemVer 2.0. Pre-releases (`-beta.1`) are fine, but build metadata (`+...`) is
  not.
- release-plz owns the version and `CHANGELOG.md`: its release PR bumps
  `[workspace.package] version` and the versions of the workspace path dependencies together,
  and every member uses `version.workspace = true`. Flag hand-edited versions or changelog
  entries in feature PRs.
- One shared version, one `vX.Y.Z` tag for the workspace (`release-plz.toml`: `git_only`,
  `git_tag_name` at the workspace level, `git_tag_enable` only on `apitest-cli`). release-plz
  only tags; `publish-crates-io.yml` and `release-binaries.yml` publish from the tag and fail
  when it differs from the Cargo version. Keep `publish = false` and
  `git_release_enable = false`, and keep `release_always = false`: otherwise every push to
  `main` could tag.
- In 0.x a breaking change is a minor bump (`custom_minor_increment_regex`). A
  `custom_major_increment_regex` is a bug before 1.0: it jumps to 1.0.0. The bump is computed
  from every commit subject on `main` since the last tag (squash titles, or each commit of a
  merged or rebased PR), so flag a breaking change whose subject would only give a patch bump.
- `npm/cli/package.json` follows the same version (`npm/scripts/set-version.mjs` from the tag
  at release time); `pyproject.toml` takes it from Cargo (`dynamic = ["version"]`).
- `apitest`, `apitest-macros` and `apitest-cli` publish to crates.io. They have
  `description`, `license`, `repository`, `readme`, `keywords` (at most 5) and `categories`
  (valid crates.io slugs), and inherit `rust-version`. `apitest-py` keeps `publish = false`.
- `apitest-cli` installs two binaries: `apitest`, and `cargo-apitest` (the `cargo apitest`
  subcommand, `required-features = ["tui"]`). The release archives ship both, each with its
  own SBOM and attestation; npm ships `apitest` only, since `cargo apitest` needs cargo.
  A crates.io install of `apitest-cli` includes the TUI and `cargo-apitest` through the
  default `tui` feature.
- Adding or renaming an npm platform touches `npm/cli/platforms.json`, the
  `optionalDependencies` in `npm/cli/package.json` and the target matrix in
  `release-binaries.yml` together.
- New dependencies must pass `cargo deny check`: allowed licenses, no advisories, no git or
  unknown-registry sources. Advisory ignores carry a reason.
- `rust-version` is a signal, not a contract. Raising it is allowed when a dependency or a
  feature benefits. It needs a minor release and a changelog note, never a patch release.
- Every PR description has a "what changed and why" section: release notes are generated
  from merged PRs.
