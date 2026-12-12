#!/usr/bin/env bash
# Downloads the release archive, verifies its build provenance and unpacks it into DIR (on a
# cache miss), then puts DIR on PATH.
# In: VERSION, ARCHIVE, DIR, CACHE_HIT, GH_TOKEN (from resolve.sh and actions/cache).
set -euo pipefail

if [ "${CACHE_HIT:-}" != true ]; then
  tmp="$(mktemp -d)"
  gh release download "$VERSION" --repo sunsided/apitest --pattern "$ARCHIVE" --dir "$tmp"
  # Fails unless this repository's release workflow built the archive.
  gh attestation verify "$tmp/$ARCHIVE" --repo sunsided/apitest
  mkdir -p "$DIR"
  case "$ARCHIVE" in
    *.zip) 7z x -y -bd "-o$DIR" "$tmp/$ARCHIVE" > /dev/null ;; # the Windows runner has no unzip
    *) tar -xzf "$tmp/$ARCHIVE" -C "$DIR" ;;
  esac
  rm -rf "$tmp"
fi

echo "$DIR" >> "$GITHUB_PATH"
"$DIR/apitest" --version
