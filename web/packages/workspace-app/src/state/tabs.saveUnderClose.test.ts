// @vitest-environment jsdom
//
// The check a classic write of a tab's text passes as it goes out. A write
// admitted before a close took the tab is not sent once that close holds the
// tab's writes, has its barrier up over the tab, or discarded the tab's
// recovery copies: an autosave that comes due, a pass queued behind a running
// save, and the one retry of a draft's write answered stale all write nothing
// then, and write again once the close lets go. The retry is sent only while
// the tab's same life is open and no live session took its saves. A tab no
// close touches is autosaved 800 ms after the timer is armed, and a tab's own
// close still makes its one save. Each page here is a fresh load
// (`recoveryHarness`).
//
// A save already past that check whose base is still hashing sends nothing once a close holds the tab's writes with no drain waiting on the save, has its barrier up over the tab, or discarded the tab's recovery copies.

import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";

import { deferred, fakeHost, type Deferred } from "../__tests__/closePreflightHost";
import { draftPath } from "../__tests__/drafts";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab } from "./tabs.svelte";

type BarrierModule = typeof import("./closeBarrier.svelte");
type Controller = typeof import("./closePreflight.svelte");
type ClientModule = typeof import("../api/client");
type ErrorsModule = typeof import("../api/errors");
type NotifyModule = typeof import("./notify.svelte");
type WriteAnswer = Awaited<ReturnType<ClientModule["api"]["write"]>>;

const SAVED = "saved\n";
const PANE = "pane-test";
const WRITTEN = { mtime: 200, mtime_ns: "200000000000" } as WriteAnswer;
/// A close of the page other than any the tabs module started.
const OP = "op-other";

let manager: FakeLockManager;
let controller: Controller | null = null;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
});

afterEach(() => {
  controller?.resetClosePreflightForTests();
  controller = null;
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  localStorage.clear();
});

interface Booted {
  p: Page;
  api: ClientModule["api"];
  errors: ErrorsModule;
  barrier: BarrierModule;
}

/// A page whose one pane holds `t1` at `path` and `t2` at `notes/b.md`,
/// each holding typed text over what was saved.
async function boot(path = "notes/a.md", saved = SAVED): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([
    p.harness.fileTab({ id: "t1", path, mode: "source", content: `${saved}typed one\n`, saved, savedMtimeNs: "100" }),
    p.harness.fileTab({ id: "t2", path: "notes/b.md", mode: "source", content: "typed two\n", saved: SAVED, savedMtimeNs: "100" }),
  ]);
  p.flush();
  const { api } = (await import("../api/client")) as ClientModule;
  const errors = (await import("../api/errors")) as ErrorsModule;
  const barrier = (await import("./closeBarrier.svelte")) as BarrierModule;
  ((await import("./notify.svelte")) as NotifyModule).setNotifyHandler(() => {});
  return { p, api, errors, barrier };
}

function tab(b: Booted, id = "t1"): FileTab {
  return b.p.harness.readTab(id)!;
}

function life(b: Booted, id = "t1"): string {
  return tab(b, id).tabLifetimeId;
}

describe("a person resumes writing after the host requested a report", () => {
  let host: ReturnType<typeof fakeHost>;

  afterEach(() => host?.remove());

  async function report(b: Booted): Promise<void> {
    host = fakeHost();
    controller = await import("./closePreflight.svelte");
    controller.startClosePreflight();
    await settle(b.p);
    await turns();
    host.request({
      requestId: "report", documentId: controller.closeDocumentId()!, action: "close",
      mode: "report_only", drainMs: 2000, activeTransfer: "none",
    });
    await turns();
    await settle(b.p);
    await turns();
    expect(host.reports()).toHaveLength(1);
    expect(b.p.tabs.classicWriteSuspended(life(b))).toBe(true);
  }

  test("Save as new draft writes the only copy and moves the tab onto it", async () => {
    const b = await boot(draftPath("gone"));
    tab(b).fileMissing = { path: tab(b).path, fragment: null };
    const path = draftPath("fresh");
    vi.spyOn(b.api, "createDraft").mockResolvedValue({ path, name: "fresh" });
    vi.spyOn(b.api, "listDrafts").mockResolvedValue({ drafts: [{ name: "fresh", draftId: "life-fresh" }], warnings: [] } as never);
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    await report(b);
    const saved = await b.p.tabs.saveGoneDraftAsNewDraft("t1");

    expect({ saved, path: tab(b).path, writes: write.mock.calls, held: b.p.tabs.classicWriteSuspended(life(b)) })
      .toEqual({ saved: true, path, writes: [[path, `${SAVED}typed one\n`]], held: false });
  });

  test("Overwrite sends the chosen token and releases the report", async () => {
    const b = await boot();
    const write = vi.spyOn(b.api, "write")
      .mockRejectedValueOnce(new b.errors.ApiError(409, "changed", { code: "write_conflict", current_mtime_ns: "500" }))
      .mockResolvedValue(WRITTEN);
    await b.p.tabs.saveTab(tab(b));
    expect(b.p.tabs.conflictDialog.open).toBe(true);
    await report(b);
    await b.p.tabs.overwriteConflictedTab();

    expect({ tokens: write.mock.calls.map((call) => call[2]), held: b.p.tabs.classicWriteSuspended(life(b)) })
      .toEqual({ tokens: ["100", "500"], held: false });
  });
});

test("an active close keeps the classic Overwrite prompt and the original token", async () => {
  const b = await boot();
  const write = vi.spyOn(b.api, "write")
    .mockRejectedValueOnce(new b.errors.ApiError(409, "changed", { code: "write_conflict", current_mtime_ns: "500" }));
  await b.p.tabs.saveTab(tab(b));
  expect(b.p.tabs.conflictDialog.open).toBe(true);
  b.p.tabs.holdClassicWrites(OP, [life(b)]);
  await b.p.tabs.overwriteConflictedTab();

  expect({ open: b.p.tabs.conflictDialog.open, token: tab(b).savedMtimeNs, writes: write.mock.calls.length })
    .toEqual({ open: true, token: "100", writes: 1 });
});

/// Let pending continuations run without moving any clock.
async function turns(n = 40): Promise<void> {
  for (let i = 0; i < n; i += 1) await Promise.resolve();
}

/// Arm `id`'s autosave and let its 800 ms pass.
async function autosaveDue(b: Booted, id = "t1"): Promise<void> {
  b.p.tabs.scheduleAutosave(PANE, id);
  await vi.advanceTimersByTimeAsync(800);
  await turns();
}

/// The paths written so far.
function written(write: MockInstance): string[] {
  return write.mock.calls.map((c) => String(c[0]));
}

/// Discard `t1`'s recovery copies under a close `OP` that raised no barrier
/// and holds no write, so the discard's fence is all that stands on the tab.
function fenceOnly(b: Booted): void {
  b.p.copies.storeCopyNow(life(b));
  b.p.copies.registerCloseBarrier({ frozenFor: () => ({ operationId: OP, documentId: "doc" }), covers: () => false });
  const targets = b.p.copies.prepareDiscard(OP, [life(b)]);
  const commit = b.p.copies.commitDiscard(OP, "doc", b.p.copies.documentEditRevision(), targets);
  expect(commit.aborted).toBeNull();
  expect(b.p.copies.isWriteFenced(life(b))).toBe(true);
}

describe("an autosave that comes due", () => {
  test("runs 800 ms after it was armed for a tab no close touches, and stamps the tab's base", async () => {
    const b = await boot();
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    b.p.tabs.scheduleAutosave(PANE, "t1");
    await vi.advanceTimersByTimeAsync(799);
    const early = write.mock.calls.length;
    await vi.advanceTimersByTimeAsync(1);
    await turns();

    expect({ early, writes: written(write), saved: tab(b).saved, mtimeNs: tab(b).savedMtimeNs }).toEqual({
      early: 0,
      writes: ["notes/a.md"],
      saved: `${SAVED}typed one\n`,
      mtimeNs: "200000000000",
    });
  });

  test("writes nothing while a close holds the tab's writes, and the hold's end arms it again", async () => {
    const b = await boot();
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    b.p.tabs.holdClassicWrites(OP, [life(b)]);
    await autosaveDue(b);
    const held = write.mock.calls.length;
    b.p.tabs.releaseClassicWrites(OP);
    await vi.advanceTimersByTimeAsync(800);
    await turns();

    expect({ held, writes: written(write) }).toEqual({ held: 0, writes: ["notes/a.md"] });
  });

  test("writes nothing while a close's barrier is up over the page, and writes once it is lowered", async () => {
    const b = await boot();
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    b.barrier.raiseCloseBarrier(OP, { kind: "page" });
    await autosaveDue(b);
    const frozen = write.mock.calls.length;
    b.barrier.lowerCloseBarrier(OP);
    await autosaveDue(b);

    expect({ frozen, writes: written(write) }).toEqual({ frozen: 0, writes: ["notes/a.md"] });
  });

  test("writes nothing for a tab a close's barrier covers, and writes a tab it does not cover", async () => {
    const b = await boot();
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    b.barrier.raiseCloseBarrier(OP, { kind: "targets", lifetimes: new Set([life(b)]), panes: new Set() });
    await autosaveDue(b, "t1");
    await autosaveDue(b, "t2");

    expect(written(write)).toEqual(["notes/b.md"]);
  });

  test("writes nothing for a tab whose recovery copies a close discarded, and writes once the fence lifts", async () => {
    const b = await boot();
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    fenceOnly(b);
    await autosaveDue(b);
    const fenced = write.mock.calls.length;
    b.p.copies.clearDiscardFences(OP, [life(b)]);
    await autosaveDue(b);

    expect({ fenced, writes: written(write) }).toEqual({ fenced: 0, writes: ["notes/a.md"] });
  });
});

describe("a save asked for while a close refuses the tab's writes", () => {
  test.each([
    ["holds the tab's writes", (b: Booted) => b.p.tabs.holdClassicWrites(OP, [life(b)])],
    ["has its barrier up over the page", (b: Booted) => b.barrier.raiseCloseBarrier(OP, { kind: "page" })],
    ["discarded the tab's recovery copies", (b: Booted) => fenceOnly(b)],
  ] as const)("does not run while a close %s: nothing is written and nothing reads as saving", async (_what, refuse) => {
    const b = await boot();
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    refuse(b);
    const asked = b.p.tabs.saveTabEdits(tab(b));
    const saving = b.p.tabs.saveInFlightOrFailed(tab(b));
    const saved = await asked;

    expect({ saving, saved, writes: write.mock.calls.length }).toEqual({ saving: false, saved: false, writes: 0 });
  });

  test("runs when no close refuses them", async () => {
    const b = await boot();
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const asked = b.p.tabs.saveTabEdits(tab(b));
    const saving = b.p.tabs.saveInFlightOrFailed(tab(b));
    const saved = await asked;

    expect({ saving, saved, writes: write.mock.calls.length }).toEqual({ saving: true, saved: true, writes: 1 });
  });
});

describe("a save whose base is still hashing", () => {
  test.each([
    ["holds the tab's writes with no drain waiting on the save", (b: Booted) => b.p.tabs.holdClassicWrites(OP, [life(b)])],
    ["has its barrier up over the page", (b: Booted) => b.barrier.raiseCloseBarrier(OP, { kind: "page" })],
    ["discarded the tab's recovery copies", (b: Booted) => fenceOnly(b)],
  ] as const)("sends nothing once a close %s", async (_what, refuse) => {
    const b = await boot();
    const gate = deferred<ArrayBuffer>();
    const digest = vi.fn(() => gate.promise);
    vi.stubGlobal("crypto", { subtle: { digest }, randomUUID: crypto.randomUUID.bind(crypto), getRandomValues: crypto.getRandomValues.bind(crypto) });
    const transport = await import("../api/transport");
    const fetch = vi.fn(async (_url: string, _init?: RequestInit) => new Response(JSON.stringify(WRITTEN), { status: 200 }));
    transport.setFetchImpl(fetch);
    const saving = b.p.tabs.saveTab(tab(b));
    await turns();
    const hashing = digest.mock.calls.length;
    refuse(b);
    gate.resolve(new ArrayBuffer(32));
    await saving;
    await turns();

    expect({ hashing, puts: fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length, saved: tab(b).saved }).toEqual({ hashing: 1, puts: 0, saved: SAVED });
  });
});

describe("a pass queued behind a running save", () => {
  /// A save of `t1` on the wire with a second pass queued behind it.
  async function queued(b: Booted): Promise<{ first: Deferred<WriteAnswer>; write: MockInstance; done: Promise<unknown> }> {
    const first = deferred<WriteAnswer>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    b.p.tabs.setTabContent(tab(b), `${SAVED}typed more\n`);
    const again = b.p.tabs.saveTab(tab(b));
    await turns();
    return { first, write, done: Promise.all([saving, again]) };
  }

  test("is written when nothing refuses it", async () => {
    const b = await boot();
    const q = await queued(b);
    q.first.resolve(WRITTEN);
    await q.done;

    expect({ writes: q.write.mock.calls.length, saved: tab(b).saved }).toEqual({ writes: 2, saved: `${SAVED}typed more\n` });
  });

  test("writes nothing once a close holds the tab's writes", async () => {
    const b = await boot();
    const q = await queued(b);
    b.p.tabs.holdClassicWrites(OP, [life(b)]);
    q.first.resolve(WRITTEN);
    await q.done;

    expect(q.write.mock.calls.length).toBe(1);
  });

  test("writes nothing once a close's barrier is up over the page", async () => {
    const b = await boot();
    const q = await queued(b);
    b.barrier.raiseCloseBarrier(OP, { kind: "page" });
    q.first.resolve(WRITTEN);
    await q.done;

    expect(q.write.mock.calls.length).toBe(1);
  });

  test("writes nothing once a close discarded the tab's recovery copies", async () => {
    const b = await boot();
    const q = await queued(b);
    fenceOnly(b);
    q.first.resolve(WRITTEN);
    await q.done;

    expect(q.write.mock.calls.length).toBe(1);
  });
});

describe("the retry of a draft's write answered stale", () => {
  const DRAFT = draftPath("untitled-5");

  /// A save of the draft's tab whose write was answered stale, waiting on
  /// the drafts list: `list()` answers it with the draft still there.
  async function staleWrite(b: Booted): Promise<{ write: MockInstance; saving: Promise<unknown>; list: () => void }> {
    const listed = deferred<Awaited<ReturnType<typeof b.api.listDrafts>>>();
    vi.spyOn(b.api, "listDrafts").mockImplementation(() => listed.promise);
    const write = vi.spyOn(b.api, "write")
      .mockRejectedValueOnce(new b.errors.ApiError(409, "draft `untitled-5` session closed", { code: "draft_stale", name: "untitled-5" }))
      .mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b)).catch(() => "failed");
    await turns();
    expect(b.api.listDrafts).toHaveBeenCalled();
    return {
      write,
      saving,
      list: () => listed.resolve({ drafts: [{ draftId: "life-untitled-5", name: "untitled-5" }], warnings: [] } as never),
    };
  }

  test("is sent when nothing changed while the drafts were listed", async () => {
    const b = await boot(DRAFT, "# Draft\n");
    const s = await staleWrite(b);
    s.list();
    const outcome = await s.saving;

    expect({ outcome, writes: s.write.mock.calls.length, saved: tab(b).saved }).toEqual({
      outcome: undefined,
      writes: 2,
      saved: "# Draft\ntyped one\n",
    });
  });

  test("is not sent once a close's barrier is up over the page", async () => {
    const b = await boot(DRAFT, "# Draft\n");
    const s = await staleWrite(b);
    b.barrier.raiseCloseBarrier(OP, { kind: "page" });
    s.list();
    await s.saving;

    expect(s.write.mock.calls.length).toBe(1);
  });

  test("is not sent once a close discarded the tab's recovery copies", async () => {
    const b = await boot(DRAFT, "# Draft\n");
    const s = await staleWrite(b);
    fenceOnly(b);
    s.list();
    await s.saving;

    expect(s.write.mock.calls.length).toBe(1);
  });

  test("is not sent once the tab closed", async () => {
    const b = await boot(DRAFT, "# Draft\n");
    const s = await staleWrite(b);
    await b.p.tabs.closeTab(PANE, "t1", { force: true });
    s.list();
    await s.saving;

    expect(s.write.mock.calls.length).toBe(1);
  });

  test("is not sent for a tab reopened under the same id, which keeps its own base", async () => {
    const b = await boot(DRAFT, "# Draft\n");
    const s = await staleWrite(b);
    await b.p.tabs.closeTab(PANE, "t1", { force: true, file: "moved" });
    b.p.harness.resetLayout([
      b.p.harness.fileTab({ id: "t1", path: DRAFT, mode: "source", content: "# Draft\nanother life\n", saved: "# Draft\n", savedMtimeNs: "100" }),
    ]);
    b.p.flush();
    s.list();
    await s.saving;

    expect({ writes: s.write.mock.calls.length, saved: tab(b).saved }).toEqual({ writes: 1, saved: "# Draft\n" });
  });

  test("is not sent once a live session took the tab's saves", async () => {
    const b = await boot(DRAFT, "# Draft\n");
    const s = await staleWrite(b);
    b.p.tabs.setTabDocState(tab(b), { state: "attached", peers: 0 });
    s.list();
    await s.saving;

    expect(s.write.mock.calls.length).toBe(1);
  });
});

describe("a tab's own close", () => {
  test("makes its one save of a classic tab, which stamps the tab's base, and closes with nothing asked", async () => {
    const b = await boot();
    controller = (await import("./closePreflight.svelte")) as Controller;
    controller.startClosePreflight();
    b.p.flush();
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const closing = b.p.tabs.closeTab(PANE, "t1");
    for (let i = 0; i < 10; i += 1) {
      await vi.advanceTimersByTimeAsync(0);
      await turns();
    }
    const asked = b.p.confirm.confirmState.open;
    if (asked) b.p.confirm.resolveConfirm(false);
    await closing;
    const open = b.p.harness.readTab("t1") !== undefined;
    // The closed tab as its close left it, read back by reopening it.
    expect(b.p.tabs.reopenClosedTab()).toBe(true);

    expect({ asked, open, writes: written(write), saved: tab(b).saved, mtimeNs: tab(b).savedMtimeNs }).toEqual({
      asked: false,
      open: false,
      writes: ["notes/a.md"],
      saved: `${SAVED}typed one\n`,
      mtimeNs: "200000000000",
    });
  });
});

test("a save asked under a barrier returns without joining or queuing behind a write already out", async () => {
  const b = await boot();
  const first = deferred<WriteAnswer>();
  const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
  const saving = b.p.tabs.saveTab(tab(b));
  b.p.tabs.setTabContent(tab(b), "typed again");
  b.barrier.raiseCloseBarrier(OP, { kind: "page" });
  let returned = false;
  const second = b.p.tabs.saveTab(tab(b)).then(() => { returned = true; });
  await turns();
  const returnedBeforeReply = returned;
  b.barrier.lowerCloseBarrier(OP);
  first.resolve(WRITTEN);
  await Promise.all([saving, second]);

  expect({ returnedBeforeReply, writes: write.mock.calls.length }).toEqual({ returnedBeforeReply: true, writes: 1 });
});
