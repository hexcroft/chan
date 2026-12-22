// @vitest-environment jsdom
//
// A pumped tab whose document socket's attach meets a path another operation holds: the server sends its hello, then `{"type":"error","reason":"path-busy","message":"path busy"}`, then closes with 1008. Through the real tab and sync modules on fake time, with every HTTP request recorded: the refusal is transient, nothing asks the files route about the file, the tab is neither missing nor in doubt, its pump dials again only once its backoff has passed, and that dial attaches and lands the edit the tab held meanwhile.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { errorFrame, hello } from "../__tests__/replicaPump";
import { recordRequests, stopRecordingRequests, type RecordedRequest } from "../__tests__/fetch";
import { blank, docSockets, goLive, installDocSockets, land, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { setNotifyHandler } from "./notify.svelte";
import { WS_RETRY_MIN_MS } from "./replica/pump";
import { replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";

let requests: RecordedRequest[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  setNotifyHandler(() => {});
  installDocSockets();
  requests = recordRequests();
});

afterEach(async () => {
  resetTabDocsForTests();
  setSocketFactory(null);
  stopRecordingRequests();
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// Every request that asked the files route about a file.
function fileReads(): string[] {
  return requests.filter((r) => r.method === "GET" && r.path.startsWith("/api/fs")).map((r) => r.path);
}

/// What a refusal could have changed in the tab's pump reading, and the page's own missing state.
function held() {
  const r = replicaReading(TAB);
  return { stop: r?.stop, missing: r?.missing, unchecked: r?.unchecked, pageMissing: readTab(TAB)?.fileMissing ?? null };
}
const UNCHANGED = { stop: null, missing: false, unchecked: false, pageMissing: null };

describe("a pumped tab's attach refused because the path is busy", () => {
  test("is transient: nothing asks about the file, the pump dials again after its backoff, and that dial attaches and lands the tab's edit", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "mine\n");
    expect(setTabContentByPerson(readTab(TAB)!, "mine!\n")).toBe("applied");
    await turns();
    const refusedOn = lastDocSocket();
    refusedOn.deliver(hello(), errorFrame("path-busy", "path busy"));
    refusedOn.onclose?.({ code: 1008 });
    await turns();
    const refused = { held: held(), letGo: refusedOn.closed, dials: docSockets.length };

    await vi.advanceTimersByTimeAsync(WS_RETRY_MIN_MS - 1);
    const early = docSockets.length;
    await vi.advanceTimersByTimeAsync(1);
    const retry = goLive();
    await turns();
    const pushed = retry.pushes().length;
    land(retry);
    await turns();

    expect({ refused, early, dials: docSockets.length, pushed, held: held(), status: replicaReading(TAB)?.status, fileReads: fileReads() }).toEqual({
      refused: { held: UNCHANGED, letGo: true, dials: 1 },
      early: 1,
      dials: 2,
      pushed: 1,
      held: UNCHANGED,
      status: "saved",
      fileReads: [],
    });
  });
});
