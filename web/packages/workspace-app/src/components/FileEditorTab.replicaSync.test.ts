// @vitest-environment jsdom
//
// The body of a tab whose text a pump holds: the one banner its reading
// shows, by rank, with the ways out that keep the tab's text (Reload of a
// stopped load, Save a copy to another file, Download of the tab's own text,
// Close of a tab whose file is gone), and a save line read from the reading
// alone. A classic tab and a hub with replica sync off show the legacy
// banners and line as before. The pump runs over a fake document socket
// behind the transport's factory; the files route and the download helper
// are spies.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");
vi.mock("../api/download", () => ({ downloadBytes: vi.fn(), downloadBlob: vi.fn() }));
// Each store of a tab's recovery copy by its lifetime, with whether a
// question was open when it ran; `stored` overrides what every store answers,
// the pump's by tab id included (null: as it is).
const stores = vi.hoisted(() => ({ calls: [] as Array<{ lifetime: string; asking: boolean }>, stored: null as boolean | null }));
vi.mock("../state/recoveryCopies.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/recoveryCopies.svelte")>();
  const { confirmState } = await import("../state/confirm.svelte");
  const answer = <T extends { stored: boolean }>(status: T): T => (stores.stored === null ? status : { ...status, stored: stores.stored });
  return {
    ...actual,
    storeCopyNow: (lifetime: string) => {
      stores.calls.push({ lifetime, asking: confirmState.open });
      return answer(actual.storeCopyNow(lifetime));
    },
    storeCopyNowForTab: (tabId: string) => answer(actual.storeCopyNowForTab(tabId)),
  };
});

import FileEditorTab from "./FileEditorTab.svelte";
import { diskState, errorFrame, flushFrame, hello, pushFailed, resume, snapshot } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, L1, land, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { downloadBytes } from "../api/download";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { setNotifyHandler } from "../state/notify.svelte";
import type { Mirror } from "../state/replica/mirror";
import { queueOf } from "../state/replica/replica";
import { MAX_SEQ } from "../state/replica/wire";
import { fileOps, promptState, resolvePrompt } from "../state/store.svelte";
import { pumpFor, replicaReading, resetTabDocsForTests, tabDocFor } from "../state/tabDocs.svelte";
import { workspace } from "../state/workspace.svelte";
import { classifyStored, RECOVERY_PREFIX } from "../state/recoveryCodec";
import { installRecoveryCopies } from "../state/recoveryCopies.svelte";
import {
  clearRecentlyClosedTabsForTest,
  DOC_SAVE_SENTENCES,
  forceReloadFromDisk,
  formatSaveErrorLine,
  reloadTabFromDisk,
  saveTab,
  setTabContentByPerson,
  type DocTabState,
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

const TAB = "pumped-tab";
const COPY = "notes/a copy.md";
const STILL = "Your text is still in this tab.";
const KEPT = "This tab's text will be replaced by the file on disk. It stays available as a recovery copy.";
const NOT_KEPT = "This tab's text could not be kept as a recovery copy and will be replaced by the file on disk.";
const CLASSIC_UNSAVED = "Unsaved changes in this tab will be replaced by the file on disk.";
const RECORD = "The server could not record your edits: quota. Retrying.";
const FLUSH = "The server could not write the file: EIO.";
const CONFLICT = "The file on disk changed outside the live document. Writing it is paused.";
const SIZE = "This text is larger than the server keeps live. Shorten it, or save a copy.";
const MOVED = `This file moved on the server. ${STILL}`;
const MISSING = `This file is no longer on the server. ${STILL}`;
const UNCHECKED = `The server refused live editing for this file and could not say whether the file is still there. Retrying. ${STILL}`;
const REFUSED = `The server refused this tab's edits (HTTP 422). ${STILL}`;
const NUMBERING = `Your newest edits are held at the numbering limit until the server settles the edits before them. ${STILL}`;
const UNKNOWN_LINE = "Not saved: the server's answer was lost, so the outcome is unknown";
const UNPROVED_LINE = "Saved. Other edits reached the server meanwhile, so the write to disk is not confirmed.";
const COPY_CHANGED = "The copy was not saved: this tab changed since the copy was offered. Nothing was sent.";

const mounted: Array<Record<string, unknown>> = [];
let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  notes = [];
  stores.calls.length = 0;
  stores.stored = null;
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
  vi.mocked(downloadBytes).mockReset();
});

afterEach(async () => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  if (confirmState.open) resolveConfirm(false);
  if (promptState.open) resolvePrompt(null);
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

/// Loads `text` into a pumped tab and mounts its body; `live` answers the
/// socket's attach at the load's base.
async function pumpedTab(opts: { text?: string; live?: boolean; extra?: Partial<FileResponse> } = {}): Promise<HTMLElement> {
  resetLayout([blank(TAB)]);
  await load(TAB, opts.text ?? "hello\n", opts.extra);
  if (opts.live !== false) goLive();
  return host();
}

async function host(): Promise<HTMLElement> {
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } }));
  await settle();
  return target;
}

function hub(): Mirror {
  const doc = tabDocFor(TAB);
  if (doc === undefined || doc === "legacy") throw new Error("the tab holds no hub");
  return doc;
}

/// An edit of the person's, read by the pump at the end of the turn.
async function edit(text: string): Promise<void> {
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await settle();
}

async function deliver(...frames: unknown[]): Promise<void> {
  lastDocSocket().deliver(...frames);
  await settle();
}

/// The server could not record the tab's edit: the tab holds text the
/// server lacks.
async function recordFailed(): Promise<void> {
  await edit("hello!\n");
  await deliver(pushFailed(1, "quota"));
}

function banners(target: HTMLElement): Array<{ text: string; role: string | null; buttons: string[] }> {
  return [...target.querySelectorAll<HTMLElement>(".recovery-banner")].map((b) => ({
    text: b.querySelector(".recovery-banner-text")?.textContent?.trim() ?? "",
    role: b.getAttribute("role"),
    buttons: [...b.querySelectorAll<HTMLButtonElement>("button")]
      .filter((x) => x.type === "button" && !x.disabled && x.tabIndex >= 0)
      .map((x) => x.textContent?.trim() ?? ""),
  }));
}

function shown(target: HTMLElement): string[] {
  return banners(target).map((b) => b.text);
}

function saveLine(target: HTMLElement): string | null {
  return target.querySelector(".editor-toolbar .error")?.textContent?.trim() ?? null;
}

/// The save line shown as a note, not as a failure.
function noteLine(target: HTMLElement): string | null {
  return target.querySelector(".editor-toolbar .note")?.textContent?.trim() ?? null;
}

async function click(target: HTMLElement, label: string): Promise<void> {
  const button = [...target.querySelectorAll<HTMLButtonElement>(".recovery-banner button")]
    .find((b) => b.textContent?.trim() === label);
  if (button === undefined) throw new Error(`no ${label} button`);
  button.click();
  await settle();
}

/// Answers the copy's name prompt with `name` and lets the copy end.
async function answerPrompt(name: string | null): Promise<void> {
  expect(promptState.open).toBe(true);
  resolvePrompt(name);
  await settle();
}

/// Answers every question asked, in turn, with `yes`; the messages asked.
async function answerQuestions(yes: boolean): Promise<string[]> {
  const asked: string[] = [];
  for (let i = 0; i < 5 && confirmState.open; i += 1) {
    asked.push(confirmState.message);
    resolveConfirm(yes);
    await settle();
  }
  return asked;
}

describe("the banner of a pumped tab, by its reading", () => {
  test.each([
    ["older-server", "This server cannot keep live edits for this file.", () => deliver(hello(["durable-ack"]))],
    ["moved", "This file moved on the server.", async () => {
      goLive();
      await deliver({ type: "moved" });
    }],
    ["version-overflow", "The server cannot record more edits for this file.", async () => {
      goLive();
      await deliver(errorFrame("version-overflow"));
    }],
    ["crlf", "This file has Windows line endings, which live editing does not keep.", () =>
      deliver(hello(), snapshot("a\r\nb\r\n", 3, "first", "unknown"))],
  ] as const)("a stop (%s) says why, keeps the text and offers Reload, Save a copy and Download", async (reason, words, stop) => {
    const target = await pumpedTab({ live: false });
    await stop();

    expect({ stop: replicaReading(TAB)?.stop, banners: banners(target), line: saveLine(target) }).toEqual({
      stop: reason,
      banners: [{ text: `${words} ${STILL}`, role: "alert", buttons: ["Reload", "Save a copy", "Download"] }],
      line: null,
    });
  });

  test("a file gone from the server offers Save a copy, Download and Close", async () => {
    const target = await pumpedTab();
    await deliver({ type: "removed" });

    expect({ banners: banners(target), line: saveLine(target) }).toEqual({
      banners: [{ text: MISSING, role: "alert", buttons: ["Save a copy", "Download", "Close"] }],
      line: null,
    });
  });

  test("a file the server refused to attach and whose check settled nothing says so, offers Download and names no lost connection", async () => {
    vi.spyOn(api, "probeFile").mockResolvedValue("unknown");
    const target = await pumpedTab({ live: false });
    await deliver(hello(), errorFrame("attach-failed"));

    expect({ unchecked: replicaReading(TAB)?.unchecked, banners: banners(target), line: saveLine(target) }).toEqual({
      unchecked: true,
      banners: [{ text: UNCHECKED, role: "alert", buttons: ["Download"] }],
      line: null,
    });
  });

  test("a refused attach over an edit the server could not record offers Save a copy beside Download", async () => {
    const target = await pumpedTab();
    await recordFailed();
    vi.spyOn(api, "probeFile").mockResolvedValue("unknown");
    const before = docSockets.length;
    lastDocSocket().onclose?.({ code: 1006 });
    await settle();
    for (let spent = 0; docSockets.length === before && spent < 30_000; spent += 50) await vi.advanceTimersByTimeAsync(50);
    await deliver(hello(), errorFrame("attach-failed"));

    const r = replicaReading(TAB);
    expect({ recordFailure: r?.recordFailure, unchecked: r?.unchecked, banners: banners(target) }).toEqual({
      recordFailure: "quota",
      unchecked: true,
      banners: [{ text: UNCHECKED, role: "alert", buttons: ["Save a copy", "Download"] }],
    });
  });

  test("an edit the server could not record names its message and offers Save a copy and Download", async () => {
    const target = await pumpedTab();
    await recordFailed();

    expect(banners(target)).toEqual([{ text: RECORD, role: "alert", buttons: ["Save a copy", "Download"] }]);
  });

  test("text over the server's live budget offers Save a copy and Download", async () => {
    const target = await pumpedTab({ extra: { max_editable_bytes: 10 } });
    await edit("x".repeat(12));

    expect(banners(target)).toEqual([{ text: SIZE, role: "alert", buttons: ["Save a copy", "Download"] }]);
  });

  test("a change this browser could not store to send offers Download alone", async () => {
    const target = await pumpedTab({ live: false, extra: { max_editable_bytes: 10 } });
    // An unsent run over the budget and back: replacing it needs the text
    // stored first, which this browser refuses.
    await edit("x".repeat(12));
    await edit("b\n");
    stores.stored = false;
    goLive();
    await settle();

    expect({ block: replicaReading(TAB)?.sizeBlocked, banners: banners(target) }).toEqual({
      block: "unproved-store",
      banners: [{ text: `This browser could not store what it needs to send this change. ${STILL}`, role: "alert", buttons: ["Download"] }],
    });
  });

  test("a disk write the server failed names its error and offers nothing", async () => {
    const target = await pumpedTab();
    await deliver(flushFrame(true, "EIO"));

    expect(banners(target)).toEqual([{ text: FLUSH, role: "alert", buttons: [] }]);
  });

  test("a disk conflict says writing is paused and offers nothing", async () => {
    const target = await pumpedTab();
    await deliver({ type: "conflict", active: true });

    expect(banners(target)).toEqual([{ text: CONFLICT, role: "alert", buttons: [] }]);
  });

  test("a sync request the server refused names its status and offers Save a copy and Download", async () => {
    const target = await pumpedTab({ live: false });
    await edit("hello!\n");
    vi.spyOn(api, "docSync").mockResolvedValue({ status: 422, body: {} });
    await saveTab(readTab(TAB)!);
    await settle();

    expect({ banners: banners(target), line: saveLine(target) }).toEqual({
      banners: [{ text: REFUSED, role: "alert", buttons: ["Save a copy", "Download"] }],
      line: "Not saved: the server refused the request",
    });
  });

  test("input held at the numbering limit says so and offers Save a copy and Download", async () => {
    const target = await pumpedTab();
    const h = hub();
    const r = h.replica();
    // The allocator has the last number left to give, and the run before it has not settled.
    const at = MAX_SEQ - 2;
    h.applyStep({
      replica: { ...r, nextSeq: MAX_SEQ - 1, held: new Map([[r.clientId, { ...r.held.get(r.clientId)!, minted: at, sentUpTo: at, landedUpTo: at, landedEpoch: L1 }]]) },
      outcome: "primed",
      viewChange: null,
    });
    await edit("one\n");
    await edit("two\n");

    expect({ held: h.replica().heldInput !== null, text: h.text(), banners: banners(target) }).toEqual({
      held: true,
      text: "two\n",
      banners: [{ text: NUMBERING, role: "alert", buttons: ["Save a copy", "Download"] }],
    });
  });

  test("a document the server refuses as too large to keep live shows the size banner with Save a copy and Download", async () => {
    const target = await pumpedTab({ live: false });
    await deliver(hello(), errorFrame("doc-too-large"));

    expect({ block: replicaReading(TAB)?.sizeBlocked, banners: banners(target) }).toEqual({
      block: "over-budget",
      banners: [{ text: SIZE, role: "alert", buttons: ["Save a copy", "Download"] }],
    });
  });
});

describe("one banner at a time, by rank", () => {
  test("a stop over a record failure over a flush error over a conflict", async () => {
    const target = await pumpedTab();
    const seen: string[][] = [];
    await deliver({ type: "conflict", active: true });
    seen.push(shown(target));
    await deliver(flushFrame(true, "EIO"));
    seen.push(shown(target));
    await recordFailed();
    seen.push(shown(target));
    await deliver({ type: "moved" });
    seen.push(shown(target));

    expect(seen).toEqual([[CONFLICT], [FLUSH], [RECORD], [MOVED]]);
  });

  test("each latch that clears shows the one ranked under it", async () => {
    const target = await pumpedTab();
    await deliver({ type: "conflict", active: true });
    await deliver(flushFrame(true, "EIO"));
    await recordFailed();
    const seen = [shown(target)];
    // The pump sends the edit again after its backoff, and it lands.
    await vi.advanceTimersByTimeAsync(300);
    land();
    await settle();
    seen.push(shown(target));
    await deliver(flushFrame(false));
    seen.push(shown(target));
    await deliver({ type: "conflict", active: false });
    seen.push(shown(target));

    expect(seen).toEqual([[RECORD], [FLUSH], [CONFLICT], []]);
  });

  test("a file gone from the server outranks a record failure", async () => {
    const target = await pumpedTab();
    await recordFailed();
    await deliver({ type: "removed" });

    expect(shown(target)).toEqual([MISSING]);
  });

  test("a size block outranks a flush error", async () => {
    const target = await pumpedTab({ extra: { max_editable_bytes: 10 } });
    await deliver(flushFrame(true, "EIO"));
    const before = shown(target);
    await edit("x".repeat(12));

    expect({ before, after: shown(target) }).toEqual({ before: [FLUSH], after: [SIZE] });
  });

  test("a refused sync request outranks a flush error and a conflict, so its Save a copy and Download stay offered", async () => {
    const target = await pumpedTab({ live: false });
    await edit("hello!\n");
    vi.spyOn(api, "docSync").mockResolvedValue({ status: 422, body: {} });
    await saveTab(readTab(TAB)!);
    await settle();
    const refused = banners(target);
    await vi.advanceTimersByTimeAsync(5_000);
    lastDocSocket().deliver(hello(), resume(1, L1));
    await deliver(flushFrame(true, "EIO"));
    const flush = banners(target);
    await deliver({ type: "conflict", active: true });

    const offered = { text: REFUSED, role: "alert", buttons: ["Save a copy", "Download"] };
    expect({ refused, flush, conflict: banners(target) }).toEqual({ refused: [offered], flush: [offered], conflict: [offered] });
  });
});

describe("Reload of a stopped pump", () => {
  // The copy a Reload keeps of the replaced text is stored and proved by the real registry, under the workspace's root.
  let stopCopies: () => void = () => {};
  beforeEach(() => {
    workspace.info = { root: "/w", label: "w" } as never;
    stopCopies = installRecoveryCopies();
  });
  afterEach(() => {
    stopCopies();
    workspace.info = null as never;
  });

  /// Every stored recovery copy's text, sorted.
  function storedTexts(): string[] {
    const out: string[] = [];
    for (let i = 0; i < localStorage.length; i += 1) {
      const key = localStorage.key(i)!;
      if (!key.startsWith(RECOVERY_PREFIX)) continue;
      const c = classifyStored(key, { raw: localStorage.getItem(key) });
      out.push(c.class === "valid" && c.value.kind === "text" ? c.value.text : `<${c.class}>`);
    }
    return out.sort();
  }

  /// A stopped tab whose last edit the server could not record: the stop
  /// keeps the text, and the failure stays at risk beside it.
  async function stoppedOverEdits(): Promise<HTMLElement> {
    const target = await pumpedTab();
    await recordFailed();
    await deliver({ type: "moved" });
    stores.calls.length = 0;
    return target;
  }

  function question() {
    return { open: confirmState.open, title: confirmState.title, message: confirmState.message, label: confirmState.confirmLabel, destructive: confirmState.destructive };
  }

  test("stores the tab's copy before its one question, and a cancel replaces nothing", async () => {
    const target = await stoppedOverEdits();
    const read = vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n"));
    read.mockClear();

    await click(target, "Reload");
    const asking = question();
    const asked = await answerQuestions(false);

    expect({ stores: stores.calls, asking, asked, reads: read.mock.calls.length, text: hub().text(), stop: replicaReading(TAB)?.stop })
      .toEqual({
        stores: [{ lifetime: readTab(TAB)!.tabLifetimeId, asking: false }],
        asking: { open: true, title: "Reload from disk?", message: KEPT, label: "Reload", destructive: true },
        asked: [KEPT],
        reads: 0,
        text: "hello!\n",
        stop: "moved",
      });
  });

  test("on yes loads the file's text under a new pump, and a stored copy keeps the text it replaced", async () => {
    const target = await stoppedOverEdits();
    const pump = pumpFor(TAB);
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n"));

    await click(target, "Reload");
    const asked = await answerQuestions(true);

    expect({
      asked, text: hub().text(), stop: replicaReading(TAB)?.stop ?? null, newPump: pumpFor(TAB) !== pump, banners: shown(target),
      kept: storedTexts().includes("hello!\n"),
    }).toEqual({ asked: [KEPT], text: "disk text\n", stop: null, newPump: true, banners: [], kept: true });
  });

  test("where the copy could not be kept, the question says so", async () => {
    const target = await stoppedOverEdits();
    stores.stored = false;

    await click(target, "Reload");

    expect(await answerQuestions(false)).toEqual([NOT_KEPT]);
  });

  test("a stop with nothing else at risk asks the same one question", async () => {
    const target = await pumpedTab();
    await deliver({ type: "moved" });
    stores.calls.length = 0;
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n"));

    await click(target, "Reload");
    const asked = await answerQuestions(true);

    expect({ stores: stores.calls.length, asked, text: hub().text() }).toEqual({ stores: 1, asked: [KEPT], text: "disk text\n" });
  });

  test("the context menu's Reload from disk stores the copy before it asks, as the banner's does", async () => {
    await stoppedOverEdits();
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n"));

    const reloading = forceReloadFromDisk(TAB);
    await settle();
    const asking = question();
    const asked = await answerQuestions(true);
    await reloading;

    expect({ stores: stores.calls, asking: asking.message, asked, text: hub().text() }).toEqual({
      stores: [{ lifetime: readTab(TAB)!.tabLifetimeId, asking: false }],
      asking: KEPT,
      asked: [KEPT],
      text: "disk text\n",
    });
  });

  // A guard: a classic tab's Reload from disk stores nothing and asks as it
  // always has.
  test("a classic tab's question is unchanged", async () => {
    localStorage.clear();
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    stores.calls.length = 0;

    const reloading = forceReloadFromDisk(TAB);
    await settle();
    const asking = question();
    const asked = await answerQuestions(false);
    await reloading;

    expect({ reading: replicaReading(TAB), stores: stores.calls, asking, asked, text: readTab(TAB)!.content }).toEqual({
      reading: null,
      stores: [],
      asking: { open: true, title: "Reload from disk?", message: CLASSIC_UNSAVED, label: "Reload", destructive: true },
      asked: [CLASSIC_UNSAVED],
      text: "hello!\n",
    });
  });
});

describe("Save a copy", () => {
  test("offers the file's name with copy before its extension and creates that file once with the tab's text", async () => {
    const target = await pumpedTab();
    await recordFailed();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    const write = vi.spyOn(api, "write");

    await click(target, "Save a copy");
    const prompt = { title: promptState.title, value: promptState.defaultValue };
    await answerPrompt(COPY);

    expect({ prompt, creates: create.mock.calls, writes: write.mock.calls.length, note: notes.at(-1) }).toEqual({
      prompt: { title: "Save a copy as", value: COPY },
      creates: [[COPY, false, "hello!\n"]],
      writes: 0,
      note: `Saved a copy of a.md to ${COPY}.`,
    });
  });

  test("an answer naming the tab's own file, an empty answer and a cancel write nothing", async () => {
    const target = await pumpedTab();
    await recordFailed();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    const write = vi.spyOn(api, "write");

    await click(target, "Save a copy");
    await answerPrompt(` ${PATH} `);
    const own = notes.at(-1);
    notes = [];
    await click(target, "Save a copy");
    await answerPrompt("  ");
    await click(target, "Save a copy");
    await answerPrompt(null);

    expect({ own, later: notes, creates: create.mock.calls.length, writes: write.mock.calls.length }).toEqual({
      own: `The copy was not saved: ${PATH} is this tab's own file. Nothing was written.`,
      later: [],
      creates: 0,
      writes: 0,
    });
  });

  test.each([
    ["a name taken (409)", new ApiError(409, "exists"), `${COPY} already exists. Nothing was written.`],
    ["a text too large (413)", new ApiError(413, "too large"), "The copy was not saved: this text is too large for this server. Nothing was written."],
    ["a lost answer", new UncertainOutcomeError("POST", "/api/fs", 10_000), `The copy to ${COPY} may or may not exist: the server did not answer.`],
    ["a failure", new ApiError(500, "disk full"), `The copy to ${COPY} failed: disk full.`],
  ])("%s is said once, never retried, and the tab keeps its text and queue", async (_what, error, note) => {
    const target = await pumpedTab();
    await recordFailed();
    const queue = queueOf(hub().replica()).length;
    const create = vi.spyOn(api, "create").mockRejectedValue(error);
    const write = vi.spyOn(api, "write");

    await click(target, "Save a copy");
    await answerPrompt(COPY);
    await vi.advanceTimersByTimeAsync(10_000);
    await settle();

    expect({
      note: notes.filter((n) => n.includes("copy") || n.includes(COPY)),
      creates: create.mock.calls.length,
      writes: write.mock.calls.length,
      open: readTab(TAB) !== undefined,
      text: hub().text(),
      queue: queueOf(hub().replica()).length,
      banners: shown(target),
    }).toEqual({ note: [note], creates: 1, writes: 0, open: true, text: "hello!\n", queue, banners: [RECORD] });
  });

  test("a copy taken while the tab changes says the tab changed after it", async () => {
    const target = await pumpedTab();
    await recordFailed();
    vi.spyOn(api, "create").mockImplementation(async () => {
      setTabContentByPerson(readTab(TAB)!, "hello again\n");
    });

    await click(target, "Save a copy");
    await answerPrompt(COPY);

    expect(notes.at(-1)).toBe(`Saved a copy of a.md to ${COPY}. This tab changed after the copy was taken.`);
  });

  test("a second copy while one is out sends nothing and says why", async () => {
    const target = await pumpedTab();
    await recordFailed();
    let finish = (): void => {};
    const create = vi.spyOn(api, "create").mockImplementation(() => new Promise<void>((resolve) => (finish = resolve)));

    await click(target, "Save a copy");
    await answerPrompt(COPY);
    await click(target, "Save a copy");
    await answerPrompt("notes/other.md");
    const second = notes.at(-1);
    finish();
    await settle();

    expect({ second, creates: create.mock.calls.map((c) => c[0]) }).toEqual({
      second: "The copy was not saved: another copy of this tab is still being saved. Nothing was sent.",
      creates: [COPY],
    });
  });
  test("a refusal that clears while the name is asked creates nothing, and says the tab changed", async () => {
    const target = await pumpedTab();
    await recordFailed();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);

    await click(target, "Save a copy");
    // The pump sends the edit again after its backoff, and it lands.
    await vi.advanceTimersByTimeAsync(300);
    land();
    await settle();
    const failure = replicaReading(TAB)?.recordFailure;
    await answerPrompt(COPY);

    expect({ failure, creates: create.mock.calls, note: notes.at(-1) }).toEqual({ failure: null, creates: [], note: COPY_CHANGED });
  });

  test("an edit while the name is asked creates nothing, and the tab keeps its text and its offer", async () => {
    const target = await pumpedTab();
    await recordFailed();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);

    await click(target, "Save a copy");
    await edit("hello again\n");
    await answerPrompt(COPY);

    expect({ creates: create.mock.calls, note: notes.at(-1), text: hub().text(), banners: banners(target) }).toEqual({
      creates: [],
      note: COPY_CHANGED,
      text: "hello again\n",
      banners: [{ text: RECORD, role: "alert", buttons: ["Save a copy", "Download"] }],
    });
  });

  test("a load begun while the name is asked creates nothing", async () => {
    const target = await pumpedTab();
    await recordFailed();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);

    await click(target, "Save a copy");
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(500, "disk busy"));
    await reloadTabFromDisk(TAB);
    await settle();
    const kept = { text: hub().text(), banners: shown(target) };
    await answerPrompt(COPY);

    expect({ kept, creates: create.mock.calls, note: notes.at(-1) }).toEqual({
      kept: { text: "hello!\n", banners: [RECORD] },
      creates: [],
      note: COPY_CHANGED,
    });
  });

  test.each(["./notes/a.md", "/notes/a.md", "notes//a.md", "notes/./a.md"])(
    "a name that resolves to the tab's own file (%s) creates nothing",
    async (name) => {
      const target = await pumpedTab();
      await recordFailed();
      const create = vi.spyOn(api, "create").mockResolvedValue(undefined);

      await click(target, "Save a copy");
      await answerPrompt(name);

      expect({ creates: create.mock.calls, note: notes.at(-1) }).toEqual({
        creates: [],
        note: `The copy was not saved: ${name} is this tab's own file. Nothing was written.`,
      });
    },
  );
});

describe("Download", () => {
  test("saves the tab's own text while the server holds other text, and reads no server copy", async () => {
    const target = await pumpedTab();
    await recordFailed();
    const progress = vi.spyOn(fileOps, "downloadPathWithProgress").mockImplementation(() => {});
    const plain = vi.spyOn(fileOps, "downloadPath").mockImplementation(() => {});
    const read = vi.spyOn(api, "read");

    await click(target, "Download");

    expect({
      saved: vi.mocked(downloadBytes).mock.calls.map(([bytes, name, mime]) => [new TextDecoder().decode(bytes), name, mime]),
      server: progress.mock.calls.length + plain.mock.calls.length + read.mock.calls.length,
    }).toEqual({ saved: [["hello!\n", "a.md", "text/plain"]], server: 0 });
  });

  test("a download that fails says why", async () => {
    const target = await pumpedTab();
    await recordFailed();
    vi.mocked(downloadBytes).mockImplementation(() => {
      throw new Error("no space left");
    });

    await click(target, "Download");

    expect(notes.at(-1)).toBe("Download of a.md failed: no space left.");
  });
});

describe("Close of a tab whose file is gone", () => {
  test("takes the close path, which asks before it lets the text go", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    await deliver({ type: "removed" });

    await click(target, "Close");
    for (let i = 0; i < 40 && !confirmState.open; i += 1) await vi.advanceTimersByTimeAsync(100);
    const asked = confirmState.open;
    resolveConfirm(false);
    await settle();

    expect({ asked, open: readTab(TAB) !== undefined }).toEqual({ asked: true, open: true });
  });
});

describe("the save line of a pumped tab", () => {
  test("reads the reading alone: a load's disk conflict shows neither the legacy banner nor its line", async () => {
    const target = await pumpedTab({ extra: { disk_conflicted: true } });
    const before = { flag: readTab(TAB)!.diskConflicted, banners: shown(target), line: saveLine(target) };
    // The resume's own disk state, the flush error the server restates, then the final flush the Save asked for.
    vi.spyOn(api, "docSync").mockResolvedValue({
      status: 200, body: { frames: [hello(), resume(1, L1), ...diskState(), flushFrame(true, "EIO"), flushFrame(true, "EIO")] },
    });
    await saveTab(readTab(TAB)!);
    await settle();

    expect({ before, after: { banners: shown(target), line: saveLine(target) } }).toEqual({
      before: { flag: true, banners: [], line: null },
      after: { banners: [FLUSH], line: "Not saved to disk: the server could not write it (EIO)" },
    });
  });

  test("a saved reading shows no line, whatever save error the tab's fields hold", async () => {
    const target = await pumpedTab();
    readTab(TAB)!.saveError = "the server refused the request";
    await settle();

    expect({ status: replicaReading(TAB)?.status, line: saveLine(target) }).toEqual({ status: "saved", line: null });
  });

  test("shows nothing while edits go out, and says when no transport reaches the server", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    const sending = { status: replicaReading(TAB)?.status, line: saveLine(target) };
    lastDocSocket().onclose?.({ code: 1006 });
    await settle();

    expect({ sending, offline: { status: replicaReading(TAB)?.status, line: saveLine(target) } }).toEqual({
      sending: { status: "unsaved", line: null },
      offline: { status: "offline", line: "Not saved: there is no connection to the server" },
    });
  });
  test("a Save whose answer is lost on a settled tab says so at once, and its line ends at the next keystroke", async () => {
    const target = await pumpedTab();
    vi.spyOn(api, "docSync").mockResolvedValue({ status: 503, body: null });
    await saveTab(readTab(TAB)!);
    await settle();
    const answered = { status: replicaReading(TAB)?.status, line: saveLine(target) };
    goLive();
    await edit("hello!\n");

    expect({ answered, typed: { status: replicaReading(TAB)?.status, line: saveLine(target) } }).toEqual({
      answered: { status: "saved", line: UNKNOWN_LINE },
      typed: { status: "unsaved", line: null },
    });
  });

  test("a Save that finds other edits reached the server meanwhile says it saved, as a note and not as a failure", async () => {
    const target = await pumpedTab();
    // The final flush the Save asked for finds the document dirty, with no error.
    vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames: [hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false), flushFrame(true)] } });
    await saveTab(readTab(TAB)!);
    await settle();

    expect({ error: saveLine(target), note: noteLine(target), role: target.querySelector(".editor-toolbar")?.getAttribute("role") })
      .toEqual({ error: null, note: UNPROVED_LINE, role: "status" });
  });

  test("never says there is no connection while a Save's own exchange is out", async () => {
    const target = await pumpedTab();
    let finish: (reply: { status: number; body: unknown }) => void = () => {};
    vi.spyOn(api, "docSync").mockImplementation(() => new Promise((resolve) => (finish = resolve)));

    const saving = saveTab(readTab(TAB)!);
    await settle();
    const during = { status: replicaReading(TAB)?.status, line: saveLine(target) };
    finish({ status: 200, body: { frames: [hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)] } });
    await saving;
    await settle();

    expect({ during, after: { status: replicaReading(TAB)?.status, line: saveLine(target) } }).toEqual({
      during: { status: "unsaved", line: null },
      after: { status: "saved", line: null },
    });
  });
});

describe("the legacy banners of a pumped tab", () => {
  test("the changed-on-disk banner and the legacy session's banners never show", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    // A reload over edits the server has not confirmed installs nothing and
    // marks the file changed.
    await load(TAB, "disk text\n");
    await settle();
    const changed = { flag: readTab(TAB)!.externalChange, banners: shown(target) };
    // Each legacy state on its own: a first-attach choice hides the others'
    // banners by itself, and an attached state hides the changed-on-disk one.
    readTab(TAB)!.doc = { state: "degraded", answerTimedOut: true, peers: 0 } satisfies DocTabState;
    await settle();
    const timedOut = shown(target);
    readTab(TAB)!.doc = { state: "degraded", firstAttachChoice: true, peers: 0 } satisfies DocTabState;
    await settle();

    expect({ changed, timedOut, firstAttach: shown(target) })
      .toEqual({ changed: { flag: true, banners: [] }, timedOut: [], firstAttach: [] });
  });
});

describe("a tab no pump holds", () => {
  test.each([
    ["a classic tab", { "chan.replica": null }],
    ["a hub with replica sync off", { "chan.replica.sync": null }],
  ] as const)("%s shows the legacy disk conflict banner and line as before", async (_what, unset) => {
    for (const key of Object.keys(unset)) localStorage.removeItem(key);
    const target = await pumpedTab({ live: false, extra: { disk_conflicted: true } });

    expect({ reading: replicaReading(TAB), banners: shown(target), line: saveLine(target) }).toEqual({
      reading: null,
      banners: ["The live document and the file on disk differ. Writing the live document to disk is paused."],
      line: formatSaveErrorLine(DOC_SAVE_SENTENCES.diskConflict),
    });
  });
});
