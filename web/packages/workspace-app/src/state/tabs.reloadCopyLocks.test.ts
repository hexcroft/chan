// @vitest-environment jsdom
//
// Reload from disk of a stopped pumped tab in a page with Web Locks, where the tab's own copy is written under its lifetime's protected key: once the file's text is installed and that lifetime lets its copy go, a stored copy still holds the replaced text.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads, so copies are written under a held, protected key as in a browser with Web Locks.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  Object.defineProperty(globalThis.navigator, "locks", { value: manager.client("this-window"), configurable: true });
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { pushFailed } from "../__tests__/replicaPump";
import { answer, blank, goLive, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { classifyStored, parseCopyKey, RECOVERY_PREFIX } from "./recoveryCodec";
import { installRecoveryCopies } from "./recoveryCopies.svelte";
import { replicaDoc, restoreFromRecovery } from "./replica/replica";
import { hubFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, forceReloadFromDisk, setTabContentByPerson } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const UNSENT = "hello! my unsent words\n";
const DISK = "disk text\n";

let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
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

/// The text a valid copy holds: a text copy's own, or the text a full replica copy rebuilds.
function textOf(c: ReturnType<typeof classifyStored>): string {
  if (c.class !== "valid") return `<${c.class}>`;
  return c.value.kind === "replica" ? replicaDoc(restoreFromRecovery(c.value.copy, "reader")).toString() : c.value.text;
}

/// Every stored recovery copy: its text, and whether its key is a protected one (no generation), sorted by text.
function stored(): Array<{ text: string; protectedKey: boolean }> {
  const out: Array<{ text: string; protectedKey: boolean }> = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i)!;
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    out.push({ text: textOf(classifyStored(key, { raw: localStorage.getItem(key) })), protectedKey: parseCopyKey(key)?.gen === null });
  }
  return out.sort((a, b) => a.text.localeCompare(b.text));
}

describe("Reload from disk of a stopped pumped tab with Web Locks", () => {
  test("keeps the replaced text in a stored copy once the lifetime's protected copy goes", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    // The pump attaches once the load's allocator is granted.
    await settle();
    goLive();
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, UNSENT)).toBe("applied");
    await settle();
    lastDocSocket().deliver(pushFailed(1, "quota"));
    await settle();
    lastDocSocket().deliver({ type: "moved" });
    await settle();
    const atStop = stored();

    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, DISK));
    const reloading = forceReloadFromDisk(TAB);
    await settle();
    resolveConfirm(true);
    await reloading;
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ atStop, text: hubFor(TAB)!.text(), stop: replicaReading(TAB)?.stop ?? null, after: stored() }).toEqual({
      atStop: [{ text: UNSENT, protectedKey: true }],
      text: DISK,
      stop: null,
      after: [{ text: UNSENT, protectedKey: false }],
    });
  });
});
