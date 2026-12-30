// @vitest-environment jsdom
//
// A tab and the move its own page asked for. chan-server renames the file
// before it answers the move, so until the page has followed that answer, a
// read of the path the file left finds nothing there: a load's, or the read a
// refused save makes. None of that says the tab's file is gone. The file is
// where the move put it, and the answer takes the tab there.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { draftClientPath } from "../api/fileIdentity";
import type { MoveResponse } from "../api/types";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { fileOps } from "./store.svelte";
import {
  clearMovedTabMissing,
  closeTab,
  followPromotedDraft,
  ownMoveIsOut,
  rekeyTabsForRename,
  reloadTabFromDisk,
  saveTab,
  scheduleMissingFileCheck,
} from "./tabs.svelte";

const FROM = "notes/a.md";
const TO = "notes/b.md";

async function micro(): Promise<void> {
  for (let i = 0; i < 20; i += 1) await Promise.resolve();
}

/// What the file browser does at a move's answer, then at its end.
function moveAnswered(): void {
  rekeyTabsForRename(FROM, TO);
  clearMovedTabMissing("doc");
  ownMoveIsOut([FROM], false);
}

/// The file browser moves FROM to TO: the request is out once this returns,
/// and the call it returns answers it and waits for the move's end.
async function sendMove(): Promise<() => Promise<void>> {
  let answer: (response: MoveResponse) => void = () => {};
  vi.spyOn(api, "list").mockResolvedValue([]);
  const sent = vi.spyOn(api, "move").mockReturnValue(new Promise((resolve) => { answer = resolve; }));
  const done = fileOps.moveTo(FROM, TO);
  await micro();
  expect(sent.mock.calls, "fixture: the move is sent").toEqual([[FROM, TO]]);
  return async () => {
    answer({ renamed: [[FROM, TO]], rewritten: [], conflicts: [] });
    await done;
    await micro();
  };
}

const notFound = (path: string) => new ApiError(404, `not found: ${path}`);
const reads = (id = "doc") => {
  const t = readTab(id)!;
  return { path: t.path, text: t.content, saved: t.saved, missing: t.fileMissing !== null, loading: t.loading };
};

/// The reads of whole files the page asks for, each answered by hand.
type Read = { path: string; answer: (content: string) => void; fail: (reason: unknown) => void };
let streams: Read[];

beforeEach(() => {
  streams = [];
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "readStream").mockImplementation((path) => new Promise((resolve, reject) => {
    streams.push({ path, fail: reject, answer: (content) => resolve({ path, content, mtime: 2, mtime_ns: "2000000000", writable: true } as
      Awaited<ReturnType<typeof api.readStream>>) });
  }));
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("a load that finds no file at a path the page's own move is taking away", () => {
  test("a first open begun before the move was sent marks nothing, and the tab is read where the move put it once the page has followed the answer; a tab opened at the path after the send is missing its file at once and stays there", async () => {
    const pane = resetLayout([fileTab({ id: "doc", path: FROM, content: "", saved: "" })]);
    void reloadTabFromDisk("doc");
    await micro();
    const answered = await sendMove();
    pane.tabs.push(fileTab({ id: "later", path: FROM, content: "", saved: "" }));
    void reloadTabFromDisk("later");
    await micro();
    streams[0]!.fail(notFound(FROM));
    streams[1]!.fail(notFound(FROM));
    await micro();
    const during = { doc: reads(), later: reads("later") };
    await answered();
    const asked = streams.map((read) => read.path);
    streams[2]?.answer("hello");
    await micro();

    expect({ during, asked, after: { doc: reads(), later: reads("later") } }).toEqual({
      during: {
        doc: { path: FROM, text: "", saved: "", missing: false, loading: false },
        later: { path: FROM, text: "", saved: "", missing: true, loading: false },
      },
      asked: [FROM, FROM, TO],
      after: {
        doc: { path: TO, text: "hello", saved: "hello", missing: false, loading: false },
        later: { path: FROM, text: "", saved: "", missing: true, loading: false },
      },
    });
  });

  test("a first open begun before the move was sent whose tab is closed and opened again under its id at the path after the send: the new tab is missing its file at once, and stays there, never read where the move put the file", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "", saved: "" })]);
    void reloadTabFromDisk("doc");
    await micro();
    const answered = await sendMove();
    streams[0]!.fail(notFound(FROM));
    await micro();
    await closeTab("pane-test", "doc");
    resetLayout([fileTab({ id: "doc", path: FROM, content: "", saved: "" })]);
    void reloadTabFromDisk("doc");
    await micro();
    streams[1]!.fail(notFound(FROM));
    await micro();
    const during = reads();
    await answered();

    expect({ during, asked: streams.map((read) => read.path), after: reads() }).toEqual({
      during: { path: FROM, text: "", saved: "", missing: true, loading: false },
      asked: [FROM, FROM],
      after: { path: FROM, text: "", saved: "", missing: true, loading: false },
    });
  });

  test("a load begun after the move was sent is missing its file at once, and the tab stays at the path, never read where the move put the file", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "hello", saved: "hello", savedMtimeNs: "1000000000" })]);
    const answered = await sendMove();
    void reloadTabFromDisk("doc");
    await micro();
    streams[0]!.fail(notFound(FROM));
    await micro();
    const during = reads();
    await answered();

    expect({ during, asked: streams.map((read) => read.path), after: reads() }).toEqual({
      during: { path: FROM, text: "hello", saved: "hello", missing: true, loading: false },
      asked: [FROM],
      after: { path: FROM, text: "hello", saved: "hello", missing: true, loading: false },
    });
  });

  test("a tab opened under the id of one the move captured, at the path after the send, is missing its file at once, and stays there, never read where the move put the file", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "hello", saved: "hello", savedMtimeNs: "1000000000" })]);
    const answered = await sendMove();
    await closeTab("pane-test", "doc");
    resetLayout([fileTab({ id: "doc", path: FROM, content: "", saved: "" })]);
    void reloadTabFromDisk("doc");
    await micro();
    streams[0]!.fail(notFound(FROM));
    await micro();
    const during = reads();
    await answered();

    expect({ during, asked: streams.map((read) => read.path), after: reads() }).toEqual({
      during: { path: FROM, text: "", saved: "", missing: true, loading: false },
      asked: [FROM],
      after: { path: FROM, text: "", saved: "", missing: true, loading: false },
    });
  });

  test("a tab that held text keeps it, unmarked, and is read again at the path the move took it to", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "hello", saved: "hello", savedMtimeNs: "1000000000" })]);
    void reloadTabFromDisk("doc");
    await micro();
    ownMoveIsOut([FROM], true);
    streams[0]!.fail(notFound(FROM));
    await micro();
    const during = reads();
    moveAnswered();
    await micro();
    streams[1]?.answer("hello");
    await micro();

    expect({ during, asked: streams.map((read) => read.path), after: reads() }).toEqual({
      during: { path: FROM, text: "hello", saved: "hello", missing: false, loading: false },
      asked: [FROM, TO],
      after: { path: TO, text: "hello", saved: "hello", missing: false, loading: false },
    });
  });

  test("text typed into the tab before the answer is kept: nothing is read over it at the path the move took it to", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "", saved: "" })]);
    ownMoveIsOut([FROM], true);
    void reloadTabFromDisk("doc");
    await micro();
    streams[0]!.fail(notFound(FROM));
    await micro();
    readTab("doc")!.content = "typed";
    moveAnswered();
    await micro();

    expect({ asked: streams.map((read) => read.path), after: reads() }).toEqual({
      asked: [FROM], after: { path: TO, text: "typed", saved: "", missing: false, loading: false },
    });
  });

  test("a move that ends with the tab still at its path asks the files route, and the tab is then missing its file", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "hello", saved: "hello", savedMtimeNs: "1000000000" })]);
    const read = vi.spyOn(api, "read").mockRejectedValue(notFound(FROM));
    void reloadTabFromDisk("doc");
    await micro();
    ownMoveIsOut([FROM], true);
    streams[0]!.fail(notFound(FROM));
    await micro();
    const during = reads();
    ownMoveIsOut([FROM], false);
    await micro();

    expect({ during, asked: read.mock.calls.map((call) => call[0]), after: reads() }).toEqual({
      during: { path: FROM, text: "hello", saved: "hello", missing: false, loading: false },
      asked: [FROM],
      after: { path: FROM, text: "hello", saved: "hello", missing: true, loading: false },
    });
  });

  // A guard: with no move of the page's, a load that finds no file says so.
  test("with no move on its way, the tab is missing its file at once", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "hello", saved: "hello", savedMtimeNs: "1000000000" })]);
    void reloadTabFromDisk("doc");
    await micro();
    streams[0]!.fail(notFound(FROM));
    await micro();

    expect(reads()).toEqual({ path: FROM, text: "hello", saved: "hello", missing: true, loading: false });
  });
});

describe("a move's end asks the files route about a tab it left at its path", () => {
  test("a tab renamed away and back before that read is answered is not marked missing by it", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "hello", saved: "hello", savedMtimeNs: "1000000000" })]);
    let fail: (reason: unknown) => void = () => {};
    const read = vi.spyOn(api, "read").mockImplementation(() => new Promise((_, reject) => { fail = reject; }));
    ownMoveIsOut([FROM], true);
    ownMoveIsOut([FROM], false);
    await micro();
    expect(read.mock.calls.map((call) => call[0]), "fixture: the move's end reads the path").toEqual([FROM]);
    rekeyTabsForRename(FROM, TO);
    rekeyTabsForRename(TO, FROM);
    fail(notFound(FROM));
    await micro();

    expect(reads()).toEqual({ path: FROM, text: "hello", saved: "hello", missing: false, loading: false });
  });

  // The read reached the server after another move of the page's renamed the
  // file away: that move's end asks again of a tab it leaves at the path.
  test("a read answered while another move of the path is on its way marks nothing, and that move's end asks again", async () => {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "hello", saved: "hello", savedMtimeNs: "1000000000" })]);
    const fails: ((reason: unknown) => void)[] = [];
    const read = vi.spyOn(api, "read").mockImplementation(() => new Promise((_, reject) => { fails.push(reject); }));
    ownMoveIsOut([FROM], true);
    ownMoveIsOut([FROM], false);
    await micro();
    ownMoveIsOut([FROM], true);
    fails[0]!(notFound(FROM));
    await micro();
    const during = reads();
    ownMoveIsOut([FROM], false);
    await micro();
    fails[1]?.(notFound(FROM));
    await micro();

    expect({ during, asked: read.mock.calls.map((call) => call[0]), after: reads() }).toEqual({
      during: { path: FROM, text: "hello", saved: "hello", missing: false, loading: false },
      asked: [FROM, FROM],
      after: { path: FROM, text: "hello", saved: "hello", missing: true, loading: false },
    });
  });
});

describe("a save refused for a file that is gone, whose check of the path is answered after a move took the tab from it", () => {
  /// A tab with no live session saves "hello!" to FROM, the files route
  /// refuses it as a write that met no file, and the read that checks the
  /// path is out.
  async function refusedWithItsReadOut() {
    resetLayout([fileTab({ id: "doc", path: FROM, content: "hello!", saved: "hello", savedMtimeNs: "1000000000" })]);
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(409, "file changed on disk since it was read",
      { code: "write_conflict", current_mtime: null, disk_conflicted: false }));
    let fail: (reason: unknown) => void = () => {};
    const read = vi.spyOn(api, "read").mockImplementation(() => new Promise((_, reject) => { fail = reject; }));
    const saving = saveTab(readTab("doc")!);
    await micro();
    expect(read.mock.calls.map((call) => call[0]), "fixture: the refusal's check reads the path").toEqual([FROM]);
    return { saving, read, notThere: () => fail(notFound(FROM)) };
  }

  test("the tab, at the path the move took it to, is not marked missing the file it went with, and keeps its text unsaved", async () => {
    const f = await refusedWithItsReadOut();
    ownMoveIsOut([FROM], true);
    moveAnswered();
    f.notThere();
    await f.saving;
    await micro();

    expect(reads()).toEqual({ path: TO, text: "hello!", saved: "hello", missing: false, loading: false });
  });

  // The read found nothing at the path while the file was away: its answer
  // is of a file the tab has since left and come back to.
  test("a tab renamed away and back before the check is answered is not marked missing by a read from before it came back", async () => {
    const f = await refusedWithItsReadOut();
    rekeyTabsForRename(FROM, TO);
    rekeyTabsForRename(TO, FROM);
    f.notThere();
    await f.saving;
    await micro();

    expect(reads()).toEqual({ path: FROM, text: "hello!", saved: "hello", missing: false, loading: false });
  });

  // The read reached the server after the page's own move renamed the file
  // away: the move's end asks again of a tab it leaves at the path.
  test("a check answered while the page's own move of the path is on its way marks nothing, and the move's end asks again", async () => {
    const f = await refusedWithItsReadOut();
    ownMoveIsOut([FROM], true);
    f.notThere();
    await f.saving;
    await micro();
    const during = reads();
    ownMoveIsOut([FROM], false);
    await micro();
    f.notThere();
    await micro();

    expect({ during, asked: f.read.mock.calls.map((call) => call[0]), after: reads() }).toEqual({
      during: { path: FROM, text: "hello!", saved: "hello", missing: false, loading: false },
      asked: [FROM, FROM],
      after: { path: FROM, text: "hello!", saved: "hello", missing: true, loading: false },
    });
  });

  // A guard: a tab still at the path is missing the file its save met gone.
  test("a tab still at the path is marked missing its file, with its text", async () => {
    const f = await refusedWithItsReadOut();
    f.notThere();
    await f.saving;
    await micro();

    expect(reads()).toEqual({ path: FROM, text: "hello!", saved: "hello", missing: true, loading: false });
  });
});

describe("the watcher's check of a tab that holds unsaved text, whose read is answered after a move took the tab from its path", () => {
  /// A tab holding "hello!" over "hello" at `path`, whose file the watcher
  /// said went: its check reads the path and the read is out.
  async function checkedWithItsReadOut(path = FROM) {
    vi.useFakeTimers();
    resetLayout([fileTab({ id: "doc", path, content: "hello!", saved: "hello", savedMtimeNs: "1000000000" })]);
    let fail: (reason: unknown) => void = () => {};
    const read = vi.spyOn(api, "read").mockImplementation(() => new Promise((_, reject) => { fail = reject; }));
    scheduleMissingFileCheck("doc", path);
    await vi.advanceTimersByTimeAsync(1000);
    expect(read.mock.calls.map((call) => call[0]), "fixture: the check reads the path").toEqual([path]);
    return { read, notThere: () => fail(notFound(path)) };
  }

  afterEach(() => {
    vi.useRealTimers();
  });

  test("a tab renamed away and back before the read is answered is not marked missing by it", async () => {
    const f = await checkedWithItsReadOut();
    rekeyTabsForRename(FROM, TO);
    rekeyTabsForRename(TO, FROM);
    f.notThere();
    await micro();

    expect(reads()).toEqual({ path: FROM, text: "hello!", saved: "hello", missing: false, loading: false });
  });

  test("a read answered while the page's own move of the path is on its way marks nothing, and the move's end asks again", async () => {
    const f = await checkedWithItsReadOut();
    ownMoveIsOut([FROM], true);
    f.notThere();
    await micro();
    const during = reads();
    ownMoveIsOut([FROM], false);
    await micro();
    f.notThere();
    await micro();

    expect({ during, asked: f.read.mock.calls.map((call) => call[0]), after: reads() }).toEqual({
      during: { path: FROM, text: "hello!", saved: "hello", missing: false, loading: false },
      asked: [FROM, FROM],
      after: { path: FROM, text: "hello!", saved: "hello", missing: true, loading: false },
    });
  });

  // A draft saved to the workspace leaves its path with no file: the tab
  // follows it to the file it became, keeping its text.
  test("a draft's tab that followed its promotion before the read is answered is not marked missing by it", async () => {
    const draft = draftClientPath({ path: "untitled/draft.md", draft_id: "v1:abc" });
    const f = await checkedWithItsReadOut(draft);
    followPromotedDraft(draft, "notes/promoted.md");
    f.notThere();
    await micro();

    expect(reads()).toEqual({ path: "notes/promoted.md", text: "hello!", saved: "hello", missing: false, loading: false });
  });

  // A guard: a tab still at the path is missing the file the watcher said went.
  test("a tab still at the path is marked missing its file, with its text", async () => {
    const f = await checkedWithItsReadOut();
    f.notThere();
    await micro();

    expect(reads()).toEqual({ path: FROM, text: "hello!", saved: "hello", missing: true, loading: false });
  });
});
