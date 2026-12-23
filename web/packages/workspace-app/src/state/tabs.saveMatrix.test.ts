// @vitest-environment jsdom
//
// Every path that saves a tab's text, run on a pumped tab, with no live-sync key stored, at three points of its life: before its first attach is answered, while a push of its edit is out with no answer, and after a socket that lost such an answer was dialed again and resumed. None writes the text whole. A Save, by any of its routes, is one exchange on the sync route that asks for a flush, attaching only where nothing proves where the server stands and carrying the next edits otherwise, and the socket is dialed again at once after it. Autosave is the pump's own push, and a close or the release of a close's hold saves nothing of its own. Save here is the one exclusive create, carrying all of the tab's text; Overwrite disk and Use disk text name the replica's base and, for Overwrite only, the disk side the pump heard, with no text. Through the real tab, registry and sync modules in a page with Web Locks, with the document socket a fake behind the transport's factory, the sync route a fake server behind `api.docSync`, and the resolve route the real client over a stubbed fetch.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
// The close controller, which the app's store loads at startup: a close finds it loaded, as it does in the app.
import "./closePreflight.svelte";
import { diskState, echo, errorFrame, flushFrame, hello, pushOk, resume } from "../__tests__/replicaPump";
import { answer, blank, docSockets, installDocSockets, L1, load, PATH, turns, type DocSocket } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { installRecoveryCopies } from "./recoveryCopies.svelte";
import { WS_RETRY_MIN_MS, type SyncBody, type SyncReply } from "./replica/pump";
import type { PushFrame, UpdateJson } from "./replica/wire";
import { hubFor, pumpBindingOf, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  forceReloadFromDisk,
  holdClassicWrites,
  overwriteDiskConflict,
  releaseClassicWrites,
  saveMissingReplicaHere,
  saveMissingTabHere,
  saveTab,
  saveTabEdits,
  scheduleAutosave,
  setTabContentByPerson,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const PANE = "pane-test";
const DISK = "hello\n";
const TYPED = "hello!\n";

let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  setNotifyHandler(() => {});
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecoveryCopies();
  resetLayout([blank(TAB)]);
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  flushSync();
  await turns();
}

/// The server behind the sync route: it holds the entries past the load's version 1 that it took, a lost socket push's included where the test says so. Each request is answered as the route does: its attach's resume with the entries held past the version it names, the resume's disk state, the echo and `push-ok` of the push it carries, which the server takes, and the forced final flush, clean, where it asks for one.
class SyncServer {
  readonly log: UpdateJson[] = [];
  readonly bodies: SyncBody[] = [];
  /// While set, each request waits for `release`, oldest first.
  holding = false;
  readonly #waiting: Array<() => void> = [];

  /// The server took `p`, whatever became of its answer.
  took(p: PushFrame): void {
    this.log.push(...p.updates);
  }

  request(body: SyncBody): Promise<SyncReply> {
    this.bodies.push(structuredClone(body));
    if (!this.holding) return Promise.resolve(this.answer(body));
    return new Promise((resolve) => this.#waiting.push(() => resolve(this.answer(body))));
  }

  /// Answers the oldest request still waiting.
  release(): void {
    this.#waiting.shift()?.();
  }

  answer(body: SyncBody): SyncReply {
    const at = body.version ?? 1;
    const frames: unknown[] = [hello(), resume(at, L1, this.log.slice(at - 1)), ...diskState()];
    if (body.push !== undefined) {
      const head = 1 + this.log.length;
      this.log.push(...body.push.updates);
      frames.push(echo({ ...body.push, version: head }), pushOk(head + body.push.updates.length));
    }
    if (body.flush === true) frames.push(flushFrame(false));
    return { status: 200, body: { frames } };
  }

  /// What each request asked: the version its attach named, the numbers of the push it carried (null for none) and whether it asked for a flush.
  asked(): Array<{ version: number | undefined; push: number[] | null; flush: boolean }> {
    return this.bodies.map((b) => ({ version: b.version, push: b.push?.updates.map((u) => u.seq ?? -1) ?? null, flush: b.flush === true }));
  }
}

/// Every request a path could write the tab's text by, from here on: whole-text writes, creates, the sync route (answered by `server`) and the resolve route, whose bodies are kept as sent.
function spies(server: SyncServer) {
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
  const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
  vi.spyOn(api, "docSync").mockImplementation((body) => server.request(body as SyncBody));
  const resolves: unknown[] = [];
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = String(input);
    if (!url.includes("/api/session-conflicts/resolve")) return new Response("", { status: 404 });
    resolves.push(JSON.parse(String(init?.body)));
    return new Response(JSON.stringify(answer(PATH, DISK, { disk_conflicted: false })), { status: 200 });
  });
  return {
    writes: () => write.mock.calls.map((call) => [call[0], call[1]]),
    creates: () => create.mock.calls.map((call) => [...call]),
    resolves: () => resolves,
  };
}

function tab() {
  return readTab(TAB)!;
}

function hubText(): string | null {
  return hubFor(TAB)?.text() ?? null;
}

/// Every push the tab's document sockets carried, as the numbers each named.
function pushes(): number[][] {
  return docSockets.flatMap((s) => s.pushes()).map((p) => p.updates.map((u) => u.seq ?? -1));
}

/// Lets the fake clock run `ms` in steps, as a page's timers would.
async function wait(ms: number): Promise<void> {
  for (let spent = 0; spent < ms; spent += 100) await vi.advanceTimersByTimeAsync(100);
  await settle();
}

/// Runs `run` and lets it end within two seconds of the fake clock; whether it ended, with its value.
async function ended<T>(run: Promise<T>): Promise<{ ended: boolean; value: T | undefined }> {
  let out: { ended: boolean; value: T | undefined } = { ended: false, value: undefined };
  void run.then((value) => (out = { ended: true, value }), () => (out = { ended: true, value: undefined }));
  await settle();
  for (let spent = 0; !out.ended && spent < 2_000; spent += 100) await vi.advanceTimersByTimeAsync(100);
  await settle();
  return out;
}

type Phase = "before attach" | "push in doubt" | "after reconnect";
const PHASES: Phase[] = ["before attach", "push in doubt", "after reconnect"];

/// Where the tab stands as a path runs, for the expectation: whether it is pumped, how many document sockets were dialed and how many pushes went out.
interface Stand {
  pumped: boolean;
  sockets: number;
  pushes: number;
}

/// Loads DISK into the tab and brings it to `phase` with TYPED typed: unsent before the first attach is answered; sent, and taken by the server, with no answer, on a live socket; or sent, its answer lost with its socket, and settled by the resume of the socket dialed again, which is live. Each step is one a page without a pump goes through without failing, so what such a page does is read by the expectation alone.
async function bring(phase: Phase, server: SyncServer): Promise<Stand> {
  await load(TAB, DISK);
  await settle();
  const first = docSockets.at(-1);
  if (phase !== "before attach") first?.deliver(hello(), resume(1, L1), ...diskState());
  await settle();
  setTabContentByPerson(tab(), TYPED);
  await settle();
  const sent = first?.pushes().at(-1);
  if (phase !== "before attach" && sent !== undefined) server.took(sent);
  if (phase === "after reconnect") {
    first?.onclose?.({ code: 1006 });
    await settle();
    await vi.advanceTimersByTimeAsync(WS_RETRY_MIN_MS);
    await settle();
    const next = docSockets.at(-1);
    if (next !== first && sent !== undefined) next?.deliver(hello(), echo(sent), ...diskState());
    await settle();
  }
  return { pumped: pumpBindingOf(tab()) !== null, sockets: docSockets.length, pushes: pushes().length };
}

/// The stand `phase` leaves a pumped tab in.
function stood(phase: Phase): Stand {
  return { pumped: true, sockets: phase === "after reconnect" ? 2 : 1, pushes: phase === "before attach" ? 0 : 1 };
}

/// The live socket's state after a path ran: how many sockets were dialed since the phase, and whether the newest is open while every earlier one is closed.
function dialedSince(before: number): { dialed: number; newestOpen: boolean; earlierClosed: boolean } {
  const newest = docSockets.at(-1);
  return {
    dialed: docSockets.length - before,
    newestOpen: newest !== undefined && !newest.closed,
    earlierClosed: docSockets.slice(0, -1).every((s: DocSocket) => s.closed),
  };
}

describe("autosave of a pumped tab", () => {
  test.each(PHASES)("%s: the classic debounce writes nothing and asks the server for nothing; only the pump pushes, once per edit", async (phase) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bring(phase, server);
    if (phase === "after reconnect") {
      setTabContentByPerson(tab(), "hello!!\n");
      await settle();
    }

    scheduleAutosave(PANE, TAB);
    await wait(1_000);

    expect({ stand, writes: out.writes(), creates: out.creates(), syncs: server.asked(), pushes: pushes() }).toEqual({
      stand: stood(phase),
      writes: [],
      creates: [],
      syncs: [],
      pushes: { "before attach": [], "push in doubt": [[1]], "after reconnect": [[1], [2]] }[phase],
    });
  });
});

describe("the release of a close's hold on a pumped tab", () => {
  test.each(PHASES)("%s: arms no autosave and writes nothing", async (phase) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bring(phase, server);
    holdClassicWrites("op-hold", [tab().tabLifetimeId]);
    const timers = vi.getTimerCount();

    releaseClassicWrites("op-hold");
    const armed = vi.getTimerCount() - timers;
    await wait(1_000);

    expect({ stand, armed, writes: out.writes(), creates: out.creates(), syncs: server.asked() }).toEqual({
      stand: stood(phase), armed: 0, writes: [], creates: [], syncs: [],
    });
  });
});

/// What one Save of the tab asks before it answers, in each phase: the version its attach names and the edits it carries. Before the first attach and while a push is in doubt nothing proves where the server stands, so it attaches only; after the reconnect it carries the edit typed as it drains.
const SAVE_ASKS: Record<Phase, { version: number; push: number[] | null; flush: boolean }> = {
  "before attach": { version: 1, push: null, flush: true },
  "push in doubt": { version: 1, push: null, flush: true },
  "after reconnect": { version: 2, push: [2], flush: true },
};

/// Before the first attach the Save's attach takes no edit, so the edit stays unconfirmed until the socket the Save dials pushes it; otherwise the Save settles everything.
const SAVE_STATUS: Record<Phase, string> = { "before attach": "unsaved", "push in doubt": "saved", "after reconnect": "saved" };

/// After the reconnect, the person's edit reaches the tab as the Save drains its input, so the Save, not an automatic push, carries it.
function typeAtDrain(phase: Phase): void {
  if (phase !== "after reconnect") return;
  const hub = hubFor(TAB);
  if (hub === undefined) return;
  const drain = hub.drainInput.bind(hub);
  vi.spyOn(hub, "drainInput").mockImplementationOnce(() => {
    setTabContentByPerson(tab(), "hello!!\n");
    drain();
  });
}

describe("an explicit Save of a pumped tab", () => {
  test.each(PHASES.flatMap((phase) => [
    [phase, "Save", () => saveTab(tab())] as const,
    [phase, "Save that answers whether the tab is saved", () => saveTabEdits(tab())] as const,
  ]))("%s, %s: one flush exchange, attaching only where nothing proves the server's position, then the socket dialed again; nothing written whole", async (phase, _route, run) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bring(phase, server);
    typeAtDrain(phase);
    const before = docSockets.length;

    const done = await ended(run() as Promise<unknown>);

    expect({
      stand, ended: done.ended, writes: out.writes(), creates: out.creates(), syncs: server.asked(), socket: dialedSince(before),
      status: replicaReading(TAB)?.status ?? null, asked: confirmState.open,
    }).toEqual({
      stand: stood(phase), ended: true, writes: [], creates: [], syncs: [SAVE_ASKS[phase]], socket: { dialed: 1, newestOpen: true, earlierClosed: true },
      status: SAVE_STATUS[phase], asked: false,
    });
  });

  /// What the second Save asks once the first is answered: the edit the first could not carry, now that its answer proved where the server stands, or nothing past the head the first left.
  const AGAIN_ASKS: Record<Phase, { version: number; push: number[] | null; flush: boolean }> = {
    "before attach": { version: 1, push: [1], flush: true },
    "push in doubt": { version: 2, push: null, flush: true },
    "after reconnect": { version: 3, push: null, flush: true },
  };

  test.each(PHASES)("%s, pressed again twice while its exchange is out: the presses wait for its answer and join one exchange of their own, then the socket is dialed again", async (phase) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bring(phase, server);
    typeAtDrain(phase);
    const before = docSockets.length;
    server.holding = true;

    const first = saveTab(tab());
    await settle();
    const again = Promise.all([saveTab(tab()), saveTab(tab())]);
    await settle();
    const whileOut = server.asked().length;
    server.release();
    await settle();
    const afterFirst = server.asked().length;
    server.release();
    const done = await ended(Promise.all([first, again]));

    expect({
      stand, whileOut, afterFirst, ended: done.ended, writes: out.writes(), creates: out.creates(), syncs: server.asked(), socket: dialedSince(before),
    }).toEqual({
      stand: stood(phase), whileOut: 1, afterFirst: 2, ended: true, writes: [], creates: [], syncs: [SAVE_ASKS[phase], AGAIN_ASKS[phase]],
      socket: { dialed: 1, newestOpen: true, earlierClosed: true },
    });
  });
});

describe("a close of a pumped tab that holds an unconfirmed edit", () => {
  test.each(PHASES)("%s: saves nothing of its own and asks; a cancel keeps the tab and its text", async (phase) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bring(phase, server);
    if (phase === "after reconnect") {
      setTabContentByPerson(tab(), "hello!!\n");
      await settle();
    }

    const closing = closeTab(PANE, TAB);
    for (let i = 0; i < 40 && !confirmState.open; i += 1) await vi.advanceTimersByTimeAsync(100);
    const asked = confirmState.open;
    if (asked) resolveConfirm(false);
    const done = await ended(closing);

    expect({ stand, asked, ended: done.ended, writes: out.writes(), creates: out.creates(), syncs: server.asked(), open: readTab(TAB) !== undefined, text: hubText() }).toEqual({
      stand: stood(phase), asked: true, ended: true, writes: [], creates: [], syncs: [], open: true,
      text: phase === "after reconnect" ? "hello!!\n" : TYPED,
    });
  });
});

/// Brings the tab to `phase` with its file gone: before the first attach the server refuses the attach and a read of the path finds no file; otherwise the server says the file was removed.
async function bringGone(phase: Phase, server: SyncServer): Promise<Stand> {
  if (phase === "before attach") vi.spyOn(api, "probeFile").mockResolvedValue("absent");
  const stand = await bring(phase, server);
  const live = docSockets.at(-1);
  if (phase === "before attach") live?.deliver(hello(), errorFrame("attach-failed"));
  else live?.deliver({ type: "removed" });
  await settle();
  return stand;
}

describe("Save here of a pumped tab whose file is gone", () => {
  test.each(PHASES)("%s: one exclusive create carrying all of the tab's text, and nothing written whole", async (phase) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bringGone(phase, server);
    const missing = replicaReading(TAB)?.missing ?? false;
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, TYPED));

    const done = await ended(saveMissingReplicaHere(TAB));

    expect({ stand, missing, result: done.value, writes: out.writes(), creates: out.creates(), syncs: server.asked() }).toEqual({
      stand: stood(phase), missing: true, result: { kind: "verified" }, writes: [], creates: [[PATH, false, TYPED]], syncs: [],
    });
  });

  test.each(PHASES)("%s: the classic Save here leaves it to the pump's own, sending nothing", async (phase) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bringGone(phase, server);
    tab().fileMissing = { path: PATH, fragment: null };
    const read = vi.spyOn(api, "read");

    await ended(saveMissingTabHere(TAB));

    expect({ stand, writes: out.writes(), creates: out.creates(), reads: read.mock.calls.length, syncs: server.asked(), text: hubText() }).toEqual({
      stand: stood(phase), writes: [], creates: [], reads: 0, syncs: [], text: TYPED,
    });
  });
});

/// Brings the tab to `phase` with a disk conflict its pump heard where a socket answered: on the live socket before the edit, with no time named, or on the resume of the reconnect, naming the disk side's time. Before the first attach no word of the server has come, so the pump has heard none.
async function bringConflicted(phase: Phase, server: SyncServer): Promise<Stand> {
  await load(TAB, DISK, { disk_conflicted: true, conflict_disk_mtime_ns: "100", conflict_disk_side: "from-load" });
  await settle();
  const first = docSockets.at(-1);
  if (phase !== "before attach") first?.deliver(hello(), resume(1, L1), { type: "conflict", active: true, disk_side: "s1" }, flushFrame(false));
  await settle();
  setTabContentByPerson(tab(), TYPED);
  await settle();
  const sent = first?.pushes().at(-1);
  if (phase !== "before attach" && sent !== undefined) server.took(sent);
  if (phase === "after reconnect") {
    first?.onclose?.({ code: 1006 });
    await settle();
    await vi.advanceTimersByTimeAsync(WS_RETRY_MIN_MS);
    await settle();
    const next = docSockets.at(-1);
    if (next !== first && sent !== undefined) next?.deliver(hello(), echo(sent), { type: "conflict", active: true, disk_mtime_ns: "200", disk_side: "s2" }, flushFrame(false));
    await settle();
  }
  return { pumped: pumpBindingOf(tab()) !== null, sockets: docSockets.length, pushes: pushes().length };
}

/// Runs `choose`, answering each question it asks with yes; the titles asked.
async function yesTo(choose: () => Promise<void>): Promise<string[]> {
  const done = choose();
  const titles: string[] = [];
  for (let i = 0; i < 5; i += 1) {
    await settle();
    if (!confirmState.open) break;
    titles.push(confirmState.title);
    resolveConfirm(true);
  }
  await done;
  await settle();
  return titles;
}

describe("Overwrite disk of a pumped tab", () => {
  const ASKED = "Choose the live document or the disk file";

  test.each([
    ["push in doubt", { path: PATH, action: "overwrite", authority_version: 1, authority_epoch: L1, disk_mtime_ns: null, disk_side: "s1" }],
    ["after reconnect", { path: PATH, action: "overwrite", authority_version: 2, authority_epoch: L1, disk_mtime_ns: "200", disk_side: "s2" }],
  ] as const)("%s: names the replica's base and the disk side the pump heard, its time null where the frame named none, and no text; nothing written whole", async (phase, body) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bringConflicted(phase, server);

    const asked = await yesTo(() => overwriteDiskConflict(TAB));

    expect({ stand, asked, resolves: out.resolves(), writes: out.writes(), creates: out.creates() }).toEqual({
      stand: stood(phase), asked: [ASKED], resolves: [body], writes: [], creates: [],
    });
  });

  test("before attach: the pump has heard no conflict, so nothing is asked or sent, whatever the load's read said; nothing written whole", async () => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bringConflicted("before attach", server);

    const asked = await yesTo(() => overwriteDiskConflict(TAB));

    expect({ stand, asked, resolves: out.resolves(), writes: out.writes(), creates: out.creates() }).toEqual({
      stand: stood("before attach"), asked: [], resolves: [], writes: [], creates: [],
    });
  });
});

describe("Use disk text of a pumped tab", () => {
  test.each([
    ["before attach", [{ path: PATH, action: "reload", authority_version: 1, authority_epoch: L1 }], { reads: 0 }],
    ["push in doubt", [{ path: PATH, action: "reload", authority_version: 1, authority_epoch: L1 }], { reads: 0 }],
    ["after reconnect", [{ path: PATH, action: "reload", authority_version: 2, authority_epoch: L1 }], { reads: 0 }],
  ] as const)("%s: names the replica's base and neither disk field nor any text; nothing written whole", async (phase, bodies, reads) => {
    const server = new SyncServer();
    const out = spies(server);
    const stand = await bringConflicted(phase, server);
    const read = vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, DISK));
    read.mockClear();

    await yesTo(() => forceReloadFromDisk(TAB));

    expect({ stand, resolves: out.resolves(), reads: { reads: read.mock.calls.length }, writes: out.writes(), creates: out.creates() }).toEqual({
      stand: stood(phase), resolves: [...bodies], reads, writes: [], creates: [],
    });
  });
});

describe("a tab opted out of live sync", () => {
  // The spies see a whole-text write where one is made: the classic route is as it was.
  test("saves its text whole by an explicit Save, with no exchange on the sync route", async () => {
    localStorage.setItem("chan.docsync", "0");
    const server = new SyncServer();
    const out = spies(server);
    await load(TAB, DISK);
    await settle();
    setTabContentByPerson(tab(), TYPED);
    await settle();

    await ended(saveTab(tab()));

    expect({ pumped: pumpBindingOf(tab()) !== null, writes: out.writes(), syncs: server.asked(), sockets: docSockets.length })
      .toEqual({ pumped: false, writes: [[PATH, TYPED]], syncs: [], sockets: 0 });
  });
});
