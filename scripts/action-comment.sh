#!/usr/bin/env bash
# PR comment of the root action.yml.
#   check: run before the suites (no token); fails on pull_request_target from a fork, where a
#          write token must not act on fork code.
#   post:  creates or updates the one comment by AUTHOR that starts with the marker, from the
#          Markdown report MD. Only this step gets GH_TOKEN; it runs no suite code.
set -euo pipefail

if [ "$GITHUB_EVENT_NAME" = pull_request_target ]; then
  head="$(jq -r '.pull_request.head.repo.full_name // empty' "$GITHUB_EVENT_PATH")"
  if [ "$head" != "$GITHUB_REPOSITORY" ]; then
    echo "::error::apitest: comment: true is refused on pull_request_target from a fork: a write token must not act on fork code"
    exit 1
  fi
fi
[ "$1" = check ] && exit 0

pr="$(jq -r '.pull_request.number // empty' "$GITHUB_EVENT_PATH")"
if [ -z "$pr" ]; then
  echo "::notice::apitest: not a pull request event, so no PR comment"
  exit 0
fi
if [ ! -s "${MD:-}" ]; then
  echo "::warning::apitest: no Markdown report to post"
  exit 0
fi

marker='<!-- apitest-action -->'
body="$(mktemp)"
# GitHub caps comment bodies at 65536 characters.
{ echo "$marker"; head -c 60000 "$MD"; } > "$body"
id="$(gh api --paginate "repos/$GITHUB_REPOSITORY/issues/$pr/comments" \
  | jq -rs --arg m "$marker" --arg a "$AUTHOR" \
    'add | map(select(.user.login == $a and (.body | startswith($m)))) | .[0].id // empty')"
if [ -n "$id" ]; then
  jq -Rs '{body: .}' "$body" | gh api -X PATCH "repos/$GITHUB_REPOSITORY/issues/comments/$id" --input - > /dev/null
else
  jq -Rs '{body: .}' "$body" | gh api "repos/$GITHUB_REPOSITORY/issues/$pr/comments" --input - > /dev/null
fi
