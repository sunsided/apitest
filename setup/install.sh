#!/usr/bin/env bash
# Picks the apitest release and the archive for this runner, downloads it, verifies its build
# provenance, unpacks it into a fresh directory and puts that on PATH. No cache: every run
# downloads and verifies.
# In: APITEST_VERSION (input), ACTION_REF (github.action_ref), GH_TOKEN. Out: version, path.
set -euo pipefail

version="${APITEST_VERSION:-}"
if [ -z "$version" ]; then
  # The action's own tag; a branch, a SHA or a local `uses: ./` falls back to the latest release.
  if [[ "${ACTION_REF:-}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+ ]]; then version="$ACTION_REF"; else version=latest; fi
fi
if [ "$version" = latest ]; then
  version="$(gh release view --repo sunsided/apitest --json tagName --jq .tagName)"
fi
case "$version" in v*) ;; *) version="v$version" ;; esac

# Static musl builds on Linux: they run regardless of the runner's glibc.
case "$RUNNER_OS/$RUNNER_ARCH" in
  Linux/X64) target=x86_64-unknown-linux-musl ;;
  Linux/ARM64) target=aarch64-unknown-linux-musl ;;
  macOS/X64) target=x86_64-apple-darwin ;;
  macOS/ARM64) target=aarch64-apple-darwin ;;
  Windows/X64) target=x86_64-pc-windows-msvc ;;
  *) echo "::error::apitest has no release binary for $RUNNER_OS/$RUNNER_ARCH"; exit 1 ;;
esac
ext=tar.gz
if [ "$RUNNER_OS" = Windows ]; then ext=zip; fi
archive="apitest-$version-$target.$ext"

dl="$(mktemp -d "$RUNNER_TEMP/apitest-dl.XXXXXX")"
dir="$(mktemp -d "$RUNNER_TEMP/apitest-bin.XXXXXX")"
gh release download "$version" --repo sunsided/apitest --pattern "$archive" --dir "$dl"
# Fails unless this repository's release workflow built the archive from this tag, on a
# GitHub-hosted runner.
gh attestation verify "$dl/$archive" --repo sunsided/apitest \
  --signer-workflow sunsided/apitest/.github/workflows/release-binaries.yml \
  --source-ref "refs/tags/$version" --deny-self-hosted-runners
case "$archive" in
  *.zip) 7z x -y -bd "-o$dir" "$dl/$archive" > /dev/null ;; # the Windows runner has no unzip
  *) tar -xzf "$dl/$archive" -C "$dir" ;;
esac
rm -rf "$dl"

echo "$dir" >> "$GITHUB_PATH"
"$dir/apitest" --version
{
  echo "version=$version"
  echo "path=$dir"
} >> "$GITHUB_OUTPUT"
