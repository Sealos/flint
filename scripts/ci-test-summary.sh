#!/usr/bin/env bash
# Prints a Markdown summary of a failed `cargo test` run: the failing tests and the start of
# each one's output, or the end of the log when no test failed (a build error, a timeout, a smoke
# set that ran too few tests). CI publishes it on the pull request's Artifacts tab.
#
# Usage: scripts/ci-test-summary.sh <title> <log>
set -euo pipefail
title=${1:?usage: $0 <title> <log>}
log=${2:?usage: $0 <title> <log>}
# Output lines shown per failing test, and in all, so one noisy failure cannot crowd out the
# others or fill the report.
per_test=60
total=400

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
  cat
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
  # which starts the list of names (a run whose failures printed nothing has only the list).
  # Each test's output starts with a `---- <name> stdout ----` line, always shown; the lines
  # after it are cut at $per_test, and at $total in all.
  details=$(awk -v per="$per_test" -v total="$total" '
    function note() { if (cut > 0) print "[" cut " more lines]"; cut = 0 }
    /^failures:$/ { section++; next }
    section != 1 { next }
    /^---- .* ----$/ { note(); print; n = 0; block = 1; next }
    !block { next }
    { if (n < per && shown < total) { print; n++; shown++ } else cut++ }
    END { note() }
  ' <<<"$clean")
  # Not by removing the spaces: with a long line, macOS's bash 3.2 did not finish that in an hour.
  if [[ $details == *[![:space:]]* ]]; then
    echo "Their output (at most $per_test lines each):"
    echo
    fence <<<"$details"
  fi
else
  echo "No test failed; the end of the log:"
  echo
  tail -n 60 <<<"$clean" | fence
fi
echo
