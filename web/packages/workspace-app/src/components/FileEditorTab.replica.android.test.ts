// @vitest-environment jsdom
//
// FileEditorTab on Android Chrome, mounted in the real pane layout over the
// demo workspace. There the IME writes a composition's commit into the DOM
// and CodeMirror reads it at its next animation frame. A mode switch, a pane
// move or a Reload that comes before that frame tears the editor down or
// makes it read-only, and each must leave the commit in the tab, the hub and
// the editor that shows the tab next, in a tab with a hub and in one with none.
// CodeMirror reads the user agent once, when it loads, so the agent is set
// before anything imports it. The demo speaks no document protocol, so each
// hub's pump dials a socket of the test's own, answered where a test needs
// the server to confirm the tab's edits. Every test fails on a logged or
// thrown error and on a tab body that failed to draw.

import { vi } from "vitest";

vi.hoisted(() => {
  Object.defineProperty(navigator, "userAgent", {
    configurable: true,
    value: "Mozilla/5.0 (Linux; Android 15; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.6367.219 Mobile Safari/537.36",
  });
});

/// One fake lock manager for the windows of this origin; the page under test
/// is "this-window". Installed before the recovery modules load, which take
/// their page's lock manager at load.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  Object.defineProperty(globalThis.navigator, "locks", { value: new FakeLockManager().client("this-window"), configurable: true });
});

vi.mock("./Terminals.svelte", () => ({ default: () => {} }));

/// The board island, replaced by a stand-in that answers the calls
/// FileEditorTab makes on a board with no live session.
vi.mock("../editor/ExcalidrawCanvas.svelte", () => ({
  default: () => ({ focusCanvas() {}, flushPendingEdits() {}, holdPendingEdits() {}, restoreOverScene: () => "not-live" as const }),
}));

import { EditorView } from "@codemirror/view";
import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, type MockInstance } from "vitest";

import Workspace from "./Workspace.svelte";
import { api } from "../api/client";
import { setFetchImpl } from "../api/transport";
import { DemoGraph } from "../demo/graph";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { MockReports } from "../demo/report";
import { createDemoFetch } from "../demo/router";
import { demoSocketFactory } from "../demo/socket";
import { DEMO_MAX_EDITABLE_BYTES, type MockWorkspaceStore } from "../demo/store";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { goLiveOver, installDocSocketsOver, land } from "../__tests__/replicaSync";
import { resetLayout } from "../__tests__/tabs";
import { resetDocSyncForTests } from "../state/docSync.svelte";
import { KEYBOARD_OWNER_ATTR, LAUNCHER_SHOWN_ATTR, ownerTag } from "../state/keyboardOwner.svelte";
import type { Mirror } from "../state/replica/mirror";
import { queueOf } from "../state/replica/replica";
import { resetSceneSyncForTests } from "../state/sceneSync.svelte";
import { closeOverlay, refreshWorkspace, searchPanel, syncOverlayStack, teardown } from "../state/store.svelte";
import { configureTabDocs, pumpFor, replicaSynced, resetTabDocsForTests, tabDocFor } from "../state/tabDocs.svelte";
import {
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  closeFind,
  focusPane,
  layout,
  liveFileTabById,
  moveTab,
  openFind,
  openInActivePane,
  openInPane,
  reloadTabFromDisk,
  setFindCurrentIndex,
  setFindQuery,
  setTabCaret,
  setTabContent,
  splitPane,
  toggleActiveFileTabMode,
  type FileTab,
} from "../state/tabs.svelte";

configureTabDocs({ liveTab: (id) => liveFileTabById(id) ?? undefined, setContent: setTabContent, setCaret: setTabCaret });

// jsdom lays nothing out; CodeMirror measures text at each frame.
globalThis.ResizeObserver = class {
  observe() {}
  unobserve() {}
  disconnect() {}
} as unknown as typeof ResizeObserver;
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

const PANE = "pane-test";
const PATH = "notes/a.md";
const PATH_B = "notes/b.md";
const N = "\u4f60";

const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;
let disk: MockWorkspaceStore;
let consoleError: MockInstance<typeof console.error>;
let uncaught: string[] = [];
const onError = (e: ErrorEvent): void => {
  uncaught.push(String(e.error ?? e.message));
};
const onRejection = (e: PromiseRejectionEvent): void => {
  uncaught.push(String(e.reason));
};

beforeEach(async () => {
  localStorage.clear();
  timers = trackTimers();
  disk = installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
    files: [{ path: PATH, kind: "document", size: 3, mtime: 100, content: "abc" }],
  }, { editableCap: DEMO_MAX_EDITABLE_BYTES });
  // The demo speaks no document protocol: a hub's pump dials a socket of the test's own, which a test answers where it needs the server's word.
  installDocSocketsOver(demoSocketFactory);
  await refreshWorkspace();
  resetLayout([]);
  uncaught = [];
  consoleError = vi.spyOn(console, "error");
  window.addEventListener("error", onError);
  window.addEventListener("unhandledrejection", onRejection);
});

afterEach(async () => {
  vi.useRealTimers();
  cancelPaneMode();
  const failed = document.querySelectorAll(".tab-failed").length;
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  await settle(2);
  const failures = { console: consoleError.mock.calls.map((call) => call.map(String).join(" ")), uncaught, failed };
  window.removeEventListener("error", onError);
  window.removeEventListener("unhandledrejection", onRejection);
  resetDocSyncForTests();
  resetSceneSyncForTests();
  resetTabDocsForTests();
  clearRecentlyClosedTabsForTest();
  resetLayout([]);
  teardown();
  uninstallDemoWorkspace();
  timers.release();
  localStorage.clear();
  vi.restoreAllMocks();
  expect(failures, "an error was logged or thrown, or a tab body failed to draw").toEqual({ console: [], uncaught: [], failed: 0 });
});

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
}

/// Lets the animation frames an editor asked for run.
async function frames(): Promise<void> {
  for (let i = 0; i < 3; i += 1) await new Promise((r) => requestAnimationFrame(() => r(undefined)));
  await settle(2);
}

async function mountLayout(): Promise<HTMLElement> {
  const target = document.createElement("div");
  document.body.append(target);
  mounted.push(mount(Workspace, { target }) as Record<string, unknown>);
  await settle();
  return target;
}

/// The demo transport's own read, with each file stream held before its
/// `done` line until `release`: the real parser reads the meta and the text,
/// and the load stays open.
function holdFileStreams(): { release(): void } {
  const demo = createDemoFetch(disk, new DemoGraph(disk), new MockReports([]));
  let release!: () => void;
  const released = new Promise<void>((resolve) => {
    release = resolve;
  });
  setFetchImpl(async (input, init) => {
    const res = await demo(input, init);
    if (!/\/api\/fs\/[^?]*\?stream=1/.test(input)) return res;
    const lines = (await res.text()).trimEnd().split("\n");
    const done = lines.pop()!;
    if (JSON.parse(done).type !== "done") throw new Error(`the stream ends in ${done}, not done`);
    const bytes = new TextEncoder();
    const body = new ReadableStream<Uint8Array>({
      start(ctl) {
        ctl.enqueue(bytes.encode(`${lines.join("\n")}\n`));
        void released.then(() => {
          ctl.enqueue(bytes.encode(`${done}\n`));
          ctl.close();
        });
      },
    });
    return new Response(body, { status: res.status, headers: res.headers });
  });
  return { release };
}

function tabAt(path: string): FileTab {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    const tab = node.tabs.find((t) => t.kind === "file" && t.path === path);
    if (tab?.kind === "file") return tab;
  }
  throw new Error(`no tab of ${path}`);
}

function live(id: string): FileTab {
  const tab = liveFileTabById(id);
  if (!tab) throw new Error(`no tab ${id}`);
  return tab;
}

function hubOf(id: string): Mirror | undefined {
  const doc = tabDocFor(id);
  if (doc === undefined || doc === "legacy") return undefined;
  if (pumpFor(id) === undefined) throw new Error(`the hub of tab ${id} has no pump`);
  return doc;
}

/// The server answers the tab's first attach with the text its load read, which names no version over the demo, and confirms each push the pump then sends: nothing the tab holds is left unconfirmed.
async function confirmEdits(id: string): Promise<void> {
  goLiveOver(replicaSynced(id) ?? "");
  await settle();
  for (let i = 0; i < 8 && queueOf(hubOf(id)!.replica()).length > 0; i += 1) {
    land();
    await settle();
  }
  expect(pumpFor(id)!.settledNow(), "the server confirmed every edit").toBe(true);
}

/// The one editor mounted.
function onlyView(target: HTMLElement): EditorView {
  const all = [...target.querySelectorAll<HTMLElement>(".cm-editor > .cm-scroller > .cm-content")];
  if (all.length !== 1) throw new Error(`${all.length} editors are mounted`);
  const view = EditorView.findFromDOM(all[0]!);
  if (!view) throw new Error("no editor view");
  return view;
}

function lineText(view: EditorView): Text {
  const node = view.contentDOM.querySelector(".cm-line")?.firstChild;
  if (!(node instanceof Text)) throw new Error("no text in the first line");
  return node;
}

type Observer = { delayedFlush: number };

function observerOf(view: EditorView): Observer {
  return (view as unknown as { observer: Observer }).observer;
}

/// The one editor mounted in pane `paneId`.
function paneView(target: HTMLElement, paneId: string): EditorView {
  const pane = target.querySelector<HTMLElement>(`[data-pane-id="${paneId}"]`);
  if (!pane) throw new Error(`no pane ${paneId}`);
  return onlyView(pane);
}

/// Holds every animation frame asked for from now on: `run` runs the ones
/// held as one frame would, and those they ask for wait for the next `run`;
/// `restore` runs what is left and gives the frames back to the page.
///
/// A frame asked for before the hold stays on the page's own clock, and an
/// await that yields to the event loop (fake timers' async advance does) can
/// run it whenever real time passes, which under load is often: CodeMirror's
/// measure is such a frame, and it reads the DOM input at once, an unread
/// commit included. So the hold, once it catches every new frame, waits for
/// two of the page's frames: jsdom runs every frame asked for before them,
/// and the second comes a full frame after the first, past the 10 ms
/// CodeMirror takes to update for a focus change made before the hold.
async function holdFrames(): Promise<{ run(): void; restore(): void }> {
  const real = { request: globalThis.requestAnimationFrame, cancel: globalThis.cancelAnimationFrame };
  const held = new Map<number, FrameRequestCallback>();
  // Apart from any handle the page gave out before the hold.
  let next = 1_000_000;
  globalThis.requestAnimationFrame = (callback) => {
    next += 1;
    held.set(next, callback);
    return next;
  };
  globalThis.cancelAnimationFrame = (handle) => {
    if (!held.delete(handle)) real.cancel(handle);
  };
  const run = (): void => {
    const due = [...held.values()];
    held.clear();
    const now = performance.now();
    for (const callback of due) callback(now);
  };
  for (let i = 0; i < 2; i += 1) await new Promise((r) => real.request(() => r(undefined)));
  return {
    run,
    restore() {
      run();
      globalThis.requestAnimationFrame = real.request;
      globalThis.cancelAnimationFrame = real.cancel;
    },
  };
}

/// Opens the file in `mode` beside an empty pane, runs `before` on the open
/// tab, its editor and the other pane, puts the caret at 2 and composes "nih"
/// there as Android's IME does: a composition start, then the preedit
/// written into the line's first text, which CodeMirror reads.
async function composeAt2(
  mode: "source" | "wysiwyg",
  before?: (id: string, view: EditorView, other: string) => Promise<void>,
): Promise<{ target: HTMLElement; id: string; other: string; view: EditorView }> {
  const target = await mountLayout();
  await openInActivePane(PATH, { mode });
  await settle();
  const id = tabAt(PATH).id;
  const other = splitPane(PANE, "row", "after", false)!;
  focusPane(PANE);
  await frames();
  const view = onlyView(target);
  await before?.(id, view, other);
  const text = view.state.doc.toString();
  view.focus();
  view.dispatch({ selection: { anchor: 2 } });
  view.contentDOM.dispatchEvent(new CompositionEvent("compositionstart"));
  const first = lineText(view);
  first.data = `${first.data.slice(0, 2)}nih${first.data.slice(2)}`;
  await settle(2);
  expect(view.state.doc.toString()).toBe(`${text.slice(0, 2)}nih${text.slice(2)}`);
  return { target, id, other, view };
}

/// The IME's end in the DOM: the commit `text` written into the line and the
/// composition ended in the same task. CodeMirror leaves the text for its
/// next frame, which the fake frame clock holds.
function endInDom(view: EditorView, text: string, data: string): void {
  lineText(view).data = text;
  view.contentDOM.dispatchEvent(new CompositionEvent("compositionend", { data }));
  expect(observerOf(view).delayedFlush).toBeGreaterThanOrEqual(0);
}

type Step = "nothing" | "a switch to the other mode" | "a move to another pane" | "a Reload whose read is out";

/// Composes, ends the composition in the DOM with `end`, then runs `step`
/// before CodeMirror's frame, and answers what the tab, its hub and the
/// editor that shows it then hold, and whether the tab was loading once the
/// step had run: a Reload over input CodeMirror has merely not read yet is
/// an ordinary Reload, read-only while it reads.
async function endThen(mode: "source" | "wysiwyg", end: "commit" | "cancel", step: Step) {
  const { target, id, other, view } = await composeAt2(mode);
  vi.useFakeTimers({ toFake: ["requestAnimationFrame", "cancelAnimationFrame"] });
  let reading: Promise<void> | undefined;
  let loadingAfterStep: boolean;
  const hold = holdFileStreams();
  try {
    if (end === "commit") endInDom(view, `ab${N}c`, N);
    else endInDom(view, "abc", "");
    if (hubOf(id)) expect(hubOf(id)!.busy()).toBe(true);
    if (step === "a switch to the other mode") toggleActiveFileTabMode();
    if (step === "a Reload whose read is out") reading = reloadTabFromDisk(id);
    if (step === "a move to another pane") moveTab(PANE, id, other);
    await settle(2);
    loadingAfterStep = live(id).loading;
    await vi.advanceTimersByTimeAsync(60);
    await settle(2);
  } finally {
    vi.useRealTimers();
    hold.release();
    await reading;
    await settle();
  }
  await frames();
  return { hub: hubOf(id)?.text() ?? null, tab: live(id).content, view: onlyView(target).state.doc.toString(), loadingAfterStep, loading: live(id).loading };
}

const reloads = (step: Step): boolean => step === "a Reload whose read is out";

const steps: Array<[Step, "source" | "wysiwyg"]> = [
  ["nothing", "source"],
  ["a switch to the other mode", "source"],
  ["a switch to the other mode", "wysiwyg"],
  ["a move to another pane", "source"],
  ["a Reload whose read is out", "source"],
  ["a Reload whose read is out", "wysiwyg"],
];

describe("a commit the IME wrote before CodeMirror's frame", () => {
  test.each(steps)("lands in the hub, the tab and the next editor after %s, from %s", async (step, mode) => {
    expect(await endThen(mode, "commit", step)).toEqual({
      hub: `ab${N}c`, tab: `ab${N}c`, view: `ab${N}c`, loadingAfterStep: reloads(step), loading: false,
    });
  });

  // The Reload's read answers the file's own text, which the cancelled
  // composition left the tab holding, so nothing of the preedit is left
  // anywhere, whether the load installs or leaves the tab's own text.
  test("cancelled before a Reload's read returns, leaves the file's text", async () => {
    expect(await endThen("source", "cancel", "a Reload whose read is out")).toEqual({
      hub: "abc", tab: "abc", view: "abc", loadingAfterStep: true, loading: false,
    });
  });
});

// A Reload over a live composition would make the editor read-only under the
// IME. The tab stays writable while the read runs, and the load ends as one
// over a busy hub does, with nothing installed, however the composition ends
// meanwhile.
describe("a Reload asked while a composition is live", () => {
  /// Composes, has the file hold `file`, asks for a Reload with its read
  /// held, runs `meanwhile`, then lets the read answer.
  async function reloadOver(file: string, meanwhile: (view: EditorView) => Promise<void>) {
    const { target, id, view } = await composeAt2("source");
    disk.write(PATH, file);
    const read = vi.spyOn(api, "readStream");
    const hold = holdFileStreams();
    const reading = reloadTabFromDisk(id);
    let during;
    try {
      await settle(2);
      during = { reads: read.mock.calls.length, loading: live(id).loading, editable: view.contentDOM.getAttribute("contenteditable") };
      await meanwhile(view);
    } finally {
      hold.release();
      await reading;
    }
    await settle();
    const t = live(id);
    return { during, ended: { hub: hubOf(id)!.text(), tab: t.content, view: onlyView(target).state.doc.toString(), loading: t.loading, banner: t.externalChange }, id, view, target };
  }

  test("leaves the editor writable and installs nothing; the commit then lands, and a later Reload installs", async () => {
    const { during, ended, id, view, target } = await reloadOver("abc", async () => {});
    endInDom(view, `ab${N}c`, N);
    await frames();
    const landed = { hub: hubOf(id)!.text(), tab: live(id).content, view: onlyView(target).state.doc.toString() };
    // A Reload replaces only what the server has confirmed.
    await confirmEdits(id);
    await reloadTabFromDisk(id);
    await settle();
    expect({ during, ended, landed, after: live(id).content }).toEqual({
      during: { reads: 1, loading: false, editable: "true" },
      ended: { hub: "abnihc", tab: "abnihc", view: "abnihc", loading: false, banner: false },
      landed: { hub: `ab${N}c`, tab: `ab${N}c`, view: `ab${N}c` },
      after: "abc",
    });
  });

  // The file changed under the tab, so an install would show: the Reload
  // still ends as asked over the composition, and its banner says the file
  // differs.
  test("cancelled before the read returns, installs nothing and raises the banner", async () => {
    const { during, ended } = await reloadOver("abX", async (view) => {
      endInDom(view, "abc", "");
      await frames();
    });
    expect({ during, ended }).toEqual({
      during: { reads: 1, loading: false, editable: "true" },
      ended: { hub: "abc", tab: "abc", view: "abc", loading: false, banner: true },
    });
  });
});

/// The find highlights the editor paints: each one's text, and whether it is
/// the current match.
function painted(view: EditorView): Array<{ text: string; current: boolean }> {
  return [...view.contentDOM.querySelectorAll(".find-match")].map((el) => ({
    text: el.textContent ?? "",
    current: el.classList.contains("find-match--current"),
  }));
}

/// The text of the editor's first line that holds `part`.
function textHolding(view: EditorView, part: string): Text {
  const line = view.contentDOM.querySelector(".cm-line");
  if (!line) throw new Error("no line");
  const walk = document.createTreeWalker(line, NodeFilter.SHOW_TEXT);
  for (let node = walk.nextNode(); node !== null; node = walk.nextNode()) {
    if (node instanceof Text && node.data.includes(part)) return node;
  }
  throw new Error(`no text of the first line holds ${part}`);
}

// The find bar paints, clears and steps through its matches by dispatching
// into the editor, and a dispatch made before CodeMirror's frame has read a
// commit the IME wrote throws the commit away. The bar holds each such
// action until the editor has read everything and the hub has released it,
// then scans the text the editor shows and acts on those matches.
describe("Find over a commit the IME wrote before CodeMirror's frame", () => {
  /// Opens the file holding `text` with Find on "c" painted, runs `onPainted`,
  /// composes "nih" at 2 for `composing` ms and ends the composition in the
  /// DOM with its commit, which CodeMirror has not read when this returns.
  async function commitUnderFind(
    text: string,
    onPainted?: (id: string) => Promise<void>,
    composing = 0,
  ): Promise<{ target: HTMLElement; id: string; view: EditorView }> {
    disk.write(PATH, text);
    const { target, id, view } = await composeAt2("source", async (id, view) => {
      openFind(id);
      await settle();
      setFindQuery(live(id).find!, "c");
      await vi.waitFor(() => expect(painted(view)).toHaveLength(text.toLowerCase().split("c").length - 1));
      await onPainted?.(id);
    });
    if (composing > 0) await new Promise((r) => setTimeout(r, composing));
    const preedit = textHolding(view, "nih");
    preedit.data = preedit.data.replace("nih", N);
    view.contentDOM.dispatchEvent(new CompositionEvent("compositionend", { data: N }));
    expect({ unread: observerOf(view).delayedFlush >= 0, busy: hubOf(id)!.busy() }).toEqual({ unread: true, busy: true });
    return { target, id, view };
  }

  /// Lets CodeMirror's frame read the commit and the hub release the view,
  /// and then the find bar act, past its scan delay.
  async function caughtUp(): Promise<void> {
    await frames();
    await new Promise((r) => setTimeout(r, 400));
    await settle(2);
  }

  /// What the editor, the tab, the hub and Find hold, and the caret.
  function held(id: string, view: EditorView) {
    const find = live(id).find!;
    const { from, to } = view.state.selection.main;
    return {
      shown: { view: view.state.doc.toString(), tab: live(id).content, hub: hubOf(id)!.text(), matches: find.matches, current: find.currentIndex, painted: painted(view) },
      caret: { from, to },
    };
  }

  /// The matches of `of` (one character, case kept) in `text`, and the
  /// highlights of them with match `current` the current one.
  function cs(text: string, current: number, of = "c") {
    const matches = [...text].flatMap((ch, at) => (ch === of ? [{ from: at, to: at + 1 }] : []));
    return { matches, painted: matches.map((_, i) => ({ text: of, current: i === current })) };
  }

  test.each([
    ["abc", "next match", 0, 3],
    ["abcc", "next match", 1, 4],
    ["abcc", "previous match", 1, 4],
  ] as const)("in %s, a click on %s leaves the commit in the editor, the tab and the hub, and the caret on the match it steps to in the committed text", async (text, button, current, at) => {
    const { target, id, view } = await commitUnderFind(text);
    target.querySelector<HTMLButtonElement>(`button[aria-label="${button}"]`)!.click();
    await caughtUp();

    const committed = `ab${N}${text.slice(2)}`;
    expect(held(id, view)).toEqual({
      shown: { view: committed, tab: committed, hub: committed, current, ...cs(committed, current) },
      caret: { from: at, to: at },
    });
  });

  // The host's Find Next and Find Previous write the index alone, and the bar
  // paints the match it names, then each index written after.
  test("an index written for the second match is painted on the second match of the committed text, the commit is kept, and an index written back then paints the first", async () => {
    const { id, view } = await commitUnderFind("abcc");
    setFindCurrentIndex(live(id).find!, 1);
    await caughtUp();
    const second = held(id, view).shown;
    setFindCurrentIndex(live(id).find!, 0);
    await settle(2);

    const committed = `ab${N}cc`;
    expect({ second, first: held(id, view).shown.painted }).toEqual({
      second: { view: committed, tab: committed, hub: committed, current: 1, ...cs(committed, 1) },
      first: cs(committed, 0).painted,
    });
  });

  // A scan that waits for the composition finds the current match again by
  // the highlights the view paints, which moved with the preedit and its
  // commit, not by the offsets the bar held before them.
  test("a match made current before a composition that outlasts the scan delay is still current in the committed text", async () => {
    const { id, view } = await commitUnderFind("abcc", async (id) => {
      document.querySelector<HTMLButtonElement>('button[aria-label="next match"]')!.click();
      await settle(2);
      expect(live(id).find!.currentIndex).toBe(1);
    }, 400);
    await caughtUp();

    const committed = `ab${N}cc`;
    expect(held(id, view).shown).toEqual({ view: committed, tab: committed, hub: committed, current: 1, ...cs(committed, 1) });
  });

  test("an emptied query clears the highlights once the editor has read the commit, and the commit is kept", async () => {
    const { id, view } = await commitUnderFind("abc");
    setFindQuery(live(id).find!, "");
    await caughtUp();

    const committed = `ab${N}c`;
    expect(held(id, view).shown).toEqual({ view: committed, tab: committed, hub: committed, matches: [], current: -1, painted: [] });
  });

  test("a close of Find clears the highlights once the editor has read the commit, and the commit is kept", async () => {
    const { target, id, view } = await commitUnderFind("abc");
    closeFind(id);
    await caughtUp();

    const committed = `ab${N}c`;
    expect({ bar: target.querySelector(".find-bar") !== null, ...held(id, view).shown }).toEqual({
      bar: false, view: committed, tab: committed, hub: committed, matches: [], current: -1, painted: [],
    });
  });

  // The closed bar's clear yields to the bar opened after it, which holds no
  // matches for the empty query but still owes the clear of what the view
  // paints. The new bar's input takes focus only once the editor is idle: a
  // blur before then has CodeMirror redraw over the commit.
  test("an emptied query, then a close and an open of Find, clear the highlights and focus the find input once the editor has read the commit, and the commit is kept", async () => {
    const { target, id, view } = await commitUnderFind("abc");
    setFindQuery(live(id).find!, "");
    await tick();
    closeFind(id);
    await tick();
    const closed = target.querySelector(".find-bar") === null;
    openFind(id);
    await tick();
    await tick();
    const reopened = { closed, bar: target.querySelector(".find-bar") !== null, busy: hubOf(id)!.busy(), focus: document.activeElement === view.contentDOM ? "editor" : "elsewhere" };
    await caughtUp();

    const committed = `ab${N}c`;
    const focus = document.activeElement === target.querySelector(".find-input") ? "find input" : "elsewhere";
    expect({ reopened, focus, ...held(id, view).shown }).toEqual({
      reopened: { closed: true, bar: true, busy: true, focus: "editor" },
      focus: "find input",
      view: committed, tab: committed, hub: committed, matches: [], current: -1, painted: [],
    });
  });

  // A step waits with the scan, over the matches of the search it was asked
  // under. Once the search changes, the scan paints the new matches as a
  // fresh one does: the first is current and the caret stays where the
  // commit left it.
  test("a click on next match, then a new query, leaves the first match of the new query current and the caret where the commit left it once the editor has read the commit", async () => {
    const { target, id, view } = await commitUnderFind("abccxxyy");
    target.querySelector<HTMLButtonElement>('button[aria-label="next match"]')!.click();
    await tick();
    setFindQuery(live(id).find!, "x");
    await tick();
    const busy = hubOf(id)!.busy();
    await caughtUp();

    const committed = `ab${N}ccxxyy`;
    expect({ busy, ...held(id, view) }).toEqual({
      busy: true,
      shown: { view: committed, tab: committed, hub: committed, current: 0, ...cs(committed, 0, "x") },
      caret: { from: 3, to: 3 },
    });
  });

  test("a click on next match, then a click on match case, leaves the first match of the case-sensitive search current and the caret where the commit left it once the editor has read the commit", async () => {
    const { target, id, view } = await commitUnderFind("abCcc");
    target.querySelector<HTMLButtonElement>('button[aria-label="next match"]')!.click();
    await tick();
    target.querySelector<HTMLButtonElement>('button[aria-label="match case"]')!.click();
    await tick();
    const busy = hubOf(id)!.busy();
    await caughtUp();

    const committed = `ab${N}Ccc`;
    expect({ busy, sensitive: live(id).find!.caseSensitive, ...held(id, view) }).toEqual({
      busy: true,
      sensitive: true,
      shown: { view: committed, tab: committed, hub: committed, current: 0, ...cs(committed, 0) },
      caret: { from: 3, to: 3 },
    });
  });

  // A focus the find input waits to take, while its editor has not read a
  // commit, is the person's only while the keyboard stays where it was. Taken
  // after the keyboard has moved to another pane's editor, it blurs that
  // editor while it holds an unread commit of its own, and CodeMirror's
  // redraw for the blur throws that commit away.
  describe("asked for again before CodeMirror's frame", () => {
    /// With PATH_B open in the other pane and the keyboard in PATH's editor,
    /// paints Find on "c", composes "nih" at 2 and ends the composition in
    /// the DOM with its commit, then asks for Find again, which waits for
    /// the editor. From then on the test runs the timeouts and the frames:
    /// `frame` runs the frames asked for, `time` advances the timeouts, and
    /// `end` lets both run freely again.
    async function askedBeforeRead() {
      disk.write(PATH, "abc");
      disk.write(PATH_B, "abc");
      const { target, id, other, view } = await composeAt2("source", async (id, view, other) => {
        await openInPane(other, PATH_B, { mode: "source" });
        await settle();
        focusPane(PANE);
        await frames();
        openFind(id);
        await settle();
        setFindQuery(live(id).find!, "c");
        await vi.waitFor(() => expect(painted(view)).toHaveLength(1));
      });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      const held = await holdFrames();
      const preedit = textHolding(view, "nih");
      preedit.data = preedit.data.replace("nih", N);
      view.contentDOM.dispatchEvent(new CompositionEvent("compositionend", { data: N }));
      openFind(id);
      await vi.advanceTimersByTimeAsync(0);
      const input = target.querySelector<HTMLInputElement>(".find-input")!;
      expect({ unread: observerOf(view).delayedFlush >= 0, busy: hubOf(id)!.busy(), editor: view.hasFocus }).toEqual({ unread: true, busy: true, editor: true });
      const time = (ms: number): Promise<unknown> => vi.advanceTimersByTimeAsync(ms);
      return {
        target, id, other, view, input, time,
        frame: async (): Promise<void> => {
          held.run();
          await time(0);
        },
        end: async (): Promise<void> => {
          await time(1000);
          held.restore();
          vi.useRealTimers();
          await frames();
        },
      };
    }

    type Asked = Awaited<ReturnType<typeof askedBeforeRead>>;

    /// Where the keyboard is.
    function keyboard(at: Asked): string {
      const el = document.activeElement;
      if (el === at.input) return "find input";
      if (el === at.view.contentDOM) return "editor";
      if (el === paneView(at.target, at.other).contentDOM) return "other editor";
      return el === document.body ? "body" : (el?.tagName ?? "none");
    }

    /// What a tab's editor, the tab and its hub hold.
    function texts(view: EditorView, id: string) {
      return { view: view.state.doc.toString(), tab: live(id).content, hub: hubOf(id)!.text() };
    }

    test("with the keyboard left where it was, the find input takes it once the editor has read the commit, and the commit is kept", async () => {
      const at = await askedBeforeRead();
      let read;
      try {
        await at.frame();
        read = { busy: hubOf(at.id)!.busy(), keyboard: keyboard(at) };
        await at.time(400);
      } finally {
        await at.end();
      }

      const committed = `ab${N}c`;
      expect({ read, keyboard: keyboard(at), selected: [at.input.selectionStart, at.input.selectionEnd], ...texts(at.view, at.id) }).toEqual({
        read: { busy: false, keyboard: "editor" },
        keyboard: "find input", selected: [0, 1], view: committed, tab: committed, hub: committed,
      });
    });

    test("then left for another pane's editor, which composes and ends its composition in the DOM, leaves the keyboard and that commit there", async () => {
      const at = await askedBeforeRead();
      const idB = tabAt(PATH_B).id;
      const viewB = paneView(at.target, at.other);
      let composed;
      try {
        await at.frame();
        // The keyboard moves to the other pane, and CodeMirror's updates for
        // the blur and the focus run.
        focusPane(at.other);
        await at.time(20);
        await at.frame();
        viewB.dispatch({ selection: { anchor: 2 } });
        viewB.contentDOM.dispatchEvent(new CompositionEvent("compositionstart"));
        const first = lineText(viewB);
        first.data = `${first.data.slice(0, 2)}nih${first.data.slice(2)}`;
        await at.time(20);
        await at.frame();
        composed = { keyboard: keyboard(at), text: viewB.state.doc.toString() };
        endInDom(viewB, `ab${N}c`, N);
        // The other editor's frame waits while the timeouts run past the
        // find input's retry and the 10 ms CodeMirror takes to update for a
        // blur, and then runs.
        await at.time(400);
        await at.frame();
      } finally {
        await at.end();
      }

      const committed = `ab${N}c`;
      expect({
        composed, keyboard: keyboard(at),
        other: { dom: viewB.contentDOM.querySelector(".cm-line")?.textContent, ...texts(viewB, idB) },
        this: texts(at.view, at.id),
      }).toEqual({
        composed: { keyboard: "other editor", text: "abnihc" },
        keyboard: "other editor",
        other: { dom: committed, view: committed, tab: committed, hub: committed },
        this: { view: committed, tab: committed, hub: committed },
      });
    });

    test("then left for a plain input, leaves the keyboard there", async () => {
      const at = await askedBeforeRead();
      const plain = document.createElement("input");
      document.body.append(plain);
      try {
        await at.frame();
        plain.focus();
        await at.time(400);
      } finally {
        await at.end();
      }

      const committed = `ab${N}c`;
      expect({ plain: document.activeElement === plain, keyboard: keyboard(at), ...texts(at.view, at.id) }).toEqual({
        plain: true, keyboard: "INPUT", view: committed, tab: committed, hub: committed,
      });
    });

    // The move ended the request; the keyboard coming back before the retry
    // does not revive it.
    test("then left for a plain input and taken back by the editor before the input's retry, leaves the keyboard in the editor", async () => {
      const at = await askedBeforeRead();
      const plain = document.createElement("input");
      document.body.append(plain);
      try {
        await at.frame();
        plain.focus();
        await at.time(20);
        at.view.focus();
        await at.time(400);
      } finally {
        await at.end();
      }

      const committed = `ab${N}c`;
      expect({ keyboard: keyboard(at), ...texts(at.view, at.id) }).toEqual({
        keyboard: "editor", view: committed, tab: committed, hub: committed,
      });
    });

    // A check the old request's watch queued when the keyboard moved runs
    // after a newer request is made, and must leave that one alone: it was
    // asked with the keyboard where it is now. The editor is idle and the
    // host lets the bar take the keyboard (its tab is the focused pane's
    // active tab and no owner holds it), so the newer request does what any
    // idle request does: the find input takes the keyboard from the plain
    // input, its query selected.
    test("then left for a plain input, and Find asked for again before the old request's check of the keyboard runs, gives the find input the keyboard", async () => {
      const at = await askedBeforeRead();
      const plain = document.createElement("input");
      document.body.append(plain);
      let moved;
      try {
        await at.frame();
        plain.focus();
        moved = { keyboard: keyboard(at), busy: hubOf(at.id)!.busy() };
        openFind(at.id);
        flushSync();
        await at.time(400);
      } finally {
        await at.end();
      }

      const committed = `ab${N}c`;
      expect({ moved, keyboard: keyboard(at), selected: [at.input.selectionStart, at.input.selectionEnd], ...texts(at.view, at.id) }).toEqual({
        moved: { keyboard: "INPUT", busy: false },
        keyboard: "find input", selected: [0, 1], view: committed, tab: committed, hub: committed,
      });
    });

    // The Computers launcher holds the keyboard from a webview of its own, so
    // nothing in the page moves when it shows: only its owner's answer tells
    // the bar the keyboard went, and that answer is back to yes by the time
    // the input's retry runs.
    test("then covered for a moment by the Computers launcher, leaves the keyboard in the editor after the launcher hides", async () => {
      const at = await askedBeforeRead();
      let covered;
      try {
        await at.frame();
        document.documentElement.setAttribute(LAUNCHER_SHOWN_ATTR, "");
        await at.time(20);
        covered = keyboard(at);
        document.documentElement.removeAttribute(LAUNCHER_SHOWN_ATTR);
        await at.time(400);
      } finally {
        document.documentElement.removeAttribute(LAUNCHER_SHOWN_ATTR);
        await at.end();
      }

      const committed = `ab${N}c`;
      expect({ covered, keyboard: keyboard(at), ...texts(at.view, at.id) }).toEqual({
        covered: "editor", keyboard: "editor", view: committed, tab: committed, hub: committed,
      });
    });
  });
});

// chan-desktop's key bridge turns Cmd+F into app.find.open wherever the
// keyboard is but a terminal, and the host-command gate stops it only under
// a dialog or a cover over the window, so under Search it opens Find on the
// active file tab. The overlay held the keyboard before Find was asked for,
// so nothing changes after the request for the bar to hear: only the
// host's answer, read as the request is made, keeps the keyboard in the
// overlay.
describe("Find asked for while the Search overlay holds the keyboard", () => {
  test.each([["not open", false], ["already open", true]])("with Find %s, leaves the keyboard in the overlay's input", async (_name, openFirst) => {
    const target = await mountLayout();
    await openInActivePane(PATH, { mode: "source" });
    await settle();
    const id = tabAt(PATH).id;
    await frames();
    if (openFirst) {
      openFind(id);
      await settle();
    }
    // The overlay's surface, as OverlayShell tags it, with its query input.
    const root = document.createElement("div");
    root.setAttribute(KEYBOARD_OWNER_ATTR, ownerTag("overlay", "search"));
    const query = document.createElement("input");
    root.append(query);
    document.body.append(root);
    let held;
    try {
      searchPanel.open = true;
      syncOverlayStack();
      query.focus();
      await settle();
      openFind(id);
      await settle();
      await frames();
      held = { query: document.activeElement === query, bar: target.querySelector(".find-input") !== null, text: live(id).content };
    } finally {
      closeOverlay("search");
    }

    expect(held).toEqual({ query: true, bar: true, text: "abc" });
  });
});

// A request the host's answer ended stays ended, even when the answer
// turns back before the request's first look, which waits on a tick: the
// look must not find it current.
describe("Find asked for again, then its pane left and taken back before the request's first look", () => {
  test("leaves the keyboard in the editor", async () => {
    const target = await mountLayout();
    await openInActivePane(PATH, { mode: "source" });
    await settle();
    const id = tabAt(PATH).id;
    const other = splitPane(PANE, "row", "after", false)!;
    focusPane(PANE);
    await frames();
    openFind(id);
    await settle();
    const view = onlyView(target);
    view.focus();
    await settle();
    const before = document.activeElement === view.contentDOM;
    openFind(id);
    flushSync();
    focusPane(other);
    flushSync();
    focusPane(PANE);
    flushSync();
    await settle();
    await frames();

    const at = document.activeElement;
    const keyboard = at === view.contentDOM ? "editor" : at === target.querySelector(".find-input") ? "find input" : (at?.tagName ?? "none");
    expect({ before, keyboard, bar: target.querySelector(".find-input") !== null }).toEqual({ before: true, keyboard: "editor", bar: true });
  });
});

/// Opens the file beside an empty pane with the keyboard in its pane, opens
/// Find there, and gives the keyboard back to the editor.
async function findOpenWithEditorFocused(): Promise<{ target: HTMLElement; id: string; other: string; view: EditorView }> {
  const target = await mountLayout();
  await openInActivePane(PATH, { mode: "source" });
  await settle();
  const id = tabAt(PATH).id;
  const other = splitPane(PANE, "row", "after", false)!;
  focusPane(PANE);
  await frames();
  openFind(id);
  await settle();
  const view = onlyView(target);
  view.focus();
  await settle();
  expect(document.activeElement).toBe(view.contentDOM);
  return { target, id, other, view };
}

/// Where the keyboard is: the editor, the find input, or another element.
function keyboardIn(target: HTMLElement, view: EditorView): string {
  const at = document.activeElement;
  if (at === view.contentDOM) return "editor";
  if (at === target.querySelector(".find-input")) return "find input";
  return at === document.body ? "body" : (at?.tagName ?? "none");
}

// Asked for while another pane holds the focus, the request is never armed:
// the answer was no before it was made, so no change follows for the bar to
// hear, and the pane coming back before the request's first look must not
// find a request waiting.
describe("Find asked for again while another pane holds the focus, which comes back before the request's first look", () => {
  test("leaves the keyboard in the editor", async () => {
    const { target, id, other, view } = await findOpenWithEditorFocused();
    focusPane(other);
    flushSync();
    openFind(id);
    flushSync();
    focusPane(PANE);
    flushSync();
    await settle();
    await frames();

    expect({ keyboard: keyboardIn(target, view), bar: target.querySelector(".find-input") !== null }).toEqual({ keyboard: "editor", bar: true });
  });
});

// The host's answer turns to no after the request is made, in a microtask
// that runs after the request's tick has flushed and before its first look,
// with no flush between them, so the bar's effect has not heard it yet: the
// answer read at the look itself is what keeps the keyboard where it was.
// The wait is a timer, which lets every queued microtask run in order; a
// Svelte tick here would flush the effect first.
describe("Find asked for again, then its pane left after the request's tick and before its first look", () => {
  test("leaves the keyboard in the editor", async () => {
    const { target, id, other, view } = await findOpenWithEditorFocused();
    openFind(id);
    flushSync();
    queueMicrotask(() => focusPane(other));
    await new Promise((r) => setTimeout(r, 0));
    await settle();
    await frames();

    expect({ keyboard: keyboardIn(target, view), focused: layout.activePaneId === other }).toEqual({ keyboard: "editor", focused: true });
  });
});

describe("in a page opted out of live sync, a commit the IME wrote before CodeMirror's frame", () => {
  beforeEach(() => {
    localStorage.setItem("chan.docsync", "0");
  });

  test.each(steps)("lands in the tab and the next editor after %s, from %s", async (step, mode) => {
    expect(await endThen(mode, "commit", step)).toEqual({
      hub: null, tab: `ab${N}c`, view: `ab${N}c`, loadingAfterStep: reloads(step), loading: false,
    });
  });
});
