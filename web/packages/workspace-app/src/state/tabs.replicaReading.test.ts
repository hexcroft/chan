// @vitest-environment jsdom
//
// What a pumped tab reads under each word of the server, with no live-sync key stored, through every reader at once: its pump's status, `isDirty`, `holdsUnsavedText`, the dirty mark the pane query reports and the close's risks and copy need. Saved means nothing outstanding and no failure: an echo with its answer, a clean flush and a socket lost over settled text read saved, and so does a Save whose final flush found newer work on the server with no error. A record failure holds through a peer's change, a retry and a lost socket; a flush error holds until a clean flush; work with neither transport up reads offline and a close asks; a recovery copy that cannot be stored changes no reading and one that can be stored confirms nothing; an edit made while a Save is out keeps the tab unsaved past that Save's answer. Through the real tab, registry, recovery and sync modules in a page with Web Locks, with the document socket a fake behind the transport's factory and the sync route a stub of `api.docSync`.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
// The close controller, which the app's store loads at startup: a close finds it loaded, as it does in the app.
import "./closePreflight.svelte";
import { echo, flushFrame, hello, peer, pushFailed, pushOk, resume } from "../__tests__/replicaPump";
import { blank, docSockets, installDocSockets, L1, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api, sessionWindowId } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { readClose, riskReasons } from "./closeState.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { replicaSaveOutcome } from "./docSyncReplica.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { RECOVERY_PREFIX } from "./recoveryCodec";
import { copyStatus, installRecoveryCopies, storeCopyNow } from "./recoveryCopies.svelte";
import { PUSH_RETRY_MIN_MS, type SyncBody, type SyncReply } from "./replica/pump";
import type { PushFrame } from "./replica/wire";
import { onWatchEvent } from "./store.svelte";
import { pumpBindingOf, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, closeTab, holdsUnsavedText, isDirty, saveTab, setTabContentByPerson } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const PANE = "pane-test";
const DISK = "hello\n";

let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  setNotifyHandler(() => {});
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecoveryCopies();
  resetLayout([blank(TAB)]);
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  flushSync();
  await turns();
}

function tab() {
  return readTab(TAB)!;
}

/// The pane query's dirty mark for the tab, as the window answers a `cs pane` query.
async function paneDirty(): Promise<boolean | null> {
  const reply = vi.spyOn(api, "windowReply").mockResolvedValue(undefined);
  reply.mockClear();
  onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "pane_query", request_id: "request" });
  await turns();
  const payload = reply.mock.calls[0]?.[0].payload as { panes: { sides: { a: { tabs: { id: string; dirty?: boolean }[] } } }[] } | undefined;
  return payload?.panes[0]?.sides.a.tabs.find((x) => x.id === TAB)?.dirty ?? null;
}

interface Reading {
  status: string | null;
  dirty: boolean;
  unsaved: boolean;
  pane: boolean | null;
  risks: string[];
  needsCopy: boolean | null;
}

/// What every reader says of the tab now.
async function read(): Promise<Reading> {
  await settle();
  const t = tab();
  return {
    status: replicaReading(TAB)?.status ?? null,
    dirty: isDirty(t),
    unsaved: holdsUnsavedText(t),
    pane: await paneDirty(),
    risks: [...riskReasons(t)],
    needsCopy: readClose({ kind: "page" }).tabs.find((x) => x.tabId === TAB)?.needsCopy ?? null,
  };
}

/// A reading of settled text.
const SAVED: Reading = { status: "saved", dirty: false, unsaved: false, pane: false, risks: [], needsCopy: false };

/// A reading of work outstanding, with `risks` and `status`.
function outstanding(risks: string[], status = "unsaved"): Reading {
  return { status, dirty: true, unsaved: true, pane: true, risks, needsCopy: true };
}

/// The tab loaded with DISK and its socket answered at the load's base: live and settled. Each step is one a page without a pump goes through without failing, so what such a page reads is told by the expectations alone.
async function live(): Promise<boolean> {
  await load(TAB, DISK);
  await settle();
  docSockets.at(-1)?.deliver(hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false));
  await settle();
  return pumpBindingOf(tab()) !== null;
}

async function edit(text: string): Promise<void> {
  setTabContentByPerson(tab(), text);
  await settle();
}

/// The newest socket's last push, or null where none went out.
function lastPush(): PushFrame | null {
  return docSockets.at(-1)?.pushes().at(-1) ?? null;
}

/// The socket drops with no close frame, as a lost connection does.
async function drop(): Promise<void> {
  docSockets.at(-1)?.onclose?.({ code: 1006 });
  await settle();
}

/// Asks to close the tab and cancels the question if one is asked: whether one was, and the close then ended.
async function closeAsks(): Promise<boolean> {
  let ended = false;
  void closeTab(PANE, TAB).then(() => (ended = true), () => (ended = true));
  for (let i = 0; i < 40 && !confirmState.open; i += 1) await vi.advanceTimersByTimeAsync(100);
  const asked = confirmState.open;
  if (asked) resolveConfirm(false);
  for (let i = 0; i < 20 && !ended; i += 1) await vi.advanceTimersByTimeAsync(100);
  await settle();
  return asked && ended;
}

describe("a pumped tab's reading, by the server's word", () => {
  test("an edit reads unsaved while it is out, and saved once its echo and answer come", async () => {
    const pumped = await live();
    await edit("hello!\n");
    const out = await read();
    const p = lastPush();
    if (p !== null) docSockets.at(-1)?.deliver(echo(p), pushOk(p.version + p.updates.length, p.epoch));

    expect({ pumped, out, landed: await read() }).toEqual({ pumped: true, out: outstanding(["replica-queued"]), landed: SAVED });
  });

  test("a push the server could not record reads unsaved with its failure, which a peer's change, a retry and a lost socket all leave in place", async () => {
    const pumped = await live();
    await edit("hello!\n");
    docSockets.at(-1)?.deliver(pushFailed(1, "quota"));
    const failed = { ...(await read()), failure: replicaReading(TAB)?.recordFailure ?? null };
    docSockets.at(-1)?.deliver(peer(6, { from: 0, insert: "p" }, 1));
    const afterPeer = { ...(await read()), failure: replicaReading(TAB)?.recordFailure ?? null };
    const pushed = docSockets.at(-1)?.pushes().length ?? 0;
    await vi.advanceTimersByTimeAsync(PUSH_RETRY_MIN_MS);
    const retried = (docSockets.at(-1)?.pushes().length ?? 0) - pushed;
    const afterRetry = { ...(await read()), failure: replicaReading(TAB)?.recordFailure ?? null };
    await drop();
    const afterDrop = { ...(await read()), failure: replicaReading(TAB)?.recordFailure ?? null };

    const recordFailed = outstanding(["replica-queued", "replica-record-failure"]);
    expect({ pumped, failed, afterPeer, retried, afterRetry, afterDrop }).toEqual({
      pumped: true,
      failed: { ...recordFailed, failure: "quota" },
      afterPeer: { ...recordFailed, failure: "quota" },
      retried: 1,
      afterRetry: { ...recordFailed, failure: "quota" },
      afterDrop: { ...outstanding(["replica-queued", "replica-record-failure"], "offline"), failure: "quota" },
    });
  });

  test("a disk write the server failed reads unsaved with that failure, and a clean flush reads saved again", async () => {
    const pumped = await live();
    docSockets.at(-1)?.deliver(flushFrame(true, "EIO"));
    const failed = await read();
    docSockets.at(-1)?.deliver(flushFrame(false));

    expect({ pumped, failed, clean: await read() }).toEqual({ pumped: true, failed: outstanding(["replica-flush-error"]), clean: SAVED });
  });

  test("a Save whose final flush finds newer work with no error reads saved, and answers that the write to disk is not proved", async () => {
    const pumped = await live();
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    vi.spyOn(api, "docSync").mockResolvedValue({
      status: 200, body: { frames: [hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false), flushFrame(true)] },
    });

    await saveTab(tab());

    expect({ pumped, reading: await read(), outcome: replicaSaveOutcome(tab())?.result ?? null, writes: write.mock.calls.length }).toEqual({
      pumped: true, reading: SAVED, outcome: "unproved-concurrent-activity", writes: 0,
    });
  });

  test("a lost socket over settled text reads saved", async () => {
    const pumped = await live();
    await drop();

    expect({ pumped, reading: await read() }).toEqual({ pumped: true, reading: SAVED });
  });

  test("work with neither transport up reads offline, dirty to the pane query, and a close asks", async () => {
    const pumped = await live();
    await edit("hello!\n");
    await drop();
    const reading = await read();

    expect({ pumped, reading, asked: await closeAsks(), open: readTab(TAB) !== undefined }).toEqual({
      pumped: true, reading: outstanding(["replica-queued"], "offline"), asked: true, open: true,
    });
  });

  test("a recovery copy storage refuses changes no reading, also offline, and one it takes confirms nothing", async () => {
    const pumped = await live();
    const setItem = Storage.prototype.setItem;
    const refuse = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key.startsWith(RECOVERY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
      return setItem.call(this, key, value);
    });
    await edit("hello!\n");
    const lifetime = tab().tabLifetimeId;
    /// A store of the copy now, then what every reader and the copy's status say.
    const storeAndRead = async () => {
      const stored = storeCopyNow(lifetime).stored;
      return { stored, copy: copyStatus(lifetime).failure, reading: await read() };
    };
    const refused = await storeAndRead();
    await drop();
    const offline = await storeAndRead();
    refuse.mockRestore();
    const stored = await storeAndRead();

    expect({ pumped, refused, offline, stored }).toEqual({
      pumped: true,
      refused: { reading: outstanding(["replica-queued"]), copy: "quota", stored: false },
      offline: { reading: outstanding(["replica-queued"], "offline"), copy: "quota", stored: false },
      stored: { stored: true, copy: null, reading: outstanding(["replica-queued"], "offline") },
    });
  });

  test("an edit made while a Save is out reads unsaved past that Save's answer", async () => {
    const pumped = await live();
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    let answer: (reply: SyncReply) => void = () => {};
    const sync = vi.spyOn(api, "docSync").mockImplementation(() => new Promise((resolve) => (answer = resolve)));
    const saving = saveTab(tab());
    await settle();
    const asked = sync.mock.calls.length;
    await edit("hello again\n");
    const body = sync.mock.calls[0]?.[0] as SyncBody | undefined;
    answer({ status: 200, body: { frames: [hello(), resume(body?.version ?? 1, L1), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)] } });
    await saving;
    const reading = await read();

    expect({ pumped, asked, reading, outcome: replicaSaveOutcome(tab())?.result ?? null, text: tab().content, writes: write.mock.calls.length }).toEqual({
      pumped: true, asked: 1, reading: outstanding(["replica-queued"]), outcome: "unsettled", text: "hello again\n", writes: 0,
    });
  });
});
