# Contributing to apitest

Thanks for helping out. This file explains how the repository is set up and what a change
needs before it can be merged.

## Setup

1. Install Rust via [rustup](https://rustup.rs/). The MSRV is declared in `Cargo.toml`
   (`rust-version`); development happens on current stable.
2. Install [Task](https://taskfile.dev/installation/). All commands below go through it. Run
   `task` to list them.
3. Optional tools: the tasks tell you when one is missing.
   - [cargo-nextest](https://nexte.st/) for faster tests (and the cross-process lock tests);
   - [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) and
     [cargo-hack](https://github.com/taiki-e/cargo-hack);
   - [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov) for coverage;
   - [typos](https://github.com/crate-ci/typos);
   - [actionlint](https://github.com/rhysd/actionlint) and [zizmor](https://docs.zizmor.sh/);
   - nightly Rust plus [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) for fuzzing;
   - Node.js for the npm package (`task npm:check`, `task npm:smoke`) and Python 3.10+ for the
     bindings (`task py:test`).
4. Install the git hooks with [prek](https://prek.j178.dev/) (`prek install`), or with
   `pre-commit install`. Fast checks run on commit; clippy and tests run on push.

## Everyday commands

| Command | What it does |
|---|---|
| `task test` | Tests (nextest if installed) and doctests |
| `task test:prop` | Tests with 10,000 proptest cases |
| `task lint` | clippy (pedantic), separator ban, README link check, typos, review index, workflow lints |
| `task fmt` | Format the code |
| `task doc` | Build the docs, private items included, with warnings as errors |
| `task ci` | Everything CI runs. Run it before you open a PR |
| `task py:test` | Build the Python extension with maturin and run pytest |
| `task npm:smoke` | Pack the npm packages for this machine and run the CLI through them |
| `task fuzz:smoke` | Run every fuzz target briefly (needs nightly) |
| `task clean` | Remove build output (fuzz corpora and crash artifacts are kept) |

## Code style

- Every item has a doc comment, private items included.
- No `mod.rs`: use `foo.rs` plus `foo/`.
- No `// ----` separator comments. Split the file into modules instead.
- Keep functions small, and extract helpers with descriptive names.
- `clippy::pedantic` must pass. If a lint is wrong in one place, use
  `#[expect(lint, reason = "...")]` on that item. Never `#[allow]`.
- Unsafe code is forbidden (`#![forbid(unsafe_code)]` in every crate).
- README and doc links use absolute URLs (crates.io and npm render READMEs outside GitHub).

Review rules by area are listed in
[docs/review/README.md](https://github.com/sunsided/apitest/blob/main/docs/review/README.md).

## Branches

This repository uses **GitHub Flow**:

- `main` is always releasable.
- Work happens on `feature/<topic>` branches. Bug fixes are feature branches too.
- Open a PR into `main`.

No other prefixes (`fix/`, `chore/`, `deps/`, ...). `task lint:branch`, the pre-push hook and
CI check the branch name. Dependabot's `dependabot/*` branches are the only exception.
Copilot's `copilot/*` branches are renamed to `feature/*` before anyone works on them.

## Commits and pull requests

- Commit subjects use the **imperative mood**, like Git itself: "Add parser for pair lists",
  "Fix overflow in tile index". Do not write "Added ...", "Adds ..." or `feat: ...`.
- Keep the subject to 72 characters or fewer, capitalized, with no trailing period. Then add
  a blank line and a body that explains *why*. The `commit-msg` hook checks the subject.
- Every PR description says what changed and why: release notes are generated from merged
  PRs. Mark incompatible changes as **Breaking**.
- PRs are merged with a merge commit, squashed using the PR title and description, or
  rebased. Write the title, the description and the commit subjects with care: the release
  bump and `CHANGELOG.md` come from the subjects that land on `main`. Head branches are deleted
  after the merge.
- Keep PRs focused. CI must be green.
- Do not bump versions or edit `CHANGELOG.md` by hand. The release PR does both (see below).

## Releases

Versions follow [Semantic Versioning 2.0](https://semver.org/spec/v2.0.0.html), as Cargo
implements it (in `0.x`, a minor bump is breaking). All crates, the npm packages and the
Python package share one version.

Releases are prepared by [release-plz](https://release-plz.dev/) (`release-plz.toml`,
`.github/workflows/release-plz.yml`):

1. Every push to `main` opens or updates the release PR (titled "Release vX.Y.Z", on a
   `release/plz-*` branch). It bumps `[workspace.package] version` and the workspace path
   dependencies, and adds the new section to the root `CHANGELOG.md`.
   - The bump comes from the commit subjects. In `0.x`, subjects starting with Break, Change,
     Rename, Replace, Remove, Drop or Delete, or a `BREAKING CHANGE:` line, give a minor bump;
     everything else gives a patch bump. API breaks are not detected automatically (no
     cargo-semver-checks): start the subject of a breaking commit with one of those verbs, or
     add a `BREAKING CHANGE:` line to its message.
   - Review the changelog and the version in the PR, and edit them there if needed. A missed
     breaking change: raise `[workspace.package] version` and the two path dependency versions
     in `Cargo.toml` on the release branch; release-plz tags whatever version the merged PR
     carries. Do this right before merging, since a new push to `main` regenerates the PR.
2. To release, merge the release PR. release-plz then creates the `vX.Y.Z` tag on it (one tag
   for the whole workspace). It does not publish and does not create the GitHub Release.
3. The tag triggers:
   - `publish-crates-io.yml`: checks that the tag equals the workspace version, verifies the
     tagged commit and publishes `apitest-macros`, `apitest` and `apitest-cli` to crates.io via
     trusted publishing, from the protected `crates-io` environment;
   - `release-binaries.yml`: checks the tag the same way, builds auditable binaries for Linux
     (glibc and musl), macOS and Windows with SBOMs and attestations, creates the GitHub
     Release with generated notes, and publishes `@sunsided/apitest` and its platform packages
     to npm via trusted publishing, from the protected `npm` environment. The npm version is
     set from the same tag.

A failed publish leaves the tag in place, and release-plz treats a tagged version as released.
Fix the cause and re-run the failed job; do not delete and recreate the tag.

Trusted publishing only works for packages that already exist, so the first release of a new
crate or npm package is published by hand, from the tag:

- crates.io: `cargo publish --workspace --locked` on the tagged commit publishes
  `apitest-macros`, `apitest` and `apitest-cli` in dependency order. Then add a trusted
  publisher for each (workflow `publish-crates-io.yml`, environment `crates-io`). The
  workflow skips versions that are already on crates.io, so re-running it afterwards is safe.
- npm: the launcher `@sunsided/apitest` and the seven platform packages
  `@sunsided/apitest-<platform>` (`npm/cli/platforms.json`). Build them from the archives on
  the GitHub Release the same way the `npm` job does, and publish them by hand with
  `--access public`, platform packages first. Then add a trusted publisher for each (workflow
  `release-binaries.yml`, environment `npm`). The npm job does not skip published versions:
  do not re-run it for a version published by hand.

Verify a downloaded binary with `gh attestation verify <archive-or-binary> --repo sunsided/apitest`.

## License

By contributing, you agree that your contributions are licensed under EUPL-1.2 OR MIT OR
Apache-2.0, the same terms as the project. See the License section of the README.
