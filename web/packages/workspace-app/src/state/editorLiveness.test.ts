// PageLocks and PageLife over one shared fake lock manager. Each simulated window is a FakeLockManager client wrapped so a test can count its requests (and among them the asks, sent without `ifAvailable`, apart from the probes and `ifAvailable` takes), park its probes until the test lets them go, and reshape its snapshots the way a browser that reports no client id would. Nothing here reads a clock: a check decides only on its probes' answers.

import { beforeEach, describe, expect, test } from "vitest";

import { FakeLockManager, settleLocks, type FakeLockClient } from "../__tests__/fakeLocks";
import {
  loadLockName,
  LockManagerFailure,
  PageLife,
  PageLocks,
  pageLockName,
  probeWriter,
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

/// Whether a request's options ask only if the name is free.
function isIfAvailable(options: unknown): boolean {
  return typeof options === "object" && options !== null && (options as LockOptions).ifAvailable === true;
}

/// One simulated window's view of the fake.
class Win {
  readonly requests: string[] = [];
  /// The names of the requests sent without `ifAvailable`, in order.
  readonly asks: string[] = [];
  /// Requests (an `ifAvailable` one marked so), queries and the letting go of parked probes, in the order they happened.
  readonly log: string[] = [];
  queries = 0;
  /// Report no client id, as a browser that does not expose one.
  dropClientId = false;
  /// While set, an `ifAvailable` request (a check's probe) waits in the window until `answer` lets it go to the browser.
  parking = false;
  /// While set, `query` answers what this gives instead of the fake's snapshot.
  queryAnswer: (() => Promise<LockManagerSnapshot>) | null = null;
  readonly locks: LockManagerLike;
  readonly #base: FakeLockClient;
  readonly #parked: Array<{ name: string; send: (free: boolean) => void }> = [];

  constructor(readonly id: string) {
    this.#base = fake.client(id);
    const send = (name: string, rest: unknown[]): Promise<unknown> =>
      (this.#base.request as unknown as (...args: unknown[]) => Promise<unknown>)(name, ...rest);
    const request = (name: string, ...rest: unknown[]): Promise<unknown> => {
      this.requests.push(name);
      if (!isIfAvailable(rest[0])) {
        this.asks.push(name);
        this.log.push(`request ${name}`);
        return send(name, rest);
      }
      this.log.push(`request ${name} ifAvailable`);
      if (!this.parking) return send(name, rest);
      return new Promise((resolve, reject) => {
        this.#parked.push({
          name,
          send: (free) => {
            // A probe let go as free is answered as the browser answered it when the name was free: granted, its grant given up once its callback settles.
            if (!free) return void send(name, rest).then(resolve, reject);
            const callback = rest[rest.length - 1] as (lock: Lock | null) => unknown;
            Promise.resolve()
              .then(() => callback({ name, mode: "exclusive" } as Lock))
              .then(resolve, reject);
          },
        });
      });
    };
    this.locks = {
      request: request as unknown as LockManager["request"],
      query: () => {
        this.queries += 1;
        this.log.push("query");
        return this.queryAnswer ? this.queryAnswer() : this.snapshot();
      },
    };
  }

  requestsFor(name: string): number {
    return this.requests.filter((n) => n === name).length;
  }

  asksFor(name: string): number {
    return this.asks.filter((n) => n === name).length;
  }

  /// The names of the probes waiting in the window, in request order.
  get parked(): string[] {
    return this.#parked.map((p) => p.name);
  }

  /// The fake's snapshot now, as this window reads it.
  async snapshot(): Promise<LockManagerSnapshot> {
    const raw = await this.#base.query();
    const shape = (list: LockInfo[] | undefined): LockInfo[] =>
      (list ?? []).map((lock) => (this.dropClientId ? { name: lock.name, mode: lock.mode } : { ...lock }));
    return { held: shape(raw.held), pending: shape(raw.pending) };
  }

  /// Lets the parked probes go: those of `only`, or else every one. A probe of a name in `free` is answered as granted, as the browser answered a probe sent while the name was free; every other goes to the fake, which answers it from the locks held now.
  answer(options: { only?: readonly string[]; free?: readonly string[] } = {}): void {
    const going = this.#parked.filter((p) => options.only === undefined || options.only.includes(p.name));
    if (going.length === 0) throw new Error("no probe is parked");
    this.#parked.splice(0, this.#parked.length, ...this.#parked.filter((p) => !going.includes(p)));
    this.log.push("answer");
    for (const p of going) p.send(options.free?.includes(p.name) ?? false);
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
  /// The names of the requests sent without `ifAvailable`, in order.
  asks: string[];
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
    asks: [],
    reject: [],
    snapshot: { held: [], pending: [] },
    locks: undefined as unknown as LockManagerLike,
  };
  control.locks = stub(
    (name, options, callback) =>
      new Promise((_resolve, reject) => {
        control.requests.push(name as string);
        if (!isIfAvailable(options)) control.asks.push(name as string);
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

  test("an arm while a check waits on its probes voids their answers, and a new check decides on fresh probes", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    expect(life.clientId).toBe("A");
    await pageA.take("X", tab1);

    a.parking = true;
    const gen = life.lifeGen;
    life.check();
    await settle();
    expect(a.parked).toEqual(["X", PAGE]);

    life.arm();
    expect(life.lifeGen).toBe(gen + 1);
    expect(life.inDoubt("X")).toBe(true);

    // Read, these answers would lose X; they were asked before the arm.
    a.answer({ free: ["X", PAGE] });
    await settle();
    expect(seen.lost).toEqual([]);
    expect(seen.ended).toBe(0);
    expect(life.inDoubt("X")).toBe(true);
    expect(a.parked).toEqual(["X", PAGE]);

    a.answer();
    await settle();
    expect(seen.lost).toEqual([]);
    expect(seen.ended).toBe(1);
    expect(life.inDoubt("X")).toBe(false);
    expect(pageA.owner("X")).toBe(tab1);
    expect(seen.failed).toEqual([]);
  });

  // A browser lets a sleeping page's locks go together, so the page's own lock read free proves its other grants went with it: another window's hold of a name refuses its probe as the page's own hold would.
  test("after an arm a name another window took once the browser let every lock of the page go reads lost, though its probe is refused and the snapshot lists nothing", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);

    life.arm();
    fake.hideFromQuery("A");
    fake.releaseAll("A");
    await pageB.take("X", tabB);
    const asleep = { x: fake.holder("X"), page: fake.holder(PAGE) };
    life.check();
    await settle();

    expect({ clientId: life.clientId, asleep, lost: seen.lost, owner: pageA.owner("X"), holder: fake.holder("X"), page: fake.holder(PAGE), pageAsks: a.asksFor(PAGE), ended: seen.ended, failed: seen.failed, failures }).toEqual({
      clientId: "A",
      asleep: { x: "B", page: null },
      lost: [["X"]],
      owner: null,
      // Dropping the stale hold leaves the other window's grant alone.
      holder: "B",
      page: "A",
      pageAsks: 2,
      ended: 1,
      failed: [],
      failures: [],
    });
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

  test("a name granted after an arm, before the page slept, is still checked: once the browser let every lock of the page go and another window took it, it reads lost", async () => {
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

    // While the page sleeps the browser lets every lock of it go, its snapshot lists nothing, and another window takes Y.
    fake.hideFromQuery("A");
    fake.releaseAll("A");
    await pageB.take("Y", tabB);
    life.check();
    await settle();

    expect({ lost: seen.lost, owners: [pageA.owner("X"), pageA.owner("Y")], holders: [fake.holder("X"), fake.holder("Y"), fake.holder(PAGE)], ended: seen.ended }).toEqual({
      lost: [["X", "Y"]], owners: [null, null], holders: [null, "B", "A"], ended: 1,
    });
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
      expect(a.asksFor(PAGE)).toBe(round + 1);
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
    expect(a.asksFor(PAGE)).toBe(1);
    expect(fake.holder(PAGE)).toBe("A");
    expect(life.clientId).toBe("A");

    life.check();
    await settle();
    expect(a.asksFor(PAGE)).toBe(1);
    life.arm();
    life.check();
    await settle();
    expect(seen.ended).toBe(1);
    expect(a.asksFor(PAGE)).toBe(1);

    // The browser lets the page's lock go while it sleeps. A request of it
    // sent before its probe's answer would hold the name the probe reads.
    life.arm();
    fake.release(PAGE);
    a.parking = true;
    life.check();
    await settle();
    expect(a.parked).toEqual([PAGE]);
    expect(a.asksFor(PAGE)).toBe(1);
    const mark = a.log.length;
    a.answer();
    await settle();
    expect(a.log.slice(mark)).toEqual(["answer", `request ${PAGE}`]);
    expect(fake.holder(PAGE)).toBe("A");
    expect(seen.ended).toBe(2);

    a.parking = false;
    life.check();
    await settle();
    expect(a.asksFor(PAGE)).toBe(2);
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
    const probes = (): number => a.requests.length - a.asks.length;
    const sent = probes();
    life.check();
    life.check();
    life.check();
    await settle();
    expect(probes()).toBe(sent + 2);
    expect(a.parked).toEqual(["X", PAGE]);

    a.answer();
    await settle();
    expect(probes()).toBe(sent + 4);
    expect(a.parked).toEqual(["X", PAGE]);

    a.answer();
    await settle();
    expect(probes()).toBe(sent + 4);
    expect(a.parked).toEqual([]);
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

  test("a name given up and granted again between two arms is in doubt by its latest grant, and reads lost once the browser let every lock of the page go and another window took it", async () => {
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

    fake.hideFromQuery("A");
    fake.releaseAll("A");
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
    const before = a.asksFor(PAGE);
    life.check();
    await settle();
    expect(ended).toBe(1);
    expect(life.doubtArmed).toBe(false);
    expect(a.asksFor(PAGE)).toBe(before + 1);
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

  test("PageLife reports a page request that throws, answers without a promise or is refused", async () => {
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
    expect(failures).toEqual([]);
  });

  // A snapshot is no evidence for a check, so a manager that fails to answer one leaves the check to its probes: the doubt ends by what they answer, at this wake and the next.
  test.each([
    ["is refused", () => Promise.reject(new Error("manager broke"))],
    ["answers with no held list", async () => ({}) as LockManagerSnapshot],
  ])("a wake check while the manager's query %s fails nothing and decides by its probes, and a wake whose query answers decides the same", async (_how, broken) => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);
    await pageA.take("Y", tab2);

    a.queryAnswer = broken;
    life.arm();
    fake.release("Y");
    life.check();
    await settle();
    const first = { lost: [...seen.lost], ended: seen.ended, armed: life.doubtArmed, failed: seen.failed.length, owners: [pageA.owner("X"), pageA.owner("Y")] };

    a.queryAnswer = null;
    life.arm();
    await pageB.take("Y", tabB);
    life.check();
    await settle();

    expect({ first, lost: seen.lost, ended: seen.ended, armed: life.doubtArmed, failed: seen.failed, owners: [pageA.owner("X"), pageA.owner("Y")], holders: [fake.holder("X"), fake.holder("Y")], failures }).toEqual({
      first: { lost: [["Y"]], ended: 1, armed: false, failed: 0, owners: [tab1, null] },
      lost: [["Y"]],
      ended: 2,
      armed: false,
      failed: [],
      owners: [tab1, null],
      holders: ["A", "B"],
      failures: [],
    });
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

    // With its own lock gone and no other name held, the check has nothing to probe: its end asks for the lock again.
    const mark = a.log.length;
    fake.evict("A");
    await settle();
    expect(a.log.slice(mark)).toEqual([`request ${PAGE}`]);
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

    // A check finds the page's lock gone (this stub grants its probe) and asks for it again before the browser's rejection of the first grant arrives.
    granting.snapshot = { held: [], pending: [] };
    life.check();
    await settle();
    expect(granting.asks).toEqual([PAGE, PAGE]);

    granting.reject[0](goingAway());
    await settle();
    expect(seen.failed).toEqual([]);
    expect(granting.asks).toEqual([PAGE, PAGE]);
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

// WebKit drops a page's queued requests when it puts the page in the
// back/forward cache, and rejects each with an AbortError, never granted,
// once the page is shown again. The page's owners must keep waiting.
describe("a browser that drops a waiting request while the page sleeps", () => {
  test("a waiting take whose request the browser drops while the page sleeps keeps waiting, is asked for again only at the wake, and is granted once the other window lets go", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const bX = (await pageB.take("X", tabB))!;
    const bY = (await pageB.take("Y", tabB))!;

    // X is asked for before the page sleeps, Y while it sleeps.
    const x = track(pageA.take("X", tab1));
    pageA.sleep();
    const y = track(pageA.take("Y", tab1));
    await settle();
    expect([fake.waiting("X"), fake.waiting("Y")]).toEqual([1, 1]);
    fake.evictQueued("A")();
    await settle();
    const asleep = {
      failures: failures.length,
      settled: [x.settled, y.settled],
      requests: [a.requestsFor("X"), a.requestsFor("Y")],
      listed: [await requestsFrom("A", "X"), await requestsFrom("A", "Y")],
      known: [pageA.known("X"), pageA.known("Y")],
    };

    pageA.wake();
    await settle();
    const woken = { requests: [a.requestsFor("X"), a.requestsFor("Y")], waiting: [fake.waiting("X"), fake.waiting("Y")] };

    // A later sleep that drops nothing asks for nothing again at its wake.
    pageA.sleep();
    pageA.wake();
    await settle();
    const again = { requests: [a.requestsFor("X"), a.requestsFor("Y")], waiting: [fake.waiting("X"), fake.waiting("Y")] };

    bX.release();
    bY.release();
    await settle();

    expect({ asleep, woken, again, granted: [Boolean(x.value), Boolean(y.value)], owners: [pageA.owner("X"), pageA.owner("Y")], failures }).toEqual({
      asleep: { failures: 0, settled: [false, false], requests: [1, 1], listed: [0, 0], known: [true, true] },
      woken: { requests: [2, 2], waiting: [1, 1] },
      again: { requests: [2, 2], waiting: [1, 1] },
      granted: [true, true],
      owners: [tab1, tab1],
      failures: [],
    });
  });

  test("requests dropped while the page slept whose rejections come after the wake are asked for again at once and granted once the other window lets go", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const bX = (await pageB.take("X", tabB))!;
    const bY = (await pageB.take("Y", tabB))!;

    // X is asked for before the page sleeps, Y while it sleeps.
    const x = track(pageA.take("X", tab1));
    pageA.sleep();
    const y = track(pageA.take("Y", tab1));
    await settle();
    const drop = fake.evictQueued("A");
    pageA.wake();
    await settle();
    const woken = { requests: [a.requestsFor("X"), a.requestsFor("Y")], listed: [await requestsFrom("A", "X"), await requestsFrom("A", "Y")] };
    drop();
    await settle();
    const dropped = {
      failures: failures.length,
      settled: [x.settled, y.settled],
      requests: [a.requestsFor("X"), a.requestsFor("Y")],
      waiting: [fake.waiting("X"), fake.waiting("Y")],
    };

    bX.release();
    bY.release();
    await settle();

    expect({ woken, dropped, granted: [Boolean(x.value), Boolean(y.value)], owners: [pageA.owner("X"), pageA.owner("Y")], failures }).toEqual({
      woken: { requests: [1, 1], listed: [0, 0] },
      dropped: { failures: 0, settled: [false, false], requests: [2, 2], waiting: [1, 1] },
      granted: [true, true],
      owners: [tab1, tab1],
      failures: [],
    });
  });

  test("an abort before the grant reads as a drop only across a sleep: a request sent before a sleep and refused after its wake is asked for again, while one sent after the wake, or across a wake with no sleep, is a failure", async () => {
    const refuse: Array<(reason: unknown) => void> = [];
    const requests: string[] = [];
    const page = new PageLocks(
      stub((name) => new Promise((_resolve, reject) => {
        requests.push(name as string);
        refuse.push(reject);
      })),
      onFailure,
    );

    const across = track(page.take("X", tab1));
    page.sleep();
    page.wake();
    refuse[0]!(goingAway());
    await settle();
    const dropped = { failures: failures.length, settled: across.settled, requests: [...requests], known: page.known("X") };

    const after = track(page.take("Y", tab1));
    await settle();
    refuse[2]!(goingAway());
    await settle();

    // An ordinary wake check, with no arm before it, is no sleep.
    const plain = track(page.take("Z", tab1));
    page.wake();
    await settle();
    refuse[3]!(goingAway());
    await settle();

    expect({
      dropped,
      after: after.value,
      plain: plain.value,
      causes: failures.map((failure) => (failure.cause as DOMException).name),
      requests,
      known: [page.known("Y"), page.known("Z")],
    }).toEqual({
      dropped: { failures: 0, settled: false, requests: ["X", "X"], known: true },
      after: null,
      plain: null,
      causes: ["AbortError", "AbortError"],
      requests: ["X", "X", "Y", "Z"],
      known: [false, false],
    });
  });

  test("a dropped name whose last waiting owner withdraws while the page sleeps is forgotten, and the wake asks nothing for it", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    await pageB.take("X", tabB);
    const close1 = new AbortController();
    const close2 = new AbortController();
    const first = track(pageA.take("X", tab1, { signal: close1.signal }));
    const second = track(pageA.take("X", tab2, { signal: close2.signal }));
    await settle();

    pageA.sleep();
    fake.evictQueued("A")();
    await settle();
    const reason1 = new Error("first tab closed");
    close1.abort(reason1);
    await settle();
    const oneLeft = { known: pageA.known("X"), error: first.error };
    const reason2 = new Error("second tab closed");
    close2.abort(reason2);
    await settle();
    const none = { known: pageA.known("X"), error: second.error };

    pageA.wake();
    await settle();

    expect({ oneLeft, none, requests: a.requestsFor("X"), listed: await requestsFrom("A", "X"), failures }).toEqual({
      oneLeft: { known: true, error: reason1 },
      none: { known: false, error: reason2 },
      requests: 1,
      listed: 0,
      failures: [],
    });
  });

  test("an ifAvailable take the browser drops answers null, the owners that queued behind it in the page are asked for at the wake, and with none behind it the name is forgotten", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageB = new PageLocks(b.locks, onFailure);
    // The page's `ifAvailable` asks stay unanswered until the test rejects
    // them, as asks still out when the page went to sleep; every other
    // request reaches the fake.
    const unanswered: Array<(reason: unknown) => void> = [];
    const locks: LockManagerLike = {
      request: ((name: string, options: LockOptions, callback: LockGrantedCallback<unknown>) =>
        options.ifAvailable
          ? new Promise((_resolve, reject) => unanswered.push(reject))
          : a.locks.request(name, options, callback)) as LockManager["request"],
      query: a.locks.query,
    };
    const pageA = new PageLocks(locks, onFailure);

    pageA.sleep();
    const probe = track(pageA.take("X", tab1, { ifAvailable: true }));
    const behind = track(pageA.take("X", tab2));
    const lone = track(pageA.take("Y", tab1, { ifAvailable: true }));
    await settle();
    // Another window takes X while the page sleeps.
    const bX = (await pageB.take("X", tabB))!;
    for (const reject of unanswered) reject(goingAway());
    await settle();
    const dropped = {
      probe: probe.value,
      lone: lone.value,
      behind: behind.settled,
      known: [pageA.known("X"), pageA.known("Y")],
      requests: a.requestsFor("X"),
    };

    pageA.wake();
    await settle();
    const woken = { requests: a.requestsFor("X"), waiting: fake.waiting("X") };

    bX.release();
    await settle();

    expect({ dropped, woken, behind: Boolean(behind.value), owner: pageA.owner("X"), failures }).toEqual({
      dropped: { probe: null, lone: null, behind: false, known: [true, false], requests: 0 },
      woken: { requests: 1, waiting: 1 },
      behind: true,
      owner: tab2,
      failures: [],
    });
  });

  test("an owner that queued behind an ifAvailable take still out and withdraws leaves the take its answer", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);

    const probe = track(pageA.take("X", tab1, { ifAvailable: true }));
    const close = new AbortController();
    const reason = new Error("tab closed");
    const behind = track(pageA.take("X", tab2, { signal: close.signal }));
    close.abort(reason);
    await settle();

    expect({ probe: Boolean(probe.value), behind: behind.error, owner: pageA.owner("X"), holder: fake.holder("X"), failures }).toEqual({
      probe: true, behind: reason, owner: tab1, holder: "A", failures: [],
    });
  });

  test("through PageLife: a take dropped after an arm is asked for again only once the check has ended, and the doubt still ends", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    const bX = (await pageB.take("X", tabB))!;
    const x = track(pageA.take("X", tab1));
    await settle();

    life.arm();
    fake.evictQueued("A")();
    await settle();
    a.parking = true;
    life.check();
    await settle();
    const checking = { parked: a.parked, requests: a.requestsFor("X"), failures: failures.length, failed: seen.failed.length, settled: x.settled };
    const mark = a.log.length;
    a.answer();
    await settle();
    const ended = { log: a.log.slice(mark), ended: seen.ended, armed: life.doubtArmed };

    bX.release();
    await settle();

    expect({ checking, ended, granted: Boolean(x.value), owner: pageA.owner("X"), failed: seen.failed, failures }).toEqual({
      checking: { parked: [PAGE], requests: 1, failures: 0, failed: 0, settled: false },
      ended: { log: ["answer", "request X"], ended: 1, armed: false },
      granted: true,
      owner: tab1,
      failed: [],
      failures: [],
    });
  });

  test("through PageLife: a take whose drop is rejected after the check ended the doubt is asked for again at once", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    const bX = (await pageB.take("X", tabB))!;
    const x = track(pageA.take("X", tab1));
    await settle();

    life.arm();
    const drop = fake.evictQueued("A");
    life.check();
    await settle();
    const ended = { ended: seen.ended, requests: a.requestsFor("X") };
    drop();
    await settle();
    const dropped = { requests: a.requestsFor("X"), waiting: fake.waiting("X"), failures: failures.length, settled: x.settled };

    bX.release();
    await settle();

    expect({ ended, dropped, granted: Boolean(x.value), owner: pageA.owner("X"), failed: seen.failed, failures }).toEqual({
      ended: { ended: 1, requests: 1 },
      dropped: { requests: 2, waiting: 1, failures: 0, settled: false },
      granted: true,
      owner: tab1,
      failed: [],
      failures: [],
    });
  });

  test("through PageLife: an ordinary check is no sleep, so a take queued before it whose request is refused with an abort after it is a failure", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageB.take("X", tabB);
    const x = track(pageA.take("X", tab1));
    await settle();

    life.check();
    await settle();
    fake.evictQueued("A")();
    await settle();

    expect({
      value: x.value,
      causes: failures.map((failure) => (failure.cause as DOMException).name),
      requests: a.requestsFor("X"),
      known: pageA.known("X"),
      failed: seen.failed,
    }).toEqual({ value: null, causes: ["AbortError"], requests: 1, known: false, failed: [] });
  });

  test.each([
    ["queued before an arm and dropped while the doubt is armed", async (life: PageLife) => {
      life.start();
      await settle();
      life.arm();
      fake.evictQueued("A")();
    }],
    ["queued before an arm and dropped after a check ended the doubt", async (life: PageLife) => {
      life.start();
      await settle();
      life.arm();
      const drop = fake.evictQueued("A");
      life.check();
      await settle();
      drop();
    }],
    ["asked while the doubt is armed and dropped in it", async (life: PageLife) => {
      life.arm();
      life.start();
      await settle();
      fake.evictQueued("A")();
    }],
  ])("the page's own request %s is no failure: a check runs, its end asks for the lock again, and that grant records the client id", async (_when, dropIt) => {
    // A stale window still holds the page's lock name, so the page's request waits.
    fake.client("W").request(PAGE, () => new Promise<void>(() => {})).catch(() => {});
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    await dropIt(life);
    await settle();
    // The drop started a check, which has nothing to probe while the page holds no lock: its end asked for the lock again, and that request waits behind the stale window.
    const dropped = { asked: a.asksFor(PAGE), probed: a.requestsFor(PAGE) - a.asksFor(PAGE), waiting: fake.waiting(PAGE), ended: seen.ended, failed: [...seen.failed], clientId: life.clientId };

    fake.kill("W");
    await settle();

    expect({ dropped, ended: seen.ended, clientId: life.clientId, holder: fake.holder(PAGE), failed: seen.failed }).toEqual({
      dropped: { asked: 2, probed: 0, waiting: 1, ended: 1, failed: [], clientId: null },
      ended: 1,
      clientId: "A",
      holder: "A",
      failed: [],
    });
  });
});

// The end of a check wakes the page's locks before its hooks run, so a
// request a hook sends is one sent after the wake.
describe("the wake at the end of a check", () => {
  test("through PageLife: a request a hook sends once the check has ended the doubt goes out after the wake, so a refusal with an abort before its grant is a failure", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const hooked: { take?: Tracked<Hold | null> } = {};
    const life = new PageLife(a.locks, pageA, SESSION, {
      lost: () => {},
      doubtEnded: () => {
        hooked.take = track(pageA.take("Y", tab1));
      },
      failed: () => {},
    });
    life.start();
    await settle();
    await pageB.take("Y", tabB);

    life.arm();
    life.check();
    await settle();
    fake.evictQueued("A")();
    await settle();

    expect({
      value: hooked.take?.value,
      settled: hooked.take?.settled,
      causes: failures.map((failure) => (failure.cause as DOMException).name),
      requests: a.requestsFor("Y"),
      known: pageA.known("Y"),
    }).toEqual({ value: null, settled: true, causes: ["AbortError"], requests: 1, known: false });
  });
});

describe("PageLocks probes", () => {
  test("a free name reads free, its grant is given up at once, and the page keeps no record of it", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);

    const answer = await pageA.probe("X");
    await settle();

    expect({ answer, holder: fake.holder("X"), known: pageA.known("X"), requests: a.requests, asks: a.asks, failures }).toEqual({
      answer: "free", holder: null, known: false, requests: ["X"], asks: [], failures: [],
    });
  });

  test("a name another window holds or waits on reads taken, and so does one this page holds or waits on, whose hold stays", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    await pageB.take("X", tabB);
    await pageA.take("Y", tab1);
    const waiting = track(pageA.take("X", tab2));
    await settle();

    const answers = { x: await pageA.probe("X"), y: await pageA.probe("Y"), xFromB: await pageB.probe("X") };
    await settle();

    expect({ answers, owners: [pageA.owner("Y"), pageB.owner("X")], holders: [fake.holder("X"), fake.holder("Y")], waiting: waiting.settled, failures }).toEqual({
      answers: { x: "taken", y: "taken", xFromB: "taken" },
      owners: [tab1, tabB],
      holders: ["B", "A"],
      waiting: false,
      failures: [],
    });
  });

  test("probes of one name asked for while one is out share its one request, and a probe after its answer asks again", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);

    const together = await Promise.all([pageA.probe("X"), pageA.probe("X")]);
    const sent = a.requestsFor("X");
    const later = await pageA.probe("X");

    expect({ together, sent, later, requests: a.requestsFor("X") }).toEqual({ together: ["free", "free"], sent: 1, later: "free", requests: 2 });
  });

  test("a manager that throws, answers without a promise or rejects the request rejects the probe, and the page's failure hook hears nothing", async () => {
    const boom = new Error("manager broke");
    const throwing = track(new PageLocks(stub(() => {
      throw boom;
    }), onFailure).probe("X"));
    const bare = track(new PageLocks(stub(() => undefined), onFailure).probe("X"));
    const refused = track(new PageLocks(stub(() => Promise.reject(boom)), onFailure).probe("X"));
    await settle();

    expect({
      throwing: { rejected: throwing.rejected, error: throwing.error },
      bare: { rejected: bare.rejected, type: bare.error instanceof TypeError },
      refused: { rejected: refused.rejected, error: refused.error },
      failures,
    }).toEqual({
      throwing: { rejected: true, error: boom },
      bare: { rejected: true, type: true },
      refused: { rejected: true, error: boom },
      failures: [],
    });
  });
});

// WebKit answers a page back from its back/forward cache with empty held and pending lists while the page still holds its locks, and still refuses another `ifAvailable` request for them. `hideFromQuery` answers the same.
describe("PageLife when the snapshot hides the page's locks", () => {
  test("after a persisted pagehide and pageshow every name the page holds and its own lock read held, and an ordinary check after it changes nothing", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);
    await pageA.take("Y", tab2);

    life.arm();
    fake.hideFromQuery("A");
    life.check();
    await settle();
    const woken = {
      lost: [...seen.lost],
      ended: seen.ended,
      armed: life.doubtArmed,
      owners: [pageA.owner("X"), pageA.owner("Y")],
      holders: [fake.holder("X"), fake.holder("Y"), fake.holder(PAGE)],
      pageAsks: a.asksFor(PAGE),
    };
    life.check();
    await settle();

    expect({ woken, lost: seen.lost, owners: [pageA.owner("X"), pageA.owner("Y")], pageAsks: a.asksFor(PAGE), failed: seen.failed, failures }).toEqual({
      woken: { lost: [], ended: 1, armed: false, owners: [tab1, tab2], holders: ["A", "A", "A"], pageAsks: 1 },
      lost: [],
      owners: [tab1, tab2],
      pageAsks: 1,
      failed: [],
      failures: [],
    });
  });

  test("a name the browser let go while the page slept reads lost by its granted probe, and once the page's own lock reads free so does every name held across the arm", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);
    await pageA.take("Y", tab2);
    await pageA.take("Z", tab1);

    // With the page's own lock kept, only the name let go reads lost.
    life.arm();
    fake.hideFromQuery("A");
    fake.release("X");
    life.check();
    await settle();
    const kept = { lost: [...seen.lost], owners: [pageA.owner("X"), pageA.owner("Y"), pageA.owner("Z")] };

    // With it let go, every name held across the arm reads lost, though the browser still holds Y for the page when the probe asks.
    life.arm();
    fake.release(PAGE);
    fake.release("Z");
    life.check();
    await settle();

    expect({ kept, lost: seen.lost, owners: [pageA.owner("Y"), pageA.owner("Z")], holders: [fake.holder("Y"), fake.holder("Z"), fake.holder(PAGE)], pageAsks: a.asksFor(PAGE), ended: seen.ended }).toEqual({
      kept: { lost: [["X"]], owners: [null, tab2, tab1] },
      lost: [["X"], ["Y", "Z"]],
      owners: [null, null],
      holders: [null, null, "A"],
      pageAsks: 2,
      ended: 2,
    });
  });

  test("a lock the browser takes back reads lost, and so does one another window steals", async () => {
    const a = new Win("A");
    const revoked: string[] = [];
    const pageA = new PageLocks(a.locks, onFailure, (name) => revoked.push(name));
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);
    await pageA.take("Y", tab2);

    life.arm();
    fake.hideFromQuery("A");
    fake.client("B").request("X", { steal: true }, () => new Promise<void>(() => {})).catch(() => {});
    await settle();
    const stolen = { revoked: [...revoked], owner: pageA.owner("X"), holder: fake.holder("X") };
    fake.evict("A");
    await settle();
    life.check();
    await settle();

    expect({ stolen, revoked, owner: pageA.owner("Y"), holder: fake.holder("Y"), page: fake.holder(PAGE), ended: seen.ended, failed: seen.failed, failures }).toEqual({
      stolen: { revoked: ["X"], owner: null, holder: "B" },
      revoked: ["X", "Y"],
      owner: null,
      holder: null,
      page: "A",
      ended: 1,
      failed: [],
      failures: [],
    });
  });

  test("a probe answer for a grant the page has since given up says nothing about the name's new grant", async () => {
    const a = new Win("A");
    // The probe of the page's own lock waits until the test lets it through, so the check's answers come in while the page acts.
    let letPageProbe: (() => void) | null = null;
    const locks: LockManagerLike = {
      request: ((name: string, options: LockOptions, callback: LockGrantedCallback<unknown>) => {
        if (name !== PAGE || !options.ifAvailable) return a.locks.request(name, options, callback);
        return new Promise<void>((resolve) => (letPageProbe = resolve)).then(() => a.locks.request(name, options, callback));
      }) as LockManager["request"],
      query: a.locks.query,
    };
    const pageA = new PageLocks(locks, onFailure);
    const { life, seen } = pageLife(locks, pageA);
    life.start();
    await settle();
    const first = (await pageA.take("X", tab1))!;

    // The browser let X go while the page slept, so the check's probe of X is granted. Before the check decides, the page gives that grant up and takes X afresh.
    life.arm();
    fake.release("X");
    life.check();
    await settle();
    const probed = { x: a.requestsFor("X") - a.asksFor("X"), waiting: letPageProbe !== null, ended: seen.ended };
    first.release();
    const again = track(pageA.take("X", tab2));
    await settle();
    letPageProbe!();
    await settle();

    expect({ probed, again: Boolean(again.value), lost: seen.lost, owner: pageA.owner("X"), holder: fake.holder("X"), ended: seen.ended }).toEqual({
      probed: { x: 1, waiting: true, ended: 0 }, again: true, lost: [], owner: tab2, holder: "A", ended: 1,
    });
  });

  test("a probe the manager refuses fails the check, unless an arm came while it was out", async () => {
    const boom = new Error("manager broke");
    const a = new Win("A");
    const refuse: Array<(reason: unknown) => void> = [];
    let hold = false;
    const locks: LockManagerLike = {
      request: ((name: string, options: LockOptions, callback: LockGrantedCallback<unknown>) =>
        hold && options.ifAvailable
          ? new Promise((_resolve, reject) => refuse.push(reject))
          : a.locks.request(name, options, callback)) as LockManager["request"],
      query: a.locks.query,
    };
    const pageA = new PageLocks(locks, onFailure);
    const { life, seen } = pageLife(locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);

    // An arm while the probes are out voids them: the check after it decides.
    hold = true;
    life.arm();
    life.check();
    await settle();
    life.arm();
    hold = false;
    for (const reject of refuse.splice(0)) reject(boom);
    await settle();
    const rearmed = { failed: seen.failed.length, ended: seen.ended, lost: [...seen.lost], owner: pageA.owner("X"), armed: life.doubtArmed };

    // With no arm since the check began, a refused probe is a failure.
    hold = true;
    life.arm();
    life.check();
    await settle();
    for (const reject of refuse.splice(0)) reject(boom);
    await settle();

    expect({
      rearmed,
      failed: seen.failed.map((failure) => failure.cause),
      lost: seen.lost,
      ended: seen.ended,
      armed: life.doubtArmed,
      owner: pageA.owner("X"),
    }).toEqual({
      rearmed: { failed: 0, ended: 1, lost: [], owner: tab1, armed: false },
      failed: [boom],
      lost: [],
      ended: 1,
      armed: false,
      owner: tab1,
    });
  });
});

/// A window whose granted requests settle as the browser settles them, except that the rejection a browser gives a grant it takes back waits until the test delivers it: a page then hears that the browser took a lock back only after it may have read the lock lost.
function lateWord(win: Win): { locks: LockManagerLike; takeBack(name: string): void } {
  const held = new Map<string, Array<(reason: unknown) => void>>();
  const request = (name: string, ...rest: unknown[]): Promise<unknown> => {
    const sent = (win.locks.request as unknown as (...args: unknown[]) => Promise<unknown>)(name, ...rest);
    if (isIfAvailable(rest[0])) return sent;
    return new Promise((resolve, reject) => {
      sent.then(resolve, reject);
      held.set(name, [...(held.get(name) ?? []), reject]);
    });
  };
  return {
    locks: { request: request as unknown as LockManager["request"], query: win.locks.query },
    /// Rejects the oldest request of `name` not yet rejected with the `AbortError` of a lock taken back.
    takeBack: (name) => held.get(name)?.shift()?.(goingAway()),
  };
}

// The order in which a browser's answers reach the page around a wake check: a snapshot taken before a grant, the page's own lock read first, a grant that arrives while the check's probes are out, and the browser's word for a lock it took back that comes before or after the check.
describe("PageLife deciding the page's own lock first", () => {
  test("an ordinary check reads nothing lost from a snapshot that lists a name the page holds by a fresh grant under its former holder", async () => {
    const a = new Win("A");
    const pageA = new PageLocks(a.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    // Window B holds X and this page waits for it.
    fake.client("B").request("X", () => new Promise<void>(() => {})).catch(() => {});
    await settle();
    const x = track(pageA.take("X", tab1));
    await settle();
    const stale = await a.snapshot();
    // B closes and the page's queued take of X is granted; the snapshot a check would read was taken before that grant.
    fake.kill("B");
    await settle();
    a.queryAnswer = async () => stale;
    life.check();
    await settle();

    expect({ staleListsB: stale.held?.some((h) => h.name === "X" && h.clientId === "B"), granted: Boolean(x.value), lost: seen.lost, owner: pageA.owner("X"), holder: fake.holder("X"), failed: seen.failed, failures }).toEqual({
      staleListsB: true, granted: true, lost: [], owner: tab1, holder: "A", failed: [], failures: [],
    });
  });

  test("once the page's own lock reads free, a name granted while the check's probes were out is a fresh grant and reads held, though a snapshot taken before it lists its former holder", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageA.take("Y", tab2);
    const bX = (await pageB.take("X", tabB))!;
    const x = track(pageA.take("X", tab1));
    await settle();

    // The browser lets every lock of the sleeping page go; its queued request for X stays queued.
    life.arm();
    fake.releaseAll("A");
    a.parking = true;
    life.check();
    await settle();
    const parked = a.parked;
    // B lets X go and the page's queued take is granted before the check's answers come in.
    bX.release();
    await settle();
    const granted = { value: Boolean(x.value), owner: pageA.owner("X") };
    a.answer();
    await settle();

    expect({ parked, granted, lost: seen.lost, owners: [pageA.owner("X"), pageA.owner("Y")], holders: [fake.holder("X"), fake.holder("Y"), fake.holder(PAGE)], ended: seen.ended, failed: seen.failed, failures }).toEqual({
      parked: ["Y", PAGE],
      granted: { value: true, owner: tab1 },
      lost: [["Y"]],
      owners: [tab1, null],
      holders: ["A", null, "A"],
      ended: 1,
      failed: [],
      failures: [],
    });
  });

  test("the browser's late word that it took back grants a check already read lost reports nothing more and leaves the page's new grant of its own lock alone", async () => {
    const a = new Win("A");
    const late = lateWord(a);
    const revoked: string[] = [];
    const pageA = new PageLocks(late.locks, onFailure, (name) => revoked.push(name));
    const { life, seen } = pageLife(late.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);

    // The browser lets every lock of the sleeping page go and another window takes X; its word to the page comes after the check.
    life.arm();
    fake.hideFromQuery("A");
    fake.releaseAll("A");
    fake.client("B").request("X", () => new Promise<void>(() => {})).catch(() => {});
    await settle();
    life.check();
    await settle();
    const read = { lost: [...seen.lost], owner: pageA.owner("X"), page: fake.holder(PAGE), pageAsks: a.asksFor(PAGE) };
    late.takeBack(PAGE);
    late.takeBack("X");
    await settle();

    expect({ read, revoked, lost: seen.lost, holders: [fake.holder("X"), fake.holder(PAGE)], pageAsks: a.asksFor(PAGE), ended: seen.ended, failed: seen.failed, failures }).toEqual({
      read: { lost: [["X"]], owner: null, page: "A", pageAsks: 2 },
      revoked: [],
      lost: [["X"]],
      holders: ["B", "A"],
      pageAsks: 2,
      ended: 1,
      failed: [],
      failures: [],
    });
  });

  test("the browser's word that it took the page's own lock back, before its word for the other names, makes every name held across the arm read lost, though another window's hold refuses its probe", async () => {
    const a = new Win("A");
    const late = lateWord(a);
    const revoked: string[] = [];
    const pageA = new PageLocks(late.locks, onFailure, (name) => revoked.push(name));
    const { life, seen } = pageLife(late.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);

    life.arm();
    fake.hideFromQuery("A");
    fake.releaseAll("A");
    fake.client("B").request("X", () => new Promise<void>(() => {})).catch(() => {});
    await settle();
    // The word for the page's own lock starts a check; the word for X comes after it.
    late.takeBack(PAGE);
    await settle();
    const read = { lost: [...seen.lost], ended: seen.ended, owner: pageA.owner("X"), page: fake.holder(PAGE) };
    late.takeBack("X");
    await settle();

    expect({ read, revoked, lost: seen.lost, holder: fake.holder("X"), failed: seen.failed, failures }).toEqual({
      read: { lost: [["X"]], ended: 1, owner: null, page: "A" },
      revoked: [],
      lost: [["X"]],
      holder: "B",
      failed: [],
      failures: [],
    });
  });

  test("the page's own lock taken back while the check's probes are out proves nothing kept, though its probe was refused before", async () => {
    const a = new Win("A");
    const b = new Win("B");
    const late = lateWord(a);
    const pageA = new PageLocks(late.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(late.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);

    life.arm();
    fake.hideFromQuery("A");
    a.parking = true;
    life.check();
    await settle();
    // The browser still holds the page's own lock when its probe asks.
    a.answer({ only: [PAGE] });
    await settle();
    // It then takes that lock back and lets X go to another window before X's probe is answered.
    late.takeBack(PAGE);
    await settle();
    fake.release("X");
    await pageB.take("X", tabB);
    a.parking = false;
    a.answer();
    await settle();

    expect({ lost: seen.lost, owner: pageA.owner("X"), holders: [fake.holder("X"), fake.holder(PAGE)], ended: seen.ended, failed: seen.failed, failures }).toEqual({
      lost: [["X"]], owner: null, holders: ["B", "A"], ended: 1, failed: [], failures: [],
    });
  });

  test("the page's own lock granted after an arm proves nothing kept for a name held across that arm, even when a later arm finds it held", async () => {
    // A stale window holds the page's lock name, so the page's request waits.
    fake.client("W").request(PAGE, () => new Promise<void>(() => {})).catch(() => {});
    const a = new Win("A");
    const b = new Win("B");
    const pageA = new PageLocks(a.locks, onFailure);
    const pageB = new PageLocks(b.locks, onFailure);
    const { life, seen } = pageLife(a.locks, pageA);
    life.start();
    await settle();
    await pageA.take("X", tab1);

    life.arm();
    fake.kill("W");
    await settle();
    const granted = { clientId: life.clientId, page: fake.holder(PAGE) };
    life.arm();
    fake.hideFromQuery("A");
    fake.release("X");
    await pageB.take("X", tabB);
    life.check();
    await settle();

    expect({ granted, lost: seen.lost, owner: pageA.owner("X"), holders: [fake.holder("X"), fake.holder(PAGE)], ended: seen.ended, failed: seen.failed }).toEqual({
      granted: { clientId: "A", page: "A" },
      lost: [["X"]],
      owner: null,
      holders: ["B", "A"],
      ended: 1,
      failed: [],
    });
  });
});

describe("probeWriter", () => {
  const WRITER = "w-load";

  /// An older window that holds its load lock for its life.
  async function writer(): Promise<void> {
    fake.client("W").request(loadLockName(WRITER), () => new Promise<void>(() => {})).catch(() => {});
    await settle();
  }

  test("a format-1 writer whose lock the reader's snapshot hides, as after the back/forward cache, reads alive while it holds the lock and gone once it closes", async () => {
    await writer();
    const r = new Win("R");
    fake.hideFromQuery("R");

    const alive = await probeWriter(r.locks, WRITER, new AbortController().signal);
    await settle();
    const held = fake.holder(loadLockName(WRITER));
    fake.kill("W");
    await settle();
    const gone = await probeWriter(r.locks, WRITER, new AbortController().signal);
    await settle();

    expect({ alive, held, gone, holder: fake.holder(loadLockName(WRITER)), asks: r.asks }).toEqual({
      alive: "alive", held: "W", gone: "gone", holder: null, asks: [],
    });
  });

  test("a writer the snapshot lists reads alive with no request sent", async () => {
    await writer();
    const r = new Win("R");

    const alive = await probeWriter(r.locks, WRITER, new AbortController().signal);

    expect({ alive, requests: r.requests }).toEqual({ alive: "alive", requests: [] });
  });

  test("a read aborted while its probe is out rejects with the signal's reason", async () => {
    const r = new Win("R");
    const controller = new AbortController();
    const reason = new Error("decision superseded");
    const locks: LockManagerLike = {
      request: ((...args: Parameters<LockManager["request"]>) => {
        controller.abort(reason);
        return (r.locks.request as (...a: unknown[]) => Promise<unknown>)(...args);
      }) as LockManager["request"],
      query: r.locks.query,
    };

    const read = track(probeWriter(locks, WRITER, controller.signal));
    await settle();

    expect({ rejected: read.rejected, error: read.error, requests: r.requestsFor(loadLockName(WRITER)) }).toEqual({ rejected: true, error: reason, requests: 1 });
  });
});
