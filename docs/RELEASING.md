# Release checklist

What a person checks after a release is published. Cutting the release is automatic (see
[Releases](../README.md#releases)): merging the release PR tags it, the `release-please` workflow builds and attaches
every file, and its `publish` job publishes the release. Check the release page, first launch on a clean Mac, and
whether the README and website reflect what shipped.

Work through it for every published release, top to bottom, and note the result on the release PR. A failed step
becomes an issue before anything else.

## 0. Before merging the release PR

Once the release PR is merged, the tag already holds `CHANGELOG.md`, so this check comes first.

- [ ] Every entry in every public section of the release PR (Features, Bug Fixes, Performance) is something a user
  can see. If internal work slipped in, edit both `CHANGELOG.md` on the release branch and the release notes in the
  PR description, and note the commit so its type is right next time (see [Releases](../README.md#releases)).
- [ ] The `macos (flint-app)` job passed on the `master` commit the release PR is based on (`gh run list -R
  Sealos/flint -w CI -b master -L 3`). PRs skip it unless labelled `run-macos`, and the release workflow does not wait
  for it, so this is the only macOS app test and e2e run before the release publishes.
- [ ] Repeat the check after any new commit lands on `master`: release-please regenerates `CHANGELOG.md` and the PR
  description and overwrites manual edits. Check the version of the release PR that you actually merge.

## 1. The release page

Open the release on [GitHub Releases](https://github.com/Sealos/flint/releases), or run
`gh release view vX.Y.Z -R Sealos/flint`.

- [ ] It is published: not a draft and not a pre-release.
- [ ] It is marked **Latest**, and [/releases/latest](https://github.com/Sealos/flint/releases/latest) opens it. The
  `publish` job only marks a release Latest when no newer one is out, so an older release re-published later is
  correctly not Latest.
- [ ] It has 16 files, four binaries, four CycloneDX SBOMs and a `.sha256` checksum for each, besides GitHub's two
  Source code archives:
  - `flint-vX.Y.Z-macos-universal.dmg` and `.dmg.sha256`
  - `flint-vX.Y.Z-macos-universal.tar.gz` and `.tar.gz.sha256`
  - `flint-vX.Y.Z-linux-x86_64.AppImage` and `.AppImage.sha256`
  - `flint-vX.Y.Z-linux-aarch64.AppImage` and `.AppImage.sha256`
  - `flint-vX.Y.Z-macos-aarch64.cdx.json` and `flint-vX.Y.Z-macos-x86_64.cdx.json`, one per slice of the universal
    binary in the DMG and tarball, each with `.cdx.json.sha256`
  - `flint-vX.Y.Z-linux-x86_64.cdx.json` and `flint-vX.Y.Z-linux-aarch64.cdx.json`, each with `.cdx.json.sha256`

  `packaging/release-assets.txt` is the list the release workflow and the SBOM and notices scripts read: change it
  there, and here.

  v0.2.0 and earlier have no DMG. v0.3.1 and earlier have no SBOMs. Older releases from v0.2.2 on also carry two
  static Linux server archives and their SBOMs, 24 files in all.
- [ ] The notes list the changes from `CHANGELOG.md`.
- [ ] The checksums match. In an empty directory:

  ```sh
  gh release download vX.Y.Z -R Sealos/flint
  shasum -a 256 -c ./*.sha256
  ```

- [ ] The provenance verifies. Every release asset (binaries, SBOMs and their `.sha256` files) has a build provenance
  attestation naming the release commit, made by the `attest` job before the files were attached. For each file, in
  the directory you downloaded into:

  ```sh
  gh attestation verify ./flint-vX.Y.Z-linux-x86_64.AppImage -R Sealos/flint
  ```

  It succeeds only if the file's digest was attested by a workflow run in `Sealos/flint`. To also pin the workflow,
  add `--signer-workflow Sealos/flint/.github/workflows/release-please.yml`. v0.4.0 and earlier have no build provenance, so `gh attestation verify` with its default predicate fails on them.

The `publish` job already checks that all 16 files (the eight binaries and SBOMs, each with its `.sha256`) are on the draft, non-empty and matching their checksums, and
that the release ends up published (and Latest when it should be). This step confirms what someone downloading it
sees.

### The Homebrew tap

After `publish`, the `homebrew-tap` job sets the new version and the tarball's checksum (from its `.sha256`) in
`Formula/flint.rb` of [Sealos/homebrew-tap](https://github.com/Sealos/homebrew-tap) and pushes the change. It pushes
with the `HOMEBREW_TAP_TOKEN` repository secret, a fine-grained token with contents read and write on
`Sealos/homebrew-tap` only. Without the secret the job skips with a notice and the release still succeeds; then update
the formula by hand. Check that `brew upgrade flint` (or `brew install sealos/tap/flint`) installs the new version.

### If the `release-commit` job fails

The run stopped because the release tag is not the commit the run was triggered by, which happens when release-please
picks up a merged release PR on a later `master` push. Nothing was built, attested or uploaded, and the release is
still a draft. Re-running the same run fails the same way, because its commit does not change. To release from the
tagged commit, put the release back to pending and re-run that commit's workflow run:

```sh
sha=$(gh api repos/Sealos/flint/commits/vX.Y.Z --jq .sha)   # the commit the tag names
gh release delete vX.Y.Z -R Sealos/flint --cleanup-tag --yes
gh pr edit <release PR> -R Sealos/flint --remove-label 'autorelease: tagged' --add-label 'autorelease: pending'
gh run list -R Sealos/flint -w Release -c "$sha"            # find that commit's run
gh run rerun <run id> -R Sealos/flint
```

Only do this for a draft. These commands delete a tag and start a release, so check the version and the commit first.

## 2. Install from the DMG on a clean Mac (UP-80)

[UP-80](USER-PATHS.md#up-80-install-from-the-dmg) asks that the DMG installs and opens on a Mac that has never run
Flint, on Apple Silicon and on Intel. CI mounts and checks the DMG (`scripts/smoke-macos-app.sh`), but only a person
can go through Gatekeeper's first-launch path.

**A clean Mac** is a macOS virtual machine or a new macOS user account with no Flint installed before: no
`/Applications/Flint.app`, no `~/Library/Application Support/Flint/`. Run the check once on Apple Silicon and once on
Intel. Note the macOS version, since the first-launch steps differ between macOS versions.

**Never use `~/.kube/config` for this check.** Use a scratch kubeconfig, for example a copy of the kind dev cluster's
`.dev/kubeconfig` (see [Development cluster](../README.md#development-cluster)), and a scratch `FLINT_CONFIG_DIR`.
Opened from Finder, Flint reads `~/.kube/config` and ignores a `KUBECONFIG` set in a shell, so the clean Mac should
have no `~/.kube/config`. If it has one, do not select any of its clusters: Flint connects to nothing until a cluster
is selected.

- [ ] **Download with a browser.** In Safari, download `flint-vX.Y.Z-macos-universal.dmg` and its `.sha256` from the
  release page. A browser download is quarantined, which is what puts it through Gatekeeper; a copy downloaded with
  `gh` or `curl` is not and skips the check. Verify it in the Downloads folder:

  ```sh
  cd ~/Downloads && shasum -a 256 -c flint-vX.Y.Z-macos-universal.dmg.sha256
  ```

- [ ] **Install.** Open the DMG. It shows **Flint** and an **Applications** link. Drag Flint onto Applications, then
  eject the DMG.
- [ ] **First launch.** Open Flint from Applications. Until the first signed release the app is ad-hoc signed only,
  so macOS refuses it the first time. Check that one of the README's
  [first-launch steps](../README.md#macos-app-dmg) gets past it, and note which one you used:
  - dismiss the warning (**Done**, not Move to Trash), open **System Settings > Privacy & Security**, click **Open
    Anyway** next to the message about Flint, and confirm; or
  - remove the quarantine flag: `xattr -dr com.apple.quarantine /Applications/Flint.app`, then open Flint again.

  On macOS 15 and later Control-click > Open no longer gets past this, so it is not a valid path. Once a release is
  signed and notarized (#25), UP-80 expects no warning at all, and any warning fails the check.
- [ ] **It starts.** The window opens, and **Flint > About Flint** shows version X.Y.Z. Quit it.
- [ ] **It lists clusters from a scratch kubeconfig.** Copy a scratch kubeconfig to the clean Mac, then start the app
  binary from a terminal, so it reads that kubeconfig and keeps its settings in a scratch directory:

  ```sh
  scratch=$(mktemp -d)
  cp /path/to/scratch-kubeconfig "$scratch/kubeconfig"
  KUBECONFIG="$scratch/kubeconfig" FLINT_CONFIG_DIR="$scratch/flint" /Applications/Flint.app/Contents/MacOS/flint
  ```

  The sidebar lists the scratch kubeconfig's contexts (`kind-flint-dev` for a copy of `.dev/kubeconfig`). Listing
  them needs no connection. If the cluster is reachable from this Mac, for example a kind dev cluster running on it,
  select it and check that it connects and its lists fill in.
- [ ] **The command-line binary works.** `/Applications/Flint.app/Contents/MacOS/flint --version` prints
  `flint X.Y.Z`.
- [ ] Clean up: delete `/Applications/Flint.app`, `~/Library/Application Support/Flint/` (written by the launch from
  Finder), `$scratch`, and the VM or user account if it was made for this. Do sections 3 and 4 first if you run them.

Record on the release PR: macOS version and chip for each run, the first-launch path used, and any warning text that
differed from the README. If the steps no longer match what macOS shows, fix the README's
[first-launch steps](../README.md#macos-app-dmg) in the same pass.

## 3. Exec-plugin auth from Finder (UP-05)

[UP-05](USER-PATHS.md#up-05-exec-plugin-auth-when-launched-from-finder) needs a real cloud cluster (EKS, GKE or one
that uses `kubelogin`), so it is checked by hand. Run it on the clean Mac after section 2, when a cloud cluster you may
use for testing is at hand, and always when a release changes how Flint reads `PATH`.

- [ ] Install the cloud's exec plugin (`aws`, `gke-gcloud-auth-plugin` or `kubelogin`) so that it is on the `PATH` set
  in your shell rc files only, not in `/usr/bin` or `/opt/homebrew/bin`.
- [ ] Write a scratch kubeconfig with only that cloud context, and add it to
  `~/Library/Application Support/Flint/settings.toml`: `kubeconfig_paths = ["/path/to/scratch-kubeconfig"]`. Do not
  use `~/.kube/config`.
- [ ] Open Flint from Finder or the Dock, select the cluster, and check that it connects.

## 4. Desktop notifications (UP-124)

The tests stand in for macOS: they check what Flint decides and reports, never that macOS asks for permission or shows
a notification, which needs the signed `Flint.app`. Check both by hand on the clean Mac after section 2.

- [ ] Before Flint was ever allowed to notify (a clean Mac, or its entry removed in System Settings > Notifications),
  keep a reachable test cluster watching. macOS asks once whether Flint may send notifications. Allow it, and
  Settings > Alerts shows permission granted.
- [ ] **Send test notification** in Settings > Alerts shows a notification, and Settings reports it delivered.
- [ ] Select another cluster, then give the watched cluster a new problem (for example a pod that crash-loops). One
  notification names the watched cluster, and clicking it switches Flint to that cluster and no other.
- [ ] Turn Flint off in System Settings > Notifications and send a test notification again. Settings > Alerts says the
  system refused it, and does not claim it was delivered.

## 5. README and website

- [ ] Compare the published release and its `CHANGELOG.md` entry with the [README overview](../README.md#what-else-it-does) and
  the [website roadmap](https://flintkube.dev/#roadmap) in [`site/index.html`](../site/index.html). Move shipped
  features out of the upcoming lists and keep planned features there.
- [ ] Check the README's install steps and key bindings against the release assets and the tagged action registry.
  Check that the site's install instructions match the published packages without naming a version and that the
  download link points to `/releases/latest`.

## 6. After the checks

The reviews and the refactor pass that follow every release are listed under [Releases](../README.md#releases).
