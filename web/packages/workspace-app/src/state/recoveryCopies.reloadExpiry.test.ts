// @vitest-environment jsdom
//
// The copies' seven-day lifetime across the leave of a page whose tab stayed open for long. A copy is removed for its age as a page loads, by the time it was written. A tab that stays open keeps a copy written long ago, so a page that leaves would hand that copy to a page load that removes it: a page that goes, by a reload it runs, a reload or a close the browser runs, or a reload its host runs, stamps an old copy as written at its leave, and a page load leaves a copy alone while its reload reservation stands, without asking for its id and without reading the reservation away from the page it was written for. A hide stamps nothing, and a copy no reservation names still goes after seven days.
//
// Each page is loaded through `pumpedPage` or `openPage` (fresh module instances over the one jsdom localStorage and one FakeLockManager), and a reload the app runs goes through the page's own `reloadWindow`.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  appReload,
  closePages,
  freeze,
  hide,
  hostReload,
  openPage,
  PageSession,
  plantReplica,
  plantText,
  recoveryKeys,
  resume,
  settle,
  show,
  stored,
  unload,
  watchStorage,
  type Page,
} from "../__tests__/recoveryHarness";
import { copyIdOf, DISK, hubOf, PATH, pumpedPage, queuedCopy, queueOf, tabOf, typeText } from "../__tests__/pumpedPage";

/// The clocks faked here: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;
const DAY = 86_400_000;
/// How long a reservation stands.
const GRACE = 5_000;
/// The age past which a reloading page stamps a copy again: half the seven days.
const STAMP_AGE = 302_400_000;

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

/// How often the page asked its lock manager for `id`'s copy lock.
function asks(p: Page, id: string): number {
  return p.locks.requests.filter((r) => r.name === name(id)).length;
}

/// A window's page with one unconfirmed edit (`A` typed at the start of DISK) whose copy is stored, able to reload itself; `key` is where the copy is stored.
async function writer(client: string): Promise<{ page: Page; id: string; key: string }> {
  const page = await pumpedPage(manager, client, DISK, { reload: true });
  await typeText(page, `A${DISK}`);
  page.copies.storeAllCopiesNow();
  return { page, id: copyIdOf(page), key: recoveryKeys()[0]! };
}

/// The next page load of the window of `of`, which keeps that window's `sessionStorage`.
async function successor(client: string, of: Page): Promise<Page> {
  const page = await pumpedPage(manager, client, DISK, { session: of.session });
  await settle(page);
  return page;
}

/// What the page's tab holds, with `id` standing for the writer's copy id.
function reading(p: Page, id: string) {
  return { text: hubOf(p).text(), queue: queueOf(p, { [id]: "a-old" }), offers: offered(p) };
}

/// Makes storage refuse every write of `key` as full, as a store with no room left does.
function refuseWrites(key: string): () => void {
  const watch = watchStorage(manager);
  watch.writeFault = (k) => (k === key ? new DOMException("the store is full", "QuotaExceededError") : undefined);
  return () => {
    watch.writeFault = null;
  };
}

describe("a tab open for eight days whose window reloads itself", () => {
  test("is resumed by the window's next page", async () => {
    const a = await writer("a");
    vi.setSystemTime(Date.now() + 8 * DAY);
    await appReload(manager, a.page);
    const a2 = await successor("a2", a.page);

    expect(reading(a2, a.id)).toEqual({ text: `A${DISK}`, queue: ["a-old:1"], offers: [] });
  });

  test("is resumed by the window's next page when that comes after the reservation has run out", async () => {
    const a = await writer("a");
    vi.setSystemTime(Date.now() + 8 * DAY);
    await appReload(manager, a.page);
    vi.advanceTimersByTime(GRACE + 1);
    const a2 = await successor("a2", a.page);

    expect({ ...reading(a2, a.id), reserved: reservationKeys() }).toEqual({ text: `A${DISK}`, queue: ["a-old:1"], offers: [], reserved: [] });
  });

  test("is resumed by another window that opens the file a day later, when the window's next page never came", async () => {
    const a = await writer("a");
    vi.setSystemTime(Date.now() + 8 * DAY);
    await appReload(manager, a.page);
    vi.setSystemTime(Date.now() + DAY);
    const c = await pumpedPage(manager, "c");
    await settle(c);

    expect(reading(c, a.id)).toEqual({ text: `A${DISK}`, queue: ["a-old:1"], offers: [] });
  });

  test("has its copy stamped with the reload's time and nothing else of it changed; a page the reload then leaves in place still counts the copy as stored and removes it once the edit lands", async () => {
    const a = await writer("a");
    const before = stored(a.key)!;
    vi.setSystemTime(Date.now() + 8 * DAY);
    const at = Date.now();
    const watch = watchStorage(manager);
    a.page.copies.reserveCopiesForReload();
    a.page.copies.releaseReloadReservations();
    const stamped = stored(a.key);
    // A copy that still proves the tab's text is not written again.
    const again = a.page.copies.storeAllCopiesNow();
    const writes = watch.ops.filter((o) => o.op === "set" && o.key === a.key).length;
    a.page.sync!.goLive();
    await settle(a.page);
    a.page.sync!.land();
    await settle(a.page);

    expect({ stamped, writes, stored: again.allCopiesStored, left: recoveryKeys() }).toEqual({
      stamped: { ...before, writtenAt: at },
      writes: 1,
      stored: true,
      left: [],
    });
  });

  test("keeps the copy it has, still proved, when storage refuses the stamp", async () => {
    const a = await writer("a");
    const before = localStorage.getItem(a.key);
    vi.setSystemTime(Date.now() + 8 * DAY);
    const allow = refuseWrites(a.key);
    a.page.copies.reserveCopiesForReload();
    allow();
    const again = a.page.copies.storeAllCopiesNow();

    expect({ same: localStorage.getItem(a.key) === before, stored: again.allCopiesStored, reserved: reservationKeys() }).toEqual({
      same: true,
      stored: true,
      reserved: [reservationKey(a.id)],
    });
  });
});

describe("a tab open for eight days whose page leaves without a reload of its own", () => {
  test("by a reload the browser runs, is resumed by the window's next page", async () => {
    const a = await writer("a");
    vi.setSystemTime(Date.now() + 8 * DAY);
    unload(manager, a.page);
    const a2 = await successor("a2", a.page);

    expect({ ...reading(a2, a.id), reserved: reservationKeys() }).toEqual({ text: `A${DISK}`, queue: ["a-old:1"], offers: [], reserved: [] });
  });

  test("by a close, is resumed by another window that opens the file a day later", async () => {
    const a = await writer("a");
    vi.setSystemTime(Date.now() + 8 * DAY);
    unload(manager, a.page);
    vi.setSystemTime(Date.now() + DAY);
    const c = await pumpedPage(manager, "c");
    await settle(c);

    expect(reading(c, a.id)).toEqual({ text: `A${DISK}`, queue: ["a-old:1"], offers: [] });
  });

  test("by a reload its desktop host runs, is resumed by the window's next page when that comes after the reservation has run out", async () => {
    const a = await writer("a");
    vi.setSystemTime(Date.now() + 8 * DAY);
    hostReload(manager, a.page);
    vi.advanceTimersByTime(GRACE + 1);
    const a2 = await successor("a2", a.page);

    expect(reading(a2, a.id)).toEqual({ text: `A${DISK}`, queue: ["a-old:1"], offers: [] });
  });

  // Control: the page lives on behind a hide, so its copy's time stays the time of its last write.
  test("has its copy left as written by a hide, which stores what it must and stamps nothing", async () => {
    const a = await writer("a");
    const before = localStorage.getItem(a.key);
    vi.setSystemTime(Date.now() + 8 * DAY);
    hide(a.page);
    const hidden = localStorage.getItem(a.key) === before;
    show(a.page);
    await settle(a.page);

    expect({ hidden, shown: localStorage.getItem(a.key) === before }).toEqual({ hidden: true, shown: true });
  });
});

describe("a reloading page stamps a copy", () => {
  // Control: the stamp goes only over what the tab itself last wrote under its key.
  test("never where it leaves a copy whose stored bytes are not the ones its tab last wrote, which the tab's next store replaces", async () => {
    const a = await writer("a");
    const own = stored(a.key)!;
    const other = JSON.stringify({ ...own, history: "another" });
    localStorage.setItem(a.key, other);
    vi.setSystemTime(Date.now() + 8 * DAY);
    a.page.copies.reserveCopiesForReload();
    const left = localStorage.getItem(a.key) === other;
    a.page.copies.storeAllCopiesNow();

    expect({ left, history: stored(a.key)!.history }).toEqual({ left: true, history: own.history });
  });

  test("only once it is older than half the copies' lifetime", async () => {
    const a = await writer("a");
    const written = (stored(a.key) as { writtenAt: number }).writtenAt;
    const seen: number[] = [];
    for (const age of [3 * DAY, STAMP_AGE, STAMP_AGE + 1]) {
      vi.setSystemTime(written + age);
      a.page.copies.reserveCopiesForReload();
      seen.push((stored(a.key) as { writtenAt: number }).writtenAt - written);
    }

    expect(seen).toEqual([0, 0, STAMP_AGE + 1]);
  });

  test("never while the page is in doubt, when it writes nothing under a copy's own key", async () => {
    const a = await writer("a");
    const before = localStorage.getItem(a.key);
    vi.setSystemTime(Date.now() + 8 * DAY);
    freeze(a.page);
    a.page.copies.reserveCopiesForReload();
    const asleep = { armed: a.page.copies.doubtArmed(), same: localStorage.getItem(a.key) === before };
    resume(a.page);
    await settle(a.page);

    expect({ asleep, armed: a.page.copies.doubtArmed() }).toEqual({ asleep: { armed: true, same: true }, armed: false });
  });
});

describe("a copy older than seven days whose reload reservation stands", () => {
  test("is left alone by another window's page load, which asks for no id and leaves the reservation, and is resumed by the reloading window's next page", async () => {
    const a = await writer("a");
    vi.setSystemTime(Date.now() + 8 * DAY);
    // The stamp is refused, so the copy leaves as old as it is.
    const allow = refuseWrites(a.key);
    await appReload(manager, a.page);
    allow();
    const copy = localStorage.getItem(a.key);
    const reserved = localStorage.getItem(reservationKey(a.id));
    const old = Date.now() - (stored(a.key) as { writtenAt: number }).writtenAt >= 8 * DAY;
    const c = await openPage(manager, "c");
    const unrelated = {
      old,
      copy: localStorage.getItem(a.key) === copy,
      reserved: reserved !== null && localStorage.getItem(reservationKey(a.id)) === reserved,
      asked: asks(c, a.id),
    };
    const a2 = await successor("a2", a.page);

    expect({ unrelated, successor: reading(a2, a.id), reserved: reservationKeys() }).toEqual({
      unrelated: { old: true, copy: true, reserved: true, asked: 0 },
      successor: { text: `A${DISK}`, queue: ["a-old:1"], offers: [] },
      reserved: [],
    });
  });

  test("is still the reloading window's next page's first, before a newer copy a closed window left", async () => {
    const a = await writer("a");
    vi.setSystemTime(Date.now() + 8 * DAY);
    const allow = refuseWrites(a.key);
    await appReload(manager, a.page);
    allow();
    plantReplica({ path: PATH, id: "n", copy: queuedCopy("n"), lineage: [{ id: "n", upTo: 1 }], writtenAt: Date.now() });
    const a2 = await successor("a2", a.page);

    expect(reading(a2, a.id)).toEqual({ text: `A${DISK}`, queue: ["a-old:1"], offers: [`claim:X${DISK}`] });
  });

  // The reservation is written after the page listed the copy and before the copy's id is granted to it, as a window that reloads in that moment writes it. The page is the reloading window's own next page, so a read that spent the reservation would show.
  for (const [what, value, kept] of [
    ["one that stands keeps the copy and is left as written", (now: number) => JSON.stringify({ format: 1, reload: "w", until: now + GRACE }), true],
    ["one that has run out keeps nothing", (now: number) => JSON.stringify({ format: 1, reload: "w", until: now }), false],
    ["one that holds nothing a reload writes keeps nothing", (_now: number) => JSON.stringify({ format: 1, reload: "w" }), false],
  ] as const) {
    test(`is read again under the id's lock when the reservation comes between the page's ask and its grant: ${what}`, async () => {
      const key = plantReplica({ path: PATH, id: "x", copy: queuedCopy("x"), lineage: [{ id: "x", upTo: 1 }], writtenAt: Date.now() - 8 * DAY });
      const session = new PageSession();
      session.setItem(TOKEN, "w");
      const c = await openPage(manager, "c", { install: false, session });
      let letGo!: () => void;
      c.faults.late = { names: (n) => n === name("x"), until: new Promise<void>((resolve) => (letGo = resolve)) };
      c.install();
      await settle(c);
      const granted = manager.holder(name("x"));
      const reservation = value(Date.now());
      localStorage.setItem(reservationKey("x"), reservation);
      letGo();
      await settle(c);

      expect({ granted, copy: localStorage.getItem(key) !== null, reservation: localStorage.getItem(reservationKey("x")) === reservation, holder: manager.holder(name("x")) }).toEqual({
        granted: "c",
        copy: kept,
        reservation: true,
        holder: null,
      });
    });
  }

  test("is left alone while its reservation cannot be read", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n", writtenAt: Date.now() - 8 * DAY });
    localStorage.setItem(reservationKey("x"), JSON.stringify({ format: 1, reload: "w", until: Date.now() + GRACE }));
    const watch = watchStorage(manager);
    watch.readFault = (k) => k === reservationKey("x");
    const c = await openPage(manager, "c");

    expect({ copy: localStorage.getItem(key) !== null, asked: asks(c, "x") }).toEqual({ copy: true, asked: 0 });
  });
});

// Control: the age rule itself stands for every copy no standing reservation names.
describe("a copy older than seven days that no standing reservation names", () => {
  test("is removed as a page loads, whether nothing reserves it, its reservation has run out or its reservation holds nothing a reload writes; a younger copy stays", async () => {
    const old = Date.now() - 8 * DAY;
    plantText({ path: PATH, id: "unreserved", keyGen: null, text: "one\n", writtenAt: old });
    plantText({ path: PATH, id: "ended", keyGen: null, text: "two\n", writtenAt: old });
    plantText({ path: PATH, id: "damaged", keyGen: null, text: "three\n", writtenAt: old });
    const young = plantText({ path: PATH, id: "young", keyGen: null, text: "four\n", writtenAt: Date.now() - 6 * DAY });
    localStorage.setItem(reservationKey("ended"), JSON.stringify({ format: 1, reload: "w", until: Date.now() }));
    localStorage.setItem(reservationKey("damaged"), JSON.stringify({ format: 1, reload: "w" }));
    await openPage(manager, "c");

    expect({ copies: recoveryKeys(), reserved: reservationKeys() }).toEqual({ copies: [young], reserved: [] });
  });
});
