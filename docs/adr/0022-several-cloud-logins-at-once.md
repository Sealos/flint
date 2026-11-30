# Several cloud logins at once

**Status:** accepted for v1.0 (#443). A design spike: it was measured on the fake API with a fake exec plugin, not
on cloud clusters (#442). The cloud plugins' behaviour below comes from their public docs and source.

This builds on [ADR-0012](./0012-keep-recently-used-clusters-warm.md) and changes none of its rules. A plugin still
runs for a cluster that is not selected only under that cluster's own keep-watching consent, with no prompt, a null
stdin and `interactive: false`, and its first failure stops it until the person acts. This ADR decides what happens
when a credential expires for a cluster that is not in front, and how plugin runs of several clusters share the
machine.

## How it works today

- **One token per connection.** Each connection that signs in through a plugin holds its own `RefreshingToken`
  (`flint_core::auth_plugin`). A token is refreshed a minute before it expires, and only when a request needs it:
  there is no timer. One client runs at most one refresh at a time; nothing coordinates refreshes across clients.
- **Who may run a plugin.** The connection's `CredentialAccess` decides (`connection::policy`): the selected
  cluster's slot runs it in the foreground (`ForegroundOnly`); a cluster kept watching runs it for its feed under its
  consent (`KeptInBackground`); a running-set member with that consent runs it for its own slot too (`KeptMember`);
  a member or home card signed in once runs it once (`SignedInOnce`). Fleet actions run no plugin of their own: each
  member's writes go through that member's slot and gate.
- **Unattended runs** get their own session with no terminal, a null stdin and `interactive: false`. A failure, an
  unusable token or a 401 ends the access, shows **sign-in needed** and retries nothing. Selecting the cluster, or a
  Sign in click, is what runs it again.
- **Foreground runs** of a plugin with `interactiveMode: IfAvailable` are told `interactive: true`. The app started
  from Finder has no terminal, so the terminal hand-over (one prompting plugin at a time) does not apply, and two
  foreground runs that open a browser are not serialised.
- **Discovery of a kept feed** reuses the token its connection holds and never runs the plugin
  (`telemetry::kept_discovery`): while the token is due, kinds read as unchecked.
- **Launch.** Kept connections start four at a time (`CONCURRENT_CONNECTS`).

## What the experiment showed

`crates/flint-e2e/tests/several_logins.rs` runs four fake API servers whose contexts share one plugin program (as one
`aws`, `gcloud` or `kubelogin` serves every context of its cloud). Tokens live 62 seconds, so each is due about two
seconds after it is issued. The plugin takes 0.3 seconds and holds a lock that stands for a shared cache file.

| Scenario | Plugin runs | Runs that met another run holding the cache lock |
| --- | --- | --- |
| 4 clusters kept watching, at launch | 1 each | 3 of 4 |
| then 6 s idle with every token due | none | none |
| then every watch ends at once (a network change) | 1 more each | 3 of 4 |
| a set of 3 watched clusters opened | 1 more each: the member's slot signs in apart from its feed | none |
| a member of that set selected | none | none |

- **Expiry off-screen is lazy.** With every token due, idle feeds ran nothing: open watches need no new token, and
  discovery only uses the token held. The plugin ran when a watch was opened again. A feed asks for watches of 290
  seconds, so with 15-minute EKS tokens it refreshes within five minutes of each token falling due: about once per
  token lifetime, at a time no one chose.
- **A failed refresh off-screen** (a cluster whose cloud session ended) ran the plugin once, showed sign-in needed
  for that cluster only, and never retried, while the other three refreshed. Selecting it ran the plugin again in
  the foreground, with `interactive: true`.
- **No run prompted.** Every background run had no terminal, empty stdin and `interactive: false`.
- **Concurrent runs are normal, not rare.** Launch and a network change start the plugins of every kept cluster
  within milliseconds. A watched set member runs the plugin twice, once for its feed and once for its slot, each with
  its own token and refresh.

## The cloud plugins

| Plugin | Token | Own cache | Underlying session | Browser or prompt |
| --- | --- | --- | --- | --- |
| `aws eks get-token` | 15 min, with `expirationTimestamp` | none known; reads `~/.aws/sso/cache`, shared by every profile of one SSO session | SSO session (hours), STS | never; fails once the SSO session ended (`aws sso login` opens the browser) |
| `gke-gcloud-auth-plugin` | about 1 h, from `gcloud config config-helper` | one file, `~/.kube/gke_gcloud_auth_plugin_cache`, for all contexts, atomic write, no lock; a context switch voids it | `gcloud auth login` | never itself; fails once gcloud's login ended |
| `kubelogin` (Azure) | Entra token, about 1 h | `~/.kube/cache/kubelogin` for devicecode and interactive; a cross-process lock was added in v0.2.17 after a keychain race | refresh token, `az login`, or none (spn, msi, workload identity) | devicecode prints a code; interactive opens a browser to a local port; `AAD_LOGIN_METHOD` can override the kubeconfig |
| `kubectl oidc-login` | ID token, set by the identity provider | `~/.kube/cache/oidc-login`, shared, keyed by issuer and client; a lock file in the temp directory | OIDC refresh token | opens a browser and listens on port 8000, then 18000; waits up to 180 s |

None of their docs says that `interactive: false` stops a browser. Flint therefore has to assume that an
unattended run of `kubelogin -l interactive` or `oidc-login` can open a browser tab when its refresh token has ended,
and that two such runs at once can collide on the callback port or on a cache file.

## Decision

**Expiry off-screen**

- Keep ADR-0012's rule unchanged. A cluster without keep-watching consent never runs its plugin while it is not
  selected; its token expiring shows sign-in needed when a request needs it. A cluster with consent refreshes once,
  unattended, when a request needs the token; its first failure stops it with sign-in needed and its last values kept.
- Refresh stays lazy. Flint does not refresh tokens on a timer for clusters nobody is looking at: that would run
  plugins, and touch cloud sessions, for no read. A feed's watches end every 290 seconds anyway, so the lazy refresh
  comes soon after a token falls due.
- An unattended run gets a shorter deadline than a foreground one (follow-up 3). A plugin that is still running then
  is most likely waiting for a person, for example on a browser login nobody sees; it is ended and the cluster says
  that it needs a sign-in.

**Concurrent logins**

- **One run per program at a time.** Unattended runs of the same resolved program queue behind each other across
  every connection of the app, and at most two unattended runs of any programs run at once (follow-up 1). A refresh
  waiting in that queue counts against its own deadline. This serves the shared caches above without knowing each
  plugin.
- **One browser sign-in at a time.** Runs that may prompt, a selection or a Sign in click, take one app-wide sign-in
  slot; a second waits and says which cluster is signing in (follow-up 2). Two tabs or two callback listeners are
  never opened by Flint at once.
- **Consent stays per cluster.** Clusters that share a program, an SSO session or a cache do not share consent. A
  Home view may list every cluster that needs a sign-in, but each Sign in is its own click, bound to that cluster's
  definition and program, and runs through the queue above. No action signs in several clusters with one click.
- **One token per cluster, considered.** A watched set member's feed and slot could share one token instead of
  running the plugin twice. This touches the boundary between the feed's read-only connection and the slot's write
  client, so it is a spike with a safety review before any code (follow-up 4), not a decision here.

## Follow-up issues

1. **Serialise unattended plugin runs per program.** An app-wide queue keyed by the resolved program path; at most
   two unattended runs at once; queued time counts against the run's deadline; ending the access removes a queued
   run. Test on the fake API with `several_logins.rs`: no lock contention at launch or after a network change.
2. **One prompting sign-in at a time.** An app-wide slot for runs that may prompt; the waiting cluster shows
   "waiting for the sign-in of X"; Cancel ends the wait.
3. **Shorter deadline for unattended runs.** For example 20 s instead of `CONNECT_TIMEOUT`'s 60 s, ending in
   sign-in needed with a reason that says the sign-in may need a browser.
4. **Spike: one token per cluster for feed and slot.** Measure, design the sharing without sharing a client, and
   have the write-gate invariants reviewed before any code.
5. **Verify on cloud clusters** (after #442): lifetimes, cache paths, whether each plugin opens a browser with
   `interactive: false` and a null stdin, and its behaviour under concurrent runs, on non-production EKS, GKE and Azure
   clusters and an OIDC cluster.

## Considered options

- **Refresh every kept cluster's token ahead of expiry.** Fewer failed reconnects, but plugins would run for no
  read, and a refresh token that ended would fail at an arbitrary time instead of when the data is wanted.
- **Run every plugin unserialised, as now.** Simplest, but launch and network changes then race on the shared caches
  and callback ports every time, which the experiment shows is the common case.
- **One consent per program or per cloud session.** Fewer clicks for many clusters of one cloud, but one click would
  then start programs for clusters the person did not name, against ADR-0012's binding of consent to one definition.
- **Prompt in the background.** Rejected by ADR-0012: a browser or prompt for a cluster the person is not looking at.

## Consequences

- No change to write safety: nothing here adds a write path or loosens consent, and the queue only delays runs.
- A cluster whose plugin queues behind another's may take longer to come back after a network change. The deadline
  bounds that, and the sidebar already shows reconnecting.
- `several_logins.rs` stays as the measurement of this ADR. Its assertions hold today; follow-up 1 adds that no run
  meets another run of the same program.
