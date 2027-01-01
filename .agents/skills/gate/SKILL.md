---
name: gate
description: >-
  Run the chan pre-push gate (shellcheck, actionlint, fmt, clippy, rustdoc,
  test, no-default-features build, the gateway workspace's checks on Linux,
  web checks, release devserver smoke, native desktop package) and the
  isolated/own-gate model for multi-agent rounds.
when_to_use: >-
  Before any push, when CI fails, or when you need to validate a
  change against the same checks CI runs.
---

# Verify a change

Install [the hook](../../../scripts/pre-push) with `make hooks` or `./scripts/install-hooks`. It runs `make pre-push` at the repo root, clears Git-local variables for fixture repositories and tees to `target/pre-push.log` with pipeline failure propagation. A fresh clone can lack the hook. Use the [Makefile](../../../Makefile) for exact recipes, [CONTRIBUTING.md](../../../CONTRIBUTING.md) for setup and [CI](../../../.github/workflows/ci.yml) for additional distro source, deb/rpm, AUR, Nix and container jobs.

## Scoped checks

Gate the clean commit. Record `git rev-parse HEAD` and `git status --porcelain` before and after, checking that both commands succeed. Rerun after edits. If testing before a commit, compare tracked content hashes before and after and withhold a pass if inputs moved. Workers report the SHA, explicit paths and scoped results. One owner gates the isolated integrated tree for every push including tags. Releases require the full Linux gate including the separate gateway workspace.

- Rust changes require `cargo fmt --check`, `cargo clippy -p <crate> --all-targets -- -D warnings` and `cargo test -p <crate>` scoped to the affected crates. Recheck `--no-default-features` for feature changes. Search all consumers of shared types and build affected workspaces, including desktop and gateway.
- Frontend changes require `make web-check` including Vitest. Run `make web-marketing-check` for the site. For desktop run `make -C desktop build` with the [native prerequisites](../../desktop.md).
- Run **both** `make shell-check` and `make workflow-check` for shell scripts, hooks and workflows, including installers and packaging. No Rust or frontend check implies them.

## Execution and evidence

- Source `scripts/round/env.sh <worktree> <lane>` before checks. Follow the [round runbook](../../orchestration/rounds.md) for short private temporary paths, pinned tools, plain output, visible Vitest warnings and shared slots. Launch long gates and benches via `scripts/round/run-unit.sh` with `build-slot.sh` or `heavy.sh`. Keep the payload foregrounded inside `sdme exec`. Background children die when exec ends. Verify teardown. Leave live services alone.
- In a guest use the intended non-root build user with matching uid/gid, a private home and writable target. Mount the linked worktree's common `.git` at the exact referenced path. If ownership requires it, add only that trusted checkout with `git config --global --add safe.directory <path>` as the build user. Missing Git metadata can surface as "no tracked shell scripts to check".
- Run host Rust tests through `scripts/test-socket-sentinel.sh`. Its empty private `XDG_RUNTIME_DIR` has a backdated mtime so even a created-then-unlinked socket fails the run. A test failure retains its status. A leak after otherwise passing tests returns 1.
- Preserve full logs, raw statuses and machine-readable verdicts. Check setup and prove the instrument with known red and green cases. Record skips separately. Never trust a truncated tail, a notifier, a later `echo` or a pipeline's last status. Redirect directly and capture `$?` immediately or enforce `pipefail`. Run authorized pushes in the foreground to a log and read back with `git ls-remote`. A background push can die on SIGPIPE (141) after green checks.

## What make pre-push runs

The sequence below groups related recipes. After dependency setup the web, marketing, shortcut and file-class checks reuse it with `WEB_DEPS_READY=1`. Steps 4, 5 and the gateway portion of 13 run only on Linux. The final package check requires Linux or macOS. Linux-only targets refuse unsupported hosts. Native Windows CI uses `make ci-windows`.

1. `make shell-check` checks tracked scripts by extension and shebang, runs `scripts/check-sdme-storage.py` for guest creation and limits, and exercises `bash scripts/test-windows-crt.sh`.
2. `make workflow-check` runs actionlint including shellcheck on `run:` blocks. Both linters use `.shellcheckrc`. `scripts/lint-static.sh` verifies pinned downloads by checksum on a cold cache. Override `${XDG_CACHE_HOME:-~/.cache}/chan/lint-tools` with `CHAN_LINT_TOOLS_DIR`.
3. `make build-matrix-check` runs `scripts/check-build-matrix.py` and fixtures including desktop bundle selection and `bash scripts/test-check-release-build-id.sh`. It ties shipping surfaces to real targets, gateway path filters to Cargo edges (Python 3.11+ for `tomllib`), Node to `.nvmrc` and AUR checks to the installed package. `make rust-floor-check` exercises fixtures and checks locked Linux normal/build dependencies of chan and desktop against the Debian compiler floor. Vendored builds prove compiler compatibility. `make path-gate-walk-check` tests the scanner, server coverage and Workspace method inventory.
4. `make sdme-contract-check` exercises storage, limits, parsing and packaging drivers against stand-ins without guests. `make aur-contract-check` simulates the container and archive downgrade. Run as non-root because the downgrade deletes paths reported by pacman.
5. `make browser-smoke-lib-test` installs missing or stale locked harness dependencies and runs Node library tests without a browser. `make desktop-entries-check` tests the validator and checks opener names, MIME types, field codes, terminal category and argument keys with `desktop-file-validate`.
6. `make nix-hash-contract-check` proves checker and pin helper refusals. `make nix-hash-check` verifies the root lock digest, a single well-formed non-placeholder `cargoHash` per derivation, equality and no reuse of its npm hash. It cannot prove either output or detect a stale npm pin. Follow the [harvest procedure](../release/SKILL.md#nix-hashes-on-a-host-without-nix-sdme). Next `make test-socket-sentinel-contract-check` proves clean, leaked, unlinked and failing cases before compilation.
7. `make web-lock-check` runs strict `npm ci --dry-run --ignore-scripts`. Install can silently repair drift. Require npm 10+ because older dry runs can remove `node_modules`.
8. `cargo fmt --check`.
9. `cargo clippy --all-targets -- -D warnings`. Keep `RUSTFLAGS="-D warnings"` on clippy, docs, tests and feature-off recipes.
10. `cargo doc --locked --no-deps --workspace` with `RUSTDOCFLAGS="-D warnings"` catches broken or redundant intra-doc links and invalid HTML. `make path-gate-probe-check` compiles negative and positive visibility probes.
11. Under the socket sentinel run `cargo test --all-targets` and `cargo test --locked -p chan-server --no-default-features --all-targets`. `make casefold-test-verdict` distinguishes assertions on `CHAN_CASEFOLD_TEST_DIR` from skips. macOS CI supplies it and a non-folding directory fails.
12. `cargo build --locked -p chan --no-default-features` then `cargo check --locked -p chan-shell --no-default-features` and `cargo check --locked -p chan-llm --no-default-features`. Workspace feature unification can hide these paths.
13. Linux runs `make gateway-fmt` and `make gateway-version-pin-check` before `make web-deps`, which runs on every host. Linux then runs `make gateway-spa WEB_DEPS_READY=1` and `gateway-lint`, `gateway-doc`, `gateway-test` and `gateway-build` with `GATEWAY_SPA_ALREADY_BUILT=1`. Use locked dependency resolution. Lint also requires the pin and static packaging checks. `scripts/check-gateway-test-inventory.py` guards the [DB-free selection](../../gateway.md) and reports skipped PostgreSQL targets.
14. `make web-check` builds the launcher, runs Svelte checks and Vitest for web-shared, launcher, workspace-app and profile, checks ghostty-web-ng with tsc and Vitest (`vt/**/*.test.ts` and `lib/**/*.test.ts`), and builds the workspace SPA.
15. `make web-marketing-check` runs the site's Svelte check, Vitest, script syntax checks, build and smokes.
16. `make e2e-check` checks harness and desktop shell JavaScript syntax. Linux adds `node --test scripts/e2e/is-main.test.mjs` and `make wireguard-enrollment-test` for the identity stub, oracle and mocked desktop enrollment.
17. `make shortcuts-check` compares generated `shortcuts.ts` help with `KEYBINDINGS_TABLE` in `chan serve --help`.
18. `make file-classes-check` compares the compiled `SERVER_CLASSIFIER_MIRROR` with `classify_ext` and `classify_basename`. The `FRONTEND_ONLY` exceptions must remain necessary.
19. `make host-build-check WEB_ALREADY_BUILT=1` builds the release CLI and checks its devserver health with `scripts/smoke-built-devserver.sh`. Linux validates the AppImage desktop entries and boot-smokes the package. macOS verifies the runnable CI app with `codesign --verify --deep --strict` and boot-smokes its executable.

## Platform coverage

`make ci-linux` adds two checks after pre-push.

1. `make test-symlink-tmpdir` requires a symlink under `/tmp` resolving to a distinct directory. It runs both `make build-matrix-check` and sentinel-wrapped `cargo test -p chan -p chan-library -p chan-server -p chan-workspace --no-fail-fast` with warnings denied, restores owner permissions, cleans up and returns the first failure.
2. `make check-windows-test-target` needs `rustup target add x86_64-pc-windows-gnu` and MinGW (`apt-get install gcc-mingw-w64-x86-64`). It lints `CHAN_WINDOWS_TEST_CRATES` with `cargo clippy --tests --target x86_64-pc-windows-gnu --no-deps -- -D warnings` except desktop, which uses `--all-targets` with dependencies including chan. Keep `RUSTFLAGS="-D warnings"`. Tauri requires `target/release/chan.exe` even here. The recipe removes only a placeholder it created.

| Root crate | Linux/macOS | Symlink | Native Windows | GNU lint |
| --- | --- | --- | --- | --- |
| chan | full | full | CLI smoke | desktop dependency |
| chan-library | full | full | full | tests |
| chan-server | full | full | named | tests |
| chan-workspace | full | full | named | tests |
| chan-shell | full | none | full | tests |
| chan-winpipe | full | none | full | tests |
| chan-desktop | full | none | full | all targets |

Full means the platform's root test selection, subject to cfg. `make ci-macos` runs matrix and E2E checks, clippy, sentinel tests, casefold verdict and native builds. GNU lint covers integration tests but skips the workspace example. Neither Windows arm runs chan's own tests.

`make ci-windows` builds the actual CLI before desktop, verifies named tests resolve and rejects duplicate or ignored server selections. `CHAN_SERVER_WINDOWS_TESTS` covers pipes, handoff, devserver, ConPTY, open-file replacement and vouched writes. `CHAN_WORKSPACE_WINDOWS_TESTS` covers rename and mini-workspace races, file identity, judged writes, draft rollback, model cache/downloads, attributes and four home-writer guard cases. The root target smokes the CLI, desktop devserver and NSIS installer. The desktop subtarget alone builds and checks installer existence.

## Separate proofs

- Before release run `make windows-cross-check` on a clean committed tree without untracked files. The disposable Ubuntu sdme guest needs btrfs, matching caller uid/gid for `ubuntu` and home `/home/ubuntu`. CPU and memory are capped, disk is uncapped to avoid conflicting quotas. With warnings denied and `--target x86_64-pc-windows-gnu` it runs `cargo check --release -p chan` and builds release tests with `--no-run` for chan-library and chan-server (`--lib`) and chan-desktop (`--all-targets`). This omits chan-workspace tests and never executes a Windows binary.
- For packaging or provisioning changes and release validation run `make gateway-packaging-isolation-test`. For DB grants run `make gateway-database-roles-test` only in its disposable guest. It rewrites cluster roles. Never target a host cluster. [Gateway CI](../../../.github/workflows/gateway-ci.yml) also checks Kubernetes manifests and Compose initialization. See [gateway contracts](../../gateway.md).
- For editor, terminal, launcher or rendered UI changes consider the [browser suite](../../../scripts/e2e/README.md), especially external-edit convergence. In a fresh container run `make browser-smoke-deps` then `node scripts/e2e/browser-smoke/run.mjs` with a short private `XDG_RUNTIME_DIR` and private `CHAN_HOME`. Verify the served bundle. Read `results.json` and the verdict. Require 0. Exit 1 reports failures and 2 incomplete selections, skips or setup/evidence errors. Check native WebViews separately. Gate admission requires stable runs across sessions and hosts, available runners and acceptable build cost.
