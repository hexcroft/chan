// @vitest-environment jsdom
//
// What a page keeps of its unsaved tabs, read the way a person and a later
// page load meet it: two unsaved tabs of one file each keep their own text in
// storage; a copy the store refuses is said on the tab, in text the tab
// shows; a hide stores a drawing's pending stroke with nothing sent; and a
// table cell committed on a tab no hub holds is the person's edit. Each is
// driven through the mounted FileEditorTab over the in-memory demo
// workspace, the tabs module's `flushEditsToRecovery` (what the page runs as
// it goes), the table's own cell editor and the page's hide event, and read
// from the whole of jsdom's localStorage, value by value, whatever the keys.
//
// The app root installs the recovery modules where the build has them
// (`installRecoveryCopies`, `installRecoveryOffers`); each test installs them
// the same way when they are there, and installs nothing when they are not,
// as such a root installs nothing of the kind.

import { vi } from "vitest";

await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  Object.defineProperty(globalThis.navigator, "locks", { value: manager.client("this-window"), configurable: true });
});

/// Every HTTP request the page makes through the transport, recorded on its
/// way to the fetch installed (the demo workspace's).
const wire = vi.hoisted(() => ({ requests: [] as string[] }));

vi.mock("../api/transport", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/transport")>();
  return {
    ...actual,
    setFetchImpl: (impl: Parameters<typeof actual.setFetchImpl>[0]) =>
      actual.setFetchImpl(
        impl === null
          ? null
          : (input, init) => {
              wire.requests.push(`${(init?.method ?? "GET").toUpperCase()} ${input}`);
              return impl(input, init);
            },
      ),
  };
});

import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import { drawableBoard, drawableBoards, standInForBoards } from "../__tests__/excalidraw";
import { settleLocks } from "../__tests__/fakeLocks";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { resetDocSyncForTests } from "../state/docSync.svelte";
import { resetSceneSyncForTests } from "../state/sceneSync.svelte";
import { refreshWorkspace, teardown } from "../state/store.svelte";
import {
  flushEditsToRecovery,
  layout,
  localEditsForTests,
  setTabContent,
  splitPane,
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
    dispatchEvent: () => false,
  }),
});

const PATH = "notes/plan.md";
const DISK = "# Plan\n";
const BOARD = "notes/board.excalidraw";
const EMPTY = '{"type":"excalidraw","version":2,"source":"chan","elements":[],"appState":{},"files":{}}';
const MTIME = "1000000000";
const CSV = "data/t.csv";
const CELLS = "name,qty\napple,1\npear,2\n";

/// The recovery modules the app root installs, where the build has them.
const recoveryModules = import.meta.glob(["../state/recoveryCopies.svelte.ts", "../state/recoveryOffers.svelte.ts"]);

/// Installs the recovery modules as the app root does, when the build has
/// them; returns their teardown.
async function installAsTheRootDoes(): Promise<() => void> {
  const copies = recoveryModules["../state/recoveryCopies.svelte.ts"];
  const offers = recoveryModules["../state/recoveryOffers.svelte.ts"];
  if (!copies || !offers) return () => {};
  const { installRecoveryCopies } = (await copies()) as { installRecoveryCopies: () => () => void };
  const { installRecoveryOffers } = (await offers()) as { installRecoveryOffers: () => () => void };
  const stopCopies = installRecoveryCopies();
  const stopOffers = installRecoveryOffers();
  return () => {
    stopOffers();
    stopCopies();
  };
}

/// A drawing's session socket that answers only what a test feeds it.
class SceneSocket {
  readyState = 0;
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {
    sockets.push(this);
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
  frame(f: Record<string, unknown>): void {
    this.onmessage?.({ data: JSON.stringify(f) });
  }
  /// The pushes sent that carry the element `id`.
  pushesOf(id: string): number {
    return this.sent
      .map((s) => JSON.parse(s) as { type?: string; elements?: Array<{ id?: unknown }> })
      .filter((f) => f.type === "push" && (f.elements ?? []).some((el) => el.id === id)).length;
  }
}

const sockets: SceneSocket[] = [];
const mounted: Array<Record<string, unknown>> = [];
let stopRecovery: () => void = () => {};
let timers: TimerTrack;
/// A recovery write whose value holds this text is refused as a full store
/// refuses it.
let refuseHolding: string | null = null;
let refusals = 0;

beforeEach(async () => {
  sockets.length = 0;
  wire.requests.length = 0;
  refuseHolding = null;
  refusals = 0;
  timers = trackTimers();
  installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 3, textCount: 3 },
    files: [
      { path: PATH, kind: "document", size: DISK.length, mtime: 100, content: DISK },
      { path: BOARD, kind: "text", size: EMPTY.length, mtime: 100, content: EMPTY },
      { path: CSV, kind: "text", size: CELLS.length, mtime: 100, content: CELLS },
    ],
  });
  await refreshWorkspace();
  localStorage.clear();
  localStorage.setItem("chan.docsync", "0");
  const realSet = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (refuseHolding !== null && String(value).includes(refuseHolding)) {
      refusals += 1;
      throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
    }
    realSet.call(this, key, value);
  });
  stopRecovery = await installAsTheRootDoes();
});

afterEach(async () => {
  vi.useRealTimers();
  refuseHolding = null;
  Reflect.deleteProperty(document, "visibilityState");
  for (const app of mounted.splice(0)) unmount(app);
  stopRecovery();
  stopRecovery = () => {};
  document.body.innerHTML = "";
  await settle();
  teardown();
  resetDocSyncForTests();
  resetSceneSyncForTests();
  setSocketFactory(null);
  resetLayout([]);
  uninstallDemoWorkspace();
  timers.release();
  localStorage.clear();
  vi.restoreAllMocks();
});

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await settleLocks(10);
    await new Promise((r) => setTimeout(r, 0));
  }
}

/// Mounts the body of the tab `id` as the layout holds it.
async function mountTab(id: string): Promise<{ target: HTMLElement; tab: FileTab }> {
  const tab = readTab(id)!;
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab, active: true, focused: false } }));
  await settle();
  return { target, tab };
}

/// The keys of every stored value that holds `text`, whatever the key.
function keysHolding(text: string): string[] {
  const out: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i);
    if (key !== null && (localStorage.getItem(key) ?? "").includes(text)) out.push(key);
  }
  return out;
}

/// Whether an element and every element around it may be seen.
function shown(el: Element | null): boolean {
  for (let e = el; e; e = e.parentElement) {
    if (e.hasAttribute("hidden") || e.getAttribute("aria-hidden") === "true") return false;
    const style = getComputedStyle(e);
    if (style.display === "none" || style.visibility === "hidden") return false;
  }
  return true;
}

/// The text the tab shows, from its shown elements alone.
function shownText(target: HTMLElement): string {
  const parts: string[] = [];
  const walker = document.createTreeWalker(target, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const text = node.textContent?.trim();
    if (text && shown(node.parentElement)) parts.push(text);
  }
  return parts.join(" ");
}

/// A sentence that says the tab's recovery copy was not kept.
const NOT_KEPT = /recovery copy[^.]*\b(not kept|not stored|could not be (kept|stored|saved))|storage is full/i;

describe("two unsaved tabs of one file", () => {
  test("each keeps its own text in storage once the page puts its edits there", async () => {
    const left = resetLayout([fileTab({ id: "one", path: PATH, content: `${DISK}words of the first tab\n`, saved: DISK })]);
    const rightId = splitPane(left.id, "row", "after");
    if (!rightId) throw new Error("split refused");
    const right = layout.nodes[rightId] as LeafNode;
    right.tabs = [fileTab({ id: "two", path: PATH, content: `${DISK}words of the second tab\n`, saved: DISK })];
    right.activeTabId = "two";
    await mountTab("one");
    await mountTab("two");

    flushEditsToRecovery();
    const one = keysHolding("words of the first tab");
    const two = keysHolding("words of the second tab");

    expect({ one: one.length > 0, two: two.length > 0 }, JSON.stringify({ one, two })).toEqual({ one: true, two: true });
  });
});

describe("a copy the store refuses", () => {
  test("is said on the tab, in text it shows, while the store refuses it, and not while a copy is kept", async () => {
    resetLayout([fileTab({ id: "full", path: PATH, content: `${DISK}kept words\n`, saved: DISK })]);
    const { target } = await mountTab("full");
    flushEditsToRecovery();
    await settle();
    const kept = { stored: keysHolding("kept words").length > 0, says: NOT_KEPT.test(shownText(target)) };

    refuseHolding = "refused words";
    setTabContent(readTab("full")!, `${DISK}refused words\n`);
    await settle();
    flushEditsToRecovery();
    await settle();
    const refused = { attempted: refusals > 0, stored: keysHolding("refused words").length > 0, says: NOT_KEPT.test(shownText(target)) };
    const shownWhenRefused = shownText(target);

    refuseHolding = null;
    setTabContent(readTab("full")!, `${DISK}kept again\n`);
    await settle();
    flushEditsToRecovery();
    await settle();
    const keptAgain = { stored: keysHolding("kept again").length > 0, says: NOT_KEPT.test(shownText(target)) };

    expect({ kept, refused, keptAgain }, shownWhenRefused).toEqual({
      kept: { stored: true, says: false },
      refused: { attempted: true, stored: false, says: true },
      keptAgain: { stored: true, says: false },
    });
  });
});

describe("a hide with a drawing's stroke still waiting for its serialize", () => {
  const STROKE = "stroke-held-at-hide";

  beforeEach(async () => {
    localStorage.setItem("chan.scenesync", "1");
    await standInForBoards();
    drawableBoards();
    setSocketFactory((url) => new SceneSocket(url) as unknown as WebSocket);
  });

  /// A drawing open on a board a test can draw on, its live session
  /// attached over a socket that has taken an empty scene, with a stroke
  /// drawn and its serialize still waiting on a clock that does not move.
  async function strokeWaiting(id: string): Promise<{ tab: FileTab; sock: SceneSocket }> {
    resetLayout([fileTab({ id, path: BOARD, fileKind: "text", mode: "canvas", content: EMPTY, saved: EMPTY, savedMtimeNs: MTIME })]);
    await mountTab(id);
    const board = await drawableBoard();
    await board.start();
    await settle();
    expect(sockets).toHaveLength(1);
    const sock = sockets[0]!;
    sock.open();
    sock.frame({
      type: "snapshot", path: BOARD, version: 0, elements: [], appState: {}, files: {}, dirty: false, conflicted: false,
      mtime_ns: MTIME, cursors: [],
    });
    await settle();
    vi.useFakeTimers();
    board.stroke({ id: STROKE, type: "freedraw", version: 1, versionNonce: 1, isDeleted: false });
    flushSync();
    expect(readTab(id)!.content).not.toContain(STROKE);
    return { tab: readTab(id)!, sock };
  }

  async function hideAndRead(id: string, hide: () => void) {
    const { sock } = await strokeWaiting(id);
    const frames = sock.sent.length;
    const requests = wire.requests.length;
    hide();
    const atHide = {
      stored: keysHolding(STROKE).length > 0,
      frames: sock.sent.slice(frames),
      requests: wire.requests.slice(requests),
    };
    vi.advanceTimersByTime(1000);
    return { atHide, sentOnceTimersRun: sock.pushesOf(STROKE) };
  }

  const nothingSent = { atHide: { stored: true, frames: [], requests: [] }, sentOnceTimersRun: 1 };

  test("the page's flush as it hides stores the stroke and sends nothing; the stroke is sent once when timers run", async () => {
    expect(await hideAndRead("board-flush", () => flushEditsToRecovery())).toEqual(nothingSent);
  });

  test("visibilitychange to hidden, as the page's handlers see it, stores the stroke and sends nothing", async () => {
    const result = await hideAndRead("board-hidden", () => {
      Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "hidden" });
      document.dispatchEvent(new Event("visibilitychange"));
    });

    expect(result).toEqual(nothingSent);
  });
});

describe("a table cell committed on a tab no hub holds", () => {
  test("counts as the person's edit", async () => {
    resetLayout([fileTab({ id: "cells", path: CSV, fileKind: "text", mode: "table", content: CELLS, saved: CELLS })]);
    const { target } = await mountTab("cells");
    const before = localEditsForTests("cells");

    target.querySelector<HTMLButtonElement>('button[data-cell="1:1"]')!.click();
    await settle();
    const input = target.querySelector<HTMLInputElement>(".csv-table input")!;
    input.value = "5";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await settle();

    expect({ content: readTab("cells")!.content, counted: localEditsForTests("cells") > before }).toEqual({
      content: "name,qty\napple,5\npear,2\n",
      counted: true,
    });
  });
});
