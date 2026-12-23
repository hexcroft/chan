// @vitest-environment jsdom
//
// The close controller answering the host: the ACK in the event's own task,
// the drain, the report for each row of the action and mode matrix, the
// receipts installed before `done`, strict correlation of a freeze with the
// report it names, the waiters, and every finalize step in precedence order,
// with the leases, the backstop and a persisted pageshow. A reload's freeze
// reserves the page's copies for its next load, and a restore of it takes
// the reservations back.
//
// Each test loads a page through the recovery harness (its own tabs, copies
// and lock manager over the jsdom localStorage), drives a fake desktop
// through its invoke answers and dispatched host events, and runs the
// 2000, 6000 and 180000 ms budgets on fake timers.

import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";

import { deferred, fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, freeze as freezePage, openPage, pageshow, recoveryKeys, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type Barrier = typeof import("./closeBarrier.svelte");

const PATH = "notes/a.md";
const SAVED = "saved\n";

let manager: FakeLockManager;
let host: FakeHost;
let writeFault: ((key: string) => DOMException | undefined) | null = null;
/// Each time the page marked its own reload in session storage, which the
/// reload's session step does first.
let reloadMarks: string[] = [];

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  writeFault = null;
  reloadMarks = [];
  sessionStorage.clear();
  vi.useFakeTimers();
  const realSet = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    const fault = writeFault?.(key);
    if (fault !== undefined) throw fault;
    if (key.startsWith("chan.layout.ownReload:")) reloadMarks.push("session");
    realSet.call(this, key, value);
  });
});

afterEach(async () => {
  const cp = (await import("./closePreflight.svelte")) as Controller;
  cp.resetClosePreflightForTests();
  host?.remove();
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

const quota = (): DOMException => new DOMException("full", "QuotaExceededError");

interface Booted {
  p: Page;
  cp: Controller;
  barrier: Barrier;
  docId: string;
}

/// A page with one pane of file tabs on PATH (ids t1, t2, ...), its
/// controller started against a desktop with the close preflight, and its
/// registration answered.
async function boot(tabs: Array<Partial<FileTab>> = [{}], commands?: string[]): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout(
    tabs.map((t, i) => p.harness.fileTab({ id: `t${i + 1}`, path: PATH, content: SAVED, saved: SAVED, ...t })),
  );
  p.flush();
  host = fakeHost(commands === undefined ? {} : { commands });
  const cp = (await import("./closePreflight.svelte")) as Controller;
  const barrier = (await import("./closeBarrier.svelte")) as Barrier;
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  return { p, cp, barrier, docId: cp.closeDocumentId()! };
}

function life(p: Page, id = "t1"): string {
  return p.harness.readTab(id)!.tabLifetimeId;
}

function type(p: Page, text: string, id = "t1"): void {
  p.tabs.setTabContentByPerson(p.harness.readTab(id)!, text);
  p.flush();
}

let nextRequest = 1;

function request(b: Booted, over: Record<string, unknown> = {}): string {
  const requestId = `req-${nextRequest++}`;
  host.request({
    requestId,
    documentId: b.docId,
    action: "close",
    mode: "interactive",
    drainMs: 2000,
    activeTransfer: "none",
    ...over,
  });
  return requestId;
}

async function settled(b: Booted): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
}

function lastReport(): Record<string, unknown> {
  const all = host.reports();
  return all[all.length - 1]!;
}

function lastReply(): Record<string, unknown> {
  const all = host.replies();
  return all[all.length - 1]!;
}

type Token = { tabId: string; tabLifetimeId: string; localEditRevision: number; copyId: string | null; storageKey: string | null; revision: number; needsCopy: boolean };

let nextStep = 1;

/// A freeze naming `report`, as the desktop sends one for it.
function freeze(b: Booted, report: Record<string, unknown>, over: Record<string, unknown> = {}): string {
  const tokens = report.tabs as Token[];
  const intent = (over.intent as string | undefined) ?? "keep_on_device";
  const operationId = (over.operationId as string | undefined) ?? `op-${nextStep}`;
  host.finalize({
    operationId,
    requestId: `fin-${nextStep++}`,
    documentId: b.docId,
    action: "freeze_and_verify",
    reportRequestId: report.requestId,
    intent,
    disarmShortLease: intent === "keep_on_device",
    leaseMs: 6000,
    deadHostBackstopMs: 180000,
    expectedDocumentEditRevision: report.documentEditRevision,
    expectedProtectedTabLifetimeIds: tokens.filter((t) => t.needsCopy).map((t) => t.tabLifetimeId),
    targets: tokens.map(({ needsCopy: _n, ...t }) => t),
    ...over,
  });
  return operationId;
}

function step(b: Booted, action: string, operationId: string, over: Record<string, unknown> = {}): void {
  host.finalize({ operationId, requestId: `fin-${nextStep++}`, documentId: b.docId, action, ...over });
}

describe("a host request", () => {
  test("is acknowledged in the event's own task, with the page's document id when the request names none", async () => {
    const b = await boot();
    host.request({ requestId: "r-null", documentId: null, action: "quit", mode: "report_only", drainMs: 2000, activeTransfer: "none" });

    expect(host.sent("close_preflight_ack")).toEqual([{ requestId: "r-null", documentId: b.docId }]);
  });

  test("naming another document, or unreadable, is not acknowledged or answered", async () => {
    const b = await boot();
    request(b, { documentId: "someone-else" });
    host.request({ requestId: "r-bad", documentId: b.docId, action: "explode", mode: "interactive", drainMs: 2000, activeTransfer: "none" });
    await settled(b);

    expect({ acks: host.sent("close_preflight_ack"), reports: host.reports() }).toEqual({ acks: [], reports: [] });
  });

  test("reports only after the ACK's invoke resolved, and a delayed ACK delays only the report", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const ack = deferred<undefined>();
    host.answer("close_preflight_ack", () => ack.promise);
    request(b, { mode: "report_only", action: "quit" });
    await settled(b);
    const before = host.reports().length;
    ack.resolve(undefined);
    await settled(b);

    expect({ before, after: host.reports().length, phase: lastReport().phase, decision: lastReport().decision }).toEqual({
      before: 0,
      after: 1,
      phase: "done",
      decision: null,
    });
  });

  test.each([
    ["interactive", [["asking", null, 1]], "host"],
    ["report_only", [["done", null, 1]], undefined],
    ["drain_only", [["done", null, 1]], undefined],
  ])("clean at receipt and edited before its report, %s reports the page as it is then", async (mode, reports, question) => {
    const b = await boot();
    const ack = deferred<undefined>();
    host.answer("close_preflight_ack", () => ack.promise);
    request(b, { mode });
    await settled(b);
    type(b.p, "typed before the report");
    ack.resolve(undefined);
    await settled(b);

    expect({ reports: host.reports().map((r) => [r.phase, r.decision, r.unconfirmedCount]), question: b.cp.closeView.question?.owner }).toEqual({
      reports,
      question,
    });
  });

  test("clean at receipt, edited and put back before its report, still reports clean", async () => {
    const b = await boot();
    const ack = deferred<undefined>();
    host.answer("close_preflight_ack", () => ack.promise);
    request(b);
    await settled(b);
    type(b.p, "typed before the report");
    type(b.p, SAVED);
    ack.resolve(undefined);
    await settled(b);

    expect(host.reports().map((r) => [r.phase, r.decision, r.unconfirmedCount])).toEqual([["done", "clean", 0]]);
  });

  test("whose ACK fails ends with no report", async () => {
    const b = await boot();
    host.answer("close_preflight_ack", () => {
      throw new Error("ack refused");
    });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    request(b, { mode: "report_only", action: "quit" });
    await settled(b);

    expect(host.reports()).toEqual([]);
  });

  test("with nothing to wait on drains in the event's task: the copies are stored before the ACK resolves", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const ack = deferred<undefined>();
    host.answer("close_preflight_ack", () => ack.promise);
    request(b, { mode: "report_only", action: "quit" });
    const storedInTask = b.p.copies.copyStatus(life(b.p)).stored;
    ack.resolve(undefined);
    await settled(b);

    expect(storedInTask).toBe(true);
  });

  test("reports arrays always, an explicit null decision, and every file tab's token with null copy fields", async () => {
    const b = await boot([{ content: "unsaved one" }, { id: "t2" }]);
    request(b, { mode: "report_only", action: "quit" });
    await settled(b);
    const report = lastReport();

    expect(report).toEqual({
      requestId: report.requestId,
      documentId: b.docId,
      phase: "done",
      windowTitle: document.title,
      unconfirmedCount: 1,
      allCopiesStored: true,
      documentEditRevision: 0,
      copyFailureReasons: [],
      tabNames: [expect.any(String)],
      tabs: [
        expect.objectContaining({ tabId: "t1", tabLifetimeId: life(b.p, "t1"), needsCopy: true }),
        expect.objectContaining({ tabId: "t2", tabLifetimeId: life(b.p, "t2"), needsCopy: false }),
      ],
      decision: null,
    });
  });
});

describe("the drain's sends", () => {
  test("a send that throws is caught for its tab alone: the next tab's edits still go and the report follows", async () => {
    const b = await boot([{ content: "unsaved one" }, { id: "t2", content: "unsaved two" }]);
    vi.spyOn(console, "error").mockImplementation(() => {});
    const sent: string[] = [];
    const stop1 = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {
        throw new Error("send failed");
      },
      hold: () => false,
    });
    const stop2 = b.p.tabs.registerPendingEditFlush("t2", { send: () => sent.push("t2"), hold: () => false });
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    stop1();
    stop2();

    expect({ sent, reports: host.reports().length }).toEqual({ sent: ["t2"], reports: 1 });
  });
});

describe("the action and mode matrix", () => {
  test.each([
    ["hide", "none"],
    ["close", "none"],
    ["switch_computers", "none"],
    ["switch_window", "none"],
    ["disconnect", "none"],
    ["reload", "none"],
  ])("interactive %s with nothing at risk reports done clean with no question", async (action, transfer) => {
    const b = await boot();
    request(b, { action, activeTransfer: transfer });
    await settled(b);

    expect({ reports: host.reports().map((r) => [r.phase, r.decision]), question: b.cp.closeView.question }).toEqual({
      reports: [["done", "clean"]],
      question: null,
    });
  });

  test.each([["hide"], ["close"], ["switch_computers"], ["disconnect"]])(
    "interactive %s with an edit at risk sends asking, shows the question only once it is accepted, and reports the answer",
    async (action) => {
      const b = await boot([{ content: "unsaved one" }]);
      const accept = deferred<undefined>();
      host.answer("close_preflight_report", (args) =>
        (args as { report: { phase: string } }).report.phase === "asking" ? accept.promise : undefined,
      );
      request(b, { action });
      await settled(b);
      const beforeAccept = b.cp.closeView.question;
      accept.resolve(undefined);
      await settled(b);
      const buttons = b.cp.closeView.question?.buttons.map((x) => x.id);
      b.cp.answerHostQuestion("discard");
      await settled(b);

      expect({
        beforeAccept,
        buttons,
        reports: host.reports().map((r) => [r.phase, r.decision]),
        question: b.cp.closeView.question,
      }).toEqual({
        beforeAccept: null,
        buttons: ["keep-editing", "keep", "discard"],
        reports: [
          ["asking", null],
          ["done", "discard"],
        ],
        question: null,
      });
    },
  );

  test("interactive reload with every copy kept reports keep_on_device and asks nothing", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "reload" });
    await settled(b);

    expect(host.reports().map((r) => [r.phase, r.decision, r.allCopiesStored])).toEqual([["done", "keep_on_device", true]]);
  });

  test("interactive reload whose copy is not kept asks, and offers no Keep", async () => {
    const b = await boot();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    type(b.p, "unsaved one");
    request(b, { action: "reload" });
    await settled(b);

    expect({
      reports: host.reports().map((r) => [r.phase, r.allCopiesStored, r.copyFailureReasons]),
      buttons: b.cp.closeView.question?.buttons.map((x) => x.id),
      sentence: b.cp.closeView.question?.sentence,
    }).toEqual({
      reports: [["asking", false, ["quota"]]],
      buttons: ["keep-editing", "discard"],
      sentence: "Recovery copy not kept: this device's storage is full.",
    });
  });

  test.each([
    ["hide", "local"],
    ["close", "local"],
    ["close", "remote"],
  ])("interactive %s with a %s transfer always asks: Keep open is the default and cancels, Cancel transfer & close is clean", async (action, transfer) => {
    const b = await boot();
    request(b, { action, activeTransfer: transfer });
    await settled(b);
    const question = b.cp.closeView.question;
    b.cp.answerHostQuestion("cancel-transfer-close");
    await settled(b);

    expect({
      buttons: question?.buttons.map((x) => x.label),
      transferSentence: question?.transferSentence !== null,
      reports: host.reports().map((r) => [r.phase, r.decision]),
    }).toEqual({
      buttons: ["Keep open", "Cancel transfer & close"],
      transferSentence: true,
      reports: [
        ["asking", null],
        ["done", "clean"],
      ],
    });
  });

  test("a transfer question with an edit at risk carries the transfer sentence and the edit buttons", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "hide", activeTransfer: "local" });
    await settled(b);

    expect({
      buttons: b.cp.closeView.question?.buttons.map((x) => x.id),
      transfer: b.cp.closeView.question?.transferSentence,
    }).toEqual({ buttons: ["keep-editing", "keep", "discard"], transfer: expect.any(String) });
  });

  test.each([["quit"], ["restart_update"], ["disconnect"], ["detach"]])(
    "report_only %s reports done with a null decision and the counts, and asks nothing",
    async (action) => {
      const b = await boot([{ content: "unsaved one" }]);
      request(b, { action, mode: "report_only" });
      await settled(b);

      expect({
        reports: host.reports().map((r) => [r.phase, r.decision, r.unconfirmedCount]),
        question: b.cp.closeView.question,
      }).toEqual({ reports: [["done", null, 1]], question: null });
    },
  );

  test("drain_only asks nothing even with an edit at risk: one done report and no question", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "close", mode: "drain_only" });
    await settled(b);

    expect({ reports: host.reports().map((r) => [r.phase, r.decision]), question: b.cp.closeView.question }).toEqual({
      reports: [["done", null]],
      question: null,
    });
  });

  test("drain_only reports with a null decision and keeps every copy", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "close", mode: "drain_only" });
    await settled(b);

    expect({ report: [lastReport().decision, lastReport().allCopiesStored], keys: recoveryKeys().length }).toEqual({
      report: [null, true],
      keys: 1,
    });
  });

  test("Keep editing on a host question reports cancel and installs no receipt, so a freeze for it is stale", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "hide" });
    await settled(b);
    b.cp.answerHostQuestion("keep-editing");
    await settled(b);
    freeze(b, lastReport());
    await settled(b);

    expect({ decision: lastReport().decision, reply: lastReply().status, frozen: b.barrier.isPageFrozen() }).toEqual({
      decision: "cancel",
      reply: "stale",
      frozen: false,
    });
  });

  test("an answer after the page moved is a new question, not a report of the old consent", async () => {
    const b = await boot([{ content: "unsaved one" }, { id: "t2" }]);
    request(b, { action: "hide" });
    await settled(b);
    const first = b.cp.closeView.question!.serial;
    type(b.p, "now at risk too", "t2");
    b.cp.answerHostQuestion("discard");
    await settled(b);

    expect({
      reports: host.reports().map((r) => r.phase),
      newQuestion: b.cp.closeView.question!.serial > first,
      atRisk: b.cp.closeView.question!.atRisk.map((t) => t.tabId),
    }).toEqual({ reports: ["asking"], newQuestion: true, atRisk: ["t1", "t2"] });
  });

  test.each([["discard"], ["keep"]])(
    "an answer of %s once the page moved to nothing at risk reports clean and asks nothing over an empty list",
    async (choice) => {
      const b = await boot([{ content: "unsaved one" }]);
      request(b, { action: "close" });
      await settled(b);
      const asked = b.cp.closeView.question?.atRisk.map((t) => t.tabId);
      // The person puts the text back as it was saved while the question is up.
      type(b.p, SAVED);
      b.cp.answerHostQuestion(choice as "discard" | "keep");
      await settled(b);

      expect({
        asked,
        reports: host.reports().map((r) => [r.phase, r.decision, r.unconfirmedCount]),
        question: b.cp.closeView.question,
        phase: b.cp.closeView.phase,
      }).toEqual({
        asked: ["t1"],
        reports: [
          ["asking", null, 1],
          ["done", "clean", 0],
        ],
        question: null,
        phase: "idle",
      });
    },
  );

  test("an answer after the page moved while a transfer still runs asks again, also with nothing at risk any more", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "close", activeTransfer: "local" });
    await settled(b);
    const first = b.cp.closeView.question!.serial;
    type(b.p, SAVED);
    b.cp.answerHostQuestion("discard");
    await settled(b);

    expect({
      reports: host.reports().map((r) => r.phase),
      newQuestion: b.cp.closeView.question!.serial > first,
      atRisk: b.cp.closeView.question!.atRisk,
      buttons: b.cp.closeView.question!.buttons.map((x) => x.id),
    }).toEqual({ reports: ["asking"], newQuestion: true, atRisk: [], buttons: ["keep-open", "cancel-transfer-close"] });
  });

  test.each([
    ["an editor holds input it cannot give up", () => true],
    [
      "an editor's hold throws",
      () => {
        throw new Error("the board's count threw");
      },
    ],
  ])("Close without these edits while %s asks again with the input sentence and reports nothing", async (_name, hold) => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "close" });
    await settled(b);
    const first = b.cp.closeView.question!.serial;
    vi.spyOn(console, "error").mockImplementation(() => {});
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold });
    b.cp.answerHostQuestion("discard");
    await settled(b);
    stop();

    expect({
      reports: host.reports().map((r) => [r.phase, r.decision]),
      newQuestion: (b.cp.closeView.question?.serial ?? 0) > first,
      sentence: b.cp.closeView.question?.sentence,
      atRisk: b.cp.closeView.question?.atRisk.map((t) => t.tabId),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({
      reports: [["asking", null]],
      newQuestion: true,
      sentence: "Recovery copy may be missing your latest input: the editor could not read it in time.",
      atRisk: ["t1"],
      frozen: false,
    });
  });
});

describe("the Keep policy", () => {
  test("withheld with every copy kept: a reload asks with the policy sentence, and the report names no failure", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const state = (await import("./closeState.svelte")) as typeof import("./closeState.svelte");
    state.setKeepPolicyForTests({
      browser: false,
      "desktop-macos": false,
      "desktop-windows": false,
      "desktop-linux": false,
      "mobile-ios": false,
      "mobile-android": false,
    });
    try {
      request(b, { action: "reload" });
      await settled(b);

      expect({
        report: [lastReport().phase, lastReport().allCopiesStored, lastReport().copyFailureReasons],
        sentence: b.cp.closeView.question?.sentence,
        buttons: b.cp.closeView.question?.buttons.map((x) => x.id),
        stored: b.p.copies.copyStatus(life(b.p)).stored,
      }).toEqual({
        report: ["asking", false, []],
        sentence: "Keeping edits on this device is not available on this platform yet.",
        buttons: ["keep-editing", "discard"],
        stored: true,
      });
    } finally {
      state.setKeepPolicyForTests(null);
    }
  });
});

describe("receipts", () => {
  test("a report_only quit leaves the page live after its report: no barrier, and Keep editing in the host's dialog sends nothing", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);

    expect({ frozen: b.barrier.isPageFrozen(), replies: host.replies(), fenced: b.p.copies.isWriteFenced(life(b.p)) }).toEqual({
      frozen: false,
      replies: [],
      fenced: false,
    });
  });

  test("is installed before the done invoke, so a freeze arriving while that invoke is pending matches it", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const done = deferred<undefined>();
    host.answer("close_preflight_report", () => done.promise);
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    freeze(b, lastReport());
    await settled(b);

    expect({ reply: lastReply().status, disarmed: lastReply().shortLeaseDisarmed }).toEqual({ reply: "frozen_ok", disarmed: true });
    done.resolve(undefined);
  });

  test("a refused done clears only its own receipt", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    host.answer("close_preflight_report", () => {
      throw new Error("no pending close-preflight request");
    });
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    const refused = lastReport();
    freeze(b, refused);
    await settled(b);

    expect({ reply: lastReply().status, frozen: b.barrier.isPageFrozen() }).toEqual({ reply: "stale", frozen: false });
  });

  test("a newer request retires the older receipt: a freeze naming it is stale while the newer reload receipt is live", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    const older = lastReport();
    request(b, { action: "reload" });
    await settled(b);
    const newer = lastReport();
    freeze(b, older);
    await settled(b);
    const staleReply = lastReply().status;
    freeze(b, newer);
    await settled(b);

    expect({ newer: newer.decision, staleReply, newerReply: lastReply().status }).toEqual({
      newer: "keep_on_device",
      staleReply: "stale",
      newerReply: "frozen_ok",
    });
  });
});

describe("a quit over two live windows", () => {
  test("each window reports its own counts with no decision, and both stay writable with no barrier or fence", async () => {
    const a = await boot([{ content: "unsaved one" }]);
    onTestFinished(() => a.cp.resetClosePreflightForTests());
    const pb = await openPage(manager, "b");
    pb.harness.resetLayout([pb.harness.fileTab({ id: "t1", path: "notes/b.md", content: SAVED, saved: SAVED })]);
    pb.flush();
    const cpB = (await import("./closePreflight.svelte")) as Controller;
    const barrierB = (await import("./closeBarrier.svelte")) as Barrier;
    cpB.startClosePreflight();
    await settle(pb);
    await microtasks();
    const docB = cpB.closeDocumentId()!;
    for (const [requestId, documentId] of [
      ["quit-a", a.docId],
      ["quit-b", docB],
    ]) {
      host.request({ requestId, documentId, action: "quit", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    }
    await settled(a);
    await settle(pb);
    await microtasks();
    type(a.p, "typed after the quit");
    type(pb, "typed after the quit");

    expect({
      distinct: docB !== a.docId,
      reports: host.reports().map((r) => [r.requestId, r.documentId === (r.requestId === "quit-a" ? a.docId : docB), r.phase, r.decision, r.unconfirmedCount]),
      frozen: [a.barrier.isPageFrozen(), barrierB.isPageFrozen()],
      fenced: [a.p.copies.isWriteFenced(life(a.p)), pb.copies.isWriteFenced(life(pb))],
      text: [a.p.harness.readTab("t1")!.content, pb.harness.readTab("t1")!.content],
      replies: host.replies(),
    }).toEqual({
      distinct: true,
      reports: [
        ["quit-a", true, "done", null, 1],
        ["quit-b", true, "done", null, 0],
      ],
      frozen: [false, false],
      fenced: [false, false],
      text: ["typed after the quit", "typed after the quit"],
      replies: [],
    });
  });
});

describe("waiters", () => {
  test("a second request while the first's asking is unanswered proceeds; the first ends with cancel once accepted late", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const firstAccept = deferred<undefined>();
    let asks = 0;
    host.answer("close_preflight_report", (args) => {
      const report = (args as { report: { phase: string } }).report;
      if (report.phase === "asking" && asks++ === 0) return firstAccept.promise;
      return undefined;
    });
    const first = request(b, { action: "hide" });
    await settled(b);
    const second = request(b, { action: "close" });
    await settled(b);
    firstAccept.resolve(undefined);
    await settled(b);

    const byRequest = host.reports().map((r) => [r.requestId, r.phase, r.decision]);
    expect({
      first: byRequest.filter(([id]) => id === first),
      second: byRequest.filter(([id]) => id === second),
      question: b.cp.closeView.question?.action,
    }).toEqual({
      first: [
        [first, "asking", null],
        [first, "done", "cancel"],
      ],
      second: [[second, "asking", null]],
      question: "close",
    });
  });

  test("a second request while the first's question is shown ends the first with cancel at once", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const first = request(b, { action: "hide" });
    await settled(b);
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);

    expect(host.reports().filter((r) => r.requestId === first).map((r) => [r.phase, r.decision])).toEqual([
      ["asking", null],
      ["done", "cancel"],
    ]);
  });

  test("an accepted asking waits on the person with no deadline: no done however long the question stays up", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "close" });
    await settled(b);
    await vi.advanceTimersByTimeAsync(120_000);
    await settled(b);
    const waited = { reports: host.reports().map((r) => r.phase), question: b.cp.closeView.question?.owner };
    b.cp.answerHostQuestion("keep");
    await settled(b);

    expect({ waited, last: [lastReport().phase, lastReport().decision] }).toEqual({
      waited: { reports: ["asking"], question: "host" },
      last: ["done", "keep_on_device"],
    });
  });

  test("a refused asking needs nothing more: no done for it and no question", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    host.answer("close_preflight_report", () => {
      throw new Error("no pending close-preflight request");
    });
    request(b, { action: "hide" });
    await settled(b);

    expect({ phases: host.reports().map((r) => r.phase), question: b.cp.closeView.question }).toEqual({
      phases: ["asking"],
      question: null,
    });
  });
});

describe("finalize precedence", () => {
  async function reported(tabs: Array<Partial<FileTab>> = [{ content: "unsaved one" }], over: Record<string, unknown> = {}) {
    const b = await boot(tabs);
    request(b, { action: "quit", mode: "report_only", ...over });
    await settled(b);
    return { b, report: lastReport() };
  }

  test("a freeze matched under a foreign barrier is stale before any editor is read", async () => {
    const { b, report } = await reported();
    const hold = vi.fn(() => true);
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold });
    b.barrier.raiseCloseBarrier("other", { kind: "page" });
    try {
      freeze(b, report);
      await settled(b);
      expect({
        replies: host.replies().map((r) => r.status),
        holds: hold.mock.calls.length,
        holder: b.barrier.closeBarrierOp(),
      }).toEqual({ replies: ["stale"], holds: 0, holder: "other" });
    } finally {
      b.barrier.lowerCloseBarrier("other");
      stop();
    }
  });

  test("a step naming another document is ignored with no reply", async () => {
    const { b, report } = await reported();
    freeze(b, report, { documentId: "another-doc" });
    await settled(b);

    expect({ replies: host.replies(), frozen: b.barrier.isPageFrozen() }).toEqual({ replies: [], frozen: false });
  });

  test("resume_and_restore, resume and commit_point are never answered; commit_point restores nothing", async () => {
    const { b, report } = await reported();
    const op = freeze(b, report);
    await settled(b);
    const afterFreeze = host.replies().length;
    step(b, "commit_point", op, { deadHostBackstopMs: 180000 });
    await settled(b);
    const frozenAfterPoint = b.barrier.isPageFrozen();
    step(b, "resume_and_restore", "another-op");
    await settled(b);
    const frozenAfterOther = b.barrier.isPageFrozen();
    step(b, "resume_and_restore", op);
    step(b, "resume_and_restore", op);
    step(b, "resume", op);
    await settled(b);

    expect({
      replies: host.replies().length - afterFreeze,
      frozenAfterPoint,
      frozenAfterOther,
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ replies: 0, frozenAfterPoint: true, frozenAfterOther: true, frozen: false });
  });

  test("a host abort before any freeze sends nothing and leaves the page as it was", async () => {
    const { b } = await reported();
    step(b, "resume_and_restore", "aborted-op");
    await settled(b);

    expect({ replies: host.replies(), frozen: b.barrier.isPageFrozen(), keys: recoveryKeys().length }).toEqual({
      replies: [],
      frozen: false,
      keys: 1,
    });
  });

  test("commit_discard or renew_lease for an operation not frozen, or after a keep freeze, is not-frozen and changes nothing", async () => {
    const { b, report } = await reported();
    const op = freeze(b, report);
    await settled(b);
    step(b, "commit_discard", "other-op", { disarmShortLease: true, deadHostBackstopMs: 180000, expectedDocumentEditRevision: 0, targets: [] });
    step(b, "renew_lease", "other-op", { leaseMs: 6000 });
    step(b, "commit_discard", op, { disarmShortLease: true, deadHostBackstopMs: 180000, expectedDocumentEditRevision: 0, targets: [] });
    step(b, "renew_lease", op, { leaseMs: 6000 });
    await settled(b);

    expect({
      replies: host.replies().slice(1).map((r) => [r.status, r.reasons]),
      frozen: b.barrier.isPageFrozen(),
      keys: recoveryKeys().length,
    }).toEqual({
      replies: [
        ["error", ["not-frozen"]],
        ["error", ["not-frozen"]],
        ["error", ["not-frozen"]],
        ["error", ["not-frozen"]],
      ],
      frozen: true,
      keys: 1,
    });
  });

  test("a freeze with no reportRequestId, or one naming nothing live, is stale", async () => {
    const { b, report } = await reported();
    freeze(b, report, { reportRequestId: undefined });
    freeze(b, report, { reportRequestId: "never-reported" });
    await settled(b);

    expect({ replies: host.replies().map((r) => r.status), frozen: b.barrier.isPageFrozen() }).toEqual({
      replies: ["stale", "stale"],
      frozen: false,
    });
  });

  test("a person's edit since the report is stale, with nothing frozen", async () => {
    const { b, report } = await reported();
    type(b.p, "edited after the report");
    freeze(b, report);
    await settled(b);

    expect({ reply: [lastReply().status, lastReply().shortLeaseDisarmed], frozen: b.barrier.isPageFrozen() }).toEqual({
      reply: ["stale", false],
      frozen: false,
    });
  });

  test("input an editor cannot read at the freeze is stale before any barrier, and the input is kept", async () => {
    const { b, report } = await reported();
    const raised: boolean[] = [];
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {},
      hold: () => {
        raised.push(b.barrier.isPageFrozen());
        return true;
      },
    });
    freeze(b, report);
    await settled(b);
    stop();

    expect({ reply: lastReply().status, raised, frozen: b.barrier.isPageFrozen(), keys: recoveryKeys().length }).toEqual({
      reply: "stale",
      raised: [false],
      frozen: false,
      keys: 1,
    });
  });

  test("a tab newly at risk without a person's edit is stored first, then newly_protected with an updated report", async () => {
    const { b, report } = await reported([{ content: "unsaved one" }, { id: "t2" }]);
    b.p.harness.readTab("t2")!.fileMissing = { path: PATH, fragment: null };
    b.p.flush();
    freeze(b, report);
    await settled(b);
    const reply = lastReply();
    expect(reply.status).toBe("newly_protected");

    expect({
      status: reply.status,
      disarmed: reply.shortLeaseDisarmed,
      updated: (reply.updatedReport as { unconfirmedCount: number }).unconfirmedCount,
      storedFirst: b.p.copies.copyStatus(life(b.p, "t2")).stored,
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ status: "newly_protected", disarmed: false, updated: 2, storedFirst: true, frozen: false });
  });

  test("a person's edit and a newly protected tab together are stale: the edit is judged first", async () => {
    const { b, report } = await reported([{ content: "unsaved one" }, { id: "t2" }]);
    b.p.harness.readTab("t2")!.fileMissing = { path: PATH, fragment: null };
    type(b.p, "edited too");
    freeze(b, report);
    await settled(b);

    expect(lastReply().status).toBe("stale");
  });

  test("a keep freeze stores, disarms, keeps the page frozen and answers frozen_ok with the intersected targets", async () => {
    const { b, report } = await reported([{ content: "unsaved one" }, { id: "t2" }]);
    freeze(b, report);
    await settled(b);
    const reply = lastReply();

    expect({
      status: reply.status,
      disarmed: reply.shortLeaseDisarmed,
      targets: (reply.verifiedTargets as Token[]).map((t) => t.tabLifetimeId),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ status: "frozen_ok", disarmed: true, targets: [life(b.p, "t1")], frozen: true });
  });

  test("a risk set shrunk by sync is no drift: frozen_ok with the remaining targets", async () => {
    const { b, report } = await reported([{ content: "unsaved one" }, { id: "t2", content: "unsaved two" }]);
    const t2 = b.p.harness.readTab("t2")!;
    t2.saved = "unsaved two";
    b.p.flush();
    freeze(b, report);
    await settled(b);

    expect([lastReply().status, (lastReply().verifiedTargets as Token[]).map((t) => t.tabId)]).toEqual(["frozen_ok", ["t1"]]);
  });

  test("an empty discard disarms at once and answers with no targets", async () => {
    const { b, report } = await reported([{}]);
    freeze(b, report, { intent: "discard" });
    await settled(b);

    expect([lastReply().status, lastReply().shortLeaseDisarmed, lastReply().verifiedTargets]).toEqual(["frozen_ok", true, []]);
  });

  test("a copy id rotated by sync or a rekey during the question is not stale", async () => {
    const { b, report } = await reported();
    const tokens = report.tabs as Token[];
    freeze(b, report, { targets: tokens.map(({ needsCopy: _n, ...t }) => ({ ...t, copyId: "rotated", revision: 9 })) });
    await settled(b);

    expect(lastReply().status).toBe("frozen_ok");
  });

  test("a same-id reopen during the question is a new lifetime: never a target, and newly protected at the freeze", async () => {
    const { b, report } = await reported([{ content: "unsaved one" }, { id: "t2" }]);
    const t1 = b.p.harness.readTab("t1")!;
    const reopened = b.p.harness.fileTab({ id: "t2", path: "notes/b.md", content: "reopened, unsaved", saved: SAVED });
    b.p.harness.resetLayout([t1, reopened]);
    b.p.flush();
    freeze(b, report);
    await settled(b);
    const reply = lastReply();
    expect(reply.status).toBe("newly_protected");

    expect({
      status: reply.status,
      tokens: ((reply.updatedReport as { tabs: Token[] }).tabs).map((t) => [t.tabId, t.tabLifetimeId === life(b.p, "t2"), t.needsCopy]),
    }).toEqual({ status: "newly_protected", tokens: [["t1", false, true], ["t2", true, true]] });
  });

  test("a target whose tab closed since the report is stale", async () => {
    const { b, report } = await reported([{ content: "unsaved one" }, { id: "t2" }]);
    b.p.harness.resetLayout([b.p.harness.readTab("t2")!]);
    b.p.flush();
    freeze(b, report);
    await settled(b);

    expect(lastReply().status).toBe("stale");
  });
});

describe("a discard", () => {
  async function discardFrozen() {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "hide" });
    await settled(b);
    b.cp.answerHostQuestion("discard");
    await settled(b);
    const report = lastReport();
    const op = freeze(b, report, { intent: "discard" });
    await settled(b);
    return { b, report, op, targets: lastReply().verifiedTargets as Token[] };
  }

  function commit(b: Booted, op: string, targets: Token[], revision = 0): void {
    step(b, "commit_discard", op, { disarmShortLease: true, deadHostBackstopMs: 180000, expectedDocumentEditRevision: revision, targets });
  }

  test("with targets keeps the short lease and answers frozen_ok without the final proof", async () => {
    const { b, targets } = await discardFrozen();

    expect([lastReply().status, lastReply().shortLeaseDisarmed, targets.length, b.barrier.isPageFrozen()]).toEqual([
      "frozen_ok",
      false,
      1,
      true,
    ]);
  });

  test("commits: the copies removed, the fence armed, discarded_ok with the final proof; a duplicate after a doubt armed gets one more reply of its own, with the targets first verified", async () => {
    const { b, op, targets } = await discardFrozen();
    commit(b, op, targets);
    await settled(b);
    const first = lastReply();
    const before = host.replies().length;
    // The browser freezes the page, which arms a doubt.
    freezePage(b.p);
    const duplicateId = `fin-${nextStep}`;
    commit(b, op, targets);
    await settled(b);
    const again = host.replies().slice(before);

    expect({
      first: [first.status, first.shortLeaseDisarmed, first.verifiedTargets],
      doubt: b.p.copies.doubtArmed(),
      again: again.map((r) => [r.requestId, r.operationId, r.status, r.shortLeaseDisarmed, r.verifiedTargets]),
      ownRequest: duplicateId !== first.requestId,
      keys: recoveryKeys(),
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({
      first: ["discarded_ok", true, targets],
      doubt: true,
      again: [[duplicateId, op, "discarded_ok", true, targets]],
      ownRequest: true,
      keys: [],
      fenced: true,
      frozen: true,
    });
  });

  test("binds the operation before its frozen_ok leaves: a commit the desktop sends from inside that reply's invoke is answered discarded_ok", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "hide" });
    await settled(b);
    b.cp.answerHostQuestion("discard");
    await settled(b);
    const report = lastReport();
    let commits = 0;
    host.answer("close_preflight_finalized", (args) => {
      const sent = (args as { reply: Record<string, unknown> }).reply;
      if (sent.status === "frozen_ok" && commits++ === 0) commit(b, sent.operationId as string, sent.verifiedTargets as Token[], report.documentEditRevision as number);
      return undefined;
    });
    freeze(b, report, { intent: "discard" });
    await settled(b);

    expect({ replies: host.replies().map((r) => [r.status, r.shortLeaseDisarmed]), keys: recoveryKeys() }).toEqual({
      replies: [
        ["frozen_ok", false],
        ["discarded_ok", true],
      ],
      keys: [],
    });
  });

  test("dropped commit_point with the page's JavaScript late past 6 s: removed keys stay removed and the page frozen until resume_and_restore", async () => {
    const { b, op, targets } = await discardFrozen();
    commit(b, op, targets);
    await settled(b);
    vi.advanceTimersByTime(7_000);
    await settled(b);
    const late = { keys: recoveryKeys().length, fenced: b.p.copies.isWriteFenced(life(b.p)), frozen: b.barrier.isPageFrozen() };
    step(b, "resume_and_restore", op);
    await settled(b);

    expect({
      late,
      after: { fenced: b.p.copies.isWriteFenced(life(b.p)), frozen: b.barrier.isPageFrozen(), keys: recoveryKeys().length },
    }).toEqual({ late: { keys: 0, fenced: true, frozen: true }, after: { fenced: false, frozen: false, keys: 1 } });
  });

  test("after discarded_ok, a stray commit naming another operation leaves the freeze and the fence as they are", async () => {
    const { b, op, targets } = await discardFrozen();
    commit(b, op, targets);
    await settled(b);
    commit(b, "another-op", targets);
    await settled(b);

    expect({ reply: [lastReply().status, lastReply().reasons], frozen: b.barrier.isPageFrozen(), fenced: b.p.copies.isWriteFenced(life(b.p)) }).toEqual({
      reply: ["error", ["not-frozen"]],
      frozen: true,
      fenced: true,
    });
  });

  test.each([
    ["resume", (b: Booted, op: string) => step(b, "resume", op)],
    ["the backstop", () => void vi.advanceTimersByTime(180_000)],
    ["a persisted pageshow", () => void window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }))],
  ])("after discarded_ok, %s lifts the freeze, clears every fence and stores every copy again, with no reply", async (_end, end) => {
    const { b, op, targets } = await discardFrozen();
    commit(b, op, targets);
    await settled(b);
    const removed = recoveryKeys().length;
    const replies = host.replies().length;
    end(b, op);
    await settled(b);

    expect({
      removed,
      keys: recoveryKeys().length,
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      frozen: b.barrier.isPageFrozen(),
      replies: host.replies().length - replies,
    }).toEqual({ removed: 0, keys: 1, fenced: false, frozen: false, replies: 0 });
  });

  test("the short lease's expiry restores with the notice; a commit after it is not-frozen and removes nothing", async () => {
    const { b, op, targets } = await discardFrozen();
    vi.advanceTimersByTime(6_000);
    await settled(b);
    const restored = { frozen: b.barrier.isPageFrozen(), status: b.cp.closeView.status };
    commit(b, op, targets);
    await settled(b);

    expect({ restored, reply: [lastReply().status, lastReply().reasons], keys: recoveryKeys().length }).toEqual({
      restored: { frozen: false, status: "Close did not complete; editing has been restored." },
      reply: ["error", ["not-frozen"]],
      keys: 1,
    });
  });

  test("a renew_lease after the short lease expired is not-frozen and re-arms nothing", async () => {
    const { b, op } = await discardFrozen();
    vi.advanceTimersByTime(6_000);
    await settled(b);
    step(b, "renew_lease", op, { leaseMs: 6000 });
    await settled(b);

    expect({ reply: [lastReply().status, lastReply().reasons], frozen: b.barrier.isPageFrozen() }).toEqual({
      reply: ["error", ["not-frozen"]],
      frozen: false,
    });
  });

  test("a commit naming another document is ignored with no reply: nothing removed or fenced, the freeze as it was", async () => {
    const { b, op, targets } = await discardFrozen();
    const replies = host.replies().length;
    step(b, "commit_discard", op, { documentId: "another-doc", disarmShortLease: true, deadHostBackstopMs: 180000, expectedDocumentEditRevision: 0, targets });
    await settled(b);

    expect({
      replies: host.replies().length - replies,
      keys: recoveryKeys().length,
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ replies: 0, keys: 1, fenced: false, frozen: true });
  });

  test("lease expiry is read from the clock before storage is touched, even when its timer has not fired", async () => {
    const { b, op, targets } = await discardFrozen();
    vi.setSystemTime(Date.now() + 6_500);
    commit(b, op, targets);
    await settled(b);

    expect({ reply: lastReply().status, keys: recoveryKeys().length, frozen: b.barrier.isPageFrozen() }).toEqual({
      reply: "error",
      keys: 1,
      frozen: false,
    });
  });

  test("renew_lease at 5 s re-arms from its receipt and answers lease_renewed", async () => {
    const { b, op } = await discardFrozen();
    vi.advanceTimersByTime(5_000);
    step(b, "renew_lease", op, { leaseMs: 6000 });
    await settled(b);
    vi.advanceTimersByTime(5_000);
    await settled(b);

    expect([lastReply().status, b.barrier.isPageFrozen()]).toEqual(["lease_renewed", true]);
  });

  test("renew_lease naming another operation is not-frozen and leaves the frozen one's lease as it was", async () => {
    const { b } = await discardFrozen();
    vi.advanceTimersByTime(5_000);
    step(b, "renew_lease", "some-other-op", { leaseMs: 6000 });
    await settled(b);
    const reply = [lastReply().status, lastReply().reasons];
    vi.advanceTimersByTime(1_000);
    await settled(b);

    expect({ reply, frozen: b.barrier.isPageFrozen() }).toEqual({ reply: ["error", ["not-frozen"]], frozen: false });
  });

  test("with exhausted quota and readable input still goes through to the verified targets and the commit", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "hide" });
    await settled(b);
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    type(b.p, "unsaved, store full");
    b.cp.answerHostQuestion("discard");
    await settled(b);
    const questionAgain = b.cp.closeView.question !== null;
    b.cp.answerHostQuestion("discard");
    await settled(b);
    const op = freeze(b, lastReport(), { intent: "discard" });
    await settled(b);
    const frozenReply = lastReply();
    step(b, "commit_discard", op, {
      disarmShortLease: true,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: lastReport().documentEditRevision,
      targets: frozenReply.verifiedTargets,
    });
    await settled(b);

    expect({ questionAgain, frozen: frozenReply.status, committed: lastReply().status }).toEqual({
      questionAgain: true,
      frozen: "frozen_ok",
      committed: "discarded_ok",
    });
  });

  test("a removal that storage refuses lifts the fences, stores every copy again and answers remove_failed", async () => {
    const { b, op, targets } = await discardFrozen();
    vi.spyOn(Storage.prototype, "removeItem").mockImplementation(() => {});
    commit(b, op, targets);
    await settled(b);

    expect({
      reply: [lastReply().status, lastReply().shortLeaseDisarmed],
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      frozen: b.barrier.isPageFrozen(),
      keys: recoveryKeys().length,
    }).toEqual({ reply: ["remove_failed", false], fenced: false, frozen: false, keys: 1 });
  });

  test("a doubt armed at the commit answers remove_failed naming in-doubt, not disarmed: nothing is removed or fenced, the freeze is lifted and the copy stays", async () => {
    const { b, op, targets } = await discardFrozen();
    const keys = recoveryKeys();
    const bytes = keys.map((k) => localStorage.getItem(k));
    // The browser freezes the page, which arms a doubt.
    freezePage(b.p);
    commit(b, op, targets);
    await settled(b);

    expect({
      doubt: b.p.copies.doubtArmed(),
      reply: [lastReply().status, lastReply().reasons, lastReply().shortLeaseDisarmed],
      kept: keys.map((k, i) => localStorage.getItem(k) === bytes[i]),
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ doubt: true, reply: ["remove_failed", ["in-doubt"], false], kept: [true], fenced: false, frozen: false });
  });

  // The server's own discard or hide of the window reaches the page through
  // its watch, and can come long after the close that caused it. The page
  // then flushes every copy before it leaves.
  const pushes = [["window_discarded"], ["window_hidden"]] as const;

  async function push(b: Booted, command: string): Promise<void> {
    const store = (await import("./store.svelte")) as typeof import("./store.svelte");
    const { sessionWindowId } = (await import("../api/client")) as typeof import("../api/client");
    store.onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command });
    await settled(b);
  }

  test.each(pushes)("the server's %s push heard after discarded_ok stores no copy of the discarded tab again", async (command) => {
    const { b, op, targets } = await discardFrozen();
    commit(b, op, targets);
    await settled(b);
    const committed = lastReply().status;
    await push(b, command);

    expect({ committed, keys: recoveryKeys(), fenced: b.p.copies.isWriteFenced(life(b.p)), frozen: b.barrier.isPageFrozen() }).toEqual({
      committed: "discarded_ok",
      keys: [],
      fenced: true,
      frozen: true,
    });
  });

  test.each(pushes)("the server's %s push on a page frozen for a keep stores a copy storage lost: only the discard's fence stops that flush", async (command) => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "hide" });
    await settled(b);
    b.cp.answerHostQuestion("keep");
    await settled(b);
    freeze(b, lastReport());
    await settled(b);
    const frozen = [lastReply().status, b.barrier.isPageFrozen()];
    for (const key of recoveryKeys()) localStorage.removeItem(key);
    await push(b, command);

    expect({ frozen, texts: recoveryKeys().map((k) => JSON.parse(localStorage.getItem(k)!).text) }).toEqual({
      frozen: ["frozen_ok", true],
      texts: ["unsaved one"],
    });
  });

  test("a person's edit between the freeze and the commit is stale: nothing removed or fenced, the freeze lifted", async () => {
    const { b, op, targets } = await discardFrozen();
    commit(b, op, targets, 99);
    await settled(b);

    expect({ reply: lastReply().status, keys: recoveryKeys().length, frozen: b.barrier.isPageFrozen() }).toEqual({
      reply: "stale",
      keys: 1,
      frozen: false,
    });
  });
});

describe("a keep", () => {
  test("whose copy proof is lost between the accepted report and the freeze answers copy_unavailable, not disarmed, and runs no reload step", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "reload" });
    await settled(b);
    const report = lastReport();
    localStorage.clear();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    reloadMarks = [];
    freeze(b, report);
    await settled(b);

    expect({
      reported: report.decision,
      reply: [lastReply().status, lastReply().shortLeaseDisarmed, lastReply().reasons],
      reloadSteps: reloadMarks,
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ reported: "keep_on_device", reply: ["copy_unavailable", false, ["quota"]], reloadSteps: [], frozen: false });
  });

  test("whose copy proof is lost at the freeze says why on the status line, while a freeze that is only stale says nothing", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "reload" });
    await settled(b);
    freeze(b, lastReport(), { expectedDocumentEditRevision: 99 });
    await settled(b);
    const stale = { reply: lastReply().status, status: b.cp.closeView.status };
    request(b, { action: "reload" });
    await settled(b);
    const report = lastReport();
    localStorage.clear();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    freeze(b, report);
    await settled(b);

    expect({ stale, reply: lastReply().status, status: b.cp.closeView.status, frozen: b.barrier.isPageFrozen() }).toEqual({
      stale: { reply: "stale", status: null },
      reply: "copy_unavailable",
      status: "Recovery copy not kept: this device's storage is full.",
      frozen: false,
    });
  });

  test("after quota frees, the next round's keep freeze holds", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    localStorage.clear();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    freeze(b, lastReport());
    await settled(b);
    const full = lastReply().status;
    writeFault = null;
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    freeze(b, lastReport());
    await settled(b);

    expect({ full, freed: lastReply().status, frozen: b.barrier.isPageFrozen() }).toEqual({
      full: "copy_unavailable",
      freed: "frozen_ok",
      frozen: true,
    });
  });
});

describe("a host operation's end", () => {
  async function keptFrozen() {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    const op = freeze(b, lastReport());
    await settled(b);
    return { b, op };
  }

  test("the 180 s backstop restores a frozen host operation with the notice and no reply", async () => {
    const { b } = await keptFrozen();
    const replies = host.replies().length;
    vi.advanceTimersByTime(180_000);
    await settled(b);

    expect({ frozen: b.barrier.isPageFrozen(), replies: host.replies().length - replies, status: b.cp.closeView.status }).toEqual({
      frozen: false,
      replies: 0,
      status: "Close did not complete; editing has been restored.",
    });
  });

  test("resume_and_restore cancels the backstop, so no second restore comes later, and shows no notice", async () => {
    const { b, op } = await keptFrozen();
    step(b, "resume_and_restore", op);
    await settled(b);
    b.cp.dismissCloseStatus();
    vi.advanceTimersByTime(200_000);
    await settled(b);

    expect({ frozen: b.barrier.isPageFrozen(), status: b.cp.closeView.status }).toEqual({ frozen: false, status: null });
  });

  test("a persisted pageshow while a host operation is frozen restores it, with no reply", async () => {
    const { b } = await keptFrozen();
    const replies = host.replies().length;
    window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }));
    await settled(b);

    expect({ frozen: b.barrier.isPageFrozen(), replies: host.replies().length - replies }).toEqual({ frozen: false, replies: 0 });
    void pageshow;
  });

  test("a new operation's freeze matched to a newer report replaces a page left frozen by a lost abort, with no reply to the older", async () => {
    const { b, op } = await keptFrozen();
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    const replies = host.replies().length;
    freeze(b, lastReport(), { operationId: "op-newer" });
    await settled(b);
    step(b, "resume_and_restore", op);
    await settled(b);

    expect({
      replies: host.replies().slice(replies).map((r) => [r.operationId, r.status]),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ replies: [["op-newer", "frozen_ok"]], frozen: true });
  });
});

describe("collisions with a local close", () => {
  test("a host request during a local close in the desktop's hands reports cancel, installs no receipt, and its freeze is stale", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const answer = deferred<string>();
    host.answer("prepare_window_close", () => ({
      id: "dec-1",
      last_shown: false,
      other_sessions: 0,
      terminal_exit: false,
      close_redirects_to_host: false,
      hide_consequence: "departing",
    }));
    host.answer("answer_window_close", () => answer.promise);
    b.cp.beginWindowClose({ source: "red-dot" });
    vi.advanceTimersByTime(0);
    await settled(b);
    b.cp.answerWindowQuestion("discard");
    await settled(b);
    request(b, { action: "quit", mode: "interactive" });
    await settled(b);
    const report = lastReport();
    freeze(b, report);
    await settled(b);

    expect({ decision: report.decision, reply: lastReply().status }).toEqual({ decision: "cancel", reply: "stale" });
    answer.resolve("kept");
    await settled(b);
  });

  test.each([["report_only"], ["drain_only"]])(
    "a %s request during a local close in the desktop's hands reports the page as it is with no decision, installs no receipt, and its freeze is stale",
    async (mode) => {
      const b = await boot([{ content: "unsaved one" }]);
      const answer = deferred<string>();
      host.answer("prepare_window_close", () => ({
        id: "dec-1",
        last_shown: false,
        other_sessions: 0,
        terminal_exit: false,
        close_redirects_to_host: false,
        hide_consequence: "departing",
      }));
      host.answer("answer_window_close", () => answer.promise);
      b.cp.beginWindowClose({ source: "red-dot" });
      vi.advanceTimersByTime(0);
      await settled(b);
      b.cp.answerWindowQuestion("discard");
      await settled(b);
      const requestId = request(b, { action: "quit", mode });
      await settled(b);
      const report = lastReport();
      freeze(b, report);
      await settled(b);

      expect({
        report: [report.requestId, report.phase, report.decision, report.unconfirmedCount],
        reply: lastReply().status,
        frozen: b.barrier.isPageFrozen(),
      }).toEqual({ report: [requestId, "done", null, 1], reply: "stale", frozen: true });
      answer.resolve("kept");
      await settled(b);
    },
  );

  test("a host request during an unfrozen local question resolves it as Keep editing and proceeds", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    host.answer("prepare_window_close", () => ({
      id: "dec-1",
      last_shown: false,
      other_sessions: 0,
      terminal_exit: false,
      close_redirects_to_host: false,
      hide_consequence: "departing",
    }));
    b.cp.beginWindowClose({ source: "red-dot" });
    await settled(b);
    const localQuestion = b.cp.closeView.question?.owner;
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);

    expect({ localQuestion, question: b.cp.closeView.question, report: lastReport().decision }).toEqual({
      localQuestion: "local",
      question: null,
      report: null,
    });
  });
});

describe("a reload freeze", () => {
  test("runs the departure steps once, after its checks pass and before its reply, and never sends an edit", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const order: string[] = [];
    const sends: string[] = [];
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => sends.push("t1"), hold: () => false });
    request(b, { action: "reload" });
    await settled(b);
    sends.length = 0;
    reloadMarks = order;
    host.answer("close_preflight_finalized", () => {
      order.push("reply");
    });
    freeze(b, lastReport());
    await settled(b);
    stop();

    expect({ order, sends, reply: lastReply().status }).toEqual({ order: ["session", "reply"], sends: [], reply: "frozen_ok" });
  });

  test.each([
    ["the host's restore", (b: Booted, op: string) => step(b, "resume_and_restore", op)],
    ["the backstop", () => void vi.advanceTimersByTime(180_000)],
    ["a persisted pageshow", () => void window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }))],
  ])("reserves the page's copy for its next load, and %s, which keeps the page, takes the reservation back", async (_name, restore) => {
    const b = await boot([{ content: "unsaved one" }]);
    const reserved = (): string[] => Object.keys(localStorage).filter((k) => k.startsWith("chan:recovery-reload:"));
    const id = b.p.copies.copyFieldsOf(life(b.p)).copyId;
    request(b, { action: "reload" });
    await settled(b);
    const op = freeze(b, lastReport());
    await settled(b);
    const frozen = { reply: lastReply().status, reserved: reserved() };
    restore(b, op);
    await settled(b);

    expect({ frozen, restored: { reserved: reserved(), frozen: b.barrier.isPageFrozen() } }).toEqual({
      frozen: { reply: "frozen_ok", reserved: [`chan:recovery-reload:${id}`] },
      restored: { reserved: [], frozen: false },
    });
  });

  test("a freeze for a report that is not a reload runs no departure step", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    reloadMarks = [];
    freeze(b, lastReport());
    await settled(b);

    expect({ marks: reloadMarks, reply: lastReply().status }).toEqual({ marks: [], reply: "frozen_ok" });
  });
});

describe("what a close reads of an editor's input", () => {
  test.each([
    ["keeps input it could not read", (): boolean => true],
    ["throws", (): boolean => {
      throw new Error("the hold failed");
    }],
  ])("a clean tab whose editor's hold %s is reported at risk for its input, its copy not kept", async (_name, hold) => {
    const b = await boot();
    vi.spyOn(console, "error").mockImplementation(() => {});
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold });
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    stop();
    const report = lastReport();

    expect({
      count: report.unconfirmedCount,
      stored: report.allCopiesStored,
      reasons: report.copyFailureReasons,
      needsCopy: (report.tabs as Token[]).map((t) => t.needsCopy),
      uncaptured: b.p.copies.inputUncaptured(life(b.p)),
    }).toEqual({ count: 1, stored: false, reasons: ["input"], needsCopy: [true], uncaptured: true });
  });

  test("a clean tab whose editor's hold reads all of its input is reported with nothing at risk", async () => {
    const b = await boot();
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => false });
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    stop();

    expect([lastReport().unconfirmedCount, lastReport().allCopiesStored, lastReport().copyFailureReasons]).toEqual([0, true, []]);
  });

  test("input a hold hands to the page through a pending Svelte update is in the page before a freeze reads it: the freeze is stale, with nothing frozen", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const { pendingUpdate } = (await import("../__tests__/pendingUpdate.svelte")) as typeof import("../__tests__/pendingUpdate.svelte");
    const update = pendingUpdate((text) => b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t1")!, text));
    onTestFinished(update.stop);
    let armed = false;
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {},
      hold: () => {
        if (armed) update.queue("typed as the freeze came");
        armed = false;
        return false;
      },
    });
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    const report = lastReport();
    armed = true;
    freeze(b, report);
    // Read in the freeze's own turn, before anything else flushes Svelte.
    const atFreeze = { reply: lastReply().status, text: b.p.harness.readTab("t1")!.content, frozen: b.barrier.isPageFrozen() };
    await settled(b);
    stop();

    expect({ reported: report.unconfirmedCount, atFreeze }).toEqual({
      reported: 1,
      atFreeze: { reply: "stale", text: "typed as the freeze came", frozen: false },
    });
  });

  test("a freeze whose hold hands the page nothing holds: frozen_ok behind the barrier", async () => {
    const b = await boot([{ content: "unsaved one" }]);
    const { pendingUpdate } = (await import("../__tests__/pendingUpdate.svelte")) as typeof import("../__tests__/pendingUpdate.svelte");
    const update = pendingUpdate((text) => b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t1")!, text));
    onTestFinished(update.stop);
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => false });
    request(b, { action: "quit", mode: "report_only" });
    await settled(b);
    freeze(b, lastReport());
    const atFreeze = { reply: lastReply().status, frozen: b.barrier.isPageFrozen() };
    await settled(b);
    stop();

    expect(atFreeze).toEqual({ reply: "frozen_ok", frozen: true });
  });
});
