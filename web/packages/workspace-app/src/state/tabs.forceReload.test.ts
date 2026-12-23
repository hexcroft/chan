// @vitest-environment jsdom
//
// Reload from disk of a live pumped tab that reads clean, which asks no question: where its editor still holds input once the flush has run (an editor body with input pending, or a view of its hub that composes), the reload would replace that input unseen, so nothing is sent, the status line says so and the tab keeps its text; with no input held the reload goes through the resolve route at once. A tab no pump holds is reloaded as before, input held or not. The document socket is a fake behind the transport's factory.

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { flushFrame } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, L1, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { hubFor, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, forceReloadFromDisk, registerPendingEditFlush } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const HELD = `Reload from disk of ${PATH} was not applied: the tab's editor held input in progress. The tab keeps its text.`;

let notes: string[] = [];
let cleanups: (() => void)[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
  for (const off of cleanups.splice(0)) off();
  if (confirmState.open) resolveConfirm(false);
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// A clean pumped tab of "hello\n" whose socket is live, the resolve route answering a Reload with the disk's text.
async function livePumped() {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  await turns();
  return vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "disk text\n", { authority_version: 2 }));
}

/// A view of the tab's hub that composes, so the hub reads busy while no editor body has input pending.
function composingView(): void {
  const hub = hubFor(TAB)!;
  const parent = document.body.appendChild(document.createElement("div"));
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
  Object.defineProperty(view, "composing", { configurable: true, get: () => true });
  cleanups.push(() => {
    view.destroy();
    parent.remove();
  });
}

/// Runs Reload from disk of the tab; a question it opens is answered no so the reload always ends. Whether one opened.
async function reloadUnasked(): Promise<boolean> {
  const reloading = forceReloadFromDisk(TAB);
  await turns();
  const asked = confirmState.open;
  if (asked) resolveConfirm(false);
  await reloading;
  await turns();
  return asked;
}

describe("Reload from disk of a live pumped tab that reads clean", () => {
  test("sends nothing and keeps the tab's text while its editor holds input the flush could not take in", async () => {
    const resolve = await livePumped();
    const send = vi.fn();
    cleanups.push(registerPendingEditFlush(TAB, { send, hold: () => true, pending: () => true }));

    const asked = await reloadUnasked();

    expect({
      asked,
      flushed: send.mock.calls.length > 0,
      resolves: resolve.mock.calls.length,
      said: notes.at(-1),
      tab: readTab(TAB)!.content,
      hub: hubFor(TAB)?.text(),
      sockets: docSockets.length,
      firstClosed: docSockets[0]!.closed,
    }).toEqual({
      asked: false,
      flushed: true,
      resolves: 0,
      said: HELD,
      tab: "hello\n",
      hub: "hello\n",
      sockets: 1,
      firstClosed: false,
    });
  });

  test("sends nothing and keeps the tab's text while a view of its hub composes, no editor body holding input", async () => {
    const resolve = await livePumped();
    composingView();
    const busy = hubFor(TAB)!.busy();

    const asked = await reloadUnasked();

    expect({
      busy,
      asked,
      resolves: resolve.mock.calls.length,
      said: notes.at(-1),
      tab: readTab(TAB)!.content,
      hub: hubFor(TAB)?.text(),
      sockets: docSockets.length,
      firstClosed: docSockets[0]!.closed,
    }).toEqual({
      busy: true,
      asked: false,
      resolves: 0,
      said: HELD,
      tab: "hello\n",
      hub: "hello\n",
      sockets: 1,
      firstClosed: false,
    });
  });

  test("sends one reload naming the replica's base when its editor holds no input", async () => {
    const resolve = await livePumped();
    const send = vi.fn();
    cleanups.push(registerPendingEditFlush(TAB, { send, hold: () => false, pending: () => false }));

    const asked = await reloadUnasked();

    expect({
      asked,
      flushed: send.mock.calls.length > 0,
      chosen: resolve.mock.calls.map((c) => [c[1], c[2]]),
      said: notes.includes(HELD),
    }).toEqual({
      asked: false,
      flushed: true,
      chosen: [["reload", { version: 1, epoch: L1 }]],
      said: false,
    });
  });
});

describe("Reload from disk of a pumped tab asks by its pump's reading alone", () => {
  /// What the tab's own flag and its pump's reading say of a disk conflict.
  const conflictOf = () => {
    const t = readTab(TAB)!;
    const reading = replicaReadingOf(t);
    expect(reading, "a pump holds the tab").not.toBeNull();
    return { flag: t.diskConflicted === true, pump: reading!.conflict, status: reading!.status };
  };

  test("a conflict flag its load left, which the server has ended since, asks nothing: one reload goes out", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n", { disk_conflicted: true });
    expect(hubFor(TAB) !== undefined, "the load installed a hub").toBe(true);
    goLive();
    lastDocSocket().deliver({ type: "conflict", active: false }, flushFrame(false));
    await turns();
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "disk text\n", { authority_version: 2 }));
    const before = conflictOf();

    const asked = await reloadUnasked();

    expect({ before, asked, chosen: resolve.mock.calls.map((c) => [c[1], c[2]]) }).toEqual({
      before: { flag: true, pump: false, status: "saved" },
      asked: false,
      chosen: [["reload", { version: 1, epoch: L1 }]],
    });
  });

  test("a conflict its pump holds, which the tab's own flag does not show, asks before anything is sent", async () => {
    const resolve = await livePumped();
    lastDocSocket().deliver({ type: "conflict", active: true, disk_mtime_ns: "9000", disk_side: "side@9" });
    await turns();
    const before = conflictOf();

    const asked = await reloadUnasked();

    expect({ before, asked, resolves: resolve.mock.calls.length }).toEqual({
      before: { flag: false, pump: true, status: "unsaved" },
      asked: true,
      resolves: 0,
    });
  });
});

describe("Reload from disk of a clean tab no pump holds", () => {
  // A guard: the input check is a pumped tab's; a classic tab's reload reads the disk as it always has.
  test("reads the file again while its editor holds input, and the status line says nothing of that input", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    const read = vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n"));
    read.mockClear();
    cleanups.push(registerPendingEditFlush(TAB, { send: vi.fn(), hold: () => true, pending: () => true }));

    const asked = await reloadUnasked();

    expect({ asked, reads: read.mock.calls.length, said: notes.includes(HELD), pumped: hubFor(TAB) !== undefined && docSockets.length > 0 })
      .toEqual({ asked: false, reads: 1, said: false, pumped: false });
  });
});
