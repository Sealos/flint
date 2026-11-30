# Several cloud logins at once

**Status:** accepted for v1.0 (#443). This was a design spike, measured on the fake API with a fake exec plugin and
not on cloud clusters (#442). What it says about the cloud plugins comes from their public docs and source.

This builds on [ADR-0012](./0012-keep-recently-used-clusters-warm.md) and changes none of its rules. A plugin still
runs for a cluster that is not selected only under that cluster's own keep-watching consent, with no prompt, a null
stdin and `interactive: false`, and its first failure stops it until the person acts. This ADR decides two things:
what happens when a credential expires for a cluster that is not in front, and how plugin runs of several clusters
share the machine.

## How it works today

- **One token per connection.** Each connection that signs in through a plugin holds its own `RefreshingToken`
  (`flint_core::auth_plugin`). The token is refreshed a minute before it expires, and only when a request needs it;
  there is no timer. One client runs at most one refresh at a time. Nothing coordinates refreshes across clients.
- **Who may run a plugin.** The connection's `CredentialAccess` decides (`connection::policy`):
  - The selected cluster's slot runs it in the foreground (`ForegroundOnly`).
  - A cluster kept watching runs it for its feed, under its consent (`KeptInBackground`).
  - A running-set member with that consent also runs it for its own slot (`KeptMember`).
  - A member or home card signed in once runs it once (`SignedInOnce`). The click is good for 60 s
    (`SIGN_IN_WINDOW`), and the person who clicked is there, so that run may open a browser. It still gets no stdin.

  Fleet actions run no plugin of their own: each member's writes go through that member's slot and gate.
- **Unattended runs** get a session of their own with no terminal, a null stdin and `interactive: false`. A
  failure, an unusable token or a 401 ends the access and shows **sign-in needed**, and nothing is retried. The run
  happens again only when the person selects the cluster or clicks Sign in.
- **Foreground runs** of a plugin with `interactiveMode: IfAvailable` are told `interactive: true`. The app started
  from Finder has no terminal, so the terminal hand-over (one prompting plugin at a time) does not apply. Two
  foreground runs that open a browser are not serialised.
- **When a kept feed refreshes.** A feed refreshes on its next request that needs a token: its usage poll every
  15 s, or a watch opened again (its watches last 290 s). Its discovery reuses the token its connection holds and
  never runs the plugin (`telemetry::kept_discovery`). So a refresh comes within seconds of a token falling due, at
  a time no one chose.
- **Launch.** Kept connections start four at a time (`CONCURRENT_CONNECTS`).

## What the experiment showed

`crates/flint-e2e/tests/several_logins.rs` runs four fake API servers whose contexts all share one plugin program,
as one `aws`, `gcloud` or `kubelogin` binary serves every context of its cloud. Each token falls due about ten
seconds after it is issued. The plugin takes 0.3 s to run and holds a lock that stands in for a shared cache file.

These numbers were observed on one run on the fake API. The tests print the run counts and the lock contention but
do not assert them. They assert only what must always hold: no unattended run prompts, a background failure stops
only its own cluster and is not retried, and selecting the cluster runs the plugin again.

| Scenario | Plugin runs | Runs that found the cache lock held by another run |
| --- | --- | --- |
| 4 clusters kept watching, at launch | 1 each | 3 of 4 |
| tokens due, then every watch ends at once (a network change) | 1 more each | 3 of 4 |
| a set of 3 watched clusters opened | 1 more each | none |
| a member of that set selected | none | none |

- **A failed refresh off-screen.** This stands for a cluster whose cloud session has ended. The plugin ran once,
  sign-in needed showed for that cluster only, and nothing retried it, even after its server ended a watch again.
  The other three refreshed. Selecting the cluster ran the plugin again in the foreground, with `interactive: true`.
- **No unattended run prompted.** Every background run had no terminal and `interactive: false`.
- **Concurrent runs are the normal case.** Launch and a network change start the plugins of every kept cluster
  within milliseconds of each other.
- **Opening a set runs each watched member's plugin once more.** That run is most likely the member's own slot
  signing in apart from its feed (`KeptMember`), which the code suggests but the test does not prove. Each would
  then hold its own token and refresh it separately.

## The cloud plugins

| Plugin | Token | Own cache | Underlying session | Browser or prompt |
| --- | --- | --- | --- | --- |
| `aws eks get-token` | 15 min, with `expirationTimestamp` | none known. It reads `~/.aws/sso/cache`, which every profile of one SSO session shares | SSO session (hours), STS | never. It fails once the SSO session has ended (`aws sso login` opens the browser) |
| `gke-gcloud-auth-plugin` | about 1 h, from `gcloud config config-helper` | one file for all contexts, `~/.kube/gke_gcloud_auth_plugin_cache`. Written atomically with no lock. Switching context voids it | `gcloud auth login` | never itself. It fails once gcloud's login has ended |
| `kubelogin` (Azure) | Entra token, about 1 h | `~/.kube/cache/kubelogin`, for devicecode and interactive. A cross-process lock was added in v0.2.17 after a keychain race | refresh token, `az login`, or none (spn, msi, workload identity) | devicecode prints a code. interactive opens a browser to a local port. `AAD_LOGIN_METHOD` can override the kubeconfig |
| `kubectl oidc-login` | ID token, lifetime set by the identity provider | `~/.kube/cache/oidc-login`, shared, keyed by issuer and client. A lock file in the temp directory | OIDC refresh token | opens a browser and listens on port 8000, then 18000. Waits up to 180 s |

## Open risk: a browser despite `interactive: false`

None of these plugins documents that `interactive: false` or a null stdin stops a browser. `kubelogin -l
interactive` and `oidc-login` may well open a browser tab when their refresh token has ended, even in an unattended
run. That would undercut ADR-0012's promise that a background run never prompts. Flint can end such a run, but it
cannot stop the tab from opening. This stays an open risk until follow-up 5 (#442) checks it on real clusters.

Until then, the consent toggle should say so. Suggested wording:

> Let Flint run `<command>` in the background to sign in. Some sign-in commands open a browser when their session
> has ended; Flint stops waiting after 20 seconds and shows "sign-in needed".

The 20 s comes from follow-up 3.

## Decision

**Expiry off-screen**

- ADR-0012's rule stays unchanged. A cluster without keep-watching consent never runs its plugin while it is not
  selected. When its token expires, it shows sign-in needed at the next request that needs the token. A cluster
  with consent refreshes once, unattended, when a request needs the token. Its first failure stops it with sign-in
  needed, and its last values are kept.
- Refresh stays lazy. Flint does not refresh tokens on a timer of its own for clusters nobody is looking at.
- An unattended run gets a shorter deadline than a foreground one: 20 s (follow-up 3). A plugin still running
  then is most likely waiting for a person, for example on a browser login that nobody sees. Flint ends it, and the
  cluster says that it needs a sign-in.

**Concurrent logins.** Every plugin run is in one of two classes.

- **Unattended runs.** These are refreshes and sign-ins under keep-watching consent.
  - Runs of the same resolved program queue behind each other, across every connection of the app.
  - At most two unattended runs of any programs run at once.
  - None starts while a prompting run holds the sign-in slot, because an unattended run may open a browser too (see
    the open risk) and would then compete for the same callback port or cache.
  - Time spent queued counts against the run's 20 s deadline (follow-up 1).
- **Prompting runs.** These are a selection's sign-in and a Sign in click's run.
  - One app-wide sign-in slot admits one prompting run at a time. A second one waits and says which cluster is
    signing in (follow-up 2). One that waits only for unattended runs already going says it waits for background
    sign-ins.
  - A prompting run does not wait in the unattended queue: it goes ahead of every queued unattended run. If
    unattended runs are already running, it waits for them, which the 20 s deadline bounds.
  - A Sign in click joins the slot's queue at once. Its connection takes no background connection permit and no
    set attempt slot first, and a prompting run takes its place in the line before its connection reads its files,
    so queued unattended runs cannot go ahead of it there.
  - Selecting a set member whose background sign-in under consent has not started its program yet restarts it as
    the selected cluster's prompting run. A run already going keeps going.
  - Once the slot comes, the run's definition, files and program are checked again right before it starts, for a
    selection's run as for a click's. A definition that changed during the wait starts nothing. For a selection,
    only the files that define the context count: another file added to the list, or an unreadable one after every
    file that loaded, does not stop it.
  - A Sign in click's wait for the slot counts against the click's 60 s window. If the slot does not come free in
    time, the click is used up, its run starts nothing, and the card asks for a sign-in again. A click already
    used up is refused before it waits.
  - While a click waits for the slot, its card or set chip says what it waits for and offers Cancel instead of
    Sign in. Cancel withdraws the click: nothing starts, nothing counts as failed, and the cluster asks for a
    sign-in again. The withdrawal and the program's start are one atomic decision; a Cancel that comes too late
    says the sign-in already started.
  - Once started, a prompting run has the foreground deadline (`CONNECT_TIMEOUT`, 60 s), never the unattended 20 s.
    Its wait for the slot does not count against that deadline.
  - A run keeps the slot (or its unattended turn) until its plugin and the plugin's process group are gone, at most
    10 s after the plugin exits. A group still there then is killed before the next run goes, so a helper left
    holding a login's callback port never meets it.

So Flint never runs a prompting run together with any other run that could open a browser.

- **Consent stays per cluster.** Clusters that share a program, an SSO session or a cache do not share consent. A
  Home view may list every cluster that needs a sign-in, but each Sign in is its own click, bound to that cluster's
  definition and program, and it runs through the slot above. No action signs in several clusters with one click.
- **One token per cluster is a spike, not a decision.** A watched set member's feed and slot could share one token
  instead of running the plugin twice. This touches the boundary between the feed's read-only connection and the
  slot's write client, so it needs a spike and a safety review before any code (follow-up 4).

## Follow-up issues

1. **Queue unattended plugin runs.**
   - What it adds: an app-wide queue keyed by the resolved program path. At most two unattended runs at once, and
     none while the sign-in slot is held. Queued time counts against the run's deadline. Ending the access removes
     a queued run.
   - How to test: on the fake API with `several_logins.rs`. No lock contention at launch or after a network change.
2. **One prompting sign-in at a time.**
   - What it adds: an app-wide slot for a selection's sign-in and for Sign in clicks. It goes ahead of the
     unattended queue. A click's wait counts against its 60 s window.
   - What the waiting cluster shows: "waiting for the sign-in of X". Cancel ends the wait.
3. **A 20 s deadline for unattended runs.**
   - What it adds: unattended runs only get 20 s instead of `CONNECT_TIMEOUT`'s 60 s. Prompting runs keep 60 s.
   - What the person sees: sign-in needed, with a reason saying the sign-in may need a browser. The consent
     toggle's text names the 20 s (see the open risk).
4. **Spike: one token per cluster for feed and slot.**
   - Confirm that the extra run when a set opens is the slot's.
   - Design the sharing without sharing a client.
   - Have the write-gate invariants reviewed before any code.
5. **Verify on cloud clusters** (after #442), on non-production EKS, GKE and Azure clusters and an OIDC cluster:
   - token lifetimes and cache paths
   - whether each plugin opens a browser when given `interactive: false` and a null stdin
   - how each behaves when several runs happen at once

## Considered options

- **Refresh every kept cluster's token ahead of expiry.** Fewer failed reconnects. But plugins would run when
  nothing needs to be read, and a refresh token that had ended would fail at an arbitrary time instead of when the
  data is wanted.
- **Run every plugin unserialised, as now.** Simplest. But launch and network changes would then race on the shared
  caches and callback ports every time, and the experiment shows that this is the common case.
- **Serialise only prompting runs.** Fewer delays for background refreshes. But an unattended run that opens a
  browser anyway could compete with a sign-in for the same callback port.
- **One consent per program or per cloud session.** Fewer clicks for many clusters of one cloud. But one click would
  then start programs for clusters the person did not name, which breaks ADR-0012's binding of consent to one
  definition.
- **Prompt in the background.** ADR-0012 rejected this: it would open a browser or a prompt for a cluster the
  person is not looking at.

## Consequences

- Write safety does not change. Nothing here adds a write path or loosens consent, and the queue and the slot only
  delay runs.
- A cluster whose plugin queues behind another's, or behind a sign-in in progress, may take longer to come back
  after a network change. The 20 s deadline bounds that, and the sidebar already shows reconnecting.
- `several_logins.rs` stays as the measurement behind this ADR. Its assertions hold today. Follow-up 1 adds the
  assertion that no run meets another run of the same program.
