// @vitest-environment jsdom
//
// Whose a recovery copy is across a reload its window runs itself, while another window shows the same file. The reloading window reserves each copy it holds for its next page load, under a token it leaves in its own `sessionStorage`: that load resumes the copy under the copy's own id, ahead of any newer copy another writer left, and a page of any other window that is handed the copy's id meanwhile, a duplicate of the reloading window among them, gives it back untouched and asks once more when the reservation ends. A window the person closes reserves nothing, so its copy goes to the other window at once; a reload whose next page never comes leaves the copy to the other window after five seconds, however far ahead its reservation's time reads.
//
// Each page is loaded through `pumpedPage` (fresh module instances over the one jsdom localStorage and one FakeLockManager, the page's own socket doubles), with a `sessionStorage` of its own: the next page of the same window is given the same store, and a duplicate of a window a copy of it. A reload the app runs goes through the page's own `reloadWindow`.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  appReload,
  closePages,
  openPage,
  pagehide,
  PageSession,
  pageshow,
  plantReplica,
  plantText,
  recoveryKeys,
  settle,
  storageEvent,
  stored,
  unload,
  type Page,
} from "../__tests__/recoveryHarness";
import { asksFor, copyIdOf, DISK, fileAnswer, hubOf, PATH, pumpedPage, pushesOf, queueOf, queuedCopy, TAB, tabOf, typeText } from "../__tests__/pumpedPage";

/// The clocks faked here: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;
/// How long a reservation stands.
const GRACE = 5_000;

let manager: FakeLockManager;

beforeEach(() => {
  vi.useFakeTimers({ toFake: [...CLOCKS] });
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

const name = (id: string): string => `chan:copy:${id}`;
const reservationKey = (id: string): string => `chan:recovery-reload:${id}`;
/// Where a window's `sessionStorage` keeps the token of its last reload.
const TOKEN = "chan.recovery.reload";

/// The reservation stored for copy `id`, or null.
function reservation(id: string): unknown {
  const raw = localStorage.getItem(reservationKey(id));
  return raw === null ? null : JSON.parse(raw);
}

/// Every stored reservation key, sorted.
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

/// What the page's tab holds and what its sockets carried, with `names` standing for the ids a test cannot spell and "fresh" for any other.
function reading(p: Page, names: Record<string, string>) {
  const named = (id: string | null): string => names[id ?? ""] ?? "fresh";
  return {
    text: hubOf(p).text(),
    queue: p.replica.queueOf(hubOf(p).replica()).map((u) => `${named(u.client)}:${u.seq}`),
    attaches: p.sync!.docSockets.map((s) => named(s.param("client"))),
    pushes: p.sync!.docSockets.flatMap((s) => s.pushes()).map((push) => push.updates.map((u) => `${named(u.clientID)}:${u.seq}`)),
    offers: offered(p),
  };
}

/// A window's page with one unconfirmed edit (`insert` typed at the start of DISK), able to reload itself. Its copy is stored already unless `stored` is false: the edit is then younger than the copy's write delay, and only a leave's flush stores it.
async function writer(client: string, insert: string, stored = true, session: Storage = new PageSession()): Promise<{ page: Page; id: string }> {
  const page = await pumpedPage(manager, client, DISK, { reload: true, session });
  await typeText(page, `${insert}${DISK}`);
  if (stored) page.copies.storeAllCopiesNow();
  return { page, id: copyIdOf(page) };
}

/// The other window's page, loaded while the writer lives, so its request for the writer's copy id waits, and live on its socket. `typed`: the person typed in it since, and the edit landed.
async function sibling(client: string, typed: boolean, options: { session?: Storage; reload?: boolean } = {}): Promise<Page> {
  const page = await pumpedPage(manager, client, DISK, options);
  page.sync!.goLive();
  await settle(page);
  if (typed) {
    await typeText(page, `${DISK}B`);
    page.sync!.land();
    await settle(page);
  }
  return page;
}

/// The next page load of the window of `of`, which keeps that window's `sessionStorage`, live on its socket.
async function successor(client: string, of: Page): Promise<Page> {
  const page = await pumpedPage(manager, client, DISK, { session: of.session });
  page.sync!.goLive();
  await settle(page);
  return page;
}

async function settleAll(...pages: Page[]): Promise<void> {
  for (const p of pages) await settle(p);
}

describe("a window reloads itself beside a window showing the same file", () => {
  test("its next page resumes the copy under the copy's id and pushes its run; the other window, typed in since its load, offers and resumes nothing", async () => {
    const a = await writer("a", "A");
    const names = { [a.id]: "a-old" };
    const b = await sibling("b", true);
    const waiting = manager.waiting(name(a.id));
    const at = Date.now();
    // A token an earlier reload of the window left is written over.
    a.page.session!.setItem(TOKEN, "earlier");
    await appReload(manager, a.page);
    await settle(b);
    const token = a.page.session!.getItem(TOKEN);
    const gone = { offers: offered(b), holder: manager.holder(name(a.id)), reserved: reservation(a.id), minted: token !== null && token !== "earlier" };
    const a2 = await successor("a2", a.page);
    await settleAll(b, a2);
    const loaded = { successor: reading(a2, names), sibling: reading(b, names), reserved: reservationKeys(), holder: manager.holder(name(a.id)) };
    vi.advanceTimersByTime(GRACE + 1);
    await settleAll(b, a2);

    expect({ waiting, gone, loaded, later: { sibling: reading(b, names), successor: reading(a2, names).text } }).toEqual({
      waiting: 1,
      gone: { offers: [], holder: null, reserved: { format: 1, reload: token, until: at + GRACE }, minted: true },
      loaded: {
        successor: { text: `A${DISK}`, queue: ["a-old:1"], attaches: ["a-old"], pushes: [["a-old:1"]], offers: [] },
        sibling: { text: `${DISK}B`, queue: [], attaches: ["fresh"], pushes: [["fresh:1"]], offers: [] },
        reserved: [],
        holder: "a2",
      },
      later: { sibling: { text: `${DISK}B`, queue: [], attaches: ["fresh"], pushes: [["fresh:1"]], offers: [] }, successor: `A${DISK}` },
    });
  });

  test("its next page resumes the copy; the other window, untouched since its load, does not resume it late", async () => {
    const a = await writer("a", "A");
    const names = { [a.id]: "a-old" };
    const b = await sibling("b", false);
    await appReload(manager, a.page);
    await settle(b);
    const gone = reading(b, names);
    const a2 = await successor("a2", a.page);
    await settleAll(b, a2);
    const loaded = { successor: reading(a2, names), sibling: reading(b, names) };
    vi.advanceTimersByTime(GRACE + 1);
    await settleAll(b, a2);

    const untouched = { text: DISK, queue: [], attaches: ["fresh"], pushes: [], offers: [] };
    expect({ gone, loaded, later: reading(b, names) }).toEqual({
      gone: untouched,
      loaded: {
        successor: { text: `A${DISK}`, queue: ["a-old:1"], attaches: ["a-old"], pushes: [["a-old:1"]], offers: [] },
        sibling: untouched,
      },
      later: untouched,
    });
  });

  for (const first of ["a", "b"] as const) {
    test(`both windows reload themselves at once and window ${first}'s next page loads first: each resumes its own copy and neither offers the other's`, async () => {
      // Neither copy is stored before its window's reload: the reload's flush stores it, and the reservation names what that flush stored.
      const a = await writer("a", "A", false);
      const b = await writer("b", "B", false);
      const names = { [a.id]: "a-old", [b.id]: "b-old" };
      const unstored = recoveryKeys().length;
      await appReload(manager, a.page);
      vi.advanceTimersByTime(10);
      await appReload(manager, b.page);
      const pages: Record<string, Page> = {};
      for (const w of first === "a" ? (["a", "b"] as const) : (["b", "a"] as const)) pages[w] = await successor(`${w}2`, { a, b }[w].page);
      await settleAll(pages.a!, pages.b!);
      const loaded = { a: reading(pages.a!, names), b: reading(pages.b!, names), reserved: reservationKeys() };
      vi.advanceTimersByTime(GRACE + 1);
      await settleAll(pages.a!, pages.b!);

      const resumed = (w: string, insert: string) => ({ text: `${insert}${DISK}`, queue: [`${w}-old:1`], attaches: [`${w}-old`], pushes: [[`${w}-old:1`]], offers: [] });
      const shown = (p: Page) => ({ text: hubOf(p).text(), offers: offered(p) });
      expect({ unstored, loaded, later: { a: shown(pages.a!), b: shown(pages.b!) } }).toEqual({
        unstored: 0,
        loaded: { a: resumed("a", "A"), b: resumed("b", "B"), reserved: [] },
        later: { a: { text: `A${DISK}`, offers: [] }, b: { text: `B${DISK}`, offers: [] } },
      });
    });
  }

  test("a duplicate of the window, made before the reload and showing the same file, gives the copy back as any other window does, and its own reload is kept for its own next page", async () => {
    // The window ran a reload before the browser duplicated it, so the duplicate starts with that reload's token.
    const first = new PageSession();
    first.setItem(TOKEN, "earlier");
    const a = await writer("a", "A", true, first);
    const d = await sibling("d", true, { session: new PageSession(a.page.session!), reload: true });
    const names = { [a.id]: "a-old" };
    await appReload(manager, a.page);
    await settle(d);
    const gone = { offers: offered(d), holder: manager.holder(name(a.id)), duplicateToken: d.session!.getItem(TOKEN) };
    const a2 = await successor("a2", a.page);
    await settleAll(d, a2);
    const loaded = { successor: reading(a2, names), duplicate: { text: hubOf(d).text(), offers: offered(d) }, reserved: reservationKeys() };

    // The duplicate types and reloads itself in its turn, beside the first window's page, which hears of its copy as a browser tells it.
    await typeText(d, `D${DISK}B`);
    const id = copyIdOf(d);
    await appReload(manager, d);
    const key = recoveryKeys().find((k) => (stored(k) as { id: string }).id === id)!;
    storageEvent(a2, key, null, localStorage.getItem(key));
    await settle(a2);
    const turned = { asked: asksFor(a2, id), offers: offered(a2), holder: manager.holder(name(id)) };
    const d2 = await successor("d2", d);
    await settleAll(a2, d2);

    expect({ gone, loaded, turned, duplicateNext: { text: hubOf(d2).text(), queue: reading(d2, { [id]: "d-old" }).queue, offers: offered(d2) }, firstWindow: offered(a2) }).toEqual({
      gone: { offers: [], holder: null, duplicateToken: "earlier" },
      loaded: {
        successor: { text: `A${DISK}`, queue: ["a-old:1"], attaches: ["a-old"], pushes: [["a-old:1"]], offers: [] },
        duplicate: { text: `${DISK}B`, offers: [] },
        reserved: [],
      },
      turned: { asked: 1, offers: [], holder: null },
      duplicateNext: { text: `D${DISK}B`, queue: ["d-old:2"], offers: [] },
      firstWindow: [],
    });
  });

  test("its next page takes the copy it reserved before a newer copy a closed window left, which it offers", async () => {
    const a = await writer("a", "A");
    const names = { [a.id]: "a-old" };
    vi.advanceTimersByTime(10);
    plantReplica({ path: PATH, id: "n", copy: queuedCopy("n"), lineage: [{ id: "n", upTo: 1 }], writtenAt: Date.now() });
    await appReload(manager, a.page);
    const a2 = await successor("a2", a.page);

    expect({ successor: reading(a2, names), holders: [manager.holder(name(a.id)), manager.holder(name("n"))] }).toEqual({
      successor: { text: `A${DISK}`, queue: ["a-old:1"], attaches: ["a-old"], pushes: [["a-old:1"]], offers: [`claim:X${DISK}`] },
      holders: ["a2", "a2"],
    });
  });

  test("its next page, asleep while its load waits for the copy's id, takes the reservation only once it has woken", async () => {
    const a = await writer("a", "A");
    await appReload(manager, a.page);
    const a2 = await openPage(manager, "a2", { sync: true, session: a.page.session });
    a2.harness.resetLayout([a2.harness.fileTab({ id: TAB, path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
    await settle(a2);
    // The grant of the copy's id reaches the page only after it went to sleep.
    let letGo!: () => void;
    a2.faults.late = { names: (n) => n === name(a.id), until: new Promise<void>((resolve) => (letGo = resolve)) };
    vi.spyOn(a2.client.api, "readStream").mockResolvedValue(fileAnswer(DISK));
    const loading = a2.tabs.reloadTabFromDisk(TAB);
    await settle(a2);
    pagehide(a2, true);
    letGo();
    await loading;
    await settle(a2);
    const asleep = { armed: a2.copies.doubtArmed(), reserved: reservationKeys(), holder: manager.holder(name(a.id)) };
    pageshow(a2, true);
    await settle(a2);

    expect({ asleep, armed: a2.copies.doubtArmed(), reserved: reservationKeys(), text: hubOf(a2).text(), offers: offered(a2) }).toEqual({
      asleep: { armed: true, reserved: [reservationKey(a.id)], holder: "a2" },
      armed: false,
      reserved: [],
      text: DISK,
      offers: [`claim:A${DISK}`],
    });
  });

  // Control: no reload was run, so nothing is reserved and the copy is the other window's the moment its writer is gone.
  test("a window the person closes reserves nothing: the other window offers its copy at once", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", true);
    unload(manager, a.page);
    await settle(b);

    expect({ reserved: reservationKeys(), offers: offered(b), holder: manager.holder(name(a.id)) }).toEqual({
      reserved: [],
      offers: [`claim:A${DISK}`],
      holder: "b",
    });
  });
});

describe("a window reloads itself and its next page never loads", () => {
  test("the other window gives the copy back, asks for its id once more when the reservation ends and not before, and offers it then", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", true);
    const before = asksFor(b, a.id);
    await appReload(manager, a.page);
    await settle(b);
    const key = recoveryKeys().find((k) => (stored(k) as { id: string }).id === a.id)!;
    const seen: Array<{ asks: number; offers: string[]; holder: string | null }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ asks: asksFor(b, a.id) - before, offers: offered(b), holder: manager.holder(name(a.id)) });
    };
    await look();
    vi.advanceTimersByTime(GRACE / 2);
    // The offers are decided again from storage meanwhile, as any change to a copy makes them.
    storageEvent(b, key, null, localStorage.getItem(key));
    await look();
    vi.advanceTimersByTime(GRACE / 2 - 1);
    await look();
    vi.advanceTimersByTime(1);
    await look();
    const reservedAtTheEnd = reservationKeys();
    vi.advanceTimersByTime(2 * GRACE);
    await look();

    const waited = { asks: 0, offers: [], holder: null };
    const taken = { asks: 1, offers: [`claim:A${DISK}`], holder: "b" };
    expect({ seen, reservedAtTheEnd }).toEqual({ seen: [waited, waited, waited, taken, taken], reservedAtTheEnd: [] });
  });

  test("the other window's tab, closed while it waits, asks for the id no more", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", true);
    await appReload(manager, a.page);
    await settle(b);
    const waited = { offers: offered(b), asks: asksFor(b, a.id) };
    b.harness.resetLayout([]);
    await settle(b);
    vi.advanceTimersByTime(2 * GRACE);
    await settle(b);

    expect({ offers: waited.offers, asksSince: asksFor(b, a.id) - waited.asks, holder: manager.holder(name(a.id)) }).toEqual({
      offers: [],
      asksSince: 0,
      holder: null,
    });
  });

  test("the other window, untouched since its load, resumes the copy when the reservation ends", async () => {
    const a = await writer("a", "A");
    const names = { [a.id]: "a-old" };
    const b = await sibling("b", false);
    await appReload(manager, a.page);
    await settle(b);
    vi.advanceTimersByTime(GRACE - 1);
    await settle(b);
    const waited = { text: hubOf(b).text(), offers: offered(b) };
    vi.advanceTimersByTime(1);
    await settle(b);

    expect({ waited, text: hubOf(b).text(), queue: queueOf(b, names), attach: reading(b, names).attaches.at(-1), offers: offered(b), reserved: reservationKeys() }).toEqual({
      waited: { text: DISK, offers: [] },
      text: `A${DISK}`,
      queue: ["a-old:1"],
      attach: "a-old",
      offers: [],
      reserved: [],
    });
  });
});

describe("a reservation another window left", () => {
  test("is deferred to for five seconds and no longer when its time reads far ahead", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n" });
    localStorage.setItem(reservationKey("x"), JSON.stringify({ format: 1, reload: "w", until: Date.now() + 3_600_000 }));
    const b = await pumpedPage(manager, "b");
    const seen: Array<{ asks: number; offers: string[]; reserved: string[] }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ asks: asksFor(b, "x"), offers: offered(b), reserved: reservationKeys() });
    };
    await look();
    vi.advanceTimersByTime(GRACE - 1);
    await look();
    vi.advanceTimersByTime(1);
    await look();

    const waited = { asks: 1, offers: [], reserved: [reservationKey("x")] };
    expect({ seen, kept: localStorage.getItem(key) !== null }).toEqual({
      seen: [waited, waited, { asks: 2, offers: ["claim:theirs\n"], reserved: [] }],
      kept: true,
    });
  });

  test("that holds nothing a reload writes keeps no copy from the page handed its id, and is removed", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", true);
    localStorage.setItem(reservationKey(a.id), JSON.stringify({ format: 1, reload: "w" }));
    unload(manager, a.page);
    await settle(b);

    expect({ offers: offered(b), reserved: reservationKeys() }).toEqual({ offers: [`claim:A${DISK}`], reserved: [] });
  });

  test("that has run out, or holds no reservation, is removed as a page loads and keeps no copy from a load", async () => {
    plantReplica({ path: PATH, id: "x", copy: queuedCopy("x"), lineage: [{ id: "x", upTo: 1 }] });
    const now = Date.now();
    localStorage.setItem(reservationKey("x"), JSON.stringify({ format: 1, reload: "w", until: now }));
    localStorage.setItem(reservationKey("gone"), JSON.stringify({ format: 1, reload: "w", until: now - 60_000 }));
    // Values no reload writes: not JSON, another format, no token, no time, a time that is no number or no finite one.
    const damaged = ["{", '{"format":2,"reload":"w","until":9e15}', '{"format":1,"reload":"","until":9e15}', '{"format":1,"reload":7,"until":9e15}', '{"format":1,"reload":"w"}', '{"format":1,"reload":"w","until":"9e15"}', '{"format":1,"reload":"w","until":1e999}'];
    damaged.forEach((value, i) => localStorage.setItem(reservationKey(`damaged${i}`), value));
    localStorage.setItem(reservationKey("standing"), JSON.stringify({ format: 1, reload: "w", until: now + 1 }));
    const idle = await openPage(manager, "idle");
    const atLoad = reservationKeys();
    idle.close();
    const b = await pumpedPage(manager, "b");

    expect({ atLoad, hub: { text: hubOf(b).text(), queue: queueOf(b) }, offers: offered(b), holder: manager.holder(name("x")) }).toEqual({
      atLoad: [reservationKey("standing")],
      hub: { text: `X${DISK}`, queue: ["x:1"] },
      offers: [],
      holder: "b",
    });
  });
});

// Controls: one window alone, whose own reservation never keeps its copy from its next page, whatever became of the edit's push.
describe("a window reloads itself alone", () => {
  for (const attempted of [false, true]) {
    test(`its next page resumes an edit ${attempted ? "pushed and never answered" : "never pushed"}`, async () => {
      const page = await pumpedPage(manager, "a", DISK, { reload: true });
      if (attempted) page.sync!.goLive();
      await typeText(page, `A${DISK}`);
      const sent = pushesOf(page).length;
      if (attempted) {
        const socket = page.sync!.lastDocSocket();
        socket.readyState = 3;
        socket.onclose?.({ code: 1006 });
        await settle(page);
      }
      const names = { [copyIdOf(page)]: "a-old" };
      await appReload(manager, page);
      const a2 = await successor("a2", page);

      expect({ sent, successor: reading(a2, names), reserved: reservationKeys() }).toEqual({
        sent: attempted ? 1 : 0,
        successor: { text: `A${DISK}`, queue: ["a-old:1"], attaches: ["a-old"], pushes: [["a-old:1"]], offers: [] },
        reserved: [],
      });
    });
  }
});
