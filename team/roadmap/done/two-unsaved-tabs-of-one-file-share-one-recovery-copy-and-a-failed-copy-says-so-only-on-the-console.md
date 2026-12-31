# Two unsaved tabs of one file share one recovery copy, and a failed copy says so only on the console

Status: shipped in v0.140.0; closed at [v0.140.0](../../release/release-v0.140.0.md). Prior status: built on `main` (per-tab format-2 copies, Web Locks liveness and bfcache recovery, copy-failure reporting, quota-safe pruning, and legacy format-1 banner compatibility merged at `b930e0c6b`; replica-backed format-2 copies, two-pass install claiming, per-load allocator rotation, wake-time lock verification, duplicate-publication spent records, and missing-file copy retention merged at `8717d02e6`; default-on replica activation follows with [a classic save that lands after a tab's first attach doubles its edit](a-classic-save-that-lands-after-a-tabs-first-attach-doubles-its-edit.md)). Accepted for v0.139.0 on 2026-12-06 with the harmonised editing design, which the owner set as the plan that day ("let's carry on from this session and start building what fable has suggested"). Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is there now

In the v0.138.0 text-safety candidate, a tab's recovery copy is keyed by its workspace's root and its path (`web/packages/workspace-app/src/state/editorBuffer.ts:bufferKey`), so two unsaved tabs of one file, in one window or two, share one copy, the last writer's. A copy holds the text alone. A write that fails, after a prune and one retry, is reported only on the console (`writeEditorBuffer`), so a tab that could not keep its copy says nothing, and a close offers to keep what was not stored. The landed liveness rule keeps a live window's copy from other windows ([a clean tab in another window can clear or offer a live recovery copy](a-clean-tab-in-another-window-can-clear-or-offer-a-live-recovery-copy.md)). v0.138.0 ships the shared copy and the silent failure as known defects.

It answers these parity cases: the devserver is upgraded and the page reloads, which shows a recovery banner today and should resume from the claimed copy (with the lineage item); and closing or quitting with unsent text, whose question can only offer to keep a copy that was stored.

## Desired contract

A recovery copy belongs to one replica, holds what that replica needs to resume, and says when it cannot be kept.

- **A copy per replica.** A copy is keyed by the replica's client id, with an index by path beside it, and holds the lineage, the synced text, the queue as change sets with their sequence numbers, and the next unused number; the text is derived from them. A copy that does not fit is stored as the text alone, with no base; one that does not fit even so is not stored, and the replica says so on the tab's state line and to the close question.
- **One holder per id.** Each replica holds a Web Lock named for its client id while its tab lives. A tab that loads a path claims the newest copy of that path whose lock is free (`ifAvailable`), rebuilds its replica from it, keeping updates that mapped to nothing, and attaches under that id; a tab that does not get the claim keeps its own id. At every wake a replica checks that it still holds its lock; one that does not (a page thawed after another claimed its copy) takes a new client id and settles as a reset with an unknown outcome, since two holders of one id would each confirm the other's update.
- **Without Web Locks.** A page with no Web Locks (a plain-HTTP origin) never resumes from a copy: it offers the copy as today's banner does, and Restore applies the copy's text as "Keep my edits" does. Copies no tab claimed are offered the same way.
- **Space.** A size prune never removes a copy that holds unconfirmed updates, and a write that fails for space is shown on the tab.
- **Older copies.** Today's copies (the text alone, one per path) are read and offered by today's banner, and never written again.

## Implementation boundaries

- The page. It stores and restores through the replica module of [a tab's unconfirmed edits live in an editor mount and are rebuilt from text](a-tabs-unconfirmed-edits-live-in-an-editor-mount-and-are-rebuilt-from-text.md), and keeps the landed liveness rule.
- Measured first: whether a copy written just before a kill survives it in each shell (WKWebView, WebKitGTK, WebView2 and the phones' WebViews), and whether a frozen or cached page keeps its Web Locks; the wake check exists for a shell where it does not.

## Acceptance

1. Two unsaved tabs of one file through a crash each resume their own edits.
2. Two windows racing to claim one copy: one claims it, the other keeps its own id, and neither confirms the other's update.
3. A page that lost its lock while frozen takes a new id at its wake and asks rather than resume.
4. A page with no Web Locks offers the copy and resumes nothing.
5. A full store keeps every copy with unconfirmed updates and shows the failed write on the tab.
6. Each rule has a test shown red with the rule removed.

## Built

- Per-tab recovery copies merged at `b930e0c6b`: format-2 recovery copies, Web Locks liveness checks, visible copy-failure reporting, quota-safe pruning that preserves unconfirmed copies, and read-only legacy format-1 banner compatibility (`editorBuffer.ts`, `editorLiveness.ts`, `recoveryCopies.svelte.ts`, `recoveryOffers.svelte.ts`).
- Replica-backed recovery merged at `8717d02e6`: per-replica format-2 serialization (`kind:"replica"` with lineage, synced text, queued changes, and next sequence) with quota fallback to protected text copies, per-load allocator rotation, two-pass install claiming before attach, inherited-run ownership and `chan:recovery-spent:<id>` duplicate-publication fences, wake-time lock verification including WKWebView bfcache revocation (`ifAvailable` lock probes), plain-HTTP banner-only fallback, missing-file `Save here` and `Close` copy retention with live-owner `ownIds` scoping for same-window recovery, and cross-window move drain guards. Verified with shell kill-survival and Web Locks measurements (WebKitGTK, WebView2, Android WebView, and macOS WKWebView), red-at-base and green-at-tip regression suites, isolated production mutation checks, `make web-check` (`19,152` workspace-app tests, `0` svelte-check errors or warnings), and `make e2e-check`.
