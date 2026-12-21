// @vitest-environment jsdom
//
// The file probe a pumped tab's pump runs after a refused attach, through the real tab and sync modules. Only the files route's own 404 for the load's file, at the path the load read and with the tab still that load's, marks the file missing: not while a move of this page's is taking the path away, nor after the tab followed a rename away and back. The probe goes out with the pump's abort signal, and while it is out the tab's text is unchecked, so a close and a move to another window see it at risk.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { errorFrame, hello } from "../__tests__/replicaPump";
import { answer, blank, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { deferred } from "../__tests__/closePreflightHost";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { riskReasons } from "./closeState.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { needsCopy } from "./recoveryCopies.svelte";
import { replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, closeFileTabAfterMove, ownMoveIsOut, rekeyTabsForRename } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const OP = "op-test";

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  lowerCloseBarrier(OP);
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// A pumped tab whose first attach the server refuses: its pump asks the files route about the file.
async function refused(): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, "mine\n");
  lastDocSocket().deliver(hello(), errorFrame("attach-failed"));
  await turns();
}

describe("a refused attach's file probe", () => {
  test("marks the file missing on the files route's 404 for the load's own file", async () => {
    const probe = vi.spyOn(api, "probeFile").mockResolvedValue("absent");

    await refused();

    expect({ asked: probe.mock.calls.map((c) => c[0]), missing: replicaReading(TAB)?.missing }).toEqual({ asked: [PATH], missing: true });
  });

  test("leaves the file unproved while a move of this page's takes the path away", async () => {
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "mine\n"));
    const probe = vi.spyOn(api, "probeFile").mockResolvedValue("absent");
    ownMoveIsOut([PATH], true);
    let missing: boolean | undefined;
    try {
      await refused();
      missing = replicaReading(TAB)?.missing;
    } finally {
      ownMoveIsOut([PATH], false);
    }

    expect({ asked: probe.mock.calls.length, missing }).toEqual({ asked: 1, missing: false });
  });

  test("leaves the file unproved when its 404 answers after the tab followed a rename away and back", async () => {
    const probe = deferred<"absent">();
    vi.spyOn(api, "probeFile").mockReturnValue(probe.promise);
    await refused();

    rekeyTabsForRename(PATH, "notes/q.md");
    rekeyTabsForRename("notes/q.md", PATH);
    probe.resolve("absent");
    await turns();

    expect({ path: readTab(TAB)!.path, missing: replicaReading(TAB)?.missing }).toEqual({ path: PATH, missing: false });
  });

  test("goes out with the pump's abort signal, which a close's barrier aborts", async () => {
    const probe = vi.spyOn(api, "probeFile").mockReturnValue(new Promise(() => {}));
    await refused();
    const signal = probe.mock.calls[0]?.[1];
    const before = signal?.aborted;

    raiseCloseBarrier(OP, { kind: "page" });

    expect({ signal: signal instanceof AbortSignal, before, after: signal?.aborted }).toEqual({ signal: true, before: false, after: true });
  });
});

describe("while the probe is out", () => {
  test("the tab's text is at risk: not saved, read by the close and in need of a copy", async () => {
    vi.spyOn(api, "probeFile").mockReturnValue(new Promise(() => {}));
    await refused();
    const tab = readTab(TAB)!;

    expect({ status: replicaReading(TAB)?.status === "saved", risky: riskReasons(tab).length > 0, copy: needsCopy(tab) })
      .toEqual({ status: false, risky: true, copy: true });
  });

  test("a move to another window keeps the tab here", async () => {
    vi.spyOn(api, "probeFile").mockReturnValue(new Promise(() => {}));
    await refused();

    await closeFileTabAfterMove("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(3_000);

    expect(readTab(TAB) !== undefined).toBe(true);
  });
});
