// @vitest-environment jsdom
//
// The body of a tab whose text a pump holds: the one banner its reading shows, by rank, with the ways out that keep the tab's text (Reload of a stopped load, Save a copy to another file, Download of the tab's own text, Save here, Find and Close of a tab whose file is gone, Keep my text as a copy of a tab that waits), the question that asks which text to keep with the other side's current text, Restore of an earlier release's entry as one built update, and a save line read from the reading alone. A classic tab shows the legacy banners and line as before. The pump runs over a fake document socket behind the transport's factory; the files route, the download helpers and the registry's name and status answers are spies.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");
vi.mock("../api/download", () => ({ downloadBytes: vi.fn(), downloadBlob: vi.fn() }));
// Each store of a tab's recovery copy by its lifetime, with whether a question was open when it ran; `stored` overrides what every store answers, the pump's by tab id included (null: as it is). `suspended` makes every tab read as waiting on another window's name, `disowned` lists names this page reads as another window's (asked for, never granted), and `noFresh` makes every fresh allocator refused.
const stores = vi.hoisted(() => ({
  calls: [] as Array<{ lifetime: string; asking: boolean }>,
  stored: null as boolean | null,
  suspended: false,
  disowned: new Set<string>(),
  noFresh: false,
}));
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
    copyStatus: (lifetime: string) => {
      const status = actual.copyStatus(lifetime);
      return stores.suspended ? { ...status, suspended: true } : status;
    },
    ownsName: (lifetime: string, id: string) => !stores.disowned.has(id) && actual.ownsName(lifetime, id),
    wantName: (lifetime: string, id: string, granted: () => void) => {
      if (!stores.disowned.has(id)) actual.wantName(lifetime, id, granted);
    },
    freshAllocator: (lifetime: string) => (stores.noFresh ? null : actual.freshAllocator(lifetime)),
  };
});
// The desktop's transfer helper: `transfer` makes the host run the generated download, which saves into `desktop`.
const shell = vi.hoisted(() => ({ transfer: false, desktop: [] as Array<[string, string]> }));
vi.mock("../api/nativeVocabulary", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/nativeVocabulary")>()),
  hostRunsTransfer: (command: string) => shell.transfer && command === "begin_generated_download",
}));
vi.mock("../api/desktop", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/desktop")>()),
  saveBytesToDownloads: async (bytes: Uint8Array, filename: string) => {
    shell.desktop.push([new TextDecoder().decode(bytes), filename]);
    return `/home/me/Downloads/${filename}`;
  },
}));

import { ChangeSet, Text } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import FileEditorTab from "./FileEditorTab.svelte";
import { diskState, errorFrame, flushFrame, hello, peer, pushFailed, resume, snapshot } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, L1, land, lastDocSocket, load, PATH, proveGone, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { downloadBytes } from "../api/download";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { lowerCloseBarrier, raiseCloseBarrier } from "../state/closeBarrier.svelte";
import { resetClosePreflightForTests, startClosePreflight } from "../state/closePreflight.svelte";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { bufferKey } from "../state/editorBuffer";
import { setNotifyHandler } from "../state/notify.svelte";
import type { Mirror } from "../state/replica/mirror";
import { queueOf, type AskWhy } from "../state/replica/replica";
import { MAX_SEQ, type PushFrame } from "../state/replica/wire";
import { fileOps, promptState, resolvePrompt, searchPanel } from "../state/store.svelte";
import { pumpFor, replicaReading, resetTabDocsForTests, tabDocFor } from "../state/tabDocs.svelte";
import { workspace } from "../state/workspace.svelte";
import { classifyStored, copyKey, encodeCopy, RECOVERY_PREFIX } from "../state/recoveryCodec";
import { installRecoveryCopies, localEditRevision } from "../state/recoveryCopies.svelte";
import { installRecoveryOffers } from "../state/recoveryOffers.svelte";
import {
  clearRecentlyClosedTabsForTest,
  DOC_SAVE_SENTENCES,
  forceReloadFromDisk,
  formatSaveErrorLine,
  openInActivePane,
  reloadTabFromDisk,
  saveTab,
  setTabContentByPerson,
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
const UNVERIFIED = "The move could not be verified. Your edits are still in this tab. Save a copy or download them before reopening.";
/// A read that names no version of the file: the pump's replica names no epoch.
const NO_EPOCH: Partial<FileResponse> = { authority_version: undefined, authority_epoch: undefined };
/// A redirect of the pumped file as the server's first answer, well formed for the path the pump dialed.
const REDIRECT = { type: "moved", from: PATH, to: "notes/b.md", epoch: L1, intent_id: "1a".repeat(16), done: true };
const MISSING = `This file is no longer on the server. ${STILL}`;
const UNCHECKED = `Checking whether this file is still on the server. ${STILL}`;
const REFUSED = `The server refused this tab's edits (HTTP 422). ${STILL}`;
const NUMBERING = `Your newest edits are held at the numbering limit until the server settles the edits before them. ${STILL}`;
const UNKNOWN_LINE = "Not saved: the server's answer was lost, so the outcome is unknown";
const UNPROVED_LINE = "Saved. Other edits reached the server meanwhile, so the write to disk is not confirmed.";
const COPY_CHANGED = "The copy was not saved: this tab changed since the copy was offered. Nothing was sent.";
/// Why the tab asks which text to keep, by the engine's reason, then what the person may do.
const ASKS: Record<AskWhy, string> = {
  "no-base": "The file on the server holds other text than this tab, with no earlier version the two share.",
  lost: "The server no longer has the version of this file that this tab's edits build on, and the file now holds other text.",
  "unknown-outcome": "The server could not confirm which of this tab's edits it received, and the file now holds other text.",
  lineage: "The file was replaced on the server while this tab had edits to send.",
  "mostly-replaced": "Most of the lines this tab's edits build on changed on the server.",
  conflict: "This tab's edits and other changes to the file could not be combined.",
  combine: "Someone else changed lines that this tab replaced as a whole, so the two could not be combined.",
};
const MAY_HAVE_LANDED = "Some of your edits may already be on the server.";
const CHOICE = "Keep your edits, or use the current text shown below.";
const ASKING = ["Keep my edits", "Use the current text", "Download"];
const NOT_KEPT_OTHER = "The other text could not be kept on this device; choose again, or copy it first.";
const NOT_KEPT_YOURS = "Your text could not be kept on this device; choose again, or copy it first.";
const RESTORE_REFUSED = "This browser could not record what it needs before Restore, or this tab cannot take a new edit yet. The copy stays; try again in a moment.";
const RESTORE = "Restore copy (may overwrite others' edits)";

const mounted: Array<Record<string, unknown>> = [];
let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  notes = [];
  stores.calls.length = 0;
  stores.stored = null;
  stores.suspended = false;
  stores.disowned.clear();
  stores.noFresh = false;
  shell.transfer = false;
  shell.desktop.length = 0;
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

/// Loads `text` into a pumped tab and mounts its body; `live` answers the socket's attach at the load's base.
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

/// The server could not record the tab's edit: the tab holds text the server lacks.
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

/// Clicks the banner button `label` where the tab shows one; whether it did.
async function press(target: HTMLElement, label: string): Promise<boolean> {
  const button = [...target.querySelectorAll<HTMLButtonElement>(".recovery-banner button")]
    .find((b) => b.textContent?.trim() === label);
  if (button === undefined) return false;
  button.click();
  await settle();
  return true;
}

/// The other side's text a question's banner shows, or null where none shows.
function otherText(target: HTMLElement): string | null {
  return target.querySelector<HTMLTextAreaElement>(".recovery-banner textarea")?.value ?? null;
}

/// The text a push's updates make of `over`.
function pushed(p: PushFrame, over: string): string {
  let text = Text.of(over.split("\n"));
  for (const u of p.updates) text = ChangeSet.fromJSON(u.changes).apply(text);
  return text.toString();
}

/// The texts of every stored copy that holds the side of a question its answer did not keep, sorted.
function notChosen(): string[] {
  const out: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i)!;
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const c = classifyStored(key, { raw: localStorage.getItem(key) });
    if (c.class === "valid" && c.value.kind === "not-chosen") out.push(c.value.text);
  }
  return out.sort();
}

/// Every stored text copy's text, sorted.
function textCopies(): string[] {
  const out: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i)!;
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const c = classifyStored(key, { raw: localStorage.getItem(key) });
    if (c.class === "valid" && c.value.kind === "text") out.push(c.value.text);
  }
  return out.sort();
}

/// Makes device storage refuse every recovery copy; the returned function lets it take them again.
function refuseCopies(): () => void {
  const realSet = Storage.prototype.setItem;
  const spy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (key.startsWith(RECOVERY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
    realSet.call(this, key, value);
  });
  return () => spy.mockRestore();
}

/// Installs the real recovery registry under a workspace root for each test of the describe it is called in, so copies are stored and proved.
function withCopies(): void {
  let stop: () => void = () => {};
  beforeEach(() => {
    workspace.info = { root: "/w", label: "w" } as never;
    stop = installRecoveryCopies();
  });
  afterEach(() => {
    stop();
    workspace.info = null as never;
  });
}

/// The tab's edit went out and its answer was lost with the socket; at the redial the server's snapshot holds other text and cannot say what of the edit landed, so the tab asks.
async function askAfterLostAnswer(): Promise<void> {
  await edit("hello!\n");
  const before = docSockets.length;
  lastDocSocket().onclose?.({ code: 1006 });
  await settle();
  for (let spent = 0; docSockets.length === before && spent < 30_000; spent += 50) await vi.advanceTimersByTimeAsync(50);
  await deliver(hello(), snapshot("other\n", 2, "gap", "unknown"));
}

/// Puts in the tab's replica the question the engine asks for `why`, over `other` at the load's version, sure of what landed.
async function ask(why: AskWhy, other = "other\n"): Promise<void> {
  const h = hub();
  const r = h.replica();
  const theirs = { epoch: L1, version: 1, text: Text.of(other.split("\n")) };
  h.applyStep({ replica: { ...r, question: { why, base: r.synced, theirs, unknownOutcome: false } }, outcome: "asked", viewChange: null });
  await settle();
}

/// The allocator gave out its last number and the server settled its run; no fresh allocator is to be had.
function exhaustNumbers(): void {
  stores.noFresh = true;
  const h = hub();
  const r = h.replica();
  const last = MAX_SEQ - 1;
  h.applyStep({
    replica: { ...r, nextSeq: MAX_SEQ, held: new Map([[r.clientId, { ...r.held.get(r.clientId)!, minted: last, sentUpTo: last, landedUpTo: last, landedEpoch: L1 }]]) },
    outcome: "primed",
    viewChange: null,
  });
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
    // A replica that names no epoch has no history to follow: a redirect as its first answer stops it as a move does.
    ["moved", "This file moved on the server.", () => deliver(hello(), REDIRECT), NO_EPOCH],
    ["version-overflow", "The server cannot record more edits for this file.", async () => {
      goLive();
      await deliver(errorFrame("version-overflow"));
    }],
    ["crlf", "This file has Windows line endings, which live editing does not keep.", () =>
      deliver(hello(), snapshot("a\r\nb\r\n", 3, "first", "unknown"))],
  ] as const)("a stop (%s) says why, keeps the text and offers Reload, Save a copy and Download", async (reason, words, stop, extra?: Partial<FileResponse>) => {
    const target = await pumpedTab({ live: false, extra });
    await stop();

    expect({ stop: replicaReading(TAB)?.stop, banners: banners(target), line: saveLine(target) }).toEqual({
      stop: reason,
      banners: [{ text: `${words} ${STILL}`, role: "alert", buttons: ["Reload", "Save a copy", "Download"] }],
      line: null,
    });
  });

  test("a move it cannot follow stops it as unverified: the banner says the move could not be verified, keeps the text and offers Reload, Save a copy and Download", async () => {
    const target = await pumpedTab();
    await deliver({ type: "moved" });

    expect({ stop: replicaReading(TAB)?.stop, banners: banners(target), line: saveLine(target) }).toEqual({
      stop: "moved",
      banners: [{ text: UNVERIFIED, role: "alert", buttons: ["Reload", "Save a copy", "Download"] }],
      line: null,
    });
  });

  test("a file gone from the server offers Save here, Find, Save a copy, Download and Close", async () => {
    const target = await pumpedTab();
    await proveGone(TAB, () => deliver({ type: "removed" }), settle);

    expect({ banners: banners(target), line: saveLine(target) }).toEqual({
      banners: [{ text: MISSING, role: "alert", buttons: ["Save here", "Find", "Save a copy", "Download", "Close"] }],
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

  test("a file the server said was removed, while its check is out, says the file is being checked, offers Download and names no lost connection", async () => {
    vi.spyOn(api, "probeFile").mockImplementation(() => new Promise(() => {}));
    const target = await pumpedTab();
    await deliver({ type: "removed" });

    const r = replicaReading(TAB);
    expect({ checking: r?.checking, unchecked: r?.unchecked, banners: banners(target), line: saveLine(target) }).toEqual({
      checking: true,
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
    // An unsent run over the budget and back: replacing it needs the text stored first, which this browser refuses.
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

  test("a disk conflict says writing is paused and offers Use disk text and Overwrite disk", async () => {
    const target = await pumpedTab();
    await deliver({ type: "conflict", active: true });

    expect(banners(target)).toEqual([{ text: CONFLICT, role: "alert", buttons: ["Use disk text (replace everyone's live edits)", "Overwrite disk (revert external edits)"] }]);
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

    expect(seen).toEqual([[CONFLICT], [FLUSH], [RECORD], [UNVERIFIED]]);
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
    await proveGone(TAB, () => deliver({ type: "removed" }), settle);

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

  /// A stopped tab whose last edit the server could not record: the stop keeps the text, and the failure stays at risk beside it.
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

  // A guard: a classic tab's Reload from disk stores nothing and asks as it always has.
  test("a classic tab's question is unchanged", async () => {
    localStorage.setItem("chan.docsync", "0");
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

  // The banner's Download goes through the cross-shell transfer helper; this pins the desktop's branch of it.
  test("on the desktop saves the tab's own text to its Downloads folder through the host's transfer", async () => {
    const target = await pumpedTab();
    await recordFailed();
    shell.transfer = true;

    await click(target, "Download");

    expect({ desktop: shell.desktop, browser: vi.mocked(downloadBytes).mock.calls.length, notes }).toEqual({
      desktop: [["hello!\n", "a.md"]], browser: 0, notes: [],
    });
  });
});

describe("Close of a tab whose file is gone", () => {
  withCopies();
  // The page's close controller runs, so a close that discarded the tab's copies would act on them.
  let stopPreflight: () => void = () => {};
  beforeEach(() => {
    stopPreflight = startClosePreflight();
  });
  afterEach(() => {
    stopPreflight();
    resetClosePreflightForTests();
  });

  /// The texts every stored copy holds: a text copy's, a whole replica copy's own text where it keeps one, else its synced text.
  function keptTexts(): string[] {
    const out: string[] = [];
    for (let i = 0; i < localStorage.length; i += 1) {
      const key = localStorage.key(i)!;
      if (!key.startsWith(RECOVERY_PREFIX)) continue;
      const c = classifyStored(key, { raw: localStorage.getItem(key) });
      if (c.class !== "valid") continue;
      const v = c.value;
      out.push(v.kind === "replica" ? (v.copy.text ?? v.copy.synced ?? "") : v.text);
    }
    return out.sort();
  }

  async function closeGone(): Promise<{ pressed: boolean; asked: boolean; target: HTMLElement }> {
    const target = await pumpedTab();
    await edit("hello!\n");
    await proveGone(TAB, () => deliver({ type: "removed" }), settle);
    const pressed = await press(target, "Close");
    for (let i = 0; i < 40 && readTab(TAB) !== undefined && !confirmState.open && notes.length === 0; i += 1) await vi.advanceTimersByTimeAsync(100);
    return { pressed, asked: confirmState.open, target };
  }

  test("asks nothing, closes the tab and keeps its text on this device", async () => {
    const { pressed, asked } = await closeGone();

    expect({ pressed, asked, open: readTab(TAB) !== undefined, kept: keptTexts().includes("hello!\n") }).toEqual({
      pressed: true, asked: false, open: false, kept: true,
    });
  });

  test("from the page's own missing-file state asks nothing either, and keeps the text", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    await proveGone(TAB, () => deliver({ type: "removed" }), settle);
    readTab(TAB)!.fileMissing = { path: PATH, fragment: null };
    await settle();
    [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")].find((b) => b.textContent?.trim() === "Close")?.click();
    for (let i = 0; i < 40 && readTab(TAB) !== undefined && !confirmState.open; i += 1) await vi.advanceTimersByTimeAsync(100);

    expect({ asked: confirmState.open, open: readTab(TAB) !== undefined, kept: keptTexts().includes("hello!\n") }).toEqual({
      asked: false, open: false, kept: true,
    });
  });

  test("from the banner, once the pump's check proves the file gone after a reload found none, asks nothing either, and keeps the text", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found"));
    // The reload's read marks nothing: the pump checks, and its proof is the missing state the tab shows.
    await proveGone(TAB, () => reloadTabFromDisk(TAB), settle);
    await settle();
    const before = { panel: target.querySelector(".missing-file-state") !== null, pumpSaw: replicaReading(TAB)?.missing };
    [...target.querySelectorAll<HTMLButtonElement>(".recovery-banner button")].find((b) => b.textContent?.trim() === "Close")?.click();
    for (let i = 0; i < 40 && readTab(TAB) !== undefined && !confirmState.open; i += 1) await vi.advanceTimersByTimeAsync(100);

    expect({ before, asked: confirmState.open, open: readTab(TAB) !== undefined, kept: keptTexts().includes("hello!\n") }).toEqual({
      before: { panel: false, pumpSaw: true }, asked: false, open: false, kept: true,
    });
  });

  test.each([".recovery-banner", ".missing-actions"])("pressed twice in %s refuses the second press and shows it busy while the close runs", async (where) => {
    const target = await pumpedTab();
    await edit("hello!\n");
    await proveGone(TAB, () => deliver({ type: "removed" }), settle);
    readTab(TAB)!.fileMissing = { path: PATH, fragment: null };
    await settle();
    const button = () => [...target.querySelectorAll<HTMLButtonElement>(`${where} button`)].find((b) => b.textContent?.trim() === "Close");

    // Two presses in one turn, before the page shows the first: the second is refused, and leaves the first its busy state.
    button()!.click();
    button()!.click();
    await turns(5);
    flushSync();
    const busy = { disabled: button()?.disabled, busy: button()?.getAttribute("aria-busy") };
    for (let i = 0; i < 40 && readTab(TAB) !== undefined && !confirmState.open; i += 1) await vi.advanceTimersByTimeAsync(100);

    expect({ busy, asked: confirmState.open, open: readTab(TAB) !== undefined }).toEqual({ busy: { disabled: true, busy: "true" }, asked: false, open: false });
  });

  test("where its text cannot be kept on this device, says why and leaves the tab open, its Close no longer busy", async () => {
    const allow = refuseCopies();
    try {
      const { target, ...closed } = await closeGone();
      await settle();
      const button = [...target.querySelectorAll<HTMLButtonElement>(".recovery-banner button")].find((b) => b.textContent?.trim() === "Close");

      expect({
        ...closed,
        open: readTab(TAB) !== undefined,
        said: notes.at(-1)?.includes("Recovery copy not kept: this device's storage is full.") ?? false,
        close: { disabled: button?.disabled, busy: button?.getAttribute("aria-busy") },
      }).toEqual({ pressed: true, asked: false, open: true, said: true, close: { disabled: false, busy: "false" } });
    } finally {
      allow();
    }
  });
});

describe("the save line of a pumped tab", () => {
  test("reads the reading alone: the conflict flag a load left on the tab shows no banner and no line once the socket has said the conflict is over", async () => {
    const target = await pumpedTab({ extra: { disk_conflicted: true } });
    lastDocSocket().deliver({ type: "conflict", active: false });
    await settle();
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
  test("the changed-on-disk banner never shows", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    // A reload over edits the server has not confirmed installs nothing and marks the file changed.
    await load(TAB, "disk text\n");
    await settle();

    expect({ flag: readTab(TAB)!.externalChange, banners: shown(target) }).toEqual({ flag: true, banners: [] });
  });
});

describe("a tab no pump holds", () => {
  test("a classic tab shows the legacy disk conflict banner and line as before", async () => {
    localStorage.setItem("chan.docsync", "0");
    const target = await pumpedTab({ live: false, extra: { disk_conflicted: true } });

    expect({ reading: replicaReading(TAB), banners: shown(target), line: saveLine(target) }).toEqual({
      reading: null,
      banners: ["The live document and the file on disk differ. Writing the live document to disk is paused."],
      line: formatSaveErrorLine(DOC_SAVE_SENTENCES.diskConflict),
    });
  });

  test("a tab loaded in a page opted out of live sync keeps an editor of its own, no pump and no session across a remount, with the key still stored and once it is removed, and what is typed in it is saved by a whole-text write either way", async () => {
    // What a page that once turned live sync on by hand may still hold.
    localStorage.setItem("chan.replica", "1");
    localStorage.setItem("chan.replica.sync", "1");
    localStorage.setItem("chan.docsync", "0");
    const editorOf = (target: HTMLElement) => EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
    const held = (target: HTMLElement) => ({
      doc: tabDocFor(TAB), pump: pumpFor(TAB) !== undefined, reading: replicaReading(TAB), session: readTab(TAB)!.doc ?? null,
      text: editorOf(target).state.doc.toString(), sockets: docSockets.length,
    });
    const saves = async (target: HTMLElement, at: number): Promise<Array<[string, string]>> => {
      write.mockClear();
      editorOf(target).dispatch({ changes: { from: at, insert: "!" }, userEvent: "input.type" });
      await settle();
      await saveTab(readTab(TAB)!);
      return write.mock.calls.map((call) => [call[0], call[1]]);
    };
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    const remount = async (target: HTMLElement): Promise<HTMLElement> => {
      unmount(mounted.pop()!);
      target.remove();
      return host();
    };

    const first = await pumpedTab({ live: false });
    const loaded = held(first);
    const second = await remount(first);
    const remounted = held(second);
    const saved = await saves(second, 5);
    localStorage.removeItem("chan.docsync");
    const third = await remount(second);
    await vi.advanceTimersByTimeAsync(10_000);
    const classic = { doc: "legacy", pump: false, reading: null, session: null, sockets: 0 };
    expect({ loaded, remounted, saved, optedIn: held(third) }).toEqual({
      loaded: { ...classic, text: "hello\n" },
      remounted: { ...classic, text: "hello\n" },
      saved: [[PATH, "hello!\n"]],
      optedIn: { ...classic, text: "hello!\n" },
    });
    const savedSince = await saves(third, 6);

    expect({ savedSince, after: held(third) }).toEqual({
      savedSince: [[PATH, "hello!!\n"]],
      after: { ...classic, text: "hello!!\n" },
    });
  });

  test.each([
    ["text with a carriage return", "a\r\nb\r\n", {}],
    ["text over the server's editable cap", "hello\n", { max_editable_bytes: 4 }],
  ] as const)("a tab loaded with nothing stored from %s takes no pump and no session: its body dials nothing, and what is typed in it is saved by a whole-text write", async (_what, text, extra) => {
    const target = await pumpedTab({ live: false, text, extra });
    await vi.advanceTimersByTimeAsync(10_000);
    const held = () => ({ doc: tabDocFor(TAB), pump: pumpFor(TAB) !== undefined, session: readTab(TAB)!.doc ?? null, sockets: docSockets.length });
    const classic = { doc: "legacy", pump: false, session: null, sockets: 0 };
    expect(held()).toEqual(classic);
    const view = EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    view.dispatch({ changes: { from: 1, insert: "!" }, userEvent: "input.type" });
    await settle();
    await saveTab(readTab(TAB)!);
    // The editor's own document ends each line with a line feed.
    const typed = text.replaceAll("\r\n", "\n");

    expect({ ...held(), writes: write.mock.calls.map((call) => [call[0], call[1]]) }).toEqual({ ...classic, writes: [[PATH, `${typed.slice(0, 1)}!${typed.slice(1)}`]] });
  });
});

describe("the question of a pumped tab", () => {
  withCopies();

  test("asked after a lost answer says some edits may already be on the server, shows the current text and offers Keep my edits, Use the current text and Download", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();

    expect({ why: hub().replica().question?.why, banners: banners(target), other: otherText(target) }).toEqual({
      why: "unknown-outcome",
      banners: [{ text: `${ASKS["unknown-outcome"]} ${MAY_HAVE_LANDED} ${CHOICE}`, role: "alert", buttons: ASKING }],
      other: "other\n",
    });
  });

  test.each(Object.keys(ASKS) as AskWhy[])("asked for %s says why in words of its own", async (why) => {
    const target = await pumpedTab();
    await ask(why);

    expect({ banners: banners(target), other: otherText(target) }).toEqual({
      banners: [{ text: `${ASKS[why]} ${CHOICE}`, role: "alert", buttons: ASKING }],
      other: "other\n",
    });
  });

  test("Keep my edits publishes the tab's text over the current text as one update, and keeps the current text on this device", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    const before = lastDocSocket().pushes().length;

    const pressed = await press(target, "Keep my edits");
    const pushes = lastDocSocket().pushes().slice(before);
    if (pushes.length > 0) land();
    await settle();

    expect({
      pressed,
      pushes: pushes.map((p) => ({ version: p.version, updates: p.updates.length, text: pushed(p, "other\n") })),
      text: hub().text(),
      question: hub().replica().question,
      banners: banners(target),
      kept: notChosen(),
    }).toEqual({
      pressed: true,
      pushes: [{ version: 2, updates: 1, text: "hello!\n" }],
      text: "hello!\n",
      question: null,
      banners: [],
      kept: ["other\n"],
    });
  });

  test("Use the current text takes it, sends nothing and keeps the tab's text on this device", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    const before = lastDocSocket().pushes().length;

    const pressed = await press(target, "Use the current text");

    expect({
      pressed, text: hub().text(), question: hub().replica().question, pushes: lastDocSocket().pushes().length - before, banners: banners(target), kept: notChosen(),
    }).toEqual({ pressed: true, text: "other\n", question: null, pushes: 0, banners: [], kept: ["hello!\n"] });
  });

  test("a peer's edit while it asks shows in the current text, and Keep my edits publishes over that text", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    const asked = otherText(target);
    await deliver(peer(6, { from: 0, insert: "more " }, 2));
    const refreshed = otherText(target);
    const before = lastDocSocket().pushes().length;

    await press(target, "Keep my edits");
    const pushes = lastDocSocket().pushes().slice(before);

    expect({ asked, refreshed, pushes: pushes.map((p) => ({ version: p.version, text: pushed(p, "more other\n") })) }).toEqual({
      asked: "other\n",
      refreshed: "more other\n",
      pushes: [{ version: 3, text: "hello!\n" }],
    });
  });

  test.each([
    ["an edit of the tab", () => edit("other\n")],
    ["a peer's edit", () => deliver(peer(6, { from: 0, to: 5, insert: "hello!" }, 2))],
  ])("%s that makes the two texts agree ends it", async (_what, converge) => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    const asking = shown(target).length;
    await converge();

    expect({ asking, question: hub().replica().question, banners: banners(target) }).toEqual({ asking: 1, question: null, banners: [] });
  });

  test("where the text it would drop cannot be kept on this device, keeps the question and both texts, says so and offers to copy that text", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    const before = lastDocSocket().pushes().length;
    const write = vi.fn(async (_text: string) => {});
    Object.defineProperty(navigator, "clipboard", { value: { writeText: write }, configurable: true });
    const allow = refuseCopies();
    try {
      await press(target, "Keep my edits");
      const refused = banners(target);
      await press(target, "Copy the other text");

      expect({
        refused, text: hub().text(), other: otherText(target), why: hub().replica().question?.why, pushes: lastDocSocket().pushes().length - before,
        copied: write.mock.calls.map(([t]) => t),
      }).toEqual({
        refused: [{
          text: `${ASKS["unknown-outcome"]} ${MAY_HAVE_LANDED} ${CHOICE} ${NOT_KEPT_OTHER}`,
          role: "alert",
          buttons: ["Keep my edits", "Use the current text", "Copy the other text", "Download"],
        }],
        text: "hello!\n",
        other: "other\n",
        why: "unknown-outcome",
        pushes: 0,
        copied: ["other\n"],
      });
    } finally {
      allow();
      delete (navigator as { clipboard?: unknown }).clipboard;
    }
  });

  test("where Use the current text cannot keep the tab's own text on this device, says so and offers to copy the tab's text", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    const write = vi.fn(async (_text: string) => {});
    Object.defineProperty(navigator, "clipboard", { value: { writeText: write }, configurable: true });
    const allow = refuseCopies();
    try {
      await press(target, "Use the current text");
      const refused = banners(target);
      await press(target, "Copy your text");

      expect({ refused, text: hub().text(), other: otherText(target), copied: write.mock.calls.map(([t]) => t) }).toEqual({
        refused: [{
          text: `${ASKS["unknown-outcome"]} ${MAY_HAVE_LANDED} ${CHOICE} ${NOT_KEPT_YOURS}`,
          role: "alert",
          buttons: ["Keep my edits", "Use the current text", "Copy your text", "Download"],
        }],
        text: "hello!\n",
        other: "other\n",
        copied: ["hello!\n"],
      });
    } finally {
      allow();
      delete (navigator as { clipboard?: unknown }).clipboard;
    }
  });

  test("Keep my edits where no number is free takes nothing, keeps nothing of the other side and says why", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    exhaustNumbers();
    await settle();
    const before = lastDocSocket().pushes().length;

    const pressed = await press(target, "Keep my edits");

    expect({ pressed, text: hub().text(), why: hub().replica().question?.why, pushes: lastDocSocket().pushes().length - before, kept: notChosen(), shown: shown(target) }).toEqual({
      pressed: true,
      text: "hello!\n",
      why: "unknown-outcome",
      pushes: 0,
      kept: [],
      shown: [`${ASKS["unknown-outcome"]} ${MAY_HAVE_LANDED} ${CHOICE} Nothing was chosen: this tab cannot take a new edit yet. Try again in a moment.`],
    });
  });

  test("an answer while a close holds the tab's writes takes nothing and says why", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    raiseCloseBarrier("closing", { kind: "targets", lifetimes: new Set([readTab(TAB)!.tabLifetimeId]), panes: new Set() });
    try {
      await press(target, "Use the current text");

      expect({ text: hub().text(), why: hub().replica().question?.why, shown: shown(target) }).toEqual({
        text: "hello!\n",
        why: "unknown-outcome",
        shown: [`${ASKS["unknown-outcome"]} ${MAY_HAVE_LANDED} ${CHOICE} Nothing was chosen: a close holds this tab's writes.`],
      });
    } finally {
      lowerCloseBarrier("closing");
    }
  });

  test("a key the editor has not read yet is read before the answer, which then finds the tab's text moved, takes nothing and says so", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    const view = EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
    const before = lastDocSocket().pushes().length;
    // The browser put the key in the editor's DOM; the editor reads it no sooner than its observer's next turn, after the press.
    view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));

    const pressed = await press(target, "Keep my edits");

    expect({ pressed, text: hub().text(), why: hub().replica().question?.why, pushes: lastDocSocket().pushes().length - before, kept: notChosen(), shown: shown(target) }).toEqual({
      pressed: true,
      text: "hello!X\n",
      why: "unknown-outcome",
      pushes: 0,
      kept: [],
      shown: [`${ASKS["unknown-outcome"]} ${MAY_HAVE_LANDED} ${CHOICE} Nothing was chosen: the texts changed as you chose. Check them and choose again.`],
    });
  });

  test("after a Reload whose read failed, which installed nothing, Keep my edits answers the question shown, and the tab says nothing of a refusal", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    const before = lastDocSocket().pushes().length;
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("down"));
    await reloadTabFromDisk(TAB);
    await settle();
    const reloaded = { text: hub().text(), shown: shown(target).length, notes };

    const pressed = await press(target, "Keep my edits");
    const pushes = lastDocSocket().pushes().slice(before);

    expect({
      reloaded, pressed, question: hub().replica().question, pushes: pushes.map((p) => ({ updates: p.updates.length, text: pushed(p, "other\n") })), kept: notChosen(), banners: banners(target),
    }).toEqual({
      reloaded: { text: "hello!\n", shown: 1, notes: ["Reload of notes/a.md failed: down. The tab keeps the text it had."] },
      pressed: true,
      question: null,
      pushes: [{ updates: 1, text: "hello!\n" }],
      kept: ["other\n"],
      banners: [],
    });
  });

  test("Download saves the tab's own text", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();

    await press(target, "Download");

    expect(vi.mocked(downloadBytes).mock.calls.map(([bytes, name]) => [new TextDecoder().decode(bytes), name])).toEqual([["hello!\n", "a.md"]]);
  });

  test("ranks under a file gone from the server", async () => {
    const target = await pumpedTab();
    await askAfterLostAnswer();
    await proveGone(TAB, () => deliver({ type: "removed" }), settle);

    expect(shown(target)).toEqual([MISSING]);
  });
});

describe("a pumped tab whose file is gone", () => {
  withCopies();

  async function gone(text = "hello!\n"): Promise<HTMLElement> {
    const target = await pumpedTab();
    await edit(text);
    await proveGone(TAB, () => deliver({ type: "removed" }), settle);
    return target;
  }

  const taken = () => new ApiError(409, "exists");
  const lost = () => new UncertainOutcomeError("POST", "/api/fs", 10_000);
  const absent = () => new ApiError(404, "not found");
  const unreadable = () => new ApiError(500, "disk full");

  test.each([
    ["created and read back holding the tab's text", null, "hello!\n", "Saved a.md to notes/a.md."],
    ["created and read back holding other text", null, "other\n", `Saved to ${PATH}, and the file and this tab now hold different text. ${STILL}`],
    ["refused as taken (409) where no file is there now", taken, absent, `The server said ${PATH} was taken, but no file is there now. ${STILL}`],
    ["refused as taken (409) where the file holds the tab's text", taken, "hello!\n", `${PATH} already holds this tab's text. The tab now edits that file.`],
    ["refused as taken (409) where the file holds other text", taken, "other\n", `${PATH} already exists with other text. ${STILL}`],
    ["refused as taken (409) where the file cannot be read", taken, unreadable, `${PATH} already exists, but this tab could not load it: reading it failed (disk full). ${STILL}`],
    ["refused as too large (413)", () => new ApiError(413, "too large"), null, "Not saved: this text is too large for this server. Nothing was written."],
    ["whose answer was lost where no file is there", lost, absent, `The server did not answer, and ${PATH} is not there now. ${STILL}`],
    ["whose answer was lost where the file holds the tab's text", lost, "hello!\n", `The server did not answer, but ${PATH} holds this tab's text. The tab now edits that file.`],
    ["whose answer was lost where the file holds other text", lost, "other\n", `The server did not answer, and ${PATH} now holds other text. ${STILL}`],
    ["whose answer was lost where the file cannot be read", lost, unreadable, `The server did not answer, so this save may or may not have written ${PATH}. This tab could not load it: reading it failed (disk full). ${STILL}`],
    ["that failed", () => new ApiError(500, "disk full"), null, `Save to ${PATH} failed: disk full. ${STILL}`],
  ] as const)("Save here %s says so, after one create carrying the tab's text", async (_what, error, file, note) => {
    const target = await gone();
    const create = vi.spyOn(api, "create");
    if (error === null) create.mockResolvedValue(undefined);
    else create.mockRejectedValue(error());
    // What the path holds when the tab's reload reads it after the create: a text, or the error its read meets.
    const read = vi.spyOn(api, "readStream");
    if (typeof file === "function") read.mockRejectedValue(file());
    else read.mockResolvedValue(answer(PATH, file ?? ""));
    const write = vi.spyOn(api, "write");

    const pressed = await press(target, "Save here");
    await vi.advanceTimersByTimeAsync(10_000);
    await settle();

    expect({ pressed, note: notes.at(-1), creates: create.mock.calls, writes: write.mock.calls.length }).toEqual({
      pressed: true, note, creates: [[PATH, false, "hello!\n"]], writes: 0,
    });
  });

  test.each([
    ["refused as taken (409)", taken, `${PATH} already exists, but this tab could not load it: live editing cannot load this file. ${STILL}`],
    ["whose answer was lost", lost, `The server did not answer, so this save may or may not have written ${PATH}. This tab could not load it: live editing cannot load this file. ${STILL}`],
    ["that landed", null, `Saved to ${PATH}, but this tab could not load it again: live editing cannot load this file. ${STILL}`],
  ] as const)("Save here %s, where the file then at the path is not editable, says the tab could not load it and still shows the file gone", async (_what, error, note) => {
    const target = await gone();
    const create = vi.spyOn(api, "create");
    if (error === null) create.mockResolvedValue(undefined);
    else create.mockRejectedValue(error());
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "other\n", { max_editable_bytes: undefined }));

    const pressed = await press(target, "Save here");
    await vi.advanceTimersByTimeAsync(10_000);
    await settle();

    expect({ pressed, note: notes.at(-1), shown: shown(target), text: hub().text() }).toEqual({ pressed: true, note, shown: [MISSING], text: "hello!\n" });
  });

  test("Save here pressed again after a lost answer, which finds the file the first press made, never says nothing was written", async () => {
    const target = await gone();
    let landed = false;
    vi.spyOn(api, "create").mockImplementation(async () => {
      if (landed) throw new ApiError(409, "exists");
      landed = true;
      throw new UncertainOutcomeError("POST", "/api/fs", 10_000);
    });
    vi.spyOn(api, "readStream").mockRejectedValueOnce(new ApiError(503, "unavailable")).mockResolvedValue(answer(PATH, "hello!\n"));

    await press(target, "Save here");
    await vi.advanceTimersByTimeAsync(1_000);
    await settle();
    await press(target, "Save here");
    await vi.advanceTimersByTimeAsync(1_000);
    await settle();

    expect(notes).toEqual([
      `The server did not answer, so this save may or may not have written ${PATH}. This tab could not load it: reading it failed (unavailable). ${STILL}`,
      `${PATH} already holds this tab's text. The tab now edits that file.`,
    ]);
  });

  test("Save here while one runs shows it busy, and a second press, in the same turn or later, sends nothing and says nothing", async () => {
    const target = await gone();
    let finish = (): void => {};
    const create = vi.spyOn(api, "create").mockImplementation(() => new Promise<void>((resolve) => (finish = resolve)));
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n"));
    const button = () => [...target.querySelectorAll<HTMLButtonElement>(".recovery-banner button")].find((b) => b.textContent?.trim() === "Save here")!;

    // Two presses in one turn, before the page shows the first: the second meets the running save.
    button().click();
    button().click();
    await settle();
    const busy = { disabled: button().disabled, busy: button().getAttribute("aria-busy") };
    button().click();
    await settle();
    const whileOut = { creates: create.mock.calls.length, notes: [...notes] };
    finish();
    await settle();

    expect({ busy, whileOut, notes, after: button() === undefined || !button().disabled }).toEqual({
      busy: { disabled: true, busy: "true" },
      whileOut: { creates: 1, notes: [] },
      notes: ["Saved a.md to notes/a.md."],
      after: true,
    });
  });

  test("Save here whose create landed but whose tab a close then held says the file was saved and the tab keeps its text", async () => {
    const target = await gone();
    const create = vi.spyOn(api, "create").mockImplementation(async () => {
      // A close takes the tab while the create is out; the server creates the file.
      raiseCloseBarrier("closing", { kind: "targets", lifetimes: new Set([readTab(TAB)!.tabLifetimeId]), panes: new Set() });
    });
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n"));
    try {
      const pressed = await press(target, "Save here");
      await vi.advanceTimersByTimeAsync(1_000);
      await settle();

      expect({ pressed, note: notes.at(-1), creates: create.mock.calls, text: hub().text() }).toEqual({
        pressed: true,
        note: `Saved to ${PATH}, but this tab could not load it again: a close holds this tab's writes. ${STILL}`,
        creates: [[PATH, false, "hello!\n"]],
        text: "hello!\n",
      });
    } finally {
      lowerCloseBarrier("closing");
    }
  });

  test("Save here that the tab refuses says why and sends nothing", async () => {
    const target = await gone();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    raiseCloseBarrier("closing", { kind: "targets", lifetimes: new Set([readTab(TAB)!.tabLifetimeId]), panes: new Set() });
    try {
      const pressed = await press(target, "Save here");

      expect({ pressed, note: notes.at(-1), creates: create.mock.calls.length }).toEqual({
        pressed: true, note: "Not saved: a close holds this tab's writes. Nothing was written.", creates: 0,
      });
    } finally {
      lowerCloseBarrier("closing");
    }
  });

  test("a load that checks the saved file says so until the server's text matches", async () => {
    const target = await gone();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n"));

    const pressed = await press(target, "Save here");
    const checking = { verifying: replicaReading(TAB)?.verifying, banners: banners(target) };
    await deliver(hello(), snapshot("hello!\n", 1, "first", 0));

    expect({ pressed, checking, checked: { verifying: replicaReading(TAB)?.verifying, banners: banners(target) } }).toEqual({
      pressed: true,
      checking: { verifying: true, banners: [{ text: `Checking that the file on the server holds this tab's text. ${STILL}`, role: "alert", buttons: ["Download"] }] },
      checked: { verifying: false, banners: [] },
    });
  });

  test("Find seeds search with the tab's text, and opening a result leaves the tab and its text as they are", async () => {
    const target = await gone("a line long enough to look for\n");
    searchPanel.open = false;
    searchPanel.query = "";
    try {
      const pressed = await press(target, "Find");
      const search = { open: searchPanel.open, query: searchPanel.query };
      vi.spyOn(api, "readStream").mockResolvedValue(answer("notes/b.md", "b\n"));
      await openInActivePane("notes/b.md");
      await settle();

      expect({ pressed, search, open: readTab(TAB) !== undefined, missing: replicaReading(TAB)?.missing, text: hub().text() }).toEqual({
        pressed: true,
        search: { open: true, query: "a line long enough to look for" },
        open: true,
        missing: true,
        text: "a line long enough to look for\n",
      });
    } finally {
      searchPanel.open = false;
      searchPanel.query = "";
    }
  });

  /// The page's own missing-file state of the tab, as a root reconcile marks a pumped tab too.
  async function marked(target: HTMLElement) {
    readTab(TAB)!.fileMissing = { path: PATH, fragment: null };
    await settle();
    const panel = target.querySelector<HTMLElement>(".missing-file-state");
    return {
      lines: [...(panel?.querySelectorAll<HTMLElement>(".missing-suggest") ?? [])].map((d) => d.textContent?.trim()),
      actions: [...(panel?.querySelectorAll<HTMLButtonElement>(".missing-actions button") ?? [])],
    };
  }

  test("the page's own missing-file state of a saved tab whose pump has not seen the file go offers no re-open either", async () => {
    const target = await pumpedTab();
    const { lines, actions } = await marked(target);

    expect({ lines, actions: actions.map((b) => b.textContent?.trim()) }).toEqual({
      lines: ["This tab may hold the only copy of the file's text. Save here writes it to this path again."],
      actions: ["Save here", "Find", "Download", "Close"],
    });
  });

  test("the page's own missing-file state offers no re-open or held save, and its Download saves the tab's own text", async () => {
    const target = await gone();
    const { lines, actions } = await marked(target);
    actions.find((b) => b.textContent?.trim() === "Download")?.click();
    await settle();

    expect({
      lines,
      actions: actions.map((b) => b.textContent?.trim()),
      saved: vi.mocked(downloadBytes).mock.calls.map(([bytes, name]) => [new TextDecoder().decode(bytes), name]),
    }).toEqual({
      lines: ["The unsaved edits are still in this tab. Save here writes them to this path again."],
      actions: ["Save here", "Find", "Download", "Close"],
      saved: [["hello!\n", "a.md"]],
    });
  });

  test("the page's own missing-file state's Save here of a tab whose pump has not seen the file go creates the file with the tab's text", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n"));
    const write = vi.spyOn(api, "write").mockResolvedValue(undefined as never);
    const { actions } = await marked(target);
    const pumpSaw = replicaReading(TAB)?.missing;
    actions.find((b) => b.textContent?.trim() === "Save here")?.click();
    await settle();

    expect({ pumpSaw, creates: create.mock.calls, writes: write.mock.calls.length }).toEqual({ pumpSaw: false, creates: [[PATH, false, "hello!\n"]], writes: 0 });
  });

  test("the page's own missing-file state shows its Save here busy while one runs, and a second press sends nothing", async () => {
    const target = await gone();
    let finish = (): void => {};
    const create = vi.spyOn(api, "create").mockImplementation(() => new Promise<void>((resolve) => (finish = resolve)));
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n"));
    await marked(target);
    const button = () => [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")].find((b) => b.textContent?.trim() === "Save here")!;

    button().click();
    button().click();
    await settle();
    const busy = { disabled: button().disabled, busy: button().getAttribute("aria-busy") };
    button().click();
    await settle();
    const whileOut = { creates: create.mock.calls.length, notes: [...notes] };
    finish();
    await settle();

    expect({ busy, whileOut }).toEqual({ busy: { disabled: true, busy: "true" }, whileOut: { creates: 1, notes: [] } });
  });

  test("the page's own missing-file state's Save here creates the file with the tab's text and writes nothing over it", async () => {
    const target = await gone();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n"));
    const write = vi.spyOn(api, "write").mockResolvedValue(undefined as never);
    const { actions } = await marked(target);
    actions.find((b) => b.textContent?.trim() === "Save here")?.click();
    await settle();

    expect({ creates: create.mock.calls, writes: write.mock.calls.length }).toEqual({ creates: [[PATH, false, "hello!\n"]], writes: 0 });
  });
});

describe("a pumped tab that waits", () => {
  withCopies();
  const AWAITING = `Sending this tab's edits waits until another window of this browser lets go of them. ${STILL}`;
  const NO_ALLOCATOR = `Your newest edits are past the numbering limit, and this page could not start a new count to send them. ${STILL}`;

  test("on another window's hold of its earlier edits says so, and Keep my text as a copy keeps the text and loads the file again", async () => {
    stores.suspended = true;
    const target = await pumpedTab();
    await edit("hello!\n");
    const waiting = banners(target);
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello\n"));

    const pressed = await press(target, "Keep my text as a copy");

    expect({ waiting, pressed, note: notes.at(-1), kept: textCopies(), text: hub().text() }).toEqual({
      waiting: [{ text: AWAITING, role: "alert", buttons: ["Keep my text as a copy", "Download"] }],
      pressed: true,
      note: "Kept the text of a.md on this device. The tab loads the file from the server again.",
      kept: ["hello!\n"],
      text: "hello\n",
    });
  });

  test("for a name another window holds says so and offers Keep my text as a copy, never a send", async () => {
    const target = await pumpedTab();
    const allocator = hub().replica().clientId;
    stores.disowned.add(allocator);
    await edit("hello!\n");

    expect({ awaiting: replicaReading(TAB)?.awaitingOwner, banners: banners(target) }).toEqual({
      awaiting: allocator,
      banners: [{ text: AWAITING, role: "alert", buttons: ["Keep my text as a copy", "Download"] }],
    });
  });

  test("the wait banner stays the same when the copy reports the hold after the pump", async () => {
    const target = await pumpedTab();
    stores.disowned.add(hub().replica().clientId);
    await edit("hello!\n");
    const waiting = banners(target);
    expect(waiting).toEqual([{ text: AWAITING, role: "alert", buttons: ["Keep my text as a copy", "Download"] }]);
    stores.suspended = true;
    await edit("hello!!\n");
    expect(banners(target)).toEqual(waiting);
  });

  test("where no fresh count can be started says so and offers Keep my text as a copy", async () => {
    const target = await pumpedTab();
    exhaustNumbers();
    await edit("hello!\n");

    expect({ block: replicaReading(TAB)?.sizeBlocked, banners: banners(target) }).toEqual({
      block: "no-allocator",
      banners: [{ text: NO_ALLOCATOR, role: "alert", buttons: ["Keep my text as a copy", "Save a copy", "Download"] }],
    });
  });

  test("Keep my text as a copy that cannot keep the text says why, and the tab keeps it", async () => {
    const target = await pumpedTab();
    stores.disowned.add(hub().replica().clientId);
    await edit("hello!\n");
    const allow = refuseCopies();
    try {
      await press(target, "Keep my text as a copy");

      expect({ note: notes.at(-1), text: hub().text(), shown: shown(target) }).toEqual({
        note: `Recovery copy not kept: this device's storage is full. ${STILL}`,
        text: "hello!\n",
        shown: [AWAITING],
      });
    } finally {
      allow();
    }
  });
});

describe("Restore of an earlier release's entry in a pumped tab", () => {
  function plantLegacy(content: string): void {
    localStorage.setItem(bufferKey(PATH), JSON.stringify({ content, updatedAt: 1, path: PATH, sessionId: "earlier" }));
  }

  test("puts its text in the tab as one built update, counted as one edit of the person's", async () => {
    plantLegacy("restored\n");
    const target = await pumpedTab();
    const offered = shown(target).length;
    const edits = localEditRevision(readTab(TAB)!.tabLifetimeId);

    await click(target, RESTORE);

    expect({
      offered, text: hub().text(), built: queueOf(hub().replica()).map((u) => u.built), edits: localEditRevision(readTab(TAB)!.tabLifetimeId) - edits, banners: shown(target),
    }).toEqual({ offered: 1, text: "restored\n", built: [true], edits: 1, banners: [] });
  });

  // The entry is compared with the text the server holds for the tab, which moves with the pump and not with the tab's saved text: here the tab still holds an edit the server has not confirmed, so nothing has touched its saved text.
  test("is offered no more once another writer's change makes the server's text the entry's", async () => {
    plantLegacy("peer hello\n");
    const target = await pumpedTab({ live: false });
    expect(pumpFor(TAB), "the load bound a pump").toBeDefined();
    goLive();
    await settle();
    const offered = shown(target).length;
    await edit("hello\nmine\n");

    await deliver(peer(6, { from: 0, insert: "peer " }, 1));

    expect({ offered, text: hub().text(), saved: readTab(TAB)!.saved, status: replicaReading(TAB)?.status, banners: shown(target) })
      .toEqual({ offered: 1, text: "peer hello\nmine\n", saved: "hello\n", status: "unsaved", banners: [] });
  });

  test("that the tab cannot number now says why and keeps the offer", async () => {
    plantLegacy("restored\n");
    const target = await pumpedTab();
    exhaustNumbers();
    await settle();

    await click(target, RESTORE);

    expect({ text: hub().text(), banners: banners(target) }).toEqual({
      text: "hello\n",
      banners: [{ text: RESTORE_REFUSED, role: "alert", buttons: [RESTORE, "Discard recovery copy"] }],
    });
  });
});

describe("Restore of another load's copy in a pumped tab", () => {
  withCopies();
  let stopOffers: () => void = () => {};
  beforeEach(() => {
    stopOffers = installRecoveryOffers();
  });
  afterEach(() => stopOffers());

  /// A copy another page load left for PATH, unprotected.
  function plantLoose(id: string, text: string): void {
    const path = { root: "/w", draft: false, part: PATH };
    localStorage.setItem(copyKey(path, id, 1), encodeCopy({
      format: 2, kind: "text", ...path, id, history: `h-${id}`, gen: 1, preds: [], writtenAt: Date.now(),
      lock: false, lineage: [], unverifiedLost: [], text,
    }));
  }

  // The copy is compared with the text the server holds for the tab, and the offers are decided again when that text moves, though the tab still holds an edit the server has not confirmed and no field of the tab has changed.
  test("is offered no more once another writer's change makes the server's text the copy's", async () => {
    plantLoose("loose1", "peer hello\n");
    const target = await pumpedTab({ live: false });
    expect(pumpFor(TAB), "the load bound a pump").toBeDefined();
    goLive();
    await settle();
    const offered = shown(target).length;
    await edit("hello\nmine\n");

    await deliver(peer(6, { from: 0, insert: "peer " }, 1));

    expect({ offered, text: hub().text(), saved: readTab(TAB)!.saved, status: replicaReading(TAB)?.status, banners: shown(target) })
      .toEqual({ offered: 1, text: "peer hello\nmine\n", saved: "hello\n", status: "unsaved", banners: [] });
  });

  test("puts its text in the tab as one built update, counted as one edit of the person's", async () => {
    plantLoose("loose1", "restored\n");
    const target = await pumpedTab();
    const offered = shown(target).length;
    const edits = localEditRevision(readTab(TAB)!.tabLifetimeId);

    const pressed = await press(target, RESTORE);

    expect({
      offered, pressed, text: hub().text(), built: queueOf(hub().replica()).map((u) => u.built), edits: localEditRevision(readTab(TAB)!.tabLifetimeId) - edits,
    }).toEqual({ offered: 1, pressed: true, text: "restored\n", built: [true], edits: 1 });
  });
});
