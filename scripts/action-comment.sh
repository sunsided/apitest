#!/usr/bin/env bash
# PR comment of the root action.yml.
#   check: runs before the suites (no token). Comments only on `pull_request`, where the token's
#          scope is the PR's own: pull_request_target, workflow_run and the rest are refused.
#   post:  creates or updates the one comment by AUTHOR that starts with the marker, from
#          REPORTS/report.md. Only this step gets GH_TOKEN; it runs no suite code.
set -euo pipefail

if [ "$GITHUB_EVENT_NAME" != pull_request ]; then
  echo "::error::apitest: comment: true works on pull_request events only, not $GITHUB_EVENT_NAME; for fork PRs, post from a workflow_run workflow (see the README)"
  exit 1
fi
[ "$1" = check ] && exit 0

# Do not pick up tools from a PATH changed by earlier steps of the job.
if [ "$RUNNER_OS" != Windows ]; then PATH=/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin; fi

md="$REPORTS/report.md"
# The suites ran as this user and could have swapped the report for a link to another file.
if [ -L "$REPORTS" ] || [ -L "$md" ] || [ ! -f "$md" ]; then
  echo "::warning::apitest: $md is missing or not a regular file, so no PR comment"
  exit 0
fi

pr="$(jq -r '.pull_request.number' "$GITHUB_EVENT_PATH")"
marker='<!-- apitest-action -->'
body="$(mktemp)"
# GitHub caps comment bodies at 65536 characters.
{ echo "$marker"; head -c 60000 "$md"; } | jq -Rs '{body: .}' > "$body"
id="$(gh api --paginate "repos/$GITHUB_REPOSITORY/issues/$pr/comments" \
  | jq -rs --arg m "$marker" --arg a "$AUTHOR" \
    'add | map(select(.user.login == $a and (.body | startswith($m)))) | .[0].id // empty')"
if [ -n "$id" ]; then
  gh api -X PATCH "repos/$GITHUB_REPOSITORY/issues/comments/$id" --input "$body" > /dev/null
else
  gh api "repos/$GITHUB_REPOSITORY/issues/$pr/comments" --input "$body" > /dev/null
fi
