// @vitest-environment jsdom
//
// Pumped hubs through the tab module: which loads bind a pump and when a tab changes kind, what a reload does with the pump before it, when an edit reaches the pump, the classic writes a pumped tab never takes, what its Save answers on the save line, how its unsaved state follows the pump's reading, and what a rename, a close barrier and a resolution do to it. The document socket is a fake behind the transport's factory and the sync route a stub of `api.docSync`.

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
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

import "./docSyncReplica.svelte";
import { diskState, flushFrame, hello, pushFailed, resume, snapshot } from "../__tests__/replicaPump";
import {
  answer,
  blank,
  docSockets,
  type DocSocket,
  goLive,
  installDocSockets,
  L1,
  land,
  lastDocSocket,
  load,
  PATH,
  turns,
} from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api, sessionWindowId } from "../api/client";
import { ApiError } from "../api/errors";
import { consumedReplacementGeneration, deliverTransportReplacement } from "../api/mobileRecovery";
import { setSocketFactory } from "../api/transport";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { WAKE_COALESCE_MS } from "../wakeGap";
import type { Mirror } from "./replica/mirror";
import { WS_RETRY_MIN_MS } from "./replica/pump";
import { queueOf } from "./replica/replica";
import { onWatchEvent } from "./store.svelte";
import { hubHoldsText, pumpFor, replicaReading, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  forceReloadFromDisk,
  holdClassicWrites,
  holdsUnsavedText,
  isDirty,
  isDocSavePaused,
  isDocUnflushed,
  isLocalUnflushed,
  rekeyTabsForRename,
  releaseClassicWrites,
  saveMissingTabHere,
  saveTab,
  scheduleAutosave,
  setTabContentByPerson,
  attemptInPlaceReopen,
  classicAutosaveDue,
} from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const OTHER = "other-tab";

let notes: string[] = [];
let views: EditorView[] = [];
/// The latest clock any test here reached.
let clockHigh = 0;

/// The shared wake detector outlives each test and drops a wake within WAKE_COALESCE_MS of the one before, which may be an earlier test's at nearly the same clock: a test of wakes starts its clock past every earlier test's, as one page's clock only runs forward.
function clockPastEarlierWakes(): void {
  vi.setSystemTime(Math.max(Date.now(), clockHigh + WAKE_COALESCE_MS + 1));
}

beforeEach(() => {
  vi.useFakeTimers();
  notes = [];
  stores.calls.length = 0;
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
  clockHigh = Math.max(clockHigh, Date.now());
  for (const view of views.splice(0)) view.destroy();
  if (confirmState.open) resolveConfirm(false);
  lowerCloseBarrier("op-test");
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

function hubOf(id: string): Mirror {
  const doc = tabDocFor(id);
  if (doc === undefined || doc === "legacy") throw new Error(`tab ${id} holds no hub: ${String(doc)}`);
  return doc;
}

/// A pumped tab of `text` whose socket is live.
async function pumped(text = "hello\n", id = TAB): Promise<Mirror> {
  await load(id, text);
  goLive();
  return hubOf(id);
}

/// An edit of the person's, read by the pump at the end of the turn.
async function edit(text: string, id = TAB): Promise<void> {
  expect(setTabContentByPerson(readTab(id)!, text)).toBe("applied");
  await turns();
}

function openView(hub: Mirror): EditorView {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
  views.push(view);
  return view;
}

async function windowCommand(command: "pane_exec" | "pane_query", op?: Record<string, unknown>) {
  const reply = vi.spyOn(api, "windowReply").mockResolvedValue(undefined);
  reply.mockClear();
  onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command, request_id: "request", op });
  // A close drains first, waiting on the pump for at most its budget.
  for (let i = 0; i < 30 && reply.mock.calls.length === 0; i++) await vi.advanceTimersByTimeAsync(100);
  expect(reply).toHaveBeenCalledTimes(1);
  return reply.mock.calls[0]![0].payload as Record<string, unknown>;
}

/// The sync route answers each Save with `frames`.
function syncAnswers(frames: unknown[]) {
  return vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames } });
}

describe("which loads bind a pump", () => {
  test.each([
    ["no key stored, eligible text", {}, "hello\n", true, true],
    ["live sync stored as on, eligible text", { "chan.docsync": "1" }, "hello\n", true, true],
    ["opted out of live sync, eligible text", { "chan.docsync": "0" }, "hello\n", false, false],
    ["no key stored, a CRLF text", {}, "a\r\nb\r\n", false, false],
  ] as const)("%s", async (_what, stored, text, hub, pump) => {
    localStorage.clear();
    for (const [key, value] of Object.entries(stored)) localStorage.setItem(key, value);
    resetLayout([blank(TAB)]);
    await load(TAB, text);

    const doc = tabDocFor(TAB);
    expect({
      hub: doc !== undefined && doc !== "legacy",
      pump: pumpFor(TAB) !== undefined,
      reading: replicaReading(TAB) !== null,
      sockets: docSockets.length,
    }).toEqual({ hub, pump, reading: pump, sockets: pump ? 1 : 0 });
  });

  test("the socket names the path, the window and the attach of the load's base", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    const s = lastDocSocket();

    expect({
      route: new URL(s.url).pathname,
      path: s.param("path"),
      w: s.param("w"),
      client: s.param("client") === hubOf(TAB).replica().clientId,
      epoch: s.param("epoch"),
      version: s.param("version"),
      base: /^[0-9a-f]{64}$/.test(s.param("base_sha256") ?? ""),
      holder: (s.param("h") ?? "") !== "",
    }).toEqual({ route: "/api/doc/ws", path: PATH, w: sessionWindowId(), client: true, epoch: L1, version: "1", base: true, holder: true });
  });

  test("the browser checks' probe reads the pump's load and reading", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    await edit("hello!\n");
    const probe = (globalThis as { __chanReplicaProbe?: { hubs(): Array<{ pump?: { load: number; reading: { status: string } } }> } })
      .__chanReplicaProbe;

    const pump = probe?.hubs()[0]?.pump;
    expect({ load: typeof pump?.load, status: pump?.reading.status }).toEqual({ load: "number", status: "unsaved" });
  });

  test("the pump dials only once the load has written the tab's tokens and its loading has ended", async () => {
    resetLayout([blank(TAB)]);
    let loadingAtDial: boolean | undefined;
    let tokenAtDial: string | null | undefined;
    setSocketFactory((url) => {
      const t = readTab(TAB)!;
      loadingAtDial = t.loading;
      tokenAtDial = t.savedMtimeNs;
      return { url, send() {}, close() {}, onmessage: null, onclose: null } as unknown as WebSocket;
    });
    await load(TAB, "hello\n", { mtime_ns: "77" });

    expect({ loadingAtDial, tokenAtDial }).toEqual({ loadingAtDial: false, tokenAtDial: "77" });
  });

  test("opting out or a remount leaves the kind; the next load decides it again", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    localStorage.setItem("chan.docsync", "0");
    openView(hub).destroy();
    const afterOptOutAndRemount = { reading: replicaReading(TAB) !== null, pump: pumpFor(TAB) !== undefined };

    await load(TAB, "hello\n");
    const classic = { reading: replicaReading(TAB) !== null, doc: tabDocFor(TAB) };
    localStorage.removeItem("chan.docsync");
    const stillClassic = replicaReading(TAB) !== null;
    await load(TAB, "hello\n");
    goLive();
    await edit("hello!\n");

    expect({
      afterOptOutAndRemount,
      classic,
      stillClassic,
      pumpedAgain: { reading: replicaReading(TAB) !== null, newHub: hubOf(TAB) !== hub, pushes: lastDocSocket().pushes().length },
    }).toEqual({
      afterOptOutAndRemount: { reading: true, pump: true },
      classic: { reading: false, doc: "legacy" },
      stillClassic: false,
      pumpedAgain: { reading: true, newHub: true, pushes: 1 },
    });
  });

  test("a reload in place binds a new pump under a fresh client id, the old one retired before the new replica goes in", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    const first = lastDocSocket();
    const old = pumpFor(TAB)!;
    let oldSettledAtInstall: boolean | undefined;
    const install = hub.install.bind(hub);
    vi.spyOn(hub, "install").mockImplementation((replica, budget) => {
      oldSettledAtInstall = old.settledNow();
      return install(replica, budget);
    });

    await load(TAB, "hello\n");

    expect({
      sameHub: hubOf(TAB) === hub,
      newPump: pumpFor(TAB) !== old,
      oldSettledAtInstall,
      firstClosed: first.closed,
      sockets: docSockets.length,
      freshClient: lastDocSocket().param("client") !== first.param("client"),
    }).toEqual({ sameHub: true, newPump: true, oldSettledAtInstall: false, firstClosed: true, sockets: 2, freshClient: true });
  });

  test("a reload over edits the server has not confirmed installs nothing and stores the tab's copy first", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    await edit("hello there\n");
    const pump = pumpFor(TAB);
    stores.calls.length = 0;

    await load(TAB, "disk text\n");

    expect({
      text: hub.text(),
      samePump: pumpFor(TAB) === pump,
      stored: stores.calls.includes(TAB),
      note: notes.at(-1),
    }).toEqual({
      text: "hello there\n",
      samePump: true,
      stored: true,
      note: `Reload of ${PATH} was not applied: the server has not settled this tab's edits. The tab keeps its text.`,
    });
  });

  test("the person's choice to replace that text installs the file's text under a new pump", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    await edit("hello there\n");
    const pump = pumpFor(TAB);
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n"));

    const reopened = attemptInPlaceReopen(TAB);
    await turns();
    expect(confirmState.open).toBe(true);
    resolveConfirm(true);
    await reopened;

    expect({ text: hub.text(), content: readTab(TAB)!.content, newPump: pumpFor(TAB) !== pump && pumpFor(TAB) !== undefined })
      .toEqual({ text: "disk text\n", content: "disk text\n", newPump: true });
  });
});

describe("an edit reaches the pump", () => {
  test("at the end of the turn it was made in, never inside it", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    const s = lastDocSocket();

    setTabContentByPerson(readTab(TAB)!, "hello!\n");
    const inside = s.pushes().length;
    await Promise.resolve();

    expect({ inside, after: s.pushes().length }).toEqual({ inside: 0, after: 1 });
  });

  test("an edit while a close's barrier is up goes out once the barrier is down, over a fresh attach", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    const first = lastDocSocket();
    raiseCloseBarrier("op-test", { kind: "page" });
    const closedAtRaise = first.closed;
    await edit("hello!\n");
    const frozen = docSockets.flatMap((s) => s.pushes()).length;

    lowerCloseBarrier("op-test");
    const dialedAtLower = docSockets.length;
    goLive();
    await turns();

    expect({ closedAtRaise, frozen, dialedAtLower, pushes: docSockets.map((s) => s.pushes().length) })
      .toEqual({ closedAtRaise: true, frozen: 0, dialedAtLower: 2, pushes: [0, 1] });
  });
});

describe("a pumped tab takes no whole-text write", () => {
  test("not by autosave, the release of a close's hold, or an explicit Save", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    await edit("hello!\n");
    const write = vi.spyOn(api, "write");
    const sync = syncAnswers([hello(), resume(1, L1), flushFrame(false)]);

    scheduleAutosave("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(1_000);
    holdClassicWrites("op-hold", [readTab(TAB)!.tabLifetimeId]);
    releaseClassicWrites("op-hold");
    await vi.advanceTimersByTimeAsync(1_000);
    await saveTab(readTab(TAB)!);

    expect({
      writes: write.mock.calls.length,
      bodies: sync.mock.calls.map((c) => {
        const body = c[0] as { path: string; w: string; flush?: boolean };
        return { path: body.path, w: body.w, flush: body.flush };
      }),
    }).toEqual({ writes: 0, bodies: [{ path: PATH, w: sessionWindowId(), flush: true }] });
  });

  test("not by Save here over a file that is gone, which keeps the tab's tokens", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    readTab(TAB)!.fileMissing = { path: PATH, fragment: null };
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const write = vi.spyOn(api, "write");
    syncAnswers([hello(), resume(1, L1), flushFrame(false)]);

    await saveMissingTabHere(TAB);

    // The classic Save here does not start on a pumped tab: it reads nothing, so no answer of its read can reach the tab.
    expect({ reads: read.mock.calls.length, writes: write.mock.calls.length, token: readTab(TAB)!.savedMtimeNs }).toEqual({ reads: 0, writes: 0, token: "2000" });
  });

  test("not by a close's save, which waits on the pump instead", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    await edit("hello!\n");
    const write = vi.spyOn(api, "write");

    const closing = closeTab("pane-test", TAB);
    for (let i = 0; i < 40 && !confirmState.open; i++) await vi.advanceTimersByTimeAsync(100);
    const asked = confirmState.open;
    resolveConfirm(false);
    await closing;

    expect({ asked, writes: write.mock.calls.length, open: readTab(TAB) !== undefined }).toEqual({ asked: true, writes: 0, open: true });
  });

  test("not by the accepted save of a classic tab of the same file, whose text it does not take", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(OTHER), blank(TAB)]);
    await load(OTHER, "hello\n");
    localStorage.removeItem("chan.docsync");
    const hub = await pumped("hello\n", TAB);
    const client = hub.replica().clientId;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    setTabContentByPerson(readTab(OTHER)!, "other text\n");

    await saveTab(readTab(OTHER)!);

    expect({
      writes: write.mock.calls.map((c) => c[0]),
      text: hub.text(),
      saved: readTab(TAB)!.saved,
      client: hub.replica().clientId,
    }).toEqual({ writes: [PATH], text: "hello\n", saved: "hello\n", client });
  });

  test("not by a classic tab's save over a file it marks missing: the pump alone says what the file is", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(OTHER), blank(TAB)]);
    await load(OTHER, "hello\n");
    localStorage.removeItem("chan.docsync");
    await pumped("hello\n", TAB);
    readTab(TAB)!.fileMissing = { path: PATH, fragment: null };
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    setTabContentByPerson(readTab(OTHER)!, "other text\n");

    await saveTab(readTab(OTHER)!);

    expect({ missing: readTab(TAB)!.fileMissing, line: readTab(TAB)!.saveError ?? null })
      .toEqual({ missing: { path: PATH, fragment: null }, line: null });
  });

  // Only a load installs into a hub: its base is the server's word, never the tab's fields.
  test("a file's text that is not a load's is told a hub holds the tab's text, which leaves the hub, its pump and the tab's fields as they are", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    const pump = pumpFor(TAB);
    const client = hub.replica().clientId;

    const held = hubHoldsText(readTab(TAB)!);

    expect({ held, text: hub.text(), content: readTab(TAB)!.content, client: hub.replica().clientId, pump: pumpFor(TAB) === pump })
      .toEqual({ held: true, text: "hello\n", content: "hello\n", client, pump: true });
  });

  // A reseed the hub refused let its pump go and left it holding the tab: its base is still the server's word, never the tab's fields.
  test("and is told the same of a hub a pump held once and no longer holds", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    const client = hub.replica().clientId;
    vi.spyOn(hub, "install").mockReturnValueOnce("refused");
    await load(TAB, "disk text\n");
    const unbound = { hub: tabDocFor(TAB) === hub, pump: pumpFor(TAB) === undefined };

    const held = hubHoldsText(readTab(TAB)!);

    expect({ unbound, held, text: hub.text(), content: readTab(TAB)!.content, client: hub.replica().clientId })
      .toEqual({ unbound: { hub: true, pump: true }, held: true, text: "hello\n", content: "hello\n", client });
  });

  // A guard: in a page opted out of live sync the classic save path is as it was.
  test("a classic tab still autosaves over the files route", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    setTabContentByPerson(readTab(TAB)!, "hello!\n");

    scheduleAutosave("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ writes: write.mock.calls.map((c) => c[1]), sockets: docSockets.length }).toEqual({ writes: ["hello!\n"], sockets: 0 });
  });
});

describe("an explicit Save answers from the pump's own exchange", () => {
  test("a clean final flush answers saved and ends the line an earlier held Save left", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    // Each reply answers the attach with its own disk state, then the flush error the server restates, then the flush the Save forced.
    syncAnswers([hello(), resume(1, L1), ...diskState(), flushFrame(true, "EIO"), flushFrame(true, "EIO")]);
    await saveTab(readTab(TAB)!);
    const held = { line: readTab(TAB)!.saveError, dirty: isDirty(readTab(TAB)!) };
    goLive();
    syncAnswers([hello(), resume(1, L1), ...diskState(), flushFrame(true, "EIO"), flushFrame(false)]);

    await saveTab(readTab(TAB)!);

    expect({ held, after: { line: readTab(TAB)!.saveError, dirty: isDirty(readTab(TAB)!) } }).toEqual({
      held: { line: "the server could not write it (EIO)", dirty: true },
      after: { line: null, dirty: false },
    });
  });

  test("a push the server could not record holds the Save with the server's message", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    // The person's edit reaches the pump at the Save's own drain, so the Save's exchange carries it.
    const drain = hub.drainInput.bind(hub);
    vi.spyOn(hub, "drainInput").mockImplementationOnce(() => {
      setTabContentByPerson(readTab(TAB)!, "hello!\n");
      drain();
    });
    const sync = syncAnswers([hello(), resume(1, L1), ...diskState(), pushFailed(1, "quota")]);

    await saveTab(readTab(TAB)!);

    expect({ carried: sync.mock.calls.map((c) => (c[0] as { push?: unknown }).push !== undefined), line: readTab(TAB)!.saveError, dirty: isDirty(readTab(TAB)!) })
      .toEqual({ carried: [true], line: "the server could not record the edits (quota)", dirty: true });
  });
});

describe("the tab's unsaved state is the pump's reading", () => {
  test("a queue whose text equals the server's reads unsaved, blocks an unforced pane close and queries dirty, until it lands", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    await edit("hello!\n");
    await edit("hello\n");
    const t = readTab(TAB)!;
    const queued = {
      equal: hub.text() === "hello\n" && t.content === t.saved,
      queue: queueOf(hub.replica()).length,
      unsaved: holdsUnsavedText(t),
      dirty: isDirty(t),
    };
    const closed = await windowCommand("pane_exec", { kind: "close_tab", pane_id: "pane-test", tab_id: TAB });
    const queried = await windowCommand("pane_query") as { panes: { sides: { a: { tabs: { id: string; dirty?: boolean }[] } } }[] };

    land();
    await turns();
    land();
    await turns();
    const after = { unsaved: holdsUnsavedText(readTab(TAB)!), status: replicaReading(TAB)?.status };

    expect({
      queued,
      blocked: closed.blocked,
      dirty: queried.panes[0]!.sides.a.tabs.find((x) => x.id === TAB)?.dirty,
      after,
    }).toEqual({
      queued: { equal: true, queue: 2, unsaved: true, dirty: true },
      blocked: [{ tab: "a.md", reason: "unsaved changes" }],
      dirty: true,
      after: { unsaved: false, status: "saved" },
    });
  });

  /// What the tab reads of its text now: unsaved or not by its pump, and what the classic save path's own questions answer for it.
  function read() {
    const t = readTab(TAB)!;
    return { unsaved: holdsUnsavedText(t), paused: isDocSavePaused(t), local: isLocalUnflushed(TAB), disk: isDocUnflushed(TAB) };
  }

  test("unconfirmed edits and a disk write the server failed read unsaved from the pump alone: the classic save path's questions answer nothing for the tab", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    await edit("hello!\n");
    const queued = read();
    land();
    await turns();
    const landed = read();
    syncAnswers([hello(), resume(2, L1), flushFrame(true, "EIO")]);
    await saveTab(readTab(TAB)!);

    const classic = { paused: false, local: false, disk: false };
    expect({ queued, landed, failed: read() }).toEqual({
      queued: { unsaved: true, ...classic },
      landed: { unsaved: false, ...classic },
      failed: { unsaved: true, ...classic },
    });
  });

  test("a reading that turns saved leaves the tab's saved text as its load left it, and the tab reads saved all the same", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    await edit("hello!\n");
    const before = { saved: readTab(TAB)!.saved, unsaved: holdsUnsavedText(readTab(TAB)!) };
    land();
    await turns();
    const t = readTab(TAB)!;

    expect({ before, after: { saved: t.saved, content: t.content, unsaved: holdsUnsavedText(t), dirty: isDirty(t) } }).toEqual({
      before: { saved: "hello\n", unsaved: true },
      after: { saved: "hello\n", content: "hello!\n", unsaved: false, dirty: false },
    });
  });
});

describe("a pumped tab that leaves its path", () => {
  test("reads stopped as moved and closes its socket, and stays pumped", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    const s = lastDocSocket();

    rekeyTabsForRename(PATH, "notes/b.md");
    await turns();

    expect({
      stop: replicaReading(TAB)?.stop,
      unsaved: holdsUnsavedText(readTab(TAB)!),
      closed: s.closed,
      autosaves: classicAutosaveDue(readTab(TAB)!),
      sockets: docSockets.length,
    }).toEqual({ stop: "moved", unsaved: true, closed: true, autosaves: false, sockets: 1 });
  });
});

describe("Reload from disk of a pumped tab", () => {
  test("goes through the resolve route naming the replica's base, and the pump attaches again for the server's text", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    const read = vi.spyOn(api, "readStream");
    read.mockClear();
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "disk text\n", { authority_version: 2 }));

    await forceReloadFromDisk(TAB);
    await turns();

    expect({
      chosen: resolve.mock.calls.map((c) => [c[1], c[2]]),
      reads: read.mock.calls.length,
      text: hub.text(),
      tabVersion: readTab(TAB)!.authorityVersion,
      sockets: docSockets.length,
      firstClosed: docSockets[0]!.closed,
    }).toEqual({
      chosen: [["reload", { version: 1, epoch: L1 }]],
      reads: 0,
      text: "hello\n",
      tabVersion: 1,
      sockets: 2,
      firstClosed: true,
    });
  });

  test("names the server text the replica took when its load named none", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n", { authority_version: null, authority_epoch: undefined });
    lastDocSocket().deliver(hello(), snapshot("hello\n", 3, "first", "unknown"));
    await turns();
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "hello\n", { authority_version: 4 }));

    await forceReloadFromDisk(TAB);

    expect({ shown: readTab(TAB)!.authorityVersion ?? null, chosen: resolve.mock.calls.map((c) => c[2]) })
      .toEqual({ shown: null, chosen: [{ version: 3, epoch: L1 }] });
  });

  test("of a stopped pump loads over its text once the person agrees", async () => {
    resetLayout([blank(TAB)]);
    const hub = await pumped();
    rekeyTabsForRename(PATH, "notes/b.md");
    await turns();
    vi.spyOn(api, "readStream").mockResolvedValue(answer("notes/b.md", "moved text\n"));
    const resolve = vi.spyOn(api, "resolveSessionConflict");

    const reloading = forceReloadFromDisk(TAB);
    await turns();
    resolveConfirm(true);
    await reloading;

    expect({ resolves: resolve.mock.calls.length, text: hub.text(), stop: replicaReading(TAB)?.stop ?? null })
      .toEqual({ resolves: 0, text: "moved text\n", stop: null });
  });
});

describe("a wake", () => {
  beforeEach(clockPastEarlierWakes);

  test("a return online attaches every pump again; a short hidden spell does not", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    const first = lastDocSocket();

    window.dispatchEvent(new Event("online"));
    const online = { sockets: docSockets.length, firstClosed: first.closed };
    goLive();
    await vi.advanceTimersByTimeAsync(WAKE_COALESCE_MS + 1);
    let state: DocumentVisibilityState = "hidden";
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
    try {
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.advanceTimersByTimeAsync(1_000);
      state = "visible";
      document.dispatchEvent(new Event("visibilitychange"));
    } finally {
      delete (document as { visibilityState?: unknown }).visibilityState;
    }

    expect({ online, shortSpell: docSockets.length }).toEqual({ online: { sockets: 2, firstClosed: true }, shortSpell: 2 });
  });

  test("a transport the host replaced under the page attaches every pump again at once, with no hidden spell before it", async () => {
    resetLayout([blank(TAB), blank(OTHER, "notes/b.md")]);
    await load(TAB, "hello\n");
    await load(OTHER, "other\n");
    expect([pumpFor(TAB) !== undefined, pumpFor(OTHER) !== undefined], "each load bound a pump").toEqual([true, true]);
    for (const s of docSockets) goLive(s);
    const before = [...docSockets];

    const taken = deliverTransportReplacement(consumedReplacementGeneration() + 1);

    expect({ taken, sockets: docSockets.length, closed: before.map((s) => s.closed), paths: docSockets.slice(2).map((s) => s.param("path")).sort() })
      .toEqual({ taken: true, sockets: 4, closed: [true, true], paths: ["notes/a.md", "notes/b.md"] });
  });

  test("a return to visible attaches every pump again after a hidden spell of 4000 ms, and not after one of 3999 ms", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    const first = lastDocSocket();
    // A hidden page's timers may not run, so only the wall clock moves across a spell: the return to visible is its one wake. The second spell's own length puts its wake past the window that coalesces it with the first.
    let state: DocumentVisibilityState = "visible";
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
    const spell = (ms: number) => {
      state = "hidden";
      document.dispatchEvent(new Event("visibilitychange"));
      vi.setSystemTime(Date.now() + ms);
      state = "visible";
      document.dispatchEvent(new Event("visibilitychange"));
      return { sockets: docSockets.length, firstClosed: first.closed };
    };
    let spells: Array<ReturnType<typeof spell>>;
    try {
      spells = [spell(3999), spell(4000)];
    } finally {
      delete (document as { visibilityState?: unknown }).visibilityState;
    }

    expect(spells).toEqual([{ sockets: 1, firstClosed: false }, { sockets: 2, firstClosed: true }]);
  });
});

describe("a thaw from a Page Lifecycle freeze", () => {
  beforeEach(clockPastEarlierWakes);

  /// Two pumped tabs of two paths, each with a live socket.
  async function twoLive(): Promise<DocSocket[]> {
    resetLayout([blank(TAB), blank(OTHER, "notes/b.md")]);
    await load(TAB, "hello\n");
    await load(OTHER, "other\n");
    expect([pumpFor(TAB) !== undefined, pumpFor(OTHER) !== undefined], "each load bound a pump").toEqual([true, true]);
    for (const s of docSockets) goLive(s);
    return [...docSockets];
  }

  /// The browser freezes the page for `ms`: every socket still open once the page's `freeze` listeners ran is ended there, and returned, its close yet to be delivered. A frozen page runs no timers, so only the wall clock moves.
  function freezeFor(ms: number): DocSocket[] {
    document.dispatchEvent(new Event("freeze"));
    const ended = docSockets.filter((s) => !s.closed);
    vi.setSystemTime(Date.now() + ms);
    return ended;
  }

  /// The browser delivers the close of sockets it ended (1001, going away).
  function browserCloses(sockets: DocSocket[]): void {
    for (const s of sockets) s.onclose?.({ code: 1001 });
  }

  // Nothing here advances a timer, so the sockets read are the ones the thaw dialed in its own turn, and neither the socket's backoff nor the wall-clock probe can have dialed one.
  test.each([
    [5000, "before"],
    [5000, "after"],
    [3000, "before"],
    [3000, "after"],
  ] as const)("after a freeze of %i ms attaches every pump again at once, with the browser's close of the old socket delivered %s the thaw", async (ms, closeAt) => {
    const live = await twoLive();
    const ended = freezeFor(ms);
    if (closeAt === "before") browserCloses(ended);
    const atThaw = docSockets.length;

    document.dispatchEvent(new Event("resume"));
    await turns();
    const dialed = docSockets.slice(atThaw);
    const atOnce = { paths: dialed.map((s) => s.param("path")).sort(), open: dialed.map((s) => !s.closed), oldClosed: live.map((s) => s.closed) };
    if (closeAt === "after") browserCloses(ended);
    await turns();

    expect({ atOnce, afterClose: { sockets: docSockets.length - atThaw, open: dialed.map((s) => !s.closed) } }).toEqual({
      atOnce: { paths: ["notes/a.md", "notes/b.md"], open: [true, true], oldClosed: [true, true] },
      afterClose: { sockets: 2, open: [true, true] },
    });
  });

  // The freeze is 3 s, so the wall-clock probe's sample gap stays at most 5 s, within its 6 s threshold, through the advance below: only a backoff a close armed could dial in it.
  test.each(["before", "after"] as const)("a close delivered %s the thaw neither ends the socket the thaw dialed nor dials again once the socket's backoff would have run", async (closeAt) => {
    await twoLive();
    const ended = freezeFor(3000);
    if (closeAt === "before") browserCloses(ended);
    const atThaw = docSockets.length;

    document.dispatchEvent(new Event("resume"));
    await turns();
    const atOnce = docSockets.length - atThaw;
    if (closeAt === "after") browserCloses(ended);
    await vi.advanceTimersByTimeAsync(2 * WS_RETRY_MIN_MS);
    const dialed = docSockets.slice(atThaw);
    for (const s of dialed) goLive(s);
    await edit("hello!\n");

    expect({
      atOnce,
      later: dialed.length,
      open: dialed.map((s) => !s.closed),
      pushes: Object.fromEntries(dialed.map((s) => [s.param("path"), s.pushes().length])),
    }).toEqual({ atOnce: 2, later: 2, open: [true, true], pushes: { "notes/a.md": 1, "notes/b.md": 0 } });
  });

  // The browser may end the sockets as the page thaws, however briefly the page was hidden before the freeze.
  test("attaches every pump again at once after a hidden spell shorter than the socket's silence", async () => {
    const live = await twoLive();
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "hidden" });
    let dialed: DocSocket[];
    try {
      document.dispatchEvent(new Event("visibilitychange"));
      vi.setSystemTime(Date.now() + 1000);
      const ended = freezeFor(1000);
      const atThaw = docSockets.length;
      document.dispatchEvent(new Event("resume"));
      await turns();
      dialed = docSockets.slice(atThaw);
      browserCloses(ended);
      await turns();
    } finally {
      delete (document as { visibilityState?: unknown }).visibilityState;
    }

    expect({ paths: dialed.map((s) => s.param("path")).sort(), open: dialed.map((s) => !s.closed), oldClosed: live.map((s) => s.closed) })
      .toEqual({ paths: ["notes/a.md", "notes/b.md"], open: [true, true], oldClosed: [true, true] });
  });

  // The barrier's hold, not the thaw, decides when a held pump dials.
  test("while a close's barrier holds the pump, dials nothing until the barrier is down", async () => {
    resetLayout([blank(TAB)]);
    await pumped();
    raiseCloseBarrier("op-test", { kind: "page" });
    browserCloses(freezeFor(5000));

    document.dispatchEvent(new Event("resume"));
    await turns();
    const held = docSockets.length;
    lowerCloseBarrier("op-test");

    expect({ held, lowered: docSockets.length }).toEqual({ held: 1, lowered: 2 });
  });
});
