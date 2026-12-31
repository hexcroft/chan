// @vitest-environment jsdom
//
// A reload that keeps the page. A reload nobody chose (here the session-ended cover's Reconnect, which reloads for the app's own reasons) may not cost a tab its text: where the page runs its own departure, in a browser or on a desktop it is not registered with, every tab that needs a recovery copy has one proved after the departure flush and no editor holds input its tab lacks, or the page stays, takes back what it reserved for its next load and says why. The reservations are no part of that proof. A desktop older than the host's question is asked across an await, and when its reload fails the browser reload that takes its place needs the proof again, for an edit made meanwhile. A registered page leaves the proof to its host, and a reload the person asks for is not held back. A desktop that answers that it kept the page is a stay too: what was reserved is taken back, while an answer that the page went leaves it standing.
//
// Each page is loaded through the recovery harness with its own reload boundary and a `sessionStorage` of its own, and its own client session and transport, whose requests the test answers.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, hubOf, pumpedPage, queueOf, TAB, tabOf, typeText } from "../__tests__/pumpedPage";
import { appReload, closePages, openPage, recoveryKeys, settle, unload, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";

/// The clocks faked here: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;
/// What a caller is told when the reload would lose an edit storage refused as full.
const UNKEPT = "unsaved edits would be lost. Recovery copy not kept: this device's storage is full.";

type W = Window & typeof globalThis & { __TAURI_INTERNALS__?: unknown };
type Session = typeof import("./clientSession.svelte");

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
const full = (): DOMException => new DOMException("the store is full", "QuotaExceededError");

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

/// A page that can reload itself for the app's own reasons, with what it told the person.
interface Reloader {
  page: Page;
  session: Session;
  notices: string[];
}

/// The page's own client session, whose resume the server answers, and the notices the page raises. Called right after the page loads, while the module graph is still that page's.
async function reloader(page: Page): Promise<Reloader> {
  const transport = await import("../api/transport");
  transport.setFetchImpl(async () => new Response("{}", { status: 200, headers: { "content-type": "application/json" } }));
  const notices: string[] = [];
  (await import("./notify.svelte")).setNotifyHandler((msg) => notices.push(msg));
  return { page, session: await import("./clientSession.svelte"), notices };
}

/// A window's page with one unconfirmed edit (`insert` typed at the start of DISK), its copy stored unless `stored` is false.
async function writer(client: string, insert: string, stored = true): Promise<Reloader & { id: string }> {
  const page = await pumpedPage(manager, client, DISK, { reload: true });
  const r = await reloader(page);
  await typeText(page, `${insert}${DISK}`);
  if (stored) page.copies.storeAllCopiesNow();
  return { ...r, id: copyIdOf(page) };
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

/// Storage that refuses the recovery copies `refused` matches as full, and records each reservation written meanwhile.
function fullStorage(refused: (key: string, value: string) => boolean = () => true): StorageWatch & { reserved: string[] } {
  const watch = Object.assign(watchStorage(manager), { reserved: [] as string[] });
  watch.writeFault = (key, value) => {
    if (key.startsWith("chan:recovery-reload:")) watch.reserved.push(key);
    return key.startsWith("chan:recovery:") && refused(key, value) ? full() : undefined;
  };
  return watch;
}

/// The reload nobody chose: the page resumes its client session and reloads into it. Answers how often the browser reloaded the page, which unloads it unless `leaves` is false.
async function unaskedReload(r: Reloader, leaves = true): Promise<number> {
  const location = window.location;
  const url = location.href;
  let reloads = 0;
  const reload = (): void => {
    reloads += 1;
    if (leaves) unload(manager, r.page);
  };
  // jsdom's `location.reload` is not configurable, so the whole object is swapped for the call.
  Object.defineProperty(window, "location", { value: { ...location, reload }, configurable: true, writable: true });
  try {
    await r.session.reconnectClient();
  } finally {
    Object.defineProperty(window, "location", { value: location, configurable: true, writable: true });
    window.history.replaceState(null, "", url);
  }
  return reloads;
}

/// Makes the page a desktop webview whose host offers `commands` and answers `reload_window` with `answer`. Returns every other command the page invoked, in order.
function desktop(commands: string[], answer: () => unknown = () => undefined): string[] {
  const invoked: string[] = [];
  const invoke = async (cmd: string): Promise<unknown> => {
    if (cmd === "native_vocabulary") return { version: "0.140.0", build: "t", commands: ["native_vocabulary", ...commands] };
    invoked.push(cmd);
    return cmd === "reload_window" ? answer() : undefined;
  };
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: { invoke, metadata: { currentWindow: { label: "lib-0a1b::w-1" }, currentWebview: { label: "lib-0a1b::w-1" } } },
    configurable: true,
  });
  return invoked;
}

describe("a reload nobody chose, of a page whose edit no copy can keep", () => {
  test("in a browser keeps the page, takes back what it reserved and says why: the copy it still holds is the other window's the moment the page is closed", async () => {
    const a = await writer("a", "A");
    const b = await typedSibling("b");
    const storage = fullStorage();
    await typeText(a.page, `AA${DISK}`);
    const reloads = await unaskedReload(a);
    const kept = { reserved: reservationKeys(), holder: manager.holder(name(a.id)), busy: a.session.clientSession.busy };
    unload(manager, a.page);
    await settle(b);

    expect({ reloads, attempted: storage.reserved, kept, notices: a.notices, offers: offered(b) }).toEqual({
      reloads: 0,
      attempted: [reservationKey(a.id)],
      kept: { reserved: [], holder: "a", busy: false },
      notices: [`session reconnect: ${UNKEPT}`],
      offers: [`claim:A${DISK}`],
    });
  });

  test("reloads at the next try once storage keeps the copy, and the window's next page resumes the edit", async () => {
    const a = await writer("a", "A", false);
    const storage = fullStorage();
    const refused = await unaskedReload(a);
    const copies = recoveryKeys().length;
    storage.writeFault = null;
    const freed = await unaskedReload(a);
    const a2 = await pumpedPage(manager, "a2", DISK, { session: a.page.session });

    expect({ refused, copies, freed, text: hubOf(a2).text(), queue: queueOf(a2, { [a.id]: "a-old" }) }).toEqual({
      refused: 0,
      copies: 0,
      freed: 1,
      text: `A${DISK}`,
      queue: ["a-old:1"],
    });
  });

  test.each([
    ["older than the host's question", ["reload_window"], []],
    ["with the host's question, which the page is not registered for", ["close_preflight_register", "reload_window"], []],
    ["a phone app, after its connection recovered", ["reload_window", "mobile_recover_connection"], ["mobile_recover_connection"]],
  ])("on a desktop %s never asks the app to reload", async (_case, commands, asked) => {
    const a = await writer("a", "A", false);
    fullStorage();
    const invoked = desktop(commands);
    const reloads = await unaskedReload(a);
    delete (window as W).__TAURI_INTERNALS__;

    expect({ invoked, reloads, holder: manager.holder(name(a.id)), notices: a.notices, busy: a.session.clientSession.busy }).toEqual({
      invoked: asked,
      reloads: 0,
      holder: "a",
      notices: [`session reconnect: ${UNKEPT}`],
      busy: false,
    });
  });

  test("stays while any one tab's copy is not kept, though another's is", async () => {
    const page = await openPage(manager, "a", { reload: true });
    const a = await reloader(page);
    // Before the tabs open: a tab opened with unsaved text stores its copy as soon as it holds its id.
    fullStorage((_key, value) => value.includes("edited b"));
    page.harness.resetLayout([
      page.harness.fileTab({ id: "t1", path: "notes/a.md", content: "edited a\n", saved: "a\n", mode: "source" }),
      page.harness.fileTab({ id: "t2", path: "notes/b.md", content: "edited b\n", saved: "b\n", mode: "source" }),
    ]);
    await settle(page);
    const reloads = await unaskedReload(a);

    expect({ reloads, copies: recoveryKeys().length, reserved: reservationKeys(), notices: a.notices }).toEqual({
      reloads: 0,
      copies: 1,
      reserved: [],
      notices: [`session reconnect: ${UNKEPT}`],
    });
  });

  test("stays while an editor holds input its tab's text lacks, though the copy of that text is kept", async () => {
    const a = await writer("a", "A");
    const stop = a.page.tabs.registerPendingEditFlush(TAB, { send: () => {}, hold: () => false, pending: () => true });
    const reloads = await unaskedReload(a);
    stop();

    expect({ reloads, reserved: reservationKeys(), holder: manager.holder(name(a.id)), notices: a.notices }).toEqual({
      reloads: 0,
      reserved: [],
      holder: "a",
      notices: ["session reconnect: unsaved edits would be lost. Recovery copy may be missing your latest input: the editor could not read it in time."],
    });
  });

  test("stays when the proof itself cannot run", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const page = await openPage(manager, "a", { reload: true });
    const a = await reloader(page);
    page.harness.resetLayout([page.harness.fileTab({ id: "t1", path: "notes/a.md", content: "edited a\n", saved: "a\n", mode: "source" })]);
    await settle(page);
    let readable = false;
    page.copies.registerRecoveryHost({
      openFileTabs: page.tabs.openFileTabs,
      tabById: page.tabs.liveFileTabById,
      protects: () => {
        if (!readable) throw new Error("the tab cannot be read");
        return true;
      },
      flushTabIds: () => [],
      holdEdits: () => false,
      sendEdits: () => {},
      busy: () => false,
      replicaOf: () => null,
    });
    const reloads = await unaskedReload(a, false);
    readable = true;

    expect({ reloads, notices: a.notices, busy: a.session.clientSession.busy }).toEqual({
      reloads: 0,
      notices: ["session reconnect: unsaved edits could not be checked"],
      busy: false,
    });
  });

  test("registered with its host only asks the host, which asks for the proof itself", async () => {
    const a = await writer("a", "A", false);
    fullStorage();
    a.page.reload!.desktop.setClosePreflightStanding("registered");
    const invoked = desktop(["close_preflight_register", "reload_window"], () => ({ outcome: "navigated" }));
    const reloads = await unaskedReload(a);
    delete (window as W).__TAURI_INTERNALS__;

    expect({ invoked, reloads, notices: a.notices }).toEqual({ invoked: ["reload_window"], reloads: 0, notices: [] });
  });
});

describe("a reload nobody chose, of a page whose every copy is kept", () => {
  test("reloads though storage refuses the reservation: the copy is stored, and the window's next page resumes it", async () => {
    const a = await writer("a", "A");
    const watch = watchStorage(manager);
    let refused = 0;
    watch.writeFault = (key) => {
      if (!key.startsWith("chan:recovery-reload:")) return undefined;
      refused += 1;
      return full();
    };
    const reloads = await unaskedReload(a);
    watch.writeFault = null;
    const a2 = await pumpedPage(manager, "a2", DISK, { session: a.page.session });

    expect({ refused, reloads, reserved: reservationKeys(), notices: a.notices, text: hubOf(a2).text() }).toEqual({
      refused: 1,
      reloads: 1,
      reserved: [],
      notices: [],
      text: `A${DISK}`,
    });
  });
});

describe("a reload nobody chose, on a desktop older than the host's question, whose reload fails after an edit made while the app was asked", () => {
  /// The writer's page as that desktop's webview, its reload under way and the app asked, with the app's answer still to come. `fail` rejects the answer; `leaving` resolves with how often the browser reloaded the page.
  async function asked(a: Reloader): Promise<{ fail: () => void; leaving: Promise<number> }> {
    let fail: () => void = () => {};
    const invoked = desktop(["reload_window"], () => new Promise<never>((_resolve, reject) => (fail = () => reject("reload failed"))));
    const leaving = unaskedReload(a);
    for (let i = 0; i < 10 && !invoked.includes("reload_window"); i += 1) await settle(a.page);
    if (!invoked.includes("reload_window")) throw new Error("the app was never asked to reload");
    return { fail: () => fail(), leaving };
  }

  test("stays when no copy keeps that edit, takes back what it reserved and says why: the copy it still holds is the other window's the moment the page is closed", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const a = await writer("a", "A");
    const b = await typedSibling("b");
    const { fail, leaving } = await asked(a);
    const whenAsked = reservationKeys();
    const storage = fullStorage();
    await typeText(a.page, `AA${DISK}`);
    fail();
    const reloads = await leaving;
    delete (window as W).__TAURI_INTERNALS__;
    const kept = { reserved: reservationKeys(), holder: manager.holder(name(a.id)), busy: a.session.clientSession.busy };
    unload(manager, a.page);
    await settle(b);

    expect({ whenAsked, reloads, attempted: storage.reserved, kept, notices: a.notices, offers: offered(b) }).toEqual({
      whenAsked: [reservationKey(a.id)],
      reloads: 0,
      attempted: [reservationKey(a.id)],
      kept: { reserved: [], holder: "a", busy: false },
      notices: [`session reconnect: ${UNKEPT}`],
      offers: [`claim:A${DISK}`],
    });
  });

  test("a failed second reservation leaves no first token to delay the window's next page", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const a = await writer("a", "A");
    const { fail, leaving } = await asked(a);
    expect(reservationKeys()).toEqual([reservationKey(a.id)]);
    await typeText(a.page, `AA${DISK}`);
    let refused = 0;
    watchStorage(manager).writeFault = (key) => {
      if (key !== reservationKey(a.id)) return undefined;
      refused++;
      return full();
    };
    fail();
    const reloads = await leaving;
    delete (window as W).__TAURI_INTERNALS__;
    const reserved = reservationKeys();
    const a2 = await pumpedPage(manager, "a2", DISK, { session: a.page.session });

    expect({ refused, reloads, reserved, text: hubOf(a2).text() }).toEqual({ refused: 1, reloads: 1, reserved: [], text: `AA${DISK}` });
  });

  test("reloads once when a copy keeps that edit, and the window's next page resumes it", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const a = await writer("a", "A");
    const { fail, leaving } = await asked(a);
    await typeText(a.page, `AA${DISK}`);
    fail();
    const reloads = await leaving;
    delete (window as W).__TAURI_INTERNALS__;
    const a2 = await pumpedPage(manager, "a2", DISK, { session: a.page.session });

    expect({ reloads, notices: a.notices, reserved: reservationKeys(), text: hubOf(a2).text() }).toEqual({
      reloads: 1,
      notices: [],
      reserved: [],
      text: `AA${DISK}`,
    });
  });
});

describe("a reload the person asks for", () => {
  test("is not held back by an edit no copy can keep", async () => {
    const a = await writer("a", "A", false);
    fullStorage();
    const refusal = await appReload(manager, a.page).then(
      () => null,
      (err: unknown) => String(err),
    );

    expect({ refusal, copies: recoveryKeys().length, holder: manager.holder(name(a.id)) }).toEqual({ refusal: null, copies: 0, holder: null });
  });

  test("is not held back either where a desktop older than the host's question fails to reload and the browser reloads in its place", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const a = await writer("a", "A", false);
    fullStorage();
    desktop(["reload_window"], () => {
      throw "reload failed";
    });
    const refusal = await appReload(manager, a.page).then(
      () => null,
      (err: unknown) => String(err),
    );
    delete (window as W).__TAURI_INTERNALS__;

    expect({ refusal, copies: recoveryKeys().length, holder: manager.holder(name(a.id)) }).toEqual({ refusal: null, copies: 0, holder: null });
  });
});

describe("a desktop that answers the reload", () => {
  test.each([
    ["the person asks for", (a: Reloader) => appReload(manager, a.page)],
    ["nobody chose", (a: Reloader) => unaskedReload(a)],
  ])("that it kept the page, for a reload %s: the reservation is taken back, and the copy is the other window's the moment the page is closed", async (_case, run) => {
    const a = await writer("a", "A");
    const b = await typedSibling("b");
    let asked: string[] = [];
    desktop(["close_preflight_register", "reload_window"], () => {
      asked = reservationKeys();
      return { outcome: "stayed_on_page", reason: "shutting_down" };
    });
    await run(a);
    delete (window as W).__TAURI_INTERNALS__;
    const kept = { reserved: reservationKeys(), holder: manager.holder(name(a.id)), busy: a.session.clientSession.busy };
    unload(manager, a.page);
    await settle(b);

    expect({ asked, kept, notices: a.notices, offers: offered(b) }).toEqual({
      asked: [reservationKey(a.id)],
      kept: { reserved: [], holder: "a", busy: false },
      notices: [],
      offers: [`claim:A${DISK}`],
    });
  });

  test.each([
    ["that the page went", { outcome: "navigated" }],
    ["with nothing, as an app older than the answer does", undefined],
  ])("%s: the reservation stands for the window's next page, and the other window offers nothing", async (_case, answer) => {
    const a = await writer("a", "A");
    const b = await typedSibling("b");
    desktop(["close_preflight_register", "reload_window"], () => answer);
    await unaskedReload(a);
    delete (window as W).__TAURI_INTERNALS__;
    // The host replaces the page with no unload event.
    manager.kill(a.page.id);
    await settle(b);

    expect({ reserved: reservationKeys(), notices: a.notices, offers: offered(b) }).toEqual({
      reserved: [reservationKey(a.id)],
      notices: [],
      offers: [],
    });
  });
});
