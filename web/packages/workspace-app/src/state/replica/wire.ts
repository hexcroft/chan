/// The document socket's frames and attach query as the replica reads and
/// writes them, with the recovery copy it stores. Keys keep the wire's
/// spellings. Frames carry more keys than these (paths, cursors, flush
/// state); the replica reads only the ones named here.

import { ChangeSet, Text } from "@codemirror/state";

/// One logged update. `seq` is present on every entry a named client sent,
/// and absent on server and unnamed entries.
export interface UpdateJson {
  clientID: string;
  changes: unknown;
  seq?: number;
}

/// A resume (the answer to an attach, `version` is the attach's version) or
/// a live frame (`version` is the version its first update applies to).
export interface UpdatesFrame {
  type: "updates";
  version: number;
  epoch?: string;
  updates: UpdateJson[];
}

export type ResetReason = "gap" | "lineage" | "first" | "lost";

/// A receipt: the `seq` of the attached client's last landed update in the
/// snapshot's lineage, or `"unknown"`.
export type Landed = number | "unknown";

/// `reset` and `landed` are present on the answer to a named attach and
/// absent on an unnamed one.
export interface SnapshotFrame {
  type: "snapshot";
  doc: string;
  version: number;
  epoch?: string;
  reset?: ResetReason;
  landed?: Landed;
}

export interface HelloFrame {
  type: "hello";
  caps?: string[];
}

export interface ErrorFrame {
  type: "error";
  reason: string;
  message?: string;
}

export interface PushOkFrame {
  type: "push-ok";
  version: number;
  epoch?: string;
}

export interface PushStaleFrame {
  type: "push-stale";
  version: number;
  epoch?: string;
}

/// A named push the server refused to record at its head, with its reason
/// as a sanitized string.
export interface PushFailedFrame {
  type: "push-failed";
  version: number;
  epoch?: string;
  message: string;
}

/// The document moved to another path. Only `type` is read: a later server
/// may name more, and the replica stops the same way whatever it names.
export interface MovedFrame {
  type: "moved";
}

/// Disk state, which confirms nothing queued. `mtime_ns` and `size` name
/// the saved file when the server knows them; `error` carries a failed
/// write.
export interface FlushFrame {
  type: "flush";
  dirty: boolean;
  mtime_ns?: string | null;
  size?: number;
  error?: string;
}

export interface ConflictFrame {
  type: "conflict";
  active: boolean;
  disk_mtime_ns?: string | null;
  disk_side?: string;
}

export interface RemovedFrame {
  type: "removed";
}

/// The session ended without confirming any edit.
export interface ClosedFrame {
  type: "closed";
  reason?: string;
}

/// The 200 body of `POST /api/doc/sync`: the frames a socket would have
/// carried, in order.
export interface SyncResponse {
  frames: unknown[];
}

/// A named push: every update carries the attach's client and a `seq`.
export interface PushFrame {
  type: "push";
  version: number;
  epoch: string;
  updates: { clientID: string; changes: unknown; seq: number }[];
}

/// The replica's half of `GET /api/doc/ws`: `path`, `w` and `h` are the
/// caller's. `version` is a decimal `u64` on the wire.
export interface AttachQuery {
  client: string;
  epoch?: string;
  version?: number;
  base_sha256?: string;
  snapshot?: 1;
  mtime_ns?: string;
}

export interface HeldCopy {
  minted: number;
  sentUpTo: number;
  landedUpTo: number;
  landedEpoch: string | null;
}

export interface QueuedCopy {
  client: string;
  seq: number;
  changes: unknown;
  /// An update built from two texts, which a restore keeps fenced.
  built?: true;
}

export type AskWhyCopy = "no-base" | "lost" | "unknown-outcome" | "lineage" | "mostly-replaced" | "conflict" | "combine";

export interface QuestionCopy {
  why: AskWhyCopy;
  base: string | null;
  theirs: { epoch: string; version: number; text: string };
  unknownOutcome: boolean;
}

/// What a page stores to rebuild its replica after a crash. `queue` is empty
/// unless the replica is live; `text` is the page's text when it is asking,
/// stopped or holds no synced text, and null otherwise (the queue over
/// `synced` gives it).
export interface ReplicaCopy {
  format: 2;
  clientId: string;
  nextSeq: number;
  held: Record<string, HeldCopy>;
  base: { epoch: string; version: number } | null;
  synced: string | null;
  token: string | null;
  queue: QueuedCopy[];
  text: string | null;
  pendingReset: boolean;
  poisoned: boolean;
  question: QuestionCopy | null;
}

/// The highest number the wire carries. The replica never mints it: a
/// next number past it would not be representable.
export const MAX_SEQ = Number.MAX_SAFE_INTEGER;

function isRecord(x: unknown): x is Record<string, unknown> {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}

function isVersion(x: unknown): x is number {
  return typeof x === "number" && Number.isSafeInteger(x) && x >= 0;
}

/// A `seq` the wire can carry: an integer from 1 to 2^53 - 1.
export function isSeq(x: unknown): x is number {
  return typeof x === "number" && Number.isSafeInteger(x) && x >= 1 && x <= MAX_SEQ;
}

function isUpdateJson(x: unknown): x is UpdateJson {
  return isRecord(x) && typeof x.clientID === "string" && (x.seq === undefined || isSeq(x.seq));
}

export function isHelloFrame(x: unknown): x is HelloFrame {
  return isRecord(x) && x.type === "hello" &&
    (x.caps === undefined || (Array.isArray(x.caps) && x.caps.every((c) => typeof c === "string")));
}

/// An `updates` frame whose version and entries the replica can step. The
/// entries' change sets are checked as they are stepped, against the text
/// they apply to.
export function isUpdatesFrame(x: unknown): x is UpdatesFrame {
  return isRecord(x) && x.type === "updates" && isVersion(x.version) &&
    (x.epoch === undefined || typeof x.epoch === "string") &&
    Array.isArray(x.updates) && x.updates.every(isUpdateJson);
}

export function isSnapshotFrame(x: unknown): x is SnapshotFrame {
  return isRecord(x) && x.type === "snapshot";
}

export function isErrorFrame(x: unknown): x is ErrorFrame {
  return isRecord(x) && x.type === "error" && typeof x.reason === "string";
}

export function isPushReplyFrame(x: unknown): x is PushOkFrame | PushStaleFrame {
  return isRecord(x) && (x.type === "push-ok" || x.type === "push-stale") && isVersion(x.version) &&
    (x.epoch === undefined || typeof x.epoch === "string");
}

export function isPushFailedFrame(x: unknown): x is PushFailedFrame {
  return isRecord(x) && x.type === "push-failed" && isVersion(x.version) &&
    (x.epoch === undefined || typeof x.epoch === "string") && typeof x.message === "string";
}

export function isMovedFrame(x: unknown): x is MovedFrame {
  return isRecord(x) && x.type === "moved";
}

function isOptionalNullableString(x: unknown): boolean {
  return x === undefined || x === null || typeof x === "string";
}

export function isFlushFrame(x: unknown): x is FlushFrame {
  return isRecord(x) && x.type === "flush" && typeof x.dirty === "boolean" && isOptionalNullableString(x.mtime_ns) &&
    (x.size === undefined || isVersion(x.size)) && (x.error === undefined || typeof x.error === "string");
}

export function isConflictFrame(x: unknown): x is ConflictFrame {
  return isRecord(x) && x.type === "conflict" && typeof x.active === "boolean" &&
    isOptionalNullableString(x.disk_mtime_ns) && (x.disk_side === undefined || typeof x.disk_side === "string");
}

export function isRemovedFrame(x: unknown): x is RemovedFrame {
  return isRecord(x) && x.type === "removed";
}

export function isClosedFrame(x: unknown): x is ClosedFrame {
  return isRecord(x) && x.type === "closed" && (x.reason === undefined || typeof x.reason === "string");
}

export function isSyncResponse(x: unknown): x is SyncResponse {
  return isRecord(x) && Array.isArray(x.frames);
}

/// A snapshot that answers a named attach, with every field the reset table
/// reads present.
export interface NamedReset {
  doc: string;
  version: number;
  epoch: string;
  reset: ResetReason;
  landed: Landed;
}

const RESET_REASONS: readonly string[] = ["gap", "lineage", "first", "lost"];

/// The reset table's malformed check: null unless `doc` is a string,
/// `version` a version, `epoch` a string, `reset` one of the four reasons
/// and `landed` a non-negative integer or `"unknown"`. Every attach the
/// replica makes is named, so `reset` and `landed` are required.
export function readNamedReset(x: unknown): NamedReset | null {
  if (!isRecord(x) || x.type !== "snapshot") return null;
  const { doc, version, epoch, reset, landed } = x;
  if (typeof doc !== "string" || !isVersion(version) || typeof epoch !== "string") return null;
  if (typeof reset !== "string" || !RESET_REASONS.includes(reset)) return null;
  if (landed !== "unknown" && !isVersion(landed)) return null;
  return { doc, version, epoch, reset: reset as ResetReason, landed };
}

/// The wire's client-id alphabet. `__proto__` and `constructor` are in it,
/// so an id is looked up as an own key and written by `Object.fromEntries`,
/// never by `in` or by assignment.
const CLIENT_ID = /^[A-Za-z0-9_-]{1,64}$/;

const ASK_WHYS: readonly string[] = ["no-base", "lost", "unknown-outcome", "lineage", "mostly-replaced", "conflict", "combine"];

function isClientId(x: unknown): x is string {
  return typeof x === "string" && CLIENT_ID.test(x);
}

/// An own property only: a key a stored copy lacks must not read through to
/// `Object.prototype`.
function own(o: Record<string, unknown>, key: string): unknown {
  return Object.hasOwn(o, key) ? o[key] : undefined;
}

function isNullableString(x: unknown): x is string | null {
  return x === null || typeof x === "string";
}

function readHeldCopy(x: unknown): HeldCopy | null {
  if (!isRecord(x)) return null;
  const minted = own(x, "minted");
  const sentUpTo = own(x, "sentUpTo");
  const landedUpTo = own(x, "landedUpTo");
  const landedEpoch = own(x, "landedEpoch");
  if (!isVersion(minted) || !isVersion(sentUpTo) || !isVersion(landedUpTo) || !isNullableString(landedEpoch)) return null;
  if (landedUpTo > sentUpTo || sentUpTo > minted) return null;
  // A settle stamps every held id's epoch at 0 landed, so only the converse
  // is wrong: a landed count names the epoch it counts in.
  if (landedUpTo > 0 && landedEpoch === null) return null;
  return { minted, sentUpTo, landedUpTo, landedEpoch };
}

function readQueuedCopy(x: unknown): QueuedCopy | null {
  if (!isRecord(x)) return null;
  const client = own(x, "client");
  const seq = own(x, "seq");
  if (!isClientId(client) || !isSeq(seq) || !Object.hasOwn(x, "changes")) return null;
  if (!Object.hasOwn(x, "built")) return { client, seq, changes: own(x, "changes") };
  return own(x, "built") === true ? { client, seq, changes: own(x, "changes"), built: true } : null;
}

function readQuestionCopy(x: unknown): QuestionCopy | null {
  if (!isRecord(x)) return null;
  const why = own(x, "why");
  const base = own(x, "base");
  const theirs = own(x, "theirs");
  const unknownOutcome = own(x, "unknownOutcome");
  if (typeof why !== "string" || !ASK_WHYS.includes(why) || !isNullableString(base) || typeof unknownOutcome !== "boolean") return null;
  if (!isRecord(theirs)) return null;
  const epoch = own(theirs, "epoch");
  const version = own(theirs, "version");
  const text = own(theirs, "text");
  if (typeof epoch !== "string" || !isVersion(version) || typeof text !== "string") return null;
  return { why: why as AskWhyCopy, base, theirs: { epoch, version, text }, unknownOutcome };
}

/// A change set's JSON as `ChangeSet.toJSON` writes it, with every inserted
/// line a line: `Text.of` takes a line holding a line break as given, so
/// such a change would build a text whose lines disagree with its string.
function isChangeJson(x: unknown): boolean {
  if (!Array.isArray(x)) return false;
  for (const part of x) {
    if (typeof part === "number") {
      if (!isVersion(part)) return false;
      continue;
    }
    if (!Array.isArray(part) || part.length === 0 || !isVersion(part[0])) return false;
    for (let i = 1; i < part.length; i += 1) {
      const line: unknown = part[i];
      if (typeof line !== "string" || line.includes("\n") || line.includes("\r")) return false;
    }
  }
  return true;
}

function hasCr(x: string | null): boolean {
  return x !== null && x.includes("\r");
}

function readCopy(x: unknown): ReplicaCopy | null {
  if (!isRecord(x) || own(x, "format") !== 2) return null;
  const clientId = own(x, "clientId");
  const nextSeq = own(x, "nextSeq");
  const heldRaw = own(x, "held");
  const baseRaw = own(x, "base");
  const synced = own(x, "synced");
  const token = own(x, "token");
  const queueRaw = own(x, "queue");
  const text = own(x, "text");
  const pendingReset = own(x, "pendingReset");
  const poisoned = own(x, "poisoned");
  const questionRaw = own(x, "question");
  if (!isClientId(clientId) || !isSeq(nextSeq) || !isRecord(heldRaw) || !Array.isArray(queueRaw)) return null;
  if (!isNullableString(synced) || !isNullableString(token) || !isNullableString(text)) return null;
  if (typeof pendingReset !== "boolean" || typeof poisoned !== "boolean") return null;

  let base: ReplicaCopy["base"] = null;
  if (baseRaw !== null) {
    if (!isRecord(baseRaw)) return null;
    const epoch = own(baseRaw, "epoch");
    const version = own(baseRaw, "version");
    if (typeof epoch !== "string" || !isVersion(version)) return null;
    base = { epoch, version };
  }
  const question = questionRaw === null ? null : readQuestionCopy(questionRaw);
  if (questionRaw !== null && question === null) return null;

  const held = new Map<string, HeldCopy>();
  for (const id of Object.keys(heldRaw)) {
    const h = readHeldCopy(own(heldRaw, id));
    if (!isClientId(id) || h === null) return null;
    held.set(id, h);
  }
  const queue: QueuedCopy[] = [];
  for (const u of queueRaw) {
    const q = readQueuedCopy(u);
    if (q === null) return null;
    queue.push(q);
  }

  // The allocator numbers new edits: it is held, one number past its last.
  const allocator = held.get(clientId);
  if (allocator === undefined || nextSeq !== allocator.minted + 1) return null;

  // Every queued update is under a held id, and each id's updates form one
  // run of consecutive numbers that starts past what landed and ends within
  // what was minted.
  const runs = new Set<string>();
  for (let i = 0; i < queue.length; i += 1) {
    const u = queue[i];
    const h = held.get(u.client);
    if (h === undefined || u.seq > h.minted) return null;
    const prev = i > 0 ? queue[i - 1] : null;
    if (prev !== null && prev.client === u.client) {
      if (u.seq !== prev.seq + 1) return null;
    } else {
      if (runs.has(u.client) || u.seq <= h.landedUpTo) return null;
      runs.add(u.client);
    }
  }

  // Live: T is S with the queue applied, and the copy stores no text. Plain
  // (asking, stopped, or holding only its text): T is `text`, with no S, no
  // base it was synced at, and nothing queued.
  const live = synced !== null && question === null;
  if (live) {
    if (text !== null) return null;
  } else {
    if (synced !== null || base !== null || text === null || queue.length > 0) return null;
  }
  if (hasCr(synced) || hasCr(text) || hasCr(question?.base ?? null) || hasCr(question?.theirs.text ?? null)) return null;
  if (live && !queueApplies(synced, queue)) return null;

  return {
    format: 2,
    clientId,
    nextSeq,
    // Defined as own keys, so a held `__proto__` stays an entry.
    held: Object.fromEntries(held),
    base,
    synced,
    token,
    queue,
    text,
    pendingReset,
    poisoned,
    question,
  };
}

/// Whether the queue's changes apply in order to `synced`, each over the
/// text the previous one left. The result is T by definition of a live copy.
function queueApplies(synced: string, queue: readonly QueuedCopy[]): boolean {
  let doc = Text.of(synced.split("\n"));
  for (const u of queue) {
    if (!isChangeJson(u.changes)) return false;
    const changes = ChangeSet.fromJSON(u.changes);
    if (changes.length !== doc.length) return false;
    doc = changes.apply(doc);
  }
  return true;
}

/// A stored replica copy that a page can restore, or null. Every field must
/// have its type, the queue must stand in runs the held counters account
/// for, and a live copy's queue must apply to its synced text. A copy that
/// fails is not repaired here; the caller keeps it as it is.
export function readReplicaCopy(x: unknown): ReplicaCopy | null {
  try {
    return readCopy(x);
  } catch {
    // `ChangeSet.fromJSON` and `apply` throw on a change they cannot read,
    // and a value that is not plain JSON may throw from a getter.
    return null;
  }
}
