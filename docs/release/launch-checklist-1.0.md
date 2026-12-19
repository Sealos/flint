# 1.0 launch checklist

Tracks [#218](https://github.com/Sealos/flint/issues/218). There is one launch, and it must not be spent on an
unsigned build or an untested auth path. This list covers everything that has to be true before, during and after the
1.0 release. The per-release checks that follow every published release stay in [RELEASING.md](../RELEASING.md); this
list points to them instead of repeating them.

Items marked **(owner)** need the project owner: an Apple Developer ID, repository settings, a real cloud account, or a
public post. Everything else can be done and checked from the repository.

State as of 2026-12-02. Check each linked issue's current state before relying on it.

## Gates

1. **Gate 1:** a signed and notarized DMG ([#25](https://github.com/Sealos/flint/issues/25)) installs on a clean Mac
   with no Gatekeeper warning.
2. **Gate 2:** Flint works on a real non-production cloud cluster (EKS, GKE or Azure), including exec-plugin auth when
   launched from Finder (UP-05, UP-80) ([#442](https://github.com/Sealos/flint/issues/442)).
3. **Then:** announce, timed to the signed DMG.

Order from #218: after #25, #276 and #442, before #26 closes.

## MCP server removed

The MCP server and the Expose to AI surface are removed by
[#1017](https://github.com/Sealos/flint/issues/1017) (breaking change). Until it merges, the release workflow still
builds the `flint-mcp` archives and the README and website still describe `flint mcp`. When it merges, every item below
that names `flint-mcp` changes:

- [ ] [#1017](https://github.com/Sealos/flint/issues/1017) is merged.
- [ ] The release asset list no longer has the two `flint-mcp-*` archives, their SBOMs or checksums. Update the file
  count and the list in [RELEASING.md](../RELEASING.md#1-the-release-page), the `publish` job's expected files, and
  the `build-mcp-linux` job.
- [ ] The README sections "MCP server for AI agents", "Linux MCP server only (`flint-mcp`)" and the MCP mentions in
  the intro, install and key sections are gone. [FLINT-MCP-IN-POD.md](../FLINT-MCP-IN-POD.md) and the MCP ADRs
  ([0009](../adr/0009-read-only-mcp-server.md), [0013](../adr/0013-agent-trust-model.md)) are removed or marked
  superseded.
- [ ] The website has no MCP section, nav link or meta description text (`site/index.html`).
- [ ] The Homebrew cask and tap ([#277](https://github.com/Sealos/flint/issues/277)) no longer link `flint mcp`.
- [ ] The CHANGELOG entry for the breaking change is accurate and user-visible.

## 1. Code complete

Open issues in the v1.0 milestone. Close, move or mark each `non-blocking` with a reason before the release PR.

- [ ] Several cloud logins at once, [ADR-0022](../adr/0022-several-cloud-logins-at-once.md):
  - real-cluster check of several logins at once:
    [#925](https://github.com/Sealos/flint/issues/925) **(owner: needs real cloud clusters)**
  - one token per cluster for a set member's feed and slot spike:
    [#924](https://github.com/Sealos/flint/issues/924)
  - background sign-in consent kept across restarts: [#1016](https://github.com/Sealos/flint/issues/1016)
- [ ] External Secrets, [ADR-0023](../adr/0023-external-secrets-view.md): refresh
  [#944](https://github.com/Sealos/flint/issues/944); problems and alerts
  [#942](https://github.com/Sealos/flint/issues/942). Both are write or alert paths of the 1.0 scope.
- [ ] Port-forward panel [#22](https://github.com/Sealos/flint/issues/22) and Helm releases via the `helm` CLI
  [#23](https://github.com/Sealos/flint/issues/23).
- [ ] Row menu follow-ups [#251](https://github.com/Sealos/flint/issues/251), namespace Problems for a
  namespace-limited user [#1032](https://github.com/Sealos/flint/issues/1032), bounded pod relists
  [#1024](https://github.com/Sealos/flint/issues/1024).
- [ ] gpui-fast backend spike: adopt or drop [#813](https://github.com/Sealos/flint/issues/813).
- [ ] New logo and app icon [#93](https://github.com/Sealos/flint/issues/93), then the visual design refresh
  [#621](https://github.com/Sealos/flint/issues/621), which is due once the app is feature complete. The icon also goes
  into the DMG and the site favicon.
- [ ] MCP removal merged: see above.

## 2. Tests and end-to-end

- [ ] E2E for curated views, metrics, diagram and dashboard (UP-60 to UP-68; UP-17 is retired with the MCP
  server, so update the issue):
  [#135](https://github.com/Sealos/flint/issues/135).
- [ ] Cluster e2e for port-forward and Helm (UP-70 to UP-74): [#136](https://github.com/Sealos/flint/issues/136).
- [ ] E2E for editing, actions and protected clusters (UP-50 to UP-55, UP-92):
  [#134](https://github.com/Sealos/flint/issues/134).
- [ ] CI smoke test for the Homebrew cask (UP-81): [#139](https://github.com/Sealos/flint/issues/139). Its criterion
  changes with the MCP removal: install the cask, check the app bundle, and run `flint --version` from `PATH`.
- [ ] Every path in [USER-PATHS.md](../USER-PATHS.md) for 1.0, and the "Always true" ones, has a test that names its ID
  and passes (see [E2E-COVERAGE.md](../E2E-COVERAGE.md)). Paths that can only be checked by hand (UP-05, UP-80) are
  done in the sections below.
- [ ] The `macos (flint-app)` job passed on the `master` commit the release PR is based on. PRs skip it unless labelled
  `run-macos`, and the release workflow does not wait for it ([RELEASING.md](../RELEASING.md#0-before-merging-the-release-pr)).
- [ ] The v1.0 release review [#26](https://github.com/Sealos/flint/issues/26) is run, with per-axis results recorded
  there: correctness, UI/UX, performance, feature set, user paths, tests. The write actions (#936, #938, #940, #944)
  get a separate write-gate review. Earlier milestone reviews still open: [#15](https://github.com/Sealos/flint/issues/15),
  [#18](https://github.com/Sealos/flint/issues/18), [#24](https://github.com/Sealos/flint/issues/24).
- [ ] Real-cluster check, gate 2: exec-plugin auth from Finder on EKS, GKE or Azure, on a non-production cluster, first
  on a build from `master`, then repeated on the signed build from section 3.
  [#442](https://github.com/Sealos/flint/issues/442) **(owner: cloud account)**. Steps are in
  [RELEASING.md section 3](../RELEASING.md#3-exec-plugin-auth-from-finder-up-05). Record results without cluster names
  or account details.
- [ ] Benchmark: the memory and startup benchmark ([#276](https://github.com/Sealos/flint/issues/276), closed) is
  re-run from the release commit, and any number quoted in the README or announcement comes from that run
  ([BENCHMARK.md](../BENCHMARK.md)). Quote memory from `--profile release`, which measures the release build. The times
  come from a build with the automation feature, which does not compile in release mode, so label those as an
  optimized-dev run.

## 3. Packaging, signing and notarization

Tracked by [#25](https://github.com/Sealos/flint/issues/25). Releases today are ad-hoc signed only.

- [ ] An Apple Developer ID certificate and an app-specific password or API key for `notarytool`.
  **(owner)**
- [ ] The signing and notarization secrets are added to a `release` environment restricted to `master` (not
  repository-wide secrets), and the signing job uses that environment. **(owner)**
- [ ] The release workflow codesigns the universal `Flint.app` with the hardened runtime, builds the DMG, signs the
  DMG itself with the Developer ID, notarizes it with `notarytool` and staples the ticket, in `.github/workflows/release-please.yml` and
  `scripts/package-macos-app.sh`. The comment "ad-hoc signed until #25" there is updated.
- [ ] `scripts/smoke-macos-app.sh` also checks both signatures (app and DMG), the hardened runtime and the stapled ticket
  (`codesign --verify --strict`, `spctl --assess`, `xcrun stapler validate`), and its current ad-hoc signature
  assertion is replaced for signed releases.
- [ ] The macOS command-line archive (`flint`) is signed and notarized as well, or the README says it is not.
- [ ] Homebrew: a tap until the signed cask exists ([#277](https://github.com/Sealos/flint/issues/277)), then the
  cask, which also links the `flint` binary, with its smoke test ([#139](https://github.com/Sealos/flint/issues/139)).
  The tap or cask repository and its token are **(owner)**.
- [ ] The Linux AppImages still run on the glibc floor set by
  [#467](https://github.com/Sealos/flint/issues/467) (closed); check after any runner image change.
- [ ] Gate 1: install from the signed DMG on a clean Mac, on Apple Silicon and on Intel, from a browser download:
  no Gatekeeper warning at all. Steps and recording are in
  [RELEASING.md section 2](../RELEASING.md#2-install-from-the-dmg-on-a-clean-mac-up-80). **(owner: clean Macs)**
- [ ] The README's [first-launch steps](../../README.md#macos-app-dmg) are replaced by the signed-install text, and
  RELEASING.md's "until the first signed release" wording is updated.

## 4. Docs and website

- [ ] README status, install steps, keys and the MCP removal reflect 1.0 (see
  [RELEASING.md section 5](../RELEASING.md#5-readme-and-website)).
- [ ] Website roadmap and install instructions match the published packages and point to `/releases/latest`
  (`site/index.html`, published by `.github/workflows/pages.yml`); the new logo ([#93](https://github.com/Sealos/flint/issues/93))
  is on it.
- [ ] A benchmark section or chart matches [BENCHMARK.md](../BENCHMARK.md) and says how the numbers were measured.
- [ ] [ARCHITECTURE.md](../ARCHITECTURE.md), [KEYMAP.md](../KEYMAP.md), [LIMITS.md](../LIMITS.md) and the ADR list are
  current, and the MCP chapter is gone.
- [ ] The README and site link to `SECURITY.md` (below).
- [ ] `_typos.toml` and the docs checks in CI pass on the final docs.

## 5. Security and disclosure

- [ ] `SECURITY.md`: supported versions, how to report a vulnerability privately, and what to expect after a report:
  [#439](https://github.com/Sealos/flint/issues/439).
- [ ] Private vulnerability reporting is enabled for `Sealos/flint` in the repository settings, and the contact in
  `SECURITY.md` is monitored. **(owner)**
- [ ] Build provenance for every release asset: [#441](https://github.com/Sealos/flint/issues/441). Verify on a real
  release with `gh attestation verify` ([RELEASING.md section 1](../RELEASING.md#1-the-release-page)).
- [ ] SBOMs verified on a real release and the asset list shared:
  [#461](https://github.com/Sealos/flint/issues/461). Third-party notices are in every asset
  ([#322](https://github.com/Sealos/flint/issues/322), closed); spot-check them.
- [ ] `cargo deny check` passes on the release commit (`deny.toml`), and no known advisory is open on a shipped
  dependency.
- [ ] The write-gate review for #936, #938, #940 and #944 is done (see section 2), and protected clusters stay the
  default ([ADR-0015](../adr/0015-clusters-are-protected-by-default.md)).
- [ ] Credential handling: exec-plugin runs, saved sign-in consent ([#1016](https://github.com/Sealos/flint/issues/1016))
  and proxy credentials are covered in the review: exec-plugin tokens are not persisted, proxy credentials are not
  logged, and `settings.toml`, which may hold the proxy password ([ARCHITECTURE.md](../ARCHITECTURE.md)), stays
  owner-only.

## 6. Release steps

- [ ] All items above that block the release are closed, and the release PR from release-please lists only
  user-visible entries ([RELEASING.md section 0](../RELEASING.md#0-before-merging-the-release-pr)).
- [ ] The release PR is for version 1.0.0 (a `Release-As: 1.0.0` footer or the release-please config, whichever the
  configuration in `release-please-config.json` needs). **(owner: version decision)**
- [ ] No new commits landed on `master` after the last check of the release PR; release-please regenerates it on every
  push.
- [ ] Merge the release PR. **(owner)** The `release-please` workflow tags, builds, signs, notarizes, attests and
  uploads the assets, and its `publish` job publishes the release. If `release-commit` fails, follow
  [RELEASING.md](../RELEASING.md#if-the-release-commit-job-fails).
- [ ] Run [RELEASING.md section 1](../RELEASING.md#1-the-release-page): release published and Latest, all files
  present, checksums match, provenance verifies.
- [ ] Gate 1 and gate 2 pass on the published release assets (sections 2 and 3). **(owner)**
- [ ] Update the Homebrew tap or cask to the published version and install from it on a clean Mac.
  **(owner)**
- [ ] The README, site and RELEASING.md match what shipped.

## 7. Post-release

- [ ] Announce, only after both gates pass on the published DMG: Show HN and r/kubernetes, with the benchmark chart.
  **(owner: public posts)** State what Flint is, what it does not do yet, and link the release, the benchmark and the
  repository.
- [ ] Watch the issue tracker and the security contact for the first week; triage new reports and label regressions.
- [ ] Close [#218](https://github.com/Sealos/flint/issues/218) once both gates pass and both posts are up, then record
  the per-axis results on and close [#26](https://github.com/Sealos/flint/issues/26) (the launch order in #218 puts the
  release review last). **(owner: closes the milestone)**
- [ ] Run the reviews and the behaviour-preserving refactor pass that follow every release
  ([Releases](../../README.md#releases)).
- [ ] Move deferred items to the next milestone, and delete or update this checklist for the next major release.
