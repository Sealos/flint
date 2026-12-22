# Connect clusters only kept watching for a fleet action, without selecting them

**Status:** accepted, 2026-12-19 (#1176, #1152).

Home offers Restart and Scale for a workload with a problem on several clusters (UP-103). Most of those clusters are
only kept watching. Their background connection only reads, so a write to them was refused until each had been
selected once. Now a fleet action from Home connects them itself: the core brings up each cluster's own slot without
selecting it, and lets go of it at the end of the action.

## Why not let the watching connection write

Keeping a cluster watched is consent to read it. Its feed has no write client, and its saved sign-in covers that feed
only. A write stays on the cluster's own slot, behind the write gate, with a credential taken for it.

## How

`CoreHandle::connect_fleet` takes the clusters with the connection Home drew each on, and returns a `FleetConnection`.

- **What is connected.** Only a cluster kept watching whose feed is up, on exactly the definition, server and
  connection Home drew. A changed, removed, paused, provisional or unconfirmed one is refused, also while it is
  connecting and for as long as it is held. The feed must stay up until the cluster is connected: it is checked again
  before a sign-in command starts and while the slot connects, and a cluster whose feed is gone, or that is no longer
  kept watching, is refused with why.
- **How many.** At most five, the limit of a run. A longer list is refused whole, before anything is connected. One
  fleet action at a time holds clusters, across all windows, also one whose window closed while it writes. A second
  action is refused on any cluster the first holds, though it shows connected. It goes on only if each of its clusters
  is connected apart from the first action, and then needs nothing held.
- **Leaving one out.** Unticking a cluster in the connect step tells the core at once. Its sign-in is withdrawn from
  the queue, a command running for it is ended, and its slot is let go of if this connection made it, before the next
  request is handled, as at the end of the action (below). Ticking it again
  starts over, with a new click for a plugin. Continue does the same for every cluster that is not taken, and reviews
  those that are, also when only one is left.
- **What the run writes on.** Only clusters the core was asked about. One that can't be changed at the click, still
  connecting included, stays out of the plan though it is up by then. Before each write's live read, the first
  included, the core checks that every cluster still to be written has its usable connection, held by this action, or
  by no fleet action if this one holds none. If one has not, nothing more is written, and the run names it. That is the
  rule for a cluster whose connection changed. An action that takes a cluster during that read is not noticed: the
  write still goes only to the target it was reviewed for, through the write gate.
- **What else changes.** Nothing. The active cluster, what the window shows and port-forwards stay. The slot starts no
  list, and the kept watch runs on beside it.
- **Credentials.** A token or a certificate needs no consent. An exec plugin runs once for the connection, after a
  click on a button that names the cluster and the command. The saved background sign-in is not taken for it, and
  nothing is saved. One click covers several clusters only through the sign-in queue of
  [ADR-0022](./0022-several-cloud-logins-at-once.md), where their runs are identical in every part. The legacy auth
  providers are refused: select that cluster instead.
- **Writes.** Nothing changes: the gate is asked before every write, reviews are bound to the target and the whole
  definition, no client is kept and no write is retried. Until the slot is connected the gate refuses.

## How long a slot lives

The `FleetConnection` is the only thing that holds the slots. The connect step, the plan and the run hand it on, and
the last one to hold it drops it. So the slots are let go of:

- when a dialog is cancelled or closed, or a review is refused;
- when the run ends, also after a failure. A report left open holds nothing, and Continue connects again, with a new
  click for a plugin;
- when the window or Flint closes.

A run already writing keeps them until it has ended. From the end on, nothing asked of the core gets a connection that
goes with the action: it is let go of before the next request is handled. Commands, and requests that select a cluster
or open a set, are handled without letting go first: they give no connection out, and may take a slot over. Commands and
requests wait in queues with no order between them, so a cluster chosen just before the end may still lose its slot
first. Then it connects anew, as any cluster chosen does.

Letting go also withdraws a sign-in that waits and ends one under way. There is no idle time: a slot is never warm for
longer than the action, and none of them counts as recently used.

One cluster's slot ends earlier when the cluster is disconnected, paused or changed, or its connection fails. A
credential that runs out is not renewed in the background: the cluster asks for a sign-in again, and writes to it are
refused until then. None of this ends the kept watch or its sign-in.

A cluster selected, or opened in a running set, meanwhile keeps its slot as any such cluster does. One signed in with
a click for the action connects anew for that, by the selection's or the set's own rules: a set's member under its
saved consent, or else it waits for a sign-in. The click never covers more than the action. A port-forward
started on one meanwhile keeps a connection that has a static credential, as one that outlives a switch does.

A cluster that was disconnected before the action is disconnected again once its slot goes, so nothing connects it, an
open log tab included, until it is chosen again. With a port-forward that is when the last one ends. Selecting the
cluster or opening it in a set meanwhile is choosing it.

A connection signed in with a click takes no port-forward: the click was for this action, so the connection ends with it
and the forward would too. Starting or restarting one there is refused, saying to select the cluster.

## Not chosen

- **Say "select it first" for each cluster.** It moves the window away from the problem, once per cluster, and starts
  the lists of each.
- **Keep the slots warm afterwards.** Then a click on a fleet button would leave write-capable connections behind,
  and a plugin's credential would need a consent nobody gave.
