// Simulated page loads of one origin for the recovery-copy registry and its
// offers. Each page is its own instance of the tabs module, the registry and
// the offers (its own SESSION_ID, layout, lifetimes, claims and in-page
// locks) over the one jsdom localStorage and one shared fake lock manager,
// loaded after `vi.resetModules()` with `navigator.locks` set to that page's
// view of the manager. A page's lifecycle events go to a window and a
// document of its own, so a `pagehide` reaches one page and not another, as
// a browser fires it. Each page's window has a `sessionStorage` of its own,
// which the next page load of one window is given again, as a reload keeps
// it, and which a duplicate of the window starts with a copy of.
//
// A page's view of the manager is recorded (every request with its options,
// every query) and can be made to fail, so a pin can read which names a page
// asked for and how often.

import { vi } from "vitest";

import type { FakeLockClient, FakeLockManager } from "./fakeLocks";
import { settleLocks } from "./fakeLocks";
import {
  copyKey,
  encodeCopy,
  type CopyPath,
  type CopyValue,
  type Lineage,
  type LostRef,
  type PredRef,
} from "../state/recoveryCodec";
import type { Mirror, MirrorOptions } from "../state/replica/mirror";
import type { Replica } from "../state/replica/replica";
import type { ReplicaCopy } from "../state/replica/wire";
import type { FileTab } from "../state/tabs.svelte";
import { OPEN_BOUNDS } from "./replicaBounds";

export const ROOT = "/w";

/// A page's document: lifecycle events and the visibility it reports.
export class PageDocument extends EventTarget {
  visibilityState: DocumentVisibilityState = "visible";
}

/// A window's own `sessionStorage`: what its pages wrote, in the order they first wrote each key.
export class PageSession implements Storage {
  #entries = new Map<string, string>();

  constructor(from?: Storage) {
    if (from !== undefined) for (let i = 0; i < from.length; i += 1) this.#entries.set(from.key(i)!, from.getItem(from.key(i)!)!);
  }

  get length(): number {
    return this.#entries.size;
  }

  key(index: number): string | null {
    return [...this.#entries.keys()][index] ?? null;
  }

  getItem(key: string): string | null {
    return this.#entries.get(key) ?? null;
  }

  setItem(key: string, value: string): void {
    this.#entries.set(key, String(value));
  }

  removeItem(key: string): void {
    this.#entries.delete(key);
  }

  clear(): void {
    this.#entries.clear();
  }

  [name: string]: unknown;
}

/// A page's window: the listeners the registry adds to its page, and the window's `sessionStorage`, which throws on the read where the page may not use it (`session` null), as a browser's does.
export class PageWindow extends EventTarget {
  constructor(readonly document: PageDocument, private readonly session: Storage | null) {
    super();
  }

  get sessionStorage(): Storage {
    if (this.session === null) throw new DOMException("the page may not use this store", "SecurityError");
    return this.session;
  }
}

export interface LockRecord {
  requests: Array<{ name: string; ifAvailable: boolean; signal: boolean }>;
  queries: number;
}

/// What a page's lock manager does: answer, or fail its requests or queries
/// the way a broken manager does (a throw, a rejected promise). `late`
/// holds back the page's callback of a granted request whose name it
/// matches until its promise settles, as a browser that runs the grant's
/// task after other tasks of the page; `until` may answer a promise of its
/// own for each name, so a test lets the grants go one at a time.
export interface LockFaults {
  request: "ok" | "throw";
  query: "ok" | "reject";
  late: { names: (name: string) => boolean; until: Promise<void> | ((name: string) => Promise<void>) } | null;
}

function recordingClient(inner: FakeLockClient, record: LockRecord, faults: LockFaults): FakeLockClient {
  const request = ((name: string, a: LockOptions | LockGrantedCallback<unknown>, b?: LockGrantedCallback<unknown>) => {
    const options = typeof a === "function" ? {} : a;
    const callback = (typeof a === "function" ? a : b!) as (lock: Lock | null) => unknown;
    record.requests.push({ name, ifAvailable: options.ifAvailable === true, signal: options.signal !== undefined });
    if (faults.request === "throw") throw new DOMException("the lock manager is gone", "InvalidStateError");
    const late = faults.late;
    const run = late && late.names(name)
      ? (lock: Lock | null) => (lock === null ? callback(lock) : (typeof late.until === "function" ? late.until(name) : late.until).then(() => callback(lock)))
      : callback;
    return inner.request(name, options, run as LockGrantedCallback<unknown>);
  }) as LockManager["request"];
  const query = (async () => {
    record.queries += 1;
    if (faults.query === "reject") throw new DOMException("the lock manager is gone", "InvalidStateError");
    return inner.query();
  }) as LockManager["query"];
  return { request, query };
}

export type CopiesModule = typeof import("../state/recoveryCopies.svelte");
export type OffersModule = typeof import("../state/recoveryOffers.svelte");
export type TabsModule = typeof import("../state/tabs.svelte");
export type LayoutHarness = typeof import("./tabs");
export type ConfirmModule = typeof import("../state/confirm.svelte");
export type WorkspaceModule = typeof import("../state/workspace.svelte");
export type TabDocsModule = typeof import("../state/tabDocs.svelte");
export type ReplicaModule = typeof import("../state/replica/replica");
export type MirrorModule = typeof import("../state/replica/mirror");
export type SvelteModule = typeof import("svelte");
export type ReactivityModule = typeof import("svelte/reactivity");
export type SyncDoubles = typeof import("./replicaSync");
export type ClientModule = typeof import("../api/client");

/// A page's reload boundary: the hooks an app-run reload runs, the module that registers the app's own, and the reload entry point.
export interface ReloadBoundary {
  readonly hooks: typeof import("../api/reloadHooks");
  readonly steps: typeof import("../state/windowReload");
  readonly desktop: typeof import("../api/desktop");
}

export interface Page {
  readonly id: string;
  readonly copies: CopiesModule;
  readonly offers: OffersModule;
  readonly tabs: TabsModule;
  readonly harness: LayoutHarness;
  readonly confirm: ConfirmModule;
  readonly workspace: WorkspaceModule;
  readonly tabDocs: TabDocsModule;
  readonly replica: ReplicaModule;
  /// The page's own mirror module: a hub made with it numbers through the same engine instance as the page's registry reads.
  readonly mirror: MirrorModule;
  readonly svelte: SvelteModule;
  readonly reactivity: ReactivityModule;
  /// The page's own api client, whose `readStream` a test stubs for a load.
  readonly client: ClientModule;
  /// With `sync`, the page's own socket doubles and load helpers (`docSockets`, `load`, `goLive`, `land`), installed through the page's own transport; null otherwise.
  readonly sync: SyncDoubles | null;
  /// With `reload`, the page's own reload boundary; null otherwise.
  readonly reload: ReloadBoundary | null;
  readonly win: PageWindow;
  readonly doc: PageDocument;
  /// The `sessionStorage` of the page's window, or null where the page may not use it.
  readonly session: Storage | null;
  readonly locks: LockRecord;
  readonly faults: LockFaults;
  /// Runs the page's pending effects.
  flush(): void;
  /// Installs the registry (and the offers unless told not to), as the
  /// app root does once.
  install(withOffers?: boolean): void;
  /// The registry's and the offers' teardowns, and an empty layout.
  close(): void;
}

export interface PageOptions {
  /// The page's lock manager: its view of the shared fake (the default) or
  /// none, as an insecure origin has.
  locks?: "fake" | null;
  /// The workspace root the window knows, or null while it has not arrived.
  root?: string | null;
  /// Whether `openPage` installs the registry and the offers.
  install?: boolean;
  /// Loads pumped: the sync module loaded in the page's module graph, so a load of eligible text binds a pump, and the page's document sockets recorded (`Page.sync`).
  sync?: boolean;
  /// The `sessionStorage` of the page's window: a new empty one unless given, the store of the page it follows for the next load of one window (a reload keeps it), a copy of another page's (`new PageSession(other.session)`) for a duplicate of that window, and null for a window whose page may not use it.
  session?: Storage | null;
  /// The page's reload boundary loaded in its module graph (`Page.reload`), so the page can leave by a reload the app runs.
  reload?: boolean;
}

const open: Page[] = [];

/// Loads a page: fresh module instances whose lock manager is `manager`'s
/// view for `id` (or none), with the workspace root known, installed unless
/// asked not to, and its first grants let run.
export async function openPage(manager: FakeLockManager, id: string, options: PageOptions = {}): Promise<Page> {
  vi.resetModules();
  const record: LockRecord = { requests: [], queries: 0 };
  const faults: LockFaults = { request: "ok", query: "ok", late: null };
  const view = options.locks === null ? undefined : recordingClient(manager.client(id), record, faults);
  Object.defineProperty(globalThis.navigator, "locks", { value: view, configurable: true });
  const svelte = await import("svelte");
  const tabs = await import("../state/tabs.svelte");
  const harness = await import("./tabs");
  const copies = await import("../state/recoveryCopies.svelte");
  const offers = await import("../state/recoveryOffers.svelte");
  const confirm = await import("../state/confirm.svelte");
  const workspace = await import("../state/workspace.svelte");
  const tabDocs = await import("../state/tabDocs.svelte");
  const replica = await import("../state/replica/replica");
  const mirror = await import("../state/replica/mirror");
  const reactivity = await import("svelte/reactivity");
  const client = await import("../api/client");
  const reload: ReloadBoundary | null = options.reload === true
    ? { hooks: await import("../api/reloadHooks"), steps: await import("../state/windowReload"), desktop: await import("../api/desktop") }
    : null;
  let sync: SyncDoubles | null = null;
  if (options.sync === true) {
    await import("../state/docSyncReplica.svelte");
    sync = await import("./replicaSync");
    sync.installDocSockets();
  }
  const root = options.root === undefined ? ROOT : options.root;
  workspace.workspace.info = root === null ? null : ({ root, label: "w" } as never);
  const doc = new PageDocument();
  const session = options.session === undefined ? new PageSession() : options.session;
  const win = new PageWindow(doc, session);
  const stops: Array<() => void> = [];
  const page: Page = {
    id,
    copies,
    offers,
    tabs,
    harness,
    confirm,
    workspace,
    tabDocs,
    replica,
    mirror,
    svelte,
    reactivity,
    client,
    sync,
    reload,
    win,
    doc,
    session,
    locks: record,
    faults,
    flush: () => svelte.flushSync(),
    install(withOffers = true) {
      stops.push(copies.installRecoveryCopies(win as unknown as Window));
      if (withOffers) stops.push(offers.installRecoveryOffers());
    },
    close() {
      for (const stop of stops.splice(0).reverse()) stop();
      harness.resetLayout([]);
      if (sync !== null) tabDocs.resetTabDocsForTests();
      svelte.flushSync();
    },
  };
  if (options.install !== false) page.install();
  open.push(page);
  await settle(page);
  return page;
}

/// Closes every page this file opened, newest first.
export function closePages(): void {
  for (const page of open.splice(0).reverse()) page.close();
  delete (globalThis.navigator as { locks?: unknown }).locks;
}

/// Lets the page's effects, every lock grant and the microtasks they queue
/// run, as the browser would before its next task.
export async function settle(page: Page, turns = 3): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    page.flush();
    await settleLocks(20);
  }
  page.flush();
}

// ---------------------------------------------------------------------------
// Lifecycle events, each to one page.

export function hide(page: Page): void {
  page.doc.visibilityState = "hidden";
  page.doc.dispatchEvent(new Event("visibilitychange"));
}

export function show(page: Page): void {
  page.doc.visibilityState = "visible";
  page.doc.dispatchEvent(new Event("visibilitychange"));
}

export function pagehide(page: Page, persisted: boolean): void {
  page.win.dispatchEvent(new PageTransitionEvent("pagehide", { persisted }));
}

export function pageshow(page: Page, persisted: boolean): void {
  page.win.dispatchEvent(new PageTransitionEvent("pageshow", { persisted }));
}

export function freeze(page: Page): void {
  page.doc.dispatchEvent(new Event("freeze"));
}

export function resume(page: Page): void {
  page.doc.dispatchEvent(new Event("resume"));
}

export function beforeunload(page: Page): void {
  page.win.dispatchEvent(new Event("beforeunload"));
}

export function focus(page: Page): void {
  page.win.dispatchEvent(new FocusEvent("focus"));
}

/// The page goes for good, as a tab the person closes or a reload the browser runs: its unload events, then every lock it holds.
export function unload(manager: FakeLockManager, page: Page): void {
  beforeunload(page);
  pagehide(page, false);
  manager.kill(page.id);
}

/// The page leaves by a reload the app runs in a browser (`reloadWindow`): its departure hooks, then the browser's reload, which unloads it.
export async function appReload(manager: FakeLockManager, page: Page): Promise<void> {
  const location = window.location;
  const url = location.href;
  // jsdom's `location.reload` is not configurable, so the whole object is swapped for the call.
  Object.defineProperty(window, "location", { value: { ...location, reload: () => unload(manager, page) }, configurable: true, writable: true });
  try {
    await page.reload!.desktop.reloadWindow();
  } finally {
    Object.defineProperty(window, "location", { value: location, configurable: true, writable: true });
    // The layout hash the departure wrote is the reloading window's alone.
    window.history.replaceState(null, "", url);
  }
}

/// The page leaves by a reload its desktop host runs after asking it: the host's freeze stores the copies, the page runs its departure steps, and the host replaces it with no unload event.
export function hostReload(manager: FakeLockManager, page: Page): void {
  page.copies.flushEditsToRecovery();
  page.reload!.steps.runReloadDepartureSteps();
  manager.kill(page.id);
}

/// The storage event a browser fires in `page` after another window changed
/// `key` (null: the store was cleared).
export function storageEvent(page: Page, key: string | null, oldValue: string | null, newValue: string | null): void {
  page.win.dispatchEvent(new StorageEvent("storage", { key, oldValue, newValue, storageArea: localStorage }));
}

// ---------------------------------------------------------------------------
// Copies other page loads left.

export function copyPath(path: string, root = ROOT): CopyPath {
  return { root, draft: false, part: path };
}

export interface PlantText {
  path: string;
  id: string;
  /// The unprotected key's generation, or null for a protected key.
  keyGen: number | null;
  gen?: number;
  history?: string;
  preds?: PredRef[];
  writtenAt?: number;
  text: string;
  lineage?: Lineage;
  kind?: "text" | "not-chosen";
}

/// Stores a text copy as another page load would have written it, and
/// returns its key.
export function plantText(spec: PlantText): string {
  const path = copyPath(spec.path);
  const gen = spec.gen ?? spec.keyGen ?? 1;
  const value: CopyValue = {
    format: 2,
    kind: spec.kind ?? "text",
    ...path,
    id: spec.id,
    history: spec.history ?? `h-${spec.id}`,
    gen,
    preds: spec.preds ?? [],
    writtenAt: spec.writtenAt ?? Date.now(),
    lock: spec.keyGen === null,
    lineage: spec.lineage ?? [],
    unverifiedLost: [],
    text: spec.text,
  };
  const key = copyKey(path, spec.id, spec.keyGen);
  localStorage.setItem(key, encodeCopy(value));
  return key;
}

/// Stores a replica copy under `id`'s protected key, as a page with a live
/// replica would have written it.
export function plantReplica(spec: {
  path: string;
  id: string;
  copy: ReplicaCopy;
  lineage: Lineage;
  writtenAt?: number;
  unverifiedLost?: LostRef[];
}): string {
  const path = copyPath(spec.path);
  const value: CopyValue = {
    format: 2,
    kind: "replica",
    ...path,
    id: spec.id,
    history: `h-${spec.id}`,
    gen: 1,
    preds: [],
    writtenAt: spec.writtenAt ?? Date.now(),
    lock: true,
    lineage: spec.lineage,
    unverifiedLost: spec.unverifiedLost ?? [],
    copy: spec.copy,
  };
  const key = copyKey(path, spec.id, null);
  localStorage.setItem(key, encodeCopy(value));
  return key;
}

/// Makes the window `client` hold `name` until it is killed or the name is
/// released, as a live page holds its copy id. An eviction's rejection of the
/// request is the window's own, and nothing here reads it.
export function holdName(manager: FakeLockManager, client: string, name: string): void {
  manager.client(client).request(name, () => new Promise<void>(() => {})).catch(() => {});
}

/// Every stored key under the recovery prefix, sorted.
export function recoveryKeys(): string[] {
  const keys: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i);
    if (key !== null && key.startsWith("chan:recovery:")) keys.push(key);
  }
  return keys.sort();
}

/// The parsed value stored at `key`, or null.
export function stored(key: string): Record<string, unknown> | null {
  const raw = localStorage.getItem(key);
  return raw === null ? null : (JSON.parse(raw) as Record<string, unknown>);
}

// ---------------------------------------------------------------------------
// Pumped tabs without a pump: a hub bound to a tab, which the registry reads
// as the tabs module's host answers a pumped tab.

/// The server's text budget the hubs here are made with.
export const HUB_BUDGET = 2_097_152;
/// The epoch every replica here is attached in.
export const EPOCH = "1".repeat(32);

export interface ReplicaHost {
  /// Binds the tab `tabId` to a new hub over `replica`, made with the page's own mirror module, as a pumped load of load generation `load` would: from now on the registry reads the tab through it. The hub publishes its text to the tab.
  bind(tabId: string, replica: Replica, options?: MirrorOptions, load?: number): Mirror;
}

/// Makes the registry of `page` read its tabs through a host of the test's own: the page's layout for its tabs, and for each tab bound here a hub with no pump, no session and no editor view. A bound tab needs a copy while its replica holds anything the server has not confirmed (a queue, held input, a question, a distrusted run); any other tab while its text differs from its saved text. Each move of a bound hub reaches the readers that follow it.
export function replicaHost(page: Page): ReplicaHost {
  const bound = new page.reactivity.SvelteMap<string, { hub: Mirror; load: number; moves: number }>();
  const moved = (tabId: string): void => {
    const b = bound.get(tabId);
    if (b !== undefined) bound.set(tabId, { ...b, moves: b.moves + 1 });
  };
  const R = page.replica;
  page.copies.registerRecoveryHost({
    openFileTabs: page.tabs.openFileTabs,
    tabById: page.tabs.liveFileTabById,
    protects: (t: FileTab) => {
      const b = bound.get(t.id);
      if (b === undefined) return t.saved !== undefined && t.content !== t.saved;
      const r = b.hub.replica();
      return R.queueOf(r).length > 0 || r.heldInput !== null || r.question !== null || r.distrusted.size > 0;
    },
    flushTabIds: () => [],
    holdEdits: () => false,
    sendEdits: () => {},
    busy: (tabId: string) => bound.get(tabId)?.hub.busy() === true,
    replicaOf: (t: FileTab) => {
      const b = bound.get(t.id);
      return b === undefined ? null : { hub: b.hub, load: b.load };
    },
  });
  return {
    bind(tabId, replica, options = {}, load = 1) {
      const hub = page.mirror.createMirror(replica, HUB_BUDGET, {
        text: (text) => {
          const t = page.tabs.liveFileTabById(tabId);
          if (t !== null) page.tabs.setTabContent(t, text);
        },
        caret: () => {},
        changed: () => moved(tabId),
      }, options);
      bound.set(tabId, { hub, load, moves: 0 });
      return hub;
    },
  };
}

/// A replica of `content` numbering under `id`, attached in EPOCH at version 1, as a pumped load leaves it once its socket answered.
export function liveReplica(page: Page, content: string, id: string): Replica {
  const R = page.replica;
  const loaded = R.loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: EPOCH, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: HUB_BUDGET,
  }, id);
  const attaching = R.noteHello(R.beginAttach(loaded).replica, ["lineage"]).replica;
  return R.applyResume(attaching, { type: "updates", version: 1, epoch: EPOCH, updates: [] }).replica;
}

/// Marks the hub's head run sent, as its pump's push would.
export function pushHead(page: Page, hub: Mirror): void {
  hub.applyStep(page.replica.buildPushBatch(hub.replica(), OPEN_BOUNDS));
}

/// The server's echo of the hub's first queued update: it lands, and T stays as it is.
export function echoHead(page: Page, hub: Mirror): void {
  const r = hub.replica();
  const u = page.replica.queueOf(r)[0]!;
  hub.applyStep(page.replica.receiveUpdates(r, {
    type: "updates", version: r.base!.version, epoch: r.base!.epoch,
    updates: [{ clientID: u.client, changes: u.changes.toJSON(), seq: u.seq }],
  }));
}

// ---------------------------------------------------------------------------
// Storage, watched.

/// Where spent records live, beside the copies.
export const SPENT = "chan:recovery-spent:";

export interface StorageOp {
  op: "set" | "remove";
  key: string;
  /// The window that held the lock of the id the key names when it was written or removed.
  holder: string | null;
  value?: string;
}

export interface StorageWatch {
  /// Every write and removal of a recovery copy or a spent record, in order.
  readonly ops: StorageOp[];
  /// What `setItem` throws for a key and value instead of storing it (undefined: it stores).
  writeFault: ((key: string, value: string) => unknown) | null;
  /// Whether `removeItem` of a key does nothing.
  removeFault: ((key: string) => boolean) | null;
  /// Whether `getItem` of a key throws.
  readFault: ((key: string) => boolean) | null;
  /// Whether the walk of the store's keys throws as it reaches a key: `key(i)` of that key throws, so a walk lists nothing from there on.
  keyFault: ((key: string) => boolean) | null;
}

/// The id a recovery copy key or a spent record key names.
function namedId(key: string): string | null {
  if (key.startsWith(SPENT)) return key.slice(SPENT.length);
  if (!key.startsWith("chan:recovery:")) return null;
  const last = key.slice(key.lastIndexOf(":") + 1);
  return last.split("~")[0] ?? null;
}

/// Watches the store through `Storage.prototype`, so every caller is seen: each write and removal of a recovery key or spent record is recorded with the window holding its id's lock in `manager` at that moment, and a test can make a write, a removal, a read or the walk of the keys fail. `vi.restoreAllMocks()` ends it.
export function watchStorage(manager: FakeLockManager): StorageWatch {
  const watch: StorageWatch = { ops: [], writeFault: null, removeFault: null, readFault: null, keyFault: null };
  const realSet = Storage.prototype.setItem;
  const realRemove = Storage.prototype.removeItem;
  const realGet = Storage.prototype.getItem;
  const realKey = Storage.prototype.key;
  const holderOf = (key: string): string | null => {
    const id = namedId(key);
    return id === null ? null : manager.holder(`chan:copy:${id}`);
  };
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
    const fault = watch.writeFault?.(key, value);
    if (fault !== undefined) throw fault;
    if (namedId(key) !== null) watch.ops.push({ op: "set", key, holder: holderOf(key), value });
    realSet.call(this, key, value);
  });
  vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, key: string) {
    if (namedId(key) !== null) watch.ops.push({ op: "remove", key, holder: holderOf(key) });
    if (watch.removeFault?.(key)) return;
    realRemove.call(this, key);
  });
  vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, key: string) {
    if (watch.readFault?.(key)) throw new DOMException("the read failed", "UnknownError");
    return realGet.call(this, key);
  });
  vi.spyOn(Storage.prototype, "key").mockImplementation(function (this: Storage, index: number) {
    const key = realKey.call(this, index);
    if (key !== null && watch.keyFault?.(key)) throw new DOMException("the walk failed", "UnknownError");
    return key;
  });
  return watch;
}
