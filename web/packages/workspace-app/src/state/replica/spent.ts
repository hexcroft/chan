/// Spent records: the highest number under a client id that may never be
/// pushed again, kept in local storage beside the recovery copies (outside
/// their prefix, so no scan of copies classifies or prunes one). A replica
/// retires or distrusts a run only once its record is proved, so a copy
/// restored after a crash cannot replay the run under the same numbers.

import { SPENT_PREFIX } from "../recoveryCodec";

export interface SpentRecord {
  format: 2;
  id: string;
  /// Every number under `id` up to this one is spent.
  upTo: number;
  /// When the record was written, in milliseconds since the epoch.
  writtenAt: number;
}

/// What storage holds for an id. `unreadable` is a read that threw or a
/// value that is not this id's record; it covers nothing and may not be
/// overwritten, since what it bounded is unknown.
export type SpentRead =
  | { state: "absent" }
  | { state: "unreadable" }
  | { state: "spent"; record: SpentRecord };

/// The store a record lives in: `localStorage` unless the caller names one.
/// Reaching `localStorage` can itself throw where the page may not use it.
function storeOf(storage: Storage | undefined): Storage | null {
  if (storage !== undefined) return storage;
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

function isBound(n: unknown): n is number {
  return typeof n === "number" && Number.isSafeInteger(n) && n >= 0;
}

/// The record stored for `id`, read as `readSpent` reads it.
function parseSpent(id: string, raw: string): SpentRecord | null {
  let o: unknown;
  try {
    o = JSON.parse(raw);
  } catch {
    return null;
  }
  if (typeof o !== "object" || o === null || Array.isArray(o)) return null;
  const { format, id: named, upTo, writtenAt } = o as Record<string, unknown>;
  if (format !== 2 || named !== id || !isBound(upTo)) return null;
  if (typeof writtenAt !== "number" || !Number.isFinite(writtenAt)) return null;
  return { format, id, upTo, writtenAt };
}

/// The fields in one order, so one record always stores the same bytes.
function encodeSpent(r: SpentRecord): string {
  return JSON.stringify({ format: r.format, id: r.id, upTo: r.upTo, writtenAt: r.writtenAt });
}

export function readSpent(id: string, storage?: Storage): SpentRead {
  const store = storeOf(storage);
  if (store === null) return { state: "unreadable" };
  let raw: string | null;
  try {
    raw = store.getItem(SPENT_PREFIX + id);
  } catch {
    return { state: "unreadable" };
  }
  if (raw === null) return { state: "absent" };
  const record = parseSpent(id, raw);
  return record === null ? { state: "unreadable" } : { state: "spent", record };
}

/// Whether storage now proves every number under `id` through `upTo`
/// spent. A stored bound at or above `upTo` already proves it and is kept;
/// a lower one is raised, and the write counts only once it reads back
/// byte for byte. Any refusal, quota included, or an existing record that
/// cannot be read answers false, and the caller keeps its run as it is.
export function proveSpent(id: string, upTo: number, storage?: Storage): boolean {
  if (!isBound(upTo)) return false;
  const store = storeOf(storage);
  if (store === null) return false;
  const existing = readSpent(id, store);
  if (existing.state === "unreadable") return false;
  if (existing.state === "spent" && existing.record.upTo >= upTo) return true;
  const written = encodeSpent({ format: 2, id, upTo, writtenAt: Date.now() });
  try {
    store.setItem(SPENT_PREFIX + id, written);
    return store.getItem(SPENT_PREFIX + id) === written;
  } catch {
    return false;
  }
}
