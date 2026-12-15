/// The document socket's frames and attach query as the replica reads and
/// writes them, with the recovery copy it stores. Keys keep the wire's
/// spellings. Frames carry more keys than these (paths, cursors, flush
/// state); the replica reads only the ones named here.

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

const MAX_SEQ = Number.MAX_SAFE_INTEGER;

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
