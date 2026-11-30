#!/usr/bin/env bash
# Runs the UP-26 load test on the fake API server at each pod count (default 1000, 5000 and
# 10000), then a burst of 200 deletes, then a soak with a log tab following, and writes the
# numbers with the machine and commit they came from:
#
#   scripts/benchmark.sh [--profile debug|optimized] [--pods 1000,5000,10000]
#                        [--soak-minutes 30] [output.json]
#
#   --pods           pod counts, comma separated; each is a separate run of the app
#   --soak-minutes   how long a log tab follows after the burst (default 30, 0 skips the soak);
#                    the soak adds that long to every pod count
#
# The method is in docs/BENCHMARK.md. This reuses the nightly test (`macos-load` in
# .github/workflows/memory.yml) rather than a second harness.
#
#   debug       the build CI uses (target/debug).
#   optimized   the same code with opt-level 3 and no debug info, in its own target directory
#               (target/benchmark). The automation channel the test needs refuses --release, so
#               this is the closest build to a shipped one; debug assertions stay on.
#
# Only the fake API server is used. KUBECONFIG must be unset, /dev/null or the dev kind config
# (.dev/kubeconfig); anything else (a real cluster's config, a list of files) fails at once. The
# script then sets KUBECONFIG=/dev/null itself: even the kind config is never read. macOS only
# (the test opens a window).
set -euo pipefail

profile=optimized
pods=1000,5000,10000
soak_minutes=30
out=
caller=$PWD
while [ $# -gt 0 ]; do
  case $1 in
    --profile) profile=${2:-}; shift 2 ;;
    --pods) pods=${2:-}; shift 2 ;;
    --soak-minutes) soak_minutes=${2:-}; shift 2 ;;
    -h | --help) sed -n '2,22p' "$0"; exit 0 ;;
    *) out=$1; shift ;;
  esac
done
case $profile in debug | optimized) ;; *) echo "error: --profile is debug or optimized" >&2; exit 2 ;; esac

# Fail before anything is built if KUBECONFIG could reach a real cluster.
if [ -n "${KUBECONFIG:-}" ] && [ "$KUBECONFIG" != /dev/null ] && [ "${KUBECONFIG%/.dev/kubeconfig}" = "$KUBECONFIG" ]; then
  echo "error: KUBECONFIG is $KUBECONFIG; it must be unset, /dev/null or the dev kind config (.dev/kubeconfig)." >&2
  exit 1
fi
case $soak_minutes in '' | *[!0-9]*) echo "error: --soak-minutes is a whole number" >&2; exit 2 ;; esac
case $pods in '' | *[!0-9,]* | ,* | *,, | *,) echo "error: --pods is a comma separated list of counts" >&2; exit 2 ;; esac
case ,$pods, in *,[0-9],* | *,[0-9][0-9],* | *,[0-9][0-9][0-9],*) echo "error: each pod count must be 1000 or more" >&2; exit 2 ;; esac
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

if [ "$profile" = optimized ]; then
  export CARGO_TARGET_DIR="$repo/target/benchmark"
  export CARGO_PROFILE_DEV_OPT_LEVEL=3
  export CARGO_PROFILE_DEV_DEBUG=0
fi

# The executable cargo reports, as crates/flint-e2e/src/binaries.rs does: a configured target
# directory or build target changes where it lands, so no path is assumed.
messages=$(cargo build -p flint-app --features automation --bin flint --locked \
  --message-format=json-render-diagnostics)
app_bin=$(printf '%s\n' "$messages" | jq -rR 'fromjson? | select(.reason == "compiler-artifact"
  and .target.name == "flint" and .executable != null) | .executable' | tail -n 1)
if [ -z "$app_bin" ] || [ ! -f "$app_bin" ]; then
  echo "error: cargo built no flint executable" >&2
  exit 1
fi

raw=$(mktemp)
runs=$(mktemp)
trap 'rm -f "$raw" "$runs"' EXIT
# A failing load test still writes its report (with the failure in it); keep that report and
# return the first failing status after everything is packaged.
status=0
IFS=, read -r -a counts <<<"$pods"
for count in "${counts[@]}"; do
  echo "benchmark: $count pods, soak $soak_minutes min" >&2
  : >"$raw"
  run_status=0
  FLINT_E2E_APP_BIN="$app_bin" FLINT_E2E_LOAD_REPORT="$raw" FLINT_E2E_LOAD_PODS="$count" \
    FLINT_E2E_LOAD_SOAK_SECS=$((soak_minutes * 60)) \
    cargo test -p flint-e2e --test app --locked -- \
    --ignored --exact load::up_26_large_list_stays_responsive --nocapture || run_status=$?
  if [ ! -s "$raw" ]; then
    echo "error: the load test wrote no report at $count pods (exit status $run_status)" >&2
    exit $((run_status == 0 ? 1 : run_status))
  fi
  cat "$raw" >>"$runs"
  [ "$status" -eq 0 ] && status=$run_status
done

result=$(jq -n --slurpfile loads "$runs" \
  --arg commit "$commit" --argjson dirty "$dirty" --arg profile "$profile" \
  --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --arg cpu "$(sysctl -n machdep.cpu.brand_string)" \
  --argjson ram_bytes "$(sysctl -n hw.memsize)" \
  --arg os "$(sw_vers -productName) $(sw_vers -productVersion)" \
  --arg rustc "$(rustc --version)" \
  '{commit: $commit, dirty: $dirty, profile: $profile, date: $date, cpu: $cpu,
    ram_bytes: $ram_bytes, os: $os, rustc: $rustc, backend: "fake API server", runs: $loads}')
if [ -n "$out" ]; then
  printf '%s\n' "$result" >"$out"
fi
printf '%s\n' "$result"
exit "$status"
