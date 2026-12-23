// @vitest-environment jsdom
//
// An edit typed before a tab's first attach is answered, and saved meanwhile, reaches the server once and is never written whole. With no live-sync key stored, an eligible load is pumped: the Save drains the edit and asks the sync route for a flush that attaches only, since nothing proves where the server stands; the socket the Save redials pushes the edit once; and where that push's answer is lost with its socket, the next resume settles it, by its own echo with nothing sent again, or by resending it once under the same number. The page never asks which text to keep, and the text ends as one edit over the file's. Through the real tab, registry and sync modules, with the document socket a fake behind the transport's factory and the sync route a stub of `api.docSync`.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { diskState, echo, flushFrame, hello, resume } from "../__tests__/replicaPump";
import { blank, docSockets, goLive, installDocSockets, L1, land, load, turns, type DocSocket } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { WS_RETRY_MIN_MS } from "./replica/pump";
import { queueOf } from "./replica/replica";
import type { PushFrame } from "./replica/wire";
import { hubFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, isDirty, saveTab, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";

let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// Every whole-text write from here on, and the sync route answering each request with `frames`.
function routes(frames: unknown[]) {
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
  const sync = vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames } });
  return {
    writes: () => write.mock.calls.map((call) => [call[0], call[1]]),
    bodies: () => sync.mock.calls.map((call) => {
      const body = call[0] as { client?: string; epoch?: string; version?: number; push?: PushFrame; flush?: boolean };
      return { client: body.client, epoch: body.epoch, version: body.version, push: body.push?.updates.map((u) => u.seq) ?? null, flush: body.flush ?? false };
    }),
    answer: (next: unknown[]) => sync.mockResolvedValue({ status: 200, body: { frames: next } }),
  };
}

/// Runs a Save of the tab and lets it answer; whether it ended within a second of the fake clock.
async function save(): Promise<boolean> {
  let ended = false;
  void saveTab(readTab(TAB)!).then(() => (ended = true), () => (ended = true));
  await turns();
  for (let spent = 0; !ended && spent < 1_000; spent += 100) await vi.advanceTimersByTimeAsync(100);
  await turns();
  return ended;
}

/// Every push the tab's document sockets carried, as the numbers each named.
function pushes(): number[][] {
  return docSockets.flatMap((s) => s.pushes()).map((p) => p.updates.map((u) => u.seq ?? -1));
}

/// The id the tab's replica numbers its edits under, or null where no hub holds the tab.
function clientOf(): string | null {
  return hubFor(TAB)?.replica().clientId ?? null;
}

/// What the tab shows of its text and its state, and whether the page asks anything.
function reading() {
  const t = readTab(TAB)!;
  return {
    text: hubFor(TAB)?.text() ?? null,
    content: t.content,
    status: replicaReading(TAB)?.status ?? null,
    dirty: isDirty(t),
    line: t.saveError ?? null,
    question: hubFor(TAB)?.replica().question ?? null,
    asked: confirmState.open,
  };
}

/// The tab loaded with "hello" and its first socket left unanswered, "Y" typed, and a Save run: what it wrote and asked, and the socket it redialed.
async function typedAndSavedBeforeAttach(): Promise<{ out: ReturnType<typeof routes>; redial: DocSocket | undefined }> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello");
  const out = routes([hello(), resume(1, L1), ...diskState(), flushFrame(false)]);
  expect(setTabContentByPerson(readTab(TAB)!, "helloY")).toBe("applied");
  await turns();
  const sockets = docSockets.length;
  const ended = await save();

  expect({
    ended,
    writes: out.writes(),
    bodies: out.bodies(),
    pushed: pushes(),
    firstClosed: docSockets[0]?.closed ?? null,
    redialed: docSockets.length - sockets,
    asked: confirmState.open,
    question: hubFor(TAB)?.replica().question ?? null,
  }).toEqual({
    ended: true,
    writes: [],
    bodies: [{ client: clientOf(), epoch: L1, version: 1, push: null, flush: true }],
    pushed: [],
    firstClosed: true,
    redialed: 1,
    asked: false,
    question: null,
  });
  return { out, redial: docSockets.at(-1) };
}

/// The redialed socket goes live and pushes "Y" once; then it drops before the server's echo or answer, and the next socket dials after the retry's first wait.
async function pushedThenDropped(redial: DocSocket | undefined): Promise<{ push: PushFrame; next: DocSocket | undefined }> {
  goLive(redial);
  await turns();
  const sent = redial?.pushes() ?? [];
  expect({ pushes: sent.length, text: hubFor(TAB)?.text() }).toEqual({ pushes: 1, text: "helloY" });
  const push = sent[0]!;
  const sockets = docSockets.length;
  redial?.onclose?.({ code: 1006 });
  await turns();
  await vi.advanceTimersByTimeAsync(WS_RETRY_MIN_MS);
  await turns();
  expect(docSockets.length - sockets).toBe(1);
  return { push, next: docSockets.at(-1) };
}

describe("an edit typed before the first attach and saved meanwhile", () => {
  test("writes nothing whole, pushes once, and where the lost push's echo comes in the resume sends nothing again; a clean flush then saves it", async () => {
    const { out, redial } = await typedAndSavedBeforeAttach();
    const { push, next } = await pushedThenDropped(redial);

    next?.deliver(hello(), echo(push), ...diskState());
    await turns();
    const resumed = { ...reading(), pushed: pushes(), syncs: out.bodies().length, queued: queueOf(hubFor(TAB)!.replica()).length };
    out.answer([hello(), resume(2, L1), ...diskState(), flushFrame(false)]);
    const ended = await save();

    expect({ resumed, ended, saved: reading(), bodies: out.bodies(), writes: out.writes(), redialed: docSockets.at(-1) !== next }).toEqual({
      resumed: {
        text: "helloY", content: "helloY", status: "saved", dirty: false, line: null, question: null, asked: false,
        pushed: [[push.updates[0]!.seq]], syncs: 1, queued: 0,
      },
      ended: true,
      saved: { text: "helloY", content: "helloY", status: "saved", dirty: false, line: null, question: null, asked: false },
      bodies: [
        { client: clientOf(), epoch: L1, version: 1, push: null, flush: true },
        { client: clientOf(), epoch: L1, version: 2, push: null, flush: true },
      ],
      writes: [],
      redialed: true,
    });
  });

  test("where the resume after the lost push holds no echo, resends it once under the same number, and it lands once", async () => {
    const { out, redial } = await typedAndSavedBeforeAttach();
    const { push, next } = await pushedThenDropped(redial);

    next?.deliver(hello(), resume(1, L1), ...diskState());
    await turns();
    const resent = next?.pushes() ?? [];
    const again = { count: resent.length, seqs: resent.map((p) => p.updates.map((u) => u.seq)), changes: resent.map((p) => p.updates.map((u) => u.changes)), version: resent.map((p) => p.version) };
    land(next);
    await turns();

    expect({ again, after: reading(), pushed: pushes(), syncs: out.bodies().length, writes: out.writes(), notes }).toEqual({
      again: { count: 1, seqs: [[push.updates[0]!.seq]], changes: [push.updates.map((u) => u.changes)], version: [push.version] },
      after: { text: "helloY", content: "helloY", status: "saved", dirty: false, line: null, question: null, asked: false },
      pushed: [[push.updates[0]!.seq], [push.updates[0]!.seq]],
      syncs: 1,
      writes: [],
      notes: [],
    });
  });
});
