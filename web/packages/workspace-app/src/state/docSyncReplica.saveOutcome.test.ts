// @vitest-environment jsdom
//
// What a pumped tab's explicit Save answered, as the tab's own state beside its pump's reading (`replicaSaveOutcome`) and as the line it leaves on the tab for older readers (`saveError`), through the real tab and sync modules. The outcome is there the moment the Save answers, a saved reading or not, and each result keeps its own words; it ends at the next Save's start or the next change of the tab's text, and an outcome that named work the reading tracks ends once the reading turns saved. An answer from a pump that no longer serves the tab's load is dropped.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import { replicaSaveOutcome } from "./docSyncReplica.svelte";
import { flushFrame, hello, resume } from "../__tests__/replicaPump";
import { answer, blank, goLive, installDocSockets, L1, land, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { deferred } from "../__tests__/closePreflightHost";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { ATTACH_RETRY_MIN_MS, type SaveResult, type SyncReply } from "./replica/pump";
import { pumpFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { attemptInPlaceReopen, clearRecentlyClosedTabsForTest, rekeyTabsForRename, saveTab, saveTabEdits, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const UNKNOWN = "the server's answer was lost, so the outcome is unknown";

beforeEach(() => {
  vi.useFakeTimers();
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function pumped(): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
}

async function edit(text: string): Promise<void> {
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await turns();
}

/// The line the tab's own field holds, and the outcome its save line reads.
function seen() {
  const tab = readTab(TAB)!;
  return { field: tab.saveError, outcome: replicaSaveOutcome(tab) };
}

/// Every sync exchange answers `reply`.
function syncAnswers(reply: SyncReply): void {
  vi.spyOn(api, "docSync").mockResolvedValue(reply);
}

describe("an explicit Save's outcome", () => {
  test("of a 503 on a settled tab is there at once beside a saved reading, ends at the next keystroke, and a later clean Save leaves saved", async () => {
    await pumped();
    syncAnswers({ status: 503, body: null });
    await saveTab(readTab(TAB)!);
    const unknown = { status: replicaReading(TAB)?.status, ...seen() };
    goLive();

    await edit("hello!\n");
    const typed = seen();
    land();
    await turns();
    syncAnswers({ status: 200, body: { frames: [hello(), resume(2, L1), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)] } });
    await saveTab(readTab(TAB)!);

    expect({ unknown, typed, saved: seen() }).toEqual({
      unknown: { status: "saved", field: UNKNOWN, outcome: { result: "unknown", line: `Not saved: ${UNKNOWN}` } },
      typed: { field: null, outcome: null },
      saved: { field: null, outcome: { result: "saved", line: null } },
    });
  });

  test("leaves no line on the tab past the next keystroke", async () => {
    await pumped();
    syncAnswers({ status: 503, body: null });
    await saveTab(readTab(TAB)!);
    const held = readTab(TAB)!.saveError;
    goLive();

    await edit("hello!\n");

    expect({ held, typed: readTab(TAB)!.saveError }).toEqual({ held: UNKNOWN, typed: null });
  });

  const results: Array<[SaveResult, string | null, string | null]> = [
    ["saved", null, null],
    ["unproved-concurrent-activity", null, "Saved. Other edits reached the server meanwhile, so the write to disk is not confirmed."],
    ["unsettled", "edits are still waiting for the server", "Not saved: edits are still waiting for the server"],
    ["record-failed", "the server could not record the edits (no reason given)", "Not saved: the server could not record the edits (no reason given)"],
    ["flush-error", "the server could not write it (no reason given)", "Not saved to disk: the server could not write it (no reason given)"],
    ["refused", "the server refused the request", "Not saved: the server refused the request"],
    ["unavailable", "there is no connection to the server", "Not saved: there is no connection to the server"],
    ["unknown", UNKNOWN, `Not saved: ${UNKNOWN}`],
    ["blocked", "a choice, a reset or the size limit holds the edits", "Not saved: a choice, a reset or the size limit holds the edits"],
    ["stopped", "live editing stopped: the file moved", "Not saved: live editing stopped: the file moved"],
    ["missing", "the file is gone", "Not saved: the file is gone"],
  ];

  test.each(results)("answered %s keeps its own words, on a tab whose edit is still out", async (result, field, line) => {
    await pumped();
    await edit("hello!\n");
    vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValue(result);

    await saveTab(readTab(TAB)!);

    expect(seen()).toEqual({ field, outcome: { result, line } });
  });

  test("answered as unproved on disk is not saved to a caller that goes on to read the file, and says why", async () => {
    await pumped();
    const notes: string[] = [];
    setNotifyHandler((m) => notes.push(m));
    vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValue("unproved-concurrent-activity");

    const saved = await saveTabEdits(readTab(TAB)!);

    expect({ saved, notes, status: replicaReading(TAB)?.status, outcome: seen().outcome?.result }).toEqual({
      saved: false,
      notes: ["a.md is saved on the server, but other edits reached it meanwhile, so the file is not confirmed to hold its text."],
      status: "saved",
      outcome: "unproved-concurrent-activity",
    });
  });

  test("answered as saved is saved to a caller that goes on to read the file (control)", async () => {
    await pumped();
    vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValue("saved");

    expect(await saveTabEdits(readTab(TAB)!)).toBe(true);
  });

  test("held while edits wait ends once they land, with no keystroke", async () => {
    await pumped();
    await edit("hello!\n");
    vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValue("unsettled");
    await saveTab(readTab(TAB)!);
    const held = seen().outcome?.result;

    land();
    await turns();

    expect({ held, status: replicaReading(TAB)?.status, after: seen() })
      .toEqual({ held: "unsettled", status: "saved", after: { field: null, outcome: null } });
  });

  test("ends as the next Save starts, before that one answers", async () => {
    await pumped();
    const save = vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValueOnce("unknown");
    await saveTab(readTab(TAB)!);
    const before = readTab(TAB)!.saveError;
    const next = deferred<SaveResult>();
    save.mockReturnValueOnce(next.promise);

    const saving = saveTab(readTab(TAB)!);
    await turns();

    expect({ before, during: readTab(TAB)!.saveError }).toEqual({ before: UNKNOWN, during: null });
    expect(replicaSaveOutcome(readTab(TAB)!)).toBeNull();
    next.resolve("saved");
    await saving;
  });
});

describe("a Save's answer from a pump that no longer serves the tab's load", () => {
  test("is dropped when a rename took the tab off the pump's path meanwhile", async () => {
    await pumped();
    const late = deferred<SyncReply>();
    vi.spyOn(api, "docSync").mockReturnValueOnce(late.promise);
    const saving = saveTab(readTab(TAB)!);
    await turns();

    rekeyTabsForRename(PATH, "notes/b.md");
    await turns();
    late.resolve({ status: 503, body: null });
    await saving;
    await turns();

    expect(readTab(TAB)!.saveError).toBeNull();
    expect(replicaSaveOutcome(readTab(TAB)!)).toBeNull();
  });

  test("is dropped from a pump a rename away retired, the tab back at its path since", async () => {
    await pumped();
    rekeyTabsForRename(PATH, "notes/b.md");
    await turns();
    rekeyTabsForRename("notes/b.md", PATH);
    await turns();
    const sync = vi.spyOn(api, "docSync");

    await saveTab(readTab(TAB)!);

    expect({ path: readTab(TAB)!.path, stop: replicaReading(TAB)?.stop, syncs: sync.mock.calls.length, field: readTab(TAB)!.saveError })
      .toEqual({ path: PATH, stop: "moved", syncs: 0, field: null });
    expect(replicaSaveOutcome(readTab(TAB)!)).toBeNull();
  });

  test("is dropped when the person's reload bound a new pump meanwhile", async () => {
    await pumped();
    await edit("hello there\n");
    const late = deferred<SyncReply>();
    vi.spyOn(api, "docSync").mockReturnValueOnce(late.promise);
    const saving = saveTab(readTab(TAB)!);
    await turns();
    const pump = pumpFor(TAB);
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n"));

    const reopened = attemptInPlaceReopen(TAB);
    await turns();
    resolveConfirm(true);
    await reopened;
    late.resolve({ status: 503, body: null });
    await saving;
    await turns();

    expect({ newPump: pumpFor(TAB) !== pump, field: readTab(TAB)!.saveError }).toEqual({ newPump: true, field: null });
    expect(replicaSaveOutcome(readTab(TAB)!)).toBeNull();
  });
});

describe("a Save while the pump follows the tab's moved file", () => {
  const B = "notes/b.md";
  const MOVING = "a move of this file is still under way";

  function moved(from: string, to: string, done: boolean): Record<string, unknown> {
    return { type: "moved", from, to, epoch: L1, intent_id: "6f".repeat(16), done };
  }

  test("answers held at once, saying the move is under way, and sends nothing", async () => {
    await pumped();
    syncAnswers({ status: 503, body: null });
    lastDocSocket().deliver(moved(PATH, B, false));
    await turns();

    await saveTab(readTab(TAB)!);

    expect({ syncs: vi.mocked(api.docSync).mock.calls.length, ...seen() }).toEqual({
      syncs: 0,
      field: MOVING,
      outcome: { result: "moving", line: `Not saved: ${MOVING}` },
    });
  });

  test("whose exchange the follow cut short keeps its unknown through typing, a held Save and the move, until a Save sent after the follow answers", async () => {
    await pumped();
    const late = deferred<SyncReply>();
    const sync = vi.spyOn(api, "docSync").mockReturnValueOnce(late.promise);
    const saving = saveTab(readTab(TAB)!);
    await turns();
    // The Save's own reply says the file is moving, after its attach answered and before its push's answer or its flush.
    late.resolve({ status: 200, body: { frames: [hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false), moved(PATH, B, false)] } });
    await saving;
    const unknown = { result: "unknown", line: `Not saved: ${UNKNOWN}` };
    expect(seen()).toEqual({ field: UNKNOWN, outcome: unknown });

    await edit("hello!\n");
    expect(seen()).toEqual({ field: UNKNOWN, outcome: unknown });

    await saveTab(readTab(TAB)!);
    expect({ syncs: sync.mock.calls.length, ...seen() }).toEqual({ syncs: 1, field: UNKNOWN, outcome: unknown });

    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    lastDocSocket().deliver(hello(), moved(PATH, B, true));
    await turns();
    const probe = lastDocSocket();
    probe.deliver(hello(), resume(1, L1));
    await turns();
    land(probe);
    await turns();
    expect({ path: readTab(TAB)!.path, ...seen() }).toEqual({ path: B, field: UNKNOWN, outcome: unknown });

    sync.mockResolvedValue({ status: 200, body: { frames: [hello(), resume(2, L1), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)] } });
    await saveTab(readTab(TAB)!);
    expect(seen()).toEqual({ field: null, outcome: { result: "saved", line: null } });
  });

  test("whose exchange the follow cut short keeps its unknown over a Save after the follow that a frozen pump could not send, until a Save that goes out answers", async () => {
    await pumped();
    const late = deferred<SyncReply>();
    const sync = vi.spyOn(api, "docSync").mockReturnValueOnce(late.promise);
    const saving = saveTab(readTab(TAB)!);
    await turns();
    late.resolve({ status: 200, body: { frames: [hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false), moved(PATH, B, false)] } });
    await saving;
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    lastDocSocket().deliver(hello(), moved(PATH, B, true));
    await turns();
    lastDocSocket().deliver(hello(), resume(1, L1));
    await turns();
    const unknown = { result: "unknown", line: `Not saved: ${UNKNOWN}` };
    const followed = { path: readTab(TAB)!.path, ...seen() };

    const pump = pumpFor(TAB)!;
    pump.freeze();
    await saveTab(readTab(TAB)!);
    const frozen = { syncs: sync.mock.calls.length, ...seen() };
    pump.thaw();
    await turns();
    sync.mockResolvedValue({ status: 200, body: { frames: [hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)] } });
    await saveTab(readTab(TAB)!);

    expect({ followed, frozen, sent: seen() }).toEqual({
      followed: { path: B, field: UNKNOWN, outcome: unknown },
      frozen: { syncs: 1, field: UNKNOWN, outcome: unknown },
      sent: { field: null, outcome: { result: "saved", line: null } },
    });
  });
});
