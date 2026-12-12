#!/usr/bin/env bash
# The run step of the root action.yml: run the suites, write the Markdown report to the step
# summary, then exit with apitest's exit code. Gets no token: suite code runs here.
# In: REPORTS (report directory), the action inputs as CARGO, FILES, ONLY, TAGS, VARS,
# ENV_FILES, ARGS.
set -euo pipefail

out="$REPORTS"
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
# Hygiene, not isolation: code on the runner can still reach the runner's files.
env -u GITHUB_ENV -u GITHUB_PATH -u GITHUB_OUTPUT -u GITHUB_STATE "${cmd[@]}"
code=$?
set -e

if [ ! -s "$md" ]; then
  # shellcheck disable=SC2016 # Markdown backticks, not an expansion
  printf '## apitest: error\n\n`%s` exited with code %s before writing a report; see the job log.\n' \
    "${cmd[*]:0:3}" "$code" > "$md"
fi
cat "$md" >> "$GITHUB_STEP_SUMMARY"

echo "exit-code=$code" >> "$GITHUB_OUTPUT"
exit "$code"
