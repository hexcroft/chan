// @vitest-environment jsdom
//
// The window's close and hide on a desktop older than the close preflight.
// Its answer cannot say the window went, so the page never freezes, fences
// or removes a copy for it: the older prompt's Close and the Hide read the
// editors and store every copy before the desktop is asked, and whatever
// the desktop answers (the window closed, it stayed, the page changed, an
// error) the prompt is gone, the copy is where it was and the editor still
// takes and saves edits.
//
// A fake desktop answers each invoke; the real tabs, recovery copies, close
// controller and older prompt run on one simulated page. A mounted editor's
// flush is stood in for, so a test reads when a close read (held) and sent
// the tab's pending edits.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred, fakeHost, microtasks, OLDER_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, recoveryKeys, settle, stored, type Page } from "../__tests__/recoveryHarness";

type Controller = typeof import("./closePreflight.svelte");
type Confirm = typeof import("./closeConfirm.svelte");
type Barrier = typeof import("./closeBarrier.svelte");
type Store = typeof import("./store.svelte");
type ClientModule = typeof import("../api/client");
type WriteAnswer = Awaited<ReturnType<ClientModule["api"]["write"]>>;

const SAVED = "saved\n";
const TYPED = "typed with the prompt up";
const WRITTEN = { mtime: 200, mtime_ns: "200000000000" } as WriteAnswer;

let manager: FakeLockManager;
let host: FakeHost;
/// What was done to the tab's pending edits, in order.
const edits: Array<"hold" | "send"> = [];
const stops: Array<() => void> = [];

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(async () => {
  for (const stop of stops.splice(0)) stop();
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
  confirm: Confirm;
  barrier: Barrier;
  store: Store;
  api: ClientModule["api"];
}

/// A page with one tab holding unsaved text on a desktop that reads its
/// vocabulary and lacks the close preflight. Its decision is the older one:
/// it says nothing of what a hide does or of who asks about a close.
async function boot(lastShown = true): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: "notes/a.md", content: "unsaved one", saved: SAVED, savedMtimeNs: "100" })]);
  p.flush();
  host = fakeHost({ commands: [...OLDER_COMMANDS, "hide_window_from_close_confirm"] });
  host.answer("prepare_window_close", () => ({ id: "dec-1", last_shown: lastShown, other_sessions: 0, terminal_exit: false }));
  const cp = (await import("./closePreflight.svelte")) as Controller;
  const confirm = (await import("./closeConfirm.svelte")) as Confirm;
  const barrier = (await import("./closeBarrier.svelte")) as Barrier;
  const store = (await import("./store.svelte")) as Store;
  const { api } = (await import("../api/client")) as ClientModule;
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  edits.length = 0;
  stops.push(p.tabs.registerPendingEditFlush("t1", { send: () => void edits.push("send"), hold: () => (edits.push("hold"), false) }));
  return { p, cp, confirm, barrier, store, api };
}

async function settled(b: Booted): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
}

function life(b: Booted): string {
  return b.p.harness.readTab("t1")!.tabLifetimeId;
}

function type(b: Booted, text: string): void {
  b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t1")!, text);
  b.p.flush();
}

/// The texts storage holds copies of.
function copies(): unknown[] {
  return recoveryKeys().map((k) => stored(k)?.text);
}

/// What the page had done as the desktop was asked.
interface Asked {
  edits: string[];
  copies: unknown[];
  frozen: boolean;
  fenced: boolean;
}

function asked(b: Booted): Asked {
  return { edits: [...edits], copies: copies(), frozen: b.barrier.isPageFrozen(), fenced: b.p.copies.isWriteFenced(life(b)) };
}

/// The title bar's close up to the older prompt, then text typed with the
/// prompt up, which no debounce has stored yet. `choice()` reads what the
/// prompt resolved with, or "pending" while it is still up.
async function prompted(b: Booted): Promise<{ choice: () => unknown }> {
  let resolved: unknown = "pending";
  void b.confirm.uiCloseConfirm().then((choice) => (resolved = choice));
  await settled(b);
  expect({ prompt: b.confirm.closeConfirmState.prompt, question: b.cp.closeView.question }).toEqual({ prompt: true, question: null });
  type(b, TYPED);
  edits.length = 0;
  return { choice: () => resolved };
}

/// Whether the editor still takes an edit and saves it: one typed now is
/// written by the tab's save.
async function stillWrites(b: Booted): Promise<boolean> {
  const write = vi.spyOn(b.api, "write").mockResolvedValue(WRITTEN);
  type(b, "typed after the desktop answered");
  await b.p.tabs.saveTab(b.p.harness.readTab("t1")!);
  await settled(b);
  return write.mock.calls.length === 1 && b.p.harness.readTab("t1")!.saved === "typed after the desktop answered";
}

describe("the older prompt's Close", () => {
  test.each([
    ["that it kept the window", () => "kept", "cancel", ""],
    ["that the page changed", () => "stale", "cancel", "Window changed; close it again to confirm."],
    ["that it closed the window", () => "closed", "close", ""],
  ])("reads the editor and stores its copy before the desktop is asked; answered %s, the prompt is gone, nothing is frozen, fenced or removed", async (_name, answer, resolved, status) => {
    const b = await boot();
    const prompt = await prompted(b);
    b.store.ui.status = "";
    const seen: Asked[] = [];
    const answering = deferred<unknown>();
    host.answer("answer_window_close", () => {
      seen.push(asked(b));
      return answering.promise;
    });
    const answered = b.confirm.answerCloseConfirm(true);
    await settled(b);
    const waiting = b.confirm.closeConfirmState.prompt;
    answering.resolve(answer());
    await answered;
    await settled(b);

    expect({
      seen,
      waiting,
      choice: prompt.choice(),
      prompt: b.confirm.closeConfirmState.prompt,
      decision: b.confirm.closeConfirmState.native,
      status: b.store.ui.status,
      copies: copies(),
      frozen: b.barrier.isPageFrozen(),
      fenced: b.p.copies.isWriteFenced(life(b)),
      finalized: host.replies(),
    }).toEqual({
      seen: [{ edits: ["hold", "send"], copies: [TYPED], frozen: false, fenced: false }],
      waiting: true,
      choice: resolved,
      prompt: false,
      decision: null,
      status,
      copies: [TYPED],
      frozen: false,
      fenced: false,
      finalized: [],
    });
    expect(await stillWrites(b)).toBe(true);
  });

  test("that the desktop fails takes the prompt down and says why, with the copy kept and the editor still saving", async () => {
    const b = await boot();
    const prompt = await prompted(b);
    const seen: Asked[] = [];
    host.answer("answer_window_close", () => {
      seen.push(asked(b));
      throw new Error("the window is busy");
    });
    await b.confirm.answerCloseConfirm(true);
    await settled(b);

    expect({
      seen,
      choice: prompt.choice(),
      prompt: b.confirm.closeConfirmState.prompt,
      decision: b.confirm.closeConfirmState.native,
      said: (b.store.ui.status ?? "").includes("the window is busy"),
      copies: copies(),
      frozen: b.barrier.isPageFrozen(),
      fenced: b.p.copies.isWriteFenced(life(b)),
    }).toEqual({
      seen: [{ edits: ["hold", "send"], copies: [TYPED], frozen: false, fenced: false }],
      choice: "cancel",
      prompt: false,
      decision: null,
      said: true,
      copies: [TYPED],
      frozen: false,
      fenced: false,
    });
    expect(await stillWrites(b)).toBe(true);
  });

  test("Cancel reads no editor and stores nothing first: the desktop is told the window stays, and the prompt is gone", async () => {
    const b = await boot();
    const prompt = await prompted(b);
    const before = copies();
    const seen: Asked[] = [];
    host.answer("answer_window_close", (args) => {
      seen.push(asked(b));
      return (args as { close: boolean }).close ? "closed" : "kept";
    });
    await b.confirm.answerCloseConfirm(false);
    await settled(b);

    expect({ seen, choice: prompt.choice(), prompt: b.confirm.closeConfirmState.prompt, sent: (host.sent("answer_window_close")[0] as { close: boolean }).close }).toEqual({
      seen: [{ edits: [], copies: before, frozen: false, fenced: false }],
      choice: "cancel",
      prompt: false,
      sent: false,
    });
  });
});

describe("a close the older desktop takes without a prompt", () => {
  test("of a window that is not the last shown reads the editor and stores its copy before the desktop is asked, and removes no copy once it closed", async () => {
    const b = await boot(false);
    type(b, TYPED);
    edits.length = 0;
    const seen: Asked[] = [];
    host.answer("answer_window_close", () => {
      seen.push(asked(b));
      return "closed";
    });
    await expect(b.confirm.requestNativeWindowClose()).resolves.toBe(true);
    await settled(b);

    expect({ seen, prompt: b.confirm.closeConfirmState.prompt, copies: copies(), fenced: b.p.copies.isWriteFenced(life(b)), frozen: b.barrier.isPageFrozen() }).toEqual({
      seen: [{ edits: ["hold", "send"], copies: [TYPED], frozen: false, fenced: false }],
      prompt: false,
      copies: [TYPED],
      fenced: false,
      frozen: false,
    });
  });
});

describe("the older desktop's Hide", () => {
  test.each([
    ["goes ahead", null],
    ["is refused", "this is chan's last shown window"],
  ])("reads the editor and stores its copy before the desktop is asked with no argument; a hide that %s leaves the copy and a writable editor", async (_name, refusal) => {
    const b = await boot();
    type(b, TYPED);
    edits.length = 0;
    b.store.ui.status = "";
    const seen: Array<Asked & { args: unknown }> = [];
    host.answer("hide_window_from_close_confirm", (args) => {
      seen.push({ ...asked(b), args });
      if (refusal !== null) throw new Error(refusal);
      return undefined;
    });
    const answered = await b.confirm.flushAndHideWindow();
    await settled(b);

    expect({
      seen,
      refused: answered === null ? null : answered.includes(refusal ?? ""),
      said: refusal === null ? b.store.ui.status === "" : (b.store.ui.status ?? "").includes(refusal),
      copies: copies(),
      frozen: b.barrier.isPageFrozen(),
      fenced: b.p.copies.isWriteFenced(life(b)),
    }).toEqual({
      seen: [{ edits: ["hold", "send"], copies: [TYPED], frozen: false, fenced: false, args: undefined }],
      refused: refusal === null ? null : true,
      said: true,
      copies: [TYPED],
      frozen: false,
      fenced: false,
    });
    expect(await stillWrites(b)).toBe(true);
  });
});
