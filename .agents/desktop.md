# chan-desktop contributor guide

See [desktop design](../desktop/design.md) for window, server and CLI ownership. For release or signing diagnostics go to [Apple, Authenticode and updater signing](desktop-signing.md), [updater key rotation](../desktop/updater-bridge.md) and the [release procedure](skills/release/SKILL.md).

## Dev loop

`desktop/src-tauri` belongs to the root Cargo workspace. It links chan-server, the CLI, chan-shell and chan-revtunnel. Tauri `frontendDist` points to `../src` for the static About and connecting pages. [chan-server](../crates/chan-server/src/static_assets.rs) reads `web/dist` and `web-launcher/dist` from disk per debug request and embeds them at release build time. Build both with `make web` before serving or packaging. An empty launcher can yield a missing-bundle response.

```sh
make -C desktop dev         # cargo tauri dev, also make desktop-dev
make -C desktop build       # host bundles, also make chan-desktop
make -C desktop check       # cargo check
make -C desktop lint        # clippy, all targets, warnings denied
make -C desktop test        # cargo test --all-targets
make -C desktop xwin-check  # MSVC subset via cargo-xwin
```

- [desktop/Makefile](../desktop/Makefile) prepares the web bundles for dev and build. Prepare them separately for check, lint and test. Keep pinned tauri-cli and the dmgbuild venv in `.build-tools/` outside cached `target/`. Validate tools by running them.
- macOS and Linux ship one executable without `externalBin`. Windows bundles `target/release/chan.exe` as a resource. Run `cargo build --release -p chan` before compiling desktop there. Use `make macos-chan-app` for signing, `make macos-chan-dmg` for unsigned layout, `make macos-chan-dmg-notarised` for distribution and `make windows-chan-installer` for NSIS.
- `xwin-check` needs LLVM `llvm-lib` and `clang-cl` on PATH. It checks Windows code in chan-server, chan-shell and chan-workspace for `x86_64-pc-windows-msvc`. Use native `make ci-windows` to prove desktop.
- The [root Makefile](../Makefile) sends `make linux-chan-desktop DISTRO=ubuntu` through `packaging/linux` to the [sdme driver](../packaging/sdme/build-chan-desktop.sh), directly on Linux or via Lima on macOS. CI builds natively. For a dashed version the desktop build keeps the suffix in deb and AppImage, then bundles RPM with an undashed Version and Release `0~<suffix>` sorting before GA `1`. Fedora specs put `~<suffix>` in Version.

### Package proofs without release secrets

Each desktop CI target requires its native host. Linux and macOS are the two `make pre-push` host-build paths.

- `make -C desktop ci-linux` builds and boot-smokes the AppImage. Check the extracted root and `usr/share/applications` each contain only Chan's desktop file. AppRun selects the first file. The three shared entries belong under `usr/share/chan/applications`.
- `make -C desktop ci-macos` uses `tauri.ci.macos.conf.json` for ad hoc signing (`-`), verifies the executable and signature and boot-smokes it. Use `make -C desktop dmg-layout-proof` for the unsigned app and Finder-less DMG layout.
- `make -C desktop ci-windows` builds the CLI and NSIS with `signCommand` disabled in `tauri.ci.windows.conf.json` and checks installer existence. Root `make ci-windows` owns CLI, desktop devserver and installer smokes. See [gate coverage](skills/gate/SKILL.md#platform-coverage).

## Diagnose startup

Run `CHAN_LOG=chan_desktop=debug,warn /Applications/Chan.app/Contents/MacOS/chan-desktop` for stderr logs. Finder discards them. The default filter is `warn,chan_desktop=info`. `RUST_LOG` has no effect.

- **Usage error (2).** CLI personalities bypass the GUI guard. Desktop rejects `chan-term` launch options (`-e`, `--`, `--dir`, `--hold`, `--app-id`, `--title`). A plain `chan-term` asks desktop for a terminal. A command, hold, app ID or title gets its own process. If a desktop started for a terminal finds a peer, it hands off `OpenTerminal` or requests activation on refusal.
- **No new window (0).** Even a launch by path meets the [single-instance guard](../desktop/src-tauri/src/single_instance.rs). Look for `another chan-desktop is running and came forward`, including path opens, or `holds the handoff endpoint` on refusal. An ordinary refusal allows 5 seconds for release before exiting.
- **Unresponsive or draining peer (1).** The request bound is 5 seconds, with up to 30 seconds first for a Windows holder still booting. A peer reporting shutdown gets 20 seconds to release its endpoint. A launch that acquires it continues.
- **Home refusal (1).** After the instance claim, `HomeWriterGuard` must admit the GUI before shims, config, migrations or Tauri even with the embedded server disabled. Inspect stderr for compatibility or lock errors. Never bypass the guard. [startup_notice.rs](../desktop/src-tauri/src/startup_notice.rs) can show a native failure notice when a local GUI launch has no terminal for stderr. Terminal stderr or any of `CI`, `SSH_CONNECTION`, `SSH_CLIENT` and `SSH_TTY` suppresses it.

### Isolate the endpoint and data

On Linux, macOS and FreeBSD use both a separate `CHAN_HOME` and a short owner-only 0700 `XDG_RUNTIME_DIR` for `chan-desktop.sock`. Without the latter the socket falls back to a per-uid temporary directory. See `obs_setup` in [desktop observations](../scripts/e2e/desktop-observations/lib.sh).

On Windows use a separate account. The SID (`whoami /user`) selects `\\.\pipe\chan-desktop-<SID>`. The owner-only claim is `%LOCALAPPDATA%\chan\run\desktop.lock`. PowerShell `[System.IO.Directory]::GetFiles('\\.\pipe\')` lists pipes without opening them. A lone optional `\\.\pipe\chan-desktop-<SID>.claim` marker suggests boot but another account can create a similarly named pipe without holding the claim.

## Inspect a running build

- Compare About, `chan-desktop starting` and `native_vocabulary`. [build.rs](../desktop/src-tauri/build.rs) prefers a valid `CHAN_DESKTOP_BUILD_ID` override, then `git-<12 hex>` with optional `-dirty`, then `unknown`. A malformed nonempty override fails. Missing `-dirty` cannot certify a clean tree.
- For gateway tests build desktop and the remote devserver from the same commit. The remote supplies the page and the installed desktop supplies invoke ACLs. With authorization quit the installed app or isolate the new process, launch the fresh bundle by path and verify its ID. Check for handoff and version skew before treating `Command <name> not allowed by ACL` as a capability defect.
- Workspace DevTools work in release via Cmd+Opt+I on macOS or Ctrl+Alt+I elsewhere. Inspect the separate wry launcher (`launcher_panel.rs`) via Inspect Element or Safari Develop. Its `location.origin` identifies the loopback port. Use the `?t=` value privately as `Authorization: Bearer` for `GET /api/library/windows`. Protect URLs, headers and returned tokens.
- **Stale windows.** The warning `devserver window feed disconnected` means the launcher list goes stale and remote windows cannot open until reconnect. If the initial list fails, the desktop waits for the first watch snapshot. A bad frame retains the last snapshot. An unreadable new row stays hidden and a previously readable one keeps its last record. Check release compatibility, `devserver`, `source` (list or watch frame), window ID or row index and serde error. Row warnings repeat only on reconnect.
- **Placement.** Hidden `local::*` and `lib-*::*` windows save points on hide and restore on rebuild. Inspect `WINGEO` capture, resolve and applied records on real monitors for rect, signature, scale and monitor list. Trace `capture_window_geometry`, `resolve_geometry_plan` and `apply_geometry_plan` in `serve.rs` and `to_points` and the per-signature LRU in `config.rs`.
