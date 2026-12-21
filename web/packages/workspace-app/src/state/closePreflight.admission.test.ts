// @vitest-environment jsdom
//
// The freeze the desktop sends for a window's close it admitted, checked
// against the answer the person gave: the wait for it ends by the clock, the
// window must still be the one the answer was about (its tabs, its panes,
// each terminal and its shell), the editors behind the barrier the answer
// raised are not read again, and the targets the desktop is handed are the
// ones the answer's own check left.
//
// A fake desktop answers each invoke; a test plays the desktop's freeze by
// dispatching the finalize step it would send for the answer's `finalize`.
// Fake timers hold the 6000 ms wait for that freeze.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred, fakeHost, microtasks, type Deferred, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, hide, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab, LeafNode, Tab, TerminalTab } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type Barrier = typeof import("./closeBarrier.svelte");

const SAVED = "saved\n";
const STALE = "Window changed; close it again to confirm.";

let manager: FakeLockManager;
let host: FakeHost;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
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

interface Booted {
  p: Page;
  cp: Controller;
  barrier: Barrier;
  docId: string;
}

type Finalize = {
  intent: string;
  expectedDocumentEditRevision: number;
  expectedProtectedTabLifetimeIds: string[];
  targets: Array<Record<string, unknown>>;
};
type Answer = { decision: string; finalize?: Finalize };

let nextDecision = 1;
let nextStep = 1;

/// A page whose one pane holds t1 with unsaved text, then `more`, on a
/// desktop with the close preflight and its native join.
async function boot(more: (p: Page) => Tab[] = () => []): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: "notes/a.md", content: "unsaved one", saved: SAVED }), ...more(p)]);
  p.flush();
  host = fakeHost();
  host.answer("prepare_window_close", () => ({
    id: `dec-${nextDecision++}`,
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "departing",
  }));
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

function pane(p: Page): LeafNode {
  return p.tabs.layout.nodes["pane-test"] as LeafNode;
}

async function settled(b: Booted): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
}

type Gate = { calls: Answer[]; answer: Deferred<unknown> };

/// Holds the desktop's answer to the window's close open, recording each
/// call.
function holdClose(): Gate {
  const answer = deferred<unknown>();
  const calls: Answer[] = [];
  host.answer("answer_window_close", (args) => {
    calls.push(args as Answer);
    return answer.promise;
  });
  return { calls, answer };
}

/// The window's close started from the title bar, up to its question.
async function asked(b: Booted): Promise<void> {
  expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
  await settled(b);
}

/// The window's question answered Keep, with the desktop's answer to the
/// close held open: the page waits for the desktop's freeze.
async function admitted(b: Booted): Promise<Gate> {
  await asked(b);
  const gate = holdClose();
  b.cp.answerWindowQuestion("keep");
  await settled(b);
  return gate;
}

/// The desktop's freeze naming the gate of the close it admitted.
function gateFreeze(b: Booted, call: Answer): void {
  const f = call.finalize!;
  host.finalize({
    operationId: `op-${nextStep}`,
    requestId: `fin-${nextStep++}`,
    documentId: b.docId,
    action: "freeze_and_verify",
    reportRequestId: call.decision,
    intent: f.intent,
    disarmShortLease: true,
    leaseMs: 6000,
    deadHostBackstopMs: 180000,
    expectedDocumentEditRevision: f.expectedDocumentEditRevision,
    expectedProtectedTabLifetimeIds: f.expectedProtectedTabLifetimeIds,
    targets: f.targets,
  });
}

function reply(): unknown {
  return host.replies().at(-1)?.status;
}

/// What the page reads as after a freeze was answered.
function page(b: Booted) {
  return { reply: reply(), frozen: b.barrier.isPageFrozen(), phase: b.cp.closeView.phase, status: b.cp.closeView.status };
}

function shell(p: Page, session: string): TerminalTab {
  return p.harness.terminalTab({ id: "term-1", terminalSessionId: session, keyboardProtocolGeneration: 1 });
}

describe("the wait for the desktop's freeze", () => {
  test("ends by the clock: a freeze naming the gate 6,100 ms after the answer is stale though the wait's timer has not run, and the page is restored", async () => {
    const b = await boot();
    const gate = await admitted(b);
    const waiting = b.barrier.isPageFrozen();
    vi.setSystemTime(Date.now() + 6_100);
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect({ waiting, ...page(b) }).toEqual({ waiting: true, reply: "stale", frozen: false, phase: "idle", status: null });
  });

  test("of a burial Hide ends by the clock too: a freeze naming its gate 6,100 ms after the answer is stale though the wait's timer has not run, and the page is restored", async () => {
    const b = await boot();
    await asked(b);
    const answer = deferred<unknown>();
    const calls: Answer[] = [];
    host.answer("hide_window_from_close_confirm", (args) => {
      calls.push(args as Answer);
      return answer.promise;
    });
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    const waiting = { frozen: b.barrier.isPageFrozen(), intent: calls[0]?.finalize?.intent };
    vi.setSystemTime(Date.now() + 6_100);
    gateFreeze(b, calls[0]!);
    await settled(b);

    expect({ waiting, ...page(b) }).toEqual({
      waiting: { frozen: true, intent: "keep_on_device" },
      reply: "stale",
      frozen: false,
      phase: "idle",
      status: null,
    });
  });

  test("of a burial Hide still stands just before its end: a freeze naming its gate 5,999 ms after the answer holds", async () => {
    const b = await boot();
    await asked(b);
    const answer = deferred<unknown>();
    const calls: Answer[] = [];
    host.answer("hide_window_from_close_confirm", (args) => {
      calls.push(args as Answer);
      return answer.promise;
    });
    b.cp.answerWindowQuestion("hide");
    await settled(b);
    vi.setSystemTime(Date.now() + 5_999);
    gateFreeze(b, calls[0]!);
    await settled(b);

    expect({ reply: reply(), frozen: b.barrier.isPageFrozen() }).toEqual({ reply: "frozen_ok", frozen: true });
    answer.resolve("departing");
    await settled(b);
  });

  test("still stands just before its end: a freeze naming the gate 5,999 ms after the answer holds", async () => {
    const b = await boot();
    const gate = await admitted(b);
    vi.setSystemTime(Date.now() + 5_999);
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect({ reply: reply(), frozen: b.barrier.isPageFrozen() }).toEqual({ reply: "frozen_ok", frozen: true });
    gate.answer.resolve("closed");
    await settled(b);
  });
});

describe("a freeze for a window that is no longer the one the answer was about", () => {
  test("a terminal opened since the answer is stale, and the page is restored", async () => {
    const b = await boot();
    const gate = await admitted(b);
    pane(b.p).tabs.push(shell(b.p, "sess-new"));
    b.p.flush();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect(page(b)).toEqual({ reply: "stale", frozen: false, phase: "idle", status: STALE });
  });

  test("a terminal whose shell was replaced since the answer is stale", async () => {
    const b = await boot((p) => [shell(p, "sess-1")]);
    const gate = await admitted(b);
    (pane(b.p).tabs.find((t) => t.id === "term-1") as TerminalTab).terminalSessionId = "sess-2";
    b.p.flush();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect(page(b)).toEqual({ reply: "stale", frozen: false, phase: "idle", status: STALE });
  });

  test("a clean tab closed and opened again under its id since the answer is stale", async () => {
    const clean = (p: Page): FileTab => p.harness.fileTab({ id: "t2", path: "notes/b.md", content: SAVED, saved: SAVED });
    const b = await boot((p) => [clean(p)]);
    const gate = await admitted(b);
    const before = life(b.p, "t2");
    pane(b.p).tabs = [b.p.harness.readTab("t1")!, clean(b.p)];
    b.p.flush();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect({ reopened: life(b.p, "t2") !== before, ...page(b) }).toEqual({
      reopened: true,
      reply: "stale",
      frozen: false,
      phase: "idle",
      status: STALE,
    });
  });

  test("a terminal opened since the answer is judged before a tab newly at risk: stale, not newly_protected", async () => {
    const b = await boot((p) => [p.harness.fileTab({ id: "t2", path: "notes/b.md", content: SAVED, saved: SAVED })]);
    const gate = await admitted(b);
    b.p.harness.readTab("t2")!.fileMissing = { path: "notes/b.md", fragment: null };
    pane(b.p).tabs.push(shell(b.p, "sess-new"));
    b.p.flush();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect(reply()).toBe("stale");
  });

  test("a tab newly at risk in a window otherwise as it was is newly_protected", async () => {
    const b = await boot((p) => [p.harness.fileTab({ id: "t2", path: "notes/b.md", content: SAVED, saved: SAVED })]);
    const gate = await admitted(b);
    b.p.harness.readTab("t2")!.fileMissing = { path: "notes/b.md", fragment: null };
    b.p.flush();
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect(reply()).toBe("newly_protected");
  });

  test("a window with a terminal that is as it was at the answer holds", async () => {
    const b = await boot((p) => [shell(p, "sess-1")]);
    const gate = await admitted(b);
    gateFreeze(b, gate.calls[0]!);
    await settled(b);

    expect({ reply: reply(), frozen: b.barrier.isPageFrozen() }).toEqual({ reply: "frozen_ok", frozen: true });
    gate.answer.resolve("closed");
    await settled(b);
  });
});

describe("a freeze behind the barrier the answer raised", () => {
  test("asks about new input without draining it and refuses admission when some is pending", async () => {
    const b = await boot();
    const gate = await admitted(b);
    let holds = 0;
    const editor = { send: () => {}, hold: () => ((holds += 1), false), pending: () => true };
    const stop = b.p.tabs.registerPendingEditFlush("t1", editor);
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    stop();

    expect({ holds, ...page(b) }).toEqual({ holds: 0, reply: "stale", frozen: false, phase: "idle", status: STALE });
  });

  test.each(["empty", "unmounted"])("a frozen editor whose queue became %s cannot clear an earlier unread mark", async (queue) => {
    const b = await boot();
    const gate = await admitted(b);
    let unread = true;
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => unread });
    b.p.copies.flushEditsToRecovery();
    expect(b.p.copies.inputUncaptured(life(b.p))).toBe(true);
    unread = false;
    if (queue === "unmounted") stop();
    b.p.copies.flushEditsToRecovery();
    const marked = b.p.copies.inputUncaptured(life(b.p));
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    b.p.copies.flushEditsToRecovery();
    const after = b.p.copies.inputUncaptured(life(b.p));
    stop();

    expect({ marked, after, ...page(b) }).toEqual({ marked: true, after: false, reply: "stale", frozen: false, phase: "idle", status: STALE });
  });

  test("reads no editor again, and is stale when an editor holds input a hold since the answer could not read", async () => {
    const b = await boot();
    const gate = await admitted(b);
    let unread = true;
    let holds = 0;
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => ((holds += 1), unread) });
    // The page hides: its capture finds input the editor cannot read yet.
    hide(b.p);
    const noted = b.p.copies.inputUncaptured(life(b.p));
    // Read through the raised barrier, the editor would drop that input and
    // answer that none is left.
    unread = false;
    holds = 0;
    gateFreeze(b, gate.calls[0]!);
    await settled(b);
    stop();

    expect({ noted, holds, ...page(b) }).toEqual({ noted: true, holds: 0, reply: "stale", frozen: false, phase: "idle", status: STALE });
  });
});

describe("the targets the desktop is handed", () => {
  test("are read after the answer's check proved the copies, so a copy that check stored again is named as it now stands", async () => {
    const b = await boot();
    await asked(b);
    const shown = b.p.copies.copyFieldsOf(life(b.p));
    // The stored copy is gone by the time the person answers: the check
    // stores it again.
    localStorage.clear();
    const gate = holdClose();
    b.cp.answerWindowQuestion("keep");
    await settled(b);
    const now = b.p.copies.copyFieldsOf(life(b.p));
    const sent = gate.calls[0]!.finalize!.targets[0]!;

    expect({ moved: now.revision !== shown.revision, sent: [sent.copyId, sent.storageKey, sent.revision] }).toEqual({
      moved: true,
      sent: [now.copyId, now.storageKey, now.revision],
    });
    gate.answer.resolve("kept");
    await settled(b);
  });
});
