/// Persistent per-file caret index.
///
/// Remembers the last caret position (doc offsets) per file so reopening a
/// file -- via a wiki/mention link or a backlink -- lands the caret where you
/// left it instead of at document top. An explicit user open (File-Tree /
/// File-Browser / create / duplicate / `cs open`) deliberately overrides this
/// and lands at top (see OpenFileOptions.landAtTop).
///
/// Keyed on the workspace root plus the file's workspace-relative path, NOT
/// the in-memory tab id (tab ids are regenerated per load), mirroring
/// editorBuffer.ts. A distinct prefix and a small cap keep this from starving
/// the editor-buffer hang-recovery store within the WebView origin's
/// localStorage quota.
///
/// Best-effort: storage-unavailable, quota, or a missing/malformed entry all
/// fall back to top silently.
///
/// localStorage SSR-safety: every entry point gates on
/// `typeof localStorage !== "undefined"` so unit tests (vitest node env) and
/// SSR builds no-op instead of throwing.

import { storageKeyPart } from "../api/fileIdentity";
import { workspace } from "./workspace.svelte";
import { isStorageAvailable } from "./storage";

const CARET_INDEX_PREFIX = "chan:caret-index:";
/// A draft's caret is kept under a prefix of its own, keyed by the parts of
/// its identity, so no key holds a draft's marked path and no workspace
/// file's key can equal a draft's.
const CARET_DRAFT_PREFIX = "chan:caret-index-draft:";
/// 30-day TTL. Caret memory is worth keeping longer than the 7-day content
/// recovery buffer; a caret older than this is rarely still useful.
const MAX_CARET_AGE_MS = 30 * 24 * 60 * 60 * 1000;
/// 256KB total cap (oldest-first eviction). Entries are tens of bytes, so this
/// holds thousands of files while staying a tiny fraction of the origin quota
/// -- it cannot starve the 10MB editor-buffer store.
const MAX_CARET_BYTES = 256 * 1024;
/// Coalesce caret writes: setTabCaret fires on every selection change (each
/// keystroke / arrow), so debounce to avoid thrashing storage.
const CARET_WRITE_DEBOUNCE_MS = 400;

export interface CaretIndexEntry {
  from: number;
  to: number;
  /// Wall-clock ms of the last write; drives TTL and oldest-first eviction.
  updatedAt: number;
  /// Workspace-relative path, guarding against landing one file's caret in
  /// another that reused the storage key.
  path: string;
}

const STORAGE_PROBE_KEY = "__chan_caret_index_probe__";

/// The `prefix + root + ":"` namespace for the current workspace, or null when
/// no workspace is mounted yet (boot / SSR / tests). Scoping to the live root
/// keeps two workspaces with a same-relative-path file from sharing a caret
/// and keeps the bulk clear (`clearCaretsUnder`) confined to this workspace.
function caretKeyPrefix(): string | null {
  const root = workspace.info?.root;
  if (!root) return null;
  return `${CARET_INDEX_PREFIX}${root}:`;
}

function caretKey(path: string): string | null {
  const root = workspace.info?.root;
  if (!root) return null;
  const { draft, part } = storageKeyPart(path);
  return `${draft ? CARET_DRAFT_PREFIX : CARET_INDEX_PREFIX}${root}:${part}`;
}

function isCaretKey(key: string): boolean {
  return key.startsWith(CARET_INDEX_PREFIX) || key.startsWith(CARET_DRAFT_PREFIX);
}

/// A debounced write and the position it will write.
interface PendingWrite {
  readonly timer: ReturnType<typeof setTimeout>;
  readonly from: number;
  readonly to: number;
}

const pendingWrites = new Map<string, PendingWrite>();

/// Amortized eviction. This store is far smaller than the origin quota, so a
/// quota-exceeded write (which triggers a prune) is rarely how it hits its own
/// cap; sweep every Nth write so the 256KB cap is enforced proactively without
/// an app-load hook.
const PRUNE_EVERY_WRITES = 50;
let writesSincePrune = 0;

/// Record (debounced) the caret position for `path`. Coalesces rapid
/// selection changes; the latest position wins. No-ops when no workspace is
/// mounted or storage is unavailable.
export function recordCaret(path: string, from: number, to: number): void {
  const key = caretKey(path);
  if (key === null || !isStorageAvailable(STORAGE_PROBE_KEY)) return;
  const existing = pendingWrites.get(key);
  if (existing !== undefined) clearTimeout(existing.timer);
  const timer = setTimeout(() => {
    pendingWrites.delete(key);
    writeCaret(key, path, from, to);
  }, CARET_WRITE_DEBOUNCE_MS);
  pendingWrites.set(key, { timer, from, to });
}

function writeCaret(
  key: string,
  path: string,
  from: number,
  to: number,
): void {
  const entry: CaretIndexEntry = { from, to, updatedAt: Date.now(), path };
  try {
    localStorage.setItem(key, JSON.stringify(entry));
  } catch (e) {
    // Quota exceeded or other storage error. Prune-then-retry once; throwing
    // in the editor selection path or a tab's move is worse than losing a
    // caret.
    pruneCaretIndex();
    writesSincePrune = 0;
    try {
      localStorage.setItem(key, JSON.stringify(entry));
    } catch {
      console.warn("[chan] caretIndex: storage write failed", e);
    }
    return;
  }
  if (++writesSincePrune >= PRUNE_EVERY_WRITES) {
    writesSincePrune = 0;
    pruneCaretIndex();
  }
}

/// Read a file's remembered caret, or null when there is none / storage is
/// unavailable / the entry is malformed or stored for a different path.
export function readCaret(path: string): { from: number; to: number } | null {
  const key = caretKey(path);
  if (key === null || !isStorageAvailable(STORAGE_PROBE_KEY)) return null;
  let raw: string | null;
  try {
    raw = localStorage.getItem(key);
  } catch {
    // A store that takes a write and refuses a read has no caret to give: the file opens at top, and a tab that moves goes on moving.
    return null;
  }
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as Partial<CaretIndexEntry>;
    if (
      typeof parsed?.from !== "number" ||
      typeof parsed?.to !== "number" ||
      typeof parsed?.path !== "string" ||
      parsed.path !== path
    ) {
      dropCaret(key);
      return null;
    }
    return { from: parsed.from, to: parsed.to };
  } catch {
    dropCaret(key);
    return null;
  }
}

/// Removes the entry at `key` where the store lets it. One the store will not remove stays, a caret lost to the file it was kept for, which fails neither the open that read it nor the move that leaves it.
function dropCaret(key: string): void {
  try {
    localStorage.removeItem(key);
  } catch (e) {
    console.warn("[chan] caretIndex: storage remove failed", e);
  }
}

/// Cancel a pending debounced write for a storage key so a clear / rekey is
/// not immediately undone by an in-flight timer.
function cancelPending(key: string): void {
  const t = pendingWrites.get(key);
  if (t !== undefined) {
    clearTimeout(t.timer);
    pendingWrites.delete(key);
  }
}

/// Drop the caret entry for `path` and everything beneath it. `path` alone
/// covers a single-file delete; the `${path}/` prefix covers a directory
/// delete, mirroring the `underDeleted` predicate in the store's
/// settleDeleted.
export function clearCaretsUnder(path: string): void {
  const prefix = caretKeyPrefix();
  if (prefix === null || !isStorageAvailable(STORAGE_PROBE_KEY)) return;
  const dirPrefix = `${path}/`;
  const toRemove: string[] = [];
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i);
    if (!key || !key.startsWith(prefix)) continue;
    const p = key.slice(prefix.length);
    if (p === path || p.startsWith(dirPrefix)) toRemove.push(key);
  }
  for (const key of toRemove) {
    cancelPending(key);
    localStorage.removeItem(key);
  }
}

/// Moves the caret of the one file at `from` to `to`, for a tab that follows its file there. A write still debounced for `from` is cancelled, so its timer cannot bring `from`'s entry back, and its position, else the one stored for `from`, goes to `to`'s key, unless a write is pending there or `keepTo` says another open tab is at `to`, whose caret stays. Nothing under `from` moves: each file of a folder moves its own, and a caret no open tab follows stays where it is, since nothing can tell whether a file at its path now is the one it was kept for.
///
/// It runs inside a tab's move, ahead of the move's path and recovery copy, so nothing the store throws leaves it: a store that is full, refuses a read or will not remove loses the caret, never the move.
export function rekeyCaret(from: string, to: string, keepTo = false): void {
  const fromKey = caretKey(from);
  const toKey = caretKey(to);
  if (fromKey === null || toKey === null) return;
  const pending = pendingWrites.get(fromKey);
  // Whatever the store says: a store that is full now may take the timer's write later, which would put `from`'s entry back after the tab left it.
  cancelPending(fromKey);
  if (!isStorageAvailable(STORAGE_PROBE_KEY)) return;
  const pos = pending === undefined ? readCaret(from) : { from: pending.from, to: pending.to };
  dropCaret(fromKey);
  if (pos === null || keepTo || pendingWrites.has(toKey)) return;
  writeCaret(toKey, to, pos.from, pos.to);
}

/// Eviction sweep over this store's prefix only (never touches the editor
/// buffer store). Runs at app load and on a
/// quota-exceeded write retry. Two passes: TTL, then oldest-first size cap.
/// Returns the number of evicted entries. A store that fails partway keeps
/// what the sweep had not reached and answers 0: the sweep runs from a caret
/// write, which throws to no one, a tab's move included.
export function pruneCaretIndex(): number {
  if (!isStorageAvailable(STORAGE_PROBE_KEY)) return 0;
  try {
    return sweepCaretIndex();
  } catch (e) {
    console.warn("[chan] caretIndex: storage sweep failed", e);
    return 0;
  }
}

function sweepCaretIndex(): number {
  const now = Date.now();
  const entries: Array<{ key: string; updatedAt: number; bytes: number }> = [];
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i);
    if (!key || !isCaretKey(key)) continue;
    const raw = localStorage.getItem(key);
    if (!raw) continue;
    try {
      const parsed = JSON.parse(raw) as Partial<CaretIndexEntry>;
      if (typeof parsed?.updatedAt !== "number") continue;
      entries.push({ key, updatedAt: parsed.updatedAt, bytes: raw.length });
    } catch {
      entries.push({ key, updatedAt: 0, bytes: raw.length });
    }
  }
  let evicted = 0;
  for (const e of entries) {
    if (now - e.updatedAt > MAX_CARET_AGE_MS) {
      localStorage.removeItem(e.key);
      evicted += 1;
    }
  }
  const remaining = entries.filter((e) => now - e.updatedAt <= MAX_CARET_AGE_MS);
  let totalBytes = remaining.reduce((sum, e) => sum + e.bytes, 0);
  if (totalBytes <= MAX_CARET_BYTES) return evicted;
  remaining.sort((a, b) => a.updatedAt - b.updatedAt);
  for (const e of remaining) {
    if (totalBytes <= MAX_CARET_BYTES) break;
    localStorage.removeItem(e.key);
    totalBytes -= e.bytes;
    evicted += 1;
  }
  return evicted;
}
