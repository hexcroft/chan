---
name: release
description: >-
  Cut a chan release: the git-first rc-pinned cycle, the one-commit
  version-pin bump, the publish=false dry run, and the GA tag that
  publishes. Covers the macOS signing path.
when_to_use: >-
  The user asks to cut a release, open a release candidate, bump the
  version, tag a new vX.Y.Z, or ship a build to chan.app.
---

# Cut a release

Only the owner publishes. An annotated `vX.Y.Z` on `main` triggers [Release](../../../.github/workflows/release.yml), including signed artifacts, GitHub Release and the GA-only `/dl` metadata and Pages deployment. A successful tag-triggered run starts [downstream publication](../../../.github/workflows/publish-downstream.yml). Each secondary channel reports and retries independently of the core release and the others.

## Authority

- The owner chooses an RC cycle or direct GA when scope is complete, owns intake and branches and personally pushes the fast-forwarded `main` and the annotated tag. The lead prepares one reviewed line and stops for the owner. Session permissions confer no publishing authority.
- With specific owner authorization the lead may push an integration backup under `backup/`, a candidate branch or the GA staging branch, dispatch proofs or rerun failed jobs, and push the publication record to `main` after the freeze. Read each authorization narrowly.
- The owner acts or explicitly authorizes each publishing retry, deletion of local or remote RC, staging or backup branches, and separate site deployment. [Pages](../../../.github/workflows/pages.yml) is manual outside Release, deploys from `main` or with a supplied `release_tag` and accepts only a GA tag for preserving metadata. Keep it out of rehearsals.
- Report any refused action verbatim and hand the owner one line. Do not split, retry through another mode, tool or person, or change state while waiting.
- Contributors own their branch and validation in their clone through PR submission. Host agents review, gate and report. Keep secrets in the owner's store and Actions secrets. Use names only in records, messages and commits.

## Procedure

1. **Prepare.** Branch and use isolated worktrees off `main`. Build, test, hand-smoke and review while waiting for an intake target. Never name a working branch after its tag. Resolve any collision before tagging, including authorized local and remote deletion after integration. A `v*` tag push requests publication even with an RC suffix. Never tag an RC.
2. **Choose the path.** For an RC the owner opens `X.Y.Z-rc0` (no leading `v`) with one [pin commit](#version-pins) and has the branch pushed for intake. For direct GA, complete local intake and proceed to step 5. Substitute the authorized `X.Y.Z-ga` branch and exact GA commit for the candidate in **every** rehearsal and platform proof below.
3. **Review intake.** Rebase onto the public RC and validate format, tests and hand-smoke. Contributors open PRs against it. The owner can merge local work. Each branch owns `team/release/release-vX.Y.Z-rcN-{feature-branch}.md` (short recognizable name with `/` replaced by `-`). Record scope, range, commands, smoke results, risks and user impact. Update only your report. The owner accepts provisional merges or returns work with findings.
4. **Verify and iterate.** Run all [proofs](#proofs) on the same candidate SHA. Inspect a failure down to the failing test. Record the original red and cause even on a green retry. Artifact findings can reject merged work. Return blockers for fixes or defer the feature. After fixes cut `X.Y.Z-rcN` on a new branch with the next number, move pins and harvest both hashes again, then repeat the proofs.
5. **Stage GA.** On `X.Y.Z-ga` commit the final pins without suffix, both hashes, distro changes, dated `## [vX.Y.Z] - <date>` CHANGELOG section with a one-line summary (rename Unreleased or add a section), release report and index together. Push only as authorized. This is the last commit before tagging.
6. **Verify GA.** Run the full Linux gate on the GA SHA, including `make web-lock-check`, and dispatch `gh workflow run ci.yml --ref X.Y.Z-ga`. Require its own green run including AUR and Nix. RC builds skip AUR and do not exercise GA lockfiles or pins. For direct GA run the entire proof set here, including this CI dispatch. Changes invalidate evidence for the replaced SHA.
7. **Publish.** Follow [the owner procedure](#owner-publication) and verify both refs. Freeze `main` through both COPR completions. Track Release, Pages and each downstream result separately.
8. **Close.** After the freeze, record the GA SHA and run IDs for CI, rehearsals, tagged Release and downstream in the report's platform and pipeline section, or look them up with `gh run list --commit <sha>`. Arrange authorized branch cleanup.

Add one line to the [release index](../../../team/release/README.md) with indented RC entries. Write `team/release/release-vX.Y.Z.md` following recent reports. Consolidate accepted reports only, or direct-GA notes. Cover shipped changes, team and process, validation, retrospective (highlights, lowlights and candid feedback) and follow-ups. Identify the staging branch and reviewed parent/range. A commit cannot include its own SHA or later run IDs. Never recut it to add them.

## Proofs

**Dispatch dry runs on a branch only.** On any tag ref `release.yml` forces `publish=true` even on manual `workflow_dispatch` with `publish=false`. It then validates the tag syntax and versions. A valid RC tag publishes a prerelease. Pass the planned tag only as data. Never use a tag as `--ref`. Verify the authorized branch and its remote SHA before dispatch and confirm every run and artifact names that SHA. Set `branch` to the RC or direct-GA branch and `tag` to `v` plus its pinned version.

```sh
gh workflow run release.yml --ref "$branch" -f publish=false
gh workflow run publish-downstream.yml --ref "$branch" -f tag="$tag" -f targets=docker -f publish=false
gh workflow run publish-downstream.yml --ref "$branch" -f tag="$tag" -f targets=cachix -f publish=false
gh workflow run ci.yml --ref "$branch"
gh workflow run gateway-ci.yml --ref "$branch"
```

- Require all five results. Linux and macOS validation and Linux, macOS, Windows, FreeBSD and gateway artifact jobs fan out from `context`. Inspect `needs`, since scheduler start times vary. Publication waits for validation and artifacts. Download and inspect outputs (`cs download` from a remote host). Compare actual filenames with [the release verifier's asset list](../../../web/packages/marketing/scripts/release-assets.mjs). A rehearsal skips upload verification and metadata generation. Cache contents can also differ. Keep tools outside cached `target/` and validate by execution. A restored broken venv can fail a tagged build even after a successful rehearsal.
- [Desktop-only dispatch](../../../.github/workflows/release-desktop.yml) can exercise signed/notarized DMG, AppImage and NSIS signing. It omits the full macOS updater path and validation. Require the full Release rehearsal. See [desktop signing and rotation](../../desktop.md) for Apple, Authenticode and updater procedures.
- Docker builds every image cache-only without registry credentials. Cachix builds and smokes both Nix packages natively on both Linux architectures without pushing. Neither proves Homebrew authentication. CI and Gateway CI require branch dispatch. Check native Windows suites, Linux deb/rpm and COPR/PPA sources alongside Linux, macOS, Nix and PostgreSQL results.
- Run `make pre-push` on Linux including gateway, `make windows-cross-check` and `make gateway-packaging-isolation-test`. Follow [gate coverage and guest requirements](../gate/SKILL.md#separate-proofs). GNU checks and test compilation do not execute Windows binaries. A version bump changes crate fingerprints and forces a workspace rebuild. If needed reclaim only owned `target/debug/incremental` or use `cargo clean` in an isolated build tree before gating.

### Local Windows VM

Where available, check out the identical SHA in the guest. Record every command, log and status. A failure blocks GA. Build the bundles (`make web`), then `cargo build --release -p chan` before any desktop compilation. Tauri checks `target/release/chan.exe` as a resource. With `RUSTFLAGS="-D warnings"` run `cargo clippy -p chan-desktop --all-targets -- -D warnings` and `cargo test -p chan-desktop --all-targets`.

Build the unsigned NSIS proof with `make -C desktop ci-windows WEB_ALREADY_BUILT=1` under Git Bash or MSYS with make. With bundles ready but without that shell/tooling, run `cargo build --release -p chan` at the root then `cargo tauri build --bundles nsis --config tauri.ci.windows.conf.json` in `desktop/src-tauri`. Require the installer, install it and launch the desktop.

## Version pins

Move the following together at **every** bump including rc0 and each successor. The Release context compares only the tag, root Cargo, desktop and gateway versions.

- Root `Cargo.toml` workspace package, all internal path dependency pins and the `gateway/Cargo.toml` workspace version. In `gateway/crates/profile/Cargo.toml` pin the deb dependency to `chan-gateway-identity (= X.Y.Z-1)` for GA or `chan-gateway-identity (= X.Y.Z~rcN-1)` for an RC. Use Debian's tilde because cargo-deb copies the dependency verbatim. Run `make gateway-version-pin-check`.
- `desktop/src-tauri/tauri.conf.json` and both `mobile/{ios,android}/tauri.conf.json5` versions. Set `CFBundleShortVersionString` and `CFBundleVersion` in `mobile/ios/gen/apple/project.yml` and `mobile/ios/gen/apple/chan-ios_iOS/Info.plist`. The `scripts/e2e/ios/` checks derive expectations from root `Cargo.toml`. Keep their negative probe and Rust package comparison. Leave compatibility fixtures intact.
- `mobile/android/gen/android/app/build.gradle.kts` fallback `versionName` and integer `versionCode = major * 1000000 + minor * 1000 + patch` ignoring suffix, minor and patch below 1000. Tauri normally injects these properties.
- `web/package.json` and all six `web/packages/*/package.json` versions plus marketing's `@chan/*` dependency pins. The rendered site reads Cargo.
- Refresh `Cargo.lock` and `gateway/Cargo.lock` with `cargo update -w` in each workspace, and `web/package-lock.json` with `npm install` in `web/` using npm 10+. Inspect the deltas. Require `make web-lock-check` before harvesting. Install can silently repair drift that strict npm CI rejects.
- Harvest both Nix outputs against those exact lockfiles. Commit both derivations and `packaging/nix/cargo-lock.sha256` with the pins. A missed hash cannot be repaired for a published tag.

For GA only, set `%global upstream_version` and prepend dated `%changelog` entries signed `Hexcroft <chan@hexcroft.com>` in both `packaging/distros/fedora/chan.spec` and `chan-desktop.spec`. Leave earlier entries intact. COPR rewrites the fallback from Cargo. Debian derives from `HEAD:Cargo.toml` and fills `changelog.in`. The flake reads Cargo. Homebrew and AUR render from the GA tag. `packaging/linux/arch/PKGBUILD` is local QA. Raise `aur_pkgrel` from 1 only for an explicitly dispatched packaging repair.

### Nix hashes on a host without Nix (sdme)

Use a clean tracked snapshot of the intended inputs (`git archive` or a clean detached checkout without `target/` or `node_modules/`). Record both lockfile digests and verify them before applying results. The sdme driver snapshots current working bytes of indexed files, which can differ from staged content or HEAD. A native path flake can copy ignored outputs as well. Do not refresh unrelated flake inputs.

On Linux with Nix use `make nix-check`. Otherwise the [sdme driver](../../../packaging/nix/README.md) mounts the snapshot read-only in disposable Ubuntu. Import the rootfs if needed. Choose the default check (`NIX_PACKAGE=all` runs the native contract in the guest) or a single package for harvesting.

```sh
sudo sdme fs import docker.io/ubuntu:26.04 --name ubuntu --install-packages=yes -v
make nix-sdme-check
make nix-sdme-check NIX_PACKAGE=chan
make nix-sdme-check NIX_PACKAGE=chan-desktop
```

This route runs as root with defaults of 2 CPUs, 11G memory and 3600 seconds. It returns log and status only. Verify guest and snapshot cleanup. If root or host builds are excluded use the [capped non-root procedure](references/nix-harvest-nonroot.md). Never fall back to an unauthorized route.

1. In scratch, force the stale output with `lib.fakeHash`. Save each complete log and status before `/var/tmp/chan-nix-sdme-check/build.log` is reused. Require an unambiguous fixed-output mismatch. Select by derivation name, never by job order. Use `got: sha256-...`, never `specified:`.
2. For `-npm-deps` set `npmDeps.hash` in **both** `packaging/nix/chan.nix` and `packaging/nix/chan-desktop.nix`. Repeat for the other output. For `-vendor-staging` run `make nix-hash-pin CARGO_HASH=sha256-...` to write both `cargoHash` fields and the root lock digest. Cross-check using the other package as needed.
3. Require `make nix-hash-check`. The helper refuses malformed digests, placeholders, invalid values, npm hash reuse and the existing shared cargo value against a changed lock. Restore a malformed record from the matching pin commit or harvest again. Stop with evidence on refusal or unexpected errors. The static check cannot prove the values. Require GA CI's `Nix chan-desktop` build.

## Owner publication

Prepare one guarded script with a check mode. Review it and rehearse refusals for dirty state, moved `main`, an existing tag and a SHA different from the green GA. Read remote refs first and repeat the checks immediately before publication. After all greens show the owner the one line. Never execute it for the owner.

The owner fast-forwards `main` to the staged commit, runs `git push origin main` and verifies the remote. At that exact commit the owner runs `git tag -a vX.Y.Z -m "chan X.Y.Z"` and `git push origin vX.Y.Z`. No intervening commits. Use foreground logged pushes to avoid SIGPIPE (141), with HTTPS and the gh credential helper if SSH is unavailable. Verify `main` and the peeled annotated tag against the proven SHA via `git ls-remote`. After the owner's run independently read both back and watch publication.

Escalate a failed publication to the owner with evidence. Never automatically delete or re-push a tag. Keep published tags immutable and supersede a bad GA with the next patch. An untagged candidate can be discarded.

## Publication checks

Verify the published CLI assets for Linux, macOS, Windows and FreeBSD, Linux gateway packages, Linux, macOS and Windows desktop assets, signatures, generated metadata and Pages. GA moves `latest` and retains five per-version GA manifests for `chan upgrade --version X.Y.Z` without an `update.rs` edit. Desktop probes `https://chan.app/dl/desktop/latest.json`. Package-managed builds including `CHAN_PACKAGED=nix` suppress probes and refuse self-upgrade.

For `hexcroft/chan` verify these independent results. `HOMEBREW_TAP_OWNER`, `LAUNCHPAD_PPA_OWNER` and `COPR_OWNER` default to `hexcroft`. See [distros](../../../packaging/distros/README.md), [Docker](../../../packaging/docker/README.md) and [Cachix](../../../packaging/nix/README.md#cachix-release-path).

- **COPR.** Freeze `main` from tag push until both packages complete. Empty SCM committish builds main's HEAD. Require `packaging/distros/copr/verify-copr-publication.sh` to confirm the tag version in `<COPR_OWNER>/chan`. Check both packages on every enabled Fedora chroot and Stream 10, and `chan` only on Stream 9, x86_64 and aarch64 (four CentOS chroots). Verify missing jobs, per-chroot EPEL with literal `$releasever` and the EL9 desktop denylist in the console. A green probe cannot certify console settings. Uses `COPR_WEBHOOK`.
- **Docker.** Check `docker-manifest` for every image on both linux/amd64 and linux/arm64. Publishing requires `DOCKERHUB_NAMESPACE`, `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN`.
- **Cachix.** Require a fresh revision of each `chan` and `chan-desktop` pin for `x86_64-linux` and `aarch64-linux` and both fresh-runner `cachix-substitute` smokes with local builds disabled. Uses `CACHIX_AUTH_TOKEN`.
- **Launchpad.** Require `PPA=ppa:<owner>/chan packaging/distros/debian/lp-builds.sh <source-name> <full-debian-version> <series>` to return 0 with every binary successful for `chan` and `chan-desktop` on noble and resolute. Use the uploaded revision, e.g. `X.Y.Z-1~noble1` or `X.Y.Z-1~resolute1`. Uses `LAUNCHPAD_GPG_PRIVATE_KEY`, `LAUNCHPAD_GPG_PASSPHRASE` and `LAUNCHPAD_SSH_PRIVATE_KEY`.
- **AUR.** Require `chan`, `chan-desktop` and `chan-desktop-bin` at `X.Y.Z-1`. A red `aur-validate` blocks both source pushes only. `aur-bin-validate` gates the binary asset and its push independently. Check `aur-bin-publish` reads back `chan-desktop-bin-X.Y.Z-1-x86_64.tar.zst` from the release and verifies the bytes against the recipe. CI validates x86_64. Users build aarch64 natively. Uses `AUR_SSH_PRIVATE_KEY`.
- **Homebrew.** Verify `HOMEBREW_TAP_DEPLOY_KEY_BASE64` authenticates as the deploy key for `<HOMEBREW_TAP_OWNER>/homebrew-tap`. A missing credential can skip the push. An authorized Homebrew rehearsal needs suitable released assets. Verify rendered cask and formula against asset hashes and require the contents API readback of `chan-desktop` and `chan` at `X.Y.Z`.

Keep each failure visible. For an explicitly authorized retry dispatch `publish-downstream.yml` with the released `tag`, `publish=true` (default false) and `targets` restricted to the failed publisher (`docker`, `cachix`, `copr`, `launchpad`, `aur` or `homebrew`).
