---
name: test-server
description: >-
  Spin up and tear down a local chan test server over a throwaway or
  existing workspace, including the rebuild cycle for frontend changes.
when_to_use: >-
  The user asks to "spin up a test server", "try this in the browser",
  or otherwise wants a running chan instance to verify a change.
---

# Test a local server

Use a dedicated shell with a fresh `CHAN_HOME` and short private `XDG_RUNTIME_DIR` (0700). Start on loopback with `--standalone --port 0 --no-browser`. A bare serve can choose a sole live same-user desktop or devserver even outside its terminal. A successful handoff can change the shared library and exit 0. Check `chan ps` if needed. Never probe this by handing work to a live host.

## Scratch workspace

Confirm the workspace and seed (empty, sample notes or an authorized copy) if unspecified. From the checkout, run `make web` and `cargo build -p chan`. Use the [round helpers](../../orchestration/rounds.md) for shared builds and a detached unit for a service that must survive a restart. Use a dedicated Bash shell and stop on setup failure. The example assumes the default Cargo target directory.

```bash
umask 077
scratch=$(mktemp -d /tmp/chan-test-XXXXXXXX) || exit 1
export CHAN_HOME="$scratch/home" XDG_RUNTIME_DIR="$scratch/run"
workspace="$scratch/workspace"
mkdir -m 700 "$CHAN_HOME" "$XDG_RUNTIME_DIR" "$workspace" || exit 1
cp ./target/debug/chan "$scratch/chan" || exit 1
server="$scratch/chan"
"$server" --version || exit 1
# Seed the scratch workspace here.
"$server" serve "$workspace" --standalone --port 0 --no-browser 2>"$scratch/server.log" &
pid=$!
```

Read the actual URL from private stderr and verify that the child is serving before testing. Protect the log and `?t=` bearer, which persists across restarts. Never paste it into evidence. Use a fixed free port only for a required stable URL. Standalone and devserver both default to 8787. The port does not control handoff.

If a local CLI harness cannot change argv, set **both** `CHAN_NO_DESKTOP_HANDOFF=1` and `CHAN_NO_DEVSERVER_HANDOFF=1` in the child environment. Each disables only its own handoff. Prefer the explicit flag whenever possible. Keep the private directories. The [browser harness](../../../scripts/e2e/browser-smoke/lib/server.mjs) illustrates ephemeral ports and private state but sets only the devserver opt-out.

## Existing workspace

Use `chan workspace ls` in the intended library to identify an explicitly requested path. Prefer a scratch copy. For in-place use retain isolation, substitute the approved path before launch, respect writer locks and preserve the tree and registration. A nested Git, hg or svn path can produce `chan-error: vcs-parent` (exit 70). Use `--here` only for a deliberate nested root.

## Verify and stop

- Check the binary version and provenance. Search the actual served JS for the changed handler. [Debug builds](../../../crates/chan-server/src/static_assets.rs) read `web/dist` and `web-launcher/dist` per request. Rebuild in `web/` with `npm run build` or use `make web` for launcher then workspace. Hard reload for new hashed names.
- For Rust changes or a stale binary, stop and wait, rebuild, refresh the private copy, verify `--version` and restart. Release embeds both SPAs. Rebuild the frontend first and run `cargo build --release -p chan` before copying the release binary.
- Signal only the verified live child (`kill "$pid"`), then `wait "$pid"` in its parent and check the exit status. Never use a broad process match.
- Only for a scratch registration created by this test, run `"$server" workspace forget "$workspace"` by path in the same isolated home after shutdown. [Forget](../../../crates/chan/src/close.rs) can contact a devserver despite serve opt-outs and deletes metadata and trash. Never forget a reused workspace. On refusal or retained recovery records preserve state and report it. Remove only owned scratch files after successful cleanup.
