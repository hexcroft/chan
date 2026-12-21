// @vitest-environment jsdom
//
// A copy of a pumped tab's text to another file: one exclusive create of the text the tab holds, never a write over the files route and never retried, with what came of it said to the caller; the tab, its path and its queue stay as they were, and a close reads the copy as a write that is out.
//
// The copy is made only from an offer taken before its name was asked, and only while that offer stands: an edit the person made while the name was asked refuses it, also one an undo took back.
//
// The offer, the close's hold and the editor's unread input are asked again as the create is handed to fetch, after a cold desktop token is read and before the retry of a refused one, so neither delay sends it after a close, an edit or input the text does not hold yet. A copy made is current where the person made no edit while it was out and the tab still holds its text, whatever retries stepped the hub meanwhile.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { peer, pushFailed } from "../__tests__/replicaPump";
import { blank, goLive, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setFetchImpl, setGatewayCsrfTokenReader, setSocketFactory } from "../api/transport";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { riskReasons } from "./closeState.svelte";
import { queueOf } from "./replica/replica";
import { hubFor, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, exportReplicaCopy, offerReplicaCopy, registerPendingEditFlush, type ReplicaCopyOffer, setTabContentByPerson } from "./tabs.svelte";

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
  lowerCloseBarrier("op-test");
  resetTabDocsForTests();
  setSocketFactory(null);
  setFetchImpl(null);
  setGatewayCsrfTokenReader(null);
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

function deferred<T>(): { promise: Promise<T>; resolve(value: T): void } {
  let resolve: (value: T) => void = () => {};
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

/// The text of every create the page hands to fetch, each answered as created; the first answered as the gateway's refusal of its token where `refuseFirst`.
function createsSent(refuseFirst = false): string[] {
  const sent: string[] = [];
  setFetchImpl(async (_url, init) => {
    if (init?.method === "POST") {
      sent.push((JSON.parse(String(init.body)) as { content: string }).content);
      if (refuseFirst && sent.length === 1) return new Response("csrf", { status: 403 });
    }
    return new Response("", { status: 201 });
  });
  return sent;
}

/// Registers a mounted editor body that holds input its drain cannot take in, as a composition does; the returned function removes it.
function inputUnread(): () => void {
  return registerPendingEditFlush(TAB, { send() {}, hold: () => true, pending: () => true });
}

describe("a copy whose create waits on the desktop's token", () => {
  test("sends nothing once a close holds the tab", async () => {
    const offer = await offered();
    const token = deferred<string>();
    setGatewayCsrfTokenReader(() => token.promise);
    const sent = createsSent();
    const creating = exportReplicaCopy(TAB, COPY, offer);
    await turns();
    const before = [...sent];
    raiseCloseBarrier("op-test", { kind: "page" });
    token.resolve("t1");

    expect({ before, result: await creating, sent }).toEqual({ before: [], result: { kind: "refused", why: "held" }, sent: [] });
  });

  test("sends nothing once the person edited the tab and took the edit back", async () => {
    const offer = await offered();
    const token = deferred<string>();
    setGatewayCsrfTokenReader(() => token.promise);
    const sent = createsSent();
    const creating = exportReplicaCopy(TAB, COPY, offer);
    await turns();
    setTabContentByPerson(readTab(TAB)!, "hello!!\n");
    await turns();
    setTabContentByPerson(readTab(TAB)!, "hello!\n");
    await turns();
    token.resolve("t1");

    expect({ text: hubFor(TAB)!.text(), result: await creating, sent }).toEqual({ text: "hello!\n", result: { kind: "refused", why: "changed" }, sent: [] });
  });

  test("sends nothing once its editor holds input the text does not hold yet", async () => {
    const offer = await offered();
    const token = deferred<string>();
    setGatewayCsrfTokenReader(() => token.promise);
    const sent = createsSent();
    const creating = exportReplicaCopy(TAB, COPY, offer);
    await turns();
    const before = [...sent];
    const off = inputUnread();
    try {
      token.resolve("t1");
      expect({ before, result: await creating, sent }).toEqual({ before: [], result: { kind: "refused", why: "input" }, sent: [] });
    } finally {
      off();
    }
  });

  test("refused by the gateway sends no retry once the person edited the tab while the token was read again", async () => {
    const offer = await offered();
    const again = deferred<string>();
    setGatewayCsrfTokenReader(vi.fn().mockResolvedValueOnce("t1").mockReturnValueOnce(again.promise));
    await turns();
    const sent = createsSent(true);
    const creating = exportReplicaCopy(TAB, COPY, offer);
    await turns();
    const before = [...sent];
    setTabContentByPerson(readTab(TAB)!, "hello?\n");
    await turns();
    again.resolve("t2");

    expect({ before, result: await creating, sent }).toEqual({ before: ["hello!\n"], result: { kind: "refused", why: "changed" }, sent: ["hello!\n"] });
  });

  test("refused by the gateway sends no retry once its editor holds input the text does not hold yet", async () => {
    const offer = await offered();
    const again = deferred<string>();
    setGatewayCsrfTokenReader(vi.fn().mockResolvedValueOnce("t1").mockReturnValueOnce(again.promise));
    await turns();
    const sent = createsSent(true);
    const creating = exportReplicaCopy(TAB, COPY, offer);
    await turns();
    const before = [...sent];
    const off = inputUnread();
    try {
      again.resolve("t2");
      expect({ before, result: await creating, sent }).toEqual({ before: ["hello!\n"], result: { kind: "refused", why: "input" }, sent: ["hello!\n"] });
    } finally {
      off();
    }
  });

  test("goes out once the token is read where nothing changed (control)", async () => {
    const offer = await offered();
    const token = deferred<string>();
    setGatewayCsrfTokenReader(() => token.promise);
    const sent = createsSent();
    const creating = exportReplicaCopy(TAB, COPY, offer);
    await turns();
    const before = [...sent];
    token.resolve("t1");

    expect({ before, result: await creating, sent }).toEqual({ before: [], result: { kind: "created", current: true }, sent: ["hello!\n"] });
  });
});

describe("a copy made while the tab went on", () => {
  /// The copy's create, out until `finish`.
  async function createOut(): Promise<{ finish(): void; result: Promise<unknown> }> {
    const out = deferred<void>();
    vi.spyOn(api, "create").mockReturnValue(out.promise);
    const result = exportReplicaCopy(TAB, COPY, await offered());
    await turns();
    return { finish: () => out.resolve(), result };
  }

  test("is current where only a retry of the push whose failure offered it stepped the hub", async () => {
    const out = await createOut();
    const revision = hubFor(TAB)!.revision();
    await vi.advanceTimersByTimeAsync(300);
    lastDocSocket().deliver(pushFailed(1, "quota"));
    await turns();
    const stepped = hubFor(TAB)!.revision() > revision;
    out.finish();

    expect({ stepped, text: hubFor(TAB)!.text(), result: await out.result }).toEqual({ stepped: true, text: "hello!\n", result: { kind: "created", current: true } });
  });

  test("is not current where the person edited the tab and took the edit back (control)", async () => {
    const out = await createOut();
    setTabContentByPerson(readTab(TAB)!, "hello!!\n");
    await turns();
    setTabContentByPerson(readTab(TAB)!, "hello!\n");
    await turns();
    out.finish();

    expect({ text: hubFor(TAB)!.text(), result: await out.result }).toEqual({ text: "hello!\n", result: { kind: "created", current: false } });
  });

  test("is not current where another writer's edit reached the tab (control)", async () => {
    const out = await createOut();
    lastDocSocket().deliver(peer(6, { from: 0, insert: "> " }, 1));
    await turns();
    const text = hubFor(TAB)!.text();
    out.finish();

    expect({ peerShown: text.startsWith("> "), result: await out.result }).toEqual({ peerShown: true, result: { kind: "created", current: false } });
  });
});
