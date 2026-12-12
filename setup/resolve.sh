#!/usr/bin/env bash
# Picks the apitest release and the archive for this runner, and where the binaries go.
# In: APITEST_VERSION (input), ACTION_REF (github.action_ref), GH_TOKEN. Out: $GITHUB_OUTPUT.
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

{
  echo "version=$version"
  echo "target=$target"
  echo "archive=apitest-$version-$target.$ext"
  echo "cache=$RUNNER_TOOL_CACHE/apitest/$version/$target/archive"
  echo "dir=$RUNNER_TOOL_CACHE/apitest/$version/$target/bin"
} >> "$GITHUB_OUTPUT"
