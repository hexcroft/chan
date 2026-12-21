// @vitest-environment jsdom
//
// A copy of a pumped tab's text to another file: one exclusive create of the
// text the tab holds, never a write over the files route and never retried,
// with what came of it said to the caller; the tab, its path and its queue
// stay as they were, and a close reads the copy as a write that is out.
//
// The copy is made only from an offer taken before its name was asked, and only while that offer stands: an edit the person made while the name was asked refuses it, also one an undo took back.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { pushFailed } from "../__tests__/replicaPump";
import { blank, goLive, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { riskReasons } from "./closeState.svelte";
import { queueOf } from "./replica/replica";
import { hubFor, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, exportReplicaCopy, offerReplicaCopy, type ReplicaCopyOffer, setTabContentByPerson } from "./tabs.svelte";

const TAB = "pumped-tab";
const COPY = "notes/a copy.md";

beforeEach(async () => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  installDocSockets();
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  // An edit the server has not confirmed: its text differs from the tab's.
  setTabContentByPerson(readTab(TAB)!, "hello!\n");
  await turns();
});

/// The offer of a copy, taken where the server could not record the tab's edit.
async function offered(): Promise<ReplicaCopyOffer> {
  lastDocSocket().deliver(pushFailed(1, "quota"));
  await turns();
  const offer = offerReplicaCopy(TAB);
  if (!("ground" in offer)) throw new Error(`no offer: ${offer.why}`);
  return offer;
}

afterEach(async () => {
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

describe("a copy of a pumped tab's text", () => {
  test("is one exclusive create of the text the tab holds, and the tab, its path and its queue stay", async () => {
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    const write = vi.spyOn(api, "write");

    const result = await exportReplicaCopy(TAB, COPY, await offered());

    expect({
      result,
      creates: create.mock.calls,
      writes: write.mock.calls.length,
      path: readTab(TAB)!.path,
      queue: queueOf(hubFor(TAB)!.replica()).length,
    }).toEqual({
      result: { kind: "created", current: true },
      creates: [[COPY, false, "hello!\n"]],
      writes: 0,
      path: PATH,
      queue: 1,
    });
  });

  test.each([
    ["a name taken", new ApiError(409, "exists"), { kind: "exists" }],
    ["a text too large", new ApiError(413, "too large"), { kind: "too-large" }],
    ["an unknown outcome", new UncertainOutcomeError("POST", "/api/fs", 10_000), { kind: "uncertain" }],
    ["an I/O failure", new ApiError(500, "disk full"), { kind: "failed", reason: "disk full" }],
  ] as const)("%s is said, and nothing is tried again or written another way", async (_what, error, expected) => {
    const create = vi.spyOn(api, "create").mockRejectedValue(error);
    const write = vi.spyOn(api, "write");

    const result = await exportReplicaCopy(TAB, COPY, await offered());
    await vi.advanceTimersByTimeAsync(5_000);

    expect({ result, creates: create.mock.calls.length, writes: write.mock.calls.length, content: readTab(TAB)!.content })
      .toEqual({ result: expected, creates: 1, writes: 0, content: "hello!\n" });
  });

  test("is refused, with nothing sent, while a close holds the tab", async () => {
    const create = vi.spyOn(api, "create");
    const offer = await offered();
    raiseCloseBarrier("op-test", { kind: "page" });
    try {
      expect({ result: await exportReplicaCopy(TAB, COPY, offer), creates: create.mock.calls.length })
        .toEqual({ result: { kind: "refused", why: "held" }, creates: 0 });
    } finally {
      lowerCloseBarrier("op-test");
    }
  });

  test("is a write a close reads as out until it ends, and a second one waits for it", async () => {
    let finish = (): void => {};
    vi.spyOn(api, "create").mockImplementation(() => new Promise<void>((resolve) => (finish = resolve)));

    const offer = await offered();
    const first = exportReplicaCopy(TAB, COPY, offer);
    const out = riskReasons(readTab(TAB)!).includes("save");
    const second = await exportReplicaCopy(TAB, "notes/another.md", offer);
    finish();
    await first;

    expect({ out, second, after: riskReasons(readTab(TAB)!).includes("save") })
      .toEqual({ out: true, second: { kind: "refused", why: "busy" }, after: false });
  });
});

// A guard: a tab no pump holds has no copy of this kind.
test("a classic tab's copy is refused with nothing sent", async () => {
  localStorage.removeItem("chan.replica.sync");
  resetLayout([blank("classic-tab")]);
  await load("classic-tab", "hello\n");
  const create = vi.spyOn(api, "create");

  expect({ offer: offerReplicaCopy("classic-tab"), creates: create.mock.calls.length })
    .toEqual({ offer: { kind: "refused", why: "no-replica" }, creates: 0 });
});

describe("a copy offered before its name was asked", () => {
  test("is refused with nothing sent where the person edited the tab and took the edit back meanwhile", async () => {
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    const offer = await offered();
    setTabContentByPerson(readTab(TAB)!, "hello!!\n");
    await turns();
    setTabContentByPerson(readTab(TAB)!, "hello!\n");
    await turns();

    expect({ text: hubFor(TAB)!.text(), result: await exportReplicaCopy(TAB, COPY, offer), creates: create.mock.calls.length })
      .toEqual({ text: "hello!\n", result: { kind: "refused", why: "changed" }, creates: 0 });
  });

  test("is made where the pump answered meanwhile and the person made no edit (control)", async () => {
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    const offer = await offered();
    const revision = hubFor(TAB)!.revision();
    await vi.advanceTimersByTimeAsync(300);
    lastDocSocket().deliver(pushFailed(1, "quota"));
    await turns();

    expect({ stepped: hubFor(TAB)!.revision() > revision, result: await exportReplicaCopy(TAB, COPY, offer), creates: create.mock.calls })
      .toEqual({ stepped: true, result: { kind: "created", current: true }, creates: [[COPY, false, "hello!\n"]] });
  });
});
