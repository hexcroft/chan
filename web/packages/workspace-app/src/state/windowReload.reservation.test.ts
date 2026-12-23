// @vitest-environment jsdom
//
// Which of a window's leaves reserve its recovery copies for its next page load. A reload the app runs reserves them after the flush that stores them, and a reload the desktop host runs after asking the page reserves them in the page's departure steps. A host that refuses the reload keeps the page, and what was reserved for it is taken back; a desktop too old to ask reloads through the browser with the reservation standing. A window that cannot keep the reload's token in its `sessionStorage` reserves nothing, a window the library discarded writes nothing, and a reservation storage refuses keeps neither the copies from being stored, nor the next copy from being reserved, nor the page from reloading.
//
// Each page is loaded through the recovery harness with its own reload boundary (`windowReload`, `reloadWindow`) and a `sessionStorage` of its own, which the next page of the same window is given again.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, hubOf, pumpedPage, queueOf, tabOf, typeText } from "../__tests__/pumpedPage";
import { appReload, closePages, hostReload, openPage, recoveryKeys, settle, stored, unload, watchStorage, type Page } from "../__tests__/recoveryHarness";

/// The clocks faked here: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;
const GRACE = 5_000;

type W = Window & typeof globalThis & { __TAURI_INTERNALS__?: unknown };

let manager: FakeLockManager;

beforeEach(() => {
  vi.useFakeTimers({ toFake: [...CLOCKS] });
  manager = new FakeLockManager();
  localStorage.clear();
  sessionStorage.clear();
});

afterEach(() => {
  closePages();
  delete (window as W).__TAURI_INTERNALS__;
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
  sessionStorage.clear();
});

const name = (id: string): string => `chan:copy:${id}`;
const reservationKey = (id: string): string => `chan:recovery-reload:${id}`;
/// Where a window's `sessionStorage` keeps the token of its last reload.
const TOKEN = "chan.recovery.reload";

function reservation(id: string): unknown {
  const raw = localStorage.getItem(reservationKey(id));
  return raw === null ? null : JSON.parse(raw);
}

function reservationKeys(): string[] {
  const keys: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i);
    if (key !== null && key.startsWith("chan:recovery-reload:")) keys.push(key);
  }
  return keys.sort();
}

function offered(p: Page): string[] {
  return p.offers.copyOffers(tabOf(p).tabLifetimeId).map((o) => `${o.source}:${o.text}`);
}

/// A window's page with one unconfirmed edit (`insert` typed at the start of DISK) and its copy stored, with its reload boundary loaded. `session`: the window's `sessionStorage` when it is not a usable one of its own (null: the page may not use it).
async function writer(client: string, insert: string, session?: Storage | null): Promise<{ page: Page; id: string }> {
  const page = await pumpedPage(manager, client, DISK, { reload: true, ...(session === undefined ? {} : { session }) });
  await typeText(page, `${insert}${DISK}`);
  page.copies.storeAllCopiesNow();
  return { page, id: copyIdOf(page) };
}

/// The other window's page, loaded while the writer lives and typed in since.
async function typedSibling(client: string): Promise<Page> {
  const page = await pumpedPage(manager, client);
  page.sync!.goLive();
  await typeText(page, `${DISK}B`);
  page.sync!.land();
  await settle(page);
  return page;
}

/// Makes the page a desktop webview whose host offers `commands` and answers `reload_window` through `reload`, which is handed the reservation keys stored when the host is asked.
function desktop(commands: string[], reload: (reserved: string[]) => unknown): void {
  const invoke = async (cmd: string): Promise<unknown> => {
    if (cmd === "native_vocabulary") return { version: "0.140.0", build: "t", commands: ["native_vocabulary", ...commands] };
    if (cmd === "reload_window") return reload(reservationKeys());
    return undefined;
  };
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: { invoke, metadata: { currentWindow: { label: "lib-0a1b::w-1" }, currentWebview: { label: "lib-0a1b::w-1" } } },
    configurable: true,
  });
}

describe("a reload the desktop host runs after asking the page", () => {
  test("reserves the copies in the page's departure steps: the window's next page resumes its copy and the other window offers nothing", async () => {
    const a = await writer("a", "A");
    const b = await typedSibling("b");
    const at = Date.now();
    hostReload(manager, a.page);
    await settle(b);
    const gone = { reserved: reservation(a.id), offers: offered(b), holder: manager.holder(name(a.id)) };
    const token = a.page.session!.getItem(TOKEN);
    const a2 = await pumpedPage(manager, "a2", DISK, { session: a.page.session });
    await settle(b);

    expect({ gone, successor: { text: hubOf(a2).text(), queue: queueOf(a2, { [a.id]: "a-old" }) }, offers: offered(b), reserved: reservationKeys() }).toEqual({
      gone: { reserved: { format: 1, reload: token, until: at + GRACE }, offers: [], holder: null },
      successor: { text: `A${DISK}`, queue: ["a-old:1"] },
      offers: [],
      reserved: [],
    });
  });
});

describe("a reload the app runs on a desktop", () => {
  test("that the host refuses takes the reservation back: the page stays, and its copy is the other window's the moment the page is closed", async () => {
    const a = await writer("a", "A");
    const b = await typedSibling("b");
    let asked: string[] = [];
    desktop(["close_preflight_register", "reload_window"], (reserved) => {
      asked = reserved;
      throw "reload busy";
    });
    await expect(appReload(manager, a.page)).rejects.toThrow("reload busy");
    delete (window as W).__TAURI_INTERNALS__;
    const kept = { reserved: reservationKeys(), holder: manager.holder(name(a.id)) };
    unload(manager, a.page);
    await settle(b);

    expect({ asked, kept, offers: offered(b) }).toEqual({
      asked: [reservationKey(a.id)],
      kept: { reserved: [], holder: "a" },
      offers: [`claim:A${DISK}`],
    });
  });

  test("older than the host's question, whose reload fails, reloads through the browser with the reservation standing", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const a = await writer("a", "A");
    const b = await typedSibling("b");
    desktop(["reload_window"], () => {
      throw "reload failed";
    });
    await appReload(manager, a.page);
    delete (window as W).__TAURI_INTERNALS__;
    await settle(b);

    expect({ reserved: reservationKeys(), offers: offered(b), holder: manager.holder(name(a.id)) }).toEqual({
      reserved: [reservationKey(a.id)],
      offers: [],
      holder: null,
    });
  });
});

describe("a reload the app runs", () => {
  test("reserves nothing for a window that cannot keep the reload's token, whose page may not use its store or whose store refuses the write: its copy is the next window's at once, beside a reserved one that is left", async () => {
    const a = await writer("a", "A");
    const n = await writer("n", "N", null);
    // The newest copy, so the next window's load resumes it and offers the other.
    vi.advanceTimersByTime(10);
    const q = await writer("q", "Q");
    vi.spyOn(q.page.session!, "setItem").mockImplementation(() => {
      throw new DOMException("the store is full", "QuotaExceededError");
    });
    for (const w of [a, n, q]) await appReload(manager, w.page);
    const reserved = reservationKeys();
    const c = await pumpedPage(manager, "c");

    expect({ reserved, copies: recoveryKeys().length, holders: [a, n, q].map((w) => manager.holder(name(w.id))), next: { text: hubOf(c).text(), offers: offered(c) } }).toEqual({
      reserved: [reservationKey(a.id)],
      copies: 3,
      holders: [null, "c", "c"],
      next: { text: `Q${DISK}`, offers: [`claim:N${DISK}`] },
    });
  });

  test("reserves only a copy its id's lock protects", async () => {
    const edited = (p: Page, text: string) => p.harness.fileTab({ id: "t1", path: "notes/a.md", content: text, saved: "saved\n", mode: "source" });
    const a = await openPage(manager, "a", { reload: true });
    a.harness.resetLayout([edited(a, "locked\n")]);
    await settle(a);
    const id = a.copies.copyFieldsOf(a.harness.readTab("t1")!.tabLifetimeId).copyId!;
    const u = await openPage(manager, "u", { reload: true, locks: null });
    u.harness.resetLayout([edited(u, "unlocked\n")]);
    await settle(u);
    await appReload(manager, a);
    await appReload(manager, u);

    expect({
      copies: recoveryKeys().map((k) => [(stored(k) as { text: string }).text, (stored(k) as { lock: boolean }).lock]).sort(),
      reserved: reservationKeys(),
      // A reload with nothing to reserve leaves no token either.
      tokens: [a.session!.getItem(TOKEN) !== null, u.session!.getItem(TOKEN)],
    }).toEqual({
      copies: [["locked\n", true], ["unlocked\n", false]],
      reserved: [reservationKey(id)],
      tokens: [true, null],
    });
  });

  test("writes nothing for a window the library discarded", async () => {
    const a = await writer("a", "A");
    const store = await import("./store.svelte");
    a.page.reload!.hooks.runBeforeReloadHooks();
    const live = reservationKeys();
    localStorage.removeItem(reservationKey(a.id));
    store.onWatchEvent({ type: "window_command", window_id: a.page.client.sessionWindowId(), command: "window_discarded" });
    await settle(a.page);
    a.page.reload!.hooks.runBeforeReloadHooks();
    a.page.reload!.steps.runReloadDepartureSteps();

    expect({ live, discarded: store.isWindowDiscardedByLibrary(), reserved: reservationKeys() }).toEqual({
      live: [reservationKey(a.id)],
      discarded: true,
      reserved: [],
    });
  });

  test("whose reservation storage refuses still stores every copy, reserves the next copy and reloads", async () => {
    const a = await openPage(manager, "a", { reload: true });
    a.harness.resetLayout([
      a.harness.fileTab({ id: "t1", path: "notes/a.md", content: "edited a\n", saved: "a\n", mode: "source" }),
      a.harness.fileTab({ id: "t2", path: "notes/b.md", content: "edited b\n", saved: "b\n", mode: "source" }),
    ]);
    await settle(a);
    const ids = ["t1", "t2"].map((t) => a.copies.copyFieldsOf(a.harness.readTab(t)!.tabLifetimeId).copyId!);
    const watch = watchStorage(manager);
    let refused = 0;
    watch.writeFault = (key) => {
      if (!key.startsWith("chan:recovery-reload:") || refused > 0) return undefined;
      refused += 1;
      return new DOMException("the store is full", "QuotaExceededError");
    };
    await appReload(manager, a);
    watch.writeFault = null;

    expect({
      refused,
      copies: recoveryKeys().map((k) => [(stored(k) as { text: string }).text, (stored(k) as { lock: boolean }).lock]).sort(),
      reserved: reservationKeys(),
      holders: ids.map((id) => manager.holder(name(id))),
    }).toEqual({
      refused: 1,
      copies: [["edited a\n", true], ["edited b\n", true]],
      reserved: [reservationKey(ids[1]!)],
      holders: [null, null],
    });
  });
});
