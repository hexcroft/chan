// Simulated page loads of one origin for the recovery-copy registry and its
// offers. Each page is its own instance of the tabs module, the registry and
// the offers (its own SESSION_ID, layout, lifetimes, claims and in-page
// locks) over the one jsdom localStorage and one shared fake lock manager,
// loaded after `vi.resetModules()` with `navigator.locks` set to that page's
// view of the manager. A page's lifecycle events go to a window and a
// document of its own, so a `pagehide` reaches one page and not another, as
// a browser fires it.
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
  type PredRef,
} from "../state/recoveryCodec";
import type { ReplicaCopy } from "../state/replica/wire";

export const ROOT = "/w";

/// A page's document: lifecycle events and the visibility it reports.
export class PageDocument extends EventTarget {
  visibilityState: DocumentVisibilityState = "visible";
}

/// A page's window: the listeners the registry adds to its page.
export class PageWindow extends EventTarget {
  constructor(readonly document: PageDocument) {
    super();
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
/// task after other tasks of the page.
export interface LockFaults {
  request: "ok" | "throw";
  query: "ok" | "reject";
  late: { names: (name: string) => boolean; until: Promise<void> } | null;
}

function recordingClient(inner: FakeLockClient, record: LockRecord, faults: LockFaults): FakeLockClient {
  const request = ((name: string, a: LockOptions | LockGrantedCallback<unknown>, b?: LockGrantedCallback<unknown>) => {
    const options = typeof a === "function" ? {} : a;
    const callback = (typeof a === "function" ? a : b!) as (lock: Lock | null) => unknown;
    record.requests.push({ name, ifAvailable: options.ifAvailable === true, signal: options.signal !== undefined });
    if (faults.request === "throw") throw new DOMException("the lock manager is gone", "InvalidStateError");
    const late = faults.late;
    const run = late && late.names(name)
      ? (lock: Lock | null) => (lock === null ? callback(lock) : late.until.then(() => callback(lock)))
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
export type SvelteModule = typeof import("svelte");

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
  readonly svelte: SvelteModule;
  readonly win: PageWindow;
  readonly doc: PageDocument;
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
  const root = options.root === undefined ? ROOT : options.root;
  workspace.workspace.info = root === null ? null : ({ root, label: "w" } as never);
  const doc = new PageDocument();
  const win = new PageWindow(doc);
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
    svelte,
    win,
    doc,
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
export function plantReplica(spec: { path: string; id: string; copy: ReplicaCopy; lineage: Lineage; writtenAt?: number }): string {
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
    unverifiedLost: [],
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
