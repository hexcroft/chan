// @vitest-environment jsdom
//
// A classic write of a drawing's text that a degraded board let through goes out only if no hold of the board's life began while the request waited to be sent: a follow of a move of the board's file, or a stop of the board, that comes between the save's admission and the moment the request is handed to fetch (here, while a desktop window's gateway token is read) leaves the request unsent, and the tab's save line says why. Through the real files client, with fetch answered by hand.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { setFetchImpl, setGatewayCsrfTokenReader } from "../api/transport";
import {
  bindFakeCanvas,
  boardTab,
  installSceneSockets,
  lastSceneSocket,
  removeSceneSockets,
  sceneElement,
  type FakeSceneSocket,
} from "../__tests__/sceneSockets";
import { readTab, resetLayout } from "../__tests__/tabs";
import { acquireSceneSession, resetSceneSyncForTests, SCENE_SNAPSHOT_TIMEOUT_MS } from "./sceneSync.svelte";
import { saveTab, type FileTab } from "./tabs.svelte";

const PANE = "pane-board-hold";
const A = "boards/a.excalidraw";
const B = "moved/a.excalidraw";

/// The tab's text with a stroke of the person's that the board mirrored into it.
const DRAWN = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [sceneElement("stroke", 2)], appState: {}, files: {} });

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.scenesync", "1");
  installSceneSockets();
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  resetSceneSyncForTests();
  removeSceneSockets();
  setGatewayCsrfTokenReader(null);
  setFetchImpl(null);
  resetLayout([]);
  vi.restoreAllMocks();
  vi.useRealTimers();
  localStorage.clear();
});

/// What a dial asked for: the path and the opt-in.
const dialOf = (sock: FakeSceneSocket) => ({
  path: sock.query().get("path"),
  move: sock.query().get("move"),
  minted: sock.query().get("client") !== null,
});

/// Each PUT the files client hands to fetch, answered as written: the path it went to.
function puts(): string[] {
  const sent: string[] = [];
  setFetchImpl(async (input, init) => {
    if (init?.method !== "PUT") return new Response("{}", { status: 200 });
    const url = new URL(input, "http://page.test");
    sent.push(decodeURIComponent(url.pathname.slice(url.pathname.indexOf("/api/fs/") + "/api/fs/".length)));
    return new Response(JSON.stringify({ mtime: 2, mtime_ns: "2000000000" }), { status: 200 });
  });
  return sent;
}

/// A desktop window's gateway token, read only once `release` is called: until then every request that changes something waits to be sent.
function holdGatewayToken(): { release(): void; asked(): number } {
  let release: (token: string) => void = () => {};
  const read = vi.fn(() => new Promise<string | null>((resolve) => (release = resolve)));
  setGatewayCsrfTokenReader(read);
  return { release: () => release("gateway-token"), asked: () => read.mock.calls.length };
}

/// A board at A whose socket said hello and no snapshot within the bound: its session degrades with the socket open, and the board holds a drawn stroke its tab's text carries.
function degradedBoard(): { tab: FileTab; sock: FakeSceneSocket } {
  const made = boardTab({ path: A });
  resetLayout([made], { id: PANE });
  const tab = readTab(made.id)!;
  const session = acquireSceneSession(tab)!;
  const canvas = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  expect(dialOf(sock)).toEqual({ path: A, move: "1", minted: true });
  sock.open();
  sock.hello();
  vi.advanceTimersByTime(SCENE_SNAPSHOT_TIMEOUT_MS + 1);
  expect(readTab(tab.id)?.doc?.state, "fixture: the session degraded with its socket open").toBe("degraded");
  canvas.pending = [sceneElement("stroke", 2)];
  readTab(tab.id)!.content = DRAWN;
  return { tab, sock };
}

describe("a classic write of a degraded board, held as its request waits to be sent", () => {
  test.each([
    ["a move answered at Done as the socket's first answer starts a follow", (sock: FakeSceneSocket) =>
      sock.frame({ type: "moved", from: A, to: B, client: sock.query().get("client"), intent_id: "1".padStart(32, "0"), done: true })],
    ["the server refuses the board's id as unverified", (sock: FakeSceneSocket) =>
      sock.frame({ type: "error", reason: "move-unverified", message: "move-unverified" })],
  ] as const)("%s: the Cmd+S admitted before it sends nothing, and the save line says why", async (_case, hold) => {
    const { tab, sock } = degradedBoard();
    const sent = puts();
    const token = holdGatewayToken();
    const saving = saveTab(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect({ asked: token.asked() > 0, sent: [...sent] }, "fixture: the write waits for the gateway token").toEqual({ asked: true, sent: [] });
    hold(sock);
    token.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;

    expect({ sent, line: readTab(tab.id)?.saveError != null, content: readTab(tab.id)?.content }).toEqual({ sent: [], line: true, content: DRAWN });
  });
});
