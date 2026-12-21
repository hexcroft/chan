// @vitest-environment jsdom
//
// A tab's or a pane's close the person starts, run as one close of the page's
// close controller: the drain with the close's one save, the decision with
// its questions, the capture check that freezes the close's own tabs only,
// the steps that cannot be undone re-checked one by one, the discard of the
// departing tabs' recovery copies with their removal, and the classic writes
// the close holds from its drain to its end. A close a host request took the
// page from, also while the close waited on its own save, asks the person
// nothing afterwards. Each page here is a fresh load over the shared jsdom
// storage (`recoveryHarness`).
//
// A save whose base is still hashing as the close begins is sent while the close's drain waits on it, and once the drain's budget has passed it sends nothing, the question open or answered.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred, fakeHost, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, recoveryKeys, stored, type Page } from "../__tests__/recoveryHarness";
import { newUuid } from "./ids";
import type { FileTab, LeafNode, Tab } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type NotifyModule = typeof import("./notify.svelte");
type ClientModule = typeof import("../api/client");
type ErrorsModule = typeof import("../api/errors");

const SAVED = "saved\n";
const WRITTEN = { mtime: 200, mtime_ns: "200000000000" };

let manager: FakeLockManager;
let controller: Controller | null = null;
let host: FakeHost | null = null;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  controller?.resetClosePreflightForTests();
  controller = null;
  host?.remove();
  host = null;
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
  errors: ErrorsModule;
  notices: string[];
  /// Pane A (the root) and pane B, side by side.
  paneA: string;
  paneB: string;
}

/// A page with two panes: A holds `a`, B holds `b` (a clean tab `t2` unless
/// given). The controller has started, as the app root starts it.
async function boot(a: Tab[], b?: Tab[]): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout(a);
  const paneB = p.tabs.splitPane("pane-test", "row", "after", false)!;
  const leaf = p.tabs.layout.nodes[paneB] as LeafNode;
  const bTabs = b ?? [p.harness.fileTab({ id: "t2", path: "notes/b.md", content: "kept\n", saved: "kept\n" })];
  leaf.tabs = bTabs;
  leaf.activeTabId = bTabs[0]?.id ?? null;
  p.flush();
  const cp = (await import("./closePreflight.svelte")) as Controller;
  controller = cp;
  const { api } = (await import("../api/client")) as ClientModule;
  const errors = (await import("../api/errors")) as ErrorsModule;
  const notify = (await import("./notify.svelte")) as NotifyModule;
  const notices: string[] = [];
  notify.setNotifyHandler((msg) => notices.push(msg));
  cp.startClosePreflight();
  p.flush();
  return { p, cp, api, errors, notices, paneA: "pane-test", paneB };
}

function tab(p: Page, id: string): FileTab {
  return p.harness.readTab(id)!;
}

function life(p: Page, id: string): string {
  return tab(p, id).tabLifetimeId;
}

/// The paths whose recovery copies storage holds.
function copiedPaths(): string[] {
  return recoveryKeys().map((key) => String(stored(key)?.part ?? "")).sort();
}

/// Let pending continuations, the close's waits on its own steps included,
/// run without moving any clock.
async function turns(n = 40): Promise<void> {
  for (let i = 0; i < n; i += 1) await Promise.resolve();
}

async function asked(p: Page): Promise<string> {
  await vi.waitFor(() => expect(p.confirm.confirmState.open).toBe(true));
  return p.confirm.confirmState.message;
}

describe("a pane's close with a pane that stays", () => {
  test("Close without saving removes the closed tab's recovery copy, and the pane that stays takes typing right after", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "unsaved one")]);
    vi.spyOn(b.api, "write").mockRejectedValue(new Error("disk full"));
    b.p.copies.storeCopyNow(life(b.p, "t1"));
    const before = copiedPaths();
    const closing = b.p.tabs.closePane(b.paneA);
    await asked(b.p);
    b.p.confirm.resolveConfirm(true);
    const closed = await closing;
    const typed = b.p.tabs.setTabContentByPerson(tab(b.p, "t2"), "typed in B\n");
    b.p.flush();
    const status = b.p.copies.storeCopyNow(life(b.p, "t2"));

    expect({ before, closed, open: b.p.harness.readTab("t1") !== undefined, copies: copiedPaths(), typed, text: tab(b.p, "t2").content, stored: status.stored }).toEqual({
      before: ["notes/a.md"],
      closed: true,
      open: false,
      copies: ["notes/b.md"],
      typed: "applied",
      text: "typed in B\n",
      stored: true,
    });
  });

  test("while its shell closes, the closing pane's tab refuses an edit and the pane that stays takes one", async () => {
    const b = await boot(
      [fileTabOf("t1", "notes/a.md", "trailing   \n", "trailing   \n"), terminalOf("sh1")],
      [fileTabOf("t2", "notes/b.md", "kept   \n", "kept   \n")],
    );
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    b.p.tabs.registerTerminalCloseSink("sh1", sinking);
    const closing = b.p.tabs.closePane(b.paneA);
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const target = b.p.tabs.stripTabTrailingWhitespace(tab(b.p, "t1"));
    const survivor = b.p.tabs.stripTabTrailingWhitespace(tab(b.p, "t2"));
    sink.resolve(true);
    const closed = await closing;

    expect({ target, survivor, kept: tab(b.p, "t2").content, closed }).toEqual({
      target: "refused",
      survivor: "applied",
      kept: "kept\n",
      closed: true,
    });
  });

  test("a tab that changed while its pane's shell closed stays, and the line says the shell closed", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", SAVED, SAVED), terminalOf("sh1", "build")]);
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    b.p.tabs.registerTerminalCloseSink("sh1", sinking);
    const closing = b.p.tabs.closePane(b.paneA);
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    // Another window's layout puts a new life of the tab in its place.
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    const reopened = fileTabOf("t1", "notes/a.md", "other text\n", SAVED);
    pane.tabs = pane.tabs.map((t) => (t.id === "t1" ? reopened : t));
    sink.resolve(true);
    const closed = await closing;

    expect({ closed, stays: b.p.harness.readTab("t1")?.tabLifetimeId === reopened.tabLifetimeId, line: b.notices.at(-1) }).toEqual({
      closed: false,
      stays: true,
      line: "build closed; the other tabs changed and stayed open.",
    });
  });

  test("a throwing send of the first tab neither stops the second tab's send nor the close", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", SAVED, SAVED), fileTabOf("t3", "notes/c.md", SAVED, SAVED)]);
    const sent: string[] = [];
    vi.spyOn(console, "error").mockImplementation(() => {});
    b.p.tabs.registerPendingEditFlush("t1", { send: () => { sent.push("t1"); throw new Error("editor gone"); }, hold: () => false });
    b.p.tabs.registerPendingEditFlush("t3", { send: () => void sent.push("t3"), hold: () => false });
    const closed = await b.p.tabs.closePane(b.paneA).catch((e: unknown) => String(e));

    expect({ sent, closed, open: ["t1", "t3"].filter((id) => b.p.harness.readTab(id) !== undefined) }).toEqual({
      sent: ["t1", "t3"],
      closed: true,
      open: [],
    });
  });
});

describe("a tab's close", () => {
  test("a tab whose editor's send throws still has its input read and is closed", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", SAVED, SAVED)]);
    const held: string[] = [];
    vi.spyOn(console, "error").mockImplementation(() => {});
    b.p.tabs.registerPendingEditFlush("t1", { send: () => { throw new Error("editor gone"); }, hold: () => (held.push("t1"), false) });
    const closed = await b.p.tabs.closeTab(b.paneA, "t1").then(() => "closed", (e: unknown) => String(e));

    expect({ closed, held: held.length > 0, open: b.p.harness.readTab("t1") !== undefined }).toEqual({ closed: "closed", held: true, open: false });
  });

  test("a tab reopened under the same id while the close asked is not closed by the answer", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "unsaved one")]);
    vi.spyOn(b.api, "write").mockRejectedValue(new Error("disk full"));
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await asked(b.p);
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    const reopened = fileTabOf("t1", "notes/a.md", "unsaved one");
    pane.tabs = [reopened];
    b.p.flush();
    b.p.confirm.resolveConfirm(true);
    await closing;

    expect(b.p.harness.readTab("t1")?.tabLifetimeId).toBe(reopened.tabLifetimeId);
  });

  test("the close tries one save and opens no conflict dialog: the question names the conflict", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "typed\n", SAVED, { savedMtimeNs: "100" })]);
    const write = vi.spyOn(b.api, "write").mockRejectedValue(
      new b.errors.ApiError(409, "write conflict", { code: "write_conflict", current_mtime: 5, current_mtime_ns: "5" }),
    );
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    const message = await asked(b.p);
    const dialog = b.p.tabs.conflictDialog.tabId;
    b.p.confirm.resolveConfirm(false);
    await closing;

    expect({ writes: write.mock.calls.length, dialog, message, open: b.p.harness.readTab("t1") !== undefined }).toEqual({
      writes: 1,
      dialog: null,
      message: "a.md was not saved because the save request failed (the file changed on disk since this tab read it). Its changes will be lost.",
      open: true,
    });
  });

  test("a save already running is waited on within the drain, and the question then says it may still complete", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "typed\n", SAVED, { savedMtimeNs: "100" })]);
    vi.useFakeTimers();
    vi.stubGlobal("crypto", { subtle: { digest: vi.fn(async () => new ArrayBuffer(32)) }, randomUUID: crypto.randomUUID.bind(crypto), getRandomValues: crypto.getRandomValues.bind(crypto) });
    // The save's request is out: only its answer is held.
    const written = deferred<Response>();
    const transport = await import("../api/transport");
    const fetch = vi.fn((_url: string, init?: RequestInit) =>
      init?.method === "PUT" ? written.promise : Promise.resolve(new Response(JSON.stringify(WRITTEN), { status: 200 })));
    transport.setFetchImpl(fetch);
    const puts = () => fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length;
    const saving = b.p.tabs.saveTab(tab(b.p, "t1"));
    await turns();
    expect(puts()).toBe(1);
    b.p.tabs.setTabContent(tab(b.p, "t1"), "typed more\n");
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.advanceTimersByTimeAsync(1_999);
    const early = b.p.confirm.confirmState.open;
    await vi.advanceTimersByTimeAsync(1);
    await turns();
    const message = b.p.confirm.confirmState.open ? b.p.confirm.confirmState.message : null;
    if (b.p.confirm.confirmState.open) b.p.confirm.resolveConfirm(false);
    await turns(80);
    // The close observed the running save and queued nothing behind it: what
    // the save left unsaved waits for the autosave the close's end arms.
    written.resolve(new Response(JSON.stringify(WRITTEN), { status: 200 }));
    await saving;
    await turns();
    const after = puts();
    await closing;

    expect({ early, message, writes: after }).toEqual({
      early: false,
      message: "a.md holds edits that are not confirmed saved. They will be lost. A save is still running and may still complete.",
      writes: 1,
    });
  });

  test("a save still running at the drain's deadline is waited on no longer: the question shows at 2000 ms", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "typed\n", SAVED, { savedMtimeNs: "100" })]);
    vi.useFakeTimers();
    const write = deferred<Awaited<ReturnType<typeof b.api.write>>>();
    vi.spyOn(b.api, "write").mockImplementation(() => write.promise);
    const saving = b.p.tabs.saveTab(tab(b.p, "t1"));
    b.p.tabs.setTabContent(tab(b.p, "t1"), "typed more\n");
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.advanceTimersByTimeAsync(2_000);
    await turns();

    expect(b.p.confirm.confirmState.open).toBe(true);
    b.p.confirm.resolveConfirm(false);
    write.resolve(WRITTEN);
    await saving;
    await closing;
  });

  test("an autosave due while the close asks writes nothing, and Keep editing arms it again", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "unsaved one")]);
    vi.useFakeTimers();
    const write = vi.spyOn(b.api, "write").mockRejectedValueOnce(new Error("disk full")).mockResolvedValue(WRITTEN);
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.advanceTimersByTimeAsync(0);
    await turns();
    const asking = b.p.confirm.confirmState.open;
    const held = b.p.tabs.classicWriteSuspended(life(b.p, "t1"));
    b.p.tabs.scheduleAutosave(b.paneA, "t1");
    await vi.advanceTimersByTimeAsync(1_000);
    const whileAsked = write.mock.calls.length;
    b.p.confirm.resolveConfirm(false);
    await closing;
    const released = b.p.tabs.classicWriteSuspended(life(b.p, "t1"));
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ asking, held, whileAsked, released, after: write.mock.calls.length, saved: tab(b.p, "t1").saved }).toEqual({
      asking: true,
      held: true,
      whileAsked: 1,
      released: false,
      after: 2,
      saved: "unsaved one",
    });
  });

  test("a save asked for while the close holds the tab's writes does not run, and nothing reads as saving", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "unsaved one")]);
    const write = vi.spyOn(b.api, "write").mockRejectedValue(new Error("disk full"));
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await asked(b.p);
    const saved = b.p.tabs.saveTab(tab(b.p, "t1")).then(() => "settled", (e: unknown) => String(e));
    const saving = b.p.tabs.saveInFlightOrFailed({ ...tab(b.p, "t1"), saveError: null });
    const answer = await saved;
    b.p.confirm.resolveConfirm(false);
    await closing;

    expect({ saving, answer, writes: write.mock.calls.length }).toEqual({ saving: false, answer: "settled", writes: 1 });
  });

  test("a pass queued behind a save that runs when the close begins writes nothing once the close holds the tab", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "typed\n", SAVED, { savedMtimeNs: "100" })]);
    const first = deferred<Awaited<ReturnType<typeof b.api.write>>>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b.p, "t1"));
    b.p.tabs.setTabContent(tab(b.p, "t1"), "typed more\n");
    const queued = b.p.tabs.saveTab(tab(b.p, "t1"));
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await turns();
    first.resolve(WRITTEN);
    await saving;
    await queued;
    await asked(b.p);
    const writes = write.mock.calls.length;
    b.p.confirm.resolveConfirm(false);
    await closing;

    expect({ writes, text: tab(b.p, "t1").content }).toEqual({ writes: 1, text: "typed more\n" });
  });

  test("a pass queued behind the close's own save is not the close's and writes nothing", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "typed\n", SAVED, { savedMtimeNs: "100" })]);
    const own = deferred<Awaited<ReturnType<typeof b.api.write>>>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => own.promise).mockResolvedValue(WRITTEN);
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.waitFor(() => expect(write).toHaveBeenCalledTimes(1));
    b.p.tabs.setTabContent(tab(b.p, "t1"), "typed more\n");
    const queued = b.p.tabs.saveTab(tab(b.p, "t1"));
    own.resolve(WRITTEN);
    await queued;
    await asked(b.p);
    const writes = write.mock.calls.length;
    b.p.confirm.resolveConfirm(false);
    await closing;

    expect(writes).toBe(1);
  });

  test("a draft's write answered stale before the close began is not sent again once the close holds the tab", async () => {
    const { draftPath } = await import("../__tests__/drafts");
    const path = draftPath("untitled-5");
    const b = await boot([fileTabOf("t1", path, "# Draft\n\ntyped\n", "# Draft\n", { savedMtimeNs: "100" })]);
    const listed = deferred<Awaited<ReturnType<typeof b.api.listDrafts>>>();
    vi.spyOn(b.api, "listDrafts").mockImplementation(() => listed.promise);
    const write = vi.spyOn(b.api, "write").mockRejectedValue(
      new b.errors.ApiError(409, "draft `untitled-5` session closed", { code: "draft_stale", name: "untitled-5" }),
    );
    const saving = b.p.tabs.saveTab(tab(b.p, "t1")).catch(() => {});
    await vi.waitFor(() => expect(b.api.listDrafts).toHaveBeenCalled());
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await turns();
    listed.resolve({ drafts: [{ draftId: "life-untitled-5", name: "untitled-5" }], warnings: [] } as never);
    await saving;
    await turns();
    if (b.p.confirm.confirmState.open) b.p.confirm.resolveConfirm(false);
    if (b.p.tabs.draftCloseState.open) b.p.tabs.resolveDraftClose("cancel");
    await closing;

    expect({ writes: write.mock.calls.length, open: b.p.harness.readTab("t1") !== undefined }).toEqual({ writes: 1, open: true });
  });

  test("a pass queued behind a save writes nothing once its tab has closed", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "typed\n", SAVED, { savedMtimeNs: "100" })]);
    const first = deferred<Awaited<ReturnType<typeof b.api.write>>>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => first.promise).mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b.p, "t1"));
    b.p.tabs.setTabContent(tab(b.p, "t1"), "typed more\n");
    const queued = b.p.tabs.saveTab(tab(b.p, "t1"));
    await b.p.tabs.closeTab(b.paneA, "t1", { force: true });
    first.resolve(WRITTEN);
    await saving;
    await queued;

    expect({ writes: write.mock.calls.length, open: b.p.harness.readTab("t1") !== undefined }).toEqual({ writes: 1, open: false });
  });

  test("a save's answer that comes after its tab closed and reopened under the same id leaves the new tab as it is", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "typed\n", SAVED, { savedMtimeNs: "100" })]);
    const write = deferred<Awaited<ReturnType<typeof b.api.write>>>();
    vi.spyOn(b.api, "write").mockImplementation(() => write.promise);
    const saving = b.p.tabs.saveTab(tab(b.p, "t1"));
    await b.p.tabs.closeTab(b.paneA, "t1", { force: true });
    expect(b.p.tabs.reopenClosedTab()).toBe(true);
    const reopened = tab(b.p, "t1");
    const before = { saved: reopened.saved, mtime: reopened.savedMtimeNs };
    write.resolve(WRITTEN);
    await saving;

    expect({ saved: tab(b.p, "t1").saved, mtime: tab(b.p, "t1").savedMtimeNs }).toEqual(before);
  });
});

describe("a tab's close over a save whose base is still hashing", () => {
  /// A classic tab holding typed text whose save waits on the hash of its base, with every request answered as an accepted write.
  async function hashingSave(): Promise<{ b: Booted; release(): void; puts(): number; saving: Promise<void> }> {
    const b = await boot([fileTabOf("t1", "notes/a.md", "typed\n", SAVED, { savedMtimeNs: "100" })]);
    vi.useFakeTimers();
    const gate = deferred<ArrayBuffer>();
    const digest = vi.fn(() => gate.promise);
    vi.stubGlobal("crypto", { subtle: { digest }, randomUUID: crypto.randomUUID.bind(crypto), getRandomValues: crypto.getRandomValues.bind(crypto) });
    const transport = await import("../api/transport");
    const fetch = vi.fn(async (_url: string, _init?: RequestInit) => new Response(JSON.stringify(WRITTEN), { status: 200 }));
    transport.setFetchImpl(fetch);
    const saving = b.p.tabs.saveTab(tab(b.p, "t1"));
    await turns();
    expect(digest).toHaveBeenCalledTimes(1);
    return { b, release: () => gate.resolve(new ArrayBuffer(32)), puts: () => fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length, saving };
  }

  /// Answers every question the close asks with `yes`; the messages asked.
  async function answerAll(p: Page, yes: boolean): Promise<string[]> {
    const messages: string[] = [];
    for (let i = 0; i < 4 && p.confirm.confirmState.open; i += 1) {
      messages.push(p.confirm.confirmState.message);
      p.confirm.resolveConfirm(yes);
      await turns(80);
    }
    return messages;
  }

  test("sends it once hashed within the drain, and the tab closes with nothing asked", async () => {
    const { b, release, puts, saving } = await hashingSave();
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.advanceTimersByTimeAsync(500);
    release();
    await saving;
    await vi.advanceTimersByTimeAsync(2_000);
    await turns(80);
    const asked = await answerAll(b.p, false);
    await closing;

    expect({ puts: puts(), asked, open: b.p.harness.readTab("t1") !== undefined }).toEqual({ puts: 1, asked: [], open: false });
  });

  test("sends nothing once the drain's budget passed: hashed under the question, it writes nothing, and the yes closes the tab", async () => {
    const { b, release, puts, saving } = await hashingSave();
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.advanceTimersByTimeAsync(2_000);
    await turns(80);
    const question = b.p.confirm.confirmState.open ? b.p.confirm.confirmState.message : null;
    release();
    await saving;
    await turns(80);
    const underQuestion = puts();
    await answerAll(b.p, true);
    await closing;

    expect({ question, underQuestion, puts: puts(), open: b.p.harness.readTab("t1") !== undefined }).toEqual({
      question: "a.md holds edits that are not confirmed saved. They will be lost.",
      underQuestion: 0,
      puts: 0,
      open: false,
    });
  });

  test("sends nothing when hashed after the person closed the tab without saving", async () => {
    const { b, release, puts, saving } = await hashingSave();
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.advanceTimersByTimeAsync(2_000);
    await turns(80);
    const asked = await answerAll(b.p, true);
    await closing;
    const open = b.p.harness.readTab("t1") !== undefined;
    release();
    await saving;
    await turns(80);

    expect({ asked: asked.length, open, puts: puts() }).toEqual({ asked: 1, open: false, puts: 0 });
  });
});

describe("what a close does without asking", () => {
  test("an empty file's tab whose editor holds input it could not read is asked about and not deleted", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "", "", { openedEmpty: true })]);
    const remove = vi.spyOn(b.api, "remove").mockResolvedValue(undefined as never);
    b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => true });
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    const message = await asked(b.p);
    b.p.confirm.resolveConfirm(false);
    await closing;

    expect({ message, removes: remove.mock.calls.length, open: b.p.harness.readTab("t1") !== undefined }).toEqual({
      message: "a.md holds edits that are not confirmed saved. They will be lost.",
      removes: 0,
      open: true,
    });
  });

  test("a new draft whose editor holds input it could not read is not discarded unasked: its dialog asks", async () => {
    const { draftPath } = await import("../__tests__/drafts");
    const path = draftPath("untitled-3");
    const b = await boot([fileTabOf("t1", path, "# Draft\n", "# Draft\n")]);
    const discard = vi.spyOn(b.api, "discardDraft").mockResolvedValue(undefined as never);
    vi.spyOn(b.api, "inspectDraft").mockResolvedValue({ name: "untitled-3", has_attachments: false } as never);
    b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => true });
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.waitFor(() => expect(b.p.tabs.draftCloseState.open || b.p.confirm.confirmState.open).toBe(true));
    const dialog = b.p.tabs.draftCloseState.open;
    if (dialog) b.p.tabs.resolveDraftClose("cancel");
    else b.p.confirm.resolveConfirm(false);
    await closing;

    expect({ dialog, discards: discard.mock.calls.length, open: b.p.harness.readTab("t1") !== undefined }).toEqual({
      dialog: true,
      discards: 0,
      open: true,
    });
  });

  test("a new draft whose save still runs past the drain is not discarded unasked: its dialog asks", async () => {
    const { draftPath } = await import("../__tests__/drafts");
    const path = draftPath("untitled-6");
    const b = await boot([fileTabOf("t1", path, "# Draft\n", "# Draft\n", { savedMtimeNs: "100" })]);
    vi.useFakeTimers();
    const discard = vi.spyOn(b.api, "discardDraft").mockResolvedValue(undefined as never);
    vi.spyOn(b.api, "inspectDraft").mockResolvedValue({ name: "untitled-6", has_attachments: false } as never);
    vi.spyOn(b.api, "write").mockImplementation(() => new Promise(() => {}));
    void b.p.tabs.saveTab(tab(b.p, "t1"));
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.advanceTimersByTimeAsync(2_000);
    await turns();
    const dialog = b.p.tabs.draftCloseState.open;
    if (dialog) b.p.tabs.resolveDraftClose("cancel");
    if (b.p.confirm.confirmState.open) b.p.confirm.resolveConfirm(false);
    await closing;

    expect({ dialog, discards: discard.mock.calls.length, open: b.p.harness.readTab("t1") !== undefined }).toEqual({
      dialog: true,
      discards: 0,
      open: true,
    });
  });

  test("a new draft typed into while its close reads it is not discarded unasked", async () => {
    const { draftPath } = await import("../__tests__/drafts");
    const path = draftPath("untitled-4");
    const b = await boot([fileTabOf("t1", path, "# Draft\n", "# Draft\n", { savedMtimeNs: "100" })]);
    const discard = vi.spyOn(b.api, "discardDraft").mockResolvedValue(undefined as never);
    vi.spyOn(b.api, "write").mockRejectedValue(new Error("disk full"));
    const inspect = deferred<Awaited<ReturnType<typeof b.api.inspectDraft>>>();
    vi.spyOn(b.api, "inspectDraft").mockImplementation(() => inspect.promise);
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.waitFor(() => expect(b.api.inspectDraft).toHaveBeenCalled());
    b.p.tabs.setTabContentByPerson(tab(b.p, "t1"), "# Draft\n\ntyped meanwhile\n");
    inspect.resolve({ name: "untitled-4", has_attachments: false } as never);
    await closing;
    await turns();
    if (b.p.tabs.draftCloseState.open) b.p.tabs.resolveDraftClose("cancel");
    if (b.p.confirm.confirmState.open) b.p.confirm.resolveConfirm(false);

    expect({ discards: discard.mock.calls.length, text: b.p.harness.readTab("t1")?.content ?? null }).toEqual({
      discards: 0,
      text: "# Draft\n\ntyped meanwhile\n",
    });
  });

  test("a draft its close discarded is removed even when the draft's removal reaches the tab before the discard's answer", async () => {
    const { draftPath } = await import("../__tests__/drafts");
    const path = draftPath("untitled-7");
    const b = await boot([fileTabOf("t1", path, "# Kept\n\nits own text\n", "# Kept\n\nits own text\n")]);
    vi.spyOn(b.api, "inspectDraft").mockResolvedValue({ name: "untitled-7", has_attachments: false } as never);
    vi.spyOn(b.api, "discardDraft").mockImplementation(async () => {
      // The server's removal of the draft's file is heard first.
      tab(b.p, "t1").fileMissing = { path, fragment: null };
      return undefined as never;
    });
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.waitFor(() => expect(b.p.tabs.draftCloseState.open).toBe(true));
    b.p.tabs.resolveDraftClose("discard");
    await closing;

    expect({ open: b.p.harness.readTab("t1") !== undefined, stopped: b.notices.filter((n) => n.includes("stayed open")) }).toEqual({
      open: false,
      stopped: [],
    });
  });
});

function fileTabOf(id: string, path: string, content: string, saved = SAVED, more: Partial<FileTab> = {}): FileTab {
  return {
    kind: "file",
    fileKind: "document",
    id,
    tabLifetimeId: newUuid(),
    path,
    content,
    saved,
    savedMtime: 1,
    mode: "source",
    loading: false,
    error: null,
    fileMissing: null,
    inspectorOpen: false,
    outlineOpen: false,
    readMode: false,
    fsWritable: true,
    styleToolbarOpen: false,
    syntaxHighlight: true,
    highlightTrailingWhitespace: false,
    codeBlocksCollapsed: false,
    ...more,
  };
}

function terminalOf(id: string, title = "Terminal"): Tab {
  return { kind: "terminal", id, title, createdAt: 1, broadcastEnabled: false, broadcastTargetIds: [] };
}

describe("a pane's close whose tab is another by the time it is answered", () => {
  test("a tab closed and opened again under its id while the close asked stays with what was typed in it, and the close does not say it went", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "unsaved one")]);
    vi.spyOn(b.api, "write").mockRejectedValue(new Error("disk full"));
    const closing = b.p.tabs.closePane(b.paneA);
    await asked(b.p);
    const asking = life(b.p, "t1");
    await b.p.tabs.closeTab(b.paneA, "t1", { force: true });
    expect(b.p.tabs.reopenClosedTab()).toBe(true);
    const reopened = life(b.p, "t1");
    b.p.tabs.setTabContentByPerson(tab(b.p, "t1"), "typed after the question\n");
    b.p.flush();
    b.p.confirm.resolveConfirm(true);
    const closed = await closing;

    expect({ another: reopened !== asking, closed, stays: b.p.harness.readTab("t1")?.tabLifetimeId === reopened, text: b.p.harness.readTab("t1")?.content ?? null, line: b.notices.at(-1) }).toEqual({
      another: true,
      closed: false,
      stays: true,
      text: "typed after the question\n",
      line: "Close stopped: a.md changed while the close decided and stayed open.",
    });
  });

  test("of two tabs, the one opened again under its id while the close asked stays and the other goes", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "unsaved one"), fileTabOf("t3", "notes/c.md", SAVED, SAVED)]);
    vi.spyOn(b.api, "write").mockRejectedValue(new Error("disk full"));
    const closing = b.p.tabs.closePane(b.paneA);
    await asked(b.p);
    // Another window's layout puts a new life of the tab in its place.
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    const reopened = fileTabOf("t1", "notes/a.md", "another life's text\n");
    pane.tabs = pane.tabs.map((t) => (t.id === "t1" ? reopened : t));
    b.p.flush();
    b.p.confirm.resolveConfirm(true);
    const closed = await closing;

    expect({
      closed,
      open: ["t1", "t3"].filter((id) => b.p.harness.readTab(id) !== undefined),
      stays: b.p.harness.readTab("t1")?.tabLifetimeId === reopened.tabLifetimeId,
      text: b.p.harness.readTab("t1")?.content ?? null,
      line: b.notices.at(-1),
    }).toEqual({
      closed: false,
      open: ["t1"],
      stays: true,
      text: "another life's text\n",
      line: "Close stopped: a.md changed while the close decided and stayed open.",
    });
  });

  test("a terminal that runs another shell by the time the close is answered is sent no close and stays", async () => {
    const shell: Tab = { ...terminalOf("sh1", "build"), terminalSessionId: "session-1" } as Tab;
    const b = await boot([shell]);
    const sinking = vi.fn(async () => true);
    b.p.tabs.registerTerminalCloseSink("sh1", sinking);
    const closing = b.p.tabs.closePane(b.paneA);
    const message = await asked(b.p);
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    (pane.tabs[0] as { terminalSessionId?: string }).terminalSessionId = "session-2";
    b.p.confirm.resolveConfirm(true);
    const closed = await closing;

    expect({ message, closed, sunk: sinking.mock.calls.length, open: pane.tabs.map((t) => t.id), line: b.notices.at(-1) }).toEqual({
      message: "build is still running. Close anyway?",
      closed: false,
      sunk: 0,
      open: ["sh1"],
      line: "Close stopped: build changed while the close decided and stayed open.",
    });
  });

  test("a terminal whose shell was started again under its session while the close asked is sent no close and stays", async () => {
    const shell: Tab = { ...terminalOf("sh1", "build"), terminalSessionId: "session-1", keyboardProtocolGeneration: 1 } as Tab;
    const b = await boot([shell]);
    const sinking = vi.fn(async () => true);
    b.p.tabs.registerTerminalCloseSink("sh1", sinking);
    const closing = b.p.tabs.closePane(b.paneA);
    await asked(b.p);
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    (pane.tabs[0] as { keyboardProtocolGeneration?: number }).keyboardProtocolGeneration = 2;
    b.p.confirm.resolveConfirm(true);
    const closed = await closing;

    expect({ closed, sunk: sinking.mock.calls.length, open: pane.tabs.map((t) => t.id) }).toEqual({ closed: false, sunk: 0, open: ["sh1"] });
  });

  test("a terminal whose session's generation is first heard while the close asked is the shell asked about, and goes", async () => {
    const shell: Tab = { ...terminalOf("sh1", "build"), terminalSessionId: "session-1" } as Tab;
    const b = await boot([shell]);
    const sinking = vi.fn(async () => true);
    b.p.tabs.registerTerminalCloseSink("sh1", sinking);
    const closing = b.p.tabs.closePane(b.paneA);
    await asked(b.p);
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    (pane.tabs[0] as { keyboardProtocolGeneration?: number }).keyboardProtocolGeneration = 1;
    b.p.confirm.resolveConfirm(true);
    const closed = await closing;

    expect({ closed, sunk: sinking.mock.calls.length, open: (b.p.tabs.layout.nodes[b.paneA] as LeafNode | undefined)?.tabs.map((t) => t.id) ?? [] }).toEqual({ closed: true, sunk: 1, open: [] });
  });

  test("a terminal whose shell ended by itself while the close asked still goes", async () => {
    const shell: Tab = { ...terminalOf("sh1", "build"), terminalSessionId: "session-1" } as Tab;
    const b = await boot([shell]);
    b.p.tabs.registerTerminalCloseSink("sh1", async () => true);
    const closing = b.p.tabs.closePane(b.paneA);
    await asked(b.p);
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    (pane.tabs[0] as { terminalSessionId?: string }).terminalSessionId = undefined;
    b.p.confirm.resolveConfirm(true);
    const closed = await closing;

    expect({ closed, open: (b.p.tabs.layout.nodes[b.paneA] as LeafNode | undefined)?.tabs.map((t) => t.id) ?? [] }).toEqual({ closed: true, open: [] });
  });
});

describe("a close a host request took the page from while the close's own save was out", () => {
  test.each([
    ["a tab's close", (b: Booted) => b.p.tabs.closeTab(b.paneA, "t1")],
    ["a pane's close", (b: Booted) => b.p.tabs.closePane(b.paneA)],
  ])("%s asks nothing once that save ends: the tab stays open with its edits", async (_name, close) => {
    host = fakeHost();
    const b = await boot([fileTabOf("t1", "notes/a.md", "saved\ntyped one\n", SAVED, { savedMtimeNs: "100" })]);
    await vi.waitFor(() => expect(b.cp.closeDocumentId()).not.toBeNull());
    const out = deferred<never>();
    const write = vi.spyOn(b.api, "write").mockImplementation(() => out.promise);
    const closing = close(b);
    await vi.waitFor(() => expect(write).toHaveBeenCalledTimes(1));
    const before = b.p.confirm.confirmState.open;
    host.request({ requestId: "r-quit", documentId: b.cp.closeDocumentId(), action: "quit", mode: "report_only", drainMs: 0, activeTransfer: "none" });
    await vi.waitFor(() => expect(host!.reports()).toHaveLength(1));
    const reported = host.reports().map((r) => [r.phase, r.unconfirmedCount, r.decision]);
    out.reject(new b.errors.ApiError(500, "write failed", { code: "io" }));
    await turns(200);
    await new Promise((resolve) => setTimeout(resolve, 20));
    await turns(200);
    const asked = b.p.confirm.confirmState.open ? b.p.confirm.confirmState.message : null;
    if (b.p.confirm.confirmState.open) b.p.confirm.resolveConfirm(false);
    await closing;

    expect({ before, reported, asked, open: b.p.harness.readTab("t1") !== undefined, text: b.p.harness.readTab("t1")?.content }).toEqual({
      before: false,
      reported: [["done", 1, null]],
      asked: null,
      open: true,
      text: "saved\ntyped one\n",
    });
  });

  test("a close no host request met still asks once its save was refused", async () => {
    host = fakeHost();
    const b = await boot([fileTabOf("t1", "notes/a.md", "saved\ntyped one\n", SAVED, { savedMtimeNs: "100" })]);
    await vi.waitFor(() => expect(b.cp.closeDocumentId()).not.toBeNull());
    const out = deferred<never>();
    const write = vi.spyOn(b.api, "write").mockImplementation(() => out.promise);
    const closing = b.p.tabs.closeTab(b.paneA, "t1");
    await vi.waitFor(() => expect(write).toHaveBeenCalledTimes(1));
    out.reject(new b.errors.ApiError(500, "write failed", { code: "io" }));
    const message = await asked(b.p);
    b.p.confirm.resolveConfirm(false);
    await closing;

    expect({ message, open: b.p.harness.readTab("t1") !== undefined }).toEqual({
      message: "a.md was not saved because the save request failed (write failed). Its changes will be lost.",
      open: true,
    });
  });
});

describe("a later step of a pane's close, behind the barrier its first check raised", () => {
  test("reads no editor again, and stops on input a hold since could not read", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", SAVED, SAVED), terminalOf("sh1", "build")]);
    const barrier = await import("./closeBarrier.svelte");
    // Each read of the editor, with whether the close held it frozen then.
    const reads: boolean[] = [];
    b.p.tabs.registerPendingEditFlush("t1", { send: () => {}, hold: () => (reads.push(barrier.isLifetimeFrozen(life(b.p, "t1"))), false) });
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    b.p.tabs.registerTerminalCloseSink("sh1", sinking);
    const closing = b.p.tabs.closePane(b.paneA);
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const raised = barrier.isLifetimeFrozen(life(b.p, "t1"));
    b.p.copies.noteInputHold("t1", true);
    sink.resolve(true);
    const closed = await closing;

    expect({ raised, readFrozen: reads.filter((frozen) => frozen).length, closed, open: b.p.harness.readTab("t1") !== undefined, lowered: barrier.closeBarrierOp() === null, line: b.notices.at(-1) }).toEqual({
      raised: true,
      readFrozen: 0,
      closed: false,
      open: true,
      lowered: true,
      line: "build closed; the other tabs changed and stayed open.",
    });
  });
});

describe("a forced close of a pane, which asks nothing", () => {
  test("a close that ended while the editor sent its changes cannot start a save", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "unsaved", SAVED, { savedMtimeNs: "100" })]);
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const begin = vi.spyOn(b.cp, "beginLocalClose");
    const send = vi.fn(() => {
      const close = begin.mock.results[0]?.value;
      if (close) b.cp.finishLocalClose(close, "restored");
    });
    b.p.tabs.registerPendingEditFlush("t1", { send, hold: () => false });
    await b.p.tabs.closePane(b.paneA);
    expect(send).toHaveBeenCalled();
    expect(write).not.toHaveBeenCalled();
    expect(b.p.harness.readTab("t1")?.content).toBe("unsaved");
  });

  test("the drain never writes a tab reopened under a target's id before the first save", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "first life", SAVED, { savedMtimeNs: "100" })]);
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const closing = b.p.tabs.closePane(b.paneA);
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    const other = fileTabOf("t1", "notes/a.md", "second life", SAVED, { savedMtimeNs: "100" });
    pane.tabs = [other];
    await closing;
    expect(write).not.toHaveBeenCalled();
    expect(b.p.harness.readTab("t1")?.tabLifetimeId).toBe(other.tabLifetimeId);
  });

  test("leaves a tab opened under one of its tabs' ids while it waited on a shell", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", SAVED, SAVED), terminalOf("sh1", "build")]);
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    b.p.tabs.registerTerminalCloseSink("sh1", sinking);
    const closing = b.p.tabs.closePane(b.paneA, { force: true });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    const reopened = fileTabOf("t1", "notes/a.md", "another life's text\n");
    pane.tabs = pane.tabs.map((t) => (t.id === "t1" ? reopened : t));
    sink.resolve(true);
    await closing;

    expect((b.p.tabs.layout.nodes[b.paneA] as LeafNode | undefined)?.tabs.map((t) => (t.kind === "file" ? t.tabLifetimeId : t.id)) ?? []).toEqual([reopened.tabLifetimeId]);
  });

  test("of the pane's tabs alone leaves a tab opened under one of their ids while it waited on a shell", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", SAVED, SAVED), terminalOf("sh1", "build")]);
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    b.p.tabs.registerTerminalCloseSink("sh1", sinking);
    const closing = b.p.tabs.closeTabsInPane(b.paneA, { force: true });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const pane = b.p.tabs.layout.nodes[b.paneA] as LeafNode;
    const reopened = fileTabOf("t1", "notes/a.md", "another life's text\n");
    pane.tabs = pane.tabs.map((t) => (t.id === "t1" ? reopened : t));
    sink.resolve(true);
    await closing;

    expect((b.p.tabs.layout.nodes[b.paneA] as LeafNode).tabs.map((t) => (t.kind === "file" ? t.tabLifetimeId : t.id))).toEqual([reopened.tabLifetimeId]);
  });

  test("removes every tab of the pane when none changed", async () => {
    const b = await boot([fileTabOf("t1", "notes/a.md", "unsaved one"), terminalOf("sh1", "build")]);
    b.p.tabs.registerTerminalCloseSink("sh1", async () => true);
    const closed = await b.p.tabs.closePane(b.paneA, { force: true });

    expect({ closed, open: (b.p.tabs.layout.nodes[b.paneA] as LeafNode | undefined)?.tabs.map((t) => t.id) ?? [] }).toEqual({ closed: true, open: [] });
  });
});
