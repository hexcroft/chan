// @vitest-environment jsdom
//
// Save here of a pumped tab whose file the server removed, through the real tab, registry and sync modules in a page with Web Locks. Every run the tab holds is proved spent and its copy stored before one exclusive create carrying all of T goes out; nothing is ever written over the files route. On 201 the file is read back, and the tab reloads with its text kept under a fresh allocator and a load reserved to verify the file: its first attach answer must hold T, and any other answer asks with T kept, even where T is empty or nothing was queued. A refused or unknown create keeps the tab, its hub and its text as they were.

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
import { hello, L2, peerEntry, resume, snapshot } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, lastDocSocket, load, PATH, turns, type DocSocket } from "../__tests__/replicaSync";
import { storedCopies } from "../__tests__/recoveryStorage";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { RECOVERY_PREFIX, SPENT_PREFIX } from "./recoveryCodec";
import { copyFieldsOf, copyStatus, installRecoveryCopies } from "./recoveryCopies.svelte";
import type { Mirror } from "./replica/mirror";
import { hubFor, replicaReadingOf, replicaRisks, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, saveMissingReplicaHere, setTabContentByPerson, shownReplicaQuestion } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";

let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecoveryCopies();
  resetLayout([blank(TAB)]);
});

afterEach(async () => {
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

function lifetime(): string {
  return readTab(TAB)!.tabLifetimeId;
}

/// The tab live over "hello\n", edited to `text` with the push unanswered, then told its file is gone. The hub and its allocator.
async function missing(text = "hello!\n"): Promise<{ hub: Mirror; client: string }> {
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await settle();
  lastDocSocket().deliver({ type: "removed" });
  await settle();
  expect(replicaReadingOf(readTab(TAB)!)?.missing).toBe(true);
  const hub = hubFor(TAB)!;
  return { hub, client: hub.replica().clientId };
}

/// The file the create made, as the read back and the reload read it: `text` at version 1 of a new object.
function fileHolds(text: string): void {
  vi.spyOn(api, "read").mockResolvedValue(answer(PATH, text, { authority_epoch: L2 }));
  vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, text, { authority_epoch: L2 }));
}

/// Save here, then the reload's sweep and the new pump's dial.
async function saveHere(): Promise<Awaited<ReturnType<typeof saveMissingReplicaHere>>> {
  const result = saveMissingReplicaHere(TAB);
  await settle();
  const end = await result;
  await settle();
  return end;
}

function dialed(since: number): DocSocket[] {
  return docSockets.slice(since);
}

describe("Save here of a gone file", () => {
  test("proves the tab's run spent and its copy stored, then creates the file once with all of T and writes nothing else", async () => {
    const { client } = await missing();
    const order: string[] = [];
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key === SPENT_PREFIX + client) order.push(`spent ${(JSON.parse(value) as { upTo: number }).upTo}`);
      return setItem.call(this, key, value);
    });
    const create = vi.spyOn(api, "create").mockImplementation(async () => {
      order.push(`create, copy stored: ${copyStatus(lifetime()).stored}`);
    });
    const write = vi.spyOn(api, "write");
    fileHolds("hello!\n");

    const result = await saveHere();

    expect({ result, order, creates: create.mock.calls, writes: write.mock.calls.length }).toEqual({
      result: { kind: "verified" },
      order: ["spent 1", "create, copy stored: true"],
      creates: [[PATH, false, "hello!\n"]],
      writes: 0,
    });
  });

  test("read back holding T, reloads under a fresh allocator and stands once the first attach answer holds T", async () => {
    const { hub, client } = await missing();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    fileHolds("hello!\n");
    const since = docSockets.length;

    const result = await saveHere();
    const fresh = hubFor(TAB)!.replica().clientId;
    const verifying = replicaReadingOf(readTab(TAB)!)?.verifying;
    const socket = dialed(since).at(-1)!;
    socket.deliver(hello(), resume(1, L2));
    await settle();
    const reading = replicaReadingOf(readTab(TAB)!);

    expect({
      result,
      sameHub: hubFor(TAB) === hub,
      fresh: fresh !== client && copyFieldsOf(lifetime()).copyId === fresh,
      attachedAs: socket.param("client") === fresh,
      verifying,
      after: { verifying: reading?.verifying, status: reading?.status, missing: reading?.missing, text: hubFor(TAB)!.text() },
      question: shownReplicaQuestion(TAB),
    }).toEqual({
      result: { kind: "verified" },
      sameHub: true,
      fresh: true,
      attachedAs: true,
      verifying: true,
      after: { verifying: false, status: "saved", missing: false, text: "hello!\n" },
      question: null,
    });
  });

  test.each([
    ["a snapshot of other text", "hello!\n", [hello(), snapshot("other\n", 2, "first", 0, {}, L2)]],
    ["a snapshot of other text over an empty T", "", [hello(), snapshot("x", 2, "first", 0, {}, L2)]],
  ] as const)("read back holding T, asks with T kept where the first attach answers %s", async (_what, text, frames) => {
    await missing(text);
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    fileHolds(text);
    const since = docSockets.length;

    const result = await saveHere();
    dialed(since).at(-1)!.deliver(...frames);
    await settle();
    const shown = shownReplicaQuestion(TAB);

    expect({ result, why: shown?.question.why, text: hubFor(TAB)!.text(), theirs: shown?.question.theirs.text.toString() })
      .toEqual({ result: { kind: "verified" }, why: "no-base", text, theirs: (frames[1] as { doc: string }).doc });
  });

  test("read back holding T, a first attach that resumes with a peer's edit leaves T and asks over the snapshot it asks for", async () => {
    await missing();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    fileHolds("hello!\n");
    const since = docSockets.length;

    await saveHere();
    dialed(since).at(-1)!.deliver(hello(), resume(1, L2, [peerEntry(7, { from: 0, insert: "x" })]));
    await settle();
    const kept = hubFor(TAB)!.text();
    for (let spent = 0; dialed(since).length < 2 && spent < 30_000; spent += 50) await vi.advanceTimersByTimeAsync(50);
    const again = dialed(since).at(-1)!;
    again.deliver(hello(), snapshot("xhello!\n", 2, "gap", 1, {}, L2));
    await settle();

    expect({ kept, snapshot: again.param("snapshot"), why: shownReplicaQuestion(TAB)?.question.why, text: hubFor(TAB)!.text() })
      .toEqual({ kept: "hello!\n", snapshot: "1", why: "no-base", text: "hello!\n" });
  });

  test("read back with other text, reloads keeping T over no server base and asks at the first attach", async () => {
    await missing();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    fileHolds("other\n");
    const since = docSockets.length;

    const result = await saveHere();
    const socket = dialed(since).at(-1)!;
    const named = socket.param("version");
    const kept = { text: hubFor(TAB)!.text(), risks: replicaRisks(readTab(TAB)!)?.length, copies: storedCopies(PATH).filter((c) => c.lock).map((c) => c.text) };
    socket.deliver(hello(), snapshot("other\n", 1, "first", 0, {}, L2));
    await settle();
    const shown = shownReplicaQuestion(TAB);

    expect({ result, named, kept, why: shown?.question.why, theirs: shown?.question.theirs.text.toString(), text: hubFor(TAB)!.text() })
      .toEqual({ result: { kind: "asked" }, named: null, kept: { text: "hello!\n", risks: 1, copies: ["hello!\n"] }, why: "no-base", theirs: "other\n", text: "hello!\n" });
  });

  test("read back holding T, keeps what the person typed while the tab reloaded and asks at the first attach", async () => {
    await missing();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    fileHolds("hello!\n");
    let finish = (): void => {};
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise((resolve) => (finish = () => resolve(answer(PATH, "hello!\n", { authority_epoch: L2 })))));
    const since = docSockets.length;

    const result = saveMissingReplicaHere(TAB);
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, "hello!!\n")).toBe("applied");
    finish();
    await settle();
    const end = await result;
    await settle();
    const socket = dialed(since).at(-1);
    const named = socket === undefined ? "no attach" : socket.param("version");
    socket?.deliver(hello(), snapshot("hello!\n", 1, "first", 0, {}, L2));
    await settle();
    const shown = shownReplicaQuestion(TAB);

    expect({ end, named, text: hubFor(TAB)!.text(), why: shown?.question.why, theirs: shown?.question.theirs.text.toString() })
      .toEqual({ end: { kind: "asked" }, named: null, text: "hello!!\n", why: "no-base", theirs: "hello!\n" });
  });

  test.each([
    ["a name taken", new ApiError(409, "exists"), { kind: "exists" }],
    ["a text too large", new ApiError(413, "too large"), { kind: "too-large" }],
    ["a lost answer", new UncertainOutcomeError("POST", "/api/fs", 10_000), { kind: "uncertain" }],
    ["an I/O failure", new ApiError(500, "disk full"), { kind: "failed", reason: "disk full" }],
  ] as const)("%s keeps the tab, its hub and T, and nothing is tried again or written another way", async (_what, error, expected) => {
    const { hub, client } = await missing();
    const create = vi.spyOn(api, "create").mockRejectedValue(error);
    const write = vi.spyOn(api, "write");
    const read = vi.spyOn(api, "read");

    const result = await saveHere();
    await vi.advanceTimersByTimeAsync(5_000);

    expect({
      result,
      creates: create.mock.calls.length,
      writes: write.mock.calls.length,
      reads: read.mock.calls.length,
      hub: hubFor(TAB) === hub && hub.replica().clientId === client,
      text: hubFor(TAB)!.text(),
      missing: replicaReadingOf(readTab(TAB)!)?.missing,
      stored: copyStatus(lifetime()).stored,
    }).toEqual({ result: expected, creates: 1, writes: 0, reads: 0, hub: true, text: "hello!\n", missing: true, stored: true });
  });

  test("of a tab whose file is there sends nothing", async () => {
    await load(TAB, "hello\n");
    await settle();
    goLive();
    await settle();
    const create = vi.spyOn(api, "create");

    expect({ result: await saveMissingReplicaHere(TAB), creates: create.mock.calls.length })
      .toEqual({ result: { kind: "refused", why: "not-missing" }, creates: 0 });
  });

  test("where the tab's run cannot be proved spent sends nothing", async () => {
    await missing();
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key.startsWith(SPENT_PREFIX)) throw new DOMException("full", "QuotaExceededError");
      return setItem.call(this, key, value);
    });
    const create = vi.spyOn(api, "create");

    expect({ result: await saveMissingReplicaHere(TAB), creates: create.mock.calls.length, text: hubFor(TAB)!.text() })
      .toEqual({ result: { kind: "refused", why: "unproved" }, creates: 0, text: "hello!\n" });
  });

  test("where its copy cannot be stored now sends nothing", async () => {
    await missing();
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key.startsWith(RECOVERY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
      return setItem.call(this, key, value);
    });
    // Typed after the file went: text the stored copy does not hold.
    expect(setTabContentByPerson(readTab(TAB)!, "hello!!\n")).toBe("applied");
    await settle();
    const create = vi.spyOn(api, "create");

    expect({ result: await saveMissingReplicaHere(TAB), creates: create.mock.calls.length, text: hubFor(TAB)!.text() })
      .toEqual({ result: { kind: "refused", why: "not-stored" }, creates: 0, text: "hello!!\n" });
  });
});
