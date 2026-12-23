/// The format-2 recovery copy as stored: its keys, its value, and the class
/// every stored key falls in. Pure: no storage, DOM or reactive state, so
/// the registry decides what to read, write and remove, and this module
/// decides only what a key and a value mean.

import { readReplicaCopy, type ReplicaCopy } from "./replica/wire";

export const RECOVERY_PREFIX = "chan:recovery:";
/// The format-1 keys of earlier releases, kept and never removed here.
export const LEGACY_PREFIXES: readonly string[] = ["chan:editor-buffer:", "chan:editor-buffer-draft:"];
/// This key and every spent record are outside `RECOVERY_PREFIX` (its colon
/// tells them apart), so no scan of copies classifies or prunes them.
export const LEGACY_CONSUMED_KEY = "chan:recovery-legacy-consumed";
export const SPENT_PREFIX = "chan:recovery-spent:";
/// What every copy may take in UTF-16 code units, keys included.
export const RECOVERY_BUDGET_UNITS = 4_718_592;
export const COPY_TTL_MS = 604_800_000;
/// The age past which a page that reloads itself stamps a copy it leaves as written at the reload: half the lifetime, so a copy a live tab departs with has at least half of that lifetime ahead of it.
export const COPY_RESTAMP_AGE_MS = COPY_TTL_MS / 2;

const COPY_ID = /^[A-Za-z0-9_-]{1,64}$/;
const GEN = /^(?:0|[1-9][0-9]*)$/;

/// A copy id is a wire client id, so it never holds the key's `:` or `~`.
export function isCopyId(id: string): boolean {
  return COPY_ID.test(id);
}

/// Where a copy's document lives: the workspace root (empty in a standalone
/// window), whether it is a draft, and `storageKeyPart(path).part`.
export interface CopyPath {
  root: string;
  draft: boolean;
  part: string;
}

/// A copy key's parts. `gen` is null for a protected key, written only by
/// the page that holds the id's lock; an unprotected key names its write's
/// generation and is never rewritten.
export interface CopyKeyParts extends CopyPath {
  id: string;
  gen: number | null;
}

/// Every key of one path starts with this. `encodeURIComponent` never emits
/// `:`, so the parts split back apart; it throws on a lone surrogate, which
/// no path the server sends holds.
export function copyPathPrefix(p: CopyPath): string {
  return `${RECOVERY_PREFIX}${encodeURIComponent(p.root)}:${p.draft ? "d" : "f"}:${encodeURIComponent(p.part)}:`;
}

/// `id` must pass `isCopyId` and `gen`, when given, be a non-negative safe
/// integer, or the key will not parse back.
export function copyKey(p: CopyPath, id: string, gen: number | null): string {
  return copyPathPrefix(p) + (gen === null ? id : `${id}~${gen}`);
}

/// The parts of a key `copyKey` writes, or null. A key that decodes to
/// parts `copyKey` would spell differently is refused too, so one copy has
/// one key.
export function parseCopyKey(key: string): CopyKeyParts | null {
  if (!key.startsWith(RECOVERY_PREFIX)) return null;
  const fields = key.slice(RECOVERY_PREFIX.length).split(":");
  if (fields.length !== 4) return null;
  const [encRoot, lifetime, encPart, idPart] = fields;
  if (lifetime !== "d" && lifetime !== "f") return null;
  const tilde = idPart.split("~");
  if (tilde.length > 2 || !isCopyId(tilde[0])) return null;
  let gen: number | null = null;
  if (tilde.length === 2) {
    if (!GEN.test(tilde[1])) return null;
    gen = Number(tilde[1]);
    if (!Number.isSafeInteger(gen)) return null;
  }
  try {
    const parts: CopyKeyParts = {
      root: decodeURIComponent(encRoot), draft: lifetime === "d", part: decodeURIComponent(encPart), id: tilde[0], gen,
    };
    return copyKey(parts, parts.id, parts.gen) === key ? parts : null;
  } catch {
    // A malformed escape, or a lone surrogate the key spells raw: neither
    // is a key `copyKey` writes.
    return null;
  }
}

/// An id whose numbers a copy's text may carry, up to `upTo`.
export type LineageEntry = { id: string; upTo: number };
/// `"unknown"` when the ids did not fit a reduced copy.
export type Lineage = readonly LineageEntry[] | "unknown";
/// A key this history superseded and has not yet seen absent.
export type PredRef = { key: string; gen: number };
/// An id marked lost, with the tab's last protected write before the loss
/// (both null when it made none).
export type LostRef = { id: string; key: string | null; gen: number | null };

export interface CopyEnvelope extends CopyPath {
  format: 2;
  kind: string;
  id: string;
  history: string;
  gen: number;
  preds: PredRef[];
  writtenAt: number;
  lock: boolean;
  lineage: Lineage;
  unverifiedLost: LostRef[];
}

export type CopyValue =
  | (CopyEnvelope & { kind: "text" | "not-chosen"; text: string })
  | (CopyEnvelope & { kind: "replica"; copy: ReplicaCopy });

/// Where a window that reloads itself reserves the copy under an id for its next page load: outside `RECOVERY_PREFIX` like the spent records, so no scan of copies reads, counts or prunes it, and under a prefix of its own, so no scan of spent records does either.
export const RELOAD_PREFIX = "chan:recovery-reload:";
/// How long a reservation keeps other windows from a reloading window's copy: the time a reload has to bring its next page up, after which the copy is any window's again.
export const RELOAD_GRACE_MS = 5_000;

/// Where a window keeps the token of its last reload, in its own `sessionStorage`: the next page load of the same window reads it there, and no other window does, since one the browser duplicated from it earlier copied the store before the token was written.
export const RELOAD_TOKEN_KEY = "chan.recovery.reload";

/// A reservation as stored: the token of the reload whose next page load takes the copy first, and the wall-clock time it stands until.
export interface ReloadReservation {
  reload: string;
  until: number;
}

export function reloadKey(id: string): string {
  return RELOAD_PREFIX + id;
}

export function encodeReloadReservation(r: ReloadReservation): string {
  return JSON.stringify({ format: 1, reload: r.reload, until: r.until });
}

/// The reservation `raw` holds, or null for anything `encodeReloadReservation` does not write.
export function parseReloadReservation(raw: string): ReloadReservation | null {
  const o = parseJson(raw);
  if (!isRecord(o) || own(o, "format") !== 1) return null;
  const reload = own(o, "reload");
  const until = own(o, "until");
  if (typeof reload !== "string" || reload === "" || typeof until !== "number" || !Number.isFinite(until)) return null;
  return { reload, until };
}

/// The stored form, fields in one order so equal values store equal bytes.
export function encodeCopy(v: CopyValue): string {
  const envelope = {
    format: v.format,
    kind: v.kind,
    root: v.root,
    draft: v.draft,
    part: v.part,
    id: v.id,
    history: v.history,
    gen: v.gen,
    preds: v.preds.map((p) => ({ key: p.key, gen: p.gen })),
    writtenAt: v.writtenAt,
    lock: v.lock,
    lineage: v.lineage === "unknown" ? "unknown" : v.lineage.map((e) => ({ id: e.id, upTo: e.upTo })),
    unverifiedLost: v.unverifiedLost.map((l) => ({ id: l.id, key: l.key, gen: l.gen })),
  };
  return JSON.stringify(v.kind === "replica" ? { ...envelope, copy: v.copy } : { ...envelope, text: v.text });
}

/// The stored copy `raw` with `at` as the time it was written and nothing else changed, or null when `raw` holds no JSON object that names such a time. The value is rebuilt from what `raw` parses to, never from what this version reads of it, so a field this version does not know is kept.
export function restampCopy(raw: string, at: number): string | null {
  const o = parseJson(raw);
  if (!isRecord(o) || !Object.hasOwn(o, "writtenAt")) return null;
  return JSON.stringify({ ...o, writtenAt: at });
}

/// One `getItem`: what it returned, or what it threw.
export type StoredRead = { raw: string | null } | { error: unknown };

/// `other`: not a key this module reads. `unreadable`: the read threw; kept.
/// `legacy` and `foreign`: another format's, kept. `unchecked`: format 2
/// that is not valid (an unknown kind, a payload that fails, an envelope
/// that disagrees with its key); kept as possibly recoverable, with its
/// envelope when that reads and the best text it holds. `valid`: a copy
/// this release can offer. `disposable`: no release wrote it; the only
/// class a size prune may remove.
export type Classified =
  | { class: "other" }
  | { class: "absent" }
  | { class: "unreadable"; error: unknown }
  | { class: "legacy" }
  | { class: "foreign"; format: number }
  | { class: "unchecked"; envelope: CopyEnvelope | null; text: string | null }
  | { class: "valid"; value: CopyValue }
  | { class: "disposable" };

function isRecord(x: unknown): x is Record<string, unknown> {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}

function own(o: Record<string, unknown>, key: string): unknown {
  return Object.hasOwn(o, key) ? o[key] : undefined;
}

function isCount(x: unknown): x is number {
  return typeof x === "number" && Number.isSafeInteger(x) && x >= 0;
}

function readPred(x: unknown): PredRef | null {
  if (!isRecord(x)) return null;
  const key = own(x, "key");
  const gen = own(x, "gen");
  return typeof key === "string" && isCount(gen) ? { key, gen } : null;
}

function readLineageEntry(x: unknown): LineageEntry | null {
  if (!isRecord(x)) return null;
  const id = own(x, "id");
  const upTo = own(x, "upTo");
  return typeof id === "string" && isCopyId(id) && isCount(upTo) ? { id, upTo } : null;
}

function readLost(x: unknown): LostRef | null {
  if (!isRecord(x)) return null;
  const id = own(x, "id");
  const key = own(x, "key");
  const gen = own(x, "gen");
  if (typeof id !== "string" || !isCopyId(id)) return null;
  if (key !== null && typeof key !== "string") return null;
  if (gen !== null && !isCount(gen)) return null;
  return { id, key, gen };
}

/// Each element read by `read`, or null when any fails.
function readAll<T>(x: unknown, read: (e: unknown) => T | null): T[] | null {
  if (!Array.isArray(x)) return null;
  const out: T[] = [];
  for (const e of x) {
    const v = read(e);
    if (v === null) return null;
    out.push(v);
  }
  return out;
}

/// The envelope of a format-2 value, when every field has its type and the
/// path, id and key form agree with the key it is stored under.
function readEnvelope(o: Record<string, unknown>, k: CopyKeyParts): CopyEnvelope | null {
  const kind = own(o, "kind");
  const history = own(o, "history");
  const gen = own(o, "gen");
  const writtenAt = own(o, "writtenAt");
  const lock = own(o, "lock");
  const lineageRaw = own(o, "lineage");
  if (typeof kind !== "string" || typeof history !== "string") return null;
  if (own(o, "root") !== k.root || own(o, "draft") !== k.draft || own(o, "part") !== k.part || own(o, "id") !== k.id) return null;
  if (!isCount(gen) || (k.gen !== null && gen !== k.gen)) return null;
  if (typeof writtenAt !== "number" || !Number.isFinite(writtenAt)) return null;
  if (typeof lock !== "boolean" || lock !== (k.gen === null)) return null;
  const preds = readAll(own(o, "preds"), readPred);
  const lineage = lineageRaw === "unknown" ? "unknown" : readAll(lineageRaw, readLineageEntry);
  const unverifiedLost = readAll(own(o, "unverifiedLost"), readLost);
  if (preds === null || lineage === null || unverifiedLost === null) return null;
  return {
    format: 2, kind, root: k.root, draft: k.draft, part: k.part, id: k.id,
    history, gen, preds, writtenAt, lock, lineage, unverifiedLost,
  };
}

function validValue(o: Record<string, unknown>, envelope: CopyEnvelope): CopyValue | null {
  const kind = envelope.kind;
  if (kind === "text" || kind === "not-chosen") {
    const text = own(o, "text");
    return typeof text === "string" ? { ...envelope, kind, text } : null;
  }
  if (kind === "replica") {
    const copy = readReplicaCopy(own(o, "copy"));
    return copy !== null && copy.clientId === envelope.id ? { ...envelope, kind, copy } : null;
  }
  return null;
}

/// The most a copy that is not valid still tells: its own text, else its
/// replica payload's text, else that payload's synced text.
function bestText(o: Record<string, unknown>): string | null {
  const text = own(o, "text");
  if (typeof text === "string") return text;
  const copy = own(o, "copy");
  if (!isRecord(copy)) return null;
  const copyText = own(copy, "text");
  if (typeof copyText === "string") return copyText;
  const synced = own(copy, "synced");
  return typeof synced === "string" ? synced : null;
}

function parseJson(raw: string): unknown {
  try {
    return JSON.parse(raw);
  } catch {
    return undefined;
  }
}

/// The class of one stored key, decided in order: who owns the key, whether
/// the read threw, whether anything is there, the legacy formats, then the
/// value's shape and format.
export function classifyStored(key: string, read: StoredRead): Classified {
  const legacy = LEGACY_PREFIXES.some((p) => key.startsWith(p));
  if (!legacy && !key.startsWith(RECOVERY_PREFIX)) return { class: "other" };
  if (Object.hasOwn(read, "error")) return { class: "unreadable", error: (read as { error: unknown }).error };
  const raw = (read as { raw: string | null }).raw;
  if (raw === null) return { class: "absent" };
  if (legacy) return { class: "legacy" };
  const o = parseJson(raw);
  if (!isRecord(o)) return { class: "disposable" };
  const format = own(o, "format");
  if (typeof format !== "number") return { class: "disposable" };
  if (format !== 2) return { class: "foreign", format };
  const parts = parseCopyKey(key);
  const envelope = parts === null ? null : readEnvelope(o, parts);
  const value = envelope === null ? null : validValue(o, envelope);
  if (value !== null) return { class: "valid", value };
  return { class: "unchecked", envelope, text: bestText(o) };
}

/// What one entry costs against the budget: its key and value in UTF-16
/// code units, as `localStorage` counts them.
export function copyUnits(key: string, value: string): number {
  return key.length + value.length;
}

/// Why a `setItem` or `getItem` threw.
export type StorageRefusal = "quota" | "unavailable" | "error";

/// Quota errors go by several names and codes across engines; a
/// `SecurityError` means the store is closed to this page.
export function classifyStorageError(error: unknown): StorageRefusal {
  if (typeof error !== "object" || error === null) return "error";
  let name: unknown;
  let code: unknown;
  try {
    // Read through the prototype: a DOMException's `name` and `code` are
    // getters there.
    ({ name, code } = error as { name?: unknown; code?: unknown });
  } catch {
    return "error";
  }
  if (name === "QuotaExceededError" || name === "NS_ERROR_DOM_QUOTA_REACHED" || code === 22 || code === 1014) return "quota";
  if (name === "SecurityError") return "unavailable";
  return "error";
}
