// @vitest-environment jsdom
//
// An action that began before a close raised its barrier, and waits on a
// question, a read or a request while the close raises it. The barrier's
// entry checks cannot refuse such an action, since it had already entered:
// once its wait ends it finds the tab frozen and sends, opens and installs
// nothing. So does one whose tab closed meanwhile, or was replaced by
// another opened under its id, which the person never chose anything for.
// Save as new draft is refused at its entry too while a close holds the
// tab's writes, and while it is out it reads as a save of the tab that runs.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred } from "../__tests__/closePreflightHost";
import { draftPath } from "../__tests__/drafts";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import type { FileResponse } from "../api/types";
import { closeBarrierOp, lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { resetClosePreflightForTests } from "./closePreflight.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { resetDraftsForTests } from "./drafts.svelte";
import * as notifications from "./notify.svelte";
import {
  closeTab,
  conflictDialog,
  dismissConflict,
  forceReloadFromDisk,
  holdClassicWrites,
  layout,
  openInPane,
  overwriteConflictedTab,
  overwriteDiskConflict,
  releaseClassicWrites,
  reloadConflictedTab,
  reloadTabFromDisk,
  saveGoneDraftAsNewDraft,
  saveInFlightOrFailed,
  TAB_LOAD_STALL_MS,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";

const OP = "op-close";
const PANE = "pane-test";
const TAB = "t1";
const PAGE = { kind: "page" } as const;

const GONE = draftPath("untitled-9");
const NEW = draftPath("untitled-10");
const TEXT = "# Draft\n\nwords of the gone draft\n";
const DRAFT_SEED = "# Draft\n";

let notices: string[] = [];

beforeEach(() => {
  localStorage.setItem("chan.docsync", "0");
  resetDraftsForTests();
  notices = [];
  vi.spyOn(notifications, "notify").mockImplementation((message: string) => void notices.push(message));
});

afterEach(async () => {
  const op = closeBarrierOp();
  if (op !== null) lowerCloseBarrier(op);
  releaseClassicWrites(OP);
  if (confirmState.open) resolveConfirm(false);
  dismissConflict();
  await turns();
  resetClosePreflightForTests();
  vi.useRealTimers();
  vi.restoreAllMocks();
  await closeTabsAndForgetKeptDrafts();
  resetDraftsForTests();
  resetLayout();
  localStorage.clear();
});

/// Let pending continuations run without moving any clock.
async function turns(n = 40): Promise<void> {
  for (let i = 0; i < n; i += 1) await Promise.resolve();
}

function tab(): FileTab {
  return readTab(TAB)!;
}

/// Another tab under the id of `TAB`, as a close and a reopen leave one:
/// the same file and text, another life.
function reopenUnderSameId(over: Partial<FileTab> = {}): FileTab {
  const was = tab();
  const pane = layout.nodes[PANE] as LeafNode;
  const other = fileTab({ ...was, tabLifetimeId: `${was.tabLifetimeId}-again`, ...over });
  pane.tabs = pane.tabs.map((t) => (t.id === TAB ? other : t));
  return readTab(TAB)!;
}

describe("Save as new draft and a close", () => {
  /// The gone draft's tab, missing its file and holding its text, with the
  /// draft routes stubbed: a new draft is made and takes a write.
  function gone() {
    resetLayout([fileTab({ id: TAB, path: GONE, content: TEXT, saved: TEXT, savedMtime: 10, savedMtimeNs: "10", fileMissing: { path: GONE, fragment: null } })]);
    return {
      create: vi.spyOn(api, "createDraft").mockResolvedValue({ path: NEW, name: "untitled-10" }),
      write: vi.spyOn(api, "write").mockResolvedValue({ mtime: 12, mtime_ns: "12" }),
      read: vi.spyOn(api, "read").mockResolvedValue({ path: NEW, content: DRAFT_SEED, mtime: 11, mtime_ns: "11" } as FileResponse),
      list: vi.spyOn(api, "listDrafts").mockResolvedValue({ drafts: [], warnings: [] } as never),
    };
  }

  test.each([
    ["a close froze the page", () => raiseCloseBarrier(OP, PAGE)],
    ["a close froze the tab", () => raiseCloseBarrier(OP, { kind: "targets", lifetimes: new Set([tab().tabLifetimeId]), panes: new Set<string>() })],
    ["a close holds the tab's writes", () => holdClassicWrites(OP, [tab().tabLifetimeId])],
  ])("asked for once %s, makes no draft and writes nothing", async (_when, refuse) => {
    const r = gone();
    refuse();

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.create.mock.calls.length, written: r.write.mock.calls.length, path: tab().path, missing: tab().fileMissing !== null }).toEqual({
      saved: false,
      made: 0,
      written: 0,
      path: GONE,
      missing: true,
    });
  });

  test("a close that froze the tab while its draft was being made gets no write, and the next ask writes into that draft", async () => {
    const r = gone();
    const making = deferred<{ path: string; name: string }>();
    r.create.mockImplementationOnce(() => making.promise);
    const first = saveGoneDraftAsNewDraft(TAB);
    await vi.waitFor(() => expect(r.create).toHaveBeenCalled());
    raiseCloseBarrier(OP, PAGE);
    making.resolve({ path: NEW, name: "untitled-10" });
    const saved = await first;
    const frozen = { saved, written: r.write.mock.calls.length, path: tab().path, said: notices.at(-1) };
    lowerCloseBarrier(OP);
    const again = await saveGoneDraftAsNewDraft(TAB);

    expect({ frozen, again, made: r.create.mock.calls.length, written: r.write.mock.calls.map((c) => [c[0], c[1]]), path: tab().path }).toEqual({
      frozen: { saved: false, written: 0, path: GONE, said: "Save as new draft failed: a close holds the tab's writes while it decides" },
      again: true,
      made: 1,
      written: [[NEW, TEXT]],
      path: NEW,
    });
  });

  test("a tab that closed while its draft was being made is written nowhere", async () => {
    const r = gone();
    const making = deferred<{ path: string; name: string }>();
    r.create.mockImplementationOnce(() => making.promise);
    const first = saveGoneDraftAsNewDraft(TAB);
    await vi.waitFor(() => expect(r.create).toHaveBeenCalled());
    await closeTab(PANE, TAB, { force: true });
    making.resolve({ path: NEW, name: "untitled-10" });

    expect({ saved: await first, written: r.write.mock.calls.length }).toEqual({ saved: false, written: 0 });
  });

  test.each([
    ["moved to another missing draft", () => { tab().path = draftPath("other"); }],
    ["found its draft again", () => { tab().fileMissing = null; }],
    ["received newer text", () => { tab().content = "another buffer"; }],
  ] as const)("a tab that %s while its draft was being made sends nothing", async (_when, change) => {
    const r = gone();
    const making = deferred<{ path: string; name: string }>();
    r.create.mockImplementationOnce(() => making.promise);
    const first = saveGoneDraftAsNewDraft(TAB);
    expect(r.create).toHaveBeenCalledOnce();
    change();
    making.resolve({ path: NEW, name: "untitled-10" });

    expect({ saved: await first, written: r.write.mock.calls.length }).toEqual({ saved: false, written: 0 });
  });

  test("a new life on the same gone draft cannot retry the first life's unanswered write", async () => {
    const r = gone();
    r.write.mockRejectedValueOnce(new Error("lost reply"));
    expect(await saveGoneDraftAsNewDraft(TAB)).toBe(false);
    reopenUnderSameId({ content: "other words" });
    const newer = draftPath("untitled-11");
    r.create.mockResolvedValueOnce({ path: newer, name: "untitled-11" });
    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, reads: r.read.mock.calls.length, writes: r.write.mock.calls.map(([path, text]) => [path, text]) })
      .toEqual({ saved: true, reads: 0, writes: [[NEW, TEXT], [newer, "other words"]] });
  });

  test("a write that completed after the gone draft's text was cleared leaves the tab in place", async () => {
    const r = gone();
    const writing = deferred<{ mtime: number; mtime_ns: string }>();
    r.write.mockImplementationOnce(() => writing.promise as never);
    const first = saveGoneDraftAsNewDraft(TAB);
    await turns();
    expect(r.write).toHaveBeenCalledOnce();
    tab().content = "";
    writing.resolve({ mtime: 12, mtime_ns: "12" });

    expect({ saved: await first, path: tab().path, token: tab().savedMtimeNs }).toEqual({ saved: true, path: GONE, token: "10" });
  });

  test("a tab opened under its id while the draft was being made has nothing written for it", async () => {
    const r = gone();
    const making = deferred<{ path: string; name: string }>();
    r.create.mockImplementationOnce(() => making.promise);
    const first = saveGoneDraftAsNewDraft(TAB);
    await vi.waitFor(() => expect(r.create).toHaveBeenCalled());
    const other = reopenUnderSameId({ content: "another life's words\n", saved: "another life's words\n" });
    making.resolve({ path: NEW, name: "untitled-10" });

    expect({ saved: await first, written: r.write.mock.calls.length, path: other.path, text: other.content }).toEqual({
      saved: false,
      written: 0,
      path: GONE,
      text: "another life's words\n",
    });
  });

  test("a write that was out when a close froze the tab lands in the new draft, and the tab stays as the close captured it", async () => {
    const r = gone();
    const writing = deferred<{ mtime: number; mtime_ns: string }>();
    r.write.mockImplementationOnce(() => writing.promise as never);
    const first = saveGoneDraftAsNewDraft(TAB);
    await vi.waitFor(() => expect(r.write).toHaveBeenCalled());
    raiseCloseBarrier(OP, PAGE);
    writing.resolve({ mtime: 12, mtime_ns: "12" });
    const saved = await first;

    expect({ saved, path: tab().path, missing: tab().fileMissing !== null, token: tab().savedMtimeNs, said: notices.at(-1) }).toEqual({
      saved: true,
      path: GONE,
      missing: true,
      token: "10",
      said: "The text is saved in the new draft untitled-10. The tab stays as it is while a close holds it.",
    });
  });

  test("reads as a save of the tab that runs while it is out, and not once it ended", async () => {
    const r = gone();
    const writing = deferred<{ mtime: number; mtime_ns: string }>();
    r.write.mockImplementationOnce(() => writing.promise as never);
    const before = saveInFlightOrFailed(tab());
    const first = saveGoneDraftAsNewDraft(TAB);
    await vi.waitFor(() => expect(r.write).toHaveBeenCalled());
    const out = saveInFlightOrFailed(tab());
    writing.resolve({ mtime: 12, mtime_ns: "12" });
    await first;

    expect({ before, out, after: saveInFlightOrFailed(tab()) }).toEqual({ before: false, out: true, after: false });
  });

  test("a close of the tab waits on it within its drain before it asks", async () => {
    const r = gone();
    vi.useFakeTimers();
    const writing = deferred<{ mtime: number; mtime_ns: string }>();
    r.write.mockImplementationOnce(() => writing.promise as never);
    const saving = saveGoneDraftAsNewDraft(TAB);
    await vi.advanceTimersByTimeAsync(0);
    await turns();
    const sent = r.write.mock.calls.length;
    const closing = closeTab(PANE, TAB);
    await vi.advanceTimersByTimeAsync(1_999);
    await turns();
    const early = confirmState.open;
    await vi.advanceTimersByTimeAsync(1);
    await turns();
    const late = confirmState.open;
    if (confirmState.open) resolveConfirm(false);
    await closing;
    writing.resolve({ mtime: 12, mtime_ns: "12" });
    await saving;

    expect({ sent, early, late }).toEqual({ sent: 1, early: false, late: true });
  });
});

describe("Overwrite disk, answered once a close froze the tab", () => {
  /// A tab whose live session holds a conflict with the disk, over a disk
  /// side the page was told by its name unless `side` is null.
  function conflicted(side: string | null = "side-1") {
    resetLayout([fileTab({
      id: TAB, path: "notes/a.md", mode: "source", content: "hello", saved: "hello", savedMtimeNs: "1000000000",
      authorityVersion: 3, diskConflicted: true, diskConflictMtimeNs: "5", ...(side === null ? {} : { diskConflictSide: side }),
    })]);
    return vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: 6, mtime_ns: "6", authority_version: 4 } as FileResponse);
  }

  test("sends no resolution when its question is answered behind the barrier", async () => {
    const resolve = conflicted();
    const asking = overwriteDiskConflict(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    raiseCloseBarrier(OP, PAGE);
    resolveConfirm(true);
    await asking;

    expect(resolve.mock.calls.length).toBe(0);
  });

  test("sends its resolution when no close froze the tab", async () => {
    const resolve = conflicted();
    const asking = overwriteDiskConflict(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await asking;

    expect(resolve.mock.calls.map((c) => [c[0], c[1]])).toEqual([["notes/a.md", "overwrite"]]);
  });

  test("sends no resolution for a tab opened under the id while its question was up", async () => {
    const resolve = conflicted();
    const asking = overwriteDiskConflict(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    reopenUnderSameId();
    resolveConfirm(true);
    await asking;

    expect(resolve.mock.calls.length).toBe(0);
  });

  test("sends no resolution when the read of the disk side it waits on answers behind the barrier", async () => {
    const resolve = conflicted(null);
    const reading = deferred<FileResponse>();
    const read = vi.spyOn(api, "read").mockImplementation(() => reading.promise);
    const asking = overwriteDiskConflict(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await vi.waitFor(() => expect(read).toHaveBeenCalled());
    raiseCloseBarrier(OP, PAGE);
    reading.resolve({ path: "notes/a.md", content: "hello", mtime: 5, mtime_ns: "5", disk_conflicted: true, conflict_disk_mtime_ns: "5", conflict_disk_side: "side-1" } as FileResponse);
    await asking;

    expect(resolve.mock.calls.length).toBe(0);
  });
});

describe("the conflict dialog's Overwrite, whose read of the disk side answers once a close froze the tab", () => {
  /// The dialog open over a session's conflict with the disk, whose disk
  /// side nothing named, so the click reads the path first.
  function asked() {
    resetLayout([fileTab({ id: TAB, path: "notes/a.md", mode: "source", content: "mine", saved: "hello", savedMtimeNs: "1000000000", authorityVersion: 3, diskConflicted: true })]);
    Object.assign(conflictDialog, {
      open: true, kind: "classic", tabId: TAB, path: "notes/a.md", currentMtime: 5, currentMtimeNs: "5",
      currentAuthorityVersion: 3, currentAuthorityEpoch: null, diskConflicted: true, diskMtimeNs: undefined, diskSide: undefined,
    });
    const reading = deferred<FileResponse>();
    return {
      reading,
      read: vi.spyOn(api, "read").mockImplementation(() => reading.promise),
      resolve: vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ path: "notes/a.md", content: "mine", mtime: 6, mtime_ns: "6", authority_version: 4 } as FileResponse),
    };
  }
  const side = { path: "notes/a.md", content: "hello", mtime: 5, mtime_ns: "5", disk_conflicted: true, conflict_disk_mtime_ns: "5", conflict_disk_side: "side-1" } as FileResponse;

  test("sends no resolution", async () => {
    const r = asked();
    const overwriting = overwriteConflictedTab();
    await vi.waitFor(() => expect(r.read).toHaveBeenCalled());
    raiseCloseBarrier(OP, PAGE);
    r.reading.resolve(side);
    await overwriting;

    expect(r.resolve.mock.calls.length).toBe(0);
  });

  test("sends its resolution when no close froze the tab", async () => {
    const r = asked();
    const overwriting = overwriteConflictedTab();
    await vi.waitFor(() => expect(r.read).toHaveBeenCalled());
    r.reading.resolve(side);
    await overwriting;

    expect(r.resolve.mock.calls.map((c) => [c[0], c[1]])).toEqual([["notes/a.md", "overwrite"]]);
  });

  test("sends no resolution for a tab opened under the id while the read was out", async () => {
    const r = asked();
    const overwriting = overwriteConflictedTab();
    await vi.waitFor(() => expect(r.read).toHaveBeenCalled());
    reopenUnderSameId();
    r.reading.resolve(side);
    await overwriting;

    expect(r.resolve.mock.calls.length).toBe(0);
  });
});

describe("Reload from disk, answered once a close froze the tab", () => {
  test("reads nothing and leaves the tab's unsaved text", async () => {
    resetLayout([fileTab({ id: TAB, path: "notes/a.md", mode: "source", content: "unsaved words", saved: "hello", savedMtimeNs: "1000000000" })]);
    const readStream = vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "from disk", mtime: 2, mtime_ns: "2000000000", writable: true } as FileResponse);
    const asking = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    raiseCloseBarrier(OP, PAGE);
    resolveConfirm(true);
    await asking;

    expect({ reads: readStream.mock.calls.length, text: tab().content }).toEqual({ reads: 0, text: "unsaved words" });
  });

  test("reads nothing for a tab opened under the id while its question was up", async () => {
    resetLayout([fileTab({ id: TAB, path: "notes/a.md", mode: "source", content: "unsaved words", saved: "hello", savedMtimeNs: "1000000000" })]);
    const readStream = vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "from disk", mtime: 2, mtime_ns: "2000000000", writable: true } as FileResponse);
    const asking = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const other = reopenUnderSameId({ content: "another life's words" });
    resolveConfirm(true);
    await asking;

    expect({ reads: readStream.mock.calls.length, text: other.content }).toEqual({ reads: 0, text: "another life's words" });
  });
});

describe("a streamed Reload's answer", () => {
  test.each([
    ["the page froze", () => raiseCloseBarrier(OP, PAGE)],
    ["the source moved", () => { tab().path = "notes/b.md"; }],
    ["the id was reused", () => { reopenUnderSameId({ loading: true }); }],
  ] as const)("keeps the text, base and token after %s", async (_when, change) => {
    resetLayout([fileTab({ id: TAB, path: "notes/a.md", content: "mine", saved: "base", savedMtimeNs: "10" })]);
    const reading = deferred<FileResponse>();
    vi.spyOn(api, "readStream").mockImplementationOnce(() => reading.promise);
    const loading = reloadTabFromDisk(TAB);
    expect(tab().loading).toBe(true);
    change();
    reading.resolve({ content: "from disk", mtime_ns: "20", writable: true } as FileResponse);
    await loading;

    expect(tab()).toMatchObject({ content: "mine", saved: "base", savedMtimeNs: "10", loading: _when === "the id was reused" });
  });

  test("an initial read cannot replace text that reached the tab before the freeze", async () => {
    resetLayout([fileTab({ id: TAB, loading: true, content: "", saved: "", savedMtime: null })]);
    const reading = deferred<FileResponse>();
    vi.spyOn(api, "readStream").mockImplementationOnce(() => reading.promise);
    const loading = reloadTabFromDisk(TAB);
    Object.assign(tab(), { content: "newer", saved: "newer", savedMtimeNs: "30" });
    raiseCloseBarrier(OP, PAGE);
    reading.resolve({ content: "from disk", mtime_ns: "20", writable: true } as FileResponse);
    await loading;

    expect(tab()).toMatchObject({ content: "newer", saved: "newer", savedMtimeNs: "30" });
  });

  test("a missing answer behind the barrier leaves the tab's marks alone", async () => {
    resetLayout([fileTab({ id: TAB, path: "notes/a.md", content: "mine", saved: "base" })]);
    const reading = deferred<FileResponse>();
    vi.spyOn(api, "readStream").mockImplementationOnce(() => reading.promise);
    const loading = reloadTabFromDisk(TAB);
    raiseCloseBarrier(OP, PAGE);
    reading.reject(new ApiError(404, "no such file"));
    await loading;

    expect(tab()).toMatchObject({ fileMissing: null, content: "mine", loading: false });
  });

  test.each(["freeze", "timeout"])("a stale draft read makes no retry after a %s", async (end) => {
    vi.useFakeTimers();
    resetLayout([fileTab({ id: TAB, path: GONE, content: TEXT, saved: DRAFT_SEED })]);
    const list = deferred<Awaited<ReturnType<typeof api.listDrafts>>>();
    vi.spyOn(api, "listDrafts").mockImplementationOnce(() => list.promise);
    const read = vi.spyOn(api, "readStream")
      .mockRejectedValueOnce(new ApiError(409, "stale", { code: "draft_stale", name: "untitled-9" }))
      .mockResolvedValue({ content: "from disk", mtime_ns: "20", writable: true } as FileResponse);
    const loading = reloadTabFromDisk(TAB);
    await turns();
    expect(api.listDrafts).toHaveBeenCalledOnce();
    if (end === "freeze") raiseCloseBarrier(OP, PAGE);
    else await vi.advanceTimersByTimeAsync(TAB_LOAD_STALL_MS);
    list.resolve({ drafts: [{ draftId: "life-untitled-9", name: "untitled-9" }], warnings: [] } as never);
    await loading;
    await turns();

    expect({ reads: read.mock.calls.length, text: tab().content }).toEqual({ reads: 1, text: TEXT });
  });
});

describe("an outstanding session resolution", () => {
  const path = "notes/a.md";
  const answer = { path, content: "from disk", mtime: 5, mtime_ns: "50", authority_version: 4, writable: true } as FileResponse;
  const stale = () => new ApiError(409, "changed", { code: "stale_resolution" });

  function choose(action: "Reload" | "Overwrite" | "Reload from disk" | "Overwrite disk"): Promise<void> {
    if (action === "Reload from disk" || action === "Overwrite disk") {
      const asking = action === "Reload from disk" ? forceReloadFromDisk(TAB) : overwriteDiskConflict(TAB);
      expect(confirmState.open).toBe(true);
      resolveConfirm(true);
      return asking;
    }
    Object.assign(conflictDialog, {
      open: true, kind: "classic", tabId: TAB, path, currentAuthorityVersion: 3,
      diskConflicted: true, diskMtimeNs: "5", diskSide: "first",
    });
    return action === "Reload" ? reloadConflictedTab() : overwriteConflictedTab();
  }

  beforeEach(() => {
    resetLayout([fileTab({
      id: TAB, path, mode: "source", content: "mine", saved: "mine", savedMtimeNs: "10", authorityVersion: 3,
      diskConflicted: true, diskConflictMtimeNs: "5", diskConflictSide: "first",
    })]);
  });

  test.each(["Reload", "Overwrite", "Reload from disk", "Overwrite disk"] as const)("%s leaves a frozen tab as captured", async (action) => {
    const reply = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockImplementationOnce(() => reply.promise);
    const resolving = choose(action);
    await turns();
    expect(api.resolveSessionConflict).toHaveBeenCalledOnce();
    raiseCloseBarrier(OP, PAGE);
    reply.resolve(answer);
    await resolving;

    expect(tab()).toMatchObject({ content: "mine", saved: "mine", savedMtimeNs: "10", diskConflicted: true });
  });

  test.each(["Reload", "Reload from disk"] as const)("%s does not install on another life at the same path", async (action) => {
    const reply = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockImplementationOnce(() => reply.promise);
    const resolving = choose(action);
    await turns();
    reopenUnderSameId();
    reply.resolve(answer);
    await resolving;

    expect(tab()).toMatchObject({ content: "mine", savedMtimeNs: "10", diskConflicted: true });
  });

  test.each(["Reload", "Reload from disk"] as const)("%s makes no fallback read for a frozen tab", async (action) => {
    const reply = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockImplementationOnce(() => reply.promise);
    const read = vi.spyOn(api, "readStream").mockResolvedValue(answer);
    const resolving = choose(action);
    await turns();
    raiseCloseBarrier(OP, PAGE);
    reply.reject(new ApiError(404, "no session"));
    await resolving;

    expect(read).not.toHaveBeenCalled();
  });

  test.each(["Overwrite", "Overwrite disk"] as const)("%s makes no follow-up read after the tab froze", async (action) => {
    const reply = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockImplementationOnce(() => reply.promise);
    const read = vi.spyOn(api, "read").mockResolvedValue(answer);
    const resolving = choose(action);
    await turns();
    raiseCloseBarrier(OP, PAGE);
    reply.reject(stale());
    await resolving;

    expect(read).not.toHaveBeenCalled();
  });

  test.each(["Reload", "Overwrite", "Reload from disk"] as const)("%s does not reopen a question after the re-read crossed a freeze", async (action) => {
    const read = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValueOnce(stale());
    vi.spyOn(api, "read").mockImplementationOnce(() => read.promise);
    const resolving = choose(action);
    await turns();
    expect(api.read).toHaveBeenCalledOnce();
    raiseCloseBarrier(OP, PAGE);
    read.resolve(answer);
    await turns();
    const asked = confirmState.open || conflictDialog.open;
    if (confirmState.open) resolveConfirm(false);
    await resolving;

    expect(asked).toBe(false);
  });

  test.each(["Reload from disk", "Overwrite disk"] as const)("%s does not follow a rename during the question", async (action) => {
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer);
    const asking = action === "Reload from disk" ? forceReloadFromDisk(TAB) : overwriteDiskConflict(TAB);
    expect(confirmState.open).toBe(true);
    tab().path = "notes/other.md";
    resolveConfirm(true);
    await asking;

    expect(resolve).not.toHaveBeenCalled();
  });

  test.each(["Reload from disk", "Overwrite disk"] as const)("cancelling %s keeps only the last confirmed answer", async (action) => {
    const older = deferred<FileResponse>();
    const latest = deferred<FileResponse>();
    const resolve = vi.spyOn(api, "resolveSessionConflict")
      .mockImplementationOnce(() => older.promise)
      .mockImplementationOnce(() => latest.promise);
    const read = vi.spyOn(api, "read").mockResolvedValue(answer);
    const first = choose("Overwrite disk");
    await turns();
    const second = choose(action);
    await turns();
    expect(resolve).toHaveBeenCalledTimes(2);

    const asking = action === "Reload from disk" ? forceReloadFromDisk(TAB) : overwriteDiskConflict(TAB);
    expect(confirmState.open).toBe(true);
    resolveConfirm(false);
    await asking;

    latest.resolve(answer);
    await second;
    older.reject(stale());
    await first;

    expect(tab()).toMatchObject({ content: answer.content, savedMtimeNs: "50", diskConflicted: false });
    expect(read).not.toHaveBeenCalled();
    expect(resolve).toHaveBeenCalledTimes(2);
  });

  test.each(["Reload from disk", "Overwrite disk"] as const)("a retry of %s cannot take over a later question", async (action) => {
    const read = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValueOnce(stale());
    vi.spyOn(api, "read").mockImplementationOnce(() => read.promise);
    const first = choose(action);
    await turns();
    expect(api.read).toHaveBeenCalledOnce();
    const later = action === "Reload from disk" ? overwriteDiskConflict(TAB) : forceReloadFromDisk(TAB);
    const question = confirmState.message;
    expect(confirmState.open).toBe(true);
    read.resolve({ ...answer, disk_conflicted: true });
    await turns();
    const message = confirmState.message;
    resolveConfirm(false);
    await Promise.all([first, later]);

    expect(message).toBe(question);
    expect(api.resolveSessionConflict).toHaveBeenCalledOnce();
  });

  test("the response to an older Overwrite cannot replace the later Reload", async () => {
    const reply = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockImplementationOnce(() => reply.promise).mockResolvedValue(answer);
    const resolving = choose("Overwrite");
    await choose("Reload");
    expect(tab().content).toBe(answer.content);
    reply.resolve({ ...answer, content: "older", mtime_ns: "40" });
    await resolving;

    expect(tab()).toMatchObject({ content: answer.content, savedMtimeNs: "50" });
  });

  test("a classic Overwrite supersedes a session Overwrite still awaiting an answer", async () => {
    const reply = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockImplementationOnce(() => reply.promise);
    const resolving = choose("Overwrite");
    Object.assign(conflictDialog, { open: true, kind: "classic", tabId: TAB, path, diskConflicted: false, currentMtimeNs: "60" });
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 7, mtime_ns: "70" });
    await overwriteConflictedTab();
    const before = tab().savedMtimeNs;
    reply.resolve(answer);
    await resolving;

    expect(tab()).toMatchObject({ content: "mine", savedMtimeNs: before });
  });

  test("a newer Reload supersedes a stale resolution's second question", async () => {
    vi.spyOn(api, "read").mockResolvedValue(answer);
    const stream = vi.spyOn(api, "readStream").mockResolvedValue(answer);
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValueOnce(stale()).mockResolvedValue(answer);
    const asking = choose("Reload from disk");
    await turns();
    expect(confirmState.open).toBe(true);
    await choose("Reload");
    resolveConfirm(true);
    await asking;

    expect(resolve).toHaveBeenCalledTimes(2);
    expect(stream).not.toHaveBeenCalled();
  });
});

describe("an open of a file whose kind the server is asked for, answered once a close froze the pane", () => {
  test("adds no tab to the pane", async () => {
    resetLayout([fileTab({ id: TAB, path: "notes/a.md", mode: "source", content: "hello", saved: "hello" }), fileTab({ id: "t2", path: "notes/b.md", mode: "source", content: "kept", saved: "kept" })]);
    const peek = deferred<FileResponse>();
    const readStream = vi.spyOn(api, "readStream").mockImplementation(() => peek.promise);
    const opening = openInPane(PANE, "notes/odd.xyz");
    await vi.waitFor(() => expect(readStream).toHaveBeenCalled());
    raiseCloseBarrier(OP, PAGE);
    peek.resolve({ path: "notes/odd.xyz", content: "plain text", mtime: 2, mtime_ns: "2", writable: true } as FileResponse);
    await opening;

    expect({ tabs: (layout.nodes[PANE] as LeafNode).tabs.map((t) => t.id), reads: readStream.mock.calls.length }).toEqual({ tabs: [TAB, "t2"], reads: 1 });
  });

  test("opens the file when no close froze the pane", async () => {
    resetLayout([fileTab({ id: TAB, path: "notes/a.md", mode: "source", content: "hello", saved: "hello" })]);
    const readStream = vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/odd.xyz", content: "plain text", mtime: 2, mtime_ns: "2", writable: true } as FileResponse);
    await openInPane(PANE, "notes/odd.xyz");

    expect({ paths: (layout.nodes[PANE] as LeafNode).tabs.map((t) => (t.kind === "file" ? t.path : t.id)), read: readStream.mock.calls.length > 1 }).toEqual({
      paths: ["notes/a.md", "notes/odd.xyz"],
      read: true,
    });
  });
});
