// @vitest-environment jsdom
//
// The answer to a pumped tab's question, through the real tab, registry and sync modules in a page with Web Locks. The question shows with T and the other side as the hub holds them now; Keep my edits publishes exactly T over that side as one built update, Use the current text takes that side with nothing sent. The side not chosen is kept on this device first, and where it cannot be kept nothing changes. An answer to a question that moved since it was shown, over input the editor has not read, or whose dropped run cannot be proved spent changes nothing. The tab's copy is stored in the step that takes the answer, before the pump sends anything.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
const { manager } = await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  const inner = manager.client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
  return { manager };
});

import { ChangeSet, Text } from "@codemirror/state";
import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { hello, peer, snapshot } from "../__tests__/replicaPump";
import { blank, docSockets, goLive, installDocSockets, L1, land, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { storedCopies } from "../__tests__/recoveryStorage";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { parseCopyKey, RECOVERY_PREFIX, SPENT_PREFIX } from "./recoveryCodec";
import { copyFieldsOf, installRecoveryCopies } from "./recoveryCopies.svelte";
import { MAX_SEQ, queueOf, unprovedRetirements, type AskWhy, type Replica } from "./replica/replica";
import type { PushFrame } from "./replica/wire";
import { hubFor, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  answerReplicaQuestion,
  clearRecentlyClosedTabsForTest,
  registerPendingEditFlush,
  setTabContentByPerson,
  shownReplicaQuestion,
  type ShownQuestion,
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

async function edit(text: string): Promise<void> {
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await settle();
}

function replica(): Replica {
  return hubFor(TAB)!.replica();
}

/// The tab loaded with `text` and live at version 1 of L1.
async function live(text = "hello\n"): Promise<void> {
  await load(TAB, text);
  await settle();
  goLive();
  await settle();
}

/// The tab's socket drops with a push unanswered; the answer to the attach that follows is `frames`.
async function redial(...frames: unknown[]): Promise<void> {
  const before = docSockets.length;
  lastDocSocket().onclose?.({ code: 1006 });
  await settle();
  for (let spent = 0; docSockets.length === before && spent < 30_000; spent += 50) await vi.advanceTimersByTimeAsync(50);
  lastDocSocket().deliver(...frames);
  await settle();
}

/// The tab loaded with `loaded`, its edit to `mine` pushed and the answer lost; the server then holds `theirs` at version 2 and cannot say what landed, so the tab asks.
async function asking(mine = "hello!\n", theirs = "other\n", loaded = "hello\n"): Promise<ShownQuestion> {
  await live(loaded);
  await edit(mine);
  expect(lastDocSocket().pushes()).toHaveLength(1);
  await redial(hello(), snapshot(theirs, 2, "gap", "unknown"));
  const shown = shownReplicaQuestion(TAB);
  if (shown === null) throw new Error("no question shown");
  return shown;
}

function textAfter(update: PushFrame["updates"][number], before: string): string {
  return ChangeSet.fromJSON(update.changes).apply(Text.of(before.split("\n"))).toString();
}

/// The queue a stored copy of the tab's lifetime holds under its protected key, as [is the allocator, seq].
function protectedQueue(): Array<[boolean, number]> | null {
  const id = copyFieldsOf(readTab(TAB)!.tabLifetimeId).copyId;
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i)!;
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const parts = parseCopyKey(key);
    if (parts === null || parts.gen !== null || parts.id !== id) continue;
    const v = JSON.parse(localStorage.getItem(key)!) as { copy?: { queue: Array<{ client: string; seq: number }> } };
    return v.copy?.queue.map((u) => [u.client === id, u.seq]) ?? null;
  }
  return null;
}

function notChosen(): string[] {
  return storedCopies(PATH).filter((c) => c.kind === "not-chosen").map((c) => c.text);
}

/// The allocator has given out its last number: Keep of a T that differs from the other side needs a fresh one.
function atLastNumber(): void {
  const r = replica();
  hubFor(TAB)!.applyStep({ replica: { ...r, nextSeq: MAX_SEQ }, viewChange: null, outcome: "seeded" });
}

/// Storage refuses, as a full device does, every write whose key or value `refuse` picks.
function refuseWrites(refuse: (key: string, value: string) => boolean): void {
  const setItem = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (refuse(key, value)) throw new DOMException("full", "QuotaExceededError");
    return setItem.call(this, key, value);
  });
}

describe("the question a pumped tab shows", () => {
  const reasons: AskWhy[] = ["no-base", "lost", "unknown-outcome", "lineage", "mostly-replaced", "conflict", "combine"];

  test.each(reasons)("asked as %s, it shows with T and the other side", async (why) => {
    await live();
    await edit("hello!\n");
    const r = replica();
    const theirs = { epoch: L1, version: 2, text: Text.of(["other", ""]) };
    hubFor(TAB)!.applyStep({ replica: { ...r, question: { why, base: r.synced, theirs, unknownOutcome: false } }, viewChange: null, outcome: "asked" });
    const shown = shownReplicaQuestion(TAB);

    expect({ why: shown?.question.why, text: shown?.text, theirs: shown?.question.theirs.text.toString(), lifetime: shown?.lifetime === readTab(TAB)!.tabLifetimeId })
      .toEqual({ why, text: "hello!\n", theirs: "other\n", lifetime: true });
  });

  test("asked over the wire with an unknown outcome, it says so and follows the other side as it moves", async () => {
    const shown = await asking();
    lastDocSocket().deliver(peer(6, { from: 0, insert: "x" }, 2));
    await settle();
    const moved = shownReplicaQuestion(TAB);

    expect({
      first: [shown.question.why, shown.question.unknownOutcome, shown.question.theirs.text.toString(), shown.text],
      moved: [moved?.question.theirs.text.toString(), moved?.question === shown.question],
    }).toEqual({ first: ["unknown-outcome", true, "other\n", "hello!\n"], moved: ["xother\n", false] });
  });

  test("ends when the person's text reaches the other side", async () => {
    await asking();
    await edit("other\n");

    expect(shownReplicaQuestion(TAB)).toBeNull();
  });
});

describe("Keep my edits", () => {
  test("publishes one built update that takes the other side to T, keeps the other side on this device, and lands as T", async () => {
    const shown = await asking();
    const socket = lastDocSocket();

    const answer = answerReplicaQuestion("mine", shown);
    await settle();
    const pushes = socket.pushes();
    const update = pushes.at(-1)?.updates[0];
    const after = pushes.length === 1 && update !== undefined ? textAfter(update, "other\n") : null;
    land(socket);
    await settle();

    expect({
      answer,
      pushes: pushes.map((p) => p.updates.length),
      after,
      kept: notChosen(),
      text: hubFor(TAB)!.text(),
      synced: replica().synced?.toString(),
      queue: queueOf(replica()).length,
      question: shownReplicaQuestion(TAB),
    }).toEqual({
      answer: { kind: "answered", outcome: "push" },
      pushes: [1],
      after: "hello!\n",
      kept: ["other\n"],
      text: "hello!\n",
      synced: "hello!\n",
      queue: 0,
      question: null,
    });
  });

  test("over a side that already holds T's landed edit puts T there once", async () => {
    const shown = await asking("\naX", "P\naX\n", "\na");

    const answer = answerReplicaQuestion("mine", shown);
    await settle();
    const update = lastDocSocket().pushes().at(-1)!.updates;
    land();
    await settle();

    expect({
      answer: answer.kind,
      updates: update.length,
      server: textAfter(update[0]!, "P\naX\n"),
      text: hubFor(TAB)!.text(),
      synced: replica().synced?.toString(),
      queue: queueOf(replica()).length,
    }).toEqual({ answer: "answered", updates: 1, server: "\naX", text: "\naX", synced: "\naX", queue: 0 });
  });

  test("at the last number publishes T as one update numbered 1 under a fresh allocator the lifetime leases", async () => {
    const shown = await asking();
    atLastNumber();
    const first = replica().clientId;

    const answer = answerReplicaQuestion("mine", shown);
    await settle();
    const fresh = replica().clientId;

    expect({
      answer,
      fresh: fresh !== first,
      copyId: copyFieldsOf(readTab(TAB)!.tabLifetimeId).copyId === fresh,
      queue: queueOf(replica()).map((u) => [u.client === fresh, u.seq]),
      kept: notChosen(),
    }).toEqual({ answer: { kind: "answered", outcome: "push" }, fresh: true, copyId: true, queue: [[true, 1]], kept: ["other\n"] });
  });

  test("stores the tab's copy in the step that takes the answer, before anything is sent", async () => {
    const shown = await asking();
    const socket = lastDocSocket();
    const sent = socket.pushes().length;

    answerReplicaQuestion("mine", shown);
    const inStep = { queue: protectedQueue(), pushes: socket.pushes().length - sent };
    await settle();

    expect({ inStep, pushes: socket.pushes().length - sent }).toEqual({ inStep: { queue: [[true, 2]], pushes: 0 }, pushes: 1 });
  });
});

describe("Use the current text", () => {
  test("takes the other side with nothing sent, and keeps T on this device", async () => {
    const shown = await asking();
    const socket = lastDocSocket();
    const sent = socket.pushes().length;

    const answer = answerReplicaQuestion("theirs", shown);
    await settle();

    expect({
      answer,
      text: hubFor(TAB)!.text(),
      content: readTab(TAB)!.content,
      pushes: socket.pushes().length - sent,
      kept: notChosen(),
      queue: queueOf(replica()).length,
      question: shownReplicaQuestion(TAB),
    }).toEqual({
      answer: { kind: "answered", outcome: "adopted" },
      text: "other\n",
      content: "other\n",
      pushes: 0,
      kept: ["hello!\n"],
      queue: 0,
      question: null,
    });
  });
});

describe("an answer that changes nothing", () => {
  test("where the side not chosen cannot be kept: the question and both texts stay, and the other text is handed back", async () => {
    const shown = await asking();
    const socket = lastDocSocket();
    const sent = socket.pushes().length;
    refuseWrites((key, value) => key.startsWith(RECOVERY_PREFIX) && value.includes('"not-chosen"'));

    const answer = answerReplicaQuestion("mine", shown);
    await settle();

    expect({
      answer,
      same: replica().question === shown.question,
      text: hubFor(TAB)!.text(),
      pushes: socket.pushes().length - sent,
      kept: notChosen(),
    }).toEqual({ answer: { kind: "not-kept", other: "other\n" }, same: true, text: "hello!\n", pushes: 0, kept: [] });
  });

  test("at the last number, where the other side cannot be kept, leaves the lifetime's allocator where it was", async () => {
    const shown = await asking();
    atLastNumber();
    const allocator = replica().clientId;
    refuseWrites((key, value) => key.startsWith(RECOVERY_PREFIX) && value.includes('"not-chosen"'));

    const answer = answerReplicaQuestion("mine", shown);
    await settle();

    expect({
      answer,
      copyId: copyFieldsOf(readTab(TAB)!.tabLifetimeId).copyId === allocator,
      numbering: replica().clientId === allocator,
      same: replica().question === shown.question,
      kept: notChosen(),
    }).toEqual({ answer: { kind: "not-kept", other: "other\n" }, copyId: true, numbering: true, same: true, kept: [] });
  });

  test("to a question whose other side moved since it was shown", async () => {
    const shown = await asking();
    lastDocSocket().deliver(peer(6, { from: 0, insert: "x" }, 2));
    await settle();

    expect({ answer: answerReplicaQuestion("mine", shown), text: hubFor(TAB)!.text(), kept: notChosen() })
      .toEqual({ answer: { kind: "refused", why: "changed" }, text: "hello!\n", kept: [] });
  });

  test("to a question that ended", async () => {
    const shown = await asking();
    // A peer's edit takes the other side to T, so the question ends with T as it was shown.
    lastDocSocket().deliver(peer(6, { from: 0, to: 5, insert: "hello!" }, 2));
    await settle();
    const ended = { question: replica().question, text: hubFor(TAB)!.text() };

    expect({ ended, answer: answerReplicaQuestion("theirs", shown), kept: notChosen() })
      .toEqual({ ended: { question: null, text: "hello!\n" }, answer: { kind: "refused", why: "changed" }, kept: [] });
  });

  test("after T moved since the question was shown", async () => {
    const shown = await asking();
    await edit("hello!!\n");
    const sent = lastDocSocket().pushes().length;

    expect({
      same: replica().question === shown.question,
      answer: answerReplicaQuestion("mine", shown),
      pushes: lastDocSocket().pushes().length - sent,
      text: hubFor(TAB)!.text(),
      kept: notChosen(),
    }).toEqual({ same: true, answer: { kind: "refused", why: "changed" }, pushes: 0, text: "hello!!\n", kept: [] });
  });

  test("over input the editor has not read", async () => {
    const shown = await asking();
    stops.push(registerPendingEditFlush(TAB, { send: () => {}, hold: () => false, pending: () => true }));

    expect({ answer: answerReplicaQuestion("theirs", shown), same: replica().question === shown.question, text: hubFor(TAB)!.text(), kept: notChosen() })
      .toEqual({ answer: { kind: "refused", why: "input" }, same: true, text: "hello!\n", kept: [] });
  });

  test("where the run it dropped cannot be proved spent: the question, T and storage stay", async () => {
    refuseWrites((key) => key.startsWith(SPENT_PREFIX));
    const shown = await asking();
    const unproved = unprovedRetirements(replica()).map((s) => [s.id === replica().clientId, s.upTo]);

    expect({
      unproved,
      answer: answerReplicaQuestion("theirs", shown),
      same: replica().question === shown.question,
      text: hubFor(TAB)!.text(),
      kept: notChosen(),
      held: manager.holder(`chan:copy:${replica().clientId}`),
    }).toEqual({ unproved: [[true, 1]], answer: { kind: "refused", why: "unproved" }, same: true, text: "hello!\n", kept: [], held: "this-window" });
  });
});
