// @vitest-environment jsdom
//
// A save belongs to one life of a tab. A tab closed and reopened under the
// same id is another life: the answer to a write of the closed life, taken
// or refused, changes nothing on the new tab, a save the new tab asks for
// runs its own write and settles on it, and a failure of the closed life's
// save is not said on the new tab's save line, whichever way the save was
// asked for. Each page here is a fresh load (`recoveryHarness`).
//
// What asked for the save goes on only for the life it asked for: a pane's
// close consent, a save that reports whether the tab is saved and the close
// that follows a move to another window do nothing to a tab opened under the
// id while the save ran. An Overwrite's choice ends at the answer to the
// write made under it, also where the tab closed while that write was out,
// so the tab opened under the id since names its own base at its next save.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, type Page } from "../__tests__/recoveryHarness";
import type { FileTab, LeafNode, LiveSessionKind } from "./tabs.svelte";

type ClientModule = typeof import("../api/client");
type NotifyModule = typeof import("./notify.svelte");
type ErrorsModule = typeof import("../api/errors");
type WriteAnswer = Awaited<ReturnType<ClientModule["api"]["write"]>>;

const SAVED = "saved\n";
const TYPED = "typed\n";
const PANE = "pane-test";
const WRITTEN = { mtime: 200, mtime_ns: "200000000000" } as WriteAnswer;

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface Booted {
  p: Page;
  api: ClientModule["api"];
  errors: ErrorsModule;
}

/// A page whose one pane holds the tab `t1` at `notes/a.md`, holding typed
/// text over what was saved.
async function boot(more: Partial<FileTab> = {}): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([
    p.harness.fileTab({ id: "t1", path: "notes/a.md", mode: "source", content: TYPED, saved: SAVED, savedMtimeNs: "100", ...more }),
  ]);
  p.flush();
  const { api } = (await import("../api/client")) as ClientModule;
  const errors = (await import("../api/errors")) as ErrorsModule;
  ((await import("./notify.svelte")) as NotifyModule).setNotifyHandler(() => {});
  return { p, api, errors };
}

function tab(b: Booted): FileTab {
  return b.p.harness.readTab("t1")!;
}

/// Let pending continuations run without moving any clock.
async function turns(n = 40): Promise<void> {
  for (let i = 0; i < n; i += 1) await Promise.resolve();
}

/// Close `t1` with nothing asked and reopen it: the same id, a new life,
/// holding the text and the base the closed life held.
async function closeAndReopen(b: Booted): Promise<FileTab> {
  const closed = tab(b).tabLifetimeId;
  await b.p.tabs.closeTab(PANE, "t1", { force: true });
  expect(b.p.tabs.reopenClosedTab()).toBe(true);
  const reopened = tab(b);
  expect(reopened.tabLifetimeId).not.toBe(closed);
  return reopened;
}

/// What a save's answer stamps on a tab.
function base(t: FileTab): Record<string, unknown> {
  return {
    saved: t.saved,
    mtimeNs: t.savedMtimeNs ?? null,
    version: t.authorityVersion ?? null,
    epoch: t.authorityEpoch ?? null,
    unsavedMark: t.unresolvedLiveSave === true,
    pushInDoubt: t.unresolvedLivePush === true,
    createOnly: t.createOnly === true,
    missing: t.fileMissing !== null,
    saveError: t.saveError ?? null,
    error: t.error,
  };
}

describe("the answer to a write of a life that closed", () => {
  test("a 503 write_unflushed naming a version leaves the tab reopened under the same id with its own base", async () => {
    const b = await boot();
    const write = deferred<WriteAnswer>();
    vi.spyOn(b.api, "write").mockImplementation(() => write.promise);
    const saving = b.p.tabs.saveTab(tab(b)).catch(() => "failed");
    const reopened = await closeAndReopen(b);
    const before = base(reopened);
    write.reject(new b.errors.ApiError(503, "the file could not be written", { code: "write_unflushed", authority_version: 12, authority_epoch: "epoch-1" }));
    const outcome = await saving;

    expect({ outcome, after: base(tab(b)) }).toEqual({ outcome: "failed", after: before });
    expect(before).toMatchObject({ saved: SAVED, version: null, unsavedMark: false });
  });

  test("a write conflict that met its file gone leaves the tab reopened while the file was read not missing its file", async () => {
    const b = await boot();
    const read = deferred<Awaited<ReturnType<typeof b.api.read>>>();
    vi.spyOn(b.api, "read").mockImplementation(() => read.promise);
    vi.spyOn(b.api, "write").mockRejectedValue(
      new b.errors.ApiError(409, "conflict", { code: "write_conflict", current_mtime: null, current_mtime_ns: null }),
    );
    const saving = b.p.tabs.saveTab(tab(b)).catch(() => "failed");
    await vi.waitFor(() => expect(b.api.read).toHaveBeenCalled());
    const reopened = await closeAndReopen(b);
    const before = base(reopened);
    read.reject(new b.errors.ApiError(404, "no such file"));
    await saving;

    expect({ after: base(tab(b)), dialog: b.p.tabs.conflictDialog.open }).toEqual({ after: before, dialog: false });
    expect(before).toMatchObject({ missing: false });
  });

  test("a write conflict whose file is there opens no prompt on the tab reopened while the file was read", async () => {
    const b = await boot();
    const read = deferred<Awaited<ReturnType<typeof b.api.read>>>();
    vi.spyOn(b.api, "read").mockImplementation(() => read.promise);
    vi.spyOn(b.api, "write").mockRejectedValue(
      new b.errors.ApiError(409, "conflict", { code: "write_conflict", current_mtime: null, current_mtime_ns: null }),
    );
    const saving = b.p.tabs.saveTab(tab(b)).catch(() => "failed");
    await vi.waitFor(() => expect(b.api.read).toHaveBeenCalled());
    await closeAndReopen(b);
    read.resolve({ path: "notes/a.md", content: "theirs\n", mtime: 5, mtime_ns: "500" } as never);
    await saving;

    expect({ dialog: b.p.tabs.conflictDialog.open, saveError: tab(b).saveError ?? null }).toEqual({ dialog: false, saveError: null });
  });
});

describe("a save asked for by a tab reopened under a closed tab's id", () => {
  test("runs its own write while the closed life's is still out, and settles on its own answer", async () => {
    const b = await boot();
    const old = deferred<WriteAnswer>();
    const own = deferred<WriteAnswer>();
    const write = vi.spyOn(b.api, "write").mockImplementationOnce(() => old.promise).mockImplementationOnce(() => own.promise);
    const first = b.p.tabs.saveTab(tab(b));
    const reopened = await closeAndReopen(b);
    const joined = b.p.tabs.saveInFlightOrFailed(reopened);
    b.p.tabs.setTabContent(reopened, "new life\n");
    let settled = false;
    const second = b.p.tabs.saveTab(tab(b)).then(() => (settled = true));
    const writes = write.mock.calls.length;
    old.resolve(WRITTEN);
    await first;
    await turns();
    const settledOnOld = settled;
    const midway = tab(b).saved;
    own.resolve({ mtime: 300, mtime_ns: "300000000000" } as WriteAnswer);
    await second;

    expect({ joined, writes, sent: write.mock.calls.map((c) => c[1]), settledOnOld, midway, saved: tab(b).saved, mtimeNs: tab(b).savedMtimeNs }).toEqual({
      joined: false,
      writes: 2,
      sent: [TYPED, "new life\n"],
      settledOnOld: false,
      midway: SAVED,
      saved: "new life\n",
      mtimeNs: "300000000000",
    });
  });

  test("a save that succeeds for the tab's own life still stamps its base", async () => {
    const b = await boot();
    vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    await b.p.tabs.saveTab(tab(b));

    expect(base(tab(b))).toMatchObject({ saved: TYPED, mtimeNs: "200000000000", saveError: null });
  });
});

/// A live session kind whose save of `t1` answers when the test says.
function heldDelegate(b: Booted): { answer: (r: Awaited<ReturnType<LiveSessionKind["save"]>>) => void; asked: () => number } {
  const held = deferred<Awaited<ReturnType<LiveSessionKind["save"]>>>();
  let asked = 0;
  b.p.tabs.registerLiveSessionKind({
    save: (t) => {
      if (t.id !== "t1") return Promise.resolve("classic");
      asked += 1;
      return held.promise;
    },
    release: () => {},
    savePaused: () => false,
    unflushed: () => false,
    fallbackSaved: () => {},
    tookDisk: () => {},
    tookResolution: () => false,
  });
  return { answer: held.resolve, asked: () => asked };
}

describe("a live session's answer to a save of a life that closed", () => {
  test("saved: the tab reopened under the same id keeps its error and its unsaved mark", async () => {
    const b = await boot({ doc: { state: "degraded", peers: 0 } });
    const delegate = heldDelegate(b);
    const saving = b.p.tabs.saveTab(tab(b));
    await vi.waitFor(() => expect(delegate.asked()).toBe(1));
    const reopened = await closeAndReopen(b);
    reopened.error = "its own error";
    reopened.unresolvedLivePush = true;
    reopened.unresolvedLiveSave = true;
    const before = base(tab(b));
    delegate.answer("saved");
    await saving;

    expect(base(tab(b))).toEqual(before);
    expect(before).toMatchObject({ error: "its own error", unsavedMark: true, pushInDoubt: true });
  });

  test("unresolved: the tab reopened under the same id is not marked as holding a push in doubt", async () => {
    const b = await boot({ doc: { state: "degraded", peers: 0 } });
    const delegate = heldDelegate(b);
    const saving = b.p.tabs.saveTab(tab(b));
    await vi.waitFor(() => expect(delegate.asked()).toBe(1));
    const reopened = await closeAndReopen(b);
    const before = base(reopened);
    delegate.answer("unresolved");
    await saving;

    expect(base(tab(b))).toEqual(before);
    expect(before).toMatchObject({ pushInDoubt: false, unsavedMark: false, saveError: null });
  });

  test("classic: nothing is written for a tab that closed while the session was asked", async () => {
    const b = await boot({ doc: { state: "degraded", peers: 0 } });
    const delegate = heldDelegate(b);
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    await vi.waitFor(() => expect(delegate.asked()).toBe(1));
    await b.p.tabs.closeTab(PANE, "t1", { force: true });
    delegate.answer("classic");
    await saving;

    expect(write).not.toHaveBeenCalled();
  });

  test("classic: nothing is written for a tab reopened under the same id while the session was asked", async () => {
    const b = await boot({ doc: { state: "degraded", peers: 0 } });
    const delegate = heldDelegate(b);
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    await vi.waitFor(() => expect(delegate.asked()).toBe(1));
    const reopened = await closeAndReopen(b);
    const before = base(reopened);
    delegate.answer("classic");
    await saving;

    expect({ writes: write.mock.calls.length, after: base(tab(b)) }).toEqual({ writes: 0, after: before });
  });

  test("classic: a tab still open in the same life is written by the classic path", async () => {
    const b = await boot({ doc: { state: "degraded", peers: 0 } });
    const delegate = heldDelegate(b);
    const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
    const saving = b.p.tabs.saveTab(tab(b));
    await vi.waitFor(() => expect(delegate.asked()).toBe(1));
    delegate.answer("classic");
    await saving;

    expect({ writes: write.mock.calls.length, saved: tab(b).saved }).toEqual({ writes: 1, saved: TYPED });
  });
});

/// The ways a save of `t1` is asked for whose failure is said on the tab's
/// save line. Each starts the save, or arms the timer that does, and its
/// promise ends once what it started has.
const ASKERS: Array<{ name: string; more?: Partial<FileTab>; prepare?: (b: Booted) => Promise<void>; ask: (b: Booted) => Promise<unknown> }> = [
  {
    name: "an autosave",
    ask: async (b) => b.p.tabs.scheduleAutosave(PANE, "t1"),
  },
  { name: "a save that reports whether the tab is saved", ask: (b) => b.p.tabs.saveTabEdits(tab(b)) },
  { name: "a pane's close consent", ask: (b) => b.p.tabs.confirmPaneClose(PANE) },
  { name: "a move to another window", ask: (b) => b.p.tabs.closeFileTabAfterMove(PANE, "t1") },
  {
    name: "Save here on a missing file",
    more: { fileMissing: { path: "notes/a.md", fragment: "typed" } },
    prepare: async (b) => {
      vi.spyOn(b.api, "read").mockRejectedValue(new b.errors.ApiError(404, "no such file"));
    },
    ask: (b) => b.p.tabs.saveMissingTabHere("t1"),
  },
  {
    name: "Overwrite of a write conflict",
    prepare: async (b) => {
      // The conflict the person answers: a first save the file refuses.
      vi.spyOn(b.api, "write").mockRejectedValueOnce(
        new b.errors.ApiError(409, "conflict", { code: "write_conflict", current_mtime: 5, current_mtime_ns: "500" }),
      );
      await b.p.tabs.saveTab(tab(b));
      expect(b.p.tabs.conflictDialog.open).toBe(true);
    },
    ask: (b) => b.p.tabs.overwriteConflictedTab(),
  },
];

describe("the failure of a save of a life that closed", () => {
  test.each(ASKERS)("$name: it is not said on the tab reopened under the same id", async ({ more, prepare, ask }) => {
    const b = await boot(more);
    vi.useFakeTimers();
    await prepare?.(b);
    const write = deferred<WriteAnswer>();
    const writes = vi.spyOn(b.api, "write").mockImplementation(() => write.promise);
    const earlier = writes.mock.calls.length;
    const asking = ask(b);
    await vi.advanceTimersByTimeAsync(800);
    await turns();
    const sent = writes.mock.calls.length - earlier;
    await closeAndReopen(b);
    const before = tab(b).saveError ?? null;
    write.reject(new Error("disk full"));
    await turns();
    if (b.p.confirm.confirmState.open) b.p.confirm.resolveConfirm(false);
    await asking;

    expect({ sent, before, after: tab(b).saveError ?? null }).toEqual({ sent: 1, before: null, after: null });
  });

  test.each(ASKERS)("$name: it is said on the tab while its life is still open", async ({ more, prepare, ask }) => {
    const b = await boot(more);
    vi.useFakeTimers();
    await prepare?.(b);
    const write = deferred<WriteAnswer>();
    vi.spyOn(b.api, "write").mockImplementation(() => write.promise);
    const asking = ask(b);
    await vi.advanceTimersByTimeAsync(800);
    await turns();
    write.reject(new Error("disk full"));
    await turns();
    if (b.p.confirm.confirmState.open) b.p.confirm.resolveConfirm(false);
    await asking;

    expect(tab(b).saveError).toBe("the save request failed (disk full)");
  });
});

describe("what asked for a save, once a tab opened under the id while the save ran", () => {
  /// Put another tab under the id of `t1`, clean on the saved text: another
  /// life, as a peer's layout or a close and a reopen leave one.
  function openAnotherUnderTheId(b: Booted): FileTab {
    const pane = b.p.tabs.layout.nodes[PANE] as LeafNode;
    pane.tabs = [b.p.harness.fileTab({ id: "t1", path: "notes/a.md", mode: "source", content: SAVED, saved: SAVED, savedMtimeNs: "100" })];
    b.p.flush();
    return tab(b);
  }

  /// A page whose notices are read, with the write of `t1`'s save held.
  async function saving(): Promise<{ b: Booted; write: ReturnType<typeof deferred<WriteAnswer>>; writes: ReturnType<typeof vi.spyOn>; notices: string[] }> {
    const b = await boot();
    const notices: string[] = [];
    ((await import("./notify.svelte")) as NotifyModule).setNotifyHandler((message) => notices.push(message));
    const write = deferred<WriteAnswer>();
    const writes = vi.spyOn(b.api, "write").mockImplementation(() => write.promise);
    return { b, write, writes, notices };
  }

  test("a pane's close consent is not given, and says the tab was opened again", async () => {
    const { b, write, writes, notices } = await saving();
    const consent = b.p.tabs.confirmPaneClose(PANE);
    await vi.waitFor(() => expect(writes).toHaveBeenCalled());
    const other = openAnotherUnderTheId(b);
    write.resolve(WRITTEN);

    expect({ given: await consent, stays: tab(b).tabLifetimeId === other.tabLifetimeId, said: notices.at(-1) }).toEqual({
      given: false,
      stays: true,
      said: "a.md was closed and opened again while it was saved. Close again to decide about it.",
    });
  });

  test("a pane's close consent is given once the tab that was saved closed: nothing of it is left to ask of", async () => {
    const { b, write, writes } = await saving();
    const consent = b.p.tabs.confirmPaneClose(PANE);
    await vi.waitFor(() => expect(writes).toHaveBeenCalled());
    await b.p.tabs.closeTab(PANE, "t1", { force: true });
    write.resolve(WRITTEN);

    expect(await consent).toBe(true);
  });

  test("a save that reports whether the tab is saved answers that it is not", async () => {
    const { b, write, writes, notices } = await saving();
    const asked = b.p.tabs.saveTabEdits(tab(b));
    await vi.waitFor(() => expect(writes).toHaveBeenCalled());
    openAnotherUnderTheId(b);
    write.resolve(WRITTEN);

    expect({ saved: await asked, said: notices.at(-1) }).toEqual({
      saved: false,
      said: "a.md was not saved because the tab closed while its save ran.",
    });
  });

  test("a save that reports whether the tab is saved answers that it is, for the tab it was asked for", async () => {
    const { b, write, writes } = await saving();
    const asked = b.p.tabs.saveTabEdits(tab(b));
    await vi.waitFor(() => expect(writes).toHaveBeenCalled());
    write.resolve(WRITTEN);

    expect({ saved: await asked, text: tab(b).saved }).toEqual({ saved: true, text: TYPED });
  });

  test("the close that follows a move to another window leaves the tab opened under the id where it is", async () => {
    const { b, write, writes } = await saving();
    const moved = b.p.tabs.closeFileTabAfterMove(PANE, "t1");
    await vi.waitFor(() => expect(writes).toHaveBeenCalled());
    const other = openAnotherUnderTheId(b);
    write.resolve(WRITTEN);
    await moved;

    expect(b.p.harness.readTab("t1")?.tabLifetimeId ?? null).toBe(other.tabLifetimeId);
  });

  test("the close that follows a move to another window closes the tab that was saved", async () => {
    const { b, write, writes } = await saving();
    const moved = b.p.tabs.closeFileTabAfterMove(PANE, "t1");
    await vi.waitFor(() => expect(writes).toHaveBeenCalled());
    write.resolve(WRITTEN);
    await moved;

    expect(b.p.harness.readTab("t1")).toBeUndefined();
  });
});

test.each([
  { reply: "no version", data: {}, saved: SAVED },
  { reply: "a non-numeric version", data: { authority_version: "7" }, saved: SAVED },
  { reply: "a version for a replaced base", data: { authority_version: 7 }, saved: "mirrored\n" },
])("a 503 write_unflushed with $reply leaves Overwrite in effect on retry", async ({ data, saved }) => {
  const b = await boot();
  const writes = vi.spyOn(b.api, "write")
    .mockRejectedValueOnce(new b.errors.ApiError(409, "conflict", { code: "write_conflict", current_mtime: 5, current_mtime_ns: "500" }))
    .mockImplementationOnce(async () => {
      tab(b).saved = saved;
      throw new b.errors.ApiError(503, "unflushed", { code: "write_unflushed", ...data });
    })
    .mockResolvedValue(WRITTEN);
  await b.p.tabs.saveTab(tab(b));
  expect(b.p.tabs.conflictDialog.open).toBe(true);
  await b.p.tabs.overwriteConflictedTab();
  expect(base(tab(b))).toMatchObject({ saved, mtimeNs: "500", version: null, unsavedMark: false });
  await b.p.tabs.saveTab(tab(b));

  expect(writes.mock.calls.map((call) => [call[2], call[5] ?? null])).toEqual([
    ["100", SAVED],
    ["500", null],
    ["500", null],
  ]);
  expect(tab(b).saved).toBe(TYPED);
});

describe("an Overwrite's choice whose write is answered after its tab closed", () => {
  /// `t1` refused by the file, Overwrite chosen, its write held, and the
  /// tab closed and reopened under its id while that write is out.
  async function chosenThenReopened(): Promise<{ b: Booted; write: ReturnType<typeof deferred<WriteAnswer>>; writes: ReturnType<typeof vi.spyOn> }> {
    const b = await boot();
    const writes = vi.spyOn(b.api, "write").mockRejectedValueOnce(
      new b.errors.ApiError(409, "conflict", { code: "write_conflict", current_mtime: 5, current_mtime_ns: "500" }),
    );
    await b.p.tabs.saveTab(tab(b));
    expect(b.p.tabs.conflictDialog.open).toBe(true);
    const write = deferred<WriteAnswer>();
    writes.mockImplementationOnce(() => write.promise);
    const overwriting = b.p.tabs.overwriteConflictedTab();
    await vi.waitFor(() => expect(writes).toHaveBeenCalledTimes(2));
    await closeAndReopen(b);
    void overwriting;
    return { b, write, writes };
  }

  /// What the last write named of the file's text: the text it is based on,
  /// or null for a write made under an Overwrite's choice, which names none.
  function namedBase(writes: ReturnType<typeof vi.spyOn>): unknown {
    return (writes.mock.calls.at(-1) as unknown[])[5] ?? null;
  }

  test.each(["accepted", "conflict", "unflushed"])("an old write answered %s leaves a newer unanswered Overwrite on the reopened tab", async (reply) => {
    const { b, write, writes } = await chosenThenReopened();
    const changed = new b.errors.ApiError(409, "conflict", { code: "write_conflict", current_mtime: 6, current_mtime_ns: "600" });
    writes.mockRejectedValueOnce(changed);
    await b.p.tabs.saveTab(tab(b));
    expect(b.p.tabs.conflictDialog.currentMtimeNs).toBe("600");
    writes.mockRejectedValueOnce(new Error("network"));
    await b.p.tabs.overwriteConflictedTab();
    expect(tab(b).savedMtimeNs).toBe("600");

    if (reply === "accepted") write.resolve(WRITTEN);
    else if (reply === "conflict") write.reject(changed);
    else write.reject(new b.errors.ApiError(503, "unflushed", { code: "write_unflushed", authority_version: 7 }));
    await turns();
    writes.mockResolvedValue(WRITTEN);
    await b.p.tabs.saveTab(tab(b));

    expect({ count: writes.mock.calls.length, token: writes.mock.calls.at(-1)?.[2], base: namedBase(writes) })
      .toEqual({ count: 5, token: "600", base: null });
  });

  test("a replacement under the id without a reopen never borrows the closed tab's choice", async () => {
    const { b, write, writes } = await chosenThenReopened();
    const pane = b.p.tabs.layout.nodes[PANE] as LeafNode;
    pane.tabs = [b.p.harness.fileTab({ id: "t1", path: "notes/a.md", mode: "source", savedMtimeNs: "900", saved: "other", content: "another edit" })];
    writes.mockResolvedValue(WRITTEN);
    await b.p.tabs.saveTab(tab(b));
    write.resolve(WRITTEN);
    await turns();

    expect({ token: writes.mock.calls.at(-1)?.[2], base: namedBase(writes) }).toEqual({ token: "900", base: "other" });
  });

  test("taken: the tab reopened under the id names its own base at its next save", async () => {
    const { b, write, writes } = await chosenThenReopened();
    write.resolve(WRITTEN);
    await turns();
    writes.mockResolvedValue(WRITTEN);
    await b.p.tabs.saveTab(tab(b));

    expect({ writes: writes.mock.calls.length, base: namedBase(writes) }).toEqual({ writes: 3, base: SAVED });
  });

  test("refused as a conflict: the tab reopened under the id names its own base at its next save", async () => {
    const { b, write, writes } = await chosenThenReopened();
    write.reject(new b.errors.ApiError(409, "conflict", { code: "write_conflict", current_mtime: 6, current_mtime_ns: "600" }));
    await turns();
    writes.mockResolvedValue(WRITTEN);
    await b.p.tabs.saveTab(tab(b));

    expect({ writes: writes.mock.calls.length, base: namedBase(writes) }).toEqual({ writes: 3, base: SAVED });
  });

  test("unanswered: the tab reopened under the id still writes under the choice", async () => {
    const { b, write, writes } = await chosenThenReopened();
    writes.mockResolvedValue(WRITTEN);
    await b.p.tabs.saveTab(tab(b));
    write.reject(new Error("network"));
    await turns();

    expect({ writes: writes.mock.calls.length, base: namedBase(writes) }).toEqual({ writes: 3, base: null });
  });
});

test("a pass queued by an old tab never asks the live session of the replacement", async () => {
  const b = await boot({ doc: { state: "degraded", peers: 0 } });
  const first = deferred<Awaited<ReturnType<LiveSessionKind["save"]>>>();
  const asked: string[] = [];
  b.p.tabs.registerLiveSessionKind({
    save: (t) => {
      asked.push(t.tabLifetimeId);
      return first.promise;
    },
    release: () => {},
    savePaused: (id) => id === "t1",
    unflushed: () => false,
    fallbackSaved: () => {},
    tookDisk: () => {},
    tookResolution: () => false,
  });
  const old = tab(b).tabLifetimeId;
  const saving = b.p.tabs.saveTab(tab(b));
  await vi.waitFor(() => expect(asked).toEqual([old]));
  const queued = b.p.tabs.saveTab(tab(b));
  const reopened = await closeAndReopen(b);
  b.p.tabs.setTabContent(reopened, "typed in the new tab");
  first.resolve("held");
  await Promise.all([saving, queued]);

  expect(asked).toEqual([old]);
});
