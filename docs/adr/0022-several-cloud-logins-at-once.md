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
  - A member or home card signed in once runs it once (`SignedInOnce`). The click is good for 60 s,
    time the computer sleeps included (`SignInClick`), and the person who clicked is there, so that run may open a
    browser. It still gets no stdin.

  - A cluster only kept watching, connected for a fleet action from Home, runs it once for that connection
    (`SignedInOnce`), after a click naming it in the action's connect step
    ([ADR-0026](./0026-connect-watched-clusters-for-a-fleet-action.md)).

  A set's fleet actions run no plugin of their own: each member's writes go through that member's slot and gate.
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
  definition and program, and it runs through the slot above. No action signs in several clusters with one click,
  with one exception, the sign-in queue of Home (#1306) and of a fleet action's connect step (#1176), within all of
  these limits:
  - The plugin runs are identical in every part: command, arguments, environment (the cluster's own proxy included),
    identity, and the cluster entry when the plugin is told of it. A cluster whose run differs is not
    covered, also when it shares the cloud account: the queue asks again before it, and that click covers every cluster
    left whose run is the same as its own. The connect step has a button of its own for each run that differs.
  - Every cluster a click covers is named beside its button, with the command.
  - Each cluster has its own seal over its whole definition and its program, made when the queue starts.
  - The click starts the plugin once for each cluster, one at a time, through the slot above. Nothing is saved, and no
    background sign-in is turned on. One already agreed to that stopped after a failure resumes once the sign-in
    works, as ADR-0012 says, and the button says so.
  - Each start is within 60 s of the click. A cluster whose turn comes later is asked about again.
  - Any change of the definition, server or program of any cluster in the queue, whether it waits, signed in, failed or
    was passed over, stops the whole queue. The files are read again for all of them right before each start. A change
    of Flint's proxy setting or of its list of kubeconfig files ends the queue too.
  - Stop holds from the click: a run still waiting for the slot never starts, and none follows it. A program already
    running goes on.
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

## Amendment: one token per cluster for a set member (proposed, #924)

**Status:** proposed. This is follow-up 4. No code changes until the write-gate invariants below are reviewed.

**The extra run is the slot's.** Read from the code, not yet traced on the fake API:

- Once a set opens, the member's own connection serves keep watching, so its kept feed is no longer allowed and
  is dropped (`manager/keep_watching.rs`, `kept_feed_allowed` and `member_serves_keep`, lines 498-503 and
  539-546; `sync_keep_watching` removes it, lines 618-624). Dropping the feed drops its client and its token.
- The member's slot then connects under its consent (`manager.rs` `ensure_connected`, the `member_access` arm at
  line 2801, `KeptMember`). Its attempt calls `cluster::connect_gated_and_check_with_policy` (line 2842), whose
  `prepare` runs the plugin through `auth_plugin::resolve_with_grant` (`cluster.rs` lines 757-758). That is the
  extra run.
- Each connection makes its own `RefreshingToken` (`auth_plugin.rs` lines 182-195). Within one slot, the read
  client, the write client and the `WriteCredential` already share that one token (`cluster.rs` lines 641-664), so
  sharing a token between two clients is not new. Sharing one across two connections is.

So feed and slot do not run side by side for long: the set replaces the feed with the slot, and the slot signs in
again although the feed holds a token for the same definition that is still fresh.

**Since then:** a feed already up when the set opens is no longer dropped. It goes on reading the cluster beside the
member's slot, as it does beside a selected cluster's, so the cluster never shows as connecting again. The slot still
signs in once when the set opens; closing the set signs nothing in. While the set is open each of the two connections
refreshes its own token, under the same consent and queue. A feed not up yet is still dropped.

**Design: hand the token over, never the client.**

- **Where it lives.** The manager keeps at most one held token per cluster: the token, its expiry, and a seal of
  what it was issued for. The seal is the context's whole connection definition (`context_fingerprint`), the
  resolved program, the server the consent was given for (`grant_server`) and the proxy generation. The held token
  is not a client and makes no request. It holds no grant and cannot run the plugin.
- **Who fills it.** A connection under keep-watching consent (`KeptInBackground` or `KeptMember`) stores the token
  its plugin returned, at connect and after each refresh, overwriting the one held. A connection signed in once,
  and a foreground connection without consent, never store one.
- **Who takes it.** Only a running-set member's connection made under its consent (`KeptMember`), at connect,
  in place of the plugin run in `prepare`. It takes the token only if all of these hold, and runs the plugin as
  today otherwise:
  - the seal matches the definition the connection is being built from, and the kubeconfig files are settled
  - the consent still holds for that definition (`member_consent`)
  - the connection's grant allows the plugin in its role now, as it would for a run
  - the launch check that a run would ask (`launch_check`, which reads the files on disk) accepts the definition
  - the token is fresh by the refresh rule (more than `REFRESH_MARGIN` before it expires)

  The connection then builds its own `RefreshingToken` from it, under its own grant, and its own read and write
  clients, exactly as after a run.
- **Lifetime and refresh.** Refresh stays lazy and per connection: the first request that finds the token due runs
  the plugin under that connection's grant, as today, and stores the result. The held token is never refreshed by
  itself and there is no timer. It is dropped when its expiry passes, and at once when any of these happens:
  consent ends or is voided, keep watching is turned off, a kubeconfig change is noticed
  (`suspend_kept_plugins`), the proxy setting changes, a run fails or a token is refused (sign-in needed), the
  definition's fingerprint changes, or the app quits.

**Write-gate invariants and how they hold.**

| Invariant | How the design keeps it | What could weaken it |
| --- | --- | --- |
| The gate is asked before every write | No change. `WriteSession::client` asks for a bound client per request (`write.rs` line 456). The held token is below the gate | Nothing in this design touches the gate's path |
| No client is kept | The held token is a value, not a client. The feed's read client is dropped with the feed. Each slot connection builds its own clients | Storing a `Client`, a `RefreshingToken` or a `WriteCredential` in place of the value would share refresh state and its grant |
| A review binds to its target and whole connection definition, including the credential | No change to pins. `WriteCredential::present` still asks the server who the token is, per request (`credential.rs` lines 426-441), so a token from another identity fails `CredentialBinding::holds` | A seal that leaves out part of the definition (the server, its CA, the proxy) would let a token reach a connection built from another definition |
| Fail closed | Any check that cannot answer means no handover, and the plugin runs as today, under the same grant and launch check. A refused token ends the access and drops the held token | Falling back to the held token when a run fails, or treating an unreadable file as settled |
| One-run consent for exec plugins | A connection signed in once neither stores nor takes a held token. A taken token runs nothing, so it uses no click | Letting a once-access take a held token would sign it in without its one run; letting it store one would outlive the click |
| Consent per cluster | The held token is keyed by cluster and sealed by that cluster's definition. Clusters that share a program or cache share nothing here | A key by program or cloud session |
| Writes are never retried | No change. A due token that cannot be refreshed refuses the request (`IdentityUnverified`) | Retrying a write after a refresh |
| Pins compare by exact URL; warnings come from the live object | No change | Nothing in this design touches them |

**What it changes.** Opening a set of watched clusters runs no plugin for a member whose feed holds a fresh token.
Leaving the set restarts the feed, which may take the slot's token the same way only if follow-up work extends
"who takes it" to `KeptInBackground`; that direction has no write client and is left for the review.

**How to test**, on the fake API with `several_logins.rs`: opening the set runs no plugin while tokens are fresh,
and runs it when the seal does not match, the files are not settled, consent was turned off, or the member was
signed in once. Writes to a member still present a binding equal to a run's, and a token issued for another
identity fails it.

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
  definition. (#1306 lets one click on Home sign in several clusters, within this binding: it names every cluster and
  the one command it runs for them, covers only clusters whose plugin runs are the same in every part, and gives each
  its own seal and one run in the click's 60 s. A cluster whose run differs waits for another click, and any change
  ends the queue.)
- **Prompt in the background.** ADR-0012 rejected this: it would open a browser or a prompt for a cluster the
  person is not looking at.

## Consequences

- Write safety does not change. Nothing here adds a write path or loosens consent, and the queue and the slot only
  delay runs.
- A cluster whose plugin queues behind another's, or behind a sign-in in progress, may take longer to come back
  after a network change. The 20 s deadline bounds that, and the sidebar already shows reconnecting.
- `several_logins.rs` stays as the measurement behind this ADR. Its assertions hold today. Follow-up 1 adds the
  assertion that no run meets another run of the same program.
