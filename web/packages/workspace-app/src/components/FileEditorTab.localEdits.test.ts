// @vitest-environment jsdom
//
// The person's edits of a mounted tab move the count of the tab's lifetime
// (`localEditRevision`), whichever editor took them and whether or not a
// live session holds the tab: typing in a classic tab, in a draft and in a
// live one, a table cell, a stroke on a board with no session. A change the
// person did not make there moves nothing: a peer's update into an attached
// editor, the session's own replace and replay at its attach, the tab's text
// applied from outside. Typing in a classic tab's editor is also the person
// going on with the tab: a close the host reported and never froze, which
// holds the tab's autosave while it waits, ends there, and the autosave
// writes. The editors' flush registered for the tab holds input with nothing
// sent, or sends it, and the hold says whether input stayed unread.

import { ChangeSet } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const board = vi.hoisted(() => ({
  props: null as null | { onLocalEdit?: () => void },
  hold: null as null | (() => void),
  flush: null as null | (() => void),
}));

/// The board island, replaced by a stand-in that records what the tab asks
/// of it and hands back the props it was given.
vi.mock("../editor/ExcalidrawCanvas.svelte", () => ({
  default: (_anchor: unknown, props: { onLocalEdit?: () => void }) => {
    board.props = props;
    return {
      focusCanvas() {},
      flushPendingEdits: () => board.flush?.(),
      holdPendingEdits: () => board.hold?.(),
      restoreOverScene: () => "not-live" as const,
    };
  },
}));

import FileEditorTab from "./FileEditorTab.svelte";
import { fakeHost, type FakeHost } from "../__tests__/closePreflightHost";
import { draftPath } from "../__tests__/drafts";
import { fileTab } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { closeDocumentId, resetClosePreflightForTests, startClosePreflight } from "../state/closePreflight.svelte";
import { resetDocSyncForTests } from "../state/docSync.svelte";
import { localEditRevision } from "../state/recoveryCopies.svelte";
import { resetSceneSyncForTests } from "../state/sceneSync.svelte";
import { refreshWorkspace } from "../state/store.svelte";
import {
  classicWriteSuspended,
  clearRecentlyClosedTabsForTest,
  holdTabEdits,
  layout,
  localEditsForTests,
  sendTabEdits,
  setTabContent,
  type FileTab,
  type LeafNode,
} from "../state/tabs.svelte";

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
    dispatchEvent() {
      return false;
    },
  }),
});

/// A document session's socket that answers only what a test feeds it.
class FakeDocSocket {
  readyState = 0;
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {
    docSockets.push(this);
  }
  send(s: string): void {
    this.sent.push(s);
  }
  close(): void {
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }
  frame(f: unknown): void {
    this.onmessage?.({ data: JSON.stringify(f) });
  }
  pushes(): Record<string, unknown>[] {
    return this.sent.map((s) => JSON.parse(s) as Record<string, unknown>).filter((f) => f.type === "push");
  }
}

const PANE = "local-edits-pane";
const PATH = "notes/live.md";
const docSockets: FakeDocSocket[] = [];
const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;
let desktop: FakeHost | null = null;

beforeEach(async () => {
  docSockets.length = 0;
  board.props = null;
  board.hold = null;
  board.flush = null;
  localStorage.setItem("chan.docsync", "1");
  timers = trackTimers();
  installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 2, textCount: 2 },
    files: [
      { path: PATH, kind: "document", size: 5, mtime: 100, content: "hello" },
      { path: "data/t.csv", kind: "text", size: 24, mtime: 100, content: "name,qty\napple,1\npear,2\n" },
    ],
  });
  setSocketFactory((url) => new FakeDocSocket(url) as unknown as WebSocket);
  await refreshWorkspace();
});

afterEach(async () => {
  resetClosePreflightForTests();
  desktop?.remove();
  desktop = null;
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  await settle(2);
  clearRecentlyClosedTabsForTest();
  resetDocSyncForTests();
  resetSceneSyncForTests();
  setSocketFactory(null);
  uninstallDemoWorkspace();
  timers.release();
  localStorage.clear();
  vi.restoreAllMocks();
});

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
}

/// Mounts `seed` alone in a pane and answers the tab as the layout holds it.
async function host(seed: FileTab): Promise<{ tab: FileTab; target: HTMLElement }> {
  layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: [seed], activeTabId: seed.id } };
  layout.rootId = PANE;
  layout.activePaneId = PANE;
  const tab = (layout.nodes[PANE] as LeafNode).tabs[0] as FileTab;
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab, active: true, focused: false } }));
  await settle();
  return { tab, target };
}

/// A live tab of PATH over "hello", attached to a session whose snapshot
/// holds `server`.
async function attached(mode: "source" | "wysiwyg", content = "hello", server = "hello") {
  const { tab, target } = await host(fileTab({ id: "live-tab", path: PATH, mode, content, saved: "hello", savedMtimeNs: "1000000000" }));
  expect(docSockets).toHaveLength(1);
  const socket = docSockets[0]!;
  socket.open();
  socket.frame({ type: "hello" });
  socket.frame({ type: "snapshot", path: PATH, version: 0, doc: server, dirty: false, mtime_ns: "1000000000", size: server.length, conflicted: false, cursors: [] });
  await settle();
  expect(tab.doc?.state).toBe("attached");
  return { tab, target, socket };
}

function editorView(target: HTMLElement): EditorView {
  const content = target.querySelector<HTMLElement>(".cm-content");
  if (!content) throw new Error("no .cm-content mounted");
  return EditorView.findFromDOM(content)!;
}

function type(view: EditorView, text: string): void {
  for (const ch of text) view.dispatch({ ...view.state.replaceSelection(ch), userEvent: "input.type" });
}

/// Commits `value` into the table's cell `cell` as the person does.
async function commitCell(target: HTMLElement, cell: string, value: string): Promise<void> {
  target.querySelector<HTMLButtonElement>(`button[data-cell="${cell}"]`)!.click();
  await settle();
  const input = target.querySelector<HTMLInputElement>(".csv-table input")!;
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  await settle();
}

describe("the person's edit moves the count of the tab's lifetime", () => {
  test.each(["source", "wysiwyg"] as const)("typing in a classic %s tab whose file the workspace does not hold", async (mode) => {
    localStorage.setItem("chan.docsync", "0");
    const { tab, target } = await host(fileTab({ id: "absent-tab", path: "notes/absent.md", mode, content: "kept", saved: "kept" }));
    const before = localEditRevision(tab.tabLifetimeId);
    type(editorView(target), "ab");
    await settle();

    expect({ content: tab.content.includes("ab"), sessions: docSockets.length, moved: localEditRevision(tab.tabLifetimeId) > before }).toEqual({
      content: true, sessions: 0, moved: true,
    });
  });

  test("typing in a draft, which takes no live session", async () => {
    const { tab, target } = await host(fileTab({ id: "draft-tab", path: draftPath("plan"), mode: "source", content: "draft", saved: "draft" }));
    const before = localEditRevision(tab.tabLifetimeId);
    type(editorView(target), "!");
    await settle();

    expect({ sessions: docSockets.length, moved: localEditRevision(tab.tabLifetimeId) > before }).toEqual({ sessions: 0, moved: true });
  });

  test("typing in a tab a live session holds", async () => {
    const { tab, target } = await attached("source");
    const before = localEditRevision(tab.tabLifetimeId);
    type(editorView(target), "!");
    await settle();

    expect(localEditRevision(tab.tabLifetimeId) > before).toBe(true);
  });

  test("a table cell committed on a tab no hub holds, which the live session's count also takes", async () => {
    const { tab, target } = await host(fileTab({ id: "csv-tab", path: "data/t.csv", fileKind: "text", mode: "table", content: "name,qty\napple,1\npear,2\n", saved: "name,qty\napple,1\npear,2\n" }));
    const before = { lifetime: localEditRevision(tab.tabLifetimeId), session: localEditsForTests(tab.id) };
    await commitCell(target, "1:1", "5");

    expect({
      content: tab.content,
      lifetime: localEditRevision(tab.tabLifetimeId) > before.lifetime,
      session: localEditsForTests(tab.id) > before.session,
    }).toEqual({ content: "name,qty\napple,5\npear,2\n", lifetime: true, session: true });
  });

  test("a board's own count of a change with no session", async () => {
    const { tab } = await host(fileTab({ id: "board-tab", path: "boards/b.excalidraw", fileKind: "text", mode: "canvas", content: "{}", saved: "{}" }));
    await vi.waitFor(() => expect(board.props).not.toBeNull());
    const before = localEditRevision(tab.tabLifetimeId);
    board.props!.onLocalEdit!();

    expect(localEditRevision(tab.tabLifetimeId)).toBe(before + 1);
  });
});

describe("a close the host reported and never froze, which holds the tab's autosave", () => {
  test.each(["source", "wysiwyg"] as const)("ends when the person types in a classic %s tab's editor: the autosave writes", async (mode) => {
    localStorage.setItem("chan.docsync", "0");
    desktop = fakeHost();
    const { tab, target } = await host(fileTab({ id: "reported-tab", path: PATH, mode, content: "hello, not saved", saved: "hello", savedMtimeNs: "100000000000" }));
    startClosePreflight();
    await vi.waitFor(() => expect(closeDocumentId()).not.toBeNull());
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 200, mtime_ns: "200000000000" } as never);
    desktop.request({ requestId: "req-1", documentId: closeDocumentId(), action: "quit", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await vi.waitFor(() => expect(desktop!.reports()).toHaveLength(1));
    const reported = { count: desktop.reports()[0]!.unconfirmedCount, held: classicWriteSuspended(tab.tabLifetimeId) };
    type(editorView(target), "!");
    await settle();
    const typed = { held: classicWriteSuspended(tab.tabLifetimeId), writes: write.mock.calls.length };
    // The autosave comes due 800 ms after the edit.
    await new Promise((resolve) => setTimeout(resolve, 1_000));
    await settle();

    expect({ reported, typed, writes: write.mock.calls.length, saved: tab.saved === tab.content }).toEqual({
      reported: { count: 1, held: true },
      typed: { held: false, writes: 0 },
      writes: 1,
      saved: true,
    });
  });
});

describe("a change the person did not make there moves nothing", () => {
  test.each(["source", "wysiwyg"] as const)("a peer's update into an attached %s editor", async (mode) => {
    const { tab, target, socket } = await attached(mode);
    const before = localEditRevision(tab.tabLifetimeId);
    socket.frame({ type: "updates", version: 0, updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 5, insert: "!" }, 5).toJSON() }] });
    await settle();
    const peer = { text: editorView(target).state.doc.toString(), count: localEditRevision(tab.tabLifetimeId) };
    type(editorView(target), "?");
    await settle();

    expect({ peer, typed: localEditRevision(tab.tabLifetimeId) > before }).toEqual({ peer: { text: "hello!", count: before }, typed: true });
  });

  test("the session's own replace and replay of the tab's text at its attach", async () => {
    const { tab, target, socket } = await attached("source", "helloZ", "hello");

    expect({ text: editorView(target).state.doc.toString(), pushes: socket.pushes().length, count: localEditRevision(tab.tabLifetimeId) }).toEqual({
      text: "helloZ", pushes: 1, count: 0,
    });
  });

  test("the tab's text applied from outside into a classic editor", async () => {
    localStorage.setItem("chan.docsync", "0");
    const { tab, target } = await host(fileTab({ id: "classic-tab", path: PATH, mode: "source", content: "hello", saved: "hello" }));
    setTabContent(tab, "hello from outside");
    await settle();

    expect({ text: editorView(target).state.doc.toString(), count: localEditRevision(tab.tabLifetimeId) }).toEqual({
      text: "hello from outside", count: 0,
    });
  });
});

describe("the editors' flush registered for the tab", () => {
  test("its hold reads true while the editor holds a key it has not read, and false once it reads it", async () => {
    localStorage.setItem("chan.docsync", "0");
    const { tab, target } = await host(fileTab({ id: "held-tab", path: PATH, mode: "source", content: "hello", saved: "hello" }));
    const input = (editorView(target) as unknown as { inputState: Record<string, unknown> }).inputState;
    input.pendingIOSKey = { key: "Enter", keyCode: 13, mods: 0 };
    const pending = holdTabEdits(tab.id);
    input.pendingIOSKey = undefined;

    expect({ pending, read: holdTabEdits(tab.id), text: tab.content }).toEqual({ pending: true, read: false, text: "hello" });
  });

  test("a board's hold asks the board to hold, and its send to flush, each never the other", async () => {
    const { tab } = await host(fileTab({ id: "board-tab", path: "boards/b.excalidraw", fileKind: "text", mode: "canvas", content: "{}", saved: "{}" }));
    await vi.waitFor(() => expect(board.props).not.toBeNull());
    const calls: string[] = [];
    board.hold = () => calls.push("hold");
    board.flush = () => calls.push("flush");
    const held = holdTabEdits(tab.id);
    const afterHold = [...calls];
    sendTabEdits(tab.id);

    expect({ held, afterHold, all: calls }).toEqual({ held: false, afterHold: ["hold"], all: ["hold", "flush"] });
  });

  test("a tab whose editor is gone holds nothing", async () => {
    localStorage.setItem("chan.docsync", "0");
    const { tab } = await host(fileTab({ id: "gone-editor", path: PATH, mode: "source", content: "hello", saved: "hello" }));
    unmount(mounted.pop()!);
    await settle(2);

    expect(holdTabEdits(tab.id)).toBe(false);
  });
});
