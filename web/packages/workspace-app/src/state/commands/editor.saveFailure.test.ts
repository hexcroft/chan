// @vitest-environment jsdom
//
// Save file when the write fails. The command waits on nothing, so a classic write the files route refuses says why on the tab's save line, as an autosave's does, the tab keeps the text it last saved, and no rejection is left unhandled: an ordinary I/O failure, and a live session that took the write and could not write the file (503 `write_unflushed`), whose version the tab keeps. The failure is said only to the tab the write was asked of: a tab closed and reopened, moved, reloaded or given the disk's text while the write was out holds other text, and its save line stays as it is. An editor whose buffered input cannot be committed saves nothing and says so.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { fileTab, readTab, resetLayout } from "../../__tests__/tabs";
import { api } from "../../api/client";
import { ApiError } from "../../api/errors";
import type { FileResponse } from "../../api/types";
import { commandById, type Command } from "../commands";
import { confirmState, resolveConfirm } from "../confirm.svelte";
import { setNotifyHandler } from "../notify.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  forceReloadFromDisk,
  registerPendingEditFlush,
  rekeyTabsForRename,
  reopenClosedTab,
  type FileTab,
} from "../tabs.svelte";

import "./editor";

const A = "notes/a.md";
const PANE = "pane-test";
const TYPED = "mine\n";
const SAVED = "saved\n";
const FULL = "the save request failed (workspace full)";

/// The runner's own process, typed here rather than package-wide: an unhandled rejection in a jsdom test is Node's, not the window's.
const runner = globalThis as unknown as {
  process: {
    on: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
    off: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
  };
};

let notes: string[] = [];
/// Every rejection no handler took while the test ran.
const escaped: unknown[] = [];
const onEscape = (reason: unknown): void => void escaped.push(reason);
let cleanups: Array<() => void> = [];

beforeEach(() => {
  notes = [];
  escaped.length = 0;
  runner.process.on("unhandledRejection", onEscape);
  setNotifyHandler((msg) => notes.push(msg));
});

afterEach(() => {
  for (const stop of cleanups.splice(0)) stop();
  runner.process.off("unhandledRejection", onEscape);
  if (confirmState.open) resolveConfirm(false);
  setNotifyHandler(() => {});
  resetLayout([]);
  clearRecentlyClosedTabsForTest();
  vi.restoreAllMocks();
});

function saveFile(): Command {
  const command = commandById("app.file.save");
  expect(command, "Save file is registered").toBeDefined();
  return command!;
}

/// A tab whose typed text differs from what it last saved.
function dirty(over: Partial<FileTab> = {}): FileTab {
  return fileTab({ id: "a", path: A, mode: "source", content: TYPED, saved: SAVED, savedMtime: 1, savedMtimeNs: "1000000001", ...over });
}

/// Lets every pending continuation and task run, a rejection's unhandled report included.
async function settled(): Promise<void> {
  for (let i = 0; i < 4; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
}

/// The files route holds every write until the test rejects it.
function heldWrites() {
  const pending: Array<(e: unknown) => void> = [];
  const write = vi.spyOn(api, "write").mockImplementation(() => new Promise((_resolve, reject) => void pending.push(reject)));
  return {
    write,
    async sent(): Promise<void> {
      await vi.waitFor(() => expect(write).toHaveBeenCalledTimes(1));
    },
    fail(e: unknown): void {
      expect(pending, "a write is out").toHaveLength(1);
      pending.shift()!(e);
    },
  };
}

/// What the save line and the base of the tab say.
function line(id = "a") {
  const t = readTab(id)!;
  return { saveError: t.saveError ?? null, saved: t.saved, content: t.content };
}

describe("Save file, when the write fails", () => {
  test("an I/O failure is said on the tab's save line, the tab keeps its saved text, and nothing is left unhandled", async () => {
    resetLayout([dirty()]);
    vi.spyOn(api, "write").mockRejectedValue(new Error("workspace full"));

    saveFile().run();
    await settled();

    expect({ ...line(), escaped }).toEqual({ saveError: FULL, saved: SAVED, content: TYPED, escaped: [] });
  });

  test("a live session's 503 write_unflushed is said on the save line, the tab keeps the version it names, and nothing is left unhandled", async () => {
    resetLayout([dirty()]);
    vi.spyOn(api, "write").mockRejectedValue(
      new ApiError(503, "the file could not be written", { code: "write_unflushed", authority_version: 12, authority_epoch: "epoch-1" }),
    );

    saveFile().run();
    await settled();

    const t = readTab("a")!;
    expect({ ...line(), version: t.authorityVersion, epoch: t.authorityEpoch, unsavedMark: t.unresolvedLiveSave === true, escaped }).toEqual({
      saveError: "the save request failed (the file could not be written)", saved: TYPED, content: TYPED,
      version: 12, epoch: "epoch-1", unsavedMark: true, escaped: [],
    });
  });

  test("an editor whose input cannot be committed saves nothing and says so", async () => {
    resetLayout([dirty()]);
    const write = vi.spyOn(api, "write");
    cleanups.push(registerPendingEditFlush("a", { send: () => { throw new Error("editor gone"); }, hold: () => false }));

    saveFile().run();
    await settled();

    expect({ writes: write.mock.calls.length, notes, ...line() }).toEqual({
      writes: 0,
      notes: ["a.md was not saved because its editor could not commit its input (editor gone)."],
      saveError: null, saved: SAVED, content: TYPED,
    });
  });
});

describe("Save file, when the write fails after the tab changed", () => {
  test("a tab closed and reopened under its id meanwhile is told nothing", async () => {
    resetLayout([dirty()]);
    const writes = heldWrites();
    saveFile().run();
    await writes.sent();
    const closed = readTab("a")!.tabLifetimeId;
    await closeTab(PANE, "a", { force: true });
    expect(reopenClosedTab()).toBe(true);
    expect(readTab("a")!.tabLifetimeId).not.toBe(closed);

    writes.fail(new Error("workspace full"));
    await settled();

    expect({ saveError: line().saveError, escaped }).toEqual({ saveError: null, escaped: [] });
  });

  test("a tab moved meanwhile is told nothing", async () => {
    resetLayout([dirty()]);
    const writes = heldWrites();
    saveFile().run();
    await writes.sent();
    rekeyTabsForRename(A, "notes/moved.md");
    expect(readTab("a")!.path).toBe("notes/moved.md");

    writes.fail(new Error("workspace full"));
    await settled();

    expect({ saveError: line().saveError, escaped }).toEqual({ saveError: null, escaped: [] });
  });

  test("a tab reloaded meanwhile is told nothing", async () => {
    resetLayout([dirty()]);
    const writes = heldWrites();
    saveFile().run();
    await writes.sent();
    const disk: FileResponse = { path: A, content: "disk\n", mtime: 3, mtime_ns: "3000000003", writable: true };
    vi.spyOn(api, "readStream").mockResolvedValue(disk);
    const reloading = forceReloadFromDisk("a");
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await reloading;
    expect(line()).toEqual({ saveError: null, saved: "disk\n", content: "disk\n" });

    writes.fail(new Error("workspace full"));
    await settled();

    expect({ saveError: line().saveError, escaped }).toEqual({ saveError: null, escaped: [] });
  });

  test("a tab given the disk's text by a resolution meanwhile is told nothing", async () => {
    resetLayout([dirty({ diskConflicted: true, authorityVersion: 3, authorityEpoch: "epoch-1" })]);
    const writes = heldWrites();
    saveFile().run();
    await writes.sent();
    const answer: FileResponse = {
      path: A, content: "disk\n", mtime: 3, mtime_ns: "3000000003", authority_version: 4, authority_epoch: "epoch-1", writable: true,
    };
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer);
    const reloading = forceReloadFromDisk("a");
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await reloading;
    expect({ resolved: resolve.mock.calls.length, ...line() }).toEqual({ resolved: 1, saveError: null, saved: "disk\n", content: "disk\n" });

    writes.fail(new Error("workspace full"));
    await settled();

    expect({ saveError: line().saveError, escaped }).toEqual({ saveError: null, escaped: [] });
  });
});
