# In-process test servers bind their sockets in the developer's real socket directory

Status: shipped in v0.139.0: unified local runtime directory resolution and `flock`-guarded private test directories in `chan-shell::runtime_dir`, isolated `chan`/`chan-server`/desktop/mobile tests, and wrapped gate Rust test runs with `scripts/test-socket-sentinel.sh` (`0f7a5de35`, `ce13ffe32`, `94f54b78f`, `0a26f6a9d`, `d6a09b03d`, `39319bfcc`, `7783536ca`, `ae5d60e2a`, `95a0b31dd`, `8e2bc0608`, merged at `849042a44`), verified on Linux, Windows, and macOS APFS fallback; closed at [v0.139.0](../../release/release-v0.139.0.md).

## What is asked

Every test process binds and looks for control and MCP sockets only in a private directory, so a test run on a developer's machine never binds those beside, or probes, the developer's running Chan, on macOS or Linux. The desktop handoff socket (`handoff.rs`) and the devserver discovery sockets (`devserver_handoff.rs`) are also placed from the environment; whether any in-process test reaches them at the default path is not yet read.

## What exists today, by reading

- `mcp_bridge::unix_socket_dir()` (`crates/chan-server/src/mcp_bridge.rs`) reads the test process's own environment. On Linux a test inherits the session's `XDG_RUNTIME_DIR`, the real `/run/user/<uid>`, and a validated one is used as is; with none set, the macOS default and possible on Linux too, it is `/tmp/chan-control-<uid>`. Either is the directory the developer's running Chan uses. Each tenant a test builds binds a control socket there, and each workspace tenant an MCP socket, for the length of the test. That covers dozens of chan-server tests and the desktop and mobile tests that embed chan-server.
- While such a test runs, an MCP proxy whose own socket is missing or refuses tries, when it starts, the newest `chan-mcp-*` socket in each directory in turn (its own, the XDG one, the fallback), so it could attach to a test server over a temporary workspace.
- chan-server's `cfg(test)` is off when the desktop and mobile crates build it as a dependency, so a fix inside chan-server's own tests does not reach theirs.
- `crates/chan/src/control.rs` adds `/tmp/chan-control-<uid>` to the directories the CLI searches whenever it exists and validates, so a `chan` child that a test gives its own runtime directory, and that finds no match there first, still probes the developer's running devserver's sockets in it (read-only and pid-checked), as `chan`'s `serve_close` and `devserver_resilience` tests do.
- Fixed in this round, on `v0138/phone-test-socket-dir` (not yet in `main`): the re-run children of chan-server's `host_release_test_support::isolated` get a 0700 runtime directory and assert, before the case runs, that `unix_socket_dir()` is that directory. The phone lane runs every command with a private `XDG_RUNTIME_DIR`.

## To decide

- The mechanism every test process shares, for example a test-support call that sets a private 0700 runtime directory before any server is built, which the desktop and mobile tests make too.
- Whether a CLI child given its own runtime directory still searches the real fallback.

## Decided

On 2026-12-13 the owner left the shared mechanism to a proposal that works well on his Linux machine ("you can propose one that will work well on this machine"). This is that proposal, which the owner accepted the same day ("yes i accept the proposal").

Read on that machine the same day: his running Chan has `XDG_RUNTIME_DIR=/run/user/1000`, while agent sandboxes there run with it unset, so their test servers fall back to `/tmp/chan-control-1000`. That directory held 170 entries, all but one dated 2026-12-05 to 2026-12-07, the v0.138.0 round's days: 26 per-pid window sockets and 72 stable devserver sockets with their locks. Every `chan` CLI on the machine searches that directory.

- One resolver and one override. chan-shell, which already owns the control socket directory checks, resolves the process's runtime directory once: a process override if one is set, else the validated `XDG_RUNTIME_DIR`, else the fallback. The four sites that read `XDG_RUNTIME_DIR` themselves go through it: control and MCP sockets (`mcp_bridge`), the desktop handoff socket (`handoff.rs`), devserver discovery (`devserver_handoff.rs`) and the CLI's search (`control.rs`). A hidden test-support call sets the override to a private 0700 directory, `/tmp/chan-test-<pid>-<rand>` (short for `sun_path`), once per process, and removes earlier ones whose pid is dead. chan-server's own tests take it automatically through its `cfg(test)` resolution, replacing today's `TEST_SOCKET_DIR`; the desktop and mobile helpers that build a server make the call, since chan-server's `cfg(test)` does not reach them.
- The gate pins it. The gate's Rust test step runs with `XDG_RUNTIME_DIR` set to a fresh, empty 0700 sentinel and fails if any entry appears there. The override wins over both the XDG directory and the fallback, so a server that misses it binds in the sentinel whatever the developer's session holds, and so does a spawned child that inherited the environment instead of being given its own directory. The check is broken once on purpose to capture its red. The real runtime directory is never handed to a test even when one is missed.
- The CLI searches the fallback only when it has no valid XDG directory, which is where its own servers would bind. A `chan` child given a runtime directory then searches only that, with no test-only switch. The change seen outside tests: a CLI that has an XDG directory no longer finds a server started without one. On this machine that is a server started from a sandboxed agent session, which is the case this row removes.

## Acceptance

- Whatever `XDG_RUNTIME_DIR` the test process inherits, unset or the session's own, a full test run binds no socket in `/tmp/chan-control-<uid>` or the real runtime directory, and a test pins that.
- A `chan` child in a test searches only the directories its test gave it.

## Landed

Landed on `main` at `849042a44` (changes `0f7a5de35`, `ce13ffe32`, `94f54b78f`, `0a26f6a9d`, `d6a09b03d`, `39319bfcc`, `7783536ca`, `ae5d60e2a`, `95a0b31dd`, `8e2bc0608`). `chan-shell::runtime_dir` owns the single runtime directory resolver (process override, then validated `XDG_RUNTIME_DIR`, then fallback) and a hidden test-support call that binds a process-private 0700 directory under `/tmp/chan-test-<pid>-<rand>` with a process-lifetime exclusive `flock` marker so stale sweeps remove only dead, unlocked directories. `chan-server` (`mcp_bridge`, `handoff`, `devserver_handoff`) and `chan` (`control`) route through it, `chan`'s library tests isolate their search under `#[cfg(test)]`, desktop and mobile embedded test helpers call `chan_server::isolate_test_runtime_dir()`, and `chan` searches `/tmp/chan-control-<uid>` only when no valid `XDG_RUNTIME_DIR` or override is set. `scripts/test-socket-sentinel.sh` wraps the gate's Rust test runs with a backdated empty 0700 sentinel `XDG_RUNTIME_DIR` that fails on any entry or mtime movement, pinned by `make test-socket-sentinel-contract-check` and `scripts/check-build-matrix.py`. Verified on Linux with full `make pre-push` (`RC=0`, including the sentinel contract and full workspace `cargo test --all-targets` under the sentinel); macOS APFS fallback verification stays for the macOS readings document on the release candidate.

Next: closed.
