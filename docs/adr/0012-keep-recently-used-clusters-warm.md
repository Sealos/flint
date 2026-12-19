# Keep recently used clusters warm

**Not scheduled before 1.0** (#247, after 1.0). Cluster sets ([ADR-0014](./0014-cluster-sets-and-combined-views.md))
come first and work without warm clusters.

This amends [ADR-0008](./0008-watch-everything-on-active-cluster.md). It replaces the rule that a cluster drops its
watches as soon as it stops being active. Everything else in 0008 stays: the watch modes, and one active cluster in
view at a time.

The last N clusters the user selected stay **warm**: connected, with their watches running in the background. N is
a typed setting, `warm_clusters`, from 1 to 10, default 3. It counts the active cluster, so 1 gives the old behavior.
Switching to a warm cluster is instant, because its stores are already in sync. Views still show one cluster at a
time.

- **Eviction by least recent use.** Selecting a cluster moves it to the front. When the set holds more than N
  clusters, the one used least recently becomes **cold**: its watches stop, and it keeps only its client and
  discovery cache, as in 0008. The active cluster is never evicted.
- **No memory budget.** Memory is bounded by the number of warm clusters (`warm_clusters`), the idle limit and
  the per-kind object cap in [LIMITS.md](../LIMITS.md), not by a size estimate. See the amendment below.
- **Idle limit.** A warm cluster goes cold after 30 minutes without being selected, and when the Mac sleeps. When
  several warm clusters reconnect at once, after a network change for example, their reconnects are staggered.
- **Watch modes.** In mode All, a warm cluster keeps its watches but drops the high-churn kinds that no open view
  needs: Events (`v1` and `events.k8s.io`), Leases and EndpointSlices. They start again when the cluster becomes
  active. In mode On view, it keeps the watches of the views that were open when the user left it. Those views come
  back when the user returns. Kinds watched by no open view build no snapshots, so a warm cluster costs only the
  parsing of its watch events. Metrics are polled only for open views, so warm clusters are not polled.
- **No exec plugins in the background.** Flint never runs an exec plugin for a cluster that is not active. When a
  warm cluster's credential expires, or a plugin would need to run, the cluster goes cold with a "sign-in needed"
  badge. Any plugin Flint does run gets `KUBERNETES_EXEC_INFO` with `interactive: false` and a null stdin.
  Clicking the cluster makes it active and runs the plugin in the foreground, where its prompt is expected.
- **Background errors stay quiet.** If a warm cluster's watches fail, or stay disconnected for longer than the
  reconnect timeout of 2 minutes, it goes cold with an error badge. Errors of background clusters appear only in the
  sidebar, through `safe_error_summary`, never as toasts.
- **Nothing on launch.** The warm set starts empty. A cluster connects only after the user selects it, as before.
  Kubeconfig changes that remove or re-point a warm context make it cold.

## Amendment: keep watching a cluster (v0.6, #101)

A cluster can be marked **keep watching**, from its sidebar menu, its overview or Settings' Cluster overrides
(#961), which saves it with the other overrides and asks for the same consent below. This is separate from the warm set
above and replaces two of its rules for that cluster only: **No exec plugins in the background** and **Nothing on
launch**.

- **What it does.** A watched cluster runs one telemetry feed while it is not selected, so its overview data and
  alerts stay current. Watched clusters start at launch; all others still load when opened. In either watch mode,
  a cluster that is selected or an open set member finds problems on its own connection (#715); keep watching adds
  the feed while it is neither, and a feed already up goes on while it is either. Alerts go through the existing alert center.
- **Limit.** At most 32 clusters, the capacity of `TrendStore`. The 33rd is refused with a message.
- **Read only.** The feed has its own connection with a read client and no write client. The slot's connection,
  write credential and write gate are unchanged, so a background cluster gains no write path.
- **Switching.** Selecting a watched cluster hands its running feed over: the overview reads it, and the slot
  starts no feed of its own, so nothing is listed again. Leaving the cluster keeps the same feed running. Only a
  feed that is up, on the slot and whole definition it was started for, is handed over; a changed definition or
  ended consent drops it, and the slot's own connection starts a feed. Writes still go through the slot and its
  gate. A feed still connecting is dropped on selection, as before. Opening a cluster set with a watched cluster
  hands its running feed over the same way, so the cluster never goes back to connecting while the member's own
  connection is made, nor when the set closes.
- **Warm lists.** While a watched cluster is selected and its feed's connection is up, its resource watches read
  through that connection's read client too. Leaving the cluster keeps up to 8 kinds running: those its views
  showed last, then Pods, Deployments, Services and Nodes, never Events, Leases or EndpointSlices. Selecting it
  again lists none of those anew, even when the slot signs in again. At most 3 clusters keep warm lists in the
  background, the most recently left. Whatever drops the feed's connection (a changed
  definition or credential, a pause, ended consent, a failure) drops the warm lists with it: the selected cluster
  lists again on the slot's own connection, and a background one stops its watches.
- **A handed-over feed that fails.** If the feed's credential fails while its cluster is selected, the feed ends
  without stopping keep watching: the slot's working connection starts a feed in its place, so alerts go on, and
  leaving the cluster starts a background feed again. The same holds for a set member whose own connection is up. If
  it is still queued or connecting, its attempt is cancelled and the member waits for a sign-in too. A failure in the
  background still waits for a sign-in: until then no member connection runs the command either, also when a set is
  opened. A sign-in from the set view or from Home that succeeds ends the wait: opening a set with the cluster does
  not ask for it again. Without background sign-in consent the set still asks.
- **Members of a cluster set** ([ADR-0014](./0014-cluster-sets-and-combined-views.md)). The consent below also lets a
  set member that is not selected connect its own slot under the same rules: no prompt, a null stdin, bound to the
  whole definition, and no auth providers. That connection stays when the member is selected and when
  it is left, so a switch does not sign it out. Its write client presents the token the plugin got in the
  background, behind the unchanged write gate: the member stays read-only unless it is unlocked for the session or
  trusted ([ADR-0015](./0015-clusters-are-protected-by-default.md)). Ending the consent ends that connection too.
- **Consent for exec plugins.** A cluster whose credential is an exec plugin has a second, per-cluster toggle next to
  keep watching, which says it lets Flint run this cluster's sign-in command in the background and shows the command.
  It is off by default, and only a click on it turns it on. It is bound to the context's whole definition: the
  context, its user entry and its cluster entry. It is also bound to the program the command runs: the absolute path
  that resolving the command gives when the toggle is shown (through the `PATH` in the plugin's `env`, else the app's
  own), and a SHA-256 digest of that file. Before each unattended start the command is resolved and the file checked
  again; another path, changed contents or a missing file turns it off, and it must be confirmed again. The digest is
  read again only when the file's size, modification time or inode changes, and never on the app's event loop: the
  toggle looks at the file at most every two seconds and may show a change late, while a start always checks it in
  full. A command searched for in `PATH` is not bound when the plugin's `dropEnv` removes `PATH`. Any confirmed change turns it off, and
  undoing the change leaves it off. Turning it off stops the cluster's background watch at once. Given for the saved
  choice, it is saved with the cluster's keep-watching entry and holds across restarts (see the amendment below);
  given for the session's choice, it ends when the app quits. Auth-provider clusters show it disabled. The
  keep-watching choice itself is saved.
- **How a plugin runs.** With `interactive: false` and a null stdin, never in a terminal. A provisional or paused
  context runs none, and neither does one whose files changed until they are read again. Turning the toggle off,
  removing the context or quitting the app kills a plugin that is running. Auth providers are not eligible, because
  their command cannot be stopped once it starts.
- **Several plugin clusters at once.** Expiry off-screen and concurrent plugin runs are decided in
  [ADR-0022](./0022-several-cloud-logins-at-once.md), which keeps these rules.
- **Failure.** The first failure of a plugin, or a 401, stops the feed with no retry and shows **sign-in needed**
  until the person selects the cluster or changes the toggle. A background request is sent once, without the
  client's retries. A credential that runs nothing retries a failed connection after a minute.
- **Last values.** A cluster that is unreachable or signed out keeps its last values in memory, marked with their
  age. Nothing is written to disk ([ADR-0017](./0017-cluster-dashboards.md)).
- **Sidebar.** Only "watching" or "sign-in needed". Health badges are deferred.
- **For this session only** (#962). A choice held in memory per cluster, over the saved one, turns keep watching on
  or off until the app quits. While set it wins for the feed, alerts, home cards and port-forward survival; saving
  does not clear it. It is bound to the route it was made on like a saved entry, so a context pointed elsewhere drops
  it. It counts toward the limit of 32 and needs the same consent for an exec plugin, held under the same grant: every
  Off ends that grant at once, a saved Off included, and an approval sent before an Off or a quit is not held. It is
  never written, so the next launch sees only the saved choice. The sidebar badge, home card and
  overview button add "· this session"; a cluster turned off for the session alone reads "paused · this session".

## Amendment: background sign-in consent is saved (2026-12-02, #1016)

This replaces the rule that the consent for exec plugins "lasts until the app quits and is never saved". Every
launch used to show **sign-in needed** for each kept cluster whose credential is an exec plugin, even when its cloud
session was still valid.

- **What is saved.** Turning a cluster's background sign-in toggle on for the saved choice writes the consent with its
  keep-watching entry in `settings.toml`, as typed fields (`sign_in` with `salt`, `seal`, `program`, `sha256`): the
  same binding the consent in memory has. `seal` is an HMAC-SHA256, under the random `salt`, of the context's whole
  definition (the context, its user entry and its cluster entry), so the file holds no part of the definition.
  `program` is the absolute path the command resolved to, and `sha256` the digest of that file. Consent stays per
  cluster; there is no global setting.
- **At launch.** Each saved consent is read back once, off the manager's loop, after the kubeconfig files are read.
  It is held only if its seal matches the definition the files give, the command still resolves to the same path,
  and that file still has the same SHA-256. Then the cluster's sign-in runs unattended under the rules above (null
  stdin, `interactive: false`, the background connection limit and the 20-second deadline): if it succeeds, the
  cluster is watched with no click; a plugin failure, a 401 or the deadline shows **sign-in needed**, as before.
- **Voided.** Anything that can't be confirmed runs nothing and asks once again: a changed definition, another
  resolved path, another digest (a CLI upgrade, for example), a missing program, a context that is gone, on another
  route or paused behind an unreadable kubeconfig, or a definition read again while it was being checked. While `settings.toml` can't be read, nothing is read back and
  nothing runs. A saved consent that no consent held in
  memory stands for is removed from the settings, so a change voided while the app runs voids the saved one too,
  and undoing the change leaves it off. Turning the toggle off, or keep watching off (saved or for the session),
  removes it at once, even when the app quits right after. Quitting itself removes nothing. A saved consent past the
  cap of 32 is left alone, and runs nothing, until a slot frees.
- **Unchanged.** A choice for the session (#962) and the consent given for it are never written. The one-time Sign in
  of a cluster not kept watching (#826) stays one run per click. Auth-provider clusters stay ineligible. The cap of
  32 and the rules for set members apply to a consent read back as to one given in the running app.

## Amendment: no memory budget (2026-11-25)

The `warm_memory_mib` budget (default 128) is dropped, and so is the per-store size estimate and the multiplier
calibrated against RSS that it needed. It was never built.

- **Why.** Stores already hold trimmed rows with interned strings, not full objects, and the warm set is already
  capped by count and idle time. An estimate of each store's size would add code on every update to enforce a limit
  that no measurement has shown to be needed. Compressing stores in memory was considered for the same goal and
  rejected: it costs CPU on every read, and macOS already compresses idle pages.
- **What bounds memory instead.** `warm_clusters`, the 30-minute idle limit, the dropped high-churn kinds in mode
  All, and the per-kind cap in [LIMITS.md](../LIMITS.md).
- **Revisit when** a measured footprint with warm clusters becomes a problem; then set a target first.

## Sidebar

Each cluster is **active**, **warm** or **cold**. A badge adds **reconnecting**, **sign-in needed** or **error**
when one applies. Colors come from theme tokens. Clicking a row with sign-in needed or an error makes it active and
retries auth in the foreground. A Disconnect action, in the row's context menu and the command palette, makes a warm
cluster cold, unless its saved Keep Watching is on: then it ends what was opened on the cluster and the cluster goes
on being watched in the background, its saved choice and background sign-in kept (decided 2026-12-03). Stop
Watching makes it cold.

## Memory and CPU

The M1 measurements ([m1-watch-measurements.md](../spikes/m1-watch-measurements.md)) put the core at 7 MiB RSS
before activation and 19 MiB with every kind synced in mode All. That cluster held 62 kinds and about 3,500 rows.
So a small warm cluster adds about 12 MiB, and the default of 3 costs about 24 MiB more than 0008 on small
clusters. The cost per row grows with labels and cell text, so large clusters cost more; lowering `warm_clusters`
is the way to spend less.

The target for CPU is under 1% of one core with 3 idle warm clusters. Before warm clusters roll out, the footprint
is measured with 1, 3 and 5 warm clusters at 10,000 and 50,000 pods (simulated with kwok).

## Considered Options

- **Keep 0008 as it is:** lowest memory, but every switch waits for a fresh list of every kind.
- **Keep every cluster that was ever selected warm:** memory grows with the number of clusters, which 0008 was
  written to prevent.
- **Views of several clusters side by side:** a different product. Every view, the namespace filter and the
  resource switcher would need a cluster dimension. Not in v1.
- **Keep warm clusters across restarts:** fast first switch, but Flint would connect to clusters at launch without
  the user selecting them.
- **Refresh credentials in the background:** keeps more clusters warm, but an exec plugin can open a browser or a
  prompt for a cluster the user is not looking at.

## Consequences

- `WatchManager` keeps per-cluster state for several clusters at once. The ordered warm set lives in
  `ClusterManager`.
- Watch storms on a warm cluster cost CPU while the user works on another one. The UI is not affected, because
  no view subscribes to them.
- `state.toml` may remember the order clusters were used in, but not connect them.
- Whether `kube` lets Flint set `interactive: false` in `KUBERNETES_EXEC_INFO` must be checked during
  implementation. If it does not, Flint keeps the rule by never starting a plugin for a background cluster.
