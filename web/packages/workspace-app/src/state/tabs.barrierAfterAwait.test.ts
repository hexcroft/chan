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
  saveGoneDraftAsNewDraft,
  saveInFlightOrFailed,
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
