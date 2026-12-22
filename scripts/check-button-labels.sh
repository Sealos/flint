#!/usr/bin/env bash
# Button labels are Title Case, as menu and palette titles are (the registry test
# `names_are_unique_and_labels_consistent`): every word starts with a capital, except the small
# words to by in from of on the a with. Checked here: a literal `.label("...")` within the 14
# lines after a `Button::new(` (the same reach as the accessible-name check in
# scripts/check-click-actions.sh). A label that shows a state or a value rather than an action is
# not a button label to this rule: list it in scripts/button-label-exceptions.txt as
# `<file>: <label>` with a `#` comment saying why.
set -euo pipefail
cd "$(dirname "$0")/.."
EXC=scripts/button-label-exceptions.txt
fail=0
while IFS= read -r f; do
  case "$(basename "$f")" in *tests.rs) continue ;; esac
  out=$(awk -v file="$f" '
    BEGIN {
      split("to by in from of on the a with and", w, " ")
      for (i in w) small[w[i]] = 1
    }
    { line[NR] = $0 }
    END {
      for (i = 1; i <= NR; i++) {
        if (line[i] !~ /(Button::new|_button)\(/ || line[i] ~ /^[[:space:]]*\/\//) continue
        for (j = i; j <= i + 14 && j <= NR; j++) {
          if (j > i && line[j] ~ /(Button::new|_button)\(/) break
          if (line[j] ~ /^[[:space:]]*\/\//) continue
          s = line[j]
          if (!match(s, /\.label\("[^"]*"\)/)) continue
          label = substr(s, RSTART + 8, RLENGTH - 10)
          n = split(label, words, " ")
          for (k = 1; k <= n; k++) {
            first = substr(words[k], 1, 1)
            if (first ~ /[a-z]/ && !(words[k] in small)) {
              printf "%s\t%d\t%s\n", file, j, label
              break
            }
          }
        }
      }
    }' "$f")
  [ -z "$out" ] && continue
  while IFS=$'\t' read -r file lineno label; do
    if grep -qxF "$file: $label" <(sed 's/[[:space:]]*#.*$//; s/[[:space:]]*$//' "$EXC"); then continue; fi
    echo "error: $file:$lineno: button label \"$label\" is not Title Case (or list it in $EXC)"
    fail=1
  done <<<"$out"
done < <(find crates/flint-app/src/ui -name '*.rs' | sort)
exit $fail
