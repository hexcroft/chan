// @vitest-environment jsdom
//
// A pumped tab's text is its pump's to write and to answer for. Each classic path that writes a tab's text (the autosave debounce, the rearm at the end of a close's hold, an autosave timer as it comes due, a close's own save), and each that judges a tab by its own fields (a Reload's read or answer, a watcher's word that the file changed, a resolution's answer), reads the tab's pump first, by its binding and its reading, and takes nothing from the tab's saved text or its marks. A classic tab beside it goes on as it always has. Through the real tab, registry and sync modules, with the document socket a fake behind the transport's factory and the sync route a stub of `api.docSync`.

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
// The app's store loads the close controller at startup: a close in a page without it would wait on its import.
import "./closePreflight.svelte";
import { diskState, flushFrame, hello, peer, resume } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, L1, land, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import type { Mirror } from "./replica/mirror";
import { pumpBindingOf, pumpFor, replicaReadingOf, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import {
  classicAutosaveDue,
  clearRecentlyClosedTabsForTest,
  closeTab,
  flagExternalChange,
  forceReloadFromDisk,
  holdClassicWrites,
  holdsUnsavedText,
  markTabFileMissing,
  refreshTabFromDisk,
  releaseClassicWrites,
  saveTab,
  scheduleAutosave,
  setTabContentByPerson,
} from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const CLASSIC = "classic-tab";
const OTHER_PATH = "notes/b.md";

let notes: string[] = [];
let views: EditorView[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
  for (const view of views.splice(0)) view.destroy();
  if (confirmState.open) resolveConfirm(false);
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

function hubOf(id = TAB): Mirror {
  const doc = tabDocFor(id);
  if (doc === undefined || doc === "legacy") throw new Error(`tab ${id} holds no hub: ${String(doc)}`);
  return doc;
}

/// The layout's two tabs loaded: a classic one of OTHER_PATH, read while the page had opted out of live sync, and a pumped one of PATH whose socket is live.
async function bothKinds(extra: Partial<FileResponse> = {}): Promise<void> {
  localStorage.setItem("chan.docsync", "0");
  resetLayout([blank(CLASSIC, OTHER_PATH), blank(TAB)]);
  await load(CLASSIC, "hello\n");
  localStorage.removeItem("chan.docsync");
  await load(TAB, "hello\n", extra);
  expect({ classic: tabDocFor(CLASSIC), pumped: pumpBindingOf(readTab(TAB)!) !== null }).toEqual({ classic: "legacy", pumped: true });
  goLive();
  await turns();
}

/// A pumped tab of PATH alone, its socket live.
async function pumped(extra: Partial<FileResponse> = {}): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n", extra);
  expect(pumpBindingOf(readTab(TAB)!), "the load bound a pump").not.toBeNull();
  goLive();
  await turns();
}

/// An edit of the person's, read by a pump at the end of the turn.
async function edit(text: string, id = TAB): Promise<void> {
  expect(setTabContentByPerson(readTab(id)!, text)).toBe("applied");
  await turns();
}

/// Every whole-text write and every exchange on the sync route from here on.
function writers() {
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
  const sync = vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames: [hello(), resume(1, L1), ...diskState(), flushFrame(false)] } });
  return {
    writes: () => write.mock.calls.map((call) => [call[0], call[1]]),
    syncs: () => sync.mock.calls.length,
  };
}

/// An editor view on the hub, whose composition the test sets.
function openView(hub: Mirror): { composing: boolean } {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
  const ime = { composing: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => ime.composing });
  views.push(view);
  return ime;
}

describe("the classic autosave", () => {
  test("is not due for a pumped tab that holds unconfirmed text, and is for a classic tab that holds unsaved text", async () => {
    await bothKinds();
    await edit("hello!\n");
    await edit("hello!\n", CLASSIC);

    expect({
      pumped: { unsaved: holdsUnsavedText(readTab(TAB)!), due: classicAutosaveDue(readTab(TAB)!) },
      classic: { unsaved: holdsUnsavedText(readTab(CLASSIC)!), due: classicAutosaveDue(readTab(CLASSIC)!) },
    }).toEqual({ pumped: { unsaved: true, due: false }, classic: { unsaved: true, due: true } });
  });

  test.each([
    ["no timer for a pumped tab that holds unconfirmed text", 0, TAB],
    ["one timer for a classic tab that holds unsaved text", 1, CLASSIC],
  ] as const)("is armed by %s at the end of a close's hold", async (_name, armed, id) => {
    await bothKinds();
    await edit("hello!\n", id);
    holdClassicWrites("op-hold", [readTab(id)!.tabLifetimeId]);
    const before = vi.getTimerCount();

    releaseClassicWrites("op-hold");

    expect(vi.getTimerCount() - before).toBe(armed);
  });

  test("writes nothing and asks the pump nothing when a timer armed for a pumped tab comes due, and writes a classic tab's text whole", async () => {
    await bothKinds();
    await edit("hello!\n");
    await edit("hello!\n", CLASSIC);
    const out = writers();

    scheduleAutosave("pane-test", TAB);
    scheduleAutosave("pane-test", CLASSIC);
    await vi.advanceTimersByTimeAsync(2_000);

    expect({ writes: out.writes(), syncs: out.syncs(), pushes: lastDocSocket().pushes().length }).toEqual({ writes: [[OTHER_PATH, "hello!\n"]], syncs: 0, pushes: 1 });
  });
});

describe("a close of a pumped tab that holds unconfirmed text", () => {
  test("runs no save of its own before it asks: nothing is written whole, and no exchange asks the server to flush", async () => {
    await pumped();
    await edit("hello!\n");
    const out = writers();

    const closing = closeTab("pane-test", TAB);
    for (let i = 0; i < 40 && !confirmState.open; i += 1) await vi.advanceTimersByTimeAsync(100);
    const asked = confirmState.open;
    resolveConfirm(false);
    await closing;

    expect({ asked, writes: out.writes(), syncs: out.syncs(), open: readTab(TAB) !== undefined }).toEqual({ asked: true, writes: [], syncs: 0, open: true });
  });
});

describe("an explicit Save of a pumped tab that the pump answers saved", () => {
  // The marks are a classic writer's: a pumped tab carries none past its load, and only a load ends one put on it since.
  test("ends nothing but the tab's load error: the unsaved mark and the push in doubt a classic writer left are not the pump's to end", async () => {
    await pumped();
    Object.assign(readTab(TAB)!, { unresolvedLiveSave: true, unresolvedLivePush: true, error: "file is still loading" });
    const out = writers();

    await saveTab(readTab(TAB)!);

    const t = readTab(TAB)!;
    expect({ syncs: out.syncs(), status: replicaReadingOf(t)?.status, error: t.error, mark: t.unresolvedLiveSave, inDoubt: t.unresolvedLivePush })
      .toEqual({ syncs: 1, status: "saved", error: null, mark: true, inDoubt: true });
  });
});

describe("Reload from disk of a pumped tab whose disk write the server failed", () => {
  test("asks before it replaces the tab's text: the pump's reading says the text is in no file", async () => {
    await pumped();
    await edit("hello!\n");
    land();
    await turns();
    vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames: [hello(), resume(2, L1), flushFrame(true, "EIO")] } });
    await saveTab(readTab(TAB)!);
    const failed = { flushError: replicaReadingOf(readTab(TAB)!)?.flushError, unsaved: holdsUnsavedText(readTab(TAB)!) };
    const resolve = vi.spyOn(api, "resolveSessionConflict");

    const reloading = forceReloadFromDisk(TAB);
    await turns();
    const asked = confirmState.open;
    resolveConfirm(false);
    await reloading;

    expect({ failed, asked, resolves: resolve.mock.calls.length, content: readTab(TAB)!.content })
      .toEqual({ failed: { flushError: "EIO", unsaved: true }, asked: true, resolves: 0, content: "hello!\n" });
  });
});

describe("a pumped tab marked as missing its file", () => {
  test("names no text to look for once the person emptied it, whatever its load read", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello there\n");
    expect(pumpBindingOf(readTab(TAB)!), "the load bound a pump").not.toBeNull();
    goLive();
    await turns();
    vi.spyOn(api, "search").mockResolvedValue([]);
    await edit("");
    land();
    await turns();
    const before = { text: readTab(TAB)!.content, loaded: readTab(TAB)!.saved };

    markTabFileMissing(TAB);

    expect({ before, missing: readTab(TAB)!.fileMissing }).toEqual({
      before: { text: "", loaded: "hello there\n" },
      missing: { path: PATH, fragment: null },
    });
  });
});

describe("a classic tab marked as missing its file", () => {
  test("names its saved text to look for where the person emptied it (control)", () => {
    resetLayout([fileTab({ id: TAB, path: PATH, content: "", saved: "hello there\n" })]);
    vi.spyOn(api, "search").mockResolvedValue([]);

    markTabFileMissing(TAB);

    expect(readTab(TAB)!.fileMissing).toEqual({ path: PATH, fragment: "hello there" });
  });
});

describe("a watcher's word that the file changed", () => {
  test("raises no changed-on-disk state on a pumped tab, whose server brings the change, and raises a classic tab's", async () => {
    await bothKinds();

    flagExternalChange(TAB);
    flagExternalChange(CLASSIC);

    expect({ pumped: readTab(TAB)!.externalChange ?? false, classic: readTab(CLASSIC)!.externalChange ?? false }).toEqual({ pumped: false, classic: true });
  });
});

describe("a Reload of a pumped tab whose read is out", () => {
  /// A Reload of the tab whose read waits for `answer`.
  function reloadWithReadOut(): { loading: ReturnType<typeof refreshTabFromDisk>; answer(content: string): void } {
    let resolve: (r: FileResponse) => void = () => {};
    vi.spyOn(api, "readStream").mockReturnValue(new Promise<FileResponse>((r) => (resolve = r)));
    return { loading: refreshTabFromDisk(TAB), answer: (content) => resolve(answer(PATH, content)) };
  }

  test("installs over another writer's change that reached the tab meanwhile: text the server brought is no edit of the tab's", async () => {
    await pumped();
    const before = pumpBindingOf(readTab(TAB)!);
    const read = reloadWithReadOut();
    await turns();

    lastDocSocket().deliver(peer(6, { from: 0, insert: "peer " }, 1));
    await turns();
    const during = { content: readTab(TAB)!.content, saved: readTab(TAB)!.saved, unsaved: holdsUnsavedText(readTab(TAB)!) };
    read.answer("peer hello\n");
    const end = await read.loading;
    await turns();

    expect({ during, end, newLoad: pumpBindingOf(readTab(TAB)!) !== before, content: readTab(TAB)!.content, notes }).toEqual({
      during: { content: "peer hello\n", saved: "hello\n", unsaved: false },
      end: "installed", newLoad: true, content: "peer hello\n", notes: [],
    });
  });

  test("installs nothing over text the person typed meanwhile, which the server has not confirmed", async () => {
    await pumped();
    const before = pumpBindingOf(readTab(TAB)!);
    const read = reloadWithReadOut();
    await turns();

    await edit("hello typed\n");
    read.answer("hello\n");
    const end = await read.loading;

    expect({ end, sameLoad: pumpBindingOf(readTab(TAB)!) === before, content: readTab(TAB)!.content, notes }).toEqual({
      end: "edited", sameLoad: true, content: "hello typed\n",
      notes: [`Reload of ${PATH} was not applied: the tab was edited while it read. The tab keeps its text.`],
    });
  });

  test.each([
    ["the text the server holds for the tab", "hello!\n", false],
    ["other text than the server holds for the tab", "disk text\n", true],
  ])("and not applied over input in progress says the file changed only where the read found %s", async (_name, read, changed) => {
    await pumped();
    await edit("hello!\n");
    land();
    await turns();
    const ime = openView(hubOf());
    vi.spyOn(api, "readStream").mockImplementation(async () => {
      ime.composing = true;
      return answer(PATH, read);
    });

    const end = await refreshTabFromDisk(TAB);

    const t = readTab(TAB)!;
    expect({ end, saved: t.saved, content: t.content, changed: t.externalChange ?? false })
      .toEqual({ end: "edited", saved: "hello\n", content: "hello!\n", changed });
  });
});

describe("Reload from disk of a pumped tab, through the resolve route", () => {
  /// A pumped tab whose load read a disk conflict and whose pump holds it, with its Reload from disk agreed to and its request out: `answer` ends the request.
  async function reloadOut(): Promise<{ done: Promise<void>; answer(r: FileResponse): void }> {
    await pumped({ disk_conflicted: true, conflict_disk_mtime_ns: "200", conflict_disk_side: "side@200" });
    lastDocSocket().deliver({ type: "conflict", active: true, disk_mtime_ns: "200", disk_side: "side@200" });
    await turns();
    let finish: (r: FileResponse) => void = () => {};
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise((done) => (finish = done)));
    const done = forceReloadFromDisk(TAB);
    await turns();
    expect(confirmState.open, "the Reload asks first").toBe(true);
    resolveConfirm(true);
    await turns();
    expect(resolve).toHaveBeenCalledTimes(1);
    return { done, answer: (r) => finish(r) };
  }

  test("answered after the person typed and took the edit back takes nothing of the answer: the tab keeps its text and its own conflict state, and the status line says it was edited", async () => {
    const out = await reloadOut();
    await edit("hello!\n");
    await edit("hello\n");

    out.answer(answer(PATH, "disk text\n", { disk_conflicted: false }));
    await out.done;
    await turns();

    const t = readTab(TAB)!;
    expect({ content: t.content, conflicted: t.diskConflicted, changed: t.externalChange ?? false, said: notes.at(-1) }).toEqual({
      content: "hello\n", conflicted: true, changed: false,
      said: `Reload of ${PATH} was not applied: the tab was edited while it read. The tab keeps its text.`,
    });
  });

  test("answered that the file is gone takes no missing state, mark or line from the answer and says nothing: the pump attaches again and finds what the server holds", async () => {
    const out = await reloadOut();
    const before = docSockets.length;

    out.answer({ ...answer(PATH, "hello\n"), removed: true, mtime: null, mtime_ns: null });
    await out.done;
    await turns();

    const t = readTab(TAB)!;
    expect({
      missing: t.fileMissing, mark: t.unresolvedLiveSave ?? false, line: t.saveError ?? null, content: t.content,
      pump: pumpFor(TAB) !== undefined, dialed: docSockets.length - before, notes,
    }).toEqual({ missing: null, mark: false, line: null, content: "hello\n", pump: true, dialed: 1, notes: [] });
  });

  test("answered with an empty file leaves what the tab's load found on disk as its claim: a close of the tab, empty and saved, deletes no file", async () => {
    const out = await reloadOut();
    out.answer(answer(PATH, "", { disk_conflicted: false, authority_version: 2 }));
    await out.done;
    await turns();
    // The pump attaches again and takes what the server holds now: its conflict over, and the empty text.
    lastDocSocket().deliver(hello(), resume(1, L1), ...diskState(), peer(6, { from: 0, to: 6 }, 1));
    await turns();
    const t = readTab(TAB)!;
    const emptied = { content: t.content, unsaved: holdsUnsavedText(t), openedEmpty: t.openedEmpty };
    const remove = vi.spyOn(api, "remove").mockResolvedValue(undefined as never);

    await closeTab("pane-test", TAB);

    expect({ emptied, removes: remove.mock.calls.length, open: readTab(TAB) !== undefined })
      .toEqual({ emptied: { content: "", unsaved: false, openedEmpty: false }, removes: 0, open: false });
  });
});
