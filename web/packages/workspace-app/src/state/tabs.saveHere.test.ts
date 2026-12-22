// @vitest-environment jsdom
//
// Save here of a pumped tab whose file the server removed, through the real tab, registry and sync modules in a page with Web Locks. Every run the tab holds is proved spent and its copy stored before one exclusive create carrying all of T goes out; nothing is ever written over the files route. On 201 the file is read back, and the tab reloads with its text kept under a fresh allocator and a load reserved to verify the file: what that reload's own read found decides the outcome, its first attach answer must hold T, and any other answer asks with T kept, even where T is empty or nothing was queued. A create refused because the name is taken, or whose answer was lost, reads the path once: no file there keeps the tab missing with T and its copy, and a file there is verified as a created one is. Any other refusal keeps the tab, its hub and its text as they were, with nothing read.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { ChangeSet } from "@codemirror/state";
import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { hello, L1, L2, peerEntry, resume, snapshot } from "../__tests__/replicaPump";
import { answer, blank, CAP, docSockets, goLive, installDocSockets, lastDocSocket, load, PATH, turns, type DocSocket } from "../__tests__/replicaSync";
import { storedCopies } from "../__tests__/recoveryStorage";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { copyKey, encodeCopy, RECOVERY_PREFIX, SPENT_PREFIX } from "./recoveryCodec";
import { copyFieldsOf, copyStatus, installRecoveryCopies } from "./recoveryCopies.svelte";
import { installRecoveryOffers } from "./recoveryOffers.svelte";
import type { Mirror } from "./replica/mirror";
import { applyLocalTransaction, loadReplica, queueOf, serializeForRecovery } from "./replica/replica";
import { hubFor, replicaReadingOf, replicaRisks, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  ownMoveIsOut,
  registerPendingEditFlush,
  rekeyTabsForRename,
  reloadTabFromDisk,
  saveMissingReplicaHere,
  setTabContentByPerson,
  shownReplicaQuestion,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";

let stop: () => void = () => {};
const stops: Array<() => void> = [];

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
  for (const s of stops.splice(0)) s();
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

/// The texts of the protected copies storage holds for the path.
function protectedTexts(): string[] {
  return storedCopies(PATH).filter((c) => c.lock).map((c) => c.text);
}

/// The texts of the copies storage holds of a question's side an answer did not keep.
function notChosen(): string[] {
  return storedCopies(PATH).filter((c) => c.kind === "not-chosen").map((c) => c.text);
}

/// Storage refuses, as a full device does, every write whose key or value `refuse` picks.
function refuseWrites(refuse: (key: string, value: string) => boolean): void {
  const setItem = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (refuse(key, value)) throw new DOMException("full", "QuotaExceededError");
    return setItem.call(this, key, value);
  });
}

describe("Save here of a gone file", () => {
  test("proves the tab's run spent and its copy stored, then creates the file once with all of T and writes nothing else", async () => {
    const { client } = await missing();
    // Typed after the file went: no copy holds it until Save here stores one.
    expect(setTabContentByPerson(readTab(TAB)!, "hello!!\n")).toBe("applied");
    await settle();
    const before = copyStatus(lifetime()).stored;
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
    fileHolds("hello!!\n");

    const result = await saveHere();

    expect({ before, result, order, creates: create.mock.calls, writes: write.mock.calls.length }).toEqual({
      before: false,
      result: { kind: "verified" },
      order: ["spent 2", "create, copy stored: true"],
      creates: [[PATH, false, "hello!!\n"]],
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

  test("read back with other text, keeps the stored copy of T where storage refuses the copy under the new allocator", async () => {
    await missing();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "other\n", { authority_epoch: L2 }));
    let full = false;
    refuseWrites((key) => full && key.startsWith(RECOVERY_PREFIX));
    vi.spyOn(api, "readStream").mockImplementation(async () => {
      // Storage fills as the reload reads.
      full = true;
      return answer(PATH, "other\n", { authority_epoch: L2 });
    });
    const before = protectedTexts();

    const result = await saveHere();

    expect({ before, result, text: hubFor(TAB)!.text(), copies: protectedTexts() })
      .toEqual({ before: ["hello!\n"], result: { kind: "asked" }, text: "hello!\n", copies: ["hello!\n"] });
    // Once storage takes writes again, the copy under the new allocator replaces it.
    full = false;
    for (let i = 0; i < 70; i += 1) await vi.advanceTimersByTimeAsync(1_000);
    await settle();
    const fresh = hubFor(TAB)!.replica().clientId;

    expect(storedCopies(PATH).map((c) => ({ underFresh: c.id === fresh, lock: c.lock, text: c.text })))
      .toEqual([{ underFresh: true, lock: true, text: "hello!\n" }]);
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

  test("whose reload read other text than the read back found asks, by what the reload read", async () => {
    await missing();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "hello!\n", { authority_epoch: L2 }));
    // The file changed between the read back and the reload's own read.
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "other\n", { authority_epoch: L2 }));
    const since = docSockets.length;

    const result = await saveHere();
    const socket = dialed(since).at(-1)!;
    const named = socket.param("version");
    socket.deliver(hello(), snapshot("other\n", 1, "first", 0, {}, L2));
    await settle();
    const shown = shownReplicaQuestion(TAB);

    expect({ result, named, why: shown?.question.why, theirs: shown?.question.theirs.text.toString(), text: hubFor(TAB)!.text(), copies: protectedTexts() })
      .toEqual({ result: { kind: "asked" }, named: null, why: "no-base", theirs: "other\n", text: "hello!\n", copies: ["hello!\n"] });
  });

  test("whose reload read T where the read back found other text stands as verified, by what the reload read", async () => {
    await missing();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "other\n", { authority_epoch: L2 }));
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n", { authority_epoch: L2 }));

    const result = await saveHere();

    expect({ result, verifying: replicaReadingOf(readTab(TAB)!)?.verifying, text: hubFor(TAB)!.text() })
      .toEqual({ result: { kind: "verified" }, verifying: true, text: "hello!\n" });
  });

  test.each([
    ["a text too large", new ApiError(413, "too large"), { kind: "too-large" }],
    ["an I/O failure", new ApiError(500, "disk full"), { kind: "failed", reason: "disk full" }],
  ] as const)("%s keeps the tab, its hub and T, reads nothing, and nothing is tried again or written another way", async (_what, error, expected) => {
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

  test("whose create landed but whose file could not be read back says the file was created, and keeps the tab, its hub, T and its copy", async () => {
    const { hub, client } = await missing();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(500, "disk full"));
    const write = vi.spyOn(api, "write");

    const result = await saveHere();

    expect({
      result,
      creates: create.mock.calls.length,
      writes: write.mock.calls.length,
      hub: hubFor(TAB) === hub && hub.replica().clientId === client,
      text: hubFor(TAB)!.text(),
      missing: replicaReadingOf(readTab(TAB)!)?.missing,
      copies: protectedTexts(),
    }).toEqual({
      result: { kind: "not-loaded", reason: "reading it failed (disk full)" }, creates: 1, writes: 0, hub: true, text: "hello!\n", missing: true, copies: ["hello!\n"],
    });
  });

  test("while a create of the tab is out, a second sends nothing", async () => {
    await missing();
    const out: Array<() => void> = [];
    const create = vi.spyOn(api, "create").mockImplementation(() => new Promise<void>((resolve) => void out.push(resolve)));
    fileHolds("hello!\n");

    const first = saveMissingReplicaHere(TAB);
    await settle();
    const second = saveMissingReplicaHere(TAB);
    await settle();
    const creates = create.mock.calls.length;
    for (const resolve of out) resolve();
    await settle();

    expect({ creates, second: await second, first: await first }).toEqual({ creates: 1, second: { kind: "refused", why: "busy" }, first: { kind: "verified" } });
  });

  test("over input the editor has not read sends nothing and proves nothing spent", async () => {
    const { client } = await missing();
    stops.push(registerPendingEditFlush(TAB, { send: () => {}, hold: () => false, pending: () => true }));
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);

    expect({ result: await saveMissingReplicaHere(TAB), creates: create.mock.calls.length, spent: localStorage.getItem(SPENT_PREFIX + client) })
      .toEqual({ result: { kind: "refused", why: "input" }, creates: 0, spent: null });
  });

  test("while a close holds the tab's writes sends nothing and proves nothing spent", async () => {
    const { client } = await missing();
    raiseCloseBarrier("closing", { kind: "targets", lifetimes: new Set([lifetime()]), panes: new Set() });
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    try {
      expect({ result: await saveMissingReplicaHere(TAB), creates: create.mock.calls.length, spent: localStorage.getItem(SPENT_PREFIX + client) })
        .toEqual({ result: { kind: "refused", why: "held" }, creates: 0, spent: null });
    } finally {
      lowerCloseBarrier("closing");
    }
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

describe("Save here of a gone file whose tab asks which text to keep", () => {
  /// The tab's edit to "hello!\n" went out and its answer was lost with the socket; at the redial the server holds "theirs\n" and cannot say what landed, so the tab asks; then the file goes. The hub.
  async function askingThenGone(): Promise<Mirror> {
    await load(TAB, "hello\n");
    await settle();
    goLive();
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await settle();
    const before = docSockets.length;
    lastDocSocket().onclose?.({ code: 1006 });
    await settle();
    for (let spent = 0; docSockets.length === before && spent < 30_000; spent += 50) await vi.advanceTimersByTimeAsync(50);
    lastDocSocket().deliver(hello(), snapshot("theirs\n", 2, "gap", "unknown"));
    await settle();
    lastDocSocket().deliver({ type: "removed" });
    await settle();
    const hub = hubFor(TAB)!;
    expect({ missing: replicaReadingOf(readTab(TAB)!)?.missing, asking: hub.replica().question?.theirs.text.toString() }).toEqual({ missing: true, asking: "theirs\n" });
    return hub;
  }

  test("keeps the other side on this device before the create, as the text not chosen", async () => {
    await askingThenGone();
    const atCreate: string[][] = [];
    vi.spyOn(api, "create").mockImplementation(async () => void atCreate.push(notChosen()));
    fileHolds("hello!\n");

    const result = await saveHere();

    expect({ result, atCreate, question: shownReplicaQuestion(TAB), text: hubFor(TAB)!.text(), kept: notChosen() })
      .toEqual({ result: { kind: "verified" }, atCreate: [["theirs\n"]], question: null, text: "hello!\n", kept: ["theirs\n"] });
  });

  test("where the other side cannot be kept on this device sends nothing, and the question stays", async () => {
    const hub = await askingThenGone();
    const question = hub.replica().question;
    refuseWrites((key, value) => key.startsWith(RECOVERY_PREFIX) && value.includes('"not-chosen"'));
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);

    expect({ result: await saveMissingReplicaHere(TAB), creates: create.mock.calls.length, same: hub.replica().question === question, text: hub.text() })
      .toEqual({ result: { kind: "refused", why: "other-not-stored" }, creates: 0, same: true, text: "hello!\n" });
  });

  test("whose create is refused keeps no copy of the other side, which the question still holds", async () => {
    const hub = await askingThenGone();
    const question = hub.replica().question;
    vi.spyOn(api, "create").mockRejectedValue(new ApiError(409, "exists"));
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));

    expect({ result: await saveHere(), same: hub.replica().question === question, kept: notChosen() })
      .toEqual({ result: { kind: "exists", probe: { found: "absent" } }, same: true, kept: [] });
  });

  test("whose create is refused but finds T at the path keeps the other side, which the reload dropped with the question", async () => {
    await askingThenGone();
    vi.spyOn(api, "create").mockRejectedValue(new ApiError(409, "exists"));
    fileHolds("hello!\n");

    expect({ result: await saveHere(), question: shownReplicaQuestion(TAB), kept: notChosen() })
      .toEqual({ result: { kind: "exists", probe: { found: "verified" } }, question: null, kept: ["theirs\n"] });
  });
});

describe.each([
  ["is refused because the name is taken", () => new ApiError(409, "exists"), "exists"],
  ["loses its answer", () => new UncertainOutcomeError("POST", "/api/fs", 10_000), "uncertain"],
] as const)("Save here of a gone file whose create %s", (_what, error, kind) => {
  test("reads the path once, and where no file is there keeps the tab missing with its hub, T and its copy, creating nothing again", async () => {
    const { hub, client } = await missing();
    const create = vi.spyOn(api, "create").mockRejectedValue(error());
    const write = vi.spyOn(api, "write");
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const stream = vi.spyOn(api, "readStream");
    stream.mockClear();

    const result = await saveHere();
    await vi.advanceTimersByTimeAsync(5_000);
    await settle();

    expect({
      result,
      creates: create.mock.calls.length,
      writes: write.mock.calls.length,
      reads: read.mock.calls,
      loads: stream.mock.calls.length,
      hub: hubFor(TAB) === hub && hub.replica().clientId === client,
      text: hubFor(TAB)!.text(),
      missing: replicaReadingOf(readTab(TAB)!)?.missing,
      stored: copyStatus(lifetime()).stored,
      copies: protectedTexts(),
    }).toEqual({
      result: { kind, probe: { found: "absent" } },
      creates: 1,
      writes: 0,
      reads: [[PATH]],
      loads: 0,
      hub: true,
      text: "hello!\n",
      missing: true,
      stored: true,
      copies: ["hello!\n"],
    });
  });

  test("where the file there holds T, reloads under a fresh allocator verifying it and stands once the first attach answer holds T", async () => {
    const { hub, client } = await missing();
    const create = vi.spyOn(api, "create").mockRejectedValue(error());
    fileHolds("hello!\n");
    const since = docSockets.length;

    const result = await saveHere();
    const fresh = hubFor(TAB)!.replica().clientId;
    const verifying = replicaReadingOf(readTab(TAB)!)?.verifying;
    const socket = dialed(since).at(-1);
    socket?.deliver(hello(), resume(1, L2));
    await settle();
    const reading = replicaReadingOf(readTab(TAB)!);

    expect({
      result,
      creates: create.mock.calls.length,
      sameHub: hubFor(TAB) === hub,
      fresh: fresh !== client && copyFieldsOf(lifetime()).copyId === fresh,
      attachedAs: socket?.param("client") === fresh,
      verifying,
      after: { verifying: reading?.verifying, status: reading?.status, missing: reading?.missing, text: hubFor(TAB)!.text() },
      question: shownReplicaQuestion(TAB),
    }).toEqual({
      result: { kind, probe: { found: "verified" } },
      creates: 1,
      sameHub: true,
      fresh: true,
      attachedAs: true,
      verifying: true,
      after: { verifying: false, status: "saved", missing: false, text: "hello!\n" },
      question: null,
    });
  });

  test("where the file there holds other text, reloads keeping T and its copy over no server base and asks at the first attach", async () => {
    await missing();
    vi.spyOn(api, "create").mockRejectedValue(error());
    fileHolds("other\n");
    const since = docSockets.length;

    const result = await saveHere();
    const socket = dialed(since).at(-1);
    const named = socket === undefined ? "no attach" : socket.param("version");
    const kept = { text: hubFor(TAB)!.text(), copies: protectedTexts() };
    socket?.deliver(hello(), snapshot("other\n", 1, "first", 0, {}, L2));
    await settle();
    const shown = shownReplicaQuestion(TAB);

    expect({ result, named, kept, why: shown?.question.why, theirs: shown?.question.theirs.text.toString(), text: hubFor(TAB)!.text(), copies: protectedTexts() })
      .toEqual({
        result: { kind, probe: { found: "asked" } },
        named: null,
        kept: { text: "hello!\n", copies: ["hello!\n"] },
        why: "no-base",
        theirs: "other\n",
        text: "hello!\n",
        copies: ["hello!\n"],
      });
  });

  test("whose read of the path fails says why and keeps the tab missing with its hub, T and its copy", async () => {
    const { hub } = await missing();
    vi.spyOn(api, "create").mockRejectedValue(error());
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(500, "disk full"));
    const stream = vi.spyOn(api, "readStream");
    stream.mockClear();

    const result = await saveHere();

    expect({ result, loads: stream.mock.calls.length, hub: hubFor(TAB) === hub, text: hub.text(), missing: replicaReadingOf(readTab(TAB)!)?.missing, copies: protectedTexts() })
      .toEqual({
        result: { kind, probe: { found: "unread", reason: "reading it failed (disk full)" } },
        loads: 0,
        hub: true,
        text: "hello!\n",
        missing: true,
        copies: ["hello!\n"],
      });
  });

  /// The tab moves on while the read of its path is out: a reload of it, which finds no file either; a rename away and back, after which the path names the file the second rename moved there; or a move this page asked for, which takes the file from the path. The loads it ran.
  const movesOn = {
    "began another load": async () => {
      await reloadTabFromDisk(TAB);
      return 1;
    },
    "was renamed away and back": async () => {
      rekeyTabsForRename(PATH, "notes/b.md");
      rekeyTabsForRename("notes/b.md", PATH);
      return 0;
    },
    "is leaving its path by a move of this page": async () => {
      ownMoveIsOut([PATH], true);
      stops.push(() => ownMoveIsOut([PATH], false));
      return 0;
    },
  } as const;

  test.each([
    ["finds a file", "began another load"],
    ["finds no file", "began another load"],
    ["finds a file", "was renamed away and back"],
    ["finds no file", "was renamed away and back"],
    ["finds no file", "is leaving its path by a move of this page"],
  ] as const)("whose read of the path %s only after the tab %s changes nothing", async (found, moved) => {
    const { hub, client } = await missing();
    vi.spyOn(api, "create").mockRejectedValue(error());
    let answerRead = (): void => {};
    const answers = () => (found === "finds a file" ? Promise.resolve(answer(PATH, "hello!\n", { authority_epoch: L2 })) : Promise.reject(new ApiError(404, "not found")));
    vi.spyOn(api, "read").mockImplementation(() => new Promise((resolve, reject) => (answerRead = () => void answers().then(resolve, reject))));
    const stream = vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found"));
    stream.mockClear();

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    const loads = await movesOn[moved]();
    await settle();
    answerRead();
    const result = await saving;
    await settle();

    expect({
      result,
      loads: stream.mock.calls.length,
      hub: hubFor(TAB) === hub && hub.replica().clientId === client,
      text: hub.text(),
      copies: protectedTexts(),
    }).toEqual({
      result: { kind, probe: { found: "unread", reason: "the tab changed meanwhile" } },
      loads,
      hub: true,
      text: "hello!\n",
      copies: ["hello!\n"],
    });
  });
});

describe("Save here of a gone file after a create whose answer was lost", () => {
  test("a second press that meets the file the first one made takes it, verified against T", async () => {
    await missing();
    let landed = false;
    const create = vi.spyOn(api, "create").mockImplementation(async () => {
      if (landed) throw new ApiError(409, "exists");
      landed = true;
      throw new UncertainOutcomeError("POST", "/api/fs", 10_000);
    });
    // The first read of the path fails; by the second the file answers with T.
    const read = vi.spyOn(api, "read").mockRejectedValueOnce(new ApiError(503, "unavailable")).mockResolvedValue(answer(PATH, "hello!\n", { authority_epoch: L2 }));
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n", { authority_epoch: L2 }));

    const first = await saveHere();
    const between = { missing: replicaReadingOf(readTab(TAB)!)?.missing, copies: protectedTexts() };
    const second = await saveHere();

    expect({ first, between, second, creates: create.mock.calls.length, reads: read.mock.calls.length, missing: replicaReadingOf(readTab(TAB)!)?.missing, text: hubFor(TAB)!.text() })
      .toEqual({
        first: { kind: "uncertain", probe: { found: "unread", reason: "reading it failed (unavailable)" } },
        between: { missing: true, copies: ["hello!\n"] },
        second: { kind: "exists", probe: { found: "verified" } },
        creates: 2,
        reads: 2,
        missing: false,
        text: "hello!\n",
      });
  });
});

describe("the load that verifies a Save here, with the copies left at the path offered", () => {
  let stopOffers: () => void = () => {};
  beforeEach(() => {
    stopOffers = installRecoveryOffers();
  });
  afterEach(() => {
    stopOffers();
  });

  /// The offers' sweep, its lock answers and the pump's dial, each a few turns apart.
  async function settleSweep(): Promise<void> {
    for (let i = 0; i < 3; i += 1) await settle();
  }

  /// A copy another page left of `base` as the server holds it at version 1 of `epoch`, with "X" typed at its start and not confirmed, under its protected key, its lock free. Its key.
  function plantForeign(base: string, epoch: string): string {
    let r = loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: base, authorityEpoch: epoch, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
    }, "foreign");
    r = applyLocalTransaction(r, ChangeSet.of({ from: 0, insert: "X" }, base.length)).replica;
    const at = { root: "/w", draft: false, part: PATH };
    const key = copyKey(at, "foreign", null);
    localStorage.setItem(key, encodeCopy({
      format: 2, kind: "replica", ...at, id: "foreign", history: "h-foreign", gen: 1, preds: [], writtenAt: Date.now(), lock: true,
      lineage: [{ id: "foreign", upTo: 1 }], unverifiedLost: [], copy: serializeForRecovery(r),
    }));
    return key;
  }

  // A guard: the sweep is live here, so the reservation below is what keeps the copy out.
  test("a plain reload of a clean tab resumes the free copy another page left", async () => {
    await load(TAB, "hello\n");
    await settleSweep();
    goLive();
    await settleSweep();
    plantForeign("hello\n", L1);

    await load(TAB, "hello\n");
    await settleSweep();

    expect({ text: hubFor(TAB)!.text(), queue: queueOf(hubFor(TAB)!.replica()).map((u) => [u.client, u.seq]) })
      .toEqual({ text: "Xhello\n", queue: [["foreign", 1]] });
  });

  test("resumes no copy left at the path, keeps T and still verifies, and the copy stays", async () => {
    await load(TAB, "hello\n");
    await settleSweep();
    goLive();
    await settleSweep();
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await settleSweep();
    lastDocSocket().deliver({ type: "removed" });
    await settleSweep();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    fileHolds("hello!\n");
    const key = plantForeign("hello!\n", L2);

    const saving = saveMissingReplicaHere(TAB);
    await settleSweep();
    const result = await saving;
    await settleSweep();

    expect({
      result,
      text: hubFor(TAB)!.text(),
      verifying: replicaReadingOf(readTab(TAB)!)?.verifying,
      queue: queueOf(hubFor(TAB)!.replica()).map((u) => [u.client, u.seq]),
      planted: localStorage.getItem(key) !== null,
    }).toEqual({ result: { kind: "verified" }, text: "hello!\n", verifying: true, queue: [], planted: true });
  });
});
