// @vitest-environment jsdom
//
// What the window's close does to the window's session on this page. A close
// the desktop committed spends the terminal the window moved out and
// discards the window's session here too, so the page's exit flush cannot
// write the closed window's session again: on a desktop with the native
// join, on one without it, and for a control terminal's Close handed to the
// desktop. A burial keeps the window, hidden, and a close the desktop kept,
// found stale or cannot say the end of discards nothing. The owning
// terminal's exit the desktop holds a decision for keeps the window's
// session record while it is held; with no exit pending the desktop has no
// decision, and nothing is kept, answered or said.
//
// A fake desktop answers each invoke; the real tabs, recovery copies, close
// state and controller run on one simulated page. The store's local discard
// of the window's session and its retention of an exit are stood in for, so
// a test reads each call.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./store.svelte", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./store.svelte")>()),
  discardWindowSessionLocal: vi.fn(),
  retainNativeTerminalExit: vi.fn(),
}));

import { fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { Tab } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type Store = typeof import("./store.svelte");

let manager: FakeLockManager;
let host: FakeHost;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(async () => {
  const cp = (await import("./closePreflight.svelte")) as Controller;
  cp.resetClosePreflightForTests();
  host?.remove();
  closePages();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface Booted {
  p: Page;
  cp: Controller;
  store: Store;
  docId: string;
}

let nextDecision = 1;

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

/// A page whose one pane held a terminal that moved to another window, so
/// the pane is empty and the move is the window's last; the desktop answers
/// `prepare_window_close` with `prepared`.
async function boot(prepared: (args: { terminalExit?: boolean }) => unknown = () => decision()): Promise<Booted> {
  const p = await openPage(manager, "a");
  const pane = p.harness.resetLayout([p.harness.terminalTab({ id: "moved", terminalSessionId: "moved-shell" }) as Tab]);
  p.tabs.markTerminalMovingOut("moved");
  await p.tabs.closeTab(pane.id, "moved", { force: true });
  p.flush();
  host = fakeHost();
  host.answer("prepare_window_close", (args) => prepared(args as { terminalExit?: boolean }));
  const cp = (await import("./closePreflight.svelte")) as Controller;
  const store = (await import("./store.svelte")) as Store;
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  vi.mocked(store.discardWindowSessionLocal).mockClear();
  vi.mocked(store.retainNativeTerminalExit).mockClear();
  return { p, cp, store, docId: cp.closeDocumentId()! };
}

async function settled(b: Booted): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
}

/// The title bar's close, up to its question.
async function asked(b: Booted): Promise<void> {
  expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
  await settled(b);
}

/// The desktop's freeze naming the gate of the window close it admitted,
/// with the page's own finalize.
function gateFreeze(b: Booted, call: Record<string, unknown>): void {
  const f = call.finalize as Record<string, unknown>;
  host.finalize({
    operationId: "op-1",
    requestId: "fin-1",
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

/// What the window's session took from the close: the local discard's calls
/// and whether the moved-out terminal is still waiting to be spent.
function session(b: Booted): { discards: number; movedOut: boolean } {
  return {
    discards: vi.mocked(b.store.discardWindowSessionLocal).mock.calls.length,
    movedOut: b.p.tabs.peekLastMovedOutSession() !== null,
  };
}

describe("a window close the desktop committed", () => {
  test("a Close spends the moved-out terminal and discards the window's session here", async () => {
    const b = await boot();
    const before = session(b);
    let answer!: (value: unknown) => void;
    host.answer("answer_window_close", (args) => {
      gateFreeze(b, args as Record<string, unknown>);
      return new Promise((resolve) => (answer = resolve));
    });
    await asked(b);
    b.cp.answerWindowQuestion("close");
    await settled(b);
    const proved = host.replies().at(-1)?.shortLeaseDisarmed;
    answer("closed");
    await settled(b);

    expect({ before, proved, after: session(b), phase: b.cp.closeView.phase }).toEqual({
      before: { discards: 0, movedOut: true },
      proved: true,
      after: { discards: 1, movedOut: false },
      phase: "departed",
    });
  });

  test("a Close on a desktop without the native join does the same", async () => {
    const b = await boot(() => decision({ close_redirects_to_host: undefined, hide_consequence: undefined }));
    host.answer("answer_window_close", () => "closed");
    await asked(b);
    b.cp.answerWindowQuestion("close");
    await settled(b);

    expect({ after: session(b), phase: b.cp.closeView.phase }).toEqual({
      after: { discards: 1, movedOut: false },
      phase: "departed",
    });
  });

  test("a control terminal's Close the desktop's own question ended in a close does the same", async () => {
    const b = await boot(() => decision({ close_redirects_to_host: true }));
    host.answer("answer_window_close", () => "closed");
    await asked(b);
    b.cp.answerWindowQuestion("close");
    await settled(b);

    expect({ after: session(b), phase: b.cp.closeView.phase }).toEqual({
      after: { discards: 1, movedOut: false },
      phase: "departed",
    });
  });

  test("a burial keeps the window, hidden: nothing is discarded or spent", async () => {
    const b = await boot();
    host.answer("hide_window_from_close_confirm", (args) => {
      gateFreeze(b, args as Record<string, unknown>);
      return "departing";
    });
    await asked(b);
    b.cp.answerWindowQuestion("hide");
    await settled(b);

    expect({ after: session(b), phase: b.cp.closeView.phase }).toEqual({
      after: { discards: 0, movedOut: true },
      phase: "departed",
    });
  });
});

describe("a window close the desktop did not commit", () => {
  test.each([
    ["kept", "idle"],
    ["stale", "idle"],
    ["indeterminate", "inert"],
  ])("an answer of %s discards nothing and spends nothing", async (answer, phase) => {
    const b = await boot();
    host.answer("answer_window_close", () => answer);
    await asked(b);
    b.cp.answerWindowQuestion("close");
    await settled(b);

    expect({ after: session(b), phase: b.cp.closeView.phase }).toEqual({ after: { discards: 0, movedOut: true }, phase });
  });
});

describe("the owning terminal's exit", () => {
  test("with a decision the desktop holds, the window keeps its session record", async () => {
    const b = await boot((args) => decision({ terminal_exit: args.terminalExit === true, last_shown: true }));
    expect(b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true })).toBe("started");
    await settled(b);

    expect({
      retained: vi.mocked(b.store.retainNativeTerminalExit).mock.calls.length,
      buttons: b.cp.closeView.question?.buttons.map((x) => x.label),
    }).toEqual({ retained: 1, buttons: ["Keep Window", "Close and Quit"] });
  });

  test("with no exit pending the desktop has no decision: nothing is kept, answered or said", async () => {
    const b = await boot((args) => (args.terminalExit === true ? null : decision()));
    expect(b.cp.beginWindowClose({ source: "terminal-exit", twoChoice: true })).toBe("started");
    await settled(b);

    expect({
      retained: vi.mocked(b.store.retainNativeTerminalExit).mock.calls.length,
      status: b.cp.closeView.status,
      question: b.cp.closeView.question,
      phase: b.cp.closeView.phase,
      answers: host.sent("answer_window_close"),
      next: b.cp.beginWindowClose({ source: "red-dot" }),
    }).toEqual({ retained: 0, status: null, question: null, phase: "idle", answers: [], next: "started" });
  });
});
