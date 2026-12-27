// @vitest-environment jsdom
//
// A drawing's claim across the sessions of one life of its tab: an appState key this window picked passes from a session that is torn down to the next session of the same life, however long the tab goes without one, and never to another life of the tab, which a reopen starts under the closed tab's id. On fake time.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  bindFakeCanvas,
  boardTab,
  echoedSnapshot,
  installSceneSockets,
  lastSceneSocket,
  removeSceneSockets,
} from "../__tests__/sceneSockets";
import { readTab, resetLayout } from "../__tests__/tabs";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  sceneBoardBack,
  sceneBoardLeft,
} from "./sceneSync.svelte";
import { closeTab, isDocUnflushed, reopenClosedTab, type FileTab } from "./tabs.svelte";

const PANE = "pane-board-record";
const MINE = { viewBackgroundColor: "#111111" };
const PEERS = { viewBackgroundColor: "#222222", gridModeEnabled: true };

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.scenesync", "1");
  installSceneSockets();
});

afterEach(() => {
  resetSceneSyncForTests();
  removeSceneSockets();
  resetLayout([]);
  vi.restoreAllMocks();
  vi.useRealTimers();
  localStorage.clear();
});

/// A board tab in the layout, as the layout holds it.
function installBoard(): FileTab {
  const tab = boardTab();
  resetLayout([tab], { id: PANE });
  return readTab(tab.id)!;
}

/// A board attached at its first snapshot, then its socket lost with an appState key picked while it was down: the key is this window's claim.
function claimWhileDown(tab: FileTab): void {
  const session = acquireSceneSession(tab)!;
  const board = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock));
  sock.closeFromServer(1006);
  board.pendingAppState = MINE;
  board.flushPendingLocal();
}

/// The next session `tab` takes, a board bound to it, and that socket's first snapshot holding a peer's appState: what the board was handed and what went out.
function nextSession(tab: FileTab): { handed: unknown; pushed: Record<string, unknown>[] } {
  const session = acquireSceneSession(tab)!;
  const board = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [], { appState: PEERS }));
  return { handed: board.snapshots.at(-1)?.appState, pushed: sock.frames("push") };
}

describe("a drawing's claims across its tab's life", () => {
  test("an appState key picked before the board left for Source is offered by the session its return takes well past the release's linger", () => {
    const tab = installBoard();
    claimWhileDown(tab);
    sceneBoardLeft(tab);
    tab.mode = "source";
    releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
    vi.advanceTimersByTime(5_000);
    tab.mode = "canvas";
    sceneBoardBack(tab);

    expect(nextSession(tab)).toEqual({
      handed: { ...PEERS, ...MINE },
      pushed: [{ type: "push", elements: [], appState: { ...PEERS, ...MINE } }],
    });
  });

  test("a tab closed and reopened under the same id inside the release's linger takes none of the closed life's claim", async () => {
    const tab = installBoard();
    const life = tab.tabLifetimeId;
    claimWhileDown(tab);
    await closeTab(PANE, tab.id, { force: true });
    const reopenedNow = reopenClosedTab();
    const reopened = readTab(tab.id)!;
    const next = nextSession(reopened);

    expect({ reopenedNow, newLife: reopened.tabLifetimeId !== life, ...next, unflushed: isDocUnflushed(reopened.id) }).toEqual({
      reopenedNow: true,
      newLife: true,
      handed: PEERS,
      pushed: [],
      unflushed: false,
    });
  });

  test("a tab closed and reopened under the same id past the release's linger takes none of the closed life's claim (control)", async () => {
    const tab = installBoard();
    claimWhileDown(tab);
    await closeTab(PANE, tab.id, { force: true });
    vi.advanceTimersByTime(300);
    const reopenedNow = reopenClosedTab();
    const reopened = readTab(tab.id)!;
    const next = nextSession(reopened);

    expect({ reopenedNow, ...next, unflushed: isDocUnflushed(reopened.id) }).toEqual({
      reopenedNow: true,
      handed: PEERS,
      pushed: [],
      unflushed: false,
    });
  });
});
