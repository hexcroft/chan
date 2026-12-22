// @vitest-environment jsdom
//
// The close controller's surface for a tab's or a pane's close and for the
// phone's leaves: the slot taken for named lifetimes, the capture check over
// those targets only (an editor in a pane that stays keeps taking input),
// the discard of their copies under the close's own operation, the end that
// lowers the barrier, a host request meeting such a close, and the phone's
// Close and forced return to Computers.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fakeHost, microtasks, PREFLIGHT_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, hide, openPage, recoveryKeys, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type Barrier = typeof import("./closeBarrier.svelte");
type CloseStateModule = typeof import("./closeState.svelte");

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
  state: CloseStateModule;
  docId: string;
}

/// Two panes: A holds t1 (unsaved) and B holds t2.
async function boot(paneB: Partial<FileTab> = {}, commands = PREFLIGHT_COMMANDS): Promise<Booted> {
  const p = await openPage(manager, "a");
  const a = p.harness.fileTab({ id: "t1", path: "notes/a.md", content: "unsaved one", saved: SAVED });
  const bTab = p.harness.fileTab({ id: "t2", path: "notes/b.md", content: SAVED, saved: SAVED, ...paneB });
  p.harness.resetLayout([a]);
  p.tabs.layout.nodes["pane-b"] = { kind: "leaf", id: "pane-b", tabs: [bTab], activeTabId: "t2" };
  p.flush();
  host = fakeHost({ commands });
  const cp = (await import("./closePreflight.svelte")) as Controller;
  const barrier = (await import("./closeBarrier.svelte")) as Barrier;
  const state = (await import("./closeState.svelte")) as CloseStateModule;
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  return { p, cp, barrier, state, docId: cp.closeDocumentId()! };
}

function life(p: Page, id: string): string {
  return p.harness.readTab(id)!.tabLifetimeId;
}

async function decided(b: Booted) {
  const close = b.cp.beginLocalClose([life(b.p, "t1")], ["pane-test"])!;
  const reading = await b.cp.drainLocalClose(close);
  b.cp.recordLocalConsent(close, reading!);
  return close;
}

describe("a tab's or a pane's close", () => {
  test("drains and reads only its targets", async () => {
    const b = await boot({ content: "unsaved two" });
    const close = b.cp.beginLocalClose([life(b.p, "t1")], ["pane-test"])!;
    const reading = await b.cp.drainLocalClose(close);

    expect({ tabs: reading!.tabs.map((t) => t.tabId), atRisk: reading!.atRisk, stored: b.p.copies.copyStatus(life(b.p, "t1")).stored }).toEqual({
      tabs: ["t1"],
      atRisk: [life(b.p, "t1")],
      stored: true,
    });
  });

  test("an ok capture check freezes its targets only: an editor in the pane that stays keeps taking input", async () => {
    const b = await boot();
    const close = await decided(b);
    const check = b.cp.checkLocalClose(close, { needStored: false });

    expect({
      kind: check.kind,
      target: b.barrier.isLifetimeFrozen(life(b.p, "t1")),
      survivor: b.barrier.isLifetimeFrozen(life(b.p, "t2")),
      page: b.barrier.isPageFrozen(),
      survivorPaneRefused: b.barrier.closeBarrierRefuses({ panes: ["pane-b"] }),
    }).toEqual({ kind: "ok", target: true, survivor: false, page: false, survivorPaneRefused: false });
  });

  test("unreadable input fails the check before any barrier", async () => {
    const b = await boot();
    const close = await decided(b);
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => true });
    const check = b.cp.checkLocalClose(close, { needStored: false });
    stop();

    expect([check.kind, b.barrier.isLifetimeFrozen(life(b.p, "t1"))]).toEqual(["input", false]);
  });

  test("an edit after the decision fails the check as moved and leaves no barrier", async () => {
    const b = await boot();
    const close = await decided(b);
    b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t1")!, "typed after");
    b.p.flush();

    expect([b.cp.checkLocalClose(close, { needStored: false }).kind, b.barrier.isLifetimeFrozen(life(b.p, "t1"))]).toEqual([
      "moved",
      false,
    ]);
  });

  test("an edit in a tab outside the close is no change to it, and its copies still go", async () => {
    const b = await boot();
    const close = await decided(b);
    b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t2")!, "typed in pane B");
    b.p.flush();

    expect(b.cp.checkLocalClose(close, { needStored: false }).kind).toBe("ok");
  });

  test("a keep whose copy cannot be stored fails the check with the storage reason", async () => {
    const b = await boot();
    const close = await decided(b);
    localStorage.clear();
    writeFault = (k) => (k.startsWith("chan:recovery:") ? new DOMException("full", "QuotaExceededError") : undefined);
    const check = b.cp.checkLocalClose(close, { needStored: true });

    expect([check.kind, check.kind === "storage" ? check.failure : null, b.barrier.isLifetimeFrozen(life(b.p, "t1"))]).toEqual([
      "storage",
      "quota",
      false,
    ]);
  });

  test("a keep under a Keep policy that withholds it fails the check as the policy's, with every copy stored, and leaves no barrier", async () => {
    const b = await boot();
    const close = await decided(b);
    b.state.setKeepPolicyForTests({ [b.state.currentKeepPlatform()]: false });
    try {
      const check = b.cp.checkLocalClose(close, { needStored: true });

      expect({
        kind: check.kind,
        reasons: check.kind === "policy" ? check.reading.copyFailureReasons : null,
        stored: b.p.copies.copyStatus(life(b.p, "t1")).stored,
        frozen: b.barrier.isLifetimeFrozen(life(b.p, "t1")),
        withoutKeep: b.cp.checkLocalClose(close, { needStored: false }).kind,
      }).toEqual({ kind: "policy", reasons: [], stored: true, frozen: false, withoutKeep: "ok" });
    } finally {
      b.state.setKeepPolicyForTests(null);
    }
  });

  test("discards its targets' copies under its own operation, then the end lowers the barrier and lifts their fences", async () => {
    const b = await boot();
    const close = await decided(b);
    b.cp.checkLocalClose(close, { needStored: false });
    const lifetime = life(b.p, "t1");
    const commit = b.cp.discardLocalCopies(close, [lifetime]);
    const fenced = b.p.copies.isWriteFenced(lifetime);
    b.cp.finishLocalClose(close, "removed");

    expect({
      commit: [commit.aborted, commit.results.map((r) => r.status)],
      fenced,
      keys: recoveryKeys().length,
      after: [b.p.copies.isWriteFenced(lifetime), b.barrier.isLifetimeFrozen(lifetime)],
    }).toEqual({ commit: [null, ["success"]], fenced: true, keys: 0, after: [false, false] });
  });

  test("discards nothing before its capture check held", async () => {
    const b = await boot();
    const close = await decided(b);
    const commit = b.cp.discardLocalCopies(close, [life(b.p, "t1")]);

    expect({ aborted: commit.aborted, keys: recoveryKeys().length, fenced: b.p.copies.isWriteFenced(life(b.p, "t1")) }).toEqual({
      aborted: "not-frozen",
      keys: 1,
      fenced: false,
    });
  });

  test("a restored end stores every copy again and lowers the barrier", async () => {
    const b = await boot();
    const close = await decided(b);
    b.cp.checkLocalClose(close, { needStored: false });
    b.cp.finishLocalClose(close, "restored");

    expect([b.barrier.isLifetimeFrozen(life(b.p, "t1")), recoveryKeys().length]).toEqual([false, 1]);
  });

  test("a later check of the same close reads no editor behind the barrier its first check raised", async () => {
    const b = await boot();
    const close = await decided(b);
    const first = b.cp.checkLocalClose(close, { needStored: false }).kind;
    let holds = 0;
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => ((holds += 1), false) });
    const later = b.cp.checkLocalClose(close, { needStored: false }).kind;
    stop();

    expect({ first, later, holds, frozen: b.barrier.isLifetimeFrozen(life(b.p, "t1")) }).toEqual({
      first: "ok",
      later: "ok",
      holds: 0,
      frozen: true,
    });
  });

  test("a later check fails on input a hold since the first could not read, without reading the editor again, and lowers the barrier", async () => {
    const b = await boot();
    const close = await decided(b);
    b.cp.checkLocalClose(close, { needStored: false });
    let unread = true;
    let holds = 0;
    const stop = b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => ((holds += 1), unread) });
    // The page hides: its capture finds input the editor cannot read yet.
    hide(b.p);
    // Read through the raised barrier, the editor would drop that input and
    // answer that none is left.
    unread = false;
    holds = 0;
    const later = b.cp.checkLocalClose(close, { needStored: false }).kind;
    stop();

    expect({ later, holds, frozen: b.barrier.isLifetimeFrozen(life(b.p, "t1")) }).toEqual({ later: "input", holds: 0, frozen: false });
  });

  test("a drain a host request displaced in the same turn answers nothing: the close is no longer the page's", async () => {
    const b = await boot();
    const close = b.cp.beginLocalClose([life(b.p, "t1")], ["pane-test"])!;
    const drained = b.cp.drainLocalClose(close);
    host.request({ requestId: "q1", documentId: b.docId, action: "quit", mode: "report_only", drainMs: 0, activeTransfer: "none" });
    const reading = await drained;
    await microtasks();
    await settle(b.p);

    expect({ reading, reported: host.reports().map((r) => r.requestId) }).toEqual({ reading: null, reported: ["q1"] });
  });

  test("takes no slot while another close holds the page", async () => {
    const b = await boot();
    const first = b.cp.beginLocalClose([life(b.p, "t1")], ["pane-test"]);

    expect([first !== null, b.cp.beginLocalClose([life(b.p, "t2")], ["pane-b"])]).toEqual([true, null]);
  });

  test("a host request while it is still deciding resolves it as Keep editing: its later steps do nothing", async () => {
    const b = await boot();
    const close = await decided(b);
    host.request({ requestId: "q1", documentId: b.docId, action: "quit", mode: "report_only", drainMs: 0, activeTransfer: "none" });
    await microtasks();
    await settle(b.p);

    expect({ check: b.cp.checkLocalClose(close, { needStored: false }).kind, reported: host.reports().map((r) => r.decision) }).toEqual({
      check: "gone",
      reported: [null],
    });
  });

  test("a host request once it holds ownership gets a truthful report with cancel, and its freeze is stale", async () => {
    const b = await boot();
    const close = await decided(b);
    b.cp.checkLocalClose(close, { needStored: false });
    host.request({ requestId: "q1", documentId: b.docId, action: "hide", mode: "interactive", drainMs: 0, activeTransfer: "none" });
    await microtasks();
    await settle(b.p);
    const report = host.reports().at(-1)!;
    host.finalize({
      operationId: "op-x",
      requestId: "f-x",
      documentId: b.docId,
      action: "freeze_and_verify",
      reportRequestId: "q1",
      intent: "keep_on_device",
      disarmShortLease: true,
      leaseMs: 6000,
      deadHostBackstopMs: 180000,
      expectedDocumentEditRevision: report.documentEditRevision,
      expectedProtectedTabLifetimeIds: [],
      targets: [],
    });
    await microtasks();

    expect({ decision: report.decision, reply: host.replies().at(-1)!.status, ours: b.barrier.isLifetimeFrozen(life(b.p, "t1")) }).toEqual({
      decision: "cancel",
      reply: "stale",
      ours: true,
    });
  });
});

describe("the phone's leaves", () => {
  test("a Close the app kept keeps the page, tries nothing else, and says why unless the person chose it", async () => {
    const b = await boot();
    host.answer("request_close_window", () => ({ outcome: "stayed_on_page", reason: "launcher_unavailable" }));
    const kept = await b.cp.requestHostWindowClose();
    const status = b.cp.closeView.status;
    b.cp.dismissCloseStatus();
    host.answer("request_close_window", () => ({ outcome: "stayed_on_page", reason: "user_cancelled" }));
    const cancelled = await b.cp.requestHostWindowClose();

    expect({
      kept,
      status,
      cancelled,
      cancelledStatus: b.cp.closeView.status,
      commands: host.commands().filter((c) => c === "mobile_back_to_computers" || c === "request_close_window"),
    }).toEqual({
      kept: false,
      status: "close kept: launcher_unavailable",
      cancelled: false,
      cancelledStatus: null,
      commands: ["request_close_window", "request_close_window"],
    });
  });

  test("the server's forced return flushes every copy, skipping a fenced lifetime, then names its reason", async () => {
    const b = await boot({ content: "unsaved two" }, [...PREFLIGHT_COMMANDS, "mobile_back_to_computers"]);
    const close = await decided(b);
    b.cp.checkLocalClose(close, { needStored: false });
    b.cp.discardLocalCopies(close, [life(b.p, "t1")]);
    b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t2")!, "unsaved two, more");
    const went = await b.cp.returnToComputersForced({ reason: "window_hidden", windowId: "w-1" });

    expect({
      went,
      sent: host.sent("mobile_back_to_computers"),
      fencedKept: b.p.copies.copyStatus(life(b.p, "t1")).stored,
      other: b.p.copies.copyStatus(life(b.p, "t2")).stored,
    }).toEqual({ went: true, sent: [{ reason: "window_hidden", windowId: "w-1" }], fencedKept: false, other: true });
  });
});
