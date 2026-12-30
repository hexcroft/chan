// @vitest-environment jsdom
//
// The Close of a pumped tab whose file the server removed: it keeps the tab's text on this device rather than asking to let it go. The close takes the page's slot, drains, and proves the tab's copy under a Keep policy that offers it just before the splice, which leaves the copy in storage and gives up the tab's names and ids in the same step, so the same window recovers the text at once. Unread input, a Keep policy that withholds Keep, or a copy that cannot be proved keeps the tab open with the reason on the status line.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
const { manager } = await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  const inner = manager.client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
  return { manager };
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { blank, goLive, installDocSockets, lastDocSocket, load, PATH, proveGone, turns } from "../__tests__/replicaSync";
import { installRecovery, storedCopies } from "../__tests__/recoveryStorage";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { resetClosePreflightForTests, startClosePreflight } from "./closePreflight.svelte";
import { setKeepPolicyForTests } from "./closeState.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { RECOVERY_PREFIX } from "./recoveryCodec";
import { copyFieldsOf, isOwnCopyId, pageLockManager } from "./recoveryCopies.svelte";
import { copyOffers } from "./recoveryOffers.svelte";
import { pumpBindingOf, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeMissingReplicaTab,
  layout,
  registerPendingEditFlush,
  reopenClosedTab,
  setTabContentByPerson,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";

let stop: () => void = () => {};
let stopPreflight: () => void = () => {};
const stops: Array<() => void> = [];
let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecovery();
  stopPreflight = startClosePreflight();
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  resetLayout([blank(TAB)]);
});

afterEach(async () => {
  for (const s of stops.splice(0)) s();
  setKeepPolicyForTests(null);
  stopPreflight();
  resetClosePreflightForTests();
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

/// The tab live over "hello\n", edited to "hello!\n" with the push unanswered, then told its file is gone. Its lifetime and allocator.
async function missing(): Promise<{ lifetime: string; id: string }> {
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
  await settle();
  await proveGone(TAB, () => lastDocSocket().deliver({ type: "removed" }), settle);
  await settle();
  const tab = readTab(TAB)!;
  expect(replicaReadingOf(tab)?.missing).toBe(true);
  return { lifetime: tab.tabLifetimeId, id: copyFieldsOf(tab.tabLifetimeId).copyId! };
}

/// The protected copies storage holds, by their text.
function protectedTexts(): string[] {
  return storedCopies(PATH).filter((c) => c.lock).map((c) => c.text);
}

/// Runs the close, its timers advancing, with every microtask queued meanwhile held until it has returned: what the page shows then is what the close's own steps left, before any effect of the page ran. The close's answer and that sample.
async function closeInOneStep<T>(sample: () => T): Promise<{ result: "closed" | "kept"; sameStep: T }> {
  const waiting: Array<() => void> = [];
  const queue = globalThis.queueMicrotask;
  globalThis.queueMicrotask = (fn: () => void) => void waiting.push(fn);
  try {
    let done = false;
    const closing = closeMissingReplicaTab("pane-test", TAB).finally(() => (done = true));
    for (let i = 0; i < 100 && !done; i += 1) await vi.advanceTimersByTimeAsync(50);
    const result = await closing;
    return { result, sameStep: sample() };
  } finally {
    globalThis.queueMicrotask = queue;
    for (const fn of waiting.splice(0)) fn();
  }
}

async function close(): Promise<"closed" | "kept"> {
  let done = false;
  const closing = closeMissingReplicaTab("pane-test", TAB).finally(() => (done = true));
  for (let i = 0; i < 100 && !done; i += 1) await vi.advanceTimersByTimeAsync(50);
  const result = await closing;
  await settle();
  return result;
}

describe("Close of a pumped tab whose file is gone", () => {
  test("keeps its copy, and gives up its allocator and its ids in the step that removes it", async () => {
    const { id } = await missing();
    const locks = pageLockManager()!;
    const before = { own: isOwnCopyId(id), known: locks.known(`chan:copy:${id}`) };

    const { result, sameStep } = await closeInOneStep(() => ({
      open: readTab(TAB) !== undefined,
      own: isOwnCopyId(id),
      known: locks.known(`chan:copy:${id}`),
      copies: protectedTexts(),
    }));
    await settle();

    expect({ before, result, sameStep, holder: manager.holder(`chan:copy:${id}`), copies: protectedTexts(), asked: notes }).toEqual({
      before: { own: true, known: true },
      result: "closed",
      sameStep: { open: false, own: false, known: false, copies: ["hello!\n"] },
      holder: null,
      copies: ["hello!\n"],
      asked: [],
    });
  });

  // The reopened tab loads the file, and that load's sweep takes the copy the close kept: the text is the tab's again, unconfirmed under its new pump, with nothing left to offer.
  test("leaves its text to recover when the tab is reopened in the same window", async () => {
    await missing();
    expect(await close()).toBe("closed");

    expect(reopenClosedTab()).toBe(true);
    await settle();
    const leaf = layout.nodes["pane-test"] as LeafNode;
    const reopened = leaf.tabs.find((t) => t.kind === "file" && t.path === PATH);
    const back = reopened?.kind !== "file" ? null : {
      content: reopened.content,
      unsaved: replicaReadingOf(reopened)?.status !== "saved",
      pump: pumpBindingOf(reopened) !== null,
      offers: copyOffers(reopened.tabLifetimeId).map((o) => o.text),
    };

    expect(back).toEqual({ content: "hello!\n", unsaved: true, pump: true, offers: [] });
  });

  test.each([
    ["input its editor could not read", () => stops.push(registerPendingEditFlush(TAB, { send: () => {}, hold: () => true })),
      "Close stopped: its editor held input that could not be read, so the tab stayed open."],
    ["a Keep policy that withholds Keep", () => setKeepPolicyForTests({ browser: false }),
      "Close stopped: keeping its text on this device is not available here, so the tab stayed open."],
  ] as const)("stays open with %s, its copy and names kept", async (_what, arrange, line) => {
    const { id } = await missing();
    arrange();

    const result = await close();

    expect({ result, open: readTab(TAB) !== undefined, own: isOwnCopyId(id), holder: manager.holder(`chan:copy:${id}`), copies: protectedTexts(), notes })
      .toEqual({ result: "kept", open: true, own: true, holder: "this-window", copies: ["hello!\n"], notes: [line] });
  });

  test("stays open where its copy cannot be proved now", async () => {
    const { id } = await missing();
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key.startsWith(RECOVERY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
      return setItem.call(this, key, value);
    });
    // Typed after the file went: text the stored copy does not hold.
    expect(setTabContentByPerson(readTab(TAB)!, "hello!!\n")).toBe("applied");
    await settle();

    const result = await close();

    expect({ result, open: readTab(TAB) !== undefined, own: isOwnCopyId(id), copies: protectedTexts(), stopped: notes.map((n) => n.startsWith("Close stopped: its text could not be kept on this device, so the tab stayed open.")) })
      .toEqual({ result: "kept", open: true, own: true, copies: ["hello!\n"], stopped: [true] });
  });
});
