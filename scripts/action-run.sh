#!/usr/bin/env bash
# The run step of the root action.yml: run the suites, write the Markdown report to the step
# summary (and optionally a PR comment), then exit with apitest's exit code.
# In: the action inputs as CARGO, FILES, ONLY, TAGS, VARS, ENV_FILES, ARGS, COMMENT; GH_TOKEN.
set -euo pipefail

out="$(mktemp -d "$RUNNER_TEMP/apitest.XXXXXX")"
md="$out/report.md"

# Appends FLAG (if any) plus one argument per non-blank line of VALUES to cmd.
add() {
  local flag="$1" line
  while IFS= read -r line; do
    line="${line#"${line%%[![:space:]]*}"}"
    line="${line%"${line##*[![:space:]]}"}"
    [ -z "$line" ] && continue
    if [ -n "$flag" ]; then cmd+=("$flag"); fi
    cmd+=("$line")
  done <<< "$2"
}

if [ "${CARGO:-false}" = true ]; then
  if [ -n "$FILES$ONLY$TAGS$VARS$ENV_FILES" ]; then
    echo "::error::apitest: files, only, tags, vars and env-files do not apply with cargo: true; pass cargo apitest flags in args"
    exit 2
  fi
  cmd=(cargo apitest run)
else
  cmd=(apitest run)
  add "" "$FILES"
  add --only "$ONLY"
  add --tags "$TAGS"
  add --var "$VARS"
  add --env-file "$ENV_FILES"
fi
cmd+=(--markdown "$md" --junit "$out/junit.xml" --json "$out/report.json" --html "$out/report.html")
add "" "$ARGS"

set +e
"${cmd[@]}"
code=$?
set -e

if [ ! -s "$md" ]; then
  # shellcheck disable=SC2016 # Markdown backticks, not an expansion
  printf '## apitest: error\n\n`%s` exited with code %s before writing a report; see the job log.\n' \
    "${cmd[*]:0:3}" "$code" > "$md"
fi
cat "$md" >> "$GITHUB_STEP_SUMMARY"

# Creates or updates the one PR comment that starts with the marker.
comment() {
  local pr fork marker body id
  pr="$(jq -r '.pull_request.number // empty' "$GITHUB_EVENT_PATH")"
  if [ -z "$pr" ]; then
    echo "::notice::apitest: not a pull request event, so no PR comment"
    return 0
  fi
  fork="$(jq -r '.pull_request.head.repo.full_name // empty' "$GITHUB_EVENT_PATH")"
  if [ "$GITHUB_EVENT_NAME" = pull_request_target ] && [ "$fork" != "$GITHUB_REPOSITORY" ]; then
    echo "::warning::apitest: no PR comment on pull_request_target from a fork: a write token must not act on fork code"
    return 0
  fi
  marker='<!-- apitest-action -->'
  body="$out/comment.md"
  # GitHub caps comment bodies at 65536 characters.
  { echo "$marker"; head -c 60000 "$md"; } > "$body"
  id="$(gh api --paginate "repos/$GITHUB_REPOSITORY/issues/$pr/comments" \
    --jq "[.[] | select(.body | startswith(\"$marker\"))][0].id // empty" | head -n 1)" || return 1
  if [ -n "$id" ]; then
    jq -Rs '{body: .}' "$body" | gh api -X PATCH "repos/$GITHUB_REPOSITORY/issues/comments/$id" --input - > /dev/null
  else
    jq -Rs '{body: .}' "$body" | gh api "repos/$GITHUB_REPOSITORY/issues/$pr/comments" --input - > /dev/null
  fi
}
if [ "${COMMENT:-false}" = true ]; then
  comment || echo "::warning::apitest: could not post the PR comment (does the job have pull-requests: write?)"
fi

{
  echo "exit-code=$code"
  echo "markdown=$md"
  echo "junit=$out/junit.xml"
  echo "json=$out/report.json"
  echo "html=$out/report.html"
} >> "$GITHUB_OUTPUT"
exit "$code"
