// @vitest-environment jsdom
//
// A pumped tab's disk conflict resolved through the tab module: Overwrite disk is asked and sent by the pump's reading alone, never by a flag a load or an answer left on the tab, and names the replica's base with the disk side the pump heard last, its time an explicit null where the conflict's frame named none. A refusal over a stale choice asks again over the side the read names, which the pump takes; a read never starts a conflict the pump has not heard. Use disk text reloads through the resolve route naming no disk side. While a resolution is out the pump sends nothing, and its answer never reaches the tab's text. A conflict two tabs of one path hear end with no snapshot clears on both at once, while the error of the save it held keeps both unsaved until a clean flush saves them and names the file's time. The document socket is a fake behind the transport's factory; the resolve route is the real client over a stubbed fetch where the request body is checked.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { deferred } from "../__tests__/closePreflightHost";
import { answer, blank, type DocSocket, docSockets, goLive, installDocSockets, L1, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { hubFor, replicaBase, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  DOC_DISK_CONFLICT_BODY,
  forceReloadFromDisk,
  isDirty,
  overwriteDiskConflict,
  registerSavedStatSink,
  setTabContentByPerson,
} from "./tabs.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const OVERWRITE_TITLE = "Choose the live document or the disk file";
const OVERWRITE_LABEL = "Overwrite disk (revert external edits)";
const ASKED_AGAIN = `${PATH} changed after Overwrite disk was chosen, and nothing was written. ${DOC_DISK_CONFLICT_BODY}`;
const STALE = () => new ApiError(409, "stale", { code: "stale_resolution" });
/// What the server answers a save it cannot write while a conflict holds.
const CONFLICT_FLUSH_ERROR = "the file changed on disk and conflicts with this text; nothing is written until the conflict is resolved";

let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  notes = [];
  setNotifyHandler((m) => notes.push(m));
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

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

/// A pumped tab of "hello\n" whose socket is live, the load's read answering with `extra`, and then `frames` on that socket.
async function pumped(extra: Partial<FileResponse>, ...frames: unknown[]): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n", extra);
  goLive();
  lastDocSocket().deliver(...frames);
  await settle();
}

/// What the load's read says when the server's session held a disk conflict as the tab loaded.
const LOAD_CONFLICTED: Partial<FileResponse> = { disk_conflicted: true, conflict_disk_mtime_ns: "200", conflict_disk_side: "s1" };

/// The resolve route behind the real client: each request's body, answered by `reply`. Any other request fails the test.
function resolveRoute(reply: () => Response | Promise<Response>): { bodies: unknown[]; others: string[] } {
  const seen = { bodies: [] as unknown[], others: [] as string[] };
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = String(input);
    if (!url.includes("/api/session-conflicts/resolve")) {
      seen.others.push(url);
      return new Response("", { status: 404 });
    }
    seen.bodies.push(JSON.parse(String(init?.body)));
    return reply();
  });
  return seen;
}

function answered(content: string, extra: Partial<FileResponse> = {}): Response {
  return new Response(JSON.stringify(answer(PATH, content, { disk_conflicted: false, ...extra })), { status: 200 });
}

/// Runs `choose`, answers its first question with yes, and lets it end; what the question was.
async function yesTo(choose: () => Promise<void>): Promise<{ open: boolean; title: string; label: string; message: string }> {
  const done = choose();
  await settle();
  const asked = { open: confirmState.open, title: confirmState.title, label: confirmState.confirmLabel, message: confirmState.message };
  if (confirmState.open) resolveConfirm(true);
  await done;
  await settle();
  return asked;
}

describe("Overwrite disk of a pumped tab", () => {
  test("is asked by its pump's conflict alone, and sends the replica's base with the side the pump heard, its time an explicit null where the frame named none, and no text", async () => {
    await pumped({}, { type: "conflict", active: true, disk_side: "s2" });
    const read = vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "hello\n", { disk_conflicted: true, conflict_disk_mtime_ns: "900", conflict_disk_side: "from-read" }));
    const write = vi.spyOn(api, "write");
    const route = resolveRoute(() => answered("hello\n"));

    const asked = await yesTo(() => overwriteDiskConflict(TAB));

    expect({ asked, reads: read.mock.calls.length, writes: write.mock.calls.length, bodies: route.bodies, others: route.others }).toEqual({
      asked: { open: true, title: OVERWRITE_TITLE, label: OVERWRITE_LABEL, message: DOC_DISK_CONFLICT_BODY },
      reads: 0,
      writes: 0,
      bodies: [{ path: PATH, action: "overwrite", authority_version: 1, authority_epoch: L1, disk_mtime_ns: null, disk_side: "s2" }],
      others: [],
    });
  });

  test("names the side its pump heard last, never the one its load's read named", async () => {
    await pumped(LOAD_CONFLICTED, { type: "conflict", active: true, disk_side: "s2" });
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "hello\n"));

    await yesTo(() => overwriteDiskConflict(TAB));

    expect(resolve.mock.calls).toEqual([[PATH, "overwrite", { version: 1, epoch: L1, diskMtimeNs: null, diskSide: "s2" }]]);
  });

  test("whose pump holds no conflict asks nothing and sends nothing, whatever its load's read said", async () => {
    await pumped(LOAD_CONFLICTED, { type: "conflict", active: false });
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "hello\n"));

    const asked = await yesTo(() => overwriteDiskConflict(TAB));

    expect({ asked: asked.open, resolves: resolve.mock.calls.length }).toEqual({ asked: false, resolves: 0 });
  });

  test("whose pump stopped asks nothing and sends nothing, whatever its load's read said", async () => {
    await pumped(LOAD_CONFLICTED, { type: "conflict", active: true, disk_mtime_ns: "200", disk_side: "s1" }, { type: "moved" });
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "hello\n"));

    const asked = await yesTo(() => overwriteDiskConflict(TAB));

    expect({ stop: replicaReading(TAB)?.stop, conflict: replicaReading(TAB)?.conflict, asked: asked.open, resolves: resolve.mock.calls.length })
      .toEqual({ stop: "moved", conflict: true, asked: false, resolves: 0 });
  });

  test("whose conflict ends while its question is open sends nothing at the yes", async () => {
    await pumped({}, { type: "conflict", active: true, disk_mtime_ns: "200", disk_side: "s1" });
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "hello\n"));

    const done = overwriteDiskConflict(TAB);
    await settle();
    const asked = confirmState.open;
    lastDocSocket().deliver({ type: "conflict", active: false });
    await settle();
    resolveConfirm(true);
    await done;
    await settle();

    expect({ asked, resolves: resolve.mock.calls.length }).toEqual({ asked: true, resolves: 0 });
  });

  test("refused as stale is asked again over the side the read names, and the yes names that side", async () => {
    await pumped({}, { type: "conflict", active: true, disk_mtime_ns: "200", disk_side: "s1" });
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValueOnce(STALE()).mockResolvedValue(answer(PATH, "hello\n"));
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "hello\n", { disk_conflicted: true, conflict_disk_mtime_ns: "300", conflict_disk_side: "s3" }));

    const done = overwriteDiskConflict(TAB);
    await settle();
    const first = confirmState.open;
    resolveConfirm(true);
    await settle();
    // The socket the pump dials once the refused request's hold ends is never answered, so only the read can name the newer side.
    const again = { open: confirmState.open, title: confirmState.title, message: confirmState.message };
    resolveConfirm(true);
    await done;
    await settle();

    expect({ first, again, sent: resolve.mock.calls.map((c) => c[2]) }).toEqual({
      first: true,
      again: { open: true, title: OVERWRITE_TITLE, message: ASKED_AGAIN },
      sent: [{ version: 1, epoch: L1, diskMtimeNs: "200", diskSide: "s1" }, { version: 1, epoch: L1, diskMtimeNs: "300", diskSide: "s3" }],
    });
  });

  test("refused as stale where the read finds the conflict over asks nothing more and says so", async () => {
    await pumped({}, { type: "conflict", active: true, disk_mtime_ns: "200", disk_side: "s1" });
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValueOnce(STALE());
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "hello\n", { disk_conflicted: false }));

    const asked = await yesTo(() => overwriteDiskConflict(TAB));

    expect({ asked: asked.open, resolves: resolve.mock.calls.length, asking: confirmState.open, said: notes.at(-1) }).toEqual({
      asked: true,
      resolves: 1,
      asking: false,
      said: `Overwrite disk was not applied: ${PATH} changed after it was chosen, and its conflict with the disk is over.`,
    });
  });

  test("holds the tab's edits typed while its request is out, never takes the answer's text, and sends them over a fresh attach", async () => {
    await pumped({}, { type: "conflict", active: true, disk_side: "s1" });
    const write = vi.spyOn(api, "write");
    const out = deferred<FileResponse>();
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockReturnValue(out.promise);

    const done = overwriteDiskConflict(TAB);
    await settle();
    resolveConfirm(true);
    await settle();
    const sockets = docSockets.length;
    expect(setTabContentByPerson(readTab(TAB)!, "typed while out\n")).toBe("applied");
    await settle();
    const whileOut = {
      sent: resolve.mock.calls.length,
      pushes: docSockets.reduce((n, s) => n + s.pushes().length, 0),
      open: docSockets.filter((s) => !s.closed).length,
    };
    out.resolve(answer(PATH, "server text\n", { disk_conflicted: false }));
    await done;
    await settle();
    const answeredText = hubFor(TAB)!.text();
    const dialed = docSockets.length - sockets;
    goLive();
    await settle();

    expect({ whileOut, answeredText, dialed, pushed: lastDocSocket().pushes().length, writes: write.mock.calls.length }).toEqual({
      whileOut: { sent: 1, pushes: 0, open: 0 },
      answeredText: "typed while out\n",
      dialed: 1,
      pushed: 1,
      writes: 0,
    });
  });
});

describe("Use disk text of a pumped tab in disk conflict", () => {
  test("asks with the conflict's words and reloads through the resolve route naming no disk side and no text", async () => {
    await pumped({}, { type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "s1" });
    const route = resolveRoute(() => answered("disk text\n", { authority_version: 2 }));

    const asked = await yesTo(() => forceReloadFromDisk(TAB));

    expect({ asked, bodies: route.bodies, others: route.others }).toEqual({
      asked: { open: true, title: "Reload from disk?", label: "Use disk text (replace everyone's live edits)", message: DOC_DISK_CONFLICT_BODY },
      bodies: [{ path: PATH, action: "reload", authority_version: 1, authority_epoch: L1 }],
      others: [],
    });
  });
});

describe("a read's disk side", () => {
  test("starts no conflict a pump has not heard", async () => {
    await pumped({});
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValueOnce(STALE());
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "hello\n", { disk_conflicted: true, conflict_disk_mtime_ns: "900", conflict_disk_side: "s9" }));

    const done = forceReloadFromDisk(TAB);
    await settle();
    // The Reload refused, its question is asked again over the read, which named a conflict.
    const askedAgain = confirmState.open;
    resolveConfirm(false);
    await done;
    await settle();

    expect({ askedAgain, conflict: replicaReading(TAB)?.conflict, disk: replicaReading(TAB)?.conflictDisk }).toEqual({
      askedAgain: true,
      conflict: false,
      disk: null,
    });
  });
});

describe("a disk conflict two pumped tabs of one path hear end with no snapshot", () => {
  test("clears on both at once, the held save's error keeps both unsaved, and the clean flush alone saves both and names the file's time, with no snapshot, read, write or redial", async () => {
    const stats: unknown[] = [];
    onTestFinished(registerSavedStatSink((path, mtimeNs, size) => stats.push({ path, mtimeNs, size })));
    const ids = ["writer", "observer"];
    resetLayout(ids.map((id) => blank(id)));
    const sockets: DocSocket[] = [];
    for (const id of ids) {
      await load(id, "hello\n");
      sockets.push(goLive());
    }
    await settle();
    const read = vi.spyOn(api, "read");
    const reload = vi.spyOn(api, "readStream");
    const loads = reload.mock.calls.length;
    const write = vi.spyOn(api, "write");
    const tabs = () => ids.map((id) => ({ conflict: replicaReading(id)?.conflict, status: replicaReading(id)?.status, dirty: isDirty(readTab(id)!) }));

    for (const s of sockets) {
      s.deliver(
        { type: "conflict", active: true, disk_mtime_ns: "5000", disk_side: "d1" },
        { type: "flush", dirty: true, mtime_ns: "2000", size: 6 },
        { type: "flush", dirty: true, error: CONFLICT_FLUSH_ERROR },
      );
    }
    await settle();
    const conflicted = { tabs: tabs(), stats: [...stats] };
    for (const s of sockets) s.deliver({ type: "conflict", active: false });
    await settle();
    const cleared = { tabs: tabs(), stats: [...stats] };
    for (const s of sockets) s.deliver({ type: "flush", dirty: false, mtime_ns: "6000", size: 6 });
    await settle();

    const unsaved = { conflict: false, status: "unsaved", dirty: true };
    const fresh = { path: PATH, mtimeNs: "6000", size: 6 };
    expect({
      conflicted,
      cleared,
      flushed: { tabs: tabs(), stats },
      held: ids.map((id, i) => ({ text: hubFor(id)!.text(), base: replicaBase(id), attached: hubFor(id)!.replica().attachedClient === sockets[i]!.param("client") })),
      sockets: docSockets.map((s) => ({ snapshot: s.param("snapshot"), closed: s.closed, sent: s.sent.length })),
      reads: read.mock.calls.length,
      reloads: reload.mock.calls.length - loads,
      writes: write.mock.calls.length,
    }).toEqual({
      conflicted: { tabs: [{ ...unsaved, conflict: true }, { ...unsaved, conflict: true }], stats: [] },
      cleared: { tabs: [unsaved, unsaved], stats: [] },
      flushed: { tabs: [{ conflict: false, status: "saved", dirty: false }, { conflict: false, status: "saved", dirty: false }], stats: [fresh, fresh] },
      held: [{ text: "hello\n", base: { epoch: L1, version: 1 }, attached: true }, { text: "hello\n", base: { epoch: L1, version: 1 }, attached: true }],
      sockets: [{ snapshot: null, closed: false, sent: 0 }, { snapshot: null, closed: false, sent: 0 }],
      reads: 0,
      reloads: 0,
      writes: 0,
    });
  });
});
