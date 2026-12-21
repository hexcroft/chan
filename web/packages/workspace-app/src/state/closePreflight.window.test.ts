// @vitest-environment jsdom
//
// The window's own close and hide through the close controller: the drain
// and the desktop's decision, the question and its buttons, the capture
// check just before the answer (input, a page that moved, copies not kept),
// the gate receipt and the five outcomes of a Close and of a burial Hide,
// the live Hide that freezes nothing, and the handoffs to the host's own
// question with their two cancellation branches.
//
// A fake desktop answers each invoke; a test plays the desktop's freeze on
// the page by dispatching the finalize step the desktop would send for the
// answer's `finalize`. Fake timers run the 6000 ms gate, the 15 s commit
// window and the 180 s backstop.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred, fakeHost, microtasks, OLDER_COMMANDS, type Deferred, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, recoveryKeys, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type Barrier = typeof import("./closeBarrier.svelte");
type CloseStateModule = typeof import("./closeState.svelte");

const PATH = "notes/a.md";
const SAVED = "saved\n";

let manager: FakeLockManager;
let host: FakeHost;
let writeFault: ((key: string) => DOMException | undefined) | null = null;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  writeFault = null;
  vi.useFakeTimers();
  const realSet = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    const fault = writeFault?.(key);
    if (fault !== undefined) throw fault;
    realSet.call(this, key, value);
  });
});

afterEach(async () => {
  const cp = (await import("./closePreflight.svelte")) as Controller;
  cp.resetClosePreflightForTests();
  const state = (await import("./closeState.svelte")) as CloseStateModule;
  state.setKeepPolicyForTests(null);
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
  state: CloseStateModule;
  docId: string;
}

let nextDecision = 1;

/// The desktop's decision for a window with the native join.
function decision(over: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: `dec-${nextDecision++}`,
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "departing",
    ...over,
  };
}

async function boot(
  tabs: Array<Partial<FileTab>> = [{ content: "unsaved one" }],
  over: { decision?: Record<string, unknown>; commands?: string[] | null } = {},
): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout(
    tabs.map((t, i) => p.harness.fileTab({ id: `t${i + 1}`, path: PATH, content: SAVED, saved: SAVED, ...t })),
  );
  p.flush();
  host = fakeHost(over.commands === undefined ? {} : { commands: over.commands });
  host.answer("prepare_window_close", () => decision(over.decision));
  const cp = (await import("./closePreflight.svelte")) as Controller;
  const barrier = (await import("./closeBarrier.svelte")) as Barrier;
  const state = (await import("./closeState.svelte")) as CloseStateModule;
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  return { p, cp, barrier, state, docId: cp.closeDocumentId()! };
}

function life(p: Page, id = "t1"): string {
  return p.harness.readTab(id)!.tabLifetimeId;
}

function type(p: Page, text: string, id = "t1"): void {
  p.tabs.setTabContentByPerson(p.harness.readTab(id)!, text);
  p.flush();
}

async function settled(b: Booted): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
}

function buttons(b: Booted): string[] | undefined {
  return b.cp.closeView.question?.buttons.map((x) => x.id);
}

/// Start a red-dot close and let it reach its question.
async function asked(b: Booted, request: Record<string, unknown> = {}): Promise<void> {
  expect(b.cp.beginWindowClose({ source: "red-dot", ...request })).toBe("started");
  await settled(b);
}

type Finalize = {
  documentId: string;
  intent: string;
  expectedDocumentEditRevision: number;
  expectedProtectedTabLifetimeIds: string[];
  targets: Array<Record<string, unknown>>;
};
type Answer = {
  decision: string;
  occupancy: string;
  close?: boolean;
  documentEditRevision?: number;
  finalize?: Finalize;
  expectedConsequence?: string;
};

/// Holds the desktop's answer to `cmd` open, recording each call.
function holdAnswer(cmd: string): { calls: Answer[]; answer: Deferred<unknown> } {
  const answer = deferred<unknown>();
  const calls: Answer[] = [];
  host.answer(cmd, (args) => {
    calls.push(args as Answer);
    return answer.promise;
  });
  return { calls, answer };
}

let nextStep = 1;

/// The desktop's freeze for a window close it admitted, naming the gate.
function gateFreeze(b: Booted, call: Answer, operationId = `op-${nextStep}`, over: Record<string, unknown> = {}): string {
  const f = call.finalize!;
  host.finalize({
    operationId,
    requestId: `fin-${nextStep++}`,
    documentId: b.docId,
    action: "freeze_and_verify",
    reportRequestId: call.decision,
    intent: f.intent,
    disarmShortLease: f.intent === "keep_on_device",
    leaseMs: 6000,
    deadHostBackstopMs: 180000,
    expectedDocumentEditRevision: f.expectedDocumentEditRevision,
    expectedProtectedTabLifetimeIds: f.expectedProtectedTabLifetimeIds,
    targets: f.targets,
    ...over,
  });
  return operationId;
}

function step(b: Booted, action: string, operationId: string, over: Record<string, unknown> = {}): void {
  host.finalize({ operationId, requestId: `fin-${nextStep++}`, documentId: b.docId, action, ...over });
}

function lastReply(): Record<string, unknown> {
  const all = host.replies();
  return all[all.length - 1]!;
}

const persistedPageshow = () => window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }));

describe("starting a window close", () => {
  test("drains, prepares with the page's occupancy and edit revision, then asks with the edit section", async () => {
    const b = await boot();
    await asked(b);
    const prepare = host.sent("prepare_window_close")[0] as Record<string, unknown>;

    expect({
      prepare: [typeof prepare.occupancy, prepare.terminalExit, prepare.documentEditRevision],
      stored: b.p.copies.copyStatus(life(b.p)).stored,
      buttons: buttons(b),
      atRisk: b.cp.closeView.question?.atRisk.map((t) => t.tabId),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({
      prepare: ["string", false, 0],
      stored: true,
      buttons: ["keep-editing", "keep", "hide", "discard"],
      atRisk: ["t1"],
      frozen: false,
    });
  });

  test("with nothing at risk shows the plain overlay, Cancel first", async () => {
    const b = await boot([{}]);
    await asked(b, { tmuxSessionId: "s-1" });

    expect(buttons(b)).toEqual(["cancel", "hide", "close", "detach"]);
  });

  test("the question has no budget: it stays up however long the person takes, and its answer still goes", async () => {
    const b = await boot();
    await asked(b);
    const serial = b.cp.closeView.question!.serial;
    await vi.advanceTimersByTimeAsync(120_000);
    await settled(b);
    const waited = { serial: b.cp.closeView.question?.serial, answers: host.sent("answer_window_close").length, frozen: b.barrier.isPageFrozen() };
    const close = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("keep");
    await settled(b);

    expect({ waited, intent: close.calls[0]?.finalize?.intent }).toEqual({ waited: { serial, answers: 0, frozen: false }, intent: "keep_on_device" });
    close.answer.resolve("kept");
    await settled(b);
  });

  test("a second red dot while the question is up starts nothing", async () => {
    const b = await boot();
    await asked(b);

    expect({ again: b.cp.beginWindowClose({ source: "red-dot" }), prepares: host.sent("prepare_window_close").length }).toEqual({
      again: "busy",
      prepares: 1,
    });
  });

  test("a null decision on the desktop never closes unguarded: a status line and no answer", async () => {
    const b = await boot();
    host.answer("prepare_window_close", () => null);
    b.cp.beginWindowClose({ source: "explicit" });
    await settled(b);

    expect({ status: b.cp.closeView.status, answers: host.sent("answer_window_close"), question: b.cp.closeView.question }).toEqual({
      status: "close unavailable: the app did not prepare this window's close",
      answers: [],
      question: null,
    });
  });

  test("an app known to predate the preflight keeps the older flow, and one the page could not read refuses with a status line", async () => {
    const legacy = await boot(undefined, { commands: OLDER_COMMANDS });
    const legacyStart = legacy.cp.beginWindowClose({ source: "red-dot" });
    legacy.cp.resetClosePreflightForTests();
    host.remove();
    closePages();
    const unknown = await boot(undefined, { commands: null });
    const unknownStart = unknown.cp.beginWindowClose({ source: "red-dot" });

    expect({ legacyStart, unknownStart, status: unknown.cp.closeView.status, prepares: host.sent("prepare_window_close") }).toEqual({
      legacyStart: "legacy",
      unknownStart: "refused",
      status: "the app has not confirmed this window yet, so it was not closed; try again in a moment",
      prepares: [],
    });
  });

  test("a clean close of a window that is not the last shown asks nothing and closes through the gate", async () => {
    const b = await boot([{}]);
    const close = holdAnswer("answer_window_close");
    b.cp.beginWindowClose({ source: "explicit" });
    await settled(b);

    expect({
      question: b.cp.closeView.question,
      finalize: close.calls[0]?.finalize && [close.calls[0].finalize.intent, close.calls[0].finalize.expectedProtectedTabLifetimeIds],
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ question: null, finalize: ["keep_on_device", []], frozen: true });
    close.answer.resolve("kept");
    await settled(b);
  });

  test("a terminal exit with other content answers keep and asks nothing", async () => {
    const b = await boot([{}]);
    b.cp.beginWindowClose({ source: "terminal-exit" });
    await settled(b);

    expect({ answers: host.sent("answer_window_close").map((a) => (a as Answer).close), question: b.cp.closeView.question }).toEqual({
      answers: [false],
      question: null,
    });
  });

  test.each([
    ["a page nobody edited, whose revision is 0", false],
    ["an edited page", true],
  ])("a terminal exit with other content on %s is kept with the edit revision its decision was prepared for, and the desktop lets go of the exit", async (_name, edited) => {
    const b = await boot([{}]);
    if (edited) type(b.p, "edited before the exit");
    host.answer("prepare_window_close", () => decision({ terminal_exit: true }));
    b.cp.beginWindowClose({ source: "terminal-exit" });
    await settled(b);
    const prepared = (host.sent("prepare_window_close").at(-1) as { documentEditRevision: number }).documentEditRevision;
    const keep = host.sent("answer_window_close").at(-1) as Answer;
    const id = `dec-${nextDecision - 1}`;

    expect({
      revisionMoved: prepared > 0,
      keep: [keep.decision, keep.close, keep.documentEditRevision],
      keeps: host.keeps(),
      exitsLetGo: host.exitsConsumed(),
      question: b.cp.closeView.question,
    }).toEqual({ revisionMoved: edited, keep: [id, false, prepared], keeps: [id], exitsLetGo: [id], question: null });
  });

  test("Cancel on a terminal exit's question keeps with the revision 0 its decision was prepared for, and the desktop lets go of the exit", async () => {
    const b = await boot([]);
    host.answer("prepare_window_close", () => decision({ terminal_exit: true, last_shown: true }));
    b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true });
    await settled(b);
    const offered = buttons(b);
    b.cp.answerWindowQuestion("cancel");
    await settled(b);
    const keep = host.sent("answer_window_close").at(-1) as Answer;
    const id = `dec-${nextDecision - 1}`;

    expect({
      offered,
      keep: [keep.decision, keep.close, keep.documentEditRevision],
      keeps: host.keeps(),
      exitsLetGo: host.exitsConsumed(),
      phase: b.cp.closeView.phase,
    }).toEqual({ offered: ["cancel", "close"], keep: [id, false, 0], keeps: [id], exitsLetGo: [id], phase: "idle" });
  });

  test("Keep editing on an edited page keeps with the edit revision its decision was prepared for", async () => {
    const b = await boot([{}]);
    type(b.p, "edited before the red dot");
    await asked(b);
    const prepared = (host.sent("prepare_window_close").at(-1) as { documentEditRevision: number }).documentEditRevision;
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    const keep = host.sent("answer_window_close").at(-1) as Answer;
    const id = `dec-${nextDecision - 1}`;

    expect({ revisionMoved: prepared > 0, keep: [keep.decision, keep.close, keep.documentEditRevision], keeps: host.keeps() }).toEqual({
      revisionMoved: true,
      keep: [id, false, prepared],
      keeps: [id],
    });
  });

  test("the terminal exit asked at boot, while the desktop has not said one is pending, drains nothing and leaves a tab's close free to ask", async () => {
    const b = await boot();
    const { api } = (await import("../api/client")) as typeof import("../api/client");
    vi.spyOn(api, "write").mockRejectedValue(new Error("disk full"));
    const notify = (await import("./notify.svelte")) as typeof import("./notify.svelte");
    const notices: string[] = [];
    notify.setNotifyHandler((msg) => notices.push(msg));
    const flushes: string[] = [];
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => void flushes.push("send"), hold: () => (flushes.push("hold"), false) });
    const exit = deferred<unknown>();
    host.answer("prepare_window_close", (args) => ((args as { terminalExit?: boolean }).terminalExit ? exit.promise : decision()));
    expect(b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true })).toBe("started");
    await settled(b);
    const probe = { flushes: [...flushes], phase: b.cp.closeView.phase };
    const closing = b.p.tabs.closeTab("pane-test", "t1");
    await settled(b);
    const tabAsks = b.p.confirm.confirmState.open;
    if (tabAsks) b.p.confirm.resolveConfirm(false);
    await closing;
    exit.resolve(null);
    await settled(b);
    stop();

    expect({ probe, tabAsks, notices, open: b.p.harness.readTab("t1") !== undefined, phase: b.cp.closeView.phase }).toEqual({
      probe: { flushes: [], phase: "idle" },
      tabAsks: true,
      notices: [],
      open: true,
      phase: "idle",
    });
  });

  test("a second terminal exit while the desktop is still asked about the first is busy and asks nothing", async () => {
    const b = await boot();
    const exit = deferred<unknown>();
    host.answer("prepare_window_close", () => exit.promise);
    const first = b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true });
    await settled(b);
    const second = b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true });
    await settled(b);
    const prepares = host.sent("prepare_window_close").length;
    exit.resolve(null);
    await settled(b);

    expect({ first, second, prepares, phase: b.cp.closeView.phase }).toEqual({ first: "started", second: "busy", prepares: 1, phase: "idle" });
  });

  test("a terminal exit the desktop says is pending while a tab's close holds the page is left to the desktop", async () => {
    const b = await boot();
    const { api } = (await import("../api/client")) as typeof import("../api/client");
    vi.spyOn(api, "write").mockRejectedValue(new Error("disk full"));
    const exit = deferred<unknown>();
    host.answer("prepare_window_close", () => exit.promise);
    expect(b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true })).toBe("started");
    await settled(b);
    const closing = b.p.tabs.closeTab("pane-test", "t1");
    await settled(b);
    const tabAsks = b.p.confirm.confirmState.open;
    exit.resolve(decision({ terminal_exit: true }));
    await settled(b);
    const windowQuestion = b.cp.closeView.question;
    if (tabAsks) b.p.confirm.resolveConfirm(true);
    await closing;
    const closed = b.p.harness.readTab("t1") === undefined;

    expect({ tabAsks, windowQuestion, closed, answers: host.sent("answer_window_close"), prepares: host.sent("prepare_window_close").length }).toEqual({
      tabAsks: true,
      windowQuestion: null,
      closed: true,
      answers: [],
      prepares: 1,
    });
  });

  test.each([
    ["reads as the desktop was told, goes on with that decision", false, ["prepare", "hold", "send", "hold"]],
    ["moved while it drained, asks the desktop again", true, ["prepare", "hold", "send", "hold", "prepare"]],
  ])("a terminal exit the desktop says is pending drains after the decision, and a page that %s", async (_name, lands, order) => {
    const b = await boot();
    const events: string[] = [];
    let landed = !lands;
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => void events.push("send"),
      hold: () => {
        events.push("hold");
        // A key the editor held lands as the drain reads it.
        if (!landed) {
          landed = true;
          b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t1")!, "landed while draining");
        }
        return false;
      },
    });
    host.answer("prepare_window_close", () => {
      events.push("prepare");
      return decision({ terminal_exit: true });
    });
    expect(b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true })).toBe("started");
    await settled(b);
    stop();
    const prepares = host.sent("prepare_window_close") as Array<{ documentEditRevision: number }>;
    const answers = host.sent("answer_window_close") as Answer[];

    expect({
      events,
      revisionMoved: prepares.length === 2 && prepares[1]!.documentEditRevision > prepares[0]!.documentEditRevision,
      answers: answers.map((a) => [a.close, a.decision === `dec-${nextDecision - 1}`]),
      phase: b.cp.closeView.phase,
    }).toEqual({ events: order, revisionMoved: lands, answers: [[false, true]], phase: "idle" });
  });

  test("a terminal exit whose page moved while it drained, asked again with no exit pending any more, ends with nothing said", async () => {
    const b = await boot();
    let landed = false;
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {},
      hold: () => {
        // A key the editor held lands as the drain reads it.
        if (!landed) {
          landed = true;
          b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t1")!, "landed while draining");
        }
        return false;
      },
    });
    let prepares = 0;
    host.answer("prepare_window_close", () => (++prepares === 1 ? decision({ terminal_exit: true }) : null));
    expect(b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true })).toBe("started");
    await settled(b);
    stop();

    expect({
      prepares,
      status: b.cp.closeView.status,
      question: b.cp.closeView.question,
      answers: host.sent("answer_window_close"),
      phase: b.cp.closeView.phase,
    }).toEqual({ prepares: 2, status: null, question: null, answers: [], phase: "idle" });
  });
});

describe("a continuation of a close no longer current", () => {
  test("does nothing: an answer of closed after the no-proof restore leaves the page live", async () => {
    const b = await boot();
    await asked(b);
    const gate = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("keep");
    await settled(b);
    vi.advanceTimersByTime(6_000);
    await settled(b);
    gate.answer.resolve("closed");
    await settled(b);

    expect({ phase: b.cp.closeView.phase, frozen: b.barrier.isPageFrozen() }).toEqual({ phase: "idle", frozen: false });
  });
});

describe("a desktop without the native join", () => {
  const unjoined = { close_redirects_to_host: undefined, hide_consequence: undefined };

  test("asks with the sentence that the copy stays, and its Close removes no copy and freezes nothing", async () => {
    const b = await boot(undefined, { decision: unjoined });
    await asked(b);
    const sentence = b.cp.closeView.question?.sentence;
    const close = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("discard");
    await settled(b);
    const frozen = b.barrier.isPageFrozen();
    close.answer.resolve("closed");
    await settled(b);

    expect({ sentence, finalize: close.calls[0]?.finalize, frozen, keys: recoveryKeys().length, phase: b.cp.closeView.phase }).toEqual({
      sentence: "Its recovery copy stays on this device until you discard it.",
      finalize: undefined,
      frozen: false,
      keys: 1,
      phase: "departed",
    });
  });

  test("its Hide keeps the flush, store and plain hide with no barrier", async () => {
    const b = await boot(undefined, { decision: unjoined });
    await asked(b);
    const sends: string[] = [];
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => sends.push("t1"), hold: () => false });
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    stop();

    expect({ hides: host.sent("hide_window_from_close_confirm"), sends, frozen: b.barrier.isPageFrozen() }).toEqual({
      hides: [undefined],
      sends: ["t1"],
      frozen: false,
    });
  });
});

describe("the capture check at the answer", () => {
  test("Cancel resolves at once while a hold keeps failing: no hold, no barrier, no close", async () => {
    const b = await boot();
    await asked(b);
    const holds: number[] = [];
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => (holds.push(1), true) });
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    stop();

    expect({
      holds: holds.length,
      question: b.cp.closeView.question,
      closes: host.sent("answer_window_close").map((a) => (a as Answer).close),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ holds: 0, question: null, closes: [false], frozen: false });
  });

  test("an answer is taken once: another given from inside its capture check, or a second click after it, starts nothing", async () => {
    const b = await boot();
    await asked(b);
    const close = holdAnswer("answer_window_close");
    let holds = 0;
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {},
      hold: () => {
        holds += 1;
        b.cp.answerWindowQuestion("keep");
        return false;
      },
    });
    b.cp.answerWindowQuestion("discard");
    b.cp.answerWindowQuestion("keep");
    await settled(b);
    stop();

    expect({ holds, intents: close.calls.map((c) => c.finalize?.intent) }).toEqual({ holds: 1, intents: ["discard"] });
    close.answer.resolve("kept");
    await settled(b);
  });

  test("input an editor cannot read returns the question with the input sentence, before any barrier", async () => {
    const b = await boot();
    await asked(b);
    const raised: boolean[] = [];
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {},
      hold: () => (raised.push(b.barrier.isPageFrozen()), true),
    });
    b.cp.answerWindowQuestion("discard");
    await settled(b);
    stop();

    expect({
      raised,
      sentence: b.cp.closeView.question?.sentence,
      answers: host.sent("answer_window_close"),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({
      raised: [false],
      sentence: "Recovery copy may be missing your latest input: the editor could not read it in time.",
      answers: [],
      frozen: false,
    });
  });

  test("an edit after the question lowers the barrier and asks again with a new decision", async () => {
    const b = await boot();
    await asked(b);
    const first = b.cp.closeView.question!.serial;
    type(b.p, "typed while asked");
    b.cp.answerWindowQuestion("discard");
    await settled(b);

    expect({
      prepares: host.sent("prepare_window_close").length,
      newQuestion: b.cp.closeView.question!.serial > first,
      answers: host.sent("answer_window_close"),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ prepares: 2, newQuestion: true, answers: [], frozen: false });
  });

  test("input a hold hands to the page through a pending Svelte update lands before the answer is checked: the page moved, so it asks again and the desktop hears no answer", async () => {
    const b = await boot();
    const { pendingUpdate } = (await import("../__tests__/pendingUpdate.svelte")) as typeof import("../__tests__/pendingUpdate.svelte");
    const update = pendingUpdate((text) => b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t1")!, text));
    let armed = false;
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {},
      hold: () => {
        if (armed) update.queue("typed as the answer came");
        armed = false;
        return false;
      },
    });
    await asked(b);
    const first = b.cp.closeView.question!.serial;
    armed = true;
    b.cp.answerWindowQuestion("discard");
    // Read in the answer's own turn, before anything else flushes Svelte.
    const atAnswer = { text: b.p.harness.readTab("t1")!.content, frozen: b.barrier.isPageFrozen() };
    await settled(b);
    stop();
    update.stop();

    expect({
      atAnswer,
      prepares: host.sent("prepare_window_close").length,
      newQuestion: (b.cp.closeView.question?.serial ?? first) > first,
      answers: host.sent("answer_window_close"),
    }).toEqual({ atAnswer: { text: "typed as the answer came", frozen: false }, prepares: 2, newQuestion: true, answers: [] });
  });

  test("an edit made while the question is up is stored before the question is asked again: Keep and Hide stay offered and no storage failure is claimed", async () => {
    const b = await boot();
    await asked(b);
    const first = b.cp.closeView.question!.serial;
    type(b.p, "typed while asked");
    const pending = b.p.copies.copyStatus(life(b.p)).stored;
    b.cp.answerWindowQuestion("keep");
    await settled(b);

    expect({
      pending,
      newQuestion: b.cp.closeView.question!.serial > first,
      buttons: buttons(b),
      sentence: b.cp.closeView.question?.sentence,
      stored: b.p.copies.copyStatus(life(b.p)).stored,
    }).toEqual({
      pending: false,
      newQuestion: true,
      buttons: ["keep-editing", "keep", "hide", "discard"],
      sentence: null,
      stored: true,
    });
  });

  test("Close on a question with nothing at risk finalizes as a keep", async () => {
    const b = await boot([{}]);
    await asked(b);
    const close = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("close");
    await settled(b);

    expect([close.calls[0]?.finalize?.intent, close.calls[0]?.finalize?.expectedProtectedTabLifetimeIds]).toEqual(["keep_on_device", []]);
    close.answer.resolve("kept");
    await settled(b);
  });

  test("an answer given while the capture check runs is ignored: the desktop hears one answer", async () => {
    const b = await boot();
    await asked(b);
    let reentered = false;
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {},
      hold: () => {
        if (!reentered) {
          reentered = true;
          b.cp.answerWindowQuestion("discard");
        }
        return false;
      },
    });
    const close = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("discard");
    await settled(b);
    stop();

    expect({ reentered, answers: close.calls.length }).toEqual({ reentered: true, answers: 1 });
    close.answer.resolve("kept");
    await settled(b);
  });

  test("a pane split while the question is up is a changed window: it asks again with a new decision", async () => {
    const b = await boot();
    await asked(b);
    expect(b.p.tabs.splitPane(b.p.tabs.layout.activePaneId, "row")).not.toBeNull();
    b.p.flush();
    b.cp.answerWindowQuestion("discard");
    await settled(b);

    expect({ prepares: host.sent("prepare_window_close").length, answers: host.sent("answer_window_close") }).toEqual({
      prepares: 2,
      answers: [],
    });
  });

  test("a pane split before a Hide on a clean window no longer the last shown asks again: the drift never becomes a close taken without asking", async () => {
    const b = await boot([{}], { decision: { last_shown: true } });
    expect(b.cp.beginWindowClose({ source: "explicit" })).toBe("started");
    await settled(b);
    const first = b.cp.closeView.question?.serial;
    expect(b.p.tabs.splitPane(b.p.tabs.layout.activePaneId, "row")).not.toBeNull();
    b.p.flush();
    host.answer("prepare_window_close", () => decision({ last_shown: false }));
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({
      asked: first !== undefined,
      asksAgain: (b.cp.closeView.question?.serial ?? 0) > (first ?? 0),
      buttons: buttons(b),
      prepares: host.sent("prepare_window_close").length,
      hides: host.sent("hide_window_from_close_confirm"),
      closes: host.sent("answer_window_close"),
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({
      asked: true,
      asksAgain: true,
      buttons: ["cancel", "hide", "close"],
      prepares: 2,
      hides: [],
      closes: [],
      frozen: false,
      phase: "asking",
    });
  });

  test("a transport replacement during the question that only moved the watch's outage epoch is no change: the answer goes", async () => {
    const b = await boot();
    await asked(b);
    const recovery = await import("../api/mobileRecovery");
    const health = await import("./connectionHealth.svelte");
    try {
      expect(recovery.deliverTransportReplacement(recovery.consumedReplacementGeneration() + 1)).toBe(true);
      // The replacement's watch socket was in outage until its first pong.
      health.connectionHealth.outageEpoch += 2;
      const close = holdAnswer("answer_window_close");
      b.cp.answerWindowQuestion("discard");
      await settled(b);

      expect({ prepares: host.sent("prepare_window_close").length, answers: close.calls.map((c) => c.close) }).toEqual({
        prepares: 1,
        answers: [true],
      });
      close.answer.resolve("kept");
      await settled(b);
    } finally {
      recovery.resetMobileRecoveryForTests();
      health.resetConnectionHealthForTests();
    }
  });

  test("Keep whose copy can no longer be stored returns the question with the storage reason and no Keep", async () => {
    const b = await boot();
    await asked(b);
    localStorage.clear();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    b.cp.answerWindowQuestion("keep");
    await settled(b);

    expect({
      sentence: b.cp.closeView.question?.sentence,
      buttons: buttons(b),
      answers: host.sent("answer_window_close"),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({
      sentence: "Recovery copy not kept: this device's storage is full.",
      buttons: ["keep-editing", "discard"],
      answers: [],
      frozen: false,
    });
  });

  test("Close without these edits with readable input and a full store still goes to the desktop", async () => {
    const b = await boot();
    await asked(b);
    localStorage.clear();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    const close = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("discard");
    await settled(b);

    expect({
      intent: close.calls[0]?.finalize?.intent,
      frozen: b.barrier.isPageFrozen(),
      stored: b.p.copies.copyStatus(life(b.p)).stored,
    }).toEqual({ intent: "discard", frozen: true, stored: false });
    close.answer.resolve("kept");
    await settled(b);
  });

  test("the answer carries the decision, the consent's occupancy and revision, and finalize with every tab's target", async () => {
    const b = await boot([{ content: "unsaved one" }, { id: "t2" }]);
    await asked(b);
    const occupancy = (host.sent("prepare_window_close")[0] as { occupancy: string }).occupancy;
    const close = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("keep");
    await settled(b);
    const call = close.calls[0]!;

    expect({
      decision: call.decision,
      occupancy: call.occupancy === occupancy,
      close: call.close,
      finalize: {
        documentId: call.finalize!.documentId,
        intent: call.finalize!.intent,
        expectedProtectedTabLifetimeIds: call.finalize!.expectedProtectedTabLifetimeIds,
        targets: call.finalize!.targets.map((t) => t.tabId),
      },
    }).toEqual({
      decision: "dec-" + (nextDecision - 1),
      occupancy: true,
      close: true,
      finalize: { documentId: b.docId, intent: "keep_on_device", expectedProtectedTabLifetimeIds: [life(b.p)], targets: ["t1", "t2"] },
    });
    close.answer.resolve("kept");
    await settled(b);
  });
});

describe.each([
  ["Close", "keep", "answer_window_close", "closed"],
  ["a burial Hide", "hide", "hide_window_from_close_confirm", "departing"],
])("the outcomes of %s", (_name, choice, cmd, departs) => {
  async function admitted(tabs?: Array<Partial<FileTab>>) {
    const b = await boot(tabs);
    await asked(b);
    const gate = holdAnswer(cmd);
    b.cp.answerWindowQuestion(choice as "keep" | "hide");
    await settled(b);
    return { b, gate };
  }

  const burial = choice === "hide";
  /// What the desktop answers when it refuses before admitting anything.
  const refused = burial ? "cancelled" : "kept";

  test.runIf(!burial)("(a) stale before any freeze restores at once with the status line and prepares nothing again", async () => {
    const { b, gate } = await admitted();
    gate.answer.resolve("stale");
    await settled(b);

    expect({
      frozen: b.barrier.isPageFrozen(),
      status: b.cp.closeView.status,
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question,
      prepares: host.sent("prepare_window_close").length,
    }).toEqual({
      frozen: false,
      status: "Window changed; close it again to confirm.",
      phase: "idle",
      question: null,
      prepares: 1,
    });
  });

  test.runIf(burial)("(a) stale before any freeze restores, prepares again and asks with the new decision, nothing frozen or fenced", async () => {
    const { b, gate } = await admitted();
    const during = b.barrier.isPageFrozen();
    gate.answer.resolve("stale");
    await settled(b);

    expect({
      during,
      frozen: b.barrier.isPageFrozen(),
      holder: b.barrier.closeBarrierOp(),
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      finalized: host.replies(),
      status: b.cp.closeView.status,
      phase: b.cp.closeView.phase,
      buttons: buttons(b),
      prepares: host.sent("prepare_window_close").length,
    }).toEqual({
      during: true,
      frozen: false,
      holder: null,
      fenced: false,
      finalized: [],
      status: null,
      phase: "asking",
      buttons: ["keep-editing", "keep", "hide", "discard"],
      prepares: 2,
    });
  });

  test(`(a) ${refused} before any freeze restores with no status line and prepares nothing again`, async () => {
    const { b, gate } = await admitted();
    gate.answer.resolve(refused);
    await settled(b);

    expect({
      frozen: b.barrier.isPageFrozen(),
      status: b.cp.closeView.status,
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question,
      prepares: host.sent("prepare_window_close").length,
    }).toEqual({ frozen: false, status: null, phase: "idle", question: null, prepares: 1 });
  });

  test("(a) an error before any freeze restores with the error on the status line and prepares nothing again", async () => {
    const { b, gate } = await admitted();
    gate.answer.reject(new Error("the desktop refused"));
    await settled(b);

    expect({
      frozen: b.barrier.isPageFrozen(),
      status: b.cp.closeView.status,
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question,
      prepares: host.sent("prepare_window_close").length,
    }).toEqual({ frozen: false, status: "the desktop refused", phase: "idle", question: null, prepares: 1 });
  });

  test("(a) an error before any freeze restores", async () => {
    const { b, gate } = await admitted();
    gate.answer.reject(new Error("the desktop refused"));
    await settled(b);

    expect([b.barrier.isPageFrozen(), b.cp.closeView.phase]).toEqual([false, "idle"]);
  });

  test("(b) no freeze naming the gate within 6000 ms restores, and a late freeze naming it is stale", async () => {
    const { b, gate } = await admitted();
    vi.advanceTimersByTime(5_999);
    const before = b.barrier.isPageFrozen();
    vi.advanceTimersByTime(1);
    await settled(b);
    const after = b.barrier.isPageFrozen();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect({ before, after, late: lastReply().status }).toEqual({ before: true, after: false, late: "stale" });
  });

  test("(c) after the freeze, an outer stale restores: the desktop answers it only once it restored", async () => {
    const { b, gate } = await admitted();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    const proof = [lastReply().status, lastReply().shortLeaseDisarmed];
    gate.answer.resolve("stale");
    await settled(b);

    expect({ proof, frozen: b.barrier.isPageFrozen() }).toEqual({ proof: ["frozen_ok", true], frozen: false });
  });

  test("(c) after the freeze, an outer stale restores with the status line and prepares nothing again", async () => {
    const { b, gate } = await admitted();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    const frozenBefore = b.barrier.isPageFrozen();
    gate.answer.resolve("stale");
    await settled(b);

    expect({
      frozenBefore,
      frozen: b.barrier.isPageFrozen(),
      status: b.cp.closeView.status,
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question,
      prepares: host.sent("prepare_window_close").length,
    }).toEqual({
      frozenBefore: true,
      frozen: false,
      status: "Window changed; close it again to confirm.",
      phase: "idle",
      question: null,
      prepares: 1,
    });
  });

  test("(c) after an outer stale nothing of the frozen close is left: a new close starts", async () => {
    const { b, gate } = await admitted();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    gate.answer.resolve("stale");
    await settled(b);

    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await settled(b);
  });

  test("a second freeze naming the gate once a freeze bound it is stale, and the bound operation stays the frozen one", async () => {
    const { b, gate } = await admitted();
    const op = gateFreeze(b, gate.calls[0]!);
    await settled(b);
    gateFreeze(b, gate.calls[0]!, "op-second");
    await settled(b);
    const second = lastReply().status;
    step(b, "resume_and_restore", op);
    await settled(b);

    expect({ second, frozenAfterResume: b.barrier.isPageFrozen() }).toEqual({ second: "stale", frozenAfterResume: false });
  });

  test("(c) a resume_and_restore naming the bound operation restores, even after the final proof", async () => {
    const { b, gate } = await admitted();
    const op = gateFreeze(b, gate.calls[0]!);
    await settled(b);
    step(b, "resume_and_restore", "some-other-op");
    await settled(b);
    const otherIgnored = b.barrier.isPageFrozen();
    step(b, "resume_and_restore", op);
    await settled(b);

    expect({ otherIgnored, frozen: b.barrier.isPageFrozen(), phase: b.cp.closeView.phase }).toEqual({
      otherIgnored: true,
      frozen: false,
      phase: "idle",
    });
  });

  test("(d) a committed departure stays inert for good: no pageshow, backstop or restore re-enables writes", async () => {
    const { b, gate } = await admitted();
    const op = gateFreeze(b, gate.calls[0]!);
    await settled(b);
    gate.answer.resolve(departs);
    await settled(b);
    persistedPageshow();
    vi.advanceTimersByTime(200_000);
    step(b, "resume_and_restore", op);
    await settled(b);

    expect({ frozen: b.barrier.isPageFrozen(), phase: b.cp.closeView.phase }).toEqual({ frozen: true, phase: "departed" });
  });

  test("(e) indeterminate after the final proof is inert and offers the at-risk tabs; pageshow and the backstop restore nothing", async () => {
    const { b, gate } = await admitted();
    const op = gateFreeze(b, gate.calls[0]!);
    await settled(b);
    gate.answer.resolve("indeterminate");
    await settled(b);
    persistedPageshow();
    vi.advanceTimersByTime(200_000);
    await settled(b);
    const inert = { frozen: b.barrier.isPageFrozen(), phase: b.cp.closeView.phase, recovery: b.cp.closeView.recovery.map((t) => t.tabId) };
    step(b, "resume_and_restore", op);
    await settled(b);

    expect({ inert, after: [b.barrier.isPageFrozen(), b.cp.closeView.phase] }).toEqual({
      inert: { frozen: true, phase: "inert", recovery: ["t1"] },
      after: [false, "idle"],
    });
  });

  test("(e) an outer answer that fails after the final proof is inert", async () => {
    const { b, gate } = await admitted();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    gate.answer.reject(new Error("the answer was lost"));
    await settled(b);

    expect([b.barrier.isPageFrozen(), b.cp.closeView.phase]).toEqual([true, "inert"]);
  });

  test("(e) a final proof whose reply the desktop refused is inert before any outer answer", async () => {
    const { b, gate } = await admitted();
    host.answer("close_preflight_finalized", () => {
      throw new Error("the reply was refused");
    });
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect({
      proof: host.replies().map((r) => [r.status, r.shortLeaseDisarmed]),
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({ proof: [["frozen_ok", true]], frozen: true, phase: "inert" });
  });

  test("(e) an outer answer that never comes after the final proof turns inert at the commit window", async () => {
    const { b, gate } = await admitted();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    vi.advanceTimersByTime(14_999);
    const before = b.cp.closeView.phase;
    vi.advanceTimersByTime(1);
    await settled(b);

    expect({ before, after: b.cp.closeView.phase, frozen: b.barrier.isPageFrozen() }).toEqual({
      before: "busy",
      after: "inert",
      frozen: true,
    });
  });

  test("a host request while the close is in the desktop's hands reports cancel, and its freeze is stale", async () => {
    const { b, gate } = await admitted();
    host.request({ requestId: "quit-1", documentId: b.docId, action: "quit", mode: "interactive", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    const report = host.reports().at(-1)!;

    expect({ decision: report.decision }).toEqual({ decision: "cancel" });
    gate.answer.resolve("kept");
    await settled(b);
  });
});

describe("a close's freeze", () => {
  test("is checked behind the barrier its answer raised, which is never lowered and through which no editor is read again", async () => {
    const b = await boot();
    await asked(b);
    const gate = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("keep");
    await settled(b);
    const raisedBy = b.barrier.closeBarrierOp();
    const seen: Array<[boolean, string | null]> = [];
    const stop = b.p.tabs.registerPendingEditFlush("t1", {
      send: () => {},
      hold: () => (seen.push([b.barrier.isPageFrozen(), b.barrier.closeBarrierOp()]), false),
    });
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    stop();

    expect({ raised: raisedBy !== null, seen, reply: [lastReply().status, lastReply().shortLeaseDisarmed], still: b.barrier.closeBarrierOp() === raisedBy }).toEqual({
      raised: true,
      seen: [],
      reply: ["frozen_ok", true],
      still: true,
    });
    gate.answer.resolve("closed");
    await settled(b);
  });
});

describe("a Close without these edits", () => {
  test("is frozen with the short lease until the desktop's discard commits, then removed and inert at closed", async () => {
    const b = await boot();
    await asked(b);
    const gate = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("discard");
    await settled(b);
    const op = gateFreeze(b, gate.calls[0]!);
    await settled(b);
    const frozenReply = lastReply();
    step(b, "commit_discard", op, {
      disarmShortLease: true,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: gate.calls[0]!.finalize!.expectedDocumentEditRevision,
      targets: frozenReply.verifiedTargets,
    });
    await settled(b);
    const committed = [lastReply().status, lastReply().shortLeaseDisarmed, recoveryKeys().length];
    gate.answer.resolve("closed");
    await settled(b);

    expect({
      frozenReply: [frozenReply.status, frozenReply.shortLeaseDisarmed],
      committed,
      phase: b.cp.closeView.phase,
    }).toEqual({ frozenReply: ["frozen_ok", false], committed: ["discarded_ok", true, 0], phase: "departed" });
  });

  test("whose short lease runs out before the commit restores: the expiry counts before the final proof", async () => {
    const b = await boot();
    await asked(b);
    const gate = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("discard");
    await settled(b);
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    vi.advanceTimersByTime(6_000);
    await settled(b);

    expect({ frozen: b.barrier.isPageFrozen(), status: b.cp.closeView.status, keys: recoveryKeys().length }).toEqual({
      frozen: false,
      status: "Close did not complete; editing has been restored.",
      keys: 1,
    });
    gate.answer.resolve("stale");
    await settled(b);
  });
});

describe("Hide", () => {
  test.each([["kept_open"], ["hidden_live"]])(
    "a live hide (%s) freezes nothing and leaves the page writable when shown again",
    async (consequence) => {
      const b = await boot(undefined, { decision: { hide_consequence: consequence } });
      await asked(b);
      const frozenSeen: boolean[] = [];
      host.answer("hide_window_from_close_confirm", (args) => {
        frozenSeen.push(b.barrier.isPageFrozen());
        return (args as Answer).expectedConsequence;
      });
      b.cp.answerWindowQuestion("hide");
      await settled(b);
      const call = host.sent("hide_window_from_close_confirm")[0] as Answer;

      expect({
        frozenSeen,
        finalize: call.finalize,
        expected: call.expectedConsequence,
        frozen: b.barrier.isPageFrozen(),
        fenced: b.p.copies.isWriteFenced(life(b.p)),
        phase: b.cp.closeView.phase,
      }).toEqual({ frozenSeen: [false], finalize: undefined, expected: consequence, frozen: false, fenced: false, phase: "idle" });
    },
  );

  test.each([["kept_open"], ["hidden_live"]])(
    "a live hide (%s) reads no editor at the answer and proves no copy: the desktop is asked with the decision alone",
    async (consequence) => {
      const b = await boot(undefined, { decision: { hide_consequence: consequence } });
      let holds = 0;
      const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => ((holds += 1), false) });
      await asked(b);
      const drained = holds;
      // A copy storage lost since the question: a capture check would store
      // it again before the desktop is asked.
      for (const key of recoveryKeys()) localStorage.removeItem(key);
      const seen: Array<{ holds: number; keys: number }> = [];
      host.answer("hide_window_from_close_confirm", (args) => {
        seen.push({ holds: holds - drained, keys: recoveryKeys().length });
        return (args as Answer).expectedConsequence;
      });
      b.cp.answerWindowQuestion("hide");
      await settled(b);
      stop();
      const call = host.sent("hide_window_from_close_confirm")[0] as Record<string, unknown>;

      expect({ drained, seen, after: holds - drained, sent: Object.keys(call).sort(), decision: typeof call.decision }).toEqual({
        drained: 2,
        seen: [{ holds: 0, keys: 0 }],
        after: 0,
        sent: ["decision", "documentEditRevision", "expectedConsequence", "occupancy"],
        decision: "string",
      });
    },
  );

  test("a live hide answered stale prepares again and follows the new decision", async () => {
    const b = await boot(undefined, { decision: { hide_consequence: "hidden_live" } });
    await asked(b);
    host.answer("hide_window_from_close_confirm", () => "stale");
    host.answer("prepare_window_close", () => decision({ hide_consequence: "detach_tmux" }));
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({ prepares: host.sent("prepare_window_close").length, buttons: buttons(b) }).toEqual({
      prepares: 2,
      buttons: ["keep-editing", "keep", "hide", "discard"],
    });
  });

  test("a burial answered stale before any freeze retires its gate: a late freeze naming it is stale while the question asked again runs a live hide", async () => {
    const b = await boot();
    await asked(b);
    const calls: Answer[] = [];
    const live = deferred<unknown>();
    host.answer("hide_window_from_close_confirm", (args) => {
      calls.push(args as Answer);
      return calls.length === 1 ? "stale" : live.promise;
    });
    host.answer("prepare_window_close", () => decision({ hide_consequence: "hidden_live" }));
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    gateFreeze(b, calls[0]!);
    await settled(b);

    expect({
      hides: calls.map((c) => c.expectedConsequence),
      late: host.replies().map((r) => r.status),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ hides: ["departing", "hidden_live"], late: ["stale"], frozen: false });
    live.resolve("hidden_live");
    await settled(b);
  });

  test("a live hide answered stale asks again, and the new question's Hide follows the new decision's detach_tmux", async () => {
    const b = await boot(undefined, { decision: { hide_consequence: "hidden_live" } });
    await asked(b);
    const first = b.cp.closeView.question!.serial;
    const hides: Answer[] = [];
    host.answer("hide_window_from_close_confirm", (args) => {
      hides.push(args as Answer);
      return hides.length === 1 ? "stale" : deferred<unknown>().promise;
    });
    host.answer("prepare_window_close", () => decision({ hide_consequence: "detach_tmux" }));
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    const asksAgain = b.cp.closeView.question !== null && b.cp.closeView.question.serial > first;
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({
      asksAgain,
      hides: hides.map((h) => [h.expectedConsequence, h.finalize === undefined]),
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({
      asksAgain: true,
      hides: [
        ["hidden_live", true],
        ["detach_tmux", true],
      ],
      frozen: false,
      phase: "handoff",
    });
  });

  test("the question a stale burial asks again outlasts the first answer's wait for a freeze, and a late freeze naming the first decision is stale", async () => {
    const b = await boot();
    await asked(b);
    const gate = holdAnswer("hide_window_from_close_confirm");
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    gate.answer.resolve("stale");
    await settled(b);
    const again = b.cp.closeView.question?.serial;
    vi.advanceTimersByTime(6_000);
    await settled(b);
    const later = { serial: b.cp.closeView.question?.serial, phase: b.cp.closeView.phase };
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect({
      asked: again !== undefined,
      later,
      late: host.replies().map((r) => r.status),
      frozen: b.barrier.isPageFrozen(),
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      stillAsking: b.cp.closeView.question?.serial === again,
    }).toEqual({
      asked: true,
      later: { serial: again, phase: "asking" },
      late: ["stale"],
      frozen: false,
      fenced: false,
      stillAsking: true,
    });
  });

  test("the question a stale burial asks again takes its own answer: its Hide buries under the new decision, and only a freeze naming that decision binds", async () => {
    const b = await boot();
    await asked(b);
    const first = b.cp.closeView.question!.serial;
    const hides: Answer[] = [];
    const second = deferred<unknown>();
    host.answer("hide_window_from_close_confirm", (args) => {
      hides.push(args as Answer);
      return hides.length === 1 ? "stale" : second.promise;
    });
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    const prepared = host.sent("prepare_window_close").length;
    const afterStale = { hides: hides.length, asksAgain: (b.cp.closeView.question?.serial ?? 0) > first, frozen: b.barrier.isPageFrozen() };
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    expect({ prepared, afterStale, hides: hides.length }).toEqual({
      prepared: 2,
      afterStale: { hides: 1, asksAgain: true, frozen: false },
      hides: 2,
    });
    gateFreeze(b, hides[0]!);
    await settled(b);
    const old = lastReply().status;
    gateFreeze(b, hides[1]!);
    await settled(b);
    const proof = [lastReply().status, lastReply().shortLeaseDisarmed];
    second.resolve("departing");
    await settled(b);

    expect({
      decisions: hides.map((h) => h.decision),
      calls: hides.map((h) => [h.expectedConsequence, h.finalize?.intent]),
      old,
      proof,
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({
      decisions: [`dec-${nextDecision - 2}`, `dec-${nextDecision - 1}`],
      calls: [
        ["departing", "keep_on_device"],
        ["departing", "keep_on_device"],
      ],
      old: "stale",
      proof: ["frozen_ok", true],
      frozen: true,
      phase: "departed",
    });
  });

  test("a burial answered stale whose new decision is detach_tmux asks again, and the new question's Hide hands off with nothing frozen", async () => {
    const b = await boot();
    await asked(b);
    const first = b.cp.closeView.question!.serial;
    const hides: Answer[] = [];
    host.answer("hide_window_from_close_confirm", (args) => {
      hides.push(args as Answer);
      return hides.length === 1 ? "stale" : deferred<unknown>().promise;
    });
    host.answer("prepare_window_close", () => decision({ hide_consequence: "detach_tmux" }));
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    const afterStale = {
      hides: hides.length,
      asksAgain: (b.cp.closeView.question?.serial ?? 0) > first,
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    };
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({
      afterStale,
      hides: hides.map((h) => [h.expectedConsequence, h.finalize === undefined]),
      frozen: b.barrier.isPageFrozen(),
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      finalized: host.replies(),
      phase: b.cp.closeView.phase,
    }).toEqual({
      afterStale: { hides: 1, asksAgain: true, frozen: false, phase: "asking" },
      hides: [
        ["departing", false],
        ["detach_tmux", true],
      ],
      frozen: false,
      fenced: false,
      finalized: [],
      phase: "handoff",
    });
  });

  test.each([
    ["no decision", () => null, "close unavailable: the app did not prepare this window's close"],
    [
      "an error",
      () => {
        throw new Error("the desktop is busy");
      },
      "close unavailable: the desktop is busy",
    ],
  ])("a burial answered stale whose new prepare gives %s ends with that on the status line, nothing frozen and no question", async (_name, prepare, status) => {
    const b = await boot();
    await asked(b);
    host.answer("hide_window_from_close_confirm", () => "stale");
    host.answer("prepare_window_close", prepare);
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({
      prepares: host.sent("prepare_window_close").length,
      hides: host.sent("hide_window_from_close_confirm").length,
      frozen: b.barrier.isPageFrozen(),
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      status: b.cp.closeView.status,
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question,
    }).toEqual({ prepares: 2, hides: 1, frozen: false, fenced: false, status, phase: "idle", question: null });
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await settled(b);
  });

  test.each([
    ["a live hide", "hidden_live"],
    ["a burial", "departing"],
  ])("%s answered stale on a clean window no longer the last shown asks again: its Hide never becomes a close taken without asking", async (_name, consequence) => {
    const b = await boot([{}], { decision: { last_shown: true, hide_consequence: consequence } });
    expect(b.cp.beginWindowClose({ source: "explicit" })).toBe("started");
    await settled(b);
    const first = b.cp.closeView.question?.serial;
    host.answer("hide_window_from_close_confirm", () => "stale");
    host.answer("prepare_window_close", () => decision({ last_shown: false, hide_consequence: consequence }));
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({
      asked: first !== undefined,
      asksAgain: (b.cp.closeView.question?.serial ?? 0) > (first ?? 0),
      buttons: buttons(b),
      prepares: host.sent("prepare_window_close").length,
      hides: host.sent("hide_window_from_close_confirm").length,
      closes: host.sent("answer_window_close"),
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({
      asked: true,
      asksAgain: true,
      buttons: ["cancel", "hide", "close"],
      prepares: 2,
      hides: 1,
      closes: [],
      frozen: false,
      phase: "asking",
    });
  });

  test("a host request while a stale burial is prepared again finds the page restored: the close gives way and the host's own question is asked", async () => {
    const b = await boot();
    await asked(b);
    host.answer("hide_window_from_close_confirm", () => "stale");
    const again = deferred<unknown>();
    host.answer("prepare_window_close", () => again.promise);
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    const preparing = {
      prepares: host.sent("prepare_window_close").length,
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question,
    };
    host.request({ requestId: "quit-1", documentId: b.docId, action: "quit", mode: "interactive", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    const reports = host.reports().map((r) => [r.phase, r.decision]);
    const owner = b.cp.closeView.question?.owner;
    again.resolve(decision());
    await settled(b);

    expect({ preparing, reports, owner, after: b.cp.closeView.question?.owner, frozen: b.barrier.isPageFrozen() }).toEqual({
      preparing: { prepares: 2, frozen: false, phase: "busy", question: null },
      reports: [["asking", null]],
      owner: "host",
      after: "host",
      frozen: false,
    });
  });

  test.each([["kept_open"], ["hidden_live"]])("a live hide (%s) leaves the editor taking edits that are kept and saved when the window shows again", async (consequence) => {
    const b = await boot(undefined, { decision: { hide_consequence: consequence } });
    await asked(b);
    host.answer("hide_window_from_close_confirm", (args) => (args as Answer).expectedConsequence);
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    const { api } = (await import("../api/client")) as typeof import("../api/client");
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 200, mtime_ns: "200000000000" } as Awaited<ReturnType<typeof api.write>>);
    type(b.p, "typed once shown again");
    b.p.copies.storeCopyNow(life(b.p));
    const kept = b.p.copies.copyStatus(life(b.p)).stored;
    await b.p.tabs.saveTab(b.p.harness.readTab("t1")!);
    await settled(b);

    expect({ kept, writes: write.mock.calls.length, finalized: host.replies(), phase: b.cp.closeView.phase }).toEqual({
      kept: true,
      writes: 1,
      finalized: [],
      phase: "idle",
    });
  });

  test("a burial with edits at risk is offered only when every copy is kept", async () => {
    const b = await boot();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    localStorage.clear();
    type(b.p, "unsaved, store full");
    await asked(b);

    expect(buttons(b)).toEqual(["keep-editing", "discard"]);
  });

  test("with the Keep policy off: no Keep and no burial, the policy sentence, and a live hide still offered", async () => {
    const b = await boot(undefined, { decision: { hide_consequence: "hidden_live" } });
    b.state.setKeepPolicyForTests({
      browser: false,
      "desktop-macos": false,
      "desktop-windows": false,
      "desktop-linux": false,
      "mobile-ios": false,
      "mobile-android": false,
    });
    await asked(b);
    const live = buttons(b);
    const sentence = b.cp.closeView.question?.sentence;
    b.cp.answerWindowQuestion("keep-editing");
    host.answer("prepare_window_close", () => decision({ hide_consequence: "departing" }));
    await asked(b);

    expect({ live, sentence, burial: buttons(b) }).toEqual({
      live: ["keep-editing", "hide", "discard"],
      sentence: "Keeping edits on this device is not available on this platform yet.",
      burial: ["keep-editing", "discard"],
    });
  });

  test("a burial whose copy can no longer be stored is refused without fresh proof", async () => {
    const b = await boot();
    await asked(b);
    localStorage.clear();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? quota() : undefined);
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({ hides: host.sent("hide_window_from_close_confirm"), frozen: b.barrier.isPageFrozen() }).toEqual({ hides: [], frozen: false });
  });

  test("an aborted burial leaves the page writable when shown again", async () => {
    const b = await boot();
    await asked(b);
    const gate = holdAnswer("hide_window_from_close_confirm");
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    const during = b.barrier.isPageFrozen();
    gate.answer.resolve("cancelled");
    await settled(b);

    expect({ during, after: b.barrier.isPageFrozen(), expected: gate.calls[0]!.expectedConsequence }).toEqual({
      during: true,
      after: false,
      expected: "departing",
    });
  });
});

describe("handoffs to the host's own question", () => {
  async function pendingDetach(b: Booted): Promise<Deferred<unknown>> {
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = holdAnswer("request_tmux_detach");
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    expect(b.cp.closeView.phase).toBe("handoff");
    return detach.answer;
  }

  function expectDeparture(b: Booted, recovery = ["t1"]): void {
    expect({
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question,
      recovery: b.cp.closeView.recovery.map((t) => t.tabId),
      frozen: b.barrier.isPageFrozen(),
    }).toEqual({ phase: "departed", question: null, recovery, frozen: true });
  }

  test.each(["before", "after"])("the host accepts asking %s Detach departs and receives exactly one cancel", async (when) => {
    const b = await boot();
    const detach = await pendingDetach(b);
    const acceptance = holdAnswer("close_preflight_report");
    const reports = () => host.reports().map((r) => [r.requestId, r.phase, r.decision]);
    host.request({ requestId: "overlap", documentId: b.docId, action: "close", mode: "interactive", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    expect(reports()).toEqual([["overlap", "asking", null]]);
    if (when === "before") {
      acceptance.answer.resolve(undefined);
      await settled(b);
      expect(b.cp.closeView.question?.owner).toBe("host");
    }
    detach.resolve({ outcome: "detached" });
    await settled(b);
    expectDeparture(b);
    if (when === "after") {
      expect(reports()).toEqual([["overlap", "asking", null]]);
      acceptance.answer.resolve(undefined);
      await settled(b);
      expectDeparture(b);
    }

    const hold = vi.fn(() => false);
    const stop = b.p.tabs.registerPendingEditFlush("t1", { hold, send: () => {} });
    b.cp.answerHostQuestion("discard");
    stop();
    expect(hold).not.toHaveBeenCalled();
    expect(reports()).toEqual([["overlap", "asking", null], ["overlap", "done", "cancel"]]);
    expectDeparture(b);
  });

  test("the host ACK arriving after Detach departs cannot recapture the editors or report", async () => {
    const b = await boot();
    const detach = await pendingDetach(b);
    const ack = holdAnswer("close_preflight_ack");
    const hold = vi.fn(() => false);
    const stop = b.p.tabs.registerPendingEditFlush("t1", { hold, send: () => {} });
    host.request({ requestId: "waiting", documentId: b.docId, action: "quit", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    expect(ack.calls).toHaveLength(1);
    expect(hold).toHaveBeenCalledTimes(2);
    hold.mockClear();
    detach.resolve({ outcome: "detached" });
    await settled(b);
    ack.answer.resolve(undefined);
    await settled(b);
    stop();

    expect(hold).not.toHaveBeenCalled();
    expect(host.reports()).toEqual([]);
    expectDeparture(b);
  });

  test.each(["interactive", "report_only"])("Detach aborts a %s host drain waiting for a classic save without leaving a report or receipt", async (mode) => {
    // The interactive request would report clean. The report-only request
    // still has a tab at risk, so its receipt would hold writes for 180 s.
    const dirty = mode === "report_only";
    const b = await boot([{ content: "saving", savedMtimeNs: "100" }, { path: "notes/b.md", content: dirty ? "another edit" : SAVED }]);
    const detach = await pendingDetach(b);
    const { api } = await import("../api/client");
    type WriteAnswer = Awaited<ReturnType<typeof api.write>>;
    const write = deferred<WriteAnswer>();
    vi.spyOn(api, "write").mockImplementationOnce(() => write.promise);
    const saving = b.p.tabs.saveTab(b.p.harness.readTab("t1")!);
    const hold = vi.fn(() => false);
    const stop = b.p.tabs.registerPendingEditFlush("t1", { hold, send: () => {} });
    host.request({ requestId: "saving", documentId: b.docId, action: "close", mode, drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    expect(b.p.tabs.runningClassicSave("t1")).not.toBeNull();
    expect(hold).toHaveBeenCalledTimes(1);
    expect(host.reports()).toEqual([]);
    const timers = vi.getTimerCount();
    detach.resolve({ outcome: "detached" });
    await settled(b);
    const cancelled = timers - vi.getTimerCount();
    const scheduled = vi.spyOn(globalThis, "setTimeout");
    write.resolve({ mtime: 200, mtime_ns: "200000000000" } as WriteAnswer);
    await saving;
    await settled(b);
    stop();
    const receipts = scheduled.mock.calls.filter(([, delay]) => delay === 180_000).length;
    scheduled.mockRestore();

    const holder = b.barrier.closeBarrierOp()!;
    expect(b.p.harness.readTab("t1")!.saved).toBe("saving");
    expect(b.state.readClose({ kind: "page" }).unconfirmedCount).toBe(dirty ? 1 : 0);
    expect({
      cancelled,
      captures: hold.mock.calls.length,
      reports: host.reports(),
      receipts,
      held: b.p.tabs.classicWriteSuspended(life(b.p)),
      otherHold: b.p.tabs.classicWriteSuspended(life(b.p, "t2"), holder),
    }).toEqual({ cancelled: 1, captures: 1, reports: [], receipts: 0, held: true, otherHold: false });
    expectDeparture(b, dirty ? ["t1", "t2"] : ["t1"]);
  });

  test("Detach retires a completed host receipt and its timer without rearming autosave", async () => {
    const b = await boot();
    const detach = await pendingDetach(b);
    const report = await hostReported(b, "quit-1", "quit");
    expect(report.phase).toBe("done");
    expect(b.p.tabs.classicWriteSuspended(life(b.p))).toBe(true);
    const timers = vi.getTimerCount();
    const scheduled = vi.spyOn(globalThis, "setTimeout");
    detach.resolve({ outcome: "detached" });
    await settled(b);
    const armed = scheduled.mock.calls.length;
    scheduled.mockRestore();

    const holder = b.barrier.closeBarrierOp()!;
    expect({
      cancelled: timers - vi.getTimerCount(),
      armed,
      held: b.p.tabs.classicWriteSuspended(life(b.p)),
      otherHold: b.p.tabs.classicWriteSuspended(life(b.p), holder),
    }).toEqual({ cancelled: 1, armed: 0, held: true, otherHold: false });
    hostFreeze(b, report, "agg-late");
    await settled(b);
    expect(lastReply().status).toBe("stale");
    expectDeparture(b);
  });

  test.each([
    ["short lease", false],
    ["backstop", true],
  ] as const)("Detach cancels the host discard's %s and keeps the page frozen", async (_timer, committed) => {
    const b = await boot();
    const detach = await pendingDetach(b);
    const report = await hostReported(b, "detach-1");
    hostFreeze(b, report, "agg-1", { intent: "discard", disarmShortLease: false });
    await settled(b);
    expect(lastReply()).toMatchObject({ status: "frozen_ok", shortLeaseDisarmed: false });
    const commit = {
      disarmShortLease: true,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: report.documentEditRevision,
      targets: lastReply().verifiedTargets,
    };
    if (committed) {
      step(b, "commit_discard", "agg-1", commit);
      await settled(b);
      expect(lastReply().status).toBe("discarded_ok");
    }
    const timers = vi.getTimerCount();
    detach.resolve({ outcome: "detached" });
    await settled(b);
    expect(timers - vi.getTimerCount()).toBe(1);
    expectDeparture(b);

    // Only a duplicate of an already committed discard can still succeed.
    const replies = host.replies().length;
    step(b, "renew_lease", "agg-1", { leaseMs: 6000 });
    step(b, "commit_discard", "agg-1", commit);
    step(b, "resume_and_restore", "agg-1");
    await settled(b);
    const refused = { status: "error", reasons: ["not-frozen"] };
    expect(host.replies().slice(replies)).toMatchObject([
      refused,
      committed ? { status: "discarded_ok", verifiedTargets: commit.targets } : refused,
    ]);
    expect(recoveryKeys()).toHaveLength(committed ? 0 : 1);
    expect(b.p.copies.isWriteFenced(life(b.p))).toBe(committed);
    expect(b.p.tabs.classicWriteSuspended(life(b.p))).toBe(true);
    expectDeparture(b);
  });

  test("Detach offers recovery for a tab first edited during the handoff and frozen by the host", async () => {
    const b = await boot([{}]);
    const detach = await pendingDetach(b);
    type(b.p, "edited before the host freeze");
    hostFreeze(b, await hostReported(b, "detach-1"), "agg-1");
    await settled(b);
    expect(lastReply().status).toBe("frozen_ok");
    detach.resolve({ outcome: "detached" });
    await settled(b);

    expectDeparture(b);
    expect(b.p.tabs.classicWriteSuspended(life(b.p))).toBe(true);
  });

  test.each(["restored", "removed"] as const)("Detach keeps the whole page frozen when an admitted local close finishes (%s)", async (outcome) => {
    const b = await boot([{ content: "unsaved one" }, { path: "notes/b.md" }]);
    const detach = await pendingDetach(b);
    const lifetime = life(b.p);
    const local = b.cp.beginLocalClose([lifetime], []);
    expect(local).not.toBeNull();
    const reading = await b.cp.drainLocalClose(local!);
    expect(reading).not.toBeNull();
    expect(b.cp.recordLocalConsent(local!, reading!)).not.toBeNull();
    expect(b.cp.checkLocalClose(local!, { needStored: false }).kind).toBe("ok");
    expect(b.barrier.closeBarrierOp()).toBe(local!.opId);
    if (outcome === "removed") {
      expect(b.cp.discardLocalCopies(local!, [lifetime]).aborted).toBeNull();
      b.p.harness.resetLayout([b.p.harness.readTab("t2")!]);
      expect(b.p.copies.isWriteFenced(lifetime)).toBe(true);
    }
    detach.resolve({ outcome: "detached" });
    await settled(b);
    const during = b.barrier.isPageFrozen();
    b.cp.finishLocalClose(local!, outcome);
    expect({
      phase: b.cp.closeView.phase,
      during,
      after: b.barrier.isPageFrozen(),
      editor: b.barrier.isLifetimeFrozen(life(b.p, "t2")),
      fenced: b.p.copies.isWriteFenced(lifetime),
    }).toEqual({ phase: "departed", during: true, after: true, editor: true, fenced: false });
  });

  test("Detach refuses a pending local close that reaches admission after departure", async () => {
    const b = await boot();
    const detach = await pendingDetach(b);
    const local = b.cp.beginLocalClose([life(b.p)], []);
    expect(local).not.toBeNull();
    const reading = await b.cp.drainLocalClose(local!);
    expect(reading).not.toBeNull();
    expect(b.cp.recordLocalConsent(local!, reading!)).not.toBeNull();
    detach.resolve({ outcome: "detached" });
    await settled(b);
    expectDeparture(b);
    let result: ReturnType<typeof b.cp.checkLocalClose> | undefined;
    expect(() => {
      result = b.cp.checkLocalClose(local!, { needStored: false });
    }).not.toThrow();
    expect(result).toEqual({ kind: "gone" });
    b.cp.finishLocalClose(local!, "restored");
    expectDeparture(b);
  });

  test("a local close that finishes after the handoff leaves the recovery notice intact", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = deferred<unknown>();
    host.answer("request_tmux_detach", () => detach.promise);
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    const local = b.cp.beginLocalClose([life(b.p)], []);
    expect(local).not.toBeNull();
    detach.resolve({ outcome: "detached" });
    await settled(b);
    const recovery = [...b.cp.closeView.recovery];
    b.cp.finishLocalClose(local!, "restored");
    expect(b.cp.closeView.phase).toBe("departed");
    expect(b.cp.closeView.recovery).toEqual(recovery);
  });

  test.each(["interactive", "report_only"])("a %s request after departure reports without touching the editors", async (mode) => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    host.answer("request_tmux_detach", () => ({ outcome: "detached" }));
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    const recovery = [...b.cp.closeView.recovery];
    const send = vi.fn();
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send, hold: () => false });
    host.request({ requestId: "late", documentId: b.docId, action: "quit", mode, drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    stop();
    expect({
      sent: send.mock.calls.length,
      phase: b.cp.closeView.phase,
      recovery: b.cp.closeView.recovery,
      reports: host.reports().map((r) => [r.phase, r.decision]),
    }).toEqual({ sent: 0, phase: "departed", recovery, reports: [["done", mode === "interactive" ? "cancel" : null]] });
  });

  test("a departed page admits no local close over its recovery notice", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    host.answer("request_tmux_detach", () => ({ outcome: "detached" }));
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    expect(b.cp.beginLocalClose([life(b.p)], [])).toBeNull();
    expect(b.cp.closeView.phase).toBe("departed");
  });

  test("Detach hands the window to the desktop with no capture check, barrier or discard first; detached is inert", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const frozenSeen: boolean[] = [];
    host.answer("request_tmux_detach", () => {
      frozenSeen.push(b.barrier.isPageFrozen());
      return { outcome: "detached" };
    });
    b.cp.answerWindowQuestion("detach");
    await settled(b);

    expect({
      frozenSeen,
      sent: host.sent("request_tmux_detach"),
      phase: b.cp.closeView.phase,
      keys: recoveryKeys().length,
    }).toEqual({ frozenSeen: [false], sent: [{ terminalSessionId: "sess-1" }], phase: "departed", keys: 1 });
  });

  test.each([
    ["Detach", { tmuxSessionId: "s-1" }, {}, "detach", "request_tmux_detach", { outcome: "cancelled" }],
    ["a Hide whose consequence is detach_tmux", {}, { hide_consequence: "detach_tmux" }, "hide", "hide_window_from_close_confirm", "cancelled"],
    ["a control terminal's Close", {}, { close_redirects_to_host: true }, "close", "answer_window_close", "kept"],
  ] as const)("%s reads no editor and proves no copy before the desktop is asked", async (_name, request, over, choice, cmd, answer) => {
    const b = await boot(undefined, { decision: over });
    let holds = 0;
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => ((holds += 1), false) });
    await asked(b, request);
    const drained = holds;
    // A copy storage lost since the question: a capture check would store
    // it again before the desktop is asked.
    for (const key of recoveryKeys()) localStorage.removeItem(key);
    const seen: Array<{ holds: number; keys: number; frozen: boolean }> = [];
    host.answer(cmd, () => {
      seen.push({ holds: holds - drained, keys: recoveryKeys().length, frozen: b.barrier.isPageFrozen() });
      return answer;
    });
    b.cp.answerWindowQuestion(choice);
    await settled(b);
    stop();

    expect({ drained, seen }).toEqual({ drained: 2, seen: [{ holds: 0, keys: 0, frozen: false }] });
  });

  test("after a Detach that detached, another red dot starts no close on the page that went", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    host.answer("request_tmux_detach", () => ({ outcome: "detached" }));
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    const again = b.cp.beginWindowClose({ source: "red-dot" });
    await settled(b);

    expect({ again, prepares: host.sent("prepare_window_close").length, question: b.cp.closeView.question, phase: b.cp.closeView.phase }).toEqual({
      again: "busy",
      prepares: 1,
      question: null,
      phase: "departed",
    });
  });

  test("after a Detach that detached, a freeze matched to a later report is stale and the page stays frozen", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    host.answer("request_tmux_detach", () => ({ outcome: "detached" }));
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    host.request({ requestId: "quit-1", documentId: b.docId, action: "quit", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    const report = host.reports().at(-1)!;
    host.finalize({
      operationId: "agg-1",
      requestId: "fin-agg",
      documentId: b.docId,
      action: "freeze_and_verify",
      reportRequestId: "quit-1",
      intent: "keep_on_device",
      disarmShortLease: true,
      leaseMs: 6000,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: report.documentEditRevision,
      expectedProtectedTabLifetimeIds: [life(b.p)],
      targets: (report.tabs as Array<Record<string, unknown>>).map(({ needsCopy: _n, ...t }) => t),
    });
    await settled(b);

    expect({
      replies: host.replies().map((r) => r.status),
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({ replies: ["stale"], frozen: true, phase: "departed" });
  });

  test("a host request during the handoff is answered as any other, with its receipt", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = holdAnswer("request_tmux_detach");
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    host.request({ requestId: "detach-1", documentId: b.docId, action: "detach", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    const report = host.reports().at(-1)!;
    host.finalize({
      operationId: "agg-1",
      requestId: "fin-agg",
      documentId: b.docId,
      action: "freeze_and_verify",
      reportRequestId: "detach-1",
      intent: "keep_on_device",
      disarmShortLease: true,
      leaseMs: 6000,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: report.documentEditRevision,
      expectedProtectedTabLifetimeIds: [life(b.p)],
      targets: (report.tabs as Array<Record<string, unknown>>).map(({ needsCopy: _n, ...t }) => t),
    });
    await settled(b);

    expect({ decision: report.decision, reply: lastReply().status }).toEqual({ decision: null, reply: "frozen_ok" });
    detach.answer.resolve({ outcome: "detached" });
    await settled(b);
  });

  test("cancelled with no host operation frozen since the gesture asks again with a new decision", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    host.answer("request_tmux_detach", () => ({ outcome: "cancelled" }));
    b.cp.answerWindowQuestion("detach");
    await settled(b);

    expect({ prepares: host.sent("prepare_window_close").length, question: b.cp.closeView.question?.owner }).toEqual({
      prepares: 2,
      question: "local",
    });
  });

  test("a Detach cancelled on a clean window no longer the last shown asks again: the cancel never becomes a close taken without asking", async () => {
    const b = await boot([{}], { decision: { last_shown: true } });
    expect(b.cp.beginWindowClose({ source: "explicit", tmuxSessionId: "sess-1" })).toBe("started");
    await settled(b);
    const first = b.cp.closeView.question?.serial;
    host.answer("request_tmux_detach", () => ({ outcome: "cancelled" }));
    host.answer("prepare_window_close", () => decision({ last_shown: false }));
    b.cp.answerWindowQuestion("detach");
    await settled(b);

    expect({
      asked: first !== undefined,
      asksAgain: (b.cp.closeView.question?.serial ?? 0) > (first ?? 0),
      owner: b.cp.closeView.question?.owner,
      buttons: buttons(b),
      prepares: host.sent("prepare_window_close").length,
      detaches: host.sent("request_tmux_detach").length,
      closes: host.sent("answer_window_close"),
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({
      asked: true,
      asksAgain: true,
      owner: "local",
      buttons: ["cancel", "hide", "close", "detach"],
      prepares: 2,
      detaches: 1,
      closes: [],
      frozen: false,
      phase: "asking",
    });
  });

  test("a detach a tmux sibling cancels after this page reported to the desktop asks again, with nothing frozen or fenced", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = holdAnswer("request_tmux_detach");
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    host.request({ requestId: "detach-sibling", documentId: b.docId, action: "detach", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    const reported = host.reports().map((r) => [r.requestId, r.phase, r.decision]);
    detach.answer.resolve({ outcome: "cancelled" });
    await settled(b);

    expect({
      reported,
      prepares: host.sent("prepare_window_close").length,
      question: b.cp.closeView.question?.owner,
      frozen: b.barrier.isPageFrozen(),
      fenced: b.p.copies.isWriteFenced(life(b.p)),
      keys: recoveryKeys().length,
      replies: host.replies(),
    }).toEqual({
      reported: [["detach-sibling", "done", null]],
      prepares: 2,
      question: "local",
      frozen: false,
      fenced: false,
      keys: 1,
      replies: [],
    });
  });

  test("cancelled after the page moved drops the gesture with no side effect", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = holdAnswer("request_tmux_detach");
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    type(b.p, "typed during the host's question");
    detach.answer.resolve({ outcome: "cancelled" });
    await settled(b);

    expect({ prepares: host.sent("prepare_window_close").length, question: b.cp.closeView.question, phase: b.cp.closeView.phase }).toEqual({
      prepares: 1,
      question: null,
      phase: "idle",
    });
  });

  test("cancelled with a host operation frozen meanwhile restores nothing, and asks again only once that operation restores", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = holdAnswer("request_tmux_detach");
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    host.request({ requestId: "detach-1", documentId: b.docId, action: "detach", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    const report = host.reports().at(-1)!;
    host.finalize({
      operationId: "agg-1",
      requestId: "fin-agg",
      documentId: b.docId,
      action: "freeze_and_verify",
      reportRequestId: "detach-1",
      intent: "keep_on_device",
      disarmShortLease: true,
      leaseMs: 6000,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: report.documentEditRevision,
      expectedProtectedTabLifetimeIds: [life(b.p)],
      targets: (report.tabs as Array<Record<string, unknown>>).map(({ needsCopy: _n, ...t }) => t),
    });
    await settled(b);
    detach.answer.resolve({ outcome: "cancelled" });
    await settled(b);
    const waiting = { frozen: b.barrier.isPageFrozen(), prepares: host.sent("prepare_window_close").length };
    step(b, "resume_and_restore", "agg-1");
    await settled(b);

    expect({ waiting, after: { frozen: b.barrier.isPageFrozen(), prepares: host.sent("prepare_window_close").length } }).toEqual({
      waiting: { frozen: true, prepares: 1 },
      after: { frozen: false, prepares: 2 },
    });
  });

  test("a lost restore: the host operation's backstop restores, then the gesture asks again", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = holdAnswer("request_tmux_detach");
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    host.request({ requestId: "detach-1", documentId: b.docId, action: "detach", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    const report = host.reports().at(-1)!;
    host.finalize({
      operationId: "agg-1",
      requestId: "fin-agg",
      documentId: b.docId,
      action: "freeze_and_verify",
      reportRequestId: "detach-1",
      intent: "keep_on_device",
      disarmShortLease: true,
      leaseMs: 6000,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: report.documentEditRevision,
      expectedProtectedTabLifetimeIds: [life(b.p)],
      targets: (report.tabs as Array<Record<string, unknown>>).map(({ needsCopy: _n, ...t }) => t),
    });
    await settled(b);
    detach.answer.resolve({ outcome: "cancelled" });
    await settled(b);
    vi.advanceTimersByTime(180_000);
    await settled(b);

    expect({ frozen: b.barrier.isPageFrozen(), prepares: host.sent("prepare_window_close").length }).toEqual({ frozen: false, prepares: 2 });
  });

  /// A report-only request of the host's own operation, reported.
  async function hostReported(b: Booted, requestId: string, action = "detach"): Promise<Record<string, unknown>> {
    host.request({ requestId, documentId: b.docId, action, mode: "report_only", drainMs: 2000, activeTransfer: "none" });
    await settled(b);
    return host.reports().at(-1)!;
  }

  /// The host's keep freeze naming `report`.
  function hostFreeze(b: Booted, report: Record<string, unknown>, operationId: string, over: Record<string, unknown> = {}): void {
    host.finalize({
      operationId,
      requestId: `fin-${operationId}`,
      documentId: b.docId,
      action: "freeze_and_verify",
      reportRequestId: report.requestId,
      intent: "keep_on_device",
      disarmShortLease: true,
      leaseMs: 6000,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: report.documentEditRevision,
      expectedProtectedTabLifetimeIds: [life(b.p)],
      targets: (report.tabs as Array<Record<string, unknown>>).map(({ needsCopy: _n, ...t }) => t),
      ...over,
    });
  }

  /// A Detach handed to the host, whose own operation reported and froze
  /// this page: the outer answer is still held.
  async function detachFrozen(): Promise<{ b: Booted; detach: ReturnType<typeof holdAnswer> }> {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = holdAnswer("request_tmux_detach");
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    hostFreeze(b, await hostReported(b, "detach-1"), "agg-1");
    await settled(b);
    return { b, detach };
  }

  test("a freeze that comes late, naming the report of a detach the host cancelled, is stale: the question asked again stays, with nothing frozen", async () => {
    const b = await boot();
    await asked(b, { tmuxSessionId: "sess-1" });
    const detach = holdAnswer("request_tmux_detach");
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    const report = await hostReported(b, "detach-1");
    detach.answer.resolve({ outcome: "cancelled" });
    await settled(b);
    const again = b.cp.closeView.question?.serial;
    hostFreeze(b, report, "agg-late");
    await settled(b);

    expect({
      askedAgain: again !== undefined,
      replies: host.replies().map((r) => [r.operationId, r.status]),
      question: [b.cp.closeView.question?.owner, b.cp.closeView.question?.serial === again],
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({ askedAgain: true, replies: [["agg-late", "stale"]], question: ["local", true], frozen: false, phase: "asking" });
  });

  test.each([
    ["a page shown again from the back-forward cache", () => void persistedPageshow()],
    ["the host operation's 180 s backstop", () => void vi.advanceTimersByTime(180_000)],
  ])("after a Detach that detached while the host's operation held the page frozen, %s restores nothing", async (_name, later) => {
    const { b, detach } = await detachFrozen();
    detach.answer.resolve({ outcome: "detached" });
    await settled(b);
    const departed = { frozen: b.barrier.isPageFrozen(), phase: b.cp.closeView.phase };
    later();
    await settled(b);

    expect({
      departed,
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
      status: b.cp.closeView.status,
      held: b.p.tabs.classicWriteSuspended(life(b.p)),
    }).toEqual({ departed: { frozen: true, phase: "departed" }, frozen: true, phase: "departed", status: null, held: true });
  });

  test("after a Detach that detached while the host's operation held the page frozen, a freeze naming a later report is stale and replaces nothing", async () => {
    const { b, detach } = await detachFrozen();
    detach.answer.resolve({ outcome: "detached" });
    await settled(b);
    const replies = host.replies().length;
    hostFreeze(b, await hostReported(b, "quit-2", "quit"), "agg-2");
    await settled(b);
    step(b, "resume_and_restore", "agg-2");
    await settled(b);

    expect({
      replies: host.replies().slice(replies).map((r) => [r.operationId, r.status]),
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({ replies: [["agg-2", "stale"]], frozen: true, phase: "departed" });
  });

  test("a newer freeze that replaces the host operation a cancelled handoff waits on starts nothing in its middle: the handoff asks again once the newer one restores", async () => {
    const { b, detach } = await detachFrozen();
    detach.answer.resolve({ outcome: "cancelled" });
    await settled(b);
    hostFreeze(b, await hostReported(b, "quit-2", "quit"), "agg-2");
    await settled(b);
    const replaced = {
      reply: [lastReply().operationId, lastReply().status],
      prepares: host.sent("prepare_window_close").length,
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question,
    };
    step(b, "resume_and_restore", "agg-2");
    await settled(b);

    expect({
      replaced,
      after: {
        prepares: host.sent("prepare_window_close").length,
        frozen: b.barrier.isPageFrozen(),
        phase: b.cp.closeView.phase,
        question: b.cp.closeView.question?.owner,
      },
    }).toEqual({
      replaced: { reply: ["agg-2", "frozen_ok"], prepares: 1, frozen: true, phase: "handoff", question: null },
      after: { prepares: 2, frozen: false, phase: "asking", question: "local" },
    });
  });

  test("a newer freeze that replaces the host operation a cancelled handoff waits on and then cannot hold lets the handoff ask again", async () => {
    const { b, detach } = await detachFrozen();
    detach.answer.resolve({ outcome: "cancelled" });
    await settled(b);
    const report = await hostReported(b, "quit-2", "quit");
    hostFreeze(b, report, "agg-2", { expectedDocumentEditRevision: (report.documentEditRevision as number) + 1 });
    await settled(b);

    expect({
      reply: [lastReply().operationId, lastReply().status],
      prepares: host.sent("prepare_window_close").length,
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
      question: b.cp.closeView.question?.owner,
    }).toEqual({ reply: ["agg-2", "stale"], prepares: 2, frozen: false, phase: "asking", question: "local" });
  });

  test("an explicit Close of a clean control terminal's window that is not the last shown goes to the host with no question, barrier or finalize", async () => {
    const b = await boot([{}], { decision: { close_redirects_to_host: true, hide_consequence: "hidden_live" } });
    const close = holdAnswer("answer_window_close");
    expect(b.cp.beginWindowClose({ source: "explicit" })).toBe("started");
    await settled(b);
    const handed = {
      question: b.cp.closeView.question,
      calls: close.calls.map((c) => [c.close, c.finalize, c.documentEditRevision]),
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    };
    close.answer.resolve("closed");
    await settled(b);

    expect({ handed, phase: b.cp.closeView.phase, frozen: b.barrier.isPageFrozen() }).toEqual({
      handed: { question: null, calls: [[true, undefined, 0]], frozen: false, phase: "handoff" },
      phase: "departed",
      frozen: true,
    });
  });

  test("a Hide whose consequence is detach_tmux hands off with expectedConsequence detach_tmux and no finalize", async () => {
    const b = await boot(undefined, { decision: { hide_consequence: "detach_tmux" } });
    await asked(b);
    const hide = holdAnswer("hide_window_from_close_confirm");
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({
      call: [hide.calls[0]?.expectedConsequence, hide.calls[0]?.finalize],
      frozen: b.barrier.isPageFrozen(),
      phase: b.cp.closeView.phase,
    }).toEqual({ call: ["detach_tmux", undefined], frozen: false, phase: "handoff" });
    hide.answer.resolve("departing");
    await settled(b);
  });

  test("a control terminal's Close redirects to the host with no Keep or Discard of its own", async () => {
    const b = await boot(undefined, { decision: { close_redirects_to_host: true, hide_consequence: "hidden_live" } });
    await asked(b);
    const offered = buttons(b);
    const close = holdAnswer("answer_window_close");
    b.cp.answerWindowQuestion("close");
    await settled(b);

    expect({ offered, call: [close.calls[0]?.close, close.calls[0]?.finalize], frozen: b.barrier.isPageFrozen() }).toEqual({
      offered: ["keep-editing", "hide", "close"],
      call: [true, undefined],
      frozen: false,
    });
    close.answer.resolve("closed");
    await settled(b);
  });
});

describe("a leave an app older than the preflight answers on the same page", () => {
  test.each([
    ["a focus of another window", "focus_library_window"],
    ["a new window for a tmux session", "open_new_window"],
  ])("%s leaves the editor writable, unfenced and with its copy", async (_leave, cmd) => {
    const b = await boot(undefined, { commands: OLDER_COMMANDS });
    const desktop = (await import("../api/desktop")) as typeof import("../api/desktop");
    const { api } = (await import("../api/client")) as typeof import("../api/client");
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 200, mtime_ns: "200000000000" } as Awaited<ReturnType<typeof api.write>>);
    const before = host.commands().length;
    if (cmd === "focus_library_window") await desktop.focusNativeLibraryWindow("w-2");
    else await desktop.openNewWindow();
    await settled(b);
    type(b.p, "typed after the leave");
    b.p.copies.storeCopyNow(life(b.p));
    const copy = b.p.copies.copyStatus(life(b.p)).stored;
    const keys = recoveryKeys().length;
    await b.p.tabs.saveTab(b.p.harness.readTab("t1")!);
    await settled(b);

    expect({ sent: host.commands().slice(before), copy, keys, writes: write.mock.calls.length }).toEqual({
      sent: [cmd],
      copy: true,
      keys: 1,
      writes: 1,
    });
  });
});
