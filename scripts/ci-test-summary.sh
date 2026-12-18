#!/usr/bin/env bash
# Prints a Markdown summary of a failed `cargo test` run: the failing tests and the start of
# their output, or the end of the log when no test failed (a build error, a timeout, a smoke set
# that ran too few tests). CI publishes it on the pull request's Artifacts tab.
#
# Usage: scripts/ci-test-summary.sh <title> <log>
set -euo pipefail
title=${1:?usage: $0 <title> <log>}
log=${2:?usage: $0 <title> <log>}
# Lines of output shown per section, so one noisy failure cannot fill the report.
max_lines=200

echo "## $title"
echo
if [ ! -s "$log" ]; then
  echo "No test output: the job failed before its tests ran. See the run log."
  echo
  exit 0
fi

# Without colour codes, and with any line that could close the fence below indented past the
# three spaces a closing fence may have.
clean=$(sed -E $'s/\x1b\\[[0-9;]*[A-Za-z]//g; s/^ {0,3}~~~/    ~~~/' "$log")

failed=$(awk '/^test .* \.\.\. FAILED$/ { print $2 }' <<<"$clean" | sort -u)
fence() {
  echo '~~~text'
  head -n "$max_lines"
  echo '~~~'
}

if [ -n "$failed" ]; then
  echo "Failed tests:"
  echo
  while IFS= read -r name; do
    printf -- "- \`%s\`\n" "$name"
  done <<<"$failed"
  echo
  # libtest prints each failure's output between the first `failures:` line and the second,
  # which starts the list of names.
  details=$(awk '
    /^failures:$/ { section++; next }
    section == 1 { print }
  ' <<<"$clean")
  lines=$(wc -l <<<"$details" | tr -d ' ')
  if [ "$lines" -gt "$max_lines" ]; then
    echo "Their output (the first $max_lines of $lines lines):"
  else
    echo "Their output:"
  fi
  echo
  fence <<<"$details"
else
  echo "No test failed; the end of the log:"
  echo
  tail -n 60 <<<"$clean" | fence
fi
echo
