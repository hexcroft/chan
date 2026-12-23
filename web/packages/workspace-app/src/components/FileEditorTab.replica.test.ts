// @vitest-environment jsdom
//
// FileEditorTab over a tab whose text a hub holds, mounted in the real pane
// layout over the demo workspace: the first load mounts one editor once the
// read has installed, a reload of the same hub keeps its view, a change
// between a hub and none remounts the editor once and keeps the caret and
// the focus where they were, moves and modes keep the hub's text, caret and
// queue, and the table, Restore and a rename to a drawing write through the
// hub. The demo speaks no document protocol, so each hub's pump dials a
// socket of the test's own, and a test that needs the server's word (an
// edit confirmed, a Save answered) gives it. Every test fails on a logged or
// thrown error and on a tab body that failed to draw, so a write from a
// derived or a template expression, which the Svelte development build
// throws, turns it red.

import { undo } from "@codemirror/commands";
import { ChangeSet, EditorState, Text } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";

/// One fake lock manager for the windows of this origin; the page under test
/// is "this-window". Installed before the recovery modules load, which take
/// their page's lock manager at load.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  Object.defineProperty(globalThis.navigator, "locks", { value: new FakeLockManager().client("this-window"), configurable: true });
});

const h = vi.hoisted(() => ({
  /// Every write of a tab's caret through `setTabCaret`, from an editor or
  /// from a hub.
  carets: [] as Array<{ id: string; from: number; to: number }>,
  /// Every document session asked for, and whether one was given.
  sessions: [] as Array<{ id: string; took: boolean }>,
  /// Focus probes registered and not yet removed, by tab id.
  probes: new Map<string, number>(),
  /// Whether a tab that asks for a document session is given none, so a tab with no hub saves classically.
  noSessions: false,
}));

vi.mock("./Terminals.svelte", () => ({ default: () => {} }));

/// The board island, replaced by a stand-in that answers the calls
/// FileEditorTab makes on a board with no live session.
vi.mock("../editor/ExcalidrawCanvas.svelte", () => ({
  default: () => ({ focusCanvas() {}, flushPendingEdits() {}, holdPendingEdits() {}, restoreOverScene: () => "not-live" as const }),
}));

vi.mock("../state/tabs.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/tabs.svelte")>();
  return {
    ...actual,
    setTabCaret: (...args: Parameters<typeof actual.setTabCaret>) => {
      h.carets.push({ id: args[0].id, from: args[1], to: args[2] });
      actual.setTabCaret(...args);
    },
  };
});

vi.mock("../state/docSync.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/docSync.svelte")>();
  return {
    ...actual,
    acquireDocSession: (tab: Parameters<typeof actual.acquireDocSession>[0]) => {
      const session = h.noSessions ? null : actual.acquireDocSession(tab);
      h.sessions.push({ id: tab.id, took: session !== null });
      return session;
    },
  };
});

vi.mock("../state/tabDocs.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/tabDocs.svelte")>();
  return {
    ...actual,
    registerFocusProbe: (id: string, probe: () => boolean | undefined) => {
      h.probes.set(id, (h.probes.get(id) ?? 0) + 1);
      const unregister = actual.registerFocusProbe(id, probe);
      return () => {
        h.probes.set(id, (h.probes.get(id) ?? 0) - 1);
        unregister();
      };
    },
  };
});

import Workspace from "./Workspace.svelte";
import { api } from "../api/client";
import { isDraftClientPath } from "../api/fileIdentity";
import { setFetchImpl } from "../api/transport";
import { DemoGraph } from "../demo/graph";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { MockReports } from "../demo/report";
import { createDemoFetch } from "../demo/router";
import { demoSocketFactory } from "../demo/socket";
import { DEMO_MAX_EDITABLE_BYTES, type MockWorkspaceStore } from "../demo/store";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { stripTrailingWhitespaceText } from "../editor/tools";
import { draftPath } from "../__tests__/drafts";
import { diskState, flushFrame, hello, resume } from "../__tests__/replicaPump";
import { docSockets, goLiveOver, installDocSocketsOver, L1, land } from "../__tests__/replicaSync";
import { fileTab, resetLayout } from "../__tests__/tabs";
import { commandById } from "../state/commands";
import "../state/commands/install";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { resetDocSyncForTests } from "../state/docSync.svelte";
import { bufferKey } from "../state/editorBuffer";
import type { Mirror } from "../state/replica/mirror";
import { loadReplica, queueOf } from "../state/replica/replica";
import { localEditRevision } from "../state/recoveryCopies.svelte";
import { resetSceneSyncForTests, sceneSessionFor } from "../state/sceneSync.svelte";
import { refreshWorkspace, teardown } from "../state/store.svelte";
import { configureTabDocs, pumpFor, replicaBase, replicaSynced, resetTabDocsForTests, retireTabDoc, tabDocFor, takeFocusHandoff } from "../state/tabDocs.svelte";
import { workspace } from "../state/workspace.svelte";
import {
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  closeFind,
  closeTab,
  commitPaneMode,
  enterPaneMode,
  focusPane,
  forceReloadFromDisk,
  isDirty,
  issueCaretCommand,
  layout,
  liveFileTabById,
  moveTab,
  openFind,
  openInActivePane,
  openInPane,
  refreshTabFromDisk,
  rekeyTabsForRename,
  reopenClosedTab,
  reorderTab,
  saveGoneDraftAsNewDraft,
  saveTab,
  setFindQuery,
  setMode,
  setTabCaret,
  setTabContent,
  splitPane,
  swapPanes,
  toggleActiveFileTabMode,
  type FileTab,
} from "../state/tabs.svelte";

// The hubs write a tab's text and caret through the writers the tab module
// hands over at its load. The same writers again, with the caret's counted,
// so a hub's caret writes are seen as an editor's are.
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
// Offset 17 is inside the second line.
const TEXT = "alpha bar omega\nThe second line holds the caret.\nthird\n";
const SCENE = '{"type":"excalidraw","version":2,"source":"chan","elements":[],"appState":{},"files":{}}\n';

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
  h.carets.length = 0;
  h.sessions.length = 0;
  h.probes.clear();
  h.noSessions = false;
  timers = trackTimers();
  disk = installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 7, textCount: 7 },
    files: [
      { path: PATH, kind: "document", size: TEXT.length, mtime: 100, content: TEXT },
      { path: "notes/b.md", kind: "document", size: 5, mtime: 100, content: "beta\n" },
      { path: "data/t.csv", kind: "text", size: 26, mtime: 100, content: "name,qty\napple,1\npear,2\n" },
      { path: "data/t.tsv", kind: "text", size: 26, mtime: 100, content: "name\tqty\napple\t1\npear\t2\n" },
      { path: "data/d.json", kind: "text", size: SCENE.length, mtime: 100, content: SCENE },
      { path: "boards/b.excalidraw", kind: "text", size: SCENE.length, mtime: 100, content: SCENE },
      { path: "data/w.tsv", kind: "text", size: 20, mtime: 100, content: "name\tqty\t\napple\t1\t\n" },
    ],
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

/// Lets the animation frames an editor asked for run: a delayed focus is
/// taken, or not, in one.
async function frames(): Promise<void> {
  for (let i = 0; i < 3; i += 1) await new Promise((r) => requestAnimationFrame(() => r(undefined)));
  await settle(2);
}

/// Mounts the layout as the app draws it, every pane and its tab bodies.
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

/// The next file read answers with `cap` as the server's editable cap.
function capNextRead(cap: number): void {
  const read = api.readStream;
  vi.spyOn(api, "readStream").mockImplementationOnce(async (...args) => ({ ...(await read(...args)), max_editable_bytes: cap }));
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

function hubOf(id: string): Mirror {
  const doc = tabDocFor(id);
  if (doc === undefined || doc === "legacy") throw new Error(`tab ${id} holds no hub: ${String(doc)}`);
  if (pumpFor(id) === undefined) throw new Error(`the hub of tab ${id} has no pump`);
  return doc;
}

/// Answers the tab's newest document socket as the server answers the first attach of a load that named no version, which the demo's reads never do: the text the load read, at version 1. The tab's pump is live from here and sends each edit as it is made.
async function goLive(id: string): Promise<void> {
  goLiveOver(replicaSynced(id) ?? "");
  await settle();
}

/// The server confirms the last push the newest document socket carried: nothing of it stays queued.
async function confirmPush(): Promise<void> {
  land();
  await settle();
}

/// The sync route answers each Save as a server that holds every edit the tab's socket had confirmed: nothing new at the tab's version, and a clean flush. Returns whether each exchange asked for a flush.
function answerSaves(id: string): () => Array<boolean | undefined> {
  const sync = vi.spyOn(api, "docSync").mockImplementation(async () => (
    { status: 200, body: { frames: [hello(), resume(replicaBase(id)!.version, L1), ...diskState(), flushFrame(false)] } }
  ));
  return () => sync.mock.calls.map((call) => (call[0] as { flush?: boolean }).flush);
}

/// The text every push the page's document sockets carried makes of `over`, applied in the order sent.
function pushedOver(over: string): string {
  let text = Text.of(over.split("\n"));
  for (const socket of docSockets) {
    for (const push of socket.pushes()) {
      for (const u of push.updates) text = ChangeSet.fromJSON(u.changes).apply(text);
    }
  }
  return text.toString();
}

function isHub(id: string): boolean {
  const doc = tabDocFor(id);
  return doc !== undefined && doc !== "legacy";
}

/// The hub's one view.
function hubView(id: string): EditorView {
  const views = hubOf(id).views();
  if (views.length !== 1) throw new Error(`the hub has ${views.length} views`);
  return views[0]!;
}

function views(target: HTMLElement): EditorView[] {
  return [...target.querySelectorAll<HTMLElement>(".cm-editor > .cm-scroller > .cm-content")].map((el) => {
    const view = EditorView.findFromDOM(el);
    if (!view) throw new Error("no editor view");
    return view;
  });
}

function onlyView(target: HTMLElement): EditorView {
  const all = views(target);
  if (all.length !== 1) throw new Error(`${all.length} editors are mounted`);
  return all[0]!;
}

/// The one editor mounted in pane `paneId`.
function paneView(target: HTMLElement, paneId: string): EditorView {
  const pane = target.querySelector<HTMLElement>(`[data-pane-id="${paneId}"]`);
  if (!pane) throw new Error(`no pane ${paneId}`);
  return onlyView(pane);
}

function queue(hub: Mirror): Array<{ client: string; seq: number }> {
  return queueOf(hub.replica()).map(({ client, seq }) => ({ client, seq }));
}

/// The queue's sequence numbers, and how many clients sent them.
function queued(hub: Mirror): { seqs: number[]; clients: number } {
  const q = queue(hub);
  return { seqs: q.map((u) => u.seq), clients: new Set(q.map((u) => u.client)).size };
}

/// Types `text` at the caret, a character per transaction, as keys do.
function type(view: EditorView, text: string): void {
  for (const ch of text) view.dispatch({ ...view.state.replaceSelection(ch), userEvent: "input.type" });
}

function place(view: EditorView, pos: number): void {
  view.dispatch({ selection: { anchor: pos } });
}

const sessionsTaken = (): string[] => h.sessions.filter((s) => s.took).map((s) => s.id);
const zeroCarets = (id: string) => h.carets.filter((c) => c.id === id && c.from === 0 && c.to === 0);

/// Counts the editors mounted from now on.
function countMounts(target: HTMLElement): () => number {
  let n = 0;
  const count = (records: MutationRecord[]): void => {
    for (const r of records) {
      for (const node of r.addedNodes) {
        // A view appends its own root to the host the editor already put in.
        if (node instanceof Element && node.matches(".cm-editor")) n += 1;
      }
    }
  };
  const observer = new MutationObserver(count);
  observer.observe(target, { childList: true, subtree: true });
  return () => {
    count(observer.takeRecords());
    return n;
  };
}

/// An earlier release's recovery entry another page load left for `path`:
/// it held its load lock when it wrote, and nothing holds that lock now.
function strandBuffer(path: string, content: string): void {
  localStorage.setItem(
    bufferKey(path),
    JSON.stringify({ content, updatedAt: Date.now(), path, sessionId: "an-earlier-load", liveness: "lock" }),
  );
}

function restoreButton(target: HTMLElement): HTMLButtonElement | undefined {
  return [...target.querySelectorAll<HTMLButtonElement>(".recovery-banner button")].find(
    (b) => b.textContent?.trim() === "Restore copy (may overwrite others' edits)",
  );
}

/// Opens `path` in the pane and lets the editor mount.
async function open(path: string, opts: Parameters<typeof openInActivePane>[1] = {}): Promise<string> {
  await openInActivePane(path, opts);
  await settle();
  return tabAt(path).id;
}

async function reload(id: string): Promise<void> {
  expect(await refreshTabFromDisk(id)).toBe("installed");
  await settle();
}

/// What a save sent, by path.
function puts(write: MockInstance<typeof api.write>): Array<[string, string]> {
  return write.mock.calls.map((call) => [call[0], call[1]]);
}

describe("the first load", () => {
  test("mounts no editor while the read runs, then one hub view of the file's text, whose typing queues seq 1, 2 and 3 under one client with no document session and one socket, its pump's", async () => {
    const hold = holdFileStreams();
    const target = await mountLayout();
    const opening = openInActivePane(PATH);
    await settle();
    const id = tabAt(PATH).id;
    const reading = {
      loading: live(id).loading,
      editors: views(target).length,
      toolbar: target.querySelector(".loading-toolbar") !== null,
      doc: tabDocFor(id),
    };
    hold.release();
    await opening;
    await settle();
    const hub = hubOf(id);
    const loaded = { views: hub.views().length, editors: views(target).length, text: hubView(id).state.doc.toString() };
    type(hubView(id), "xyz");
    await settle();

    expect({ reading, loaded, queued: queued(hub), content: live(id).content, sessions: sessionsTaken(), docSockets: docSockets.length }).toEqual({
      reading: { loading: true, editors: 0, toolbar: true, doc: undefined },
      loaded: { views: 1, editors: 1, text: TEXT },
      queued: { seqs: [1, 2, 3], clients: 1 },
      content: `xyz${TEXT}`,
      sessions: [],
      docSockets: 1,
    });
  });

  // A load that gives the tab no hub mounts its editor at its install too: no editor shows an empty text while the read runs.
  const classic = [
    ["in a page opted out of live sync", () => localStorage.setItem("chan.docsync", "0"), TEXT],
    ["of a file whose text holds a carriage return", () => disk.write(PATH, "alpha\r\nbeta\r\n"), "alpha\r\nbeta\r\n"],
  ] as const;
  test.each(classic)("%s, mounts no editor while the read runs, then one editor of its own over the file's text, with no hub", async (_name, arrange, text) => {
    arrange();
    const hold = holdFileStreams();
    const target = await mountLayout();
    const opening = openInActivePane(PATH);
    await settle();
    const id = tabAt(PATH).id;
    const reading = { loading: live(id).loading, editors: views(target).length, toolbar: target.querySelector(".loading-toolbar") !== null, doc: tabDocFor(id) };
    hold.release();
    await opening;
    await settle();

    expect({ reading, doc: tabDocFor(id), editors: views(target).length, content: live(id).content }).toEqual({
      reading: { loading: true, editors: 0, toolbar: true, doc: undefined },
      doc: "legacy",
      editors: 1,
      content: text,
    });
  });
});

describe("a later load of a tab with no entry", () => {
  /// Each case: how a tab comes to show text with no entry, answering its id.
  const ways = [
    ["a reopened tab, whose closed buffer is replayed with no read", async (): Promise<string> => {
      const id = await open(PATH, { mode: "source" });
      await closeTab(PANE, id);
      await settle();
      expect(reopenClosedTab()).toBe(true);
      await settle();
      return id;
    }],
    ["a tab whose first read failed and kept the text it held", async (): Promise<string> => {
      // The tab holds text as its first load starts, as a restored one does.
      resetLayout([fileTab({ id: "held-tab", path: PATH, mode: "source", content: TEXT, saved: TEXT, loading: true })]);
      await settle();
      vi.spyOn(api, "readStream").mockRejectedValueOnce(new Error("the server went away"));
      expect(await refreshTabFromDisk("held-tab")).toBe("failed");
      await settle();
      return "held-tab";
    }],
  ] as const;

  test.each(ways)("%s keeps its editor mounted, the same view, through a later read that leaves it legacy", async (_name, make) => {
    const target = await mountLayout();
    const id = await make();
    const view = onlyView(target);
    const before = { doc: tabDocFor(id), loading: live(id).loading, error: live(id).error, text: view.state.doc.toString() };
    const hold = holdFileStreams();
    capNextRead(8);
    const reading = refreshTabFromDisk(id);
    await settle();
    const all = views(target);
    const during = { loading: live(id).loading, editors: all.length, same: all[0] === view };
    hold.release();
    const end = await reading;
    await settle();

    expect({ before, during, end, after: { doc: tabDocFor(id), editors: views(target).length, same: views(target)[0] === view } }).toEqual({
      before: { doc: undefined, loading: false, error: null, text: TEXT },
      during: { loading: true, editors: 1, same: true },
      end: "installed",
      after: { doc: "legacy", editors: 1, same: true },
    });
  });

  test("a first read that failed with no text to show leaves the gate up: the next read mounts one editor, once it installs", async () => {
    const target = await mountLayout();
    vi.spyOn(api, "readStream").mockRejectedValueOnce(new Error("the server went away"));
    const id = await open(PATH, { mode: "source" });
    const failed = { error: live(id).error, editors: views(target).length };
    const hold = holdFileStreams();
    const mounts = countMounts(target);
    const reading = refreshTabFromDisk(id);
    await settle();
    const during = { loading: live(id).loading, editors: views(target).length };
    hold.release();
    const end = await reading;
    await settle();

    expect({ failed, during, end, mounts: mounts(), hub: isHub(id), text: hubView(id).state.doc.toString(), zero: zeroCarets(id) }).toEqual({
      failed: { error: "the server went away", editors: 0 },
      during: { loading: true, editors: 0 },
      end: "installed", mounts: 1, hub: true, text: TEXT, zero: [],
    });
  });
});

describe("the scroll at a mount", () => {
  const modes = ["source", "wysiwyg"] as const;
  const centered = (scroll: MockInstance<typeof EditorView.scrollIntoView>) =>
    scroll.mock.calls.filter(([, options]) => options?.y === "center");

  test.each(modes)("a hub mount in %s mode opens with its seeded caret scrolled to the middle of the view", async (mode) => {
    const scroll = vi.spyOn(EditorView, "scrollIntoView");
    await mountLayout();
    const id = await open(PATH, { mode, initialSelection: { from: 17, to: 17 } });

    expect({ hub: isHub(id), head: hubView(id).state.selection.main.head, centered: centered(scroll) }).toEqual({
      hub: true, head: 17, centered: [[17, { y: "center" }]],
    });
  });

  /// Leaves `at` in the caret index as the caret `path` was left at, the
  /// way `state/caretIndex.ts` keeps it: by workspace root and path.
  function remember(path: string, at: number): void {
    localStorage.setItem(`chan:caret-index:${workspace.info!.root}:${path}`, JSON.stringify({ from: at, to: at, updatedAt: Date.now(), path }));
  }

  // An implicit open (Search's path row, a link, a reopen) lands the caret
  // the file was left at. The editor opens on it with the caret in the
  // middle of the view, as a mount at any caret does; it is not mounted at
  // the top and then scrolled the least distance that shows the caret,
  // which puts a caret below the first screen on the view's bottom edge.
  const arms = (["on", "off"] as const).flatMap((sync) => modes.map((mode) => [sync, mode] as const));
  test.each(arms)("with live sync %s, an implicit open in %s mode of a file with a remembered caret opens the editor there, scrolled to the middle of the view and nowhere else, with the focus", async (sync, mode) => {
    if (sync === "off") localStorage.setItem("chan.docsync", "0");
    remember(PATH, 17);
    const scroll = vi.spyOn(EditorView, "scrollIntoView");
    const target = await mountLayout();
    const id = await open(PATH, { mode });
    await frames();
    const view = onlyView(target);

    expect({ hub: isHub(id), head: view.state.selection.main.head, scrolls: scroll.mock.calls, command: live(id).caretCommand ?? null, focus: view.hasFocus }).toEqual({
      hub: sync === "on", head: 17, scrolls: [[17, { y: "center" }]], command: null, focus: true,
    });
  });

  test.each(modes)("a legacy mount in %s mode places its caret in the middle of the view once its text is in", async (mode) => {
    const scroll = vi.spyOn(EditorView, "scrollIntoView");
    const target = await mountLayout();
    capNextRead(8);
    const id = await open(PATH, { mode, initialSelection: { from: 17, to: 17 } });

    expect({ doc: tabDocFor(id), head: onlyView(target).state.selection.main.head, scrolls: scroll.mock.calls }).toEqual({
      doc: "legacy", head: 17, scrolls: [[17, { y: "center" }]],
    });
  });
});

describe("a caret asked for before the first load ends", () => {
  test("a caret the open restores: the hub view opens there with the focus, and no caret write is 0", async () => {
    const hold = holdFileStreams();
    await mountLayout();
    const opening = openInActivePane(PATH, { initialSelection: { from: 17, to: 17 } });
    await settle();
    hold.release();
    await opening;
    await settle();
    const id = tabAt(PATH).id;
    const view = hubView(id);

    expect({ head: view.state.selection.main.head, caret: live(id).caret, zero: zeroCarets(id), focus: view.hasFocus }).toEqual({
      head: 17, caret: { from: 17, to: 17 }, zero: [], focus: true,
    });
  });

  test("a caret command sent while the file reads: the hub view opens there, the live channel never drives it, the command is spent, and a pane swap leaves the caret where the person put it", async () => {
    const dispatch = vi.spyOn(EditorView.prototype, "dispatch");
    const hold = holdFileStreams();
    await mountLayout();
    const opening = openInActivePane(PATH);
    await settle();
    const id = tabAt(PATH).id;
    // An open of the tab that is still reading: its caret command.
    await openInActivePane(PATH, { initialSelection: { from: 17, to: 17 } });
    await settle();
    const held = live(id).caretCommand ?? null;
    hold.release();
    await opening;
    await settle();
    const view = hubView(id);
    const driven = dispatch.mock.calls.filter(([spec]) => typeof spec === "object" && spec !== null && "selection" in spec);
    const mounted = { head: view.state.selection.main.head, caret: live(id).caret, command: live(id).caretCommand ?? null, driven: driven.length };
    // The person moves the caret, then the panes swap: the tab object moves
    // as it is, and the editor mounts again in the other pane.
    place(view, 5);
    await settle();
    const other = splitPane(PANE, "row", "after", false)!;
    await settle();
    expect(swapPanes(PANE, other)).toBe(true);
    await settle();
    const swapped = hubView(id);

    expect({ held, mounted, zero: zeroCarets(id), swapped: { fresh: swapped !== view, head: swapped.state.selection.main.head, caret: live(id).caret } }).toEqual({
      held: { from: 17, to: 17 },
      mounted: { head: 17, caret: { from: 17, to: 17 }, command: null, driven: 0 },
      zero: [],
      swapped: { fresh: true, head: 5, caret: { from: 5, to: 5 } },
    });
  });

  // An image line, whose rendered caret 0 the mode toggle maps to source
  // offset 5, so a caret left in the rendered offsets shows.
  const IMAGE = "![x](a)";

  test("a caret command sent while the file reads and then a mode toggle: the editor opens at the caret the toggle mapped, and the command is spent", async () => {
    disk.write(PATH, IMAGE);
    const target = await mountLayout();
    const hold = holdFileStreams();
    resetLayout([fileTab({ id: "reading", path: PATH, fileKind: "document", mode: "wysiwyg", content: IMAGE, saved: IMAGE, loading: true })]);
    await settle();
    const reading = refreshTabFromDisk("reading");
    await settle();
    issueCaretCommand(live("reading"), 0, 0);
    await settle();
    toggleActiveFileTabMode();
    await settle();
    const gated = { mode: live("reading").mode, caret: live("reading").caret, editors: views(target).length };
    hold.release();
    await reading;
    await settle();

    expect({ gated, head: hubView("reading").state.selection.main.head, caret: live("reading").caret, command: live("reading").caretCommand ?? null }).toEqual({
      gated: { mode: "source", caret: { from: 5, to: 5 }, editors: 0 },
      head: 5, caret: { from: 5, to: 5 }, command: null,
    });
  });

  test("a closed tab reopened while its reload reads, sent a caret command and then a mode toggle: the editor opens at the caret the toggle mapped", async () => {
    disk.write(PATH, IMAGE);
    const target = await mountLayout();
    const id = await open(PATH, { mode: "wysiwyg" });
    const hold = holdFileStreams();
    const reading = refreshTabFromDisk(id);
    await settle();
    await closeTab(PANE, id);
    await settle();
    expect(reopenClosedTab()).toBe(true);
    await settle();
    const reopened = { content: live(id).content, loading: live(id).loading };
    issueCaretCommand(live(id), 0, 0);
    await settle();
    toggleActiveFileTabMode();
    await settle();
    const gated = { mode: live(id).mode, caret: live(id).caret, editors: views(target).length };
    hold.release();
    await reading;
    await settle();
    await frames();

    expect({ reopened, gated, head: hubView(id).state.selection.main.head, caret: live(id).caret, command: live(id).caretCommand ?? null }).toEqual({
      reopened: { content: IMAGE, loading: true },
      gated: { mode: "source", caret: { from: 5, to: 5 }, editors: 0 },
      head: 5, caret: { from: 5, to: 5 }, command: null,
    });
  });

  test("an open at a selection made while an earlier top-open reads wins: the editor opens at the selection, and the earlier open's end does not move it to the top", async () => {
    const hold = holdFileStreams();
    await mountLayout();
    const opening = openInActivePane(PATH, { landAtTop: true });
    await settle();
    const id = tabAt(PATH).id;
    await openInActivePane(PATH, { initialSelection: { from: 17, to: 17 } });
    await settle();
    const held = live(id).caretCommand ?? null;
    hold.release();
    await opening;
    await settle();
    await frames();

    expect({ held, head: hubView(id).state.selection.main.head, caret: live(id).caret, command: live(id).caretCommand ?? null, zero: zeroCarets(id) }).toEqual({
      held: { from: 17, to: 17 }, head: 17, caret: { from: 17, to: 17 }, command: null, zero: [],
    });
  });
});

describe("Find over a hub view", () => {
  test("a prefix a sibling view adds while this view composes: no highlight is dispatched into the composing view, and once the view shows the prefix Find counts and paints it", async () => {
    await mountLayout();
    const id = await open(PATH, { mode: "source" });
    await frames();
    const hub = hubOf(id);
    const view = hubView(id);
    openFind(id);
    await settle();
    setFindQuery(live(id).find!, "Z");
    let composing = true;
    Object.defineProperty(view, "composing", { configurable: true, get: () => composing });
    // A view binds its own `dispatch` as it is made, so the spy goes on it.
    const dispatch = vi.spyOn(view, "dispatch");
    const sibling = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }) });
    try {
      sibling.dispatch({ changes: { from: 0, insert: "Z" } });
      // Past the bar's scan delay, twice.
      await new Promise((r) => setTimeout(r, 350));
      const held = { lags: hub.lagOf(view) !== null, doc: view.state.doc.toString(), content: live(id).content, dispatched: dispatch.mock.calls.length, matches: live(id).find!.matches.length };
      composing = false;
      await frames();
      const shown = view.state.doc.toString();
      await new Promise((r) => setTimeout(r, 350));

      expect({ held, shown, matches: live(id).find!.matches, painted: view.contentDOM.querySelectorAll(".find-match").length }).toEqual({
        held: { lags: true, doc: TEXT, content: `Z${TEXT}`, dispatched: 0, matches: 0 },
        shown: `Z${TEXT}`,
        matches: [{ from: 0, to: 1 }],
        painted: 1,
      });
    } finally {
      sibling.destroy();
      delete (view as { composing?: boolean }).composing;
    }
  });

  // Find waits only for a busy view: with none, a step moves the index and
  // the caret in the same task as the click.
  test("with no view busy, a click on next match and then on previous match moves the index and the caret at once", async () => {
    const target = await mountLayout();
    const id = await open(PATH, { mode: "source" });
    await frames();
    const view = hubView(id);
    openFind(id);
    await settle();
    setFindQuery(live(id).find!, "the");
    await vi.waitFor(() => expect(view.contentDOM.querySelectorAll(".find-match")).toHaveLength(2));

    const steps = ["next match", "previous match"].map((label) => {
      target.querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`)!.click();
      const { anchor, head } = view.state.selection.main;
      return { current: live(id).find!.currentIndex, anchor, head };
    });

    expect({ matches: live(id).find!.matches, steps }).toEqual({
      matches: [{ from: 16, to: 19 }, { from: 38, to: 41 }],
      steps: [{ current: 1, anchor: 38, head: 38 }, { current: 0, anchor: 16, head: 16 }],
    });
  });

  // A bar closed while a view is busy clears its highlights once the view
  // can take the dispatch, unless Find is open on the tab again by then:
  // the new bar's highlights stay. The view composes with no text change, so
  // each bar waits on its own timer, and the closed bar's last wait ends
  // after the new bar has painted.
  test("Find closed while a view composes and opened again before the composition ends keeps the highlights the new bar paints", async () => {
    await mountLayout();
    const id = await open(PATH, { mode: "source" });
    await frames();
    const view = hubView(id);
    openFind(id);
    await settle();
    setFindQuery(live(id).find!, "the");
    await vi.waitFor(() => expect(view.contentDOM.querySelectorAll(".find-match")).toHaveLength(2));
    let composing = false;
    Object.defineProperty(view, "composing", { configurable: true, get: () => composing });
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      composing = true;
      closeFind(id);
      await vi.advanceTimersByTimeAsync(75);
      openFind(id);
      await vi.advanceTimersByTimeAsync(245);
      composing = false;
      await vi.advanceTimersByTimeAsync(400);
    } finally {
      vi.useRealTimers();
      delete (view as { composing?: boolean }).composing;
    }

    expect({ open: live(id).find!.open, matches: live(id).find!.matches.length, painted: view.contentDOM.querySelectorAll(".find-match").length }).toEqual({
      open: true, matches: 2, painted: 2,
    });
  });
});

describe("a reload of the same hub", () => {
  test("an unequal and then an equal reload keep the view, its focus and the caret, mapped, and the replica is new and undo has nothing to undo", async () => {
    const target = await mountLayout();
    const id = await open(PATH);
    const hub = hubOf(id);
    const view = hubView(id);
    await goLive(id);
    // The person deletes "bar ", which the server confirms; another writer then puts it back.
    view.dispatch({ changes: { from: 6, to: 10 }, userEvent: "delete" });
    place(view, 30);
    await settle();
    await confirmPush();
    disk.write(PATH, TEXT);
    await reload(id);
    const first = {
      same: hubView(id) === view && views(target).length === 1, text: view.state.doc.toString(), head: view.state.selection.main.head,
      focus: view.hasFocus, queue: queue(hub), undo: undo(view), afterUndo: view.state.doc.toString(),
    };
    // Again with text typed and confirmed, and a reload of the same length.
    await goLive(id);
    type(view, "!");
    const typed = view.state.doc.toString();
    await settle();
    await confirmPush();
    const equal = typed.replace("omega", "OMEGA");
    disk.write(PATH, equal);
    await reload(id);
    const second = {
      same: hubView(id) === view && views(target).length === 1, text: view.state.doc.toString(), head: view.state.selection.main.head,
      focus: view.hasFocus, queue: queue(hub), undo: undo(view), afterUndo: view.state.doc.toString(), content: live(id).content,
    };

    expect({ first, second, hub: hubOf(id) === hub }).toEqual({
      first: { same: true, text: TEXT, head: 34, focus: true, queue: [], undo: false, afterUndo: TEXT },
      second: { same: true, text: equal, head: 35, focus: true, queue: [], undo: false, afterUndo: equal, content: equal },
      hub: true,
    });
  });
});

describe("a change between a hub and none", () => {
  const CRLF = "alpha\r\nbeta gamma delta\r\n";
  /// Each case: how the tab starts, whether it then holds a hub, the change,
  /// and the file's text the reload installs.
  const transitions = [
    ["a hub, then a reload over the budget", () => {}, true, () => capNextRead(8), TEXT],
    ["a hub, then a reload of text with a carriage return", () => {}, true, () => disk.write(PATH, CRLF), CRLF],
    ["a hub, then a reload of a page opted out of live sync", () => {}, true, () => localStorage.setItem("chan.docsync", "0"), TEXT],
    ["no hub in a page opted out of live sync, then a reload once it no longer is", () => localStorage.setItem("chan.docsync", "0"), false, () => localStorage.removeItem("chan.docsync"), TEXT],
    ["no hub over the budget, then a reload under it", () => capNextRead(8), false, () => {}, TEXT],
  ] as const;

  beforeEach(() => {
    // The legacy editor here saves classically.
    h.noSessions = true;
  });

  test.each(transitions)("%s: one remount that keeps the caret and the focus, then typing, a save and the dirty state work", async (_name, start, hubBefore, change, installed) => {
    start();
    const target = await mountLayout();
    const id = await open(PATH, { mode: "source" });
    const before = { hub: isHub(id), view: onlyView(target) };
    place(before.view, 5);
    await settle();
    const write = vi.spyOn(api, "write");
    const flushes = answerSaves(id);
    const mounts = countMounts(target);
    change();
    await reload(id);
    const view = onlyView(target);
    const t = live(id);
    const after = {
      hub: isHub(id), mounts: mounts(), fresh: view !== before.view, head: view.state.selection.main.head, caret: t.caret,
      focus: view.hasFocus, content: t.content, saved: t.saved, token: t.savedMtimeNs === disk.read(PATH)!.mtime_ns,
      queue: isHub(id) ? queue(hubOf(id)) : null,
    };
    // A hub's edit goes to the server as it is typed and is saved once the server confirms it; a legacy tab's goes with its save.
    if (isHub(id)) await goLive(id);
    type(view, "!");
    await settle();
    const typed = { content: live(id).content, dirty: isDirty(live(id)), queued: isHub(id) ? queued(hubOf(id)) : null };
    if (isHub(id)) await confirmPush();
    await saveTab(live(id));
    await settle();
    const lf = installed.replaceAll("\r\n", "\n");
    const edited = `${lf.slice(0, 5)}!${lf.slice(5)}`;

    expect({ before: before.hub, after, typed, puts: puts(write), pushed: pushedOver(lf), flushes: flushes(), dirty: isDirty(live(id)) }).toEqual({
      before: hubBefore,
      after: {
        hub: !hubBefore, mounts: 1, fresh: true, head: 5, caret: { from: 5, to: 5 }, focus: true,
        content: installed, saved: installed, token: true, queue: hubBefore ? null : [],
      },
      typed: { content: edited, dirty: true, queued: hubBefore ? null : { seqs: [1], clients: 1 } },
      // The legacy tab writes its text whole; the hub's pump sends the edit alone, and its Save asks the server to flush.
      puts: hubBefore ? [[PATH, edited]] : [],
      pushed: hubBefore ? lf : edited,
      flushes: hubBefore ? [] : [true],
      dirty: false,
    });
  });

  const focusCases = [
    ["a hub, then a reload of text with a carriage return", () => {}, () => disk.write(PATH, CRLF)],
    ["no hub in a page opted out of live sync, then a reload once it no longer is", () => localStorage.setItem("chan.docsync", "0"), () => localStorage.removeItem("chan.docsync")],
  ] as const;

  test.each(focusCases)("%s, with the focus in the find bar: the focus stays there", async (_name, start, change) => {
    start();
    const target = await mountLayout();
    const id = await open(PATH, { mode: "source" });
    const before = onlyView(target);
    openFind(id);
    await settle();
    const input = target.querySelector<HTMLInputElement>(".find-input")!;
    input.focus();
    change();
    await reload(id);
    await frames();
    const view = onlyView(target);

    expect({ fresh: view !== before, find: document.activeElement === input, editor: view.hasFocus }).toEqual({ fresh: true, find: true, editor: false });
  });

  test.each(focusCases)("%s, with the editor unfocused in the focused pane: the new editor does not take the focus", async (_name, start, change) => {
    start();
    const target = await mountLayout();
    const id = await open(PATH, { mode: "source" });
    const before = onlyView(target);
    expect(before.hasFocus, "the editor took the focus at open").toBe(true);
    before.contentDOM.blur();
    change();
    await reload(id);
    await frames();
    const view = onlyView(target);

    expect({ fresh: view !== before, active: document.activeElement, editor: view.hasFocus }).toEqual({ fresh: true, active: document.body, editor: false });
  });

  // The answer of the editor a remount replaces decides the new editor's
  // focus as it mounts, and nothing after: a caret command later takes the
  // focus by the pane's rule.
  test.each(focusCases)("%s, with the editor unfocused in the focused pane: a caret command after the mount's first frame focuses the editor", async (_name, start, change) => {
    start();
    const target = await mountLayout();
    const id = await open(PATH, { mode: "source" });
    onlyView(target).contentDOM.blur();
    change();
    await reload(id);
    await frames();
    const view = onlyView(target);
    const mounted = view.hasFocus;
    issueCaretCommand(live(id), 3, 3);
    await frames();

    expect({ mounted, head: view.state.selection.main.head, focus: view.hasFocus }).toEqual({ mounted: false, head: 3, focus: true });
  });

  test.each(focusCases)("%s, with the editor focused: a caret command after the mount's first frame, while another pane holds the focus, leaves it there", async (_name, start, change) => {
    start();
    const target = await mountLayout();
    const id = await open(PATH, { mode: "source" });
    const other = splitPane(PANE, "row", "after", false)!;
    await settle();
    await openInPane(other, "notes/b.md", { mode: "source" });
    await settle();
    focusPane(PANE);
    await settle();
    expect(paneView(target, PANE).hasFocus, "the editor took the focus back with its pane").toBe(true);
    change();
    await reload(id);
    await frames();
    const view = paneView(target, PANE);
    const mounted = view.hasFocus;
    focusPane(other);
    await settle();
    const elsewhere = paneView(target, other);
    const moved = elsewhere.hasFocus;
    issueCaretCommand(live(id), 3, 3);
    await frames();

    expect({ mounted, moved, head: view.state.selection.main.head, focus: view.hasFocus, other: elsewhere.hasFocus }).toEqual({
      mounted: true, moved: true, head: 3, focus: false, other: true,
    });
  });

  test("a hub tab whose draft is gone, saved as a new draft: one legacy mount that keeps the caret and takes the focus by the pane's rule, then typing, a save and the dirty state work", async () => {
    const target = await mountLayout();
    const id = await open(PATH, { mode: "source" });
    place(onlyView(target), 5);
    await settle();
    const gone = draftPath("untitled-9");
    const mounts = countMounts(target);
    // Where a hub tab renamed to a draft's path is left once that draft
    // goes: its hub and its text, the file missing.
    Object.assign(live(id), { path: gone, fileMissing: { path: gone, fragment: null } });
    await settle();
    const missing = { hub: isHub(id), editors: views(target).length };
    const write = vi.spyOn(api, "write");
    expect(await saveGoneDraftAsNewDraft(id)).toBe(true);
    await settle();
    await frames();
    const view = onlyView(target);
    const t = live(id);
    const fresh = t.path;
    const after = {
      doc: tabDocFor(id), draft: isDraftClientPath(fresh) && fresh !== gone, missing: t.fileMissing, mounts: mounts(),
      head: view.state.selection.main.head, caret: t.caret, focus: view.hasFocus, content: t.content, dirty: isDirty(t),
    };
    type(view, "!");
    await settle();
    const typed = { content: live(id).content, dirty: isDirty(live(id)) };
    await saveTab(live(id));
    await settle();
    const edited = `${TEXT.slice(0, 5)}!${TEXT.slice(5)}`;

    expect({ missing, after, typed, puts: puts(write), dirty: isDirty(live(id)) }).toEqual({
      missing: { hub: true, editors: 0 },
      after: { doc: "legacy", draft: true, missing: null, mounts: 1, head: 5, caret: { from: 5, to: 5 }, focus: true, content: TEXT, dirty: false },
      typed: { content: edited, dirty: true },
      puts: [[fresh, TEXT], [fresh, edited]],
      dirty: false,
    });
  });
});

describe("a hub tab whose body moves", () => {
  test("after a reorder, typing reaches the copy of the tab the layout holds, through the same view", async () => {
    await mountLayout();
    const id = await open(PATH);
    await open("notes/b.md");
    const old = tabAt(PATH);
    const view = hubView(id);
    reorderTab(PANE, id, 1);
    await settle();
    type(hubView(id), "Z");
    await settle();

    expect({ copy: live(id) !== old, same: hubView(id) === view, content: live(id).content, old: old.content }).toEqual({
      copy: true, same: true, content: `Z${TEXT}`, old: TEXT,
    });
  });

  test("after a move to another pane, typing reaches the copy of the tab the layout holds, through the one view the new body mounts", async () => {
    await mountLayout();
    const id = await open(PATH);
    const old = tabAt(PATH);
    const view = hubView(id);
    const other = splitPane(PANE, "row", "after", false)!;
    await settle();
    moveTab(PANE, id, other);
    await settle();
    type(hubView(id), "Z");
    await settle();

    expect({ copy: live(id) !== old, fresh: hubView(id) !== view, content: live(id).content, old: old.content }).toEqual({
      copy: true, fresh: true, content: `Z${TEXT}`, old: TEXT,
    });
  });

  // Two bodies of one tab at once, as while a move's old body is still up:
  // the one that registered last owns the caret, and the other writes none.
  test.each(["wysiwyg", "source"] as const)("of two bodies at once in %s mode, the older one's selection writes no caret", async (mode) => {
    await mountLayout();
    const id = await open(PATH, { mode });
    const older = hubView(id);
    await mountLayout();
    const [first, newer] = hubOf(id).views();
    const writes = h.carets.length;
    place(older, 3);
    await settle();

    expect({ order: first === older && newer !== older, writes: h.carets.slice(writes), caret: live(id).caret ?? null }).toEqual({
      order: true, writes: [], caret: null,
    });
  });

  test.each(["commit", "cancel"] as const)("in Hybrid Nav, an edit through the hidden view reaches the hub and its queue, and %s keeps both", async (end) => {
    await mountLayout();
    const id = await open(PATH);
    const view = hubView(id);
    type(view, "a");
    enterPaneMode();
    await settle();
    type(hubView(id), "b");
    await settle();
    const during = {
      hidden: view.dom.closest(".editor-tab")?.getAttribute("aria-hidden"), same: hubView(id) === view, text: hubOf(id).text(),
      queued: queued(hubOf(id)),
    };
    if (end === "commit") commitPaneMode();
    else cancelPaneMode();
    await settle();

    expect({ during, text: hubOf(id).text(), content: live(id).content, queued: queued(hubOf(id)), views: hubOf(id).views().length }).toEqual({
      during: { hidden: "true", same: true, text: `ab${TEXT}`, queued: { seqs: [1, 2], clients: 1 } },
      text: `ab${TEXT}`, content: `ab${TEXT}`, queued: { seqs: [1, 2], clients: 1 }, views: 1,
    });
  });
});

describe("what keeps the hub's text, caret and queue", () => {
  /// Each step, and what it calls `mid` on: the state between its parts.
  const ops = [
    ["a mode switch", async () => { toggleActiveFileTabMode(); }],
    ["a move to another pane", async (id: string) => {
      const other = splitPane(PANE, "row", "after", false)!;
      await settle();
      moveTab(PANE, id, other);
    }],
    ["a split", async () => { splitPane(PANE, "row", "after", false); }],
    ["Hybrid Nav entered, then committed", async (_id: string, mid: () => void) => {
      enterPaneMode();
      await settle();
      mid();
      commitPaneMode();
    }],
    ["Hybrid Nav entered, then cancelled", async (_id: string, mid: () => void) => {
      enterPaneMode();
      await settle();
      mid();
      cancelPaneMode();
    }],
  ] as const;

  test.each(ops)("%s keeps them exactly, takes no document session and dials no socket but its pump's", async (_name, op) => {
    await mountLayout();
    const id = await open(PATH);
    const view = hubView(id);
    type(view, "ab");
    place(view, 7);
    await settle();
    const held = () => ({ text: hubOf(id).text(), content: live(id).content, caret: live(id).caret, queue: queue(hubOf(id)), views: hubOf(id).views().length });
    const before = held();
    const between: Array<ReturnType<typeof held>> = [];
    await op(id, () => between.push(held()));
    await settle();

    expect({ before, between, after: held(), sessions: sessionsTaken(), docSockets: docSockets.length }).toEqual({
      before: { text: `ab${TEXT}`, content: `ab${TEXT}`, caret: { from: 7, to: 7 }, queue: before.queue, views: 1 },
      between: between.map(() => before),
      after: before,
      sessions: [],
      docSockets: 1,
    });
    expect(before.queue.map((u) => u.seq)).toEqual([1, 2]);
  });
});

describe("a table of a hub tab", () => {
  test.each([["data/t.csv", ","], ["data/t.tsv", "\t"]] as const)("%s: a cell commit, a Source edit, the table again and a save send exactly the hub's text, one queued edit each", async (path, d) => {
    const target = await mountLayout();
    const id = await open(path);
    const loaded = hubOf(id).text();
    await goLive(id);
    const mode = live(id).mode;
    target.querySelector<HTMLButtonElement>('button[data-cell="1:1"]')!.click();
    await settle();
    const input = target.querySelector<HTMLInputElement>(".csv-table input")!;
    input.value = "5";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await settle();
    const committed = { text: hubOf(id).text(), queued: queued(hubOf(id)) };
    toggleActiveFileTabMode();
    await settle();
    const view = hubView(id);
    const seeded = view.state.doc.toString();
    view.dispatch({ changes: { from: view.state.doc.length, insert: `fig${d}3\n` }, userEvent: "input.paste" });
    toggleActiveFileTabMode();
    await settle();
    const both = queued(hubOf(id));
    // The server confirms the cell's edit, then the Source edit the pump sends after it.
    await confirmPush();
    await confirmPush();
    const write = vi.spyOn(api, "write");
    const flushes = answerSaves(id);
    await saveTab(live(id));
    await settle();
    const after = `name${d}qty\napple${d}5\npear${d}2\nfig${d}3\n`;

    expect({
      mode, committed, seeded, table: live(id).mode, fig: target.querySelector('button[data-cell="3:0"]')?.textContent, puts: puts(write),
      pushed: pushedOver(loaded), flushes: flushes(), queued: both, dirty: isDirty(live(id)),
    }).toEqual({
      mode: "table",
      committed: { text: `name${d}qty\napple${d}5\npear${d}2\n`, queued: { seqs: [1], clients: 1 } },
      seeded: `name${d}qty\napple${d}5\npear${d}2\n`,
      table: "table", fig: "fig", puts: [], pushed: after, flushes: [true], queued: { seqs: [1, 2], clients: 1 }, dirty: false,
    });
  });

  test.each([["data/t.csv", ","], ["data/t.tsv", "\t"]] as const)("%s: Restore in table mode puts the copy in the hub as one queued edit", async (path, d) => {
    const copy = `name${d}qty\nplum${d}9\n`;
    strandBuffer(path, copy);
    const target = await mountLayout();
    const id = await open(path);
    restoreButton(target)!.click();
    await settle();

    expect({
      banner: target.querySelector(".recovery-banner") !== null, text: hubOf(id).text(), content: live(id).content,
      cell: target.querySelector('button[data-cell="1:0"]')?.textContent, queued: queued(hubOf(id)),
    }).toEqual({ banner: false, text: copy, content: copy, cell: "plum", queued: { seqs: [1], clients: 1 } });
  });

  test("a cell commit, with no editor on the hub, moves the count of the tab's lifetime once", async () => {
    const target = await mountLayout();
    const id = await open("data/t.csv");
    const before = localEditRevision(live(id).tabLifetimeId);
    const editors = hubOf(id).views().length;
    target.querySelector<HTMLButtonElement>('button[data-cell="1:1"]')!.click();
    await settle();
    const input = target.querySelector<HTMLInputElement>(".csv-table input")!;
    input.value = "5";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await settle();

    expect({ editors, text: hubOf(id).text(), count: localEditRevision(live(id).tabLifetimeId) }).toEqual({
      editors: 0, text: "name,qty\napple,5\npear,2\n", count: before + 1,
    });
  });

  test("the whitespace command, with no editor on the hub, moves the count of the tab's lifetime once", async () => {
    await mountLayout();
    const id = await open("data/w.tsv");
    const before = localEditRevision(live(id).tabLifetimeId);
    commandById("app.editor.stripTrailingWs")!.run();
    await settle();

    expect({ editors: hubOf(id).views().length, content: live(id).content, count: localEditRevision(live(id).tabLifetimeId) }).toEqual({
      editors: 0, content: "name\tqty\napple\t1\n", count: before + 1,
    });
  });

  test("the whitespace command on a TSV whose rows end in empty fields strips them through the hub, as the text helper does", async () => {
    const target = await mountLayout();
    const id = await open("data/w.tsv");
    const original = hubOf(id).text();
    commandById("app.editor.stripTrailingWs")!.run();
    await settle();

    expect({ text: hubOf(id).text(), content: live(id).content, queued: queued(hubOf(id)), columns: target.querySelectorAll(".csv-table thead th").length }).toEqual({
      text: stripTrailingWhitespaceText(original), content: "name\tqty\napple\t1\n", queued: { seqs: [1], clients: 1 }, columns: 2,
    });
  });
});

describe("the person's edits in a hub's view, counted for the tab's lifetime", () => {
  test.each(["source", "wysiwyg"] as const)("in %s, typing moves the count, and an engine step the hub brings into the view does not", async (mode) => {
    await mountLayout();
    const id = await open(PATH, { mode });
    const view = hubView(id);
    const before = localEditRevision(live(id).tabLifetimeId);
    const text = hubOf(id).text();
    hubOf(id).applyStep({
      replica: loadReplica({ workspaceWindow: true, draft: false, editableText: true, content: `Y${text}`, authorityEpoch: null,
        authorityVersion: null, mtimeNs: null, maxEditableBytes: 1 << 21 }, "engine"),
      viewChange: ChangeSet.of({ from: 0, insert: "Y" }, text.length),
      outcome: "applied",
    });
    await settle();
    const stepped = { view: view.state.doc.toString().startsWith("Y"), count: localEditRevision(live(id).tabLifetimeId) };
    place(view, view.state.doc.length);
    type(view, "z");
    await settle();

    expect({ stepped, typed: localEditRevision(live(id).tabLifetimeId) }).toEqual({
      stepped: { view: true, count: before }, typed: before + 1,
    });
  });
});

describe("a rename between text and a drawing", () => {
  /// Never a hub and a live board session for one tab at once.
  function oneOwner(id: string): boolean {
    return !(isHub(id) && sceneSessionFor(id) !== undefined);
  }

  test("a hub JSON tab renamed to a drawing stays text through the toggle, and leaves its hub at the reload the person then asks for, after which the toggle reaches the board", async () => {
    await mountLayout();
    const id = await open("data/d.json", { mode: "source" });
    const hub = hubOf(id);
    const steps: boolean[] = [oneOwner(id)];
    disk.move("data/d.json", "data/d.excalidraw");
    rekeyTabsForRename("data/d.json", "data/d.excalidraw");
    await settle();
    steps.push(oneOwner(id));
    // The toggle app.editor.toggleMode dispatches, as the app runs it.
    toggleActiveFileTabMode();
    await settle();
    const toggled = { mode: live(id).mode, hub: tabDocFor(id) === hub, views: hub.views().length };
    steps.push(oneOwner(id));
    // The hub's pump was bound to the path the file left, so it has stopped, and only a Reload the person asks for and agrees to replaces what the tab holds.
    const write = vi.spyOn(api, "write");
    const reloading = forceReloadFromDisk(id);
    await settle();
    const asked = confirmState.open;
    if (asked) resolveConfirm(true);
    await reloading;
    await settle();
    const reloaded = { doc: tabDocFor(id), retired: hub.retired, content: live(id).content };
    steps.push(oneOwner(id));
    toggleActiveFileTabMode();
    await settle();
    steps.push(oneOwner(id));

    expect({ toggled, asked, puts: puts(write), reloaded, board: live(id).mode, steps }).toEqual({
      toggled: { mode: "source", hub: true, views: 1 },
      asked: true,
      puts: [],
      reloaded: { doc: "legacy", retired: true, content: SCENE },
      board: "canvas",
      steps: [true, true, true, true, true],
    });
  });

  test("a board renamed to JSON stays legacy while it is a board, and takes a hub only at a reload once it has left the board", async () => {
    await mountLayout();
    const id = await open("boards/b.excalidraw");
    const steps: boolean[] = [oneOwner(id)];
    const opened = { mode: live(id).mode, doc: tabDocFor(id) };
    disk.move("boards/b.excalidraw", "boards/b.json");
    rekeyTabsForRename("boards/b.excalidraw", "boards/b.json");
    await settle();
    steps.push(oneOwner(id));
    await reload(id);
    const onBoard = { mode: live(id).mode, doc: tabDocFor(id) };
    steps.push(oneOwner(id));
    toggleActiveFileTabMode();
    await settle();
    const left = { mode: live(id).mode, doc: tabDocFor(id) };
    steps.push(oneOwner(id));
    await reload(id);
    steps.push(oneOwner(id));
    const view = hubView(id);
    await goLive(id);
    view.dispatch({ changes: { from: 0, insert: " " }, userEvent: "input.type" });
    await settle();
    await confirmPush();
    const write = vi.spyOn(api, "write");
    const flushes = answerSaves(id);
    await saveTab(live(id));
    await settle();
    steps.push(oneOwner(id));

    expect({ opened, onBoard, left, hub: isHub(id), puts: puts(write), pushed: pushedOver(SCENE), flushes: flushes(), dirty: isDirty(live(id)), steps }).toEqual({
      opened: { mode: "canvas", doc: "legacy" },
      onBoard: { mode: "canvas", doc: "legacy" },
      left: { mode: "source", doc: "legacy" },
      hub: true,
      puts: [], pushed: ` ${SCENE}`, flushes: [true], dirty: false,
      steps: [true, true, true, true, true, true],
    });
  });
});

describe("Restore while the hub is busy", () => {
  test("a view composing over the text turns Restore down: the offer stays up and the hub's text as it was, and Restore takes the copy once the composition ends", async () => {
    strandBuffer(PATH, "restored\n");
    const target = await mountLayout();
    const id = await open(PATH, { mode: "source" });
    const view = hubView(id);
    Object.defineProperty(view, "composing", { configurable: true, get: () => true });
    restoreButton(target)!.click();
    await settle();
    const refused = { offer: restoreButton(target) !== undefined, text: hubOf(id).text(), content: live(id).content, queue: queue(hubOf(id)) };
    delete (view as { composing?: boolean }).composing;
    await frames();
    restoreButton(target)!.click();
    await settle();

    expect({ refused, offer: restoreButton(target) !== undefined, text: hubOf(id).text(), queued: queued(hubOf(id)) }).toEqual({
      refused: { offer: true, text: TEXT, content: TEXT, queue: [] },
      offer: false, text: "restored\n", queued: { seqs: [1], clients: 1 },
    });
  });
});

describe("the tab body's focus probe", () => {
  test("goes with the body, and so does a focus answer no mount of it took", async () => {
    await mountLayout();
    const id = await open("data/d.json", { mode: "source" });
    const registered = h.probes.get(id);
    expect(hubView(id).hasFocus, "the editor took the focus at open").toBe(true);
    // The hub goes while the editor holds the focus, and the tab leaves for a
    // mode with no editor in the same step: no mount takes the answer.
    retireTabDoc(id);
    setMode(live(id), "pretty");
    await settle();
    for (const app of mounted.splice(0)) unmount(app);
    await settle();

    expect({ registered, after: h.probes.get(id), handoff: takeFocusHandoff(id) }).toEqual({ registered: 1, after: 0, handoff: undefined });
  });
});
