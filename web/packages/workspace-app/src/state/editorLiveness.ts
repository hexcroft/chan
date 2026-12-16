/// Whether the page load that wrote an editor recovery entry is still open,
/// read across windows of one origin through the Web Locks API.
///
/// Each page load holds one exclusive lock named after its SESSION_ID for as
/// long as the page lives: the request's callback returns a promise that
/// never settles, so only the browser releases the lock, when the page goes
/// (closed, reloaded, crashed or discarded). Another window learns that the
/// writer is gone by reading the manager's snapshot (no held lock of that
/// name), or by a queued request that the browser grants when the holder
/// goes. No clock, heartbeat or timestamp is part of the signal.
///
/// The lock manager is a parameter so tests can drive several simulated
/// windows over one fake; production passes `navigator.locks`, which exists
/// only in a secure context (https, or http on a loopback host) of a browser
/// that ships the API. Where it is missing, liveness is unknown.

/// The part of the Web Locks API this module uses: `request` to hold a load's
/// lock and to wait on a writer's, `query` to read whether a writer holds its.
export type LockManagerLike = Pick<LockManager, "request" | "query">;

/// The page's own lock manager, or null where the page has none.
export function browserLockManager(): LockManagerLike | null {
  try {
    const locks = (globalThis as { navigator?: { locks?: LockManagerLike } }).navigator?.locks;
    return locks && typeof locks.request === "function" ? locks : null;
  } catch {
    return null;
  }
}

/// The lock a page load holds for its life.
export function loadLockName(sessionId: string): string {
  return `chan:editor-load:${sessionId}`;
}

export interface LoadLock {
  /// The lock was granted and has not been seen lost since.
  readonly held: boolean;
}

/// Request this load's lock and hold it for the page's life. `onGranted`
/// runs each time it is granted. A page restored from the back/forward cache
/// queues a request for it again. A browser that kept the lock leaves that
/// request waiting behind the page's own hold for the page's life; one that
/// released it while the page was cached grants it, after any other window
/// that took the name meanwhile lets go, and `onGranted` runs. An
/// `ifAvailable` request would not do: another window's queued request on
/// the name, granted at that instant, would make the page conclude it still
/// holds a lock it lost. Each
/// restore withdraws the previous restore's request if it still waits, so at
/// most one is pending.
///
/// A manager that throws, or answers with something that is not a promise,
/// leaves the lock unheld: the page's entries then carry no stamp and read
/// as of unknown liveness, and the page still loads.
export function holdLoadLock(
  locks: LockManagerLike | null,
  sessionId: string,
  onGranted: () => void,
  page: EventTarget | null,
): LoadLock {
  const state = { held: false };
  if (!locks) return state;
  const name = loadLockName(sessionId);
  const keep = (): Promise<never> => {
    state.held = true;
    try {
      onGranted();
    } catch (error) {
      console.error("[chan] editor recovery: restamping this page's entries failed", error);
    }
    return new Promise<never>(() => {});
  };
  const ask = (options: LockOptions, onRefused: () => void): void => {
    try {
      const answer: unknown = locks.request(name, options, keep);
      if (typeof (answer as Promise<unknown> | undefined)?.catch === "function") (answer as Promise<unknown>).catch(onRefused);
    } catch {
      onRefused();
    }
  };
  ask({}, () => {
    state.held = false;
  });
  if (page) {
    let pending: AbortController | null = null;
    page.addEventListener("pageshow", (event) => {
      if (!(event as PageTransitionEvent).persisted) return;
      pending?.abort();
      const request = new AbortController();
      pending = request;
      ask({ signal: request.signal }, () => {});
    });
  }
  return state;
}

/// Whether the writer load `sessionId` still holds its lock, read from the
/// manager's snapshot: "alive" when a held lock has its name, "gone" when
/// none has. Reading takes no lock, so a probe never makes the writer's name
/// look held to another window's probe. An aborted probe rejects with the
/// signal's reason.
export async function probeWriter(
  locks: LockManagerLike,
  sessionId: string,
  signal: AbortSignal,
): Promise<"alive" | "gone"> {
  const snapshot = await locks.query();
  signal.throwIfAborted();
  // A snapshot with no held list says nothing about the writer: read it as
  // a refusal, which leaves liveness unknown, never as "gone".
  if (!Array.isArray(snapshot?.held)) throw new TypeError("lock manager snapshot has no held list");
  const name = loadLockName(sessionId);
  return snapshot.held.some((lock) => lock.name === name) ? "alive" : "gone";
}

/// Resolves once the writer load `sessionId` has gone: a request queued on
/// its lock is granted when the browser releases it, and is released at once.
/// Rejects with the signal's reason when aborted first.
export async function writerGone(locks: LockManagerLike, sessionId: string, signal: AbortSignal): Promise<void> {
  await locks.request(loadLockName(sessionId), { signal }, () => undefined);
}

/// One exclusive Web Lock the page holds for one in-page owner.
export interface Hold {
  readonly name: string;
  /// Gives the name up: to the next in-page owner waiting on it, the
  /// browser's lock staying with the page, or else to the browser. A hold
  /// already given up, or forgotten as lost, does nothing.
  release(): void;
}

export interface TakeOptions {
  /// Answer null at once when another page or another in-page owner holds or
  /// requests the name.
  ifAvailable?: boolean;
  /// Withdraw the take. A blocking take still waiting rejects with the
  /// signal's reason; an `ifAvailable` take answers null.
  signal?: AbortSignal;
}

interface Waiter {
  owner: object;
  resolve: (hold: Hold | null) => void;
  reject: (reason: unknown) => void;
  signal?: AbortSignal;
  onAbort?: () => void;
}

interface NameState {
  holder: { owner: object; hold: PageHold } | null;
  /// One token per browser grant; an in-page hand-over keeps it.
  grant: object | null;
  waiters: Waiter[];
  /// Settles the browser grant's callback promise, while the page holds the
  /// browser's lock; the browser then releases it.
  releaseBrowser: (() => void) | null;
  /// Withdraws the page's one blocking request while it waits.
  request: AbortController | null;
}

class PageHold implements Hold {
  #live = true;
  constructor(
    readonly name: string,
    private readonly onRelease: (hold: PageHold) => void,
  ) {}
  get live(): boolean {
    return this.#live;
  }
  end(): void {
    this.#live = false;
  }
  release(): void {
    if (!this.#live) return;
    this.#live = false;
    this.onRelease(this);
  }
}

/// Raised to the page when its lock manager fails in a way that leaves no
/// lock it could prove (it threw, answered without a promise, or rejected a
/// request for a reason other than the page's own abort).
export class LockManagerFailure extends Error {
  constructor(readonly cause: unknown) {
    super("lock manager failed");
  }
}

/// The page's Web Locks, shared by its in-page owners: a tab's lifetime, a
/// claim, a Restore press. The page makes at most one browser request per
/// name, so two owners in one page never queue two requests on one name and
/// never share one hold: a second owner waits in the page, in request order,
/// and takes the name over when the first releases it, the browser's lock
/// staying with the page. An `ifAvailable` take of a name the page holds or
/// requests reads refused, so the page never reads its own hold as another
/// window's.
///
/// `ifAvailable` is never sent with a `signal`: the Web Locks API refuses the
/// pair. Such a take checks its signal before asking and drops a grant that
/// arrives after the abort.
export class PageLocks {
  readonly #locks: LockManagerLike;
  readonly #names = new Map<string, NameState>();
  readonly #onFailure: (failure: LockManagerFailure) => void;

  constructor(locks: LockManagerLike, onFailure: (failure: LockManagerFailure) => void) {
    this.#locks = locks;
    this.#onFailure = onFailure;
  }

  /// The in-page owner of `name`, or null while no owner of this page holds it.
  owner(name: string): object | null {
    return this.#names.get(name)?.holder?.owner ?? null;
  }

  /// Whether the page holds `name` or has asked for it.
  known(name: string): boolean {
    return this.#names.has(name);
  }

  /// The names the page holds now.
  heldNames(): string[] {
    return [...this.#names].filter(([, s]) => s.holder !== null).map(([name]) => name);
  }

  /// The browser grant the page holds `name` by, or null; a new grant of the
  /// same name is a different token.
  grantOf(name: string): object | null {
    const state = this.#names.get(name);
    return state?.holder ? state.grant : null;
  }

  take(name: string, owner: object, options: TakeOptions = {}): Promise<Hold | null> {
    const { ifAvailable = false, signal } = options;
    if (ifAvailable) {
      if (signal?.aborted || this.#names.has(name)) return Promise.resolve(null);
      return this.#takeIfAvailable(name, owner, signal);
    }
    return new Promise<Hold | null>((resolve, reject) => {
      if (signal?.aborted) {
        reject(signal.reason);
        return;
      }
      const waiter: Waiter = { owner, resolve, reject, signal };
      let state = this.#names.get(name);
      const fresh = state === undefined;
      if (!state) {
        state = { holder: null, grant: null, waiters: [], releaseBrowser: null, request: null };
        this.#names.set(name, state);
      }
      state.waiters.push(waiter);
      if (signal) {
        waiter.onAbort = () => this.#leave(name, waiter, signal.reason);
        signal.addEventListener("abort", waiter.onAbort, { once: true });
      }
      if (fresh) this.#requestBlocking(name, state);
    });
  }

  /// The wake check read `name` as no longer this page's: the browser let it
  /// go while the page slept. Its hold ends without being handed to a waiting
  /// owner, since the page has nothing to hand; the stale grant is settled so
  /// a later grant of the same name is never released by it; and owners still
  /// waiting get a new request.
  forget(name: string): void {
    const state = this.#names.get(name);
    if (!state || !state.holder) return;
    state.holder.hold.end();
    state.holder = null;
    state.grant = null;
    const releaseBrowser = state.releaseBrowser;
    state.releaseBrowser = null;
    releaseBrowser?.();
    if (state.waiters.length > 0) this.#requestBlocking(name, state);
    else this.#names.delete(name);
  }

  #takeIfAvailable(name: string, owner: object, signal: AbortSignal | undefined): Promise<Hold | null> {
    const state: NameState = { holder: null, grant: null, waiters: [], releaseBrowser: null, request: null };
    this.#names.set(name, state);
    return new Promise<Hold | null>((resolve) => {
      let answered = false;
      const answer = (hold: Hold | null): void => {
        if (answered) return;
        answered = true;
        resolve(hold);
      };
      this.#ask(name, { ifAvailable: true }, (lock) => {
        if (this.#names.get(name) !== state) return undefined;
        if (lock === null || signal?.aborted) {
          answer(null);
          // Owners that queued behind this take in the page still want it.
          if (lock !== null && state.waiters.length > 0) return this.#grantWaiter(name, state);
          if (state.waiters.length > 0) this.#requestBlocking(name, state);
          else this.#names.delete(name);
          return undefined;
        }
        return this.#grant(name, state, owner, answer);
      }, (error) => {
        answer(null);
        this.#fail(name, state, error);
      });
    });
  }

  #requestBlocking(name: string, state: NameState): void {
    const request = new AbortController();
    state.request = request;
    this.#ask(name, { signal: request.signal }, () => {
      if (this.#names.get(name) !== state || state.request !== request) return undefined;
      state.request = null;
      if (state.waiters.length === 0) {
        this.#names.delete(name);
        return undefined;
      }
      return this.#grantWaiter(name, state);
    }, (error) => {
      if (request.signal.aborted) return;
      this.#fail(name, state, error);
    });
  }

  /// Hands a browser grant to the first waiting owner and returns the
  /// promise that keeps the browser's lock until the page gives it up.
  #grantWaiter(name: string, state: NameState): Promise<void> {
    const waiter = state.waiters.shift()!;
    if (waiter.onAbort) waiter.signal?.removeEventListener("abort", waiter.onAbort);
    return this.#grant(name, state, waiter.owner, waiter.resolve);
  }

  #grant(name: string, state: NameState, owner: object, deliver: (hold: Hold) => void): Promise<void> {
    const hold = new PageHold(name, (h) => this.#release(name, h));
    state.holder = { owner, hold };
    state.grant = {};
    const kept = new Promise<void>((resolve) => {
      state.releaseBrowser = resolve;
    });
    deliver(hold);
    return kept;
  }

  #release(name: string, hold: PageHold): void {
    const state = this.#names.get(name);
    if (!state || state.holder?.hold !== hold) return;
    state.holder = null;
    const next = state.waiters.shift();
    if (next) {
      if (next.onAbort) next.signal?.removeEventListener("abort", next.onAbort);
      const handed = new PageHold(name, (h) => this.#release(name, h));
      state.holder = { owner: next.owner, hold: handed };
      next.resolve(handed);
      return;
    }
    const releaseBrowser = state.releaseBrowser;
    state.releaseBrowser = null;
    this.#names.delete(name);
    releaseBrowser?.();
  }

  #leave(name: string, waiter: Waiter, reason: unknown): void {
    const state = this.#names.get(name);
    if (state) {
      const at = state.waiters.indexOf(waiter);
      if (at >= 0) state.waiters.splice(at, 1);
      // The page's request is withdrawn only once no owner waits on it.
      if (state.waiters.length === 0 && state.holder === null && state.request) {
        state.request.abort();
        state.request = null;
        this.#names.delete(name);
      }
    }
    waiter.reject(reason);
  }

  #ask(
    name: string,
    options: LockOptions,
    callback: (lock: Lock | null) => Promise<void> | undefined,
    onError: (error: unknown) => void,
  ): void {
    let answer: unknown;
    try {
      answer = this.#locks.request(name, options, callback);
    } catch (error) {
      onError(error);
      return;
    }
    if (typeof (answer as Promise<unknown> | undefined)?.then !== "function") {
      onError(new TypeError("lock manager answered without a promise"));
      return;
    }
    (answer as Promise<unknown>).then(undefined, onError);
  }

  #fail(name: string, state: NameState, error: unknown): void {
    if (this.#names.get(name) === state && state.holder === null) {
      this.#names.delete(name);
      for (const waiter of state.waiters.splice(0)) {
        if (waiter.onAbort) waiter.signal?.removeEventListener("abort", waiter.onAbort);
        waiter.resolve(null);
      }
    }
    this.#onFailure(new LockManagerFailure(error));
  }
}

function report(hook: () => void): void {
  try {
    hook();
  } catch (error) {
    console.error("[chan] recovery copies: a wake-check hook failed", error);
  }
}

/// The lock a page holds for its life, so its wake check can find its own
/// entry, and the client id the browser reports for it.
export function pageLockName(sessionId: string): string {
  return `chan:page:${sessionId}`;
}

export interface PageLifeHooks {
  /// Names the check found no longer the page's. `PageLocks` has already
  /// forgotten them.
  lost(names: readonly string[]): void;
  /// The doubt an arm raised has ended: every name held before it reads held
  /// or lost.
  doubtEnded(): void;
  /// The manager refused a query, or answered one with no held list.
  failed(failure: LockManagerFailure): void;
}

/// Whether the page still holds what it held before it slept.
///
/// The page holds `chan:page:<SESSION_ID>` for its life and records, at its
/// first grant, the client id the manager reports for that entry. An arm
/// (`pagehide` persisted, `freeze`) bumps `lifeGen`, which voids every
/// continuation that started before it, and marks every name held then as in
/// doubt. A check reads the manager's snapshot and answers only if no arm came
/// while it waited. After an arm a name reads held only when the snapshot
/// lists it under the recorded client id; with none recorded it reads lost,
/// since ownership after a possible release is unknown. Without an arm a name
/// missing from the snapshot reads lost. The page's own entry is asked for
/// again only after a check found it missing, so its own new grant is never
/// read as proof.
export class PageLife {
  readonly #locks: LockManagerLike;
  readonly #pageLocks: PageLocks;
  readonly #hooks: PageLifeHooks;
  readonly #pageName: string;
  #lifeGen = 0;
  /// Names held at the arms since the last check, each with the grant it was
  /// held by: a name granted again after the arm is a fresh grant, never in
  /// doubt.
  #doubt: Map<string, object> | null = null;
  #clientId: string | null = null;
  #pageHeld = false;
  #pageAsked = false;
  #checking = false;
  #again = false;

  constructor(locks: LockManagerLike, pageLocks: PageLocks, sessionId: string, hooks: PageLifeHooks) {
    this.#locks = locks;
    this.#pageLocks = pageLocks;
    this.#hooks = hooks;
    this.#pageName = pageLockName(sessionId);
  }

  get lifeGen(): number {
    return this.#lifeGen;
  }

  get doubtArmed(): boolean {
    return this.#doubt !== null;
  }

  get clientId(): string | null {
    return this.#clientId;
  }

  /// Ask for the page's own lock; at its grant, record the client id.
  start(): void {
    this.#askPage();
  }

  /// The page may be put to sleep: void every continuation that started
  /// before now and put every name held now in doubt.
  arm(): void {
    this.#lifeGen += 1;
    const doubt = this.#doubt ?? new Map<string, object>();
    for (const name of this.#pageLocks.heldNames()) {
      const grant = this.#pageLocks.grantOf(name);
      if (grant && !doubt.has(name)) doubt.set(name, grant);
    }
    this.#doubt = doubt;
  }

  /// Whether `name` was held before the latest arm and is not yet rechecked.
  inDoubt(name: string): boolean {
    return this.#doubt?.has(name) ?? false;
  }

  /// Read the snapshot and settle what it says. One check runs at a time; a
  /// request during one queues one more.
  check(): void {
    if (this.#checking) {
      this.#again = true;
      return;
    }
    this.#checking = true;
    void this.#run().finally(() => {
      this.#checking = false;
      if (this.#again) {
        this.#again = false;
        this.check();
      }
    });
  }

  async #run(): Promise<void> {
    const gen = this.#lifeGen;
    let snapshot: LockManagerSnapshot;
    try {
      snapshot = await this.#locks.query();
    } catch (error) {
      this.#hooks.failed(new LockManagerFailure(error));
      return;
    }
    if (gen !== this.#lifeGen) {
      this.#again = true;
      return;
    }
    if (!Array.isArray(snapshot?.held)) {
      this.#hooks.failed(new LockManagerFailure(new TypeError("lock manager snapshot has no held list")));
      return;
    }
    const held = snapshot.held;
    const clientId = this.#clientId;
    const mine = (name: string): boolean =>
      clientId !== null
        ? held.some((lock) => lock.name === name && lock.clientId === clientId)
        : held.some((lock) => lock.name === name);
    const doubt = this.#doubt;
    const checked = doubt
      ? [...doubt].filter(([name, grant]) => this.#pageLocks.grantOf(name) === grant).map(([name]) => name)
      : this.#pageLocks.heldNames();
    const lost: string[] = [];
    for (const name of checked) {
      if (this.#pageLocks.owner(name) === null) continue;
      const keeps = doubt && clientId === null ? false : mine(name);
      if (!keeps) lost.push(name);
    }
    for (const name of lost) this.#pageLocks.forget(name);
    if (this.#pageHeld && !(doubt && clientId === null ? false : mine(this.#pageName))) {
      this.#pageHeld = false;
      this.#pageAsked = false;
    }
    this.#doubt = null;
    // A hook that throws is reported and does not stop the others: the
    // doubt has ended and the page's own lock must still be asked for.
    if (lost.length > 0) report(() => this.#hooks.lost(lost));
    if (doubt) report(() => this.#hooks.doubtEnded());
    if (!this.#pageHeld && !this.#pageAsked) this.#askPage();
  }

  #askPage(): void {
    this.#pageAsked = true;
    let answer: unknown;
    const onGrant = async (): Promise<never> => {
      this.#pageHeld = true;
      if (this.#clientId === null) {
        try {
          const snapshot = await this.#locks.query();
          this.#clientId = snapshot?.held?.find((lock) => lock.name === this.#pageName)?.clientId ?? null;
        } catch {
          // Without a client id every name held across an arm reads lost.
        }
      }
      return new Promise<never>(() => {});
    };
    try {
      answer = this.#locks.request(this.#pageName, {}, onGrant);
    } catch (error) {
      this.#hooks.failed(new LockManagerFailure(error));
      return;
    }
    if (typeof (answer as Promise<unknown> | undefined)?.then !== "function") {
      this.#hooks.failed(new LockManagerFailure(new TypeError("lock manager answered without a promise")));
      return;
    }
    (answer as Promise<unknown>).then(undefined, (error: unknown) => this.#hooks.failed(new LockManagerFailure(error)));
  }
}
