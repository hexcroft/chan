// @vitest-environment jsdom
//
// The registry of the hubs that hold tabs' text: which loads give a tab a hub, what an install does with the entry it finds, what a load that installs nothing leaves, where a hub's publications land, when an entry goes and what its readers then see, and what the browser checks' probes read. Loads run through the tab module with the read stubbed, and each hub's pump dials a fake document socket behind the transport's factory.

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { flushSync } from "svelte";
// @ts-expect-error Svelte publishes no type for the effect and derived its rune transform compiles to.
import { derived, effect_root, get, user_effect } from "svelte/internal/client";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const created = vi.hoisted(() => [] as Array<{ hub: unknown; sinks: { text(t: string): void; caret(f: number, t: number): void } }>);

vi.mock("./replica/mirror", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./replica/mirror")>();
  return {
    ...actual,
    createMirror: (...args: Parameters<typeof actual.createMirror>) => {
      const hub = actual.createMirror(...args);
      created.push({ hub, sinks: args[2] });
      return hub;
    },
  };
});
vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { diskState, flushFrame, hello, resume } from "../__tests__/replicaPump";
import { answer, goLive, installDocSockets, L1, land, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { draftPath } from "../__tests__/drafts";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { setNotifyHandler } from "./notify.svelte";
import type { Mirror } from "./replica/mirror";
import { queueOf } from "./replica/replica";
import {
  pumpBindingOf,
  pumpFor,
  registerFocusProbe,
  replicaBudget,
  replicaReading,
  resetTabDocsForTests,
  tabDocFor,
} from "./tabDocs.svelte";
import {
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  closeFileTabAfterMove,
  closePane,
  closeTab,
  closeTabsInPane,
  commitPaneMode,
  enterPaneMode,
  layout,
  moveTab,
  paneMode,
  reconcileLayout,
  refreshTabFromDisk,
  registerPendingEditFlush,
  reorderTab,
  restoreLayout,
  saveTab,
  setTabContentByPerson,
  type FileTab,
  type LeafNode,
  type SplitNode,
  type Tab,
} from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const CAP = 2097152;
const TAB = "hub-tab";
const OTHER = "other-tab";

let views: EditorView[] = [];
let notes: string[] = [];

beforeEach(() => {
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
  for (const view of views.splice(0)) view.destroy();
  document.body.innerHTML = "";
  cancelPaneMode();
  vi.restoreAllMocks();
  resetTabDocsForTests();
  setSocketFactory(null);
  created.length = 0;
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
});

/// Reads `content` into tab `id` as a Reload does, with `extra` on the
/// answer.
async function load(id: string, content: string, extra: Partial<FileResponse> = {}) {
  vi.spyOn(api, "readStream").mockResolvedValue(answer(readTab(id)!.path, content, extra));
  return refreshTabFromDisk(id);
}

/// A clean tab with nothing loaded yet.
function blank(id: string, path: string, over: Partial<FileTab> = {}): FileTab {
  return fileTab({ id, path, content: "", saved: "", mode: "source", ...over });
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

/// What a hub holds, to compare before and after a step that must leave it: an install would put another replica in.
function held(hub: Mirror) {
  return { retired: hub.retired, text: hub.text(), queue: queue(hub), replica: hub.replica() };
}

/// A hub tab with one edit queued, which its pump has not sent: its socket is not answered.
async function hubWithEdit(id: string, text: string, edited: string): Promise<Mirror> {
  const hub = await install(id, text);
  expect(setTabContentByPerson(readTab(id)!, edited)).toBe("applied");
  await turns();
  expect(queue(hub)).toHaveLength(1);
  return hub;
}

/// A hub tab whose one edit the server has confirmed: its socket is live and nothing is queued.
async function hubWithLandedEdit(id: string, text: string, edited: string): Promise<Mirror> {
  const hub = await install(id, text);
  goLive();
  expect(setTabContentByPerson(readTab(id)!, edited)).toBe("applied");
  await turns();
  land();
  await turns();
  expect({ queue: queue(hub), settled: pumpFor(id)!.settledNow() }).toEqual({ queue: [], settled: true });
  return hub;
}

/// An editor view on the hub, whose composition the test sets.
function openView(hub: Mirror): { view: EditorView; ime: { composing: boolean } } {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
  const ime = { composing: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => ime.composing });
  views.push(view);
  return { view, ime };
}

function splitLayout(aTabs: Tab[], bTabs: Tab[]): void {
  const a: LeafNode = { kind: "leaf", id: "pane-a", tabs: aTabs, activeTabId: aTabs[0]?.id ?? null };
  const b: LeafNode = { kind: "leaf", id: "pane-b", tabs: bTabs, activeTabId: bTabs[0]?.id ?? null };
  const split: SplitNode = { kind: "split", id: "split-test", direction: "row", a: a.id, b: b.id, ratio: 0.5 };
  layout.rootId = split.id;
  layout.activePaneId = a.id;
  layout.nodes = { [a.id]: a, [b.id]: b, [split.id]: split };
  layout.focusColor = "blue";
}

function deferred<T>(): { promise: Promise<T>; resolve(v: T): void; reject(e: unknown): void } {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("which loads give a tab a hub", () => {
  const FINAL = [["1-byte", "a"], ["2-byte", "\u00e9"], ["3-byte", "\u65e5"], ["4-byte", "\u{1F600}"]] as const;

  test.each(FINAL)("text of exactly the cap in UTF-8 bytes, ending in a %s character, gets a hub", async (_width, last) => {
    const text = "x".repeat(16 - new TextEncoder().encode(last).length) + last;
    resetLayout([blank(TAB, "notes/a.md")]);

    const hub = await install(TAB, text, { max_editable_bytes: 16 });

    expect({ text: hub.text(), budget: hub.budget, content: readTab(TAB)!.content }).toEqual({ text, budget: 16, content: text });
  });

  test.each(FINAL)("text one byte over the cap, ending in a %s character, stays legacy", async (_width, last) => {
    const text = "x".repeat(17 - new TextEncoder().encode(last).length) + last;
    resetLayout([blank(TAB, "notes/a.md")]);

    expect(await load(TAB, text, { max_editable_bytes: 16 })).toBe("installed");

    expect({ doc: tabDocFor(TAB), content: readTab(TAB)!.content }).toEqual({ doc: "legacy", content: text });
  });

  const REJECTED: Array<[string, unknown]> = [
    ["missing", undefined], ["null", null], ["zero", 0], ["negative", -1], ["fractional", 1.5], ["NaN", NaN],
    ["Infinity", Infinity], ["-Infinity", -Infinity], ["past the safe integers", 2 ** 53], ["a string", "2097152"],
  ];

  test.each(REJECTED)("a cap that is %s is no budget, and the load stays legacy", async (_what, cap) => {
    resetLayout([blank(TAB, "notes/a.md")]);

    expect(replicaBudget(cap)).toBeNull();
    expect(await load(TAB, "text", { max_editable_bytes: cap as number })).toBe("installed");
    expect({ doc: tabDocFor(TAB), content: readTab(TAB)!.content }).toEqual({ doc: "legacy", content: "text" });
  });

  // A guard: the valid caps pass through as they are.
  test.each([1, CAP, Number.MAX_SAFE_INTEGER])("a cap of %s is the budget", (cap) => {
    expect(replicaBudget(cap)).toBe(cap);
  });

  test("storage whose read throws leaves the tab legacy", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("storage denied");
    });

    expect(await load(TAB, "text")).toBe("installed");

    expect({ doc: tabDocFor(TAB), content: readTab(TAB)!.content }).toEqual({ doc: "legacy", content: "text" });
  });

  test.each([
    ["a draft", { path: draftPath("untitled") }],
    ["a drawing in source mode", { path: "boards/a.excalidraw" }],
    ["a tab in canvas mode", { path: "boards/a.json", mode: "canvas" as const }],
    ["a path with no text", { path: "assets/logo.png" }],
  ])("%s stays legacy", async (_what, over) => {
    resetLayout([blank(TAB, over.path, over)]);

    expect(await load(TAB, "{}")).toBe("installed");

    expect({ doc: tabDocFor(TAB), content: readTab(TAB)!.content }).toEqual({ doc: "legacy", content: "{}" });
  });

  test("text with a carriage return stays legacy, with its line ends as they are", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);

    expect(await load(TAB, "a\r\nb")).toBe("installed");

    expect({ doc: tabDocFor(TAB), content: readTab(TAB)!.content }).toEqual({ doc: "legacy", content: "a\r\nb" });
  });
});

describe("a load's install, by the entry it finds", () => {
  test("no entry and an eligible text: a new hub holds the file's text, and the tab takes it with the file's tokens", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);

    const hub = await install(TAB, "file text", { mtime_ns: "77", authority_version: 3, authority_epoch: "e1" });

    const t = readTab(TAB)!;
    expect({ text: hub.text(), queue: queue(hub), content: t.content, saved: t.saved, token: t.savedMtimeNs,
      version: t.authorityVersion, epoch: t.authorityEpoch, loading: t.loading }).toEqual({
      text: "file text", queue: [], content: "file text", saved: "file text", token: "77", version: 3, epoch: "e1",
      loading: false,
    });
    expect(hub.replica().base).toEqual({ epoch: "e1", version: 3 });
  });

  test("a legacy entry and an eligible text: a new hub", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    await load(TAB, "a\r\nb");
    expect(tabDocFor(TAB)).toBe("legacy");

    const hub = await install(TAB, "a\nb");

    expect({ text: hub.text(), content: readTab(TAB)!.content }).toEqual({ text: "a\nb", content: "a\nb" });
  });

  test("a hub and an eligible text: the same hub takes the file in place, with a new replica", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await hubWithLandedEdit(TAB, "one", "one two");
    const client = hub.replica().clientId;

    expect(await load(TAB, "three", { max_editable_bytes: 64 })).toBe("installed");

    const t = readTab(TAB)!;
    expect(tabDocFor(TAB)).toBe(hub);
    expect({ retired: hub.retired, text: hub.text(), queue: queue(hub), budget: hub.budget, content: t.content,
      saved: t.saved }).toEqual({ retired: false, text: "three", queue: [], budget: 64, content: "three", saved: "three" });
    expect(hub.replica().clientId).not.toBe(client);
  });

  test("a hub and a text that may not have one: the hub retires and the tab is legacy with the file's text", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await install(TAB, "one");

    expect(await load(TAB, "one\r\ntwo")).toBe("installed");

    expect({ doc: tabDocFor(TAB), retired: hub.retired, content: readTab(TAB)!.content, saved: readTab(TAB)!.saved })
      .toEqual({ doc: "legacy", retired: true, content: "one\r\ntwo", saved: "one\r\ntwo" });
  });

  test("no entry and a text that may not have a hub: legacy", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);

    expect(await load(TAB, "x".repeat(17), { max_editable_bytes: 16 })).toBe("installed");

    expect(tabDocFor(TAB)).toBe("legacy");
  });

  test("in a page that has opted out of live sync since, a load retires a hub, leaves the tab legacy, and writes the file's text", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await install(TAB, "one");
    localStorage.setItem("chan.docsync", "0");

    expect(await load(TAB, "two")).toBe("installed");

    expect({ doc: tabDocFor(TAB), retired: hub.retired, content: readTab(TAB)!.content })
      .toEqual({ doc: "legacy", retired: true, content: "two" });
  });

  test("in a page that has opted out of live sync, a load of eligible text keeps a legacy entry, gives a tab with none a legacy one, and creates no hub", async () => {
    resetLayout([blank(TAB, "notes/a.md"), blank(OTHER, "notes/b.md")]);
    await load(TAB, "a\r\nb");
    localStorage.setItem("chan.docsync", "0");

    await load(TAB, "a\nb");
    await load(OTHER, "c");

    expect({ tab: tabDocFor(TAB), other: tabDocFor(OTHER), created: created.length }).toEqual({ tab: "legacy", other: "legacy", created: 0 });
  });
});

// Each load here runs over a hub the server has settled: a Reload of a tab that holds unconfirmed edits is not started.
describe("a load that installs nothing leaves the hub, its text and its queue as they were", () => {
  test("a load ended by a newer one, which then fails", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await hubWithLandedEdit(TAB, "one", "one two");
    const before = held(hub);
    const first = deferred<FileResponse>();
    const second = deferred<FileResponse>();
    vi.spyOn(api, "readStream").mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);

    const stale = refreshTabFromDisk(TAB);
    const newer = refreshTabFromDisk(TAB);
    first.resolve(answer("notes/a.md", "x\r\ny"));
    expect(await stale).toBe("ended");
    expect({ doc: tabDocFor(TAB), held: held(hub) }).toEqual({ doc: hub, held: before });
    second.reject(new Error("the link went down"));
    expect(await newer).toBe("failed");

    expect({ doc: tabDocFor(TAB), held: held(hub), content: readTab(TAB)!.content }).toEqual({ doc: hub, held: before, content: "one two" });
  });

  test("a load during which the person edited the text", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await hubWithLandedEdit(TAB, "one", "one two");
    vi.spyOn(api, "readStream").mockImplementation(async () => {
      setTabContentByPerson(readTab(TAB)!, "one two three");
      return answer("notes/a.md", "disk");
    });
    const typed = held(hub);

    expect(await refreshTabFromDisk(TAB)).toBe("edited");

    expect(tabDocFor(TAB)).toBe(hub);
    expect({ retired: hub.retired, text: hub.text(), queue: queue(hub) })
      .toEqual({ retired: false, text: "one two three", queue: [...typed.queue, { client: hub.replica().clientId, seq: 2 }] });
    expect(readTab(TAB)!.content).toBe("one two three");
  });

  test("a load that finds the file back under a missing tab's text and keeps the tab's", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await hubWithLandedEdit(TAB, "one", "one two");
    readTab(TAB)!.fileMissing = { path: "notes/a.md", fragment: null };
    const before = held(hub);

    expect(await load(TAB, "other")).toBe("kept");

    expect({ doc: tabDocFor(TAB), held: held(hub), content: readTab(TAB)!.content }).toEqual({ doc: hub, held: before, content: "one two" });
  });

  test("a load whose read finds no file marks nothing, and the pump checks the file", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await hubWithLandedEdit(TAB, "one", "one two");
    const before = held(hub);
    expect({ attached: before.replica.attachedClient, lineage: before.replica.lineageServer }).toEqual({ attached: before.replica.clientId, lineage: true });
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found"));

    expect(await refreshTabFromDisk(TAB)).toBe("missing");

    // The read marks nothing: the pump checks whether the file is gone, and the attempt its check ends detaches the replica, the rest of it as it was.
    const detached = { ...before.replica, attachedClient: null, lineageServer: false };
    expect({ doc: tabDocFor(TAB), held: held(hub), missing: readTab(TAB)!.fileMissing !== null, checking: replicaReading(TAB)?.checking })
      .toEqual({ doc: hub, held: { ...before, replica: detached }, missing: false, checking: true });
  });

  test("a load that fails", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await hubWithLandedEdit(TAB, "one", "one two");
    const before = held(hub);
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("the server went away"));

    expect(await refreshTabFromDisk(TAB)).toBe("failed");

    expect({ doc: tabDocFor(TAB), held: held(hub), content: readTab(TAB)!.content }).toEqual({ doc: hub, held: before, content: "one two" });
  });

  test("a load over a hub whose view is composing ends as edited and installs nothing", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await hubWithLandedEdit(TAB, "one", "one two");
    openView(hub).ime.composing = true;
    const before = held(hub);
    const t = readTab(TAB)!;
    const base = { saved: t.saved, token: t.savedMtimeNs };

    expect(await load(TAB, "disk", { mtime_ns: "99" })).toBe("edited");

    const after = readTab(TAB)!;
    expect({ doc: tabDocFor(TAB), held: held(hub), content: after.content, saved: after.saved, token: after.savedMtimeNs,
      banner: after.externalChange }).toEqual({ doc: hub, held: before, content: "one two", ...base, banner: true });
    expect(notes).toEqual(["Reload of notes/a.md was not applied: the tab's editor held input in progress. The tab keeps its text."]);
  });

  /// Each case: what the read finds that may not have a hub, and how.
  const unheld: Array<[string, string, Partial<FileResponse>, () => void]> = [
    ["over the cap", "disk text", { max_editable_bytes: 4 }, () => {}],
    ["with a carriage return", "disk\r\ntext", {}, () => {}],
    ["read in a page that has opted out of live sync since", "disk text", {}, () => localStorage.setItem("chan.docsync", "0")],
  ];

  test.each(unheld)("a load over a hub whose view is composing, of text %s, ends as edited and leaves the hub, its text, its queue and the tab's text", async (_what, text, extra, before) => {
    resetLayout([blank(TAB, "notes/a.md")]);
    const hub = await hubWithLandedEdit(TAB, "one", "one two");
    openView(hub).ime.composing = true;
    const kept = held(hub);
    before();

    expect(await load(TAB, text, extra)).toBe("edited");

    expect({ doc: tabDocFor(TAB), held: held(hub), content: readTab(TAB)!.content }).toEqual({ doc: hub, held: kept, content: "one two" });
  });
});

describe("a hub writes to the tab the layout holds now", () => {
  test("after a reorder, its text and its caret reach the copy, not the object it replaced", async () => {
    const pane = resetLayout([blank(TAB, "notes/a.md"), blank(OTHER, "notes/b.md")]);
    const hub = await install(TAB, "hello");
    const before = readTab(TAB)!;

    reorderTab(pane.id, TAB, 1);
    expect(readTab(TAB)).not.toBe(before);
    expect(setTabContentByPerson(before, "hello world")).toBe("applied");
    openView(hub).view.dispatch({ selection: { anchor: 3 } });

    expect({ content: readTab(TAB)!.content, caret: readTab(TAB)!.caret, old: before.content })
      .toEqual({ content: "hello world", caret: { from: 3, to: 3 }, old: "hello" });
  });

  test("after a move to another pane, its text and its caret reach the copy", async () => {
    splitLayout([blank(TAB, "notes/a.md")], [blank(OTHER, "notes/b.md")]);
    const hub = await install(TAB, "hello");
    const before = readTab(TAB)!;

    moveTab("pane-a", TAB, "pane-b");
    expect(readTab(TAB)).not.toBe(before);
    expect(setTabContentByPerson(before, "hello world")).toBe("applied");
    openView(hub).view.dispatch({ selection: { anchor: 2, head: 4 } });

    const pane = layout.nodes["pane-b"] as LeafNode;
    expect(pane.tabs.map((t) => t.id)).toContain(TAB);
    expect({ content: readTab(TAB)!.content, caret: readTab(TAB)!.caret, old: before.content })
      .toEqual({ content: "hello world", caret: { from: 2, to: 4 }, old: "hello" });
  });

  test("a hub whose tab id now names another tab, with its own hub, writes nothing to it", async () => {
    const pane = resetLayout([blank(TAB, "notes/a.md", { content: "x", saved: "x" }), blank(OTHER, "notes/b.md")]);
    const old = await install(TAB, "old text");
    const sinks = created.find((c) => c.hub === old)!.sinks;
    await closeTab(pane.id, TAB);
    expect(tabDocFor(TAB)).toBeUndefined();
    (layout.nodes[pane.id] as LeafNode).tabs.push(blank(TAB, "notes/a.md", { content: "x", saved: "x" }));
    const reused = await install(TAB, "new text");
    readTab(TAB)!.caret = { from: 1, to: 1 };

    sinks.text("stale text");
    sinks.caret(5, 7);

    expect(tabDocFor(TAB)).toBe(reused);
    expect({ content: readTab(TAB)!.content, caret: readTab(TAB)!.caret, text: reused.text() })
      .toEqual({ content: "new text", caret: { from: 1, to: 1 }, text: "new text" });
  });
});

describe("an entry lives exactly while its id is a file tab of the layout", () => {
  /// Two clean hub tabs, and a third with an edit queued: the survivor.
  async function three(place: (tabs: FileTab[]) => void): Promise<{ a: Mirror; b: Mirror; keep: Mirror }> {
    place([
      blank("a", "notes/a.md", { content: "x", saved: "x" }),
      blank("b", "notes/b.md", { content: "x", saved: "x" }),
      blank("keep", "notes/keep.md", { content: "x", saved: "x" }),
    ]);
    const a = await install("a", "a text");
    const b = await install("b", "b text");
    const keep = await hubWithEdit("keep", "keep", "keep this");
    return { a, b, keep };
  }

  function entries() {
    return { a: tabDocFor("a"), b: tabDocFor("b"), keep: tabDocFor("keep") };
  }

  test("a tab's close retires its hub and drops its entry; the others stay", async () => {
    let paneId = "";
    const { a, b, keep } = await three((tabs) => (paneId = resetLayout(tabs).id));
    const kept = held(keep);

    await closeTab(paneId, "a");

    expect(entries()).toEqual({ a: undefined, b, keep });
    expect({ a: a.retired, b: b.retired, keep: held(keep) }).toEqual({ a: true, b: false, keep: kept });
  });

  test("closing a pane's tabs drops each of their entries", async () => {
    const { a, b, keep } = await three(([a, b, keep]) => splitLayout([a!, b!], [keep!]));
    const kept = held(keep);

    expect(await closeTabsInPane("pane-a")).toBe(true);

    expect(entries()).toEqual({ a: undefined, b: undefined, keep });
    expect({ a: a.retired, b: b.retired, keep: held(keep) }).toEqual({ a: true, b: true, keep: kept });
  });

  test("a forced pane close, which detaches each tab's session first, drops each of their entries", async () => {
    const { a, b, keep } = await three(([a, b, keep]) => splitLayout([a!, b!], [keep!]));
    const kept = held(keep);

    expect(await closePane("pane-a", { force: true })).toBe(true);

    expect(entries()).toEqual({ a: undefined, b: undefined, keep });
    expect({ a: a.retired, b: b.retired, keep: held(keep) }).toEqual({ a: true, b: true, keep: kept });
  });

  test("a reconcile that drops a tab from a kept pane drops its entry once the tree is whole", async () => {
    const { a, b, keep } = await three((tabs) => resetLayout(tabs));
    const kept = held(keep);

    expect(reconcileLayout({ k: "l", t: [{ p: "notes/b.md" }, { p: "notes/keep.md" }] })).toBe("applied");

    expect(entries()).toEqual({ a: undefined, b, keep });
    expect({ a: a.retired, b: b.retired, keep: held(keep) }).toEqual({ a: true, b: false, keep: kept });
  });

  // The tab's edit is confirmed, so only its Save, still out on the sync route, keeps it.
  test("a reconcile that parks a saving tab whose pane went keeps its hub, instance and queue", async () => {
    splitLayout([blank("saving", "notes/s.md", { content: "x", saved: "x" })], [blank(OTHER, "notes/o.md", { content: "x", saved: "x" })]);
    const hub = await hubWithLandedEdit("saving", "s", "s typed");
    const sync = deferred<Awaited<ReturnType<typeof api.docSync>>>();
    const exchange = vi.spyOn(api, "docSync").mockReturnValue(sync.promise);
    const saving = saveTab(readTab("saving")!);
    await turns();
    expect(exchange.mock.calls.map((call) => (call[0] as { flush?: boolean }).flush)).toEqual([true]);
    const before = held(hub);

    expect(reconcileLayout({ k: "l", t: [{ p: "notes/o.md" }] })).toBe("diverged");

    const root = layout.nodes[layout.rootId] as LeafNode;
    expect(root.tabs.map((t) => t.id)).toEqual([OTHER, "saving"]);
    expect({ doc: tabDocFor("saving"), held: held(hub) }).toEqual({ doc: hub, held: before });
    sync.resolve({ status: 200, body: { frames: [hello(), resume(2, L1), ...diskState(), flushFrame(false)] } });
    await saving;
    expect({ doc: tabDocFor("saving"), saved: replicaReading("saving")?.status }).toEqual({ doc: hub, saved: "saved" });
  });

  test("a reconcile that moves a dirty tab to the other pane keeps its hub, instance and queue", async () => {
    splitLayout([blank("dirty", "notes/d.md", { content: "x", saved: "x" })], [blank(OTHER, "notes/o.md", { content: "x", saved: "x" })]);
    const hub = await install("dirty", "d");
    expect(setTabContentByPerson(readTab("dirty")!, "d typed")).toBe("applied");
    const before = held(hub);

    reconcileLayout({ k: "s", d: "r", a: { k: "l", t: [{ p: "notes/o.md" }] }, b: { k: "l", t: [{ p: "notes/d.md" }] } });

    expect((layout.nodes["pane-b"] as LeafNode).tabs.map((t) => t.id)).toEqual(["dirty"]);
    expect({ doc: tabDocFor("dirty"), held: held(hub), content: readTab("dirty")!.content })
      .toEqual({ doc: hub, held: before, content: "d typed" });
  });

  test("a layout replaced whole drops every entry it held", async () => {
    const { a, b, keep } = await three((tabs) => resetLayout(tabs));
    vi.spyOn(api, "readStream").mockResolvedValue(answer("notes/new.md", "new"));

    await restoreLayout({ k: "l", t: [{ p: "notes/new.md" }] });

    expect(entries()).toEqual({ a: undefined, b: undefined, keep: undefined });
    expect([a.retired, b.retired, keep.retired]).toEqual([true, true, true]);
  });

  test("a move to another window drops the moved tab's entry", async () => {
    let paneId = "";
    const { a, b, keep } = await three((tabs) => (paneId = resetLayout(tabs).id));

    await closeFileTabAfterMove(paneId, "a");

    expect(entries()).toEqual({ a: undefined, b, keep });
    expect(a.retired).toBe(true);
  });

  test("a move to another window of a tab whose edit the server has not confirmed keeps the tab, its hub and its queue", async () => {
    let paneId = "";
    const { keep } = await three((tabs) => (paneId = resetLayout(tabs).id));
    const kept = held(keep);
    expect(kept.queue).toHaveLength(1);
    const write = vi.spyOn(api, "write");

    await closeFileTabAfterMove(paneId, "keep");

    expect(readTab("keep")).toBeDefined();
    expect({ doc: tabDocFor("keep"), held: held(keep), writes: write.mock.calls.length }).toEqual({ doc: keep, held: kept, writes: 0 });
  });

  test("a move to another window whose editor holds input it could not read keeps the tab, its hub and its queue, and sends nothing", async () => {
    let paneId = "";
    const { a } = await three((tabs) => (paneId = resetLayout(tabs).id));
    const kept = held(a);
    const send = vi.fn();
    const unregister = registerPendingEditFlush("a", { send, hold: () => true });

    await closeFileTabAfterMove(paneId, "a");
    unregister();

    expect({ open: readTab("a") !== undefined, doc: tabDocFor("a") === a, held: held(a), sent: send.mock.calls.length, note: notes.at(-1) })
      .toEqual({ open: true, doc: true, held: kept, sent: 0, note: "a.md was not saved and stays in this window." });
  });

  test("a move to another window whose editor read all its input into the hub closes the tab", async () => {
    let paneId = "";
    const { a } = await three((tabs) => (paneId = resetLayout(tabs).id));
    const unregister = registerPendingEditFlush("a", { send: () => {}, hold: () => false });

    await closeFileTabAfterMove(paneId, "a");
    unregister();

    expect({ open: readTab("a") !== undefined, retired: a.retired }).toEqual({ open: false, retired: true });
  });

  test.each([
    ["a commit, which the close made stale and so refused", () => commitPaneMode(), true],
    ["Escape", () => cancelPaneMode(), false],
  ])("a close during Hybrid Nav drops the entry, and %s leaves it gone and the others as they were", async (_end, end, stillUp) => {
    let paneId = "";
    const { a, b, keep } = await three((tabs) => (paneId = resetLayout(tabs).id));
    const kept = held(keep);
    enterPaneMode();

    await closeTab(paneId, "a");
    expect(entries()).toEqual({ a: undefined, b, keep });
    end();

    expect(entries()).toEqual({ a: undefined, b, keep });
    expect({ a: a.retired, b: b.retired, keep: held(keep), up: paneMode.active }).toEqual({
      a: true, b: false, keep: kept, up: stillUp,
    });
  });
});

describe("a reader of one tab's entry", () => {
  /// A reader of TAB's entry made as a component's `$effect` or `$derived`
  /// is, with every value it read, one per run. Its first read is the first
  /// of TAB anywhere, made while the effect or the derived runs.
  function follow(where: "an effect" | "a derived"): { runs: unknown[]; stop(): void } {
    const runs: unknown[] = [];
    const read = (): unknown => {
      const doc = tabDocFor(TAB);
      runs.push(doc);
      return doc;
    };
    const stop = effect_root(() => {
      if (where === "an effect") {
        user_effect(() => {
          read();
        });
      } else {
        const doc = derived(read);
        user_effect(() => {
          get(doc);
        });
      }
    });
    flushSync();
    return { runs, stop };
  }

  test.each(["an effect", "a derived"] as const)("in %s, for an id with no entry, runs again when that id gets an entry and loses it, and never for another id's", async (where) => {
    const paneId = resetLayout([blank(TAB, "notes/a.md"), blank(OTHER, "notes/o.md")]).id;
    const { runs, stop } = follow(where);
    const other = await install(OTHER, "other text");
    flushSync();
    await closeTab(paneId, OTHER);
    flushSync();
    const quiet = [...runs];
    const hub = await install(TAB, "tab text");
    flushSync();
    await closeTab(paneId, TAB);
    flushSync();
    stop();

    expect({ quiet, runs, other: other.retired, hub: hub.retired }).toEqual({
      quiet: [undefined], runs: [undefined, hub, undefined], other: true, hub: true,
    });
  });

  // A mounted body whose tab leaves the layout and comes back under the
  // same id before effects run is never unmounted, so its reader must learn
  // that the entry it follows went, or it never sees the id's next hub.
  test.each(["an effect", "a derived"] as const)("in %s, for an id whose entry holds nothing, follows the id's new entry when the tab is dropped and put back in one turn", async (where) => {
    resetLayout([blank(TAB, "notes/a.md"), blank(OTHER, "notes/o.md")]);
    const { runs, stop } = follow(where);

    expect(reconcileLayout({ k: "l", t: [{ p: "notes/o.md" }] })).toBe("applied");
    (layout.nodes[layout.rootId] as LeafNode).tabs.push(blank(TAB, "notes/a.md"));
    const hub = await install(TAB, "tab text");
    flushSync();
    stop();

    expect({ last: runs.at(-1), retired: hub.retired }).toEqual({ last: hub, retired: false });
  });
});

describe("the probe", () => {
  const host = globalThis as {
    __chanReplicaProbe?: { hubs(): unknown[] };
    __chanTabTextProbe?: { tabs(): unknown[] };
  };

  /// What the probe lists of a hub's pump: the load it is bound to, its reading, and no question open.
  function probedPump(id: string) {
    return { pump: { load: pumpBindingOf(readTab(id)!)!.version, reading: replicaReading(id) }, question: null };
  }

  test("is absent until a hub exists, then lists each hub's tab, key, text, tab text, queue, views and pump", async () => {
    resetLayout([blank(TAB, "notes/a.md")]);
    expect(host.__chanReplicaProbe).toBeUndefined();

    const hub = await hubWithEdit(TAB, "one", "one two");
    openView(hub);

    expect(queue(hub)).toHaveLength(1);
    expect(host.__chanReplicaProbe?.hubs()).toEqual([{ tabId: TAB, key: hub.key, text: "one two", content: "one two", queue: queue(hub), views: 1, ...probedPump(TAB) }]);
    resetTabDocsForTests();
    expect(host.__chanReplicaProbe).toBeUndefined();
  });

  test("reads each hub's tab text from the tab the layout holds now, apart from the hub's text", async () => {
    splitLayout([blank(TAB, "notes/a.md")], [blank(OTHER, "notes/b.md")]);
    const hub = await install(TAB, "hello");
    const before = readTab(TAB)!;

    moveTab("pane-a", TAB, "pane-b");
    readTab(TAB)!.content = "drifted";

    expect(host.__chanReplicaProbe?.hubs()).toEqual([{ tabId: TAB, key: hub.key, text: "hello", content: "drifted", queue: [], views: 0, ...probedPump(TAB) }]);
    expect(before.content).toBe("hello");
  });

  test.each([["off", "0"], ["on", null]] as const)("for tab text, is never installed with the check's key unset: a body that registers with live sync %s installs none", async (_sync, optOut) => {
    if (optOut !== null) localStorage.setItem("chan.docsync", optOut);
    resetLayout([blank(TAB, "notes/a.md")]);
    await load(TAB, "a text");

    const unregister = registerFocusProbe(TAB, () => undefined);

    expect(host.__chanTabTextProbe).toBeUndefined();
    unregister();
  });

  test("for tab text, with the check's key set in a page that has opted out of live sync, is absent until a file tab's body registers, then lists each mounted tab's live path and text", async () => {
    localStorage.setItem("chan.docsync", "0");
    localStorage.setItem("chan.tabTextProbe", "1");
    splitLayout([blank(TAB, "notes/a.md")], [blank(OTHER, "notes/b.md")]);
    await load(TAB, "a text");
    await load(OTHER, "b text");
    expect(host.__chanTabTextProbe).toBeUndefined();

    const unregister = registerFocusProbe(TAB, () => undefined);
    moveTab("pane-a", TAB, "pane-b");
    expect(setTabContentByPerson(readTab(TAB)!, "a typed")).toBe("applied");

    expect({ tabs: host.__chanTabTextProbe?.tabs(), hubs: host.__chanReplicaProbe }).toEqual({
      tabs: [{ tabId: TAB, path: "notes/a.md", content: "a typed" }], hubs: undefined,
    });
    unregister();
    expect(host.__chanTabTextProbe?.tabs()).toEqual([]);
    resetTabDocsForTests();
    expect(host.__chanTabTextProbe).toBeUndefined();
  });

  test("for tab text, a reference taken while the check's key is set lists nothing once the key is removed, whatever the tab then holds", async () => {
    localStorage.setItem("chan.docsync", "0");
    localStorage.setItem("chan.tabTextProbe", "1");
    resetLayout([blank(TAB, "notes/a.md")]);
    await load(TAB, "a text");
    const unregister = registerFocusProbe(TAB, () => undefined);
    const kept = host.__chanTabTextProbe!;
    expect(kept.tabs()).toEqual([{ tabId: TAB, path: "notes/a.md", content: "a text" }]);

    localStorage.removeItem("chan.tabTextProbe");
    expect(setTabContentByPerson(readTab(TAB)!, "a typed after")).toBe("applied");

    expect({ tab: readTab(TAB)!.content, listed: kept.tabs() }).toEqual({ tab: "a typed after", listed: [] });
    unregister();
  });
});
