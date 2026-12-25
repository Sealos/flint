# Critical user paths

These are the journeys Flint must never break. Each path has a stable ID. Tests name the path they cover (in the test
name or a `// covers UP-03` comment), and every milestone's release review checks that all of that milestone's paths
have tests and pass.

Paths describe what the user does and sees, not how it is built. When behavior changes, update the path in the same
change.

A path marked **Status: planned** is not built yet. It names the issue and milestone that track it. It does not gate
an earlier release, and gets no tests until it ships. Its tests must pass in the change that removes the marker.

A path marked **Status: not planned** is kept for reference only. Nothing tracks it and it gets no tests.

## How paths are tested

The full strategy is in [`TESTING.md`](./TESTING.md).

| Level | Tool | Used for |
|---|---|---|
| **unit** | `cargo test` in `flint-core` | Pure logic: parsing, merging, policy, redaction, validation |
| **cluster** | `cargo test` with `FLINT_TEST_KUBECONFIG` set to the dev cluster | Anything that talks to the API server |
| **ui** | GPUI test contexts (`#[gpui::test]`) where the pinned GPUI supports them, otherwise launch with `FLINT_CLUSTER` and take screenshots | What the user sees and clicks |
| **manual** | A person, on a clean Mac or a real cloud cluster | Packaging, Gatekeeper, real exec-plugin auth |

**Fixtures:**
- `scripts/dev-cluster.sh up` creates the kind cluster `flint-dev` with namespace `demo`, the `web` deployment and
  service, the `podinfo` Helm release, metrics-server, and some variety (`scripts/cluster-fixtures.sh`): failing pods,
  a Job and a CronJob, a StatefulSet with a PVC, an Ingress, and the CRD `gadgets.fixtures.flint.dev`.
- Scratch kubeconfigs are hand-written per test (unreachable servers, duplicates, broken YAML).
- The fake API server (`flint_e2e::fake_api`, see [`TESTING.md`](./TESTING.md#fake-api-server)) replays responses
  recorded from that cluster, with scripted watches and injected faults, where kind is not available.
- Every run sets a scratch `FLINT_CONFIG_DIR`.

**Safety:** paths are only ever exercised against the kind cluster, never a real one.

---

## M0: Clusters

### UP-01 Launch and see my clusters
- **Given** a kubeconfig with several contexts (several files via `KUBECONFIG`, plus extra paths from settings).
- **When** I open Flint.
- **Then** the sidebar lists every context once, with the first definition winning across files. Long EKS ARNs show a short
  name, with the full context in a tooltip. **No network request is made.**
- On every launch, relaunches included, the main area shows the home screen. Each cluster kept watching (UP-123) has a
  card in sidebar order, read only from its background watch: watching or sign-in needed, problem counts, nodes
  and pods, the Kubernetes version, CPU and memory, and its latest alert. Every other cluster
  is listed as not watched, with Open and Keep Watching; Keep Watching asks for background sign-in consent as the row
  menu does. With no cluster kept watching, every context is listed. The home screen connects nothing. Clusters in a
  set are not grouped.
- Home leads with critical and warning counts, then shows coverage, for example "3 watched · 2 fully checked · 1 sign-in needed"
  (clusters read in part or still starting get a count of their own), then the Kubernetes versions read, for example
  "Kubernetes 1.37 (2), 1.35 (1) · Behind 1.37: homelab · 2 not read yet". Each count is a link, and one of 0 is plain
  text. Critical and warnings go to the first such problem in the list. Not checked, fully checked, partly checked,
  starting, sign-in needed, unavailable, not read yet and each version show only the clusters they count, as cards or in
  the table, with healthy ones unfolded; this replaces any other filter, the sidebar's included. The link is then
  underlined and the Watched heading names the filter with Clear Filters; clicking the link again also clears it.
  Watched shows every watched cluster again and goes to the first. Each name after Behind goes to that cluster's card.
  While a cluster set of more than five is open on Home (UP-83), the counts cover its members only and the links keep
  that set's filter; Clear Filters leaves the set. They say how many members are not watched, and with none watched a
  line saying so stands in their place.
  None of them connects a cluster or starts a sign-in. Each card says how old its data is ("updated just now" while its cluster is read, "updated
  12 min ago" once it can no longer be read), in amber from two minutes on. Cards are ordered worst problem first, then by problem count;
  the Worst first button on the Watched heading switches to the sidebar's order and back.
- A cluster can have a custom name (right-click it, or Rename Cluster… in the palette), kept in `settings.toml` by context
  name; kubeconfig is never written (UP-90). The row's second line still starts with the real name, the tooltip has the
  full context and server, and an unlock or trust confirmation names both. A name that reads like another context's name
  or short name, or another custom name, is not used. Shell tab chips, `FLINT_CLUSTER` and trust keep the context
  name.
- Tests: unit (merge, dedupe, the home screen's cards and list), ui (`ui/workspace_home_tests.rs`, UP-01 e2e).

### UP-02 Launch with no usable kubeconfig
- **Given** a missing `~/.kube`, a `KUBECONFIG` pointing at files that don't exist, or a file with broken YAML. (An
  empty `KUBECONFIG` falls back to `~/.kube/config`, as with kubectl.)
- **When** I open Flint.
- **Then** an empty state names the paths that were searched and the value of `KUBECONFIG`. When a file could not be
  read and no cluster is listed, the main area says so instead: it names each such file with its error, and never says
  that no context exists. Broken files show their file name in the sidebar and the first line of the error, with details
  in a tooltip. Valid files still load. Missing configured files are shown with their path, Copy Path, and Open Settings
  alongside loaded clusters as well. Nothing crashes.
- Tests: unit, ui.

### UP-03 Connect to a cluster
- **When** I select a cluster.
- **Then** it becomes active, shows "connecting", then "connected" with the server version. The UI stays responsive
  throughout. Selecting it from a home screen card or its Open button does the same.
- While it connects, the main area names the server at once and, from five seconds on, the elapsed time and the way
  there: the proxy and where it is set (the kubeconfig's `proxy-url`, Flint's settings or `HTTPS_PROXY`), or a direct
  connection. A sign-in that waits for another one says whose on a second line, at once; a sign-in command still running
  after five seconds is named there, by its program only. The navigation says "Connecting…" until the connection is made.
- The sidebar's **Home** entry (or Go Home in the palette) shows the home screen again at any time. The active cluster
  stays connected meanwhile, and selecting it again returns to the view it was on.
- Tests: cluster, ui (`FLINT_CLUSTER=kind-flint-dev`, `ui/workspace_home_tests.rs`).

### UP-04 Connection fails
- **Given** a context that points at an unreachable server, uses an exec plugin that is missing, not executable or a
  directory, or uses a plugin that hangs.
- **When** I select it.
- **Then** within the timeout I see an error stating the cause in plain words, and I can retry. Other clusters and the
  rest of the UI keep working. The title and the sidebar's badge tell a failed sign-in, a cluster that can't be reached,
  a proxy failure and a failed TLS connection apart, by the kind of error. A plugin that is missing, that fails or that
  still runs at the timeout, and a refused credential, are a failed sign-in. The screen and the row's tooltip say
  through which proxy the connection goes and where it is set, or that it is direct; a proxy's user name and password
  are never shown. **Copy Error** copies the context, its server, that line and the error, with credentials hidden.
  **Open Settings** opens Paths for a plugin not found on `PATH` (a new one applies after a restart) and Network for a
  proxy failure. It is left out where Settings can't help: a plugin the kubeconfig names by a path, a proxy from the
  kubeconfig, and a `settings.toml` that can't be read. A plugin that hangs is killed at the timeout, with anything it
  started; retrying while an attempt runs does not start a second plugin.
- Tests: unit (timeouts, hanging plugin processes, the kind of each error, proxy sources), cluster (unreachable), ui
  (`ui/connection_failure_tests.rs`).

### UP-05 Exec-plugin auth when launched from Finder
- **Given** an EKS, GKE or kubelogin context whose plugin is only on the `PATH` set in my shell rc files.
- **When** I launch Flint from Finder or the Dock and select the cluster.
- **Then** the plugin is found and the cluster connects.
- **And** the window lists my clusters, and those without a plugin connect, while my shell still starts. A cluster with
  a plugin waits for the shell, at most 3 seconds, and then searches the fallback `PATH`.
- Tests: unit (PATH parsing, fallback, programs waiting for the PATH), ui (`flint-e2e/tests/app/exec_plugins.rs`),
  manual (real cloud cluster).

### UP-06 Kubeconfig changes on disk
- **When** a context is added, removed or re-pointed (for example by `aws eks update-kubeconfig`) while Flint runs.
- **Then** the sidebar updates without a restart. If the active cluster is removed, it is deselected with a notice above
  the main area, which stays until I dismiss it or the context returns. A file caught half-written does not make
  clusters flicker away.
- An edit that changes the selected cluster's definition (its context, cluster or user entry) ends its connection, and
  a write reviewed before is refused.
  - If signing in on the new definition runs a program (an exec plugin, or a `gcp` auth provider with a command),
    nothing connects and nothing runs until I click **Connect**. The main area and the row say "Not connected" and that the definition
    changed. The main area shows the whole command as the kubeconfig sets it, with what looks secret hidden, and the
    names of the variables the entry sets; a long one scrolls, by keyboard too. Retry Connection (⌘R) is the same as
    Connect while the question is on screen. Behind Home, Recordings, the Action Log, Settings or a maximized dock it
    brings the question up instead, as picking the cluster's row does.
  - Over an open set and above a YAML edit that is not applied yet, the question is a strip with its own Connect. The
    set stays open and the edit stays as it is.
  - Connect answers for the definition on show only. After another edit it does nothing, and the question is about the
    newest definition. Selecting the cluster again where it is selected shows the question and answers nothing.
    Selecting it from another cluster connects it, as selecting any cluster does. Where Flint itself puts it back as
    the selection, or opens an alert or a problem of it, it is selected with its question still open, or asks now if the
    edit came while it was in the background. Disconnecting it, or its context going and coming back, answers nothing.
  - While the file can't be read, the main area says that instead of asking, and nothing I pick answers. Once it can be
    read, the question is back for the definition then in it, also after I went over other clusters meanwhile.
  - Back on exactly the definition that was connected before, the cluster connects by itself: that program ran already.
    One that never connected is asked about.
  - If the new definition runs no program, the cluster connects by itself. So does one whose auth provider uses a token
    in the entry, such as `oidc`, which is rewritten at every refresh; an entry Flint can't use shows its error. An edit
    that leaves its definition alone (a comment, another context, `current-context`) changes nothing, and a changed
    proxy setting asks nothing.
  - Clusters in the background ask nothing new. A changed definition ends the allowed background sign-in of one kept
    watching, which asks to be confirmed as before (UP-123), and Connect does not allow it again. A member of an open
    set that is not selected waits for its Sign In.
- A path in `kubeconfig_paths` may be a folder with one file per cluster. Its files are read in the order of their names
  (compared byte by byte: `10` before `2`, `B` before `a`), in the folder's place in the list, and the first file that
  defines a name wins. A file that is also listed by itself keeps its own place. A file put in the folder shows its
  clusters by itself, and no sign-in command runs because of it.
  - A new file that sorts before another one can take over a context, or the cluster or user entry it names. A cluster
    whose definition moves to another file of the folder waits until I connect it again, whether it is selected, in the
    open set or kept watching. The main area and the row say "Not connected" and name the file, and the main area offers
    Connect with the command that runs, if one does; a cluster kept watching asks to be confirmed. Its session unlock
    and its allowed background sign-in end, and a write reviewed before is refused, also when the server is the same.
    Back in its file, on exactly the definition that was connected before, it connects by itself again, still locked,
    and a watch still asks to be confirmed. Its shells and log tabs end when the server or proxy is another one; on the
    same server those already open go on. A cluster trusted in Settings stays trusted on its server.
  - An edit within the same file, and the same definition in another file, behave as for a listed file: the cluster
    connects again by itself unless the edit makes it run a program to sign in, and an unlock holds on the same server.
  - Saving a file that gives nothing, such as a note or a sign-in command's own cache, ends no port-forward and no
    running sign-in.
  - A file in it that is broken, half-written or can't be read counts as a listed one does: it is named, what it defined
    stays, and writes to clusters it could redefine wait. A folder that can't be read, or that is gone after it gave a
    cluster, is treated the same: its clusters stay, held, until it is back or its path is removed in Settings.
  - Subfolders, hidden files, editor and lock leftovers and Markdown files are left out. Links are followed. A file that
    shows no sign of being a kubeconfig is named in a quiet "Skipped, not a kubeconfig" line in the sidebar, and holds
    nothing back. The limits are in [LIMITS.md](LIMITS.md).
  - A folder named by `KUBECONFIG` is refused, as `kubectl` refuses it.
- A kubeconfig file that is missing or can't be read is named in a notice above the main area, with Open Settings and
  Dismiss; it says that its clusters are not listed and whether Keep Watching is held back. A dismissed notice returns
  when that file fails in another way, or breaks again after it was read. A default `~/.kube/config` that never was
  there is not announced. The collapsed sidebar marks both.
- A cluster kept watching whose context leaves kubeconfig keeps a row on Home, "Not in kubeconfig since 14:02" with its
  last known counts, and counts as unavailable. Nothing reads or connects it. After the usual grace period it raises a
  coverage alert (UP-124). Stop Watching on the row forgets it. A sign-in command still has to be allowed again after
  the context returns. A cluster watched for this session only keeps a row too, marked so, until it is back or I stop
  it; it is not watched again by itself.
- While a kubeconfig file can't be read, a cluster already gone when Flint started reads "not listed" with that file's
  name, and raises no alert.
- Tests: unit (watcher, `flint-core/src/manager/missing_watch_tests.rs`, folders in
  `flint-core/src/kubeconfig/folder_tests.rs` and `flint-core/src/manager/kubeconfig_folder_tests.rs`, edited sign-in
  programs in `flint-core/src/manager/changed_sign_in_tests.rs`, and random sequences of edits and clicks in
  `changed_sign_in_sequence_tests.rs`), core against the fake API
  (`flint-e2e/tests/kubeconfig_reload.rs`), ui (`ui/watch_gaps_tests.rs`, `ui/connection_failure_tests.rs`,
  `ui/workspace_question_tests.rs`, `app/exec_plugins.rs::up_06_…`), cluster.

### UP-12 Settings change outside the app
- **When** `settings.toml` is edited by hand or by another Flint process, or is malformed.
- **Then** the app picks up the change without a restart. A key it does not know, such as the retired AI exposure
  list, is ignored. A malformed file shows a banner in the app, and Flint trusts no cluster until it parses
  again. Saved watches and alerts are paused until then too: Home, the sidebar, Settings and the menu bar say so, and
  the header reads "Alerts: paused". Clusters watched for this session go on and are named. Settings shows the line, the column and the path, with Reveal File and Copy Path.
- A file that was malformed when Flint started and is fixed later applies after a restart. The app then says to restart,
  and no longer calls the file invalid.
- Tests: unit, ui (`ui/watch_gaps_tests.rs`, `app/m0.rs::up_12_settings_change_outside_the_app`).

### UP-13 Appearance follows macOS
- **When** macOS switches between light and dark.
- **Then** Flint follows live. (The full themes come in M1.5. In M0, dark mode must at least work.)
- Tests: ui.

---

## M1: Browsing resources

### UP-20 Browse a kind with live updates
- **When** I open Pods (all namespaces) on the active cluster.
- **Then** the list shows the same columns `kubectl get` shows, and changes appear within about a second: scaling,
  deleting, a pod going from Pending to Running. Age keeps counting.
- In a 1280 px window with both sidebars open, every default column of Pods and Deployments is in view, CPU and Memory
  included: the namespace, the usage bars and then the name narrow first, and a cut name is whole in its tooltip.
  Columns that still do not fit are reached by scrolling sideways, and the name stays in view while the pane has room
  for it beside the widest other column.
- Tests: cluster, ui.

### UP-21 Find what I'm looking for
- **When** I filter by namespace (one or several), type a text filter, and sort by a column.
- **Then** the list narrows and sorts instantly. The namespace choice is remembered per cluster, and the sort per
  cluster and kind, also across restarts. A remembered sort whose column is gone (a CRD's printer columns changed)
  falls back to the kind's default order.
- Tests: unit (filter, sort, remembered sort), ui.

### UP-22 Browse a CRD
- **Given** a CRD with `additionalPrinterColumns`.
- **Then** it appears in the navigation under its API group, and its list shows those columns.
- Tests: cluster.

### UP-23 Inspect an object
- **When** I open an object.
- **Then** I see its metadata, labels, owners, conditions, related events, and read-only YAML with syntax highlighting.
  `managedFields` is hidden. An object Argo CD or Flux manages says so in the header, naming the application or
  Kustomization or HelmRelease, read from its labels and annotations. A Secret tracked by Argo CD shows only the tool.
  An object a plain Helm release installed names that release (UP-164).
- When something is wrong (a container that is not healthy, a failing condition, a Warning event) that evidence comes
  first: the containers, the failing conditions and the newest three Warning events. UID, resource version, generation
  and finalizers are under Details, closed at first; the finalizers of an object being deleted always show. More than
  four labels start closed.
- While the Overview shows and its cluster is current, the related events are read again every 15 seconds (every minute
  for a cluster-scoped object, whose events are searched in all namespaces; up to 5 minutes apart while reads fail).
  When they can't be read, the pane keeps the last ones, says why and when they are from, and the heading has no number.
  Back on the Overview after a read was due, they say the time they are from until the new ones are there. Of more than
  200 events only some are read: the pane then says that newer ones may be missing.
  Nothing is read while the pane is closed, covered or on YAML, or the cluster is not current.
- The objects it names are links: its owners, its Helm release, a pod's node, what an HPA or ScaledObject scales, an
  `ExternalSecret`'s stores and target Secret. A link opens that object in its kind's list on the same cluster, and Go Back returns. It is
  refused, saying why, when the cluster's connection changed since the object was read, the kind is not served, or
  another object took an owner's name (its UID differs).
- Tests: cluster, ui, e2e (`tests/app/detail_current.rs`).

### UP-24 Switch clusters
- **When** I switch to another cluster and back, and the old cluster is not kept watching.
- **Then** the old cluster's watches stop. Switching back loads fresh data; a cluster kept watching keeps its recent
  lists (UP-78). Log and exec sessions keep running across the switch; a port-forward keeps running only if its
  cluster has keep watching on. One never starts on a connection a click signed in for a fleet action alone (UP-103).
- A switch or a closed set that would end a port-forward says in its question how Keep Watching would keep it: turned
  on, or signed in or confirmed again where it is on and waits for that. Where it could not, the question says nothing.
- A move that would end a running port-forward asks first, naming each one by its quoted cluster and its target, local
  address and remote port; Enter cancels and nothing moves. It asks before a switch (also the first pick, and a pick
  of the selected cluster that leaves a set), Disconnect (which on the selected cluster ends the forwards of every
  cluster not kept watching, an open set's members too), Stop Watching (the session menu, the saved toggle, and Use
  Saved when that turns watching off), turning a cluster's background sign-in off (which ends that cluster's forwards
  even while a choice for the session keeps it watched), closing, replacing or deleting a cluster set (deleting asks
  before anything is deleted), and
  opening an alert or a Home problem on another cluster. An alert opened from its OS notification asks in the window
  too: with no window open, Flint opens one first and asks there (forwards end with the window that ran them, so a
  new one has none). Confirming checks the move again: a forward started while the question was open asks again,
  naming it. With another question open the move does nothing and says so; an alert that cannot ask first, or that
  has no window to ask in, is not opened. Turning background sign-in off is the exception, as turning a consent off
  is the safe direction: only Cancel (or Enter, which cancels) keeps it on. With another question open, or when its
  question closes any other way (its window closes, Flint quits), it is turned off anyway and a notice names the
  forwards that ended. Once confirmed, a row the move ends says what stopped it,
  such as `Stopped by switching to "prod"`. One the core stopped with no such move says `Stopped by Flint` and the rule it follows; a forward its
  gate refuses, as for a context re-pointed in kubeconfig, which must end at once without a question, says
  `Failed` and why.
- Tests: cluster, ui (`workspace_forwards_tests.rs`), e2e (`flint-e2e/tests/port_forward_keep.rs`).

### UP-25 Change the watch mode
- **When** I set the watch mode to "On view", globally or for one cluster.
- **Then** only open views are watched, and the setting persists. Problems are still found without an open view: the
  problem feed's seventeen kinds are watched while the cluster is selected or an open set member, so a Pod Pending for
  longer than its threshold (five minutes by default) shows in the alert center and the set dashboard.
- Tests: unit, cluster.

### UP-26 Large cluster stays smooth
- **Given** 10,000 pods and a burst of updates, such as scaling down 200 pods.
- **Then** scrolling stays smooth, the UI never freezes, and memory stays within the budget recorded in
  [Sealos/flint#8](https://github.com/Sealos/flint/issues/8).
- Tests: cluster (generated load), with numbers recorded.

### UP-27 Recover from a broken watch
- **When** a watch expires (410), the API server restarts, or the network drops.
- **Then** the list re-syncs on its own with a visible "reconnecting" state. It never shows stale data as if it were
  current.
- Tests: unit (410 handling), cluster (restart the kind control plane).

### UP-28 An API that doesn't support Table
- **Then** the list falls back to name, namespace and age columns instead of failing. metrics.k8s.io is polled, not
  watched.
- Tests: unit, cluster.

---

## M1.5: Look and keyboard

### UP-30 Command palette
- **When** I press Cmd-Shift-P (Ctrl-Shift-P on Linux) and type part of an action name.
- **Then** only actions that can run now are listed, each with its category and shortcut, the ones I ran recently
  first; typing filters them as I type, loosely ("opl" finds Open Logs), and the closest match comes first. Quit and
  Close Window come last and are not selected for me, unless what I typed clearly names them: at least three
  characters that start the name or a word in it ("quit", "close w"). A query that only starts a later word ("flint")
  lists every other match first. When a short or scattered query lists only them,
  Enter does nothing until an arrow key selects one. The arrows
  or Ctrl-N and Ctrl-P move the selection, Enter (or a click) runs it where focus was before the palette opened, and
  Esc closes the palette and puts focus back. An action that needs something asks for it next: a cluster, a namespace
  (one I type is fine, and it comes after the listed matches), a kind, a column or a container from a list, or typed text such
  as a label selector; the heading shows what I picked so far, and Esc or Backspace in the empty field goes back a
  step. Open Kind… accepts singulars, plurals and short names from discovery. Cmd-K (Ctrl-K on Linux) opens
  Select Cluster… directly. I can search the displayed name or full context, with recent picks first when the query
  is empty. Esc or Backspace in the empty field closes this direct picker. If an action cannot run, the palette says why and stays open. Switching to another app and back keeps it open. Every menu item is in the palette, so on Linux, where there is no menu bar, it reaches them all.
- Tests: unit (matching and ranking), ui.

### UP-31 Jump to a resource
- **When** I press Cmd-P (Ctrl-P on Linux) and type part of a kind or object name, or a kind and a name ("pods web").
  A discovered short name, singular or plural brings its kind to the top ("svc" for Services).
- **Then** the kinds the active cluster serves and the objects Flint already holds in memory are listed, each row with
  its kind, its namespace/name and its cluster; results come from memory instantly, even with tens of thousands of
  objects, and searching never makes a request to the cluster. The arrows move the selection; Enter on a kind opens its
  list, and on an object opens its kind's list with the object selected and its details shown; when the namespace
  filter hides it, the filter is left as it is and the list says the object is filtered out; when it no longer
  exists, the list says so. Event objects rank after all other matches. Within each of those two groups the exact
  name comes first ("web" finds the Deployment web before web-cfg), and an object matching only by scattered letters
  is left out when another in its group contains the query as a run. Each kind says
  how many of its objects are in memory, and in On view mode the switcher says only watched kinds list their
  objects. Esc closes it and puts focus back. Cmd-Shift-P swaps it for the command
  palette and, on macOS, Cmd-P back; on Linux, Ctrl-P there moves the selection up. With nothing in memory yet it lists the kinds; with no cluster active it says to select one.
- Tests: unit (fuzzy matching, 50,000 objects per keystroke, reading the stores without a request), ui.

### UP-32 Choose light or dark
- **When** I set the appearance to Light, Dark or System.
- **Then** the theme changes immediately and persists. Orange marks only selection, focus and primary actions.
  Status colors stay readable.
- Tests: ui (screenshots of both themes).

### UP-165 Make the text bigger or smaller
- **When** I choose View > Bigger Text (Cmd-=), Smaller Text (Cmd--) or Actual Size (Cmd-0), Ctrl on Linux.
- **Then** the text in every window, shell and log tabs included, changes size by one pixel at once, between 11 and
  22 px (15 by default), with list rows and columns growing with it, and the next start opens at the same size.
- Tests: unit (steps and range, the setting written and read back), ui (the size reaching small text and rows, the
  menu actions applied live and written to `settings.toml`, kept across an appearance change).

### UP-33 Use the app from the keyboard
- **Then** I can move through clusters and lists with the arrow keys, open with Enter, and quit with Cmd-Q pressed twice
  (UP-42). Tab and
  Shift-Tab move focus between the panes: the cluster sidebar, its cluster filter, the navigation, the list, the detail pane (then
  its links to other objects, opened by Enter or Space) and the dock's tab (a text field and a shell keep Tab for themselves). The home screen, a cluster set's list, dashboard,
  External Secrets screen or signed-out members, and the overview with its background sign-in switch (a stop of its own,
  where Space and Enter work it) take their turn there too. On the home screen, the dashboards and a set's External
  Secrets screen Up and Down move between their controls, scrolling each into view, and Enter opens it. Home's first
  controls are the links in its summary, worked by Enter or Space. The header's namespace and watch-mode buttons are not
  Tab stops; they work by mouse and from the command palette. The namespace picker takes focus as it opens, Tab,
  Shift-Tab and the arrows go round its controls, and Esc closes it and returns focus to its button; a dialog closes
  it. The pane with focus shows its cursor with the focus ring. In the sidebar the arrows move between clusters and Enter connects to the one under the cursor (while I am choosing several clusters, Space adds or removes the cluster under the cursor and Enter does nothing); Cmd-Shift-F (or `/`
  with the terminal keymap) moves to the cluster filter; Esc clears it, and with it empty Esc returns to the rows. In the
  navigation the arrows move over sections and kinds, Enter opens a kind (its list takes focus) or opens and closes a
  section, Right opens a section and Left closes it (from a kind, its own section). In a list, Cmd-F moves to its text
  filter, and Esc, Enter or Down there moves back to the rows, keeping the filter. With nothing selected, Down also
  selects the first row and opens it. Enter on the rows opens the selected row; in a narrow window it brings the
  detail back, and Cmd-Shift-B (Ctrl-Shift-B on Linux) returns to the list. Cmd-[ goes back to the kind and
  object shown before, on the active cluster, never to the place already shown.
- Tests: ui.

---

### UP-150 Controls take my mouse presses
- **When** I press a row while the list is updating, a button or tab in the top bar, the top edge of a dock tab or the
  edge of the navigation, or Cmd-click a cluster and press Open Together.
- **Then** the thing I pressed acts: the row is the one I pressed even if it moved, a press on a control never drags
  the window, and the edges of the resizable panes do not take presses meant for what is under them.
- Tests: ui, e2e (real press and release events).

## M2: Logs and exec

### UP-40 Read pod logs
- **When** I open logs for a pod (Logs in its detail pane or its row's context menu, or Cmd-L; UP-47).
- **Then** a tab opens in the bottom dock (or the open one for that container is shown). I can pick a container, follow
  new lines, see the previous container's logs, search with highlighted matches and move between them, and pause
  following, with the number of lines held back shown. Scrolling up stops following; scrolling back to the bottom (or
  Jump to Newest Line) follows again; while it does not follow, the toolbar says "Not following" beside Jump. The tab
  says whether it is connecting, streaming, reconnecting (and which attempt), waiting for a pod that isn't scheduled
  yet or a container that hasn't started (and why, such as `ImagePullBackOff`), waiting for a crash-looping container
  to restart (back-off) or ended, and why in plain words (no permission, can't reach the API server). Show details
  reveals the full error with credentials hidden, and Copy Error copies it under a line naming what was read, the
  cluster and the time. For a permission refusal in the usual form that is who was refused which resource in which
  namespace, as the API server says it. A permission refusal offers Copy Error
  instead of Reconnect. The tab distinguishes an unreachable node from an unreachable API server. Once a stream has
  ended there is nothing to pause. A previous instance whose log cannot be read says so (the container may have
  been removed), with Reconnect, instead of showing the kubelet's answer as a line. The toolbar
  stays one row in a narrow dock (the toggles and Save move into a "⋯" menu), and one notice line at a time shows
  under it. Esc in the search field clears the search, then returns to the lines; Esc in the lines clears the
  selection and never closes the detail pane. Memory stays bounded on chatty pods.
  Reconnect goes on in a new tab beside the ended one, with the same search, filters, exclusions, range and view (not
  the selection, the scroll position or a pause). Its text begins with a line that says when it reconnected, when the
  ended tab's last line was logged and whether lines after that may be missing, so a gap is not taken for silence. It
  also says when the pod was replaced by another one with the same name, or when Flint could not check that. While I
  read further down, the notice line says the same. Reconnect
  reads only on the connection the tab was opened on, and so does every other new read of the tab: another range, Retry
  of one of a workload's streams, or one of its pods' logs. Once anything in the context's definition changed (its
  server, user, credentials or certificate authority, but also a new static token or default namespace), it is refused
  with the reason, and Open New Logs reads the logs on the current connection in a tab that does not claim to go on. A
  tab that was reconnected or given another range is held to its connection while it runs too: at such a change its
  stream ends. After a disconnect an ended tab reads nothing again, and connects nothing, until I connect the cluster.
- Tests: cluster, ui.

### UP-41 Shell into a container
- **When** I open a shell on a pod (Shell in its detail pane or its row's context menu, or Shift-Cmd-E), or on a
  workload (in its first ready pod; UP-47). When a workload has several ready pods, the button and the menu list them
  all, the default marked. When the pod has several containers, the button and the menu let me pick
  one, the default marked with Shift-Cmd-E beside it; a container that is not running is listed but disabled (and
  Shift-Cmd-E says so when it is the default), and a native sidecar is offered like any app container. Shift-Cmd-E
  opens the default container at once. Shell with Command… (beside Shell in the pane, after it in the menu, Open
  Shell with Command… in the palette) asks first what to run: the default shell, `bash`, `sh` or a command I type,
  and in which container when there are several. It names the pod, for a workload the first ready one or the one I
  picked, so it is disabled, saying why, until that pod is known (still loading, or the workload's pods not listed,
  listed before it changed, or failed to list).
- **Then** a tab opens in the bottom dock with an interactive terminal that resizes with the dock and the window.
  Colors, bold, italic, underline, inverse and wide characters show as in other terminals, in both themes, and
  full-screen programs (`top`, `vi`, `less`) work. Tab, Esc, the arrows and Ctrl keys go to the shell; Cmd-C and
  Cmd-V (Ctrl-Shift-C and Ctrl-Shift-V on Linux) copy the mouse selection and paste. The wheel scrolls back through
  the output. Images without `bash` fall back to `sh`. The tab says whether the shell is connecting, running, exited
  (with its exit code) or failed (and why, once, in plain words such as "You don't have permission to open a shell
  in this pod." or "Flint couldn't sign in to the cluster."). When the connection to a running shell breaks, it says
  that anything I started may still be running in the pod. Show details reveals the full error with credentials
  hidden, and Copy Error copies it under a line naming the pod, container, namespace, cluster and time. The output
  stays readable and copyable until I close the tab: Page Up and Page Down scroll it, and Tab moves on to the tab's
  buttons and then to the next pane. Restart Shell
  (Cmd-R on macOS, Ctrl+Shift+R on Linux) starts a new shell in a tab beside it, on the API server the tab was
  opened on: if the context points at another server since, Restart Shell is refused, naming both. It is refused too
  if anything else in the context's definition changed: its user, credentials or certificate authority, or a new
  static token or default namespace. Before it starts, Flint reads the pod: if another pod has
  the name since, it asks, saying so and when that pod was created; Enter cancels, and the shell opens in that pod
  only. It also asks when I may not read the pod, or when Flint never knew which pod the shell was in. If the pod is
  gone, it is refused. A key held or pressed before that question could be read does not open the shell (UP-53). It is
  not offered,
  by button, key or palette, after a failure that would only repeat: no permission, no shell (or not the command I
  chose) in the image, or a pod or connection that is no longer there. With no shell in the image the tab offers the
  container's logs instead, on the connection the shell was opened on and of the same pod: if the context's server,
  user or certificate authority changed since, that is refused, and a pod that took the name is not read. Reconnect in
  that log tab reads the pod that has the name then, as in every log tab. When a shell ends without a status, the tab
  says "Ended, no exit status" and that what I started may still be running. The tab, the tab
  list and the toolbar name the cluster and the namespace the shell runs in, and two clusters never read the same.
  Pasting anything with a line break (one line ending in Return too) into a shell that would run it as it arrives
  asks first. The question shows the whole text, which scrolls and wraps under the context, namespace, pod and
  container. It says what the shell does with it: each line runs as it arrives, and whether the last one waits for
  Return; or, in a shell that takes pastes as one text, that no line runs as it arrives. If the shell changes how it
  takes pastes before I answer, nothing is sent and the tab says so. Of a text over
  20,000 characters or 1,000 lines it says how much it does not show. Text with a control character (such as Ctrl-C;
  tabs aside) asks in every shell, with the character drawn as a symbol or code, and a printed symbol of that kind as
  its code. The text is shown as it arrives: escape characters that are left out are not drawn, and the question says
  so. The question opens by itself, so a key held or pressed before it could be read does not send the paste, as for a
  write (UP-53). Enter cancels, and only the paste
  button sends it. A huge clipboard is refused. If the context is re-pointed at another API server, Flint ends its connection to the shell and says why;
  what runs in it may go on in the pod. A command I choose runs as
  typed, with no shell around it: spaces separate its arguments, quotes keep words together, and `$`, `*`, `|` and the
  like mean nothing. An empty command or an unclosed quote is refused in the dialog. The tab names the command, Restart
  shell runs it again, and one that is not in the container fails naming it, with nothing else tried. The dialog
  closes, opening nothing, if the pod it names is gone or replaced, even by one with the same name, or the connection
  changes. Open lists a workload's pods again, and Flint reads the named pod once more before it sends the command: if
  that pod was replaced, is gone or can't be read (my access may not allow it), nothing is sent and the tab says why.
  Restart Shell of a chosen command makes the same check for the pod its tab was opened in, and says to open the shell
  again from the new pod. A pod replaced after that read is not caught, since Kubernetes takes only the pod's name; the read is at most 2
  seconds old when Flint starts to send the command, counting time the computer slept, and Flint gives up after three
  checks that take longer. The command also runs only on the connection I confirmed it on: once the context has another
  server, user or credentials, Open and Restart Shell send nothing and say to open the shell again. The same command in
  a replacement pod, or on another connection, gets a tab of its own. Flint does not save the command; the cluster's
  audit log may.
- Tests: unit (terminal model, session logic, key encoding, colors, grid size), cluster, ui.

### UP-42 Sessions outlive navigation
- **Then** log and shell tabs keep running when I change views or clusters, and end only when I close them (the tab's
  close button, or Cmd-W wherever focus is while the dock shows a tab; with no tab shown, Cmd-W closes the window,
  and Shift-Cmd-W always does). Closing a tab whose shell still runs asks first, naming its pod, namespace and
  cluster; Enter and Escape keep it, and only Close Shell closes it. Closing ends Flint's
  connection to the shell and sends the pod nothing, so a command still running in it may go on in the pod: the
  question says so, and so do the ones before quitting, closing the window, disconnecting a cluster and applying a proxy
  while a shell runs. A closed tab frees everything it held. Closing the window (Shift-Cmd-W, its close
  button, or Cmd-W with no tab shown) or quitting (Cmd-Q) while a shell runs, a log tab follows or a port forward
  runs asks first, naming how many sessions end and how many forwards stop. An unapplied YAML edit joins the same
  question, so it is one prompt, never two. Enter and Escape cancel, and Cancel keeps everything running; confirming
  needs the Quit or Close Window button (a click, or Space when it has focus). With none running, nothing is asked:
  closing is immediate, and the first Cmd-Q (Ctrl-Q on Linux) shows "Press ⌘Q again to quit" in the middle of the
  window, naming the key as bound. A second press within 2 seconds quits; after that the message is gone and the next
  press starts over. Holding the keys down never quits. Choosing Quit in the app menu, the command palette or the tray
  needs no second press.
  Quitting from outside Flint (the Dock icon's Quit, or logging out of macOS) is not asked about, stops the forwards
  and loses any unapplied YAML edit. Clusters kept watching stop too: with nothing else to end, the Cmd-Q message
  says so ("Press ⌘Q again to quit and stop watching 5 clusters") and the second press quits without a question.
  With something else to end, or started between the two presses, the question opens instead and names them. Quit from
  the app menu, the palette or the tray asks even when only watching stops, and
  closing the last window leaves Flint running with no window (UP-159). Cmd-J shows and hides the
  dock, and its height is remembered. A button beside Hide maximizes the dock and restores it. A cluster's "2 live"
  in the sidebar shows the dock on what is open on that cluster, also when hidden, without selecting it; again goes to
  the next one. Its tooltip says what ends its port forwards. **Close Ended Dock Tabs** closes every log and shell tab
  that ended or failed, and none that runs. Every tab names its cluster beside its title, except Port Forwards, which holds
  every cluster's and names each over its forwards (UP-70), and two clusters never read the
  same. The cluster's name leads with its colour tag, if it has one, also in the tab list, a shell's toolbar and the
  port-forward form; an open shell has the tag's strip along its top. The questions before a paste, closing a running
  shell, stopping forwards, disconnecting and a move that ends forwards show the marks of the clusters whose sessions
  or forwards end, each on the server it runs on; Disconnect leads with the cluster it disconnects. Setting or clearing the tag shows at once. The tag is
  that of the server the session runs on, so a context pointed elsewhere lends no colour to an older tab. When another
  cluster is selected than the one a shell runs on, its toolbar says "Not the selected cluster"; with a set open it
  says when the shell is not on the selected row's cluster, or not on a member. Log and shell tabs lead with a kind icon and use the same title pattern, such as `web-1 · app`; a
  shell's title leads with its namespace, such as `demo/web-1 · app`. Previous logs add `(previous)`, and copies are numbered, such as `web-1 · app #2`. With many tabs, the tab I open
  or show stays in view, also when the window is resized, and the tab list (Shift-Cmd-J, or the button at the
  strip's end) shows every tab with its kind, cluster and status. For a shell the status says how it ended: its exit
  code, "disconnected" after I disconnect its cluster, or in short why it failed ("no permission", "connection
  broke"). A tab whose session is still starting has a hollow dot. Accessible tab labels also name the kind and the
  status.
  Opening the same logs or shell again shows its tab while it runs. Once it ended or failed, a fresh tab opens
  beside it, and Reconnect (logs) or Restart Shell starts it again in a new tab beside it, keeping the ended one's
  output. A failed tab shows its plain headline, with the server's own text behind Show details (also in the command
  palette as Toggle Tab Error Details) and in Copy Error. An empty dock says
  how to open logs or a shell. Log tabs share one memory budget (`log_total_mib`): over it, the tabs I looked at least
  recently drop their oldest lines first, never the one shown, keep streaming, and say "Older lines dropped to save
  memory". An ended tab can give back all its lines, and then says "All lines dropped to save memory."
- Tests: unit, ui.

### UP-43 Spot errors in a log stream
- **When** I follow a pod's logs and turn timestamps on and off.
- **Then** error lines are marked in the error color and warning lines in the warning color, in both themes.
  A level the line states decides: a JSON or logfmt `level` or `severity` field (by name, such as `err`, `crit` or
  `warn`, colour codes aside, or by the syslog or pino number; of several, the most severe) and klog's leading `E`,
  `F`, `W` or `I`. A number from 0 to 3 is read as syslog's unless the line has a verbosity field `v`; zap's numeric
  levels, which Flint cannot tell apart from these, are read as syslog too. A JSON line that states no level is
  judged by its message and error fields only, a non-empty error field being an error. Any other line that states
  none is judged by its words, ignoring case and on whole words: `ERROR`, `FATAL`, `panic`, words ending in
  `Exception` or `Error`, and a non-empty `err=` field are errors, `WARN` and `WARNING` are warnings. `CRITICAL`,
  `crit`, `alert`, `emerg`, `EMERGENCY`, `DPANIC`, `SEVERE` and logrus' `ERRO` count where they stand as a level
  (`[crit]`, `CRITICAL:root:`), not in running text, and so do `INFO`, `DEBUG`, `TRACE` and `NOTICE`, which anywhere
  else say nothing about the line. An error field whose whole value is null, empty, false or 0, and "no error
  found", are not errors. One word in brackets may stand between a time and the level, as logback writes its thread
  (`12:00:00 [main] INFO`); without a time before them, brackets are ordinary text. A level word
  in the thread's name does not count when the level follows it. A level field Flint does not understand never makes a line harmless. When in doubt a line
  is an error, or has no level and is counted (UP-48). Timestamps appear and disappear without reloading the
  stream; they show muted, in local time to the millisecond (the toggle's tooltip names the zone), all one width,
  with the full timestamp on hover and in copies and saves, and a dated separator where a day begins. Wrapped lines hang past the timestamp. Searching keeps the highlighting, and the current match
  stands out from the others.
- Tests: unit (pattern matching), cluster, ui.

### UP-44 Select and copy log lines
- **When** I select a range of lines, with the mouse or Shift and the arrow keys, and press Cmd-C.
- **Then** exactly those lines are copied as they appear, with timestamps only if they are shown, and without
  redaction. Following pauses while I select.
- Tests: ui.

### UP-45 Follow a workload's logs
- **When** I open logs for a Deployment, StatefulSet, DaemonSet, ReplicaSet or Job (Logs on its row or in its detail
  pane, or Cmd-L), or for a label selector (Open Logs by Label Selector in the palette, which asks for the namespace
  and then the selector).
- **Then** one tab, titled `Deployment/web` for a workload or `-l app=web` for a selector, shows the lines of every
  matching pod and container, merged into one timeline by timestamp (the default) or grouped by pod (Grouped, key G, or
  Group by Pod in the view menu), switched at once without reopening. Merged follows the newest line; Grouped follows
  the end of the view; a line that lands above what I am reading does not move it. If a container was named, the title adds it as ` · app`.
  Each line is prefixed with the part of the pod's name that tells it from the others, and its container when it
  has several, in a colour of its own. The
  full pod and container are on hover and in copies, and the prefix can be hidden. Pods that start, restart or replace deleted ones are followed without
  reopening the tab. A pod whose stream fails does not stop the others, and the tab shows how many streams are
  live, failed or not read. A stream is read when its log was opened and it streams, or when it ended cleanly;
  everything else is not read, and counts once. The tab's dot is green only while everything is read. It shows
  connecting while the rest only opens for the first time, and amber as soon as a stream failed, was refused,
  reconnects after an error or waits for a free stream, until that stream is read: Retry alone does not clear it. A
  container that restarts without an error stays as it was. The tooltip and the tab list say how many ("Streaming,
  1 stream failed, 2 not read"), also while another tab is shown. The merged tab of a cluster set says the same for all
  its clusters, and a cluster that has not answered, was refused or reconnects after an error is not read as a whole. In a dock too narrow for the counts, a warning sign with the number of streams not read
  stays on the toolbar and opens the list of streams with Retry, which the "⋯" menu has too. Search, severity, timestamps and selection work as for one pod.
- Tests: unit, cluster, ui.

### UP-46 Save logs to a file
- **When** I save a log tab's lines: all of them (Cmd-S), the search matches (Shift-Cmd-S), or the selection
  (Option-Cmd-S), also from the Save menu (inside the "⋯" menu in a narrow dock) or the palette.
- **Then** a confirmation says which lines will be written and how many ("All 12,345 lines shown", "17 matching
  lines", "3 selected lines") and that the file is not redacted. When the range was changed and the new one has
  delivered nothing, it also says that the lines are from an earlier read, and the range button is marked as not
  applied. While lines are selected, the notice names the key that saves the selection alone. After the confirmation, the native
  save dialog writes them as shown, with timestamps only if they are shown (in full), and the tab says how many lines
  went where.
- Tests: unit, ui.

### UP-47 Logs and a shell from any pod or workload row
- **When** I right-click a pod or workload row (Deployment, StatefulSet, DaemonSet, ReplicaSet, Job), or select it
  and press Cmd-L, Shift-Cmd-L or Shift-Cmd-E (also from the palette).
- **Then** the row is selected and its menu offers Logs, Previous Logs (pods) and Shell: a pod's logs and shell, a
  workload's logs of all pods (UP-45) and a shell in its first ready pod. When the pod has several containers, each
  entry picks one, the default container marked (Previous Logs lists those that restarted); the keys open the default
  container at once. Each opens its dock tab, or shows the one already open. A workload's shell opens in a pod listed
  when I ask, never in one listed earlier. Chosen before the row's pod has loaded, an entry waits for it, says so,
  and gives up after 30 seconds; a tab that opens late does not take focus from where I went meanwhile, nor hide the
  dock tab I am typing in. What does not apply is disabled, with the reason under it in the menu, and on the pane's
  buttons both in their tooltips and in a caption under them that I can read without hovering (Logs and Shell stay,
  disabled, when the pod could not be fetched, and while the cluster is not connected): a pod that never restarted
  (Previous Logs), a workload with no ready pod (as last listed, until it changes), a pod that finished or is being
  deleted, a pod or workload that was deleted (Shell), or a cluster that is not connected. An action that cannot run
  anyway (a key, or a wait that ended badly) says what and why in one sentence ("Can't open a shell: no pod of
  Deployment web is ready.") in a strip with a warning icon above the dock, covering nothing, until the next one
  opens, I select something else, or ten seconds pass.
- Tests: unit, cluster, ui.

### UP-48 Filter a log to what matters
- **When** I search a log tab and turn on "Matching" (M), choose the levels to show (All Levels, Warn+ for warnings
  and errors, or Errors Only; E steps through them), or both, and choose how many lines of context to keep around
  each line (0 to 10 from the toolbar, up to 100 from the palette).
- **Then** the tab shows only the lines that match (and are of a level shown), with the context
  around them, and keeps doing so as lines arrive; the toolbar counts them against the buffer ("12 of 1,234
  lines"), and says how many lines it left out that state no level at all ("40 with no level"), since they may be of
  any. Flint's own notice that lines may repeat stays under every level. A filtered tab with nothing to show says
  why and that new lines show as they come. Next and Previous
  Match, selecting, copying and saving work on the rows shown: Save writes them, Save Matching Lines the matches
  among them. Turning the toggles off shows every line again; so does "Matching" while the search is empty. A full
  buffer (100,000 lines) is filtered without the tab stalling: what was shown stays until the filter is ready, and
  the toolbar says it is filtering. In a narrow tab the toggles move to the More menu, which scrolls in a short
  window. Exclude (X, the crossed-out eye beside "Matching", or the More menu) opens a field under the toolbar: lines
  containing its text are hidden as they arrive, together with "Matching" and the levels, and are left out of the
  context around other lines, of copies and of saves. Lines are hidden only while the field is open; closing it shows
  them again and keeps the text for the next time in that tab. With ".*" the text is a regular expression, so
  `healthz|readyz` hides both; a pattern that cannot be used says why and hides nothing. With ".*" (Alt-Cmd-R) the search is a regular expression for highlights, Next and Previous Match, Save
  Matching Lines and "Matching"; an invalid or oversized pattern matches nothing and says why beside the search.
- Tests: unit, ui.

---

## M3: Editing and actions

### UP-50 Edit with inline validation
- **When** I edit an object's YAML.
- **Then** a syntax error is underlined as I type, at its line and column, and so are schema errors from the
  cluster's OpenAPI v3 schema for the object's kind: unknown fields, wrong types, missing required fields and values
  outside a field's list. Hovering shows the message. The bar under the toolbar says Error or Warning and names a
  problem; clicking it, or Enter on it, puts the cursor on that line, opening a fold over it. With several, Next and
  Previous (also Next YAML Problem and Previous YAML Problem in the palette) step through them. Messages name fields
  and types, never a value. The check is advisory: Review still runs the server's dry run, which decides, and nothing
  is written while I type.
- **And** whenever fields are not checked, the edit bar says that only the syntax is, with why on hover: the schema is
  still being read or could not be read (a document over 16 MiB is not), it has none for the kind or names no fields
  for it, a field is named only by one of its alternatives, the text does not parse, the checker refuses it (a
  duplicate key, a second document), or the text names another `apiVersion` or `kind` than the object opened.
- **And** each edit reads the cluster's schema index by `GET`. The document it names is kept for that cluster's
  connection and read again only when the index names other content, or on a new connection. An edit kept open while
  its cluster reconnects to the same server reads the schema again, saying so until it has, and keeps its text.
- The text is checked once typing pauses, and underlines below an edit move with their lines until then. YAML that
  parses but that the checker reads more strictly than the server (a duplicate key, a second document) is a warning,
  not an error, and numbers as keys are taken as the server takes them. Incremental tree-sitter parsing stays in #31.
- Tests: unit (validator), cluster (the dev cluster's schema), ui.

### UP-51 Review and apply
- **When** I press Review, then Apply.
- **Then** I see a diff from the server dry-run, then the change is applied. Webhook or policy rejections are shown
  before anything is applied.
- A Secret opens with its values masked. A value I leave masked keeps what the cluster has; only the keys I add,
  change or remove are sent, and the diff names those keys without showing any value. A changed `data` value must
  be base64; plain text goes under `stringData`, and the notice above the edit says so. Plain text can be valid base64
  too, so the review and the confirmation say of each `data` key I changed that it was read as base64 and how many
  bytes it decodes to, and warn when those are not text, never showing the value. A mask under a key the cluster does
  not have is refused, and so is an Apply after someone else changed the Secret since my review.
- An edit I have not applied is kept only while Flint runs. Cancel, leaving the view or closing the window asks
  first (Cancel on an unchanged edit closes at once), but quitting from the Dock menu or logging out does not, and
  the edit is lost; Flint does not save drafts.
- Tests: cluster, ui (`workspace_unapplied_tests.rs`).

### UP-52 Someone else changed it
- **Given** the object changed after I opened it.
- **When** I apply.
- **Then** Flint refuses to overwrite, and offers to reload and diff again.
- Tests: cluster.

### UP-53 Destructive actions are deliberate
- **When** I delete, scale, rollout-restart, cordon, uncordon or drain from a row's context menu.
- **Then** a confirmation names the cluster, server, namespace and object, after any GitOps warning. Where the
  answer can't be taken back, or the question can open by itself for several clusters, its button must be used and
  Enter cancels, as for Delete, Drain, every change to 0 replicas (a scale to 0, a KEDA hold at 0, an apply whose
  reviewed object sets a workload's replicas to 0 from another count or holds a KEDA target at 0, an apply to a kind
  whose replica count can't be located) and every fleet plan (UP-100). Where Enter confirms, the confirmation opens
  with the focus ring on that button, on its text where the button can be disabled, or in its field; with the ring on
  Cancel or a third button, Enter presses that one. The footer of each confirmation with a choice says what Enter
  does, except while its button is disabled or an editor has focus. A confirmation opens once its review is in, so a
  key meant for something else can reach it. Such a key confirms no write: one that was down already when the dialog
  was drawn, repeated or let go, one pressed with a modifier, or one pressed before the dialog has been fully visible in
  front for half a second. When I switch to Flint with a confirmation open and press Enter or Space within two seconds,
  the first press may do nothing, as it could be a key still held from the other application; the next one works once
  the dialog has been in front for half a second. A key held on from before the dialog
  does not cancel it either. Escape, a newly pressed Enter where Enter cancels, Cancel and the mouse answer at once, and
  later Space presses the focused button, as everywhere. Scale asks for
  the count first and shows from and to; it applies to Deployments, StatefulSets, ReplicaSets, ReplicationControllers,
  and custom resources whose definition declares a `scale` subresource with replica paths Flint can read (the field
  its definition names at review is patched on the object itself, so the review's field is the one written). A
  confirmation left open closes, saying why, once the object is replaced, its row leaves the selection or, for Scale,
  its count changes. Drain first offers two unchecked options (delete emptyDir data, force pods without a controller),
  each saying what is lost; completed and failed pods are removed whatever they say. Drain's warning also names
  GitOps-managed pods it would evict. Each action rechecks the live object first. If the object changed, nothing is
  run again: a new review opens, saying so. A delete removes only the version reviewed: changed since in any way, a
  status update too, it deletes nothing and a new review opens. A running drain's strip says where it is, pod by pod:
  the pod being evicted, how many were tried, evicted and blocked, then how many are still terminating. Drain reports
  what it did, naming the node and its cluster, also when it stopped early: cordoned, evicted, blocked and why (a
  PodDisruptionBudget is the reason, named when the server names it), skipped, not tried (also the listed pods when
  the node check after listing stops it), may still be terminating. After a scale to another count, a rollout restart or
  an applied YAML edit that changes the spec of a Deployment, StatefulSet or DaemonSet, a strip follows the rollout by
  reading the object only (never writing again), through the connection the change was confirmed on: it says how far the
  rollout has got, in the window the change was confirmed in, with Stop Following for that rollout alone (and Stop all
  (N) for that window's rollouts once it follows more than one; other windows' rollouts go on). A notice then
  says it finished, failed (in the controller's words), is stuck after 10 minutes, or was not rolled out: a new pod
  template on a paused Deployment, or on a StatefulSet or DaemonSet updated OnDelete, keeps the old pods until it is
  resumed or they are deleted. An edit of metadata only, or a scale to the same count, is not followed. Following stops,
  saying why, if the object is changed again, replaced or deleted, or the cluster is locked, disconnected or its
  connection changes; it stops silently on Stop Following or Stop all, when a newer write of the object goes through, or when
  the window closes. A write that went through says so for a few seconds. One that did not end well (its rollout failed,
  got stuck, was not rolled out or could not be followed to its end, or the cluster stored something else than I
  confirmed) keeps a row of its own in every window, above the rollouts followed, until I dismiss it or the same object
  is written again on the same server, alone or by a fleet run: another write neither replaces nor covers it, and
  starting a Job from a CronJob does not write the CronJob. Past five the rest are counted, with Show All and Dismiss
  All. Its Open shows the object on its cluster, while that
  is at the server the change was made on, and Tab reaches both.
- Tests: cluster, ui (`write_confirm_tests.rs`), e2e (`rollout_follow.rs`: a rollout that finishes, fails or stalls; a template held by a paused
  Deployment or an OnDelete StatefulSet; metadata-only edits and same-count scales not followed; a disconnect, a new
  connection, a read answered after a disconnect and a dropped follow stop it).

---

### UP-54 Protected clusters are read-only
- **When** I connect to a remote cluster I have not trusted, and try to edit, delete, scale, restart, drain, exec or
  port-forward.
- **Then** the action is disabled and says the cluster is protected, with an Unlock button in place. Browsing, logs and
  details work as usual. A cluster whose API server kubeconfig names by a loopback address or name (kind, Docker
  Desktop, OrbStack, minikube on macOS) starts unlocked. One on another address stays protected even if it runs on
  my machine, such as minikube's Docker driver on Linux (`192.168.49.2`): I trust it once.
- Tests: unit (core refuses writes on protected clusters), ui, e2e. Shell and the resource actions (UP-53) are
  gated today; the rest join the same gate as they are built.

### UP-55 Unlock or trust a cluster
- **When** I unlock a protected cluster, or mark it trusted.
- **Then** an unlock asks once, naming the cluster and its server, and lasts until Flint quits; the sidebar shows an open
  lock, and Lock Again relocks it. Trust lasts across restarts and is pinned to the server URL: if the context is
  re-pointed, the cluster is protected again.
- Tests: unit (settings, pinning), ui, e2e.

---

### UP-56 See only the kinds in use
- **Status:** built (#194).
- **Given** watch mode All, and a cluster where Replication Controllers, most of the Network section and two CRD groups
  have no objects.
- **When** I connect, wait for the lists to load, and look at the resource tree.
- **Then** each section lists only its kinds with at least one object anywhere in the cluster, and ends in a dimmed
  "… N more" row that expands in place. For kinds watched across the whole cluster, changing my namespace filter
  changes nothing. A collapsed section's count is its kinds in use; a section with none in use shows only its
  "… N more" row. A collapsed section holding problems also shows a pill with their number in the worst severity's
  colour (`+` when some checks couldn't run, `?` when none could), naming the kinds; the External Secrets entry shows
  its four kinds' count the same way. The two empty CRD groups fold into one "… 2 empty groups" row at the end. Kinds I may not list sit
  under "N more" with the dimmed "cannot be listed" text and red dot, and hovering says why. No counts appear next to
  names. Cmd-P still finds every hidden kind, and opening one keeps it visible until I navigate away. The expanded
  rows are remembered per cluster.
- Tests: unit (`kind_use`, `nav_fold`), ui (`nav_tests`), e2e (`kinds_in_use`, fake API server).

### UP-57 The tree follows the cluster without jumping
- **Status:** built (#194).
- **When** I connect and the lists are still loading, then create the first Job in a cluster that had none, and later
  delete the last Gadget while the tree is open.
- **Then** while a kind's first list is loading or failing (other than forbidden), it stays shown; it folds at most
  once, after its first list finds nothing, and a watch that reconnects changes nothing. Jobs appears at once.
  Gadgets stays where it is until I connect again or switch back to the cluster. A kind I may list only in some
  namespaces is in use when the namespaces my filter names have an object of it. In a cluster set, a kind shows when
  any member has an object. With watch mode On view, the full tree shows as before, and no extra requests are made.
- Tests: unit (`kind_use`, hub and engine counts), ui (`nav_tests`), e2e (`kinds_in_use`, fake API server: slow
  first lists, reconnects, request log).

### UP-58 Read workload health at a glance
- **Status:** built (#196).
- **When** I open Deployments, StatefulSets, DaemonSets, ReplicaSets or Replication Controllers.
- **Then** one Ready column shows "ready/desired" with a dot: green when all are ready (also "4/3" during a surge),
  amber when some are not or when none are yet while it rolls out, red when none are and it is not rolling out, grey
  and dimmed at 0/0. "· 3 current" shows only when current differs, and hover shows the kind's details (up-to-date
  and available for Deployments). Sorting by Ready puts red first, then amber, green and grey, each by the share ready
  (grey by name alone), then by name. During a rollout the cell shows a static ↻ and "rolling out", with no animation; a paused Deployment
  says "paused"; a Deployment past its progress deadline turns red with the condition's message on hover. Wide adds
  the server's raw columns next to Ready. Jobs and CronJobs keep their own columns.
- Tests: unit (`replicas_tests.rs`: status rules per kind, rollout, paused, stuck, surge, sort order; `table_replica_tests.rs`,
  `view.rs`, `combined_tests.rs`), ui (the dot,
  dimming, sort, Wide and cluster sets), e2e (fake API server with full objects and a rollout:
  `core.rs::ready_follows_a_deployment_through_a_rollout`, `app/workload_ready.rs`).

### UP-59 Old ReplicaSet revisions stay out of the way
- **Status:** built (#197).
- **Given** Deployments that have rolled out many times, one rollout still scaling its old ReplicaSet down, and one
  orphan ReplicaSet scaled to 0.
- **When** I open Replica Sets.
- **Then** the header says how many old revisions are hidden (for example "84 old revisions hidden") with a Show
  toggle, also reachable by keyboard. An old revision is a ReplicaSet whose controller owner is an `apps` Deployment
  (by its owner reference, never its name) with 0 desired and 0 current replicas. Only ReplicaSets with pods wanted or
  still running, and the orphan, are listed. A text filter that matches an old revision shows it dimmed. Opening one
  by name (switcher, link) shows just that row without changing the setting. Show is remembered per cluster in
  `state.toml`. Cluster set lists do not hide revisions.
- Tests: unit (owner, group and replica rules, header text, remembered preference, core row owner), ui (hide, search,
  toggle, keyboard, named open, unapplied edit, focus).

M3 used every number in the 5x block, so its later paths continue at UP-121.

### UP-121 I can only access one namespace
- **Given** an identity whose RBAC allows it to work in namespace `demo` only, on a cluster that is not protected.
- **When** I select an object and open its row menu or the detail pane.
- **Then** each action the cluster clearly forbids (Edit, Delete, Scale, Rollout Restart, Cordon, Uncordon, Drain, Logs,
  Shell) is disabled and names the missing permission, with the resource's API group and the object's name when the
  check had one, for example "your access does not allow delete on deployments.apps named web in demo". A workload's Logs refused for
  several pods name none of them. A check that fails or times out does not disable an action by itself, and the API server decides
  any action left enabled. An answer never outlives the connection it came from: after a re-pointed context or a
  changed definition the actions are enabled until the cluster answers again. Port-forward joins this list when it is
  built (UP-70).
- Tests: unit, e2e (fake API server, `a_namespace_limited_identity_sees_what_it_may_do`,
  `a_repointed_context_does_not_reuse_an_answer`, `a_changed_definition_does_not_reuse_an_answer`,
  `a_provisional_context_sends_no_check`, `a_namespace_limited_user_sees_forbidden_actions_disabled`).

## M4: Curated views, metrics and the resource diagram

### UP-60 Understand a workload at a glance
- **When** I open a pod, deployment or node.
- **Then** I see container states and restarts, rollout progress, endpoints, and node capacity and allocation.
- Tests: cluster, ui.

### UP-61 See resource usage
- **Then** pod and node lists show CPU and memory from metrics-server, refreshed about every 15 s. If metrics-server is
  missing, the columns are hidden and a hint is shown. When the metrics cannot be read, the columns stay with every
  value unknown, and the list and each cell say why: no permission, a failed read with its error, too many metrics, or
  a feed that stopped. A cluster set's list names the clusters behind each reason.
- A workload's totals say when they leave out some of its unfinished pods, such as "2 of 5 pods reporting", in its
  detail pane and in the list cell's tooltip. A pod's pane says why it has no reading: not running, finished, or not
  reported.
- Tests: e2e (fake API server: `flint-e2e/tests/dashboard_usage.rs`, `telemetry.rs`, with and without metrics-server), e2e (`tests/app/m4.rs`, the hint), ui (`ui/list_usage.rs`).

### UP-62 See how a namespace's workloads fit together
- **When** I open the diagram for the `demo` namespace.
- **Then** I see each Deployment around its ReplicaSets and their Pods, StatefulSets and DaemonSets around their
  Pods, and CronJob, Job and Pods on three levels. Each node has its status color. Clicking a node opens its detail
  view. No API request is made beyond the watches the diagram needs. This holds in both watch modes.
- Tests: unit (tree from owner uids), cluster (mode All and On view), ui.

### UP-63 The diagram follows the cluster
- **When** I scale or roll out a deployment while the diagram is open.
- **Then** pods and ReplicaSets appear, change color and disappear within about a second. Objects whose owner is not
  in the namespace, or that have no owner, are shown on their own, not hidden.
- Tests: cluster, ui.

### UP-64 A large namespace stays readable
- **Given** a namespace with hundreds of pods, old empty ReplicaSets and many finished Jobs.
- **Then** empty ReplicaSets and finished Jobs start collapsed, a group of more than about 50 pods shows a count,
  and past the node limit the rest is one summary node. The diagram opens and scrolls without freezing the UI.
- Tests: unit (collapsing, limits), cluster (generated load), ui.

---

### UP-65 See what's wrong when I connect
- **When** I connect to a cluster, or pick Overview in the resource tree.
- **Then** the dashboard shows counts of failing pods, not-ready nodes, recent Warning events, pending PVCs, failed Jobs
  and workloads short of replicas, plus separate counts for HPA, KEDA, Karpenter and External Secrets problems when
  present (UP-133, UP-136, UP-137, UP-141). Clicking a count opens a list filtered to the relevant objects. Counts update live.
- Under the counts, the problems are listed most severe first, those of one controller as one row with their number.
  The top 20 rows show, and View all shows the rest. Suppressed problems are in neither, so the list says how many
  there are and **Show Suppressed** opens them (UP-124).
- A row says how long ago its newest problem started only where that is known: a pod, node, Job or workload records
  it, a crash loop or OOM kill says when the container last exited, and a stale External Secret when it last synced.
  Autoscaler and GitOps problems give no age yet, nor does a row of several while one of them is undated. A row has the menu a Home row has (the menu button, or `Shift-F10`), and keeps the keyboard
  focus as other problems rank above it.
- The namespace filter is off on the Overview, which covers every namespace: the sidebar's problem counts do too,
  `0` does nothing there, and Set Namespaces says that it changed the lists' filter.
- Tests: unit (problem rules), ui, e2e (fake API server).

### UP-66 See how full the cluster is
- **When** metrics-server is installed and I look at the dashboard's usage tiles.
- **Then** I see CPU and memory used against allocatable, and requests and limits against capacity, per node and in
  total. I can choose a time window for the CPU and memory sparklines and see how much history this cluster keeps; the chosen range is marked on its button, a dashed line shows the threshold, and the keyboard reads each chart (`Left`, `Right`, `Home`, `End`, `Esc`). Without metrics-server the
  tiles say how to install it. What is left of each resource leaves out cordoned and NotReady
  nodes; node taints are not looked at. CPU and memory say what no pod requests ("unrequested"), with a mark on the
  bar where live usage is; usage is left out once its samples are old, or while the cluster is not being read. The history charts come next, then the nodes: the five most allocated and those left out,
  until **Show All**. A node's row opens it, and says its limits. A note says how many are left out and how many of them the node table does not
  show, and the table marks the others.
- Tests: unit (ring buffer, aggregation), e2e (fake API server: `flint-e2e/tests/dashboard_usage.rs`; the growing sparkline:
  `flint-e2e/tests/app/dashboard_usage.rs`), ui.

### UP-67 Set warning thresholds
- **When** I open Settings > Thresholds and type a global value (CPU %, memory %, Warning events in the
  last hour, seconds a pod may stay Pending, seconds an autoscaler may stay at its limit), or open Settings > Cluster
  overrides, add an override for this cluster
  and set CPU warnings at 80% for it alone, then press Save.
- **Then** this cluster's tiles warn from 80%, other clusters keep the global value, and `settings.toml` holds the
  typed values (`[thresholds]` and a `[[thresholds.clusters]]` entry pinned to the cluster's server). An empty field
  follows the level below. A number outside its metric's range, or not a whole number, stays in its field with the
  reason under it, and Save is blocked until I fix it or revert. Cluster overrides lists only the clusters whose
  thresholds, desktop alerts or watch mode differ from the global settings, with a Reset per row that clears all of
  that cluster's overrides. The Alerts menu's Pending Pods submenu writes the same keys. From the keyboard, Tab
  reaches each field, Enter opens it for typing, Enter enters the number and Esc drops it.
- Tests: unit (settings writes, range validation, override rows), ui (`settings_thresholds_tests.rs`), e2e
  (`flint-e2e/tests/app/settings.rs`).

### UP-68 Follow recent activity
- **Status:** built (#101).
- **When** a rollout starts or a Warning event fires while the dashboard is open.
- **Then** it appears at the top of the activity feed within seconds, and clicking it opens the object. A
  Deployment's rollout is one row that moves from started to progressing to complete (or stalled, once the progress
  deadline passes) instead of a row per update, and a complete rollout leaves the feed after an hour. The Warning
  events of one object are one row with the latest reason and message and their total; a rollout under way or stalled
  stays in the feed however many warnings are newer. Hovering a row shows it whole.
- Tests: ui, e2e.

### UP-69 Find the namespace that is broken or full
- **Status:** built (#195).
- **When** I open Namespaces.
- **Then** besides Name, Status and Age, each row shows Problems (failing or crash-looping pods, and workloads short of
  replicas that are not rolling out, counted by the dashboard's rules), Pods, and CPU and Memory as "used / requested".
  With nothing requested the cell shows usage alone and says "no requests" on hover. Without metrics-server the used
  part is blank and says so on hover; when I may not read metrics, the hover says that instead. Usage is the sum over
  the running pods. While some have no sample it is marked "≥" and the hover says how many are covered, and when none
  has been measured the used part is blank and the hover says so. While the pods' requests are loading or cannot be read,
  the sum of every sample shows marked "≈" and the hover says so. A namespace Flint cannot watch shows "unavailable", not 0. A Problems
  count above zero is coloured. The list is sorted by name; clicking a column sorts by it, with namespaces without usage
  after the measured ones, and the choice is remembered per cluster (#205). Counts update live.
- Tests: unit (aggregation, problem rules, effective requests), ui, e2e (fake API server with full pod objects and
  metrics). See [coverage and gaps](./E2E-COVERAGE.md#m3-and-later).

M4 used every number in the 6x block, so its later paths continue at UP-120.

### UP-120 Open a namespace's overview
- **Status:** planned (#198, After 1.0), not built yet.
- **When** I click the `demo` row in Namespaces.
- **Then** an overview of `demo` opens in the main view in place of the list, and Back returns to it. It shows problem
  counts, recent Warning events and rollouts, CPU and memory usage against requests with sparklines, and
  ResourceQuota use and LimitRange limits when the namespace has them. A count opens its list with a filter for
  `demo` of that list's own; my namespace filter does not change. The sparklines start when I open the overview or
  the Namespaces list and fill in from then, up to an hour. Its YAML tab shows the namespace object, and Show YAML in
  the row's context menu does too.
- Tests: unit (namespace scope, series start and drop), ui, e2e.

## M5: Port-forward and Helm

### UP-70 Port-forward to a pod or service
- **When** I forward a port and open it.
- **Then** the local address works in the browser. The forwards panel lists it, and Stop ends it. A local port that is
  already in use, or a pod that dies, gives a clear error.
- One **Port Forwards** tab lists every forward of the window, grouped by cluster: over each group stand the cluster's
  name, its colour tag and how its forwards are doing. **Show Port Forwards** opens it from anywhere, also on Home with
  no cluster selected. Showing the list connects to nothing, starts nothing and runs no sign-in command. Stop, Restart
  and Forward are checked against the forward's own cluster, whichever one is selected. Forward and Restart are refused
  for a cluster that is neither selected, nor in the open set, nor kept watching, as the forward would end at the next
  change of cluster: the refusal says to select it or keep watching it.
- Every listening row has **Copy Address** (`127.0.0.1:8080`), also in its menu, and **Copy URL** in the menu for a
  port that says it speaks HTTP. A forward in use says so ("2 connections open") on its row, and as counted when asked
  in the questions that would end it, Quit and Close Window among them. **Stop** ends a forward at once and keeps its row as `Stopped`, with Restart (the same target and
  local port, under the same checks) and Dismiss. **Clear Ended** takes every ended row away and touches none that runs.
- The tab's dot shows its worst forward: red once one failed, amber while one drops connections, green only when all
  is well. The tab list counts them ("2 listening, 1 failed").
- A forward that fails by itself is announced over the dock, also with the dock hidden and another cluster selected.
  The notice names the cluster with its colour tag, the target, the local port and the reason. It takes no focus, and
  stays until I press **Show**, which opens the forward's row, or **Dismiss**, or until I select the row or it goes. Tab
  reaches both buttons, and the palette has Show Failed Port Forward and Dismiss Port Forward Failures. The sidebar
  counts it on its cluster ("1 live, 1 failed"), for the server the context is on now. **Lock Again** ends the
  cluster's forwards and is announced this way, and so is a forward that ends because Flint stopped watching its
  cluster by itself (a sign-in is needed, or keep watching must be confirmed again). What I asked for raises no
  notice (Stop, Stop All, switching, leaving a set, turning keep watching off, disconnecting), nor does a passing warning, nor a start refused while I look at the panel.
- Tests: unit (states and counts), cluster, ui (two clusters, Home, a failure behind a hidden dock).

### UP-71 Inspect Helm releases
- **Then** I can see all releases with their status, history, values and manifest.
- Tests: cluster (`podinfo`).

### UP-72 Change a Helm release
- **When** I open Helm releases.
- **Then** the list is read-only: releases with details, history, masked values and manifest. Flint has no roll back,
  upgrade or uninstall. No `helm` needs to be installed: Flint reads Helm's own records. Works with releases
  made by Helm v3 and v4.
- Failed and stuck releases come first and the header counts them ("214 releases, 2 failed, 1 stuck"). A filter
  narrows the list by name or namespace (Esc clears it), and **Problems Only** keeps failed and stuck releases.
  Details start with the status and why, wrapped, and say how long a problem has lasted and whether it is
  suppressed. Long lines scroll sideways, also with Shift-Left and Shift-Right.
- A release that is selected or asked for is never swapped for another: once it is gone from the list, nothing is
  selected and the tab says so.
- The pane names the revision it read, and says when the list shows an older or newer one; a newer one also reads the
  list again. A list read again keeps the pane, its place and its Find: the text stays, marked "Reading again…", until
  the new one is in, and stays, saying why, when it could not be read. Page Up and Page Down go on from what is on
  screen and skip no line.
- A list or pane that could not be read says so in the colour of failures. On a cluster that is not connected, which
  one only kept watching is not, the button is **Connect**: it selects the cluster as the sidebar does, and the
  releases are read once it is connected.
- After a disconnect the tab reads nothing by itself. **Connect**, **Refresh** or opening the releases again reads on in
  the same tab, while the cluster has the definition the tab opened on. After a kubeconfig change, also one that was
  put back, the button is **Reopen**, and that or opening the releases again shows a tab on the new definition; the old
  tab keeps its list, selection and filter and never reads the new cluster. A tab that never showed a list is opened
  again in place, as a new one would be.
- Tests: cluster, app (order, filter, missing release, place kept, paging, Connect, Reopen, disconnect).

### UP-162 See failed and stuck Helm releases
- **When** a watched cluster has a Helm release whose latest revision failed, or has been `pending-install`,
  `pending-upgrade` or `pending-rollback` for longer than the Pending threshold (five minutes by default).
- **Then** it shows in the problem feed and the sidebar badges, with a **Helm release problems** count on the
  dashboard, hidden at zero, and it raises an alert like other problems. Only the latest revision counts: a failed
  upgrade fixed by a later one is not a problem, and nor is a release being uninstalled. Clicking its row opens the
  cluster's Helm releases on the server it was read from with that release selected, or nothing if the cluster now
  points elsewhere. Clicking the count opens them with **Problems Only** on and a problem release selected.
- A problem that appears or clears while the tab is open reads its list again without moving the release being read.
- Watching reads only the labels and times of Helm's Secrets and ConfigMaps, never a release's contents. A server
  that answers with whole objects is refused, and the count shows as cannot be checked. A cluster where either kind
  cannot be listed shows the count as cannot be checked, never as zero; while only the ConfigMaps cannot be read,
  releases kept in Secrets (Helm's default) still raise their problems. Nothing is written.
- Tests: unit (problem rules), e2e (fake API server), app (open on its server), app e2e (alert on a kept-watching
  cluster).

### UP-164 Open an object's Helm release
- **When** I open or list an object that a Helm release installed.
- **Then** the detail header reads "managed by Helm release: shop/web" and its list row carries a **Helm** marker,
  read only from the `meta.helm.sh/release-name` and `meta.helm.sh/release-namespace` annotations; the
  `app.kubernetes.io/managed-by: Helm` label alone names nothing, as charts set it also when Argo CD renders them.
  An Argo CD or Flux marker wins for the label. Clicking the line, for plain Helm or a Flux HelmRelease, opens the
  cluster's Helm releases with that release selected once the list is read; a list read without it says the release
  is not in it. Secrets show it too: those annotations
  are never masked. A name that is not a plain name is ignored.
- A change to such an object is not warned about as likely reverted: Helm puts no change back, only its next upgrade
  may overwrite it. Argo CD, Flux and External Secrets warnings are unchanged. Pods and ReplicaSets carry no such
  annotations, and owner references are not followed.
- Tests: unit (annotations, precedence, Secrets, no write warning), app (the line opens the release).

### UP-73 Choose the local port
- **When** I forward a pod or service port and type a local port, or leave it empty.
- **Then** Flint uses my port, or picks a free one and shows it. A port in use is refused before anything starts.
  I can forward several ports of the same target at once. Forwards listen on `127.0.0.1` only.
- Tests: unit (port choice), cluster, ui.

### UP-74 Open a forwarded HTTP port
- **Given** a forward to a port named `http`, `https` or `web`, or with `appProtocol` `http` or `https`.
- **Then** the forwards panel shows its target, local and remote port and state, and an Open in browser action that
  opens `http://127.0.0.1:<port>`, or `https://` for an `https` port. An unnamed port offers Open in browser from
  its context menu. A forward to a service survives the loss of the pod behind it if another pod is ready.
- Tests: cluster, ui.

---

## M5.5: Multi-cluster and AI

Cluster sets (UP-82 to UP-85), keeping clusters watched (UP-123) and alerting (UP-124) shipped in 0.6.0; the
namespace-level set views (UP-86, UP-87) did not. UP-78 and UP-79 are covered by per-cluster keep watching. AI log analysis (UP-75 to UP-77) is not scheduled.

M5.5 was added after M5 and M6 were numbered, so it shares the 7x block with M5 and uses UP-75 to UP-79.

### UP-75 Analyze log lines with Claude Code
- **Status:** planned, not scheduled on the roadmap, not built yet.
- **Given** `claude` on my login-shell `PATH`.
- **When** I select log lines and press Analyze with Claude (or its palette action), tick "Allow log analysis on
  `<context>` (`<server>`)" the first time, and confirm.
- **Then** the answer streams into a side panel, below what was sent. Stop ends the process and anything it started.
  Nothing in the answer runs, opens or changes anything. The opt-in is checked against the log's own cluster, even
  if I have switched to another one since. A re-pointed context counts as not allowed. If Claude Code's session
  report shows any tool, MCP server or plugin, nothing is sent.
- Tests: unit (prompt, allow policy, process environment), ui (with a fake `claude` on `PATH`).

### UP-76 See exactly what leaves my Mac
- **Status:** planned, not scheduled on the roadmap, not built yet.
- **When** the confirmation opens.
- **Then** it shows the full prompt and the lines as they will be sent, with credential shapes, vendor tokens,
  private keys and the values of Secrets, env and ConfigMaps the pod references already replaced. It names the CLI
  and its path. Lines past 1,000, past 4 KiB each or past 256 KiB in total are cut, and it says so. If Flint could
  not read the pod's Secrets or ConfigMaps, it says those values were not checked. With "Always for this cluster",
  later sends skip the sheet but are still redacted, and the panel shows what was sent. "Always" resets if the
  binary path changes. The fake `claude` receives byte for byte what was shown.
- Tests: unit (redaction patterns and encodings, limits), ui (fake `claude`).

### UP-77 Claude Code not installed
- **Status:** planned, not scheduled on the roadmap, not built yet.
- **Given** no `claude` on the resolved `PATH` (relative and empty entries ignored), nor in settings, nor in a
  supported version. Having only `codex` installed counts as not installed in v1.
- **Then** the log viewer shows no Analyze with Claude button, the palette has no Analyze action, and there is no
  error.
- Tests: unit (CLI lookup), ui.

### UP-78 Switch back to a cluster that is kept watching
- **Status:** built (#247 was replaced by per-cluster Keep Watching, UP-123).
- **Given** clusters A and B are kept watching and I am using A.
- **When** I switch to B, then back to A.
- **Then** A's lists for the kinds it kept watching (at most 8; not Events, Leases or EndpointSlices) show current data at once, with no loading state. Changes made on A while I was away are already
  there. A cluster that is not kept watching loads fresh data when I switch back. Relaunching Flint connects only the
  clusters kept watching, until I select another.
- Tests: unit, ui, cluster.

### UP-79 Kept clusters stay bounded and quiet
- **Status:** built (#247 was replaced by per-cluster Keep Watching, UP-123).
- **When** I keep more than 32 clusters watching, or a kept cluster's credential expires.
- **Then** Flint refuses the 33rd cluster. A credential that cannot be refreshed in the background shows a "sign-in needed" badge, and no sign-in
  plugin runs again until I click the cluster. A cluster that stays unreachable raises a Cluster unavailable alert;
  other background errors show only in the sidebar, never as toasts. There is no idle
  limit: a kept cluster stays watched until I turn Keep Watching off.
- Tests: unit, cluster.

---

### UP-82 Combine clusters into one view
- **When** I Cmd-click two to five clusters in the sidebar, open Pods, and sort by Status.
- **Then** one list shows the pods of every selected cluster with a Cluster column (and each cluster's colour tag), the
  crashing ones first. The group-by-cluster toggle shows one section per cluster instead. Opening a row shows its
  detail from its own cluster. Right-clicking a row (or Shift-F10 on the selected one) opens its menu on its own
  cluster, as on a single cluster's list; an action that needs that cluster open (Show Pods) is disabled with the
  reason, and once the row's cluster changes or leaves the set, the menu closes and its actions are refused. The
  columns fit by the rules of a single cluster's list (UP-20), and the cluster and the name both stay in view when the
  table is scrolled sideways, or the name alone in a narrow pane. Cut cluster names always stay different.
- From the keyboard, once I am choosing (after a Cmd-click, or Choose Several Clusters), Space on the sidebar adds the
  cluster under the cursor to the choice or takes it out, as a click does, and Enter does not connect. Open Together
  takes at most five. A 33rd cluster is refused with a notice, whether the sidebar is open or collapsed. Space on a
  focused sidebar button (Open Together) presses that button.
- Each cluster's chip shows how many of its rows match while a filter is on (`2 of 17`), and how many problems it has
  of the kind shown, coloured by the worst one, or `?` when they could not be checked. The group headers show the same
  problem count. Worst First puts the groups with the worst problems first, then the clusters that could not be
  checked, then the rest; turned off, the groups are in name order, and a sort by the Cluster column always wins.
- A row carries the Argo, Flux, Helm and Hold markers of a single cluster's list, from its own cluster.
- Tests: unit (merging, union columns, group order), ui, e2e (two kind clusters).

### UP-83 Save and reopen a cluster set
- **When** I save a selection as a named set, quit, and open the set again.
- **Then** sets of two to five clusters open combined. Larger sets open on Home filtered to the saved members.
  I can open their dashboard to compare existing feeds without connecting all the members. A member whose
  context now points to another server is left out and marked changed on the dashboard.
  Renaming the set keeps its Home filter and its dashboard open.
- Tests: unit (settings, pinning), ui.

- **When** I choose Edit Members on a saved set (the set bar, or its menu in the sidebar), take clusters out or add
  them, and choose Update Set.
- **Then** the choice starts at the saved members and allows two to 32 clusters. Update Set saves the set under
  its name, and if it is open, opens it again on the new members (asking what leaving the view asks). A set open on
  Home stays there while it has more than five, with its dashboard if that is open, and one cut to five or fewer opens
  combined. A member that stays keeps the server it was saved with; one gone from kubeconfig can still be removed.
  Cancel writes nothing, and an edit of members that changed meanwhile is refused. Editing turns Keep Watching on or
  off for no cluster.
- Tests: unit (limits, stale edit), ui, e2e.

### UP-84 Kinds and columns that differ between clusters
- **When** a set's clusters run different Kubernetes versions, or a CRD exists on only some of them.
- **Then** the resource tree lists the CRD with a `2/3` badge, its combined list names the cluster that lacks it, and
  columns that only some clusters return are shown with blank cells for the others. One unreachable member shows a
  note and doesn't block the others' rows. Its chip has a Retry that connects it again at once, in the open set and
  without selecting it; a refused permission has none. A Retry never runs a sign-in command I have not let run in the
  background: such a member has its Sign In instead. One whose connection was ended until I select it has Select.
- A short or empty list never looks complete when it is not. A chip whose rows are from an older read says "older
  rows", and a group header says why its cluster was not read in full. When no row matches, the message says on how
  many of the clusters that holds and names each other one with its reason: still loading, no access, not confirmed to
  serve the kind, could not be listed, sign-in needed, reconnecting, or only some namespaces listed. A cluster that
  does not serve the kind holds no match, so it is not one of them. With Problems on, a cluster whose problems were
  counted before their rows arrived is named too.
- While the set is open, Cmd-P lists the kinds any member serves and the objects in every member's memory, each
  object naming its cluster, and Enter on one shows it selected in the set's list of its kind (with Show All to see
  the rest). Open Kind… offers the same kinds, with the `2/3` count where not all serve one. A member that was
  disconnected or changed adds nothing.
- The set's header has a namespace filter of its own, over the list of a namespaced kind. It offers the namespaces
  the members' rows of that kind are in (any other can be typed), narrows every member's rows, stays as the kind
  changes, is not saved, and leaves each cluster's own filter and watches as they were.
- Tests: unit, ui (`workspace_set_find_tests.rs`), e2e.

### UP-85 Compare a cluster set at a glance
- **When** I open the dashboard of a cluster set.
- **Then** under a totals strip, the ranked problem list comes first, then a card per member with its colour tag,
  problem counts and usage sparklines, ranked by worst severity and then number of problems. Home lists the saved
  sets, ranked the same way by what its cards of the members kept watching show; a member without such a card counts
  as not fully checked, never as healthy, and a set's name opens it. Every card, a member's in the set dashboard, a
  cluster's on Home and a saved set's on Home, has a red border for a critical problem and an amber one for a warning
  (or a CPU or memory threshold reached). Clicking a count opens the combined list filtered to it. The card of a
  member whose connection failed says why and has the Retry, Sign In or Select of its chip in the list (UP-84), also
  while its background watch still fills the card; that of a signed-out one has the same one-time Sign In. The set bar
  shows each member's state, background sign-in and alerts, one chip per member. Only a member kept watching says so
  ("watching · alerts on"); one that is only read, by the open set or as the selected cluster, says "connected", and
  the bar says beside Watch Set which members closing the set stops checking. The sidebar and Home use the same words. A member
  that changed since the set opened shows that instead. Watch Set saves Keep Watching (UP-123) on for every member
  it can, each with its own entry and at the exact definition and route the set opened it on: a member whose
  credentials or route changed since, or that was turned off since the click, is refused and named. A member whose
  sign-in runs a command without its own consent is skipped and named, since watching a set gives no consent, and
  so is one kept watching that is not watching (sign-in consent or a sign-in needed, or paused), with what to do.
  The members are saved in one settings write, or none: past the 32-cluster cap (every saved entry counts) or with
  `settings.toml` unwritable, nothing is saved and the bar says why. The bar says it is asking until Flint answers,
  then what was saved, refused and skipped; the note goes once a member is turned off, paused or changed.
- Under the cards, the members' Helm releases are a table with a column per member, read only. It says how many
  releases are known to differ and how many of all were compared, and names the members not read or listed only in
  part, which never count as the same or as not installed. Compare Versions reads the records of the page shown.
  Differences Only keeps the releases known to differ. A cell that holds a release opens that member's Helm releases
  on it, on the server it was read from, and the dashboard stays. Shift-Left and Shift-Right scroll the member columns
  sideways while the release column stays in place.
- Tests: unit (ordering, totals, watch plan, set watch binding and cap), ui, e2e.

### UP-86 One row per namespace across a cluster set
Deferred until cluster sets are scheduled (#199).
- **Given** a set of three clusters that all have a `payments` namespace, one of them terminating it, and one without
  metrics-server.
- **When** I open Namespaces in the set.
- **Then** `payments` is one row saying "3 clusters", with Problems, Pods, CPU and Memory summed, status Terminating
  and the oldest age. Usage is marked partial and compared only with the requests of the clusters that report usage.
  Its chevron shows one child row per cluster with its colour tag and its own values.
- Tests: unit (merging, worst status, partial usage), ui, e2e (two kind clusters).

### UP-87 Compare one namespace across a cluster set
Deferred until cluster sets are scheduled (#199).
- **When** I click the merged `payments` row.
- **Then** an overview shows a card per cluster for `payments` (problems, usage, sparklines) under a totals strip,
  and clicking a card opens that cluster's `payments` overview.
- Tests: unit (totals), ui, e2e.

### UP-167 Compare an object across clusters
- **When** I choose Compare Across Clusters in an object's row menu.
- **Then** a dock tab has a column per connected cluster and lists the fields that differ. It only reads.
- The sentence above the fields speaks for the configuration alone, and says so when the status was not compared. An
  object being deleted, not ready or failing is named there and in its column, also when no field differs. Status and
  the metadata each cluster assigns have a toggle each.
- A row that differs has a "≠". With a most common value, only the clusters unlike it are marked; with two clusters or
  a tie, none is. Text that reads like another cluster's number is quoted, and what stands for no value is in italics.
- A cluster without the object, or that could not be read, is never counted as equal or different. With no field to
  list, the tab says why: still reading, nothing to compare with, or how many matching fields are hidden.
- Refresh keeps the last answers, marked as being read again, until every cluster has answered. It never reads a
  cluster whose connection changed: that column loses its values, says when its context points at another server, and
  has Reopen, which reads that cluster as it is now. Reopen waits until the cluster is connected, adds and drops no
  cluster, and the column then keeps naming its new server.
- Copy Comparison copies the object, the clusters with when each was read, what was covered and the differing fields
  as Markdown. A Secret's values are hidden in it as on screen, and it never says whether two hidden values are equal.
- Tests: unit (`crates/flint-core/src/compare_tests.rs`), ui (`crates/flint-app/src/ui/compare_tests.rs`), app e2e
  (`crates/flint-e2e/tests/app/compare.rs`).

### UP-122 Show only the rows with problems
- **When** I turn on Toggle Problems Only in a list of pods, workloads, nodes, HPAs, KEDA ScaledObjects, Karpenter
  NodePools or NodeClaims, ExternalSecrets, ClusterExternalSecrets, SecretStores or ClusterSecretStores, or in a combined list.
- **Then** the list shows only rows with problems, by the same rules as the overview and the alerts, and keeps
  following the cluster. Turning it off shows every row again. A selected row the filter hides is closed.
- A row too new to have been checked stays and carries a **New** marker ("Not checked for problems yet"). A combined
  list says both how many such rows it has and which clusters could not be checked. "No problems found" is said only of
  the clusters whose rows and problems were read; the others are named.
- Under each row, a line says why it is shown, in the overview's words: each of its problems once, the worst first, or
  that it was not checked. So does a list opened from a problem count, where an object that has recovered says that no
  problem is found now. A list opened from Show Pods or from a count of held objects says nothing of problems. A line cut by the pane is whole in its tooltip
  and, for the selected row, under the list, where the keyboard reaches it.
- When a kind could not be checked, the note over the rows says why: no permission to list and watch it, still
  loading, too many objects, or the error. It names the kind that is in the way: HorizontalPodAutoscalers for a list
  of ScaledObjects. Clusters that share a cause are named together.
- Tests: ui (`ui/list_problems_tests.rs`).

### UP-123 Keep a cluster watched in the background
- **When** I choose Keep Watching Cluster… in a cluster's row menu and switch to another cluster.
- **Then** the cluster keeps gathering overview data and alerts, and the sidebar shows it. The Cluster menu then reads
  Stop Watching Cluster…, and the palette's Keep Watching Cluster… and Stop Watching Cluster… each list only the
  clusters they apply to. A cluster whose checks are incomplete and show no problem is marked "partial" in the
  sidebar, never left looking healthy. If its credential runs an
  exec plugin, nothing runs until I consent to background sign-in for that exact definition; any change of the
  definition voids the consent, and a failed plugin or token refresh stops until I act. Consent given for the saved
  choice is saved with it: after a restart the sign-in runs with no click while the definition, the program's path
  and its SHA-256 are unchanged, and any change asks again (#1016). One sign-in that may open a browser runs at a time, ahead of background sign-ins
  still queued: a selected cluster or a Sign in click whose sign-in waits says "waiting for the sign-in of" that
  cluster (or "waiting for background sign-ins to finish"), on its home card, set chip and in the sidebar. While a
  click waits, its card or chip offers Cancel instead of Sign in: Cancel withdraws it and runs nothing. A click
  that waited past its 60 s, time the computer slept included, asks for a sign-in again without running anything,
  and a definition changed during
  the wait runs nothing.
- When two or more watched clusters need a sign-in for the same reason through the same credential source, Home
  shows them as one group with "Sign in to these N". The row names the command and every cluster it runs for. The click
  runs the command once for each of those, one after another, and each is then read again. A cluster of the group whose
  run differs in any part (another argument, environment or identity, as EKS contexts of one profile do) is named as
  asked for later: the queue waits for another click, which covers every cluster left whose run is the same as the
  next one's, all named. So it does for one whose turn came more than 60 s
  after its click. A changed definition, server or program of any cluster in the queue, one already signed in or passed
  over included, stops all of it: the files are read again for all of them right before each start. A failed sign-in is
  that cluster's alone. Nothing starts after a click on Stop, and the rows keep each cluster's own Sign In Once. The tooltip of every Sign in button says
  that nothing is saved and nothing runs the command again, or, for a cluster with background sign-in allowed, that
  signing in resumes it. Once over, Home says
  which clusters signed in, which failed, and which are reachable but can't have every kind checked (#1306).
- Disconnect closes what I opened on the cluster (its views, shells, log follows, port-forwards and edits; a command
  running in a shell may go on in its pod) and keeps
  its saved Keep Watching and background sign-in: a cluster saved on goes back to being watched in the background,
  its home card and alerts go on, and the note (or the confirmation, when a shell is open) says so and names Stop
  Watching as the way to stop. A cluster kept watching for this session alone (UP-139) is no longer watched after a
  disconnect and its sign-in ends; one off for this session stays off. A cluster watched in the background with
  nothing open offers no Disconnect.
- Tests: e2e (`flint-e2e/tests/keep_watching.rs`, `flint-e2e/tests/disconnect.rs`,
  `flint-e2e/tests/app/cluster_sets.rs::disconnect_keeps_a_watched_cluster_watching`), core
  (`auth_plugin/run_queue.rs`, `auth_plugin_tests.rs`, `manager/keep_watching_tests.rs`,
  `manager/watched_sign_in_tests.rs`, `manager/sign_in_queue_tests.rs`, `manager/keep_watching_session_tests.rs`), ui
  (`ui/workspace_home_tests.rs::a_sign_in_waiting_for_another_names_it`,
  `ui/workspace_home_tests.rs::clusters_sharing_a_credential_sign_in_together`,
  `ui/workspace_sets_tests.rs::a_waiting_members_chip_names_the_sign_in_and_offers_cancel`,
  `ui/workspace_disconnect_tests.rs`, `ui/connection_progress.rs`).

### UP-124 Be told about a new problem
- **Given** desktop notifications on (they need `Flint.app`): never chosen, they are on as soon as a cluster is kept watching and Settings > Alerts reads "On (because clusters are watched)"; an explicit On reads "On", and an explicit Off is always respected and reads "Off". The first time they turn on this way, Flint asks the system for permission, and if the system refuses, Settings > Alerts says so instead of claiming alerts work. For all clusters or one.
- **When** a watched cluster, selected or not, gets a new problem.
- **Then** one notification names the cluster, and opening the alert opens that cluster and no other.
- Select **Alerts** in the sidebar, choose **Show Alerts** in View or the command palette, use the tray,
  or press Cmd-Shift-A (Ctrl-Shift-A on Linux). The active cluster stays connected.
- Every screen says the same of whether a cluster alerts. One whose alerts are on and can't work now never reads as
  plain "on": it says "on, but" with why (sign-in needed, watching paused, still starting, it can't be checked, its
  server or proxy changed, it is not in kubeconfig, checks are failing, or the system does not show Flint's
  notifications). In the header of a cluster or a set, which also names what is open, the button says "on, but not now"
  and its tooltip and menu say why. While `settings.toml` is not in force the header reads "Alerts: paused". The last answer of the system, to a check, a
  notification or a test, says whether it shows them. A cluster that is not watched never reads as alerting.
- The header's Alerts button says what holds where it is drawn. On Home and in Alerts it counts watched clusters
  ("Alerts on for 8 of 10 watched"), and its menu names the others with why and changes only what holds for every
  cluster. In one cluster's header it reads "Alerts: on here" or "Alerts: off here", its tooltip says whether problems are
  still found after I leave the cluster, and its menu has that cluster's choices under its name. In a set's header the
  menu lists the members by name, each with its own choices. A member that changed since the set opened counts as one
  that does not alert, and the menu says so. A choice, or a Pending Pods time for one cluster, is
  refused if the context shows another server than when the menu was opened.
- A cluster's choice is also in its sidebar row's menu (**Alerts**) and on its heading in Alerts. A watched cluster whose
  own setting turns alerts off has a muted bell in the sidebar, and one that posts none while others do says "alerts
  off" on its Home card or has the bell in its table row.
- Settings > Alerts says how many watched clusters will alert ("9 of 12 watched clusters will alert.") and names each
  other one with why (alerts off, sign-in needed, paused, starting or unavailable, as Home counts them) and a button
  that goes to its row in Cluster overrides, given one if it has none, or to Home.
- Filter by cluster, saved set, namespace, workload, problem, time, severity and state (**Active only**: problems not
  known to have recovered). The view groups alerts by cluster, with critical
  problems first. Each row shows how long ago it was raised. Snoozed and acknowledged alerts stay visible.
  **Several clusters** holds fleet summaries. Alerts from a changed context are listed separately,
  excluded from current sets and unavailable to open. **Incident History** on a row shows the
  cluster's retained events newest first. **Back to Alerts** restores the filters.
  **Copy Handover** copies the visible incidents as plain text with names, times, counts and Flint's own
  descriptions. It excludes notification text, server URLs and recording contents.
- Each row's **Actions** menu offers **Open**, **Acknowledge**, **Snooze 1 h**, **Snooze 4 h**,
  **Snooze 24 h** (or **Unsnooze**) and **Investigate with agent** when available.
  When the alert matches a live problem, its menu also offers the problem row's Logs, Previous Logs and Record actions where supported.
  Snoozing removes only that entry from the badge until the snooze ends. New problems still notify.
- When a problem recovers, its alert says "Recovered at" with the time and no longer counts in the sidebar or its
  cluster's heading, nor as new on Home. The entry and its acknowledgement stay, and the same problem raised again is a
  new alert. Losing sight of a cluster never marks a problem recovered. A recovery told only in a summary marks the
  alert too. An alert of an earlier run goes on after a restart: its recovery is told, also when the problem cleared
  while Flint was closed, once the check has been clear for as long as any recovery takes. One raised by a version
  that did not note every recovery ends without a notification.
- **Acknowledge All N** acknowledges every alert listed, and with a filter active **Acknowledge N Shown** acts only on the
  alerts shown: hidden ones stay new. On Home, "Since you last looked" has the same button for the incidents it covers,
  and says how many of them, and how many critical ones, have no row there; "+N more" opens Alerts on the rest, those of
  the context's earlier servers included.
  **Undo** is offered for 10 seconds and gives back exactly those alerts, with their snoozes. If some left the list
  meanwhile, as when their context was removed, it says how many. Of two running Flints, the later acknowledgement,
  snooze or undo of an alert counts, and decides both.
- Below the alerts, **Suppressed** lists every suppression in force with its cluster, target, reason, author, local
  expiry time and the time left, and follows the filters, except Time and State. **End Suppression** ends one at once: its
  problems are counted again. When I end a suppression and Flint sees that nothing else hid the problem, an alert
  told before is open again as I left it, snoozed or acknowledged, with no new notification. If the cluster or that
  kind of problem cannot be read at that moment, it is told again, once, at the next check that can. When one expires and the problem is still there, it is told again as a new
  alert. A problem that started while suppressed, or that recovered and came back, is told in both cases. All of this
  holds after a restart too. While suppressed, an alert is marked so and not counted as new.
- Alert history includes clusters with alerts off and lasts up to 30 days, subject to limits of 4096 events
  and 4 MiB on disk; an outage that still lasts stays longer. A problem that returns on the same object after resolution counts as a recurrence.
  Each entry says when it was raised. One from an earlier run says so too, keeps its acknowledgement and
  snooze, and shows once its context points at the API server it was raised on; opening it goes to that context only while it still does. A
  history file that cannot be read starts the view empty and never stops Flint from starting.
- One outage of a watched cluster is one alert, from the first check it misses to its next full check, also through a
  restart of Flint. When what keeps it from being checked changes (not in kubeconfig, sign-in, unreachable, another
  server that I have not confirmed), the alert's text and the time of the change follow, with no second notification.
  It closes with a recovery at a full check, or as ended when I stop watching the cluster or its context points at
  another server. Stopping the watch of a cluster that is not in kubeconfig removes its alerts.
- What depends on a file rests while that file can't be read: a kubeconfig file for the clusters it may define, and
  `settings.toml` for the saved watches. For those no such alert is told, changed or closed, and the time does not
  count for the grace. A cluster watched for this session is still checked while `settings.toml` can't be read; its
  outage is told once the file reads again, if it still lasts.
- **Send Test Notification** in Settings > Alerts (or the command palette, which opens that page) works even with desktop alerts off, and never asks the system for permission: only turning notifications on does. Settings shows the system's answer beside the test button and reports delivery for real alerts separately. The last permission answer and the last real delivery stay shown after alerts are turned off; a refusal is shown once. Clicking a test notification does not bring Flint forward.
- Tests: e2e (`flint-e2e/tests/app/notifications.rs`), ui (`ui/alert_inbox_tests.rs`, `ui/alert_menu_tests.rs`,
  `ui/alert_reach_tests.rs`, `ui/alert_undo_tests.rs`).

### UP-164 Get alerts on my phone or in Slack through a webhook
- **Given** Settings > Alert webhook, off by default: with no webhook added it reads "Off: no webhook added. Nothing
  leaves this machine."
- **When** I choose Webhook (JSON), Slack or ntfy, type the URL (`https://`, or `http://` only to this machine) and
  choose Add….
- **Then** Flint asks first, naming the destination's scheme and host and saying exactly what is sent: the cluster's
  name, the alert level (critical, warning, resolved), Flint's title for it and the time. No object names, specs,
  logs, tokens or kubeconfig details. Enter and Cancel add nothing; only **Send Alerts There** gives consent, for that
  exact URL. A URL changed while the question was open is not added.
- From then on, every alert Flint posts as a desktop notification also goes to the webhook, once, and its recovery
  once: the webhook follows the notification settings, so a cluster with notifications off sends nothing, though its
  incidents are still recorded. Sending never holds up an alert: each try has a timeout, with one retry for a timeout,
  a failed connection, a 429 or a 5xx.
- Each webhook shows its host, when consent was given and its last delivery, with **Send Test** and **Remove**, which
  withdraws the consent. The URL is a secret: it is kept in `alert-webhooks.toml` beside `settings.toml`, readable only
  by me, and never shown, logged or put in an error past its scheme and host. At most four webhooks.
- While `alert-webhooks.toml` cannot be read, nothing is sent: the section reads "Paused" with why, whatever it lists,
  and Alerts and the Alerts menu say it too.
- Tests: unit (`flint-core/src/alert_webhook_tests.rs`: local receiver, consent, payload, retry), ui
  (`ui/alert_webhook_tests.rs`, `ui/settings_webhook_tests.rs`).

### UP-159 Keep watching with no window open
- **Given** at least one cluster kept watching (UP-123), background sign-in included. One that waits for a sign-in, left
  kubeconfig, or was saved when `settings.toml` stopped being readable counts too.
- **When** I close the last window.
- **Then** Flint keeps running with no window: the kept watches and the alerts go on, and notifications keep coming.
  What only the window held stops: an open cluster set, and the selected cluster when it has no keep-watching
  choice (it is disconnected, as Disconnect does). The first time in a run, one notification says "Flint is still
  watching N clusters in the background. Quit from the menu to stop." A window comes back when I click the Dock
  icon or open Flint again (macOS), click a Flint notification (macOS), or launch Flint again: a second launch on
  the same config directory and kubeconfig files shows a window in the running app and ends, so only one Flint
  watches. Quit still quits. While a window is open, Quit in the menu asks first, and the question names how many
  clusters stop being watched; Cmd-Q says it in its "press again" message and quits on the second press (UP-42). With
  no window open, Quit quits at once. With
  nothing meant to be kept watching, closing the last window quits, as before.
- With none of them watched, the notification says monitoring is blocked instead. The menu bar item stays, with its own
  icon and "Monitoring blocked" with the reason, until no cluster is meant to be kept watching. Choosing a
  "Sign in needed" row opens Flint at that cluster's row on Home; nothing signs in until I click there. While a dialog
  is open, the row leaves it as it is and says to close it first. A watch stopped
  for this session does not count. With `settings.toml` unreadable since launch Flint does not know what was watched:
  the item then only says that the file can't be read, and closing the last window quits.
- Tests: unit and view (`ui/background_tests.rs`, `ui/single_instance.rs`,
  `ui/closing_tests.rs::the_quit_dialog_says_watching_stops`), app e2e
  (`flint-e2e/tests/app/background.rs::up_159_watching_goes_on_with_no_window`).

### UP-125 Connect through an HTTPS or SOCKS5 proxy
- **Given** a kubeconfig cluster with a `proxy-url`, or a `[proxy]` in `settings.toml` (for Flint started from Finder
  or the Dock, which does not see `HTTPS_PROXY` from a shell profile).
- **Then** Flint reads the cluster through the proxy with TLS to the API server itself, so a proxy that leads to
  another server fails the handshake. Such a context is never treated as a local cluster.
- A cluster's own `proxy-url` wins over the setting, and the setting over `HTTPS_PROXY`. A server in the setting's
  `no_proxy` list is reached directly, and so is one `NO_PROXY` names when `HTTPS_PROXY` applies; no list exempts a
  server from its own `proxy-url`. A proxy that is down is never skipped, and its credentials are never shown.
- A client through a proxy keeps the read-only rule and the write gate of every other client. Trust and unlocks hold
  for the route they were given on, so another proxy is another definition: a write reviewed before the
  proxy changed is refused.
  A port forward on the same definition and server survives the change (`manager/forwards.rs`,
  `same_definition_on_any_route`).
- A `socks5://` proxy gets the server's address, a `socks5h://` proxy its name. Helm releases are read through it
  like anything else.
- With a `settings.toml` that can't be read, a cluster without its own `proxy-url` is refused, and the settings error
  says the proxy setting could not be applied.
- Tests: e2e (`flint-e2e/tests/proxy.rs`).

### UP-126 Change settings in Settings
- **When** I open Settings (Flint > Settings…, Cmd-, on macOS and Ctrl-, on Linux, the sidebar's Settings entry, or
  the command palette) and change the appearance, desktop notifications, the default watch mode, the warning
  thresholds or a cluster's overrides (UP-67).
- **Then** Settings opens as a modal over the main window, with its sections on the left; the main area stays as it
  was. My edits wait in a draft until I press Save, which writes only the settings I edited to `settings.toml` and
  keeps Settings open; Revert drops them. Esc, the close button or a click outside closes Settings: at once without
  edits, otherwise after asking Discard or Keep editing, so no draft outlives it. Focus goes back to where it was.
  If `settings.toml` changes while the draft
  waits (from the Alerts menu, View > Appearance or an editor), a banner says so: Reload shows the file and drops the
  draft, Save Anyway writes only my edits. My edits leave the draft only once they are written: a Save that fails or
  cannot be confirmed keeps them and says so. While `settings.toml` is invalid, Save is disabled. Quitting or closing
  the window with a draft asks Save, Discard or Cancel, and a Save still being written is waited for. From the
  keyboard, Tab and Shift-Tab go round the view's own controls, and Enter or Space works the one under the cursor.
- Tests: unit (draft, revert, save of edited fields, the on-disk banner), ui (each way in and out of the modal, the
  Discard / Keep editing question, save, banner, quit and close question), e2e (`flint-e2e/tests/app/settings.rs`).

### UP-127 Log limits, paths and local cluster protection in Settings
- **When** I open the Logs, Paths or Write safety section of Settings and change the log buffer limits, the extra
  kubeconfig files, the `PATH` override, or whether local clusters are protected.
- **Then** each log limit is checked as I type it (lines per tab 1,000 to 1,000,000, MiB per tab 8 to 1,024, MiB for
  all tabs 64 to 16,384); a value out of range shows an error under its field, and Save writes nothing but brings that
  field into view until I fix it or Revert; quitting or closing with such a field asks to discard it. Text I type while
  a Save is being written stays in the draft. Save writes every edit in one save, or none of them. Add… opens a file picker and adds the files I choose, or on macOS folders of them, to the kubeconfig list (a file already listed, or one
  that is not there, is refused with a note; files already in the list stay accepted), Remove drops the row I chose,
  and after Save the clusters reload as after a hand edit.
  `PATH` takes absolute folders separated by colons and applies after a restart; left empty it uses the login shell's.
  An old `helm` key in `settings.toml` is ignored. Turning protection of local clusters on saves without a question.
  Turning it off asks at Save, whichever way Save is asked for (the button, Save Anyway, the keyboard, the palette, or
  the quit and close question), saying that writes to local clusters will no longer be gated; Enter and Cancel keep the
  whole draft unsaved, only the button confirms. If my edits or `settings.toml` change while that question is open,
  confirming saves nothing and the footer says to review and save again; the next Save asks again, and says when the
  file was changed outside Settings. The core turns protection off only under a real file lock and only over the
  settings I confirmed it over: if `settings.toml` changed after I confirmed, nothing is written and the question is
  asked again. Its write gate stays authoritative. From the keyboard, Tab reaches every field and button, puts focus in a text field, and goes on from
  inside one; Escape leaves a field for the view.
- Tests: unit (range checks, path checks, the kubeconfig list, `SettingsWrite` setters, the lock needed to unprotect,
  unprotect refused over a changed file, alone and in one save with other settings, saved kubeconfig entries kept),
  ui (typing and saving a limit, field errors and Revert, the file picker, path, protection on without a
  question, off with Enter, Cancel and confirm, a change on disk during the question, the quit question, Save showing
  an invalid field, text typed while saving), e2e
  (`flint-e2e/tests/app/settings.rs`).

### UP-128 See problems across clusters

- **When** I open Home or a cluster set's dashboard, a ranked problem list appears below Home's cards, and above
  the set dashboard's.
- Home uses the existing feeds of kept-watching clusters. The set dashboard uses the data its cards already have.
- I can see up to 20 rows, most severe then newest, and the total. Each row names the cluster and object, with
  Flint's summary, a known reason when available, age and the count for a group. Clusters without data are named.
- On Home, View all shows the rows past the top 20, and Show only the top 20 goes back. An empty list says "No
  problems found." only when every watched cluster was fully checked; otherwise it says "No problems in the parts
  that could be checked." and names the clusters without data or read in part.
- Suppressed problems are in no row or count. Home's health line and the list's status say how many there are, and
  open the Suppressed list in Alerts (UP-124). A cluster with any is never folded among the healthy ones.
- I can press Up and Down to reach problem rows and Enter to open the object in its cluster. A group opens its
  owner. A problem disappears when it clears.
- Each row has a menu, from its button beside the row's text or Shift-F10 (the Menu key) on the focused row: Open,
  Logs, Previous Logs (a pod's), Record, Investigate with agent (copies a prompt) and Snooze. Logs open in the dock
  on the row's cluster without selecting it, through the connection that cluster already has, and only while it is
  on the definition the row was read on. A cluster with no connection offers Open the cluster instead, and nothing
  signs in. Snooze acts on the alert entry the problem raised. Closing the menu gives focus back to the row.
- A row about a workload also offers its logs merged across clusters (#1345): on Home, "Logs on all N clusters" when
  the same workload has a problem row on several clusters; on the set dashboard, "Logs on every member" (also Open
  Set Workload Logs from the palette). One dock tab reads the workload on each cluster, up to 5, each line labelled
  with its cluster and merged by time. Each cluster is read as its own Logs are: through the connection it already
  has, only while it is on what it was read on, and never with a sign-in. A cluster that can't be read is listed in
  the tab with why, and one that changes while reading ends with a cluster error while the others go on. Retry
  failed streams starts each failed pod stream again.
- Tests: ui and e2e (`app/cluster_sets.rs`).

### UP-129 See my External Secrets at a glance

- **When** I open a cluster that serves the External Secrets operator's resource types, Config & Storage has an
  External Secrets entry. Clusters without the types do not show it, and the generic API group lists stay.
- **Then** I see summary counts, a needs-attention list and a stores table for `ExternalSecret`,
  `ClusterExternalSecret`, `SecretStore` and `ClusterSecretStore`. A row opens the existing detail view. A cluster set
  gets one combined screen with a cluster column. Where a list is too narrow for every column it shows the name with its
  namespace, the state and, for a store, how many read it, which a set shows below the row; the row's tooltip has the
  rest.
- In a cluster set, a member without the operator, still connecting, signed out, forbidden, changed or whose
  discovery cannot say is listed with its reason and adds nothing to the counts, which say how many clusters they
  cover. No member is shown as healthy for want of data.
- In a cluster set, the clusters are listed worst first, each with its colour tag, its stores that are not ready and its
  failing secrets. Rows carry the tag too.
- A count that is not current, leaves out a cluster or kind that was not read, or whose target Secrets were not all
  checked says so below its number and does not look healthy. A cluster without the operator changes nothing. After
  a disconnect every count, and in a set every total with that cluster in it, is out of date until it is read again. A
  cluster that had nothing when it was last read says when that was, not that it has nothing.
- The screen shows every namespace: the header names it, and the namespace filter is off, reads All namespaces and
  keeps its value for the lists.
- A count opens its kind's list, narrowed to the failing objects when some fail, else to all it counts, whatever the
  namespace filter says. Read by opens the list of exactly the `ExternalSecret`s it counts, healthy ones too. In a set
  both open the combined list.
- In a set, Show Only on a cluster's line narrows the lists to that cluster, and Show All Clusters brings the others
  back. The counts and the notes stay the whole set's.
- What is wrong with a row can be read without opening it: the message has lines of its own below
  the row's cells at any width, and hovering a row or a cluster's line shows all of its text.
- Tab reaches the screen, Up and Down walk its rows and their Refresh buttons, scrolling to each, and Enter opens a row.
- A resource is failing when a sync failed, a store is not ready, a `ClusterExternalSecret` has failing namespaces,
  or its target Secret is missing. A periodically refreshed `ExternalSecret` is also failing when it is stale: two
  refresh intervals missed and at least 5 minutes late. Create-once and on-change resources are never stale.
- Needs attention lists stores first, then `ClusterExternalSecret`s, then `ExternalSecret`s, with what fails behind
  a root cause under it (closed when more than five; one that was open stays open). The stores table lists not ready stores first. Past 100 rows
  the screen says how many more there are, on which clusters in a set, and draws them on request. A set never leaves
  a cluster's failures out entirely for another's.
- "Nothing needs attention" is said only when every served kind was listed, every target checked and the rows are
  current. Otherwise the section says no failures were found in what could be checked and names the gap. A set
  member that could not list a kind shows as partly read, naming the kind and why.
- No Secret value is read or shown.
- Tests: unit (rules), ui, e2e.

### UP-130 Be told when a secret store breaks

- **When** a store breaks, or an `ExternalSecret` fails or goes stale, it appears in dashboard problems, list badges
  and notifications.
- Everything behind one broken store is one problem and one alert for the store, with the affected count. The
  screen still lists each affected resource, under the store. Alerts never contain Secret values.
- A problem starts when its `Ready` condition turned false, and the screen says how long each has been failing. Home,
  the set dashboard and the cluster's Overview order problems of one severity as they do for every kind: those that
  started within a day, the newest first, then those of unknown age, then older ones. Where the operator gives no
  time, as for a missing target Secret, the age stays unknown.
- Tests: unit, ui, e2e.

### UP-131 Refresh an External Secret

- **When** I choose Refresh on one `ExternalSecret`, or on a store to refresh all failing and stale ones behind it in
  one cluster.
- **Then** I see the review and cluster protection of any write before anything changes. There is no refresh across a
  cluster set.
- A refresh sets the operator's `force-sync` annotation to the current Unix time, as its documentation does, and
  nothing else. Each is dry-run by the server at review and bound to the connection the screen read the rows on: a
  context that changed since refuses it before any request.
- A store's refresh lists every target in one confirmation, with why any will not be refreshed, and names the
  context, server and store. It runs one target at a time and says what became of each. A target that fails does not
  stop the others; a refusal of the write gate (the cluster locked, the connection changed) stops the rest. Nothing is
  retried.
- One refresh covers at most 100. With more behind a store, the next refresh from the open screen takes those left out,
  as its button says ("Refresh Next 50 of 150…"), and its confirmation says how many an earlier one covered or could
  not refresh. Once all had their turn it starts over. While one runs, no
  other starts behind the same store, and none of its `ExternalSecret`s is refreshed alone.
- The screen says how far a store's refresh is: how many are reviewed, then how many were asked for. A second click
  meanwhile starts nothing.
- Afterwards it says, for each refresh asked for from the open screen, only what the cluster has confirmed: how many
  synced since, how many still wait for the operator, and after two minutes how many are still failing or did not sync.
  An `ExternalSecret` counts as synced only once its own status shows a later sync than the one the refresh found.
  While the cluster cannot be read, or when it was not read in
  time, those not seen to sync are "not known". It reads every ten seconds meanwhile.
- On a protected cluster, or one whose writes are paused, every Refresh is off and the screen says why.
- Tests: unit, ui, e2e (fake API).

### UP-132 See what syncs a Secret

- **When** I open a Secret that an `ExternalSecret` manages, the detail shows a "Synced by ExternalSecret" line naming it.
  Clicking it, or Enter once Tab reached it, opens that `ExternalSecret`. A Helm release named in the Secret's
  annotations is a link of its own on the next line.
- **Then** editing or deleting that Secret warns first, as for Argo CD and Flux. The operator's owner reference decides, not its labels; a Secret with only the label shows nothing.
- Tests: unit, ui, e2e (fake API).

### UP-133 See HPAs that cannot scale or sit at their maximum
- **When** a HorizontalPodAutoscaler on a watched cluster cannot read its metrics or change its target's scale
  (`AbleToScale` or `ScalingActive` false) for over two minutes, or has wanted more than its maximum replicas for
  longer than the at-limit wait (15 minutes, Settings > Thresholds "Autoscalers at limit", with per-cluster overrides).
- **Then** the cluster dashboard and the set cards show an **HPA problems** count, hidden while it is zero; clicking it
  opens Horizontal Pod Autoscalers filtered to those objects. The navigation entry shows the same count, the
  Problems toggle keeps only those rows, the problem lists on Home and the set dashboard name them, and a desktop
  alert follows the usual grouping, baseline, cooldown and "could not be checked" rules.
- An HPA turned off by scaling its target to zero is no problem, and one whose minimum equals its maximum is never
  at its maximum (it can still be unable to scale). An HPA that keeps failing to change its target's scale counts
  from when Flint first saw the failure, and a failure counts as over only after two minutes without it. The at-limit
  wait counts from when the HPA started wanting more than its maximum, not from an earlier stay at its minimum.
- An HPA that cannot read its metrics while its target workload already has a problem (its pods unready or failing,
  say) is not counted on its own: the workload's problem is. It is counted once the workload recovers, if the
  metrics are still missing.
- When Flint may not read HPAs, the count says it cannot be checked and is never zero. A user whose access does not
  include HPAs therefore keeps a "cannot be checked" HPA count on that cluster for as long as the access stays so.
- Tests: unit (`problems_tests.rs`, `telemetry/problems.rs`), ui (`dashboard_tests.rs`, `list_problems_tests.rs`,
  `alert_center_tests.rs`), e2e (`dashboard_counts.rs`, `telemetry.rs`).

### UP-134 Pause, hold or resume a KEDA scaler
- **When** I select a KEDA ScaledObject and choose Pause…, Hold Replicas… or Resume… from its row menu.
- **Then** Hold Replicas… asks for a count first. A confirmation names the cluster, server, namespace and object, after
  any GitOps warning, and says which workload the scaler scales, by kind and name, and how it is paused now. KEDA does
  not report that workload's replicas, so both dialogs say they are not reported, and the count starts from the one
  held, if any. Pause sets `autoscaling.keda.sh/paused: "true"`, which
  stops scaling at the current count; Hold sets `autoscaling.keda.sh/paused-replicas` to the count, which scales the
  workload to it and stops there; each removes the other annotation. Resume removes both and keeps anything else that
  changed during the hold. The server dry-runs the change at review, so RBAC or a webhook
  refusing it shows before the confirmation. Each write is bound to the version of the object read just before it: a
  pause, hold or resume whose scaler's pause annotations differ from the ones reviewed (even two that read alike, or a
  pause or held count set since a resume's review), a scaler
  pointed at another workload (`scaleTargetRef`) since its review, or any change between that read and the write, is a
  conflict that opens a new review, and nothing is overwritten. A resume whose scaler was resumed another way says so
  and writes nothing. A cluster that does not keep both annotations as sent (a mutating webhook dropping one or putting
  one back) shows a warning, not that it was set. A protected cluster, a kubeconfig that can't be read or a refused permission disables or refuses each
  action as for UP-53 and UP-54. All three wait for the scaler to load. Pause is disabled on a paused scaler and
  Resume on one that is not paused or held.
- **Said as written.** The result says what was written ("Set web to hold at 3 replicas"), not that the workload is
  there: KEDA acts on it later. While KEDA's `Paused` condition is true and the scaler has neither annotation, as when
  KEDA has not acted on a resume yet, its header, both dialogs, a refused Resume and a scale of its workload say that
  KEDA reports it paused, not that it scales.
- **Unreadable pause.** KEDA up to 2.12 pauses on a `paused` annotation whatever its value; later versions pause unless
  it is a false. So any `paused` value but a false reads as paused, and a false, or a `paused-replicas` that is not a
  count, reads as a pause whose effect is not known, which its header says as a warning. On such a scaler Pause is disabled; Hold replaces it and Resume
  removes it.
- The actions are for one object on one cluster: none runs across a cluster set.
- Tests: unit (`crates/flint-core/src/autoscaler_hold.rs`, `crates/flint-core/src/write_actions.rs`,
  `crates/flint-app/src/ui/write_confirm.rs`), ui (`crates/flint-app/src/ui/resource_actions.rs`,
  `crates/flint-app/src/ui/resource_actions_tests.rs`), e2e (`crates/flint-e2e/tests/autoscaler_hold.rs`).

### UP-135 Hold an HPA's replicas and resume it
- **When** I select a HorizontalPodAutoscaler and choose Hold Replicas… or Resume… from its row menu.
- **Then** Hold Replicas… asks for a count of 1 to 100000 first, and refuses any other before its review. A confirmation names the cluster, server, namespace and
  object, after any GitOps warning, and says which workload the HPA scales, by kind and name, that workload's replicas
  now as the HPA's status reports them, or that it does not, and its range now. The count starts from those replicas, or from the count held if they are not
  reported.
  Hold sets `minReplicas` and `maxReplicas` to the count and
  saves the range it had in the `flint.dev/held-replicas` annotation, in the same write; holding a held HPA again keeps
  the range saved first. Resume's confirmation shows both the saved range and the current one. While the range is the
  one the hold set, Resume restores the saved range and removes the annotation; if `minReplicas` or `maxReplicas`
  changed during the hold, it keeps the current range and only removes the annotation. The server dry-runs the change
  at review, and the write is one merge patch bound to the object's uid and to the version read just before it: a range,
  saved hold or `scaleTargetRef` other than the reviewed one (a saved hold removed since included), or any change
  between that read and the write, is a conflict that opens a new review, and nothing is overwritten or retried. A
  cluster that does not keep the range or the saved hold as sent shows a warning, not that it was set. The result says what was written: the count
  to hold at, the range put back, or that only the saved hold was removed and which range was kept. The confirmation says the
  target moves to the count when the autoscaler next acts, and that a target scaled to 0 stays at 0, as Kubernetes keeps
  the autoscaler off then. A protected cluster, a kubeconfig that can't be read or a refused permission disables or
  refuses each action as for UP-53 and UP-54. Both wait for the HPA to load; Resume is disabled on an HPA that is not
  held. An HPA has no Pause.
- **Saved hold.** The annotation is read strictly, as server data: exactly a minimum, a maximum and the held count, each
  a count of 0 to 100000, the maximum and the held count 1 or more, and the minimum no larger than the maximum. On an
  HPA whose annotation or range can't be read this way, neither action is offered and its header says so as a warning:
  correct or remove it in its YAML. When the range was changed during the hold, the header, the dialog and the
  confirmation lead with the range it has now, or the count it is fixed at, and say that its hold was overridden. They
  do not say that it scales: Kubernetes keeps an HPA off while its target has no replicas. A
  hold above 100000 replicas, or of an HPA whose maximum is above it, is refused.
- **KEDA.** An HPA a KEDA ScaledObject owns (by owner reference; labels are not read) offers neither action: KEDA
  writes its range back, so hold the ScaledObject instead (UP-134).
- A held HPA's minimum equals its maximum, so it is never reported as at its maximum (UP-133).
- The actions are for one object on one cluster: none runs across a cluster set.
- Tests: unit (`crates/flint-core/src/autoscaler_hold.rs`, `crates/flint-core/src/write_actions.rs`,
  `crates/flint-app/src/ui/write_confirm.rs`), ui (`crates/flint-app/src/ui/resource_actions.rs`,
  `crates/flint-app/src/ui/resource_actions_tests.rs`), e2e (`crates/flint-e2e/tests/hpa_hold.rs`).

### UP-136 See KEDA ScaledObjects that cannot scale or sit at their maximum
- **When** a KEDA ScaledObject on a watched cluster is not ready (`Ready` false: an invalid spec or missing target,
  failing triggers, or a target it cannot read or scale) or holds its fallback replicas (`Fallback` true) for over two
  minutes, or the HPA it owns cannot scale or sits at its maximum by the rules of UP-133.
- **Then** the cluster dashboard and the set cards show a **KEDA problems** count, apart from the HPA count and hidden
  while it is zero; clicking it opens ScaledObjects filtered to those objects. The ScaledObjects navigation entry
  shows the same count, the Problems toggle keeps only those rows, the problem lists name them, and a desktop alert
  follows the usual rules.
- A ScaledObject and its HPA give **one** problem, count and alert, under KEDA and named after the ScaledObject: the
  HPA is matched by its owner reference, never by name, and the ScaledObject's own failure comes before its HPA's.
  An HPA whose ScaledObject is not in the current list (deleted, or ScaledObjects cannot be read) keeps its problem
  under HPA. A switch between cannot scale and at its maximum stays one alert.
  A paused ScaledObject is never a problem, its HPA's included: paused by KEDA's `Paused` condition, a `paused`
  annotation of any value but a false, or a `paused-replicas` count, read as for UP-134. One whose minimum equals its
  maximum is never at its maximum. KEDA's conditions carry no time, so the two minutes count from when Flint first saw
  the failure; a failure counts as over only after two minutes without it, and a new one after that starts its own
  two minutes. One not ready for a reason Flint does not know says to see its conditions.
- Flint asks discovery whether a cluster serves ScaledObjects before reading them, and asks again every ten minutes
  where it does not: without KEDA there is nothing to check, the count is a hidden zero, and ScaledObjects are never
  listed, even for an identity that may not list them. When Flint may not read ScaledObjects or HPAs on a cluster
  that serves KEDA, the KEDA count, the ScaledObjects badge and their Problems toggle say it cannot be checked and are
  never zero. ScaledJobs are not covered.
- Tests: unit (`problems/keda_tests.rs`, `telemetry/problems.rs`, `telemetry/kept_discovery.rs`), ui
  (`dashboard_tests.rs`, `list_problems_tests.rs`, `alert_center_tests.rs`), e2e (`dashboard_counts.rs`,
  `telemetry.rs`).

### UP-155 Use a terminal-style keymap
- **When** I choose "Flint and terminal-style" under Settings > Keyboard and save.
- **Then** the keys in [`KEYMAP.md`](./KEYMAP.md) work at once, with no restart: `j` and `k` move over rows and panes,
  `g` and `Shift-G` jump to the first and last row, `/` filters, `:` opens the resource switcher, `?` the command
  palette, `l` opens the selected object's logs, `p` its previous logs, `s` a shell, `d` the overview, `y` the YAML and
  `Ctrl-D` starts a delete. The command palette lists each key beside the action. I can open logs, open a shell and ask
  to delete a pod without the mouse.
- The keys are off until chosen. They run the registered actions through their handlers and guards, so a write keeps its
  review and confirmation: `Ctrl-D` opens the delete confirmation and deletes nothing until I confirm. No other write
  has a key in this keymap. `s` is a write too, because a shell runs code in the pod: a protected cluster refuses it
  until I unlock or trust the cluster. Logs are read-only and open on a protected cluster.
- A text field and a shell tab keep their letters: `j`, `l` and `Ctrl-D` there are typed or sent to the shell, never
  run as commands.
- No action takes its target from the selection unless the object is on screen, as its details or as its row in a
  list: not behind Home, Alerts, Settings, Recordings, the Action Log, an overview, External Secrets or a maximized
  dock, not while a failed or paused connection is shown instead, and not for a row a filter hides in a narrow window
  that shows only the list. The menus disable it, the command palette leaves it out and its keys do nothing, with
  either keymap; the arrows and Escape leave a hidden selection alone too. It works again once the object is back on
  screen. A Shell or Logs still waiting for its object is dropped when it leaves the screen, and so is a review or
  a cluster-set preview that comes back then or once another row is selected; one asked for on Home is dropped once
  Home is not in front. A line says so. An edit kept on screen over a failed or paused connection keeps its place: its
  list is not shown, so nothing moves its selection. A dialog already open stays on the object it names. In the Helm releases
  and Port Forwards tabs the keys move over the tab's own rows and never act on the object behind them.
- The setting is one typed key, `keymap = "terminal"`, in `settings.toml`.
- Tests: unit (`crates/flint-core/src/settings.rs`, `crates/flint-app/src/ui/keymap.rs`), ui
  (`crates/flint-app/src/ui/keymap_tests.rs`, `crates/flint-app/src/ui/hidden_object_tests.rs`,
  `crates/flint-app/src/ui/resource_actions_tests.rs`), e2e (`crates/flint-e2e/tests/app/keymap.rs`).

### UP-137 See Karpenter NodePools and NodeClaims that cannot bring up nodes
- **When** a Karpenter NodePool (`karpenter.sh/v1`) on a watched cluster has `Ready` false (its NodeClass is not ready
  or its validation failed) or `NodeRegistrationHealthy` false (Karpenter found the nodes it launches keep failing to
  launch or register) for over two minutes; or has reached one of its non-zero `spec.limits` with what it has
  provisioned (`status.resources`) for longer than the shared at-limit wait (15 minutes by default, UP-133); or a
  NodeClaim's node registered but has not finished initializing ten minutes later, or Karpenter matched several nodes
  to it for over two minutes.
- **Then** the cluster dashboard and the set cards show one **Karpenter problems** count for NodePools and NodeClaims
  together, apart from the HPA and KEDA counts, hidden while it is zero; clicking it opens NodePools filtered to those
  with a problem when there are any, as the likely cause, and otherwise NodeClaims filtered to those with one. The
  NodePools and NodeClaims navigation entries each show their own count, the Problems toggle keeps only those rows,
  and the problem lists name them (a NodeClaim grouped under its NodePool). A NodePool at a limit says which one and
  how much is used, in Karpenter's own quantities ("now at its cpu limit (96 of 96)"; the wait is the NodePool's, over all its limits), and one that cannot launch nodes,
  a stuck NodeClaim and a ScaledObject that cannot scale add the failing condition's message, with credentials and
  quoted values hidden and cut to one short line, in place of "see its conditions". Desktop alerts and incidents keep
  Flint's own wording without it. A desktop alert follows the usual rules:
  one per NodePool, which stays one alert while it switches between unable to launch and at its limit, and one per
  NodePool for all of its stuck NodeClaims, however many there are.
- Left out on purpose, so that a NodeClaim being replaced as designed is never a problem: one not yet launched or
  registered (Karpenter deletes it after five or fifteen minutes and launches another, and the NodePool's
  `NodeRegistrationHealthy` reports the pattern once), one waiting on a node that is not ready (that node's own
  problem says so) or being rebooted, and one drifted (`Drifted` true) or deleting (its pace is set by disruption
  budgets, `do-not-disrupt` and PodDisruptionBudgets). A deleting NodePool, a limit of zero, a static NodePool
  (`spec.replicas`) and an `Unknown` condition are never problems either. `NodeRegistrationHealthy` stays false on a
  NodePool that has launched nothing since, so it counts only while one of the pool's NodeClaims was seen on its way
  in during the last 30 minutes. The two minutes count from the oldest failing condition's transition, and a failure
  counts as over only after two minutes without it. Unable to launch and at a limit are judged apart, and the one that
  has lasted longer is the NodePool's problem.
- A limit counts as reached when what is provisioned is equal to it or more: a NodePool whose room left is smaller
  than the next node it would launch is not seen as at its limit. Karpenter records no time for reaching a limit, so
  its wait counts from the first time Flint saw it there, and starts over after NodePools could not be read.
- Flint asks discovery whether a cluster serves `karpenter.sh/v1` NodePools and NodeClaims before reading them, and
  asks again every ten minutes where it does not: without Karpenter there is nothing to check, the count is a hidden
  zero, and they are never listed. When Flint may not read either of them on a cluster that serves Karpenter, the
  count says it cannot be checked and is never zero, and so do that kind's badge and Problems toggle. Behaviour on a
  real Karpenter cluster is not yet verified there. Older installs that serve only `karpenter.sh/v1beta1` count as not
  serving Karpenter: their count is a hidden zero, not a check.
- Tests: unit (`problems/karpenter_tests.rs`, `telemetry/problems.rs`, `telemetry/objects.rs`,
  `telemetry/kept_discovery.rs`), ui (`dashboard_tests.rs`, `list_problems_tests.rs`, `set_dashboard_tests.rs`,
  `alert_center_tests.rs`), e2e (`dashboard_counts.rs`, `telemetry.rs`).

### UP-141 See broken External Secrets stores and failing secrets

- **When** a watched cluster has an External Secrets sync failure, a store that is not ready, a ClusterExternalSecret
  with failed namespaces, a missing target Secret, or a stale periodic sync.
- **Then** the cluster and set dashboards show one **External Secrets problems** count, hidden at zero. Clicking it
  opens the relevant problem rows in a group-qualified list, prioritizing stores, then ClusterExternalSecrets, then
  ExternalSecrets. Each of the four resource lists has its own badge and supports the Problems toggle.
- Each broken store and failing ClusterExternalSecret has one problem and one alert with the number of failing
  ExternalSecrets grouped under it. Those ExternalSecrets still appear in their own list. Namespaced and cluster
  stores stay distinct. Changes to the affected count update the open alert silently. Recovery clears the alert
  according to the usual cooldown.
- Flint checks discovery before watching any kind and checks again after ten minutes if it is absent. A kind the
  cluster serves but Flint cannot read leaves the count unknown. An unreadable target is unchecked. Target checks
  request only the metadata of the named Secret.
- Left out on purpose: a target the operator deleted on purpose or which has not passed the one-minute grace after
  sync. Created-once, on-change and windowed resources do not count as stale. Alerts omit condition messages and
  Secret values.
- Tests: unit (health and grouping, alert lifecycle, target-check budget and discovery), UI
  (`dashboard_tests.rs`, `list_problems_tests.rs`, `set_dashboard_tests.rs`, `alert_center_tests.rs`), and
  fake API (`dashboard_counts.rs`, `telemetry.rs`).

### UP-138 Keep clusters watched from Settings
- **When** I open Settings > Cluster overrides.
- **Then** each row has a **Keep watching** column showing whether the cluster is kept watched (UP-123), and every
  cluster kept watched has a row. There is no global default: a cluster without a row is off. Changing it waits in
  the draft with the other overrides and is saved with them; Revert drops it, and Reset leaves it as it is. A
  context saved for a server it no longer points to shows Off until turned on again.
- A cluster the overview's toggle could not turn on now (disconnected, an unreadable kubeconfig, no server) can't be
  turned on here either, by click, keyboard or action; turning one off always can, and ends what runs under its
  background sign-in at once, as the toggle does.
- A Save that would keep more than 32 clusters watched is refused whole, with the same message as the toggle. A
  cluster whose definition changed since it was turned on is refused too, as is a Save that turns one on and changes
  the kubeconfig files at once.
- Turning it on for a cluster whose sign-in runs a command shows the same background sign-in switch as the overview,
  naming the command. Only a click on it gives consent, saved with the entry once given: it is bound, like the toggle's, to the
  definition the switch showed and the program it runs then, and given with the Save that writes the cluster's
  entry, or not at all. A program or definition changed since refuses the whole Save, and so does turning it off
  (anywhere) after the Save was asked for. Reverting drops a switch whose answer is still on its way. Saving without
  it leaves the cluster off, the row says why, and Settings stays open, a Save and close or quit included. Tab reaches
  the switch as any control in Settings, and Space or Enter on it works it as a click does.
- Tests: unit (`settings.rs`, `handle.rs`, `manager/keep_watching_settings_tests.rs`), ui
  (`ui/settings_keep_watching.rs`, `ui/settings_keep_watching_tests.rs`).

### UP-139 Keep a cluster watched for this session only
- **When** I open the caret beside a cluster's Keep Watching button (its overview or its sidebar menu) and choose
  **Keep Watching Just This Session** or **Stop Watching Just This Session**, or run the matching "… for This
  Session" palette action.
- **Then** keep watching turns on or off until Flint quits, without changing the saved choice (UP-123, UP-138). While
  it is set it wins everywhere: the background feed, alerts, the home card and whether a port-forward survives a
  switch away from the cluster. The sidebar badge and the home card or row add `· this session` (a cluster off for
  the session alone, or on for it while a kubeconfig file defining it can't be read, reads `paused · this session`),
  the overview shows it beside its button, and their tooltip says
  what a restart goes back to. The button and the sidebar menu entry name what a click does to the saved choice:
  **Keep Watching** saves it on, **Stop Watching** saves it off, whatever the session shows.
- Changing the saved choice, from the button or Settings, leaves the session's choice. **Use Saved Setting** (in the
  caret, and the palette's **Use Saved Keep Watching Setting…**) or a restart drops it. Use Saved Setting that would
  bring back a saved on past the cap of 32, counted over what is watched now, is refused and the session's choice
  stays. Saving on a cluster off for the session, from the button or Settings, does not count toward the cap: the
  session's Off keeps it unwatched.
- Clusters on for this session count toward the cap of 32. A cluster whose sign-in runs a command still runs nothing
  until its background sign-in switch is turned on, and that consent lasts until Flint quits at most. Every Off ends
  the cluster's sign-in at once, before anything queued: Stop Watching Just This Session, Use Saved Setting when the
  saved choice is off, turning the saved choice off from the button or Settings (the session's choice still decides
  whether it is watched, but its sign-in has to be turned on again, and its port-forwards go on), and the background
  sign-in switch. Turning the switch off ends the cluster's port-forwards too, a session's choice or not, so it asks
  first when any run (UP-24); only Cancel keeps the sign-in on, and a question that cannot be shown or closes
  unanswered turns it off anyway; a quit with it open removes the saved consent before Flint exits, so the next
  launch asks again. A click on that switch counts the Offs when it is made: one answered after an Off, or after a newer
  click, is dropped. While keep watching is on for the session alone, the switch's consent is held for the session and
  written nowhere; otherwise it is saved with the cluster's entry, unless the saved choice changed since the click,
  which writes nothing. A consent is used only on the route it was given on, by the background watch too. The cap of
  32 also stops a running background watch past it, after a reload: past it a cluster reads not watched, its
  port-forwards no longer survive a switch and no background sign-in runs for it, while its session choice stays
  and resumes once a slot frees. Turning the saved choice off for a cluster the
  session keeps on leaves a port-forward on its own connection until a switch away. A home row off for the session
  over a saved on offers **Stop Watching**, which saves it off. A context pointed at another server or proxy
  drops the choice. Only the saved choice is written.
- Tests: unit (`manager/keep_watching_session_tests.rs`, `ui/keep_watching.rs`, `ui/home.rs`), ui
  (`ui/header_tests.rs`).

### UP-140 Protect a node from Karpenter disruption
- **When** I select a node Karpenter manages, on a cluster that serves Karpenter, and choose Protect from Disruption…
  from its row menu, or Allow Disruption… on a protected one.
- **Then** a confirmation names the cluster, server and node, after any GitOps warning, and says what protection does:
  Karpenter stops consolidating the node and replacing it for drift, while expiry, interruption and deletion still
  remove it. Protect sets `karpenter.sh/do-not-disrupt: "true"`; Allow Disruption removes it. Nothing else of the node
  is written. The server dry-runs the change at review, so RBAC or a webhook refusing it shows before the
  confirmation. The write is one merge patch bound to the node's uid and to the version read just before it: an
  annotation other than the reviewed one (even two values that read alike), a node Karpenter no longer manages, or any
  change between that read and the write, is a conflict that opens a new review, and nothing is overwritten or
  retried. A cluster that does not keep the annotation as sent shows a warning, not "Protected". A protected cluster, a
  kubeconfig that can't be read or a refused permission disables or refuses each action as for UP-53 and UP-54.
- **Already being replaced.** A node Karpenter has already chosen to disrupt carries its `karpenter.sh/disrupted`
  NoSchedule taint. Protect is still offered, but its confirmation says first that Karpenter is already replacing the
  node and that protecting it now may not stop that, and once written it shows a warning that the replacement may
  still go ahead, not "Protected". This is read from the node the review reads; the NodeClaim is not read.
- **Offered.** Only where discovery lists Karpenter v1's `nodeclaims.karpenter.sh`, and only once the node has loaded
  and carries Karpenter's `karpenter.sh/nodepool` label or is owned by a Karpenter NodeClaim. Karpenter protects a node
  only for the value `"true"`: a node with another value offers Protect, which replaces it.
- **Shown.** A protected node's detail header says "Protected from Karpenter disruption" without opening the menu,
  and its row in the Nodes list carries a **Protected** marker, read from the list's own metadata. A paused or held
  ScaledObject or HPA says so in its header, and its row carries a **Paused** or **Held** marker. A list does not read
  an HPA's range, so its marker reads **Hold saved**, which is true whether the hold is in force or was overridden. As a warning, the header
  also says when the annotation holds another value, which does not protect the node, and when Karpenter has already
  chosen the node for disruption, protected or not. A cluster set's list draws the marker too, and a
  row that a GitOps tool manages shows both markers.
- **Counted.** A cluster's card, on Home and in a set, and its overview count paused or held ScaledObjects, held HPAs
  and protected nodes, each hidden at zero, in the text's own colour. Clicking a count opens its kind's list filtered
  to those objects, and a **Held** filter on Home shows only the clusters with one and those not checked for one.
  Home's compact table and its line of folded healthy clusters name the holds too. A hold is never a problem: it
  changes no problem count, order or alert. A kind Flint cannot read is named as not checked. An autoscaler is held by
  its annotations, in the count as on its row.
- **NodePool.** The Nodes list has a **NodePool** column, from Karpenter's `karpenter.sh/nodepool` label,
  drawn only while some node has one; it is text and does not open the NodePool.
- The actions are for one node on one cluster: none runs across a cluster set.
- Tests: unit (`crates/flint-core/src/karpenter_protect.rs`, `crates/flint-core/src/write_actions.rs`,
  `crates/flint-app/src/ui/write_confirm.rs`), ui (`crates/flint-app/src/ui/resource_actions.rs`,
  `crates/flint-app/src/ui/resource_actions_tests.rs`), e2e (`crates/flint-e2e/tests/karpenter_protect.rs`).

### UP-160 Suspend or resume a CronJob
- **When** I select a CronJob and choose Suspend… from its row menu (or the Resource menu or command palette), or
  Resume Schedule… on a suspended one.
- **Then** a confirmation names the cluster, server, namespace and CronJob, after any GitOps warning, and says what the
  change does, read from the live CronJob at review. Suspend: Kubernetes starts no new Job on its schedule until it is
  resumed, and the Jobs it reports running now (counted) keep running. Resume: Kubernetes starts Jobs on its schedule
  again, and Kubernetes may start a Job at once for the latest run missed while suspended, with a
  `startingDeadlineSeconds` only if it was due within that many seconds, and as its `concurrencyPolicy` allows
  (`Forbid` skips it while a Job of it runs). Each sets `spec.suspend` (`true` or `false`) and nothing else. The
  server dry-runs the change at review, so RBAC or a webhook refusing it shows before the confirmation. The write is
  one merge patch bound to the CronJob's uid and to the version read just before it: a `spec.suspend` other than the
  reviewed one (an absent field and `false` are told apart), a `startingDeadlineSeconds` other than the reviewed one
  (changed, added or removed), or any change between that read and the write, is a conflict that opens a new review,
  and nothing is overwritten or retried. A cluster that does not keep the value sent shows a warning, not
  "Suspended". Enter confirms both, as for Pause: each can be undone with the other. A protected cluster, a
  kubeconfig that can't be read or a refused permission disables or refuses each action as for UP-53 and UP-54.
- **Offered.** Only once the CronJob has loaded: Suspend when `spec.suspend` is absent or `false`, Resume Schedule when
  it is `true`, neither when it holds anything else.
- The actions are for one CronJob on one cluster: none runs across a cluster set.
- Tests: unit (`crates/flint-core/src/cronjob_suspend.rs`, `crates/flint-core/src/write_actions.rs`,
  `crates/flint-app/src/ui/write_confirm.rs`, `crates/flint-app/src/ui/detail_access.rs`), ui
  (`crates/flint-app/src/ui/resource_actions.rs`, `crates/flint-app/src/ui/resource_actions_tests.rs`), e2e
  (`crates/flint-e2e/tests/cronjob_suspend.rs`).

### UP-161 Trigger a CronJob now
- **When** I select a CronJob and choose Trigger Now… from its row menu (or the Resource menu or command palette).
- **Then** a confirmation names the cluster, server, namespace and CronJob and shows the exact Job it creates, as it is
  sent: named `<cronjob>-manual-<suffix>` (the CronJob's name shortened so the whole fits 63 characters, without a `.`
  or `-` left at the cut, a fresh random suffix each review), with the `jobTemplate`'s `spec`, labels and annotations,
  `cronjob.kubernetes.io/instantiate: manual`, and a controller owner reference to the CronJob, as `kubectl create job
  --from=cronjob/<name>` makes it. It says, read from the live CronJob at review: the CronJob itself does not change;
  whether the Job starts its pods once created or, from a template with `suspend: true`, is created suspended; for a
  suspended CronJob, that the schedule stays suspended (and the Job runs all the same, unless it is created suspended);
  how many Jobs it reports running, which this one runs beside; and that its `concurrencyPolicy` covers only the Jobs
  Kubernetes starts on its schedule, so a scheduled run can start while this one runs. No GitOps "will be reverted"
  warning: nothing of the CronJob is written.
- The server dry-runs the Job's creation at review, so RBAC, a webhook or a quota refusing it shows before the
  confirmation. The review binds the CronJob's uid and its raw `jobTemplate`, `suspend` and `concurrencyPolicy`. On
  confirm, Flint reads the CronJob once more: another uid or another value of any of those (a template edited, the
  CronJob replaced) is a conflict that opens a new review, and nothing is created; a status update is not. Then the
  write is one `POST` of the Job reviewed, a separate request, never retried. A change to the CronJob between that last
  read and the `POST` is not seen: the Job created is still exactly the one shown, made from the template as it was at
  review. A Job of that name made by then is refused by the server (409); the new review says so and picks a new name. A
  Job whose template sets `suspend: true` is said to be created suspended, starting no pod, never to run. A cluster that
  stores the Job other than sent (its labels, annotations, owner reference, or what any container or init container
  runs: name, image, command, args, env, envFrom, defaults the server adds aside) shows a warning, not "Created". Enter
  confirms: it is a create that stops nothing. A protected cluster, a kubeconfig that can't be read or a refused
  `create` of Jobs in the namespace disables or refuses it as for UP-53 and UP-54.
- **Offered.** Only once the CronJob has loaded, suspended or not; not over a `spec.suspend` Flint can't read.
- For one CronJob on one cluster: it does not run across a cluster set.
- Tests: unit (`crates/flint-core/src/cronjob_trigger.rs`, `crates/flint-core/src/write_actions.rs`,
  `crates/flint-app/src/ui/write_confirm.rs`, `crates/flint-app/src/ui/detail_access.rs`), ui
  (`crates/flint-app/src/ui/resource_actions.rs`, `crates/flint-app/src/ui/resource_actions_tests.rs`), e2e
  (`crates/flint-e2e/tests/cronjob_trigger.rs`).

### UP-163 Undo a Deployment's rollout
- **When** I select a Deployment and choose Undo Rollout… from its row menu (or the Resource menu or command palette).
- **Then** Flint reads the ReplicaSets the Deployment controls (listed by its whole selector) and picks its previous revision: the highest
  `deployment.kubernetes.io/revision` below the Deployment's own. A confirmation names the cluster, server, namespace
  and Deployment, the revision it goes back from and to, and the ReplicaSet that revision is kept in; it says only the
  pod template changes (replicas, strategy and the rest of the spec stay) and shows the pod template's whole diff,
  current against that revision (without the `pod-template-hash` label the controller adds). Unlike `kubectl rollout
  undo`, the Deployment's annotations are not copied from the ReplicaSet: what is shown is all that is written. The
  GitOps "will be reverted" warning is read from the live Deployment, as for any write.
- **Refused, saying why**, before any confirmation: no earlier revision is kept (its `revisionHistoryLimit`), the
  Deployment never rolled out (no revision annotation), it is paused, the earlier revision has the same template, or its
  controller has not taken up its latest change yet (its template is not the one of the revision it says), so the
  revision below would not be the previous one, or two of its ReplicaSets claim the same revision (which one is meant
  is ambiguous, so none is picked).
- The server dry-runs the change at review, so RBAC, a webhook or a quota refusing it shows before the confirmation.
  The review binds the Deployment's uid, pod template, revision and `paused`. On confirm, Flint reads it once more:
  another value of any of those is a conflict that opens a new review, and nothing is written; a status update or a
  scale is not. Then the write is one JSON Patch that tests the uid and the `resourceVersion` of that last read and
  replaces `spec.template` whole: a change after that read fails the test (the server's 422) or is refused as a
  conflict (409), told either way as the Deployment changed since the review, never overwritten,
  and never retried. A cluster that stores another template than the one its dry run stored at review (a webhook
  putting back a field the undo removes, say) shows a warning, not "Put back".
- Enter cancels: it replaces every pod with an older template. A protected cluster, a kubeconfig that can't be read,
  or RBAC refusing the patch of the Deployment or the list of ReplicaSets in its namespace disables or refuses it as
  for UP-53 and UP-54.
- Once written, its rollout is followed as for a restart (UP-53): done, stuck or failed, in the same notice.
- For one Deployment on one cluster: it does not run across a cluster set.
- Tests: unit (`crates/flint-core/src/rollout_undo.rs`, `crates/flint-app/src/ui/write_confirm.rs`), ui
  (`crates/flint-app/src/ui/resource_actions.rs`, `crates/flint-app/src/ui/row_actions_tests.rs`), e2e
  (`crates/flint-e2e/tests/rollout_undo.rs`).

### UP-166 See what Flint changed
- **When** I open Action Log (the sidebar's entry under Recordings, or Show Action Log in the palette) after changing
  something, alone or on a fleet.
- **Then** every change Flint sent or refused to send is listed, newest first: when, what was done to which object, on
  which cluster, and how it ended (done, stored differently, partly done, not sent, failed, unclear), with its
  rollout's end once that was followed. Selecting one shows its server, kubeconfig user, object UID, dry run, the
  reason it did not go through and a drain's pod counts. A fleet run has an entry per cluster, the skipped ones too,
  with its place in the run, and says when some have none, as after Flint quit during it.
- Quitting does not wait for a change still under way, and does not stop it: it is listed as unclear, since its answer
  came after Flint was gone.
- It is local activity on this computer, not a team audit log, and the screen says so: changes made by others or with
  other tools are not in it. No entry holds a manifest, a Secret's value or a message from a server.
- It survives restarts, follows changes as they end, and reads no cluster. Opening it closes the list, detail and
  overview behind it. Up and down move through it and Esc closes it, as does picking the cluster already open.
- Export… saves the whole log to a file, one JSON entry a line. It refuses the log's own files.
- Keeping it never gets in a write's way: no write waits for it, fails with it or asks more because of it. A log that
  cannot be saved is said on the screen, and tried again with the next change.
- Opening a shell and forwarding a port are not listed.
- Tests: unit (`crates/flint-core/src/action_log_tests.rs`), ui (`crates/flint-app/src/ui/action_log_tests.rs`), e2e
  (`crates/flint-e2e/tests/action_log.rs`: an entry for each kind of write and each fleet member), app e2e
  (`crates/flint-e2e/tests/app/action_log.rs`: a change is listed, and kept when Flint quits right after it).

### UP-158 Give the list more room
- **When** I collapse the cluster sidebar (Cmd-B, or View > Hide Cluster Sidebar), the navigation pane (Cmd-Alt-B, or
  View > Hide Navigation Pane), or maximize the dock (Cmd-Alt-J, or View > Maximize Dock; Ctrl instead of Cmd on
  Linux).
- **Then** the sidebar shrinks to a strip with one status dot per cluster: its tooltip is the row's (name, server,
  state), a click selects the cluster, or chooses it while I am choosing clusters for a set (the dot is ringed when
  chosen), and a settings error shows as a marker with the same message. The navigation pane takes no room, and a
  "Show navigation" cue at the sidebar's foot brings it back. The list and detail get the freed width.
- Collapsed panes cannot be resized; expanding restores the widths I had. Both choices are kept in `state.toml` and
  restored at launch. The menu items read Show or Hide (Maximize or Restore) by state; the navigation one also works
  with no cluster open.
- A maximized dock fills the main column (not saved): opening a kind, an object, an overview or Home shows the main
  area again, hiding the dock ends it, and a refusal or drain notice stays visible over it. The keys do nothing while
  I type in a field, and on Linux a shell tab keeps Ctrl-Alt-B and Ctrl-Alt-J for its program.
- The automation state reports `panes` (sidebar and navigation collapsed, dock maximized, main covered).
- Tests: ui (`ui/workspace_tests.rs`, `ui/palette_tests.rs`), unit (`ui/registry.rs`, `workspace.rs` layout).

## M6: Install

### UP-80 Install from the DMG
- **When** I install from the DMG on a clean Mac.
- **Then** the app opens without Gatekeeper warnings, on both Apple Silicon and Intel.
- Tests: manual, plus a CI smoke test of the DMG (`scripts/smoke-macos-app.sh`).
- Before M6, releases already ship the DMG with an ad-hoc signed `Flint.app` (#175). It installs the same way, but the
  first launch of a browser download needs Open Anyway in Privacy & Security, or removing the quarantine flag (README).
  Signing and notarization, which make the warning go away, stay in #25.

### UP-81 Install with Homebrew
- **When** I run `brew install --cask flint`.
- **Then** the app is installed and `flint` is on my `PATH`.
- Tests: manual, plus a CI smoke test.

---

## M7: Fleet actions (v0.8)

### UP-100 Restart or scale a workload on several clusters
- **When** I select a Deployment, StatefulSet or DaemonSet in a cluster set's combined list and choose Rollout Restart
  Across Set… or Scale Across Set….
- **Then** Flint dry-runs every member, up to four at once, and lists them, in the set's order, each with what its dry
  run said: those that passed start chosen and can be unchecked, and it goes on only with at least one chosen. One
  confirmation then has one row per member, numbered in run order, with its server, its colour tag and protection, and what only
  that member needs said, or the reason it is left out; a change that is the same on every member is said once. It says
  that the run waits for each rollout and for how long, and that members already changed stay changed after a failure.
  The run goes only to the chosen ones. When no member can run, it says why at once, with nothing to choose or
  confirm. Protected, paused and disconnected members are left out with that reason, and nothing here unlocks a cluster. The run goes one member at a
  time, waits for each member's rollout to finish before the next, and stops at the first failure or rollout that
  fails or times out, reporting which members were done and which were not. A scale says, under each member, the HPA or
  KEDA ScaledObject that may set another count there, or that they could not be read or KEDA could not be looked for,
  and once for all the members
  that have none. The confirmation opens by itself after the dry runs, so Enter cancels it, whatever the action: only
  its button starts the run.
- **And** there I can choose Run First on another member, which then goes first with the others in the set's order, and
  tick Pause after the first cluster. The run then ends once the first member's rollout has finished, and no other
  member is written. Going on is Continue with the Remaining N (UP-102), which reviews, dry-runs and confirms the
  others again. A first member that fails stops the run as it does without a pause. The rows stay where they are
  when I choose another first member: only their numbers change.
- Tests: unit (sequencing, stop on failure, partial result), e2e (`flint-e2e/tests/fleet_actions.rs`), ui
  (`workspace_sets_tests.rs`).

### UP-101 Apply one manifest to several clusters
- **When** I choose Apply YAML Across Set… or Delete Across Set… in a cluster set.
- **Then** I see a server-side dry-run result per member before anything changes. A member that fails before its
  write (it cannot connect, cannot be reviewed, or its dry run is refused) is left out on its own, without asking,
  and gets no request; the target list, the confirmation and the run's report each list it with why. Restart and
  scale leave such members out the same way. The other members start chosen and can be unchecked, and the run goes
  only to the chosen ones. Protected, paused and disconnected members are left out as above. The run goes one member
  at a time; a failed write, or a rollout that fails or times out, stops the whole run. Apply YAML waits for each
  member's rollout before the next; delete does not wait, and the confirmation and the report say so: each member
  reads "deletion requested", never done, as a finalizer may still hold the object. The confirmation shows the first 40 lines of each member's
  dry-run diff and says how many more there are; View Full Diff opens that member's whole diff. A delete's target
  list and confirmation say, under each member, what it takes with it there (what a Namespace holds, the custom
  resources of a definition, a claim's volume), read live from that member as a delete on one cluster reads it, and
  which counts could not be read there and why. The target list and the confirmation hold only while the members
  they would still write keep their connections: a member left out after its dry run, or unchecked, may reconnect
  without closing them. One unchecked whose connection changed can't be checked again: its dry run was made on the
  earlier connection, and its row says so. Edit Manifest Again then closes the list and says why, as the manifest
  is for every member planned.
- Tests: unit (`fleet_tests.rs`), e2e (`flint-e2e/tests/fleet_actions.rs`), ui (`workspace_sets_tests.rs`).

### UP-102 Keep a fleet run going and read its report later
- **When** I close a fleet run's results while it is still going.
- **Then** the run goes on in that window, one member at a time, and a strip says where it is. Show Fleet Run Report
  opens the results again, while it runs and after it ends; the report lists each member as done, failed with why,
  left out with why, not tried, or unknown when Flint cannot tell how it ended. A member changed before its rollout
  failed reads as changed. One whose write got no clear answer reads as one that may have changed, and one that stored
  something else is not counted as having what was asked for. A rollout that timed out, could not be read or was
  superseded reads as not confirmed, and stops the run too. Once the run has ended, the report's title and the strip lead with how it ended and on how
  many of all its members, with the object's kind, namespace and name. The strip is green only when every member got
  what was asked for, apart from those I unticked: a run that failed, stopped, paused or left a member out is not. The
  member lines scroll, and the outcome, Stop Run and Continue stay in sight. Stop Fleet Run stops it before the
  next member. Right before each member's turn the run checks every acting member's connection, and stops, saying
  which, once one is no longer the one it was reviewed on (a disconnect and reconnect included). A stop that ends up
  skipping no member and cutting no rollout wait is reported as finished. While a run goes, no other fleet action
  starts in that window and its report cannot be dismissed. Closing the window or quitting while it goes asks
  first, and Enter cancels; confirming stops it before its next member and loses its report. After a stop or a pause,
  Continue with the Remaining N reviews, dry-runs and confirms the members not tried again, on their current connections, as
  a new run; only on the same cluster set, and only one Continue at a time. Its report keeps how
  every other member of the earlier run ended, marked so, and counts them. With another set open, Continue reviews
  nothing and says to open that set again.
- Tests: unit (`fleet_tests.rs`, `closing_tests.rs`, core `fleet_tests.rs`), ui (`workspace_sets_tests.rs`).

### UP-103 Start a fleet action from Home's problem list
- **When** Home's problem list shows a problem of the same Deployment, StatefulSet or DaemonSet on two or more
  clusters kept watching, and I choose Restart on N Clusters… or Scale on N Clusters… under "Same workload on
  several clusters".
- **Then** the same review, server dry run, plan, confirmation and run as UP-100 follow, on those clusters, without
  opening a cluster set or selecting any of them. A cluster only watched in the background is connected first, as its
  watching connection only reads: while that takes time or needs a sign-in, a dialog lists every cluster with where it
  stands. A token or certificate connects at once. A cluster that signs in with a command waits for a click on a
  button naming it and the command, which runs it once; one button covers several clusters only when their runs are
  the same in every part. OK and Enter never run one. A cluster that can't be connected says why and is left out; so
  does one whose background connection goes down, or that is no longer kept watching, before it is connected. Any
  other can be left out by unticking it: its sign-in is withdrawn, also one waiting its turn, a command running for it
  is ended and what was connected for it is disconnected. Ticking it again starts over, and a command needs a new
  click. Continue goes on to the review once the others are connected, also with only one left. Cancelling there or
  later, or the run ending, disconnects what was connected for it; the clusters stay watched. While another fleet
  action holds one of the clusters, also one whose window was closed as it wrote, the action is refused and says so.
  A cluster I had disconnected is so again after the action, or once the last port-forward started on it meanwhile
  ends, unless I selected it or opened it in a set by then.
  A port-forward can't start or restart on a cluster signed in with a click for the action alone: it says to select
  the cluster, as that connection ends with the action (UP-24). A cluster still connecting when the action is clicked
  is left out and says so, also if it is up by the time the plan is made. A sign-in whose turn passed without running
  says why on its cluster's line. Once confirmed, the run stops before its next write, the first included, if a
  cluster still to come has lost its connection, and names it. A cluster that is
  paused, protected, or no longer on the exact connection Home drew it on (the same URL under a changed definition or
  a replaced connection included, even before the window has caught up) is left out with why and sent nothing; so is
  one that is neither connected nor read by a live background connection, which selecting it once connects. When none
  of the clusters can be changed, both buttons are disabled and say why for each, and how to connect one. With the
  problem on more than five clusters, the button reads Restart on Up to 5 of N Clusters… and first lists them all:
  those that can be changed are chosen up to five, the others (a cluster still connecting included) say why not and
  can't be chosen, and it goes on only with two to five chosen; the list scrolls when it is long. The clusters chosen
  there are not asked about again: the plan follows their dry runs, without UP-100's list. Each cluster is judged by
  its own checks, never by what an open cluster set says of its row. Where a cluster's row showed the workload's uid,
  its review is bound to it: the same name deleted and created again there is refused. The click is refused, and
  nothing is reviewed, if Home no longer shows that problem on each of the clusters it acts on, each on the connection
  and uid Home showed it with. Every dialog a Scale opens says scale, and a Restart's says restart. Consent covers
  that one run; a failed write or rollout stops it, and the run stops before its next cluster once any acting
  cluster's connection changes (UP-102). Continue with the Remaining N connects the clusters not tried again where
  needed, and plans them as they were admitted from Home, held to the same connections and uids: one whose connection
  changed or was replaced since, even back at the same server, is left out with why. While a fleet run goes in the
  window, Home's fleet actions are disabled, saying why.
- Tests: unit (`cross_cluster_problems_tests.rs`, `fleet_home.rs`, `fleet_connect_view.rs`, `fleet_tests.rs`), ui
  (`workspace_sets_tests.rs`), e2e (`flint-e2e/tests/fleet_actions.rs`, `flint-e2e/tests/fleet_connect.rs`), app e2e
  (`app/home_fleet.rs`).

## M8: Recordings (after 1.0)

### UP-110 Record a workload
- **When** I choose Record on a Deployment, close its log tab and keep working, and its pods restart and get replaced.
- **Then** the recording keeps every pod's logs, the workload's events and its pods' CPU and memory, with no gaps
  across restarts, and it survives quitting and relaunching Flint. Record is on a Deployment's, StatefulSet's,
  DaemonSet's, Job's or Pod's row menu, its detail pane and Home's problem rows, and Record Selected Object is in
  the palette; once recorded, the row menu and the pane offer Stop Recording instead, and offer Record again as
  soon as the recording ends, from any cause. A start is bound to the
  row's cluster as it was read (a cluster set's row, to the server it was admitted on): its server, its confirmed
  definition and its whole definition, so another user, token, exec plugin or TLS setting on the same server and
  proxy refuses it too; and to the object's uid, so a workload or pod deleted and created again under the same name
  is not recorded, and a pod's recording follows only the pod it was read on. A workload or pod replaced under its
  name ends its recording, and the replacement's row offers Record, never Stop for the earlier one's, and no line of the replacement's pods is kept: a new pod's lines wait until the workload is found unchanged. Record built after such a change, from a pane
  or row read before it, is still bound to what was read. A start is answered with a recording already running only
  when both are bound to the same object. The app and again the core refuse a start that no longer holds; Stop
  Recording on such a row stops nothing. A Home row is recorded only when it says
  the object's uid: a lone pod or Job, or the workload a row is about, but not an owner several pods are grouped
  under by name. It records through the cluster's existing connection, reading only. "Recording Deployment web in
  demo" shows for a moment after it starts.
- Tests: unit (store, retention, `manager/recordings_tests.rs` star, delete, a moved or changed start, a missing
  or replaced uid and reuse only on the same object, `recordings/capture_tests.rs` admitted pods,
  `ui/recordings_tests.rs`, `cross_cluster_problems_tests.rs` uids and fingerprints), ui (`row_actions_tests.rs`
  menus, `workspace_sets_tests.rs` a moved set row and another user on the same server, before and after Record is
  built), e2e (`tests/recordings.rs`: the same running Deployment recording keeps both pods' logs, events and
  usage across a pod replacement on the fake API server, a repoint before the screen hears, another user on the same server, an
  object replaced under its name, a replacement's pod logs, a workload that cannot be read and the running recordings
  published as they start and end; app `tests/app/recordings.rs`: the row menu, the detail pane, the palette,
  Home, and a recording that ends by itself showing on the pane), cluster.

### UP-111 Catch trouble I wasn't watching
- **When** automatic recording is on for a cluster and a pod starts crash-looping.
- **Then** a recording of its workload starts by itself (at most 10 pods), I get a notification, and it stops 30 minutes
  after the workload is healthy. On clusters where it is off, nothing records. It is turned on per cluster in Settings'
  Cluster overrides (Record trouble), records only while the cluster is kept watching, on the connection it is watched
  on, and ends when that connection's definition changes or it is turned off; with Keep watching off its cell says
  "On, waiting". At most 4 such recordings run at once over all clusters, 2 of them of failed Jobs, each for at most 4
  hours. A workload that fails now and is not recorded, because of a limit or a start that failed, is named above the
  list on the Recordings screen with its cluster, why, and Record. That Record starts a recording by hand: with the
  logs that led up to the failure, with no pod limit, until I stop it. As an automatic start it is bound to the object
  found under the name when it starts, and it is refused when that object can't be read, once the workload is no longer
  left out, or when its cluster's definition changed. It reads the logs of up to 100 failed instances and an automatic
  recording up to 10, and only of pods told to be that object's own; the timeline says how many more there were. A recording that left pods out at its limit says how many.
  The notification follows the cluster's alert choice; with alerts off, the recording is still made and listed. It
  shows at once on the Recordings screen, the detail pane and the row menu.
- Tests: unit (`recordings/trigger.rs`, `logs/workload.rs` pod cap, `recordings/capture_tests.rs`, `settings.rs`
  round trip, `notifications.rs`, `manager/recordings_tests.rs` published starts and ends), e2e
  (`tests/recordings.rs`: an automatic start is published; one workload past the limit is told and recorded by hand),
  view (`ui/recordings_tests.rs` a workload left out, `settings_thresholds_tests.rs` a waiting row), app e2e
  (`tests/app/recordings.rs`: an automatic recording shows on the open Recordings screen; a workload past the limit is
  named and recorded).

### UP-112 Replay what happened
- **When** I open Recordings (the sidebar's entry under Home, or Show Recordings in the palette), pick a recording from
  its cluster's list, and click the OOMKilled event on its timeline.
- **Then** the logs jump to that moment, with the lines leading up to it above and the CPU and memory tracks showing
  usage around it. The timeline starts on the whole recording; Zoom In, Zoom Out, Earlier and Later (`=`, `-`, the left
  and right arrows) move the stretch shown, so every event, sample and line of a long recording can be reached. A
  running recording opens on its newest lines and keeps up with its end. Moved to an event, zoomed in elsewhere or
  scrolled up it does not, and offers Jump to Newest (`End`). A zoom or a move shows its stretch, with its times, once
  that is read; when it can't be, or a refresh fails, what is shown stays, with why and when it was read, and Live
  becomes "Live at" that time. The list has the clusters with a running recording first, then by their newest one. It
  marks recordings still running, and changes as soon as one starts or ends. A search (`/`) and filters for state,
  cluster and cluster set narrow it. The header names the recording's cluster whole, and which connection of it when
  its context was re-pointed since; the sidebar says how many recordings run here, and how many of those are paused. Tab and the up and down arrows move through recordings and events, Return opens or jumps, and Esc goes back.
  Everything is read from this computer's store, so it works with every cluster offline, and browsing leaves another
  Flint's running recordings alone. Opening Recordings closes the cluster's list, detail and overview behind it
  (asking first about an unapplied edit or an unsaved set); it gives way once another view opens. The selected
  recording (the one open, or the one the keys are on) has Stop while it runs, Star or Unstar, and Delete, which asks
  first (Enter cancels) and is refused while it runs. They name it, and act on that one even when the list moves. A recording a Flint that crashed or was force-quit left open
  lists as Interrupted, not running, as soon as that Flint is gone, so Delete is offered at once; listing never
  ends or changes it. Its timeline ends at the last it stored or paused, not now; once another Flint writes to the
  store it is ended there, and still lists as Interrupted. So does one whose end this Flint could not store (a
  full disk); Stop ends it there. With no recording yet, the screen says how to record one and offers Home's problems and the
  automatic recording settings. "No events" shows only when Flint read the events over the whole stretch shown (but for
  the last check still due) and none matched. After a pause, a missed or skipped check, pods that could not be listed
  or were left out, or events removed for room, it says "No events recorded", as for a recording an older Flint made.
  A recording that could never read its events or usage says so in their place, naming what failed: the events, its
  pods, the workload or a missing metrics-server. When only some checks failed, a note under the tracks says how many.
- Tests: unit (`recordings_model` an interrupted axis, `recordings_uncaptured.rs`, `recordings/uncaptured.rs`, `recordings/read.rs`, `recordings/store_tests.rs` gone writers,
  `manager/recordings_tests.rs`), ui (`ui/recordings_tests.rs`, leaks too), e2e (`tests/recordings.rs`: a recording a
  gone Flint left, one made where events are forbidden), app e2e (`tests/app/recordings.rs`: open a seeded recording and
  click an OOMKilled event to bring the log lines before and after it into view; events forbidden).

### UP-113 Recordings stay within their limits
- **When** recordings reach their age or size limits.
- **Then** the oldest data is removed first, starred recordings are kept, and the file is owner-only. A starred
  recording that reaches its own size limit while it runs stores nothing more: it shows "Full: no longer recording",
  never Live, and since when, on the open list as soon as it fills. The sidebar counts it as full, not as running. The log ends with a line saying that nothing more
  is kept from any container. Unstarring it lets the same log streams record again in place of its oldest data, each
  after a marker with what it missed. Whenever rows were lost, the list and the timeline say "Capture incomplete" with how many.
- Tests: unit (`recordings/store_tests.rs`, `recordings/uncaptured.rs`), view (`ui/recordings_tests.rs`).

### UP-114 Credentials expire while recording
- **When** a recorded cluster's token expires and its exec plugin would need to run.
- **Then** the recording pauses: its row and header say "Paused: sign-in needed" (or "Paused: disconnected"), the
  timeline lists the pause it is in first, and the sidebar counts it as paused. A pause for a sign-in sends one
  notification, when alerts are on for its cluster; a click on it opens Recordings. No plugin runs in the background.
  Recordings offers that cluster's Sign In Once, the same as on Home and with the same rules, or Open Cluster where it
  signs in elsewhere. Signing in resumes the recording with the gap marked.
- Tests: unit (`recordings/capture_tests.rs`, `notifications.rs`), view (`ui/recordings_tests.rs`), e2e
  (`tests/recordings.rs`: told once), app e2e (`tests/app/recordings.rs`).

### UP-116 Export a recording
- **When** I export the last 30 minutes of a recording.
- **Then** I get a folder with the logs as text, the events and metrics as CSV, and a README with the time range and
  everything Flint knows to be missing from it, after a warning that redaction is best effort: credentials Flint
  recognizes are replaced, and others can remain. A cluster name that can be the server's address is hidden.
- Tests: unit (`recordings/export_tests.rs`), ui.

## Always true

### UP-90 Flint never writes kubeconfig files
- Tests: unit (no write paths), review.

### UP-91 Nothing reaches a cluster unless I selected it or chose to keep watching it
- Tests: unit, ui (UP-01).

### UP-92 Destructive actions always show the cluster and namespace
- Tests: ui, review.

### UP-93 Nothing is sent to an AI tool without my action
- Log lines reach a CLI only after I click and confirm, or after I chose "Always for this cluster" for that cluster.
  Flint never sends on its own.
- Tests: unit, review.
