# Flint

Flint is a native Kubernetes app for the Mac (and, best effort, Linux) built to watch many clusters at once. Keep
your clusters watched in the background, see the unhealthiest first, and get a desktop alert when one of them gets
a new problem. When something needs a closer look, the same window has live lists, logs, shells and edits.

Flint is open source (Apache-2.0), written in Rust with [GPUI](https://www.gpui.rs/), and in early development.
[Website](https://sealos.github.io/flint/) · [Latest release](https://github.com/Sealos/flint/releases/latest) ·
[Changelog](CHANGELOG.md)

## Who it is for

Flint is for people who run several Kubernetes clusters, such as platform and on-call engineers, and want to see
trouble across all of them without switching contexts one at a time. Where single-cluster browsers (Lens, Freelens,
Headlamp, k9s) show the cluster you are looking at, Flint keeps the clusters you choose watched (up to 32), ranks
them by health and alerts on new problems, then lets you act on one cluster or across a set.

## Getting started

1. Install Flint from the [latest release](#install-from-a-release). The Mac app is not notarized yet, so macOS asks
   you to allow it on first launch after a browser download; the install steps say how.
2. Open Flint. It reads your kubeconfig the way `kubectl` does, lists your contexts in the sidebar and connects to
   nothing until you select one, except clusters you keep watching, which reconnect in the background at launch.
3. On a cluster's row menu, choose **Keep Watching Cluster…**. The cluster is then watched in the background: it
   gets a card on the home screen and alerts on new problems while you work elsewhere.

**Clusters open read-only.** Every cluster that is not on your machine is protected: lists, details and logs work,
but edits, deletes, resource actions and shells are disabled until you allow writes. Click the lock button next to
the cluster in the sidebar and choose **Unlock for This Session…** (until Flint quits) or **Trust This Cluster…**
(saved in settings), or run **Unlock Cluster…** from the command palette (⇧⌘P). Both ask first and name the server.
**Lock Again** ends a session unlock, and **Stop Trusting** in the same menu (or **Stop Trusting Cluster…**)
ends trust. Known local clusters (kind, minikube, Docker Desktop, OrbStack on this machine) are
writable from the start.

## Many clusters, one window

- **Keep clusters watching.** **Keep Watching Cluster…** in a cluster's row menu gathers overview data and alerts
  while you work in another cluster. For a cluster whose credentials run a plugin (`aws`, `kubelogin`), Flint asks
  for consent to sign in in the background first, and remembers it. Closing the last window leaves Flint running
  with no window, still watching and alerting; launch Flint again, or click its Dock icon or a notification, to
  bring the window back, and Quit to stop. **Stop Watching** stops it.
- **Home screen.** On launch, a card for each cluster kept watching shows its health, problem counts, usage and
  latest alert, worst first. Every other cluster has a row with Open and Keep Watching. The home screen connects
  nothing.
- **Get alerts.** A new problem on a watched cluster posts a desktop notification that names the cluster; clicking it
  opens that cluster. Notifications are on once a cluster is kept watching, unless you turned them off. On macOS they
  need `Flint.app`; on Linux they go through `notify-send`, and clicking one does not reopen the window. **Set Cluster Alerts…** overrides that for one cluster. The header's Alerts inbox keeps recent
  incidents across restarts, even with notifications off, with one entry per cluster saying what is new on it. Each alert inside
  has **Open**, **Acknowledge** and **Snooze**, and **Acknowledge All** acknowledges every alert, or only those a filter shows. **Investigate with agent** on an
  alert copies a prompt describing it, for the AI agent of your choice. **Settings > Alert webhook** can also send
  each alert to a webhook, Slack or ntfy, off by default and only after you consent to that URL: only the cluster's
  name, the level, Flint's title for the alert and the time are sent.
- **Open clusters together.** Choose two to five clusters in the sidebar and **Open Together** for one combined list
  with a Cluster column (or one section per cluster), problems first when you sort by status.
- **Save a cluster set.** Name up to 32 clusters. Sets larger than five open as a Home filter. Open the set
  dashboard to compare problem counts and usage across watched clusters, the unhealthiest first. A member whose
  context now points at another server is left out.
- **Compare across clusters.** **Compare Across Clusters** in an object's row menu (or the command palette) opens a
  dock tab with one column per connected cluster, named exactly, showing the fields that differ and the cluster unlike
  the most common value. It compares the configuration; toggles add the matching fields, the status and the fields each
  cluster assigns for itself. An object that is being deleted or not ready is named even when nothing differs. **Copy
  Comparison** copies the differences as Markdown, with a Secret's values hidden. It is strictly read-only and reads
  through connections that already exist. A cluster set's dashboard and merged lists also compare members at a glance.
- **Act across a set.** **Rollout Restart Across Set…**, **Scale Across Set…**, **Apply YAML Across Set…** and
  **Delete Across Set…** dry-run every member, let you leave members out, show one confirmation listing each member's
  change, then write one member at a time and stop at the first failure. Restart, scale and Apply YAML wait for each
  member's rollout before the next; Delete does not wait. Protected members are left out; nothing here unlocks a
  cluster.

## What else it does

**Browse.** Every kind the cluster serves, CRDs included, from its own discovery: live lists with the `kubectl get`
columns, a namespace and text filter, and a detail view with metadata, conditions, events and YAML. A command palette
(⇧⌘P) runs any action by name, and a resource switcher (⌘P) jumps to a kind or object. Go Back and Go Forward
(⌘[ ⌘]) retrace your steps. Argo CD and Flux managed rows carry a marker.

**Problems and usage.** **Toggle Problems Only** in pod, workload, node, HPA, KEDA, Karpenter and External Secrets
lists shows the rows with problems. A pod Pending past the threshold (5 minutes by default), a stalled rollout or a
broken secret store counts as a problem, and so does a failed or stuck Helm release. With
metrics-server, lists show CPU and memory as bars against the row's request and limit, the detail pane shows rings,
and overviews show sparklines over 1 to 24 hours of history kept in memory.

**Logs and shells.** A bottom dock with pod and workload logs (follow, search, regex, timestamps, previous logs, a
time range, Matching Lines Only, Exclude Lines and severity (Warn+, Errors Only) filters, save to a file) and interactive shells into containers.

**Recordings.** Choose **Record** on a workload or pod from its row menu, its detail pane or the command palette
(**Record Selected Object**) to keep every pod's logs, the workload's events and its pods' CPU and memory on this
computer, read-only. Open **Recordings** (under Home in the sidebar, or **Show Recordings** in the palette) to list
them and replay one as a timeline of events, CPU and memory tracks and logs: clicking an event such as `OOMKilled`
jumps the logs to that moment, with **Zoom In**, **Zoom Out**, **Earlier** and **Later** to move through the
recording. Replay works offline, and you can stop, star or delete recordings. Per-cluster **Record trouble**
(Settings > Cluster overrides, off by default, only while the cluster is kept watching) starts a recording on its own
when a workload hits `CrashLoopBackOff`, `OOMKilled` or a failed Job (at most 10 pods and 4 hours, 4 such recordings at
once; **Recordings** names any failing workload left out) and
stops it once it has been healthy for 30 minutes, with one notification when it starts.

**Change things, carefully.** On an unlocked cluster: YAML editing with a server dry-run and diff, Secret editing
(masked values are never written back), delete, scale, rollout restart, cordon and drain, **Undo Rollout…** on a
Deployment (back to the previous revision, with a diff), and for a CronJob **Suspend…**, **Resume Schedule…** and
**Trigger Now…**. On one cluster at a time: **Pause…** a KEDA ScaledObject, **Hold Replicas…** and **Resume…** for one
or for an HPA, which gets its range back, and **Protect from Disruption…** for a Karpenter node. Every write asks
first. Actions your RBAC clearly
forbids are disabled and name the missing permission; the API server still decides every request. **Action Log** (in
the sidebar) lists what Flint changed from this computer and how each change and fleet run ended, and exports it; it is
local activity, not a team audit log.

**Connect.** **Forward Port** on a pod or service, listening on `127.0.0.1` only, and **Show Port Forwards** to
manage them. **Show Helm Releases…** reads releases, with history, masked values and manifest, read-only, straight
from Helm's records in the cluster with no `helm` needed. Clusters behind an HTTP CONNECT or SOCKS5
proxy connect through it (a kubeconfig `proxy-url`, the
`[proxy]` setting or `HTTPS_PROXY`). **Disconnect Cluster…** closes what you opened on a cluster (views, shells, log
follows, port forwards, edits); a command running in a shell may go on in its pod. A cluster saved as kept watching stays watched in the background after a disconnect;
**Stop Watching** is the way to stop that.

**Stay light on memory.** In [one measured run](docs/BENCHMARK.md#release-build-an-open-live-list) of the bare arm64
release binary of 0.13.0 (not the download), with one cluster and 10,017 pods listed from a fake API server, the physical
footprint was 78 MiB and the resident set size 154 MiB after 10 minutes.

**Fit in.** Light and dark themes that follow the system, File, Cluster and Resource menus in the menu bar, cluster
colour tags and custom cluster names. Flint never writes to your kubeconfig files.

What each release added is in the [changelog](CHANGELOG.md); every user path, with its tests, is in
[`docs/USER-PATHS.md`](docs/USER-PATHS.md).

**Coming next:**

- **1.0, first public release:** a signed and notarized app, and a check on real cloud clusters.
- **Later:** curated views for core kinds.

## Install from a release

Download from the [latest release](https://github.com/Sealos/flint/releases/latest), or with `gh release download`,
which takes the latest release when given no tag. Run the commands below in an empty directory, so each pattern
matches only the files you just downloaded.

### macOS with Homebrew (builds from source)

The [Sealos/homebrew-tap](https://github.com/Sealos/homebrew-tap) formula builds Flint on your Mac from the source of
the latest release. A local build is not quarantined, so macOS opens it without the first-launch prompt below, and no
Xcode is needed: the Command Line Tools are enough. The first build takes several minutes.

```sh
brew install sealos/tap/flint
ln -sf "$(brew --prefix)/opt/flint/Flint.app" ~/Applications/Flint.app
```

This puts `flint` on your `PATH` and `Flint.app` in `~/Applications`. `brew upgrade flint` builds the new version
once the formula moves to it, which happens by hand after each release. To build `master` instead, run
`brew install --HEAD sealos/tap/flint`, and `brew upgrade --fetch-HEAD flint` to update it.

### macOS app (DMG)

Releases after v0.2.0 have `Flint.app` in a disk image, `flint-vX.Y.Z-macos-universal.dmg`, for Apple Silicon and
Intel Macs on macOS 13 or later. v0.2.0 itself has the [command-line archive](#macos-command-line-archive) and the
AppImages only.

1. Download the DMG from the latest release, or with `gh`, and check it:

   ```sh
   gh release download -R Sealos/flint --pattern 'flint-*-macos-universal.dmg*'
   shasum -a 256 -c flint-*-macos-universal.dmg.sha256
   ```

   If `gh` finds no matching asset, the latest release is still v0.2.0: use the
   [command-line archive](#macos-command-line-archive) instead.

2. Open the DMG and drag **Flint** onto **Applications**, then eject the DMG.
3. Open Flint from Applications, Launchpad or Spotlight.

**First launch.** Until the first signed release the app is **not signed with a Developer ID or notarized** (it
carries an ad-hoc signature only), so macOS refuses to open a copy downloaded with a browser the first time. Allow it
once per downloaded version, either way:

- open Flint once, dismiss the warning (**Done**, not Move to Trash), then open **System Settings > Privacy &
  Security**, scroll to the message about Flint, click **Open Anyway**, and confirm; or
- remove the quarantine flag in a terminal: `xattr -dr com.apple.quarantine /Applications/Flint.app`.

On macOS 15 and later, Control-click > Open no longer gets past this check. Until you allow it, macOS also stops
`Flint.app/Contents/MacOS/flint` run from a terminal. A DMG downloaded with `gh` or `curl` is not
quarantined and opens directly.

**Environment.** Opened from Finder, the Dock or Spotlight, Flint gets no terminal environment. It runs your login
shell once at startup, while the window opens, to read its `PATH`, so exec credential plugins (`aws`,
`gke-gcloud-auth-plugin`, `kubelogin`) are found as in a terminal. If the shell takes longer than 3 seconds or fails,
Flint uses the `PATH` it was started with plus `/opt/homebrew/bin` and `/usr/local/bin`. Set `path` in `settings.toml`
(below) to skip the shell and use your own. Only `PATH` is read: a `KUBECONFIG` exported in your shell is not, so
Flint reads `~/.kube/config` unless you add files or folders with `kubeconfig_paths`.

**Logs.** Flint writes diagnostics to `~/Library/Logs/Flint/flint.log`, including when opened from Finder or the
Dock. Use **Go > Go to Folder** in Finder to open `~/Library/Logs/Flint/`. Before attaching a log to a bug report,
remove cluster names, server URLs and other private details. See [Build and run](#build-and-run) for log levels and rotation.

**The command-line binary.** The app's executable is also the `flint` command, for `flint --version`.
`flint --help` lists its commands, options and the environment variables it reads. If you installed the DMG rather than
the [Homebrew formula](#macos-with-homebrew-builds-from-source), link it to `/usr/local/bin/flint`, one stable path
for your shell. `-f` replaces a `flint` installed earlier from the command-line archive below:

```sh
sudo mkdir -p /usr/local/bin
sudo ln -sf /Applications/Flint.app/Contents/MacOS/flint /usr/local/bin/flint
flint --version
```

### macOS command-line archive

Each release also has the same universal binary without the app bundle, `flint-vX.Y.Z-macos-universal.tar.gz`. Run it
from a terminal and it opens the Flint window:

```sh
gh release download -R Sealos/flint --pattern 'flint-*-macos-universal.tar.gz*'
shasum -a 256 -c flint-*-macos-universal.tar.gz.sha256
tar -xzf flint-*-macos-universal.tar.gz
sudo install -m 755 flint/flint /usr/local/bin/flint
flint --version
flint                                   # opens the window
```

Downloaded with `gh` or `curl`, it runs as is. Downloaded with a browser, macOS blocks the first run: remove the
quarantine flag with `xattr -d com.apple.quarantine /usr/local/bin/flint`, or open **System Settings > Privacy &
Security** and choose **Open Anyway**.

### Linux (AppImage)

Each release also has an AppImage for x86_64 and aarch64 (arm64). Linux support is best effort: CI builds and
tests it, but it is not tested on every desktop and distribution ([ADR-0016](docs/adr/0016-linux-appimage.md)). It
needs glibc 2.39 or newer (Ubuntu 24.04, Fedora 40, Debian 13 or later). The AppImage is the Linux install; deb and
rpm packages are planned after 1.0.

```sh
gh release download -R Sealos/flint --pattern 'flint-*-linux-x86_64.AppImage*'   # or linux-aarch64
sha256sum -c flint-*-linux-x86_64.AppImage.sha256
install -D -m 755 flint-*-linux-x86_64.AppImage ~/.local/bin/flint
flint --version
flint                                   # opens the window
```

**Host libraries.** The AppImage bundles what a desktop may lack, but takes glibc, fontconfig and libxcb from the
host; without them it does not start at all, not even `--version`. Every desktop has them. On a minimal or
headless system install them (on Debian and Ubuntu: `libfontconfig1 libxcb1`, listed in
[`packaging/linux/ubuntu-runtime-packages.txt`](packaging/linux/ubuntu-runtime-packages.txt); CI runs the AppImage in
a clean `ubuntu:24.04` with only those). The window also needs an X11 or Wayland session and a GPU driver with
Vulkan or OpenGL ES (Mesa on most systems).

**FUSE.** AppImages mount themselves with FUSE (the `fusermount` or `fusermount3` command). Without it, for example
in a container, set `APPIMAGE_EXTRACT_AND_RUN=1` to extract to `$TMPDIR` and run from there instead. Give each such
launch its own `TMPDIR`: two launches of the same AppImage share one extraction directory, and the first to exit
deletes it under the other.

```sh
TMPDIR=$(mktemp -d) APPIMAGE_EXTRACT_AND_RUN=1 flint
```

The AppImage is unsigned; see [Verify a download](#verify-a-download).
On Linux there is no menu bar: the command palette (Ctrl-Shift-P) has every menu item, Quit is Ctrl-Q, and Close
Window is Ctrl-Shift-W (Ctrl-W closes the active dock tab, or the window when the dock shows none). Most Cmd shortcuts
are Ctrl; [Keys](#keys) marks the exceptions. A focused shell keeps Ctrl with a letter or symbol, including Ctrl-P,
Ctrl-[, Ctrl-J, Ctrl-W and Ctrl-Q, while Ctrl-Shift shortcuts stay Flint's and Ctrl-Shift-W closes the shell tab.
Settings and state live in `~/.config/flint/` (`$XDG_CONFIG_HOME/flint/`).

### Verify a download

These are two separate checks. The `.sha256` file, used in the steps above, shows that the download is complete and
matches the file published beside it. From 0.5.0, build provenance also shows that the file was built by a workflow
in `Sealos/flint`:

```sh
gh attestation verify ./flint-vX.Y.Z-linux-x86_64.AppImage -R Sealos/flint   # use the file you downloaded
```

v0.4.0 and earlier have no build provenance, so this command fails on them. Use their checksums.

## Keys

Cmd-Shift-P opens the command palette: type part of any action's name and press Enter. It lists only what can run
now, with each action's shortcut, and asks for what an action needs (a cluster, a namespace, a kind, a column, a
label selector). Cmd-P opens the resource switcher: type part of a kind or object name ("pods web" works too) and
press Enter to open the kind's list, or the object selected with its details; it searches only what Flint already
holds in memory, so it never asks the cluster. These are the default keys on macOS; on Linux, Cmd is Ctrl, except
where the table says otherwise and in a focused shell, which keeps Ctrl with a letter or symbol.

With a log tab focused, run **Set Context Lines…** from the command palette to show 0 to 100 lines before and after
each filtered match.

A log tab's range button (in the "⋯" menu of a narrow tab, and **Set Log Range…** in the palette) chooses how far back
it reads: all lines the buffer holds, the newest 100 or 1,000 lines (per container in a workload tab), or the last 5
minutes, hour or 24 hours. The earlier lines, selection and matches stay visible until the new range delivers lines.
If the read fails or finds nothing, a notice explains why the earlier lines are still shown. The search, filters and
Pause carry over to the new range. In a workload tab the streams button
(`3 pods · 2 live · 1 failed`) lists each pod's container with its state and, for a failed one, what the error means;
choosing a row opens that pod's logs in a tab of its own.

| Key | Action | Where |
|---|---|---|
| ⇧⌘P | Show Command Palette (again to close it) | anywhere |
| ⌘P | Go to Resource: a kind, or an object in memory (again to close it; on Linux, Ctrl-P there moves up instead) | anywhere |
| ↑ ↓ or ⌃P ⌃N, ⏎, ⎋ | Move, run the selected action or open the kind or object, close (or go back a step) | in the palette or the switcher |
| ⇥, ⇧⇥ | Focus Next Pane, Focus Previous Pane: clusters, navigation, list, detail, dock | outside text fields and shells |
| ↑ ↓, ⏎ | Move between clusters, connect to the selected one | the cluster sidebar |
| ↑ ↓, ⏎, → ← | Move, open the kind (or open or close the section), open the section, close it | the navigation |
| ⌘[, ⌘] | Go Back to the kind and object shown before, Go Forward | outside text fields |
| ⌘, | Settings (Ctrl-, on Linux) | anywhere |
| ⌘F | Focus Filter | a list |
| ↑ ↓, Home, End, ⏎ | Select the previous, next, first, last row; open the selected row | a list |
| ⇧⌘B | Back to List, keeping the selection | the detail in a narrow window |
| ⎋ | Close Detail | the detail pane |
| ⌘1, ⌘2 | Show Overview, Show YAML | the detail pane |
| ⌘R | Refresh Object; Retry Connection; Reconnect Logs or Restart Shell (Ctrl-Shift-R on Linux) | the detail pane; a failed cluster; the dock |
| ⌘L, ⇧⌘L | Open Logs, Open Previous Logs (a pod only) | the selected pod or workload |
| ⇧⌘E | Open Shell | the selected pod or workload |
| ⌘J, ⇧⌘J | Toggle Dock, Show Dock Tabs | anywhere |
| ⌃⇥, ⌃⇧⇥ | Next, Previous Dock Tab | the dock |
| ⌘W, ⇧⌘W | Close Dock Tab (the window when no tab is shown), Close Window | anywhere |
| ␣, T, P, W, M, X, E | Toggle Pause, Timestamps, Pod Prefix, Line Wrap, Matching Lines Only, Exclude Lines, Cycle Log Levels | a log tab outside its fields |
| ⌘F, ⌘G, ⇧⌘G | Search Logs, Next Match, Previous Match | a log tab |
| ⌥⌘R | Toggle Regex Search | a log tab |
| ⌘S, ⇧⌘S, ⌥⌘S | Save Logs, Save Matching Lines, Save Selected Lines | a log tab |
| ↑ ↓, ⇧↑ ⇧↓, ⌘A, ⌘C, ⎋ | Select a line, extend the selection, select all, copy, clear | a log tab |
| ⇧⇞ ⇧⇟, ⇧↖ ⇧↘ | Scroll a page, to the top or bottom | a shell tab |
| ⌘C, ⌘V | Copy, Paste (Ctrl-Shift-C, Ctrl-Shift-V on Linux; Edit > Copy and Paste too) | a shell tab |
| ⌘X, ⌘C, ⌘V, ⌘A | Cut, Copy, Paste, Select All | a text field |
| ⌘H, ⌥⌘H | Hide Flint, Hide Others (macOS only) | anywhere |
| ⌘Q | Quit Flint | anywhere |

## Build and run

You need a recent stable Rust toolchain (edition 2024) and macOS with Xcode command line tools. On Linux, install
GPUI's system libraries instead; `.github/actions/gpui-linux-deps/action.yml` lists the Ubuntu packages.

```sh
cargo build --release
cargo run -p flint-app            # start the app
```

Flint reads kubeconfig the way `kubectl` does: the files in `KUBECONFIG` if it is set, otherwise `~/.kube/config`,
plus any `kubeconfig_paths` from settings. A path there may be a folder with one file per cluster: its files are read
in name order and new ones appear by themselves. It never writes to kubeconfig files, and it does not connect to any
cluster until you select one.

Settings live in `~/Library/Application Support/Flint/settings.toml` (or in `$FLINT_CONFIG_DIR` if set). Flint >
Settings… (Cmd-, on macOS, Ctrl-, on Linux) opens a window over the main one with sections for the appearance, desktop
notifications, the default watch mode, the warning thresholds and metrics history length, per-cluster overrides of
thresholds, alerts, watch mode and Record trouble (Cluster overrides), the three log buffer limits, the extra kubeconfig files, the
`path` override, `protect_local_clusters`, the proxy (Network: the URL and `no_proxy`) and the alert webhooks (kept
in their own owner-only `alert-webhooks.toml`, added and removed at once). Its edits
wait for Save, which writes only what you changed, all in one save; a value out of range or a path that cannot be used
blocks Save until it is fixed. Turning `protect_local_clusters` off asks for confirmation at Save; turning it on does
not. Other keys are edited in the file:

```toml
kubeconfig_paths = ["~/work/kubeconfig", "~/work/clusters"] # files, or folders of them
# appearance = "system"   # or "light" / "dark"; View > Appearance writes it
# path = "/opt/homebrew/bin:/usr/bin:/bin"   # override the PATH taken from your login shell
watch_mode = "all"                # or "on_view"
# protect_local_clusters = false  # true protects known local clusters too (see trusted_clusters)
# coverage_loss_after_seconds = 600  # Alert when a kept cluster goes this long without a full check (at least 60)
# desktop_notifications = false   # true posts a notification for a new problem on a watched cluster (Flint.app); left out, it is on while a cluster is kept watching
# log_buffer_lines = 100000       # lines each log session keeps
# log_buffer_mib = 64             # MiB each log session keeps
# log_total_mib = 512             # MiB all log sessions keep together

# Proxy for cluster connections, for an app opened from Finder or the Dock, which sees no HTTPS_PROXY from your
# shell. A cluster's own proxy-url wins. url is http://, socks5:// or socks5h://. Settings > Network applies a
# change at once and reconnects every cluster; an edit made in this file applies after a restart.
# [proxy]
# url = "http://proxy.example.com:3128"
# no_proxy = ["localhost", "10.0.0.0/8"]

[cluster_watch_mode]
# big-prod-cluster = "on_view"

# Names Flint shows for clusters, by context name (right-click a cluster to rename it). Flint only:
# kubeconfig is not changed, and shells keep the context name.
[cluster_names]
# "arn:aws:eks:eu-west-1:123456789012:cluster/example" = "example-eu"

# Colour tags, written by a cluster's row menu: blue, purple, teal, green, yellow or red. Pinned to
# the server, so a re-pointed context shows no tag.
# [[cluster_tags]]
# context = "staging"
# server = "https://staging.example.com:6443"
# tag = "yellow"

# Warning thresholds of the cluster overview, written by Settings > Thresholds and Cluster overrides (and Set Pending
# Pod Threshold…): percent of allocatable (1 to 100), counts per hour (1 to 10000) and seconds (1 to 86400). Defaults:
# 90, 90, 10 and 300. history_hours (1, 3, 6, 12 or 24, default 6) sets how many hours of CPU and memory
# history the dashboard keeps. A [[thresholds.clusters]] entry (context and server, then any of the same keys) overrides
# them for one cluster.
# [thresholds]
# cpu_percent = 90
# memory_percent = 90
# warning_events_last_hour = 10
# pending_pod_seconds = 300      # a pod Pending longer counts as a problem
# at_limit_seconds = 900         # an autoscaler or NodePool at its limit longer counts as a problem
# history_hours = 6              # hours of CPU and memory history kept in memory

# Named cluster sets of 2 to 5 clusters, written by Save Cluster Set…. Each member is pinned to its server.
# [[cluster_sets]]
# id = "set-1"
# name = "staging"
# members = [
#   { context = "staging-eu", server = "https://eu.example.com:6443" },
#   { context = "staging-us", server = "https://us.example.com:6443" },
# ]

# Clusters kept watched in the background (Keep Watching Cluster…), pinned to the server. Agreement to run an
# exec plugin is saved per cluster, and asked for again if the plugin changes.
# [[watched_clusters]]
# context = "staging"
# server = "https://staging.example.com:6443"

# Per-cluster choice that overrides desktop_notifications (Set Cluster Alerts…, or Settings > Cluster overrides).
# [[cluster_alerts]]
# context = "staging"
# server = "https://staging.example.com:6443"
# enabled = false

# Clusters whose trouble starts a recording by itself (Settings > Cluster overrides > Record trouble), pinned to the
# exact server, proxy included. Off by default. Only while the cluster is kept watching: a CrashLoopBackOff, OOMKilled
# or failed Job records its workload (at most 10 pods, 4 such recordings at once) until it has been healthy for 30
# minutes, with one notification when it starts. Reads only.
# [[auto_record_clusters]]
# context = "staging"
# server = "https://staging.example.com:6443"

# Clusters Flint may change (and open shells in) without asking, written by Trust This Cluster in
# the sidebar's lock menu. Pinned to the server like colour tags: a re-pointed context is
# protected again. Known local clusters are unlocked anyway: a context named exactly kind, minikube,
# docker-desktop or orbstack, or starting with kind-, whose server is on this machine (localhost or
# *.localhost, 127.x.x.x, ::1, Docker Desktop's kubernetes.docker.internal). Any other context on
# those addresses is protected: unlock or trust it. So is a local cluster on another address, such
# as minikube's Docker driver on Linux (192.168.49.2). Known local clusters stay unlocked unless
# protect_local_clusters is true. A context whose cluster has a proxy-url is never treated as
# local. While settings.toml does not parse, nothing is trusted and local clusters are protected
# too.
# [[trusted_clusters]]
# context = "staging"
# server = "https://staging.example.com:6443"
```

The app watches `settings.toml` and your kubeconfig files and picks up changes without a restart. Keys Flint does not
know are ignored, so a key left by an older version, such as the removed AI exposure list, does no harm.

Flint logs to stderr and to a diagnostic file. On macOS it is `~/Library/Logs/Flint/flint.log`.
On Linux it is `$XDG_STATE_HOME/flint/flint.log`, defaulting to `~/.local/state/flint/flint.log`. The file stores
Flint's own diagnostics with credential redaction and rotates at 4 MiB, keeping three older files (`flint.log.1`
through `flint.log.3`). If the file is unavailable, logging continues on stderr.

By default stderr shows warnings and errors, and `flint --verbose` adds info. The file
records info and above by default, so a bug report has context. A valid `FLINT_LOG` takes precedence over `--verbose`
and sets the filter for both destinations, for example `FLINT_LOG=debug` or `FLINT_LOG=flint_core=debug`; `off` turns
both off. On stderr the filter applies to Flint's own events, and other crates are capped at warnings and errors
whatever it says. The file keeps Flint's own events only. Flint reads `RUST_LOG` when `FLINT_LOG` is unset, empty or
invalid. `flint --help` lists
the commands, options and environment variables, with the development aids below under their own heading.

`FLINT_CLUSTER=<context>` is a development and testing aid, for example for agents that take screenshots: at startup
Flint activates that context exactly as a click would. It must name a context in the loaded kubeconfig; otherwise Flint
logs a warning and starts with nothing selected. It never selects any other context. Use it only with the dev
cluster:

```sh
KUBECONFIG=$PWD/.dev/kubeconfig FLINT_CONFIG_DIR=$PWD/.dev/flint FLINT_CLUSTER=kind-flint-dev cargo run -p flint-app
```

Two more development aids work together with `FLINT_CLUSTER`, so screenshots can show views nobody clicked to:

- `FLINT_VIEW` opens a view once the cluster's discovery arrives: a kind (`pods`, `deployments.apps`,
  `widgets.example.com`; the group may be left out), `kind/name` for a cluster-scoped object, or
  `namespace/kind/name`. Add `#yaml` to an object to open its YAML tab, or `#logs` to a pod to open its logs.
  Without `FLINT_CLUSTER` it is ignored.
- `FLINT_APPEARANCE=light` or `dark` forces a theme over the `appearance` setting and macOS.

```sh
FLINT_CLUSTER=kind-flint-dev FLINT_VIEW=demo/deployments/web#yaml FLINT_APPEARANCE=light cargo run -p flint-app
```

## Development cluster

`scripts/dev-cluster.sh` manages a throwaway [kind](https://kind.sigs.k8s.io/) cluster named `flint-dev`, with the
fixtures the cluster tests expect (`scripts/cluster-fixtures.sh`): metrics-server, a `demo` namespace with a Deployment
and the `podinfo` Helm release, and old resourceVersions expired (etcd compacted, API server restarted). Its kubeconfig is written to `.dev/kubeconfig` (gitignored), so your own
`~/.kube/config` is never touched.

```sh
scripts/dev-cluster.sh up         # create it
export KUBECONFIG=$PWD/.dev/kubeconfig
FLINT_CONFIG_DIR=$PWD/.dev/flint cargo run -p flint-app
scripts/dev-cluster.sh down       # delete it
```

## Tests

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Tests that need a cluster are marked `#[ignore]`, so a plain `cargo test` reports them as ignored rather than passed.
To run them, pass `--include-ignored` and point `FLINT_TEST_KUBECONFIG` at the dev cluster only (they fail if it is
unset). They also call `kubectl` with that kubeconfig.

```sh
FLINT_TEST_KUBECONFIG=$PWD/.dev/kubeconfig KUBECONFIG=$PWD/.dev/kubeconfig \
  cargo test --workspace -- --include-ignored
```

They create objects only in namespaces named `m1fix-*` (and one CRD in the `m1fix.flint.dev` group),
wait for them to be deleted again, and can be run back to back. Two tests need more and skip with a
message unless asked:

- The load measurement (`tests/watch_load.rs`, UP-26) needs a prepared namespace named by
  `FLINT_LOAD_NAMESPACE`; see its doc comment. Run it in release mode with `--nocapture`.
- The API-server restart test (`tests/watch_recovery.rs`, UP-27) stops and starts the kind control-plane
  container for about half a minute. Run it on its own, with nothing else using the cluster:

  ```sh
  FLINT_TEST_KUBECONFIG=$PWD/.dev/kubeconfig FLINT_TEST_SLOW=1 \
    cargo test -p flint-core --test watch_recovery -- --ignored --nocapture
  ```

CI (`.github/workflows/ci.yml`) runs format, clippy, docs and the tests above without a cluster. Everything runs on
Linux except the app, which is the only part that needs macOS. The cluster tests run on Linux against kind
(`.github/workflows/cluster-e2e.yml`).

### Checks CI runs

On a pull request, each check runs only when the change touches what it checks: `scripts/ci-changes.sh` sorts
the changed paths into groups (Rust code, the app, the AppImage, dependencies, scripts, workflows), so a
docs-only PR skips the builds and tests and runs only cheap checks such as `typos` and the PR title. A skipped check counts as passed. Ordinary PRs run a smoke
suite: every test compiles and a named subset runs. Pushes to `master` and PRs touching the paths `needs_full` lists
in that script, including the CI files, run the full suite. See
[Which tests a pull request runs](docs/TESTING.md).

- **CI (Linux):** `cargo fmt --check`, and for `flint-core`: clippy with `-D warnings`,
  tests as a separate job per crate, and `cargo doc` with `-D warnings`. For the app,
  `linux (flint-app)` runs its clippy and view tests, and `appimage (x86_64)` packages a release build with
  `scripts/package-appimage.sh` and smoke-tests it with `scripts/smoke-appimage.sh`.
- **CI (macOS), one job, `macos (flint-app)`:** the app's clippy, view tests and docs, and a release build. It runs on
  every push to `master`, on PRs labelled `run-macos`, and on every full-suite PR. macOS
  runners cost about ten times as much as Linux ones, so only work that needs macOS runs there.
- **macOS packaging, `macos-app (dmg)`:** on PRs that touch the DMG packaging, packages `Flint.app` and its DMG and
  runs `scripts/smoke-macos-app.sh` and its self-test (`scripts/smoke-macos-app-test.sh`). Not required.
- **Cluster e2e (Linux):** a kind cluster set up by `scripts/cluster-fixtures.sh`, then the `flint-core` tests with
  `--include-ignored`. Runs on PRs that touch core, on master, and nightly (which adds the API-server restart test).
- **Lint (Linux):**
  - `cargo deny check` (advisories, licenses, bans, sources; config in `deny.toml`);
  - `cargo machete` (unused dependencies);
  - `typos`;
  - `actionlint`;
  - `shellcheck` on `scripts/*.sh`;
  - `scripts/check-module-tests.sh`;
  - `scripts/check-theme-colors.sh` (no hard-coded colors in UI code; see below).
- **PR title:** must be a Conventional Commit, because PRs are squash-merged and release-please reads the subject.
- **Dependabot:** weekly Cargo and GitHub Actions updates. `gpui-kit` is excluded because it is pinned on purpose.

**Unit tests per module:** every source module has unit tests, either a `#[cfg(test)] mod tests` or a
`// module-tests: <file>` line pointing to its test file. `lib.rs`, `main.rs` and `mod.rs` are wiring and are exempt.
`scripts/module-tests-allowlist.txt` lists the modules that predate this rule. The list may only shrink.

**Theme tokens only:** views take every color from the theme (`cx.theme()`). Colors live only in
`crates/flint-app/src/ui/themes/flint.json` (Flint Light and Flint Dark) and `ui/accent.rs` (the orange accent).
`scripts/check-theme-colors.sh` fails on a color literal anywhere else under `ui/`.

## Releases

Releases are cut by [release-please](https://github.com/googleapis/release-please) from
[Conventional Commits](https://www.conventionalcommits.org/) on `master`. Commit subjects and PR titles follow that
format, for example `feat(app): …` or `fix(core): …`.

The type decides what the release notes show. `feat`, `fix` and `perf` are listed; `refactor`, `docs`, `test`, `ci`,
`build`, `chore` and `style` are hidden (`release-please-config.json`). Use `feat` only for something a person using
Flint can see or do. Internal work, such as an action registry, a test-only automation channel or a fake exec
server, is `refactor`, `test` or `chore` (or `fix` when it repairs a bug a user could hit), even when it adds code.

1. Every push to `master` updates an open **release PR** with the next version and the `CHANGELOG.md` entries.
   Below 1.0, `feat` bumps the minor version and `fix` bumps the patch.
2. Merging the release PR tags `vX.Y.Z` and creates the GitHub release as a draft. Releases are immutable once
   published, so the draft stage is when files can still be attached.
3. The same workflow then builds `flint` for Apple Silicon and Intel, combines them into a universal binary, and
   packages `flint-vX.Y.Z-macos-universal.tar.gz`. It also packages that binary as an ad-hoc signed `Flint.app` in
   `flint-vX.Y.Z-macos-universal.dmg` (`scripts/package-macos-app.sh`) and mounts the DMG to check it
   (`scripts/smoke-macos-app.sh`). In parallel it builds an AppImage on x86_64 and aarch64 Ubuntu
   runners (`scripts/package-appimage.sh`): `flint-vX.Y.Z-linux-x86_64.AppImage` and
   `flint-vX.Y.Z-linux-aarch64.AppImage`.
   Each binary also gets a CycloneDX SBOM, and every file comes with its SHA-256 checksum. The build jobs hold a
   read-only token. An `attest` job records build provenance for those 16 files, then a separate `upload` job
   attaches them to the draft.
4. Once every upload has succeeded, a `publish` job checks that all 16 files are on the draft and match their
   checksums, then publishes the release.

Until the first signed release, release binaries are **unsigned** (the app only ad-hoc signed). macOS blocks the
first launch of a browser download until you allow it ([Install from a release](#install-from-a-release)). AppImages stay
unsigned.

After every published release:

1. **The release checklist** ([`docs/RELEASING.md`](docs/RELEASING.md)): the release page is Latest with all six
   binaries and their checksums, and the DMG installs and opens on a clean Mac (UP-80).
2. **Reviews of the shipped build:** usability (install and use it as a new user), product development (is the
   roadmap right?) and market fit (against the tools people use today). Their findings become
   issues.
3. **A refactor pass:** behaviour-preserving `refactor(<scope>): …` PRs that work through the
   [refactor backlog](https://github.com/Sealos/flint/issues/87) and the duplication the release added. Existing
   tests must pass unchanged; add tests first where coverage is thin.

Each milestone also ends with a release review (correctness, UI/UX, performance, feature set, and tests against
[`docs/USER-PATHS.md`](docs/USER-PATHS.md)) before its release is cut.

The version lives in the workspace `Cargo.toml` (marked `x-release-please-version`). The workflow refreshes
`Cargo.lock` on the release PR, because CI builds with `--locked`.

## Documentation

- [Website](https://sealos.github.io/flint/): the static site in `site/`, published by `.github/workflows/pages.yml`
- [Architecture](docs/ARCHITECTURE.md)
- [Terminal-style keymap](docs/KEYMAP.md)
- [Release checklist](docs/RELEASING.md)
- [1.0 launch checklist](docs/release/launch-checklist-1.0.md)
- [Architecture decision records](docs/adr/)

## License

Apache-2.0. See [LICENSE](LICENSE).
