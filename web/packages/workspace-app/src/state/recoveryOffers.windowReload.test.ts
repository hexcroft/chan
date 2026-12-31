// @vitest-environment jsdom
//
// Whose a recovery copy is across a reload its window runs itself, while another window shows the same file. The reloading window reserves each copy it holds for its next page load, under a token it leaves in its own `sessionStorage`: that load resumes the copy under the copy's own id, ahead of any newer copy another writer left, and a page of any other window that is handed the copy's id meanwhile, a duplicate of the reloading window among them, gives it back untouched and asks once more when the reservation ends. A window the person closes reserves nothing, so its copy goes to the other window at once; a reload whose next page never comes leaves the copy to the other window after five seconds, however far ahead its reservation's time reads and wherever the wall clock is set meanwhile. A page that may be asleep holds no copy's id it did not hold before: it withdraws the requests it has waiting, asks for none, and gives back untouched any id granted to it before its wake check answers, so a sleeping window never keeps a copy from the reloading window's next page.
//
// Each page is loaded through `pumpedPage` (fresh module instances over the one jsdom localStorage and one FakeLockManager, the page's own socket doubles), with a `sessionStorage` of its own: the next page of the same window is given the same store, and a duplicate of a window a copy of it. A reload the app runs goes through the page's own `reloadWindow`.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  appReload,
  closePages,
  freeze,
  holdName,
  openPage,
  pagehide,
  PageSession,
  pageshow,
  plantReplica,
  plantText,
  recoveryKeys,
  resume,
  settle,
  storageEvent,
  stored,
  unload,
  type Page,
} from "../__tests__/recoveryHarness";
import { asksFor, copyIdOf, DISK, fileAnswer, hubOf, loadTab, PATH, pumpedPage, pushesOf, queueOf, queuedCopy, TAB, tabOf, typeText } from "../__tests__/pumpedPage";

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

/// The page's tab of PATH, not yet loaded.
function unloadedTab(p: Page) {
  return p.harness.fileTab({ id: TAB, path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" });
}

/// Opens PATH in a page that shows no tab yet: the tab loads and goes live on its socket.
async function openTab(p: Page): Promise<void> {
  p.harness.resetLayout([unloadedTab(p)]);
  await settle(p);
  await loadTab(p);
  p.sync!.goLive();
  await settle(p);
}

/// The person closes the page's tab, with no question asked.
async function closeTab(p: Page): Promise<void> {
  await p.tabs.closeTab(p.tabs.layout.rootId, TAB, { force: true });
  await settle(p);
}

/// The person opens the closed tab again: a new tab, which loads the file and goes live on its socket.
async function reopenTab(p: Page): Promise<void> {
  p.tabs.reopenClosedTab();
  await settle(p);
  p.sync!.goLive();
  await settle(p);
}

/// Holds back the page's callback of each grant of one of `ids`' copy locks until the test lets that id go, by the function it answers under the id.
function gate(p: Page, ids: string[]): Record<string, () => void> {
  const open: Record<string, () => void> = {};
  const until = new Map(ids.map((id) => [name(id), new Promise<void>((resolve) => (open[id] = resolve))]));
  p.faults.late = { names: (n) => until.has(n), until: (n) => until.get(n)! };
  return open;
}

/// Starts the load of the page's one tab of PATH and answers once the page has asked for what the load's sweep asks for; `ended` settles when the load ends.
async function startLoad(p: Page): Promise<{ ended: Promise<unknown> }> {
  p.harness.resetLayout([unloadedTab(p)]);
  await settle(p);
  vi.spyOn(p.client.api, "readStream").mockResolvedValue(fileAnswer(DISK));
  const ended = p.tabs.reloadTabFromDisk(TAB);
  await settle(p);
  return { ended };
}

/// The two ways a browser tells a page it may be put to sleep, each with its wake.
const SLEEPS = [
  { how: "kept by the browser at a pagehide", sleep: (p: Page) => pagehide(p, true), wake: (p: Page) => pageshow(p, true) },
  { how: "frozen", sleep: freeze, wake: resume },
] as const;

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

  test("its next page, asleep by the time its load is granted the copy's id, gives the id back untouched and takes the reservation only once it has woken", async () => {
    const a = await writer("a", "A");
    await appReload(manager, a.page);
    const a2 = await openPage(manager, "a2", { sync: true, session: a.page.session });
    a2.harness.resetLayout([unloadedTab(a2)]);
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
    const asleep = { armed: a2.copies.doubtArmed(), reserved: reservationKeys(), holder: manager.holder(name(a.id)), asks: asksFor(a2, a.id) };
    pageshow(a2, true);
    await settle(a2);

    expect({ asleep, armed: a2.copies.doubtArmed(), reserved: reservationKeys(), text: hubOf(a2).text(), offers: offered(a2), holder: manager.holder(name(a.id)), asks: asksFor(a2, a.id) }).toEqual({
      asleep: { armed: true, reserved: [reservationKey(a.id)], holder: null, asks: 1 },
      armed: false,
      reserved: [],
      text: DISK,
      offers: [`claim:A${DISK}`],
      holder: "a2",
      asks: 2,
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

describe("a window showing the same file that may be asleep", () => {
  for (const { how, sleep, wake } of SLEEPS) {
    test(`${how} while its request for the writer's copy waits, withdraws the request: the reloading window's next page resumes the copy, and it offers nothing when it wakes after the reservation has run out`, async () => {
      const a = await writer("a", "A");
      const names = { [a.id]: "a-old" };
      const b = await sibling("b", true);
      const waiting = manager.waiting(name(a.id));
      sleep(b);
      const asleep = { armed: b.copies.doubtArmed(), waiting: manager.waiting(name(a.id)) };
      await appReload(manager, a.page);
      await settle(b);
      const gone = { holder: manager.holder(name(a.id)), reserved: reservationKeys() };
      const a2 = await successor("a2", a.page);
      await settleAll(b, a2);
      const loaded = { successor: reading(a2, names), holder: manager.holder(name(a.id)) };
      vi.advanceTimersByTime(GRACE + 1);
      wake(b);
      await settleAll(b, a2);

      expect({ waiting, asleep, gone, loaded, woken: { armed: b.copies.doubtArmed(), sibling: reading(b, names), successor: hubOf(a2).text(), holder: manager.holder(name(a.id)) } }).toEqual({
        waiting: 1,
        asleep: { armed: true, waiting: 0 },
        gone: { holder: null, reserved: [reservationKey(a.id)] },
        loaded: {
          successor: { text: `A${DISK}`, queue: ["a-old:1"], attaches: ["a-old"], pushes: [["a-old:1"]], offers: [] },
          holder: "a2",
        },
        woken: {
          armed: false,
          sibling: { text: `${DISK}B`, queue: [], attaches: ["fresh"], pushes: [["fresh:1"]], offers: [] },
          successor: `A${DISK}`,
          holder: "a2",
        },
      });
    });
  }

  test("while the writer's window reloads and its next page never comes, asks again when it wakes, gives the id back while the reservation stands and offers the copy when it ends", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", true);
    const before = asksFor(b, a.id);
    pagehide(b, true);
    await appReload(manager, a.page);
    const seen: Array<{ asks: number; offers: string[]; holder: string | null }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ asks: asksFor(b, a.id) - before, offers: offered(b), holder: manager.holder(name(a.id)) });
    };
    await look();
    vi.advanceTimersByTime(1_000);
    pageshow(b, true);
    await look();
    vi.advanceTimersByTime(GRACE - 1_000 - 1);
    await look();
    vi.advanceTimersByTime(1);
    await look();

    const asleep = { asks: 0, offers: [], holder: null };
    const gaveBack = { asks: 1, offers: [], holder: null };
    expect({ seen, reserved: reservationKeys() }).toEqual({
      seen: [asleep, gaveBack, gaveBack, { asks: 2, offers: [`claim:A${DISK}`], holder: "b" }],
      reserved: [],
    });
  });

  test("after it gave the writer's copy back, sleeps through the reservation's end: it asks for the id only once it has woken, and offers the copy then", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", true);
    const before = asksFor(b, a.id);
    await appReload(manager, a.page);
    const seen: Array<{ asks: number; offers: string[]; holder: string | null }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ asks: asksFor(b, a.id) - before, offers: offered(b), holder: manager.holder(name(a.id)) });
    };
    await look();
    vi.advanceTimersByTime(1_000);
    pagehide(b, true);
    vi.advanceTimersByTime(GRACE);
    await look();
    pageshow(b, true);
    await look();

    const none = { asks: 0, offers: [], holder: null };
    expect(seen).toEqual([none, none, { asks: 1, offers: [`claim:A${DISK}`], holder: "b" }]);
  });

  test("when a copy of its file appears, asks for the copy's id only once it has woken", async () => {
    const b = await sibling("b", true);
    pagehide(b, true);
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n" });
    storageEvent(b, key, null, localStorage.getItem(key));
    await settle(b);
    const asleep = { asks: asksFor(b, "x"), offers: offered(b), holder: manager.holder(name("x")) };
    pageshow(b, true);
    await settle(b);

    expect({ asleep, asks: asksFor(b, "x"), offers: offered(b), holder: manager.holder(name("x")) }).toEqual({
      asleep: { asks: 0, offers: [], holder: null },
      asks: 1,
      offers: ["claim:theirs\n"],
      holder: "b",
    });
  });

  test("by the time a grant it waited for reaches its claim, gives the id back at once with the copy and its reservation untouched, and asks again once it has woken", async () => {
    // A window that still shows the copy's file holds its id, so the page's request waits.
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n" });
    holdName(manager, "z", name("x"));
    const b = await openPage(manager, "b", { sync: true });
    let letGo!: () => void;
    const until = new Promise<void>((resolve) => (letGo = resolve));
    b.faults.late = { names: (n) => n === name("x"), until };
    await openTab(b);
    // A reservation that holds nothing a reload writes: the page that reads it removes it.
    localStorage.setItem(reservationKey("x"), JSON.stringify({ format: 1, reload: "w" }));
    manager.kill("z");
    await settle(b);
    const grantedTo = manager.holder(name("x"));
    // The browser runs the grant first (it waits on `until` since the settle above), and the page is told it may sleep before the claim's own turn comes.
    void until.then(() => pagehide(b, true));
    letGo();
    await settle(b);
    const asleep = { armed: b.copies.doubtArmed(), holder: manager.holder(name("x")), reserved: reservationKeys(), offers: offered(b), copy: localStorage.getItem(key) !== null };
    pageshow(b, true);
    await settle(b);

    expect({ grantedTo, asleep, holder: manager.holder(name("x")), reserved: reservationKeys(), offers: offered(b) }).toEqual({
      grantedTo: "b",
      asleep: { armed: true, holder: null, reserved: [reservationKey("x")], offers: [], copy: true },
      holder: "b",
      reserved: [],
      offers: ["claim:theirs\n"],
    });
  });

  test.each(["teardown", "lock failure"])("a sweep releases its first grant immediately on %s while a second is pending", async (how) => {
    plantText({ path: PATH, id: "x1", keyGen: null, text: "one\n" });
    plantText({ path: PATH, id: "x2", keyGen: null, text: "two\n" });
    const b = await openPage(manager, "b", { sync: true });
    const open = gate(b, ["x2"]);
    const loading = await startLoad(b);
    const holders = () => [manager.holder(name("x1")), manager.holder(name("x2"))];
    expect(holders()).toEqual(["b", "b"]);
    if (how === "teardown") {
      b.close();
    } else {
      vi.spyOn(console, "warn").mockImplementation(() => {});
      b.faults.request = "throw";
      await b.copies.pageLockManager()!.take(name("other"), {}, { ifAvailable: true });
      expect(b.copies.failedMidLife()).toBe(true);
    }
    await settle(b);
    const beforeSecond = holders();
    open.x2!();
    await loading.ended;
    await settle(b);

    expect(beforeSecond).toEqual([null, "b"]);
    expect(holders()).toEqual([null, null]);
  });

  // The load asks for every copy of its path at once and acts on none before each request is answered, so one answer may wait on another across the page's sleep.
  for (const when of ["after", "before"] as const) {
    test(`whose load is granted the writer's reserved copy ${when} it is told it may sleep, its request for another copy still unanswered, gives the writer's id back at once and unread: the writer's next page resumes the copy inside the grace`, async () => {
      const a = await writer("a", "A");
      const names = { [a.id]: "a-old" };
      plantReplica({ path: PATH, id: "n", copy: queuedCopy("n"), lineage: [{ id: "n", upTo: 1 }] });
      await appReload(manager, a.page);
      const b = await openPage(manager, "b", { sync: true });
      const open = gate(b, [a.id, "n"]);
      const loading = await startLoad(b);
      const asked = { writer: manager.holder(name(a.id)), other: manager.holder(name("n")) };
      if (when === "before") {
        open[a.id]!();
        await settle(b);
      }
      pagehide(b, true);
      if (when === "after") open[a.id]!();
      await settle(b);
      const asleep = { armed: b.copies.doubtArmed(), writer: manager.holder(name(a.id)), other: manager.holder(name("n")), reserved: reservationKeys() };
      const a2 = await successor("a2", a.page);
      const recovered = { text: hubOf(a2).text(), queue: queueOf(a2, names), writer: manager.holder(name(a.id)), reserved: reservationKeys() };
      open.n!();
      await loading.ended;
      await settle(b);
      pageshow(b, true);
      await settleAll(b, a2);

      expect({ asked, asleep, recovered, woken: { armed: b.copies.doubtArmed(), text: hubOf(b).text(), offers: offered(b), writer: manager.holder(name(a.id)) } }).toEqual({
        asked: { writer: "b", other: "b" },
        asleep: { armed: true, writer: null, other: "b", reserved: [reservationKey(a.id)] },
        recovered: { text: `A${DISK}`, queue: ["a-old:1"], writer: "a2", reserved: [] },
        woken: { armed: false, text: DISK, offers: [], writer: "a2" },
      });
    });
  }

  test("told it may sleep and woken again while its load's request for a second copy is unanswered, has given the first copy's id back, acts on no grant it gave back, and offers each copy only under a grant it holds", async () => {
    plantText({ path: PATH, id: "x1", keyGen: null, text: "one\n", writtenAt: Date.now() });
    plantText({ path: PATH, id: "x2", keyGen: null, text: "two\n", writtenAt: Date.now() - 1_000 });
    const b = await openPage(manager, "b", { sync: true });
    const open = gate(b, ["x2"]);
    const loading = await startLoad(b);
    const asked = [manager.holder(name("x1")), manager.holder(name("x2"))];
    pagehide(b, true);
    await settle(b);
    const asleep = [manager.holder(name("x1")), manager.holder(name("x2"))];
    pageshow(b, true);
    await settle(b);
    const woken = { armed: b.copies.doubtArmed(), holders: [manager.holder(name("x1")), manager.holder(name("x2"))] };
    open.x2!();
    await loading.ended;
    await settle(b);

    expect({ asked, asleep, woken, offers: offered(b), holders: [manager.holder(name("x1")), manager.holder(name("x2"))] }).toEqual({
      asked: ["b", "b"],
      asleep: [null, "b"],
      woken: { armed: false, holders: [null, "b"] },
      // The copy the load's sweep was granted is the tab's own; the one it asks for again comes after.
      offers: ["claim:two\n", "claim:one\n"],
      holders: ["b", "b"],
    });
  });

  // Control: an id the page held before it slept stays its own through the sleep, with the offer it shows.
  test("keeps the id of a copy it already offered, and the offer, through its sleep", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", true);
    unload(manager, a.page);
    await settle(b);
    pagehide(b, true);
    await settle(b);
    const asleep = { armed: b.copies.doubtArmed(), offers: offered(b), holder: manager.holder(name(a.id)) };
    pageshow(b, true);
    await settle(b);

    const held = { offers: [`claim:A${DISK}`], holder: "b" };
    expect({ asleep, woken: { armed: b.copies.doubtArmed(), offers: offered(b), holder: manager.holder(name(a.id)) } }).toEqual({
      asleep: { armed: true, ...held },
      woken: { armed: false, ...held },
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

  test("is deferred to for five seconds and no longer when the wall clock is set back an hour while the page waits", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", true);
    const before = asksFor(b, a.id);
    await appReload(manager, a.page);
    await settle(b);
    vi.setSystemTime(Date.now() - 3_600_000);
    const seen: Array<{ asks: number; offers: string[]; reserved: string[] }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ asks: asksFor(b, a.id) - before, offers: offered(b), reserved: reservationKeys() });
    };
    vi.advanceTimersByTime(GRACE - 1);
    await look();
    vi.advanceTimersByTime(1);
    await look();

    expect(seen).toEqual([
      { asks: 0, offers: [], reserved: [reservationKey(a.id)] },
      { asks: 1, offers: [`claim:A${DISK}`], reserved: [] },
    ]);
  });

  test("is deferred to for what is left of its five seconds by a tab closed and opened again while the page waits, the wall clock set back an hour meanwhile", async () => {
    // The clock no one sets moves with the timers here, as a browser's does.
    vi.useRealTimers();
    vi.useFakeTimers({ toFake: [...CLOCKS, "performance"] });
    const a = await writer("a", "A");
    const b = await sibling("b", false);
    await appReload(manager, a.page);
    await settle(b);
    vi.setSystemTime(Date.now() - 3_600_000);
    vi.advanceTimersByTime(GRACE / 2);
    await closeTab(b);
    await reopenTab(b);
    const seen: Array<{ text: string; offers: string[]; reserved: string[] }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ text: hubOf(b).text(), offers: offered(b), reserved: reservationKeys() });
    };
    await look();
    vi.advanceTimersByTime(GRACE / 2 - 1);
    await look();
    vi.advanceTimersByTime(1);
    await look();

    const waited = { text: DISK, offers: [], reserved: [reservationKey(a.id)] };
    expect(seen).toEqual([waited, waited, { text: `A${DISK}`, offers: [], reserved: [] }]);
  });

  test("that had one second left when the page first read it is waited on for what is left of that second by a tab closed and opened again meanwhile, the wall clock set back an hour", async () => {
    // The clock no one sets moves with the timers here, as a browser's does.
    vi.useRealTimers();
    vi.useFakeTimers({ toFake: [...CLOCKS, "performance"] });
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n" });
    localStorage.setItem(reservationKey("x"), JSON.stringify({ format: 1, reload: "w", until: Date.now() + 1_000 }));
    const b = await pumpedPage(manager, "b");
    const seen: Array<{ asks: number; offers: string[]; reserved: string[] }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ asks: asksFor(b, "x"), offers: offered(b), reserved: reservationKeys() });
    };
    await look();
    vi.setSystemTime(Date.now() - 3_600_000);
    vi.advanceTimersByTime(400);
    await closeTab(b);
    await reopenTab(b);
    await look();
    vi.advanceTimersByTime(599);
    await look();
    vi.advanceTimersByTime(1);
    await look();

    const reserved = [reservationKey("x")];
    expect(seen).toEqual([
      { asks: 1, offers: [], reserved },
      { asks: 2, offers: [], reserved },
      { asks: 2, offers: [], reserved },
      { asks: 3, offers: ["claim:theirs\n"], reserved: [] },
    ]);
  });

  // Control: the wait first given ends the value here by a timer of that length, so it ends then even where the clock no one sets has not moved.
  test("that had one second left when the page first read it is waited on for that second and no longer, the wall clock set back an hour meanwhile", async () => {
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n" });
    localStorage.setItem(reservationKey("x"), JSON.stringify({ format: 1, reload: "w", until: Date.now() + 1_000 }));
    const b = await pumpedPage(manager, "b");
    const seen: Array<{ asks: number; offers: string[]; reserved: string[] }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ asks: asksFor(b, "x"), offers: offered(b), reserved: reservationKeys() });
    };
    await look();
    vi.setSystemTime(Date.now() - 3_600_000);
    vi.advanceTimersByTime(999);
    await look();
    vi.advanceTimersByTime(1);
    await look();

    const reserved = [reservationKey("x")];
    expect(seen).toEqual([
      { asks: 1, offers: [], reserved },
      { asks: 1, offers: [], reserved },
      { asks: 2, offers: ["claim:theirs\n"], reserved: [] },
    ]);
  });

  test("that the page has waited out is not waited on again by a tab opened afterwards, whatever either clock reads", async () => {
    const a = await writer("a", "A");
    const b = await sibling("b", false);
    await appReload(manager, a.page);
    await settle(b);
    vi.setSystemTime(Date.now() - 3_600_000);
    vi.advanceTimersByTime(GRACE / 2);
    // The tab closes, so nothing of the page asks for the copy when the wait runs out.
    await closeTab(b);
    vi.advanceTimersByTime(GRACE);
    const waitedOut = reservationKeys();
    await reopenTab(b);

    expect({ waitedOut, text: hubOf(b).text(), offers: offered(b), reserved: reservationKeys() }).toEqual({
      waitedOut: [reservationKey(a.id)],
      text: `A${DISK}`,
      offers: [],
      reserved: [],
    });
  });

  test("is deferred to anew, for a grace of its own, when another reload's reservation has replaced it", async () => {
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n" });
    localStorage.setItem(reservationKey("x"), JSON.stringify({ format: 1, reload: "w", until: Date.now() + GRACE }));
    const b = await pumpedPage(manager, "b");
    const seen: Array<{ asks: number; offers: string[]; reserved: string[] }> = [];
    const look = async (): Promise<void> => {
      await settle(b);
      seen.push({ asks: asksFor(b, "x"), offers: offered(b), reserved: reservationKeys() });
    };
    await look();
    vi.advanceTimersByTime(GRACE / 2);
    localStorage.setItem(reservationKey("x"), JSON.stringify({ format: 1, reload: "w2", until: Date.now() + GRACE }));
    vi.advanceTimersByTime(GRACE / 2);
    await look();
    vi.advanceTimersByTime(GRACE / 2 - 1);
    await look();
    vi.advanceTimersByTime(1);
    await look();

    const reserved = [reservationKey("x")];
    expect(seen).toEqual([
      { asks: 1, offers: [], reserved },
      { asks: 2, offers: [], reserved },
      { asks: 2, offers: [], reserved },
      { asks: 3, offers: ["claim:theirs\n"], reserved: [] },
    ]);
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
