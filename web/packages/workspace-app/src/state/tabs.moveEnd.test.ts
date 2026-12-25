// @vitest-environment jsdom
//
// The end of a move this page asked for asks again about every tab whose file a word said was gone while the move took the tab's path away, and that the move did not capture as it was sent: a classic tab's check of its file, a board's refused attach, and a live session kind's word held for the move (`ownMoveEnded`). A tab the move captured is asked again by its own entry, once. A pumped tab the move did not capture is checked as the word comes, the move still out. Through the real tab, store and sync modules, with every request answered by hand.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads: the pumped tab below needs one.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { errorFrame, hello } from "../__tests__/replicaPump";
import { installRecovery } from "../__tests__/recoveryStorage";
import { blank, goLive, installDocSockets, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { MoveResponse } from "../api/types";
import { setNotifyHandler } from "./notify.svelte";
import { fileOps } from "./store.svelte";
import { replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  checkFileAfterRefusedAttach,
  clearRecentlyClosedTabsForTest,
  forgetFileChecksForTests,
  isAtOrUnder,
  layout,
  leavesByOwnMove,
  registerLiveSessionKind,
  scheduleMissingFileCheck,
  setTabContentByPerson,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const A = "notes/a.md";
const B = "notes/b.md";
const BOARD = "notes/plan.excalidraw";

/// A live session kind that holds the server's word that a session's file went, by the session's path, while a move this page asked for takes that path away, as a board's session does: told that a move ended, it lets go of each word under the move's source and asks again (`released`).
const heldRemoved = new Set<string>();
const released: string[] = [];
registerLiveSessionKind({
  save: async () => "classic",
  release: () => {},
  ownMoveEnded: (source) => {
    for (const path of [...heldRemoved]) {
      if (!isAtOrUnder(path, source) || leavesByOwnMove(path)) continue;
      heldRemoved.delete(path);
      released.push(path);
    }
  },
  savePaused: () => false,
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: () => {},
  tookResolution: () => false,
});

/// A move the page sent, answered by hand.
type Held = { from: string; to: string; answer(response: MoveResponse): void; fail(reason: unknown): void };

let moves: Held[];
/// Every read of the files route a check asks, by path.
let checked: string[];
/// Every GET a pump's check asks, by path, answered by hand.
let gets: { path: string; answer(found: "present" | "absent" | "unknown"): void }[];
let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  // The tabs here are classic, in a page opted out of live sync, but for the pumped one.
  localStorage.setItem("chan.docsync", "0");
  workspace.info = { root: "/w", label: "w" } as never;
  moves = [];
  checked = [];
  gets = [];
  heldRemoved.clear();
  released.length = 0;
  setNotifyHandler(() => {});
  installDocSockets();
  stop = installRecovery();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "list").mockResolvedValue([]);
  vi.spyOn(api, "move").mockImplementation((from, to) => new Promise((resolve, reject) => {
    moves.push({ from, to, answer: resolve, fail: reject });
  }));
  // No file is at any path the files route reads: each was moved away.
  vi.spyOn(api, "read").mockImplementation(async (path) => {
    checked.push(path);
    throw new ApiError(404, `not found: ${path}`);
  });
  vi.spyOn(api, "probeFile").mockImplementation((path) => new Promise((resolve) => gets.push({ path, answer: resolve })));
  resetLayout([]);
});

afterEach(async () => {
  forgetFileChecksForTests();
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns(40);
  await settleLocks(10);
  flushSync();
  await turns(40);
}

/// The file browser moves `from` to `to`: the request is out once this returns. `end` answers it as renamed, `fail` as refused.
async function sendMove(from: string, to: string): Promise<{ end: () => Promise<void>; fail: () => Promise<void> }> {
  const done = fileOps.moveTo(from, to);
  await settle();
  const request = moves.at(-1);
  expect(request && [request.from, request.to], "fixture: the move is sent").toEqual([from, to]);
  const ended = async (): Promise<void> => {
    await done;
    await settle();
  };
  return {
    end: async () => {
      request!.answer({ renamed: [[from, to]], rewritten: [], conflicts: [] });
      await ended();
    },
    fail: async () => {
      request!.fail(new ApiError(409, "refused"));
      await ended();
    },
  };
}

/// Puts a tab that holds `text` at `path` into the layout, as one opened and read before.
function place(id: string, path: string, text = "hello\n"): void {
  const tab = fileTab({ id, path, content: text, saved: text, savedMtimeNs: "1000000000", mode: "source" });
  const pane = Object.values(layout.nodes).find((n): n is LeafNode => n.kind === "leaf");
  if (pane === undefined) resetLayout([tab]);
  else pane.tabs.push(tab);
}

/// A classic tab at `path` holding text the person typed, whose file a watcher's removal has the page check.
async function typedAndRemoved(id: string, path: string): Promise<void> {
  place(id, path);
  expect(setTabContentByPerson(readTab(id)!, "typed\n")).toBe("applied");
  scheduleMissingFileCheck(id, path);
  await vi.advanceTimersByTimeAsync(500);
  await settle();
}

const missing = (id: string): boolean => readTab(id)?.fileMissing !== null;

describe("the end of a move this page asked for", () => {
  test("asks again about a classic tab opened at the path after the send, whose check found no file while the move took the path away, and the tab reads missing", async () => {
    const move = await sendMove(A, B);
    await typedAndRemoved("later", A);
    const during = { checked: [...checked], missing: missing("later") };
    await move.end();

    expect({ during, checked, missing: missing("later"), text: readTab("later")?.content }).toEqual({
      during: { checked: [A], missing: false },
      checked: [A, A],
      missing: true,
      text: "typed\n",
    });
  });

  test("asks again about a board opened at the path after the send, whose refused attach was put off while the move took the path away, and the board reads missing", async () => {
    const move = await sendMove("notes", "archive");
    place("board", BOARD, "{}");
    checkFileAfterRefusedAttach("board", BOARD);
    await settle();
    const during = { checked: [...checked], missing: missing("board") };
    await move.end();

    expect({ during, checked, missing: missing("board") }).toEqual({
      during: { checked: [], missing: false },
      checked: [BOARD],
      missing: true,
    });
  });

  test("lets a board opened under the source after the send ask again about the removal its session held for the move (control)", async () => {
    const move = await sendMove("notes", "archive");
    place("board", BOARD, "{}");
    heldRemoved.add(BOARD);
    const during = [...released];
    await move.end();

    expect({ during, released }).toEqual({ during: [], released: [BOARD] });
  });

  test("asks again, once, about a tab the move captured whose check was put off, through the move's own entry (control)", async () => {
    place("held", A);
    expect(setTabContentByPerson(readTab("held")!, "typed\n")).toBe("applied");
    const move = await sendMove(A, B);
    scheduleMissingFileCheck("held", A);
    await vi.advanceTimersByTimeAsync(500);
    await settle();
    const during = { checked: [...checked], missing: missing("held") };
    await move.fail();

    expect({ during, checked, missing: missing("held") }).toEqual({
      during: { checked: [A], missing: false },
      checked: [A, A],
      missing: true,
    });
  });

  test("leaves a pumped tab opened at the path after the send to check its file as the word comes, the move still out (control)", async () => {
    const move = await sendMove(A, B);
    localStorage.removeItem("chan.docsync");
    resetLayout([blank("pumped", A)]);
    await load("pumped", "hello\n");
    await settle();
    goLive();
    await settle();
    lastDocSocket().deliver({ type: "removed" });
    await settle();
    const asked = gets.map((g) => g.path);
    gets.at(-1)?.answer("absent");
    await settle();
    lastDocSocket().deliver(hello(), errorFrame("attach-failed"));
    await settle();
    const during = replicaReadingOf(readTab("pumped")!)?.missing;
    await move.end();

    expect({ asked, during }).toEqual({ asked: [A], during: true });
  });
});
