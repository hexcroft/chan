// PageLocks and PageLife over one shared fake lock manager. Each simulated
// window is a FakeLockManager client wrapped so a test can count its
// requests, park its queries until the test answers them, and reshape its
// snapshots the way a browser that reports no client id would. Nothing here
// reads a clock: a check decides only on the snapshot it is answered with.

import { beforeEach, describe, expect, test } from "vitest";

import { FakeLockManager, settleLocks, type FakeLockClient } from "../__tests__/fakeLocks";
import {
  LockManagerFailure,
  PageLife,
  PageLocks,
  pageLockName,
  type Hold,
  type LockManagerLike,
  type PageLifeHooks,
} from "./editorLiveness";

const SESSION = "s1";
const PAGE = pageLockName(SESSION);

let fake: FakeLockManager;
let failures: LockManagerFailure[];

beforeEach(() => {
  fake = new FakeLockManager();
  failures = [];
});

function onFailure(failure: LockManagerFailure): void {
  failures.push(failure);
}

/// Lets every grant, release and query answer that is due run.
function settle(): Promise<void> {
  return settleLocks(50);
}

/// One simulated window's view of the fake.
class Win {
  readonly requests: string[] = [];
  /// Requests, queries and parked-query answers, in the order they happened.
  readonly log: string[] = [];
  queries = 0;
  /// Report no client id, as a browser that does not expose one.
  dropClientId = false;
  /// While set, a query waits until `answer` is called.
  parking = false;
  readonly locks: LockManagerLike;
  readonly #base: FakeLockClient;
  readonly #parked: Array<(snapshot: LockManagerSnapshot) => void> = [];

  constructor(readonly id: string) {
    this.#base = fake.client(id);
    const request = (name: string, ...rest: unknown[]): Promise<unknown> => {
      this.requests.push(name);
      this.log.push(`request ${name}`);
      return (this.#base.request as unknown as (...args: unknown[]) => Promise<unknown>)(name, ...rest);
    };
    this.locks = {
      request: request as unknown as LockManager["request"],
      query: () => {
        this.queries += 1;
        this.log.push("query");
        if (!this.parking) return this.snapshot();
        return new Promise<LockManagerSnapshot>((resolve) => this.#parked.push(resolve));
      },
    };
  }

  requestsFor(name: string): number {
    return this.requests.filter((n) => n === name).length;
  }

  get parked(): number {
    return this.#parked.length;
  }

  /// The fake's snapshot now, as this window reads it.
  async snapshot(): Promise<LockManagerSnapshot> {
    const raw = await this.#base.query();
    const shape = (list: LockInfo[] | undefined): LockInfo[] =>
      (list ?? []).map((lock) => (this.dropClientId ? { name: lock.name, mode: lock.mode } : { ...lock }));
    return { held: shape(raw.held), pending: shape(raw.pending) };
  }

  /// Answers the oldest parked query, with `snapshot` or else the fake's
  /// snapshot at this moment.
  async answer(snapshot?: LockManagerSnapshot): Promise<void> {
    const resolve = this.#parked.shift();
    if (!resolve) throw new Error("no query is parked");
    const answer = snapshot ?? (await this.snapshot());
    this.log.push("answer");
    resolve(answer);
  }
}

interface Tracked<T> {
  settled: boolean;
  rejected: boolean;
  value?: T;
  error?: unknown;
}

/// Records how a promise settles without awaiting it, so a test can read a
/// take that must stay waiting without hanging on it.
function track<T>(promise: Promise<T>): Tracked<T> {
  const tracked: Tracked<T> = { settled: false, rejected: false };
  promise.then(
    (value) => {
      tracked.settled = true;
      tracked.value = value;
    },
    (error: unknown) => {
      tracked.settled = true;
      tracked.rejected = true;
      tracked.error = error;
    },
  );
  return tracked;
}

/// Held and pending requests the fake lists for `name` from window `client`.
async function requestsFrom(client: string, name: string): Promise<number> {
  const snapshot = await fake.client("observer").query();
  return [...(snapshot.held ?? []), ...(snapshot.pending ?? [])].filter(
    (lock) => lock.name === name && lock.clientId === client,
  ).length;
}

interface Seen {
  lost: string[][];
  ended: number;
  failed: LockManagerFailure[];
}

function pageLife(locks: LockManagerLike, pageLocks: PageLocks): { life: PageLife; seen: Seen } {
  const seen: Seen = { lost: [], ended: 0, failed: [] };
  const hooks: PageLifeHooks = {
    lost: (names) => {
      seen.lost.push([...names]);
    },
    doubtEnded: () => {
      seen.ended += 1;
    },
    failed: (failure) => {
      seen.failed.push(failure);
    },
  };
  return { life: new PageLife(locks, pageLocks, SESSION, hooks), seen };
}

function stub(
  request: (...args: unknown[]) => unknown,
  query: () => Promise<LockManagerSnapshot> = async () => ({ held: [], pending: [] }),
): LockManagerLike {
  return { request: request as unknown as LockManager["request"], query };
}

interface GrantingStub {
  locks: LockManagerLike;
  /// The names asked for, in request order.
  requests: string[];
  /// Rejects the i-th request, as a browser that takes a granted lock back.
  reject: Array<(reason: unknown) => void>;
  /// What every query answers.
  snapshot: LockManagerSnapshot;
}

/// A lock manager that grants every request at once, whoever holds the name,
/// and leaves each request's promise to the test.
function grantingStub(): GrantingStub {
  const control: GrantingStub = {
    requests: [],
    reject: [],
    snapshot: { held: [], pending: [] },
    locks: undefined as unknown as LockManagerLike,
  };
  control.locks = stub(
    (name, _options, callback) =>
      new Promise((_resolve, reject) => {
        control.requests.push(name as string);
        control.reject.push(reject);
        queueMicrotask(() => void (callback as (lock: Lock) => unknown)({ name, mode: "exclusive" } as Lock));
      }),
    async () => control.snapshot,
  );
  return control;
}

function goingAway(): DOMException {
  return new DOMException("Promise was rejected because the browsing context is going away", "AbortError");
}

const tab1 = { tab: 1 };
const tab2 = { tab: 2 };
const tabB = { tab: "B" };

describe("PageLocks", () => {
  test("release gives the name to the browser, and a second release of the same hold does nothing", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);

    const first = (await pageA.take("X", tab1))!;
    expect(first).not.toBeNull();
    expect(await pageB.take("X", tabB, { ifAvailable: true })).toBeNull();

    first.release();
    await settle();
    const taken = await pageB.take("X", tabB, { ifAvailable: true });
    expect(taken).not.toBeNull();
    expect(fake.holder("X")).toBe("B");
    taken!.release();
    await settle();

    // The page holds the name again for another owner; the spent hold must
    // not give that owner's lock away.
    const second = (await pageA.take("X", tab2))!;
    expect(second).not.toBeNull();
    first.release();
    await settle();
    expect(fake.holder("X")).toBe("A");
    expect(pageA.owner("X")).toBe(tab2);
    expect(await pageB.take("X", tabB, { ifAvailable: true })).toBeNull();
    expect(failures).toEqual([]);
  });

  test("a second in-page owner waits in the page on one browser request and takes the name over without the lock leaving the window", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);

    const firstTake = pageA.take("X", tab1);
    expect(await requestsFrom("A", "X")).toBe(1);
    const first = (await firstTake)!;
    expect(first).not.toBeNull();

    const second = track(pageA.take("X", tab2));
    await settle();
    expect(second.settled).toBe(false);
    expect(await requestsFrom("A", "X")).toBe(1);
    expect(fake.waiting("X")).toBe(0);

    // Another window queues meanwhile; the hand-over inside the page must
    // not let it in first.
    const other = track(pageB.take("X", tabB));
    await settle();
    expect(fake.waiting("X")).toBe(1);
    expect(await requestsFrom("A", "X")).toBe(1);
    expect(await requestsFrom("B", "X")).toBe(1);

    first.release();
    await settle();
    expect(second.value).toBeTruthy();
    expect(pageA.owner("X")).toBe(tab2);
    expect(fake.holder("X")).toBe("A");
    expect(other.settled).toBe(false);
    expect(fake.waiting("X")).toBe(1);
    expect(await requestsFrom("A", "X")).toBe(1);

    (second.value as Hold).release();
    await settle();
    expect(other.value).toBeTruthy();
    expect(fake.holder("X")).toBe("B");
    expect(await requestsFrom("A", "X")).toBe(0);
    expect(pageA.known("X")).toBe(false);
    expect(failures).toEqual([]);
  });

  test("an ifAvailable take of a name the page holds or requests answers null without a browser request", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);

    await pageA.take("X", tab1);
    await pageB.take("Y", tabB);
    const waiting = track(pageA.take("Y", tab1));
    const probe = track(pageA.take("Z", tab1, { ifAvailable: true }));
    await settle();
    expect(waiting.settled).toBe(false);
    const before = a.requests.length;

    expect(await pageA.take("X", tab2, { ifAvailable: true })).toBeNull();
    expect(await pageA.take("Y", tab2, { ifAvailable: true })).toBeNull();
    expect(await pageA.take("Z", tab2, { ifAvailable: true })).toBeNull();
    expect(a.requests.length).toBe(before);

    // The refusals left the page's own holds and requests as they were.
    expect(pageA.owner("X")).toBe(tab1);
    expect(pageA.owner("Z")).toBe(tab1);
    expect(probe.value).toBeTruthy();
    expect(fake.waiting("Y")).toBe(1);
    expect(failures).toEqual([]);
  });

  test("an ifAvailable take never sends its signal: an aborted one asks nothing, and one aborted before its grant answers null and lets the name go", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);

    const closed = new AbortController();
    closed.abort(new Error("tab closed"));
    expect(await pageA.take("X", tab1, { ifAvailable: true, signal: closed.signal })).toBeNull();
    expect(a.requests).toEqual([]);
    expect(pageA.known("X")).toBe(false);

    // The fake refuses `signal` beside `ifAvailable`, so a grant here shows
    // the pair never reached it.
    const live = new AbortController();
    const held = await pageA.take("X", tab1, { ifAvailable: true, signal: live.signal });
    expect(held).toBeTruthy();
    held!.release();
    await settle();

    const late = new AbortController();
    const take = pageA.take("Y", tab1, { ifAvailable: true, signal: late.signal });
    expect(a.requestsFor("Y")).toBe(1);
    late.abort(new Error("tab closed"));
    expect(await take).toBeNull();
    await settle();
    expect(fake.holder("Y")).toBeNull();
    expect(pageA.known("Y")).toBe(false);
    expect(await pageB.take("Y", tabB, { ifAvailable: true })).toBeTruthy();
    expect(failures).toEqual([]);
  });

  test("an aborted waiting take rejects with its reason, and the page's request is withdrawn only when its last waiting owner leaves", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);

    const bX = (await pageB.take("X", tabB))!;
    const firstSignal = new AbortController();
    const secondSignal = new AbortController();
    const first = track(pageA.take("X", tab1, { signal: firstSignal.signal }));
    const second = track(pageA.take("X", tab2, { signal: secondSignal.signal }));
    await settle();
    expect(fake.waiting("X")).toBe(1);

    const reason = new Error("first tab closed");
    firstSignal.abort(reason);
    await settle();
    expect(first.rejected).toBe(true);
    expect(first.error).toBe(reason);
    expect(fake.waiting("X")).toBe(1);

    bX.release();
    await settle();
    expect(second.value).toBeTruthy();
    expect(pageA.owner("X")).toBe(tab2);
    expect(fake.holder("X")).toBe("A");

    const bY = (await pageB.take("Y", tabB))!;
    const ySignal1 = new AbortController();
    const ySignal2 = new AbortController();
    const y1 = track(pageA.take("Y", tab1, { signal: ySignal1.signal }));
    const y2 = track(pageA.take("Y", tab2, { signal: ySignal2.signal }));
    await settle();
    expect(fake.waiting("Y")).toBe(1);

    const reason2 = new Error("second tab closed");
    ySignal2.abort(reason2);
    await settle();
    expect(y2.error).toBe(reason2);
    expect(fake.waiting("Y")).toBe(1);

    const reason1 = new Error("first tab closed");
    ySignal1.abort(reason1);
    await settle();
    expect(y1.error).toBe(reason1);
    expect(fake.waiting("Y")).toBe(0);
    expect(pageA.known("Y")).toBe(false);

    bY.release();
    await settle();
    expect(fake.holder("Y")).toBeNull();
    expect(failures).toEqual([]);
  });

  test("a tab closed before its first grant leaves no request and no hold", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);

    // A free name: the grant is already on its way when the tab closes.
    const close = new AbortController();
    const reason = new Error("tab closed");
    const take = track(pageA.take("X", tab1, { signal: close.signal }));
    close.abort(reason);
    await settle();
    expect(take.error).toBe(reason);
    expect(fake.holder("X")).toBeNull();
    expect(fake.waiting("X")).toBe(0);
    expect(pageA.known("X")).toBe(false);

    // A name another window holds: the queued request leaves the queue.
    const bY = (await pageB.take("Y", tabB))!;
    const closeY = new AbortController();
    const reasonY = new Error("tab closed");
    const takeY = track(pageA.take("Y", tab1, { signal: closeY.signal }));
    await settle();
    expect(fake.waiting("Y")).toBe(1);
    closeY.abort(reasonY);
    await settle();
    expect(takeY.error).toBe(reasonY);
    expect(fake.waiting("Y")).toBe(0);
    expect(pageA.known("Y")).toBe(false);

    bY.release();
    await settle();
    expect(fake.holder("Y")).toBeNull();
    expect(failures).toEqual([]);
  });

  test("forget drops a hold the browser let go without handing it on: a waiting owner gets a fresh request, and with none the page asks for nothing", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);

    const stale = (await pageA.take("X", tab1))!;
    const next = track(pageA.take("X", tab2));
    await settle();
    expect(next.settled).toBe(false);

    // The browser lets the sleeping page's lock go and another window takes it.
    fake.release("X");
    const bX = (await pageB.take("X", tabB))!;
    expect(fake.holder("X")).toBe("B");

    pageA.forget("X");
    await settle();
    expect(pageA.owner("X")).toBeNull();
    expect(next.settled).toBe(false);
    expect(await requestsFrom("A", "X")).toBe(1);
    expect(fake.waiting("X")).toBe(1);

    stale.release();
    await settle();
    expect(fake.holder("X")).toBe("B");
    expect(next.settled).toBe(false);
    expect(pageA.owner("X")).toBeNull();

    bX.release();
    await settle();
    expect(next.value).toBeTruthy();
    expect(pageA.owner("X")).toBe(tab2);
    expect(fake.holder("X")).toBe("A");

    stale.release();
    await settle();
    expect(fake.holder("X")).toBe("A");
    expect(pageA.owner("X")).toBe(tab2);

    const lone = (await pageA.take("Y", tab1))!;
    fake.release("Y");
    await pageB.take("Y", tabB);
    const asked = a.requests.length;
    pageA.forget("Y");
    await settle();
    expect(pageA.known("Y")).toBe(false);
    expect(pageA.heldNames()).toEqual(["X"]);
    expect(await requestsFrom("A", "Y")).toBe(0);
    expect(a.requests.length).toBe(asked);
    lone.release();
    await settle();
    expect(fake.holder("Y")).toBe("B");
    expect(failures).toEqual([]);
  });
});

describe("PageLife", () => {
  test("a reacquire after a loss never queues behind the page's own stale hold", async () => {
    // A browser that reports no client id and kept every lock while the
    // page slept: the check cannot prove ownership, so every name in doubt
    // reads lost although the page still holds it.
    const a = new Win("A");
    a.dropClientId = true;
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBeNull();

    const staleX = (await pageA.take("X", tab1))!;
    const waitingX = track(pageA.take("X", tab2));
    const staleY = (await pageA.take("Y", tab1))!;
    await settle();
    expect(waitingX.settled).toBe(false);

    life.arm();
    life.check();
    await settle();
    expect(seen.lost).toEqual([["X", "Y"]]);
    expect(seen.ended).toBe(1);

    // The owner that waited in the page gets X from a fresh grant.
    expect(waitingX.value).toBeTruthy();
    expect(pageA.owner("X")).toBe(tab2);
    expect(fake.holder("X")).toBe("A");

    // Y's stale grant was let go, so a new take is granted.
    expect(fake.holder("Y")).toBeNull();
    const againY = track(pageA.take("Y", tab2));
    await settle();
    expect(againY.value).toBeTruthy();
    expect(fake.holder("Y")).toBe("A");

    staleX.release();
    staleY.release();
    await settle();
    expect(fake.holder("X")).toBe("A");
    expect(fake.holder("Y")).toBe("A");
    expect(pageA.owner("X")).toBe(tab2);
    expect(pageA.owner("Y")).toBe(tab2);
  });

  test("an arm while a check waits on its query voids that answer, and a new check decides on a fresh snapshot", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBe("A");
    await pageA.take("X", tab1);

    a.parking = true;
    const queries = a.queries;
    const gen = life.lifeGen;
    life.check();
    await settle();
    expect(a.queries).toBe(queries + 1);

    life.arm();
    expect(life.lifeGen).toBe(gen + 1);
    expect(life.inDoubt("X")).toBe(true);

    // Read, this answer would lose X; it was asked before the arm.
    await a.answer({ held: [], pending: [] });
    await settle();
    expect(seen.lost).toEqual([]);
    expect(seen.ended).toBe(0);
    expect(life.inDoubt("X")).toBe(true);
    expect(a.queries).toBe(queries + 2);

    await a.answer();
    await settle();
    expect(seen.lost).toEqual([]);
    expect(seen.ended).toBe(1);
    expect(life.inDoubt("X")).toBe(false);
    expect(pageA.owner("X")).toBe(tab1);
    expect(seen.failed).toEqual([]);
  });

  test("after an arm a name listed under another window's client id reads lost", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBe("A");
    await pageA.take("X", tab1);

    life.arm();
    fake.release("X");
    await pageB.take("X", tabB);
    const snapshot = await a.snapshot();
    expect(snapshot.held?.some((lock) => lock.name === "X")).toBe(true);

    life.check();
    await settle();
    expect(seen.lost).toEqual([["X"]]);
    expect(pageA.owner("X")).toBeNull();
    expect(seen.ended).toBe(1);
    // Dropping the stale hold leaves the other window's grant alone.
    expect(fake.holder("X")).toBe("B");
  });

  test("after an arm a name listed under the recorded client id reads held and the doubt ends once", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBe("A");
    await pageA.take("X", tab1);

    life.arm();
    expect(life.inDoubt("X")).toBe(true);
    expect(life.doubtArmed).toBe(true);
    life.check();
    await settle();
    expect(seen.lost).toEqual([]);
    expect(seen.ended).toBe(1);
    expect(life.inDoubt("X")).toBe(false);
    expect(life.doubtArmed).toBe(false);
    expect(pageA.owner("X")).toBe(tab1);

    life.check();
    await settle();
    expect(seen.ended).toBe(1);
    expect(seen.lost).toEqual([]);
  });

  test("without a client id every name in doubt reads lost after an arm, and without an arm only a missing name reads lost", async () => {
    const a = new Win("A");
    a.dropClientId = true;
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBeNull();
    await pageA.take("X", tab1);
    await pageA.take("Y", tab2);

    fake.release("Y");
    life.check();
    await settle();
    expect(seen.lost).toEqual([["Y"]]);
    expect(pageA.owner("X")).toBe(tab1);
    expect(pageA.owner("Y")).toBeNull();
    expect(seen.ended).toBe(0);

    life.arm();
    const snapshot = await a.snapshot();
    expect(snapshot.held?.some((lock) => lock.name === "X")).toBe(true);
    life.check();
    await settle();
    expect(seen.lost).toEqual([["Y"], ["X"]]);
    expect(pageA.owner("X")).toBeNull();
    expect(seen.ended).toBe(1);
  });

  test("an arm's doubt covers only the names held at it: without a client id a name first granted after the arm and listed reads held", async () => {
    const a = new Win("A");
    a.dropClientId = true;
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBeNull();
    await pageA.take("X", tab1);

    life.arm();
    expect(await pageA.take("Y", tab2)).toBeTruthy();
    expect(life.inDoubt("X")).toBe(true);
    expect(life.inDoubt("Y")).toBe(false);
    life.check();
    await settle();
    expect(seen.lost).toEqual([["X"]]);
    expect(seen.ended).toBe(1);
    expect(pageA.owner("X")).toBeNull();
    expect(pageA.owner("Y")).toBe(tab2);
  });

  test("a name granted after an arm, before the page slept, is still checked: listed under another window's client id it reads lost", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBe("A");
    await pageA.take("X", tab1);

    // Y is asked for before the arm and granted after it.
    const takeY = pageA.take("Y", tab2);
    life.arm();
    expect(await takeY).toBeTruthy();
    expect(life.inDoubt("Y")).toBe(false);

    // While the page sleeps the browser lets Y go and another window takes it.
    fake.release("Y");
    await pageB.take("Y", tabB);
    life.check();
    await settle();
    expect(seen.lost).toEqual([["Y"]]);
    expect(pageA.owner("Y")).toBeNull();
    expect(fake.holder("Y")).toBe("B");
    expect(pageA.owner("X")).toBe(tab1);
    expect(seen.ended).toBe(1);
  });

  test("each armed check without a client id gives the page's own lock up before asking again, so no request of it waits behind the page's own hold", async () => {
    const a = new Win("A");
    a.dropClientId = true;
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBeNull();
    expect(fake.holder(PAGE)).toBe("A");

    for (const round of [1, 2]) {
      life.arm();
      life.check();
      await settle();
      expect(seen.ended).toBe(round);
      expect(a.requestsFor(PAGE)).toBe(round + 1);
      expect(fake.waiting(PAGE)).toBe(0);
      expect(await requestsFrom("A", PAGE)).toBe(1);
      expect(fake.holder(PAGE)).toBe("A");
    }
    expect(seen.failed).toEqual([]);
  });

  test("the page's own lock is asked for at start and again only after a check's answer found it missing", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(a.requestsFor(PAGE)).toBe(1);
    expect(fake.holder(PAGE)).toBe("A");
    expect(life.clientId).toBe("A");

    life.check();
    await settle();
    expect(a.requestsFor(PAGE)).toBe(1);
    life.arm();
    life.check();
    await settle();
    expect(seen.ended).toBe(1);
    expect(a.requestsFor(PAGE)).toBe(1);

    // The browser lets the page's lock go while it sleeps. A request sent
    // before the check's answer would be granted into the snapshot it reads.
    life.arm();
    fake.release(PAGE);
    a.parking = true;
    life.check();
    await settle();
    expect(a.parked).toBe(1);
    expect(a.requestsFor(PAGE)).toBe(1);
    const mark = a.log.length;
    await a.answer();
    await settle();
    expect(a.log.slice(mark)).toEqual(["answer", `request ${PAGE}`]);
    expect(fake.holder(PAGE)).toBe("A");
    expect(seen.ended).toBe(2);

    a.parking = false;
    life.check();
    await settle();
    expect(a.requestsFor(PAGE)).toBe(2);
    expect(seen.lost).toEqual([]);
    expect(seen.failed).toEqual([]);
  });

  test("one check runs at a time and the triggers during it queue one more", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);

    a.parking = true;
    const queries = a.queries;
    life.check();
    life.check();
    life.check();
    await settle();
    expect(a.queries).toBe(queries + 1);
    expect(a.parked).toBe(1);

    await a.answer();
    await settle();
    expect(a.queries).toBe(queries + 2);
    expect(a.parked).toBe(1);

    await a.answer();
    await settle();
    expect(a.queries).toBe(queries + 2);
    expect(a.parked).toBe(0);
    expect(seen.lost).toEqual([]);
    expect(seen.failed).toEqual([]);
  });
});

describe("PageLife grants and hooks", () => {
  test("a name released and granted again after an arm is a fresh grant, never in doubt, while an in-page hand-over stays in doubt", async () => {
    const a = new Win("A");
    a.dropClientId = true;
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    const x = (await pageA.take("X", tab1)) as Hold;
    const y = (await pageA.take("Y", tab1)) as Hold;
    const waiting = track(pageA.take("Y", tab2));
    life.arm();
    x.release();
    await settle();
    expect(await pageA.take("X", tab1)).toBeTruthy();
    // Y passes to tab2 inside the page, on the browser grant held before the
    // arm, so it is still checked.
    y.release();
    await settle();
    expect(waiting.settled).toBe(true);
    expect(pageA.owner("Y")).toBe(tab2);
    life.check();
    await settle();
    expect(seen.lost).toEqual([["Y"]]);
    expect(pageA.owner("X")).toBe(tab1);
  });

  test("a name given up and granted again between two arms is in doubt by its latest grant, and reads lost under another window's client id", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBe("A");

    const first = (await pageA.take("X", tab1))!;
    life.arm();
    first.release();
    await settle();
    expect(await pageA.take("X", tab2)).toBeTruthy();
    life.arm();

    fake.release("X");
    await pageB.take("X", tabB);
    life.check();
    await settle();
    expect(seen.lost).toEqual([["X"]]);
    expect(pageA.owner("X")).toBeNull();
    expect(fake.holder("X")).toBe("B");
    expect(seen.ended).toBe(1);
  });

  test("without a client id a name given up and granted again between two arms reads lost, though the browser still lists it", async () => {
    const a = new Win("A");
    a.dropClientId = true;
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBeNull();

    const first = (await pageA.take("X", tab1))!;
    life.arm();
    first.release();
    await settle();
    expect(await pageA.take("X", tab2)).toBeTruthy();
    life.arm();

    const snapshot = await a.snapshot();
    expect(snapshot.held?.some((lock) => lock.name === "X")).toBe(true);
    life.check();
    await settle();
    expect(seen.lost).toEqual([["X"]]);
    expect(pageA.owner("X")).toBeNull();
    expect(seen.ended).toBe(1);
  });

  test("a lost hook that throws still ends the doubt and asks for the page's own lock again", async () => {
    const a = new Win("A");
    a.dropClientId = true;
    const pageA = new PageLocks(a.locks, onFailure);
    let ended = 0;
    const life = new PageLife(a.locks, pageA, SESSION, {
      lost: () => {
        throw new Error("hook failed");
      },
      doubtEnded: () => {
        ended += 1;
      },
      failed: () => {},
    });
    life.start();
    await settle();
    await pageA.take("X", tab1);
    life.arm();
    const before = a.requestsFor(PAGE);
    life.check();
    await settle();
    expect(ended).toBe(1);
    expect(life.doubtArmed).toBe(false);
    expect(a.requestsFor(PAGE)).toBe(before + 1);
  });
});

describe("a failing lock manager", () => {
  test("a request that throws, answers without a promise or is refused reaches the failure hook and answers every waiting owner null", async () => {
    const boom = new Error("manager broke");

    const throwing = new PageLocks(
      stub(() => {
        throw boom;
      }),
      onFailure,
    );
    expect(await throwing.take("X", tab1)).toBeNull();
    expect(await throwing.take("Y", tab1, { ifAvailable: true })).toBeNull();
    expect(failures.map((failure) => failure.cause)).toEqual([boom, boom]);
    expect(failures.every((failure) => failure instanceof LockManagerFailure)).toBe(true);
    expect(throwing.known("X")).toBe(false);
    expect(throwing.known("Y")).toBe(false);

    failures = [];
    const silent = new PageLocks(
      stub(() => undefined),
      onFailure,
    );
    expect(await silent.take("X", tab1)).toBeNull();
    expect(await silent.take("Y", tab1, { ifAvailable: true })).toBeNull();
    expect(failures).toHaveLength(2);
    expect(failures.every((failure) => failure.cause instanceof TypeError)).toBe(true);

    // A refusal that comes later reaches the owners waiting in the page too.
    failures = [];
    const refuse: Array<(reason: unknown) => void> = [];
    const late = new PageLocks(
      stub(() => new Promise((_resolve, reject) => refuse.push(reject))),
      onFailure,
    );
    const first = track(late.take("X", tab1));
    const second = track(late.take("X", tab2));
    const probe = track(late.take("Z", tab1, { ifAvailable: true }));
    const behind = track(late.take("Z", tab2));
    await settle();
    expect(refuse).toHaveLength(2);
    expect([first, second, probe, behind].some((t) => t.settled)).toBe(false);
    for (const reject of refuse) reject(boom);
    await settle();
    for (const t of [first, second, probe, behind]) {
      expect(t.settled).toBe(true);
      expect(t.rejected).toBe(false);
      expect(t.value).toBeNull();
    }
    expect(failures.map((failure) => failure.cause)).toEqual([boom, boom]);
    expect(late.known("X")).toBe(false);
    expect(late.known("Z")).toBe(false);
  });

  test("PageLife reports a page request that throws, answers without a promise or is refused, and a query that rejects or has no held list", async () => {
    const boom = new Error("manager broke");
    const quiet = new PageLocks(stub(() => undefined), onFailure);

    const thrown = pageLife(
      stub(() => {
        throw boom;
      }),
      quiet,
    );
    thrown.life.start();
    expect(thrown.seen.failed.map((failure) => failure.cause)).toEqual([boom]);

    const bare = pageLife(
      stub(() => undefined),
      quiet,
    );
    bare.life.start();
    expect(bare.seen.failed).toHaveLength(1);
    expect(bare.seen.failed[0].cause).toBeInstanceOf(TypeError);

    const refused = pageLife(
      stub(() => Promise.reject(boom)),
      quiet,
    );
    refused.life.start();
    await settle();
    expect(refused.seen.failed.map((failure) => failure.cause)).toEqual([boom]);

    // A refused query reads no name lost.
    const a = fake.client("A");
    const rejecting: LockManagerLike = { request: a.request, query: () => Promise.reject(boom) };
    const pageA = new PageLocks(rejecting, onFailure);
    const rejected = pageLife(rejecting, pageA);
    rejected.life.start();
    await settle();
    await pageA.take("X", tab1);
    rejected.life.arm();
    rejected.life.check();
    await settle();
    expect(rejected.seen.failed.map((failure) => failure.cause)).toEqual([boom]);
    expect(rejected.seen.lost).toEqual([]);
    expect(rejected.seen.ended).toBe(0);
    expect(pageA.owner("X")).toBe(tab1);

    const b = fake.client("B");
    const empty: LockManagerLike = { request: b.request, query: async () => ({}) };
    const pageB = new PageLocks(empty, onFailure);
    const blank = pageLife(empty, pageB);
    blank.life.start();
    await settle();
    await pageB.take("Y", tab1);
    blank.life.check();
    await settle();
    expect(blank.seen.failed).toHaveLength(1);
    expect(blank.seen.failed[0].cause).toBeInstanceOf(TypeError);
    expect(blank.seen.lost).toEqual([]);
    expect(pageB.owner("Y")).toBe(tab1);
    expect(failures).toEqual([]);
  });

  test("a query that fails after an arm disarms the doubt without reading any name lost, on a refusal and on an answer with no held list", async () => {
    const boom = new Error("manager broke");
    const answers: Array<() => Promise<LockManagerSnapshot>> = [() => Promise.reject(boom), async () => ({})];
    for (const [i, query] of answers.entries()) {
      const client = fake.client(`W${i}`);
      const locks: LockManagerLike = { request: client.request, query };
      const page = new PageLocks(locks, onFailure);
      const { life, seen } = pageLife(locks, page);
      life.start();
      await settle();
      await page.take("X", tab1);
      life.arm();
      expect(life.doubtArmed).toBe(true);
      life.check();
      await settle();
      expect(seen.failed).toHaveLength(1);
      expect(life.doubtArmed).toBe(false);
      expect(life.inDoubt("X")).toBe(false);
      expect(seen.lost).toEqual([]);
      expect(seen.ended).toBe(0);
      expect(page.owner("X")).toBe(tab1);
      fake.kill(`W${i}`);
    }
    expect(failures).toEqual([]);
  });

  // As a failed check does: no later check would end a doubt left armed.
  test.each([
    ["throws", () => {
      throw new Error("manager broke");
    }],
    ["answers without a promise", () => undefined],
    ["is refused", () => Promise.reject(new Error("manager broke"))],
  ])("a page request made after an arm that %s disarms the doubt", async (_how, request) => {
    const quiet = new PageLocks(stub(() => undefined), onFailure);
    const { life, seen } = pageLife(stub(request), quiet);
    life.arm();
    const armed = life.doubtArmed;
    life.start();
    await settle();

    expect({ armed, failed: seen.failed.length, disarmed: !life.doubtArmed }).toEqual({ armed: true, failed: 1, disarmed: true });
  });

  test("a page request refused after an arm made while it waited disarms the doubt", async () => {
    const quiet = new PageLocks(stub(() => undefined), onFailure);
    const refuse: Array<(reason: unknown) => void> = [];
    const { life, seen } = pageLife(stub(() => new Promise((_resolve, reject) => refuse.push(reject))), quiet);
    life.start();
    await settle();
    life.arm();
    const armed = life.doubtArmed;
    refuse[0]!(new Error("manager broke"));
    await settle();

    expect({ armed, failed: seen.failed.length, disarmed: !life.doubtArmed }).toEqual({ armed: true, failed: 1, disarmed: true });
  });
});

describe("a browser that takes a granted lock back", () => {
  test("a taken-back hold is forgotten and reported revoked, never as a failure, and the name is granted afresh", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const revoked: string[] = [];
    const pageA = new PageLocks(a.locks, onFailure, (name) => revoked.push(name));
    const pageB = new PageLocks(b.locks, onFailure);

    const x = (await pageA.take("X", tab1))!;
    const nextX = track(pageA.take("X", tab2));
    const y = (await pageA.take("Y", tab1))!;
    const z = (await pageA.take("Z", tab1, { ifAvailable: true }))!;
    await settle();
    expect(nextX.settled).toBe(false);

    fake.evict("A");
    await settle();
    expect(failures).toEqual([]);
    expect([...revoked].sort()).toEqual(["X", "Y", "Z"]);
    // The owner waiting in the page gets X from a fresh grant, not by a
    // hand-over of the taken-back one.
    expect(nextX.value).toBeTruthy();
    expect(pageA.owner("X")).toBe(tab2);
    expect(fake.holder("X")).toBe("A");
    expect(await requestsFrom("A", "X")).toBe(1);
    // With no owner waiting, the page asks for nothing.
    expect(pageA.known("Y")).toBe(false);
    expect(pageA.known("Z")).toBe(false);
    expect(fake.holder("Y")).toBeNull();
    expect(fake.holder("Z")).toBeNull();

    // The taken-back holds give nothing away.
    x.release();
    y.release();
    z.release();
    await settle();
    expect(pageA.owner("X")).toBe(tab2);
    expect(fake.holder("X")).toBe("A");

    expect(await pageA.take("Y", tab2)).toBeTruthy();
    expect(fake.holder("Y")).toBe("A");
    expect(await pageB.take("Z", tabB, { ifAvailable: true })).toBeTruthy();
    expect(revoked).toHaveLength(3);
    expect(failures).toEqual([]);
  });

  test("an abort before the grant and any other rejection after it keep their own paths", async () => {
    const revoked: string[] = [];
    const onRevoked = (name: string): void => {
      revoked.push(name);
    };

    // The page's own abort of a waiting take rejects with its reason.
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure, onRevoked);
    const pageB = new PageLocks(b.locks, onFailure);
    await pageB.take("X", tabB);
    const close = new AbortController();
    const reason = new Error("tab closed");
    const waiting = track(pageA.take("X", tab1, { signal: close.signal }));
    await settle();
    close.abort(reason);
    await settle();
    expect(waiting.error).toBe(reason);
    expect(failures).toEqual([]);

    // An abort from the manager before any grant is a failure.
    const refused = goingAway();
    const early = new PageLocks(
      stub(() => Promise.reject(refused)),
      onFailure,
      onRevoked,
    );
    expect(await early.take("X", tab1)).toBeNull();
    expect(failures.map((failure) => failure.cause)).toEqual([refused]);

    // Another rejection after the grant is a failure too.
    failures = [];
    const granting = grantingStub();
    const late = new PageLocks(granting.locks, onFailure, onRevoked);
    expect(await late.take("X", tab1)).toBeTruthy();
    const boom = new Error("manager broke");
    granting.reject[0](boom);
    await settle();
    expect(failures.map((failure) => failure.cause)).toEqual([boom]);
    expect(revoked).toEqual([]);
  });

  test("taking back a grant the page already forgot reports nothing and leaves the name's newer grant alone", async () => {
    const revoked: string[] = [];
    const granting = grantingStub();
    const page = new PageLocks(granting.locks, onFailure, (name) => revoked.push(name));

    // A wake check reads X and Y lost before the browser's rejections of
    // their first grants arrive. The owner waiting on X gets it from a newer
    // grant; Y is taken again.
    expect(await page.take("X", tab1)).toBeTruthy();
    const nextX = track(page.take("X", tab2));
    expect(await page.take("Y", tab1)).toBeTruthy();
    await settle();
    page.forget("X");
    page.forget("Y");
    await settle();
    expect(nextX.value).toBeTruthy();
    expect(await page.take("Y", tab2)).toBeTruthy();
    expect(granting.requests).toEqual(["X", "Y", "X", "Y"]);

    granting.reject[0](goingAway());
    granting.reject[1](goingAway());
    await settle();
    expect(revoked).toEqual([]);
    expect(failures).toEqual([]);
    expect(page.owner("X")).toBe(tab2);
    expect(page.owner("Y")).toBe(tab2);
  });

  test("the page's own lock taken back reads no failure: a check runs and its end asks for the lock again", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBe("A");
    expect(fake.holder(PAGE)).toBe("A");

    a.parking = true;
    const queries = a.queries;
    fake.evict("A");
    await settle();
    expect(seen.failed).toEqual([]);
    expect(a.queries).toBe(queries + 1);
    expect(a.requestsFor(PAGE)).toBe(1);

    const mark = a.log.length;
    await a.answer();
    await settle();
    expect(a.log.slice(mark)).toEqual(["answer", `request ${PAGE}`]);
    expect(fake.holder(PAGE)).toBe("A");
    expect(seen.failed).toEqual([]);
    expect(failures).toEqual([]);
  });

  test("the page's own lock taken back after a check already asked again changes nothing", async () => {
    const granting = grantingStub();
    granting.snapshot = { held: [{ name: PAGE, mode: "exclusive", clientId: "A" }], pending: [] };
    const page = new PageLocks(granting.locks, onFailure);
    const { life, seen } = pageLife(granting.locks, page);
    life.start();
    await settle();
    expect(life.clientId).toBe("A");

    // A check finds the page's lock gone and asks for it again before the
    // browser's rejection of the first grant arrives.
    granting.snapshot = { held: [], pending: [] };
    life.check();
    await settle();
    expect(granting.requests).toEqual([PAGE, PAGE]);

    granting.reject[0](goingAway());
    await settle();
    expect(seen.failed).toEqual([]);
    expect(granting.requests).toEqual([PAGE, PAGE]);
  });

  // Only a grant can be taken back: an abort before the page's own lock was
  // ever granted says the manager refused it, and nothing is asked again.
  test("the page's own request refused with an abort before its grant is a failure, never a lock taken back", async () => {
    const quiet = new PageLocks(stub(() => undefined), onFailure);
    const refused = goingAway();
    let asked = 0;
    const { life, seen } = pageLife(
      stub(() => {
        asked += 1;
        return asked === 1 ? Promise.reject(refused) : new Promise(() => {});
      }),
      quiet,
    );
    life.start();
    await settle();

    expect({ failed: seen.failed.map((failure) => failure.cause), asked }).toEqual({ failed: [refused], asked: 1 });
  });
});
