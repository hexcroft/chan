# Contributing to chan

Thanks for the interest; contributions are welcome. This file is the practical guide: setting up, building and testing, the pre-push gate, and how a change gets from a branch to `main`.

What it leaves out is in three other files:

- [`README.md`](README.md) - what chan is, how it is made and how the repository is laid out.
- [`design.md`](design.md) - the whole-system design. The design document of each crate and surface is indexed in the README.
- [`.agents/README.md`](.agents/README.md) - the project's standards for contributors and coding agents, and the order to read them in.

## Setup

```bash
git clone https://github.com/hexcroft/chan
cd chan
./scripts/install-hooks   # symlinks the pre-push gate
```

The Rust toolchain is pinned in [`rust-toolchain.toml`](rust-toolchain.toml). `cargo` auto-installs the pinned version through rustup on first use, so contributor and CI lint sets stay locked together.

The web apps need Node.js and npm; [`.nvmrc`](.nvmrc) declares the Node.js major. Their dependencies install under `web/`; the subshell leaves you at the repository root, where every command below runs (`make web` runs the same install):

```bash
(cd web && npm install)
```

## Build and test

```bash
make web                                    # both web bundles: the workspace app and the launcher
cargo build                                 # the root workspace
cargo test                                  # its tests
cargo fmt --check                           # formatting
cargo clippy --all-targets -- -D warnings   # lints, with warnings denied as in CI
make web-check                              # svelte-check, vitest and the production build
```

The `chan` binary serves both web bundles through `rust-embed`. A debug build reads them from disk on every request, so a web change needs `make web` and a browser reload, with no cargo rebuild. A release build bakes them in at compile time, so there a web change needs the binary rebuilt too.

To run these gates in a Linux container that mirrors CI (natively on Linux, or via `lima` + `sdme` on macOS), and to validate the gateway's `.deb` packaging end to end, see [`docs/contributing/linux-and-macos.md`](docs/contributing/linux-and-macos.md). For chan-desktop on Windows, and for developing on a Windows machine, see [`docs/contributing/windows-and-linux.md`](docs/contributing/windows-and-linux.md).

## Pre-push gate

Run `make pre-push` locally before pushing. `./scripts/install-hooks` installs it as the pre-push hook. It covers static and contract checks, Rust checks and tests, Linux gateway checks, web and marketing checks, E2E and consistency checks, a release devserver smoke test and native desktop packaging. The [gate guide](.agents/skills/gate/SKILL.md) lists the steps, platform exceptions and how to gate committed work in isolation.

CI runs more than the hook. Its Linux job runs `make ci-linux`, which is `make pre-push` plus two Linux checks: the build-matrix contracts and the CLI, library, server and workspace tests under a symlinked temporary directory (`make test-symlink-tmpdir`), and a Windows-target clippy pass (`make check-windows-test-target`). The macOS and Windows jobs run their own focused targets, `make ci-macos` and `make ci-windows`, and separate jobs build the direct-download Linux packages, the distro source packages, the AUR and Nix packages and the chan container image. The gateway and FreeBSD have workflows of their own.

The static linters download pinned, checksummed versions of shellcheck and actionlint into `${XDG_CACHE_HOME:-~/.cache}/chan/lint-tools` (override with `CHAN_LINT_TOOLS_DIR`). Only a cold cache needs network access. See [`.shellcheckrc`](.shellcheckrc) for severity and exclusions.

When `Cargo.lock` changes, `make nix-hash-check` fails until you refresh the Nix `cargoHash` pins. Harvest on Linux with `make nix-sdme-check NIX_PACKAGE=chan` or `make nix-check` where Nix is installed, then run `make nix-hash-pin CARGO_HASH=sha256-...`. On macOS or Windows, use a Linux VM or container or ask a maintainer. When `web/package-lock.json` changes, [update `npmDeps.hash` in both derivations](packaging/nix/README.md) too, since `make nix-hash-check` cannot detect a stale npm hash.

Do not bypass with `--no-verify` unless explicitly agreed. Hook failures get fixed in a NEW commit, not amended into the previous one.

## Workflow

1. Fork; create a feature branch off `main`.
2. Make changes; keep commits focused.
3. Run the pre-push gate locally.
4. Open a PR against `hexcroft/chan:main`.
5. CI runs the gate on Linux, with the extra Linux checks, platform jobs and packaging jobs described above. Resolve any failures.
6. Address review feedback as new commits.

### Commit message conventions

* Conventional Commits-flavored prefixes: `feat:` / `fix:` / `docs:` / `refactor:` / `test:` / `chore:` / `ci:`. Not strictly enforced, but the repo's history reads cleaner that way.
* Subject line < 70 chars; body wraps at ~72. Explain the **why**, not just the what. The subject states what the change IS: no archaeology, no plan/round/phase numbers or task ids in the headline (change history lives in `CHANGELOG.md`, `team/`, and the `dev/` tree).
* Follow the [writing rules](.agents/writing-rules.md) for punctuation and formatting.

### Architectural ground rules

These are load-bearing for chan's identity; PRs that breach them get bounced for discussion before merge. Each is stated in full, with its reasons, in [`.agents/principles.md`](.agents/principles.md).

* **Workspace boundary**: every filesystem operation on user content routes through a `chan_workspace` facade: `Workspace` for a registered workspace, `MiniWorkspace` for the standalone terminal window's file surface. No direct `std::fs::*` on user content from anywhere else.
* **Single binary, no runtime deps**: no Node.js, Python, or native daemons at runtime. The frontend embeds at build time.
* **Local-first by default**: the HTTP server binds `127.0.0.1` behind a persisted bearer token. A non-loopback bind (`chan serve --host`, `chan devserver run --bind`) and the gateway tunnel (`--tunnel-url` with `--tunnel-token`) are explicit opt-ins.
* External coding agents connect through the **in-process MCP server** over a Unix-domain socket or a Windows named pipe. Do not add HTTP-side agent surfaces or in-app agent UI.
* **Pinned toolchain**: code that needs a newer Rust bumps `rust-toolchain.toml` in the SAME commit and fixes any new clippy findings.

## Gateway (server-side, Postgres)

`gateway/` is a separate nested Cargo workspace: the self-hosted account, sign-in and reverse-proxy services (profile, identity, devserver-proxy, devserver-control + devserver-control-proto, wireguard-agent, admin, gateway-common). It is NOT a member of the root workspace, so a root `cargo build` never touches it and the core build stays free of Postgres and the sqlx/oauth2 stack. On Linux, `make pre-push` crosses that boundary: it checks the gateway workspace's formatting, lints and rustdoc, runs its database-free tests and builds the six crates a release ships. The gateway's own workflow ([`.github/workflows/gateway-ci.yml`](.github/workflows/gateway-ci.yml)) has three jobs: the gateway gate builds and checks the profile SPA, runs Rust formatting, clippy and rustdoc, and runs all gateway tests against PostgreSQL 16; the packaging job checks Kubernetes manifests and package isolation and runs the database-role suite against its own PostgreSQL 16 service; the containers job builds the OCI images for the services and the admin CLI without publishing them. A release ships the gateway's services and admin CLI as `.deb` packages for linux amd64/arm64 and as container images (the WireGuard agent as a package only; the [container packaging guide](packaging/docker/README.md) lists the images), versioned in lockstep with the root (bump `gateway/Cargo.toml` in the same commit as the root version).

Unlike the core, the gateway is Postgres-backed. Its integration tests (`profile`, `identity`) create a throwaway schema per test under `TEST_DATABASE_URL`. The supported, reproducible local setup runs Postgres in an `sdme` container and works on both Linux and macOS; see [`gateway/docs/dev-setup.md`](gateway/docs/dev-setup.md). CI uses a GitHub Actions PostgreSQL service container. Any Postgres with a `chan_gateway_test` database also works:

```bash
export TEST_DATABASE_URL=postgres://chan:chan@127.0.0.1:5432/chan_gateway_test

(cd web && npm ci && npm run build -w @chan/profile)   # gateway identity SPA (rust-embed input)
cd gateway
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                             # profile + identity need the DB
```

The shared pre-push hook skips database-backed gateway tests on every host and all gateway checks outside Linux. Run the block above before pushing gateway changes. [Gateway CI](.github/workflows/gateway-ci.yml) runs on manual dispatch and on pushes to `main` and pull requests matching its path filters, including `packaging/compose/**`. `make build-matrix-check` verifies that both filters agree and cover the root crates the gateway compiles.

## Reporting bugs

Use GitHub Issues. Include:

* `chan --version` output.
* Platform + OS version (macOS, Linux distro, etc.).
* Steps to reproduce, including workspace path layout when relevant (avoid attaching private workspace content).
* Expected vs actual behavior.

Security-sensitive reports go through [`SECURITY.md`](SECURITY.md), not the public issue tracker.

## Submitting a feature

For non-trivial features, open an Issue first to discuss shape and scope. chan keeps a tight feature surface; not every good idea fits. Better to align before writing the PR than after.

## Code review

We aim for quick turnarounds. Reviews focus on:

* Correctness + safety (esp. anything touching the workspace boundary).
* Test coverage proportional to the change.
* Doc updates for user-visible behavior.
* Simplicity: the smallest change that does the job.

## License

By contributing, you agree that your contributions are licensed under the Apache License, Version 2.0 (see [`LICENSE`](LICENSE)).
