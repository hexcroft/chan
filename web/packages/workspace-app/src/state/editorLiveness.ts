/// Web Locks for the editor's recovery copies, read across windows of one
/// origin.
///
/// An earlier release's page load held one exclusive lock named after its
/// SESSION_ID (`chan:editor-load:<sid>`) for its life; `probeWriter` and
/// `writerGone` read whether such a writer of a format-1 entry is still
/// open. This release's pages share their locks through `PageLocks` (one
/// browser request per name, owners waiting in the page) and check them at
/// each wake through `PageLife`. No clock, heartbeat or timestamp is part of
/// any signal here.
///
/// The lock manager is a parameter so tests can drive several simulated
/// windows over one fake; production passes `navigator.locks`, which exists
/// only in a secure context (https, or http on a loopback host) of a browser
/// that ships the API. Where it is missing, liveness is unknown.

/// The part of the Web Locks API this module uses: `request` to hold, to wait on and to probe a name, `query` to read who holds which.
export type LockManagerLike = Pick<LockManager, "request" | "query">;

/// Probes still waiting for their answer, per manager and name. A probe asked for while one is out shares its answer, so the page never reads its own probe's momentary grant as another holder.
const probesOut = new WeakMap<LockManagerLike, Map<string, Promise<"free" | "taken">>>();

/// Whether `name` is free now, read by one `ifAvailable` request sent with no `signal` (the Web Locks API refuses the pair) whose grant is given up at once. It answers "free" when the browser grants it and "taken" when the browser refuses it, since a request holds or waits on the name, the page's own included. It rejects with the manager's error when the manager throws, answers without a promise, or rejects the request before answering it.
///
/// A `query()` snapshot cannot stand in for this: WebKit answers empty lists to a page back from its back/forward cache while that page still holds its locks, and refuses another `ifAvailable` request for them.
///
/// A probe that finds the name free holds it until its grant is given up, a moment later: another window's `ifAvailable` request for the name in that moment is refused though no one keeps it, so a claim made then passes over a free name.
function probeLock(locks: LockManagerLike, name: string): Promise<"free" | "taken"> {
  const out = probesOut.get(locks) ?? new Map<string, Promise<"free" | "taken">>();
  probesOut.set(locks, out);
  const shared = out.get(name);
  if (shared) return shared;
  const probe = new Promise<"free" | "taken">((resolve, reject) => {
    const answer = locks.request(name, { ifAvailable: true }, (lock: Lock | null) => {
      resolve(lock === null ? "taken" : "free");
      return undefined;
    }) as unknown as Promise<unknown>;
    // A manager that throws, or answers with no promise to read, throws here and rejects the probe with that error. A rejection after the answer, such as WebKit taking the momentary grant back, changes nothing.
    answer.then(undefined, reject);
  });
  out.set(name, probe);
  const done = (): void => {
    if (out.get(name) === probe) out.delete(name);
  };
  probe.then(done, done);
  return probe;
}

/// The page's own lock manager, or null where the page has none.
export function browserLockManager(): LockManagerLike | null {
  try {
    const locks = (globalThis as { navigator?: { locks?: LockManagerLike } }).navigator?.locks;
    return locks && typeof locks.request === "function" ? locks : null;
  } catch {
    return null;
  }
}

/// The lock an earlier release's page load held for its life.
export function loadLockName(sessionId: string): string {
  return `chan:editor-load:${sessionId}`;
}

/// Whether the writer load `sessionId` still holds its lock: "alive" when the manager's snapshot lists its name held, or else when a probe of the name is refused; "gone" only when that probe is granted. A snapshot that leaves the name out proves nothing, since WebKit lists nothing to a page back from its back/forward cache. A probe refused because another window's probe held the name for that moment reads "alive", and `writerGone` on the name then resolves at once. An aborted read rejects with the signal's reason.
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
  if (snapshot.held.some((lock) => lock.name === name)) return "alive";
  const answer = await probeLock(locks, name);
  signal.throwIfAborted();
  return answer === "free" ? "gone" : "alive";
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
  /// The browser dropped the page's request while the page slept and owners
  /// still wait: it is asked for again at the wake.
  parked: boolean;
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
/// request for a reason other than the page's own abort, the browser taking
/// back a lock it had granted, or the browser dropping a request while the
/// page slept).
export class LockManagerFailure extends Error {
  constructor(readonly cause: unknown) {
    super("lock manager failed");
  }
}

/// Whether a rejection is an abort. On a request the page was already
/// granted, it is the browser taking the lock back (WebKit does so for a page
/// entering the back/forward cache), and the manager still works.
function isAbortError(error: unknown): boolean {
  return typeof error === "object" && error !== null && (error as { name?: unknown }).name === "AbortError";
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
///
/// A granted request that later rejects with an `AbortError` is the browser
/// taking that hold back: the page forgets it as `forget` does and reports
/// the name to `onRevoked`, never to `onFailure`.
///
/// A request that rejects with an `AbortError` before its grant, while the
/// page sleeps or after a sleep that began once it was sent, is one the
/// browser dropped from its queue for a page it put to sleep (WebKit does so
/// for a page entering the back/forward cache): it says nothing about the
/// manager. Its owners keep waiting, and the page asks for the name again at
/// `wake`, or at once when the rejection comes after it; a dropped
/// `ifAvailable` take answers null. Any other rejection before a grant is a
/// failure.
export class PageLocks {
  readonly #locks: LockManagerLike;
  readonly #names = new Map<string, NameState>();
  readonly #onFailure: (failure: LockManagerFailure) => void;
  readonly #onRevoked: ((name: string) => void) | undefined;
  /// Bumped at each `wake` that ends a sleep: a request sent before the page
  /// last woke reads a different epoch, and one dropped while the page still
  /// sleeps reads `#asleep`.
  #epoch = 0;
  #asleep = false;

  constructor(
    locks: LockManagerLike,
    onFailure: (failure: LockManagerFailure) => void,
    onRevoked?: (name: string) => void,
  ) {
    this.#locks = locks;
    this.#onFailure = onFailure;
    this.#onRevoked = onRevoked;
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

  /// Whether `name` is free now, read by one `ifAvailable` request outside the page's bookkeeping: the page neither records it nor hands its grant to an owner, and gives the grant up at once. A name the page holds or asks for reads "taken". A manager that throws, answers without a promise or rejects the request rejects the probe, and `onFailure` hears nothing of it: the caller decides what that means.
  probe(name: string): Promise<"free" | "taken"> {
    return probeLock(this.#locks, name);
  }

  /// The page may be put to sleep: a request the browser drops from now
  /// until `wake` waits in the page instead of being asked for again.
  sleep(): void {
    this.#asleep = true;
  }

  /// The page's wake check has ended: every name whose request the browser
  /// dropped while the page slept is asked for again, or forgotten when no
  /// owner waits on it. A wake with no sleep before it changes nothing, so
  /// an ordinary check is no sleep for a request sent before it.
  wake(): void {
    if (!this.#asleep) return;
    this.#epoch += 1;
    this.#asleep = false;
    for (const [name, state] of [...this.#names]) {
      if (!state.parked) continue;
      state.parked = false;
      if (state.waiters.length > 0) this.#requestBlocking(name, state);
      else this.#names.delete(name);
    }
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
        state = { holder: null, grant: null, waiters: [], releaseBrowser: null, request: null, parked: false };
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
    const state: NameState = { holder: null, grant: null, waiters: [], releaseBrowser: null, request: null, parked: false };
    this.#names.set(name, state);
    return new Promise<Hold | null>((resolve) => {
      let answered = false;
      const answer = (hold: Hold | null): void => {
        if (answered) return;
        answered = true;
        resolve(hold);
      };
      this.#ask(name, state, { ifAvailable: true }, (lock, grant) => {
        if (this.#names.get(name) !== state) return undefined;
        if (lock === null || signal?.aborted) {
          answer(null);
          // Owners that queued behind this take in the page still want it.
          if (lock !== null && state.waiters.length > 0) return this.#grantWaiter(name, state, grant);
          if (state.waiters.length > 0) this.#requestBlocking(name, state);
          else this.#names.delete(name);
          return undefined;
        }
        return this.#grant(name, state, owner, answer, grant);
      }, (error) => {
        answer(null);
        this.#fail(name, state, error);
      }, () => {
        // An `ifAvailable` take may always answer null; owners that queued
        // behind it in the page still want the name.
        answer(null);
        if (this.#names.get(name) === state && state.holder === null) this.#askAgain(name, state);
      });
    });
  }

  #requestBlocking(name: string, state: NameState): void {
    const request = new AbortController();
    state.request = request;
    this.#ask(name, state, { signal: request.signal }, (_lock, grant) => {
      if (this.#names.get(name) !== state || state.request !== request) return undefined;
      state.request = null;
      if (state.waiters.length === 0) {
        this.#names.delete(name);
        return undefined;
      }
      return this.#grantWaiter(name, state, grant);
    }, (error) => {
      if (request.signal.aborted) return;
      this.#fail(name, state, error);
    }, () => {
      if (request.signal.aborted || this.#names.get(name) !== state || state.request !== request) return;
      state.request = null;
      this.#askAgain(name, state);
    });
  }

  /// The browser dropped the page's request for `name` while the page slept.
  /// Owners still waiting get a new request at the wake, or at once when the
  /// page is awake again; with none the name is forgotten.
  #askAgain(name: string, state: NameState): void {
    if (state.waiters.length === 0) this.#names.delete(name);
    else if (this.#asleep) state.parked = true;
    else this.#requestBlocking(name, state);
  }

  /// Hands a browser grant to the first waiting owner and returns the
  /// promise that keeps the browser's lock until the page gives it up.
  #grantWaiter(name: string, state: NameState, grant: object): Promise<void> {
    const waiter = state.waiters.shift()!;
    if (waiter.onAbort) waiter.signal?.removeEventListener("abort", waiter.onAbort);
    return this.#grant(name, state, waiter.owner, waiter.resolve, grant);
  }

  #grant(name: string, state: NameState, owner: object, deliver: (hold: Hold) => void, grant: object): Promise<void> {
    const hold = new PageHold(name, (h) => this.#release(name, h));
    state.holder = { owner, hold };
    state.grant = grant;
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
      // The page's request is withdrawn only once no owner waits on it, and
      // a name parked until the wake is forgotten then. An `ifAvailable` ask
      // still out has neither, and its answer settles the name.
      if (state.waiters.length === 0 && state.holder === null && (state.request || state.parked)) {
        state.request?.abort();
        state.request = null;
        this.#names.delete(name);
      }
    }
    waiter.reject(reason);
  }

  /// Sends one browser request for `state`. `callback` gets the token this
  /// request's grant is known by. An `AbortError` after the grant ends that
  /// grant's hold; one before it, while the page sleeps or after a sleep
  /// that began once the request was sent, goes to `onEvicted`; `onError`
  /// gets every other rejection.
  #ask(
    name: string,
    state: NameState,
    options: LockOptions,
    callback: (lock: Lock | null, grant: object) => Promise<void> | undefined,
    onError: (error: unknown) => void,
    onEvicted: () => void,
  ): void {
    const grant = {};
    const epoch = this.#epoch;
    let granted = false;
    let answer: unknown;
    try {
      answer = this.#locks.request(name, options, (lock: Lock | null) => {
        if (lock !== null) granted = true;
        return callback(lock, grant);
      });
    } catch (error) {
      onError(error);
      return;
    }
    if (typeof (answer as Promise<unknown> | undefined)?.then !== "function") {
      onError(new TypeError("lock manager answered without a promise"));
      return;
    }
    (answer as Promise<unknown>).then(undefined, (error: unknown) => {
      if (granted && isAbortError(error)) this.#revoked(name, state, grant);
      else if (isAbortError(error) && (this.#epoch !== epoch || this.#asleep)) onEvicted();
      else onError(error);
    });
  }

  /// The browser took back the grant `grant`. Only a grant the page still
  /// holds the name by is forgotten and reported: one the page already gave
  /// up or forgot has nothing left to end, and the name may since have been
  /// granted again.
  #revoked(name: string, state: NameState, grant: object): void {
    if (this.#names.get(name) !== state || state.grant !== grant) return;
    this.forget(name);
    this.#onRevoked?.(name);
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
  /// The manager failed a check's probe or the page's own request: it threw, answered without a promise, or rejected it for another reason than a lock taken back or a request dropped while the page slept.
  failed(failure: LockManagerFailure): void;
}

/// The answer a check's probe got for a name, and the grant the page held that name by when the probe went out.
interface Probe {
  grant: object | null;
  answer: "free" | "taken";
}

/// Whether the page still holds what it held before it slept.
///
/// The page holds `chan:page:<SESSION_ID>` for its life, a name no other page asks for, and records, at its first grant, the client id the manager lists for that entry. An arm (`pagehide` persisted, `freeze`) bumps `lifeGen`, which voids every continuation that started before it, and marks every name held then as in doubt, by the grant it is held by then, and the page's own lock by its grant. A check probes, all at once, every name the page holds and its own lock, and answers only if no arm came while it waited.
///
/// The page's own lock is decided first. A browser that lets a sleeping page's locks go lets them go together, so the page's own lock read free (its probe granted) means every lock the page held when the check's probes went out may be gone: each name its probe went out for, under the grant the page still holds it by, reads lost whatever its own probe answered, since another window may hold it now and its probe is then refused as it would be for the page's own hold. A name still held by its grant from an arm reads lost too unless the page proves its own lock kept across the arms: held by one grant at every arm since the last check and still, and refused to the check's probe under that grant. With no client id recorded such a name reads lost as well, since the page has no identity for its own lock. Otherwise a name reads lost only when its own probe is granted: a refused probe is the browser keeping the name for someone. A name granted after the probes went out, or given up and granted again since, is a fresh grant no answer of this check speaks for.
///
/// No snapshot (`query()`) is read: WebKit answers empty lists to a page back from its back/forward cache while that page still holds its locks, and a snapshot taken before a grant still lists the name's former holder, so a snapshot proves neither a hold nor a loss, and a manager that fails to answer one leaves the check to its probes. The page's own entry is asked for again only at the end of a check, after it read the entry lost or the browser took the lock back, so its own new grant is never read as proof.
///
/// Two limits follow from reading the browser this way. A browser that let one of the page's locks go with no `AbortError` while it kept the page's own, after which another window took that name, leaves it reading held: its probe is refused for the other window's hold as it would be for the page's own. And a check's probe of a name the page lost holds that name for a moment (`probeLock`), so another window's `ifAvailable` claim of it in that moment is refused.
///
/// An arm also puts `PageLocks` to sleep, and the end of a check that
/// answered wakes it, so a request the browser dropped while the page slept
/// is asked for again only once the doubt has ended. The page's own request,
/// dropped before its grant across an arm, is asked for again at the end of
/// a check the same way.
export class PageLife {
  readonly #locks: LockManagerLike;
  readonly #pageLocks: PageLocks;
  readonly #hooks: PageLifeHooks;
  readonly #pageName: string;
  #lifeGen = 0;
  /// Names held at the arms since the last check, each with the grant it was
  /// held by at the latest arm that found it held: a name granted again after
  /// that arm is a fresh grant, never in doubt.
  #doubt: Map<string, object> | null = null;
  #clientId: string | null = null;
  /// The grant the page holds its own lock by, or null while it holds none.
  #pageGrant: object | null = null;
  /// The grant the page held its own lock by at every arm since the last check, or null when an arm found it held by none or by another.
  #pageAtArm: object | null = null;
  #pageAsked = false;
  /// The page's current request for its own lock; a rejection of an older
  /// one says nothing about the current grant.
  #pageRequest: object | null = null;
  /// Settles the page lock's grant callback, so the browser lets it go.
  #releasePage: (() => void) | null = null;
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
  /// before now, put every name held now in doubt, and let the page's locks
  /// sleep until a check answers.
  arm(): void {
    this.#lifeGen += 1;
    this.#pageLocks.sleep();
    this.#pageAtArm = this.#doubt === null || this.#pageAtArm === this.#pageGrant ? this.#pageGrant : null;
    const doubt = this.#doubt ?? new Map<string, object>();
    for (const name of this.#pageLocks.heldNames()) {
      const grant = this.#pageLocks.grantOf(name);
      if (grant) doubt.set(name, grant);
    }
    this.#doubt = doubt;
  }

  /// Whether `name` was held before the latest arm and is not yet rechecked.
  inDoubt(name: string): boolean {
    return this.#doubt?.has(name) ?? false;
  }

  /// Probe the page's locks and settle what the answers say. One check runs at a time; a request during one queues one more.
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

  /// Probes every name the page holds, each with the grant it is held by now, and the page's own lock, all at once.
  async #probe(): Promise<Map<string, Probe>> {
    const asks: Array<Promise<[string, Probe]>> = [];
    for (const name of this.#pageLocks.heldNames()) {
      const grant = this.#pageLocks.grantOf(name);
      asks.push(this.#pageLocks.probe(name).then((answer) => [name, { grant, answer }]));
    }
    const page = this.#pageGrant;
    if (page !== null) {
      const name = this.#pageName;
      asks.push(probeLock(this.#locks, name).then((answer) => [name, { grant: page, answer }]));
    }
    return new Map(await Promise.all(asks));
  }

  async #run(): Promise<void> {
    const gen = this.#lifeGen;
    // A failed probe disarms the doubt without deciding it: the page goes on without its locks, and no later check would end a doubt left armed.
    let probes: Map<string, Probe> | null = null;
    let refusal: unknown = null;
    try {
      probes = await this.#probe();
    } catch (error) {
      refusal = error;
    }
    // Answers, or a refusal, that come after an arm since the check began say nothing about the page now: the check after the arm decides.
    if (gen !== this.#lifeGen) {
      this.#again = true;
      return;
    }
    if (probes === null) {
      this.#doubt = null;
      this.#hooks.failed(new LockManagerFailure(refusal));
      return;
    }
    const clientId = this.#clientId;
    const doubt = this.#doubt;
    // The page's own lock, decided first. Its probe refused proves it kept only while the page still holds it by the grant the probe went out under, the grant it held at the arms: one the browser took back since proves nothing.
    const own = probes.get(this.#pageName);
    const pageFree = own?.answer === "free";
    const pageKept = own?.answer === "taken" && own.grant === this.#pageGrant && (doubt === null || this.#pageAtArm === own.grant);
    const lost: string[] = [];
    for (const name of this.#pageLocks.heldNames()) {
      const grant = this.#pageLocks.grantOf(name);
      const preArm = doubt !== null && doubt.get(name) === grant;
      const probed = probes.get(name);
      const probe = probed?.grant === grant ? probed : undefined;
      if (probe?.answer === "free" || (probe !== undefined && pageFree) || (preArm && (!pageKept || clientId === null))) lost.push(name);
    }
    for (const name of lost) this.#pageLocks.forget(name);
    // The page's own lock read free is gone, and without a client id it is unknown after an arm: either way the page gives its grant up and asks again at the end of the check.
    if (this.#pageGrant !== null && (pageFree || (doubt !== null && clientId === null))) this.#dropPage();
    this.#doubt = null;
    this.#pageAtArm = null;
    this.#pageLocks.wake();
    // A hook that throws is reported and does not stop the others: the
    // doubt has ended and the page's own lock must still be asked for.
    if (lost.length > 0) report(() => this.#hooks.lost(lost));
    if (doubt) report(() => this.#hooks.doubtEnded());
    if (this.#pageGrant === null && !this.#pageAsked) this.#askPage();
  }

  /// Gives the page's own grant up and marks the lock unasked, so the next
  /// ask is granted rather than queued behind the page's own stale hold (a
  /// browser with no client id that kept the lock).
  #dropPage(): void {
    const release = this.#releasePage;
    this.#releasePage = null;
    this.#pageRequest = null;
    this.#pageGrant = null;
    this.#pageAsked = false;
    release?.();
  }

  #askPage(): void {
    this.#pageAsked = true;
    const request = {};
    this.#pageRequest = request;
    const gen = this.#lifeGen;
    let granted = false;
    let answer: unknown;
    const onGrant = async (): Promise<void> => {
      granted = true;
      this.#pageGrant = request;
      const kept = new Promise<void>((resolve) => {
        this.#releasePage = resolve;
      });
      if (this.#clientId === null) {
        try {
          const snapshot = await this.#locks.query();
          this.#clientId = snapshot?.held?.find((lock) => lock.name === this.#pageName)?.clientId ?? null;
        } catch {
          // Without a client id every name held across an arm reads lost.
        }
      }
      return kept;
    };
    // A failure disarms the doubt as a failed check does: the page goes on
    // without its locks, and no check would end a doubt left armed.
    try {
      answer = this.#locks.request(this.#pageName, {}, onGrant);
    } catch (error) {
      this.#doubt = null;
      this.#hooks.failed(new LockManagerFailure(error));
      return;
    }
    if (typeof (answer as Promise<unknown> | undefined)?.then !== "function") {
      this.#doubt = null;
      this.#hooks.failed(new LockManagerFailure(new TypeError("lock manager answered without a promise")));
      return;
    }
    (answer as Promise<unknown>).then(undefined, (error: unknown) => {
      // An abort before the grant, after an arm since the ask or while the
      // doubt is armed, is the browser dropping the queued ask of a page it
      // put to sleep: a check runs and its end asks for the lock again.
      if (!granted && isAbortError(error) && (gen !== this.#lifeGen || this.#doubt !== null)) {
        if (this.#pageRequest !== request) return;
        this.#pageRequest = null;
        this.#pageAsked = false;
        this.check();
        return;
      }
      if (!granted || !isAbortError(error)) {
        this.#doubt = null;
        this.#hooks.failed(new LockManagerFailure(error));
        return;
      }
      // The browser took the page's lock back and its manager still works:
      // a check reads what else went, and its end asks for the lock again.
      if (this.#pageRequest !== request) return;
      this.#dropPage();
      this.check();
    });
  }
}
