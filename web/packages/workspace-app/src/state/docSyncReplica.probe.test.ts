// @vitest-environment jsdom
//
// The file probe a pumped tab's pump runs after a refused attach, through the real tab and sync modules. Only the files route's own 404 for the load's file, at the path the load read and with the tab still that load's, marks the file missing: not while a move of this page's is taking the path away, nor after the tab followed a rename away and back. The probe goes out with the pump's abort signal. From the refusal until an attach is answered or the probe finds the file there or gone, the tab's text is unchecked, whatever ended the probe meanwhile, so a close and a move to another window see it at risk.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { errorFrame, hello } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { deferred } from "../__tests__/closePreflightHost";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { riskReasons } from "./closeState.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { needsCopy } from "./recoveryCopies.svelte";
import { pumpFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, closeFileTabAfterMove, closeTab, ownMoveIsOut, rekeyTabsForRename } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const OP = "op-test";

beforeEach(() => {
  vi.useFakeTimers();
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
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

/// What the tab's close, its recovery copy and its pump say of its text: saved, settled, at risk and in need of a copy.
function state(): { saved: boolean; settled: boolean; risky: boolean; copy: boolean } {
  const tab = readTab(TAB)!;
  return {
    saved: replicaReading(TAB)?.status === "saved",
    settled: pumpFor(TAB)?.settledNow() === true,
    risky: riskReasons(tab).length > 0,
    copy: needsCopy(tab),
  };
}
const AT_RISK = { saved: false, settled: false, risky: true, copy: true };
const SETTLED = { saved: true, settled: true, risky: false, copy: false };

describe("a refused attach's file probe", () => {
  test("marks the file missing once the fresh attach after the files route's 404 for the load's own file is refused", async () => {
    const probe = vi.spyOn(api, "probeFile").mockResolvedValue("absent");

    await refused();
    // The 404 entitles one fresh attach at once, and only its refusal proves the file gone.
    const afterGet = { sockets: docSockets.length, at: lastDocSocket().param("path"), missing: replicaReading(TAB)?.missing };
    lastDocSocket().deliver(hello(), errorFrame("attach-failed"));
    await turns();

    expect({ asked: probe.mock.calls.map((c) => c[0]), afterGet, missing: replicaReading(TAB)?.missing })
      .toEqual({ asked: [PATH], afterGet: { sockets: 2, at: PATH, missing: false }, missing: true });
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

  test("a close's barrier ends it and the file stays unchecked through the thaw, until an attach is answered", async () => {
    vi.spyOn(api, "probeFile").mockReturnValue(new Promise(() => {}));
    await refused();

    raiseCloseBarrier(OP, { kind: "page" });
    await turns();
    const frozen = state();
    lowerCloseBarrier(OP);
    await turns();
    const thawed = { ...state(), unchecked: replicaReading(TAB)?.unchecked };
    const sockets = docSockets.length;
    goLive();
    await turns();

    expect({ frozen, thawed, sockets, answered: state(), unchecked: replicaReading(TAB)?.unchecked })
      .toEqual({ frozen: AT_RISK, thawed: { ...AT_RISK, unchecked: true }, sockets: 2, answered: SETTLED, unchecked: false });
  });
});

describe("once the probe has answered", () => {
  const SETTLES_NOTHING: [string, () => Promise<"present" | "absent" | "unknown">][] = [
    ["unknown", () => Promise.resolve("unknown")],
    ["with a failed request", () => Promise.reject(new Error("network down"))],
  ];
  for (const [name, found] of SETTLES_NOTHING) {
    test(`${name}, the file stays unchecked through the attach's backoff, and a move to another window keeps the tab with its notice`, async () => {
      vi.spyOn(api, "probeFile").mockImplementation(found);
      const notes: string[] = [];
      setNotifyHandler((msg) => notes.push(msg));
      await refused();
      const answered = state();
      await vi.advanceTimersByTimeAsync(500);
      const inBackoff = { ...state(), unchecked: replicaReading(TAB)?.unchecked };

      await closeFileTabAfterMove("pane-test", TAB);
      await vi.advanceTimersByTimeAsync(3_000);

      expect({ answered, inBackoff, open: readTab(TAB) !== undefined, notes })
        .toEqual({ answered: AT_RISK, inBackoff: { ...AT_RISK, unchecked: true }, open: true, notes: ["a.md was not saved and stays in this window."] });
    });
  }

  test("unknown, a close of the tab asks before it lets the text go", async () => {
    vi.spyOn(api, "probeFile").mockResolvedValue("unknown");
    await refused();

    void closeTab("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(2_500);
    const asked = confirmState.open;
    if (asked) resolveConfirm(false);
    await turns();

    expect({ asked, open: readTab(TAB) !== undefined }).toEqual({ asked: true, open: true });
  });

  test("that the file is there, the tab stays at risk until the next attach is answered, then nothing keeps it from a move", async () => {
    vi.spyOn(api, "probeFile").mockResolvedValue("present");
    const notes: string[] = [];
    setNotifyHandler((msg) => notes.push(msg));
    await refused();
    // A file there may still be refused: the check settles once the attach it sends next is answered.
    const answered = state();
    await vi.advanceTimersByTimeAsync(1_000);
    goLive();
    await turns();
    const attached = state();

    await closeFileTabAfterMove("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(3_000);

    expect({ answered, attached, open: readTab(TAB) !== undefined, notes }).toEqual({ answered: AT_RISK, attached: SETTLED, open: false, notes: [] });
  });
});
