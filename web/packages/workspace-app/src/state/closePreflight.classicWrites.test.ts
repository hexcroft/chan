// @vitest-environment jsdom
//
// The classic writes of a close of the whole page: the window's own close
// and a close the host asks about. From the close's drain until it ends, no
// tab of the page takes a classic write: an autosave that comes due and a
// pass queued behind a running save write nothing, and a tab opened meanwhile
// is held from the question that names it. A save already running when the
// close begins is waited on within the drain's budget, so the question or the
// report names only what is still at risk, and a save that still runs past
// the budget leaves its tab named with the sentence that it may still
// complete. Where the page goes on, autosave is armed again for what is left
// to save; a page that departed arms nothing. A host's report freezes
// nothing, and its freeze holds the writes again until the host commits or
// the page restores. A window handed to the host's own question holds
// nothing of its own while the host asks, and nothing is armed once it
// departed.
//
// A fake desktop answers each invoke; the real tabs, recovery copies, close
// state and controller run on one simulated page with fake timers, and the
// file API's write is stood in for, so a test counts each classic write.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred, fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab, LeafNode } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type ClientModule = typeof import("../api/client");
type WriteAnswer = Awaited<ReturnType<ClientModule["api"]["write"]>>;

const SAVED = "saved\n";
const WRITTEN = { mtime: 200, mtime_ns: "200000000000" } as WriteAnswer;
const SAVE_RUNNING = "A save is still running and may still complete.";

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
  api: ClientModule["api"];
  pane: string;
  docId: string;
}

let nextDecision = 1;

function decision(): Record<string, unknown> {
  return {
    id: `dec-${nextDecision++}`,
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "departing",
  };
}

/// A classic tab of `t<n>` at `notes/<n>.md` holding `content` over what was
/// saved.
function classic(p: Page, n: number, content: string): FileTab {
  return p.harness.fileTab({ id: `t${n}`, path: `notes/${n}.md`, content, saved: SAVED, savedMtimeNs: "100" });
}

/// A page whose one pane holds a classic tab for each of `contents`.
async function boot(...contents: string[]): Promise<Booted> {
  const p = await openPage(manager, "a");
  const pane = p.harness.resetLayout(contents.map((content, i) => classic(p, i + 1, content)));
  p.flush();
  host = fakeHost();
  host.answer("prepare_window_close", () => decision());
  const cp = (await import("./closePreflight.svelte")) as Controller;
  const { api } = (await import("../api/client")) as ClientModule;
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  return { p, cp, api, pane: pane.id, docId: cp.closeDocumentId()! };
}

function tab(b: Booted, id = "t1"): FileTab {
  return b.p.harness.readTab(id)!;
}

function held(b: Booted, id = "t1"): boolean {
  return b.p.tabs.classicWriteSuspended(tab(b, id).tabLifetimeId);
}

/// Open a classic tab `t<n>` holding `content` in the page's pane.
function open(b: Booted, n: number, content: string): void {
  (b.p.tabs.layout.nodes[b.pane] as LeafNode).tabs.push(classic(b.p, n, content));
  b.p.flush();
}

async function settled(b: Booted): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
}

function named(b: Booted): string[] | undefined {
  return b.cp.closeView.question?.atRisk.map((t) => t.tabId);
}

function request(b: Booted, requestId: string, mode: string): void {
  host.request({ requestId, documentId: b.docId, action: "close", mode, drainMs: 2000, activeTransfer: "none" });
}

/// The host's discard freeze matched to `report`, as the host sends it for
/// the report's tabs; `over` changes what it sends.
function freeze(b: Booted, report: Record<string, unknown>, over: Record<string, unknown> = {}): void {
  host.finalize({
    operationId: "op-h",
    requestId: "fin-1",
    documentId: b.docId,
    action: "freeze_and_verify",
    reportRequestId: report.requestId,
    intent: "discard",
    disarmShortLease: false,
    leaseMs: 6000,
    deadHostBackstopMs: 180000,
    expectedDocumentEditRevision: report.documentEditRevision,
    expectedProtectedTabLifetimeIds: [tab(b).tabLifetimeId],
    targets: (report.tabs as Array<Record<string, unknown>>).map(({ needsCopy: _n, ...t }) => t),
    ...over,
  });
}

describe("the window's own close", () => {
  test("an autosave due while its question is up writes nothing, and Keep editing arms it again", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await settled(b);
    const asking = { named: named(b), held: held(b) };
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(1_000);
    const whileAsked = write.mock.calls.length;
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    const released = held(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ asking, whileAsked, released, after: write.mock.calls.length, saved: tab(b).saved }).toEqual({
      asking: { named: ["t1"], held: true },
      whileAsked: 0,
      released: false,
      after: 1,
      saved: "unsaved one",
    });
  });

  test("an autosave that comes due while it drains writes nothing", async () => {
    const b = await boot("typed\n", "unsaved two");
    const first = deferred<WriteAnswer>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    b.p.tabs.scheduleAutosave(b.pane, "t2");
    await vi.advanceTimersByTimeAsync(1_000);
    const draining = { question: b.cp.closeView.question, writes: write.mock.calls.length };
    first.resolve(WRITTEN);
    await saving;
    await settled(b);
    const asked = named(b);
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ draining, asked, after: write.mock.calls.length, saved: tab(b, "t2").saved }).toEqual({
      draining: { question: null, writes: 1 },
      asked: ["t2"],
      after: 2,
      saved: "unsaved two",
    });
  });

  test("a save running as it begins that ends within the drain is waited on, and the question no longer names its tab", async () => {
    const b = await boot("typed\n");
    const first = deferred<WriteAnswer>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await vi.advanceTimersByTimeAsync(500);
    const early = b.cp.closeView.question;
    first.resolve(WRITTEN);
    await saving;
    await settled(b);

    expect({
      early,
      named: named(b),
      saveSentence: b.cp.closeView.question?.saveSentence,
      writes: write.mock.calls.length,
      saved: tab(b).saved,
    }).toEqual({ early: null, named: [], saveSentence: null, writes: 1, saved: "typed\n" });
  });

  test("a save still running past the drain's budget leaves its tab named with the save sentence, and the pass queued behind it writes nothing", async () => {
    const b = await boot("typed\n");
    const first = deferred<WriteAnswer>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    b.p.tabs.setTabContent(tab(b), "typed more\n");
    const queued = b.p.tabs.saveTab(tab(b));
    await vi.advanceTimersByTimeAsync(1_999);
    const early = b.cp.closeView.question;
    await vi.advanceTimersByTimeAsync(1);
    await settled(b);
    const question = { named: named(b), saveSentence: b.cp.closeView.question?.saveSentence };
    first.resolve(WRITTEN);
    await saving;
    await queued;
    await settled(b);
    const whileAsked = write.mock.calls.length;
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ early, question, whileAsked, after: write.mock.calls.length, saved: tab(b).saved }).toEqual({
      early: null,
      question: { named: ["t1"], saveSentence: SAVE_RUNNING },
      whileAsked: 1,
      after: 2,
      saved: "typed more\n",
    });
  });

  test("a tab opened while its question is up is held from the question that names it", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await settled(b);
    open(b, 2, "unsaved two");
    b.cp.answerWindowQuestion("keep");
    await settled(b);
    const asked = named(b);
    b.p.tabs.scheduleAutosave(b.pane, "t2");
    await vi.advanceTimersByTimeAsync(1_000);
    const whileAsked = write.mock.calls.length;
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ asked, whileAsked, after: write.mock.calls.length }).toEqual({ asked: ["t1", "t2"], whileAsked: 0, after: 2 });
  });

  test("a close that departed arms nothing, and an autosave that comes due after it writes nothing", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    host.answer("answer_window_close", (args) => {
      const { decision: id, finalize: f } = args as { decision: string; finalize: Record<string, unknown> };
      host.finalize({
        operationId: "op-1",
        requestId: "fin-1",
        documentId: b.docId,
        action: "freeze_and_verify",
        reportRequestId: id,
        intent: f.intent,
        disarmShortLease: true,
        leaseMs: 6000,
        deadHostBackstopMs: 180000,
        expectedDocumentEditRevision: f.expectedDocumentEditRevision,
        expectedProtectedTabLifetimeIds: f.expectedProtectedTabLifetimeIds,
        targets: f.targets,
      });
      return "closed";
    });
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await settled(b);
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    b.cp.answerWindowQuestion("keep");
    await settled(b);
    const phase = b.cp.closeView.phase;
    await vi.advanceTimersByTimeAsync(2_000);

    expect({ phase, writes: write.mock.calls.length, held: held(b) }).toEqual({ phase: "departed", writes: 0, held: true });
  });

  test("a Detach the desktop cancelled after the page moved holds nothing: an autosave after it writes", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const detach = deferred<unknown>();
    host.answer("request_tmux_detach", () => detach.promise);
    expect(b.cp.beginWindowClose({ source: "red-dot", tmuxSessionId: "sess-1" })).toBe("started");
    await settled(b);
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    b.p.tabs.setTabContentByPerson(tab(b), "typed during the host's question");
    b.p.flush();
    detach.resolve({ outcome: "cancelled" });
    await settled(b);
    const dropped = { phase: b.cp.closeView.phase, question: b.cp.closeView.question };
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ dropped, writes: write.mock.calls.length, held: held(b) }).toEqual({
      dropped: { phase: "idle", question: null },
      writes: 1,
      held: false,
    });
  });

  test("a Detach that detached arms nothing, and an autosave that comes due after it writes nothing", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    host.answer("request_tmux_detach", () => ({ outcome: "detached" }));
    expect(b.cp.beginWindowClose({ source: "red-dot", tmuxSessionId: "sess-1" })).toBe("started");
    await settled(b);
    b.cp.answerWindowQuestion("detach");
    await settled(b);
    const phase = b.cp.closeView.phase;
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(2_000);

    expect({ phase, writes: write.mock.calls.length, held: held(b) }).toEqual({ phase: "departed", writes: 0, held: true });
  });
});

describe("a close the host asks about", () => {
  test("a save running at the request that ends within its drain is waited on, and the report names nothing at risk", async () => {
    const b = await boot("typed\n");
    const first = deferred<WriteAnswer>();
    vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    request(b, "req-1", "report_only");
    await vi.advanceTimersByTimeAsync(500);
    const early = host.reports().length;
    first.resolve(WRITTEN);
    await saving;
    await settled(b);

    expect({ early, reports: host.reports().map((r) => [r.phase, r.unconfirmedCount, r.tabNames]) }).toEqual({
      early: 0,
      reports: [["done", 0, []]],
    });
  });

  test("a newer request ends the older one's wait on a running save at once: its timer goes and it never reports", async () => {
    const b = await boot("typed\n");
    const first = deferred<WriteAnswer>();
    vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    // Back to the saved text while the save runs, so no autosave is armed
    // when a request lets the tab go.
    b.p.tabs.setTabContent(tab(b), SAVED);
    const timers = vi.getTimerCount();
    request(b, "r-old", "report_only");
    const waiting = vi.getTimerCount() - timers;
    host.request({ requestId: "r-new", documentId: b.docId, action: "close", mode: "report_only", drainMs: 0, activeTransfer: "none" });
    const after = vi.getTimerCount() - timers;
    await vi.advanceTimersByTimeAsync(0);
    await settled(b);
    const reported = host.reports().map((r) => r.requestId);
    first.resolve(WRITTEN);
    await saving;

    expect({ waiting, after, reported }).toEqual({ waiting: 1, after: 1, reported: ["r-new"] });
  });

  test.each([
    ["whose ACK fails", "close_preflight_ack", () => true],
    ["whose asking the host refuses", "close_preflight_report", (args: unknown) => (args as { report: { phase: string } }).report.phase === "asking"],
  ])("a request %s holds nothing once it ends: an autosave after it writes", async (_name, cmd, refuses) => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    host.answer(cmd, (args) => {
      if (refuses(args)) throw new Error("refused");
      return undefined;
    });
    request(b, "req-1", "interactive");
    await settled(b);
    const ended = { question: b.cp.closeView.question, held: held(b) };
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ ended, writes: write.mock.calls.length }).toEqual({ ended: { question: null, held: false }, writes: 1 });
  });

  test("an autosave due while the host's question is up writes nothing, and Keep editing arms it again", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "interactive");
    await settled(b);
    const asking = { named: named(b), held: held(b) };
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(1_000);
    const whileAsked = write.mock.calls.length;
    b.cp.answerHostQuestion("keep-editing");
    await settled(b);
    const released = held(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ asking, whileAsked, released, after: write.mock.calls.length }).toEqual({
      asking: { named: ["t1"], held: true },
      whileAsked: 0,
      released: false,
      after: 1,
    });
  });

  test("a tab opened while the host's question is up is held from the question that names it", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "interactive");
    await settled(b);
    open(b, 2, "unsaved two");
    b.cp.answerHostQuestion("discard");
    await settled(b);
    const asked = named(b);
    b.p.tabs.scheduleAutosave(b.pane, "t2");
    await vi.advanceTimersByTimeAsync(1_000);
    const whileAsked = write.mock.calls.length;
    b.cp.answerHostQuestion("keep-editing");
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ asked, whileAsked, after: write.mock.calls.length }).toEqual({ asked: ["t1", "t2"], whileAsked: 0, after: 2 });
  });

  test("its freeze holds the writes until the host restores the page, which arms autosave again", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "interactive");
    await settled(b);
    b.cp.answerHostQuestion("discard");
    await settled(b);
    const report = host.reports().at(-1)!;
    freeze(b, report);
    await settled(b);
    const frozen = { reply: host.replies().at(-1)?.status, held: held(b) };
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(1_000);
    const whileFrozen = write.mock.calls.length;
    host.finalize({ operationId: "op-h", requestId: "fin-2", documentId: b.docId, action: "resume_and_restore" });
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ report: [report.phase, report.decision], frozen, whileFrozen, after: write.mock.calls.length }).toEqual({
      report: ["done", "discard"],
      frozen: { reply: "frozen_ok", held: true },
      whileFrozen: 0,
      after: 1,
    });
  });

  test("a freeze found stale holds nothing once it is answered: an autosave after it writes", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "interactive");
    await settled(b);
    b.cp.answerHostQuestion("discard");
    await settled(b);
    const report = host.reports().at(-1)!;
    freeze(b, report, { expectedDocumentEditRevision: (report.documentEditRevision as number) + 1 });
    await settled(b);
    const answered = { reply: host.replies().at(-1)?.status, held: held(b) };
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ answered, writes: write.mock.calls.length }).toEqual({ answered: { reply: "stale", held: false }, writes: 1 });
  });
});
