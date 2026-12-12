#!/usr/bin/env bash
# Downloads the release archive into CACHE unless actions/cache restored it, verifies its build
# provenance on every run (a restored cache entry is not trusted either), unpacks it into a fresh
# DIR and puts DIR on PATH.
# In: VERSION, ARCHIVE, CACHE, DIR (from resolve.sh), GH_TOKEN.
set -euo pipefail

if [ ! -f "$CACHE/$ARCHIVE" ]; then
  mkdir -p "$CACHE"
  gh release download "$VERSION" --repo sunsided/apitest --pattern "$ARCHIVE" --dir "$CACHE"
fi
# Fails unless this repository's release workflow built the archive from this tag, on a
# GitHub-hosted runner.
gh attestation verify "$CACHE/$ARCHIVE" --repo sunsided/apitest \
  --signer-workflow sunsided/apitest/.github/workflows/release-binaries.yml \
  --source-ref "refs/tags/$VERSION" --deny-self-hosted-runners

rm -rf "$DIR"
mkdir -p "$DIR"
case "$ARCHIVE" in
  *.zip) 7z x -y -bd "-o$DIR" "$CACHE/$ARCHIVE" > /dev/null ;; # the Windows runner has no unzip
  *) tar -xzf "$CACHE/$ARCHIVE" -C "$DIR" ;;
esac

echo "$DIR" >> "$GITHUB_PATH"
"$DIR/apitest" --version
