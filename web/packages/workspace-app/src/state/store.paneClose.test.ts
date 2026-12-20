// @vitest-environment jsdom
//
// `cs pane close` (one tab, one pane, every pane) as the page answers it:
// one close of the page's close controller within one absolute budget from
// the page's receipt of the command, with no question; the editors' input
// read and sent tab by tab, so one tab's failure stops no other; a tab at
// risk blocking an unforced close; a forced close that stores what it can,
// says what it could not and removes no recovery copy; targets read once and
// checked again after every wait; and the reply listing what closed, what
// was blocked and the shells whose close got no answer.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { deferred, fakeHost } from "../__tests__/closePreflightHost";
import { fileTab, readTab, resetLayout, terminalTab } from "../__tests__/tabs";
import { api, sessionWindowId } from "../api/client";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { isLifetimeFrozen } from "./closeBarrier.svelte";
import { closeDocumentId, resetClosePreflightForTests, startClosePreflight } from "./closePreflight.svelte";
import { installRecoveryCopies, storeCopyNow } from "./recoveryCopies.svelte";
import { applyPaneExec, onWatchEvent } from "./store.svelte";
import {
  closeTab,
  layout,
  registerPendingEditFlush,
  registerTerminalCloseSink,
  saveTab,
  setTabContentByPerson,
  type LeafNode,
  type Tab,
} from "./tabs.svelte";
import { newUuid } from "./ids";
import { workspace } from "./workspace.svelte";

type Reply = { ok: boolean; summary: string; blocked: { tab: string; reason: string }[]; unconfirmed?: string[] };

let replies: Reply[] = [];
const stops: Array<() => void> = [];

beforeEach(() => {
  replies = [];
  vi.spyOn(api, "windowReply").mockImplementation(async (body) => {
    replies.push((body as { payload: Reply }).payload);
    return undefined as never;
  });
  vi.spyOn(console, "error").mockImplementation(() => {});
});

afterEach(() => {
  for (const stop of stops.splice(0)) stop();
  if (confirmState.open) resolveConfirm(false);
  resetClosePreflightForTests();
  resetLayout();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// Panes side by side, one per entry, each holding its tabs; the first is the
/// root.
function panes(...tabsPerPane: Tab[][]): string[] {
  const ids = tabsPerPane.map((_, i) => `pane-${i}`);
  layout.nodes = {};
  ids.forEach((id, i) => {
    layout.nodes[id] = { kind: "leaf", id, tabs: [...tabsPerPane[i]!], activeTabId: tabsPerPane[i]![0]?.id ?? null } as LeafNode;
  });
  // A chain of splits, so every pane but the root can collapse.
  let parent = ids[0]!;
  for (let i = 1; i < ids.length; i += 1) {
    const split = `split-${i}`;
    layout.nodes[split] = { kind: "split", id: split, direction: "row", a: parent, b: ids[i]!, ratio: 0.5 } as never;
    parent = split;
  }
  layout.rootId = parent;
  layout.activePaneId = ids[0]!;
  layout.focusColor = "blue";
  flushSync();
  return ids;
}

function exec(op: Record<string, unknown>): void {
  onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "pane_exec", request_id: "pane-exec", op });
}

async function reply(): Promise<Reply> {
  await vi.waitFor(() => expect(replies).toHaveLength(1));
  return replies[0]!;
}

/// An editor for `tabId`, let go of after the test.
function editor(tabId: string, flush: Parameters<typeof registerPendingEditFlush>[1]): void {
  stops.push(registerPendingEditFlush(tabId, flush));
}

function file(id: string, path: string, more: Parameters<typeof fileTab>[0] = {}) {
  return fileTab({ id, path, tabLifetimeId: newUuid(), mode: "source", ...more });
}

describe("the reply's budget", () => {
  test("a forced close of every pane answers within its time from the receipt, listing the shell it sent a close to and the ones it did not reach", async () => {
    vi.useFakeTimers();
    vi.spyOn(api, "closeTerminal").mockImplementation(() => new Promise(() => {}));
    panes(
      [terminalTab({ id: "a", title: "sh-a", terminalSessionId: "s-a" })],
      [terminalTab({ id: "b", title: "sh-b", terminalSessionId: "s-b" })],
      [terminalTab({ id: "c", title: "sh-c", terminalSessionId: "s-c" })],
    );
    exec({ kind: "close_all", force: true });
    await vi.advanceTimersByTimeAsync(1_999);
    const early = replies.length;
    await vi.advanceTimersByTimeAsync(1);
    await vi.advanceTimersByTimeAsync(0);

    expect({ early, replies }).toEqual({
      early: 0,
      replies: [{
        ok: false,
        summary: "blocked 2 tab(s); closing sh-a was sent with no answer yet",
        blocked: [
          { tab: "sh-b", reason: "the close ran out of time" },
          { tab: "sh-c", reason: "the close ran out of time" },
        ],
        unconfirmed: ["sh-a"],
      }],
    });
  });
});

describe("each tab's input is read and sent on its own", () => {
  test.each([
    ["close_pane", { kind: "close_pane", pane_id: "pane-0" }],
    ["close_all", { kind: "close_all" }],
  ])("a %s whose first tab's send throws still sends the second tab's and closes both", async (_kind, op) => {
    const sent: string[] = [];
    panes([file("t1", "notes/a.md"), file("t2", "notes/b.md")]);
    editor("t1", { send: () => { sent.push("t1"); throw new Error("editor gone"); }, hold: () => false });
    editor("t2", { send: () => void sent.push("t2"), hold: () => false });
    exec(op);
    const answer = await reply();

    expect({ sent, ok: answer.ok, open: ["t1", "t2"].filter((id) => readTab(id) !== undefined) }).toEqual({
      sent: ["t1", "t2"],
      ok: true,
      open: [],
    });
  });

  test("a close_tab whose tab's send throws still reads its input and closes it", async () => {
    const held: string[] = [];
    panes([file("t1", "notes/a.md")]);
    editor("t1", { send: () => { throw new Error("editor gone"); }, hold: () => (held.push("t1"), false) });
    exec({ kind: "close_tab", pane_id: "pane-0", tab_id: "t1" });
    const answer = await reply();

    expect({ answer, held: held.length > 0, open: readTab("t1") !== undefined }).toEqual({
      answer: { ok: true, summary: "closed 1 tab", blocked: [] },
      held: true,
      open: false,
    });
  });
});

describe("an unforced close", () => {
  test("a tab whose editor holds input it could not read blocks as unconfirmed edits, with no question", async () => {
    panes([file("t1", "notes/a.md")]);
    editor("t1", { send: () => {}, hold: () => true });
    exec({ kind: "close_tab", pane_id: "pane-0", tab_id: "t1" });
    const answer = await reply();

    expect({ answer, asked: confirmState.open, open: readTab("t1") !== undefined }).toEqual({
      answer: { ok: false, summary: "blocked 1 tab", blocked: [{ tab: "a.md", reason: "unconfirmed edits" }] },
      asked: false,
      open: true,
    });
  });

  test("a tab that changed while its pane's shell closed is blocked, and the reply says the shell closed", async () => {
    panes([terminalTab({ id: "sh", title: "build" }), file("t1", "notes/a.md")]);
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    stops.push(registerTerminalCloseSink("sh", sinking));
    exec({ kind: "close_pane", pane_id: "pane-0" });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const pane = layout.nodes["pane-0"] as LeafNode;
    const other = file("t1", "notes/a.md");
    pane.tabs = pane.tabs.map((t) => (t.id === "t1" ? other : t));
    sink.resolve(true);
    const answer = await reply();

    expect({ answer, stays: readTab("t1")?.tabLifetimeId === other.tabLifetimeId }).toEqual({
      answer: {
        ok: false,
        summary: "closed 1 tab(s); blocked 1 tab(s)",
        blocked: [{ tab: "a.md", reason: "changed during close" }],
        closed: ["build"],
      },
      stays: true,
    });
  });

  test("a tab edited while its pane's shell closed is blocked, and the reply says the shell closed", async () => {
    panes([terminalTab({ id: "sh", title: "build" }), file("t1", "notes/a.md")]);
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    stops.push(registerTerminalCloseSink("sh", sinking));
    exec({ kind: "close_pane", pane_id: "pane-0" });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    // A table cell's edit, which reaches the tab from outside its editor.
    setTabContentByPerson(readTab("t1")!, "typed meanwhile\n");
    sink.resolve(true);
    const answer = await reply();

    expect({ answer, text: readTab("t1")?.content ?? null }).toEqual({
      answer: {
        ok: false,
        summary: "closed 1 tab(s); blocked 1 tab(s)",
        blocked: [{ tab: "a.md", reason: "changed during close" }],
        closed: ["build"],
      },
      text: "typed meanwhile\n",
    });
  });

  test("while a tab's close asks, a scripted close of the page answers that a close is in progress", async () => {
    panes([file("t1", "notes/a.md", { content: "typed\n", saved: "saved\n" })], [file("t2", "notes/b.md")]);
    vi.spyOn(api, "write").mockRejectedValue(new Error("disk full"));
    const closing = closeTab("pane-0", "t1");
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    exec({ kind: "close_pane", pane_id: "pane-1" });
    const answer = await reply();
    resolveConfirm(false);
    await closing;

    expect({ answer, open: readTab("t2") !== undefined }).toEqual({
      answer: { ok: false, summary: "a close is in progress", blocked: [] },
      open: true,
    });
  });
});

describe("a forced close", () => {
  test("closes a tab whose copy storage refuses, says so, and removes no recovery copy", async () => {
    const known = workspace.info;
    workspace.info = { root: "/w", label: "w" } as never;
    stops.push(() => (workspace.info = known));
    stops.push(installRecoveryCopies(window));
    startClosePreflight();
    panes([file("t1", "notes/a.md", { content: "first\n", saved: "saved\n" })]);
    flushSync();
    const t1 = readTab("t1")!;
    storeCopyNow(t1.tabLifetimeId);
    const keys = () => Object.keys(localStorage).filter((k) => k.startsWith("chan:recovery:")).sort();
    const kept = keys();
    t1.content = "second\n";
    const realSet = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key.startsWith("chan:recovery:")) throw new DOMException("full", "QuotaExceededError");
      realSet.call(this, key, value);
    });
    exec({ kind: "close_tab", pane_id: "pane-0", tab_id: "t1", force: true });
    const answer = await reply();
    flushSync();

    expect({ kept: kept.length, answer, open: readTab("t1") !== undefined, after: keys() }).toEqual({
      kept: 1,
      answer: { ok: true, summary: "closed 1 tab; recovery copy not kept for a.md (quota)", blocked: [] },
      open: false,
      after: kept,
    });
  });
});

describe("a forced close whose target changed while it waited", () => {
  /// The registry and the controller started, as the app root starts them.
  function started(): void {
    const known = workspace.info;
    workspace.info = { root: "/w", label: "w" } as never;
    stops.push(() => (workspace.info = known));
    stops.push(installRecoveryCopies(window));
    startClosePreflight();
  }

  test("a tab typed into while the close waits on a shell stays, blocked as changed, and the shell is reported closed", async () => {
    started();
    panes([terminalTab({ id: "sh", title: "build" }), file("t1", "notes/a.md")]);
    // Model a late change delivered outside the editor despite the barrier.
    editor("t1", { send: () => {}, hold: () => true });
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    stops.push(registerTerminalCloseSink("sh", sinking));
    exec({ kind: "close_pane", pane_id: "pane-0", force: true });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const typed = setTabContentByPerson(readTab("t1")!, "typed meanwhile\n");
    sink.resolve(true);
    const answer = await reply();

    expect({ typed, answer, text: readTab("t1")?.content ?? null }).toEqual({
      typed: "applied",
      answer: {
        ok: false,
        summary: "closed 1 tab(s); blocked 1 tab(s); recovery copy not kept for a.md (input)",
        blocked: [{ tab: "a.md", reason: "changed during close" }],
        closed: ["build"],
      },
      text: "typed meanwhile\n",
    });
  });

  test("a forced close keeps a file changed before admission and freezes the pane before closing its shell", async () => {
    started();
    panes([terminalTab({ id: "sh", title: "build" }), file("t1", "notes/a.md")]);
    editor("t1", { send: () => {}, hold: () => true });
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    stops.push(registerTerminalCloseSink("sh", sinking));
    exec({ kind: "close_pane", pane_id: "pane-0", force: true });
    setTabContentByPerson(readTab("t1")!, "after receipt\n");
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const frozen = isLifetimeFrozen(readTab("t1")!.tabLifetimeId);
    sink.resolve(true);
    const answer = await reply();

    expect(frozen).toBe(true);
    expect(answer.blocked).toEqual([{ tab: "a.md", reason: "changed during close" }]);
    expect(readTab("t1")?.content).toBe("after receipt\n");
  });

  test("a forced close over unread input checks the file revision before closing the next shell", async () => {
    started();
    panes([terminalTab({ id: "sh", title: "build" }), file("t1", "notes/a.md"), terminalTab({ id: "sh2", title: "logs" })]);
    editor("t1", { send: () => {}, hold: () => true });
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    const next = vi.fn(async () => true);
    stops.push(registerTerminalCloseSink("sh", sinking), registerTerminalCloseSink("sh2", next));
    exec({ kind: "close_pane", pane_id: "pane-0", force: true });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    setTabContentByPerson(readTab("t1")!, "late edit\n");
    sink.resolve(true);
    const answer = await reply();

    expect(next).not.toHaveBeenCalled();
    expect(answer.blocked).toEqual([
      { tab: "logs", reason: "changed during close" },
      { tab: "a.md", reason: "changed during close" },
    ]);
    expect(readTab("t1")?.content).toBe("late edit\n");
  });

  test("a tab nobody touched while the close waits on a shell closes, its unread input said as a copy not kept", async () => {
    started();
    panes([terminalTab({ id: "sh", title: "build" }), file("t1", "notes/a.md")]);
    editor("t1", { send: () => {}, hold: () => true });
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    stops.push(registerTerminalCloseSink("sh", sinking));
    exec({ kind: "close_pane", pane_id: "pane-0", force: true });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    sink.resolve(true);
    const answer = await reply();

    expect({ answer, open: readTab("t1") !== undefined }).toEqual({
      answer: { ok: true, summary: "closed pane pane-0; recovery copy not kept for a.md (input)", blocked: [] },
      open: false,
    });
  });

  test("a tab opened again under its id while the close waits on a shell stays, blocked as changed", async () => {
    panes([terminalTab({ id: "sh", title: "build" }), file("t1", "notes/a.md")]);
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    stops.push(registerTerminalCloseSink("sh", sinking));
    exec({ kind: "close_pane", pane_id: "pane-0", force: true });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const pane = layout.nodes["pane-0"] as LeafNode;
    const other = file("t1", "notes/a.md");
    pane.tabs = pane.tabs.map((t) => (t.id === "t1" ? other : t));
    sink.resolve(true);
    const answer = await reply();

    expect({ answer, stays: readTab("t1")?.tabLifetimeId === other.tabLifetimeId }).toEqual({
      answer: {
        ok: false,
        summary: "closed 1 tab(s); blocked 1 tab(s)",
        blocked: [{ tab: "a.md", reason: "changed during close" }],
        closed: ["build"],
      },
      stays: true,
    });
  });

  test("a forced close over unread input holds the page while the shell closes and reports a host collision", async () => {
    const host = fakeHost();
    stops.push(() => host.remove());
    started();
    panes([terminalTab({ id: "sh", title: "build" }), file("t1", "notes/a.md")]);
    // Force waives the unread input alone. The shell close cannot be undone.
    editor("t1", { send: () => {}, hold: () => true });
    const sink = deferred<boolean>();
    const sinking = vi.fn(() => sink.promise);
    stops.push(registerTerminalCloseSink("sh", sinking));
    exec({ kind: "close_pane", pane_id: "pane-0", force: true });
    await vi.waitFor(() => expect(sinking).toHaveBeenCalled());
    const frozen = isLifetimeFrozen(readTab("t1")!.tabLifetimeId);
    host.request({ requestId: "quit-1", documentId: closeDocumentId(), action: "quit", mode: "interactive", drainMs: 2000, activeTransfer: "none" });
    await vi.waitFor(() => expect(host.reports().length).toBeGreaterThan(0));
    sink.resolve(true);
    const answer = await reply();

    expect({ answer, frozen, open: readTab("t1") !== undefined, reports: host.reports().map((r) => [r.phase, r.decision]) }).toEqual({
      answer: { ok: true, summary: "closed pane pane-0; recovery copy not kept for a.md (input)", blocked: [] },
      frozen: true,
      open: false,
      reports: [["done", "cancel"]],
    });
  });

  test("a shell started under the id of one the close ended stays, and the reply says the tab changed", async () => {
    panes([terminalTab({ id: "a", title: "sh-a", terminalSessionId: "s-a" }), terminalTab({ id: "b", title: "sh-b", terminalSessionId: "s-b" })]);
    const second = deferred<boolean>();
    const sinkB = vi.fn(() => second.promise);
    stops.push(registerTerminalCloseSink("a", async () => true));
    stops.push(registerTerminalCloseSink("b", sinkB));
    exec({ kind: "close_pane", pane_id: "pane-0", force: true });
    await vi.waitFor(() => expect(sinkB).toHaveBeenCalled());
    const pane = layout.nodes["pane-0"] as LeafNode;
    (pane.tabs[0] as { terminalSessionId?: string }).terminalSessionId = "s-new";
    second.resolve(true);
    const answer = await reply();

    expect({ answer, open: (layout.nodes["pane-0"] as LeafNode).tabs.map((t) => t.id) }).toEqual({
      answer: {
        ok: false,
        summary: "closed 2 tab(s); blocked 1 tab(s)",
        blocked: [{ tab: "sh-a", reason: "changed during close" }],
        closed: ["sh-a", "sh-b"],
      },
      open: ["a"],
    });
  });
});

describe("the drain's budget of a close the page took before it ran", () => {
  test("a close taken 1,500 ms ago stops waiting on a running save 500 ms after it starts", async () => {
    vi.useFakeTimers();
    panes([file("t1", "notes/a.md", { content: "typed\n", saved: "saved\n", savedMtimeNs: "100" })]);
    const write = deferred<Awaited<ReturnType<typeof api.write>>>();
    vi.spyOn(api, "write").mockImplementation(() => write.promise);
    const saving = saveTab(readTab("t1")!);
    let answer: Reply | null = null;
    void applyPaneExec({ kind: "close_tab", pane_id: "pane-0", tab_id: "t1" } as never, undefined, Date.now() - 1_500).then((r) => (answer = r as Reply));
    await vi.advanceTimersByTimeAsync(499);
    const early = answer;
    await vi.advanceTimersByTimeAsync(1);
    await vi.advanceTimersByTimeAsync(0);
    write.resolve({ mtime: 200, mtime_ns: "200000000000" });
    await saving;

    expect({ early, answer }).toEqual({
      early: null,
      answer: { ok: false, summary: "blocked 1 tab", blocked: [{ tab: "a.md", reason: "unsaved changes" }] },
    });
  });

  test("a close taken now waits on a running save its whole 2,000 ms", async () => {
    vi.useFakeTimers();
    panes([file("t1", "notes/a.md", { content: "typed\n", saved: "saved\n", savedMtimeNs: "100" })]);
    const write = deferred<Awaited<ReturnType<typeof api.write>>>();
    vi.spyOn(api, "write").mockImplementation(() => write.promise);
    const saving = saveTab(readTab("t1")!);
    let answer: Reply | null = null;
    void applyPaneExec({ kind: "close_tab", pane_id: "pane-0", tab_id: "t1" } as never).then((r) => (answer = r as Reply));
    await vi.advanceTimersByTimeAsync(1_999);
    const early = answer;
    await vi.advanceTimersByTimeAsync(1);
    await vi.advanceTimersByTimeAsync(0);
    write.resolve({ mtime: 200, mtime_ns: "200000000000" });
    await saving;

    expect({ early, answered: answer !== null }).toEqual({ early: null, answered: true });
  });
});
