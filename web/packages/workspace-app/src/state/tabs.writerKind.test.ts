// @vitest-environment jsdom
//
// One writer per load: a tab whose load bound a pump is written by that pump
// alone, and a tab whose load did not is written by its classic save alone.
// A classic write goes out only while it is still the classic write of the
// load it was built over (checked once its base is hashed, just before the
// request), and its answer never lands on a tab a pump writes. A load does
// not make a pump the writer of classic unsaved text unless the person chose
// to replace it, and nothing the watcher says reloads a pumped load. Every
// Save of a pumped tab reaches its pump, never a classic save of an earlier
// load. A pumped tab closed with work the server had not settled comes back
// from Reopen closed tab with its classic writes held.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { answer, blank, goLive, installDocSockets, land, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setFetchImpl, setSocketFactory } from "../api/transport";
import type { FileWriteResponse } from "../api/types";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import type { SaveResult } from "./replica/pump";
import { hubFor, pumpFor, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  forceReloadFromDisk,
  forgetFileChecksForTests,
  holdsOnlyCopyText,
  holdsUnsavedText,
  isDocSavePaused,
  rekeyTabsForRename,
  reloadTabFromDisk,
  reopenClosedTab,
  saveTab,
  saveTabEdits,
  scheduleMissingFileCheck,
  setTabContentByPerson,
} from "./tabs.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "the-tab";
let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  notes = [];
  setNotifyHandler((m) => notes.push(m));
  installDocSockets();
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  lowerCloseBarrier("test-fence");
  resetTabDocsForTests();
  setSocketFactory(null);
  setFetchImpl(null);
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  forgetFileChecksForTests();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

function deferred<T>(): { promise: Promise<T>; resolve(value: T): void } {
  let resolve: (value: T) => void = () => {};
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

async function edit(text: string): Promise<void> {
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await settle();
}

/// A tab loaded with replica sync off: a classic hub, saved by its own
/// write. Replica sync is on again after, so the next load is pumped.
async function classicTab(text: string): Promise<void> {
  localStorage.removeItem("chan.replica.sync");
  resetLayout([blank(TAB)]);
  await load(TAB, text);
  localStorage.setItem("chan.replica.sync", "1");
  expect({ hub: hubFor(TAB) !== undefined, pump: pumpFor(TAB) !== undefined }).toEqual({ hub: true, pump: false });
}

/// A pumped tab whose socket is live.
async function pumpedTab(text = "hello\n"): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, text);
  goLive();
  await settle();
  expect(pumpFor(TAB)).toBeDefined();
}

/// Holds every SHA-256 digest until `release`, so a classic write that names
/// its base by hash waits there before its request is sent.
function holdDigests(): { release(): void; asked(): number } {
  const gate = deferred<ArrayBuffer>();
  const digest = vi.fn(() => gate.promise);
  vi.stubGlobal("crypto", {
    subtle: { digest },
    randomUUID: crypto.randomUUID.bind(crypto),
    getRandomValues: crypto.getRandomValues.bind(crypto),
  });
  return { release: () => gate.resolve(new ArrayBuffer(32)), asked: () => digest.mock.calls.length };
}

/// Answers every request as an accepted write; counts the PUTs sent.
function countPuts(): () => number {
  const fetch = vi.fn(async (_url: string, _init?: RequestInit) => new Response(JSON.stringify({ mtime: 3, mtime_ns: "3000" }), { status: 200 }));
  setFetchImpl(fetch);
  return () => fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length;
}

/// A classic tab holding text past its base, whose save is waiting on the
/// hash of that base.
async function classicSaveHashing(): Promise<{ release(): void; puts(): number; saving: Promise<void> }> {
  await classicTab("base\n");
  await edit("mine\n");
  const digests = holdDigests();
  const puts = countPuts();
  const saving = saveTab(readTab(TAB)!);
  await settle();
  expect(digests.asked()).toBe(1);
  return { release: digests.release, puts, saving };
}

/// Reload from disk of the tab over a read of `text`, answered yes.
async function reloadChosen(text: string, extra = {}): Promise<void> {
  vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, text, extra));
  const reloading = forceReloadFromDisk(TAB);
  await settle();
  expect(confirmState.open).toBe(true);
  resolveConfirm(true);
  await reloading;
  await settle();
}

/// A classic tab's save whose write is out until `finish`.
async function classicSaveOut(): Promise<{ finish(r: FileWriteResponse): void; saving: Promise<void> }> {
  await classicTab("hello\n");
  const answered = deferred<FileWriteResponse>();
  vi.spyOn(api, "write").mockReturnValue(answered.promise);
  const saving = saveTab(readTab(TAB)!);
  await settle();
  return { finish: answered.resolve, saving };
}

describe("a classic write whose base is hashed", () => {
  test("after a pumped load the person chose installed sends nothing", async () => {
    const out = await classicSaveHashing();
    await reloadChosen("base\n");
    expect(pumpFor(TAB)).toBeDefined();
    goLive();
    out.release();
    await out.saving;
    await settle();

    expect({ puts: out.puts(), text: hubFor(TAB)!.text(), saved: readTab(TAB)!.saved }).toEqual({ puts: 0, text: "base\n", saved: "base\n" });
  });

  test("after a classic load the person chose installed other text sends nothing", async () => {
    const out = await classicSaveHashing();
    localStorage.removeItem("chan.replica.sync");
    await reloadChosen("other\n", { mtime_ns: "4000" });
    out.release();
    await out.saving;
    await settle();

    expect({ puts: out.puts(), content: readTab(TAB)!.content, token: readTab(TAB)!.savedMtimeNs }).toEqual({ puts: 0, content: "other\n", token: "4000" });
  });

  test("after the tab followed a rename sends nothing to the path it left", async () => {
    const out = await classicSaveHashing();
    rekeyTabsForRename(PATH, "notes/b.md");
    await settle();
    out.release();
    await out.saving;
    await settle();

    expect({ puts: out.puts(), path: readTab(TAB)!.path, content: readTab(TAB)!.content }).toEqual({ puts: 0, path: "notes/b.md", content: "mine\n" });
  });

  test("while a load of the tab reads sends nothing", async () => {
    const out = await classicSaveHashing();
    vi.spyOn(api, "readStream").mockReturnValue(new Promise(() => {}));
    void reloadTabFromDisk(TAB);
    await settle();
    expect(readTab(TAB)!.loading).toBe(true);
    out.release();
    await out.saving;
    await settle();

    expect(out.puts()).toBe(0);
  });

  test("once a close froze the tab sends nothing", async () => {
    const out = await classicSaveHashing();
    raiseCloseBarrier("test-fence", { kind: "page" });
    await settle();
    out.release();
    await out.saving;
    await settle();

    expect({ puts: out.puts(), content: readTab(TAB)!.content }).toEqual({ puts: 0, content: "mine\n" });
  });

  test("with nothing changed goes out (control)", async () => {
    const out = await classicSaveHashing();
    out.release();
    await out.saving;
    await settle();

    expect({ puts: out.puts(), saved: readTab(TAB)!.saved }).toEqual({ puts: 1, saved: "mine\n" });
  });
});

describe("a classic write's answer", () => {
  test("after a pumped load installed touches neither the saved text nor the token", async () => {
    const out = await classicSaveOut();
    await load(TAB, "hello\n");
    goLive();
    expect(pumpFor(TAB)).toBeDefined();
    out.finish({ mtime: 3, mtime_ns: "3000" } as FileWriteResponse);
    await out.saving;
    await settle();

    const t = readTab(TAB)!;
    expect({ saved: t.saved, token: t.savedMtimeNs, mtime: t.savedMtime }).toEqual({ saved: "hello\n", token: "2000", mtime: 2 });
  });
});

describe("a Save of a pumped tab", () => {
  test("reaches the pump while a classic save of the load before is still out", async () => {
    const out = await classicSaveOut();
    await load(TAB, "hello\n");
    goLive();
    const save = vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValue("saved");
    const saving = saveTab(readTab(TAB)!);
    await settle();
    const beforeClassicAnswer = save.mock.calls.length;
    out.finish({ mtime: 3, mtime_ns: "3000" } as FileWriteResponse);
    await Promise.all([out.saving, saving]);

    expect(beforeClassicAnswer).toBe(1);
  });

  test("reaches the pump each time it is asked, also while an earlier one is out", async () => {
    await pumpedTab();
    const answered = deferred<SaveResult>();
    const save = vi.spyOn(pumpFor(TAB)!, "save").mockReturnValue(answered.promise);
    const first = saveTab(readTab(TAB)!);
    await settle();
    const second = saveTab(readTab(TAB)!);
    await settle();
    answered.resolve("saved");
    await Promise.all([first, second]);
    await settle();

    expect(save.mock.calls.length).toBe(2);
  });

  test("is not one a classic save queued for the load before runs once a pump writes the tab", async () => {
    const out = await classicSaveOut();
    const queued = saveTab(readTab(TAB)!);
    await settle();
    await load(TAB, "hello\n");
    goLive();
    await edit("hello!\n");
    const save = vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValue("saved");
    out.finish({ mtime: 3, mtime_ns: "3000" } as FileWriteResponse);
    await Promise.all([out.saving, queued]);
    await settle();

    expect(save.mock.calls.length).toBe(0);
  });

  test("that the pump did not answer as saved leaves the tab not saved, its reading saved or not", async () => {
    await pumpedTab();
    vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValue("unknown");

    expect(await saveTabEdits(readTab(TAB)!)).toBe(false);
  });

  test("that the pump answered as saved leaves the tab saved (control)", async () => {
    await pumpedTab();
    vi.spyOn(pumpFor(TAB)!, "save").mockResolvedValue("saved");

    expect(await saveTabEdits(readTab(TAB)!)).toBe(true);
  });
});

describe("a load over classic unsaved text", () => {
  test("that would make a pump the tab's writer installs nothing and keeps the text", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    await load(TAB, "base\n");
    await settle();

    expect({ pump: pumpFor(TAB) !== undefined, content: readTab(TAB)!.content, unsaved: holdsUnsavedText(readTab(TAB)!) })
      .toEqual({ pump: false, content: "mine\n", unsaved: true });
  });

  test("that the person chose over the text installs the pumped load (control)", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    await reloadChosen("base\n");

    expect({ pump: pumpFor(TAB) !== undefined, text: hubFor(TAB)!.text() }).toEqual({ pump: true, text: "base\n" });
  });
});

describe("the watcher's word on a pumped tab's file", () => {
  test("never reloads it, whatever the flags say now", async () => {
    await pumpedTab();
    const pump = pumpFor(TAB);
    localStorage.removeItem("chan.replica.sync");
    const read = vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "from the watcher\n"));
    read.mockClear();
    scheduleMissingFileCheck(TAB, PATH);
    const unchecked = holdsOnlyCopyText(readTab(TAB)!);
    await vi.advanceTimersByTimeAsync(151);
    await settle();

    expect({ unchecked, same: pumpFor(TAB) === pump, reads: read.mock.calls.length, content: readTab(TAB)!.content })
      .toEqual({ unchecked: false, same: true, reads: 0, content: "hello\n" });
  });

  test("heard before a load bound the pump does not reload it once the check fires", async () => {
    await classicTab("hello\n");
    scheduleMissingFileCheck(TAB, PATH);
    await load(TAB, "hello\n");
    goLive();
    const pump = pumpFor(TAB);
    expect(pump).toBeDefined();
    const read = vi.spyOn(api, "readStream");
    read.mockClear();
    await vi.advanceTimersByTimeAsync(151);
    await settle();

    expect({ same: pumpFor(TAB) === pump, reads: read.mock.calls.length }).toEqual({ same: true, reads: 0 });
  });
});

describe("Reopen closed tab of a pumped tab", () => {
  test("closed with an edit the server had not confirmed holds every classic write of its text", async () => {
    await pumpedTab();
    await edit("hello!\n");
    await closeTab("pane-test", TAB, { force: true });
    expect(reopenClosedTab()).toBe(true);
    await settle();
    const t = readTab(TAB)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" } as FileWriteResponse);
    await saveTab(t);
    await vi.advanceTimersByTimeAsync(1_000);
    await settle();

    expect({ content: t.content, paused: isDocSavePaused(readTab(TAB)!), unsaved: holdsUnsavedText(readTab(TAB)!), writes: write.mock.calls.length })
      .toEqual({ content: "hello!\n", paused: true, unsaved: true, writes: 0 });
  });

  test("closed with its edits confirmed comes back with its classic writes open (control)", async () => {
    await pumpedTab();
    await edit("hello!\n");
    land();
    await settle();
    await closeTab("pane-test", TAB, { force: true });
    expect(reopenClosedTab()).toBe(true);
    await settle();

    expect({ paused: isDocSavePaused(readTab(TAB)!), content: readTab(TAB)!.content }).toEqual({ paused: false, content: "hello!\n" });
  });
});
