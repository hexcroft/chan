// @vitest-environment jsdom
//
// FileEditorTab on Android Chrome, mounted in the real pane layout over the
// demo workspace. There the IME writes a composition's commit into the DOM
// and CodeMirror reads it at its next animation frame. A mode switch, a pane
// move or a Reload that comes before that frame tears the editor down or
// makes it read-only, and each must leave the commit in the tab, the hub and
// the editor that shows the tab next, with the flag on and with it off.
// CodeMirror reads the user agent once, when it loads, so the agent is set
// before anything imports it. Every test fails on a logged or thrown error
// and on a tab body that failed to draw.

import { vi } from "vitest";

vi.hoisted(() => {
  Object.defineProperty(navigator, "userAgent", {
    configurable: true,
    value: "Mozilla/5.0 (Linux; Android 15; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.6367.219 Mobile Safari/537.36",
  });
});

/// One fake lock manager for the windows of this origin; the page under test
/// is "this-window". Installed before editorBuffer loads, which takes its
/// page's lock manager at load.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  Object.defineProperty(globalThis.navigator, "locks", { value: new FakeLockManager().client("this-window"), configurable: true });
});

vi.mock("./Terminals.svelte", () => ({ default: () => {} }));

/// The board island, replaced by a stand-in that answers the calls
/// FileEditorTab makes on a board with no live session.
vi.mock("../editor/ExcalidrawCanvas.svelte", () => ({
  default: () => ({ focusCanvas() {}, flushPendingEdits() {}, restoreOverScene: () => "not-live" as const }),
}));

import { EditorView } from "@codemirror/view";
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, type MockInstance } from "vitest";

import Workspace from "./Workspace.svelte";
import { api } from "../api/client";
import { setFetchImpl, setSocketFactory } from "../api/transport";
import { DemoGraph } from "../demo/graph";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { MockReports } from "../demo/report";
import { createDemoFetch } from "../demo/router";
import { demoSocketFactory } from "../demo/socket";
import type { MockWorkspaceStore } from "../demo/store";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { resetLayout } from "../__tests__/tabs";
import { resetDocSyncForTests } from "../state/docSync.svelte";
import type { Mirror } from "../state/replica/mirror";
import { resetSceneSyncForTests } from "../state/sceneSync.svelte";
import { refreshWorkspace, teardown } from "../state/store.svelte";
import { configureTabDocs, resetTabDocsForTests, tabDocFor } from "../state/tabDocs.svelte";
import {
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  focusPane,
  layout,
  liveFileTabById,
  moveTab,
  openInActivePane,
  reloadTabFromDisk,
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
  localStorage.setItem("chan.replica", "1");
  timers = trackTimers();
  disk = installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
    files: [{ path: PATH, kind: "document", size: 3, mtime: 100, content: "abc" }],
  });
  setSocketFactory(demoSocketFactory);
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
  return doc === undefined || doc === "legacy" ? undefined : doc;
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

/// Opens the file in `mode` beside an empty pane, puts the caret at 2 and
/// composes "nih" there as Android's IME does: a composition start, then the
/// preedit written into the line, which CodeMirror reads.
async function composeAt2(mode: "source" | "wysiwyg"): Promise<{ target: HTMLElement; id: string; other: string; view: EditorView }> {
  const target = await mountLayout();
  await openInActivePane(PATH, { mode });
  await settle();
  const id = tabAt(PATH).id;
  const other = splitPane(PANE, "row", "after", false)!;
  focusPane(PANE);
  await frames();
  const view = onlyView(target);
  view.focus();
  view.dispatch({ selection: { anchor: 2 } });
  view.contentDOM.dispatchEvent(new CompositionEvent("compositionstart"));
  lineText(view).data = "abnihc";
  await settle(2);
  expect(view.state.doc.toString()).toBe("abnihc");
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
  // composition left the tab holding, so it installs and nothing of the
  // preedit is left anywhere.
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

describe("with the flag off, a commit the IME wrote before CodeMirror's frame", () => {
  beforeEach(() => {
    localStorage.removeItem("chan.replica");
  });

  test.each(steps)("lands in the tab and the next editor after %s, from %s", async (step, mode) => {
    expect(await endThen(mode, "commit", step)).toEqual({
      hub: null, tab: `ab${N}c`, view: `ab${N}c`, loadingAfterStep: reloads(step), loading: false,
    });
  });
});
