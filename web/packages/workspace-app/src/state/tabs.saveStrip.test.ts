// @vitest-environment jsdom
//
// The person's Save of a tab a pump holds, with their setting to strip trailing whitespace on save. The strip is one edit of the person's that the Save's own exchange carries and flushes, made only while the tab takes the person's edits as its pump's: never on a tab that is read only, shown missing its file, whose pump found the file gone, left it unchecked, asks which text to keep or has stopped, never while a reload reads it or a close holds its writes, and never on a Save a close asks for as one of its steps. A strip refused over a live preedit leaves the text and the Save goes on. With the setting off, and on the pump's pushes as the person types, nothing is stripped; a classic tab strips through its write as before. Each page is a simulated one through the real tab, registry, offers and sync modules, with the server's part played on the page's socket doubles and a stubbed sync route.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { hubOf, loadTab, PATH, pumpedPage, pushesOf, queueOf, TAB, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, openPage, settle, type Page, type SyncDoubles } from "../__tests__/recoveryHarness";
import { diskState, echo, errorFrame, flushFrame, hello, L1, pushOk, resume, snapshot } from "../__tests__/replicaPump";
import type { PushFrame } from "./replica/wire";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const SPACED = "hello  \nworld \n";
const STRIPPED = "hello\nworld\n";
/// The strip of SPACED as one change: the two spaces after `hello` and the one after `world`.
const STRIP_CHANGE = [5, [2], 6, [1], 1];

let manager: FakeLockManager;
/// Pages whose registry `closePages` does not reset, since they loaded the sync module themselves.
let ownSync: Page[] = [];

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  for (const p of ownSync.splice(0)) p.tabDocs.resetTabDocsForTests();
  closePages();
  vi.restoreAllMocks();
  localStorage.clear();
  document.body.replaceChildren();
});

/// Sets the person's setting in the page's own module graph.
async function stripOnSave(on: boolean): Promise<void> {
  const { editorToolsPrefs } = await import("./editorTools.svelte");
  editorToolsPrefs.stripTrailingWhitespaceOnSave = on;
}

interface SyncBody {
  readonly version?: number;
  readonly push?: PushFrame;
  readonly flush?: boolean;
}

/// Stubs the page's sync route as a server that takes every push it carries and writes the file clean. Returns what each request carried, in order: the changes of its push's updates (null with no push) and whether it asked for a flush.
function syncRoute(p: Page): Array<{ push: unknown[] | null; flush: boolean }> {
  const sent: Array<{ push: unknown[] | null; flush: boolean }> = [];
  vi.spyOn(p.client.api, "docSync").mockImplementation(async (raw) => {
    const body = raw as SyncBody;
    const push = body.push;
    sent.push({ push: push === undefined ? null : push.updates.map((u) => u.changes), flush: body.flush === true });
    const frames = push === undefined
      ? [hello(), resume(body.version, L1), ...diskState(), flushFrame(false)]
      : [hello(), resume(push.version, L1), ...diskState(), echo(push), pushOk(push.version + push.updates.length, L1), flushFrame(false)];
    return { status: 200, body: { frames } };
  });
  return sent;
}

/// The tab's text, in its hub and in its own field, what the hub still has queued, and how the tab reads.
function held(p: Page) {
  const t = tabOf(p);
  return {
    text: hubOf(p).text(),
    content: t.content,
    queue: queueOf(p),
    status: p.tabDocs.replicaReadingOf(t)?.status ?? null,
    unsaved: p.tabs.holdsUnsavedText(t),
  };
}

/// A pumped page whose tab holds SPACED, which the server took: its socket is live and the tab reads saved.
async function spacedPage(): Promise<Page> {
  const p = await pumpedPage(manager, "a");
  p.sync!.goLive();
  await settle(p);
  await typeText(p, SPACED);
  p.sync!.land();
  await settle(p);
  return p;
}

/// A pumped page whose tab holds SPACED, typed before its first socket was answered, so nothing of it was sent.
async function typedUnsent(): Promise<Page> {
  const p = await pumpedPage(manager, "a");
  await typeText(p, SPACED);
  return p;
}

async function deliver(p: Page, ...frames: unknown[]): Promise<void> {
  p.sync!.lastDocSocket().deliver(...frames);
  await settle(p);
}

describe("the person's Save of a pumped tab, with strip on save", () => {
  test("strips the trailing whitespace as one edit of the person's that the Save's own exchange carries and flushes, and the tab reads saved", async () => {
    const p = await spacedPage();
    await stripOnSave(true);
    const sent = syncRoute(p);
    const pushed = pushesOf(p).length;

    await p.tabs.saveTab(tabOf(p));
    await settle(p);

    expect({ sent, socketPushes: pushesOf(p).slice(pushed), line: tabOf(p).saveError, ...held(p) }).toEqual({
      sent: [{ push: [STRIP_CHANGE], flush: true }],
      socketPushes: [],
      line: null,
      text: STRIPPED, content: STRIPPED, queue: [], status: "saved", unsaved: false,
    });
  });

  test("with the setting off, strips nothing: the Save flushes the text as it is", async () => {
    const p = await spacedPage();
    await stripOnSave(false);
    const sent = syncRoute(p);

    await p.tabs.saveTab(tabOf(p));
    await settle(p);

    expect({ sent, ...held(p) }).toEqual({
      sent: [{ push: null, flush: true }],
      text: SPACED, content: SPACED, queue: [], status: "saved", unsaved: false,
    });
  });

  test("a strip refused over a live preedit leaves the text, and the Save still flushes it", async () => {
    const p = await pumpedPage(manager, "a");
    p.sync!.goLive();
    await settle(p);
    // The page's own CodeMirror instance, which the hub's extension belongs to.
    const { EditorView } = await import("@codemirror/view");
    const { EditorState } = await import("@codemirror/state");
    const hub = hubOf(p);
    const parent = document.createElement("div");
    document.body.append(parent);
    const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
    Object.defineProperty(view, "composing", { configurable: true, get: () => true });
    // The composition's own text ends the line with a space, which a strip would delete.
    view.dispatch({ changes: { from: 5, insert: "a " }, userEvent: "input.type.compose" });
    await settle(p);
    p.sync!.land();
    await settle(p);
    await stripOnSave(true);
    const sent = syncRoute(p);

    await p.tabs.saveTab(tabOf(p));
    await settle(p);

    expect({ sent, view: view.state.doc.toString(), ...held(p) }).toEqual({
      sent: [{ push: null, flush: true }],
      view: "helloa \n",
      text: "helloa \n", content: "helloa \n", queue: [], status: "saved", unsaved: false,
    });
    view.destroy();
  });

  test.each<[string, () => Promise<Page>, (p: Page) => Promise<void>]>([
    ["the tab is read only", spacedPage, async (p) => {
      tabOf(p).readMode = true;
    }],
    ["the page shows the tab missing its file", spacedPage, async (p) => {
      tabOf(p).fileMissing = { path: PATH, fragment: null };
    }],
    ["its pump found the file gone", spacedPage, (p) => deliver(p, { type: "removed" })],
    ["its pump could not check the file after a refused attach", typedUnsent, async (p) => {
      vi.spyOn(p.client.api, "probeFile").mockResolvedValue("unknown");
      await deliver(p, hello(), errorFrame("attach-failed"));
    }],
    ["it asks which text to keep", typedUnsent, (p) => deliver(p, hello(), snapshot("other\n", 2, "gap", "unknown"))],
    ["its pump stopped on a server that cannot keep live edits", typedUnsent, (p) => deliver(p, hello(["durable-ack"]))],
    ["its pump stopped as the file moved on the server", spacedPage, (p) => deliver(p, { type: "moved" })],
    ["its pump stopped as the server can record no more edits", spacedPage, (p) => deliver(p, errorFrame("version-overflow"))],
  ])("strips nothing where %s", async (_where, page, enter) => {
    const p = await page();
    await enter(p);
    await stripOnSave(true);
    const before = { text: hubOf(p).text(), content: tabOf(p).content, queue: queueOf(p) };
    const sent = syncRoute(p);
    const pushed = pushesOf(p).length;

    await p.tabs.saveTab(tabOf(p));
    await settle(p);

    expect({
      text: hubOf(p).text(), content: tabOf(p).content, queue: queueOf(p),
      carried: sent.filter((s) => s.push !== null), socketPushes: pushesOf(p).slice(pushed),
    }).toEqual({ ...before, text: SPACED, carried: [], socketPushes: [] });
  });

  test("strips nothing on a Save a close asks for as one of its steps", async () => {
    const p = await spacedPage();
    await stripOnSave(true);
    const sent = syncRoute(p);

    await p.tabs.saveTab(tabOf(p), "close-op");
    await settle(p);

    expect({ sent, ...held(p) }).toEqual({
      sent: [{ push: null, flush: true }],
      text: SPACED, content: SPACED, queue: [], status: "saved", unsaved: false,
    });
  });

  test("the pump's pushes of the person's typing carry their whitespace as typed", async () => {
    const p = await pumpedPage(manager, "a");
    p.sync!.goLive();
    await settle(p);
    await stripOnSave(true);
    const sent = syncRoute(p);

    await typeText(p, SPACED);
    const socket = p.sync!.land();
    await settle(p);

    expect({ sent, pushed: socket.updates.length, ...held(p) }).toEqual({
      sent: [], pushed: 1,
      text: SPACED, content: SPACED, queue: [], status: "saved", unsaved: false,
    });
  });

  test("a classic tab strips through its write, and takes the stripped text once the write lands", async () => {
    const p = await openPage(manager, "a");
    p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
    await settle(p);
    await loadTab(p, "hello\n");
    expect(p.tabs.setTabContentByPerson(tabOf(p), SPACED)).toBe("applied");
    await stripOnSave(true);
    const write = vi.spyOn(p.client.api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });

    await p.tabs.saveTab(tabOf(p));
    await settle(p);

    expect({ pumped: p.tabDocs.pumpBindingOf(tabOf(p)) !== null, writes: write.mock.calls.map((call) => call[1]), content: tabOf(p).content, saved: tabOf(p).saved })
      .toEqual({ pumped: false, writes: [STRIPPED], content: STRIPPED, saved: STRIPPED });
  });
});

/// A page whose drawings' live session kind registered before the pump's, as a page that loads the drawing module first does, with one pumped tab that holds SPACED, which the server took. A Save of the tab reaches its pump a turn after it starts, once that kind has answered that the tab is not its own.
async function pumpAskedLater(): Promise<Page> {
  const opened = await openPage(manager, "a");
  await import("./sceneSync.svelte");
  await import("./docSyncReplica.svelte");
  const sync: SyncDoubles = await import("../__tests__/replicaSync");
  sync.installDocSockets();
  const p: Page = { ...opened, sync };
  ownSync.push(p);
  p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
  await settle(p);
  await loadTab(p);
  expect(p.tabDocs.pumpBindingOf(tabOf(p)), "the load bound a pump").not.toBeNull();
  sync.goLive();
  await settle(p);
  await typeText(p, SPACED);
  sync.land();
  await settle(p);
  return p;
}

describe("the person's Save of a pumped tab whose pump another live session kind's answer precedes", () => {
  test("still strips in the Save's own exchange, and no push goes ahead of it", async () => {
    const p = await pumpAskedLater();
    await stripOnSave(true);
    const sent = syncRoute(p);
    const pushed = pushesOf(p).length;

    const saving = p.tabs.saveTab(tabOf(p));
    const atStart = sent.length;
    await saving;
    await settle(p);

    expect({ atStart, sent, socketPushes: pushesOf(p).slice(pushed), ...held(p) }).toEqual({
      atStart: 0,
      sent: [{ push: [STRIP_CHANGE], flush: true }],
      socketPushes: [],
      text: STRIPPED, content: STRIPPED, queue: [], status: "saved", unsaved: false,
    });
  });

  test("strips nothing where a reload of the tab starts before the pump takes the Save", async () => {
    const p = await pumpAskedLater();
    await stripOnSave(true);
    const sent = syncRoute(p);
    vi.spyOn(p.client.api, "readStream").mockResolvedValue({
      path: PATH, content: SPACED, mtime: 3, mtime_ns: "3000", authority_version: 2, authority_epoch: L1, writable: true, max_editable_bytes: 2_097_152,
    });

    const saving = p.tabs.saveTab(tabOf(p));
    const reloading = p.tabs.reloadTabFromDisk(TAB);
    const loading = tabOf(p).loading;
    await saving;
    await reloading;
    await settle(p);

    expect({ loading, carried: sent.filter((s) => s.push !== null), text: hubOf(p).text(), content: tabOf(p).content }).toEqual({
      loading: true, carried: [], text: SPACED, content: SPACED,
    });
  });

  test("strips nothing where a close holds the tab's writes before the pump takes the Save", async () => {
    const p = await pumpAskedLater();
    await stripOnSave(true);
    const sent = syncRoute(p);

    const saving = p.tabs.saveTab(tabOf(p));
    p.tabs.holdClassicWrites("close-op", [tabOf(p).tabLifetimeId]);
    await saving;
    await settle(p);

    expect({ carried: sent.filter((s) => s.push !== null), text: hubOf(p).text(), content: tabOf(p).content, queue: queueOf(p) }).toEqual({
      carried: [], text: SPACED, content: SPACED, queue: [],
    });
  });
});
