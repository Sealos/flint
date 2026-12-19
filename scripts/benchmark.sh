#!/usr/bin/env bash
# Runs the UP-26 load test on the fake API server at each pod count (default 1000, 5000 and
# 10000), then a burst of 200 deletes, then a soak with a log tab following, and writes the
# numbers with the machine and commit they came from:
#
#   scripts/benchmark.sh [--profile debug|optimized|release] [--pods 1000,5000,10000]
#                        [--soak-minutes 30] [output.json]
#
#   --pods           pod counts, comma separated; each is a separate run of the app (default
#                    1000,5000,10000; with --profile release only 10000)
#   --soak-minutes   how long a log tab follows after the burst (default 30, 0 skips the soak);
#                    the soak adds that long to every pod count. With --profile release: how long
#                    the Pods list stays open (default 10, at least 1)
#
# The method is in docs/BENCHMARK.md. This reuses the nightly test (`macos-load` in
# .github/workflows/memory.yml) rather than a second harness.
#
#   debug       the build CI uses (target/debug).
#   optimized   the same code with opt-level 3 and no debug info, in its own target directory
#               (target/benchmark). The automation channel the test needs refuses --release, so
#               this is the closest build to a shipped one it can drive; debug assertions stay on.
#   release     the release build, without the automation channel: `cargo build --release`, checked
#               with check-no-automation.sh. Nothing drives it, so there is no burst and no log
#               tab: it opens the Pods list at startup and its memory is read from outside.
#
# Only the fake API server is used. KUBECONFIG must be unset, /dev/null or the dev kind config
# (.dev/kubeconfig); anything else (a real cluster's config, a list of files) fails at once. The
# script then sets KUBECONFIG=/dev/null itself: even the kind config is never read. macOS only
# (the test opens a window).
set -euo pipefail

profile=optimized
# Unset until given: the defaults depend on the profile, and an empty value is refused below.
unset pods soak_minutes
out=
caller=$PWD
while [ $# -gt 0 ]; do
  case $1 in
    --profile) profile=${2:-}; shift 2 ;;
    --pods) pods=${2:-}; shift 2 ;;
    --soak-minutes) soak_minutes=${2:-}; shift 2 ;;
    -h | --help) sed -n '2,29p' "$0"; exit 0 ;;
    *) out=$1; shift ;;
  esac
done
case $profile in
  debug | optimized) pods=${pods-1000,5000,10000} soak_minutes=${soak_minutes-30} ;;
  release) pods=${pods-10000} soak_minutes=${soak_minutes-10} ;;
  *) echo "error: --profile is debug, optimized or release" >&2; exit 2 ;;
esac

# Fail before anything is built if KUBECONFIG could reach a real cluster: it must be unset,
# /dev/null or the dev kind config, named as one file (a relative path is the caller's).
if [ -n "${KUBECONFIG:-}" ] && [ "$KUBECONFIG" != /dev/null ]; then
  case $KUBECONFIG in
    *:*) echo "error: KUBECONFIG is a list ($KUBECONFIG); it must be one file: unset, /dev/null or .dev/kubeconfig." >&2; exit 1 ;;
  esac
  case $KUBECONFIG in /*) kubeconfig_path=$KUBECONFIG ;; *) kubeconfig_path=$caller/$KUBECONFIG ;; esac
  if [ ! -f "$kubeconfig_path" ] || [ "$(basename "$kubeconfig_path")" != kubeconfig ] ||
    [ "$(basename "$(dirname "$kubeconfig_path")")" != .dev ]; then
    echo "error: KUBECONFIG is $KUBECONFIG; it must be unset, /dev/null or the dev kind config (.dev/kubeconfig)." >&2
    exit 1
  fi
fi
# Base 10 always: a leading zero is not octal. The values are checked as numbers, not by length.
case $soak_minutes in '' | *[!0-9]*) echo "error: --soak-minutes is a whole number" >&2; exit 2 ;; esac
soak_minutes=$((10#$soak_minutes))
if [ "$profile" = release ] && [ "$soak_minutes" -lt 1 ]; then
  echo "error: --profile release needs --soak-minutes of 1 or more" >&2
  exit 2
fi
case $pods in '' | *[!0-9,]* | ,* | *,, | *,) echo "error: --pods is a comma separated list of counts" >&2; exit 2 ;; esac
IFS=, read -r -a requested <<<"$pods"
counts=()
for n in "${requested[@]}"; do
  n=$((10#$n))
  if [ "$n" -lt 1000 ]; then
    echo "error: each pod count must be 1000 or more (got $n)" >&2
    exit 2
  fi
  counts+=("$n")
done
export KUBECONFIG=/dev/null
if [ "$(uname -s)" != Darwin ]; then
  echo "error: the app test needs macOS and a GUI session" >&2
  exit 1
fi

# A relative output path is the caller's, not the repository's.
case $out in '' | /*) ;; *) out=$caller/$out ;; esac

repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"
commit=$(git rev-parse HEAD)
dirty=false
[ -n "$(git status --porcelain --untracked-files=no)" ] && dirty=true

# What is built, and the test that measures it.
build=(--features automation)
load_test=load::up_26_large_list_stays_responsive
cargo_profile=$(jq -nc --arg opt_level "${CARGO_PROFILE_DEV_OPT_LEVEL:-0}" \
  --arg debug_info "${CARGO_PROFILE_DEV_DEBUG:-2}" \
  '{name: "dev", opt_level: $opt_level, debug_info: $debug_info, debug_assertions: true,
    features: ["automation"]}')
case $profile in
  optimized)
    export CARGO_TARGET_DIR="$repo/target/benchmark"
    export CARGO_PROFILE_DEV_OPT_LEVEL=3
    export CARGO_PROFILE_DEV_DEBUG=0
    cargo_profile=$(jq -c '.opt_level = "3" | .debug_info = "0"' <<<"$cargo_profile")
    ;;
  release)
    # Never with a feature: the app refuses to compile the automation channel with --release.
    build=(--release)
    load_test=release_memory::release_build_with_a_large_list
    cargo_profile='{"name":"release","debug_assertions":false,"features":[]}'
    ;;
esac

# The executable cargo reports, as crates/flint-e2e/src/binaries.rs does: a configured target
# directory or build target changes where it lands, so no path is assumed.
messages=$(cargo build -p flint-app "${build[@]}" --bin flint --locked \
  --message-format=json-render-diagnostics)
app_bin=$(printf '%s\n' "$messages" | jq -rR 'fromjson? | select(.reason == "compiler-artifact"
  and .target.name == "flint" and .executable != null) | .executable' | tail -n 1)
if [ -z "$app_bin" ] || [ ! -f "$app_bin" ]; then
  echo "error: cargo built no flint executable" >&2
  exit 1
fi

if [ "$profile" = release ]; then
  scripts/check-no-automation.sh "$app_bin" >&2
  export FLINT_E2E_RELEASE_BIN=$app_bin FLINT_E2E_RELEASE_SECS=$((soak_minutes * 60))
else
  export FLINT_E2E_APP_BIN=$app_bin FLINT_E2E_LOAD_SOAK_SECS=$((soak_minutes * 60))
fi

raw=$(mktemp)
runs=$(mktemp)
trap 'rm -f "$raw" "$runs"' EXIT

# Writes everything run so far, marking the first run that failed. Called after every run, so a
# later failure never loses the completed runs.
package() {
  local result
  result=$(jq -n --slurpfile loads "$runs" \
    --arg commit "$commit" --argjson dirty "$dirty" --arg profile "$profile" \
    --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --arg cpu "$(sysctl -n machdep.cpu.brand_string)" \
    --argjson ram_bytes "$(sysctl -n hw.memsize)" \
    --arg os "$(sw_vers -productName) $(sw_vers -productVersion)" \
    --arg rustc "$(rustc --version)" \
    --argjson cargo_profile "$cargo_profile" \
    --argjson planned "$(printf '%s\n' "${counts[@]}" | jq -sc .)" \
    '{commit: $commit, dirty: $dirty, profile: $profile, date: $date, cpu: $cpu,
      ram_bytes: $ram_bytes, os: $os, rustc: $rustc, backend: "fake API server",
      cargo_profile: $cargo_profile,
      planned_pods: $planned,
      failed_run: ([$loads[] | select(.exit_status != 0) | .pods_requested] | first),
      complete: (($loads | length) == ($planned | length)),
      runs: $loads}')
  if [ -n "$out" ]; then
    printf '%s\n' "$result" >"$out"
  fi
  printf '%s\n' "$result"
}

# A failing load test still writes its report (with the failure in it); every report is kept
# with the pod count asked for and the test's exit status.
status=0
for count in "${counts[@]}"; do
  echo "benchmark: $profile, $count pods, $soak_minutes min" >&2
  : >"$raw"
  run_status=0
  FLINT_E2E_LOAD_REPORT="$raw" FLINT_E2E_LOAD_PODS="$count" \
    cargo test -p flint-e2e --test app --locked -- \
    --ignored --exact "$load_test" --nocapture || run_status=$?
  if [ -s "$raw" ]; then
    jq -c --argjson n "$count" --argjson st "$run_status" '. + {pods_requested: $n, exit_status: $st}' "$raw" >>"$runs"
  else
    echo "error: the load test wrote no report at $count pods (exit status $run_status)" >&2
    [ "$run_status" -eq 0 ] && run_status=1
    jq -nc --argjson n "$count" --argjson st "$run_status" \
      '{pods_requested: $n, exit_status: $st, failure: "the load test wrote no report"}' >>"$runs"
    package
    exit "$run_status"
  fi
  [ "$status" -eq 0 ] && status=$run_status
done

package
exit "$status"
