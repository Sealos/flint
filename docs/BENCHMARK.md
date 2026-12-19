# Memory and startup benchmark

How to measure Flint's memory and start-up with large pod lists, and what has and has not been measured. Numbers
here come from runs of `scripts/benchmark.sh` or the tests it runs; anything not run is listed under [Not measured](#not-measured), not
estimated. Scope: Flint only. The comparison with other clients is [method only](#comparison-method-ready-not-yet-run).

## Method

`scripts/benchmark.sh` runs the UP-26 load test (`load::up_26_large_list_stays_responsive`, the nightly
`macos-load` job in `.github/workflows/memory.yml`) once per pod count and wraps the JSON reports with the machine,
OS, toolchain and commit. There is no second harness: the nightly test and the benchmark are the same code, and
the test reads its pod count and soak length from `FLINT_E2E_LOAD_PODS` and `FLINT_E2E_LOAD_SOAK_SECS`.

What each run does:

1. The fake API server (`flint-e2e`) serves the fixture cluster plus N generated pods in one namespace
   (N = 1,000, 5,000 and 10,000 by default).
2. The real app starts with the automation channel, connects, and opens the Pods view. It waits for the list to
   show every pod and to be `live` (synced, watching).
3. The app's resident set size (`ps -o rss`, KiB) is read at that point: `rss_before_burst_kib`, the
   **RSS after sync**. Times:
   - `cold_start_ms`: from spawning the process to a live list of every pod (launch, connect, discovery, first
     list). `app_launch_ms` is the first part, up to the automation socket answering.
   - `list_opened_ms`: from opening the view to a live list, with the app already running and connected.
4. The server force-deletes 200 pods. While that runs, the test polls the automation `state` and times each poll
   (`round_trip_p50_us`, `round_trip_p99_us`, `round_trip_max_us`): how long the app takes to answer during the
   burst, that is, how responsive it stays. RSS is sampled every 50 ms (`rss_peak_during_burst_kib`).
   `converged_ms` is the time from the first delete until the list shows the new count.
5. **Soak.** After a converged burst the test selects a pod, opens its log tab (following), and writes one log line
   every 100 ms for `--soak-minutes` (default 30). RSS is read at the start, every 10 s and at the end
   (`soak.rss_start_kib`, `soak.rss_peak_kib`, `soak.rss_end_kib`): the **RSS after N minutes with a log tab
   following**. `--soak-minutes 0` skips it. The soak adds its length to every pod count: the defaults take about
   an hour and a half.

The test fails only when a `state` poll passes the live-list latency bound in `docs/TESTING.md`, or the burst or
the soak setup does not complete; memory is recorded, not gated.

Which backend: **the fake API server**, not kind. 10,000 pods on a kind node does not fit the node's default pod
limit (110) and would measure the node as much as Flint, so the pod-count runs use the same fixture-backed server as
the nightly job, and every run's JSON says `"backend": "fake API server"`. The fake server is on the same machine, so
network latency is zero and a real API server's paging and watch behaviour is not in the numbers.

### What the numbers are, and are not

- **One run per pod count.** There is no repetition, median or spread, so a single figure says nothing about
  run-to-run noise. Repeat a size before quoting a difference.
- **An automation build, not a shipped one.** With `--profile debug` or `optimized` the app is a dev-profile build with the `automation` feature and
  debug assertions (opt-level 3 for `optimized`, 0 for `debug`), never `--release`. Memory and speed are
  not those of the released binary; [Release build](#release-build) measures that one. The report's `cargo_profile` records the profile, opt level and features.
- **Cold start includes the harness.** `cold_start_ms` runs from process spawn until the harness has connected the
  cluster, opened the Pods view and seen a live list of every pod, polling the automation channel. It includes
  that polling and the automation channel's own start-up, and ends at a live list, not at the first frame.
  `app_launch_ms` ends when the app answers its first `state` request.
- **Coarse soak sampling.** RSS during the soak is read every 10 s, so a short spike between samples is missed
  (the burst is sampled every 50 ms). The soak also fails if the log tab stops receiving lines.
- **N plus 17 pods.** The fixtures carry 17 pods of their own, so a run for N generated pods lists N + 17 (the
  report's `pods`; `pods_requested` is N).
- **Partial results are kept.** The JSON is rewritten after every pod count; `failed_run` names the first count
  whose test failed (its exit status is in that run's `exit_status`) and `complete` says whether every count ran.

### Release build

`--profile release` measures the build people get: `cargo build --release` with no features, which is what the release
workflow runs. The automation channel refuses to compile into a release build, and this does not change that: nothing
drives the app. `scripts/check-no-automation.sh`, the release workflow's own check, must pass on the binary first.

The test (`release_memory::release_build_with_a_large_list`) works from outside:

1. It starts the same fake API server with the same N generated pods, then the release binary with a scratch config
   directory and home. `FLINT_CLUSTER` and `FLINT_VIEW=pods`, which every build reads, open the Pods list of all
   namespaces at startup.
2. From the moment the app's watch on pods opens, it reads the resident set size (`ps -o rss`) once a second. The
   report has the figure after one minute (`rss_first_kib`), after the whole run (`rss_end_kib`, 10 minutes by
   default) and the highest one (`rss_peak_kib`). `footprint_first_kib` and `footprint_end_kib` are the physical
   footprint at the same two moments, which is the Memory column of Activity Monitor.
3. Then it checks that the app was in the state it claims to measure. It ends the app's pods watches and expects each
   to go on from a resource version, which the app has only after a complete list; and the app's saved UI state must
   name Pods as the open view. The run fails otherwise. This proves the list complete at the end of the run only: the
   one-minute figure is not itself proven to be of a complete list.

What it does not do: there is no burst of deletes, no log tab, no input and no timing, since those need the automation
channel. Its figures are therefore not the same measurement as `rss_before_burst_kib`, which is read at once when the
list is live, in a build with the automation channel.

How it differs from the published download: the published macOS binary is universal (this is the arm64 half alone, built
on the machine that runs it, so possibly with another Rust version), and it runs inside `Flint.app`, where macOS also
gives it notifications. The test starts the bare binary.

### Isolation

The script accepts `KUBECONFIG` unset, `/dev/null` or the dev kind config as one file (`.dev/kubeconfig`, absolute
or relative to where it is run), and fails at once for anything else (a real cluster's config, a colon-separated
list). It then sets `KUBECONFIG=/dev/null` itself, so even the kind
config is never read. The test makes its own config directory.

### Running it

```sh
scripts/benchmark.sh [--profile debug|optimized|release] [--pods 1000,5000,10000] [--soak-minutes 30] [result.json]
```

- `debug` is the build CI uses.
- `optimized` is the default. The automation channel the test needs refuses `--release` at compile time, so this
  builds the dev profile with opt-level 3 and no debug info into `target/benchmark`. It is the closest build to
  a shipped one that the harness can drive. Debug assertions and the automation channel stay compiled in, so
  its memory is an optimized-dev measurement, not a release figure.
- `release` is the real release build, measured from outside (see [Release build](#release-build)). `--soak-minutes` is
  then how long the list stays open (default 10, at least 1), and `--pods` defaults to 10,000 alone.

Requirements: macOS with a GUI session (the test opens a window), `jq`, a Rust toolchain.

## Results

### Release build: an open, live list

One run of the release build with the method in [Release build](#release-build): app code of commit
`18e4da1929816b470b7d3a22dd76b398ba0daa0c`, `cargo build --release` (thin LTO, stripped, no features, no automation channel), flint 0.13.0, on an
Apple M1 with 16 GiB, macOS 27.3, rustc 1.100.1. The fake API server served 10,017 pods (10,000 generated plus the 17 in
the fixtures).

| Pods | Read at | RSS (MiB) | Physical footprint (MiB) |
| --- | --- | --- | --- |
| 10,017 | 1 minute after the pods watch opened | 153.4 | 77.1 |
| 10,017 | 10 minutes after | 154.2 | 77.8 |

The highest RSS in those 10 minutes, read once a second, was 179.0 MiB. RSS counts pages shared with other processes,
such as the system's libraries; the physical footprint does not. Both are the whole app with one cluster and one list
open. The run was the test on its own, which builds the same binary as `scripts/benchmark.sh --profile release`. Other pod
counts were not run with the release build, and there is no second run to show the spread.

Do not read this table against the next one: the machine, the version and the moment of reading all differ.

### Optimized dev build: list and burst

The last published run of this method, before the pod counts and the soak were added (10,017 pods = the 10,000
generated plus the 17 in the fixtures; `scripts/benchmark.sh --profile optimized`, commit
`dcdf1f6c0786c8f9e7459d58335d9e5fd0843975`, clean tree, Apple M4 Pro, 48 GiB, macOS 27.0.1, rustc 1.100.0):

| Run | Pods | RSS live list (MiB) | RSS peak in burst (MiB) | List opened (ms) | `state` poll p50 / max during burst (ms) |
| --- | --- | --- | --- | --- | --- |
| 1 | 10,017 | 137.8 | 137.9 | 227 | 4.6 / 6.0 |
| 2 | 10,017 | 137.1 | 137.3 | 388 | 5.4 / 7.5 |

Only 12 `state` polls were timed per run, so the p50 and max are coarse. RSS is the whole app (window, GPUI,
discovery of 74 kinds) with one list open, not the list's own cost.

The 1,000 and 5,000 pod runs, the soak and the cold-start figure have **not** been run at full length yet; the
script and test exist and a single 1,000 pod run with a one minute soak was used only to check that they work. Add
a row here, with the commit and machine, from each full `scripts/benchmark.sh` run.

## Not measured

- **A release build under load.** The harness cannot drive a `--release` build, so the burst, the log tab soak and
  every time exist only for dev-profile builds. The release figures are of an open, live list.
- **List scroll frame time.** The automation channel has no frame-time probe, so the report's `scroll_frame_ms` is
  always `null`. Measuring it needs a probe in the app's automation feature first.
- **First paint.** `cold_start_ms` ends at a live list, not at the first rendered frame, and starts at process
  spawn, not at a double-click on the app bundle.
- **A kind cluster.** See above: fake API only.
- **Full-length runs** of 1,000 / 5,000 pods and of the 30 minute soak (see Results).
- **Other clients.** Not run at all; see the next section.

## Comparison method (ready, not yet run)

Nothing below has been run, and no other client has been downloaded or installed for this document. Until a run
exists, the site must not compare Flint's memory or speed with any other client.

For Freelens 2.0 and Headlamp 0.46 (and any other client), on one machine, one run per client in turn with the
others closed:

1. Install the client's published release for the machine's OS and note its exact version and source.
2. Start a kind cluster (`scripts/dev-cluster.sh up`) and create the same N pods in one namespace, for N =
   1,000, 5,000 and 10,000 (several nodes, or raise the kubelet pod limit, as one default node holds 110).
3. Cold start: quit the client, start a stopwatch at launch and stop it when the pod list shows all N rows.
   Repeat three times after one warm-up launch; report the median.
4. RSS after sync: with the Pods view open on all namespaces and the list complete, sum the resident set size of
   every process of the client (`ps -o rss= -p <pids>`; Electron clients run several) and report the total.
5. RSS after 30 minutes: open the log tab of one pod that writes a line every 100 ms, follow it for 30 minutes,
   and read the same total again.
6. List scroll frame time: scroll the list from top to bottom with a screen recording at 60 fps, and report the
   dropped frames. Flint has no probe for this yet, so for Flint it is the same recording.
7. Publish the table with versions, machine, date and the raw numbers next to the Flint run of the same cluster
   Flint must be pointed at that same kind cluster, by hand (`FLINT_CLUSTER=kind-flint-dev`, as in
   `docs/TESTING.md`), so the backend is the same for every client. `scripts/benchmark.sh` always uses the fake API
   server, so its figures are not comparable with the other clients' and are not the Flint row of this table.

Related: #126, #133 (UP-26).
