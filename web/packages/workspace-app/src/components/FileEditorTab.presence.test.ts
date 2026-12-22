// @vitest-environment jsdom
//
// The carets of a pumped tab's peers in its mounted editor, and the tab's own caret going out. A caret the live socket relays shows with its peer's name flag and goes when the socket says it went, a snapshot answer's carets show with no flag, an editor that mounts again shows at once what is known, and every caret ends when the socket goes. A caret that comes while the editor holds input it has not read waits until the input is read, which keeps it. The tab's own caret goes out at most every 100 ms, as it is when the throttle fires, from the editor that holds the tab's caret, and not while the tab is read only or a close holds it. A roster that renames a peer renames its flag. The pump runs over a fake document socket behind the transport's factory.

import { EditorView } from "@codemirror/view";
import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");

import FileEditorTab from "./FileEditorTab.svelte";
import { hello, snapshot } from "../__tests__/replicaPump";
import { blank, docSockets, goLive, installDocSockets, lastDocSocket, load, turns, type DocSocket } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { sessionWindowId } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { peersIn } from "../editor/collab/remoteCursors";
import { closeBarrierOp, lowerCloseBarrier, raiseCloseBarrier } from "../state/closeBarrier.svelte";
import { setNotifyHandler } from "../state/notify.svelte";
import { applySessionRoster } from "../state/session.svelte";
import { onWatchEvent } from "../state/store.svelte";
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
const PEER = { id: 7, w: "peer-window", anchor: 1, head: 3, version: 1 };
/// The flag of a peer the roster does not name yet: its window id's first eight characters.
const UNNAMED = "peer-win";

const mounted: Array<Record<string, unknown>> = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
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
async function pumpedTab(live = true): Promise<HTMLElement> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  if (live) goLive();
  return host();
}

async function host(): Promise<HTMLElement> {
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } }));
  await settle();
  return target;
}

function editorOf(target: HTMLElement): EditorView {
  return EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
}

async function deliver(...frames: unknown[]): Promise<void> {
  lastDocSocket().deliver(...frames);
  await settle();
}

/// The carets the editor shows: each one's flag and whether it shows anew.
function carets(target: HTMLElement): Array<{ flag: string; fresh: boolean }> {
  return [...target.querySelectorAll<HTMLElement>(".cm-peer-caret")].map((c) => ({
    flag: c.querySelector(".cm-peer-flag")?.textContent ?? "",
    fresh: c.dataset.fresh === "true",
  }));
}

function cursorsSent(s: DocSocket = lastDocSocket()): unknown[] {
  return s.sent.filter((f) => (f as { type?: unknown }).type === "cursor");
}

/// Writes into the editor's content behind CodeMirror's back, as input it has not read yet.
function typeIntoDom(view: EditorView, text: string): void {
  const line = view.contentDOM.querySelector(".cm-line");
  if (!line) throw new Error("no line in the content DOM");
  line.append(document.createTextNode(text));
}

describe("a pumped tab's peers", () => {
  test("show a caret with the peer's flag from a cursor frame, and lose it when the socket says the peer went", async () => {
    const target = await pumpedTab();
    await deliver({ type: "cursor", ...PEER });
    const moved = carets(target);
    await deliver({ type: "cursor-gone", id: 7 });

    expect({ moved, gone: carets(target) }).toEqual({ moved: [{ flag: UNNAMED, fresh: true }], gone: [] });
  });

  test("show the carets a snapshot answer names, with no flag shown anew", async () => {
    const target = await pumpedTab(false);
    await deliver(hello(), snapshot("hello\n", 1, "gap", 0, { cursors: [PEER] }));

    expect(carets(target)).toEqual([{ flag: UNNAMED, fresh: false }]);
  });

  test("show in an editor that mounts again what was known before, with no new frame", async () => {
    await pumpedTab();
    await deliver({ type: "cursor", ...PEER });
    unmount(mounted.pop()!);
    const target = await host();

    expect(carets(target)).toEqual([{ flag: UNNAMED, fresh: false }]);
  });

  test("end when the socket goes", async () => {
    const target = await pumpedTab();
    await deliver({ type: "cursor", ...PEER });
    const shown = carets(target).length;
    lastDocSocket().onclose?.({ code: 1006 });
    await settle();

    expect({ shown, after: carets(target) }).toEqual({ shown: 1, after: [] });
  });

  test("wait while the editor holds input it has not read, which it keeps, and show once it has read it, each time", async () => {
    const target = await pumpedTab();
    const view = editorOf(target);
    /// A caret heard, then input that lands before the turn ends: the editor has not read it when the caret would reach it.
    async function heardOverInput(caret: unknown, input: string): Promise<{ waiting: number; shown: number }> {
      lastDocSocket().deliver(caret);
      typeIntoDom(view, input);
      await settle();
      const waiting = carets(target).length;
      await vi.advanceTimersByTimeAsync(100);
      await settle();
      return { waiting, shown: carets(target).length };
    }
    const first = await heardOverInput({ type: "cursor", ...PEER }, "X");
    const second = await heardOverInput({ type: "cursor", ...PEER, id: 8, w: "other-window" }, "Y");

    expect({ first, second, text: view.state.doc.toString(), tab: readTab(TAB)!.content }).toEqual({
      first: { waiting: 0, shown: 1 },
      second: { waiting: 1, shown: 2 },
      text: "helloXY\n",
      tab: "helloXY\n",
    });
  });

  test("of this window are no peers", async () => {
    const target = await pumpedTab();
    await deliver({ type: "cursor", ...PEER, id: 9, w: sessionWindowId() });

    expect(carets(target)).toEqual([]);
  });

  test("take the name a roster gives them, with no flag shown anew", async () => {
    const target = await pumpedTab(false);
    await deliver(hello(), snapshot("hello\n", 1, "gap", 0, { cursors: [PEER] }));
    onWatchEvent({ type: "session_roster", participants: [{ window_id: PEER.w, name: "Pat", role: "follower", status: "live" }], leader: null });
    await settle();

    expect(carets(target)).toEqual([{ flag: "Pat", fresh: false }]);
  });

  test("are not heard while a close holds the tab", async () => {
    const target = await pumpedTab();
    const socket = lastDocSocket();
    raiseCloseBarrier("op-test", { kind: "page" });
    await settle();
    socket.deliver({ type: "cursor", ...PEER });
    await settle();

    expect({ closed: socket.closed, carets: carets(target), view: peersIn(editorOf(target).state).size }).toEqual({ closed: true, carets: [], view: 0 });
  });
});

describe("a pumped tab's own caret", () => {
  test("goes out at most every 100 ms, as it is when the throttle fires", async () => {
    const target = await pumpedTab();
    const view = editorOf(target);
    for (const at of [1, 2, 3]) view.dispatch({ selection: { anchor: at } });
    await vi.advanceTimersByTimeAsync(99);
    const early = cursorsSent().length;
    await vi.advanceTimersByTimeAsync(1);

    expect({ early, sent: cursorsSent() }).toEqual({ early: 0, sent: [{ type: "cursor", anchor: 3, head: 3 }] });
  });

  test("goes out from the editor that holds the tab's caret, the one mounted last, and not from another body's", async () => {
    const first = await pumpedTab();
    const second = await host();
    editorOf(first).dispatch({ selection: { anchor: 1 } });
    await vi.advanceTimersByTimeAsync(100);
    const fromFirst = cursorsSent().length;
    editorOf(second).dispatch({ selection: { anchor: 2, head: 4 } });
    await vi.advanceTimersByTimeAsync(100);

    expect({ fromFirst, sent: cursorsSent() }).toEqual({ fromFirst: 0, sent: [{ type: "cursor", anchor: 2, head: 4 }] });
  });

  test("goes out from the body left once the one that held the tab's caret goes", async () => {
    const first = await pumpedTab();
    await host();
    unmount(mounted.pop()!);
    await settle();
    editorOf(first).dispatch({ selection: { anchor: 4 } });
    await vi.advanceTimersByTimeAsync(100);

    expect(cursorsSent()).toEqual([{ type: "cursor", anchor: 4, head: 4 }]);
  });

  test("goes out from the body that takes the focus", async () => {
    const first = await pumpedTab();
    await host();
    const view = editorOf(first);
    view.focus();
    // CodeMirror tells its view of a focus change a moment after the event.
    await vi.advanceTimersByTimeAsync(200);
    const atFocus = cursorsSent();
    view.dispatch({ selection: { anchor: 5 } });
    await vi.advanceTimersByTimeAsync(100);

    expect({ focused: view.hasFocus, atFocus: atFocus.length, last: cursorsSent().at(-1) }).toEqual({
      focused: true,
      atFocus: 1,
      last: { type: "cursor", anchor: 5, head: 5 },
    });
  });

  test("waits while the editor holds input it has not read, and goes out once it has", async () => {
    const target = await pumpedTab();
    const view = editorOf(target);
    view.dispatch({ selection: { anchor: 2 } });
    await vi.advanceTimersByTimeAsync(99);
    // The input lands in the turn in which the throttle fires: the editor has not read it then.
    typeIntoDom(view, "X");
    vi.advanceTimersByTime(1);
    const held = cursorsSent().length;
    await vi.advanceTimersByTimeAsync(200);

    expect({ held, text: view.state.doc.toString(), sent: cursorsSent() }).toEqual({
      held: 0,
      text: "helloX\n",
      sent: [{ type: "cursor", anchor: 2, head: 2 }],
    });
  });

  test("does not go out while the tab is read only", async () => {
    const target = await pumpedTab();
    readTab(TAB)!.readMode = true;
    await settle();
    editorOf(target).dispatch({ selection: { anchor: 2 } });
    await vi.advanceTimersByTimeAsync(200);

    expect(cursorsSent()).toEqual([]);
  });

  test("does not go out while a close holds the tab", async () => {
    const target = await pumpedTab();
    raiseCloseBarrier("op-test", { kind: "page" });
    await settle();
    editorOf(target).dispatch({ selection: { anchor: 2 } });
    await vi.advanceTimersByTimeAsync(200);

    expect(docSockets.flatMap((s) => cursorsSent(s))).toEqual([]);
  });
});
