# Known limits

Behaviour that is accepted for now. Each entry says what happens and what stays safe.

## Keep watching

- **Up to 32 clusters, with no total memory limit.** Flint refuses a 33rd cluster. Each watched kind is capped at
  50,000 objects per cluster, and a kind over its cap is reported as too large rather than counted in part. There is
  no cap on memory across clusters. At 32 clusters the worst case is about 33.6 million cached resource entries (32 clusters
  by 21 sources by 50,000 entries: the seventeen watched kinds, warning events, pending claims and the two usage reads).
- **CPU and memory history is kept in memory only, per cluster.** It starts empty after Flint restarts, and a cluster
  that is neither selected, in the open set nor kept watching drops it. Each cluster has its own history, capped at
  500 nodes, so there is no cap across clusters. The worst case for one cluster with every series full is about
  44 MiB at 24 hours and 11 MiB at the default 6 hours (240 samples per hour at 8 bytes each, plus 16 bytes per
  sample for the poll times). With 32 clusters kept watching, that is about 1.4 GiB at 24 hours and 350 MiB at
  6 hours. A history grows as samples arrive, so it is full only after its whole window has been collected.
- **Warm resource lists add up to 1.35 million cached objects.** At most 3 watched clusters keep their resource
  lists in the background, each with at most 8 kinds plus its CustomResourceDefinition list, at 50,000 objects
  per kind: 3 clusters by 9 kinds by 50,000 objects, on top of the keep-watching figure above.
- **The Linux tray needs a desktop that supports StatusNotifierItem.** While clusters are kept watching,
  closing the last window leaves Flint running (UP-159). The macOS menu bar or Linux tray item shows the worst
  current problem severity and count across those clusters and lists clusters waiting for sign-in. A kept
  cluster that waits for a sign-in, is paused, unreachable or not read yet counts as not checked, so the count is a lower bound.
  While none of them is watched, it says monitoring is blocked and why. Choosing a cluster that waits for a sign-in
  opens Home at its row.
  Choose Open Flint to bring back the window, Alerts to open the inbox, or Quit to stop watching and exit. On
  Linux without a tray host, launch Flint again to show its window. Clicking a notification on Linux does not
  bring the window back because `notify-send` reports no click to Flint. A launch that cannot reach the running app's socket
  (`instance.sock` in the config directory), uses different kubeconfig files (`KUBECONFIG`), or waits more than a
  few seconds for the running app to show a window starts a second app. On Linux such a second app, having no
  socket of its own, quits when its last window closes, watches or not.
- **Closing the last window disconnects the selected cluster when watching is off.** A session
  choice to stop watching stays in effect, even when a saved watch exists.
- **Disconnect keeps a saved Keep Watching.** A cluster whose saved choice is on goes back to background watching,
  with its saved background sign-in, unless you stopped it for this session (it then stays off). Stop Watching ends
  it. A choice to watch for the session alone, and a cluster with no saved choice, end with the disconnect.
- **Saved background sign-in consent survives a restart, with checks.** Consent given for one session only does not. It is saved per cluster and server, and read back
  at launch only if it still matches the sign-in program and its recorded checks; otherwise the cluster asks again.
- **A credential-only change on a proxy ends sessions and background sign-in consent.** Saved trust and
  keep-watching for a cluster with a static credential stay.

## Kubeconfig folders

- **A folder in `kubeconfig_paths` holds at most 500 files and 32 MiB together.** Past either, none of it is read and
  the sidebar says why; clusters it gave before stay, held, and writes to them and to clusters from paths after it wait.
  Subfolders count as entries; names left out (hidden, leftovers, Markdown) do not.
- **A file in a folder may be at most 4 MiB.** A larger one counts as a file that can't be read. List it by itself
  instead: a path to a single file has no limit.
- **A note that quotes a kubeconfig can hold clusters back.** A file that does not parse but has a line such as
  `contexts:` counts as a broken kubeconfig, since it may be one. Keep such notes as Markdown, or outside the folder.
- **An emptied folder is a folder without clusters.** If a volume unmounts and leaves an empty folder in its place, the
  clusters are taken as removed. They come back with the volume, and writes reviewed before that are refused.
- **Some changes are only seen at the next one.** If a symbolic link higher in the folder's path is moved, or another
  machine changes a folder on a network share, the system may report nothing, and the list stays as it was until the next
  change Flint hears of. A write still reads the files first, and is refused if its cluster changed.
- **That a cluster waits to be connected is not saved.** After a restart, a cluster kept watching with a static token on
  the same server is watched again on the definition it has then.
- **On Linux, Add… picks files only.** Add a folder to `kubeconfig_paths` in `settings.toml` by hand.

## Alerts and confirmations

- **Alerts need system permission.** Desktop alerts are on by default once a cluster is kept watching, unless you turned
  them off. If the system has not allowed Flint to post notifications, or Flint is not running as `Flint.app`,
  Settings > Alerts shows why and nothing is delivered.
- **Webhook alerts are sent by this machine.** Flint is a companion to team paging, not a replacement: a webhook
  (Slack, ntfy or your own) gets an alert only while Flint runs and can reach it. A closed lid, sleep or Quit sends
  nothing, and nothing is resent later. Webhooks connect directly, without the Network proxy. A Remove
  that can't be saved stops this Flint at once, but another Flint window or a restart still sends there
  until the file no longer names it.
- **Alerts can fire for Pending pods.** A pod that stays Pending for over five minutes counts as a problem, like in the
  dashboard.
- **On view still watches the seventeen problem kinds.** The selected cluster and open set members run the problem feed
  in either watch mode, under the same per-kind cap of 50,000 objects. A member whose sign-in runs a program runs it
  in the background only with keep-watching consent.
- **External Secrets target checks take turns.** The feed checks only distinct targets whose existence can affect the
  health result, using one metadata-only request per namespace and Secret name. On each cluster, it tries at most
  24 targets per batch, up to four requests at a time and waits five seconds after each batch: at most 4.8 requests a
  second while it works. A target is read again after at least fifteen minutes, or sooner when its resource synced
  after the last answer said the Secret was absent. A pass over 2,000 distinct eligible targets takes about seven
  minutes plus request time, so it ends before the first targets are due again. While a check is pending or
  unavailable, only that ExternalSecret is unchecked: its own alert is kept as it was and the count on the dashboard
  says it cannot be fully checked, and the other missing targets are judged as usual. The operator's own
  missing-Secret condition can independently report a failure.
- **A confirmation that is open when its row is hidden can still proceed.** Hiding the row (a filter, a search) does
  not close the dialog. The write gate still applies when it proceeds.

## Cluster sets

- **A member whose credential becomes static while connecting shows "sign-in needed" until it is selected.**
- **Opening a set that holds a disconnected cluster reconnects it.**
- **The set drill-down keeps one identifier per counted pod until its filter clears.**
