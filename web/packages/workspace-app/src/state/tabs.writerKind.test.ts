// @vitest-environment jsdom
//
// One writer per load: a tab whose load bound a pump is written by that pump alone, and a tab whose load did not is written by its classic save alone. A classic write goes out only while it is still the classic write of the load it was built over (checked once its base is hashed, just before the request), which a read that failed and installed nothing leaves it, and its answer never lands on a tab a pump writes. A load does not make a pump the writer of classic unsaved text unless the person chose to replace it, and nothing the watcher says reloads a pumped load. Every Save of a pumped tab reaches its pump, never a classic save of an earlier load. A pumped tab closed with work the server had not settled comes back from Reopen closed tab with its classic writes held.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { answer, blank, docSockets, goLive, installDocSockets, land, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setFetchImpl, setGatewayCsrfTokenReader, setSocketFactory } from "../api/transport";
import type { FileWriteResponse } from "../api/types";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import type { SaveResult } from "./replica/pump";
import { hubFor, pumpFor, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  conflictDialog,
  forceReloadFromDisk,
  forgetFileChecksForTests,
  holdsOnlyCopyText,
  holdsUnsavedText,
  rekeyTabsForRename,
  reloadTabFromDisk,
  reopenClosedTab,
  saveTab,
  saveTabEdits,
  scheduleAutosave,
  scheduleMissingFileCheck,
  setTabContentByPerson,
} from "./tabs.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "the-tab";
let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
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
  setGatewayCsrfTokenReader(null);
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

/// A tab loaded in a page opted out of live sync: a legacy tab, saved by its own write. The page is opted in again after, so the next load is pumped.
async function classicTab(text: string): Promise<void> {
  localStorage.setItem("chan.docsync", "0");
  resetLayout([blank(TAB)]);
  await load(TAB, text);
  localStorage.removeItem("chan.docsync");
  expect({ doc: tabDocFor(TAB), pump: pumpFor(TAB) !== undefined }).toEqual({ doc: "legacy", pump: false });
}

/// A pumped tab whose socket is live.
async function pumpedTab(text = "hello\n"): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, text);
  goLive();
  await settle();
  expect(pumpFor(TAB)).toBeDefined();
}

/// Holds every SHA-256 digest until `release`, so a classic write that names its base by hash waits there before its request is sent.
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

/// A classic tab holding text past its base, whose save is waiting on the hash of that base.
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
    localStorage.setItem("chan.docsync", "0");
    await reloadChosen("other\n", { mtime_ns: "4000" });
    out.release();
    await out.saving;
    await settle();

    expect({ puts: out.puts(), content: readTab(TAB)!.content, token: readTab(TAB)!.savedMtimeNs }).toEqual({ puts: 0, content: "other\n", token: "4000" });
  });

  test("after a classic load the person chose installed the very text and tokens it was built over sends nothing", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(TAB)]);
    await load(TAB, "base\n");
    await edit("mine\n");
    const digests = holdDigests();
    const puts = countPuts();
    const saving = saveTab(readTab(TAB)!);
    await settle();
    expect(digests.asked()).toBe(1);
    await reloadChosen("base\n");
    digests.release();
    await saving;
    await settle();

    const t = readTab(TAB)!;
    expect({ puts: puts(), content: t.content, saved: t.saved, token: t.savedMtimeNs, pump: pumpFor(TAB) !== undefined })
      .toEqual({ puts: 0, content: "base\n", saved: "base\n", token: "2000", pump: false });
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

  test("after a read of the tab failed and left its buffer as it was goes out over that buffer", async () => {
    const out = await classicSaveHashing();
    localStorage.setItem("chan.docsync", "0");
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(503, "read unavailable"));
    await reloadTabFromDisk(TAB);
    const t = readTab(TAB)!;
    const left = { text: t.content, loading: t.loading, saved: t.saved };
    out.release();
    await out.saving;
    await settle();

    expect({ left, puts: out.puts(), saved: readTab(TAB)!.saved, pump: pumpFor(TAB) !== undefined })
      .toEqual({ left: { text: "mine\n", loading: false, saved: "base\n" }, puts: 1, saved: "mine\n", pump: false });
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

describe("a classic write admitted once its base is hashed", () => {
  test("whose desktop token is still being read sends nothing once a pumped load installed", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    const token = deferred<string>();
    const readToken = vi.fn(() => token.promise);
    setGatewayCsrfTokenReader(readToken);
    const puts = countPuts();
    const digests = holdDigests();
    const saving = saveTab(readTab(TAB)!);
    await settle();
    digests.release();
    await settle();
    expect({ hashed: digests.asked(), reads: readToken.mock.calls.length, puts: puts() }).toEqual({ hashed: 1, reads: 1, puts: 0 });
    await reloadChosen("base\n");
    expect(pumpFor(TAB)).toBeDefined();
    token.resolve("t1");
    await saving;
    await settle();

    expect({ puts: puts(), saved: readTab(TAB)!.saved }).toEqual({ puts: 0, saved: "base\n" });
  });

  test("refused by the gateway sends no retry once a pumped load installed while the token was read again", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    const again = deferred<string>();
    const readToken = vi.fn().mockResolvedValueOnce("t1").mockReturnValueOnce(again.promise);
    setGatewayCsrfTokenReader(readToken);
    await settle();
    const fetch = vi.fn(async (_url: string, init?: RequestInit) =>
      init?.method === "PUT" && fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length === 1
        ? new Response("csrf", { status: 403 })
        : new Response(JSON.stringify({ mtime: 3, mtime_ns: "3000" }), { status: 200 }));
    setFetchImpl(fetch);
    const puts = () => fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length;
    holdDigests().release();
    const saving = saveTab(readTab(TAB)!).catch(() => {});
    await settle();
    expect({ reads: readToken.mock.calls.length, puts: puts() }).toEqual({ reads: 2, puts: 1 });
    await reloadChosen("base\n");
    expect(pumpFor(TAB)).toBeDefined();
    again.resolve("t2");
    await saving;
    await settle();

    expect({ puts: puts(), saved: readTab(TAB)!.saved, line: readTab(TAB)!.saveError }).toEqual({ puts: 1, saved: "base\n", line: null });
  });

  test("refused by the gateway sends no retry once a classic load the person chose installed the very text and tokens it was built over", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    const again = deferred<string>();
    const readToken = vi.fn().mockResolvedValueOnce("t1").mockReturnValueOnce(again.promise);
    setGatewayCsrfTokenReader(readToken);
    await settle();
    const sent: string[] = [];
    setFetchImpl(async (_url, init) => {
      if (init?.method === "PUT") {
        sent.push(new Headers(init.headers).get("x-chan-csrf") ?? "");
        if (sent.length === 1) return new Response("csrf", { status: 403 });
      }
      return new Response(JSON.stringify({ mtime: 3, mtime_ns: "3000" }), { status: 200 });
    });
    holdDigests().release();
    const saving = saveTab(readTab(TAB)!);
    await settle();
    expect(readToken).toHaveBeenCalledTimes(2);
    localStorage.setItem("chan.docsync", "0");
    await reloadChosen("base\n");
    expect(pumpFor(TAB)).toBeUndefined();
    again.resolve("t2");
    await saving;
    await settle();

    expect({ sent, text: readTab(TAB)!.content }).toEqual({ sent: ["t1"], text: "base\n" });
  });

  test("refused by the gateway is sent again with the token read again (control)", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    const readToken = vi.fn().mockResolvedValueOnce("t1").mockResolvedValueOnce("t2");
    setGatewayCsrfTokenReader(readToken);
    await settle();
    const fetch = vi.fn(async (_url: string, init?: RequestInit) =>
      init?.method === "PUT" && fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length === 1
        ? new Response("csrf", { status: 403 })
        : new Response(JSON.stringify({ mtime: 3, mtime_ns: "3000" }), { status: 200 }));
    setFetchImpl(fetch);
    await saveTab(readTab(TAB)!);
    await settle();

    const sent = fetch.mock.calls.filter((c) => c[1]?.method === "PUT").map((c) => new Headers(c[1]?.headers).get("x-chan-csrf"));
    expect({ sent, saved: readTab(TAB)!.saved }).toEqual({ sent: ["t1", "t2"], saved: "mine\n" });
  });
});

describe("a classic write refused as the write conflict", () => {
  test("whose file check is out when a pumped load installs opens no dialog on the pumped tab", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    const checking = deferred<Awaited<ReturnType<typeof api.read>>>();
    const readFile = vi.spyOn(api, "read").mockReturnValue(checking.promise);
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(409, "write conflict", { code: "write_conflict", current_mtime: null }));
    const saving = saveTab(readTab(TAB)!);
    await settle();
    expect({ checked: readFile.mock.calls.length, open: conflictDialog.open }).toEqual({ checked: 1, open: false });
    await reloadChosen("base\n");
    expect(pumpFor(TAB)).toBeDefined();
    checking.resolve(answer(PATH, "base\n"));
    await saving;
    await settle();

    expect({ open: conflictDialog.open, missing: readTab(TAB)!.fileMissing, line: readTab(TAB)!.saveError }).toEqual({ open: false, missing: null, line: null });
  });

  test("whose file check is out when a classic load the person chose installs the very text and tokens it was sent over opens no dialog", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    const checking = deferred<Awaited<ReturnType<typeof api.read>>>();
    const readFile = vi.spyOn(api, "read").mockReturnValue(checking.promise);
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(409, "write conflict", { code: "write_conflict", current_mtime: null }));
    const saving = saveTab(readTab(TAB)!);
    await settle();
    expect({ checked: readFile.mock.calls.length, open: conflictDialog.open }).toEqual({ checked: 1, open: false });
    localStorage.setItem("chan.docsync", "0");
    await reloadChosen("base\n");
    checking.resolve(answer(PATH, "base\n"));
    await saving;
    await settle();

    expect({ open: conflictDialog.open, content: readTab(TAB)!.content, pump: pumpFor(TAB) !== undefined, line: readTab(TAB)!.saveError })
      .toEqual({ open: false, content: "base\n", pump: false, line: null });
  });

  test("whose file check finds the file opens the dialog where nothing changed (control)", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "theirs\n", { mtime: 5, mtime_ns: "5000" }));
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(409, "write conflict", { code: "write_conflict", current_mtime: null }));
    await saveTab(readTab(TAB)!);
    await settle();

    expect({ open: conflictDialog.open, tab: conflictDialog.tabId }).toEqual({ open: true, tab: TAB });
  });

  test("whose dialog is open when a pumped load the person chose installs is closed with that load", async () => {
    await classicTab("base\n");
    await edit("mine\n");
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "theirs\n", { mtime: 5, mtime_ns: "5000" }));
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(409, "write conflict", { code: "write_conflict", current_mtime: null }));
    await saveTab(readTab(TAB)!);
    await settle();
    const asked = { open: conflictDialog.open, tab: conflictDialog.tabId };
    await reloadChosen("theirs\n");

    expect({ asked, pump: pumpFor(TAB) !== undefined, open: conflictDialog.open, tab: conflictDialog.tabId })
      .toEqual({ asked: { open: true, tab: TAB }, pump: true, open: false, tab: null });
  });

  test("whose dialog is open stays open across a classic load the person chose, and across a pumped load of another tab (control)", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(TAB), blank("other-tab", "notes/b.md")]);
    await load(TAB, "base\n");
    await edit("mine\n");
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "theirs\n", { mtime: 5, mtime_ns: "5000" }));
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(409, "write conflict", { code: "write_conflict", current_mtime: null }));
    await saveTab(readTab(TAB)!);
    await settle();
    const asked = conflictDialog.open;
    await reloadChosen("theirs\n");
    const classic = { pump: pumpFor(TAB) !== undefined, open: conflictDialog.open, tab: conflictDialog.tabId };
    localStorage.removeItem("chan.docsync");
    await load("other-tab", "other\n");
    await settle();

    expect({ asked, classic, otherPumped: pumpFor("other-tab") !== undefined, open: conflictDialog.open, tab: conflictDialog.tabId })
      .toEqual({ asked: true, classic: { pump: false, open: true, tab: TAB }, otherPumped: true, open: true, tab: TAB });
  });
});

describe("a classic write's failure", () => {
  function failLater(): (e: Error) => void {
    let fail: (e: Error) => void = () => {};
    vi.spyOn(api, "write").mockReturnValue(new Promise((_, reject) => (fail = reject)));
    return (e) => fail(e);
  }

  test("answered after a pumped load installed leaves no line on the pumped tab, from an autosave", async () => {
    await classicTab("hello\n");
    await edit("mine\n");
    const fail = failLater();
    scheduleAutosave("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();
    expect(api.write).toHaveBeenCalledTimes(1);
    await reloadChosen("hello\n");
    goLive();
    await settle();
    fail(new ApiError(500, "disk on fire"));
    await settle();
    await edit("hello!\n");

    expect({ pump: pumpFor(TAB) !== undefined, line: readTab(TAB)!.saveError }).toEqual({ pump: true, line: null });
  });

  test("answered after a pumped load installed leaves no line on the pumped tab, from a save that waits for its answer", async () => {
    await classicTab("hello\n");
    await edit("mine\n");
    const fail = failLater();
    const saving = saveTabEdits(readTab(TAB)!);
    await settle();
    await reloadChosen("hello\n");
    goLive();
    await settle();
    fail(new ApiError(500, "disk on fire"));
    await saving;
    await settle();

    expect({ pump: pumpFor(TAB) !== undefined, line: readTab(TAB)!.saveError }).toEqual({ pump: true, line: null });
  });

  test("on the classic tab it was sent for is on its save line (control)", async () => {
    await classicTab("hello\n");
    await edit("mine\n");
    const fail = failLater();
    const saving = saveTabEdits(readTab(TAB)!);
    await settle();
    fail(new ApiError(500, "disk on fire"));
    await saving;
    await settle();

    expect(readTab(TAB)!.saveError).toBe("the save request failed (disk on fire)");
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

  test("asked while a close holds the tab's writes does not reach the pump", async () => {
    await pumpedTab();
    await edit("hello!\n");
    const save = vi.spyOn(pumpFor(TAB)!, "save");
    raiseCloseBarrier("test-fence", { kind: "page" });
    await settle();

    const saved = await saveTabEdits(readTab(TAB)!);

    expect({ saved, asked: save.mock.calls.length, said: notes.at(-1) }).toEqual({
      saved: false,
      asked: 0,
      said: "a.md was not saved because a close holds its writes while it decides.",
    });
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
  test("never reloads it, whatever the page has stored since", async () => {
    await pumpedTab();
    const pump = pumpFor(TAB);
    localStorage.setItem("chan.docsync", "0");
    const read = vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "from the watcher\n"));
    read.mockClear();
    scheduleMissingFileCheck(TAB, PATH);
    const unchecked = holdsOnlyCopyText(readTab(TAB)!);
    await vi.advanceTimersByTimeAsync(151);
    await settle();

    // The word reaches the pump's own check of the file, which holds the text as possibly its file's only copy until it settles.
    expect({ unchecked, same: pumpFor(TAB) === pump, reads: read.mock.calls.length, content: readTab(TAB)!.content })
      .toEqual({ unchecked: true, same: true, reads: 0, content: "hello\n" });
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
  /// The reopened tab as the reopen leaves it, before its load's read answers.
  function atReopen() {
    const t = readTab(TAB)!;
    return { content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, loading: t.loading, pump: pumpFor(TAB) !== undefined };
  }

  /// Every whole-text write and every exchange on the sync route from here on.
  function writers() {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" } as FileWriteResponse);
    const sync = vi.spyOn(api, "docSync").mockResolvedValue({ status: 503, body: null });
    return { writes: () => write.mock.calls.length, flushes: () => sync.mock.calls.map((call) => (call[0] as { flush?: boolean }).flush) };
  }

  test.each([
    ["an edit the server had not confirmed", false],
    ["its edits confirmed", true],
  ])("closed with %s comes back as a tab opened to load, with none of the closed tab's text or tokens, and its load binds a pump: its saves go out by that pump, never as a whole-text write", async (_what, confirmed) => {
    await pumpedTab();
    await edit("hello!\n");
    if (confirmed) {
      land();
      await settle();
    }
    await closeTab("pane-test", TAB, { force: true });
    const before = docSockets.length;
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, confirmed ? "hello!\n" : "hello\n"));

    expect(reopenClosedTab()).toBe(true);
    const reopened = atReopen();
    await settle();
    const loaded = { content: readTab(TAB)!.content, pump: pumpFor(TAB) !== undefined, dialed: docSockets.length - before };
    goLive(lastDocSocket(), 1);
    const out = writers();
    await edit(confirmed ? "hello!!\n" : "hello?\n");
    const pushes = lastDocSocket().pushes().length;
    await saveTab(readTab(TAB)!);
    scheduleAutosave("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();
    const saved = await saveTabEdits(readTab(TAB)!);
    await settle();

    expect({ reopened, loaded, pushes, saved, writes: out.writes(), flushes: out.flushes() }).toEqual({
      reopened: { content: "", saved: "", token: null, loading: true, pump: false },
      loaded: { content: confirmed ? "hello!\n" : "hello\n", pump: true, dialed: 1 },
      pushes: 1,
      saved: false,
      writes: 0,
      // The explicit Save and the save of the tab's edits each ask the pump; the autosave timer asks nothing.
      flushes: [true, true],
    });
  });

  test("comes back with nothing a load or a writer left on the closed tab, and with what it showed", async () => {
    await pumpedTab();
    Object.assign(readTab(TAB)!, {
      savedMtime: 5, authorityVersion: 7, authorityEpoch: "e7", diskConflicted: true, diskConflictMtimeNs: "9", diskConflictSide: "side@9",
      loadProgress: { loadedBytes: 3, totalBytes: 6 }, error: "an error", saveError: "a save line", unresolvedLivePush: true, unresolvedLiveSave: true,
      refusedUnwritten: true, createOnly: true, fileMissing: { path: PATH, fragment: null },
      mode: "wysiwyg", caret: { from: 2, to: 4 }, readMode: true,
    });
    await closeTab("pane-test", TAB, { force: true });
    // The reopen's read never answers here: the tab is read as the reopen leaves it.
    vi.spyOn(api, "readStream").mockReturnValue(new Promise(() => {}));

    expect(reopenClosedTab()).toBe(true);

    const t = readTab(TAB)!;
    expect({
      content: t.content, saved: t.saved, savedMtime: t.savedMtime, savedMtimeNs: t.savedMtimeNs ?? null, authorityVersion: t.authorityVersion ?? null,
      authorityEpoch: t.authorityEpoch ?? null, diskConflicted: t.diskConflicted ?? false, diskConflictMtimeNs: t.diskConflictMtimeNs, diskConflictSide: t.diskConflictSide,
      loading: t.loading, loadProgress: t.loadProgress, error: t.error, saveError: t.saveError ?? null, unresolvedLivePush: t.unresolvedLivePush ?? false,
      unresolvedLiveSave: t.unresolvedLiveSave ?? false, refusedUnwritten: t.refusedUnwritten ?? false, createOnly: t.createOnly ?? false, fileMissing: t.fileMissing,
      shown: { path: t.path, mode: t.mode, caret: t.caret, readMode: t.readMode },
    }).toEqual({
      content: "", saved: "", savedMtime: null, savedMtimeNs: null, authorityVersion: null,
      authorityEpoch: null, diskConflicted: false, diskConflictMtimeNs: undefined, diskConflictSide: undefined,
      // The load the reopen started is reading.
      loading: true, loadProgress: { loadedBytes: 0, totalBytes: null }, error: null, saveError: null, unresolvedLivePush: false,
      unresolvedLiveSave: false, refusedUnwritten: false, createOnly: false, fileMissing: null,
      shown: { path: PATH, mode: "wysiwyg", caret: { from: 2, to: 4 }, readMode: true },
    });
  });

  test("whose last Save's answer was lost comes back without that Save's line", async () => {
    await pumpedTab();
    vi.spyOn(api, "docSync").mockResolvedValue({ status: 503, body: null });
    await saveTab(readTab(TAB)!);
    await settle();
    const answered = readTab(TAB)!.saveError;
    await closeTab("pane-test", TAB);
    await settle();
    expect(reopenClosedTab()).toBe(true);
    await settle();

    expect({ answered, line: readTab(TAB)!.saveError }).toEqual({ answered: "the server's answer was lost, so the outcome is unknown", line: null });
  });

  test("a classic tab whose save failed comes back with its line (control)", async () => {
    await classicTab("hello\n");
    await edit("mine\n");
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(500, "disk on fire"));
    await saveTabEdits(readTab(TAB)!);
    await settle();
    await closeTab("pane-test", TAB, { force: true });
    expect(reopenClosedTab()).toBe(true);
    await settle();

    expect(readTab(TAB)!.saveError).toBe("the save request failed (disk on fire)");
  });

});
