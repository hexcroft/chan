// @vitest-environment jsdom
//
// What holds a pumped tab's pump, through the real tab, close and sync modules: the barrier of a close over the tab's life, raised and lowered by hand or by the steps of a local close, and the resolutions out at its path. The first hold freezes the pump in the call that takes it, so a socket, a sync exchange or a file probe issued before it changes nothing after it, even once the hold has ended; the last hold to end lets the pump attach again under a fresh socket, and nothing before.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { errorFrame, flushFrame, hello, peer } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { deferred } from "../__tests__/closePreflightHost";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { beginLocalClose, checkLocalClose, drainLocalClose, finishLocalClose, recordLocalConsent, resetClosePreflightForTests } from "./closePreflight.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import type { Mirror } from "./replica/mirror";
import type { SyncReply } from "./replica/pump";
import { replicaReading, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, closeTab, forceReloadFromDisk, saveTab, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const OTHER = "other-tab";
const OP = "op-test";

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  lowerCloseBarrier(OP);
  resetClosePreflightForTests();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

function hubOf(id: string): Mirror {
  const doc = tabDocFor(id);
  if (doc === undefined || doc === "legacy") throw new Error(`tab ${id} holds no hub: ${String(doc)}`);
  return doc;
}

/// A peer's "!" after the first character of a one-character text at version 1.
const bang = () => peer(1, { from: 1, insert: "!" }, 1);

async function edit(text: string, id = TAB): Promise<void> {
  expect(setTabContentByPerson(readTab(id)!, text)).toBe("applied");
  await turns();
}

const pushes = () => docSockets.flatMap((s) => s.pushes()).length;

describe("a close's barrier over a pumped tab", () => {
  test("closes its socket in the call that raises it, and a frame on that socket after the barrier is down changes nothing", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "a");
    const old = goLive();

    raiseCloseBarrier(OP, { kind: "page" });
    const closedAtRaise = old.closed;
    lowerCloseBarrier(OP);
    await turns();
    old.deliver(bang());
    await turns();

    expect({ closedAtRaise, text: hubOf(TAB).text(), sockets: docSockets.length }).toEqual({ closedAtRaise: true, text: "a", sockets: 2 });
  });

  test("over another tab's life leaves this tab's socket and its frames alone", async () => {
    resetLayout([blank(TAB), blank(OTHER, "notes/b.md")]);
    await load(TAB, "a");
    const s = goLive();

    raiseCloseBarrier(OP, { kind: "targets", lifetimes: new Set([readTab(OTHER)!.tabLifetimeId]), panes: new Set() });
    s.deliver(bang());
    await turns();

    expect({ closed: s.closed, text: hubOf(TAB).text() }).toEqual({ closed: false, text: "a!" });
  });

  test("raised by a local close's check and lowered at its restore, fences the socket the tab had before the check", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "a");
    const old = goLive();
    const close = beginLocalClose([readTab(TAB)!.tabLifetimeId], ["pane-test"], Date.now())!;
    const drained = drainLocalClose(close);
    await vi.advanceTimersByTimeAsync(1);
    recordLocalConsent(close, (await drained)!);

    const check = checkLocalClose(close, { needStored: false }).kind;
    const closedAtCheck = old.closed;
    finishLocalClose(close, "restored");
    await turns();
    old.deliver(bang());
    await turns();

    expect({ check, closedAtCheck, text: hubOf(TAB).text(), sockets: docSockets.length })
      .toEqual({ check: "ok", closedAtCheck: true, text: "a", sockets: 2 });
  });

  test("aborts a Save's sync exchange in the call that raises it, and its late answer changes nothing in the restored tab", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "a");
    goLive();
    const late = deferred<SyncReply>();
    const sync = vi.spyOn(api, "docSync").mockReturnValueOnce(late.promise);
    const saving = saveTab(readTab(TAB)!);
    await turns();
    const signal = sync.mock.calls[0]![1]!;

    raiseCloseBarrier(OP, { kind: "page" });
    const abortedAtRaise = signal.aborted;
    lowerCloseBarrier(OP);
    late.resolve({ status: 200, body: { frames: [hello(), bang(), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)] } });
    await saving;
    await turns();

    expect({ abortedAtRaise, text: hubOf(TAB).text() }).toEqual({ abortedAtRaise: true, text: "a" });
  });

  test("ignores a file probe's 404 that answers while it is up", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "a");
    const probe = deferred<"absent">();
    vi.spyOn(api, "probeFile").mockReturnValue(probe.promise);
    lastDocSocket().deliver(hello(), errorFrame("attach-failed"));
    await turns();

    raiseCloseBarrier(OP, { kind: "page" });
    probe.resolve("absent");
    await turns();

    expect(replicaReading(TAB)?.missing).toBe(false);
  });

  test("that ends with the close removing the tab dials nothing for it", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "a");
    goLive();

    await closeTab("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(60_000);

    expect({ open: readTab(TAB) !== undefined, sockets: docSockets.length, closed: docSockets.every((s) => s.closed) })
      .toEqual({ open: false, sockets: 1, closed: true });
  });
});

describe("resolutions out at a pumped tab's path", () => {
  /// Two Reloads of the tab, each through the resolve route, both out; the answers are the caller's to give.
  async function twoOut(): Promise<{ finish: Array<(r: FileResponse) => void>; ends: Array<Promise<void>> }> {
    const finish: Array<(r: FileResponse) => void> = [];
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise<FileResponse>((res) => finish.push(res)));
    const ends: Array<Promise<void>> = [];
    ends.push(forceReloadFromDisk(TAB));
    await turns();
    ends.push(forceReloadFromDisk(TAB));
    await turns();
    return { finish, ends };
  }

  test("hold the pump until the last of them is dealt with, then it attaches again and sends", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    goLive();
    const { finish, ends } = await twoOut();

    finish[0]!(answer(PATH, "hello\n"));
    await ends[0];
    await turns();
    // A socket dialed meanwhile is answered, so a pump that was let go would push on it.
    for (const s of docSockets) if (!s.closed) goLive(s);
    await edit("typed while the second is out\n");
    const whileOut = { pushes: pushes(), open: docSockets.filter((s) => !s.closed).length };
    finish[1]!(answer(PATH, "hello\n"));
    await ends[1];
    await turns();
    const dialed = docSockets.filter((s) => !s.closed).length;
    goLive();
    await turns();

    expect({ out: finish.length, whileOut, dialed, after: lastDocSocket().pushes().length })
      .toEqual({ out: 2, whileOut: { pushes: 0, open: 0 }, dialed: 1, after: 1 });
  });

  test("hold a pump bound at that path while they are out, from its first turn", async () => {
    resetLayout([blank(TAB), blank(OTHER)]);
    await load(TAB, "hello\n");
    goLive();
    const resolved = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockReturnValue(resolved.promise);
    const reloading = forceReloadFromDisk(TAB);
    await turns();
    const before = docSockets.length;

    await load(OTHER, "hello\n");
    await vi.advanceTimersByTimeAsync(60_000);
    const whileOut = docSockets.length - before;
    resolved.resolve(answer(PATH, "hello\n"));
    await reloading;
    await turns();

    expect({ whileOut, after: docSockets.length - before, open: docSockets.filter((s) => !s.closed).length })
      .toEqual({ whileOut: 0, after: 2, open: 2 });
  });
});
