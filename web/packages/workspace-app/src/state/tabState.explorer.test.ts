// @vitest-environment jsdom
//
// A schedule explorer for one document tab's text and base.
//
// The page keeps a tab's text and the base that text descends from, and more than one channel writes them: the editor, the answers of the files and resolve routes, and the watcher's frames. This file drives the real editor component and the real tab state through bounded interleavings of those channels, in Hybrid Nav and out of it, against a model of chan-server that judges as chan-server does, and checks after every step that:
//
//   kept       no text the person typed is gone without a question the
//              person answered or a kept copy: it is in the tab, in a file,
//              or in the server's document at the tab's path;
//   overwrite  no write of the page's lands over text another writer put in the file, or brings back text another writer removed, with no question;
//   doubled    no text is in the server's document or the file twice by the
//              page's hand;
//   saved      a tab that reads saved, once every channel has gone quiet,
//              shows text the file has held, and its file is there;
//   avail      a tab missing its file, once every channel has gone quiet, can write its text by Save here;
//   missing    a tab says its file is gone only at a path that has been
//              without a file since the tab took it, and never comes to say
//              so of a file that a move the page asked for took, while that
//              move is on its way.
//
// The model server delivers nothing by itself. Its HTTP answers and its watcher frames each wait in a queue of their own, and a schedule says which queue moves next, so an HTTP answer and the watcher's frame of the same change arrive in either order. A request reaches the server and is judged at once, or the schedule holds it: late on the wire, so it reaches the server and is judged after the writes that came between, or stalled at the server, which has it from the moment it was sent and judges it later. The two differ only for a move, whose first step a stalled request has taken when it is sent. The page can also give up on a resolution's or a move's request, as the transport does at its deadline, while the server still takes it.
//
// A schedule is a list of event names (`EVENTS`). An event that cannot
// happen in the state it meets is skipped, so every list is a schedule and a
// failing one is minimised by dropping events.
//
// Every run replays the named schedules (`SCHEDULES`). The random walks and
// the guided search, which find new ones, run only in vitest's `explore` mode
// (`EXPLORE`, at the end of the file).
//
// The events: the person types at the document's end, above its last line and inside it, switches between the source and the rendered editor, which mounts the editor again, opens the file a second time beside the tab, moves the tab to another pane, saves, reloads, answers each question each way, enters Hybrid Nav, splits and swaps panes in its draft and leaves it by Escape and by Enter, renames the file, closes the tab and moves it to another window; a layout from another window arrives; the person types in a second tab of the file; the server judges a request it held, flushes, drops a clean session and takes back a file a session had let go; an HTTP answer and a watcher frame are each delivered; the page gives up on a request; time passes; and other writers act: a peer's line, a peer's edit inside a line, another program's edit, its revert to an earlier text, its removal of the file and its recreation.
//
// The model: one document of lines, where the person appends a line, puts one above the last or adds to the last, a peer and another program prepend one, and a peer puts text inside the last line. Text a peer puts inside a line the person typed takes that line's own text apart, so a write of the page's that puts the line back as it was undoes the peer's edit, and the overwrite rule says so. One session object per path with its version, its file time, its disk conflict and its removed state; the files route's preconditions in chan-server's order (create only, the base text, the object and version, the file time), a write that names nothing of the file creating only, its 409 and 428 bodies, the resolve route, which takes its side only over the object and version a request names, the delete that asks for an empty file, and the move in its two steps: it writes the source's session, refuses while it cannot, and marks that session as leaving; then it renames, and the session lets its file go before the move is answered, or, where the rename fails, is as it was.
//
// Outside the model: a tab the page syncs live with the server's document (the model's reads name no editable size, so every tab saves over the files route), a peer that stays in the document (the model's peer leaves at once, and its leaving writes its edit to the file), a server of another release but for its move, which one event makes and only a named schedule asks for, a session that holds no file time, a write error, a write that is still on its way when its request fails, a read that gets no answer, a folder's move, drawings, drafts and their promotion, a recovery copy offered on a later page, whitespace as text, a dirty session's clean merge of another program's write (the model always holds the conflict), and the close of a session that holds text it cannot write, which chan-server keeps in the session's record and builds the session from again (the model closes no session in conflict with the disk).

import { EditorView } from "@codemirror/view";
import { mount, tick, unmount } from "svelte";
import { afterAll, afterEach, beforeAll, describe, expect, test, vi } from "vitest";

import Harness from "../__tests__/TabStatePaneHarness.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { installRecovery, recoveryKeys, storedCopies } from "../__tests__/recoveryStorage";
import type { WorkspaceInfo } from "../api/types";
import { workspace } from "./workspace.svelte";
import {
  activeLayout, allPaneTabs, cancelMissingFileCheck, cancelPaneMode, clearMovedTabMissing, clearRecentlyClosedTabsForTest, forgetFileChecksForTests,
  closeFileTabAfterMove, closeTab, commitPaneMode, conflictDialog, dismissConflict, enterPaneMode, flagExternalChange, forceReloadFromDisk, isDirty,
  isDocSavePaused, layout, moveTab, openInPane, overwriteConflictedTab, overwriteDiskConflict, ownMoveIsOut, paneMode, paneModeSplit,
  paneModeSwapWith, reconcileLayout,
  rekeyTabsForRename, reloadChangedOnDisk, reloadConflictedTab, saveMissingTabHere, saveTab, scheduleMissingFileCheck, setMode, splitPane,
  tabsForPath, type FileTab, type LeafNode,
} from "./tabs.svelte";

class TestResizeObserver { observe() {} unobserve() {} disconnect() {} }
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Object.defineProperty(window, "matchMedia", { configurable: true, value: (query: string) => ({ matches: false, media: query,
  onchange: null, addEventListener() {}, removeEventListener() {}, addListener() {}, removeListener() {}, dispatchEvent() { return false; } }) });

const INITIAL = "hello";
const PATH_A = "notes/a.md";
const PATH_B = "notes/b.md";
const PANE = "pane-test";

type Violation = { rule: "kept" | "overwrite" | "doubled" | "saved" | "avail" | "missing" | "threw"; detail: string };

const ns = (n: number) => `${n}000000000`;
const lf = (s: string) => s.replace(/\r\n?/g, "\n");
const tokensOf = (s: string | null | undefined): string[] => (s ?? "").match(/\[[A-Z]\d+\]/g) ?? [];

// ---- the model server -------------------------------------------------------

/// One document session object of the server.
class Sess {
  readonly epoch: string;
  version = 0;
  /// Holds text the file lacks.
  dirty = false;
  /// The disk holds another writer's bytes the session did not merge.
  conflicted = false;
  /// The disk's time the conflict retains, or null for a removal.
  diskToken: string | null = null;
  /// The name of the disk side the conflict retains, which moves with that
  /// side's bytes or its time (`sideName`).
  diskSide: string | null = null;
  /// The file went and the session let go of it; it keeps its text.
  removed = false;
  /// A move wrote this session and marked it: until that move's rename has ended no peer edits it, a read is answered from the file, and the reconciler waits for it.
  leaving = false;
  constructor(readonly path: string, public text: string, public token: string | null) {
    this.epoch = `object-${(w.objects += 1)}`;
  }
}

/// Everything one schedule runs in: the server's files and sessions, the two queues, and what the checks remember.
class World {
  clock = 1;
  objects = 0;
  files = new Map<string, { text: string; mtime: number }>([[PATH_A, { text: INITIAL, mtime: 1 }]]);
  /// The text each path's file last held, kept past its removal.
  lastText = new Map<string, string>();
  /// The texts the file held, oldest first, for a revert to take.
  history: string[] = [INITIAL];
  sessions = new Map<string, Sess>();
  /// The requests the page has sent and not heard the answer to. The server
  /// judges one when it has it whole, and the answer waits to be delivered.
  http: Request[] = [];
  /// How the next request the page sends is held: late on the wire, so the
  /// server has it only at a later step (`srvHttp`), or stalled at the
  /// server, which has it at once and judges it at a later step.
  slow: false | "late" | "stalled" = false;
  watch: { kind: "Modified" | "Created" | "Removed"; path: string }[] = [];
  counts = { T: 0, P: 0, X: 0 };
  /// What the person typed, and of it: what a file has held, and what the
  /// person gave up by an answer.
  typed: string[] = [];
  landed = new Set<string>();
  released = new Set<string>();
  /// What another writer last did with a piece of text, and the pieces a
  /// question the person answered was about.
  ext = new Map<string, Map<string, "added" | "removed">>();
  decided = new Set<string>();
  /// What the person typed that the page has been told the server took: it
  /// has been in the tab's saved text.
  told = new Set<string>();
  /// The schedule used an editor Hybrid Nav hides: text entered into it, or
  /// its banner's Reload pressed. The mode takes every key and hides the
  /// editors, so only input that passes both (an input method, a paste from
  /// a menu, dictation) reaches one.
  hiddenUi = false;
  /// The event being asked about is one the walks leave out, which a replay
  /// lets through (`replay`).
  unheld = false;
  /// The paths a move the page asked for is taking away, each with the
  /// number of such moves: from the request until the page has followed its
  /// answer, or heard that it was refused, failed or got no answer. And of
  /// those, the paths whose file such a move has renamed away.
  moves = new Map<string, number>();
  took = new Set<string>();
  /// The path each tab is at, whether that path has been without a file
  /// since the tab took it, and whether the tab said its file was gone at the
  /// last step.
  at = new Map<string, { path: string; without: boolean; missing: boolean }>();
  violation: Violation | null = null;
  /// The schedule has ended, and the page was told of every move still out.
  over = false;
  constructor(readonly tabId: string) {}
}

/// A request the page sent: what the server does with it, a step at a time,
/// and the answer's way back. `moving` is a move's source and destination
/// once the move has written and marked its session, until it has renamed.
type Request = { label: string; judged: boolean; delivered: boolean; abandoned: boolean; judge: () => void; deliver: () => void;
  abandon: () => void; moving: { from: string; to: string } | null };

/// What a request's step answers when the server has more to do before it
/// can answer (`held`).
const MORE = Symbol("more");

let w: World;
let runs = 0;

function violate(rule: Violation["rule"], detail: string): void {
  w.violation ??= { rule, detail };
}

/// Another writer changed `path`'s text from `before` to `after`.
function noteExternal(path: string, before: string, after: string): void {
  const had = new Set(tokensOf(before));
  const has = new Set(tokensOf(after));
  const did = w.ext.get(path) ?? new Map<string, "added" | "removed">();
  w.ext.set(path, did);
  for (const x of has) if (!had.has(x)) did.set(x, "added");
  for (const x of had) if (!has.has(x)) did.set(x, "removed");
}

/// A write of the page's turned `path`'s text from `before` into `after`,
/// with no question answered for it: it must not undo what another writer
/// did there. A write that creates a file where none is undoes nothing: the
/// tab then holds the only copy of its text.
///
/// One case is not this rule's: text of the person's that the page was never told had landed. Where another writer took such text out, the page cannot tell a write of its own that landed unheard from one that never arrived, so a write that holds the text again is not counted as bringing it back.
function guard(path: string, before: string | null, after: string | null, how: string): void {
  if (before === null) return;
  const had = new Set(tokensOf(before));
  const has = new Set(tokensOf(after));
  for (const [x, did] of w.ext.get(path) ?? []) {
    if (w.decided.has(x)) continue;
    if (did === "removed" && w.typed.includes(x) && !w.told.has(x)) continue;
    if (did === "removed" && !had.has(x) && has.has(x)) {
      violate("overwrite", `${how} brought back ${x}, which another writer removed: ${JSON.stringify(before)} -> ${JSON.stringify(after)}`);
    }
    if (did === "added" && had.has(x) && !has.has(x)) {
      violate("overwrite", `${how} removed ${x}, which another writer put there: ${JSON.stringify(before)} -> ${JSON.stringify(after)}`);
    }
  }
}

function setFile(path: string, text: string): string {
  w.clock += 1;
  w.files.set(path, { text, mtime: w.clock });
  w.lastText.set(path, text);
  for (const x of tokensOf(text)) w.landed.add(x);
  if (w.history.at(-1) !== text) w.history.push(text);
  return ns(w.clock);
}

/// The session takes a text it learned whole (a file another program wrote, a write over the files route) as its next version.
function takeText(s: Sess, to: string): void {
  s.version += 1;
  s.text = to;
}

/// The flusher's write: the session's text into the file. A session in disk conflict writes nothing.
function flush(s: Sess): void {
  if (!s.dirty || s.conflicted) return;
  s.token = setFile(s.path, s.text);
  s.dirty = false;
  s.removed = false;
}

function liveSession(path: string): Sess | undefined {
  const s = w.sessions.get(path);
  return s && !s.removed && !s.leaving ? s : undefined;
}

/// A move that has written its session and not renamed yet holds the locks of
/// its two paths, so what asks for one of them waits for the rename: the
/// model lets the move finish first.
function settleMovesAt(path: string): void {
  for (const request of [...w.http]) {
    if (!request.judged && request.moving !== null && (request.moving.from === path || request.moving.to === path)) request.judge();
  }
}

/// The name chan-server gives the disk side `path`'s file is now: it moves
/// with the file's bytes or its time, and a gone file has one of its own.
function sideName(path: string): string {
  const file = w.files.get(path);
  return file ? `${file.mtime}:${lf(file.text)}` : "gone";
}

/// The reconciler meets a change another program made to `path`'s file. A clean session takes the file's text as its next version, or lets the file go; one that holds unwritten text holds the conflict. A conflict takes in each change of its file, with the side's time and name. A session that let its file go is reconciled later (`reconcileRemoved`).
function reconcile(path: string): void {
  const s = w.sessions.get(path);
  if (!s || s.removed || s.leaving) return;
  const file = w.files.get(path);
  if (!file) {
    if (s.dirty || s.conflicted) {
      s.conflicted = true;
      s.diskToken = null;
      s.diskSide = sideName(path);
    } else {
      s.removed = true;
      s.token = null;
    }
    return;
  }
  if (s.conflicted) {
    s.diskToken = ns(file.mtime);
    s.diskSide = sideName(path);
    return;
  }
  if (s.dirty && lf(file.text) !== s.text) {
    s.conflicted = true;
    s.diskToken = ns(file.mtime);
    s.diskSide = sideName(path);
    return;
  }
  if (lf(file.text) !== s.text) takeText(s, lf(file.text));
  s.token = ns(file.mtime);
  s.dirty = false;
}

/// The reconciler meets a file at the path of a session that had let its
/// file go.
function reconcileRemoved(s: Sess): void {
  const file = w.files.get(s.path)!;
  if (lf(file.text) !== s.text) takeText(s, lf(file.text));
  s.removed = false;
  s.dirty = false;
  s.token = ns(file.mtime);
}

function refusal(status: 409 | 428, s: Sess | undefined, file: { mtime: number } | undefined): ApiError {
  const token = s ? (s.conflicted ? s.diskToken : s.token) : file ? ns(file.mtime) : null;
  return new ApiError(status, status === 409 ? "file changed on disk since it was read" : "a changed write must echo the authority version it last read", {
    code: "write_conflict",
    current_mtime: token === null ? null : Number(token) / 1e9,
    ...(token === null ? {} : { current_mtime_ns: token }),
    ...(s ? { current_authority_version: s.version, current_authority_epoch: s.epoch } : {}),
    disk_conflicted: s?.conflicted ?? false,
    // A session that refuses the write because it holds a conflict names
    // the disk side that conflict holds.
    ...(s?.conflicted ? { conflict_disk_mtime_ns: s.diskToken, conflict_disk_side: s.diskSide } : {}),
  });
}

/// PUT /api/fs: a session that has not let its file go takes the write, and
/// the route writes the file itself otherwise. Each judges in chan-server's
/// order (`check_write_preconditions_based`, `judge_changed_write`).
function put(path: string, content: string, mtimeNs: string | null, mtime: number | null, version: number | null,
    loaded: string | null, epoch: string | null, ifAbsent: boolean) {
  settleMovesAt(path);
  const s = liveSession(path);
  const timeDiffers = (token: string | null) => mtimeNs !== null ? mtimeNs !== token
    : mtime !== null ? token === null || Math.floor(Number(token) / 1e9) !== mtime : false;
  if (s) {
    if (s.conflicted) throw refusal(409, s, undefined);
    if (content !== s.text) {
      if (ifAbsent) throw refusal(409, s, undefined);
      if (loaded !== null) {
        if (version === null) throw refusal(428, s, undefined);
        if (lf(loaded) !== s.text) throw refusal(409, s, undefined);
      } else {
        if (epoch !== null && epoch !== s.epoch) throw refusal(409, s, undefined);
        if (version === null) throw refusal(428, s, undefined);
        if (version !== s.version) throw refusal(409, s, undefined);
        const versionDecides = s.token === null && epoch === s.epoch;
        if (mtimeNs === null && mtime === null && !versionDecides) throw refusal(428, s, undefined);
        if (timeDiffers(s.token)) throw refusal(409, s, undefined);
      }
      guard(path, s.text, content, "a write over the files route");
      takeText(s, content);
      s.dirty = true;
    }
    flush(s);
    return { mtime: s.token === null ? null : Number(s.token) / 1e9, ...(s.token === null ? {} : { mtime_ns: s.token }),
      authority_version: s.version, authority_epoch: s.epoch, disk_conflicted: false };
  }
  const file = w.files.get(path);
  if (!file || content !== file.text) {
    // Create only, as chan-server judges it with no session
    // (`creates_only_without_a_session`): a write asked to create only, and
    // one that names a session's version or object but no file time and no
    // base text, which says nothing of the file it would replace. A write
    // that names nothing at all overwrites.
    const createsOnly = ifAbsent || ((version !== null || epoch !== null) && mtimeNs === null && mtime === null && loaded === null);
    if (createsOnly && file) throw refusal(409, undefined, file);
    if (loaded !== null) {
      if (!file || lf(file.text) !== lf(loaded)) throw refusal(409, undefined, file);
    } else if (timeDiffers(file ? ns(file.mtime) : null)) {
      throw refusal(409, undefined, file);
    }
    guard(path, file?.text ?? null, content, "a write over the files route");
    setFile(path, content);
  }
  const now = w.files.get(path)!;
  return { mtime: now.mtime, mtime_ns: ns(now.mtime), authority_version: null, disk_conflicted: false };
}

/// GET /api/fs: a session that has not let its file go answers with its own
/// text, and the route reads the file otherwise.
function get(path: string) {
  const s = liveSession(path);
  if (s) {
    return { path, content: s.text, mtime: s.token === null ? null : Number(s.token) / 1e9,
      ...(s.token === null ? {} : { mtime_ns: s.token }), authority_version: s.version, authority_epoch: s.epoch,
      disk_conflicted: s.conflicted, ...(s.conflicted ? { conflict_disk_mtime_ns: s.diskToken, conflict_disk_side: s.diskSide } : {}),
      writable: true };
  }
  const file = w.files.get(path);
  if (!file) throw new ApiError(404, `not found: ${path}`);
  return { path, content: file.text, mtime: file.mtime, mtime_ns: ns(file.mtime), authority_version: null,
    disk_conflicted: false, writable: true };
}

/// The object and version a resolution names, as the page showed them, and
/// an Overwrite's disk side by its name.
type Over = { version: number | null; epoch: string | null; diskSide?: string };

/// POST /api/session-conflicts/resolve. A resolution that names another object than the session's, or a version the session has moved from, takes nothing (409 `stale_resolution`); one that names neither is judged without them. An Overwrite that names a disk side other than the one the session's conflict holds, or where it holds none, takes nothing alike; one that names none is not judged by it.
function resolve(path: string, action: "reload" | "overwrite", over: Over | null) {
  settleMovesAt(path);
  const s = w.sessions.get(path);
  if (!s) throw new ApiError(404, "path has no live document or scene session");
  if (over !== null && ((over.epoch !== null && over.epoch !== s.epoch) || (over.version !== null && over.version !== s.version))) {
    const error = "the document changed since this choice was asked; nothing was resolved";
    throw new ApiError(409, error, { error, code: "stale_resolution" });
  }
  const file = w.files.get(path);
  if (action === "reload") {
    s.conflicted = false;
    s.dirty = false;
    if (!file) {
      s.removed = true;
      s.token = null;
      throw new ApiError(404, `not found: ${path}`);
    }
    s.removed = false;
    s.token = ns(file.mtime);
    if (lf(file.text) !== s.text) takeText(s, lf(file.text));
    return get(path);
  }
  if (over?.diskSide !== undefined && (!s.conflicted || over.diskSide !== s.diskSide)) {
    const error = "the document changed since this choice was asked; nothing was resolved";
    throw new ApiError(409, error, { error, code: "stale_resolution" });
  }
  if (!s.conflicted) throw new ApiError(409, "document session conflict could not be resolved");
  s.conflicted = false;
  s.dirty = true;
  flush(s);
  return get(path);
}

/// DELETE /api/fs. With `if_empty` the route removes only a file of size 0
/// that no session holds text for.
function remove(path: string, ifEmpty: boolean): void {
  settleMovesAt(path);
  const s = liveSession(path);
  const file = w.files.get(path);
  if (ifEmpty) {
    if (s && s.text !== "") throw new ApiError(409, "the file is not empty, so it was kept", { code: "file_not_empty" });
    if (!file) throw new ApiError(404, `not found: ${path}`);
    if (file.text !== "") throw new ApiError(409, "the file is not empty, so it was kept", { code: "file_not_empty" });
  } else if (!file) {
    throw new ApiError(404, `not found: ${path}`);
  }
  guard(path, file.text, null, "a delete");
  w.files.delete(path);
  reconcile(path);
}

/// POST /api/fs/move, its first step: chan-server writes the session at the source, and refuses the move while that session still holds text it cannot write (a conflict with the disk), before it looks at either path: nothing moves then, and the refusal names the source. A session it wrote is marked as leaving. Answers that session.
function moveBegins(from: string, to: string): Sess | null {
  settleMovesAt(from);
  settleMovesAt(to);
  const held = liveSession(from);
  if (!held) return null;
  flush(held);
  if (held.dirty || held.conflicted) {
    const error = `nothing was moved: ${from} holds edits not yet written to its file; move again once they are saved or its conflict is resolved`;
    throw new ApiError(409, error, { error, code: "unwritten_edits", paths: [from] });
  }
  held.leaving = true;
  return held;
}

/// The move's second step, the rename. Done, the session the move marked lets its file go, before the move is answered. A rename that fails (no file at the source any more, one at the destination) leaves that session as it was, and the reconciler then meets whatever another program did to the file meanwhile.
function moveEnds(from: string, to: string, marked: Sess | null): void {
  const fails = !w.files.has(from) ? new ApiError(404, `not found: ${from}`)
    : w.files.has(to) ? new ApiError(409, `destination exists: ${to}`) : null;
  if (marked) marked.leaving = false;
  if (fails) {
    reconcile(from);
    throw fails;
  }
  const file = w.files.get(from)!;
  w.files.delete(from);
  w.files.set(to, file);
  w.lastText.set(to, file.text);
  // What other writers did to the file goes where the file goes.
  const did = w.ext.get(from);
  w.ext.delete(from);
  if (did) w.ext.set(to, did);
  if (marked) {
    marked.removed = true;
    marked.token = null;
  } else {
    reconcile(from);
  }
  // The watcher's word of the rename, for the path the file left.
  w.watch.push({ kind: "Removed", path: from });
  if (leaving(from)) w.took.add(from);
  // A session that held a conflict over the destination's missing file
  // holds it over the file that arrived.
  if (w.sessions.get(to)?.conflicted) reconcile(to);
}

/// A move as a request's steps (`held`): both at once, or, for a request that is held, the rename at a later step, so another program's write can come between the two.
function moving(from: string, to: string): (splits: boolean, request: Request) => void | typeof MORE {
  let marked: Sess | null | undefined;
  return (splits, request) => {
    if (marked === undefined) {
      marked = moveBegins(from, to);
      if (splits) {
        request.moving = { from, to };
        return MORE;
      }
    }
    request.moving = null;
    moveEnds(from, to, marked);
  };
}

/// The move a server of the previous release makes: it touches no session,
/// so the file goes without text its session holds unwritten, and the
/// reconciler meets the vacated path as a removal.
function moveUnwritten(from: string, to: string): void {
  if (!w.files.has(from)) throw new ApiError(404, `not found: ${from}`);
  if (w.files.has(to)) throw new ApiError(409, `destination exists: ${to}`);
  moveEnds(from, to, null);
}

/// A request the page sent, and the server's steps with it. One that is not held reaches the server and is judged at once. One late on the wire reaches the server only at a later step (`srvHttp`), after whatever other writers' changes came between, and is judged then. One stalled at the server reached it when it was sent and is judged at a later step; a move so stalled has taken its first step. A step that answers `MORE` leaves the request for another. The answer then waits to be delivered, unless the page gave up on the request first, as the transport does at its deadline: the server takes the request all the same, and its answer reaches nobody.
function held<T>(label: string, step: (splits: boolean, request: Request) => T | typeof MORE,
    opts: { signal?: AbortSignal; early?: boolean } = {}): Promise<T> {
  const how = w.slow;
  w.slow = false;
  let outcome: { ok: true; value: T } | { ok: false; error: unknown } | undefined;
  return new Promise<T>((resolveAnswer, reject) => {
    const request: Request = { label, judged: false, delivered: false, abandoned: false, moving: null, judge: () => {
      if (request.judged) return;
      try {
        const value = step(how !== false, request);
        if (value === MORE) return;
        outcome = { ok: true, value: value as T };
      } catch (error) {
        outcome = { ok: false, error };
      }
      request.judged = true;
    }, deliver: () => {
      while (!request.judged) request.judge();
      request.delivered = true;
      if (request.abandoned) return;
      if (opts.signal?.aborted) reject(new DOMException("The operation was aborted.", "AbortError"));
      else if (outcome!.ok) resolveAnswer(outcome!.value);
      else reject(outcome!.error);
    }, abandon: () => {
      request.abandoned = true;
      const [method] = label.split(" ");
      // A mutation's deadline says the change may have been made; a Reload's,
      // which only reads the disk, is a plain timeout.
      reject(method === "RELOAD"
        ? new ApiError(0, `request timed out after 10000 ms: ${label}`)
        : new UncertainOutcomeError(method!, label, 10_000));
    } };
    if (how === false || (how === "stalled" && opts.early === true)) request.judge();
    w.http.push(request);
  });
}

/// The first request the server has not judged, and the first answer ready
/// to be delivered. Answers come back in no order of their own.
const arriving = () => w.http.find((h) => !h.judged);
function deliverHttp(): void {
  const at = w.http.findIndex((h) => h.judged);
  w.http.splice(at, 1)[0]!.deliver();
}
/// The first request the page still waits on that the transport gives up on
/// at its deadline: a resolution's or a move's. A write has no deadline, and
/// a read that gets no answer is outside the model.
const awaited = () => w.http.find((h) => !h.abandoned && !h.delivered && /^(RELOAD|OVERWRITE|MOVE) /.test(h.label));

// ---- the page ---------------------------------------------------------------

let app: Record<string, unknown> | null = null;
let target: HTMLElement | null = null;
/// The recovery copies, installed for each schedule as the app installs them.
let stopRecovery: () => void = () => {};

const live = (): FileTab | undefined => readTab(w.tabId);
/// The panes of a layout, and the file tabs each holds.
const leaves = (of: { nodes: Record<string, { kind: string }> }): LeafNode[] =>
  Object.values(of.nodes).filter((node): node is LeafNode => node.kind === "leaf");
/// Every file tab the layout holds: the tab under test, and a sibling on its
/// path once one is open.
const fileTabs = (): FileTab[] => leaves(layout).flatMap((pane) => allPaneTabs(pane).filter((t): t is FileTab => t.kind === "file"));
/// The pane of a layout that holds the tab under test.
const paneOf = (of: { nodes: Record<string, { kind: string }> } = layout): string | undefined =>
  leaves(of).find((pane) => allPaneTabs(pane).some((t) => t.id === w.tabId))?.id;
/// The second tab of the file, once one is open, and its editor.
const sibling = (): FileTab | undefined => fileTabs().find((t) => t.id !== w.tabId);
function last<T>(items: readonly T[], test: (item: T) => boolean): T | undefined {
  for (let i = items.length - 1; i >= 0; i -= 1) if (test(items[i]!)) return items[i];
  return undefined;
}
function viewOf(tabId: string): EditorView | null {
  const content = target?.querySelector<HTMLElement>(`[data-tab="${tabId}"] .cm-content`);
  return content ? EditorView.findFromDOM(content) : null;
}
const view = (): EditorView | null => viewOf(w.tabId);
/// The server-side path of the document: where its file is, or last was.
const docPath = (): string => live()?.path ?? (w.files.has(PATH_B) ? PATH_B : PATH_A);

async function settle(turns = 3): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await vi.advanceTimersByTimeAsync(0);
  }
}

/// Every piece of text a tab holds, in its editor and in the tab: the tab
/// under test's, and a sibling's on the same file.
function tabTokens(): Set<string> {
  return new Set(fileTabs().flatMap((t) => [...tokensOf(viewOf(t.id)?.state.doc.toString()), ...tokensOf(t.content)]));
}
/// The person gave up the tab's text by an answer: they chose the server's
/// text or the file's. That licenses no later write of the text given up.
function released(): void {
  for (const x of tabTokens()) w.released.add(x);
}
/// The person chose to write the tab's text, or the server's, over the
/// other texts in play, by an answer to a question about them.
function decided(): void {
  for (const x of tabTokens()) w.decided.add(x);
  for (const s of w.sessions.values()) for (const x of tokensOf(s.text)) w.decided.add(x);
  for (const f of w.files.values()) for (const x of tokensOf(f.text)) w.decided.add(x);
  for (const text of w.lastText.values()) for (const x of tokensOf(text)) w.decided.add(x);
}

function deliverWatch(): void {
  const note = w.watch.shift()!;
  // The page drops the watcher's frames for a path it is moving, as the file
  // browser does until its move has ended.
  if (leaving(note.path)) return;
  for (const { tabId } of tabsForPath(note.path)) {
    if (note.kind === "Removed") {
      scheduleMissingFileCheck(tabId, note.path);
      continue;
    }
    cancelMissingFileCheck(tabId);
    flagExternalChange(tabId);
  }
}

const quiet = (p: Promise<unknown>): void => { p.catch(() => {}); };

/// What the page does at a move's answer, as the file browser's move does:
/// its tabs follow the file, and a word that the file went, heard from the
/// path it left before the answer came, ends there.
function followMove(from: string, to: string): void {
  rekeyTabsForRename(from, to);
  for (const { tabId } of tabsForPath(to)) clearMovedTabMissing(tabId);
}

/// A move the page asks for, as the file browser makes one: the source is
/// leaving by the page's own move from the request until its tabs have
/// followed the answer, or its refusal or failure is heard, and the page's
/// state is told so at both ends.
function ownMove(from: string, to: string, request: Promise<unknown>): void {
  const world = w;
  world.moves.set(from, (world.moves.get(from) ?? 0) + 1);
  ownMoveIsOut([from], true);
  quiet(request.then(() => followMove(from, to)).finally(() => {
    const left = (world.moves.get(from) ?? 1) - 1;
    if (left > 0) world.moves.set(from, left);
    else world.moves.delete(from);
    if (left <= 0) world.took.delete(from);
    // A schedule that has ended told the page so already (`end`).
    if (world === w && !world.over) ownMoveIsOut([from], false);
  }));
}

/// Whether `path` is one a move the page asked for is taking away.
const leaving = (path: string): boolean => [...w.moves.keys()].some((source) => path === source || path.startsWith(`${source}/`));

/// A line of its own at the end of an editor's document, typed by the person.
function typeLine(v: EditorView): void {
  const token = `[T${(w.counts.T += 1)}]`;
  w.typed.push(token);
  if (paneMode.active) w.hiddenUi = true;
  const end = v.state.doc.length;
  v.dispatch({ changes: { from: end, insert: `\n${token}` }, selection: { anchor: end + token.length + 1 }, userEvent: "input.type" });
}

type Event = { on: () => boolean; act: () => void | Promise<void>; weight?: number };

const EVENTS: Record<string, Event> = {
  // -- the person --
  type: { weight: 3, on: () => { const v = view(); return v !== null && !v.state.readOnly && live() !== undefined; }, act: () => typeLine(view()!) },
  // The same in the second tab of the file.
  siblingType: { on: () => { const t = sibling(); const v = t ? viewOf(t.id) : null; return v !== null && !v.state.readOnly; },
    act: () => typeLine(viewOf(sibling()!.id)!) },
  // A line of its own above the document's last line. Text typed between
  // two lines is what a change built from two texts has to place: a line the
  // person typed begins with the same characters as the line under it.
  typeAbove: { on: () => { const v = view(); return v !== null && !v.state.readOnly && live() !== undefined; }, act: () => {
    const v = view()!;
    const token = `[T${(w.counts.T += 1)}]`;
    w.typed.push(token);
    if (paneMode.active) w.hiddenUi = true;
    const at = v.state.doc.line(v.state.doc.lines).from;
    v.dispatch({ changes: { from: at, insert: `${token}\n` }, selection: { anchor: at + token.length }, userEvent: "input.type" });
  } },
  // Text at the end of the document's last line: a line the person changes
  // in place, which a change built from two texts sends whole.
  typeInLine: { on: () => { const v = view(); return v !== null && !v.state.readOnly && live() !== undefined; }, act: () => {
    const v = view()!;
    const token = `[T${(w.counts.T += 1)}]`;
    w.typed.push(token);
    if (paneMode.active) w.hiddenUi = true;
    const end = v.state.doc.length;
    v.dispatch({ changes: { from: end, insert: token }, selection: { anchor: end + token.length }, userEvent: "input.type" });
  } },
  // The switch between the source and the rendered editor, which mounts the
  // tab's editor again over its text. Hybrid Nav takes the chord and hides
  // the button, so the switch is made outside it.
  remount: { on: () => !paneMode.active && live() !== undefined && view() !== null, act: () => {
    const t = live()!;
    setMode(t, t.mode === "source" ? "wysiwyg" : "source");
  } },
  save: { on: () => live() !== undefined, act: () => quiet(saveTab(live()!)) },
  reload: { on: () => live() !== undefined, act: () => quiet(forceReloadFromDisk(w.tabId)) },
  bannerReload: { on: () => live()?.externalChange === true, act: () => {
    if (paneMode.active) w.hiddenUi = true;
    released();
    quiet(reloadChangedOnDisk(w.tabId));
  } },
  enter: { weight: 2, on: () => !paneMode.active && live() !== undefined, act: () => enterPaneMode() },
  escape: { weight: 2, on: () => paneMode.active, act: () => cancelPaneMode() },
  commit: { weight: 2, on: () => paneMode.active, act: () => commitPaneMode() },
  // A close names the pane that draws the tab, which in Hybrid Nav is a pane
  // of the draft.
  close: { on: () => live() !== undefined, act: () => quiet(closeTab(paneOf(activeLayout()) ?? paneOf() ?? PANE, w.tabId)) },
  moveOut: { on: () => live() !== undefined, act: () => quiet(closeFileTabAfterMove(paneOf(activeLayout()) ?? paneOf() ?? PANE, w.tabId)) },
  // The same file opened beside the tab, in a pane of its own: a sibling tab, with its own editor.
  sibling: { on: () => { const t = live(); return !paneMode.active && t !== undefined && fileTabs().length < 2 && w.files.has(t.path); }, act: () => {
    const beside = splitPane(paneOf()!, "row", "after", false);
    if (beside) quiet(openInPane(beside, live()!.path));
  } },
  // The tab moved to another pane of the layout, which puts a copy of it
  // there and mounts its editor again; during Hybrid Nav the draft is handed
  // that copy.
  layoutMove: { on: () => live() !== undefined, act: () => {
    const from = paneOf()!;
    const to = leaves(layout).find((pane) => pane.id !== from)?.id ?? splitPane(from, "row", "after", false);
    if (to) moveTab(from, w.tabId, to);
  } },
  // Hybrid Nav's own edits of the draft: a split, which adds a pane only the
  // draft has, and a swap of the tab's pane with another, which draws the tab
  // there and mounts its editor again.
  splitDraft: { on: () => paneMode.active && !paneMode.stale && paneMode.draft !== null && leaves(paneMode.draft).length < 3,
    act: () => paneModeSplit("row") },
  swap: { on: () => {
    const draft = paneMode.active && !paneMode.stale ? paneMode.draft : null;
    return draft !== null && paneOf(draft) !== undefined && leaves(draft).length > 1;
  }, act: () => {
    const draft = paneMode.draft!;
    const from = paneOf(draft)!;
    paneModeSwapWith(from, leaves(draft).find((pane) => pane.id !== from)!.id);
  } },
  // A confirm's yes is the choice its title names: Overwrite disk writes the
  // server's text over the file's; a Reload or a close gives the tab's up.
  yes: { on: () => confirmState.open, act: () => {
    if (confirmState.title.startsWith("Choose the live document")) decided();
    else released();
    resolveConfirm(true);
  } },
  no: { on: () => confirmState.open, act: () => resolveConfirm(false) },
  dlgReload: { on: () => conflictDialog.open, act: () => { released(); quiet(reloadConflictedTab()); } },
  dlgOverwrite: { on: () => conflictDialog.open, act: () => { decided(); quiet(overwriteConflictedTab()); } },
  dlgDismiss: { on: () => conflictDialog.open, act: () => dismissConflict() },
  overwriteDisk: { on: () => live()?.diskConflicted === true && !confirmState.open, act: () => quiet(overwriteDiskConflict(w.tabId)) },
  saveHere: { on: () => Boolean(live()?.fileMissing), act: () => { decided(); quiet(saveMissingTabHere(w.tabId)); } },
  // The tab follows the file only where the server made the move: a refused
  // or failed move rekeys nothing. The tree a rename is asked from can be
  // behind the disk, so one is asked for a file that is gone too.
  rename: { on: () => live() !== undefined, act: () => {
    const from = live()!.path;
    const to = from === PATH_A ? PATH_B : PATH_A;
    ownMove(from, to, held(`MOVE ${from}`, moving(from, to), { early: true }));
  } },
  // The rename as a server of the previous release makes it: the file moves
  // without the text its session holds unwritten, and the tab goes with it.
  // The walks stay with this release's server, so only a replay asks for it.
  renameUnflushed: { on: () => {
    const t = live();
    return w.unheld && t !== undefined && w.files.has(t.path);
  }, act: () => {
    const from = live()!.path;
    const to = from === PATH_A ? PATH_B : PATH_A;
    ownMove(from, to, held(`MOVE ${from}`, () => moveUnwritten(from, to)));
  } },
  reconcileLayout: { on: () => live() !== undefined, act: () => { reconcileLayout({ k: "l", t: [] } as Parameters<typeof reconcileLayout>[0]); } },
  // -- the channels --
  http: { weight: 3, on: () => w.http.some((h) => h.judged), act: () => deliverHttp() },
  // The next request the page sends is late on the wire: the server has it
  // only at `srvHttp`, and judges it after what happens meanwhile.
  slow: { on: () => w.slow === false, act: () => { w.slow = "late"; } },
  // The next request the page sends reaches the server at once and waits there, for its body or for a lock: the server has it from then and judges it at `srvHttp`. A move so held has written its session and not renamed.
  stalled: { on: () => w.slow === false, act: () => { w.slow = "stalled"; } },
  srvHttp: { weight: 2, on: () => arriving() !== undefined, act: () => arriving()!.judge() },
  // The page gives up on a request it still waits on, as the transport does
  // at its deadline. The server takes the request all the same.
  timeout: { on: () => awaited() !== undefined, act: () => awaited()!.abandon() },
  watch: { weight: 2, on: () => w.watch.length > 0, act: () => deliverWatch() },
  t1: { weight: 2, on: () => true, act: async () => { await vi.advanceTimersByTimeAsync(1000); } },
  t35: { on: () => true, act: async () => { await vi.advanceTimersByTimeAsync(35_000); } },
  // -- the server and the other writers --
  flush: { on: () => [...w.sessions.values()].some((s) => s.dirty && !s.conflicted), act: () => {
    for (const s of w.sessions.values()) flush(s);
  } },
  reap: { on: () => [...w.sessions.values()].some((s) => !s.dirty && !s.conflicted && !s.leaving), act: () => {
    for (const [path, s] of w.sessions) if (!s.dirty && !s.conflicted && !s.leaving) w.sessions.delete(path);
  } },
  reconcileRemoved: { on: () => [...w.sessions.values()].some((s) => s.removed && w.files.has(s.path)), act: () => {
    for (const s of w.sessions.values()) if (s.removed && w.files.has(s.path)) reconcileRemoved(s);
  } },
  peer: { weight: 2, on: () => { const path = docPath(); const s = w.sessions.get(path); return w.files.has(path) && s?.removed !== true && s?.leaving !== true; }, act: () => {
    const path = docPath();
    let s = w.sessions.get(path);
    if (!s) {
      const file = w.files.get(path)!;
      s = new Sess(path, lf(file.text), ns(file.mtime));
      w.sessions.set(path, s);
    }
    // A line of its own at the document's start.
    const to = `[P${(w.counts.P += 1)}]\n${s.text}`;
    noteExternal(path, s.text, to);
    s.version += 1;
    s.text = to;
    s.dirty = true;
    // The peer leaves again, and its leaving writes the document.
    flush(s);
  } },
  // A peer's edit inside a line: its text goes after the first character of the document's last line, the line the person types above and adds to. In a line the person typed, it takes that line's own text apart.
  peerInLine: { on: () => { const path = docPath(); const s = w.sessions.get(path); return w.files.has(path) && s?.removed !== true && s?.leaving !== true; }, act: () => {
    const path = docPath();
    let s = w.sessions.get(path);
    if (!s) {
      const file = w.files.get(path)!;
      s = new Sess(path, lf(file.text), ns(file.mtime));
      w.sessions.set(path, s);
    }
    const token = `[P${(w.counts.P += 1)}]`;
    const at = Math.min(s.text.lastIndexOf("\n") + 2, s.text.length);
    const to = s.text.slice(0, at) + token + s.text.slice(at);
    noteExternal(path, s.text, to);
    s.version += 1;
    s.text = to;
    s.dirty = true;
    // The peer leaves again, and its leaving writes the document.
    flush(s);
  } },
  revert: { weight: 2, on: () => { const f = w.files.get(docPath()); return f !== undefined && w.history.some((h) => h !== f.text); }, act: () => {
    const path = docPath();
    const before = w.files.get(path)!.text;
    const to = last(w.history, (h) => h !== before)!;
    noteExternal(path, before, to);
    setFile(path, to);
    w.watch.push({ kind: "Modified", path });
    reconcile(path);
  } },
  extEdit: { on: () => w.files.has(docPath()), act: () => {
    const path = docPath();
    const before = w.files.get(path)!.text;
    const to = `[X${(w.counts.X += 1)}]\n${before}`;
    noteExternal(path, before, to);
    setFile(path, to);
    w.watch.push({ kind: "Modified", path });
    reconcile(path);
  } },
  remove: { on: () => w.files.has(docPath()), act: () => {
    const path = docPath();
    w.files.delete(path);
    w.watch.push({ kind: "Removed", path });
    reconcile(path);
  } },
  recreate: { on: () => !w.files.has(docPath()), act: () => {
    const path = docPath();
    const to = `[X${(w.counts.X += 1)}]\n${INITIAL}`;
    noteExternal(path, w.lastText.get(path) ?? "", to);
    setFile(path, to);
    w.watch.push({ kind: "Created", path });
    reconcile(path);
  } },
};

const NAMES = Object.keys(EVENTS);

// ---- the checks -------------------------------------------------------------

function checkStep(): void {
  const t = live();
  for (const x of tokensOf(t?.saved)) w.told.add(x);
  // Text a file has held was written. Text only the server's document holds is taken and not written: it is kept while that document is the one at the tab's path, which the files route answers the tab from, or while no tab is open. A document at a path the tab has left is not one the person can reach, and the file that went with the tab may never hold its text.
  // Text another writer took out of a document, or took apart by an edit
  // inside it, is gone by that writer's hand.
  for (const f of w.files.values()) for (const x of tokensOf(f.text)) w.landed.add(x);
  const taken = new Set<string>();
  for (const s of w.sessions.values()) {
    if (t === undefined || s.path === t.path) for (const x of tokensOf(s.text)) taken.add(x);
  }
  const removed = (x: string) => [...w.ext.values()].some((did) => did.get(x) === "removed");
  const held = tabTokens();
  for (const path of [PATH_A, PATH_B]) for (const copy of storedCopies(path)) for (const x of tokensOf(copy.text)) held.add(x);
  for (const x of w.typed) {
    if (held.has(x) || w.landed.has(x) || taken.has(x) || w.released.has(x) || removed(x)) continue;
    violate("kept", `${x} is in no editor, tab, file or recovery copy, nor in the server's document at the tab's path, and no answer gave it up`);
  }
  // The word that a file went is of the path it went from: a tab is missing
  // its file only at a path that has had none since the tab took it.
  for (const tab of fileTabs()) {
    const was = w.at.get(tab.id);
    const here = was?.path === tab.path ? was : { path: tab.path, without: false, missing: false };
    // A path whose session a move has written and marked counts as without its file from then on, before the rename.
    if (!w.files.has(tab.path) || w.sessions.get(tab.path)?.leaving === true) here.without = true;
    w.at.set(tab.id, here);
    const missing = Boolean(tab.fileMissing);
    if (missing && !here.without) {
      violate("missing", `the tab at ${tab.path} says its file is gone, and a file has been there since the tab took that path`);
    }
    // The watcher says the file went from the path a move vacates before the move is answered, and a read of that path finds nothing there: the page that asked for the move takes neither as its file gone.
    if (missing && !here.missing && leaving(tab.path) && w.took.has(tab.path)) {
      violate("missing", `the tab at ${tab.path} came to say its file is gone, which the page's own move took, while that move was on its way`);
    }
    here.missing = missing;
  }
  // Text another writer put in as well is in twice by two writers' hands,
  // which no mapping of one edit over another collapses.
  const texts: [string, string][] = [...[...w.sessions.values()].map((s): [string, string] => [s.path, s.text]),
    ...[...w.files].map(([path, f]): [string, string] => [path, f.text])];
  for (const [path, text] of texts) {
    const seen = new Set<string>();
    for (const x of tokensOf(text)) {
      if (seen.has(x) && w.ext.get(path)?.get(x) !== "added") violate("doubled", `${x} is twice in ${JSON.stringify(text)}`);
      seen.add(x);
    }
  }
}

/// Let every channel go quiet: deliver what is queued, let the server judge and write, and let the page's timers run.
async function quiesce(): Promise<void> {
  const pump = async (): Promise<void> => {
    for (let i = 0; i < 200 && w.violation === null; i += 1) {
      const removed = [...w.sessions.values()].find((s) => s.removed && w.files.has(s.path));
      if (arriving()) arriving()!.judge();
      else if (w.http.length > 0) deliverHttp();
      else if (w.watch.length > 0) deliverWatch();
      else if (removed) reconcileRemoved(removed);
      else if ([...w.sessions.values()].some((s) => s.dirty && !s.conflicted)) for (const s of w.sessions.values()) flush(s);
      else return;
      await settle(1);
      checkStep();
    }
  };
  for (let round = 0; round < 3 && w.violation === null; round += 1) {
    await pump();
    await vi.advanceTimersByTimeAsync(1000);
    await pump();
    await vi.advanceTimersByTimeAsync(35_000);
    await pump();
  }
  await settle();
}

/// A tab that reads saved shows text the file has held, its editor shows
/// that text, and its file is there: a tab whose file is gone says so. So
/// does a sibling on the same file.
function checkSaved(): void {
  if (paneMode.active) return;
  for (const t of fileTabs()) checkTabSaved(t);
}

function checkTabSaved(t: FileTab): void {
  const readsSaved = !isDirty(t) && !t.loading && !t.error && !t.saveError && !t.fileMissing && !t.externalChange &&
    !t.diskConflicted && t.unresolvedLivePush !== true &&
    !(conflictDialog.open && conflictDialog.tabId === t.id) && !confirmState.open;
  if (!readsSaved) return;
  // A tab hears of no write chan-server makes itself, so it can read saved over a file another window's save has moved on, and its next save meets that file as the write conflict. What it must not do is read saved over text the file never held.
  const editor = viewOf(t.id)?.state.doc.toString();
  if (!w.files.has(t.path)) {
    return violate("saved", `the tab reads saved holding ${JSON.stringify(t.content)} over a file that is gone`);
  }
  if (!w.history.some((text) => lf(text) === lf(t.content))) {
    return violate("saved", `the tab reads saved holding ${JSON.stringify(t.content)}, which the file never held; the file holds ${JSON.stringify(w.files.get(t.path)?.text ?? null)}`);
  }
  if (editor !== undefined && editor !== lf(t.content)) {
    violate("saved", `the tab reads saved holding ${JSON.stringify(t.content)} while its editor shows ${JSON.stringify(editor)}`);
  }
}

/// A tab missing its file, with the file still gone, has its Save here to write its text by: the page sent nothing whose missing answer could hold that save.
function checkAvail(): void {
  const t = live();
  if (!t || paneMode.active || !t.fileMissing || w.files.has(t.path) || t.loading) return;
  if (confirmState.open || (conflictDialog.open && conflictDialog.tabId === t.id)) return;
  if (isDocSavePaused(t)) violate("avail", "the tab is missing its file and Save here is held, though the page sent nothing that is unanswered");
}

// ---- running a schedule -----------------------------------------------------

type Outcome = { schedule: string[]; violation: Violation | null; hiddenUi: boolean };

/// What every schedule shares: the fake clock, the model server behind the page's requests, and a fixed `Math.random`, so that nothing the page draws from it differs between two runs of a schedule. Each reaches the world of the schedule that is running.
function install(): void {
  vi.useFakeTimers();
  vi.spyOn(Math, "random").mockReturnValue(0.5);
  installDemoWorkspace({ metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
    files: [{ path: PATH_A, kind: "document", size: INITIAL.length, mtime: 1, content: INITIAL }] });
  // The workspace's root names its recovery copies; a window waits for it
  // before it stores one.
  workspace.info = { root: "demo" } as unknown as WorkspaceInfo;
  vi.spyOn(console, "warn").mockImplementation(() => {});
  vi.spyOn(console, "error").mockImplementation(() => {});
  vi.spyOn(api, "write").mockImplementation((path, content, mtimeNs, mtime, version, loaded, epoch, ifAbsent) =>
    held(`PUT ${path}`, () => put(path, content, mtimeNs ?? null, mtime ?? null, version ?? null, loaded ?? null, epoch ?? null, ifAbsent === true)) as ReturnType<typeof api.write>);
  vi.spyOn(api, "read").mockImplementation((path) => held(`GET ${path}`, () => get(path)) as ReturnType<typeof api.read>);
  vi.spyOn(api, "readStream").mockImplementation((path, opts) =>
    held(`GET ${path}`, () => get(path), { signal: opts?.signal }) as ReturnType<typeof api.readStream>);
  vi.spyOn(api, "resolveSessionConflict").mockImplementation((path, action, over) =>
    held(`${action === "overwrite" ? "OVERWRITE" : "RELOAD"} ${path}`, () => resolve(path, action, over ?? null)) as ReturnType<typeof api.resolveSessionConflict>);
  vi.spyOn(api, "remove").mockImplementation((path, opts) => held(`DELETE ${path}`, () => remove(path, opts?.ifEmpty === true)) as ReturnType<typeof api.remove>);
  vi.spyOn(api, "move").mockImplementation((from, to) => held(`MOVE ${from}`, moving(from, to), { early: true }) as unknown as ReturnType<typeof api.move>);
  vi.spyOn(api, "search").mockResolvedValue([]);
}

function uninstall(): void {
  workspace.info = null;
  uninstallDemoWorkspace();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.useRealTimers();
}

async function begin(): Promise<void> {
  w = new World(`t${(runs += 1)}`);
  stopRecovery();
  for (const key of recoveryKeys()) localStorage.removeItem(key);
  resetLayout([fileTab({ id: w.tabId, path: PATH_A, mode: "source", content: INITIAL, saved: INITIAL, savedMtime: 1, savedMtimeNs: ns(1) })]);
  stopRecovery = installRecovery();
  target = document.body.appendChild(document.createElement("div"));
  app = mount(Harness, { target });
  await settle();
}

async function end(): Promise<void> {
  if (app) unmount(app);
  app = null;
  stopRecovery();
  stopRecovery = () => {};
  target?.remove();
  target = null;
  cancelPaneMode();
  // A schedule that stops at a broken rule leaves its requests unanswered:
  // the page is told that every move still out has ended, so nothing of this
  // schedule's is left in the page's state for the next.
  w.over = true;
  for (const [from, count] of w.moves) for (let i = 0; i < count; i += 1) ownMoveIsOut([from], false);
  w.moves.clear();
  if (confirmState.open) resolveConfirm(false);
  dismissConflict();
  clearRecentlyClosedTabsForTest();
  forgetFileChecksForTests();
  vi.clearAllTimers();
  dropEditorStyles();
}

/// CodeMirror keeps one style sheet per document and adds each editor's
/// theme to it, and jsdom parses the whole sheet again at every addition, so
/// a file that mounts thousands of editors would spend its time there. The
/// sheet goes with the editor it was for.
function dropEditorStyles(): void {
  const root = document as unknown as Record<symbol, { styleTag?: HTMLStyleElement } | undefined>;
  for (const key of Object.getOwnPropertySymbols(root)) {
    if (key.description !== "styleSet") continue;
    root[key]?.styleTag?.remove();
    delete root[key];
  }
}

/// Run a schedule: `next` names each step's event from those that can
/// happen, or null to stop. Then every channel goes quiet and the end is
/// checked.
async function run(next: (enabled: string[], step: number) => string | null | undefined, steps: number): Promise<Outcome> {
  const schedule: string[] = [];
  await begin();
  try {
    for (let step = 0; step < steps && w.violation === null; step += 1) {
      const name = next(NAMES.filter((n) => EVENTS[n]!.on()), step);
      if (name === null) break;
      if (name === undefined) continue;
      schedule.push(name);
      await EVENTS[name]!.act();
      await settle();
      checkStep();
    }
    if (w.violation === null) {
      await quiesce();
      checkStep();
      if (w.violation === null) checkSaved();
      if (w.violation === null) checkAvail();
    }
  } catch (e) {
    violate("threw", (e as Error).stack ?? String(e));
  }
  const outcome = { schedule, violation: w.violation, hiddenUi: w.hiddenUi };
  await end();
  return outcome;
}

/// Run a list of events, skipping those that cannot happen where they fall.
/// An event written with a leading "!" is let through where the walks hold
/// it back (`renameUnflushed`, in `EVENTS`).
function replay(events: readonly string[]): Promise<Outcome> {
  return run((enabled, step) => {
    if (step >= events.length) return null;
    const name = events[step]!;
    if (name.startsWith("!")) {
      w.unheld = true;
      const can = EVENTS[name.slice(1)]!.on();
      w.unheld = false;
      return can ? name.slice(1) : undefined;
    }
    return enabled.includes(name) ? name : undefined;
  }, events.length + 1);
}

function mulberry(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/// Where a walk starts: the tab as it was loaded, in Hybrid Nav or out of it, with text typed, with a peer's line in the file, or with its file gone. A start listed more than once is drawn that much more often.
const STARTS: readonly (readonly string[])[] = [
  [],
  ["enter"],
  ["type"],
  ["enter", "peer"],
  [],
  ["enter"],
  [],
  ["enter"],
  ["type"],
  ["enter", "peer"],
  // The file gone under the tab, before the page hears of it and after.
  ["remove"],
  ["remove", "watch", "t1", "http"],
  // Text the tab holds unsaved, met by another program's write.
  ["type", "revert"],
];

/// A random walk of `steps` events from one of the starts.
function walk(seed: number, steps: number): Promise<Outcome> {
  const random = mulberry(seed);
  const start = STARTS[seed % STARTS.length]!;
  return run((enabled, step) => {
    if (step < start.length) return enabled.includes(start[step]!) ? start[step] : undefined;
    const total = enabled.reduce((sum, n) => sum + (EVENTS[n]!.weight ?? 1), 0);
    let pick = random() * total;
    for (const n of enabled) {
      pick -= EVENTS[n]!.weight ?? 1;
      if (pick < 0) return n;
    }
    return enabled.at(-1);
  }, start.length + steps);
}

/// A schedule this one shrinks to that still breaks the same rule: runs of
/// events are dropped, from half the schedule down to single events, until
/// no single event can go.
async function minimise(failing: Outcome): Promise<Outcome> {
  let best = failing;
  for (let size = Math.max(1, best.schedule.length >> 1); size >= 1; size >>= 1) {
    for (let again = true; again;) {
      again = false;
      for (let from = best.schedule.length - size; from >= 0; from -= size) {
        const trial = await replay(best.schedule.filter((_, at) => at < from || at >= from + size));
        if (trial.violation?.rule === best.violation!.rule && trial.schedule.length < best.schedule.length) {
          best = trial;
          again = size === 1;
        }
      }
    }
  }
  return best;
}

/// Whether `inner`'s events occur in `outer` in order.
function within(inner: readonly string[], outer: readonly string[]): boolean {
  let at = 0;
  for (const name of outer) if (at < inner.length && name === inner[at]) at += 1;
  return at === inner.length;
}

const render = (o: Outcome): string =>
  `${o.violation!.rule}${o.hiddenUi ? " (hidden editor)" : ""}: ${o.schedule.join(" ")} :: ${o.violation!.detail.split("\n")[0]}`;

/// What a schedule's state looks like to the search: enough of the tab, the
/// server and the queues to tell states apart, and nothing of the texts but
/// how they relate.
function signature(): string {
  const t = live();
  const path = docPath();
  const file = w.files.get(path);
  const session = w.sessions.get(path);
  const other = sibling();
  return JSON.stringify([
    paneMode.active,
    t === undefined ? null : [t.path, t.loading, Boolean(t.fileMissing),
      t.externalChange === true, t.diskConflicted === true, t.unresolvedLivePush === true, t.unresolvedLiveSave === true,
      Boolean(t.saveError), t.createOnly === true, t.authorityVersion != null, t.savedMtimeNs != null, t.content === t.saved,
      file !== undefined && lf(t.saved) === file.text, file !== undefined && lf(t.content) === file.text,
      view()?.state.doc.toString() === lf(t.content)],
    session === undefined ? null : [session.dirty, session.conflicted, session.removed, session.leaving,
      session.text === file?.text, session.text === lf(t?.content ?? "")],
    other === undefined ? null : [other.path, other.content === other.saved, other.content === t?.content],
    file !== undefined, w.http.map((h) => `${h.label}${h.judged ? "" : "?"}${h.abandoned ? "!" : ""}`), w.slow, w.watch.map((n) => n.kind),
    confirmState.open ? confirmState.title : null,
    conflictDialog.open ? conflictDialog.kind : null,
  ]);
}

/// A search guided by the states it reaches: it keeps each schedule that
/// ended in a state no kept schedule had reached, and extends kept schedules
/// by a few random events. Returns the schedules that broke a rule.
async function search(seed: number, rounds: number, stride: number): Promise<{ failing: Outcome[]; states: number }> {
  const random = mulberry(seed);
  const corpus: string[][] = STARTS.map((start) => [...start]);
  const seen = new Set<string>();
  const failing: Outcome[] = [];
  for (let round = 0; round < rounds; round += 1) {
    const prefix = corpus[Math.floor(random() * corpus.length)]!;
    const reached: { at: number; sig: string }[] = [];
    const o = await run((enabled, step) => {
      if (step > prefix.length) reached.push({ at: step, sig: signature() });
      if (step >= prefix.length + stride) return null;
      if (step < prefix.length) return enabled.includes(prefix[step]!) ? prefix[step] : undefined;
      const total = enabled.reduce((sum, n) => sum + (EVENTS[n]!.weight ?? 1), 0);
      let pick = random() * total;
      for (const n of enabled) {
        pick -= EVENTS[n]!.weight ?? 1;
        if (pick < 0) return n;
      }
      return enabled.at(-1);
    }, prefix.length + stride + 1);
    if (o.violation !== null) {
      failing.push(o);
      continue;
    }
    // The schedule holds only the events that ran, so a state reached at
    // step `at` is the state after the first `ran` of them.
    const skipped = prefix.length + stride - o.schedule.length;
    for (const { at, sig } of reached) {
      if (seen.has(sig)) continue;
      seen.add(sig);
      if (at - skipped <= DEPTH) corpus.push(o.schedule.slice(0, Math.max(0, at - skipped)));
    }
  }
  return { failing, states: seen.size };
}

/// The bounds. A walk is `STEPS` random events from a start; a search runs
/// `ROUNDS` schedules, each a kept schedule of at most `DEPTH` events and
/// `STRIDE` more. Of the schedules that break a rule, up to `MINIMISED` of
/// each run are minimised, shortest first, skipping one that holds a
/// minimised schedule's events in order; the rest are counted.
const WALKS = 600;
const STEPS = 14;
const ROUNDS = 2500;
const STRIDE = 4;
const DEPTH = 24;
const MINIMISED = 16;
const SEEDS = [1, 2];

async function report(failing: Outcome[]): Promise<{ failing: number; counts: Record<string, number>; minimal: string[] }> {
  failing.sort((a, b) => a.schedule.length - b.schedule.length);
  const minimal: Outcome[] = [];
  for (const o of failing) {
    if (minimal.length >= MINIMISED) break;
    if (minimal.some((m) => m.violation!.rule === o.violation!.rule && within(m.schedule, o.schedule))) continue;
    const m = await minimise(o);
    if (!minimal.some((seen) => seen.schedule.join(" ") === m.schedule.join(" "))) minimal.push(m);
  }
  const counts: Record<string, number> = {};
  for (const o of failing) counts[o.violation!.rule] = (counts[o.violation!.rule] ?? 0) + 1;
  return { failing: failing.length, counts, minimal: minimal.map(render) };
}

beforeAll(install);
afterEach(async () => {
  if (app) await end();
});
afterAll(uninstall);

describe("the explorer runs what it is given", () => {
  test("the same schedule runs the same way twice", async () => {
    const events = ["type", "enter", "peer", "commit", "save", "http"];
    const first = await replay(events);
    const second = await replay(events);
    expect(second).toEqual(first);
    expect(first).toEqual({ schedule: events, violation: null, hiddenUi: false });
  });

  // As chan-server judges a write no session takes
  // (`creates_only_without_a_session`): create only where asked, and where
  // the write names a session's version or object but no file time and no
  // base text; a write that names nothing at all overwrites.
  test("the model's files route creates only where chan-server does, and a bare write overwrites", async () => {
    await begin();
    const refusedBy = (write: () => unknown): unknown => { try { write(); return null; } catch (e) { return e; } };
    const asked = refusedBy(() => put(PATH_A, "asked", null, null, null, null, null, true));
    const versioned = refusedBy(() => put(PATH_A, "versioned", null, null, 3, null, null, false));
    const bare = refusedBy(() => put(PATH_A, "bare", null, null, null, null, null, false));
    const file = w.files.get(PATH_A)?.text;
    w.files.delete(PATH_A);
    const created = put(PATH_A, "created", null, null, 3, null, null, false);
    await end();

    expect({ asked, versioned, bare, file, created: created.authority_version, after: w.files.get(PATH_A)?.text }).toEqual({
      asked: expect.objectContaining({ status: 409 }), versioned: expect.objectContaining({ status: 409 }), bare: null,
      file: "bare", created: null, after: "created",
    });
  });

  test("the model's move refuses over unwritten edits before it looks for a file, naming the whole path, and marks nothing", async () => {
    await begin();
    // A session that holds text over a file another program removed.
    const s = new Sess(PATH_A, "hello\n[T1]", null);
    s.dirty = true;
    s.conflicted = true;
    w.sessions.set(PATH_A, s);
    w.files.delete(PATH_A);
    let refused: unknown;
    try { moveBegins(PATH_A, PATH_B); } catch (e) { refused = e; }
    await end();

    expect(refused).toMatchObject({ status: 409, data: { code: "unwritten_edits", paths: [PATH_A] } });
    expect({ names: (refused as Error).message.includes(PATH_A), leaving: s.leaving, removed: s.removed }).toEqual({
      names: true, leaving: false, removed: false,
    });
  });

  // A held write is judged when the server takes it, by the text it names: one that waited at the server and one that waited on the wire are taken alike, with a sibling a load opened beside the tab.
  test.each([
    ["stalled at the server", "stalled"],
    ["late on the wire", "slow"],
  ])("a write %s while a sibling a load opened is beside the tab is judged by the text it names and taken", async (_what, how) => {
    const o = await replay(`sibling http http ${how} type save srvHttp`.split(" "));
    expect({ violation: o.violation, ran: o.schedule.includes(how), file: w.files.get(PATH_A)?.text })
      .toEqual({ violation: null, ran: true, file: `${INITIAL}\n[T1]` });
  });

  test("an edit typed, taken and written leaves the tab saved over the file's text", async () => {
    const o = await replay(["type", "save", "http"]);
    expect({ violation: o.violation, file: w.files.get(PATH_A)?.text }).toEqual({ violation: null, file: `${INITIAL}\n[T1]` });
  });
});

/// Schedules that each break no rule, by what they put the tab through.
const SCHEDULES: Record<string, readonly string[]> = {
  "text that reaches an editor Hybrid Nav hides is the tab's at either end of the mode": [
    "enter type escape",
    "rename enter type escape",
    "rename save http enter type escape",
    "type rename close http enter type escape",
    "rename http enter type escape",
    "enter commit enter type escape",
    "remove enter type escape",
    "enter reload http http type escape",
    "enter extEdit t35 watch bannerReload http type escape",
    "rename enter reload type recreate",
    "enter peer type revert watch reload yes http commit save http",
  ],
  "a tab moved to another pane, swapped in Hybrid Nav's draft or opened a second time is one text": [
    // A move in the layout during the mode, then text in the hidden editor.
    "enter layoutMove type escape",
    "enter layoutMove type commit",
    "enter layoutMove type escape type",
    "enter type layoutMove type escape",
    // A move outside the mode mounts the editor again, over text the tab holds unsaved.
    "type layoutMove",
    "type layoutMove typeAbove",
    "layoutMove type enter layoutMove type commit",
    // A swap in the draft draws the tab in a pane only the draft has.
    "enter splitDraft swap type escape",
    "enter splitDraft swap type commit",
    "type enter splitDraft swap escape",
    "enter splitDraft swap type swap type escape",
    "enter splitDraft swap close escape",
    // The file open twice, each tab with its own editor.
    "sibling http http type flush",
    "sibling http http type save http",
    "sibling http http enter swap type escape",
    "sibling http http enter swap type commit",
    "sibling http http type typeAbove t1",
  ],
  "text typed while a Reload's request is still on its way to the server is not taken by that Reload": [
    "slow reload type",
    "type reload slow yes type",
    "type reload slow yes typeAbove",
    "peer reload slow yes type",
    "slow reload type srvHttp http",
    // The tab renamed away and back while the request is out.
    "type reload slow yes rename http rename typeInLine http",
  ],
  "a Reload answered after a rename took the tab from its path reads nothing of the path the tab left": [
    // The Reload is a load of the path the request names: of a path with no file, and of one another program put a file at.
    "slow reload rename http srvHttp http",
    "slow reload rename recreate http type extEdit srvHttp http http type",
    // The missing-file check's read of the path the tab left.
    "type remove watch slow t1 recreate rename http srvHttp http",
  ],
  "a second tab of the file typed in while the first tab's Reload or Overwrite is out keeps what was typed": [
    // The write conflict's Reload and its Overwrite, asked after another writer's change refused the tab's save.
    "sibling http http peer extEdit type save http slow dlgReload siblingType srvHttp http",
    "sibling http http peer extEdit type save http stalled dlgReload siblingType srvHttp http",
    "sibling http http peer extEdit type save http slow dlgOverwrite siblingType srvHttp http",
    // Reload from disk asked from one of the two tabs, and the second tab typed in alone.
    "sibling http http slow reload siblingType srvHttp http",
    "sibling http http type slow reload yes siblingType srvHttp http",
    "sibling http http type extEdit slow overwriteDisk yes siblingType srvHttp http",
    "sibling http http siblingType flush",
  ],
  "a Reload's request the server judges late takes nothing typed since": [
    "type slow reload yes timeout type srvHttp",
    "type slow reload yes timeout srvHttp type",
    "slow reload timeout type srvHttp",
    "type extEdit slow overwriteDisk yes timeout type srvHttp",
    "type extEdit stalled overwriteDisk yes timeout srvHttp",
    "extEdit type save http slow dlgReload timeout type srvHttp",
    // The Reload asked with nothing typed first, or left unanswered for a long wait.
    "slow reload type timeout",
    "stalled reload timeout type",
    "t35 type reload slow yes timeout t35 typeInLine",
    // The same over a file that is gone.
    "remove save reload http peer yes",
    "remove save http peer reload",
    "remove save slow http reload peer",
  ],
  "a move the page asked for marks nothing missing before it is answered, and what is typed meanwhile goes with the tab": [
    // A move the server makes at once, answered after the person types or time passes.
    "rename http",
    "type rename http",
    "rename type http",
    "rename t35 http",
    // Text typed before a held move, and while it is held.
    "type stalled rename srvHttp http",
    "stalled rename type srvHttp http",
    "slow rename type srvHttp srvHttp http",
    // Two tabs of the file at the path the file left.
    "sibling http http stalled rename type siblingType srvHttp http",
    // Hybrid Nav up while the move is on its way.
    "enter stalled rename type srvHttp http commit",
  ],
  "a move that fails after its write, or that another program's change meets before its rename, leaves the tab with its text": [
    // The file removed before the rename: the move fails.
    "stalled rename remove srvHttp http watch",
    "stalled rename type remove srvHttp http",
    "type stalled rename remove srvHttp http",
    // Another program's write before the rename goes with the file.
    "stalled rename extEdit srvHttp http",
    "stalled rename type extEdit srvHttp http",
    // A rename away and one back, at once and held.
    "rename http rename http",
    "rename http stalled rename recreate type srvHttp http",
    // A move of a file that is gone: not found.
    "type remove rename http",
    "remove rename http",
  ],
  "a read that finds nothing at a path the page's own move took the file from marks no tab missing the file it went with": [
    // A classic save refused for a file that is gone, whose check of the path
    // is answered after the move's answer took the tab on.
    "rename save",
    "type rename close",
    "type rename moveOut",
    "save rename",
    // A second tab's first load, which reaches the server after the rename.
    "stalled sibling rename",
    "slow sibling rename",
    "slow sibling rename http srvHttp http http",
    // A load of a file that was gone before the move was asked for.
    "remove watch t35 rename",
    "extEdit remove t35 watch bannerReload rename",
    // A check of the path asked before another move of the page's renamed
    // the file away, and answered while that move is on its way.
    "remove save http rename recreate rename",
    "slow rename stalled timeout remove rename recreate",
    // A check asked before the tab followed a rename away and one back, and
    // answered after: it read a path the tab has left and come back to.
    "typeInLine rename close slow http rename http",
  ],
  "a move's answer ends a word that the file went, and a tab whose load failed still reads as failed": [
    // A second tab's first load got no answer and failed, holding no text,
    // before the page's own move of the file was answered.
    "t35 sibling t35 rename",
  ],
  "a move whose answer the page gave up on leaves the tab at its path, told whether its file is there": [
    // The page gives up on a move the server has made, or still holds.
    "type stalled rename timeout",
    "stalled rename type timeout",
    "rename timeout t1",
    "rename timeout",
    "stalled rename timeout srvHttp",
    "stalled rename type timeout srvHttp t1",
    "rename type timeout t1",
    // The watcher's frame for the path the file left, delivered before the page gives up and after.
    "rename watch timeout http",
    "stalled rename timeout srvHttp watch t1 http",
  ],
  "text the tab holds unsaved when another writer changes the file is kept": [
    // The other writer's change touches none of the lines typed.
    "type peer",
    "type peerInLine",
    "type extEdit",
    "type remount typeAbove peer",
    // The other writer's change is inside the line typed in, or takes the file back to an earlier text.
    "typeInLine peerInLine",
    "type revert",
  ],
  "a request the server judges after what came while it was on its way": [
    "slow reload extEdit srvHttp http",
    "slow reload type srvHttp extEdit http",
    "slow type save extEdit srvHttp http",
    "slow type save extEdit srvHttp http dlgOverwrite http",
    "slow rename type srvHttp http",
    "type extEdit slow overwriteDisk yes extEdit srvHttp http",
    // A sibling a load opened beside the tab while the tab's write waits at the server, or is taken at once: the write is judged by the text it names.
    "sibling http http stalled type save srvHttp http",
    "sibling http http stalled type save srvHttp http dlgOverwrite http",
    "sibling http http type save http",
    // The same write late on the wire.
    "sibling http http slow type save srvHttp http",
    "sibling http http slow type save siblingType srvHttp http",
  ],
  "a tab closed or moved to another window during Hybrid Nav takes its text with it, and Enter does not put it back": [
    "enter type close escape",
    "enter type moveOut escape",
    "type enter type moveOut escape",
    "enter type moveOut commit",
    "enter type moveOut commit revert",
    "type moveOut enter http commit revert",
    "type enter moveOut revert commit",
    "extEdit save rename http reload enter yes revert",
  ],
  "text typed while a Reload's request is out is kept": [
    "reload type http",
    "reload t35 type",
    "t35 reload type",
    "reload peer type",
    "peer reload type",
    "extEdit reload type",
    "reload extEdit type",
    "remove reload type recreate",
    "remove recreate reload type",
    "reload type",
    "reload type rename type",
    "type reload yes rename type",
    "remove reload type type",
    "type reload type",
  ],
  "a Reload met by another writer's edit before it is answered leaves no tab reading saved over text the file never held": [
    // A peer's edit between the question and its yes, while the load is held, or beside text the tab holds unsaved.
    "type reload peer yes http http yes",
    "type reload peer yes http http yes http http yes",
    "slow reload peer srvHttp http",
    "slow reload peer srvHttp http http yes http",
    "slow reload peer srvHttp http http no",
    "type slow reload yes peer srvHttp http http yes http",
    "type extEdit slow reload yes peer srvHttp http http yes http",
    "type extEdit slow overwriteDisk yes peer srvHttp http http yes http",
    "type extEdit slow overwriteDisk yes peerInLine srvHttp http revert http",
    // Peers' edits around the typing and before the yes.
    "peerInLine typeInLine reload peer yes",
    "peerInLine typeInLine reload peer yes http yes http",
    "type peer reload peer yes http",
    "peerInLine type peerInLine reload yes",
    // The file removed before the yes: the Reload finds it gone.
    "peerInLine typeInLine reload remove yes",
  ],
  "a Reload's answer older than what other writers did since leaves no tab reading saved over text the file never held": [
    "reload peer extEdit",
    "reload peer remove",
    "extEdit reload peer revert",
    "remove save http reload peer peer revert",
    "reload peer t1 peer revert",
  ],
  "text typed before another program's writes stays in the tab, and nothing is written over them": [
    "type type extEdit overwriteDisk yes revert",
    "type type extEdit overwriteDisk yes revert http",
    // More typed after a wait, and another write.
    "type extEdit overwriteDisk yes reap t1 type extEdit",
    "type extEdit overwriteDisk yes reap t1 type extEdit http",
    // Two writes of another program's, one after the other.
    "type extEdit overwriteDisk yes extEdit http",
  ],
  "a close or a move to another window whose save waited while a load began keeps the text": [
    "reload extEdit type close",
    "reload extEdit type moveOut",
    "remove reload type close",
    "reload reload http t35 type moveOut",
  ],
  "text typed before a rename away and one back stays in the tab": [
    "type type !rename http rename http",
    "type rename http extEdit rename http",
    "type rename http rename http",
  ],
  "text typed in a tab whose file another program removes, or a rename takes, stays in the tab, and Save here is not held": [
    "type remove saveHere http http",
    "type remove t1 saveHere http http",
    "type remove recreate watch",
    "type rename http revert revert",
    // Left missing its file, at once and after a wait.
    "type remove",
    "type remove t1",
  ],
  "a rename over text the tab holds unsaved takes the tab with the file, and the text stays in the tab": [
    "type rename http",
    "type rename http t35 type",
    "type enter rename http commit",
    "peer rename http",
    "peer rename http remove watch",
    "type type rename http",
    // Another program's write, or a flush asked for, before the rename.
    "type extEdit rename http",
    "type extEdit rename http type",
    "type extEdit rename http overwriteDisk yes http rename http",
    "type flush rename http",
  ],
  "a rename by a server that touches no session takes the tab with the file and leaves it its text": [
    "type !renameUnflushed http",
    "type !renameUnflushed http flush",
    "type !renameUnflushed http t35",
    "type enter !renameUnflushed http commit",
    "peer !renameUnflushed http",
    "peer !renameUnflushed http remove watch",
    // The same with a flush asked for before the rename.
    "type flush !renameUnflushed http",
  ],
  "a file another program removes leaves the tab missing it": [
    "remove",
    "remove watch",
    "type flush remove",
    "remove watch t1",
    "remove t1 watch",
    "reap remove watch t1",
    // The file renamed and then removed at its new path.
    "rename http remove watch",
    "peer !renameUnflushed http remove watch",
  ],
  "a line typed above another stays whole in the tab while another writer changes the file": [
    "type remount typeAbove flush revert",
    "type reap typeAbove t1 revert",
    "type reap remount typeAbove t1 revert",
    "type remount typeAbove",
    "remount type typeAbove remount typeAbove",
    // A peer's edit inside the file's line.
    "type reap typeAbove t1 peerInLine",
    "type remount typeAbove peerInLine",
    "type typeAbove t1 peerInLine",
    // The same lines typed with no wait between them.
    "type typeAbove peerInLine",
    "type typeAbove flush revert",
  ],
  "a line changed in place stays whole in the tab while a peer edits inside a line of the file": [
    "type reap typeInLine t1 peerInLine",
    "type remount typeInLine peerInLine",
    "type typeInLine peerInLine",
  ],
  "text typed between other writers' changes and met by one more is kept whole": [
    "extEdit type peer type revert",
    "extEdit type peer type peer",
    "extEdit type peer type extEdit",
    "extEdit type peer type revert revert",
    "extEdit type peer",
  ],
  "two tabs of the file each keep their own text": [
    // A second tab opened over text the first holds unsaved.
    "type sibling siblingType http dlgOverwrite",
    "type sibling siblingType http dlgOverwrite yes",
    "type sibling siblingType http dlgOverwrite no",
    "type sibling siblingType http dlgOverwrite no dlgReload",
    // The second tab typed into after its load, then the first.
    "sibling http http siblingType type dlgOverwrite",
    "sibling http http siblingType type dlgOverwrite yes",
    "sibling http http siblingType type dlgOverwrite no",
    // The second tab typed into again, and a peer's line under both.
    "sibling http http siblingType type dlgOverwrite siblingType yes",
    "sibling http http siblingType peer dlgOverwrite",
  ],
  "a removal whose check of the files route got no answer is asked about again, and the tab ends missing its file": [
    // The check's read left unanswered for a long wait.
    "remove watch t35",
    "t35 remove watch t35",
    // The same with a short wait before the long one, or before the removal.
    "remove watch t1 t35",
    "t1 remove watch t35",
    // The file back meanwhile: the check asked again finds it.
    "remove watch t1 t35 recreate watch",
    "remove watch t35 recreate t1 t35",
  ],
  "text typed over a peer's line that another program takes out and puts back stays in the tab": [
    "reload peer type revert revert",
    "peer type revert revert t1",
    "peer type revert revert reap t1",
    "peer type revert revert save http",
    // Another text put there in its place.
    "peer type revert extEdit t1",
    "peer type revert extEdit reap t1",
  ],
};

/// Schedules that break a rule, each pinned as the open defect it is. An
/// event written with a leading "!" is let through where the walks would
/// hold it back.
const OPEN: Record<string, string> = {};

describe.each(Object.entries(SCHEDULES))("%s", (_what, schedules) => {
  test.each(schedules)("%s", async (events) => {
    const o = await replay(events.split(" "));
    expect(o.violation).toBeNull();
  });
});

// A suite with no test in it is an error, so the suite is there only while
// a schedule is pinned.
if (Object.keys(OPEN).length > 0) {
  describe("open: schedules that break a rule", () => {
    test.fails.each(Object.entries(OPEN))("%s: %s", async (_what, events) => {
      const o = await replay(events.split(" "));
      expect(o.violation).toBeNull();
    });
  });
}

/// The walks and the search take minutes, so they run only where a run asks
/// for them, by vitest's mode: `vitest run --mode explore` on this file. The
/// named schedules above run in every run, and say what the exploration has
/// found. A run in any other mode reports these four as skipped.
const EXPLORE = (import.meta as { env?: { MODE?: string } }).env?.MODE === "explore";

describe.runIf(EXPLORE)("bounded exploration breaks no rule", () => {
  test.each(SEEDS)("random walks, seed %i", async (seed) => {
    const failing: Outcome[] = [];
    for (let i = 0; i < WALKS; i += 1) {
      const o = await walk(seed * 100_000 + i, STEPS);
      if (o.violation !== null) failing.push(o);
    }
    expect(await report(failing)).toEqual({ failing: 0, counts: {}, minimal: [] });
  }, 1_200_000);

  test.each(SEEDS)("a search guided by the states reached, seed %i", async (seed) => {
    const { failing, states } = await search(seed, ROUNDS, STRIDE);
    expect(states).toBeGreaterThan(1000);
    expect(await report(failing)).toEqual({ failing: 0, counts: {}, minimal: [] });
  }, 1_200_000);
});
