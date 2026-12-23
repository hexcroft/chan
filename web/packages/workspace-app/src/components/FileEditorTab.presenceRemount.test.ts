// @vitest-environment jsdom
//
// Where a pumped tab's peers' carets show in an editor built after the person edited the text. A caret the live socket relayed moves with the person's own edits in the editor that shows it, and an editor built later shows it where it moved, never back where the socket last said it: one that mounts again, one mounted beside it, and every editor rebuilt once input it had not read is read. Until the socket says where a peer is again: a caret it moved since shows where it says. The pump runs over a fake document socket behind the transport's factory.

import { EditorView } from "@codemirror/view";
import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");

import FileEditorTab from "./FileEditorTab.svelte";
import { hello, snapshot } from "../__tests__/replicaPump";
import { blank, goLive, installDocSockets, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { peersIn } from "../editor/collab/remoteCursors";
import { closeBarrierOp, lowerCloseBarrier } from "../state/closeBarrier.svelte";
import { setNotifyHandler } from "../state/notify.svelte";
import { applySessionRoster } from "../state/session.svelte";
import { resetTabDocsForTests } from "../state/tabDocs.svelte";
import { clearRecentlyClosedTabsForTest } from "../state/tabs.svelte";

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Element.prototype.scrollIntoView = () => {};
Object.defineProperty(window, "matchMedia", {
  configurable: true,
  value: (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent: () => false,
  }),
});

const TAB = "pumped-tab";
/// A peer's selection from 1 to 3 of "hello\n".
const PEER = { id: 7, w: "peer-window", anchor: 1, head: 3, version: 1 };
/// The same selection once "XYZ" went in at the start of the text.
const MOVED = { anchor: 4, head: 6 };
/// Another peer, whose caret a test has the socket relay while the first one stays put.
const OTHER = { id: 8, w: "other-window", anchor: 0, head: 0, version: 1 };

const mounted: Array<Record<string, unknown>> = [];

beforeEach(() => {
  vi.useFakeTimers();
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  const op = closeBarrierOp();
  if (op !== null) lowerCloseBarrier(op);
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  applySessionRoster({});
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

/// A pumped tab of "hello\n", its body mounted; `live` answers its socket's attach first.
async function pumpedTab(live = true): Promise<EditorView> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  if (live) goLive();
  return host();
}

/// Mounts another body of the tab, and answers its editor.
async function host(): Promise<EditorView> {
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } }));
  await settle();
  return EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
}

/// Mounts the tab's body again in place of the one mounted last.
async function remount(): Promise<EditorView> {
  unmount(mounted.pop()!);
  await settle();
  return host();
}

async function deliver(...frames: unknown[]): Promise<void> {
  lastDocSocket().deliver(...frames);
  await settle();
}

/// Where the editor shows a peer's selection, or null where it shows none.
function shown(view: EditorView, id: number): { anchor: number; head: number } | null {
  const p = peersIn(view.state).get(id);
  return p === undefined ? null : { anchor: p.anchor, head: p.head };
}

/// The person types "XYZ" at the start of the text, ahead of every peer's caret.
function typeAhead(view: EditorView): void {
  view.dispatch({ changes: { from: 0, insert: "XYZ" }, userEvent: "input.type" });
}

/// Writes into the editor's content behind CodeMirror's back, as input it has not read yet.
function typeIntoDom(view: EditorView, text: string): void {
  const line = view.contentDOM.querySelector(".cm-line");
  if (!line) throw new Error("no line in the content DOM");
  line.append(document.createTextNode(text));
}

/// The ways the socket tells the tab of PEER's caret: whether the socket's attach is answered first, and what it says.
const HEARD: Array<[string, boolean, () => Promise<void>]> = [
  ["a cursor frame", true, () => deliver({ type: "cursor", ...PEER })],
  ["a snapshot answer", false, () => deliver(hello(), snapshot("hello\n", 1, "gap", 0, { cursors: [PEER] }))],
];

describe("a pumped tab's peer caret, after the person edited ahead of it", () => {
  test.each(HEARD)("heard by %s shows where it moved in an editor that mounts again", async (_name, live, hear) => {
    const view = await pumpedTab(live);
    await hear();
    typeAhead(view);
    await settle();
    const before = shown(view, PEER.id);

    const again = await remount();

    expect({ before, after: shown(again, PEER.id), text: again.state.doc.toString() }).toEqual({ before: MOVED, after: MOVED, text: "XYZhello\n" });
  });

  test("shows where it moved in an editor mounted beside the one the person typed in", async () => {
    const view = await pumpedTab();
    await deliver({ type: "cursor", ...PEER });
    typeAhead(view);
    await settle();

    const beside = await host();

    expect({ typedIn: shown(view, PEER.id), beside: shown(beside, PEER.id) }).toEqual({ typedIn: MOVED, beside: MOVED });
  });

  test("stays where it moved when the editor is rebuilt for another peer's caret that came over input it had not read", async () => {
    const view = await pumpedTab();
    await deliver({ type: "cursor", ...PEER });
    typeAhead(view);
    await settle();
    lastDocSocket().deliver({ type: "cursor", ...OTHER });
    typeIntoDom(view, "Q");
    await settle();
    await vi.advanceTimersByTimeAsync(100);
    await settle();

    expect({ text: view.state.doc.toString(), peer: shown(view, PEER.id), other: shown(view, OTHER.id) }).toEqual({
      text: "XYZhelloQ\n",
      peer: MOVED,
      other: { anchor: 0, head: 0 },
    });
  });
});

describe("a pumped tab's peer caret the socket moved after the person's edit", () => {
  test("shows where the socket says, in an editor that mounts again too", async () => {
    const view = await pumpedTab();
    await deliver({ type: "cursor", ...PEER });
    typeAhead(view);
    await settle();
    await deliver({ type: "cursor", ...PEER, anchor: 2, head: 2 });
    const now = shown(view, PEER.id);

    const again = await remount();

    expect({ now, again: shown(again, PEER.id) }).toEqual({ now: { anchor: 2, head: 2 }, again: { anchor: 2, head: 2 } });
  });

  test("shows where the socket says once the editor reads input it held when the frame came, in an editor that mounts again too", async () => {
    const view = await pumpedTab();
    await deliver({ type: "cursor", ...PEER });
    typeAhead(view);
    await settle();
    lastDocSocket().deliver({ type: "cursor", ...PEER, anchor: 2, head: 2 });
    typeIntoDom(view, "Q");
    await settle();
    await vi.advanceTimersByTimeAsync(100);
    await settle();
    const read = { text: view.state.doc.toString(), peer: shown(view, PEER.id) };

    const again = await remount();

    expect({ read, again: shown(again, PEER.id) }).toEqual({
      read: { text: "XYZhelloQ\n", peer: { anchor: 2, head: 2 } },
      again: { anchor: 2, head: 2 },
    });
  });
});
