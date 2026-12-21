// @vitest-environment jsdom
//
// The entry points the close barrier refuses. While a close holds the barrier
// over what an entry point touches (a lifetime whose text it would change, a
// pane whose tabs it would change), the entry point does nothing: the layout,
// the tabs' text and the dialogs stay as they were and no request goes out.
// It acts as before on what the barrier does not cover, and for the close's
// own steps, which name the close's op. A barrier over the whole page refuses
// each of them.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { api, sessionWindowId } from "../api/client";
import type { FileResponse } from "../api/types";
import { closeBarrierOp, lowerCloseBarrier, raiseCloseBarrier, type BarrierScope } from "./closeBarrier.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { applyPaneExec, fbActiveInstanceId, onWatchEvent, revealPathInBrowser, ui } from "./store.svelte";
import {
  adoptCrossWindowTab,
  broadcastTerminalInput,
  cancelPaneMode,
  chooseFirstAttachForTab,
  clearRecentlyClosedTabsForTest,
  closePane,
  closeTab,
  closeTabsInPane,
  commitPaneMode,
  conflictDialog,
  detachTabToPaneEdge,
  dismissConflict,
  enterPaneMode,
  forceReloadFromDisk,
  layout,
  moveActiveTabToSide,
  moveDivider,
  moveTab,
  openBrowserInPane,
  openDashboardInPane,
  openExtensionInPane,
  openGraphInPane,
  openInPane,
  openMovedTerminalInPane,
  openTerminalInPane,
  overwriteConflictedTab,
  overwriteDiskConflict,
  paneMode,
  paneModeSplit,
  paneTabs,
  reattachTerminalInPane,
  reconcileLayout,
  registerLiveSessionKind,
  registerPendingEditFlush,
  registerTerminalInputSink,
  reloadChangedOnDisk,
  reloadConflictedTab,
  reloadTabFromDisk,
  reopenClosedTab,
  reorderTab,
  saveTab,
  setTerminalBroadcastEnabled,
  setTerminalBroadcastTarget,
  showFirstAttachConflict,
  splitPane,
  stripTabTrailingWhitespace,
  type FileTab,
  type LeafNode,
  type SplitNode,
  type TerminalTab,
} from "./tabs.svelte";
import { fileTab, readTab, resetLayout, terminalTab } from "../__tests__/tabs";

/// The first-attach answers the live session kind is asked for, by tab.
const firstAttachAnswers: string[] = [];
registerLiveSessionKind({
  save: async () => "classic",
  release: () => {},
  savePaused: () => false,
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: () => {},
  tookResolution: () => false,
  firstAttachChoice: (tabId, action) => {
    firstAttachAnswers.push(`${tabId}:${action}`);
    return true;
  },
});

const PANE_A = "pane-a";
const PANE_B = "pane-b";
const PANE_C = "pane-c";
const OP = "op-close";

const disk = (path: string): FileResponse => ({
  path,
  content: "from disk",
  mtime: 2,
  mtime_ns: "2000000000",
  authority_version: 1,
  disk_conflicted: false,
  writable: true,
} as FileResponse);

let readStream: ReturnType<typeof vi.spyOn>;
let write: ReturnType<typeof vi.spyOn>;

/// Three panes side by side: A holds tab A and its sibling, B holds tab B,
/// C holds tab C. No entry point below touches C. Every tab is clean unless
/// `over` says otherwise.
function threePanes(over: Partial<Record<"a" | "sibling", Partial<FileTab>>> = {}): void {
  const tab = (id: string, path: string, partial: Partial<FileTab> = {}) =>
    fileTab({ id, path, mode: "source", content: "hello", saved: "hello", savedMtimeNs: "1000000000", ...partial });
  const leaf = (id: string, tabs: FileTab[]): LeafNode => ({ kind: "leaf", id, tabs, activeTabId: tabs[0]!.id });
  layout.nodes = {
    [PANE_A]: leaf(PANE_A, [tab("tab-a", "notes/a.md", over.a), tab("tab-sibling", "notes/sibling.md", over.sibling)]),
    [PANE_B]: leaf(PANE_B, [tab("tab-b", "notes/b.md")]),
    [PANE_C]: leaf(PANE_C, [tab("tab-c", "notes/c.md")]),
    inner: { kind: "split", id: "inner", direction: "row", a: PANE_B, b: PANE_C, ratio: 0.5 },
    root: { kind: "split", id: "root", direction: "row", a: PANE_A, b: "inner", ratio: 0.33 },
  };
  layout.rootId = "root";
  layout.activePaneId = PANE_A;
}

const lifetime = (id: string) => readTab(id)!.tabLifetimeId;
const paneTabIds = (pane: string) => (layout.nodes[pane] as LeafNode | undefined)?.tabs.map((t) => t.id) ?? [];
const leafCount = () => Object.values(layout.nodes).filter((n) => n.kind === "leaf").length;
const targets = (lifetimes: string[], panes: string[] = []): BarrierScope => ({
  kind: "targets",
  lifetimes: new Set(lifetimes),
  panes: new Set(panes),
});
/// A close of the tab in pane C, which no entry point below touches.
const outside = () => targets([lifetime("tab-c")], [PANE_C]);

/// What a refused entry point must leave as it was: every pane's tabs in
/// order with its active tab, every file tab's text, the dialogs, and the
/// first-attach answers.
function snapshot(): string {
  const panes = Object.values(layout.nodes)
    .filter((n): n is LeafNode => n.kind === "leaf")
    .map((n) => ({ id: n.id, active: n.activeTabId, tabs: n.tabs.map((t) => (t.kind === "file" ? `${t.id}=${t.content}` : t.id)) }))
    .sort((x, y) => (x.id < y.id ? -1 : 1));
  return JSON.stringify({ panes, conflict: conflictDialog.open, confirm: confirmState.open, answers: firstAttachAnswers });
}

/// One entry point: what it is set up with, the barrier that covers what it
/// touches, its call (as a step of `byOp` when given), what it answers when
/// it does nothing, and whether it acted.
type EntryPoint = {
  name: string;
  setup?: () => void | Promise<void>;
  covering: () => BarrierScope;
  call: (byOp?: string) => unknown;
  nothing: unknown;
  acted: () => boolean;
  /// A close of tabs or panes the person or the CLI starts, which takes the
  /// page's one close slot of its own: it starts none while another close
  /// holds the page, whatever that close covers.
  ownClose?: true;
};

/// What `applyPaneExec` answers the CLI for an op it did not run.
const notRun = expect.objectContaining({ ok: false });

const startLeaves = 3;

/// Whether pane A holds a tab of `kind` on its shown side.
const paneAHolds = (kind: string) => (layout.nodes[PANE_A] as LeafNode).tabs.some((t) => t.kind === kind);

const entryPoints: EntryPoint[] = [
  {
    name: "stripTabTrailingWhitespace",
    nothing: "refused",
    setup: () => threePanes({ a: { content: "trailing  \n" } }),
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => stripTabTrailingWhitespace(readTab("tab-a")!, byOp),
    acted: () => readTab("tab-a")!.content === "trailing\n",
  },
  {
    name: "reloadTabFromDisk",
    nothing: undefined,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => reloadTabFromDisk("tab-a", byOp),
    acted: () => readStream.mock.calls.length > 0,
  },
  {
    name: "reloadChangedOnDisk",
    nothing: undefined,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => reloadChangedOnDisk("tab-a", byOp),
    acted: () => readStream.mock.calls.length > 0,
  },
  {
    name: "reloadChangedOnDisk over unsaved text",
    nothing: undefined,
    setup: () => threePanes({ a: { content: "edited" } }),
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => {
      // It asks before it replaces unsaved text, and nobody answers.
      void reloadChangedOnDisk("tab-a", byOp);
    },
    acted: () => confirmState.open,
  },
  {
    name: "forceReloadFromDisk",
    nothing: undefined,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => forceReloadFromDisk("tab-a", byOp),
    acted: () => readStream.mock.calls.length > 0,
  },
  {
    name: "reloadConflictedTab",
    nothing: undefined,
    setup: () => {
      threePanes();
      showFirstAttachConflict(readTab("tab-a")!);
    },
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => reloadConflictedTab(byOp),
    acted: () => !conflictDialog.open && firstAttachAnswers.includes("tab-a:reload"),
  },
  {
    name: "overwriteConflictedTab",
    nothing: undefined,
    setup: () => {
      threePanes();
      showFirstAttachConflict(readTab("tab-a")!);
    },
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => overwriteConflictedTab(byOp),
    acted: () => !conflictDialog.open && firstAttachAnswers.includes("tab-a:overwrite"),
  },
  {
    name: "overwriteDiskConflict",
    nothing: undefined,
    setup: () => threePanes({ a: { diskConflicted: true } }),
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => {
      // It waits on the person's answer to its question, which nobody gives.
      void overwriteDiskConflict("tab-a", byOp);
    },
    acted: () => confirmState.open,
  },
  {
    name: "chooseFirstAttachForTab",
    nothing: undefined,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => chooseFirstAttachForTab("tab-a", "reload", byOp),
    acted: () => firstAttachAnswers.includes("tab-a:reload"),
  },
  {
    name: "saveTab",
    nothing: undefined,
    setup: () => threePanes({ a: { content: "edited" } }),
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => saveTab(readTab("tab-a")!, byOp),
    acted: () => write.mock.calls.length > 0,
  },
  {
    name: "closeTab",
    ownClose: true,
    nothing: undefined,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => closeTab(PANE_A, "tab-a", { byOp }),
    acted: () => readTab("tab-a") === undefined,
  },
  {
    name: "closeTabsInPane",
    ownClose: true,
    nothing: false,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => closeTabsInPane(PANE_A, { byOp }),
    acted: () => readTab("tab-a") === undefined,
  },
  {
    name: "closePane",
    ownClose: true,
    nothing: false,
    covering: () => targets([lifetime("tab-sibling")]),
    call: (byOp) => closePane(PANE_A, { byOp }),
    acted: () => readTab("tab-a") === undefined,
  },
  {
    name: "closeTab forced",
    nothing: undefined,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => closeTab(PANE_A, "tab-a", { force: true, byOp }),
    acted: () => readTab("tab-a") === undefined,
  },
  {
    name: "closeTabsInPane forced",
    nothing: false,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => closeTabsInPane(PANE_A, { force: true, byOp }),
    acted: () => readTab("tab-a") === undefined,
  },
  {
    name: "closePane forced",
    nothing: false,
    covering: () => targets([lifetime("tab-sibling")]),
    call: (byOp) => closePane(PANE_A, { force: true, byOp }),
    acted: () => readTab("tab-a") === undefined,
  },
  {
    name: "reorderTab",
    nothing: undefined,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => reorderTab(PANE_A, "tab-a", 1, undefined, byOp),
    acted: () => paneTabIds(PANE_A).join(",") === "tab-sibling,tab-a",
  },
  {
    name: "moveTab",
    nothing: undefined,
    covering: () => targets([], [PANE_B]),
    call: (byOp) => moveTab(PANE_A, "tab-a", PANE_B, undefined, { byOp }),
    acted: () => paneTabIds(PANE_B).includes("tab-a"),
  },
  {
    name: "moveTab within its pane",
    nothing: undefined,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => moveTab(PANE_A, "tab-a", PANE_A, 1, { byOp }),
    acted: () => paneTabIds(PANE_A).join(",") === "tab-sibling,tab-a",
  },
  {
    name: "splitPane",
    nothing: null,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => splitPane(PANE_A, "row", "after", true, byOp),
    acted: () => leafCount() === startLeaves + 1,
  },
  {
    name: "openInPane",
    nothing: undefined,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => openInPane(PANE_A, "notes/opened.md", { byOp }),
    acted: () => (layout.nodes[PANE_A] as LeafNode).tabs.some((t) => t.kind === "file" && t.path === "notes/opened.md"),
  },
  {
    name: "openTerminalInPane",
    nothing: null,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => openTerminalInPane(PANE_A, { byOp }),
    acted: () => (layout.nodes[PANE_A] as LeafNode).tabs.some((t) => t.kind === "terminal"),
  },
  {
    name: "reopenClosedTab",
    nothing: false,
    setup: async () => {
      threePanes();
      await closeTab(PANE_A, "tab-sibling");
    },
    covering: () => targets([], [PANE_A]),
    call: (byOp) => reopenClosedTab(byOp),
    acted: () => (layout.nodes[PANE_A] as LeafNode).tabs.some((t) => t.kind === "file" && t.path === "notes/sibling.md"),
  },
  {
    name: "moveActiveTabToSide",
    nothing: false,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => moveActiveTabToSide("b", byOp),
    acted: () => paneTabs(layout.nodes[PANE_A] as LeafNode, "b").some((t) => t.id === "tab-a"),
  },
  {
    name: "detachTabToPaneEdge",
    nothing: undefined,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => detachTabToPaneEdge(PANE_A, "tab-a", PANE_B, "right", byOp),
    acted: () => leafCount() === startLeaves + 1,
  },
  {
    name: "openMovedTerminalInPane",
    nothing: null,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => openMovedTerminalInPane(PANE_A, { title: "Moved" }, byOp),
    acted: () => paneAHolds("terminal"),
  },
  {
    name: "reattachTerminalInPane",
    nothing: null,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => reattachTerminalInPane(PANE_A, { terminalSessionId: "sess-moved", title: "Moved" }, byOp),
    acted: () => paneAHolds("terminal"),
  },
  {
    name: "applyPaneExec split",
    nothing: notRun,
    covering: () => targets([], [PANE_A]),
    call: (byOp) => applyPaneExec({ kind: "split", pane_id: PANE_A, dir: "right" }, byOp),
    acted: () => leafCount() === startLeaves + 1,
  },
  {
    name: "applyPaneExec close_tab",
    ownClose: true,
    nothing: notRun,
    covering: () => targets([lifetime("tab-a")]),
    call: (byOp) => applyPaneExec({ kind: "close_tab", pane_id: PANE_A, tab_id: "tab-a", force: true }, byOp),
    acted: () => readTab("tab-a") === undefined,
  },
  {
    name: "applyPaneExec close_pane",
    ownClose: true,
    nothing: notRun,
    covering: () => targets([lifetime("tab-sibling")]),
    call: (byOp) => applyPaneExec({ kind: "close_pane", pane_id: PANE_A, force: true }, byOp),
    acted: () => readTab("tab-a") === undefined,
  },
  {
    name: "applyPaneExec swap",
    nothing: notRun,
    covering: () => targets([], [PANE_B]),
    call: (byOp) => applyPaneExec({ kind: "swap", pane_id: PANE_A, other_pane_id: PANE_B }, byOp),
    acted: () => paneTabIds(PANE_A).includes("tab-b"),
  },
];

beforeEach(() => {
  localStorage.setItem("chan.docsync", "0");
  firstAttachAnswers.length = 0;
  readStream = vi.spyOn(api, "readStream").mockImplementation(async (path) => disk(path));
  write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
  threePanes();
});

afterEach(async () => {
  const op = closeBarrierOp();
  if (op !== null) lowerCloseBarrier(op);
  if (confirmState.open) resolveConfirm(false);
  dismissConflict();
  await new Promise((resolve) => setTimeout(resolve, 0));
  clearRecentlyClosedTabsForTest();
  resetLayout();
  localStorage.clear();
  vi.restoreAllMocks();
});

const turn = () => new Promise((resolve) => setTimeout(resolve, 0));

/// Runs the entry point's setup, raises `scope` for the close, calls the
/// entry point, and answers whether it acted, whether the state is as it was
/// before the call, how many requests went out, and what it answered.
async function run(entry: EntryPoint, scope: () => BarrierScope, byOp?: string) {
  await entry.setup?.();
  readStream.mockClear();
  write.mockClear();
  raiseCloseBarrier(OP, scope());
  const before = snapshot();
  const answered = await entry.call(byOp);
  await turn();
  return {
    acted: entry.acted(),
    unchanged: snapshot() === before,
    requests: readStream.mock.calls.length + write.mock.calls.length,
    answered,
  };
}

describe.each(entryPoints)("$name", (entry) => {
  test("does nothing while a close holds the barrier over what it touches", async () => {
    expect(await run(entry, entry.covering)).toEqual({ acted: false, unchanged: true, requests: 0, answered: entry.nothing });
  });

  test("does nothing while a close holds the barrier over the whole page", async () => {
    expect(await run(entry, () => ({ kind: "page" }))).toEqual({ acted: false, unchanged: true, requests: 0, answered: entry.nothing });
  });

  test.runIf(entry.ownClose !== true)("acts while a close holds the barrier over a tab and a pane it does not touch", async () => {
    expect((await run(entry, outside)).acted).toBe(true);
  });

  test.runIf(entry.ownClose === true)("starts no close of its own while another close holds the barrier, even over a tab and a pane it does not touch", async () => {
    expect(await run(entry, outside)).toEqual({ acted: false, unchanged: true, requests: 0, answered: entry.nothing });
  });

  test("acts as a step of the close that holds the barrier over what it touches", async () => {
    expect((await run(entry, entry.covering, OP)).acted).toBe(true);
  });
});

describe("a cs pane exec", () => {
  /// Sends `op` as the CLI's `pane_exec` and answers the reply it gets.
  async function exec(op: Record<string, unknown>): Promise<Record<string, unknown>> {
    const reply = vi.spyOn(api, "windowReply").mockResolvedValue(undefined);
    onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "pane_exec", request_id: "request", op });
    for (let i = 0; i < 20 && reply.mock.calls.length === 0; i++) await turn();
    return reply.mock.calls[0]![0].payload as Record<string, unknown>;
  }

  test("answers not ok and splits nothing while a close holds the barrier over its pane", async () => {
    raiseCloseBarrier(OP, targets([], [PANE_A]));
    const answer = await exec({ kind: "split", pane_id: PANE_A, dir: "right" });

    expect({ ok: answer.ok, leaves: leafCount() }).toEqual({ ok: false, leaves: startLeaves });
  });

  test("answers not ok and closes nothing while a close holds the barrier over the tab it closes", async () => {
    raiseCloseBarrier(OP, targets([lifetime("tab-a")]));
    const answer = await exec({ kind: "close_tab", pane_id: PANE_A, tab_id: "tab-a", force: true });

    expect({ ok: answer.ok, open: readTab("tab-a") !== undefined }).toEqual({ ok: false, open: true });
  });

  test("answers not ok and closes nothing while a close holds the barrier over a tab of the pane it closes", async () => {
    raiseCloseBarrier(OP, targets([lifetime("tab-sibling")]));
    const answer = await exec({ kind: "close_pane", pane_id: PANE_A, force: true });

    expect({ ok: answer.ok, open: readTab("tab-a") !== undefined }).toEqual({ ok: false, open: true });
  });

  test("of every pane does nothing while a close holds the barrier over any one tab", async () => {
    raiseCloseBarrier(OP, outside());
    const answer = await exec({ kind: "close_all", force: true });

    expect({ ok: answer.ok, open: ["tab-a", "tab-b", "tab-c"].map((id) => readTab(id) !== undefined) }).toEqual({
      ok: false,
      open: [true, true, true],
    });
  });

  test.each([
    ["a tab it closes", { kind: "close_tab", pane_id: PANE_A, tab_id: "tab-a" }, () => targets([lifetime("tab-a")])],
    ["a tab of the pane it closes", { kind: "close_pane", pane_id: PANE_A }, () => targets([lifetime("tab-sibling")])],
    ["any one tab, for a close of every pane", { kind: "close_all" }, outside],
  ] as const)("unforced, reads no editor's input and says nothing while a close holds the barrier over %s", async (_name, op, covering) => {
    raiseCloseBarrier(OP, covering());
    ui.status = null;
    const holds: string[] = [];
    const stop = registerPendingEditFlush("tab-a", { send: () => {}, hold: () => (holds.push("tab-a"), false) });
    const answer = await exec({ ...op });
    stop();

    expect({ ok: answer.ok, holds, status: ui.status }).toEqual({ ok: false, holds: [], status: null });
  });
});

describe("a close of a tab whose close is still running", () => {
  test("returns quietly, also once the tab's pane has left the layout", async () => {
    threePanes({ a: { content: "edited" } });
    let saved!: (answer: { mtime: number; mtime_ns: string }) => void;
    write.mockImplementation(() => new Promise((resolve) => (saved = resolve)));
    let firstDone = false;
    const first = closeTab(PANE_A, "tab-a").then(() => {
      firstDone = true;
    });
    await turn();
    const running = !firstDone && write.mock.calls.length === 1;
    const inner = layout.nodes.inner!;
    layout.nodes = { [PANE_B]: layout.nodes[PANE_B]!, [PANE_C]: layout.nodes[PANE_C]!, inner };
    layout.rootId = "inner";
    layout.activePaneId = PANE_B;
    const second = await closeTab(PANE_A, "tab-a").then(
      () => "returned",
      (e: unknown) => `threw: ${String(e)}`,
    );
    saved({ mtime: 2, mtime_ns: "2000000000" });
    await first.catch(() => {});

    expect({ running, second }).toEqual({ running: true, second: "returned" });
  });
});

describe("a tab's close the person starts while another close holds the barrier", () => {
  test("starts nothing, even for a tab outside that close: no save of its own runs and the tab stays as it was", async () => {
    threePanes({ a: { content: "edited" } });
    raiseCloseBarrier(OP, outside());
    const closing = closeTab(PANE_A, "tab-a").catch((e: unknown) => e);
    for (let i = 0; i < 10; i++) await turn();
    const seen = { writes: write.mock.calls.length, saved: readTab("tab-a")?.saved, asked: confirmState.open };
    if (confirmState.open) resolveConfirm(false);
    lowerCloseBarrier(OP);
    await closing;

    expect(seen).toEqual({ writes: 0, saved: "hello", asked: false });
  });
});

// The barrier refuses the page's own changes. A peer's layout and a
// terminal's input are not the page's changes of what a close captured: a tab
// a peer's layout removes is drift the close finds when it compares, and
// terminal input changes no tab's text.
describe("while a close holds the barrier over the whole page", () => {
  test("a peer's layout still applies, and a clean tab the peer closed goes", () => {
    resetLayout([fileTab({ id: "tab-gone", path: "notes/gone.md" }), fileTab({ id: "tab-kept", path: "notes/kept.md" })]);
    raiseCloseBarrier(OP, { kind: "page" });
    const result = reconcileLayout({ k: "l", t: [{ p: "notes/kept.md", a: 1 }] });

    expect({ result, tabs: paneTabIds("pane-test") }).toEqual({ result: "applied", tabs: ["tab-kept"] });
  });

  test("a divider still moves", () => {
    raiseCloseBarrier(OP, { kind: "page" });
    moveDivider(layout.nodes.root as SplitNode, 0.6);

    expect((layout.nodes.root as SplitNode).ratio).toBe(0.6);
  });

  test("a terminal's input still reaches the terminals it broadcasts to", () => {
    resetLayout([terminalTab({ id: "term-a" }), terminalTab({ id: "term-b" })]);
    const term = (id: string) => (layout.nodes["pane-test"] as LeafNode).tabs.find((t) => t.id === id) as TerminalTab;
    const received: string[] = [];
    const unregister = registerTerminalInputSink("term-b", (data) => received.push(data));
    try {
      setTerminalBroadcastEnabled(term("term-a"), true);
      setTerminalBroadcastTarget(term("term-a"), "term-b", true);
      raiseCloseBarrier(OP, { kind: "page" });
      broadcastTerminalInput(term("term-a"), "ls\r");
    } finally {
      unregister();
    }

    expect(received).toEqual(["ls\r"]);
  });
});

// A new graph, file browser, dashboard or extension holds no document,
// drawing or terminal a close captured, so opening one goes on under the
// barrier.
describe("a new surface that holds no document or terminal", () => {
  test.each([
    ["a graph", () => openGraphInPane(PANE_A), "graph"],
    ["a file browser", () => openBrowserInPane(PANE_A), "browser"],
    ["a dashboard", () => openDashboardInPane(PANE_A), "dashboard"],
    ["an extension", () => openExtensionInPane(PANE_A, "echo", "Echo"), "extension"],
    ["a graph from another window", () => adoptCrossWindowTab(PANE_A, { k: "g" }), "graph"],
  ] as const)("%s still opens under a page barrier", (_what, open, kind) => {
    raiseCloseBarrier(OP, { kind: "page" });
    open();

    expect(paneAHolds(kind)).toBe(true);
  });

  test("a reveal in a new file browser still opens and reveals under a page barrier", () => {
    raiseCloseBarrier(OP, { kind: "page" });
    const tab = revealPathInBrowser("notes/a.md");

    expect({ shown: paneAHolds("browser"), revealedIn: fbActiveInstanceId() }).toEqual({ shown: true, revealedIn: `fb-tab-${tab.id}` });
  });

  test("a cs dashboard command still opens a dashboard under a page barrier", () => {
    raiseCloseBarrier(OP, { kind: "page" });
    onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "open_dashboard" });

    expect({ opened: paneAHolds("dashboard"), status: ui.status }).toEqual({ opened: true, status: "opened dashboard" });
  });
});

describe("a Hybrid Nav commit", () => {
  /// Enters Hybrid Nav on pane A, the active pane, and stages a split of it.
  function stageSplitOfPaneA(): string {
    enterPaneMode();
    paneModeSplit("row");
    return JSON.stringify(paneMode.draft);
  }

  afterEach(() => {
    cancelPaneMode();
  });

  test.each([
    ["the whole page", (): BarrierScope => ({ kind: "page" })],
    ["the pane it splits", () => targets([], [PANE_A])],
    ["a tab of the pane it splits", () => targets([lifetime("tab-sibling")])],
  ])("is refused while a close holds the barrier over %s: the mode stays up with its staged layout", (_what, scope) => {
    const staged = stageSplitOfPaneA();
    raiseCloseBarrier(OP, scope());
    const before = snapshot();
    commitPaneMode();

    expect({
      active: paneMode.active,
      stale: paneMode.stale,
      staged: JSON.stringify(paneMode.draft) === staged,
      layoutUnchanged: snapshot() === before,
      leaves: leafCount(),
    }).toEqual({ active: true, stale: false, staged: true, layoutUnchanged: true, leaves: startLeaves });
  });

  test("seals while a close holds the barrier over a pane and a tab it does not change", () => {
    stageSplitOfPaneA();
    raiseCloseBarrier(OP, outside());
    commitPaneMode();

    expect({ active: paneMode.active, leaves: leafCount() }).toEqual({ active: false, leaves: startLeaves + 1 });
  });

  test("refused, is still ended by Escape, with the layout as it was", () => {
    stageSplitOfPaneA();
    raiseCloseBarrier(OP, targets([], [PANE_A]));
    const before = snapshot();
    commitPaneMode();
    cancelPaneMode();

    expect({ active: paneMode.active, layoutUnchanged: snapshot() === before, leaves: leafCount() }).toEqual({
      active: false,
      layoutUnchanged: true,
      leaves: startLeaves,
    });
  });
});

describe("a reopen the close barrier refused", () => {
  test("leaves the closed tab to reopen once the close lets the barrier go", async () => {
    await closeTab(PANE_A, "tab-sibling");
    raiseCloseBarrier(OP, targets([], [PANE_A]));
    const refused = reopenClosedTab();
    lowerCloseBarrier(OP);

    expect({ refused, reopened: reopenClosedTab(), back: paneTabIds(PANE_A).length }).toEqual({
      refused: false,
      reopened: true,
      back: 2,
    });
  });
});
