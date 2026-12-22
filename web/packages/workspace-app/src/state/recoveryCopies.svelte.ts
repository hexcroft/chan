/// Recovery copies of the text an open file tab may hold alone.
///
/// Each open life of a file tab (its `tabLifetimeId`) has one writer here and one copy id at a time, its allocator, whose Web Lock (`chan:copy:<id>`) the page asks for as soon as the id is minted and keeps while the lifetime writes under it. A classic tab keeps the id its lifetime started with. A pumped tab takes a fresh allocator for each load (`leaseAllocator`), at the last number and at a lost lock (`freshAllocator`), and its replica numbers under that same id, so a copy of the replica is written under the id that numbers it. An allocator the lifetime moves off is retired with its hold, which keeps the right to remove the copy it protected until a later write has superseded it. A copy is written under its protected key (`chan:recovery:<path>:<id>`) only while the page holds that lock and no doubt is armed; before the grant, during a doubt and in a page without Web Locks it is written under an immutable key of its own generation (`...:<id>~<gen>`). Every write is read back into a proof that binds the key, the path, the key form and the text, or for a pumped tab the hub, its load and its content revision, so a tab counts as stored only while what it shows is what storage holds. A write that cannot be kept says why, on the tab.
///
/// A copy names in `preds` every key of its history it supersedes until that key is seen gone, so a reader never offers a superseded key even when its removal failed or belongs to another page. Nothing here deletes a key by a comparison of clocks, an id suffix, a storage event or a read failure; the 7-day TTL at app load is the only age rule for copies, and the 30-day one for spent records.
///
/// The page's sleep is watched through `PageLife`: a `pagehide` that may keep the page and a `freeze` arm a doubt after the hide's flush, and a wake check settles it; a copy id the page lost while asleep is replaced, and the copy is written again under the new one. A pumped tab keeps what it numbered under a lost id under that id: the replica moves to a fresh allocator, the lost id's queued run is distrusted, and its spent record is proved under its own lock, taken one name at a time.
///
/// A close that goes without a tab's edits removes that lifetime's copies
/// through `commitDiscard`, all of them or none, only while the close's
/// controller holds the page frozen for it. The lifetimes it removed are
/// fenced: no writer stores their copies again until the controller lifts
/// the fence, since a write then would bring back text the person chose to
/// lose.
///
/// The tabs module registers itself as the host (`registerRecoveryHost`),
/// and the close controller its freeze (`registerCloseBarrier`), so this
/// module reads both without importing them.

import { flushSync, untrack } from "svelte";
import { SvelteMap, SvelteSet } from "svelte/reactivity";
import { storageKeyPart } from "../api/fileIdentity";
import {
  browserLockManager,
  PageLife,
  PageLocks,
  type Hold,
  type LockManagerFailure,
  type LockManagerLike,
} from "./editorLiveness";
import { newUuid } from "./ids";
import {
  classifyStorageError,
  classifyStored,
  copyKey,
  copyPathPrefix,
  copyUnits,
  COPY_TTL_MS,
  encodeCopy,
  parseCopyKey,
  RECOVERY_BUDGET_UNITS,
  RECOVERY_PREFIX,
  type CopyPath,
  type LineageEntry,
  type LostRef,
  type StorageRefusal,
} from "./recoveryCodec";
import type { Mirror } from "./replica/mirror";
import {
  actingIds,
  distrust,
  lineageOf,
  markRecoveryStored,
  numberHeldInput,
  queueOf,
  rekey as rekeyReplica,
  replicaText,
  serializeForRecovery,
  unprovedRetirements,
  type Replica,
} from "./replica/replica";
import { readSpent, SPENT_TTL_MS, spentRecords, writeSpent } from "./replica/spent";
import type { FileTab } from "./tabs.svelte";
import { windowCaps } from "./windowCaps";
import { workspace } from "./workspace.svelte";

/// Identity of this page load: the page's own lock is named for it.
export const SESSION_ID: string = newUuid();

const WRITE_DEBOUNCE_MS = 500;

export type CopyFailure = "quota" | "budget" | "too-large" | "unavailable" | "error" | "input" | "alternative";

export interface CopyStatus {
  /// The tab may hold text no other place keeps (`needsCopy`).
  needed: boolean;
  /// A proof matches what the tab shows now, and its input was all read.
  stored: boolean;
  /// A proof matches what the tab shows now, whatever its input.
  proved: boolean;
  /// A write is scheduled, or waits for the workspace's root.
  pending: boolean;
  /// The proved form: "full" for a pumped tab's whole replica, "text" for its text alone or a classic tab's copy.
  form: "full" | "text" | null;
  /// Why the last write kept nothing, or "input" while the editor holds
  /// input it could not read; cleared by the next proved write.
  failure: CopyFailure | null;
  /// The tab waits for a name another window holds: a lost id whose spent record or run it must take.
  suspended: boolean;
}

/// What the tab says while its copy is not kept, by reason.
export const COPY_FAILURE_SENTENCES: Readonly<Record<CopyFailure, string>> = Object.freeze({
  quota: "Recovery copy not kept: this device's storage is full.",
  budget: "Recovery copy not kept: recovery copies already use the space this device allows them.",
  "too-large": "Recovery copy not kept: this text is too large to keep on this device.",
  unavailable: "Recovery copy not kept: this page cannot use device storage.",
  error: "Recovery copy not kept: device storage refused the write.",
  input: "Recovery copy may be missing your latest input: the editor could not read it in time.",
  alternative: "The other text could not be kept on this device; choose again, or copy it first.",
});

const NO_STATUS: CopyStatus = Object.freeze({
  needed: false,
  stored: false,
  proved: false,
  pending: false,
  form: null,
  failure: null,
  suspended: false,
});

/// What the tabs module answers for this one.
export interface RecoveryHost {
  /// Every file tab the layout holds, read reactively.
  openFileTabs(): readonly FileTab[];
  /// The file tab the layout holds for `tabId` now.
  tabById(tabId: string): FileTab | null;
  /// The terms of `needsCopy` the tabs module decides: text that may be the
  /// tab's only copy, a first-attach choice, a local edit its session has
  /// not flushed, a save in flight or failed.
  protects(tab: FileTab): boolean;
  /// Tabs whose mounted editors registered a pending-edit flush.
  flushTabIds(): readonly string[];
  /// Runs the tab's hold (drain without sending); true when input stayed
  /// uncaptured or the hold threw.
  holdEdits(tabId: string): boolean;
  /// Runs the tab's send; a throw is the caller's to catch.
  sendEdits(tabId: string): void;
  /// Whether the tab's shared editor is mid-input (a composition, unread
  /// input, a lagging view), so a whole-text Restore must wait.
  busy(tabId: string): boolean;
  /// The hub of a pumped tab and the load generation its pump serves, or null for any other tab. Read where a lifetime follows its copy, it should follow every move of the hub, so a change of what the copy is made of that leaves the text as it is (a queue that lands, a run that is numbered) still reaches the writer.
  replicaOf(tab: FileTab): { hub: Mirror; load: number } | null;
}

let host: RecoveryHost | null = null;

export function registerRecoveryHost(next: RecoveryHost): void {
  host = next;
}

/// The hub and load of `tab`, when a pump holds it.
function replicaOfTab(tab: FileTab): { hub: Mirror; load: number } | null {
  return host?.replicaOf(tab) ?? null;
}
/// What the close controller answers for this one.
export interface CloseBarrier {
  /// The close operation the page is frozen for now, with the document it
  /// names, or null while the page is not frozen.
  frozenFor(): { operationId: string; documentId: string } | null;
  /// Whether the close barrier covers the editors of `lifetime` now: every
  /// lifetime for a window's or the host's close, the targets of a tab's or
  /// a pane's.
  covers(lifetime: string): boolean;
}

let closeBarrier: CloseBarrier | null = null;

/// The close controller registers itself here (null: none). Without one the
/// page is never frozen, so no discard commits.
export function registerCloseBarrier(next: CloseBarrier | null): void {
  closeBarrier = next;
}

// ---------------------------------------------------------------------------
// The discard fence.

/// The operation whose discard removed each lifetime's copies, by lifetime:
/// a tab reopened under the same id is not fenced, and a copy id or
/// generation the lifetime moves to leaves it fenced.
const discardFence = new Map<string, string>();

/// Whether `lifetime`'s copies were discarded by a close the page has not
/// left: no writer stores them.
export function isWriteFenced(lifetime: string): boolean {
  return discardFence.has(lifetime);
}

/// Lifts the fences `operationId` set on `ids`; a fence another operation
/// set stays. The caller stores every copy next (`storeAllCopiesNow`).
export function clearDiscardFences(operationId: string, ids: readonly string[]): void {
  for (const id of ids) {
    if (discardFence.get(id) === operationId) discardFence.delete(id);
  }
}

// ---------------------------------------------------------------------------
// Local edits (counted per lifetime and per page; only equality is read).

const editRevisions = new Map<string, number>();
let pageEditRevision = 0;

/// A person's edit in the tab of `lifetime`: typing, a table cell, a strip,
/// a stroke. Sync, peer, MCP and reload paths never call this.
export function bumpLocalEdit(lifetime: string): void {
  editRevisions.set(lifetime, (editRevisions.get(lifetime) ?? 0) + 1);
  pageEditRevision += 1;
}

export function localEditRevision(lifetime: string): number {
  return editRevisions.get(lifetime) ?? 0;
}

export function documentEditRevision(): number {
  return pageEditRevision;
}

// ---------------------------------------------------------------------------
// Storage access.

function store(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/// `getItem` that reports a refusal as such, never as absence.
function readKey(key: string): { raw: string | null } | { error: unknown } {
  const s = store();
  if (!s) return { error: new DOMException("storage unavailable", "SecurityError") };
  try {
    return { raw: s.getItem(key) };
  } catch (error) {
    return { error };
  }
}

/// Every key the store lists, and whether it listed them all: a store that refuses the walk leaves what it listed.
function walkKeys(): { keys: string[]; complete: boolean } {
  const s = store();
  if (!s) return { keys: [], complete: false };
  const keys: string[] = [];
  try {
    for (let i = 0; i < s.length; i++) {
      const key = s.key(i);
      if (key !== null) keys.push(key);
    }
  } catch {
    return { keys, complete: false };
  }
  return { keys, complete: true };
}

function storedKeys(): string[] {
  return walkKeys().keys;
}

/// Units of every recovery key, by key, as this page last saw them.
const ledger = new Map<string, number>();
let ledgerTotal = 0;

function ledgerSet(key: string, units: number): void {
  ledgerTotal += units - (ledger.get(key) ?? 0);
  ledger.set(key, units);
}

function ledgerDelete(key: string): void {
  ledgerTotal -= ledger.get(key) ?? 0;
  ledger.delete(key);
}

/// Re-read every recovery key's length: another window may have removed
/// copies without this page seeing an event.
function rescanLedger(): void {
  ledger.clear();
  ledgerTotal = 0;
  for (const key of storedKeys()) {
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const read = readKey(key);
    if ("raw" in read && read.raw !== null) ledgerSet(key, copyUnits(key, read.raw));
  }
}

/// Removes recovery values no release writes (class 6), and only those.
function sizePrune(): void {
  for (const key of storedKeys()) {
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const read = readKey(key);
    if (classifyStored(key, read).class === "disposable") removeKey(key);
  }
}

type WriteRefusal = StorageRefusal | "too-large" | "budget";

/// One `setItem` within the recovery budget, read back before it counts.
/// Outside a doubt, a write over the budget or refused as full rescans,
/// prunes and tries once more; the budget is a headroom target, and the
/// store's own refusal is the authority. Under an armed doubt no other key
/// may be read or removed, so such a write fails as it stands.
function put(key: string, value: string): WriteRefusal | null {
  const s = store();
  if (!s) return "unavailable";
  const units = copyUnits(key, value);
  if (units > RECOVERY_BUDGET_UNITS) return "too-large";
  const doubt = doubtArmed();
  const fits = (): boolean => ledgerTotal - (ledger.get(key) ?? 0) + units <= RECOVERY_BUDGET_UNITS;
  if (!fits()) {
    if (doubt) return "budget";
    rescanLedger();
    if (!fits()) sizePrune();
    if (!fits()) return "budget";
  }
  try {
    s.setItem(key, value);
  } catch (error) {
    const refusal = classifyStorageError(error);
    if (refusal !== "quota" || doubt) return refusal;
    rescanLedger();
    sizePrune();
    try {
      s.setItem(key, value);
    } catch (again) {
      return classifyStorageError(again);
    }
  }
  // A store that took the write without keeping these bytes kept nothing.
  const check = readKey(key);
  if ("error" in check) return classifyStorageError(check.error);
  if (check.raw !== value) return "error";
  ledgerSet(key, units);
  return null;
}

/// Removes `key` and reports whether storage no longer holds it.
export function removeKey(key: string): boolean {
  const s = store();
  if (!s) return false;
  try {
    s.removeItem(key);
  } catch {
    return false;
  }
  const read = readKey(key);
  if ("error" in read || read.raw !== null) return false;
  ledgerDelete(key);
  return true;
}

/// Removes a protected key the caller holds the lock of, only while it still
/// holds `expected`; a key already gone counts as removed.
export function removeHeldKey(key: string, expected: string): boolean {
  const read = readKey(key);
  if ("error" in read) return false;
  if (read.raw === null) {
    ledgerDelete(key);
    return true;
  }
  if (read.raw !== expected) return false;
  return removeKey(key);
}


// ---------------------------------------------------------------------------
// Locks.

const lockManager: LockManagerLike | null = browserLockManager();
/// The page has no lock it can prove: no manager, or one that failed.
let noLock = lockManager === null;
let pageLocks: PageLocks | null = null;
let pageLife: PageLife | null = null;

export function copyLockName(copyId: string): string {
  return `chan:copy:${copyId}`;
}

/// Whether a live lifetime of this page counts `id` as its own (its allocator, the allocators it retired and still holds, its doubt ids, the ids it lost while it lives, the copies it retained for itself): a copy under such an id is never claimed or offered here. A lifetime's ids stop counting when it ends, so a copy it left is offered to the next tab of its path, in this page too.
export function isOwnCopyId(id: string): boolean {
  for (const l of lifetimes.values()) if (l.ids.has(id)) return true;
  return false;
}

export function pageLockManager(): PageLocks | null {
  return noLock ? null : pageLocks;
}

/// The life generation once the manager failed: one past its last arm, so a
/// continuation that started before the failure is void, as after an arm.
let failedLifeGen = 0;

export function lifeGen(): number {
  return pageLife?.lifeGen ?? failedLifeGen;
}

export function doubtArmed(): boolean {
  return !noLock && (pageLife?.doubtArmed ?? false);
}

export function lockFree(): boolean {
  return noLock;
}

/// The page had a lock manager and it failed: lock-capable pages of this
/// origin may still carry edits this page cannot see.
let lockFailed = false;

export function failedMidLife(): boolean {
  return lockFailed;
}

// ---------------------------------------------------------------------------
// Lifetimes.

interface Proof {
  key: string;
  copyId: string;
  prefix: string;
  lock: boolean;
  text: string;
  value: string;
  form: "full" | "text";
  /// For a pumped tab, the hub, load and content revision the copy was made from; null for a classic tab, whose proof binds its text.
  replica: { hub: string; load: number; contentRevision: number } | null;
}

/// A name a lifetime takes, one at a time, to act under it: a lost id whose spent record it proves, or a run's id its pump attaches and pushes under.
interface Want {
  readonly id: string;
  hold: Hold | null;
  take: AbortController | null;
  /// Callers told once the page owns the name, each once.
  granted: Array<() => void>;
  /// The lifetime still has to prove this lost id's spent record under it.
  record: boolean;
}

interface Lifetime {
  readonly id: string;
  tabId: string;
  /// Start order among this page's lifetimes.
  readonly order: number;
  /// The allocator: the id this lifetime's copies are written under, and the one a pumped tab's replica numbers under.
  copyId: string;
  idState: "pending" | "held" | "nolock";
  hold: Hold | null;
  take: AbortController | null;
  /// The allocator `freshAllocator` last minted, handed back to every later call until the tab's replica takes it, so a caller that drops it and asks again moves the lifetime no further.
  fresh: string | null;
  /// Allocators this lifetime moved off, and the ids of copies it resumed under a claim, each with the hold it still keeps (null in a page without Web Locks): kept while a protected key of its is owned or the replica still acts under it.
  retired: Map<string, Hold | null>;
  /// The ids in `retired` that are a resumed claim's, which `releaseName` may give back.
  claimed: Set<string>;
  /// Callers of `wantName` for the allocator or a retired allocator, by id.
  waiting: Map<string, Array<() => void>>;
  /// Names taken through `wantName` or for a lost id's record, in request order.
  wants: Map<string, Want>;
  /// The ids `isOwnCopyId` answers for while this lifetime lives.
  ids: Set<string>;
  /// Ids lost with numbers this tab may have sent, each with the tab's last protected write before the loss. Every copy carries them until the id's spent record is proved or it leaves the lineage.
  unverifiedLost: LostRef[];
  /// The tab's last proved write of a protected key.
  lastProtected: { key: string; gen: number } | null;
  /// The escape copy `keepTextAsCopy` proved, kept across its retries.
  escape: { key: string; value: string; text: string; lineage: string } | null;
  /// The text an escape copy keeps once the lifetime set its names aside: nothing of its own is written while the tab still shows it.
  escaped: string | null;
  /// The names an escape set aside, each with the hold it keeps (null once lost or never held): the tab's replica may still number under one, so no other window may take it, but none counts as owned, takes a number or is asked for again. All are let go when the next load installs (`commit`) or the lifetime ends.
  escapedNames: Map<string, Hold | null>;
  /// Spent records a load that threw away its allocator's queue still owes, by the protected key it could not remove: the id and the highest number thrown away. Each is tried again at every write trigger and every 30 s until the key reads gone or the record is proved, and the id's retired hold is kept meanwhile.
  owed: Map<string, { id: string; upTo: number }>;
  owedTimer: ReturnType<typeof setTimeout> | null;
  history: string | null;
  gen: number;
  /// Keys of this history the lifetime wrote and has not seen gone, with the
  /// generation and bytes each holds: its proved key, superseded keys left to
  /// remove, doubt keys.
  owned: Map<string, { gen: number; value: string }>;
  /// Keys this history superseded that were not yet seen gone. Kept after a
  /// lost id's key leaves `owned`: its new holder removes it, and until then
  /// every copy of this history names it.
  preds: Map<string, number>;
  /// Claimed keys a resume made the lifetime's own (`adoptClaimHold`) that no proved write of the lifetime has named yet: one may hold the only stored copy of the text the tab resumed, so nothing removes it as superseded until a proved copy names it in `preds`.
  awaitingSuccessor: Set<string>;
  proof: Proof | null;
  /// The key of the latest write that was proved, while this lifetime still
  /// owns it. It outlives the proof when a later write fails, and is never
  /// removed as superseded: it holds the last text storage kept.
  lastGoodKey: string | null;
  failure: WriteRefusal | null;
  /// The id of this lifetime's copies while a doubt is armed.
  doubtId: string | null;
  timer: ReturnType<typeof setTimeout> | null;
  ended: boolean;
  stop: () => void;
}

const lifetimes = new Map<string, Lifetime>();
let lifetimeCount = 0;
/// Bumped when a lifetime starts or ends, so a reader of the set re-runs.
let lifetimeEpoch = $state(0);
/// Allocators leased or minted, by lifetime, while the registry is not installed and so tracks no lifetime: the page then has no lock it uses, and each counts as owned as a page without Web Locks counts its own.
const looseIds = new Map<string, Set<string>>();

/// Reads the set of live lifetimes reactively.
export function trackLifetimeSet(): void {
  void lifetimeEpoch;
}
/// Lifetimes whose editor holds input the last hold could not read.
const uncaptured = new SvelteSet<string>();
/// Bumped whenever a lifetime's proof, failure or schedule changes, so a
/// status read re-runs.
const statusTicks = new SvelteMap<string, number>();
/// Listeners of lifetime changes (the offers' module).
export type LifetimeEvent = "lost" | "doubt-ended" | "ended" | "stored" | "lock-failed";
const lifetimeListeners = new Set<(event: LifetimeEvent, lifetime: string) => void>();

export function onLifetimeChange(listener: (event: LifetimeEvent, lifetime: string) => void): () => void {
  lifetimeListeners.add(listener);
  return () => lifetimeListeners.delete(listener);
}

function tick(lifetime: string): void {
  statusTicks.set(lifetime, (statusTicks.get(lifetime) ?? 0) + 1);
}

/// Where the tab's copies live, or null while a workspace window waits for
/// its root. A standalone window keeps them under the empty root.
export function copyPathOf(path: string): CopyPath | null {
  const root = windowCaps.workspace ? workspace.info?.root : "";
  if (root === undefined || root === null) return null;
  if (windowCaps.workspace && root === "") return null;
  const { draft, part } = storageKeyPart(path);
  return { root, draft, part };
}

/// Whether `tab` may hold text no other place keeps, so its copy must be
/// kept: the tabs module's terms, and input its editor could not read.
export function needsCopy(tab: FileTab): boolean {
  if (uncaptured.has(tab.tabLifetimeId)) return true;
  return host?.protects(tab) ?? false;
}

function tabOf(l: Lifetime): FileTab | null {
  const tab = host?.tabById(l.tabId) ?? null;
  return tab && tab.tabLifetimeId === l.id ? tab : null;
}

/// The replica of `l`'s tab, when a pump holds it.
function replicaOfLifetime(l: Lifetime): Replica | null {
  const tab = tabOf(l);
  return tab === null ? null : (replicaOfTab(tab)?.hub.replica() ?? null);
}

/// The text a write of `tab` stores: a pumped tab's T, held input included, or the tab's text.
function textOf(tab: FileTab): string {
  const bound = replicaOfTab(tab);
  return bound === null ? tab.content : bound.hub.text();
}

/// The key form a write of `l` uses now: protected while its id is held
/// and no doubt is armed.
function protectedNow(l: Lifetime): boolean {
  return l.idState === "held" && !doubtArmed();
}

/// Whether `l`'s proof names what a write would store now: the same path, key form and copy id, the same text for a classic tab, and for a pumped tab the same hub, load and content revision; and (when `verify`) bytes storage still holds. Under an armed doubt the tab's last proved key stands for the key a write would use, since nothing protected may be written then.
function provedCurrent(l: Lifetime, tab: FileTab, verify: boolean): boolean {
  const p = l.proof;
  if (!p) return false;
  const bound = replicaOfTab(tab);
  if (bound === null) {
    if (p.replica !== null || p.text !== tab.content) return false;
  } else if (
    p.replica === null ||
    p.replica.hub !== bound.hub.key ||
    p.replica.load !== bound.load ||
    p.replica.contentRevision !== bound.hub.contentRevision()
  ) {
    return false;
  }
  const path = copyPathOf(tab.path);
  if (!path || p.prefix !== copyPathPrefix(path)) return false;
  if (!doubtArmed()) {
    if (p.copyId !== l.copyId || p.lock !== protectedNow(l)) return false;
  }
  if (!verify) return true;
  const read = readKey(p.key);
  if ("raw" in read && read.raw === p.value) return true;
  l.proof = null;
  tick(l.id);
  return false;
}

/// Whether an escape copy keeps what `tab` shows after the lifetime let its names go.
function escapeCovers(l: Lifetime, tab: FileTab): boolean {
  return l.escaped !== null && l.escaped === textOf(tab);
}

/// The envelope fields every copy of `l` carries, for one write: the lineage of `r` and the loss evidence of `l` (none while `l` is not tracked).
function lineageFields(l: Lifetime | undefined, r: Replica | null): { lineage: LineageEntry[]; unverifiedLost: LostRef[] } {
  return {
    lineage: r === null ? [] : lineageOf(r),
    unverifiedLost: (l?.unverifiedLost ?? []).map((x) => ({ id: x.id, key: x.key, gen: x.gen })),
  };
}

/// A text copy of its own under `id`'s immutable key, with a fresh history, no predecessors, and the lineage and loss evidence it is given; the lineage reads `"unknown"` where its ids alone would not fit.
function ownTextCopy(path: CopyPath, id: string, text: string, fields: { lineage: LineageEntry[]; unverifiedLost: LostRef[] }): { key: string; value: string } {
  const key = copyKey(path, id, 1);
  const envelope = {
    format: 2 as const, root: path.root, draft: path.draft, part: path.part, id, history: newUuid(), gen: 1,
    preds: [], writtenAt: Date.now(), lock: false, ...fields,
  };
  let value = encodeCopy({ ...envelope, kind: "text", text });
  if (fields.lineage.length > 0 && copyUnits(key, value) > RECOVERY_BUDGET_UNITS) value = encodeCopy({ ...envelope, kind: "text", lineage: "unknown", text });
  return { key, value };
}

/// Writes `l`'s copy now. Returns whether a proof of the tab's current text
/// stands after it.
///
/// A pumped tab whose replica numbers under the lifetime's allocator, with no input held, writes the replica whole under that id's protected key. Anything else, or a whole copy storage refuses, writes its text alone with the same lineage under the same key form; when that fails too, the first refusal is the one the tab shows.
function writeCopy(l: Lifetime, tab: FileTab): boolean {
  const path = copyPathOf(tab.path);
  if (!path) return false;
  const doubt = doubtArmed();
  const lock = protectedNow(l);
  let id = l.copyId;
  if (doubt) {
    if (l.doubtId === null) {
      l.doubtId = newUuid();
      l.ids.add(l.doubtId);
    }
    id = l.doubtId;
  }
  const gen = l.gen + 1;
  const key = copyKey(path, id, lock ? null : gen);
  const history = l.history ?? newUuid();
  if (!doubt) pruneSeenPreds(l);
  const preds = new Map(l.preds);
  for (const [k, entry] of l.owned) if (k !== key) preds.set(k, entry.gen);
  // A key this history left and comes back to (a rename and back) is the
  // copy itself, never its own predecessor.
  preds.delete(key);
  const bound = replicaOfTab(tab);
  const r = bound?.hub.replica() ?? null;
  if (r !== null) dropSettledLost(l, r);
  const envelope = {
    format: 2 as const,
    root: path.root,
    draft: path.draft,
    part: path.part,
    id,
    history,
    gen,
    preds: [...preds].map(([k, g]) => ({ key: k, gen: g })),
    writtenAt: Date.now(),
    lock,
    ...lineageFields(l, r),
  };
  const text = r === null ? tab.content : replicaText(r);
  let value: string | null = null;
  let first: WriteRefusal | null = null;
  if (r !== null && lock && r.clientId === id && r.heldInput === null) {
    const whole = encodeCopy({ ...envelope, kind: "replica", copy: serializeForRecovery(r) });
    first = put(key, whole);
    if (first === null) value = whole;
  }
  const form = value === null ? "text" : "full";
  if (value === null) {
    let reduced = encodeCopy({ ...envelope, kind: "text", text });
    // A copy whose ids alone would not fit says it cannot name them.
    if (envelope.lineage.length > 0 && copyUnits(key, reduced) > RECOVERY_BUDGET_UNITS) {
      reduced = encodeCopy({ ...envelope, kind: "text", lineage: "unknown", text });
    }
    const second = put(key, reduced);
    if (second !== null) {
      l.failure = first ?? second;
      l.proof = null;
      tick(l.id);
      return false;
    }
    value = reduced;
  }
  l.gen = gen;
  l.history = history;
  l.failure = null;
  l.proof = {
    key,
    copyId: id,
    prefix: copyPathPrefix(path),
    lock,
    text,
    value,
    form,
    replica: bound === null ? null : { hub: bound.hub.key, load: bound.load, contentRevision: bound.hub.contentRevision() },
  };
  l.lastGoodKey = key;
  if (lock) l.lastProtected = { key, gen };
  l.owned.set(key, { gen, value });
  l.preds = preds;
  // This proved copy names every other key the lifetime owns, a claimed one included: each is superseded now.
  l.awaitingSuccessor.clear();
  // Only a copy that holds the replica whole may tell the hub its revision is stored: a text copy cannot be resumed.
  if (form === "full" && bound !== null && r !== null) bound.hub.applyStep(markRecoveryStored(bound.hub.replica(), r.revision));
  removeSuperseded(l);
  tick(l.id);
  for (const listener of lifetimeListeners) listener("stored", l.id);
  return true;
}

/// A key named in `preds` that storage no longer holds is seen gone.
function pruneSeenPreds(l: Lifetime): void {
  for (const key of [...l.preds.keys()]) {
    const read = readKey(key);
    if ("raw" in read && read.raw === null) l.preds.delete(key);
  }
}

/// Removes every key `l` owns but its proved one, its last good one and a claimed key no proved copy has named yet: protected keys of an id it holds under that hold, unprotected keys by their exact key. Nothing is removed while a doubt is armed, or while a discard fences the lifetime (its discard removed what it owned). A removal that fails stays owned and is tried again at the next write, a clean settle and the close. A retired allocator left with nothing to protect is then let go.
function removeSuperseded(l: Lifetime): void {
  if (doubtArmed() || isWriteFenced(l.id)) return;
  for (const [key, entry] of [...l.owned]) {
    if (key === l.proof?.key || key === l.lastGoodKey || l.awaitingSuccessor.has(key)) continue;
    if (removeOwned(l, key, entry.value)) {
      l.owned.delete(key);
      l.preds.delete(key);
    }
  }
  settleRetired(l);
}

/// Whether the page holds `id` for `l` as its allocator or a retired one.
function heldBy(l: Lifetime, id: string): boolean {
  if (id === l.copyId) return l.idState === "held" && l.hold !== null;
  return (l.retired.get(id) ?? null) !== null;
}

/// Whether `l` may remove `key` itself: an unprotected key by its exact key, a protected key only under the hold of the id it names, the allocator's or a retired one's.
function mayRemove(l: Lifetime, key: string): boolean {
  const parts = parseCopyKey(key);
  if (!parts) return false;
  return parts.gen !== null || heldBy(l, parts.id);
}

function removeOwned(l: Lifetime, key: string, value: string): boolean {
  if (!mayRemove(l, key)) return false;
  return parseCopyKey(key)?.gen === null ? removeHeldKey(key, value) : removeKey(key);
}

/// Whether `l` still owns a protected key of `id`.
function ownsProtectedOf(l: Lifetime, id: string): boolean {
  for (const key of l.owned.keys()) {
    const parts = parseCopyKey(key);
    if (parts !== null && parts.gen === null && parts.id === id) return true;
  }
  return false;
}

/// Lets go of each retired allocator whose protected keys are all gone, under which the tab's replica no longer acts and which owes no spent record: a later write superseded its copy and removed it, or the tab stopped needing one.
function settleRetired(l: Lifetime): void {
  if (l.retired.size === 0) return;
  const r = replicaOfLifetime(l);
  const acting = r === null ? null : actingIds(r);
  const owing = new Set([...l.owed.values()].map((o) => o.id));
  for (const [id, hold] of [...l.retired]) {
    if (acting?.has(id) || ownsProtectedOf(l, id) || owing.has(id)) continue;
    hold?.release();
    l.retired.delete(id);
    l.claimed.delete(id);
    l.waiting.delete(id);
    l.ids.delete(id);
  }
}

/// The protected keys of `id` leave `owned` for whoever holds `id` now, and every later copy of this history names them until they are seen gone.
function keysToPreds(l: Lifetime, id: string): void {
  for (const [key, entry] of [...l.owned]) {
    const parts = parseCopyKey(key);
    if (!parts || parts.gen !== null || parts.id !== id) continue;
    l.owned.delete(key);
    l.awaitingSuccessor.delete(key);
    l.preds.set(key, entry.gen);
    if (l.lastGoodKey === key) l.lastGoodKey = null;
    if (l.proof?.key === key) l.proof = null;
  }
}

/// The tab no longer needs a copy: its own keys go, never another's.
function removeOwnCopy(l: Lifetime): void {
  if (doubtArmed() || isWriteFenced(l.id) || closeBarrier?.covers(l.id)) return;
  const proved = l.proof?.key;
  for (const [key, entry] of [...l.owned]) {
    if (removeOwned(l, key, entry.value)) {
      l.owned.delete(key);
      l.preds.delete(key);
    } else if (key === proved && !mayRemove(l, key)) {
      // A proved key whose lock is not held here is left to its holder;
      // this lifetime keeps naming it as superseded. A key it may remove
      // stays owned, so a later write, a clean settle or the close tries
      // again, and every later copy names it.
      l.preds.set(key, entry.gen);
      l.owned.delete(key);
    }
  }
  l.proof = null;
  l.lastGoodKey = null;
  // The copies that named a key a thrown-away queue left are gone now: its record is owed at once.
  settleOwed(l);
  settleRetired(l);
  tick(l.id);
}

function cancelTimer(l: Lifetime): void {
  if (l.timer !== null) {
    clearTimeout(l.timer);
    l.timer = null;
    tick(l.id);
  }
}

function schedule(l: Lifetime): void {
  if (l.timer !== null) clearTimeout(l.timer);
  l.timer = setTimeout(() => {
    l.timer = null;
    tick(l.id);
    writeTrigger(l);
  }, WRITE_DEBOUNCE_MS);
  tick(l.id);
}

/// Runs the tab's hold and records whether its input stayed uncaptured.
function holdLifetime(l: Lifetime): void {
  if (!host?.flushTabIds().includes(l.tabId)) {
    clearInputHold(l.id);
    return;
  }
  noteInputHold(l.tabId, host.holdEdits(l.tabId));
}

/// A frozen editor can only check for input. Its queue can empty without
/// the tab ever receiving that input, so only a later unfrozen hold clears
/// an unread mark.
function clearInputHold(lifetime: string): void {
  if (!closeBarrier?.covers(lifetime)) uncaptured.delete(lifetime);
}

/// Records the result of a tab's hold: input it could not read keeps the
/// tab needed and unstored until a later hold reads all of it.
export function noteInputHold(tabId: string, stillUncaptured: boolean): void {
  const tab = host?.tabById(tabId);
  if (!tab) return;
  if (stillUncaptured) uncaptured.add(tab.tabLifetimeId);
  else clearInputHold(tab.tabLifetimeId);
  tick(tab.tabLifetimeId);
}

/// Whether a hold left unread input and no unfrozen hold has cleared it,
/// read reactively; it writes nothing. The record stands where the
/// copy status cannot show it: beside a refusal the status names in its
/// place, and before the lifetime starts here.
export function inputUncaptured(lifetime: string): boolean {
  return uncaptured.has(lifetime);
}

/// A write trigger (the debounce, a wake, a grant, a re-key, the doubt's
/// end, a storage event): a spent record a thrown-away queue still owes is
/// tried again, and a tab with uncaptured input is held again first.
/// With `verify`, a proof counts only while storage still holds its bytes.
/// A fenced lifetime is left alone.
function writeTrigger(l: Lifetime, verify = false): void {
  if (l.ended || isWriteFenced(l.id)) return;
  settleOwed(l);
  if (uncaptured.has(l.id)) holdLifetime(l);
  const tab = tabOf(l);
  if (!tab) return;
  if (needsCopy(tab) && !escapeCovers(l, tab)) {
    if (!provedCurrent(l, tab, verify)) writeCopy(l, tab);
  }
}

function startLifetime(tab: FileTab): Lifetime {
  const l: Lifetime = {
    id: tab.tabLifetimeId,
    tabId: tab.id,
    order: lifetimeCount++,
    copyId: newUuid(),
    idState: noLock ? "nolock" : "pending",
    hold: null,
    take: null,
    fresh: null,
    retired: new Map(),
    claimed: new Set(),
    waiting: new Map(),
    wants: new Map(),
    ids: new Set(),
    unverifiedLost: [],
    lastProtected: null,
    escape: null,
    escaped: null,
    escapedNames: new Map(),
    owed: new Map(),
    owedTimer: null,
    history: null,
    gen: 0,
    owned: new Map(),
    preds: new Map(),
    awaitingSuccessor: new Set(),
    proof: null,
    lastGoodKey: null,
    failure: null,
    doubtId: null,
    timer: null,
    ended: false,
    stop: () => {},
  };
  l.ids.add(l.copyId);
  lifetimes.set(l.id, l);
  lifetimeEpoch += 1;
  requestAllocator(l);
  let wasNeeded = false;
  l.stop = $effect.root(() => {
    $effect(() => {
      const t = host?.tabById(l.tabId) ?? null;
      if (!t || t.tabLifetimeId !== l.id) return;
      const needed = needsCopy(t);
      void t.content;
      void t.path;
      void workspace.info?.root;
      // A pumped tab's copy is made of more than its text: a queue that lands or a run that is numbered leaves T as it is and still changes what the copy holds.
      void replicaOfTab(t)?.hub.contentRevision();
      untrack(() => {
        settleWants(l);
        settleRetired(l);
        if (needed) {
          wasNeeded = true;
          if (!provedCurrent(l, t, false) && !escapeCovers(l, t)) schedule(l);
          else cancelTimer(l);
        } else {
          cancelTimer(l);
          if (wasNeeded || l.owned.size > 0) removeOwnCopy(l);
          wasNeeded = false;
        }
      });
    });
  });
  return l;
}

/// Gives up every name `l` holds or asks for: its allocator, the allocators it retired, the names it took, the names an escape set aside.
function releaseNames(l: Lifetime): void {
  l.take?.abort();
  l.take = null;
  l.hold?.release();
  l.hold = null;
  for (const hold of l.retired.values()) hold?.release();
  l.retired.clear();
  l.claimed.clear();
  for (const w of l.wants.values()) {
    w.take?.abort();
    w.hold?.release();
  }
  l.wants.clear();
  l.waiting.clear();
  releaseEscaped(l);
}

/// Lets go of the names an escape set aside.
function releaseEscaped(l: Lifetime): void {
  for (const hold of l.escapedNames.values()) hold?.release();
  l.escapedNames.clear();
}

function endLifetime(l: Lifetime): void {
  if (l.ended) return;
  l.ended = true;
  l.stop();
  cancelTimer(l);
  removeSuperseded(l);
  // The last try of a spent record still owed, while the page still holds its id.
  settleOwed(l);
  if (l.owedTimer !== null) clearTimeout(l.owedTimer);
  l.owedTimer = null;
  l.owed.clear();
  releaseNames(l);
  for (const lease of [...(openLeases.get(l.id) ?? [])]) lease.cancel();
  lifetimes.delete(l.id);
  lifetimeEpoch += 1;
  uncaptured.delete(l.id);
  statusTicks.delete(l.id);
  for (const listener of lifetimeListeners) listener("ended", l.id);
}

/// Ends the lifetime of a tab the layout no longer holds, now, rather than when the tracking effect next runs: every name it holds is given back and every request it made withdrawn, its ids stop counting as this page's, and only then are its listeners told. A reopen in the same turn finds the copy it left free to claim. Idempotent. The tracking effect starts lifetimes only for the tabs the layout holds, and a tab the layout takes back (a reopen) comes with a new lifetime, so nothing starts this one again; a tab the layout still holds keeps a writer, a fresh lifetime of the same id.
export function endTabLifetime(lifetime: string): void {
  looseIds.delete(lifetime);
  for (const lease of [...(openLeases.get(lifetime) ?? [])]) lease.cancel();
  const l = lifetimes.get(lifetime);
  if (l !== undefined) endLifetime(l);
}

/// Asks for `l`'s allocator lock; once granted it is kept while `l` writes under that id.
function requestAllocator(l: Lifetime): void {
  const locks = pageLockManager();
  if (!locks) {
    l.idState = "nolock";
    return;
  }
  l.idState = "pending";
  const copyId = l.copyId;
  const take = new AbortController();
  l.take = take;
  locks.take(copyLockName(copyId), l, { signal: take.signal }).then(
    (hold) => {
      if (l.take === take) l.take = null;
      if (hold) allocatorGranted(l, copyId, hold);
    },
    () => {
      if (l.take === take) l.take = null;
    },
  );
}

/// The page holds `id`'s lock for `l`: kept while `id` is still `l`'s allocator, given back at once otherwise.
function allocatorGranted(l: Lifetime, id: string, hold: Hold): void {
  if (l.ended || l.copyId !== id || noLock) {
    hold.release();
    return;
  }
  l.hold = hold;
  l.idState = "held";
  tick(l.id);
  fireGranted(l);
  // A copy written while the id was pending is written again under its
  // protected key, and the unprotected one goes once that is proved.
  writeTrigger(l);
}

/// Moves `l` onto the allocator `id`. The allocator it leaves is retired with its hold, or, while its take still waits, the take is withdrawn and never parked. History, generation and copies stay.
function rotate(l: Lifetime, id: string, hold: Hold | null, take: AbortController | null): void {
  const prior = l.copyId;
  if (l.idState === "held" && l.hold !== null) l.retired.set(prior, l.hold);
  else if (l.idState === "nolock") l.retired.set(prior, null);
  l.take?.abort();
  l.copyId = id;
  l.hold = hold;
  l.take = hold === null ? take : null;
  l.idState = pageLockManager() === null ? "nolock" : hold !== null ? "held" : "pending";
  l.ids.add(id);
  tick(l.id);
}

/// Replaces `l`'s lost allocator with a fresh one. The lost id's key stays for its new holder and stays named in `preds`; the lost id stays one of the lifetime's own.
function replaceLost(l: Lifetime): void {
  keysToPreds(l, l.copyId);
  // A proof may name the lost id's key, which another window may now take
  // or remove; under a doubt it would still read current. The last good
  // key is kept only while this lifetime still owns it.
  l.proof = null;
  if (l.lastGoodKey !== null && !l.owned.has(l.lastGoodKey)) l.lastGoodKey = null;
  l.take?.abort();
  l.take = null;
  l.hold = null;
  l.copyId = newUuid();
  l.ids.add(l.copyId);
  l.idState = noLock ? "nolock" : "pending";
  tick(l.id);
  requestAllocator(l);
}

// ---------------------------------------------------------------------------
// Allocators per load, and names taken one at a time.

/// A fresh allocator for one load of a pumped tab, asked for before the load installs.
export interface AllocatorLease {
  /// F: a fresh id minted for this load; `chan:copy:F` is requested at once (never blocking the caller).
  readonly id: string;
  /// The load installed. F becomes the lifetime's copy id, keeping its history and generation. A prior allocator that was held is retired with its hold (its protected key stays owned until a proved successor names it in `preds` and its exact bytes are removed and observed absent; then its hold is released). A prior allocator whose take is still pending is aborted, never parked. With `discarded`, the prior load's unconfirmed queue under the prior allocator was thrown away by an explicit reload: its protected key is removed under its retired hold, and if that fails with no successor naming the key in `preds`, the prior allocator's spent record is proved through `discarded.upTo` (written under its hold).
  commit(discarded: { upTo: number } | null): void;
  /// The load failed, was superseded or its install was refused: F's request is withdrawn or its grant released; nothing else changes.
  cancel(): void;
}

/// Leases not yet committed or cancelled, by lifetime: the lifetime's end cancels them.
const openLeases = new Map<string, Set<Lease>>();

function forgetLease(lease: Lease): void {
  const set = openLeases.get(lease.lifetime);
  set?.delete(lease);
  if (set?.size === 0) openLeases.delete(lease.lifetime);
}

function addLoose(lifetime: string, id: string): void {
  const set = looseIds.get(lifetime) ?? new Set<string>();
  set.add(id);
  looseIds.set(lifetime, set);
}

class Lease implements AllocatorLease {
  #state: "open" | "committed" | "cancelled" = "open";
  #hold: Hold | null = null;
  #take: AbortController | null = null;

  constructor(
    readonly id: string,
    readonly lifetime: string,
  ) {}

  ask(locks: PageLocks): void {
    const take = new AbortController();
    this.#take = take;
    locks.take(copyLockName(this.id), this, { signal: take.signal }).then(
      (hold) => {
        if (this.#take === take) this.#take = null;
        if (!hold) return;
        if (this.#state === "open" && !noLock) {
          this.#hold = hold;
          return;
        }
        const l = this.#state === "committed" ? lifetimes.get(this.lifetime) : undefined;
        if (l === undefined) {
          hold.release();
          return;
        }
        if (l.take === take) l.take = null;
        allocatorGranted(l, this.id, hold);
      },
      () => {
        if (this.#take === take) this.#take = null;
      },
    );
  }

  commit(discarded: { upTo: number } | null): void {
    if (this.#state !== "open") return;
    this.#state = "committed";
    forgetLease(this);
    if (!lifetimes.has(this.lifetime)) startUntracked();
    const l = lifetimes.get(this.lifetime);
    if (l === undefined || l.ended) {
      this.#letGo();
      if (!installed) addLoose(this.lifetime, this.id);
      return;
    }
    const prior = l.copyId;
    rotate(l, this.id, this.#hold, this.#take);
    this.#hold = null;
    this.#take = null;
    l.escape = null;
    l.escaped = null;
    // The load's replica replaced the one the pump before served: no caller of that pump waits on a name any more, and the names an escape set aside for that replica go.
    for (const w of l.wants.values()) w.granted = [];
    l.waiting.clear();
    releaseEscaped(l);
    if (discarded !== null) discardPrior(l, prior, discarded.upTo);
    settleRetired(l);
    settleWants(l);
    fireGranted(l);
    writeTrigger(l);
  }

  cancel(): void {
    if (this.#state !== "open") return;
    this.#state = "cancelled";
    forgetLease(this);
    this.#letGo();
  }

  #letGo(): void {
    this.#take?.abort();
    this.#take = null;
    this.#hold?.release();
    this.#hold = null;
  }
}

/// Mints F for a load of the tab of `lifetime` and asks for its lock at once, starting the lifetime first if the tracking effect has not reached its tab. On a page without Web Locks F is a private id with no lock, owned as soon as it is committed.
export function leaseAllocator(lifetime: string): AllocatorLease {
  if (!lifetimes.has(lifetime)) startUntracked();
  const lease = new Lease(newUuid(), lifetime);
  const set = openLeases.get(lifetime) ?? new Set<Lease>();
  set.add(lease);
  openLeases.set(lifetime, set);
  const locks = pageLockManager();
  if (locks !== null) lease.ask(locks);
  return lease;
}

/// The prior load's unconfirmed queue under `prior` was thrown away: its keys go, a protected one under `prior`'s retired hold (none while a doubt is armed). A protected key that stays could still let a claimer resume the thrown-away run, so `prior`'s numbers through `upTo` are owed as spent under its hold (`settleOwed`), tried at once and again until the key reads gone or the record is proved.
function discardPrior(l: Lifetime, prior: string, upTo: number): void {
  for (const [key, entry] of [...l.owned]) {
    const parts = parseCopyKey(key);
    if (!parts || parts.id !== prior) continue;
    if (!doubtArmed() && removeOwned(l, key, entry.value)) {
      forgetOwned(l, key);
      continue;
    }
    if (parts.gen !== null || !heldBy(l, prior) || pageLockManager() === null) continue;
    l.owed.set(key, { id: prior, upTo: Math.max(upTo, l.owed.get(key)?.upTo ?? 0) });
  }
  settleOwed(l);
}

/// `key` left storage: it is no longer owned, superseded, proved or the last good one.
function forgetOwned(l: Lifetime, key: string): void {
  l.owned.delete(key);
  l.preds.delete(key);
  if (l.proof?.key === key) l.proof = null;
  if (l.lastGoodKey === key) l.lastGoodKey = null;
}

const OWED_RETRY_MS = 30_000;

/// Tries each spent record a thrown-away queue still owes. One whose key reads gone, or that its hold now removes, is settled; one whose key the tab's current copy names while the tab still needs it waits for that copy to go, since a later copy of this history names the key as long as one is needed; any other is written under its id's hold, and settled once proved. Nothing is tried under an armed doubt or without the id's hold; while any is owed, it is tried again in 30 s.
function settleOwed(l: Lifetime): void {
  if (l.owed.size === 0) return;
  if (!doubtArmed() && pageLockManager() !== null) {
    for (const [key, o] of [...l.owed]) {
      const read = readKey(key);
      if ("error" in read) continue;
      const entry = l.owned.get(key);
      if (read.raw === null || (entry !== undefined && removeOwned(l, key, entry.value))) {
        forgetOwned(l, key);
        l.owed.delete(key);
        continue;
      }
      if (!heldBy(l, o.id) || namedBySuccessor(l, key)) continue;
      const written = writeSpent(o.id, o.upTo);
      if (written === "proved" || written === "unavailable") l.owed.delete(key);
    }
  }
  if (l.owed.size > 0 && l.owedTimer === null && !l.ended) {
    l.owedTimer = setTimeout(() => {
      l.owedTimer = null;
      settleOwed(l);
      settleRetired(l);
    }, OWED_RETRY_MS);
  }
}

/// Whether the tab's current copy names `key` as superseded, read back, while the tab still needs a copy: a clean settle would remove that copy, and the key would then be named by none.
function namedBySuccessor(l: Lifetime, key: string): boolean {
  const tab = tabOf(l);
  if (l.proof === null || l.proof.key === key || !l.preds.has(key) || tab === null) return false;
  return needsCopy(tab) && provedCurrent(l, tab, true);
}

/// A fresh allocator in the middle of a load (the last number, a lost lock): F2 is minted and its lock asked for, the allocator it replaces is retired as a commit retires it, and F2 is answered. Until the tab's replica takes F2, every later call answers F2 again: a caller that could not use it (a repair whose record or store failed, a built write the engine refused) and asks again moves the lifetime no further from its replica. Null when the lifetime is not tracked, a close fences or covers it, or a doubt is armed.
export function freshAllocator(lifetime: string): string | null {
  if (!lifetimes.has(lifetime)) startUntracked();
  const l = lifetimes.get(lifetime);
  if (l === undefined) {
    if (installed) return null;
    const id = newUuid();
    addLoose(lifetime, id);
    return id;
  }
  if (l.ended || isWriteFenced(l.id) || closeBarrier?.covers(l.id) === true || doubtArmed()) return null;
  if (l.fresh !== null && l.fresh === l.copyId && !replicaTook(l, l.fresh)) return l.fresh;
  const id = newUuid();
  rotate(l, id, null, null);
  requestAllocator(l);
  l.fresh = id;
  // The caller moves the replica onto the id once it has it: the copy is written after that.
  queueMicrotask(() => writeTrigger(l));
  return id;
}

/// Whether the tab's replica numbers under `id`, or did.
function replicaTook(l: Lifetime, id: string): boolean {
  const r = replicaOfLifetime(l);
  return r !== null && (r.clientId === id || r.held.has(id));
}

/// Whether this page holds `id` for the tab of `lifetime` with no doubt armed: its allocator once granted, a retired allocator it still holds, or a name it took through `wantName`; a name an escape set aside is none of these, though its hold is kept. On a page without Web Locks, true for the lifetime's own private allocators only.
export function ownsName(lifetime: string, id: string): boolean {
  const l = lifetimes.get(lifetime);
  if (pageLockManager() === null) {
    if (l !== undefined) return id === l.copyId || l.retired.has(id);
    return looseIds.get(lifetime)?.has(id) ?? false;
  }
  if (l === undefined || l.ended || doubtArmed()) return false;
  return heldBy(l, id) || (l.wants.get(id)?.hold ?? null) !== null;
}

/// Whether the tab of `lifetime` may number edits now: its allocator is granted, the page holds the id its replica numbers under (an allocator it retired counts, a name an escape set aside does not), and no doubt is armed. Always on a page without Web Locks.
export function numberingAllowed(lifetime: string): boolean {
  if (pageLockManager() === null) return true;
  const l = lifetimes.get(lifetime);
  if (l === undefined || l.ended || doubtArmed() || !heldBy(l, l.copyId)) return false;
  const r = replicaOfLifetime(l);
  return r === null || heldBy(l, r.clientId);
}

/// Asks for `id` for the tab of `lifetime` and calls `granted` once, when the page owns it. The allocator and a retired allocator are the lifetime's already: `granted` waits for their grant alone. A name an escape set aside is refused: nothing is asked and `granted` is never called. Any other name is taken exclusively, with one request per name however many callers want it, one name waited for at a time, and none while the lifetime holds another such name: it is given back by `releaseName`, at its loss, at the lifetime's end, and once the tab's replica no longer acts under it.
export function wantName(lifetime: string, id: string, granted: () => void): void {
  const l = lifetimes.get(lifetime);
  if (l === undefined || l.ended) {
    if (ownsName(lifetime, id)) queueMicrotask(granted);
    return;
  }
  if (l.escapedNames.has(id)) return;
  if (pageLockManager() === null || id === l.copyId || l.retired.has(id)) {
    const list = l.waiting.get(id) ?? [];
    list.push(granted);
    l.waiting.set(id, list);
    queueMicrotask(() => fireGranted(l));
    return;
  }
  let w = l.wants.get(id);
  if (w === undefined) {
    w = { id, hold: null, take: null, granted: [], record: false };
    l.wants.set(id, w);
  }
  w.granted.push(granted);
  if (w.hold !== null) queueMicrotask(() => fireGranted(l));
  else settleWants(l);
}

/// Gives `id` back for the tab of `lifetime`, or withdraws its request; a lost id whose spent record is still to prove stays wanted for that. A resumed claim's hold goes too, its key left to whoever takes the id next and named by every later copy until it is seen gone.
export function releaseName(lifetime: string, id: string): void {
  const l = lifetimes.get(lifetime);
  if (l === undefined) return;
  l.waiting.delete(id);
  if (l.claimed.has(id) && l.retired.has(id)) {
    keysToPreds(l, id);
    l.retired.get(id)?.release();
    l.retired.delete(id);
    l.claimed.delete(id);
    l.ids.delete(id);
    tick(l.id);
    return;
  }
  const w = l.wants.get(id);
  if (w === undefined) return;
  w.granted = [];
  if (w.record) return;
  l.wants.delete(id);
  w.take?.abort();
  w.hold?.release();
  tick(l.id);
  settleWants(l);
}

/// Tells every caller waiting on a name `l` owns now. A wait on an allocator `l` moved off before its grant ends unanswered: nothing will grant it.
function fireGranted(l: Lifetime): void {
  if (l.ended) return;
  for (const [id, list] of [...l.waiting]) {
    if (id !== l.copyId && !l.retired.has(id)) {
      l.waiting.delete(id);
      continue;
    }
    if (!ownsName(l.id, id)) continue;
    l.waiting.delete(id);
    for (const granted of list) granted();
  }
  for (const w of l.wants.values()) {
    if (w.hold === null || w.granted.length === 0 || !ownsName(l.id, w.id)) continue;
    for (const granted of w.granted.splice(0)) granted();
  }
}

/// Drops the loss evidence of ids the tab's lineage no longer names, then gives back each name that owes no record, that no caller waits for and that the tab does not act under, held or still asked for, proves the records still owed under names held, and asks for the next name wanted.
function settleWants(l: Lifetime): void {
  if (l.ended || l.wants.size === 0) return;
  const r = replicaOfLifetime(l);
  if (r !== null) dropSettledLost(l, r);
  const acting = r === null ? null : actingIds(r);
  for (const w of [...l.wants.values()]) {
    if (w.record || w.granted.length > 0) continue;
    if ((w.hold !== null || w.take !== null) && acting?.has(w.id)) continue;
    w.take?.abort();
    w.take = null;
    w.hold?.release();
    l.wants.delete(w.id);
    tick(l.id);
  }
  if (!doubtArmed() && pageLockManager() !== null) {
    // A record owed for a resumed claim's id is proved under the hold the lifetime keeps for it.
    for (const w of [...l.wants.values()]) if (w.record && (w.hold !== null || heldBy(l, w.id))) proveLost(l, w);
  }
  advanceWants(l);
}

/// Asks for the first name `l` wants and does not hold, unless a request of its own is out, it holds another such name, a doubt is armed, or the page has no lock manager.
function advanceWants(l: Lifetime): void {
  const locks = pageLockManager();
  if (l.ended || locks === null || doubtArmed()) return;
  const wants = [...l.wants.values()];
  if (wants.some((w) => w.take !== null || w.hold !== null)) return;
  const next = wants.find((w) => (w.record || w.granted.length > 0) && !heldBy(l, w.id));
  if (next === undefined) return;
  const take = new AbortController();
  next.take = take;
  tick(l.id);
  locks.take(copyLockName(next.id), next, { signal: take.signal }).then(
    (hold) => {
      if (next.take === take) next.take = null;
      if (!hold) return;
      if (l.ended || l.wants.get(next.id) !== next || noLock) {
        hold.release();
        return;
      }
      next.hold = hold;
      tick(l.id);
      // Under a doubt the grant may already be another's; the doubt's end acts on it.
      if (doubtArmed()) return;
      if (next.record) proveLost(l, next);
      fireGranted(l);
      settleWants(l);
    },
    () => {
      if (next.take === take) next.take = null;
      tick(l.id);
    },
  );
}

/// Under the lost id's own grant, proves its spent record through the highest number the tab's lineage gives it, so no copy of its run is pushed again; its loss evidence then clears and the next copy goes without it. A refused write is tried again at the next settle.
function proveLost(l: Lifetime, w: Want): void {
  const r = replicaOfLifetime(l);
  const entry = r === null ? undefined : lineageOf(r).find((e) => e.id === w.id);
  if (entry !== undefined) {
    const written = writeSpent(w.id, entry.upTo);
    if (written !== "proved" && written !== "unavailable") return;
  }
  w.record = false;
  const before = l.unverifiedLost.length;
  l.unverifiedLost = l.unverifiedLost.filter((x) => x.id !== w.id);
  // The stored copy still names the loss: its envelope is no longer the one a write would store.
  if (l.unverifiedLost.length !== before) l.proof = null;
  tick(l.id);
  writeTrigger(l);
}

/// Loss evidence of an id the replica's lineage no longer names is dropped, with the record its name was wanted for: nothing of its run is left to push.
function dropSettledLost(l: Lifetime, r: Replica): void {
  if (l.unverifiedLost.length === 0 && ![...l.wants.values()].some((w) => w.record)) return;
  const named = new Set(lineageOf(r).map((e) => e.id));
  const kept = l.unverifiedLost.filter((x) => named.has(x.id));
  if (kept.length !== l.unverifiedLost.length) l.unverifiedLost = kept;
  for (const w of l.wants.values()) if (!named.has(w.id)) w.record = false;
}

/// Proves `id`'s numbers through `upTo` spent (`writeSpent`), only while the tab of `lifetime` owns `id`; otherwise false, with nothing written. A store the page may not use at all waives the record: no copy this page writes can be read by another page either. A page without Web Locks writes no record and is never held back by one: no other page can carry what its private ids numbered.
export function proveSpentHeld(lifetime: string, id: string, upTo: number): boolean {
  if (!ownsName(lifetime, id)) return false;
  if (pageLockManager() === null) return true;
  const written = writeSpent(id, upTo);
  return written === "proved" || written === "unavailable";
}

/// The copy a claim resumed: the key it read under its hold, the generation and bytes it found there, and the loss evidence its envelope carried.
export interface ClaimedSource {
  readonly key: string;
  readonly gen: number;
  readonly value: string;
  readonly unverifiedLost: readonly LostRef[];
}

/// The tab of `lifetime` resumed the copy of `id` it claimed: the lifetime keeps the claim's hold, so the page owns `id` for it (`ownsName`) and its pump attaches and pushes the inherited run under it, until no queued run, unproved retirement or attachment under `id` is left and its key is gone; `releaseName`, a loss and the lifetime's end let it go sooner.
///
/// With `source`, the claimed key is the lifetime's to remove under that hold, and only once a later write of its own is proved; every copy it writes names the key until it is seen gone. The loss evidence the claimed copy carried goes on in the lifetime's copies until each id's spent record is proved under its own grant, and every queued run it names, or whose spent record covers a queued number or cannot be read, is distrusted: the page that lost it may have sent it.
export function adoptClaimHold(lifetime: string, id: string, hold: Hold, source: ClaimedSource | null = null): void {
  const l = lifetimes.get(lifetime);
  if (l === undefined || l.ended || noLock || id === l.copyId) {
    hold.release();
    return;
  }
  const prior = l.retired.get(id) ?? null;
  if (prior !== null && prior !== hold) prior.release();
  l.retired.set(id, hold);
  l.claimed.add(id);
  l.ids.add(id);
  if (source !== null) {
    l.owned.set(source.key, { gen: source.gen, value: source.value });
    l.awaitingSuccessor.add(source.key);
  }
  const tab = tabOf(l);
  const bound = tab === null ? null : replicaOfTab(tab);
  if (bound !== null) {
    const r = bound.hub.replica();
    const named = new Set(lineageOf(r).map((e) => e.id));
    for (const lost of source?.unverifiedLost ?? []) {
      if (!named.has(lost.id) || l.unverifiedLost.some((x) => x.id === lost.id)) continue;
      l.unverifiedLost.push({ id: lost.id, key: lost.key, gen: lost.gen });
      const w = l.wants.get(lost.id) ?? { id: lost.id, hold: null, take: null, granted: [], record: false };
      w.record = true;
      l.wants.set(lost.id, w);
    }
    const first = new Map<string, number>();
    for (const u of queueOf(r)) if (!first.has(u.client)) first.set(u.client, u.seq);
    const suspect = [...first].filter(([qid, seq]) => l.unverifiedLost.some((x) => x.id === qid) || spentCovers(qid, seq)).map(([qid]) => qid);
    if (suspect.length > 0) bound.hub.applyStep(distrust(r, suspect));
  }
  tick(l.id);
  fireGranted(l);
  settleWants(l);
}

/// Whether storage says some number of `id` at or above `seq` was spent already, or cannot say.
function spentCovers(id: string, seq: number): boolean {
  const read = readSpent(id);
  return read.state === "unreadable" || (read.state === "spent" && read.record.upTo >= seq);
}

const lostListeners = new Set<(names: ReadonlySet<string>) => void>();

/// Listens for names the wake check found no longer this page's.
export function onLocksLost(listener: (names: ReadonlySet<string>) => void): () => void {
  lostListeners.add(listener);
  return () => lostListeners.delete(listener);
}

function onLost(names: readonly string[]): void {
  const lost = new Set(names);
  for (const listener of lostListeners) listener(lost);
  for (const l of [...lifetimes.values()]) {
    if (!loseNames(l, lost)) continue;
    writeTrigger(l);
    for (const listener of lifetimeListeners) listener("lost", l.id);
  }
}

/// What `l` lost of `lost`. A retired allocator's protected keys are left to whoever holds it now and stay named in `preds`. A lost allocator is replaced. For a pumped tab every lost id keeps what it numbered under its own id: input held unnumbered goes under the lost allocator first, the replica moves to the fresh one, each lost id with queued work is distrusted even where its key looks intact, and each lost id the lineage still names is carried as loss evidence in every copy until its spent record is proved under its own grant, one name at a time.
function loseNames(l: Lifetime, lost: ReadonlySet<string>): boolean {
  const lostIds: string[] = [];
  // A name an escape set aside stays refused; only its hold is gone.
  for (const [id, hold] of l.escapedNames) if (hold !== null && lost.has(copyLockName(id))) l.escapedNames.set(id, null);
  for (const id of [...l.retired.keys()]) {
    if (!lost.has(copyLockName(id))) continue;
    l.retired.delete(id);
    l.claimed.delete(id);
    keysToPreds(l, id);
    // Its key is its new holder's now: no record is written under a hold the page lost.
    for (const [key, o] of [...l.owed]) if (o.id === id) l.owed.delete(key);
    lostIds.push(id);
  }
  for (const w of l.wants.values()) {
    if (w.hold === null || !lost.has(copyLockName(w.id))) continue;
    w.hold = null;
    lostIds.push(w.id);
  }
  const lostAllocator = lost.has(copyLockName(l.copyId)) ? l.copyId : null;
  if (lostAllocator === null && lostIds.length === 0) return false;
  const tab = tabOf(l);
  const bound = tab === null ? null : replicaOfTab(tab);
  if (bound !== null && lostAllocator !== null) {
    const r = bound.hub.replica();
    if (r.clientId === lostAllocator && r.heldInput !== null) bound.hub.applyStep(numberHeldInput(r));
  }
  if (lostAllocator !== null) {
    replaceLost(l);
    lostIds.push(lostAllocator);
  }
  if (bound !== null) loseReplicaIds(l, bound.hub, lostIds, lostAllocator);
  settleWants(l);
  return true;
}

function loseReplicaIds(l: Lifetime, hub: Mirror, ids: readonly string[], lostAllocator: string | null): void {
  let r = hub.replica();
  const lost = ids.filter((id) => r.held.has(id));
  if (lostAllocator !== null && r.clientId === lostAllocator) {
    hub.applyStep(rekeyReplica(r, l.copyId, lost));
    r = hub.replica();
  }
  const queued = new Set(queueOf(r).map((u) => u.client));
  const withWork = lost.filter((id) => queued.has(id));
  if (withWork.length > 0) {
    hub.applyStep(distrust(r, withWork));
    r = hub.replica();
  }
  const named = new Set(lineageOf(r).map((e) => e.id));
  for (const id of lost) {
    if (!named.has(id)) continue;
    l.ids.add(id);
    if (!l.unverifiedLost.some((x) => x.id === id)) {
      l.unverifiedLost.push({ id, key: l.lastProtected?.key ?? null, gen: l.lastProtected?.gen ?? null });
    }
    const w = l.wants.get(id) ?? { id, hold: null, take: null, granted: [], record: false };
    w.record = true;
    l.wants.set(id, w);
  }
  tick(l.id);
}

/// The browser took back a hold it had granted (a page it put in the
/// back/forward cache, whose request it rejects at the wake): the name is
/// lost as a wake check would find it, and a check settles the rest.
function onRevoked(name: string): void {
  if (noLock) return;
  onLost([name]);
  pageLife?.check();
}

/// The doubt ended: each tab writes its copy in its normal form (its doubt keys go once that is proved), its proof read against storage, since another window may have removed its key while this page slept unseen; or, if it stopped needing one while the doubt held removals back, removes its keys and drops its proof now. Names granted or wanted while it held are acted on now.
function onDoubtEnded(): void {
  for (const l of [...lifetimes.values()]) {
    l.doubtId = null;
    tick(l.id);
    const tab = tabOf(l);
    if (tab && !needsCopy(tab)) removeOwnCopy(l);
    else writeTrigger(l, true);
    fireGranted(l);
    settleWants(l);
  }
  for (const listener of lifetimeListeners) listener("doubt-ended", "");
}

/// The manager refused in a way that proves nothing: it is asked nothing more, the doubt it armed ends, and every lifetime moves to a page-private id whose copies are written unprotected. Retired allocators and taken names are let go, their keys left to whoever holds them. A pumped tab with nothing of its allocator left to settle moves its replica to the private id, so it keeps syncing; one with work under ids it can no longer prove waits.
function onLockFailure(failure: LockManagerFailure): void {
  if (noLock) return;
  console.warn("[chan] recovery copies: the lock manager failed; copies are kept without locks", failure.cause);
  noLock = true;
  lockFailed = true;
  failedLifeGen = (pageLife?.lifeGen ?? 0) + 1;
  pageLife = null;
  pageLocks = null;
  for (const l of [...lifetimes.values()]) {
    // The manager's word on these holds is no longer trusted; their keys stay, and no spent record is written under them.
    l.hold = null;
    for (const id of [...l.retired.keys()]) keysToPreds(l, id);
    l.retired.clear();
    l.claimed.clear();
    l.wants.clear();
    l.waiting.clear();
    for (const id of l.escapedNames.keys()) l.escapedNames.set(id, null);
    l.owed.clear();
    if (l.owedTimer !== null) clearTimeout(l.owedTimer);
    l.owedTimer = null;
    // A proof under the ended doubt or of a protected key proves nothing
    // now, and a doubt id names no doubt.
    l.proof = null;
    l.doubtId = null;
    const prior = l.copyId;
    replaceLost(l);
    const tab = tabOf(l);
    const bound = tab === null ? null : replicaOfTab(tab);
    if (bound !== null) {
      const r = bound.hub.replica();
      if (r.clientId === prior && queueOf(r).length === 0 && r.heldInput === null && unprovedRetirements(r).length === 0) {
        bound.hub.applyStep(rekeyReplica(r, l.copyId, [prior]));
      }
    }
    writeTrigger(l);
  }
  for (const listener of lifetimeListeners) listener("lock-failed", "");
}

/// The lifetimes of the layout's file tabs, started and ended as tabs open
/// and close. A move keeps the lifetime; a reopen starts a new one.
function trackLifetimes(): void {
  $effect(() => {
    const tabs = host?.openFileTabs() ?? [];
    const open = new Map<string, FileTab>();
    for (const t of tabs) open.set(t.tabLifetimeId, t);
    untrack(() => {
      for (const [id, t] of open) {
        const l = lifetimes.get(id);
        if (!l) startLifetime(t);
        else l.tabId = t.id;
      }
      for (const l of [...lifetimes.values()]) if (!open.has(l.id)) endLifetime(l);
    });
  });
}

/// Every live lifetime with its tab, in start order.
export function lifetimeTabs(): Array<{ lifetime: string; order: number; tab: FileTab }> {
  const out: Array<{ lifetime: string; order: number; tab: FileTab }> = [];
  for (const l of lifetimes.values()) {
    const tab = tabOf(l);
    if (tab) out.push({ lifetime: l.id, order: l.order, tab });
  }
  return out.sort((a, b) => a.order - b.order);
}

/// Keys a live lifetime of this page owns: never offered here.
export function ownedByThisPage(key: string): boolean {
  for (const l of lifetimes.values()) if (l.owned.has(key)) return true;
  return false;
}

/// Whether the tab's shared editor is mid-input, so a whole-text Restore
/// must wait.
export function tabBusy(tabId: string): boolean {
  return host?.busy(tabId) ?? false;
}

/// The tab of `lifetime`, while it lives.
export function tabOfLifetime(lifetime: string): FileTab | null {
  const l = lifetimes.get(lifetime);
  return l ? tabOf(l) : null;
}

// ---------------------------------------------------------------------------
// Status and on-demand stores.

/// The copy status of the tab of `lifetime`, read reactively.
export function copyStatus(lifetime: string): CopyStatus {
  void statusTicks.get(lifetime);
  const l = lifetimes.get(lifetime);
  if (!l) {
    // A read before the lifetime starts runs again once it does.
    void lifetimeEpoch;
    return NO_STATUS;
  }
  const tab = tabOf(l);
  if (!tab) return NO_STATUS;
  const needed = needsCopy(tab);
  const current = provedCurrent(l, tab, false);
  const escaped = !current && escapeCovers(l, tab);
  const proved = current || escaped;
  const input = uncaptured.has(l.id);
  return {
    needed,
    stored: proved && !input,
    proved,
    pending: needed && !proved && (l.timer !== null || copyPathOf(tab.path) === null),
    form: current ? l.proof!.form : escaped ? "text" : null,
    failure: l.failure ?? (input ? "input" : null),
    suspended: [...l.wants.values()].some((w) => w.take !== null),
  };
}

/// `copyStatus` for the tab `tabId`.
export function copyStatusForTab(tabId: string): CopyStatus {
  const tab = host?.tabById(tabId);
  return tab ? copyStatus(tab.tabLifetimeId) : NO_STATUS;
}

/// Starts the lifetime of each open file tab the tracking effect has not
/// reached yet (a tab opened in this turn), so a store now does not skip it.
function startUntracked(): void {
  if (!installed) return;
  for (const t of untrack(() => host?.openFileTabs() ?? [])) {
    if (!lifetimes.has(t.tabLifetimeId)) startLifetime(t);
  }
}

/// Store the copy of `lifetime` now if it needs one and the stored one does
/// not match, verifying the stored bytes; synchronous, no network. A fenced
/// lifetime stores nothing and answers its status as it stands.
export function storeCopyNow(lifetime: string): CopyStatus {
  if (!lifetimes.has(lifetime)) startUntracked();
  const l = lifetimes.get(lifetime);
  if (!l) return NO_STATUS;
  if (isWriteFenced(l.id)) return untrack(() => copyStatus(lifetime));
  if (uncaptured.has(l.id)) holdLifetime(l);
  const tab = tabOf(l);
  if (!tab) return NO_STATUS;
  if (needsCopy(tab) && !escapeCovers(l, tab) && !provedCurrent(l, tab, true)) {
    cancelTimer(l);
    writeCopy(l, tab);
  }
  return untrack(() => copyStatus(lifetime));
}

/// `storeCopyNow` for the tab `tabId`.
export function storeCopyNowForTab(tabId: string): CopyStatus {
  const tab = host?.tabById(tabId);
  return tab ? storeCopyNow(tab.tabLifetimeId) : NO_STATUS;
}

/// A copy of a tab's text that no lifetime owns: its key and the bytes proved there.
export interface RetainedCopy {
  readonly key: string;
  readonly value: string;
}

/// Stores the text `tab` shows now as a copy of its own, for text the tab is about to give up while the person was told it stays available: a fresh id and history under that id's immutable key, which no lock protects, read back before it counts. For a pumped tab it holds T with the whole lineage of the tab's replica and the lifetime's loss evidence, as an escape copy does, so a Restore of it anywhere first proves spent every run its text may carry. No lifetime owns it or names it, so nothing the tab's lifetime does later removes or supersedes it: not the clean settle after the tab takes other text, a close's discard, or a later write. The 7-day sweep at app load does. Its id counts as the tab's lifetime's own while that lifetime lives, so this page offers it nowhere until the tab closes; another window, the next load of the page, and this page after the close do. Null, with nothing left stored, where it could not be proved, or where a close discarded the lifetime's copies.
export function retainCopy(tab: FileTab): RetainedCopy | null {
  if (isWriteFenced(tab.tabLifetimeId)) return null;
  const path = copyPathOf(tab.path);
  if (!path) return null;
  const l = lifetimes.get(tab.tabLifetimeId);
  const id = newUuid();
  const { key, value } = ownTextCopy(path, id, textOf(tab), lineageFields(l, replicaOfTab(tab)?.hub.replica() ?? null));
  if (put(key, value) !== null) {
    removeKey(key);
    return null;
  }
  l?.ids.add(id);
  return { key, value };
}

/// Stores `text`, the side of a question its answer does not keep, as a copy of its own: `kind: "not-chosen"`, a fresh id and history under that id's immutable key, which no lock protects, read back before it counts. It is no lifetime's own, so every tab of its path offers it, the answering tab's included, until a Restore or Discard of it or the 7-day sweep at app load. Null, with nothing left stored, where it could not be proved or a close discarded the tab's copies.
export function storeAlternative(tab: FileTab, text: string, lineage: readonly { id: string; upTo: number }[]): RetainedCopy | null {
  if (isWriteFenced(tab.tabLifetimeId)) return null;
  const path = copyPathOf(tab.path);
  if (!path) return null;
  const id = newUuid();
  const key = copyKey(path, id, 1);
  const value = encodeCopy({
    format: 2,
    kind: "not-chosen",
    root: path.root,
    draft: path.draft,
    part: path.part,
    id,
    history: newUuid(),
    gen: 1,
    preds: [],
    writtenAt: Date.now(),
    lock: false,
    lineage: lineage.map((e) => ({ id: e.id, upTo: e.upTo })),
    unverifiedLost: [],
    text,
  });
  if (put(key, value) !== null) {
    removeKey(key);
    return null;
  }
  return { key, value };
}

/// Whether storage holds exactly `value` at `key`.
function holdsBytes(key: string, value: string): boolean {
  const read = readKey(key);
  return "raw" in read && read.raw === value;
}

/// The way out for a tab that waits on another window: its text kept as a copy of its own, so the tab may let its names go and load the file afresh.
///
/// It proves a fresh text copy of T under an immutable key, with a history of its own and the tab's whole lineage, that no lifetime owns, so every tab of its path offers it, this one included. Then, under each name the tab holds, it proves that name's spent record through the lineage's number for it, so a Restore of the copy anywhere needs no name this tab kept; removes the tab's protected copies under their own holds; and sets every name aside (`escapeNames`), the tab moving to a fresh allocator that its next load replaces. The names keep their holds until that load installs, since the tab's replica still numbers under one until then, but the tab acts under none of them: nothing more is numbered, pushed or asked for under a name whose record is proved. "waiting" while a record cannot be written yet (an allocator not yet granted, an armed doubt, a root not yet known): the copy stays proved, and the next call reuses it while the tab's text and lineage stay as they were. A refusal names why nothing was let go. It never offers to send the waiting edits anyway.
export function keepTextAsCopy(lifetime: string): "kept" | "waiting" | CopyFailure {
  const l = lifetimes.get(lifetime);
  const tab = l === undefined ? null : tabOf(l);
  if (l === undefined || tab === null || isWriteFenced(l.id)) return "error";
  const path = copyPathOf(tab.path);
  if (path === null) return "waiting";
  const r = replicaOfTab(tab)?.hub.replica() ?? null;
  const text = r === null ? tab.content : replicaText(r);
  const { lineage, unverifiedLost } = lineageFields(l, r);
  const spelled = JSON.stringify(lineage);
  const kept = l.escape;
  if (kept === null || kept.text !== text || kept.lineage !== spelled || !holdsBytes(kept.key, kept.value)) {
    const { key, value } = ownTextCopy(path, newUuid(), text, { lineage, unverifiedLost });
    const refusal = put(key, value);
    if (refusal !== null) {
      removeKey(key);
      l.failure = refusal;
      tick(l.id);
      return refusal;
    }
    // An earlier escape of other text is superseded by this one.
    if (kept !== null) removeKey(kept.key);
    l.escape = { key, value, text, lineage: spelled };
  }
  if (doubtArmed()) return "waiting";
  if (pageLockManager() !== null) {
    for (const e of lineage) {
      if (e.id === l.copyId && l.idState === "pending") return "waiting";
      if (!ownsName(l.id, e.id)) continue;
      const written = writeSpent(e.id, e.upTo);
      if (written === "proved" || written === "unavailable") continue;
      return written === "quota" ? "quota" : "error";
    }
  }
  for (const [key, entry] of [...l.owned]) {
    const parts = parseCopyKey(key);
    if (!parts || parts.gen !== null || !heldBy(l, parts.id)) continue;
    if (removeHeldKey(key, entry.value)) {
      l.owned.delete(key);
      l.preds.delete(key);
    }
  }
  escapeNames(l);
  l.escaped = text;
  l.escape = null;
  l.failure = null;
  replaceLost(l);
  return "kept";
}

/// Sets aside every name `l` holds or asks for, once an escape proved what they numbered: their protected keys are left to whoever takes the ids next and stay named by later copies until seen gone; each hold is kept, so no other window takes an id the tab's replica may still number under; requests still out are withdrawn. None of them counts as owned, takes a number or is asked for again (`ownsName`, `numberingAllowed`, `wantName`) until the next load installs or the lifetime ends.
function escapeNames(l: Lifetime): void {
  for (const id of l.retired.keys()) keysToPreds(l, id);
  keysToPreds(l, l.copyId);
  l.take?.abort();
  l.take = null;
  l.escapedNames.set(l.copyId, l.hold);
  l.hold = null;
  for (const [id, hold] of l.retired) l.escapedNames.set(id, hold);
  l.retired.clear();
  l.claimed.clear();
  for (const w of l.wants.values()) {
    w.take?.abort();
    l.escapedNames.set(w.id, w.hold);
  }
  l.wants.clear();
  l.waiting.clear();
  tick(l.id);
}


export interface StoreAllResult {
  allCopiesStored: boolean;
  failures: Array<{ lifetime: string; failure: CopyFailure }>;
}

/// Stores every needed copy whose stored bytes do not prove the tab's text,
/// and reports what is not kept. A fenced lifetime is skipped: its copies
/// were discarded on purpose, so none is missing.
export function storeAllCopiesNow(): StoreAllResult {
  const failures: StoreAllResult["failures"] = [];
  startUntracked();
  for (const l of [...lifetimes.values()]) {
    if (isWriteFenced(l.id)) continue;
    if (uncaptured.has(l.id)) holdLifetime(l);
    const tab = tabOf(l);
    if (!tab || !needsCopy(tab)) continue;
    if (!escapeCovers(l, tab) && !provedCurrent(l, tab, true)) {
      cancelTimer(l);
      writeCopy(l, tab);
    }
    const status = untrack(() => copyStatus(l.id));
    if (!status.stored) failures.push({ lifetime: l.id, failure: status.failure ?? "error" });
  }
  return { allCopiesStored: failures.length === 0, failures };
}

/// The flush before a page may go: each mounted editor's hold (input read,
/// nothing sent), Svelte's pending updates, then every copy stored. No
/// await and no network. A fenced lifetime's editor is not held: no copy
/// of it is stored.
export function flushEditsToRecovery(): StoreAllResult {
  const tabIds = host?.flushTabIds() ?? [];
  for (const tabId of tabIds) {
    const tab = host!.tabById(tabId);
    if (tab && isWriteFenced(tab.tabLifetimeId)) continue;
    noteInputHold(tabId, host!.holdEdits(tabId));
  }
  try {
    flushSync();
  } catch (error) {
    console.error("[chan] recovery copies: flushSync during the hide flush failed", error);
  }
  return storeAllCopiesNow();
}

/// The flush before a deliberate leave or a real unload: the hide flush,
/// then each tab's last push, a throw caught per tab. A tab whose edits a
/// close discarded, or whose editors the close barrier covers, pushes
/// nothing: the close decides what of it leaves.
export function flushEditsBeforeLeave(): void {
  flushEditsToRecovery();
  for (const tabId of host?.flushTabIds() ?? []) {
    const lifetime = host!.tabById(tabId)?.tabLifetimeId;
    if (lifetime !== undefined && (isWriteFenced(lifetime) || closeBarrier?.covers(lifetime))) continue;
    try {
      host!.sendEdits(tabId);
    } catch (error) {
      console.error("[chan] recovery copies: a tab's last push before leaving failed", error);
    }
  }
}

// ---------------------------------------------------------------------------
// A close's discard.

/// One lifetime a close may discard, read when the page freezes for it.
export interface VerifiedTarget {
  tabId: string;
  tabLifetimeId: string;
  localEditRevision: number;
  /// The lifetime's copy id, or null while its lifetime has not started
  /// here.
  copyId: string | null;
  /// The key its proof names now, or null.
  storageKey: string | null;
  /// The generation of its latest write.
  revision: number;
}

export interface DiscardResult {
  tabLifetimeId: string;
  status: "success" | "failure";
  error?: string;
}

export interface DiscardCommit {
  aborted: "stale" | "in-doubt" | "not-frozen" | null;
  results: DiscardResult[];
}

/// The file tab the layout holds for `lifetime` now, whether or not its
/// lifetime has started here.
function openTabOf(lifetime: string): FileTab | null {
  return untrack(() => host?.openFileTabs() ?? []).find((t) => t.tabLifetimeId === lifetime) ?? null;
}

/// What a close names of one lifetime's copy.
export type CopyFields = Pick<VerifiedTarget, "copyId" | "storageKey" | "revision">;

/// The copy fields of `lifetime` as they stand: its copy id (null while its
/// lifetime has not started here), the key its proof names only while that
/// proof names what the open tab would store now (its text, path and key
/// form, as the status reads them), and the generation of its latest proved
/// write (0 before the first). It writes nothing, reads no storage and
/// records no read, so a close may read them between a discard's read and
/// its commit without changing what the commit accepts.
export function copyFieldsOf(lifetime: string): CopyFields {
  const l = lifetimes.get(lifetime);
  if (l === undefined) return { copyId: null, storageKey: null, revision: 0 };
  const tab = openTabOf(lifetime);
  const proved = tab !== null && untrack(() => provedCurrent(l, tab, false));
  return { copyId: l.copyId, storageKey: proved ? l.proof!.key : null, revision: l.gen };
}

/// The lifetimes the latest `prepareDiscard` returned, with the operation it
/// read them for. A commit removes no lifetime its own operation did not
/// read, so targets read for an older close, or a lifetime a later read
/// dropped, never go under this one's freeze.
let preparedRead: { operationId: string; lifetimes: ReadonlySet<string> } | null = null;

/// The targets of those `ids` whose tabs are open, read for `operationId`:
/// only these can be committed under it, until the next read replaces them.
/// It writes, removes and fences nothing.
export function prepareDiscard(operationId: string, ids: readonly string[]): VerifiedTarget[] {
  const out: VerifiedTarget[] = [];
  for (const id of ids) {
    const tab = openTabOf(id);
    if (!tab) continue;
    out.push({ tabId: tab.id, tabLifetimeId: id, localEditRevision: localEditRevision(id), ...copyFieldsOf(id) });
  }
  preparedRead = { operationId, lifetimes: new Set(out.map((t) => t.tabLifetimeId)) };
  return out;
}

/// Removes every key `l` owns (its proved key, superseded keys left to remove, doubt keys), each read back gone, a protected one under the hold of its own id (the allocator's, or a retired allocator's, whose hold then goes), and forgets what it proved. A protected key of an id `l` no longer holds is not among them: it belongs to that id's holder. Returns why a key stayed, or null.
function discardOwned(l: Lifetime): string | null {
  try {
    for (const [key, entry] of [...l.owned]) {
      if (!removeOwned(l, key, entry.value)) return "not-removed";
      l.owned.delete(key);
      l.preds.delete(key);
      if (l.proof?.key === key) l.proof = null;
      if (l.lastGoodKey === key) l.lastGoodKey = null;
    }
    settleRetired(l);
    return null;
  } finally {
    tick(l.id);
  }
}

/// Removes the copies of a close's targets, all of them or none. Nothing is
/// touched unless the page is frozen for this operation and document
/// (`"not-frozen"`), no doubt is armed (`"in-doubt"`), every target is one
/// this operation's latest `prepareDiscard` returned, and since that read no
/// person's edit landed on the page and every target's tab is still open
/// (`"stale"`). A copy id or generation that moved without the person (a
/// store, a re-key, a doubt copy) is no change: what goes is what each
/// lifetime owns now. Every target is fenced before the first removal; a
/// removal storage refuses lifts the fences and stores every copy again
/// before returning, so the page leaves the call unfenced and protected.
export function commitDiscard(
  operationId: string,
  documentId: string,
  expectedDocumentEditRevision: number,
  targets: readonly VerifiedTarget[],
): DiscardCommit {
  const frozen = closeBarrier?.frozenFor() ?? null;
  if (frozen === null || frozen.operationId !== operationId || frozen.documentId !== documentId) {
    return { aborted: "not-frozen", results: [] };
  }
  if (doubtArmed()) return { aborted: "in-doubt", results: [] };
  if (pageEditRevision !== expectedDocumentEditRevision) return { aborted: "stale", results: [] };
  const read = preparedRead?.operationId === operationId ? preparedRead.lifetimes : null;
  if (targets.some((t) => !read?.has(t.tabLifetimeId))) return { aborted: "stale", results: [] };
  for (const t of targets) {
    if (!openTabOf(t.tabLifetimeId) || localEditRevision(t.tabLifetimeId) !== t.localEditRevision) {
      return { aborted: "stale", results: [] };
    }
  }
  for (const t of targets) discardFence.set(t.tabLifetimeId, operationId);
  const results: DiscardResult[] = [];
  let failed = false;
  for (const t of targets) {
    // Past a failure nothing more is removed: every copy is stored again.
    if (failed) {
      results.push({ tabLifetimeId: t.tabLifetimeId, status: "failure", error: "not-attempted" });
      continue;
    }
    const l = lifetimes.get(t.tabLifetimeId);
    const error = l ? discardOwned(l) : null;
    if (error === null) {
      results.push({ tabLifetimeId: t.tabLifetimeId, status: "success" });
    } else {
      failed = true;
      results.push({ tabLifetimeId: t.tabLifetimeId, status: "failure", error });
    }
  }
  if (failed) {
    clearDiscardFences(operationId, targets.map((t) => t.tabLifetimeId));
    storeAllCopiesNow();
  }
  return { aborted: null, results };
}

// ---------------------------------------------------------------------------
// Storage events from other windows.

const keyListeners = new Set<(key: string | null) => void>();

/// Listens for changes other windows make to recovery keys (`null`: the
/// store was cleared).
export function onRecoveryKeyChange(listener: (key: string | null) => void): () => void {
  keyListeners.add(listener);
  return () => keyListeners.delete(listener);
}

function onStorage(event: Event): void {
  const { key, newValue, storageArea } = event as StorageEvent;
  const s = store();
  if (storageArea && storageArea !== s) return;
  if (key !== null && !key.startsWith(RECOVERY_PREFIX)) return;
  if (key === null) rescanLedger();
  else if (newValue === null) ledgerDelete(key);
  else ledgerSet(key, copyUnits(key, newValue));
  for (const l of lifetimes.values()) {
    const p = l.proof;
    if (!p || (key !== null && key !== p.key) || (key !== null && newValue === p.value)) continue;
    l.proof = null;
    tick(l.id);
    writeTrigger(l);
  }
  for (const listener of keyListeners) listener(key);
}

// ---------------------------------------------------------------------------
// App-load sweep.

/// At app load: the ledger, and the 7-day TTL by class. A protected key is
/// removed only under an `ifAvailable` hold of its id, only while a re-read
/// finds the same old value, and only when no arm came between the ask and
/// the grant (a grant during a doubt, or across one, removes nothing); an
/// unprotected key by its exact key; legacy, foreign and unreadable values
/// never. Then the spent records (`sweepSpent`), only when every key read.
function sweepAtLoad(now: number): void {
  rescanLedger();
  const listed = walkKeys();
  let complete = listed.complete;
  const named = new Set<string>();
  for (const key of listed.keys) {
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const read = readKey(key);
    if (!("raw" in read)) complete = false;
    if (!("raw" in read) || read.raw === null) continue;
    for (const id of idsNamedIn(read.raw)) named.add(id);
    const c = classifyStored(key, read);
    const envelope = c.class === "valid" ? c.value : c.class === "unchecked" ? c.envelope : null;
    if (!envelope || now - envelope.writtenAt <= COPY_TTL_MS) continue;
    const parts = parseCopyKey(key);
    if (!parts) continue;
    if (parts.gen !== null) {
      removeKey(key);
      continue;
    }
    const locks = pageLockManager();
    if (!locks) continue;
    const raw = read.raw;
    const owner = {};
    const gen = lifeGen();
    void locks.take(copyLockName(parts.id), owner, { ifAvailable: true }).then((hold) => {
      if (!hold) return;
      try {
        if (!doubtArmed() && !noLock && lifeGen() === gen) removeHeldKey(key, raw);
      } finally {
        hold.release();
      }
    });
  }
  if (complete) sweepSpent(now, named);
}

/// Every id a stored copy names: its own, its lineage's, its loss evidence's, and its replica's held ids and queued clients. Read loosely, so a copy this version cannot check still keeps the records it names.
function idsNamedIn(raw: string): string[] {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return [];
  }
  const out: string[] = [];
  const record = (x: unknown): Record<string, unknown> | null =>
    typeof x === "object" && x !== null && !Array.isArray(x) ? (x as Record<string, unknown>) : null;
  const add = (x: unknown): void => {
    if (typeof x === "string") out.push(x);
  };
  const v = record(parsed);
  if (v === null) return out;
  add(v.id);
  for (const list of [v.lineage, v.unverifiedLost]) {
    if (Array.isArray(list)) for (const e of list) add(record(e)?.id);
  }
  const copy = record(v.copy);
  if (copy !== null) {
    add(copy.clientId);
    const held = record(copy.held);
    if (held !== null) out.push(...Object.keys(held));
    if (Array.isArray(copy.queue)) for (const u of copy.queue) add(record(u)?.client);
  }
  return out;
}

/// At app load, after a scan of the copies that read every key: a spent record older than 30 days goes only when every record read too, no stored copy names its id, and the page takes the id's lock as no other holds it. The record is read again under that lock and removed only while it still holds the bytes listed, and the lock is given back. A record whose run a copy may still carry is kept.
function sweepSpent(now: number, named: ReadonlySet<string>): void {
  const locks = pageLockManager();
  const records = spentRecords();
  if (locks === null || records === null) return;
  for (const record of records) {
    if (now - record.writtenAt <= SPENT_TTL_MS || named.has(record.id)) continue;
    const listed = readKey(record.key);
    if (!("raw" in listed) || listed.raw === null) continue;
    const raw = listed.raw;
    const gen = lifeGen();
    void locks.take(copyLockName(record.id), {}, { ifAvailable: true }).then((hold) => {
      if (!hold) return;
      try {
        if (doubtArmed() || noLock || lifeGen() !== gen) return;
        const again = readKey(record.key);
        if ("raw" in again && again.raw === raw) removeKey(record.key);
      } finally {
        hold.release();
      }
    });
  }
}

// ---------------------------------------------------------------------------
// The lifecycle handler.

let installed = false;
/// A `pagehide` that may keep the page armed the doubt in this hide.
let armedByPagehide = false;

/// Installs the module once, from the app root: the lock layer, the
/// lifetimes of the layout's tabs, the app-load sweep, the storage listener
/// and the single lifecycle handler. Returns its teardown.
export function installRecoveryCopies(page: Window = window): () => void {
  if (installed) return () => {};
  installed = true;
  if (lockManager && !noLock) {
    pageLocks = new PageLocks(lockManager, onLockFailure, onRevoked);
    // A failed manager's page life is let go but may still answer a check it
    // started, or a revocation of its own lock: nothing it says then counts.
    pageLife = new PageLife(lockManager, pageLocks, SESSION_ID, {
      lost: (names) => {
        if (!noLock) onLost(names);
      },
      doubtEnded: () => {
        if (!noLock) onDoubtEnded();
      },
      failed: onLockFailure,
    });
    pageLife.start();
  }
  sweepAtLoad(Date.now());
  const stopEffects = $effect.root(() => trackLifetimes());
  const doc = page.document;

  const hide = (): void => {
    flushEditsToRecovery();
  };
  const arm = (): void => {
    pageLife?.arm();
  };
  const wake = (): void => {
    for (const l of lifetimes.values()) if (uncaptured.has(l.id)) writeTrigger(l);
    pageLife?.check();
  };
  const onVisibility = (): void => {
    if (doc.visibilityState === "hidden") hide();
    else wake();
  };
  const onPagehide = (event: Event): void => {
    if ((event as PageTransitionEvent).persisted) {
      hide();
      arm();
      armedByPagehide = true;
    } else {
      flushEditsBeforeLeave();
    }
  };
  const onFreeze = (): void => {
    hide();
    arm();
  };
  const onBeforeUnload = (): void => {
    flushEditsBeforeLeave();
  };
  const onPageshow = (event: Event): void => {
    if ((event as PageTransitionEvent).persisted && !armedByPagehide) arm();
    armedByPagehide = false;
    wake();
  };
  const onFocus = (): void => {
    pageLife?.check();
  };

  doc.addEventListener("visibilitychange", onVisibility);
  doc.addEventListener("freeze", onFreeze);
  doc.addEventListener("resume", wake);
  page.addEventListener("pagehide", onPagehide);
  page.addEventListener("pageshow", onPageshow);
  page.addEventListener("beforeunload", onBeforeUnload);
  page.addEventListener("focus", onFocus);
  page.addEventListener("storage", onStorage);
  return () => {
    doc.removeEventListener("visibilitychange", onVisibility);
    doc.removeEventListener("freeze", onFreeze);
    doc.removeEventListener("resume", wake);
    page.removeEventListener("pagehide", onPagehide);
    page.removeEventListener("pageshow", onPageshow);
    page.removeEventListener("beforeunload", onBeforeUnload);
    page.removeEventListener("focus", onFocus);
    page.removeEventListener("storage", onStorage);
    stopEffects();
    for (const l of [...lifetimes.values()]) endLifetime(l);
    installed = false;
  };
}
