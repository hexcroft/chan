# Agent playbook

These rules come from the [release retrospectives](../team/release/). See [orchestration](orchestration/README.md) for the control socket, pokes, surveys and provisioning, and [team/README.md](../team/README.md) for the development process.

## How a round is organized

Each lane works in its own git worktree. Keep coordination files in one shared, append-only directory inside the workspace. Use a separate gate worktree to test committed code in isolation.

## Coordination discipline

- Append to tasks and journals to preserve the audit trail. Once work starts, put new requests in new task files.
- Write the details in an append-only section. Read it back or grep for it before sending a one-line poke naming the file and heading. Long pokes can truncate or bury earlier messages. Never combine the heredoc write, poke and grep in one shell command. Truncation can silently drop the later steps.
- Use `--submit=<agent>` for the target's agent. Without it, the poke parks in the compose box. A wrong name sends the wrong chord. Check the ack for disagreement and verify the running agent, especially in [shell-spawned tabs](orchestration/README.md) where an agent started by hand has no derived chord.
- An `offline` tab or deep queue can hide a working agent. Check commits, journals and worktree changes, confirm the process with `pgrep` and inspect queue depth in `cs terminal list` before intervening. A blind restart risks context and uncommitted work. Do not resend pokes. The queue delivers the backlog together, duplicates included.
- Workers route decisions through the lead. Only the lead surveys the host with `cs terminal survey` in the host's window. Never raise a TUI survey.
- Redistribute spillover from the queue tail because the lane has started its next item. Report highlights, problems and contention, leaving details in task files.
- Follow [orchestration/rounds.md](orchestration/rounds.md) for pre-code contract review, context thresholds, handoffs, recycling and fallback reviewers. Run multi-minute gates, guest benchmarks and print-mode reviews in detached `systemd-run --user` units via `scripts/round/run-unit.sh`, bind `heavy.lock` only to a unit and verify completion from disk artifacts in case a poke is lost.
- Close subagents once you integrate their results so idle sessions do not accumulate.
- [Sanitize paths and identities](skills/archive-round/SKILL.md) before committing to the public `chan-dev` archive. Later edits leave the originals in history.

## Git and commit discipline in a shared worktree

- Stage individual paths even when working alone. Adding a directory sweeps in stray drafts, and `git add <path>` leaves other staged changes intact. Read `git diff --staged --stat` and `git diff --cached --name-only` before committing.
- Commit with explicit paths using `git commit -F msg -- <path> <path>` (flags before `--`). Even `git add ... && git commit` can include another worker's concurrent staging. Inspect `git show --stat HEAD` afterwards.
- A request to merge to main means a local merge. Push only on explicit owner request, even with standing commit clearance.
- Push in the foreground with output redirected to a file. A background hook can report green and still lose the push to SIGPIPE (exit 141). Verify the remote SHA with `git ls-remote` before tagging and confirm tag pushes with `git ls-remote --tags` even after exit 0. `--no-verify` is blocked.
- Snapshot unstaged changes with `git diff`, staged changes with `git diff --cached` and untracked paths with `git ls-files --others --exclude-standard`. Save those files separately.
- If a lane rewrites history after merge and push, merging again duplicates commits. Read main's files, use `git log --cherry-pick --right-only main...<branch>` to identify new work, cherry-pick only that and have the lane reset to `origin/main`.

## The gate and the quality bar

- Run [scoped checks](skills/gate/SKILL.md) before reporting completion. For Rust, scope `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` with `-p <crate>`. Recheck `--no-default-features` after feature gate changes. For frontend work use `make web-check`, `make web-marketing-check`, `make e2e-check`, `make shortcuts-check` and `make file-classes-check` as applicable. Desktop changes need `cd desktop && make build`. Shell or workflow changes (including packaging, scripts, hooks and `install.sh`) need both `make shell-check` and `make workflow-check` separately.
- Lanes report their verified commit SHA and scoped results. The lead owns `make pre-push` in the isolated gate worktree. Concurrent edits can cause unrelated failures in the main tree.
- The release gate builds every workspace CI ships. `gateway/` is a separate Cargo workspace, and `desktop/src-tauri` and the gateway hold construction sites for shared structs; a `crates/`-scoped check misses all of them. Grep the whole repository and build them.
- Run the command bare and capture `$?`, or set `pipefail`. Piping into `tail` can mask failure. Never suppress stderr on destructive commands.
- Prove every new check detects a real fault. Break it deliberately, capture the failure, fix it and verify success. False alarms on successful runs teach operators to ignore real failures.
- Test the harness too. Feed it a known failure and verify its verdict and exit status. A stale regex can miss a test failure, line order can misclassify production paths and a wrapper's final `echo` can hide a failed gate.
- Report a missing precondition as a failure or explicit skip. Never count it as a pass. A test that silently returns or a failed `git status --porcelain` piped to `wc -l` can fake success. Check substitutions with `if ! VAR=$(cmd 2>&1); then refuse; fi` because `exit` inside `$( )` ends only the subshell.
- [Source `scripts/round/env.sh`](orchestration/rounds.md) before builds, tests and gates. [Harvest Nix hashes](skills/release/SKILL.md) only from a clean tracked snapshot without `target/`.
- A branch dry run with `publish=false` skips the release asset verifier and `/dl` metadata generation. When changing the asset set, download the dry-run artifacts and diff their filenames against the verifier's required list. Never dispatch a dry run against a tag, which triggers publication.

## Verification discipline

- After frontend edits, rebuild the bundles with `make web`. Debug builds read them from disk, but rust-embed bakes them into release binaries. Rebuild and restart the test binary for an embedded smoke test. Grep the served bundle to rule out stale output.
- To reproduce a test failure, stop your test server, rebuild, verify provenance with `chan --version` and restart. Run a renamed binary copy and scope kills to its path. Never use a broad `pkill chan` that kills other lanes' servers.
- Static gates (svelte-check and the source scanners vitest runs) miss Svelte 5 runtime reactivity errors such as `state_unsafe_mutation`, and a mounted vitest sees one only on the path it drives. Browser-smoke any reactivity change.
- After a workaround, check what else relies on the same assumption. An mtime collision can break a write compare-and-swap and silently overwrite external edits. Moving `CARGO_TARGET_DIR` can strand a gate that reads `target/release/chan`.
- For each documented assumption, ask which test fails if the statement is false. Without one, a comment can turn a hypothesis into an apparent guarantee.
- Isolated-run counts do not certify a load-sensitive test: hundreds of consecutive isolated runs were green on known-broken code. Use [`scripts/e2e/one-cpu-test-series.sh`](../scripts/e2e/one-cpu-test-series.sh), which fails closed unless the host cgroup proves the one-CPU cap and records the parallel instrument with its red-run rate; reading the cap inside the container reports `max` and misleads. Measure a flake, never report it: "3 red / 20 on a quiet box" is a decision; "it failed once" is an anecdote.
- A frame-rate acceptance needs guards that can fire, and a renderer string is not one: "60 fps through ANGLE" is satisfied end to end by a software rasterizer. An fps acceptance carries four things or it proves nothing: a baseline arm with nothing mounted; a liveness check per arm, because the most dangerous failure presents as the best result; an identification step that refuses rather than assumes; and a renderer string the instrument printed. [`scripts/e2e/animation-fps.py`](../scripts/e2e/animation-fps.py) implements all four.
- When tools misbehave, anchor conclusions in `git status`, a SHA or a `curl` response. Read atomically and verify the hash to catch stale edit echoes.
- Terminal render glitches (focus switch, paste) are WKWebView and desktop specific and do not reproduce in Chrome automation. Ask which client first; verify desktop fixes in chan-desktop, which only the owner can hand-smoke.

## Wire, rename and cross-crate discipline

- A green cargo gate does not prove a rename is complete. serde enum tags, Tauri permission strings, JS `invoke` names and route strings are validated at runtime: audit and smoke them, and pin wire strings with `serde(rename)`. Watch ambiguous words and rename only the one you mean.
- Adding a required field to a shared type: grep all literals in both casings and run svelte-check; vitest strips types, so a scoped vitest passes with fixtures missing the field.
- A multi-file Rust signature change leaves a transient non-compiling window that blocks same-crate peers, since file ownership does not isolate the build. Make the signature change and all call sites in one burst and get `cargo check -p <crate>` green before pausing. `.ts` edits are interleave-safe.
- Cross-crate kinds (the Rust `FileClass` and indexer kind, and their TypeScript mirrors) stay in lockstep.

## Release norms

- Compatibility is bounded, not absent. A user's `~/.chan` outlives every release, so persisted state is read in its old shape and written in the new one: the registry upgrades a stock default list on open and leaves a customized one alone, the desktop migrates old config rows once at startup and ignores rows it no longer uses without writing them back, a devserver restart manifest from before ring files still restores, and a known prior systemd unit render is migrated in place. Keep the old reader until the migration has shipped, then delete it; never keep an old writer.
- chan's own processes talk across one release boundary. The CLI-to-desktop and devserver handoffs and the gateway tunnel carry a protocol number, a mismatch falls back or refuses with a message rather than decoding an unknown shape, and a wire field the previous release's peer may lack is optional with a stated meaning for its absence. That is the whole promise: no support matrix across several releases, no deprecation period, and no graceful-degrade path for third-party clients. Raise a compatibility question with the owner only when a change would strand a user's persisted state or break the previous release's peer; otherwise drop the old shape.
- Keep the full gate green and ship no known bug. The owner accepts a few small bugs as the solo user but not a lower gate. Give a final validation pass and a local desktop build before any tag.
- [Bump every version pin together](skills/release/SKILL.md). Tagging `vX.Y.Z` triggers release and self-upgrade follows the published metadata. macOS signing and notarization run only on Actions. Dry-run them via `workflow_dispatch` on a branch before tagging.

## Working as an agent inside chan

Named terminals identify themselves with `CHAN_TAB_NAME`. [MCP discovery](orchestration/mcp-discovery.md) is opt-in. Keep secrets out of journals, chat and commits. Refer to signing secrets only by name through GitHub Actions.

Never stop, restart or take over the live devserver. It holds every teammate's PTY, so even a test with a throwaway `CHAN_HOME` and port can end everyone's sessions and lose work. Run [systemd fd-store tests](../scripts/e2e/README.md) inside an sdme container.
