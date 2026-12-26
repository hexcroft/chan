// @vitest-environment jsdom
//
// A pumped tab's Save where its pump cannot settle by the usual path, read through the tab module. A final flush that is dirty with no error, which says only that something else wrote too, answers saved, ends the line an earlier held Save left, and leaves its own outcome, which says so. A stop (a server without both capabilities on either transport, the sync route's 404, a move, a version overflow) keeps the tab's text, stores its copy, holds the tab unsaved for the close, sends nothing more, and holds each Save with the stop's words, writing nothing.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");
const stores = vi.hoisted(() => ({ calls: [] as string[] }));
vi.mock("./recoveryCopies.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./recoveryCopies.svelte")>();
  return {
    ...actual,
    storeCopyNowForTab: (tabId: string) => {
      stores.calls.push(tabId);
      return actual.storeCopyNowForTab(tabId);
    },
  };
});

import { replicaSaveOutcome } from "./docSyncReplica.svelte";
import { errorFrame, flushFrame, hello, resume } from "../__tests__/replicaPump";
import { blank, docSockets, goLive, installDocSockets, L1, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import type { FileResponse } from "../api/types";
import { setSocketFactory } from "../api/transport";
import { riskReasons } from "./closeState.svelte";
import { replicaReading, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, holdsUnsavedText, isDirty, saveTab, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";

beforeEach(() => {
  vi.useFakeTimers();
  stores.calls.length = 0;
  installDocSockets();
});

afterEach(async () => {
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

function hubText(): string {
  const doc = tabDocFor(TAB);
  if (doc === undefined || doc === "legacy") throw new Error(`the tab holds no hub: ${String(doc)}`);
  return doc.text();
}

describe("a Save whose final flush is dirty with no error", () => {
  test("answers saved, ends the line an earlier held Save left, writes nothing, and leaves an outcome of its own", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    goLive();
    const write = vi.spyOn(api, "write");
    vi.spyOn(api, "docSync").mockResolvedValue({ status: 503, body: null });
    await saveTab(readTab(TAB)!);
    const held = readTab(TAB)!.saveError;
    goLive();
    const sync = vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames: [hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false), flushFrame(true)] } });
    sync.mockClear();

    await saveTab(readTab(TAB)!);

    expect({
      held,
      line: readTab(TAB)!.saveError,
      dirty: isDirty(readTab(TAB)!),
      status: replicaReading(TAB)?.status,
      flushes: sync.mock.calls.map((c) => (c[0] as { flush?: boolean }).flush),
      writes: write.mock.calls.length,
      outcome: replicaSaveOutcome(readTab(TAB)!),
    }).toEqual({
      held: "the server's answer was lost, so the outcome is unknown",
      line: null,
      dirty: false,
      status: "saved",
      flushes: [true],
      writes: 0,
      outcome: {
        result: "unproved-concurrent-activity",
        line: "Saved. Other edits reached the server meanwhile, so the write to disk is not confirmed.",
      },
    });
  });
});

describe("a pumped tab whose pump stops", () => {
  const OLDER = "live editing stopped: the server cannot keep live edits for this file";
  /// Each way to stop, what it is, and the words its Save holds.
  const stops = [
    ["a socket hello with no caps", "older-server", OLDER, async () => {
      lastDocSocket().deliver({ type: "hello" });
    }],
    ["a socket hello with durable-ack alone", "older-server", OLDER, async () => {
      lastDocSocket().deliver(hello(["durable-ack"]));
    }],
    ["a socket hello with lineage alone", "older-server", OLDER, async () => {
      lastDocSocket().deliver(hello(["lineage"]));
    }],
    ["a sync hello with lineage alone, after a socket that proved both", "older-server", OLDER, async () => {
      goLive();
      vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames: [hello(["lineage"]), resume(1, L1), flushFrame(false)] } });
      await saveTab(readTab(TAB)!);
    }],
    ["the sync route's 404", "older-server", OLDER, async () => {
      goLive();
      vi.spyOn(api, "docSync").mockResolvedValue({ status: 404, body: { error: "not found" } });
      await saveTab(readTab(TAB)!);
    }],
    // A replica that names no epoch has no history to follow: a redirect as its first answer stops it as a move does.
    ["a moved frame", "moved", "live editing stopped: the file moved", async () => {
      lastDocSocket().deliver(hello(), { type: "moved", from: PATH, to: "notes/b.md", epoch: L1, intent_id: "1a".repeat(16), done: true });
    }, { authority_version: undefined, authority_epoch: undefined }],
    ["a moved frame that is no word to follow", "moved", "live editing stopped: the move could not be verified", async () => {
      goLive().deliver({ type: "moved" });
    }],
    ["a version overflow", "version-overflow", "live editing stopped: the server cannot record more edits for this file", async () => {
      goLive().deliver(errorFrame("version-overflow"));
    }],
  ] as const;

  test.each(stops)("on %s keeps its text and copy, reads unsaved for the close, sends nothing more, and holds Save with the stop's words", async (_name, why, words, stop, extra?: Partial<FileResponse>) => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n", extra);
    stores.calls.length = 0;
    await stop();
    await turns();
    const stopped = { stop: replicaReading(TAB)?.stop ?? null, stored: stores.calls.includes(TAB), socketsShut: docSockets.every((s) => s.closed) };
    const counts = () => ({ sockets: docSockets.length, pushes: docSockets.flatMap((s) => s.pushes()).length });
    const before = counts();
    const write = vi.spyOn(api, "write");
    const sync = vi.spyOn(api, "docSync");
    sync.mockClear();

    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await turns();
    await vi.advanceTimersByTimeAsync(60_000);
    await saveTab(readTab(TAB)!);

    expect({
      stopped,
      after: counts(),
      syncs: sync.mock.calls.length,
      writes: write.mock.calls.length,
      text: hubText(),
      content: readTab(TAB)!.content,
      unsaved: holdsUnsavedText(readTab(TAB)!),
      risks: riskReasons(readTab(TAB)!).filter((r) => r === "replica-stopped"),
      line: readTab(TAB)!.saveError,
    }).toEqual({
      stopped: { stop: why, stored: true, socketsShut: true },
      after: before,
      syncs: 0,
      writes: 0,
      text: "hello!\n",
      content: "hello!\n",
      unsaved: true,
      risks: ["replica-stopped"],
      line: words,
    });
  });
});
