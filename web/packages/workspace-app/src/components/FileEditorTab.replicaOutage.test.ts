// @vitest-environment jsdom
//
// The body of a pumped tab, with no live-sync key stored, while no transport reaches the server: an outage alone is no refusal, so the tab offers no Save a copy and no other escape, and says on its save line that there is no connection. A recovery copy this device cannot store is said on its own line beside it, offline as online, and still offers no Save a copy. The pump runs over a fake document socket behind the transport's factory, with the sync route a stub of `api.docSync`.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");

import FileEditorTab from "./FileEditorTab.svelte";
import { flushFrame, hello, resume } from "../__tests__/replicaPump";
import { blank, docSockets, installDocSockets, L1, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { setNotifyHandler } from "../state/notify.svelte";
import { RECOVERY_PREFIX } from "../state/recoveryCodec";
import { COPY_FAILURE_SENTENCES, installRecoveryCopies, storeCopyNow } from "../state/recoveryCopies.svelte";
import { pumpBindingOf, replicaReading, resetTabDocsForTests } from "../state/tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, saveTab, setTabContentByPerson } from "../state/tabs.svelte";
import { workspace } from "../state/workspace.svelte";

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Element.prototype.scrollIntoView = () => {};
Object.defineProperty(window, "matchMedia", {
  configurable: true,
  value: (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent: () => false,
  }),
});

const TAB = "pumped-tab";
const NO_CONNECTION = "Not saved: there is no connection to the server";

const mounted: Array<Record<string, unknown>> = [];
let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  setNotifyHandler(() => {});
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecoveryCopies();
});

afterEach(async () => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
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
  flushSync();
  await turns();
}

/// Loads "hello\n" into the tab, mounts its body and answers its socket at the load's base; whether a pump holds it.
async function liveTab(): Promise<{ target: HTMLElement; pumped: boolean }> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } }));
  await settle();
  docSockets.at(-1)?.deliver(hello(), resume(1, L1), { type: "conflict", active: false }, flushFrame(false));
  await settle();
  return { target, pumped: pumpBindingOf(readTab(TAB)!) !== null };
}

/// The person's edit, then the socket lost with no close frame: neither transport is up.
async function editThenLoseTheSocket(): Promise<void> {
  setTabContentByPerson(readTab(TAB)!, "hello!\n");
  await settle();
  docSockets.at(-1)?.onclose?.({ code: 1006 });
  await settle();
}

/// The banners the tab shows, each with its text and the buttons it offers.
function banners(target: HTMLElement): Array<{ text: string; buttons: string[] }> {
  return [...target.querySelectorAll<HTMLElement>(".recovery-banner")].map((b) => ({
    text: b.querySelector(".recovery-banner-text")?.textContent?.trim() ?? "",
    buttons: [...b.querySelectorAll<HTMLButtonElement>("button")].filter((x) => !x.disabled).map((x) => x.textContent?.trim() ?? ""),
  }));
}

/// Every button the tab's body offers, wherever it sits.
function buttons(target: HTMLElement): string[] {
  return [...target.querySelectorAll<HTMLButtonElement>("button")].map((x) => x.textContent?.trim() ?? "");
}

function saveLine(target: HTMLElement): string | null {
  return target.querySelector(".editor-toolbar .error")?.textContent?.trim() ?? null;
}

function copyLine(target: HTMLElement): string | null {
  return target.querySelector(".copy-warning")?.textContent?.trim() ?? null;
}

describe("a pumped tab with no transport to the server", () => {
  test("offers no Save a copy, shows no banner and says there is no connection", async () => {
    const { target, pumped } = await liveTab();
    await editThenLoseTheSocket();

    expect({
      pumped, status: replicaReading(TAB)?.status ?? null, banners: banners(target), saveACopy: buttons(target).includes("Save a copy"), line: saveLine(target),
    }).toEqual({ pumped: true, status: "offline", banners: [], saveACopy: false, line: NO_CONNECTION });
  });

  test("whose Save then finds the sync route unreachable still offers no Save a copy", async () => {
    const { target, pumped } = await liveTab();
    await editThenLoseTheSocket();
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    const sync = vi.spyOn(api, "docSync").mockRejectedValue(new TypeError("Failed to fetch"));

    let ended = false;
    void saveTab(readTab(TAB)!).then(() => (ended = true), () => (ended = true));
    await settle();
    for (let spent = 0; !ended && spent < 1_000; spent += 100) await vi.advanceTimersByTimeAsync(100);
    await settle();

    expect({
      pumped, ended, syncs: sync.mock.calls.length, writes: vi.mocked(api.write).mock.calls.length, status: replicaReading(TAB)?.status ?? null,
      banners: banners(target), saveACopy: buttons(target).includes("Save a copy"),
    }).toEqual({ pumped: true, ended: true, syncs: 1, writes: 0, status: "offline", banners: [], saveACopy: false });
  });

  test("whose recovery copy this device cannot store says so on its own line beside the save line, and offers no Save a copy", async () => {
    const { target, pumped } = await liveTab();
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key.startsWith(RECOVERY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
      return setItem.call(this, key, value);
    });
    await editThenLoseTheSocket();
    storeCopyNow(readTab(TAB)!.tabLifetimeId);
    await settle();

    expect({
      pumped, status: replicaReading(TAB)?.status ?? null, copy: copyLine(target), line: saveLine(target), saveACopy: buttons(target).includes("Save a copy"),
    }).toEqual({ pumped: true, status: "offline", copy: COPY_FAILURE_SENTENCES.quota, line: NO_CONNECTION, saveACopy: false });
  });
});
