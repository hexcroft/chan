// @vitest-environment jsdom
//
// A pumped tab whose file moves on the server follows it, through the real tab, registry and sync modules. The tab keeps its hub, its pump and its text; the probe that proves the document at its new path moves the tab there in one step (its path, its rename count, the caret of its one file and its missing mark) and the edits typed meanwhile go out there, each once, with no classic write. A folder's documents each follow their own move. The commit waits while a resolution is out at the destination; a rename the follow did not make, a close or a tab reopened under the same id ends it with nothing moved. A move the server cannot verify stops the tab with words that say so. The document socket is a fake behind the transport's factory and the sync route a stub of `api.docSync`.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import "./docSyncReplica.svelte";
import { echo, errorFrame, flushFrame, hello, resume, snapshot } from "../__tests__/replicaPump";
import { blank, docSockets, type DocSocket, goLive, installDocSockets, L1, land, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { deferred } from "../__tests__/closePreflightHost";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import type { FileResponse, WorkspaceInfo } from "../api/types";
import { readCaret, recordCaret } from "./caretIndex";
import { ATTACH_RETRY_MIN_MS } from "./replica/pump";
import type { PushFrame } from "./replica/wire";
import { hubFor, pumpFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  forceReloadFromDisk,
  rekeyTabsForRename,
  renamesFollowed,
  saveTab,
  setTabContentByPerson,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const OTHER = "other-tab";
const A = "notes/a.md";
const B = "notes/b.md";
const X = "4d".repeat(16);

function moved(from: string, to: string, done: boolean): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: X, done };
}

beforeEach(() => {
  vi.useFakeTimers();
  installDocSockets();
  for (const id of [TAB, OTHER]) renamesAtStart.set(id, renamesFollowed(id));
});

afterEach(async () => {
  workspace.info = null;
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// An edit of the person's, read by the pump at the end of the turn.
async function edit(id: string, text: string): Promise<void> {
  expect(setTabContentByPerson(readTab(id)!, text)).toBe("applied");
  await turns();
}

/// The renames each tab id has followed when a test begins: the count is kept by id across tabs of the same id.
const renamesAtStart = new Map<string, number>();

/// The renames `id` has followed since the test began.
function renamed(id: string): number {
  return renamesFollowed(id) - (renamesAtStart.get(id) ?? 0);
}

/// The sockets opened since `from` with the path each named.
function socketsSince(from: number): string[] {
  return docSockets.slice(from).map((s) => s.param("path") ?? "");
}

/// A pumped tab at `A` whose socket is live with `hello\n`, then `hello!\n` typed, its push sent and left unanswered when the server says the file moved to `B`.
async function movedWhileTyping(): Promise<{ first: DocSocket; pushed: PushFrame }> {
  resetLayout([blank(TAB, A)]);
  await load(TAB, "hello\n");
  const first = goLive();
  await edit(TAB, "hello!\n");
  const pushed = first.lastPush();
  first.deliver(moved(A, B, false));
  await turns();
  return { first, pushed };
}

/// After `movedWhileTyping`, the lookup at `A` answered by the redirect to `B`: the probe of `B` is out.
async function toProbe(): Promise<{ pushed: PushFrame; probe: DocSocket }> {
  const { pushed } = await movedWhileTyping();
  await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
  expect(socketsSince(1)).toEqual([A]);
  lastDocSocket().deliver(hello(), moved(A, B, true));
  await turns();
  expect(socketsSince(2)).toEqual([B]);
  return { pushed, probe: lastDocSocket() };
}

describe("a pumped tab whose file moves while it is typed in", () => {
  test("follows it there: one step moves the tab, its count, its caret and its missing mark, the hub and pump stay, and every edit lands once at the new path with no classic write", async () => {
    workspace.info = { root: "/ws" } as unknown as WorkspaceInfo;
    const write = vi.spyOn(api, "write");
    const { pushed } = await movedWhileTyping();
    recordCaret(A, 3, 4);
    const hub = hubFor(TAB);
    const pump = pumpFor(TAB);
    readTab(TAB)!.fileMissing = { path: A, fragment: null };
    await edit(TAB, "hello!!\n");
    const following = { path: readTab(TAB)!.path, renames: renamed(TAB), stop: replicaReading(TAB)?.stop };

    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    expect(socketsSince(1)).toEqual([A]);
    const lookup = lastDocSocket();
    lookup.deliver(hello(), moved(A, B, true));
    await turns();
    expect(socketsSince(2)).toEqual([B]);
    const probe = lastDocSocket();
    probe.deliver(hello(), echo(pushed));
    await turns();
    const pushedAtB = probe.pushes().map((p) => p.updates.map((u) => u.seq));
    land(probe);
    await turns();
    const t = readTab(TAB)!;

    expect({
      following,
      path: t.path,
      renames: renamed(TAB),
      missing: t.fileMissing,
      caret: { from: readCaret(A), to: readCaret(B) },
      sameHub: hubFor(TAB) === hub,
      samePump: pumpFor(TAB) === pump,
      text: hubFor(TAB)!.text(),
      lookupSent: lookup.sent,
      pushedAtB,
      reading: { status: replicaReading(TAB)?.status, stop: replicaReading(TAB)?.stop },
      question: hubFor(TAB)!.replica().question,
      writes: write.mock.calls.length,
    }).toEqual({
      following: { path: A, renames: 0, stop: null },
      path: B,
      renames: 1,
      missing: null,
      caret: { from: null, to: { from: 3, to: 4 } },
      sameHub: true,
      samePump: true,
      text: "hello!!\n",
      lookupSent: [],
      pushedAtB: [[2]],
      reading: { status: "saved", stop: null },
      question: null,
      writes: 0,
    });
  });

  test("over the sync route: the lookup and the probe carry no push and ask no flush, and the commit sends the edits at the new path", async () => {
    setSocketFactory((url) => {
      if (new URL(url).pathname.endsWith("/api/doc/ws")) throw new Error("no sockets here");
      throw new Error(`unexpected socket ${url}`);
    });
    const calls: { body: Record<string, unknown>; answer: (frames: unknown[]) => void }[] = [];
    vi.spyOn(api, "docSync").mockImplementation((body) =>
      new Promise((resolve) => calls.push({ body: body as Record<string, unknown>, answer: (frames) => resolve({ status: 200, body: { frames } }) })));
    const disk = [{ type: "conflict", active: false }, flushFrame(false)];
    resetLayout([blank(TAB, A)]);
    await load(TAB, "hello\n");
    await turns();
    calls[0]!.answer([hello(), resume(1, L1), ...disk]);
    await turns();
    await edit(TAB, "hello!\n");
    const carried = calls[1]!.body.push as PushFrame;
    calls[1]!.answer([hello(), resume(1, L1), ...disk, moved(A, B, false)]);
    await turns();
    await edit(TAB, "hello!!\n");
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    expect(calls.slice(2).map((c) => c.body.path)).toEqual([A]);
    calls[2]!.answer([hello(), moved(A, B, true)]);
    await turns();
    expect(calls.slice(3).map((c) => c.body.path)).toEqual([B]);
    calls[3]!.answer([hello(), echo(carried), ...disk]);
    await turns();
    const after = calls.slice(4).map((c) => ({ path: c.body.path, seqs: (c.body.push as PushFrame | undefined)?.updates.map((u) => u.seq) }));

    expect({
      follow: calls.slice(2, 4).map((c) => ({ push: c.body.push, flush: c.body.flush })),
      path: readTab(TAB)!.path,
      renames: renamed(TAB),
      after,
    }).toEqual({
      follow: [{ push: undefined, flush: undefined }, { push: undefined, flush: undefined }],
      path: B,
      renames: 1,
      after: [{ path: B, seqs: [2] }],
    });
  });
});

describe("a folder whose documents move together", () => {
  test("each tab follows its own move to its own new path, once", async () => {
    const SUB = "notes/dir/sub/a.md";
    const TOP = "notes/dir/b.md";
    resetLayout([blank(TAB, SUB), blank(OTHER, TOP)]);
    await load(TAB, "one\n");
    const sub = goLive();
    await load(OTHER, "two\n");
    const top = goLive();
    sub.deliver(moved(SUB, "notes/dir2/sub/a.md", false));
    top.deliver(moved(TOP, "notes/dir2/b.md", false));
    await turns();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    expect(socketsSince(2).sort()).toEqual([TOP, SUB].sort());
    for (const s of docSockets.slice(2)) {
      const from = s.param("path")!;
      s.deliver(hello(), moved(from, from.replace("notes/dir/", "notes/dir2/"), true));
    }
    await turns();
    expect(socketsSince(4).sort()).toEqual(["notes/dir2/b.md", "notes/dir2/sub/a.md"]);
    for (const s of docSockets.slice(4)) s.deliver(hello(), resume(1, L1));
    await turns();

    expect({
      paths: [readTab(TAB)!.path, readTab(OTHER)!.path],
      renames: [renamed(TAB), renamed(OTHER)],
      stops: [replicaReading(TAB)?.stop, replicaReading(OTHER)?.stop],
      sockets: docSockets.length,
    }).toEqual({
      paths: ["notes/dir2/sub/a.md", "notes/dir2/b.md"],
      renames: [1, 1],
      stops: [null, null],
      sockets: 6,
    });
  });

  test("over the sync route: each tab looks its document up and probes its own new path attach-only, moves there once, and sends the edit typed meanwhile there once", async () => {
    const SUB = "notes/dir/sub/a.md";
    const TOP = "notes/dir/b.md";
    const to = (path: string) => path.replace("notes/dir/", "notes/dir2/");
    setSocketFactory((url) => {
      if (new URL(url).pathname.endsWith("/api/doc/ws")) throw new Error("no sockets here");
      throw new Error(`unexpected socket ${url}`);
    });
    const write = vi.spyOn(api, "write");
    const calls: { body: Record<string, unknown>; answer: (frames: unknown[]) => void }[] = [];
    vi.spyOn(api, "docSync").mockImplementation((body) =>
      new Promise((resolve) => calls.push({ body: body as Record<string, unknown>, answer: (frames) => resolve({ status: 200, body: { frames } }) })));
    /// The newest exchange posted for `path`.
    const lastAt = (path: string) => calls.filter((c) => c.body.path === path).at(-1)!;
    const disk = [{ type: "conflict", active: false }, flushFrame(false)];
    resetLayout([blank(TAB, SUB), blank(OTHER, TOP)]);
    await load(TAB, "one\n");
    await turns();
    lastAt(SUB).answer([hello(), resume(1, L1), ...disk]);
    await load(OTHER, "two\n");
    await turns();
    lastAt(TOP).answer([hello(), resume(1, L1), ...disk]);
    await turns();
    const carried: Record<string, PushFrame> = {};
    for (const [id, path] of [[TAB, SUB], [OTHER, TOP]] as const) {
      await edit(id, `${id}!\n`);
      carried[id] = lastAt(path).body.push as PushFrame;
      lastAt(path).answer([hello(), resume(1, L1), ...disk, moved(path, to(path), false)]);
      await turns();
      await edit(id, `${id}!!\n`);
    }
    const from = calls.length;
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    expect(calls.slice(from).map((c) => c.body.path).sort()).toEqual([TOP, SUB].sort());
    for (const path of [SUB, TOP]) lastAt(path).answer([hello(), moved(path, to(path), true)]);
    await turns();
    expect(calls.slice(from + 2).map((c) => c.body.path).sort()).toEqual([to(TOP), to(SUB)].sort());
    for (const [id, path] of [[TAB, SUB], [OTHER, TOP]] as const) lastAt(to(path)).answer([hello(), echo(carried[id]!), ...disk]);
    await turns();
    // Each path is dialed once in the follow and once after it, so each list reads as a record by path.
    const follow = Object.fromEntries(calls.slice(from, from + 4).map((c) => [c.body.path, { client: typeof c.body.client, epoch: c.body.epoch, version: c.body.version, push: c.body.push, flush: c.body.flush }]));
    const after = calls.slice(from + 4).map((c) => [c.body.path, (c.body.push as PushFrame | undefined)?.updates.map((u) => u.seq)]);

    expect({
      follow,
      paths: [readTab(TAB)!.path, readTab(OTHER)!.path],
      renames: [renamed(TAB), renamed(OTHER)],
      stops: [replicaReading(TAB)?.stop, replicaReading(OTHER)?.stop],
      texts: [hubFor(TAB)!.text(), hubFor(OTHER)!.text()],
      after: Object.fromEntries(after),
      afterCount: after.length,
      writes: write.mock.calls.length,
    }).toEqual({
      follow: Object.fromEntries([SUB, TOP, to(SUB), to(TOP)].map((path) => [path, { client: "string", epoch: L1, version: 1, push: undefined, flush: undefined }])),
      paths: [to(SUB), to(TOP)],
      renames: [1, 1],
      stops: [null, null],
      texts: [`${TAB}!!\n`, `${OTHER}!!\n`],
      after: { [to(SUB)]: [2], [to(TOP)]: [2] },
      afterCount: 2,
      writes: 0,
    });
  });
});

describe("what ends or holds a follow's commit", () => {
  test("a resolution out at the destination: the probe waits for it to be dealt with, then commits", async () => {
    resetLayout([blank(TAB, A), blank(OTHER, B)]);
    await load(TAB, "hello\n");
    const mine = goLive();
    const client = mine.param("client");
    await load(OTHER, "there\n");
    goLive();
    await edit(TAB, "hello!\n");
    const pushed = mine.lastPush();
    mine.deliver(moved(A, B, false));
    await turns();
    const out = deferred<FileResponse>();
    vi.spyOn(api, "resolveSessionConflict").mockReturnValue(out.promise);
    const reload = forceReloadFromDisk(OTHER);
    await turns();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    const lookup = docSockets.filter((s) => s.param("client") === client).at(-1)!;
    expect(lookup.param("path")).toBe(A);
    lookup.deliver(hello(), moved(A, B, true));
    await turns();
    await vi.advanceTimersByTimeAsync(5_000);
    const whileOut = docSockets.filter((s) => s.param("client") === client).map((s) => s.param("path"));
    out.resolve({ path: B, content: "there\n", mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true, max_editable_bytes: 2097152 });
    await reload;
    await turns();
    const probe = docSockets.filter((s) => s.param("client") === client).at(-1)!;
    const probed = probe.param("path");
    probe.deliver(hello(), echo(pushed));
    await turns();

    expect({ whileOut, probed, path: readTab(TAB)!.path, renames: renamed(TAB) })
      .toEqual({ whileOut: [A, A], probed: B, path: B, renames: 1 });
  });

  test("a rename the follow did not make, away and back, ends it with nothing moved", async () => {
    const { probe, pushed } = await toProbe();
    rekeyTabsForRename(A, "notes/x.md");
    rekeyTabsForRename("notes/x.md", A);
    await turns();
    probe.deliver(hello(), echo(pushed));
    await turns();

    expect({ path: readTab(TAB)!.path, renames: renamed(TAB), stop: replicaReading(TAB)?.stop, probeClosed: probe.closed, later: socketsSince(3) })
      .toEqual({ path: A, renames: 2, stop: "moved", probeClosed: true, later: [] });
  });

  test("a close of the tab and a tab reopened under its id: the old probe's answer moves nothing, and the new tab's pump is its own", async () => {
    resetLayout([blank(TAB, A)]);
    await load(TAB, "hello\n");
    goLive().deliver(moved(A, B, false));
    await turns();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    expect(socketsSince(1)).toEqual([A]);
    lastDocSocket().deliver(hello(), moved(A, B, true));
    await turns();
    expect(socketsSince(2)).toEqual([B]);
    const oldProbe = lastDocSocket();
    const oldPump = pumpFor(TAB);
    await closeTab("pane-test", TAB);
    resetLayout([blank(TAB, A)]);
    await load(TAB, "hello\n");
    const fresh = goLive();
    oldProbe.deliver(hello(), resume(1, L1));
    await turns();

    expect({ oldClosed: oldProbe.closed, path: readTab(TAB)!.path, newPump: pumpFor(TAB) !== oldPump, freshPath: fresh.param("path"), stop: replicaReading(TAB)?.stop })
      .toEqual({ oldClosed: true, path: A, newPump: true, freshPath: A, stop: null });
  });
});

describe("a move the server cannot verify", () => {
  test("stops the tab with words that say so: its Save holds with them, and its text is kept", async () => {
    await toProbe();
    lastDocSocket().deliver(hello(), errorFrame("move-unverified", "The move could not be verified."));
    await turns();
    const reading = replicaReading(TAB);
    await saveTab(readTab(TAB)!);

    expect({ stop: reading?.stop, unverified: reading?.unverified, line: readTab(TAB)!.saveError, path: readTab(TAB)!.path, text: hubFor(TAB)!.text(), later: socketsSince(3) })
      .toEqual({ stop: "moved", unverified: true, line: "live editing stopped: the move could not be verified", path: A, text: "hello!\n", later: [] });
  });

  test("a proof that fails at the destination stops the tab the same way, the tab left at its path", async () => {
    const { probe } = await toProbe();
    probe.deliver(hello(), snapshot("other\n", 1, "lineage", 0, { path: B }, "5".repeat(32)));
    await turns();

    expect({ stop: replicaReading(TAB)?.stop, unverified: replicaReading(TAB)?.unverified, path: readTab(TAB)!.path, renames: renamed(TAB), text: hubFor(TAB)!.text(), later: socketsSince(3) })
      .toEqual({ stop: "moved", unverified: true, path: A, renames: 0, text: "hello!\n", later: [] });
  });
});

describe("a pumped tab that its own pump follows elsewhere", () => {
  test("has its edits pushed once, at the new path, after a live socket there answers", async () => {
    const { probe, pushed } = await toProbe();
    probe.deliver(hello(), echo(pushed));
    await turns();
    await edit(TAB, "hello!?\n");
    const p = probe.lastPush();
    land(probe);
    await turns();

    expect({ path: readTab(TAB)!.path, seqs: p.updates.map((u) => u.seq), status: replicaReading(TAB)?.status, pushes: probe.pushes().length })
      .toEqual({ path: B, seqs: [2], status: "saved", pushes: 1 });
  });
});
