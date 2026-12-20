// @vitest-environment jsdom
//
// A tab body under the close barrier. While a close holds a tab frozen its
// body reads as read only, its editors drop the person's keys, and Restore
// puts nothing in it; once the close lets the tab go the body is as it was,
// a read-mode tab still read only. A close of one pane's tab leaves another
// pane's tab writable. A drawing whose held change could not be counted
// reports its hold as uncaptured, so a close's capture check stops before it
// freezes anything, whether or not the drawing's copy was already kept.
// A text editor a close holds frozen is not read: input it has not read stays
// with it and counts as not read, at a recovery flush and at a send. One
// that holds no input counts as read, so a flush that lands behind a close's
// barrier leaves the close's later check standing; where the editor cannot
// tell whether it holds input, it counts as not read.

import { ChangeSet } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const { render, unmountRoot, countFails } = vi.hoisted(() => ({
  render: vi.fn(),
  unmountRoot: vi.fn(),
  // Whether the count of the person's edit throws.
  countFails: { on: false },
}));
vi.mock("react-dom/client", () => ({ createRoot: () => ({ render, unmount: unmountRoot }) }));
vi.mock("react", () => ({
  Component: class {
    props: unknown;
    state: Record<string, unknown> = {};
    constructor(props: unknown) { this.props = props; }
  },
  createElement: (type: unknown, props: Record<string, unknown>, child?: unknown) =>
    ({ type, props: child === undefined ? props : { ...props, children: child } }),
}));
vi.mock("@excalidraw/excalidraw", async () => (await import("../__tests__/excalidrawLibrary")).excalidrawModule);
vi.mock("../editor/excalidrawAssets", () => ({ configureExcalidrawAssets: () => {} }));
vi.mock("../state/sceneSync.svelte", async (original) => ({
  ...await original<typeof import("../state/sceneSync.svelte")>(),
  isSceneSyncEligible: () => false,
}));
vi.mock("../state/recoveryCopies.svelte", async (original) => {
  const actual = await original<typeof import("../state/recoveryCopies.svelte")>();
  return {
    ...actual,
    bumpLocalEdit: (lifetime: string) => {
      if (countFails.on) throw new Error("count failed");
      actual.bumpLocalEdit(lifetime);
    },
  };
});

import FileEditorTab from "./FileEditorTab.svelte";
import { fileTab } from "../__tests__/tabs";
import { boardPropsFromRender, excalidrawBoard } from "../__tests__/excalidrawLibrary";
import { installRecovery } from "../__tests__/recoveryStorage";
import { setSocketFactory } from "../api/transport";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { demoSocketFactory } from "../demo/socket";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { peersIn } from "../editor/collab/remoteCursors";
import { pointerHold } from "../editor/decorations/selection";
import { forgetLinkKinds, kindResolvedEffect } from "../editor/widgets/wikilink";
import { closeBarrierOp, isLifetimeFrozen, lowerCloseBarrier, raiseCloseBarrier } from "../state/closeBarrier.svelte";
import {
  beginLocalClose,
  checkLocalClose,
  drainLocalClose,
  finishLocalClose,
  recordLocalConsent,
  resetClosePreflightForTests,
} from "../state/closePreflight.svelte";
import { resetDocSyncForTests } from "../state/docSync.svelte";
import { bufferKey } from "../state/editorBuffer";
import { copyStatus, flushEditsToRecovery, inputUncaptured, storeCopyNow } from "../state/recoveryCopies.svelte";
import { refreshWorkspace } from "../state/store.svelte";
import { clearRecentlyClosedTabsForTest, holdTabEdits, layout, sendTabEdits, tabInputPending, type FileTab, type LeafNode } from "../state/tabs.svelte";
import { installEditorDom } from "../__tests__/wysiwyg";

installEditorDom();

const PATH = "notes/plan.md";
const DRAWING_PATH = "boards/plan.excalidraw";
const DRAWING = JSON.stringify({ type: "excalidraw", version: 2, source: "chan", elements: [], appState: {}, files: {} });
const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;
let stopRecovery: () => void = () => {};

beforeEach(async () => {
  timers = trackTimers();
  countFails.on = false;
  render.mockReset();
  installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 2, textCount: 2 },
    files: [
      { path: PATH, kind: "document", size: 5, mtime: 100, content: "hello" },
      { path: DRAWING_PATH, kind: "text", size: DRAWING.length, mtime: 100, content: DRAWING },
    ],
  });
  await refreshWorkspace();
  localStorage.clear();
  localStorage.setItem("chan.docsync", "0");
});

afterEach(async () => {
  resetClosePreflightForTests();
  const op = closeBarrierOp();
  if (op !== null) lowerCloseBarrier(op);
  for (const component of mounted.splice(0)) unmount(component);
  document.body.innerHTML = "";
  await settle(2);
  stopRecovery();
  stopRecovery = () => {};
  clearRecentlyClosedTabsForTest();
  resetDocSyncForTests();
  uninstallDemoWorkspace();
  timers.release();
  localStorage.clear();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
}

/// Lays `seeds` out one to a pane, side by side, mounts each tab's body, and
/// answers the tabs as the layout holds them with the body each is in.
async function host(...seeds: FileTab[]): Promise<{ tab: FileTab; target: HTMLElement; pane: string }[]> {
  const panes = seeds.map((seed, i) => ({ kind: "leaf" as const, id: `barrier-pane-${i}`, tabs: [seed], activeTabId: seed.id }));
  const nodes: Record<string, (typeof layout.nodes)[string]> = {};
  for (const p of panes) nodes[p.id] = p;
  let root = panes[0]!.id;
  for (let i = 1; i < panes.length; i += 1) {
    const id = `barrier-split-${i}`;
    nodes[id] = { kind: "split", id, direction: "row", a: root, b: panes[i]!.id, ratio: 0.5 };
    root = id;
  }
  layout.nodes = nodes;
  layout.rootId = root;
  layout.activePaneId = panes[0]!.id;
  const hosted = panes.map((p) => {
    const tab = (layout.nodes[p.id] as LeafNode).tabs[0] as FileTab;
    const target = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target, props: { tab, active: true, focused: false } }));
    return { tab, target, pane: p.id };
  });
  await settle();
  return hosted;
}

function editorView(target: HTMLElement): EditorView {
  const content = target.querySelector<HTMLElement>(".cm-content");
  if (!content) throw new Error("no .cm-content mounted");
  return EditorView.findFromDOM(content)!;
}

/// Whether the person can type into the body's editor.
const writable = (target: HTMLElement) => target.querySelector(".cm-content")?.getAttribute("contenteditable") === "true";

/// A key the person types at the end of the editor's text.
function typeAtEnd(view: EditorView, text: string): void {
  view.dispatch({ changes: { from: view.state.doc.length, insert: text }, userEvent: "input.type" });
}

const freeze = (opId: string, lifetimes: string[], panes: string[] = []) =>
  raiseCloseBarrier(opId, { kind: "targets", lifetimes: new Set(lifetimes), panes: new Set(panes) });

/// Writes into the editor's content behind CodeMirror's back, as input it
/// has not read yet: its observer holds the change undelivered.
function typeIntoDom(view: EditorView, text: string): void {
  const line = view.contentDOM.querySelector(".cm-line");
  if (!line) throw new Error("no line in the content DOM");
  line.append(document.createTextNode(text));
}

/// What the editor's first line shows.
const shownLine = (view: EditorView) => view.contentDOM.querySelector(".cm-line")?.textContent ?? null;

describe.each(["source", "wysiwyg"] as const)("a %s tab", (mode) => {
  test("reads as read only while a close holds it frozen, and as writable once the close lets it go", async () => {
    const [{ tab, target }] = await host(fileTab({ id: "frozen-tab", path: PATH, mode, content: "hello", saved: "hello" }));
    const before = writable(target);
    freeze("op-1", [tab.tabLifetimeId]);
    await settle(1);
    const frozen = writable(target);
    lowerCloseBarrier("op-1");
    await settle(1);

    expect({ before, frozen, after: writable(target) }).toEqual({ before: true, frozen: false, after: true });
  });

  test("in read mode stays read only after a close that held it frozen lets it go", async () => {
    const [{ tab, target }] = await host(fileTab({ id: "read-tab", path: PATH, mode, content: "hello", saved: "hello", readMode: true }));
    freeze("op-1", [tab.tabLifetimeId]);
    await settle(1);
    lowerCloseBarrier("op-1");
    await settle(1);

    expect(writable(target)).toBe(false);
  });

  test("in another pane takes a key while a close holds the first pane's tab frozen and drops the key typed there", async () => {
    const [a, b] = await host(
      fileTab({ id: "closing-tab", path: PATH, mode, content: "hello", saved: "hello" }),
      fileTab({ id: "staying-tab", path: "notes/other.md", mode, content: "other", saved: "other" }),
    );
    freeze("op-1", [a!.tab.tabLifetimeId], [a!.pane]);
    await settle(1);
    typeAtEnd(editorView(a!.target), "!");
    typeAtEnd(editorView(b!.target), "?");
    await settle(1);

    expect({ closing: a!.tab.content, staying: b!.tab.content, stayingWritable: writable(b!.target) }).toEqual({
      closing: "hello",
      staying: "other?",
      stayingWritable: true,
    });
  });
});

test("a source tab in read mode forgets a blocked key on thaw without an input drain", async () => {
  const [{ tab, target }] = await host(fileTab({ id: "read-tab", path: PATH, mode: "source", content: "hello", saved: "hello", readMode: true }));
  const view = editorView(target);
  freeze("op-1", [tab.tabLifetimeId]);
  await settle(1);
  typeAtEnd(view, "X");
  expect(tabInputPending(tab.id)).toBe(true);
  lowerCloseBarrier("op-1");
  await settle(1);

  // A hold would itself drain the unfrozen editor and clear the blocked key.
  expect({ pending: tabInputPending(tab.id), readMode: tab.readMode, readOnly: view.state.readOnly, text: tab.content }).toEqual({
    pending: false, readMode: true, readOnly: true, text: "hello",
  });
});

describe.each(["source", "wysiwyg"] as const)("a %s tab's input its editor has not read, while a close holds the tab frozen", (mode) => {
  test("is not read by a recovery flush: it stays in the editor, the tab's text is as it was, and it counts as not read", async () => {
    stopRecovery = installRecovery();
    const [{ tab, target }] = await host(fileTab({ id: "unread-tab", path: PATH, mode, content: "hello", saved: "hello" }));
    const view = editorView(target);
    freeze("op-1", [tab.tabLifetimeId]);
    await settle(1);
    typeIntoDom(view, "X");
    flushEditsToRecovery();

    expect({ notRead: inputUncaptured(tab.tabLifetimeId), shown: shownLine(view), text: tab.content, doc: view.state.doc.toString() }).toEqual({
      notRead: true,
      shown: "helloX",
      text: "hello",
      doc: "hello",
    });
  });

  test("is answered as not read by the tab's hold, which reads nothing", async () => {
    const [{ tab, target }] = await host(fileTab({ id: "unread-tab", path: PATH, mode, content: "hello", saved: "hello" }));
    const view = editorView(target);
    freeze("op-1", [tab.tabLifetimeId]);
    await settle(1);
    typeIntoDom(view, "X");

    expect({ notRead: holdTabEdits(tab.id), shown: shownLine(view), text: tab.content }).toEqual({ notRead: true, shown: "helloX", text: "hello" });
  });

  test("is not read by a send either", async () => {
    const [{ tab, target }] = await host(fileTab({ id: "unread-tab", path: PATH, mode, content: "hello", saved: "hello" }));
    const view = editorView(target);
    freeze("op-1", [tab.tabLifetimeId]);
    await settle(1);
    typeIntoDom(view, "X");
    sendTabEdits(tab.id);

    expect({ shown: shownLine(view), text: tab.content }).toEqual({ shown: "helloX", text: "hello" });
  });

  test("is read into the tab by its hold when no close holds the tab", async () => {
    const [{ tab, target }] = await host(fileTab({ id: "unread-tab", path: PATH, mode, content: "hello", saved: "hello" }));
    const view = editorView(target);
    typeIntoDom(view, "X");
    const notRead = holdTabEdits(tab.id);
    await settle(1);

    expect({ notRead, text: tab.content }).toEqual({ notRead: false, text: "helloX" });
  });
});

describe.each(["source", "wysiwyg"] as const)("a %s tab a close holds frozen whose editor holds no input", (mode) => {
  test("counts as read, at a recovery flush and by the tab's hold", async () => {
    stopRecovery = installRecovery();
    const [{ tab }] = await host(fileTab({ id: "quiet-tab", path: PATH, mode, content: "hello", saved: "hello" }));
    freeze("op-1", [tab.tabLifetimeId]);
    await settle(1);
    flushEditsToRecovery();

    expect({ notRead: inputUncaptured(tab.tabLifetimeId), held: holdTabEdits(tab.id), text: tab.content }).toEqual({
      notRead: false,
      held: false,
      text: "hello",
    });
  });

  test("counts as not read while its editor cannot tell whether it holds input, and as read once it can", async () => {
    const [{ tab, target }] = await host(fileTab({ id: "blind-tab", path: PATH, mode, content: "hello", saved: "hello" }));
    // The view's way of scheduling its next read, gone as after an upgrade
    // that renames it.
    const observer = (editorView(target) as unknown as { observer: { flushSoon?: unknown } }).observer;
    freeze("op-1", [tab.tabLifetimeId]);
    await settle(1);
    observer.flushSoon = undefined;
    const blind = holdTabEdits(tab.id);
    delete observer.flushSoon;

    expect({ blind, seeing: holdTabEdits(tab.id) }).toEqual({ blind: true, seeing: false });
  });
});

const textModes = ["source", "wysiwyg"] as const;
type TextMode = (typeof textModes)[number];

async function frozenEditor(mode: TextMode, content = "hello", attach?: () => void) {
  stopRecovery = installRecovery();
  const [{ tab, target, pane }] = await host(fileTab({ id: "checked-tab", path: PATH, mode, content, saved: content }));
  if (attach) {
    attach();
    await settle(2);
    expect(tab.doc?.state).toBe("attached");
  }
  const close = beginLocalClose([tab.tabLifetimeId], [pane])!;
  recordLocalConsent(close, (await drainLocalClose(close))!);
  expect(checkLocalClose(close, { needStored: false }).kind).toBe("ok");
  await settle(1);
  expect(isLifetimeFrozen(tab.tabLifetimeId)).toBe(true);
  const view = editorView(target);
  expect(view.state.readOnly).toBe(true);
  expect(tabInputPending(tab.id)).toBe(false);
  function recheck() {
    const pending = tabInputPending(tab.id);
    const held = holdTabEdits(tab.id);
    const later = checkLocalClose(close, { needStored: false }).kind;
    finishLocalClose(close, "restored");
    return { pending, held, later };
  }
  return { tab, view, close, recheck };
}

/// The demo socket opens on its own. Deliver the attach and peer frames to
/// the session so the editor takes the same transactions as a live tab.
async function frozenWithPeer(mode: TextMode) {
  localStorage.setItem("chan.docsync", "1");
  let doc!: WebSocket;
  setSocketFactory((url) => {
    const socket = demoSocketFactory(url);
    if (url.includes("/api/doc/ws")) doc = socket;
    return socket;
  });
  const frame = (data: unknown) => doc.onmessage!(new MessageEvent("message", { data: JSON.stringify(data) }));
  const editor = await frozenEditor(mode, "hello", () => {
    frame({ type: "hello" });
    frame({ type: "snapshot", path: PATH, version: 0, doc: "hello", dirty: false, mtime_ns: "1000000000", size: 5, cursors: [] });
  });
  function edit() {
    const changes = ChangeSet.of({ from: 5, insert: "!" }, 5).toJSON();
    frame({ type: "updates", version: 0, updates: [{ clientID: "peer", changes }] });
  }
  return { ...editor, frame, edit };
}

describe("a close's later check after a frozen editor update", () => {
  test.each(textModes)("stops after blur updates a %s view with unread DOM input", async (mode) => {
    const { view, recheck } = await frozenEditor(mode);
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      view.focus();
      vi.advanceTimersByTime(15);
      expect(view.hasFocus).toBe(true);
      const update = vi.spyOn(view, "update");
      view.contentDOM.blur();
      typeIntoDom(view, "X");
      // Run the blur timer before the browser delivers the mutation.
      vi.advanceTimersByTime(15);
      expect(update).toHaveBeenCalledWith([]);
    } finally {
      vi.useRealTimers();
    }
    expect(view.state.doc.toString()).toBe("hello");
    expect(recheck()).toEqual({ pending: true, held: true, later: "input" });
  });

  test("stops after a primary mousedown starts a Wysiwyg pointer hold over unread DOM input", async () => {
    const { view, recheck } = await frozenEditor("wysiwyg");
    // jsdom has no layout. A click past the line ends at its last character.
    vi.spyOn(view, "posAtCoords").mockImplementation(((_coords: unknown, precise = true) =>
      precise ? null : 5) as EditorView["posAtCoords"]);
    typeIntoDom(view, "X");
    view.contentDOM.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true, button: 0 }));
    expect(view.state.field(pointerHold)).not.toBeNull();
    expect(view.state.doc.toString()).toBe("hello");
    expect(recheck()).toEqual({ pending: true, held: true, later: "input" });
  });

  test.each(textModes)("stops after a peer cursor reaches a %s view with unread DOM input", async (mode) => {
    const { view, frame, recheck } = await frozenWithPeer(mode);
    typeIntoDom(view, "X");
    frame({ type: "cursor", id: 7, w: "peer", anchor: 1, head: 3, version: 0 });
    expect(peersIn(view.state).get(7)).toMatchObject({ anchor: 1, head: 3 });
    expect(view.state.doc.toString()).toBe("hello");
    expect(recheck()).toEqual({ pending: true, held: true, later: "input" });
  });

  test.each(textModes)("stops after a peer edit reaches a %s view with unread DOM input", async (mode) => {
    const { view, edit, recheck } = await frozenWithPeer(mode);
    typeIntoDom(view, "X");
    edit();
    expect(view.state.doc.toString()).toBe("hello!");
    expect(recheck()).toEqual({ pending: true, held: true, later: "input" });
  });

  test("stops after a wikilink repaint clears a delayed Android key in Wysiwyg", async () => {
    const { view, recheck } = await frozenEditor("wysiwyg");
    const observer = (view as unknown as { observer: { delayAndroidKey(key: string, code: number): void; delayedAndroidKey: unknown } }).observer;
    const update = vi.spyOn(view, "update");
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      observer.delayAndroidKey("Enter", 13);
      expect(observer.delayedAndroidKey).toMatchObject({ key: "Enter" });
      forgetLinkKinds();
      vi.advanceTimersByTime(0);
      expect(update.mock.calls[0]?.[0].some((tr) => tr.effects.some((e) => e.is(kindResolvedEffect)))).toBe(true);
      expect(observer.delayedAndroidKey).toBeNull();
    } finally {
      vi.useRealTimers();
    }
    expect(recheck()).toEqual({ pending: true, held: true, later: "input" });
  });

  test("stays clear after a mounted Wysiwyg wikilink pill changes class", async () => {
    const { view, recheck } = await frozenEditor("wysiwyg", "hello [[target]]");
    const pill = view.contentDOM.querySelector(".cm-md-wiki-pill")!;
    pill.classList.add("cm-md-loaded");
    await settle(2);
    expect(recheck()).toEqual({ pending: false, held: false, later: "ok" });
  });

  test.each(textModes)("stays clear after a %s line attribute changes", async (mode) => {
    const { view, recheck } = await frozenEditor(mode);
    view.contentDOM.querySelector(".cm-line")!.setAttribute("data-loaded", "true");
    await settle(2);
    expect(recheck()).toEqual({ pending: false, held: false, later: "ok" });
  });

  test.each(textModes)("stays clear before the observer reads a %s line attribute change", async (mode) => {
    const { view, recheck } = await frozenEditor(mode);
    view.contentDOM.querySelector(".cm-line")!.setAttribute("data-loaded", "true");
    expect(recheck()).toEqual({ pending: false, held: false, later: "ok" });
  });

  test.each(textModes)("stays clear after a peer edit reaches a clean %s view", async (mode) => {
    const { tab, view, edit, recheck } = await frozenWithPeer(mode);
    edit();
    await settle(2);
    expect({ doc: view.state.doc.toString(), text: tab.content, saved: tab.saved }).toEqual({ doc: "hello!", text: "hello!", saved: "hello!" });
    expect(recheck()).toEqual({ pending: false, held: false, later: "ok" });
  });

  test.each(textModes)("stays clear when a peer edit repaints a clean %s line", async (mode) => {
    const { view, edit, recheck } = await frozenWithPeer(mode);
    edit();
    expect(view.state.doc.toString()).toBe("hello!");
    view.contentDOM.querySelector(".cm-line")!.setAttribute("data-loaded", "true");
    await settle(2);
    expect(recheck()).toEqual({ pending: false, held: false, later: "ok" });
  });
});

describe.each(textModes)("a close's later check of a frozen %s tab with no intervening recovery flush", (mode) => {
  const checkedEditor = () => frozenEditor(mode);

  test("stops on newly pending DOM input without reading it", async () => {
    const { tab, view, close } = await checkedEditor();
    typeIntoDom(view, "X");
    const later = checkLocalClose(close, { needStored: false }).kind;
    const frozen = isLifetimeFrozen(tab.tabLifetimeId);
    finishLocalClose(close, "restored");

    expect({ later, frozen, shown: shownLine(view), text: tab.content, doc: view.state.doc.toString() }).toEqual({
      later: "input", frozen: false, shown: "helloX", text: "hello", doc: "hello",
    });
  });

  test("stops when the editor cannot check its pending input", async () => {
    const { view, close } = await checkedEditor();
    const observer = (view as unknown as { observer: { pendingRecords(): unknown[] } }).observer;
    const peek = vi.spyOn(observer, "pendingRecords").mockImplementationOnce(() => { throw new Error("observer failed"); });
    vi.spyOn(console, "error").mockImplementation(() => {});
    const later = checkLocalClose(close, { needStored: false }).kind;
    peek.mockRestore();
    finishLocalClose(close, "restored");

    expect(later).toBe("input");
  });

  test("still stops after the read-only editor's observer consumed the DOM change on its own", async () => {
    const { tab, view, close } = await checkedEditor();
    expect(view.state.readOnly).toBe(true);
    typeIntoDom(view, "X");
    expect(shownLine(view)).toBe("helloX");
    await settle(1);
    const shown = shownLine(view);
    const pending = tabInputPending(tab.id);
    const held = holdTabEdits(tab.id);
    const later = checkLocalClose(close, { needStored: false }).kind;
    finishLocalClose(close, "restored");

    expect({ shown, pending, held, later, text: tab.content, doc: view.state.doc.toString() }).toEqual({
      shown: "hello", pending: true, held: true, later: "input", text: "hello", doc: "hello",
    });
  });

  test.each(["scroll", "selectionchange"])("stays clear after a %s with no DOM input", async (event) => {
    const { tab, view, close } = await checkedEditor();
    const observer = (view as unknown as { observer: { intersecting: boolean; flush(): boolean } }).observer;
    const flush = vi.spyOn(observer, "flush");
    if (event === "scroll") {
      // jsdom has no layout. CodeMirror flushes on scroll only for a visible view.
      observer.intersecting = true;
      view.scrollDOM.dispatchEvent(new Event(event));
    } else {
      const from = view.domAtPos(1);
      const to = view.domAtPos(3);
      document.getSelection()!.setBaseAndExtent(from.node, from.offset, to.node, to.offset);
      document.dispatchEvent(new Event(event));
      expect(view.state.selection.main).toMatchObject({ anchor: 1, head: 3 });
    }
    expect(flush).toHaveBeenCalled();
    flush.mockRestore();
    await settle(1);
    const pending = tabInputPending(tab.id);
    const held = holdTabEdits(tab.id);
    const later = checkLocalClose(close, { needStored: false }).kind;
    finishLocalClose(close, "restored");

    expect({ pending, held, later, text: tab.content }).toEqual({ pending: false, held: false, later: "ok", text: "hello" });
  });

  test("still stops after a read-only reconfigure consumed the DOM change", async () => {
    const { tab, view, close } = await checkedEditor();
    expect(view.state.readOnly).toBe(true);
    typeIntoDom(view, "X");
    tab.highlightTrailingWhitespace = !tab.highlightTrailingWhitespace;
    flushSync();
    const text = tab.content;
    const held = holdTabEdits(tab.id);
    const later = checkLocalClose(close, { needStored: false }).kind;
    finishLocalClose(close, "restored");
    await settle(1);
    const after = holdTabEdits(tab.id);

    expect({ held, later, after, text }).toEqual({ held: true, later: "input", after: false, text: "hello" });
  });

  test("remembers a filtered local edit through more reconfigures until the close lets go", async () => {
    const { tab, view, close } = await checkedEditor();
    typeAtEnd(view, "X");
    tab.highlightTrailingWhitespace = !tab.highlightTrailingWhitespace;
    flushSync();
    const held = holdTabEdits(tab.id);
    const later = checkLocalClose(close, { needStored: false }).kind;
    finishLocalClose(close, "restored");
    await settle(1);
    typeAtEnd(view, "?");
    await settle(1);
    const retry = beginLocalClose([tab.tabLifetimeId], [])!;
    recordLocalConsent(retry, (await drainLocalClose(retry))!);
    const retried = checkLocalClose(retry, { needStored: false }).kind;
    finishLocalClose(retry, "restored");

    expect({ held, later, retried, text: tab.content }).toEqual({ held: true, later: "input", retried: "ok", text: "hello?" });
  });
});

describe.each(["source", "wysiwyg"] as const)("a close's later check of a %s tab, after a recovery flush landed behind the barrier its first check raised", (mode) => {
  /// A close of the tab taken to its first check, which raises the barrier
  /// over the tab; then a recovery flush, as a page hide runs one, after
  /// `between`; then the close's next check. The editor takes the freeze as
  /// the check's turn ends, before anything can be typed into it.
  async function laterCheck(between: (view: EditorView) => void) {
    stopRecovery = installRecovery();
    const [{ tab, target, pane }] = await host(fileTab({ id: "checked-tab", path: PATH, mode, content: "hello, not saved", saved: "hello" }));
    const close = beginLocalClose([tab.tabLifetimeId], [pane])!;
    recordLocalConsent(close, (await drainLocalClose(close))!);
    const first = checkLocalClose(close, { needStored: false }).kind;
    const frozen = isLifetimeFrozen(tab.tabLifetimeId);
    await settle(1);
    between(editorView(target));
    flushEditsToRecovery();
    const later = checkLocalClose(close, { needStored: false }).kind;
    finishLocalClose(close, "restored");
    return { first, frozen, later, text: tab.content };
  }

  test("holds when nothing was typed", async () => {
    expect(await laterCheck(() => {})).toEqual({ first: "ok", frozen: true, later: "ok", text: "hello, not saved" });
  });

  test("stops on input typed into the frozen editor, which nothing read", async () => {
    expect(await laterCheck((view) => typeIntoDom(view, "X"))).toEqual({ first: "ok", frozen: true, later: "input", text: "hello, not saved" });
  });
});

/// Leave the text an earlier page load kept for `path`, as that load left it.
function strand(path: string, content: string): void {
  localStorage.setItem(bufferKey(path), JSON.stringify({ content, updatedAt: Date.now(), path, sessionId: "an-earlier-load" }));
}

/// Hosts a drawing tab over `content` and starts its board.
async function drawing(content: string) {
  let ready!: (props: ReturnType<typeof boardPropsFromRender>) => void;
  const rendered = new Promise<ReturnType<typeof boardPropsFromRender>>((resolve) => (ready = resolve));
  render.mockImplementation((element: unknown) => ready(boardPropsFromRender(element)));
  const [{ tab }] = await host(fileTab({ id: "drawing-tab", path: DRAWING_PATH, fileKind: "text", mode: "canvas", content, saved: DRAWING }));
  await rendered;
  const board = excalidrawBoard(() => render.mock.calls.at(-1)![0] as unknown);
  await board.start();
  return { tab, board };
}

describe("Restore of an earlier page load's text", () => {
  async function pressRestore(): Promise<void> {
    await vi.waitFor(() => expect(document.querySelector(".recovery-banner-restore")).not.toBeNull());
    document.querySelector<HTMLButtonElement>(".recovery-banner-restore")!.click();
    await settle(2);
  }

  beforeEach(() => {
    stopRecovery = installRecovery();
  });

  test("puts nothing in a tab a close holds frozen, and keeps the offer", async () => {
    strand(PATH, "recovered");
    const [{ tab }] = await host(fileTab({ id: "restore-tab", path: PATH, mode: "source", content: "hello", saved: "hello" }));
    freeze("op-1", [tab.tabLifetimeId]);
    await pressRestore();

    expect({ text: tab.content, offered: document.querySelector(".recovery-banner-restore") !== null }).toEqual({
      text: "hello",
      offered: true,
    });
  });

  test("puts the text in a tab a close of another tab holds no freeze over", async () => {
    strand(PATH, "recovered");
    const [{ tab }] = await host(fileTab({ id: "restore-tab", path: PATH, mode: "source", content: "hello", saved: "hello" }));
    freeze("op-1", ["another-lifetime"]);
    await pressRestore();

    expect(tab.content).toBe("recovered");
  });

  test("puts nothing on a drawing a close holds frozen, and keeps the offer", async () => {
    const recovered = JSON.stringify({ type: "excalidraw", version: 2, source: "chan", elements: [{ id: "recovered", type: "rectangle", version: 1, versionNonce: 1, isDeleted: false }], appState: {}, files: {} });
    strand(DRAWING_PATH, recovered);
    const { tab } = await drawing(DRAWING);
    freeze("op-1", [tab.tabLifetimeId]);
    await pressRestore();

    expect({ text: tab.content, offered: document.querySelector(".recovery-banner-restore") !== null }).toEqual({
      text: DRAWING,
      offered: true,
    });
  });

  test("puts the text on a drawing a close of another tab holds no freeze over", async () => {
    const recovered = JSON.stringify({ type: "excalidraw", version: 2, source: "chan", elements: [{ id: "recovered", type: "rectangle", version: 1, versionNonce: 1, isDeleted: false }], appState: {}, files: {} });
    strand(DRAWING_PATH, recovered);
    const { tab } = await drawing(DRAWING);
    freeze("op-1", ["another-lifetime"]);
    await pressRestore();

    expect(tab.content).toBe(recovered);
  });
});

describe("a drawing a close holds frozen", () => {
  test("is in view mode and puts nothing its board reports in the tab until the close lets it go", async () => {
    const { tab, board } = await drawing(DRAWING);
    freeze("op-1", [tab.tabLifetimeId]);
    await settle(1);
    const viewMode = boardPropsFromRender(render.mock.calls.at(-1)![0]).viewModeEnabled;
    board.stroke({ id: "stroke", type: "rectangle", version: 1, versionNonce: 1, isDeleted: false });
    await new Promise((resolve) => setTimeout(resolve, 400));
    const frozenText = tab.content;
    lowerCloseBarrier("op-1");
    await new Promise((resolve) => setTimeout(resolve, 400));

    expect({ viewMode, frozenText, after: tab.content.includes('"stroke"') }).toEqual({
      viewMode: true,
      frozenText: DRAWING,
      after: true,
    });
  });
});

describe("a drawing's hold", () => {
  test("reports a change whose count threw as uncaptured", async () => {
    const { tab, board } = await drawing(DRAWING);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    board.stroke({ id: "stroke", type: "rectangle", version: 1, versionNonce: 1, isDeleted: false });
    countFails.on = true;
    const failed = holdTabEdits(tab.id);
    countFails.on = false;

    expect({ failed, inBuffer: tab.content.includes('"stroke"') }).toEqual({ failed: true, inBuffer: true });
  });

  test("reports a change whose count threw as uncaptured on a drawing whose copy was already kept", async () => {
    stopRecovery = installRecovery();
    const kept = JSON.stringify({ type: "excalidraw", version: 2, source: "chan", elements: [{ id: "kept", type: "rectangle", version: 1, versionNonce: 1, isDeleted: false }], appState: {}, files: {} });
    const { tab, board } = await drawing(kept);
    const protectedBefore = storeCopyNow(tab.tabLifetimeId).stored && copyStatus(tab.tabLifetimeId).stored;
    vi.spyOn(console, "warn").mockImplementation(() => {});
    board.stroke({ id: "stroke", type: "rectangle", version: 1, versionNonce: 1, isDeleted: false });
    countFails.on = true;
    const failed = holdTabEdits(tab.id);
    countFails.on = false;

    expect({ protectedBefore, failed }).toEqual({ protectedBefore: true, failed: true });
  });

  test("reports a change it counted as captured", async () => {
    const { tab, board } = await drawing(DRAWING);
    board.stroke({ id: "stroke", type: "rectangle", version: 1, versionNonce: 1, isDeleted: false });

    expect({ held: holdTabEdits(tab.id), inBuffer: tab.content.includes('"stroke"') }).toEqual({ held: false, inBuffer: true });
  });
});
