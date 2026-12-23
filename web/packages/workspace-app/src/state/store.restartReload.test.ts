// @vitest-environment jsdom
//
// The reload a server restart asks for, on a page whose tab holds an edit the server has not confirmed. The fixed wait for the tab ends at its deadline, and the end of the wait alone never costs the tab its text: where storage keeps no copy of the edit the page stays, says why on the status bar, and tries again at its next show, reloading once a copy is kept, so the window's next page resumes the edit. A desktop that answers that it kept the page leaves the page on the process it booted on, with nothing reserved for a next load, and the next show asks again.
//
// The page is loaded through the recovery harness with its own reload boundary and store; each `window_shown` reads the server instance the test answers.

import { afterEach, beforeEach, expect, test, vi, type MockInstance } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, hubOf, pumpedPage, queueOf, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, recoveryKeys, settle, unload, watchStorage, type Page } from "../__tests__/recoveryHarness";

/// The clocks faked here: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;
/// How long a restart's reload waits for the tabs.
const WAIT = 10_000;

type W = Window & typeof globalThis & { __TAURI_INTERNALS__?: unknown };
type Store = typeof import("./store.svelte");

let manager: FakeLockManager;
let originalLocation: Location;
let reload: ReturnType<typeof vi.fn>;

beforeEach(() => {
  vi.useFakeTimers({ toFake: [...CLOCKS] });
  manager = new FakeLockManager();
  localStorage.clear();
  sessionStorage.clear();
  originalLocation = window.location;
  reload = vi.fn();
  // jsdom's `location.reload` is not configurable, so the whole object is swapped.
  Object.defineProperty(window, "location", { value: { ...originalLocation, reload }, configurable: true, writable: true });
});

afterEach(() => {
  closePages();
  delete (window as W).__TAURI_INTERNALS__;
  const url = originalLocation.href;
  Object.defineProperty(window, "location", { value: originalLocation, configurable: true, writable: true });
  window.history.replaceState(null, "", url);
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
  sessionStorage.clear();
});

function reservationKeys(): string[] {
  const keys: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i);
    if (key !== null && key.startsWith("chan:recovery-reload:")) keys.push(key);
  }
  return keys.sort();
}

interface Booted {
  page: Page;
  store: Store;
  id: string;
  health: MockInstance;
}

/// A window's page with one unconfirmed edit (`A` typed at the start of DISK), its copy stored unless `stored` is false, booted on server process "a". A browser reload unloads it.
async function writer(stored: boolean): Promise<Booted> {
  const page = await pumpedPage(manager, "a", DISK, { reload: true });
  const store = await import("./store.svelte");
  const health = vi.spyOn(page.client.api, "health");
  reload.mockImplementation(() => unload(manager, page));
  await typeText(page, `A${DISK}`);
  if (stored) page.copies.storeAllCopiesNow();
  const b = { page, store, id: copyIdOf(page), health };
  await show(b, "a");
  return b;
}

/// The window is shown while the server process `instance` answers.
async function show(b: Booted, instance: string): Promise<void> {
  b.health.mockResolvedValue({ instance } as never);
  b.store.onWatchEvent({ type: "window_command", window_id: b.page.client.sessionWindowId(), command: "window_shown" });
  await settle(b.page);
}

async function pass(b: Booted, ms: number): Promise<void> {
  await vi.advanceTimersByTimeAsync(ms);
  await settle(b.page);
}

test("at the deadline, a page whose edit no copy can keep stays and says why, then reloads at a later show once storage keeps the copy, and the window's next page resumes the edit", async () => {
  vi.spyOn(console, "warn").mockImplementation(() => {});
  const b = await writer(false);
  const watch = watchStorage(manager);
  watch.writeFault = (key) => (key.startsWith("chan:recovery:") ? new DOMException("the store is full", "QuotaExceededError") : undefined);
  await show(b, "b");
  await pass(b, WAIT - 1);
  const before = { reloads: reload.mock.calls.length, needsCopy: b.page.copies.needsCopy(tabOf(b.page)) };
  await pass(b, 1);
  const refused = { reloads: reload.mock.calls.length, copies: recoveryKeys().length, status: b.store.ui.status, kind: b.store.ui.statusKind };
  watch.writeFault = null;
  await show(b, "b");
  await pass(b, WAIT - 1);
  const waiting = reload.mock.calls.length;
  await pass(b, 1);
  const freed = { reloads: reload.mock.calls.length, copies: recoveryKeys().length };
  const next = await pumpedPage(manager, "a2", DISK, { session: b.page.session });

  expect({ before, refused, waiting, freed, next: { text: hubOf(next).text(), queue: queueOf(next, { [b.id]: "a-old" }) } }).toEqual({
    before: { reloads: 0, needsCopy: true },
    refused: {
      reloads: 0,
      copies: 0,
      status: "the server restarted, but this window was not reloaded: unsaved edits would be lost. Recovery copy not kept: this device's storage is full.",
      kind: "persistent",
    },
    waiting: 0,
    freed: { reloads: 1, copies: 1 },
    next: { text: `A${DISK}`, queue: ["a-old:1"] },
  });
});

test("a desktop that answers that it kept the page leaves nothing reserved, and the next show asks it again", async () => {
  const b = await writer(true);
  let asked = 0;
  let reservedWhenAsked: string[] = [];
  /// The page is a desktop webview, not registered with its host, while the deadline passes.
  async function deadlineOnDesktop(): Promise<void> {
    const invoke = async (cmd: string): Promise<unknown> => {
      if (cmd === "native_vocabulary") return { version: "0.140.0", build: "t", commands: ["native_vocabulary", "close_preflight_register", "reload_window"] };
      if (cmd !== "reload_window") return undefined;
      asked += 1;
      reservedWhenAsked = reservationKeys();
      return { outcome: "stayed_on_page", reason: "shutting_down" };
    };
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      value: { invoke, metadata: { currentWindow: { label: "lib-0a1b::w-1" }, currentWebview: { label: "lib-0a1b::w-1" } } },
      configurable: true,
    });
    await pass(b, WAIT);
    delete (window as W).__TAURI_INTERNALS__;
  }
  await show(b, "b");
  await deadlineOnDesktop();
  const first = { asked, reservedWhenAsked, reserved: reservationKeys(), holder: manager.holder(`chan:copy:${b.id}`) };
  await show(b, "b");
  await deadlineOnDesktop();

  expect({ first, asked, reloads: reload.mock.calls.length }).toEqual({
    first: { asked: 1, reservedWhenAsked: [`chan:recovery-reload:${b.id}`], reserved: [], holder: "a" },
    asked: 2,
    reloads: 0,
  });
});
