// @vitest-environment jsdom
//
// Reload from disk of a pumped tab whose pump stopped over text the server
// lacks: the question says the text stays available as a recovery copy, and
// once the file's text is installed a stored copy still holds it, read from
// the real recovery registry over jsdom's storage. A copy that cannot be
// stored at the install, or a yes given after the person edited the tab,
// installs nothing and the tab keeps its text. A load that would make a
// pump the writer of classic unsaved text stores that text and keeps it.
//
// A yes is carried out only as the reload its question described: a live pump that stops while the question is open, the first one or the one asked again after a refused resolution, installs nothing, and the tab keeps its text and its stored copy.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { pushFailed } from "../__tests__/replicaPump";
import { answer, blank, goLive, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { classifyStored, RECOVERY_PREFIX } from "./recoveryCodec";
import { installRecoveryCopies } from "./recoveryCopies.svelte";
import { hubFor, pumpFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, DOC_DISK_CONFLICT_BODY, forceReloadFromDisk, setTabContentByPerson } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const UNSENT = "hello! my unsent words\n";
const DISK = "disk text\n";
const KEPT = "This tab's text will be replaced by the file on disk. It stays available as a recovery copy.";
const NOT_KEPT = "This tab's text could not be kept as a recovery copy and will be replaced by the file on disk.";

let stop: () => void = () => {};
let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  notes = [];
  setNotifyHandler((m) => notes.push(m));
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecoveryCopies();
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
  flushSync();
  await turns();
}

/// Every stored recovery copy's text, sorted.
function storedTexts(): string[] {
  const out: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i)!;
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const c = classifyStored(key, { raw: localStorage.getItem(key) });
    out.push(c.class === "valid" && c.value.kind === "text" ? c.value.text : `<${c.class}>`);
  }
  return out.sort();
}

function hubText(): string {
  return hubFor(TAB)!.text();
}

async function edit(text: string): Promise<void> {
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await settle();
}

/// A pumped tab whose last edit the server could not record, stopped by a
/// move: its text is in no file.
async function stoppedOverUnsentText(): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  await settle();
  await edit(UNSENT);
  lastDocSocket().deliver(pushFailed(1, "quota"));
  await settle();
  lastDocSocket().deliver({ type: "moved" });
  await settle();
  expect(replicaReading(TAB)?.stop).toBe("moved");
}

/// Starts Reload from disk over a read of the file's text and waits for its
/// question; `done` ends with the Reload.
async function askReload(): Promise<{ done: Promise<void>; reads(): number }> {
  const read = vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, DISK));
  read.mockClear();
  const done = forceReloadFromDisk(TAB);
  await settle();
  expect(confirmState.open).toBe(true);
  return { done, reads: () => read.mock.calls.length };
}

/// Makes every write of a recovery key fail as a full store does.
function failRecoveryWrites(): void {
  const real = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (key.startsWith(RECOVERY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
    real.call(this, key, value);
  });
}

describe("Reload from disk of a stopped pumped tab", () => {
  test("keeps the replaced text in a stored copy once the file's text is installed", async () => {
    await stoppedOverUnsentText();
    const pump = pumpFor(TAB);
    const reloading = await askReload();
    const asked = confirmState.message;
    resolveConfirm(true);
    await reloading.done;
    await settle();
    const installed = { text: hubText(), newPump: pumpFor(TAB) !== undefined && pumpFor(TAB) !== pump, stop: replicaReading(TAB)?.stop ?? null };
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ asked, installed, stored: storedTexts() }).toEqual({
      asked: KEPT,
      installed: { text: DISK, newPump: true, stop: null },
      stored: [UNSENT],
    });
  });

  test("where no copy can be stored when the file's text arrives, installs nothing and keeps the tab's text", async () => {
    await stoppedOverUnsentText();
    const reloading = await askReload();
    const asked = confirmState.message;
    failRecoveryWrites();
    resolveConfirm(true);
    await reloading.done;
    await settle();

    expect({ asked, text: hubText(), stop: replicaReading(TAB)?.stop, said: notes.at(-1) }).toEqual({
      asked: KEPT,
      text: UNSENT,
      stop: "moved",
      said: `Reload of ${PATH} was not applied: the tab's text could not be kept as a recovery copy. The tab keeps its text.`,
    });
  });

  test("where the question said no copy could be kept, the yes installs the file's text", async () => {
    await stoppedOverUnsentText();
    // Another window removed the stop's copy, and no copy can be written.
    for (const key of Object.keys(localStorage)) if (key.startsWith(RECOVERY_PREFIX)) localStorage.removeItem(key);
    failRecoveryWrites();
    const reloading = await askReload();
    const asked = confirmState.message;
    resolveConfirm(true);
    await reloading.done;
    await settle();

    expect({ asked, text: hubText() }).toEqual({ asked: NOT_KEPT, text: DISK });
  });

  test("a yes given after the person edited the tab installs nothing and keeps the edit", async () => {
    await stoppedOverUnsentText();
    const reloading = await askReload();
    await edit("late local\n");
    resolveConfirm(true);
    await reloading.done;
    await settle();

    expect({ text: hubText(), said: notes.at(-1), reads: reloading.reads() }).toEqual({
      text: "late local\n",
      said: `Reload from disk of ${PATH} was not applied: the tab changed while the question was open. The tab keeps its text.`,
      reads: 0,
    });
  });

  test("a yes given after an edit the person took back installs nothing either", async () => {
    await stoppedOverUnsentText();
    const reloading = await askReload();
    await edit("typed\n");
    await edit(UNSENT);
    resolveConfirm(true);
    await reloading.done;
    await settle();

    expect({ text: hubText(), reads: reloading.reads() }).toEqual({ text: UNSENT, reads: 0 });
  });
});

describe("Reload from disk of a live pumped tab", () => {
  test("whose pump stops while the question is open installs nothing, and the tab keeps its text and its stored copy", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    goLive();
    await settle();
    await edit(UNSENT);
    const resolve = vi.spyOn(api, "resolveSessionConflict");
    const reloading = await askReload();
    const asked = confirmState.message;
    lastDocSocket().deliver({ type: "moved" });
    await settle();
    resolveConfirm(true);
    await reloading.done;
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ asked, text: hubText(), stop: replicaReading(TAB)?.stop, said: notes.at(-1), reads: reloading.reads(), resolves: resolve.mock.calls.length, stored: storedTexts() }).toEqual({
      asked: DOC_DISK_CONFLICT_BODY,
      text: UNSENT,
      stop: "moved",
      said: `Reload from disk of ${PATH} was not applied: the tab's live session changed while the question was open. The tab keeps its text.`,
      reads: 0,
      resolves: 0,
      stored: [UNSENT],
    });
  });

  test("whose pump stops while the question asked again after a refused resolution is open installs nothing, and the tab keeps its text and its stored copy", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    goLive();
    await settle();
    await edit(UNSENT);
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(409, "stale", { code: "stale_resolution" }));
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, DISK));
    const reloading = await askReload();
    resolveConfirm(true);
    await settle();
    const again = confirmState.open ? confirmState.message : null;
    goLive();
    await settle();
    lastDocSocket().deliver({ type: "moved" });
    await settle();
    resolveConfirm(true);
    await reloading.done;
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ again: again?.startsWith(`${PATH} changed after Reload from disk was chosen`), text: hubText(), stop: replicaReading(TAB)?.stop, said: notes.at(-1), reads: reloading.reads(), resolves: resolve.mock.calls.length, stored: storedTexts() }).toEqual({
      again: true,
      text: UNSENT,
      stop: "moved",
      said: `Reload from disk of ${PATH} was not applied: the tab's live session changed while the question was open. The tab keeps its text.`,
      reads: 0,
      resolves: 1,
      stored: [UNSENT],
    });
  });
});

describe("a load over classic unsaved text that would make a pump its writer", () => {
  test("installs nothing, and the text it would have dropped is stored at once", async () => {
    localStorage.removeItem("chan.replica.sync");
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    localStorage.setItem("chan.replica.sync", "1");
    await edit("classic unsaved\n");
    const before = storedTexts();
    await load(TAB, "hello\n");
    await settle();

    expect({ before, pump: pumpFor(TAB) !== undefined, content: readTab(TAB)!.content, stored: storedTexts() }).toEqual({
      before: [],
      pump: false,
      content: "classic unsaved\n",
      stored: ["classic unsaved\n"],
    });
  });
});
