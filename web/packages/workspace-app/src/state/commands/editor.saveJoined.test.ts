// @vitest-environment jsdom
//
// Save file asked for again while the tab's classic save is still out. The second Save joins the running save and fails with it, so a failure is said on the tab's save line only while the tab holds what the failed write carried: the same path, the same load and no resolution's answer since. A tab reloaded, given the disk's text or moved after the write went out is told nothing, whoever asked last, and no rejection is left unhandled. A tab unchanged is told, and so is a tab whose queued pass, written after a reload and an edit, is the write that failed.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { fileTab, readTab, resetLayout } from "../../__tests__/tabs";
import { api } from "../../api/client";
import type { FileResponse } from "../../api/types";
import { commandById, type Command } from "../commands";
import { confirmState, resolveConfirm } from "../confirm.svelte";
import { setNotifyHandler } from "../notify.svelte";
import { clearRecentlyClosedTabsForTest, forceReloadFromDisk, rekeyTabsForRename, setTabContentByPerson, type FileTab } from "../tabs.svelte";

import "./editor";

const A = "notes/a.md";
const TYPED = "mine\n";
const SAVED = "saved\n";
const DISK = "disk\n";
const FULL = "the save request failed (workspace full)";

/// The runner's own process, typed here rather than package-wide: an unhandled rejection in a jsdom test is Node's, not the window's.
const runner = globalThis as unknown as {
  process: {
    on: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
    off: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
  };
};

/// Every rejection no handler took while the test ran.
const escaped: unknown[] = [];
const onEscape = (reason: unknown): void => void escaped.push(reason);

beforeEach(() => {
  escaped.length = 0;
  runner.process.on("unhandledRejection", onEscape);
  setNotifyHandler(() => {});
});

afterEach(() => {
  runner.process.off("unhandledRejection", onEscape);
  if (confirmState.open) resolveConfirm(false);
  setNotifyHandler(() => {});
  resetLayout([]);
  clearRecentlyClosedTabsForTest();
  vi.restoreAllMocks();
});

function saveFile(): void {
  const command: Command | undefined = commandById("app.file.save");
  expect(command, "Save file is registered").toBeDefined();
  command!.run();
}

/// A tab whose typed text differs from what it last saved.
function dirty(over: Partial<FileTab> = {}): FileTab {
  return fileTab({ id: "a", path: A, mode: "source", content: TYPED, saved: SAVED, savedMtime: 1, savedMtimeNs: "1000000001", ...over });
}

/// Lets every pending continuation and task run, a rejection's unhandled report included.
async function settled(): Promise<void> {
  for (let i = 0; i < 4; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
}

/// The files route holds every write until the test answers or rejects it, oldest first.
function heldWrites() {
  const pending: Array<{ resolve: (r: Awaited<ReturnType<typeof api.write>>) => void; reject: (e: unknown) => void }> = [];
  const write = vi.spyOn(api, "write").mockImplementation(() => new Promise((resolve, reject) => void pending.push({ resolve, reject })));
  return {
    write,
    async sent(n: number): Promise<void> {
      await vi.waitFor(() => expect(write).toHaveBeenCalledTimes(n));
    },
    fail(e: unknown): void {
      expect(pending.length, "a write is out").toBeGreaterThan(0);
      pending.shift()!.reject(e);
    },
    land(): void {
      expect(pending.length, "a write is out").toBeGreaterThan(0);
      pending.shift()!.resolve({ mtime: 5, mtime_ns: "5000000005" } as Awaited<ReturnType<typeof api.write>>);
    },
  };
}

/// Reload from disk, confirmed, reading `disk`.
async function reload(disk: FileResponse): Promise<void> {
  vi.spyOn(api, "readStream").mockResolvedValue(disk);
  const reloading = forceReloadFromDisk("a");
  await vi.waitFor(() => expect(confirmState.open).toBe(true));
  resolveConfirm(true);
  await reloading;
}

/// What the save line and the base of the tab say.
function line() {
  const t = readTab("a")!;
  return { saveError: t.saveError ?? null, saved: t.saved, content: t.content };
}

describe("Save file joined to a classic write that was sent before the tab changed", () => {
  test("a tab reloaded from disk before Save file was asked again is told nothing of the old write's failure", async () => {
    resetLayout([dirty()]);
    const writes = heldWrites();
    saveFile();
    await writes.sent(1);
    await reload({ path: A, content: DISK, mtime: 3, mtime_ns: "3000000003", writable: true });
    expect(line()).toEqual({ saveError: null, saved: DISK, content: DISK });
    saveFile();
    await settled();

    writes.fail(new Error("workspace full"));
    await settled();

    expect({ writes: writes.write.mock.calls.length, ...line(), escaped }).toEqual({ writes: 1, saveError: null, saved: DISK, content: DISK, escaped: [] });
  });

  test("a tab given the disk's text by a resolution before Save file was asked again is told nothing of the old write's failure", async () => {
    resetLayout([dirty({ diskConflicted: true, authorityVersion: 3, authorityEpoch: "epoch-1" })]);
    const writes = heldWrites();
    saveFile();
    await writes.sent(1);
    const answer: FileResponse = {
      path: A, content: DISK, mtime: 3, mtime_ns: "3000000003", authority_version: 4, authority_epoch: "epoch-1", writable: true,
    };
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer);
    const reloading = forceReloadFromDisk("a");
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await reloading;
    expect({ resolved: resolve.mock.calls.length, ...line() }).toEqual({ resolved: 1, saveError: null, saved: DISK, content: DISK });
    saveFile();
    await settled();

    writes.fail(new Error("workspace full"));
    await settled();

    expect({ writes: writes.write.mock.calls.length, ...line(), escaped }).toEqual({ writes: 1, saveError: null, saved: DISK, content: DISK, escaped: [] });
  });

  test("a tab moved before Save file was asked again is told nothing of the failure of the write to the path it left", async () => {
    resetLayout([dirty()]);
    const writes = heldWrites();
    saveFile();
    await writes.sent(1);
    rekeyTabsForRename(A, "notes/moved.md");
    expect(readTab("a")!.path).toBe("notes/moved.md");
    saveFile();
    await settled();

    writes.fail(new Error("workspace full"));
    await settled();

    expect({ writes: writes.write.mock.calls.length, saveError: line().saveError, escaped }).toEqual({ writes: 1, saveError: null, escaped: [] });
  });

  test("control: a tab unchanged since the write went out is told of its failure once, with Save file asked again", async () => {
    resetLayout([dirty()]);
    const writes = heldWrites();
    saveFile();
    await writes.sent(1);
    saveFile();
    await settled();

    writes.fail(new Error("workspace full"));
    await settled();

    expect({ writes: writes.write.mock.calls.length, ...line(), escaped }).toEqual({ writes: 1, saveError: FULL, saved: SAVED, content: TYPED, escaped: [] });
  });

  test("a tab reloaded and edited before Save file was asked again is told of the failure of the queued write of its own text", async () => {
    resetLayout([dirty()]);
    const writes = heldWrites();
    saveFile();
    await writes.sent(1);
    await reload({ path: A, content: DISK, mtime: 3, mtime_ns: "3000000003", writable: true });
    expect(setTabContentByPerson(readTab("a")!, "edited\n")).toBe("applied");
    saveFile();
    await settled();

    // The first write lands over a buffer the tab no longer holds; the queued pass then writes the edited text.
    writes.land();
    await writes.sent(2);
    writes.fail(new Error("workspace full"));
    await settled();

    expect({ sent: writes.write.mock.calls.map((c) => c[1]), ...line(), escaped }).toEqual({
      sent: [TYPED, "edited\n"], saveError: FULL, saved: DISK, content: "edited\n", escaped: [],
    });
  });
});
