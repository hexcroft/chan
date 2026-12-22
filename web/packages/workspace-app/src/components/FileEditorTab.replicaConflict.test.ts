// @vitest-environment jsdom
//
// The banner of a pumped tab whose pump holds a disk conflict offers its two resolutions, Use disk text and Overwrite disk, on the conflict's own row and on the row of the flush error the server reports while the conflict holds; each asks first and, on yes, sends its resolution naming what the tab shows. The pump runs over a fake document socket behind the transport's factory; the resolve route is a spy.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");

import FileEditorTab from "./FileEditorTab.svelte";
import { flushFrame } from "../__tests__/replicaPump";
import { answer, blank, goLive, installDocSockets, L1, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { setNotifyHandler } from "../state/notify.svelte";
import { resetTabDocsForTests } from "../state/tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, DOC_DISK_CONFLICT_BODY } from "../state/tabs.svelte";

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
const USE_DISK = "Use disk text (replace everyone's live edits)";
const OVERWRITE_DISK = "Overwrite disk (revert external edits)";
const CONFLICT = "The file on disk changed outside the live document. Writing it is paused.";
const CONFLICT_FLUSH_ERROR = "the file changed on disk and conflicts with this text; nothing is written until the conflict is resolved";

const mounted: Array<Record<string, unknown>> = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  if (confirmState.open) resolveConfirm(false);
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

/// A pumped tab of "hello\n" whose socket is live, its body mounted, and then `frames` on that socket.
async function pumpedTab(...frames: unknown[]): Promise<HTMLElement> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } }));
  await settle();
  lastDocSocket().deliver(...frames);
  await settle();
  return target;
}

function banners(target: HTMLElement): Array<{ text: string; buttons: string[] }> {
  return [...target.querySelectorAll<HTMLElement>(".recovery-banner")].map((b) => ({
    text: b.querySelector(".recovery-banner-text")?.textContent?.trim() ?? "",
    buttons: [...b.querySelectorAll<HTMLButtonElement>("button")]
      .filter((x) => x.type === "button" && !x.disabled && x.tabIndex >= 0)
      .map((x) => x.textContent?.trim() ?? ""),
  }));
}

/// Clicks the banner button `label` where the tab shows one; whether it did.
async function press(target: HTMLElement, label: string): Promise<boolean> {
  const button = [...target.querySelectorAll<HTMLButtonElement>(".recovery-banner button")].find((b) => b.textContent?.trim() === label);
  if (button === undefined) return false;
  button.click();
  await settle();
  return true;
}

/// Presses `label`, answers its question with yes and lets the choice end; whether it was pressed and what was asked.
async function choose(target: HTMLElement, label: string): Promise<{ pressed: boolean; asked: { title: string; label: string; message: string } | null }> {
  const pressed = await press(target, label);
  const asked = confirmState.open ? { title: confirmState.title, label: confirmState.confirmLabel, message: confirmState.message } : null;
  if (confirmState.open) resolveConfirm(true);
  await settle();
  return { pressed, asked };
}

describe("a pumped tab in disk conflict", () => {
  test("offers Use disk text and Overwrite disk on the conflict's banner", async () => {
    const target = await pumpedTab({ type: "conflict", active: true, disk_side: "d1" });

    expect(banners(target)).toEqual([{ text: CONFLICT, buttons: [USE_DISK, OVERWRITE_DISK] }]);
  });

  test("offers them on the banner of the flush error the server reports while the conflict holds", async () => {
    const target = await pumpedTab({ type: "conflict", active: true, disk_side: "d1" }, flushFrame(true, CONFLICT_FLUSH_ERROR));

    expect(banners(target)).toEqual([{ text: `The server could not write the file: ${CONFLICT_FLUSH_ERROR}.`, buttons: [USE_DISK, OVERWRITE_DISK] }]);
  });

  test("Overwrite disk asks, and its yes sends the overwrite naming the tab's server text and the side its conflict holds", async () => {
    const target = await pumpedTab({ type: "conflict", active: true, disk_side: "d1" });
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "hello\n"));

    const chosen = await choose(target, OVERWRITE_DISK);

    expect({ chosen, sent: resolve.mock.calls }).toEqual({
      chosen: { pressed: true, asked: { title: "Choose the live document or the disk file", label: OVERWRITE_DISK, message: DOC_DISK_CONFLICT_BODY } },
      sent: [[PATH, "overwrite", { version: 1, epoch: L1, diskMtimeNs: null, diskSide: "d1" }]],
    });
  });

  test("Use disk text asks, and its yes sends the reload naming the tab's server text and no disk side", async () => {
    const target = await pumpedTab({ type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "d1" });
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "disk text\n", { authority_version: 2 }));

    const chosen = await choose(target, USE_DISK);

    expect({ chosen, sent: resolve.mock.calls }).toEqual({
      chosen: { pressed: true, asked: { title: "Reload from disk?", label: USE_DISK, message: DOC_DISK_CONFLICT_BODY } },
      sent: [[PATH, "reload", { version: 1, epoch: L1 }]],
    });
  });
});
