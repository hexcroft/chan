// @vitest-environment jsdom
//
// The body of a pumped tab in a page whose Web Locks it cannot rely on: while the page doubts its locks, an answer to the tab's question takes nothing and says why; once the lock manager fails while the tab holds edits under an id the page can no longer prove, the tab says the browser stopped granting its locks, keeps its text, and offers Keep my text as a copy, which reloads it once the copy is kept and then offers that copy. The page's lock manager is one window of a FakeLockManager, installed before the registry loads, whose requests can be made to throw.

import { vi } from "vitest";

const locks = await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  const inner = manager.client("this-window");
  const state = { manager, failing: false };
  const request = ((...args: Parameters<LockManager["request"]>) => {
    if (state.failing) throw new DOMException("the lock manager is gone", "InvalidStateError");
    return (inner.request as (...a: Parameters<LockManager["request"]>) => Promise<unknown>)(...args);
  }) as LockManager["request"];
  Object.defineProperty(globalThis.navigator, "locks", { value: { request, query: inner.query }, configurable: true });
  return state;
});

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";

vi.mock("../state/caretIndex");
vi.mock("../api/download", () => ({ downloadBytes: vi.fn(), downloadBlob: vi.fn() }));

import FileEditorTab from "./FileEditorTab.svelte";
import { settleLocks } from "../__tests__/fakeLocks";
import { hello, snapshot } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import type { FileResponse } from "../api/types";
import { setSocketFactory } from "../api/transport";
import { classifyStored, RECOVERY_PREFIX } from "../state/recoveryCodec";
import { installRecoveryCopies } from "../state/recoveryCopies.svelte";
import { setNotifyHandler } from "../state/notify.svelte";
import { queueOf } from "../state/replica/replica";
import { hubFor, resetTabDocsForTests } from "../state/tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, setTabContentByPerson } from "../state/tabs.svelte";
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
const STILL = "Your text is still in this tab.";
const ASKED = "The server could not confirm which of this tab's edits it received, and the file now holds other text. Some of your edits may already be on the server. Keep your edits, or use the current text shown below.";

const mounted: Array<Record<string, unknown>> = [];
let notes: string[] = [];
let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
  workspace.info = { root: "/w", label: "w" } as never;
  stop = installRecoveryCopies();
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(async () => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  stop();
  workspace.info = null as never;
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  flushSync();
  await turns();
}

/// A pumped tab loaded with "hello\n", live at version 1, its body mounted.
async function pumpedTab(): Promise<HTMLElement> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } }));
  await settle();
  return target;
}

/// The person's edit to `text`, pushed and never answered.
async function edit(text: string): Promise<void> {
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await settle();
}

function banners(target: HTMLElement): Array<{ text: string; buttons: string[] }> {
  return [...target.querySelectorAll<HTMLElement>(".recovery-banner")].map((b) => ({
    text: b.querySelector(".recovery-banner-text")?.textContent?.trim() ?? "",
    buttons: [...b.querySelectorAll<HTMLButtonElement>("button")]
      .filter((x) => x.type === "button" && !x.disabled && x.tabIndex >= 0)
      .map((x) => x.textContent?.trim() ?? ""),
  }));
}

async function press(target: HTMLElement, label: string): Promise<boolean> {
  const button = [...target.querySelectorAll<HTMLButtonElement>(".recovery-banner button")].find((b) => b.textContent?.trim() === label);
  if (button === undefined) return false;
  button.click();
  await settle();
  return true;
}

/// The stored copies of `kind` by their text, sorted.
function copiesOf(kind: "text" | "not-chosen"): string[] {
  const out: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i)!;
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const c = classifyStored(key, { raw: localStorage.getItem(key) });
    if (c.class === "valid" && c.value.kind !== "replica" && c.value.kind === kind) out.push(c.value.text);
  }
  return out.sort();
}

/// Device storage refuses every recovery copy while `refusing.on`.
function refuseCopies(): { on: boolean } {
  const refusing = { on: true };
  const realSet = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    if (refusing.on && key.startsWith(RECOVERY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
    realSet.call(this, key, value);
  });
  return refusing;
}

describe("a pumped tab whose page doubts its locks", () => {
  test("Keep my edits takes nothing and says the browser has not confirmed the tab may send its edits", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    const before = docSockets.length;
    lastDocSocket().onclose?.({ code: 1006 });
    await settle();
    for (let spent = 0; docSockets.length === before && spent < 30_000; spent += 50) await vi.advanceTimersByTimeAsync(50);
    lastDocSocket().deliver(hello(), snapshot("other\n", 2, "gap", "unknown"));
    await settle();
    const sent = lastDocSocket().pushes().length;

    // The page is frozen: until it has checked its locks it numbers nothing.
    document.dispatchEvent(new Event("freeze"));
    const pressed = await press(target, "Keep my edits");

    expect({ pressed, banners: banners(target), text: hubFor(TAB)!.text(), queue: queueOf(hubFor(TAB)!.replica()).length, pushes: lastDocSocket().pushes().length - sent, kept: copiesOf("not-chosen") }).toEqual({
      pressed: true,
      banners: [{
        text: `${ASKED} Nothing was chosen: this browser has not confirmed that this tab may send its edits.`,
        buttons: ["Keep my edits", "Use the current text", "Download"],
      }],
      text: "hello!\n",
      queue: 0,
      pushes: 0,
      kept: [],
    });
  });
});

// The lock manager's failure lasts for the module's life, so the test that makes it is the file's last.
describe("a pumped tab whose page's lock manager fails while the tab holds an edit the server has not confirmed", () => {
  test("says the browser stopped granting its locks while its copy cannot be kept, and still while the copy kept by Keep my text as a copy reloads the tab, which then shows the file", async () => {
    const target = await pumpedTab();
    await edit("hello!\n");
    const refusing = refuseCopies();

    // The wake check a focus runs asks the manager, which throws.
    locks.failing = true;
    window.dispatchEvent(new Event("focus"));
    await settle();
    const refused = { banners: banners(target), text: hubFor(TAB)!.text(), queue: queueOf(hubFor(TAB)!.replica()).length, copies: copiesOf("text") };

    refusing.on = false;
    let read: (r: FileResponse) => void = () => {};
    vi.spyOn(api, "readStream").mockReturnValue(new Promise((resolve) => {
      read = resolve;
    }));
    const pressed = await press(target, "Keep my text as a copy");
    const reloading = { loading: readTab(TAB)!.loading, banners: banners(target).map((b) => b.text), copies: copiesOf("text") };
    read(answer(PATH, "hello\n"));
    await settle();

    // Reloaded, the tab offers the copy its text was kept in.
    const after = { offered: banners(target).map((b) => b.buttons), text: hubFor(TAB)!.text(), queue: queueOf(hubFor(TAB)!.replica()).length, copies: copiesOf("text") };

    expect({ refused, pressed, reloading, after }).toEqual({
      refused: {
        banners: [{
          text: `This browser stopped granting the locks this tab needs to send its edits. ${STILL}`,
          buttons: ["Keep my text as a copy", "Download"],
        }],
        text: "hello!\n",
        queue: 1,
        copies: [],
      },
      pressed: true,
      reloading: { loading: true, banners: [`This browser stopped granting the locks this tab needs to send its edits. ${STILL}`], copies: ["hello!\n"] },
      after: { offered: [["Restore copy (may overwrite others' edits)", "Discard recovery copy"]], text: "hello\n", queue: 0, copies: ["hello!\n"] },
    });
  });
});
