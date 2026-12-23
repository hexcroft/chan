// @vitest-environment jsdom
//
// The tab module's routes for a tab a hub holds: the person's whole-text
// writes and the person's strip go through the hub, a load that meets input
// in progress leaves it, a hub tab never becomes a board, a save as a new
// draft lets it go, and it takes no live session. A legacy tab beside it
// takes a save's strip, a conflict's answer and a sibling's save as it
// always has. Each hub's pump dials a fake document socket behind the
// transport's factory.

import { ChangeSet, EditorState, type Extension } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { answer, goLive, installDocSockets, land, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { draftPath } from "../__tests__/drafts";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { sourceCaretForRenderedCaret } from "../editor/caret_mapping";
import { acquireDocSession, isDocSyncEligible, resetDocSyncForTests } from "./docSync.svelte";
import { resetDraftsForTests } from "./drafts.svelte";
import { editorToolsPrefs } from "./editorTools.svelte";
import { setNotifyHandler } from "./notify.svelte";
import type { Mirror } from "./replica/mirror";
import { loadReplica, queueOf } from "./replica/replica";
import { localEditRevision } from "./recoveryCopies.svelte";
import { pumpFor, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import {
  beginMissingFileReopen,
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  conflictDialog,
  dismissConflict,
  endMissingFileReopen,
  isDirty,
  openInPane,
  refreshTabFromDisk,
  reloadConflictedTab,
  saveGoneDraftAsNewDraft,
  saveTab,
  setMode,
  setTabContentByPerson,
  stripTabTrailingWhitespace,
  toggleActiveFileTabMode,
  type FileTab,
} from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const CAP = 2097152;
const TAB = "hub-tab";
const SIB = "sibling-tab";
const PATH = "notes/a.md";

let views: EditorView[] = [];
let notes: string[] = [];

/// A document socket that is never answered: an acquired session dials it
/// and waits.
class QuietSocket {
  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {}
  send(): void {}
  close(): void {
    this.readyState = 3;
  }
}

beforeEach(() => {
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
  for (const view of views.splice(0)) view.destroy();
  document.body.innerHTML = "";
  cancelPaneMode();
  dismissConflict();
  resetDocSyncForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  resetTabDocsForTests();
  localStorage.clear();
  editorToolsPrefs.stripTrailingWhitespaceOnSave = false;
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  resetDraftsForTests();
});

function blank(id: string, path = PATH, over: Partial<FileTab> = {}): FileTab {
  return fileTab({ id, path, content: "", saved: "", mode: "source", ...over });
}

async function load(id: string, content: string, extra: Partial<FileResponse> = {}) {
  vi.spyOn(api, "readStream").mockResolvedValue(answer(readTab(id)!.path, content, extra));
  return refreshTabFromDisk(id);
}

function hubOf(id: string): Mirror {
  const doc = tabDocFor(id);
  if (doc === undefined || doc === "legacy") throw new Error(`tab ${id} holds no hub: ${String(doc)}`);
  return doc;
}

/// A hub over `text`, whose load bound a pump that has dialed and waits for the server's answer.
async function install(id: string, text: string, extra: Partial<FileResponse> = {}): Promise<Mirror> {
  expect(await load(id, text, extra)).toBe("installed");
  expect(pumpFor(id), "the load bound a pump").toBeDefined();
  return hubOf(id);
}

function queue(hub: Mirror) {
  return queueOf(hub.replica()).map(({ client, seq }) => ({ client, seq }));
}

/// An editor view on the hub whose composition the test sets, with
/// `extensions` besides the hub's.
function openView(hub: Mirror, extensions: Extension[] = []): { view: EditorView; ime: { composing: boolean } } {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [...extensions, hub.extension()] }), parent });
  const ime = { composing: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => ime.composing });
  views.push(view);
  return { view, ime };
}

describe("the person's whole-text write", () => {
  test("is taken by the hub with its line ends made LF, as an edit of only what differs", async () => {
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "a\nc");

    expect(setTabContentByPerson(readTab(TAB)!, "a\r\nb\r\nc")).toBe("applied");

    const q = queueOf(hub.replica());
    expect({ text: hub.text(), content: readTab(TAB)!.content, queued: q.length }).toEqual({ text: "a\nb\nc", content: "a\nb\nc", queued: 1 });
    expect(q[0]!.changes.toJSON()).toEqual([2, [0, "b", ""], 1]);
  });

  test("a lone carriage return is a line end too", async () => {
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "a\nc");

    expect(setTabContentByPerson(readTab(TAB)!, "a\rb\rc")).toBe("applied");

    expect(hub.text()).toBe("a\nb\nc");
  });

  test("is refused while a view composes, when it inserts, and nothing changes", async () => {
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "abc");
    openView(hub).ime.composing = true;

    expect(setTabContentByPerson(readTab(TAB)!, "xyz")).toBe("refused");

    expect({ text: hub.text(), content: readTab(TAB)!.content, queue: queue(hub) }).toEqual({ text: "abc", content: "abc", queue: [] });
  });

  // A guard: a tab with no hub takes the text as it always has, line ends
  // and all.
  test("on a legacy tab writes the text as given and answers applied", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "a\r\nc");

    expect(setTabContentByPerson(readTab(TAB)!, "a\r\nb\r\nc")).toBe("applied");

    expect({ doc: tabDocFor(TAB), content: readTab(TAB)!.content }).toEqual({ doc: "legacy", content: "a\r\nb\r\nc" });
  });
});

describe("the person's edit of a hub tab with no view, counted for the tab's lifetime", () => {
  const counted = (): number => localEditRevision(readTab(TAB)!.tabLifetimeId);

  test("a whole-text write that changes the text moves the count; one of the text the hub holds, and one refused, do not", async () => {
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "abc");
    const before = counted();
    const same = { result: setTabContentByPerson(readTab(TAB)!, "abc"), count: counted() };
    const changed = { result: setTabContentByPerson(readTab(TAB)!, "abcd"), count: counted() };
    openView(hub).ime.composing = true;
    const refused = { result: setTabContentByPerson(readTab(TAB)!, "xyz"), count: counted() };

    expect({ same, changed, refused, text: hub.text() }).toEqual({
      same: { result: "applied", count: before },
      changed: { result: "applied", count: before + 1 },
      refused: { result: "refused", count: before + 1 },
      text: "abcd",
    });
  });

  test("a strip that deletes whitespace moves the count; one with nothing to delete does not", async () => {
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "a  \nb");
    const before = counted();
    const stripped = { result: stripTabTrailingWhitespace(readTab(TAB)!), count: counted() };
    const again = { result: stripTabTrailingWhitespace(readTab(TAB)!), count: counted() };

    expect({ stripped, again, text: hub.text() }).toEqual({
      stripped: { result: "applied", count: before + 1 },
      again: { result: "applied", count: before + 1 },
      text: "a\nb",
    });
  });

  test("an engine step the hub takes moves nothing", async () => {
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "ab");
    const before = counted();
    hub.applyStep({
      replica: loadReplica({ workspaceWindow: true, draft: false, editableText: true, content: "abc", authorityEpoch: null,
        authorityVersion: null, mtimeNs: null, maxEditableBytes: CAP }, "engine"),
      viewChange: ChangeSet.of({ from: 2, insert: "c" }, 2),
      outcome: "applied",
    });

    expect({ text: readTab(TAB)!.content, count: counted() }).toEqual({ text: "abc", count: before });
  });
});

describe("the strip a save writes back", () => {
  // A legacy tab sends the stripped text and takes it once the write lands,
  // and keeps its text when the write fails.
  test.each([
    ["fails", false],
    ["lands", true],
  ])("in a page opted out of live sync, a write that %s leaves a legacy tab as it always has", async (_what, lands) => {
    localStorage.setItem("chan.docsync", "0");
    editorToolsPrefs.stripTrailingWhitespaceOnSave = true;
    resetLayout([blank(TAB)]);
    expect(await load(TAB, "ab")).toBe("installed");
    expect(setTabContentByPerson(readTab(TAB)!, "ab ")).toBe("applied");
    const write = vi.spyOn(api, "write");
    if (lands) write.mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    else write.mockRejectedValue(new Error("offline"));

    const saving = saveTab(readTab(TAB)!);
    if (lands) await saving;
    else await expect(saving).rejects.toThrow("offline");

    const t = readTab(TAB)!;
    const doc = tabDocFor(TAB);
    expect({ hub: doc !== undefined && doc !== "legacy", put: write.mock.calls.map((call) => call[1]), saved: t.saved, content: t.content,
      dirty: isDirty(t) }).toEqual({
      hub: false, put: ["ab"], saved: "ab", content: lands ? "ab" : "ab ", dirty: !lands,
    });
  });
});

describe("a strip while another writer's whitespace lies inside a live preedit", () => {
  // A space and a line break put between `n` and `ih` of a view's `nih`
  // are not the composition's, so the space is the file's trailing
  // whitespace: the strip deletes it, and the composition's end then
  // replaces `n` and `ih` alone.
  const ARRIVALS: Array<[string, (hub: Mirror, other: EditorView) => void]> = [
    ["another view of the tab types it", (_hub, other) => other.dispatch({ changes: { from: 2, insert: " \n" }, userEvent: "input.type" })],
    ["an engine step brings it", (hub) => hub.applyStep({
      replica: loadReplica({ workspaceWindow: true, draft: false, editableText: true, content: "an \nihb", authorityEpoch: null,
        authorityVersion: null, mtimeNs: null, maxEditableBytes: CAP }, "engine"),
      viewChange: ChangeSet.of({ from: 2, insert: " \n" }, 5),
      outcome: "applied",
    })],
  ];

  /// A hub tab on `ab`, a view composing `nih` at 1, and ` \n` put between
  /// its `n` and `ih` by `arrive`: T is `an \nihb`.
  async function split(arrive: (hub: Mirror, other: EditorView) => void): Promise<{ hub: Mirror; view: EditorView; ime: { composing: boolean } }> {
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "ab");
    const other = openView(hub).view;
    const { view, ime } = openView(hub);
    ime.composing = true;
    view.dispatch({ changes: { from: 1, insert: "nih" }, userEvent: "input.type.compose" });
    arrive(hub, other);
    expect({ text: hub.text(), content: readTab(TAB)!.content }).toEqual({ text: "an \nihb", content: "an \nihb" });
    return { hub, view, ime };
  }

  /// The composition cancelled, and frames for the view to take what it
  /// held.
  async function cancel(view: EditorView, ime: { composing: boolean }): Promise<void> {
    view.dispatch({ changes: { from: 1, to: 4, insert: "" }, userEvent: "input.type.compose" });
    ime.composing = false;
    for (let i = 0; i < 3; i += 1) await new Promise((resolve) => requestAnimationFrame(() => setTimeout(resolve, 0)));
  }

  test.each(ARRIVALS)("Remove trailing whitespace, when %s, applies, and the composition's cancel then leaves the line break alone", async (_what, arrive) => {
    const { hub, view, ime } = await split(arrive);

    const result = stripTabTrailingWhitespace(readTab(TAB)!);
    const stripped = { text: hub.text(), content: readTab(TAB)!.content };
    await cancel(view, ime);

    expect({ result, stripped, ended: { text: hub.text(), content: readTab(TAB)!.content, view: view.state.doc.toString() } }).toEqual({
      result: "applied",
      stripped: { text: "an\nihb", content: "an\nihb" },
      ended: { text: "a\nb", content: "a\nb", view: "a\nb" },
    });
  });
});

describe("a conflict's answer over a tab with no hub", () => {
  const server = (content: string, extra: Partial<FileResponse> = {}) =>
    answer(PATH, content, { mtime_ns: "2000000000", authority_version: 4, authority_epoch: "object-2", disk_conflicted: false, ...extra });

  test.each([
    ["no entry", async () => {}],
    ["a legacy entry", async () => {
      await load(TAB, "mine\r\n", { mtime_ns: "100", authority_version: 3, authority_epoch: "object-1", disk_conflicted: true,
        conflict_disk_mtime_ns: "200", conflict_disk_side: "side@200" });
    }],
  ])("a tab with %s takes the answer on the legacy path and gets no hub", async (_what, prepare) => {
    resetLayout([blank(TAB, PATH, { content: "mine", saved: "mine", savedMtimeNs: "100", authorityVersion: 3, authorityEpoch: "object-1",
      diskConflicted: true, diskConflictMtimeNs: "200", diskConflictSide: "side@200" })]);
    await prepare();
    const before = tabDocFor(TAB);
    Object.assign(conflictDialog, {
      open: true, kind: "classic", tabId: TAB, path: PATH, currentMtime: 1, currentMtimeNs: "100",
      currentAuthorityVersion: 3, currentAuthorityEpoch: "object-1", diskConflicted: true,
    });
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(server("theirs"));

    await reloadConflictedTab();

    expect({ doc: tabDocFor(TAB), content: readTab(TAB)!.content }).toEqual({ doc: before, content: "theirs" });
  });
});

describe("a re-open of a missing hub tab as another file", () => {
  test("while a view composes over the tab's text ends as edited: the tab keeps its path, kind, mode, text and hub", async () => {
    const pane = resetLayout([blank(TAB)]);
    const hub = await install(TAB, "mine");
    readTab(TAB)!.fileMissing = { path: PATH, fragment: null };
    openView(hub).ime.composing = true;
    const before = { path: readTab(TAB)!.path, kind: readTab(TAB)!.fileKind, mode: readTab(TAB)!.mode, content: readTab(TAB)!.content };
    const read = vi.spyOn(api, "readStream").mockResolvedValue(answer("notes/b.md", "theirs"));
    read.mockClear();

    // The re-open the missing state's Open runs, the person having agreed
    // to replace the text.
    beginMissingFileReopen(TAB, "open", true);
    await openInPane(pane.id, "notes/b.md");
    endMissingFileReopen(TAB);

    const t = readTab(TAB)!;
    expect({ reads: read.mock.calls.map((call) => call[0]), tabs: pane.tabs.map((tab) => tab.id) }).toEqual({ reads: ["notes/b.md"], tabs: [TAB] });
    expect({ path: t.path, kind: t.fileKind, mode: t.mode, content: t.content, missing: t.fileMissing !== null, doc: tabDocFor(TAB), text: hub.text(),
      queue: queue(hub) }).toEqual({ ...before, missing: true, doc: hub, text: "mine", queue: [] });
    expect(notes).toContain("Re-open of notes/b.md was not applied: the tab's editor held input in progress. The tab keeps its text.");
  });

  // The re-open begins over an idle hub, so it reads; a view that starts
  // composing before the answer is still never moved under.
  test("with a view that starts composing once the read is out ends as edited: the tab keeps its path, kind, mode, text and hub", async () => {
    const pane = resetLayout([blank(TAB)]);
    const hub = await install(TAB, "mine");
    readTab(TAB)!.fileMissing = { path: PATH, fragment: null };
    const { ime } = openView(hub);
    const before = { path: readTab(TAB)!.path, kind: readTab(TAB)!.fileKind, mode: readTab(TAB)!.mode, content: readTab(TAB)!.content };
    const read = vi.spyOn(api, "readStream").mockImplementation(async () => {
      ime.composing = true;
      return answer("notes/b.md", "theirs");
    });
    read.mockClear();

    beginMissingFileReopen(TAB, "open", true);
    await openInPane(pane.id, "notes/b.md");
    endMissingFileReopen(TAB);

    const t = readTab(TAB)!;
    expect({ reads: read.mock.calls.map((call) => call[0]), tabs: pane.tabs.map((tab) => tab.id) }).toEqual({ reads: ["notes/b.md"], tabs: [TAB] });
    expect({ path: t.path, kind: t.fileKind, mode: t.mode, content: t.content, missing: t.fileMissing !== null, doc: tabDocFor(TAB), text: hub.text(),
      queue: queue(hub) }).toEqual({ ...before, missing: true, doc: hub, text: "mine", queue: [] });
    expect(notes).toContain("Re-open of notes/b.md was not applied: the tab's editor held input in progress. The tab keeps its text.");
  });
});

describe("a Reload over a hub whose view starts composing once the read is out", () => {
  // The Reload begins over an idle hub whose edit the server has confirmed,
  // so it reads with the tab read-only; a composition that starts before the
  // answer still keeps the hub as one live when the Reload began does. Each
  // text here may not have a hub, so taking it would retire the hub under
  // the composition.
  const unheld: Array<[string, string, Partial<FileResponse>, () => void]> = [
    ["over the hub's budget", "disk text", { max_editable_bytes: 4 }, () => {}],
    ["with a carriage return", "disk\r\ntext", {}, () => {}],
    ["read in a page that has opted out of live sync since", "disk text", {}, () => localStorage.setItem("chan.docsync", "0")],
  ];

  test.each(unheld)("of text %s ends as edited and leaves the hub, its text, its queue and the tab's text", async (_what, text, extra, before) => {
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "one");
    goLive();
    expect(setTabContentByPerson(readTab(TAB)!, "one two")).toBe("applied");
    await turns();
    const queued = queue(hub);
    land();
    await turns();
    const { ime } = openView(hub);
    const kept = { text: hub.text(), queue: queue(hub), replica: hub.replica() };
    expect({ queued: queued.length, settled: pumpFor(TAB)!.settledNow() }).toEqual({ queued: 1, settled: true });
    vi.spyOn(api, "readStream").mockImplementation(async () => {
      ime.composing = true;
      return answer(PATH, text, extra);
    });
    before();

    expect(await refreshTabFromDisk(TAB)).toBe("edited");

    expect({ doc: tabDocFor(TAB), retired: hub.retired, text: hub.text(), queue: queue(hub), replica: hub.replica(), content: readTab(TAB)!.content })
      .toEqual({ doc: hub, retired: false, ...kept, content: "one two" });
    expect(notes).toEqual([`Reload of ${PATH} was not applied: the tab's editor held input in progress. The tab keeps its text.`]);
  });
});

describe("a save mirrored to another tab of the same path", () => {
  test("gives a legacy sibling the text and no hub", async () => {
    resetLayout([blank(TAB, PATH, { content: "new", saved: "old", savedMtimeNs: "1" }), blank(SIB)]);
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });

    await saveTab(readTab(TAB)!);

    expect({ origin: tabDocFor(TAB), sibling: tabDocFor(SIB), content: readTab(SIB)!.content }).toEqual({ origin: undefined, sibling: undefined, content: "new" });
  });
});

describe("a hub tab never becomes a board", () => {
  /// A hub tab in source mode, renamed to a drawing's path.
  async function renamedHub(): Promise<Mirror> {
    resetLayout([blank(TAB, "boards/a.json")]);
    const hub = await install(TAB, "{}");
    readTab(TAB)!.path = "boards/a.excalidraw";
    return hub;
  }

  test("setMode refuses canvas for it", async () => {
    await renamedHub();

    setMode(readTab(TAB)!, "canvas");

    expect(readTab(TAB)!.mode).toBe("source");
  });

  test("the mode toggle leaves it in source", async () => {
    const hub = await renamedHub();

    toggleActiveFileTabMode();

    expect({ mode: readTab(TAB)!.mode, doc: tabDocFor(TAB) }).toEqual({ mode: "source", doc: hub });
  });

  // A guard: a legacy tab on a drawing's path toggles to its board.
  test("a legacy tab on a drawing's path toggles to canvas", async () => {
    resetLayout([blank(TAB, "boards/a.excalidraw", { content: "{}", saved: "{}" })]);

    toggleActiveFileTabMode();
    expect(readTab(TAB)!.mode).toBe("canvas");
    setMode(readTab(TAB)!, "source");
    setMode(readTab(TAB)!, "canvas");
    expect(readTab(TAB)!.mode).toBe("canvas");
  });

  test("a Wysiwyg tab renamed to a drawing's path leaves Wysiwyg with its caret mapped past an image", async () => {
    const text = "![x](p.png)tail";
    resetLayout([fileTab({ id: TAB, path: "boards/a.excalidraw", mode: "wysiwyg", content: text, saved: text, caret: { from: 11, to: 11 } })]);

    toggleActiveFileTabMode();

    const mapped = sourceCaretForRenderedCaret(text, { from: 11, to: 11 });
    expect(mapped).not.toEqual({ from: 11, to: 11 });
    expect({ mode: readTab(TAB)!.mode, caret: readTab(TAB)!.caret }).toEqual({ mode: "source", caret: mapped });
  });
});

describe("a save as a new draft", () => {
  test("retires the tab's hub, and the tab is legacy on the draft with its text", async () => {
    const gone = draftPath("untitled-9");
    const fresh = draftPath("untitled-10");
    resetLayout([blank(TAB)]);
    const hub = await install(TAB, "# Draft\n\nwords\n");
    Object.assign(readTab(TAB)!, { path: gone, fileMissing: { path: gone, fragment: null } });
    vi.spyOn(api, "createDraft").mockResolvedValue({ path: fresh, name: "untitled-10" });
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 12, mtime_ns: "12" });
    vi.spyOn(api, "listDrafts").mockResolvedValue({ drafts: [], warnings: [] });

    expect(await saveGoneDraftAsNewDraft(TAB)).toBe(true);

    expect({ doc: tabDocFor(TAB), retired: hub.retired, path: readTab(TAB)!.path, content: readTab(TAB)!.content })
      .toEqual({ doc: "legacy", retired: true, path: fresh, content: "# Draft\n\nwords\n" });
  });
});

describe("a hub tab takes no live session", () => {
  beforeEach(() => {
    localStorage.setItem("chan.docsync", "1");
    setSocketFactory((url) => new QuietSocket(url) as unknown as WebSocket);
  });

  // A load leaves an entry, a hub or "legacy", and a tab with one takes no session. A tab nothing loaded has none: the control that the answer can be yes.
  test("its eligibility for one is false, as is that of a tab a load left legacy", async () => {
    resetLayout([blank(TAB), blank(SIB, "notes/b.md"), blank("unloaded-tab", "notes/c.md")]);
    await install(TAB, "text");
    await load(SIB, "a\r\nb");

    expect({ hub: isDocSyncEligible(readTab(TAB)!), legacy: isDocSyncEligible(readTab(SIB)!), unloaded: isDocSyncEligible(readTab("unloaded-tab")!) })
      .toEqual({ hub: false, legacy: false, unloaded: true });
  });

  test("acquiring one for it answers none", async () => {
    resetLayout([blank(TAB), blank(SIB, "notes/b.md")]);
    await install(TAB, "text");
    await load(SIB, "a\r\nb");

    expect({ hub: acquireDocSession(readTab(TAB)!), legacy: acquireDocSession(readTab(SIB)!) !== null }).toEqual({ hub: null, legacy: true });
  });
});
