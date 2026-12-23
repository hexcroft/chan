// @vitest-environment jsdom
//
// A pumped tab whose load's read said the server's session holds a disk conflict reads conflicted from that load on, before its socket has said anything: Reload from disk asks first, with the conflict's words, over a socket that says nothing, after a hello alone and after a resume no conflict frame has followed, and a no sends nothing. An active conflict frame puts its side in the load's place, an inactive one or a conflict-free snapshot ends the conflict and the reload then goes with no question, as it does after a load whose read said no conflict. Overwrite disk names the side the load named, its time an explicit null where the read named none; the tree takes no file time from a flush frame meanwhile; a load that reseeds the tab's hub and a resume into the load carry the conflict to the pump they bind. The document socket is a fake behind the transport's factory; the resolve route is the real client over a stubbed fetch.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { hello, snapshot } from "../__tests__/replicaPump";
import { answer, blank, goLive, installDocSockets, L1, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { hubFor, pumpBindingOf, replicaReading, resetTabDocsForTests, resumeTabDoc } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  DOC_DISK_CONFLICT_BODY,
  forceReloadFromDisk,
  overwriteDiskConflict,
  registerSavedStatSink,
} from "./tabs.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
/// What the load's read says when the server's session held a disk conflict as the tab loaded.
const LOAD_CONFLICTED: Partial<FileResponse> = { disk_conflicted: true, conflict_disk_mtime_ns: "200", conflict_disk_side: "s1" };
const LOADED_SIDE = { mtimeNs: "200", side: "s1" };
const RELOAD_ASKED = { open: true, title: "Reload from disk?", label: "Use disk text (replace everyone's live edits)", message: DOC_DISK_CONFLICT_BODY };
const RELOAD_SENT = { path: PATH, action: "reload", authority_version: 1, authority_epoch: L1 };

let cleanups: (() => void)[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  for (const off of cleanups.splice(0)) off();
  if (confirmState.open) resolveConfirm(false);
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

/// A pumped tab of "hello\n" whose load's read answered with `extra`. Its socket is dialed and has said nothing.
async function loaded(extra: Partial<FileResponse>): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n", extra);
  await settle();
}

/// The conflict the tab's pump holds, as its reading says it.
function held(): { conflict: boolean | undefined; conflictDisk: unknown } {
  const reading = replicaReading(TAB);
  return { conflict: reading?.conflict, conflictDisk: reading?.conflictDisk };
}

/// The resolve route behind the real client: each request's body, answered with the disk's text. Any other request is recorded and refused.
function resolveRoute(): { bodies: unknown[]; others: string[] } {
  const seen = { bodies: [] as unknown[], others: [] as string[] };
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = String(input);
    if (!url.includes("/api/session-conflicts/resolve")) {
      seen.others.push(url);
      return new Response("", { status: 404 });
    }
    seen.bodies.push(JSON.parse(String(init?.body)));
    return new Response(JSON.stringify(answer(PATH, "disk text\n", { disk_conflicted: false, authority_version: 2 })), { status: 200 });
  });
  return seen;
}

/// Runs `choose` and answers the question it opens with `yes`; what the question was, or that none opened.
async function answering(choose: () => Promise<void>, yes: boolean): Promise<{ open: boolean; title?: string; label?: string; message?: string }> {
  const done = choose();
  await settle();
  const asked = confirmState.open
    ? { open: true, title: confirmState.title, label: confirmState.confirmLabel, message: confirmState.message }
    : { open: false };
  if (confirmState.open) resolveConfirm(yes);
  await done;
  await settle();
  return asked;
}

/// Reload from disk of the tab, a question it opens answered no: the question, what the resolve route was sent, and how many reads of the file the reload made.
async function reloadDeclined(): Promise<{ asked: unknown; bodies: unknown[]; others: string[]; reads: number; text: string | undefined }> {
  const route = resolveRoute();
  const reads = vi.mocked(api.readStream).mock.calls.length;
  const asked = await answering(() => forceReloadFromDisk(TAB), false);
  return { asked, bodies: route.bodies, others: route.others, reads: vi.mocked(api.readStream).mock.calls.length - reads, text: hubFor(TAB)?.text() };
}

const ASKED_AND_SENT_NOTHING = { asked: RELOAD_ASKED, bodies: [], others: [], reads: 0, text: "hello\n" };
const SENT_UNASKED = { asked: { open: false }, bodies: [RELOAD_SENT], others: [], reads: 0, text: "hello\n" };

describe("Reload from disk of a pumped tab whose load's read said the server holds a disk conflict", () => {
  test("asks before the tab's socket has said anything, and a no sends nothing", async () => {
    await loaded(LOAD_CONFLICTED);

    expect(await reloadDeclined()).toEqual(ASKED_AND_SENT_NOTHING);
  });

  test("asks after a hello alone, and a no sends nothing", async () => {
    await loaded(LOAD_CONFLICTED);
    lastDocSocket().deliver(hello());
    await settle();

    expect(await reloadDeclined()).toEqual(ASKED_AND_SENT_NOTHING);
  });

  test("asks after a resume that no conflict frame has followed, and a no sends nothing", async () => {
    await loaded(LOAD_CONFLICTED);
    goLive();
    await settle();

    expect(await reloadDeclined()).toEqual(ASKED_AND_SENT_NOTHING);
  });

  test("asks after an active conflict frame, whose side takes the place of the load's, and a no sends nothing", async () => {
    await loaded(LOAD_CONFLICTED);
    goLive();
    await settle();
    const before = held();
    lastDocSocket().deliver({ type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "s7" });
    await settle();

    expect({ before, after: held(), reload: await reloadDeclined() }).toEqual({
      before: { conflict: true, conflictDisk: LOADED_SIDE },
      after: { conflict: true, conflictDisk: { mtimeNs: "700", side: "s7" } },
      reload: ASKED_AND_SENT_NOTHING,
    });
  });

  test("goes with no question once an inactive conflict frame ends the conflict the load named", async () => {
    await loaded(LOAD_CONFLICTED);
    goLive();
    await settle();
    const before = held();
    lastDocSocket().deliver({ type: "conflict", active: false });
    await settle();

    expect({ before, after: held(), reload: await reloadDeclined() }).toEqual({
      before: { conflict: true, conflictDisk: LOADED_SIDE },
      after: { conflict: false, conflictDisk: null },
      reload: SENT_UNASKED,
    });
  });

  test("goes with no question once a conflict-free snapshot ends the conflict the load named", async () => {
    await loaded(LOAD_CONFLICTED);
    const before = held();
    lastDocSocket().deliver(hello(), snapshot("hello\n", 1, "first", "unknown"));
    await settle();

    expect({ before, after: held(), reload: await reloadDeclined() }).toEqual({
      before: { conflict: true, conflictDisk: LOADED_SIDE },
      after: { conflict: false, conflictDisk: null },
      reload: SENT_UNASKED,
    });
  });
});

describe("Reload from disk of a pumped tab whose load's read said no conflict", () => {
  test("goes with no question before the tab's socket has said anything", async () => {
    await loaded({ disk_conflicted: false });

    expect({ held: held(), reload: await reloadDeclined() }).toEqual({ held: { conflict: false, conflictDisk: null }, reload: SENT_UNASKED });
  });
});

describe("the disk conflict a pumped tab's load named", () => {
  test("is the tab's reading before any frame, and Overwrite disk names its side and time", async () => {
    await loaded(LOAD_CONFLICTED);
    const before = held();
    const route = resolveRoute();

    const asked = await answering(() => overwriteDiskConflict(TAB), true);

    expect({ before, asked: asked.open, bodies: route.bodies, others: route.others }).toStrictEqual({
      before: { conflict: true, conflictDisk: LOADED_SIDE },
      asked: true,
      bodies: [{ path: PATH, action: "overwrite", authority_version: 1, authority_epoch: L1, disk_mtime_ns: "200", disk_side: "s1" }],
      others: [],
    });
  });

  test("is over a file that is gone where the read named no time: the reading's time is null and Overwrite disk names an explicit null", async () => {
    await loaded({ disk_conflicted: true, conflict_disk_side: "s1" });
    const before = held();
    const route = resolveRoute();

    await answering(() => overwriteDiskConflict(TAB), true);

    expect({ before, bodies: route.bodies }).toStrictEqual({
      before: { conflict: true, conflictDisk: { mtimeNs: null, side: "s1" } },
      bodies: [{ path: PATH, action: "overwrite", authority_version: 1, authority_epoch: L1, disk_mtime_ns: null, disk_side: "s1" }],
    });
  });

  test("keeps a flush frame's time and size from the tree while it holds, and the tree takes them once an inactive frame ends it", async () => {
    const stats: unknown[] = [];
    cleanups.push(registerSavedStatSink((path, mtimeNs, size) => stats.push({ path, mtimeNs, size })));
    await loaded(LOAD_CONFLICTED);
    goLive();
    lastDocSocket().deliver({ type: "flush", dirty: true, mtime_ns: "2000", size: 6 });
    await settle();
    const during = [...stats];
    lastDocSocket().deliver({ type: "conflict", active: false }, { type: "flush", dirty: false, mtime_ns: "3000", size: 6 });
    await settle();

    expect({ during, after: stats }).toEqual({ during: [], after: [{ path: PATH, mtimeNs: "3000", size: 6 }] });
  });

  test("is held by the pump of a load that reseeds the tab's hub, and a later load whose read says no conflict starts its pump clean", async () => {
    await loaded({ disk_conflicted: false });
    const hub = hubFor(TAB);
    const first = held();
    await load(TAB, "hello\n", LOAD_CONFLICTED);
    await settle();
    const second = held();
    await load(TAB, "hello\n", { disk_conflicted: false });
    await settle();

    expect({ first, second, third: held(), sameHub: hub !== undefined && hubFor(TAB) === hub }).toEqual({
      first: { conflict: false, conflictDisk: null },
      second: { conflict: true, conflictDisk: LOADED_SIDE },
      third: { conflict: false, conflictDisk: null },
      sameHub: true,
    });
  });

  test("is carried to the pump a resume into the load binds, as the pump before it read it last", async () => {
    await loaded(LOAD_CONFLICTED);
    const t = readTab(TAB)!;
    const version = pumpBindingOf(t)!.version;
    const kept = resumeTabDoc(t, hubFor(TAB)!.replica(), version);
    const afterLoad = held();
    goLive();
    lastDocSocket().deliver({ type: "conflict", active: true, disk_side: "s2" });
    await settle();
    const heard = resumeTabDoc(readTab(TAB)!, hubFor(TAB)!.replica(), version);
    const afterFrame = held();
    goLive();
    lastDocSocket().deliver({ type: "conflict", active: false });
    await settle();
    const ended = resumeTabDoc(readTab(TAB)!, hubFor(TAB)!.replica(), version);

    expect({ answers: [kept, heard, ended], afterLoad, afterFrame, afterEnd: held() }).toStrictEqual({
      answers: ["resumed", "resumed", "resumed"],
      afterLoad: { conflict: true, conflictDisk: LOADED_SIDE },
      afterFrame: { conflict: true, conflictDisk: { mtimeNs: null, side: "s2" } },
      afterEnd: { conflict: false, conflictDisk: null },
    });
  });
});
