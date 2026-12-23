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
// nothing, yet the writes stay held for it until the freeze that names it,
// which holds them itself until the host commits or the page restores: no
// write lands between what the report said and what the host then does. A
// report lets the tabs go when the person cancelled, the host refused it, a
// newer close took over, or no freeze named it in time, and one that names
// nothing at risk holds nothing; each close ends its own hold only. A window handed to the host's own question holds nothing
// of its own while the host asks, and nothing is armed once it departed.
//
// A fake desktop answers each invoke; the real tabs, recovery copies, close
// state and controller run on one simulated page with fake timers, and the
// file API's write is stood in for, so a test counts each classic write.
//
// A save whose base is still hashing when the close begins is sent while the drain waits on it, and once the drain's budget has passed it sends nothing, under the question or the report's hold, and the window's or the host's question says no save is running. Those tests hold the hash, or the request once it is handed to fetch, and count the requests the real write sends.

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
/// How long a report that holds the page's writes waits for its freeze.
const REPORT_LIFE_MS = 180_000;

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
  vi.unstubAllGlobals();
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

/// A save of `t1` that waits on the hash of its base until `release`, with every request answered as an accepted write; `puts` counts the writes sent.
async function hashingSave(b: Booted): Promise<{ release(): void; puts(): number; saving: Promise<void> }> {
  const gate = deferred<ArrayBuffer>();
  const digest = vi.fn(() => gate.promise);
  vi.stubGlobal("crypto", { subtle: { digest }, randomUUID: crypto.randomUUID.bind(crypto), getRandomValues: crypto.getRandomValues.bind(crypto) });
  const transport = await import("../api/transport");
  const fetch = vi.fn(async (_url: string, _init?: RequestInit) => new Response(JSON.stringify(WRITTEN), { status: 200 }));
  transport.setFetchImpl(fetch);
  const saving = b.p.tabs.saveTab(tab(b));
  await settled(b);
  expect(digest).toHaveBeenCalledTimes(1);
  return { release: () => gate.resolve(new ArrayBuffer(32)), puts: () => fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length, saving };
}

/// A save of `t1` whose request is handed to fetch and held there until `finish`, every later request answered as an accepted write; `puts` counts the writes sent.
async function sentSave(b: Booted): Promise<{ finish(): void; puts(): number; saving: Promise<void> }> {
  vi.stubGlobal("crypto", { subtle: { digest: vi.fn(async () => new ArrayBuffer(32)) }, randomUUID: crypto.randomUUID.bind(crypto), getRandomValues: crypto.getRandomValues.bind(crypto) });
  const transport = await import("../api/transport");
  const held = deferred<Response>();
  const puts = (): number => fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length;
  const fetch = vi.fn((_url: string, init?: RequestInit) =>
    init?.method === "PUT" && puts() === 1 ? held.promise : Promise.resolve(new Response(JSON.stringify(WRITTEN), { status: 200 })));
  transport.setFetchImpl(fetch);
  const saving = b.p.tabs.saveTab(tab(b));
  await settled(b);
  expect(puts()).toBe(1);
  return { finish: () => held.resolve(new Response(JSON.stringify(WRITTEN), { status: 200 })), puts, saving };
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

  test("an autosave armed before the close began comes due under its question and writes nothing; Keep editing arms it again and it writes once", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(300);
    const armed = { writes: write.mock.calls.length, held: held(b) };
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await settled(b);
    const asking = { named: named(b), held: held(b) };
    await vi.advanceTimersByTimeAsync(600);
    const due = write.mock.calls.length;
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    await vi.advanceTimersByTimeAsync(799);
    const early = write.mock.calls.length;
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ armed, asking, due, early, after: write.mock.calls.length, saved: tab(b).saved }).toEqual({
      armed: { writes: 0, held: false },
      asking: { named: ["t1"], held: true },
      due: 0,
      early: 0,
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
    const first = await sentSave(b);
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    b.p.tabs.setTabContent(tab(b), "typed more\n");
    const queued = b.p.tabs.saveTab(tab(b));
    await vi.advanceTimersByTimeAsync(1_999);
    const early = b.cp.closeView.question;
    await vi.advanceTimersByTimeAsync(1);
    await settled(b);
    const question = { named: named(b), saveSentence: b.cp.closeView.question?.saveSentence };
    first.finish();
    await first.saving;
    await queued;
    await settled(b);
    const whileAsked = first.puts();
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ early, question, whileAsked, after: first.puts(), saved: tab(b).saved }).toEqual({
      early: null,
      question: { named: ["t1"], saveSentence: SAVE_RUNNING },
      whileAsked: 1,
      after: 2,
      saved: "typed more\n",
    });
  });

  test("a save running as it begins whose base is still hashing is sent within the drain, and the question no longer names its tab", async () => {
    const b = await boot("typed\n");
    const save = await hashingSave(b);
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await vi.advanceTimersByTimeAsync(500);
    const early = b.cp.closeView.question;
    save.release();
    await save.saving;
    await settled(b);

    expect({ early, named: named(b), puts: save.puts(), saved: tab(b).saved }).toEqual({ early: null, named: [], puts: 1, saved: "typed\n" });
  });

  test("a save whose base is hashed only past the drain's budget sends nothing while its question is up, which says no save is running", async () => {
    const b = await boot("typed\n");
    const save = await hashingSave(b);
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    await vi.advanceTimersByTimeAsync(2_000);
    await settled(b);
    const question = { named: named(b), saveSentence: b.cp.closeView.question?.saveSentence };
    save.release();
    await save.saving;
    await settled(b);

    expect({ question, puts: save.puts(), saved: tab(b).saved }).toEqual({ question: { named: ["t1"], saveSentence: null }, puts: 0, saved: SAVED });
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

  test("a window close a host request displaces in the same turn asks the desktop nothing and takes no hold over the host's", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    expect(b.cp.beginWindowClose({ source: "red-dot" })).toBe("started");
    request(b, "req-1", "report_only");
    await settled(b);
    const displaced = {
      prepares: host.sent("prepare_window_close").length,
      reports: host.reports().map((r) => r.requestId),
      question: b.cp.closeView.question,
      held: held(b),
    };
    // The host's close ends at a newer request the person answers Keep
    // editing; nothing of the displaced window close is left holding the tab.
    request(b, "req-2", "interactive");
    await settled(b);
    b.cp.answerHostQuestion("keep-editing");
    await settled(b);
    const ended = held(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ displaced, ended, writes: write.mock.calls.length }).toEqual({
      displaced: { prepares: 0, reports: ["req-1"], question: null, held: true },
      ended: false,
      writes: 1,
    });
  });
});

describe("a close the host asks about", () => {
  test("a tab opened during the drain waits for the host both before and after the report", async () => {
    const b = await boot("saving");
    const first = deferred<WriteAnswer>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    request(b, "req-1", "report_only");
    await settled(b);
    open(b, 2, "opened during drain");
    const during = held(b, "t2");
    b.p.tabs.scheduleAutosave(b.pane, "t2");
    await vi.advanceTimersByTimeAsync(801);
    first.resolve(WRITTEN);
    await saving;
    await settled(b);
    b.p.tabs.scheduleAutosave(b.pane, "t2");
    await vi.advanceTimersByTimeAsync(801);
    expect({ during, after: held(b, "t2"), count: host.reports().at(-1)?.unconfirmedCount, writes: write.mock.calls.length })
      .toEqual({ during: true, after: true, count: 1, writes: 1 });
  });

  test.each(["save", "move", "save here"])("an explicit %s after a report sends the person's text", async (action) => {
    const b = await boot("unsaved one");
    const t = tab(b);
    if (action === "save here") t.fileMissing = { path: t.path, fragment: null };
    vi.spyOn(b.api, "read").mockResolvedValue({ path: t.path, content: SAVED } as Awaited<ReturnType<typeof b.api.read>>);
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "report_only");
    await settled(b);
    expect(held(b)).toBe(true);
    if (action === "move") await b.p.tabs.closeFileTabAfterMove(b.pane, t.id);
    else if (action === "save here") await b.p.tabs.saveMissingTabHere(t.id);
    else await b.p.tabs.saveTab(t);
    expect(write).toHaveBeenCalledTimes(1);
    expect(b.p.tabs.classicWriteSuspended(t.tabLifetimeId)).toBe(false);
  });

  test.each(["replace", "strip"])("a hub edit after a report releases the hold on %s", async (action) => {
    const b = await boot(SAVED);
    const t = tab(b);
    vi.spyOn(b.api, "readStream").mockResolvedValue({
      path: t.path, content: SAVED, mtime: 2, mtime_ns: "2000", authority_version: null, writable: true, max_editable_bytes: 2097152,
    });
    // The load binds a pump, whose document socket is never answered here.
    (await import("../__tests__/replicaSync")).installDocSockets();
    const { pumpFor, tabDocFor } = await import("./tabDocs.svelte");
    expect(await b.p.tabs.refreshTabFromDisk(t.id)).toBe("installed");
    expect({ hub: typeof tabDocFor(t.id), pump: pumpFor(t.id) !== undefined }).toEqual({ hub: "object", pump: true });
    b.p.tabs.setTabContentByPerson(t, "unsaved  ");
    request(b, "req-1", "report_only");
    await settled(b);
    expect(held(b)).toBe(true);
    if (action === "replace") b.p.tabs.setTabContentByPerson(t, "changed");
    else b.p.tabs.stripTabTrailingWhitespace(t);
    expect(held(b)).toBe(false);
  });

  test.each(["already frozen", "frozen during read", "held during read", "replacement"])(
    "Save here preserves the missing-file state when %s",
    async (when) => {
      const b = await boot(SAVED);
      const t = tab(b);
      const missing = { path: t.path, fragment: null };
      t.fileMissing = missing;
      const barrier = await import("./closeBarrier.svelte");
      const pending = deferred<Awaited<ReturnType<typeof b.api.read>>>();
      const read = vi.spyOn(b.api, "read").mockImplementation(() => pending.promise);
      const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
      if (when === "already frozen") barrier.raiseCloseBarrier("closing", { kind: "page" });
      const saving = b.p.tabs.saveMissingTabHere(t.id);
      if (when === "frozen during read") barrier.raiseCloseBarrier("closing", { kind: "page" });
      if (when === "held during read") b.p.tabs.holdClassicWrites("holding", [t.tabLifetimeId]);
      if (when === "replacement") {
        const pane = b.p.tabs.layout.nodes[b.pane] as LeafNode;
        pane.tabs = [{ ...classic(b.p, 1, SAVED), fileMissing: missing }];
      }
      pending.resolve({ path: t.path, content: "other" } as Awaited<ReturnType<typeof b.api.read>>);
      await saving;
      barrier.lowerCloseBarrier("closing");
      b.p.tabs.releaseClassicWrites("holding");
      expect({ reads: read.mock.calls.length, writes: write.mock.calls.length, missing: tab(b).fileMissing })
        .toEqual({ reads: when === "already frozen" ? 0 : 1, writes: 0, missing });
    },
  );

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

  test("a save running at the request whose base is still hashing is sent within its drain, and the report names nothing at risk", async () => {
    const b = await boot("typed\n");
    const save = await hashingSave(b);
    request(b, "req-1", "report_only");
    await vi.advanceTimersByTimeAsync(500);
    const early = host.reports().length;
    save.release();
    await save.saving;
    await settled(b);

    expect({ early, puts: save.puts(), reports: host.reports().map((r) => [r.phase, r.unconfirmedCount]) }).toEqual({ early: 0, puts: 1, reports: [["done", 0]] });
  });

  test("a save whose base is hashed only after the report sends nothing while the report holds the tab", async () => {
    const b = await boot("typed\n");
    const save = await hashingSave(b);
    request(b, "req-1", "report_only");
    await vi.advanceTimersByTimeAsync(2_000);
    await settled(b);
    const reports = host.reports().map((r) => [r.phase, r.unconfirmedCount]);
    save.release();
    await save.saving;
    await settled(b);

    expect({ reports, held: held(b), puts: save.puts(), saved: tab(b).saved }).toEqual({ reports: [["done", 1]], held: true, puts: 0, saved: SAVED });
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

  test("a save whose base is hashed only past its drain sends nothing while the host's question is up, which says no save is running", async () => {
    const b = await boot("typed\n");
    const save = await hashingSave(b);
    request(b, "req-1", "interactive");
    await vi.advanceTimersByTimeAsync(2_000);
    await settled(b);
    const question = { named: named(b), saveSentence: b.cp.closeView.question?.saveSentence };
    save.release();
    await save.saving;
    await settled(b);

    expect({ question, puts: save.puts(), saved: tab(b).saved }).toEqual({ question: { named: ["t1"], saveSentence: null }, puts: 0, saved: SAVED });
  });

  test("a save whose request is out past its drain leaves the host's question with the save sentence (control)", async () => {
    const b = await boot("typed\n");
    const first = await sentSave(b);
    request(b, "req-1", "interactive");
    await vi.advanceTimersByTimeAsync(2_000);
    await settled(b);
    const question = { named: named(b), saveSentence: b.cp.closeView.question?.saveSentence };
    first.finish();
    await first.saving;
    await settled(b);

    expect(question).toEqual({ named: ["t1"], saveSentence: SAVE_RUNNING });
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

describe("a report the host may still freeze", () => {
  /// An interactive close the person answered Close without these edits:
  /// the `done` report the page sent.
  async function discardReported(b: Booted): Promise<Record<string, unknown>> {
    request(b, "req-1", "interactive");
    await settled(b);
    b.cp.answerHostQuestion("discard");
    await settled(b);
    return host.reports().at(-1)!;
  }

  function resume(b: Booted, action: string): void {
    host.finalize({ operationId: "op-h", requestId: "fin-r", documentId: b.docId, action });
  }

  test("a Discard whose freeze comes 801 ms after its report starts no write meanwhile, and the freeze still holds", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const report = await discardReported(b);
    const reported = held(b);
    await vi.advanceTimersByTimeAsync(801);
    const waited = { writes: write.mock.calls.length, held: held(b) };
    freeze(b, report);
    await settled(b);

    expect({
      report: [report.phase, report.decision],
      reported,
      waited,
      frozen: [host.replies().at(-1)?.status, held(b)],
      writes: write.mock.calls.length,
    }).toEqual({
      report: ["done", "discard"],
      reported: true,
      waited: { writes: 0, held: true },
      frozen: ["frozen_ok", true],
      writes: 0,
    });
  });

  test("a second report-only request while the first close is frozen leaves the tab held: 801 ms later no write has started", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    freeze(b, await discardReported(b));
    await settled(b);
    const frozen = host.replies().at(-1)?.status;
    request(b, "req-2", "report_only");
    await settled(b);
    const second = { reported: host.reports().at(-1)?.requestId, held: held(b) };
    await vi.advanceTimersByTimeAsync(801);

    expect({ frozen, second, later: { held: held(b), writes: write.mock.calls.length } }).toEqual({
      frozen: "frozen_ok",
      second: { reported: "req-2", held: true },
      later: { held: true, writes: 0 },
    });
  });

  test("a later report the host refuses ends its own hold only: the frozen close still holds the tab", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    freeze(b, await discardReported(b));
    await settled(b);
    host.answer("close_preflight_report", () => {
      throw new Error("no pending close-preflight request");
    });
    request(b, "req-2", "report_only");
    await settled(b);
    const refused = { sent: host.reports().at(-1)?.requestId, held: held(b) };
    await vi.advanceTimersByTimeAsync(1_000);
    const later = { held: held(b), writes: write.mock.calls.length };
    resume(b, "resume_and_restore");
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ refused, later, restored: { held: held(b), writes: write.mock.calls.length } }).toEqual({
      refused: { sent: "req-2", held: true },
      later: { held: true, writes: 0 },
      restored: { held: false, writes: 1 },
    });
  });

  test("the frozen close's restore ends its own hold only: a later report still holds the tab until it is retired", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    freeze(b, await discardReported(b));
    await settled(b);
    request(b, "req-2", "report_only");
    await settled(b);
    resume(b, "resume_and_restore");
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);
    const restored = { held: held(b), writes: write.mock.calls.length };
    await vi.advanceTimersByTimeAsync(REPORT_LIFE_MS);
    await settled(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ restored, retired: { held: held(b), writes: write.mock.calls.length } }).toEqual({
      restored: { held: true, writes: 0 },
      retired: { held: false, writes: 1 },
    });
  });

  test("a matching resume after its freeze lets the tab go, and autosave is armed again", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    freeze(b, await discardReported(b));
    await settled(b);
    const frozen = held(b);
    resume(b, "resume");
    await settled(b);
    const resumed = held(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ frozen, resumed, writes: write.mock.calls.length }).toEqual({ frozen: true, resumed: false, writes: 1 });
  });

  test("a done report the host refuses lets the tab go: an autosave after it writes", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    host.answer("close_preflight_report", () => {
      throw new Error("no pending close-preflight request");
    });
    request(b, "req-1", "report_only");
    await settled(b);
    const refused = { sent: host.reports().map((r) => r.phase), held: held(b) };
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ refused, writes: write.mock.calls.length }).toEqual({ refused: { sent: ["done"], held: false }, writes: 1 });
  });

  test("a newer request retires the older report with its hold: once the newer one is cancelled nothing holds the tab", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "report_only");
    await settled(b);
    const first = held(b);
    request(b, "req-2", "interactive");
    await settled(b);
    b.cp.answerHostQuestion("keep-editing");
    await settled(b);
    const cancelled = held(b);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ first, cancelled, writes: write.mock.calls.length }).toEqual({ first: true, cancelled: false, writes: 1 });
  });

  test.each([
    ["a tab's close", (b: Booted) => b.cp.finishLocalClose(b.cp.beginLocalClose([tab(b).tabLifetimeId], [b.pane])!, "restored")],
    [
      "the window's own close the person cancels",
      async (b: Booted) => {
        b.cp.beginWindowClose({ source: "red-dot" });
        await settled(b);
        b.cp.answerWindowQuestion("keep-editing");
      },
    ],
  ])("%s started after a report retires it with its hold: once that close ends nothing holds the tab", async (_name, close) => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "report_only");
    await settled(b);
    const report = host.reports().at(-1)!;
    const reported = held(b);
    await close(b);
    await settled(b);
    const ended = held(b);
    await vi.advanceTimersByTimeAsync(1_000);
    freeze(b, report, { intent: "keep_on_device", disarmShortLease: true });
    await settled(b);

    expect({ reported, ended, writes: write.mock.calls.length, late: host.replies().at(-1)?.status }).toEqual({
      reported: true,
      ended: false,
      writes: 1,
      late: "stale",
    });
  });

  test("the person's edit after a report that named edits at risk ends the report's hold: autosave is armed again and writes", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "report_only");
    await settled(b);
    const reported = { count: host.reports().at(-1)?.unconfirmedCount, held: held(b) };
    b.p.tabs.setTabContentByPerson(tab(b), "typed after the host's own dialog was cancelled");
    b.p.flush();
    await settled(b);
    const edited = { held: held(b), writes: write.mock.calls.length };
    await vi.advanceTimersByTimeAsync(801);

    expect({ reported, edited, writes: write.mock.calls.length, saved: tab(b).saved }).toEqual({
      reported: { count: 1, held: true },
      edited: { held: false, writes: 0 },
      writes: 1,
      saved: "typed after the host's own dialog was cancelled",
    });
  });

  test("a save the person asks for after a report that named edits at risk writes at once, and a freeze naming that report afterwards is stale", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const notify = (await import("./notify.svelte")) as typeof import("./notify.svelte");
    const notices: string[] = [];
    notify.setNotifyHandler((msg) => notices.push(msg));
    request(b, "req-1", "report_only");
    await settled(b);
    const report = host.reports().at(-1)!;
    const reported = held(b);
    const saved = await b.p.tabs.saveTabEdits(tab(b));
    const asked = { saved, writes: write.mock.calls.length, text: tab(b).saved, held: held(b), notices: [...notices] };
    freeze(b, report, { intent: "keep_on_device", disarmShortLease: true });
    await settled(b);

    expect({ reported, asked, late: host.replies().at(-1)?.status, held: held(b) }).toEqual({
      reported: true,
      asked: { saved: true, writes: 1, text: "unsaved one", held: false, notices: [] },
      late: "stale",
      held: false,
    });
  });

  test("an autosave that comes due after a report that named edits at risk, with no new edit, ends nothing: no write, and the freeze naming the report holds", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "report_only");
    await settled(b);
    const report = host.reports().at(-1)!;
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(1_000);
    await settled(b);
    const due = { held: held(b), writes: write.mock.calls.length };
    freeze(b, report, { intent: "keep_on_device", disarmShortLease: true });
    await settled(b);

    expect({ due, reply: host.replies().at(-1)?.status, held: held(b), writes: write.mock.calls.length }).toEqual({
      due: { held: true, writes: 0 },
      reply: "frozen_ok",
      held: true,
      writes: 0,
    });
  });

  test("a report that names nothing at risk keeps no hold: an edit after it is autosaved as usual", async () => {
    const b = await boot(SAVED);
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "report_only");
    await settled(b);
    const reported = { count: host.reports().at(-1)?.unconfirmedCount, held: held(b) };
    b.p.tabs.setTabContentByPerson(tab(b), "typed after the report");
    b.p.flush();
    b.p.tabs.scheduleAutosave(b.pane, "t1");
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ reported, writes: write.mock.calls.length, saved: tab(b).saved }).toEqual({
      reported: { count: 0, held: false },
      writes: 1,
      saved: "typed after the report",
    });
  });

  test("a report that names nothing at risk waits for its freeze without an end: one naming it long after still holds", async () => {
    const b = await boot(SAVED);
    request(b, "req-1", "report_only");
    await settled(b);
    const report = host.reports().at(-1)!;
    await vi.advanceTimersByTimeAsync(3 * REPORT_LIFE_MS);
    freeze(b, report, { intent: "keep_on_device", disarmShortLease: true, expectedProtectedTabLifetimeIds: [] });
    await settled(b);

    expect({ reply: host.replies().at(-1)?.status, held: held(b) }).toEqual({ reply: "frozen_ok", held: true });
  });

  test("a report no freeze named within its life is retired: the tab is let go then, not before, and a late freeze naming it is stale", async () => {
    const b = await boot("unsaved one");
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    request(b, "req-1", "report_only");
    await settled(b);
    const report = host.reports().at(-1)!;
    await vi.advanceTimersByTimeAsync(REPORT_LIFE_MS - 1);
    const before = { held: held(b), writes: write.mock.calls.length };
    await vi.advanceTimersByTimeAsync(1);
    await settled(b);
    const retired = held(b);
    await vi.advanceTimersByTimeAsync(1_000);
    freeze(b, report, { intent: "keep_on_device", disarmShortLease: true });
    await settled(b);

    expect({ before, retired, writes: write.mock.calls.length, late: host.replies().at(-1)?.status, held: held(b) }).toEqual({
      before: { held: true, writes: 0 },
      retired: false,
      writes: 1,
      late: "stale",
      held: false,
    });
  });

  test("a report's life is read from the clock: a freeze naming it after that is stale though its timer has not run, and the tab is let go", async () => {
    const b = await boot("unsaved one");
    request(b, "req-1", "report_only");
    await settled(b);
    const report = host.reports().at(-1)!;
    vi.setSystemTime(Date.now() + REPORT_LIFE_MS);
    freeze(b, report, { intent: "keep_on_device", disarmShortLease: true });
    await settled(b);

    expect({ late: host.replies().at(-1)?.status, held: held(b) }).toEqual({ late: "stale", held: false });
  });

  test("a freeze naming a report just inside its life still holds", async () => {
    const b = await boot("unsaved one");
    request(b, "req-1", "report_only");
    await settled(b);
    const report = host.reports().at(-1)!;
    vi.setSystemTime(Date.now() + REPORT_LIFE_MS - 1);
    freeze(b, report, { intent: "keep_on_device", disarmShortLease: true });
    await settled(b);

    expect({ reply: host.replies().at(-1)?.status, held: held(b) }).toEqual({ reply: "frozen_ok", held: true });
  });
});
