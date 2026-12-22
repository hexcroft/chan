/// Spent records: the highest number under a client id that may never be pushed again, kept in local storage beside the recovery copies (outside their prefix, so no scan of copies classifies or prunes one). A replica retires or distrusts a run only once its record is proved, so a copy restored after a crash cannot replay the run under the same numbers.

import { classifyStorageError, SPENT_PREFIX } from "../recoveryCodec";

/// How long a spent record is kept at the least, counted from `writtenAt`: 30 days.
export const SPENT_TTL_MS = 30 * 24 * 60 * 60 * 1000;

export interface SpentRecord {
  format: 2;
  id: string;
  /// Every number under `id` up to this one is spent.
  upTo: number;
  /// When the record was written, in milliseconds since the epoch.
  writtenAt: number;
}

/// What storage holds for an id. `unreadable` is a read that threw or a value that is not this id's record; it covers nothing and may not be overwritten, since what it bounded is unknown.
export type SpentRead =
  | { state: "absent" }
  | { state: "unreadable" }
  | { state: "spent"; record: SpentRecord };

/// The store a record lives in: `localStorage` unless the caller names one. Reaching `localStorage` can itself throw where the page may not use it.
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

/// What a `writeSpent` left in storage. `proved`: a record of `id` at `upTo` or above, read back. `quota` and `error`: the store refused the write or its read back, or kept other bytes (`error`), and the record stays as it was. `unavailable`: the page may not use the store at all (none, or it throws a `SecurityError`), so no other page can read a copy this page writes either. `unreadable`: a record of `id` is stored but cannot be read, or reading it failed, and it is left as it is, since what it bounded is unknown.
export type SpentWrite = "proved" | "quota" | "error" | "unavailable" | "unreadable";

/// Proves every number under `id` through `upTo` spent. A stored bound at or above `upTo` already proves it and is kept; a lower one is raised, and the write counts only once it reads back byte for byte. A bound that is not a count is an `error`, with nothing written.
export function writeSpent(id: string, upTo: number, storage?: Storage): SpentWrite {
  if (!isBound(upTo)) return "error";
  const store = storeOf(storage);
  if (store === null) return "unavailable";
  const key = SPENT_PREFIX + id;
  let raw: string | null;
  try {
    raw = store.getItem(key);
  } catch (error) {
    return classifyStorageError(error) === "unavailable" ? "unavailable" : "unreadable";
  }
  if (raw !== null) {
    const record = parseSpent(id, raw);
    if (record === null) return "unreadable";
    if (record.upTo >= upTo) return "proved";
  }
  const written = encodeSpent({ format: 2, id, upTo, writtenAt: Date.now() });
  try {
    store.setItem(key, written);
    return store.getItem(key) === written ? "proved" : "error";
  } catch (error) {
    return classifyStorageError(error);
  }
}

/// Whether storage now proves every number under `id` through `upTo` spent, as `writeSpent` proves it. Any refusal, quota included, or an existing record that cannot be read answers false, and the caller keeps its run as it is.
export function proveSpent(id: string, upTo: number, storage?: Storage): boolean {
  return writeSpent(id, upTo, storage) === "proved";
}

/// One stored spent record, with the key it is stored under.
export interface ListedSpent {
  key: string;
  id: string;
  upTo: number;
  writtenAt: number;
}

/// Every spent record storage holds, sorted by key, or null when the store cannot be listed or any record under the spent prefix cannot be read: a cleanup decided on a partial list could remove a record a run still needs. A key listed and then found absent is left out.
export function spentRecords(storage?: Storage): ListedSpent[] | null {
  const store = storeOf(storage);
  if (store === null) return null;
  const listed: ListedSpent[] = [];
  try {
    const keys: string[] = [];
    for (let i = 0; i < store.length; i += 1) {
      const key = store.key(i);
      if (key !== null && key.startsWith(SPENT_PREFIX)) keys.push(key);
    }
    for (const key of keys.sort()) {
      const id = key.slice(SPENT_PREFIX.length);
      const raw = store.getItem(key);
      if (raw === null) continue;
      const record = parseSpent(id, raw);
      if (record === null) return null;
      listed.push({ key, id, upTo: record.upTo, writtenAt: record.writtenAt });
    }
  } catch {
    return null;
  }
  return listed;
}
