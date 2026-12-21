/// Recovery copies of the text an open file tab may hold alone.
///
/// Each open life of a file tab (its `tabLifetimeId`) has one writer here and
/// one copy id, minted per lifetime, whose Web Lock (`chan:copy:<id>`) the
/// page asks for when the lifetime starts and keeps until it ends. A copy is
/// written under its protected key (`chan:recovery:<path>:<id>`) only while
/// the page holds that lock and no doubt is armed; before the grant, during a
/// doubt and in a page without Web Locks it is written under an immutable key
/// of its own generation (`...:<id>~<gen>`). Every write is read back into a
/// proof that binds the key, the path, the key form and the text, so a tab
/// counts as stored only while what it shows is what storage holds. A write
/// that cannot be kept says why, on the tab.
///
/// A copy names in `preds` every key of its history it supersedes until that
/// key is seen gone, so a reader never offers a superseded key even when its
/// removal failed or belongs to another page. Nothing here deletes a key by a
/// comparison of clocks, an id suffix, a storage event or a read failure;
/// the 7-day TTL at app load is the only age rule.
///
/// The page's sleep is watched through `PageLife`: a `pagehide` that may keep
/// the page and a `freeze` arm a doubt after the hide's flush, and a wake
/// check settles it; a copy id the page lost while asleep is replaced, and
/// the copy is written again under the new one.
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
  type StorageRefusal,
} from "./recoveryCodec";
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
  /// The proved form; every copy this page writes is its text.
  form: "full" | "text" | null;
  /// Why the last write kept nothing, or "input" while the editor holds
  /// input it could not read; cleared by the next proved write.
  failure: CopyFailure | null;
  /// Edits that wait on another window (never set by a text copy).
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
}

let host: RecoveryHost | null = null;

export function registerRecoveryHost(next: RecoveryHost): void {
  host = next;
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

function storedKeys(): string[] {
  const s = store();
  if (!s) return [];
  const keys: string[] = [];
  try {
    for (let i = 0; i < s.length; i++) {
      const key = s.key(i);
      if (key !== null) keys.push(key);
    }
  } catch {
    // A store that refuses the walk leaves what it listed.
  }
  return keys;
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

/// Copy ids this page minted: their copies are never claimed or offered here.
const ownIds = new Set<string>();

export function isOwnCopyId(id: string): boolean {
  return ownIds.has(id);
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
}

interface Lifetime {
  readonly id: string;
  tabId: string;
  /// Start order among this page's lifetimes.
  readonly order: number;
  copyId: string;
  idState: "pending" | "held" | "nolock";
  hold: Hold | null;
  take: AbortController | null;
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

/// The key form a write of `l` uses now: protected while its id is held
/// and no doubt is armed.
function protectedNow(l: Lifetime): boolean {
  return l.idState === "held" && !doubtArmed();
}

/// Whether `l`'s proof names what a write would store now: the same path,
/// key form, copy id and text, and (when `verify`) bytes storage still holds.
/// Under an armed doubt the tab's last proved key stands for the key a write
/// would use, since nothing protected may be written then.
function provedCurrent(l: Lifetime, tab: FileTab, verify: boolean): boolean {
  const p = l.proof;
  if (!p || p.text !== tab.content) return false;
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

/// Writes `l`'s copy now. Returns whether a proof of the tab's current text
/// stands after it.
function writeCopy(l: Lifetime, tab: FileTab): boolean {
  const path = copyPathOf(tab.path);
  if (!path) return false;
  const doubt = doubtArmed();
  const lock = protectedNow(l);
  let id = l.copyId;
  if (doubt) {
    if (l.doubtId === null) {
      l.doubtId = newUuid();
      ownIds.add(l.doubtId);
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
  const value = encodeCopy({
    format: 2,
    kind: "text",
    root: path.root,
    draft: path.draft,
    part: path.part,
    id,
    history,
    gen,
    preds: [...preds].map(([k, g]) => ({ key: k, gen: g })),
    writtenAt: Date.now(),
    lock,
    lineage: [],
    unverifiedLost: [],
    text: tab.content,
  });
  const refusal = put(key, value);
  if (refusal) {
    l.failure = refusal;
    l.proof = null;
    tick(l.id);
    return false;
  }
  l.gen = gen;
  l.history = history;
  l.failure = null;
  l.proof = { key, copyId: id, prefix: copyPathPrefix(path), lock, text: tab.content, value };
  l.lastGoodKey = key;
  l.owned.set(key, { gen, value });
  l.preds = preds;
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

/// Removes every key `l` owns but its proved one and its last good one:
/// protected keys of its held id under that hold, unprotected keys by their
/// exact key. Nothing is removed while a doubt is armed, or while a discard
/// fences the lifetime (its discard removed what it owned). A removal that
/// fails stays owned and is tried again at the next write, a clean settle
/// and the close.
function removeSuperseded(l: Lifetime): void {
  if (doubtArmed() || isWriteFenced(l.id)) return;
  for (const [key, entry] of [...l.owned]) {
    if (key === l.proof?.key || key === l.lastGoodKey) continue;
    if (removeOwned(l, key, entry.value)) {
      l.owned.delete(key);
      l.preds.delete(key);
    }
  }
}

/// Whether `l` may remove `key` itself: an unprotected key by its exact key,
/// a protected key only under its held id.
function mayRemove(l: Lifetime, key: string): boolean {
  const parts = parseCopyKey(key);
  if (!parts) return false;
  return parts.gen !== null || (parts.id === l.copyId && l.idState === "held" && l.hold !== null);
}

function removeOwned(l: Lifetime, key: string, value: string): boolean {
  if (!mayRemove(l, key)) return false;
  return parseCopyKey(key)?.gen === null ? removeHeldKey(key, value) : removeKey(key);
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
/// end, a storage event): a tab with uncaptured input is held again first.
/// With `verify`, a proof counts only while storage still holds its bytes.
/// A fenced lifetime is left alone.
function writeTrigger(l: Lifetime, verify = false): void {
  if (l.ended || isWriteFenced(l.id)) return;
  if (uncaptured.has(l.id)) holdLifetime(l);
  const tab = tabOf(l);
  if (!tab) return;
  if (needsCopy(tab)) {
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
    history: null,
    gen: 0,
    owned: new Map(),
    preds: new Map(),
    proof: null,
    lastGoodKey: null,
    failure: null,
    doubtId: null,
    timer: null,
    ended: false,
    stop: () => {},
  };
  ownIds.add(l.copyId);
  lifetimes.set(l.id, l);
  lifetimeEpoch += 1;
  requestKept(l);
  let wasNeeded = false;
  l.stop = $effect.root(() => {
    $effect(() => {
      const t = host?.tabById(l.tabId) ?? null;
      if (!t || t.tabLifetimeId !== l.id) return;
      const needed = needsCopy(t);
      void t.content;
      void t.path;
      void workspace.info?.root;
      untrack(() => {
        if (needed) {
          wasNeeded = true;
          if (!provedCurrent(l, t, false)) schedule(l);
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

function endLifetime(l: Lifetime): void {
  l.ended = true;
  l.stop();
  cancelTimer(l);
  l.take?.abort();
  l.take = null;
  removeSuperseded(l);
  l.hold?.release();
  l.hold = null;
  lifetimes.delete(l.id);
  lifetimeEpoch += 1;
  uncaptured.delete(l.id);
  statusTicks.delete(l.id);
  for (const listener of lifetimeListeners) listener("ended", l.id);
}

/// Asks for `l`'s copy id lock and keeps it for the lifetime.
function requestKept(l: Lifetime): void {
  const locks = pageLockManager();
  if (!locks) {
    l.idState = "nolock";
    return;
  }
  const copyId = l.copyId;
  const take = new AbortController();
  l.take = take;
  locks.take(copyLockName(copyId), l, { signal: take.signal }).then(
    (hold) => {
      if (l.take === take) l.take = null;
      if (!hold) return;
      if (l.ended || l.copyId !== copyId || noLock) {
        hold.release();
        return;
      }
      l.hold = hold;
      l.idState = "held";
      tick(l.id);
      // A copy written while the id was pending is written again under its
      // protected key, and the unprotected one goes once that is proved.
      writeTrigger(l);
    },
    () => {
      if (l.take === take) l.take = null;
    },
  );
}

/// Replaces `l`'s copy id: the page lost it, or lost its locks. The lost
/// id's key stays for its new holder and stays named in `preds`.
function rekey(l: Lifetime): void {
  for (const [key, entry] of [...l.owned]) {
    const parts = parseCopyKey(key);
    if (parts && parts.gen === null && parts.id === l.copyId) {
      l.owned.delete(key);
      l.preds.set(key, entry.gen);
    }
  }
  // A proof may name the lost id's key, which another window may now take
  // or remove; under a doubt it would still read current. The last good
  // key is kept only while this lifetime still owns it.
  l.proof = null;
  if (l.lastGoodKey !== null && !l.owned.has(l.lastGoodKey)) l.lastGoodKey = null;
  l.take?.abort();
  l.take = null;
  l.hold = null;
  l.copyId = newUuid();
  ownIds.add(l.copyId);
  l.idState = noLock ? "nolock" : "pending";
  tick(l.id);
  requestKept(l);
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
  for (const l of lifetimes.values()) {
    if (!lost.has(copyLockName(l.copyId))) continue;
    rekey(l);
    writeTrigger(l);
    for (const listener of lifetimeListeners) listener("lost", l.id);
  }
}

/// The browser took back a hold it had granted (a page it put in the
/// back/forward cache, whose request it rejects at the wake): the name is
/// lost as a wake check would find it, and a check settles the rest.
function onRevoked(name: string): void {
  if (noLock) return;
  onLost([name]);
  pageLife?.check();
}

/// The doubt ended: each tab writes its copy in its normal form (its doubt
/// keys go once that is proved), its proof read against storage, since
/// another window may have removed its key while this page slept unseen;
/// or, if it stopped needing one while the doubt held removals back,
/// removes its keys and drops its proof now.
function onDoubtEnded(): void {
  for (const l of lifetimes.values()) {
    l.doubtId = null;
    tick(l.id);
    const tab = tabOf(l);
    if (tab && !needsCopy(tab)) removeOwnCopy(l);
    else writeTrigger(l, true);
  }
  for (const listener of lifetimeListeners) listener("doubt-ended", "");
}

/// The manager refused in a way that proves nothing: it is asked nothing
/// more, the doubt it armed ends, and every lifetime moves to a
/// page-private id whose copies are written unprotected.
function onLockFailure(failure: LockManagerFailure): void {
  if (noLock) return;
  console.warn("[chan] recovery copies: the lock manager failed; copies are kept without locks", failure.cause);
  noLock = true;
  lockFailed = true;
  failedLifeGen = (pageLife?.lifeGen ?? 0) + 1;
  pageLife = null;
  pageLocks = null;
  for (const l of lifetimes.values()) {
    // The manager's word on this hold is no longer trusted; its key stays.
    l.hold = null;
    // A proof under the ended doubt or of a protected key proves nothing
    // now, and a doubt id names no doubt.
    l.proof = null;
    l.doubtId = null;
    rekey(l);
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
  const proved = provedCurrent(l, tab, false);
  const input = uncaptured.has(l.id);
  return {
    needed,
    stored: proved && !input,
    proved,
    pending: needed && !proved && (l.timer !== null || copyPathOf(tab.path) === null),
    form: proved ? "text" : null,
    failure: l.failure ?? (input ? "input" : null),
    suspended: false,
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
  if (needsCopy(tab) && !provedCurrent(l, tab, true)) {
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

/// A copy of a tab's text that no lifetime owns: its key and the bytes
/// proved there.
export interface RetainedCopy {
  readonly key: string;
  readonly value: string;
}

/// Stores the text `tab` shows now as a copy of its own, for text the tab is
/// about to give up while the person was told it stays available: a fresh id
/// and history under that id's immutable key, which no lock protects, read
/// back before it counts. No lifetime owns it or names it, so nothing the
/// tab's lifetime does later removes or supersedes it: not the clean settle
/// after the tab takes other text, a close's discard, or a later write. The
/// 7-day sweep at app load does. Its id is this page's, so this page offers
/// it nowhere, as with every copy this page writes; another window and the
/// next load of the page do. Null, with nothing left stored, where it could
/// not be proved, or where a close discarded the lifetime's copies.
export function retainCopy(tab: FileTab): RetainedCopy | null {
  if (isWriteFenced(tab.tabLifetimeId)) return null;
  const path = copyPathOf(tab.path);
  if (!path) return null;
  const id = newUuid();
  ownIds.add(id);
  const gen = 1;
  const key = copyKey(path, id, gen);
  const value = encodeCopy({
    format: 2,
    kind: "text",
    root: path.root,
    draft: path.draft,
    part: path.part,
    id,
    history: newUuid(),
    gen,
    preds: [],
    writtenAt: Date.now(),
    lock: false,
    lineage: [],
    unverifiedLost: [],
    text: tab.content,
  });
  if (put(key, value) !== null) {
    removeKey(key);
    return null;
  }
  return { key, value };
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
    if (!provedCurrent(l, tab, true)) {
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

/// Removes every key `l` owns (its proved key, superseded keys left to
/// remove, doubt keys), each read back gone, and forgets what it proved. A
/// protected key of an id `l` no longer holds is not among them: it belongs
/// to that id's holder. Returns why a key stayed, or null.
function discardOwned(l: Lifetime): string | null {
  try {
    for (const [key, entry] of [...l.owned]) {
      if (!removeOwned(l, key, entry.value)) return "not-removed";
      l.owned.delete(key);
      l.preds.delete(key);
      if (l.proof?.key === key) l.proof = null;
      if (l.lastGoodKey === key) l.lastGoodKey = null;
    }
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
/// never.
function sweepAtLoad(now: number): void {
  rescanLedger();
  for (const key of storedKeys()) {
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const read = readKey(key);
    if (!("raw" in read) || read.raw === null) continue;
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
