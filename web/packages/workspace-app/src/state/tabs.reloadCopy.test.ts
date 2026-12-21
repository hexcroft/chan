// @vitest-environment jsdom
//
// Reload from disk of a pumped tab whose pump stopped over text the server lacks: the question says the text stays available as a recovery copy, and once the file's text is installed a stored copy still holds it, read from the real recovery registry over jsdom's storage. A copy that cannot be stored at the install, or a yes given after the person edited the tab, installs nothing and the tab keeps its text. A load that would make a pump the writer of classic unsaved text stores that text and keeps it.
//
// A yes is carried out only as the reload its question described: a live pump that stops while the question is open, the first one or the one asked again after a refused resolution, installs nothing, and the tab keeps its text and its stored copy.
//
// A yes to either question over a live pumped tab is carried out only over what the tab showed as it was asked, input its editor still held at the yes counting as an edit: an edit of the person's or another writer's change since, or input the editor still holds once its drain ran, sends nothing, and the tab keeps its text. An edit typed while the request is out keeps the tab's text, and the status line says the tab was edited.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { peer, pushFailed } from "../__tests__/replicaPump";
import { answer, blank, goLive, installDocSockets, L1, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { classifyStored, RECOVERY_PREFIX } from "./recoveryCodec";
import { installRecoveryCopies, isOwnCopyId } from "./recoveryCopies.svelte";
import { hubFor, pumpFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, conflictDialog, DOC_DISK_CONFLICT_BODY, forceReloadFromDisk, registerPendingEditFlush, reloadConflictedTab, setTabContentByPerson } from "./tabs.svelte";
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

/// A pumped tab whose last edit the server could not record, stopped by a move: its text is in no file.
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

/// Starts Reload from disk over a read of the file's text and waits for its question; `done` ends with the Reload.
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

  test("keeps the replaced text in a copy this page minted, which it offers nowhere", async () => {
    await stoppedOverUnsentText();
    const reloading = await askReload();
    resolveConfirm(true);
    await reloading.done;
    await settle();

    const copies: Array<{ text: string; own: boolean }> = [];
    for (let i = 0; i < localStorage.length; i += 1) {
      const key = localStorage.key(i)!;
      if (!key.startsWith(RECOVERY_PREFIX)) continue;
      const c = classifyStored(key, { raw: localStorage.getItem(key) });
      if (c.class === "valid" && c.value.kind === "text") copies.push({ text: c.value.text, own: isOwnCopyId(c.value.id) });
    }
    expect({ text: hubText(), copies }).toEqual({ text: DISK, copies: [{ text: UNSENT, own: true }] });
  });

  test("whose install a busy editor refuses keeps the tab's text and no second copy of it", async () => {
    await stoppedOverUnsentText();
    let finish: (r: ReturnType<typeof answer>) => void = () => {};
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise((resolve) => (finish = resolve)));
    const reloading = forceReloadFromDisk(TAB);
    await settle();
    const asked = confirmState.message;
    resolveConfirm(true);
    await settle();
    const before = storedTexts();
    vi.spyOn(hubFor(TAB)!, "busy").mockReturnValue(true);
    finish(answer(PATH, DISK));
    await reloading;
    await settle();

    expect({ asked, before, text: hubText(), stored: storedTexts(), said: notes.at(-1) }).toEqual({
      asked: KEPT,
      before: [UNSENT],
      text: UNSENT,
      stored: [UNSENT],
      said: `Reload of ${PATH} was not applied: the tab's editor held input in progress. The tab keeps its text.`,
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

/// A live pumped tab holding an edit the server has not taken, with Reload from disk's question open.
async function liveAsked(): Promise<{ done: Promise<void>; resolves(): unknown[][] }> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  await settle();
  await edit(UNSENT);
  const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, DISK));
  const reloading = await askReload();
  expect(confirmState.message).toBe(DOC_DISK_CONFLICT_BODY);
  return { done: reloading.done, resolves: () => resolve.mock.calls };
}

const CHANGED = `Reload from disk of ${PATH} was not applied: the tab changed while the question was open. The tab keeps its text.`;

/// Answers yes to the open question while a mounted editor body holds input its drain cannot take in, as a composition does: its send is asked and takes nothing. True where that send was asked.
async function yesOverUnreadInput(done: Promise<void>): Promise<boolean> {
  const send = vi.fn();
  const off = registerPendingEditFlush(TAB, { send, hold: () => true, pending: () => true });
  try {
    resolveConfirm(true);
    await done;
    await settle();
  } finally {
    off();
  }
  return send.mock.calls.length > 0;
}

describe("Reload from disk of a live pumped tab", () => {
  test("a yes given after the person edited the tab while the question was open sends nothing and keeps the edit", async () => {
    const asked = await liveAsked();
    await edit("typed while asked\n");
    resolveConfirm(true);
    await asked.done;
    await settle();

    expect({ text: hubText(), said: notes.at(-1), resolves: asked.resolves() }).toEqual({
      text: "typed while asked\n",
      said: CHANGED,
      resolves: [],
    });
  });

  test("a yes given after another writer's edit reached the tab while the question was open sends nothing", async () => {
    const asked = await liveAsked();
    lastDocSocket().deliver(peer(6, { from: 0, insert: "> " }, 1));
    await settle();
    const shown = hubText();
    resolveConfirm(true);
    await asked.done;
    await settle();

    expect({ peerShown: shown.startsWith("> "), text: hubText(), said: notes.at(-1), resolves: asked.resolves() }).toEqual({
      peerShown: true,
      text: shown,
      said: CHANGED,
      resolves: [],
    });
  });

  test("a yes over what the question was asked over names that server text", async () => {
    const asked = await liveAsked();
    resolveConfirm(true);
    await asked.done;
    await settle();

    expect({ said: notes.includes(CHANGED), resolves: asked.resolves().map((c) => [c[0], c[1], c[2]]) }).toEqual({
      said: false,
      resolves: [[PATH, "reload", { version: 1, epoch: L1 }]],
    });
  });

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

  test("a yes given while its editor still held input sends nothing and keeps that input", async () => {
    const asked = await liveAsked();
    let held = true;
    const off = registerPendingEditFlush(TAB, {
      send() {
        if (!held) return;
        held = false;
        setTabContentByPerson(readTab(TAB)!, "held input\n");
      },
      hold: () => held,
      pending: () => held,
    });
    try {
      resolveConfirm(true);
      await asked.done;
      await settle();
    } finally {
      off();
    }

    expect({ text: hubText(), said: notes.at(-1), resolves: asked.resolves() }).toEqual({ text: "held input\n", said: CHANGED, resolves: [] });
  });

  test("a yes given while its editor still holds input the drain cannot take in sends nothing and keeps the text", async () => {
    const asked = await liveAsked();

    expect({ drained: await yesOverUnreadInput(asked.done), text: hubText(), said: notes.at(-1), resolves: asked.resolves() })
      .toEqual({ drained: true, text: UNSENT, said: CHANGED, resolves: [] });
  });

  test("an edit typed while its request is out keeps the tab's text, and the status line says the tab was edited", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    goLive();
    await settle();
    await edit(UNSENT);
    let answerResolve: (r: ReturnType<typeof answer>) => void = () => {};
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise((done) => (answerResolve = done)));
    const reloading = await askReload();
    resolveConfirm(true);
    await settle();
    expect(resolve).toHaveBeenCalledTimes(1);
    await edit("typed while it is out\n");
    answerResolve(answer(PATH, DISK));
    await reloading.done;
    await settle();

    expect({ text: hubText(), said: notes.at(-1) }).toEqual({
      text: "typed while it is out\n",
      said: `Reload of ${PATH} was not applied: the tab was edited while it read. The tab keeps its text.`,
    });
  });
});

/// A live pumped tab holding an edit the server has not taken, whose Reload from disk the resolve route refused as stale: the question is asked again over a read of the file, and the pump is live again under it. `atFirstRequest` runs as the first request reaches the server.
async function askedAgain(atFirstRequest: () => void = () => {}): Promise<{ done: Promise<void>; resolves(): unknown[][] }> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  await settle();
  await edit(UNSENT);
  const resolve = vi.spyOn(api, "resolveSessionConflict")
    .mockImplementationOnce(async () => {
      atFirstRequest();
      throw new ApiError(409, "stale", { code: "stale_resolution" });
    })
    .mockResolvedValue(answer(PATH, DISK));
  vi.spyOn(api, "read").mockResolvedValue(answer(PATH, DISK));
  const reloading = await askReload();
  resolveConfirm(true);
  await settle();
  expect(confirmState.open && confirmState.message.startsWith(`${PATH} changed after Reload from disk was chosen`)).toBe(true);
  goLive();
  await settle();
  return { done: reloading.done, resolves: () => resolve.mock.calls.map((c) => [c[0], c[1], c[2]]) };
}

const BOTH_AT_VERSION_1 = [[PATH, "reload", { version: 1, epoch: L1 }], [PATH, "reload", { version: 1, epoch: L1 }]];

describe("Reload from disk of a live pumped tab asked again after a refused resolution", () => {
  test("a yes given after the person edited the tab while the question was open sends nothing more and keeps the edit", async () => {
    const asked = await askedAgain();
    await edit("typed while asked again\n");
    resolveConfirm(true);
    await asked.done;
    await settle();

    expect({ text: hubText(), said: notes.at(-1), resolves: asked.resolves().length }).toEqual({ text: "typed while asked again\n", said: CHANGED, resolves: 1 });
  });

  test("a yes given after another writer's edit reached the tab while the question was open sends nothing more", async () => {
    const asked = await askedAgain();
    lastDocSocket().deliver(peer(6, { from: 0, insert: "> " }, 1));
    await settle();
    const shown = hubText();
    resolveConfirm(true);
    await asked.done;
    await settle();

    expect({ peerShown: shown.startsWith("> "), text: hubText(), said: notes.at(-1), resolves: asked.resolves().length }).toEqual({
      peerShown: true,
      text: shown,
      said: CHANGED,
      resolves: 1,
    });
  });

  test("a yes over what the question was asked over names that server text (control)", async () => {
    const asked = await askedAgain();
    resolveConfirm(true);
    await asked.done;
    await settle();

    expect({ said: notes.includes(CHANGED), resolves: asked.resolves() }).toEqual({ said: false, resolves: BOTH_AT_VERSION_1 });
  });

  test("a yes given while its editor still holds input the drain cannot take in sends nothing more and keeps the text", async () => {
    const asked = await askedAgain();

    expect({ drained: await yesOverUnreadInput(asked.done), text: hubText(), said: notes.at(-1), resolves: asked.resolves().length })
      .toEqual({ drained: true, text: UNSENT, said: CHANGED, resolves: 1 });
  });

  test("input its editor held as the question opened is taken in before it, and a yes over it names that server text", async () => {
    let held = false;
    const off = registerPendingEditFlush(TAB, {
      send() {
        if (!held) return;
        held = false;
        setTabContentByPerson(readTab(TAB)!, "held input\n");
      },
      hold: () => held,
      pending: () => held,
    });
    try {
      const asked = await askedAgain(() => (held = true));
      const shown = hubText();
      resolveConfirm(true);
      await asked.done;
      await settle();

      expect({ shown, said: notes.includes(CHANGED), resolves: asked.resolves() }).toEqual({ shown: "held input\n", said: false, resolves: BOTH_AT_VERSION_1 });
    } finally {
      off();
    }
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

    expect({ before, pump: pumpFor(TAB) !== undefined, content: readTab(TAB)!.content, stored: storedTexts(), said: notes.at(-1) }).toEqual({
      before: [],
      pump: false,
      content: "classic unsaved\n",
      stored: ["classic unsaved\n"],
      said: `Reload of ${PATH} was not applied: the tab holds unsaved text. The tab keeps its text.`,
    });
  });
});

describe("the write conflict's Reload over classic unsaved text", () => {
  async function reloadInDialog(flags: "off" | "sync over a classic hub" | "sync over no hub"): Promise<{ content: string; pump: boolean; notes: string[] }> {
    localStorage.removeItem("chan.replica.sync");
    if (flags !== "sync over a classic hub") localStorage.removeItem("chan.replica");
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    if (flags !== "off") {
      localStorage.setItem("chan.replica", "1");
      localStorage.setItem("chan.replica.sync", "1");
    }
    await edit("classic unsaved\n");
    Object.assign(conflictDialog, { open: true, kind: "classic", tabId: TAB, path: PATH, diskConflicted: false });
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, DISK));
    await reloadConflictedTab();
    await settle();
    return { content: readTab(TAB)!.content, pump: pumpFor(TAB) !== undefined, notes };
  }

  test("takes the file's text with the flags off", async () => {
    expect(await reloadInDialog("off")).toEqual({ content: DISK, pump: false, notes: [] });
  });

  test("takes the file's text and binds a pump where replica sync is on over a classic hub", async () => {
    expect(await reloadInDialog("sync over a classic hub")).toEqual({ content: DISK, pump: true, notes: [] });
  });

  test("takes the file's text and binds a pump where replica sync is on over a tab with no hub", async () => {
    expect(await reloadInDialog("sync over no hub")).toEqual({ content: DISK, pump: true, notes: [] });
  });
});
