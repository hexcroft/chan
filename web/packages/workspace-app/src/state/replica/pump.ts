/// The transport pump for one document replica. It dials the document socket, checks every hello, hands attach answers and live frames to the engine, pushes the head run one batch at a time, falls back to the sync route when the socket fails or goes quiet, and runs an explicit Save as one sync exchange that asks for a flush. The engine decides what a frame means for the text; the pump decides when to send and when to give a transport up.
///
/// Headless: the hub, the network and the clock come in through `PumpHost`, `PumpNet` and `PumpClock`. One pump serves one hub load and never outlives it. Every socket callback, timer, probe and sync continuation carries the generation it was issued under and does nothing once a newer attempt, an invalidation or a freeze has replaced it, and each first checks that the host's binding still stands.
///
/// What it never does: send while the host is frozen or the replica blocks publication, attach or push under a name the page does not hold, push before every retired number is proved spent, hold two pushes in flight across both transports, number or renumber an edit itself, read an error's message, or write T whole.

import { ANSWERED, evaluateAnswer, type AnswerOutcome, type Evaluation } from "./evaluate";
import { judgeAnswer, raiseEvidence, startFollow, takeHop, type Follow, type FollowAnswer, type FollowPhase, type MoveEvidence } from "./follow";
import {
  beginAttach,
  blocksPublication,
  buildPushBatch,
  distrust,
  headRun,
  markRetirementSpent,
  markSpent,
  MAX_SEQ,
  needsReattach,
  noteDetached,
  noteError,
  noteHello,
  noteServerFrame,
  numberHeldInput,
  planOversizeRepair,
  queueOf,
  receiveUpdates,
  rekey,
  replicaText,
  requestSnapshot,
  stopReplica,
  unprovedRetirements,
  type PushBounds,
  type PushOutcome,
  type Replica,
  type Spent,
  type Step,
  type StopReason,
  type UpdateId,
} from "./replica";
import {
  isClosedFrame,
  isConflictFrame,
  isErrorFrame,
  isFlushFrame,
  isPushFailedFrame,
  isPushReplyFrame,
  isSyncResponse,
  isVersion,
  readMovedFrame,
  type AttachQuery,
  type FlushFrame,
  type MovedFrame,
  type PeerCursor,
  type PushFailedFrame,
  type PushFrame,
  type PushOkFrame,
  type PushStaleFrame,
  type SnapshotFrame,
  type UpdatesFrame,
} from "./wire";

/// Inbound quiet with work pending for this long retires the socket.
export const SILENCE_MS = 4000;
export const PUSH_RETRY_MIN_MS = 250;
export const PUSH_RETRY_MAX_MS = 4000;
export const WS_RETRY_MIN_MS = 1000;
export const WS_RETRY_MAX_MS = 16000;
export const ATTACH_RETRY_MIN_MS = 1000;
export const ATTACH_RETRY_MAX_MS = 30000;
export const SYNC_TIMEOUT_MS = 8000;
/// An absence check's GET of the file that has not answered by then is aborted and counts as unknown.
export const PROBE_TIMEOUT_MS = 8000;
/// A socket of a follow or of an absence check that has not answered its attach by then is given up and dialed again in backoff: a clean load owes the server nothing, so no silence clock runs for it, and an unresolved check holds Save here back.
const ATTACH_ONLY_DEADLINE_MS = 8000;
/// How long after a resume of the check's fresh attach a 404 entitled the pump waits for a `removed` behind that answer before it asks over the sync route, whose answer is delimited: the server writes the answer's whole burst under one lock, but on a socket nothing marks its end. The span decides only when to ask: the check holds that socket, with nothing sent on it, until an answer settles it. A resume that ended its check at once takes the same span as the end of its burst.
const ASK_AFTER_RESUME_MS = 1000;
/// A socket batch fills to the target; one update alone may pass it, but stays strictly below 16 MiB.
export const WS_TARGET = 8 * 1024 * 1024;
export const WS_CEILING = 16 * 1024 * 1024 - 1;
/// A whole sync request, inclusive.
export const HTTP_LIMIT = 64 * 1024 * 1024;
/// A spent record, a store or a fresh allocator that could not be had is tried again on the next kick (each local edit kicks), and after this long when nothing kicks.
export const PROOF_RETRY_MS = 30_000;
/// No such try comes sooner than this after the last one failed, however much is typed: a failing store serializes the whole text. A kick inside it brings one try at its end.
export const PROOF_SPACING_MS = 1000;

/// A server that lacks either cap drops `seq` or answers without durable receipts, so nothing may be sent to it.
const REQUIRED_CAPS = ["durable-ack", "lineage"] as const;

/// Sync statuses that refuse the request before any side effect: the same body would be refused again.
const REFUSED_STATUSES: readonly number[] = [400, 413, 415, 422];
const DENIED_STATUSES: readonly number[] = [401, 403];

/// Quiet sockets are replaced at once this many times in a row; the next one to go quiet hands the attach to the sync route.
const SILENT_REDIALS = 2;

/// Engine outcomes that a live `updates` frame may end in (those that answer an attach are `ANSWERED`). Any other outcome, a later engine's included, names a frame the connection cannot stand on.
const STEPPED: ReadonlySet<string> = new Set(["applied", "ignored", "refreshed", "withdrawn", "asked", "resumed"]);

export type ProbeResult = "present" | "absent" | "unknown";

/// What the live socket says of the other attachments' carets, in its order: the carets a snapshot answer names, each caret that moves and each that goes after the answer, and the end of all of them when that socket's attempt ends. Presence alone: none of it reaches the engine, the reading or a Save, and none of it confirms an edit; a caret frame only proves its socket alive, as any valid frame does.
export type Presence =
  | { readonly kind: "seed"; readonly cursors: readonly PeerCursor[] }
  | { readonly kind: "moved"; readonly cursor: PeerCursor }
  | { readonly kind: "gone"; readonly id: number }
  | { readonly kind: "clear" };

/// Where a pumped load's file is: the path its dials, file probes and disk stats name, and the renames its tab had followed when that path was given. Each dial and probe reads it as it goes out and keeps what it read.
export interface PumpAddress {
  readonly path: string;
  readonly renames: number;
}

/// The hub side of one pumped load.
export interface PumpHost {
  /// The hub's current replica.
  replica(): Replica;
  /// The load's address now.
  address(): PumpAddress;
  /// Installs an engine step and publishes its revision.
  apply(step: Step<string>): void;
  /// Makes every view read its pending input now.
  drainInput(): void;
  /// Whether the tab lifetime, load generation and path are still bound and the hub is not retired.
  alive(): boolean;
  /// Whether nothing may be sent: the close barrier is raised, or a resolution is out at the load's address or at `target`, the path a follow of the load dials now (null outside a follow).
  frozen(target: string | null): boolean;
  /// A fresh allocator id, asked for only at the last number; null when none can be had now.
  freshClientId(): string | null;
  /// Whether the page holds `id`'s name: nothing attaches or pushes under an id it does not.
  owns(id: string): boolean;
  /// Asks for `id`'s name. The host takes one name at a time and kicks the pump on the grant; asked again for a name it already waits for, it asks nothing more.
  want(id: string): void;
  /// Whether held input may take numbers now: false while the allocator's ownership is pending or in doubt.
  numberingAllowed(): boolean;
  /// The text the file must hold before this load may stand on it, or null when nothing is to be verified.
  verify(): string | null;
  /// The first attach answer settled the check: it matched, or a question now holds both texts.
  verified(): void;
  /// Whether storage proves `id`'s numbers spent through `upTo`: under a name the page holds the record is written and read back; under any other only a record already stored that covers `upTo` counts, and nothing is written.
  proveSpent(id: string, upTo: number): boolean;
  /// Stores a recovery copy of the current T synchronously; true once proved.
  storeNow(): boolean;
  /// Stores the current T synchronously as a recovery copy no lifetime owns, names or removes and no load claims, which every page offers; true once it reads back. A host that keeps no recovery copies may leave it out: then no such copy is ever proved, and a cold load never installs an answer that needs one.
  keepOfferCopy?(): boolean;
  /// A GET of the file at the load's address as the probe issues, cancelled through `signal`: only a current 404 under an unchanged binding and address is `absent`. The pump aborts the signal at its deadline and whenever the probe's attempt ends.
  probeFile(signal: AbortSignal): Promise<ProbeResult>;
  /// Whether a move this page asked for, one that captured the load's tab as it was sent, is taking the load's address away: an absence check asks nothing until that move ends, since the move's own rename leaves no file there.
  leaving(): boolean;
  /// The guarded rekey that commits a follow at `to`. Where the load still stands at `from` (its tab of the same life, its load, hub and pump, at `from.path` with `from.renames` renames followed) and nothing holds it at `from.path` or `to`, it moves the load to `to` in this turn, the address `{to, from.renames + 1}` together with its tab's path, rename count, caret and missing mark, and answers "moved". "held" changes nothing: the hold's thaw dials the follow's probe again. "lost" changes nothing: the load no longer stands where the follow started.
  moveTo(from: PumpAddress, to: string): "moved" | "held" | "lost";
  /// The reading may have changed, or the path a follow dials did: holds at that path apply from now.
  changed(): void;
  /// The live socket's presence. Called inside the pump's turn, so a host records it and acts on it later. A sync exchange's carets are not passed on: no word of a caret that moves or goes follows its reply.
  presence?(p: Presence): void;
  /// The file as the server last wrote or read it on disk, from a snapshot or a flush frame that names its time: the time, and the size where the frame names one. Never called while the pump holds a disk conflict, one a frame told it of or one it was made over, whose time and size are the session's last flush's, not the disk's.
  diskStat?(mtimeNs: string | null, size: number | undefined): void;
  readonly maxEditableBytes: number;
}

/// The caller's half of every attach: the workspace-relative path, the window and the optional holder.
export interface SyncFields {
  path: string;
  w: string;
  h?: string;
}

/// The flat `POST /api/doc/sync` body. `epoch` and `version` equal the push's own when it carries one.
export interface SyncBody {
  path: string;
  w: string;
  h?: string;
  client: string;
  epoch?: string;
  version?: number;
  base_sha256?: string;
  mtime_ns?: string;
  snapshot?: 1;
  push?: PushFrame;
  flush?: true;
}

export interface SyncReply {
  status: number;
  body: unknown;
}

/// Every attach names the file it is for: the pump hands each dial the path of the address it read as the dial went out.
export interface PumpNet {
  /// Opens `GET /api/doc/ws` for `path`, with the caller's window and holder.
  openSocket(query: AttachQuery, path: string): PumpSocket;
  /// Answers every status without throwing; rejects only on a network failure or an abort.
  postSync(body: SyncBody, signal: AbortSignal): Promise<SyncReply>;
  /// The caller's half of a sync attach to `path`.
  syncFields(path: string): SyncFields;
}

/// No `onopen`: opening proves nothing, and the first frame must be a hello.
export interface PumpSocket {
  send(text: string): void;
  close(code?: number): void;
  onmessage: ((text: string) => void) | null;
  onclose: ((code: number) => void) | null;
}

export interface PumpClock {
  now(): number;
  setTimeout(fn: () => void, ms: number): unknown;
  clearTimeout(id: unknown): void;
}

/// Why a queued update cannot go: the text it leaves is over the budget and no repair applies yet, a repair or a retired run could not prove its record, a repair could not prove its store, or the last number needs a fresh allocator the host cannot give now. `unproved-spent` also stands with nothing queued, while a retired run's record under a name the page holds does not prove.
export type SizeBlock = "over-budget" | "unproved-spent" | "unproved-store" | "no-allocator";

/// The disk side a disk conflict holds, as the freshest word of it named it: the file's time, null where the conflict is over a file that is gone (a frame that names no time says so), and the side's name, which tells apart two sides at one time. An Overwrite of the disk names both back, so the server writes nothing over a side the person was not shown.
export interface ConflictDiskSide {
  readonly mtimeNs: string | null;
  readonly side?: string;
}

export interface PumpReading {
  readonly status: "saved" | "unsaved" | "offline";
  /// The server's message from the last `push-failed`.
  readonly recordFailure: string | null;
  readonly flushError: string | null;
  readonly conflict: boolean;
  /// The disk side of the conflict while `conflict` holds, null otherwise.
  readonly conflictDisk: ConflictDiskSide | null;
  readonly stop: StopReason | null;
  readonly missing: boolean;
  /// A word that the file may be gone (a refused attach, a `removed`, the page's own word) started a check of it, or the load read no file and its text is a closed page's copy (`createPump`'s `cold`), and nothing has settled the file since: neither an attach the server took nor the follow's commit at a target nor the check's proof that the file is gone. A GET that finds the file there settles nothing, since the attach may still be refused. The text may be the file's only copy, so the reading is not saved meanwhile.
  readonly unchecked: boolean;
  /// Also `over-budget` while the server refuses the document as too large.
  readonly sizeBlocked: SizeBlock | null;
  /// The status of a refused sync request (400, 401, 403, 413, 415, 422).
  readonly exchangeRefused: number | null;
  /// Input is held unnumbered: numbering waits on the allocator's ownership, or the allocator is at the last number and its run has not settled, so no fresh allocator can take it yet.
  readonly numberingHeld: boolean;
  /// The id whose name the pump waits for before it attaches or pushes, or, with none, a retired run's id whose name it waits for to prove that run's spent record. Outstanding work reads unsaved meanwhile, never offline; with none the reading stays saved.
  readonly awaitingOwner: string | null;
  /// The first attach answer is still to be checked against the text the file must hold; the reading is not saved meanwhile.
  readonly verifying: boolean;
  /// With `stop: "moved"`: the pump stopped because a move could not be verified (the server said so, or a follow found no proof of where the document went), not because the server said the file moved. The words of the stop differ; what it keeps does not.
  readonly unverified?: boolean;
  /// An absence check is unresolved: a word that the file may be gone (a `removed`, a refused attach, the page's own hint) is being proved or disproved, and until it is, the file reads unchecked and a Save writes nothing.
  readonly checking?: boolean;
}

/// A follow of a moved document as readers outside the pump see it: its phase, the path it dials and the strongest word of the move it holds.
export interface FollowReading {
  readonly phase: FollowPhase;
  readonly target: string;
  readonly evidence: MoveEvidence;
}

/// `unsettled`: the exchange answered and flushed, but local work is still queued (a stale or skipped push, or an attach-only Save). `refused`: the sync route refused the request before acting on it. `moving`: the load is following its moved file or checking whether it is gone, so where a write would land is not known yet, and nothing was sent.
export type SaveResult =
  | "saved"
  | "unproved-concurrent-activity"
  | "unsettled"
  | "record-failed"
  | "flush-error"
  | "refused"
  | "unavailable"
  | "unknown"
  | "blocked"
  | "stopped"
  | "missing"
  | "moving";

/// What a caller of `save` learns of its Save beside the result: `sent` turns true once the exchange that answers the Save goes out, before that answer. A Save answered with nothing sent, held as `moving` or answered before any exchange could go (a frozen, stopped or retired pump, or a name the page does not hold), leaves it false.
export interface SaveNote {
  sent: boolean;
}

export type SettleResult = "settled" | "down" | "abort" | "deadline";

export interface Wake {
  gapMs: number;
  suspended: boolean;
}

export interface ReplicaPump {
  /// Dials at once. Kicks before it do nothing: the host starts the pump once the load's tokens are written.
  start(): void;
  /// Called on every local revision: pushes, dials or numbers held input as the state allows.
  kick(): void;
  /// Foreground, online, resume or persisted pageshow.
  wake(info: Wake): void;
  /// A call while an earlier Save waits for dispatch joins it; a call after that Save's exchange went out gets an exchange of its own, after that one. During a follow or an absence check it answers `moving` at once, sending nothing; a Save still waiting when one starts answers so too, and one whose exchange it cuts short answers what that exchange already read of a failure, else unknown. `note` is told when the exchange that answers the call goes out (`SaveNote`).
  save(note?: SaveNote): Promise<SaveResult>;
  reading(): PumpReading;
  /// A read of the path named the disk side its conflict holds now, which can be ahead of the frame that tells the pump of it: while the pump holds a conflict, that side is the one an Overwrite decides over. A read never starts a conflict the pump has not heard.
  heardConflictDisk(disk: ConflictDiskSide): void;
  /// Sends this page's caret, `anchor` and `head` as UTF-16 offsets in T, over a socket the server has answered, and only while the pump may send, its binding stands and the replica holds nothing back from publication. A caret is presence alone: nothing is numbered, marked sent, armed or confirmed, and no turn of the pump runs. True when the frame went out.
  sendCursor(anchor: number, head: number): boolean;
  settledNow(): boolean;
  whenSettled(deadlineAt: number, signal: AbortSignal): Promise<SettleResult>;
  /// The page's own move says this load's file may have moved: "provisional" for a durable item of its answer, "none" where the answer says nothing either way. A follow already running takes the stronger word and nothing else. Otherwise a follow starts at the old path, attach-only; a replica that names no epoch has no history to follow, and stops instead where the word is provisional, its text kept. A halted pump takes no word.
  moveHint(evidence: "provisional" | "none"): void;
  /// Whether a follow of this load took a confirmed redirect under `intent` and ended where an answer proved the document, at a destination or back at the path it started from with no rekey: a word of a move under that intent is of one this load has already followed, and the load stands where that follow left it.
  followed(intent: string): boolean;
  /// The page heard that this load's file may be gone (the watcher's removal, a read of it that found none, the end of the page's own move that left the tab where it was): the load checks, as for a `removed`. A follow, a check already running and a halted pump take no such word, except that a check waiting for the page's own move to end runs now.
  absenceHint(): void;
  /// A move this page asked for captured this load as it was sent and takes its address away (`PumpHost.leaving`): nothing the load heard before it proves the file gone after it, since the move's own rename leaves no file at the path. A check under way ends its cycle there, its attempt, GET, deadline and retry included, and waits with the word of a move it held for that move's end (`absenceHint`). A follow, and a load with no check, go on as they were.
  ownMoveOut(): void;
  /// The follow this load is in, or null.
  following(): FollowReading | null;
  /// Ends every attempt, exchange, probe and timer at once: nothing issued before it acts after it. Idempotent.
  freeze(): void;
  /// After a freeze, attaches afresh under a new generation. Idempotent.
  thaw(): void;
  retire(): void;
}

/// `conflictDisk` is the disk side of a conflict the server's session is known to hold as the pump is made (the load's read said so), or null where none is known. The pump holds that conflict from its first reading, before any frame, as one a frame told it of: a `conflict` frame or a snapshot replaces or ends it, a read's fresher side updates it, and nothing else does, so a socket that says nothing, a `hello` or a resume leaves it standing.
///
/// `cold` says the load read no file at its address and its replica is a closed page's recovery copy: the file may have moved while no page held it. The pump is made in a follow at the address holding no word of a move, so its first dial is the follow's attach-only lookup there with the replica's base or question, and the follow's rules read the answer: a redirect is followed, a resume or `gap` for its epoch attaches there, and a refusal starts the absence check. A Save meanwhile answers `moving`. It reads unchecked from its making, so no reader sees the restored text settled while that copy may be its only one: only an answer the engine takes at the address, the follow's commit at a target, or the check's proof that the file is gone settles it.
export function createPump(host: PumpHost, net: PumpNet, clock: PumpClock, conflictDisk: ConflictDiskSide | null = null, cold = false): ReplicaPump {
  return new Pump(host, net, clock, conflictDisk, cold);
}

type Via = "ws" | "http";

/// One transport attempt: a hello first, then the attach answer, then live frames.
interface Conn {
  readonly via: Via;
  readonly gen: number;
  phase: "hello" | "answer" | "live";
  /// The path the attempt dialed and the query it sent.
  readonly path: string;
  readonly sent: AttachQuery;
  /// A socket's attach query, applied to the replica at its hello.
  readonly query?: AttachQuery;
  /// The follow the attempt dials for, until its answer ends it. Such an attempt installs nothing at its hello: its answer is judged over the attach it would make, and installed with it only once accepted.
  follow?: Follow;
  /// The capabilities a follow attempt's hello proved, installed with its answer.
  caps?: readonly string[];
  /// The absence check the attempt dials for, judged as a follow at the address is (`follow` is the check's record).
  check?: Check;
  /// The attempt is the check's fresh request after a current 404: its refusal proves the file gone.
  proves?: boolean;
  /// The check the attempt dialed for, once the engine took its answer at the address: the check ended there, or holds the socket a current 404 entitled until an answer settles it (`#resumed`).
  resumed?: Resumed;
}

/// A check whose attach the server resumed. `burst` holds while the frames the server wrote with that answer may still be unread: a server that keeps a removed session ends them with `removed` where a later one refuses the attach. On the socket a check holds it lasts as long as that socket.
interface Resumed {
  readonly check: Check;
  burst: boolean;
}

interface Dial {
  readonly socket: PumpSocket;
  readonly conn: Conn;
  /// When it dialed.
  readonly at: number;
}

interface SaveRun {
  readonly promise: Promise<SaveResult>;
  resolve(result: SaveResult): void;
  /// The notes of the calls the Save answers, its joiners' included.
  readonly notes: SaveNote[];
}

/// One sync exchange. Its reply answers what the request asked, in order: the attach (a resume, followed by its own flush state, or a snapshot), then the push it carried, then the forced final flush when it asked for one.
interface Exchange {
  readonly conn: Conn;
  readonly controller: AbortController;
  timer: unknown;
  readonly pushed: boolean;
  readonly flush: boolean;
  save: SaveRun | null;
  /// The attach was answered by a resume, whose own disk state comes before anything else: its conflict state, then its ordinary flush state.
  resumed: boolean;
  /// The resume's conflict state has been read.
  conflictRead: boolean;
  /// The answer's disk state has been read: the resume's conflict state and then its ordinary flush state, which carries no error, or a snapshot, which carries its own.
  stateRead: boolean;
  /// That state is the last thing read: a flush error next is the one the server restates after every answer, never the forced final flush.
  restating: boolean;
  /// A reply to the embedded push, or a reset answer, which skips it.
  pushAnswered: boolean;
  pushFailed: boolean;
  /// The forced final flush, while it is the last frame read, and through the reading of the frame after it: a terminal there ends the reply with the flush its last answer (`#replied`).
  final: FlushFrame | null;
}

/// An absence check's GET of the file, issued under the attempt generation `gen`.
interface Probe {
  readonly gen: number;
  readonly controller: AbortController;
  readonly timer: unknown;
}

/// What an absence check's proof is bound to besides its attempt: the address, the history the replica names, and the moves of the page's own that captured the load (`ownMoveOut`). A change of any voids a 404 heard under the old ones.
interface CheckBound {
  readonly path: string;
  readonly renames: number;
  readonly epoch: string | null;
  readonly version: number;
  readonly captures: number;
}

/// One absence check: whether a word that the load's file may be gone is true. Each cycle asks the files route (a bound GET of the address), then the document route attach-only; only a refusal of the fresh request that follows a current 404, under the same attempt and binding, proves the file gone. Any other answer of the attach is read as a follow at the address reads it, with the evidence of a move the check holds.
interface Check {
  /// The judge of the check's attempts: a follow at the address, holding the strongest word of a move heard for this load, kept through every cycle and handed to a follow and back.
  readonly follow: Follow;
  /// `deferred`: a move of the page's own is taking the address away, and nothing is asked until it ends. `get`: the GET is out. `attach`: the cycle is on its attach-only requests.
  stage: "deferred" | "get" | "attach";
  /// The transport its last attempt went over: the fresh request after a 404 goes the same way, so its proof needs no switch of transport.
  via: Via;
  /// The attempt generation under which a current 404 was heard, until the fresh request it entitles goes out; set again when the check asks that request over the sync route after its socket's resume (`#askAfterResume`).
  entitled: number | null;
  /// What that 404 was bound to.
  proof: CheckBound | null;
}

/// The push in flight, on the attempt that carried it.
interface Slot {
  readonly gen: number;
  readonly client: string;
  readonly upTo: number;
}

/// A `push-failed` and the run it failed for, through the push's last number.
interface RecordFailure {
  readonly message: string;
  readonly client: string;
  readonly upTo: number;
}

interface Waiter {
  finish(result: SettleResult): void;
}

type Built = Step<PushOutcome> & { batch: PushFrame | null; blocking: UpdateId | null };

type Next = "now" | "backoff" | "none";
/// How an exchange ended: its reply read through, cut short by a frame, lost (timeout, network, 503 or a malformed body), refused by status, or replaced by a newer attempt.
type Ending = "complete" | "dropped" | "unknown" | "refused" | "overtaken";
type TimerName = "ws-retry" | "attach-retry" | "push-retry" | "proof-retry" | "proof-spacing" | "silence" | "deadline";

function isRecord(x: unknown): x is Record<string, unknown> {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}

function hasWork(r: Replica): boolean {
  return r.heldInput !== null || queueOf(r).length > 0;
}

/// Frames that only a new attach moves past: under a cleared or settled attachment, a pending reset or a distrusted run.
function needsAttach(r: Replica): boolean {
  return r.attachedClient === null || needsReattach(r) || r.pendingReset || r.distrusted.size > 0;
}

/// The id the next attach names, as `beginAttach` picks it: the head run's, else the allocator's.
function attachIdOf(r: Replica): string {
  return headRun(r)?.client ?? r.clientId;
}

function targetVersion(r: Replica): number {
  return r.question !== null ? r.question.theirs.version : r.base?.version ?? -1;
}

function capsOf(f: Record<string, unknown>): string[] | null {
  return Array.isArray(f.caps) ? f.caps.filter((c): c is string => typeof c === "string") : null;
}

/// The frames the pump reads itself and the engine never sees, each against its whole envelope.
function isCursorFrame(f: Record<string, unknown>): boolean {
  return isVersion(f.id) && typeof f.w === "string" && isVersion(f.anchor) && isVersion(f.head) && isVersion(f.version);
}

/// The caret fields of a frame `isCursorFrame` passed, or of a snapshot's entry, and nothing else it carries.
function peerCursor(f: Record<string, unknown> | PeerCursor): PeerCursor {
  return { id: f.id as number, w: f.w as string, anchor: f.anchor as number, head: f.head as number, version: f.version as number };
}

/// L: the epoch the replica names, an open question's other side or else its base, as `beginAttach` names one; null where it names none.
function epochOf(r: Replica): string | null {
  if (r.question !== null) return r.question.theirs.epoch;
  return r.base !== null && r.synced !== null ? r.base.epoch : null;
}

function sameBound(a: CheckBound, b: CheckBound): boolean {
  return a.path === b.path && a.renames === b.renames && a.epoch === b.epoch && a.version === b.version && a.captures === b.captures;
}

function saveRun(): SaveRun {
  let resolve!: (result: SaveResult) => void;
  const promise = new Promise<SaveResult>((done) => {
    resolve = done;
  });
  return { promise, resolve, notes: [] };
}

function syncBody(fields: SyncFields, query: AttachQuery, push: PushFrame | null, flush: boolean): SyncBody {
  const body: SyncBody = { path: fields.path, w: fields.w, client: query.client };
  if (fields.h !== undefined) body.h = fields.h;
  if (query.epoch !== undefined) body.epoch = query.epoch;
  if (query.version !== undefined) body.version = query.version;
  if (query.base_sha256 !== undefined) body.base_sha256 = query.base_sha256;
  if (query.mtime_ns !== undefined) body.mtime_ns = query.mtime_ns;
  if (query.snapshot === 1) body.snapshot = 1;
  if (push !== null) {
    // The server refuses a push whose base differs from the request's.
    body.epoch = push.epoch;
    body.version = push.version;
    body.push = push;
  }
  if (flush) body.flush = true;
  return body;
}

function sameReading(a: PumpReading, b: PumpReading): boolean {
  return a.status === b.status && a.recordFailure === b.recordFailure && a.flushError === b.flushError &&
    a.conflict === b.conflict && a.conflictDisk?.mtimeNs === b.conflictDisk?.mtimeNs && a.conflictDisk?.side === b.conflictDisk?.side &&
    a.stop === b.stop && a.missing === b.missing && a.unchecked === b.unchecked &&
    a.sizeBlocked === b.sizeBlocked && a.exchangeRefused === b.exchangeRefused && a.numberingHeld === b.numberingHeld &&
    a.awaitingOwner === b.awaitingOwner && a.verifying === b.verifying && a.unverified === b.unverified && a.checking === b.checking;
}

class Pump implements ReplicaPump {
  readonly #host: PumpHost;
  readonly #net: PumpNet;
  readonly #clock: PumpClock;

  #started = false;
  #retired = false;
  /// Stopped or missing: nothing is dialed or sent again.
  #halted = false;
  #missing = false;
  /// Set when an absence check starts, or from the making of a cold pump, and outstanding until an attach the server takes (at the address, or a follow's commit at a target), or the check's proof that the file is gone (which turns it into missing). A GET that finds the file there, a redirect, a busy or lost answer, the deadline, every other answer of a check or a follow, and every end of an attempt (a newer one, an invalidation, a freeze, a thaw) leave it set: the file may still be gone.
  #unchecked = false;
  /// Set from the making of a cold pump until an answer is accepted at its address or a target (`#answered`): T is a closed page's copy, which may be its only one, so an answer that replaces it with another file's text goes in only once T is kept apart (`#keepsColdText`).
  #cold = false;
  #frozen = false;
  /// A 401 or 403 from the sync route: nothing is sent until a wake.
  #denied = false;
  #generation = 0;
  #busy = false;
  #rekick = false;

  #ws: Dial | null = null;
  #http: Exchange | null = null;
  #probe: Probe | null = null;
  #slot: Slot | null = null;
  readonly #timers = new Map<TimerName, unknown>();

  #silentRedials = 0;
  #resyncs = 0;
  #wsDelay = WS_RETRY_MIN_MS;
  #attachDelay = ATTACH_RETRY_MIN_MS;
  #pushDelay = PUSH_RETRY_MIN_MS;
  /// When the armed socket retry comes due.
  #wsRetryAt: number | null = null;
  /// The socket retry came due during an exchange: the socket dials when it ends.
  #wsDue = false;
  /// No automatic push goes on either transport before this time, after a `push-failed` or a repeated `push-stale`.
  #pushRetryAt: number | null = null;
  /// The highest head a `push-stale` named in its lineage.
  #staleAt: { readonly epoch: string | undefined; readonly version: number } | null = null;
  /// The sync route is the transport that last answered: its last exchange answered whole, and no socket has answered since.
  #syncLed = false;

  #recordFailure: RecordFailure | null = null;
  #flushError: string | null = null;
  #conflict = false;
  /// Set exactly while `#conflict` holds.
  #conflictDisk: ConflictDiskSide | null = null;
  /// A queued update's block, or with no entry the block of held input that waits for a fresh allocator.
  #sizeBlock: { readonly reason: SizeBlock; readonly entry: UpdateId | null } | null = null;
  /// The head of a batch held back because a retired run's spent record did not prove.
  #retireBlock: UpdateId | null = null;
  /// The id whose name was last asked for and not yet seen held.
  #awaiting: string | null = null;
  /// The first retired id whose record the last try could not prove because the page does not hold its name, which it asked for. It stands until a try proves that id or finds none unproved.
  #retireAwaiting: string | null = null;
  /// The last try could not prove a retired run's record under a name the page holds: storage refused it.
  #retireFailed = false;
  /// When a spent record, a store or a fresh allocator last failed to be had.
  #proofFailedAt: number | null = null;
  /// Whether the tries of the current drive may run, decided at its first try; null until one asks.
  #proofTurn: boolean | null = null;
  /// The server refused the document as too large; an answered attach lifts it.
  #serverTooLarge = false;
  #exchangeRefused: number | null = null;
  /// The run a refused request carried, through its push's last number. An exchange that carries no push says nothing of that body, so its answer lifts no such refusal and its own refusal replaces none; the refusal ends once none of that work is queued, or when a Save is answered whole.
  #refusedPush: { readonly client: string; readonly upTo: number } | null = null;

  /// The follow of a moved document this load is in. While it runs every dial is attach-only at its current phase's path, and nothing is pushed or flushed.
  #follow: Follow | null = null;
  /// The backoff before the follow's next dial of its phase: the attach backoff, from its floor again at each confirmed hop.
  #followDelay = ATTACH_RETRY_MIN_MS;
  /// The path a follow dialed when the host last heard of it, so a hold there is applied once it changes.
  #heardTarget: string | null = null;
  /// The pump stopped because a move could not be verified.
  #unverified = false;
  /// The intents of the confirmed redirects each follow of this load took, once that follow ended where an answer proved the document (`#accept`).
  readonly #followed = new Set<string>();
  /// The absence check this load is in. While it runs every dial is attach-only at the address, and nothing is pushed or flushed.
  #check: Check | null = null;
  /// How many moves of the page's own have captured this load (`ownMoveOut`): part of every check's bound.
  #captures = 0;

  /// A Save not yet dispatched; later calls join it.
  #saveWaiting: SaveRun | null = null;
  readonly #waiters = new Set<Waiter>();
  #last: PumpReading;

  constructor(host: PumpHost, net: PumpNet, clock: PumpClock, conflictDisk: ConflictDiskSide | null, cold: boolean) {
    this.#host = host;
    this.#net = net;
    this.#clock = clock;
    // Set before the first reading is taken, so no reader ever sees the pump clean over a conflict the load already knew of.
    this.#conflict = conflictDisk !== null;
    this.#conflictDisk = conflictDisk;
    // A cold load's text is a closed page's copy, which may be the file's only one: set before the first reading too, so no reader sees it settled before an answer at the address or a target does.
    this.#unchecked = cold;
    this.#cold = cold;
    // Held from the making, not hinted after the start: the start's drive would dial an ordinary attach first.
    if (cold) this.#follow = startFollow(host.address(), "none");
    this.#last = this.#read();
  }

  start(): void {
    this.#continue(null, () => {
      this.#started = true;
    });
  }

  kick(): void {
    if (this.#busy) {
      // A step the pump installs can come back as a kick; it runs once the current transition ends, never in the middle of one.
      this.#rekick = true;
      return;
    }
    this.#continue(null, () => {});
  }

  wake(info: Wake): void {
    this.#continue(null, () => {
      const denied = this.#denied;
      this.#denied = false;
      // After a real gap the socket may be dead without a close event; a denial ends only here.
      if (info.gapMs >= SILENCE_MS || info.suspended || denied) {
        this.#invalidate();
        this.#dialNext();
      }
    });
  }

  save(note?: SaveNote): Promise<SaveResult> {
    if (this.#retired) return Promise.resolve("unavailable");
    if (this.#saveWaiting !== null) {
      if (note !== undefined) this.#saveWaiting.notes.push(note);
      return this.#saveWaiting.promise;
    }
    // Where the file is, or whether it is, is being found out: a write now could land at a path the document left, so nothing waits for it either.
    if (this.#placeUnresolved()) return Promise.resolve("moving");
    const run = saveRun();
    if (note !== undefined) run.notes.push(note);
    this.#saveWaiting = run;
    // Dispatch waits for any exchange in flight; the drive at the end of this transition sends it when none is.
    this.#continue(null, () => this.#host.drainInput());
    return run.promise;
  }

  reading(): PumpReading {
    return this.#retired ? this.#last : this.#read();
  }

  heardConflictDisk(disk: ConflictDiskSide): void {
    this.#continue(null, () => {
      if (this.#conflict) this.#conflictDisk = disk;
    });
  }

  sendCursor(anchor: number, head: number): boolean {
    const ws = this.#ws;
    if (ws?.conn.phase !== "live" || !this.#canSend() || !this.#host.alive()) return false;
    // A caret in a text the server does not hold (a question, a reset to come) would point peers at nothing; the server closes a socket over a frame whose offsets are not whole numbers.
    if (blocksPublication(this.#host.replica()) || !isVersion(anchor) || !isVersion(head)) return false;
    try {
      ws.socket.send(JSON.stringify({ type: "cursor", anchor, head }));
    } catch {
      // A socket that cannot send is closing, and its close handler owns what follows: a caret is not worth a redial.
      return false;
    }
    return true;
  }

  settledNow(): boolean {
    return !this.#retired && !this.#outstanding(this.#host.replica());
  }

  whenSettled(deadlineAt: number, signal: AbortSignal): Promise<SettleResult> {
    if (this.#retired) return Promise.resolve("down");
    if (this.settledNow()) return Promise.resolve("settled");
    if (signal.aborted) return Promise.resolve("abort");
    const now = this.#clock.now();
    if (now >= deadlineAt) return Promise.resolve("deadline");
    if (!this.#transportUp()) return Promise.resolve("down");
    return new Promise((resolve) => {
      const onAbort = (): void => waiter.finish("abort");
      const timer = this.#clock.setTimeout(() => waiter.finish("deadline"), deadlineAt - now);
      const waiter: Waiter = {
        finish: (result) => {
          if (!this.#waiters.delete(waiter)) return;
          this.#clock.clearTimeout(timer);
          signal.removeEventListener("abort", onAbort);
          resolve(result);
        },
      };
      this.#waiters.add(waiter);
      signal.addEventListener("abort", onAbort);
    });
  }

  moveHint(evidence: "provisional" | "none"): void {
    this.#continue(null, () => {
      if (this.#isHalted()) return;
      if (this.#follow !== null) {
        raiseEvidence(this.#follow, evidence);
        return;
      }
      // With no epoch there is no history to follow: a provisional word stops the load as a move does, its text kept, and a word of nothing is no reason to stop.
      if (epochOf(this.#host.replica()) === null) {
        if (evidence === "provisional") this.#stopAs("moved");
        return;
      }
      // The answer came after the move ended, so the lookup at the old path goes at once.
      this.#beginFollow(evidence, null, false);
    });
  }

  absenceHint(): void {
    this.#continue(null, () => {
      if (this.#isHalted() || this.#follow !== null) return;
      const check = this.#check;
      // The word comes over no transport: the check asks first over the one that leads, so the fresh attach a 404 entitles needs no switch of route.
      if (check === null) this.#beginCheck("none", this.#syncLed ? "http" : "ws");
      else if (check.stage === "deferred") this.#checkCycle();
    });
  }

  ownMoveOut(): void {
    this.#continue(null, () => {
      this.#captures += 1;
      if (this.#check === null) return;
      // What the cycle heard may be the move's own: it ends, and the next one waits for the move's end (`#checkCycle`).
      this.#invalidate();
      this.#checkCycle();
    });
  }

  followed(intent: string): boolean {
    return this.#followed.has(intent);
  }

  following(): FollowReading | null {
    const f = this.#retired ? null : this.#follow;
    return f === null ? null : { phase: f.phase, target: f.target, evidence: f.evidence };
  }

  freeze(): void {
    this.#continue(null, () => {
      this.#frozen = true;
      // Nothing issued before the freeze acts after it: the socket, any exchange (a Save's answers unknown) and any probe end here with every timer, and work already issued settles on the attach after a thaw.
      this.#invalidate();
      // Nor does an attachment a finished exchange proved: the thaw attaches afresh before it selects any push.
      this.#syncLed = false;
      if (this.#host.replica().attachedClient !== null) this.#host.apply(noteDetached(this.#host.replica()));
      this.#disarmAll();
    });
  }

  thaw(): void {
    this.#continue(null, () => {
      // The drive at the end of this transition dials under a new generation.
      this.#frozen = false;
    });
  }

  retire(): void {
    if (this.#retired) return;
    // The hub may already hold the next load's replica, so retiring installs no step.
    this.#invalidate(false);
    this.#retired = true;
    this.#disarmAll();
    this.#saveWaiting?.resolve("unavailable");
    this.#saveWaiting = null;
    for (const waiter of [...this.#waiters]) waiter.finish("down");
  }

  // Transitions.

  /// Runs `fn` for a callback issued under `gen` (null for calls and timers that outlive attempts), unless the pump is retired, the host's binding is gone or a newer attempt has replaced the one it belongs to.
  #continue(gen: number | null, fn: () => void): void {
    if (this.#retired) return;
    if (!this.#host.alive()) {
      this.retire();
      return;
    }
    if (gen !== null && gen !== this.#generation) return;
    this.#enter(fn);
  }

  #enter(fn: () => void): void {
    if (this.#busy) {
      fn();
      return;
    }
    this.#busy = true;
    // A socket or exchange callback may try before the first drive; it decides its own turn, not the last transition's.
    this.#proofTurn = null;
    try {
      fn();
      this.#rekick = true;
      while (this.#rekick && !this.#retired) {
        this.#rekick = false;
        this.#drive();
      }
    } finally {
      this.#busy = false;
      this.#rekick = false;
    }
    this.#settle();
  }

  /// After every transition: number held input, prove retirements, push or dial as the state allows, and dispatch a waiting Save once no exchange is in flight.
  #drive(): void {
    if (!this.#started || this.#retired) return;
    this.#proofTurn = null;
    // A refusal or failure whose work this transition settled holds nothing back from the push it decides on.
    this.#clearSettledFailure();
    // A stop the engine took in any step, the pump's or another's, ends the pump with the engine's reason.
    if (!this.#halted && this.#host.replica().stopped !== null) this.#halt();
    const halted = this.#isHalted();
    if (!halted && !this.#isFrozen()) {
      this.#numberHeld();
      this.#proveRetirements();
    }
    // A live socket under a check is the fresh attach a 404 entitled, whose resume the check holds: nothing goes on it, a push or a Save, until an answer settles the check, since a `removed` behind that resume proves the file gone only with nothing sent before it.
    if (this.#check !== null && this.#ws?.conn.phase === "live") return;
    // A Save on a stopped or frozen pump still answers, at dispatch.
    if (this.#saveWaiting !== null && this.#http === null) {
      this.#dispatchSave();
      return;
    }
    if (halted) return;
    this.#dropStaleSizeBlock();
    const ws = this.#ws;
    if (ws !== null) {
      if (ws.conn.phase === "live") this.#driveLive();
      return;
    }
    if (this.#http !== null || this.#probe !== null) return;
    // A check that waits for the page's own move to end asks nothing meanwhile.
    if (this.#check?.stage === "deferred") return;
    // A follow or a check carries nothing: its next dial is attach-only.
    if (this.#judge() === null && this.#syncLed && this.#driveSync()) return;
    if (!this.#timers.has("ws-retry") && !this.#timers.has("attach-retry")) this.#dialNext();
  }

  #driveLive(): void {
    if (this.#slot !== null) return;
    if (needsAttach(this.#host.replica())) {
      this.#redial("now");
      return;
    }
    if (this.#isFrozen() || this.#denied || blocksPublication(this.#host.replica()) || this.#pushHeld()) return;
    this.#pump();
  }

  /// With the sync route the transport that last answered and no socket up, pending work starts the next exchange at once instead of waiting for the socket's retry, which runs on in the background and dials between exchanges.
  #driveSync(): boolean {
    const r = this.#host.replica();
    const owed = hasWork(r) || r.pendingReset || r.distrusted.size > 0;
    if (!this.#canSend() || !owed) return false;
    // An exchange answered whole leaves the replica attached at head, so this attaches only for what that answer itself asked: the next run's id, or a snapshot.
    if (needsAttach(r)) return this.#exchange("fallback", null);
    if (blocksPublication(r) || this.#pushHeld()) return false;
    return this.#exchange("carry", null);
  }

  /// Held input takes one number, in order behind the queue, only once the host allows numbering. Below the last number it takes the allocator's next; at the last number the allocator moves once nothing of it is queued, and the input takes the fresh allocator's first number, or waits, named, while the host has none to give.
  #numberHeld(): void {
    let r = this.#host.replica();
    if (r.heldInput === null || !this.#host.numberingAllowed()) return;
    if (r.nextSeq >= MAX_SEQ) {
      if (queueOf(r).some((u) => u.client === r.clientId) || !this.#proofDue()) return;
      const fresh = this.#host.freshClientId();
      if (fresh === null) {
        this.#noAllocator(null);
        return;
      }
      this.#host.apply(rekey(r, fresh));
      r = this.#host.replica();
    }
    this.#host.apply(numberHeldInput(r));
  }

  #settle(): void {
    if (this.#retired) return;
    this.#clearSettledFailure();
    this.#syncSilence();
    const next = this.#read();
    const target = this.#follow?.target ?? null;
    const retargeted = target !== this.#heardTarget;
    this.#heardTarget = target;
    if (!sameReading(next, this.#last) || retargeted) {
      this.#last = next;
      this.#host.changed();
    }
    if (this.#retired) return;
    for (const waiter of [...this.#waiters]) {
      if (this.settledNow()) waiter.finish("settled");
      else if (!this.#transportUp()) waiter.finish("down");
    }
  }

  // Pushing.

  #pump(): void {
    const built = this.#build("ws", () => this.#wsBounds());
    if (built === null) return;
    if (built.outcome === "too-large-frame") {
      // One update too large for a socket frame may still fit a sync request, whose own planning names the block when it does not. A refused request is not repeated by itself.
      if (this.#exchangeRefused === null) this.#exchange("carry", null);
      else this.#repair(built.blocking!);
      return;
    }
    const ws = this.#ws!;
    const batch = built.batch!;
    this.#host.apply(built);
    this.#slot = { gen: ws.conn.gen, client: batch.updates[0].clientID, upTo: batch.updates[batch.updates.length - 1].seq };
    try {
      ws.socket.send(JSON.stringify(batch));
    } catch {
      this.#redial("backoff");
    }
  }

  /// The next batch of the head run within `bounds`: the one planning both transports share. An update whose text is over the budget, or under a proved spent bound, is repaired, and the queue planned again, or its block is named; null when nothing can go. An update too large for a socket frame comes back to the socket's caller; on the sync route, the last resort, its block is named.
  #build(via: Via, bounds: () => PushBounds): Built | null {
    for (let tries = 0; tries < 2; tries += 1) {
      const built = buildPushBatch(this.#host.replica(), bounds());
      if (built.outcome === "sent") return this.#cleared(built);
      if (built.outcome === "too-large-frame" && via === "ws") return built;
      if (built.outcome === "none") return null;
      if (!this.#repair(built.blocking!)) return null;
    }
    return null;
  }

  /// A batch goes only under names the page holds, and only once every number a step retired is proved spent: storage then holds that none of them goes out again, whatever a later page restores. The drive proves retirements before it pushes; one still unproved holds the batch back, named.
  #cleared(built: Built): Built | null {
    const updates = built.batch!.updates;
    for (const id of new Set(updates.map((u) => u.clientID))) {
      if (!this.#owned(id)) return null;
    }
    if (unprovedRetirements(this.#host.replica()).length > 0) {
      this.#retireBlock = { client: updates[0].clientID, seq: updates[0].seq };
      return null;
    }
    this.#retireBlock = null;
    return built;
  }

  /// Every retirement is outstanding work until storage proves its numbers spent, pushed or not, so each drive tries, at most once a second after a failure and on the retry timer. Each id is tried by itself: one that does not prove holds back no other's proof, and the batch stays held while any is unproved. An id whose name the page does not hold is asked for at every try, and the wait is named: the host takes such names one at a time, each once its turn comes and the name is free; a record storage refuses under a name the page holds is named as a block.
  #proveRetirements(): void {
    const unproved = unprovedRetirements(this.#host.replica());
    if (unproved.length === 0) {
      this.#retireAwaiting = null;
      this.#retireFailed = false;
      return;
    }
    if (!this.#proofDue()) return;
    let awaiting: string | null = null;
    let failed = false;
    for (const spent of unproved) {
      if (this.#host.proveSpent(spent.id, spent.upTo)) {
        this.#host.apply(markRetirementSpent(this.#host.replica(), spent));
        continue;
      }
      if (this.#host.owns(spent.id)) {
        failed = true;
        continue;
      }
      this.#host.want(spent.id);
      awaiting ??= spent.id;
    }
    this.#retireAwaiting = awaiting;
    this.#retireFailed = failed;
    if (awaiting !== null || failed) {
      this.#proofFailed();
      return;
    }
    // Proved, the batch it held back is no longer blocked, whether or not it goes now.
    this.#retireBlock = null;
  }

  /// An update whose intermediate text is over the budget: replace an unsent run once its record and T are proved stored, distrust a sent or inherited one once its record is proved, or hold it and say so. True when the run was replaced, so the queue can be planned again. A try that failed is tried again on a kick or a timer, at most once a second, and the block it set stands until then.
  #repair(blocking: UpdateId): boolean {
    const max = this.#host.maxEditableBytes;
    let fresh: string | undefined;
    let plan = planOversizeRepair(this.#host.replica(), max);
    // Every plan but a hold tries storage or the host; the block a failed try set stands until the next one is due.
    if (plan.kind !== "none" && plan.kind !== "wait" && !this.#proofDue()) return false;
    if (plan.kind === "rekey") {
      // Only a replacement at the last number needs a fresh allocator, whose first number the built update takes: the host is asked for one then, and never for a repair below it.
      const id = this.#host.freshClientId();
      if (id === null) {
        this.#noAllocator(blocking);
        return false;
      }
      fresh = id;
      plan = planOversizeRepair(this.#host.replica(), max, fresh);
    }
    switch (plan.kind) {
      case "replace": {
        if (!this.#proveSpent(plan.spent, blocking)) return false;
        if (!this.#host.storeNow()) {
          this.#unproved("unproved-store", blocking);
          return false;
        }
        // The store may have installed a step of its own: plan again on the replica as it is now, for the same numbers.
        const again = planOversizeRepair(this.#host.replica(), max, fresh);
        if (again.kind !== "replace" || again.spent.id !== plan.spent.id || again.spent.upTo !== plan.spent.upTo) return false;
        this.#sizeBlock = null;
        this.#host.apply(again.step);
        this.#rekick = true;
        return true;
      }
      case "distrust":
        if (!this.#proveSpent(plan.spent, blocking)) return false;
        this.#sizeBlock = null;
        // The drive reattaches for the snapshot a distrusted run needs.
        this.#host.apply(distrust(this.#host.replica(), [plan.spent.id]));
        this.#rekick = true;
        return false;
      default:
        this.#blockSize("over-budget", blocking);
        return false;
    }
  }

  /// A repair takes effect only once the spent record for its numbers is written and read back; until then its block says so. A proved record also bars those numbers from every later push on either transport, before anything else can fail, so a store that fails next and a rebase that brings the run back under the budget cannot send them.
  #proveSpent(spent: Spent, blocking: UpdateId): boolean {
    if (!this.#host.proveSpent(spent.id, spent.upTo)) {
      this.#unproved("unproved-spent", blocking);
      return false;
    }
    // A bound already marked, as at each try again after a failed store, changes nothing. Installed anyway, it would come back as a kick (the app's hub kicks its pump for every step), booking the next try a second later for as long as the store fails.
    const marked = markSpent(this.#host.replica(), spent);
    if (marked.outcome === "marked") this.#host.apply(marked);
    return true;
  }

  #blockSize(reason: SizeBlock, entry: UpdateId | null): void {
    this.#sizeBlock = { reason, entry };
  }

  #unproved(reason: SizeBlock, entry: UpdateId | null): void {
    this.#blockSize(reason, entry);
    this.#proofFailed();
  }

  /// The retry timer runs from the first failure, and tries a kick brings meanwhile never move it.
  #proofFailed(): void {
    this.#proofFailedAt = this.#clock.now();
    if (!this.#timers.has("proof-retry")) this.#arm("proof-retry", PROOF_RETRY_MS, null, () => {});
  }

  /// Whether a try may run now: none had failed within the spacing when the drive's first try asked. A drive decides once, so every try in a drive that is due gets its turn, whichever failed before it, and a failure in it books no other drive: only a drive that is not due books one try for the spacing's end, which later kicks join.
  #proofDue(): boolean {
    if (this.#proofTurn === null) {
      const failedAt = this.#proofFailedAt;
      const left = failedAt === null ? 0 : failedAt + PROOF_SPACING_MS - this.#clock.now();
      this.#proofTurn = left <= 0;
      if (left > 0 && !this.#timers.has("proof-spacing")) this.#arm("proof-spacing", left, null, () => {});
    }
    return this.#proofTurn;
  }

  /// No fresh allocator now: the work waits, named, with T stored once as the wait begins (the copy, Save a copy and Download stay the escapes), and the host is asked again on the next kick or the retry timer.
  #noAllocator(entry: UpdateId | null): void {
    if (this.#sizeBlock?.reason !== "no-allocator") this.#host.storeNow();
    this.#unproved("no-allocator", entry);
  }

  #dropStaleSizeBlock(): void {
    const r = this.#host.replica();
    const queued = (e: UpdateId): boolean => queueOf(r).some((u) => u.client === e.client && u.seq === e.seq);
    const block = this.#sizeBlock;
    if (block !== null && !(block.entry === null ? r.heldInput !== null : queued(block.entry))) this.#sizeBlock = null;
    if (this.#retireBlock !== null && !queued(this.#retireBlock)) this.#retireBlock = null;
  }

  /// The block the reading names. A retired run's record that does not prove is one only where storage refused it, or where a batch is held back with no name waited for; one that waits for its id's name is that wait (`#awaited`), which the reading names instead.
  #sizeBlocked(): SizeBlock | null {
    const retire = this.#retireFailed || (this.#retireBlock !== null && this.#retireAwaiting === null);
    return this.#sizeBlock?.reason ?? (retire ? "unproved-spent" : null) ?? (this.#serverTooLarge ? "over-budget" : null);
  }

  /// Whether something of the pump's own holds every push back: a queued update's or held input's block, a batch behind an unproved retirement, or the server's refusal of the size.
  #pushBlocked(): boolean {
    return this.#sizeBlock !== null || this.#retireBlock !== null || this.#serverTooLarge;
  }

  /// The id whose name the pump waits for: the one an attach or a push needs, else the one a retired run's record needs.
  #awaited(): string | null {
    return this.#awaiting ?? this.#retireAwaiting;
  }

  /// Whether the page holds `id`'s name. The first miss in a wait asks the host for it; any name seen held ends the wait, since the pump needs one name at a time.
  #owned(id: string): boolean {
    if (this.#host.owns(id)) {
      this.#awaiting = null;
      return true;
    }
    if (this.#awaiting !== id) {
      this.#awaiting = id;
      this.#host.want(id);
    }
    return false;
  }

  #wsBounds(): PushBounds {
    return { maxEditableBytes: this.#host.maxEditableBytes, target: WS_TARGET, ceiling: WS_CEILING, wrap: (push) => JSON.stringify(push) };
  }

  /// A sync request is measured whole, as sent: the body around the push, sized for the attach it would make now.
  #syncBounds(fields: SyncFields, flush: boolean): PushBounds {
    const preview = beginAttach(this.#host.replica()).query;
    return {
      maxEditableBytes: this.#host.maxEditableBytes,
      target: HTTP_LIMIT,
      ceiling: HTTP_LIMIT,
      wrap: (p) => JSON.stringify(syncBody(fields, preview, p, flush)),
    };
  }

  /// Whether the push retry deadline still holds every push back, on either transport, an explicit Save's included. Its timer kicks the pump when it runs out, and is armed again here after a freeze cleared it.
  #pushHeld(): boolean {
    const at = this.#pushRetryAt;
    if (at === null) return false;
    const left = at - this.#clock.now();
    if (left <= 0) {
      this.#pushRetryAt = null;
      return false;
    }
    if (!this.#timers.has("push-retry")) this.#arm("push-retry", left, null, () => {});
    return true;
  }

  /// A record failure stands until the work that failed is durably confirmed or settled (its echo, a receipt, a reset that settles it), whatever the pacing answers say: then no update of its run through the failed push's last number is queued, and no question holds the work. A refusal of a request that carried a push ends the same way, on either transport, by a reset or by a size repair that retires the run.
  #clearSettledFailure(): void {
    const r = this.#host.replica();
    const refused = this.#refusedPush;
    if (refused !== null && r.question === null && !queueOf(r).some((u) => u.client === refused.client && u.seq <= refused.upTo)) {
      this.#refusedPush = null;
      this.#exchangeRefused = null;
    }
    const failed = this.#recordFailure;
    if (failed === null) return;
    if (r.question !== null || queueOf(r).some((u) => u.client === failed.client && u.seq <= failed.upTo)) return;
    this.#recordFailure = null;
    this.#pushRetryAt = null;
    this.#pushDelay = PUSH_RETRY_MIN_MS;
  }

  // The socket.

  /// The attach takes effect on the replica at the hello, when the server has registered the socket: one that fails before it leaves a proven attachment standing for the next exchange. Nothing is dialed under a name the page does not hold; the host's grant kicks the pump to dial. During a follow the socket dials the phase's path with the follow's query, and during an absence check the address attach-only; either has the attach-only deadline to answer.
  #dial(): void {
    if (!this.#canSend() || this.#check?.stage === "deferred" || !this.#owned(attachIdOf(this.#host.replica()))) return;
    const proves = this.#entitled();
    this.#invalidate();
    this.#wsDue = false;
    const gen = ++this.#generation;
    const follow = this.#judge();
    let conn: Conn;
    if (follow === null) {
      const query = beginAttach(this.#host.replica()).query;
      conn = { via: "ws", gen, phase: "hello", path: this.#host.address().path, sent: query, query };
    } else {
      conn = { via: "ws", gen, phase: "hello", path: follow.target, sent: this.#followAttach().query, follow, ...this.#checkOf(proves) };
    }
    let socket: PumpSocket;
    try {
      socket = this.#net.openSocket(conn.sent, conn.path);
    } catch {
      this.#invalidate();
      this.#exchange("fallback", null);
      return;
    }
    this.#ws = { socket, conn, at: this.#clock.now() };
    socket.onmessage = (text) => this.#continue(gen, () => this.#wsMessage(conn, text));
    socket.onclose = () => this.#continue(gen, () => this.#wsClosed(conn));
    if (follow !== null) this.#arm("deadline", ATTACH_ONLY_DEADLINE_MS, gen, () => this.#redial("backoff"));
  }

  #wsMessage(conn: Conn, text: string): void {
    if (this.#fenced()) return;
    let frame: unknown;
    try {
      frame = JSON.parse(text);
    } catch {
      this.#redial("backoff");
      return;
    }
    this.#frame(conn, frame);
  }

  /// A socket that closes before its hello never opened as far as the pump can tell, so the sync route takes over at once.
  #wsClosed(conn: Conn): void {
    if (this.#fenced()) return;
    const failedOpen = conn.phase === "hello";
    this.#invalidate();
    if (failedOpen) this.#exchange("fallback", null);
    else this.#scheduleWs();
  }

  /// Inbound quiet while work is pending: retire the socket and dial again, and once two such redials in a row have gone quiet too, try the sync route instead. Only a socket can be quiet; an exchange has its own timeout, and a retry in backoff dials when it is due. A socket dialed as the deadline (`dueAt`) came due, or after it, has had no time to answer: the clock starts again for it.
  #silent(dueAt: number): void {
    if (this.#ws === null || this.#ws.at >= dueAt || !this.#canSend()) return;
    this.#invalidate();
    if (this.#silentRedials >= SILENT_REDIALS) {
      this.#exchange("fallback", null);
      return;
    }
    this.#silentRedials += 1;
    this.#dialNext();
  }

  /// A continuation that arrives while the host is frozen fences its attempt; a thaw or the next kick reattaches.
  #fenced(): boolean {
    if (!this.#isFrozen()) return false;
    this.#invalidate();
    return true;
  }

  // Frames, from either transport.

  #frame(conn: Conn, frame: unknown): void {
    // Only a frame that passed its guards and was handled proves the attempt alive; one that ends the attempt proves nothing for the next.
    if (this.#handle(conn, frame)) this.#disarm("silence");
  }

  #handle(conn: Conn, f: unknown): boolean {
    if (!isRecord(f) || typeof f.type !== "string") return this.#refuse(conn);
    // Every hello proves both caps, in any phase: a later one that lacks either stops the load as a first one would. A capability is never carried over from an earlier hello.
    if (f.type === "hello") {
      const caps = capsOf(f);
      if (caps === null || !REQUIRED_CAPS.every((cap) => caps.includes(cap))) {
        this.#stopAs("older-server");
        return true;
      }
      if (conn.phase !== "hello") return this.#refuse(conn);
      return conn.follow === undefined ? this.#hello(conn, caps) : this.#followHello(conn, caps);
    }
    // Before its hello an attempt stands on nothing, but a move is still a word that the document may have moved: it takes the move's phase rules, which no frame ahead of the hello passes, never the backoff of a frame that says nothing.
    if (conn.phase === "hello") return f.type === "moved" ? this.#moved(conn, f) : this.#refuse(conn);
    if (f.type === "removed") {
      // A follow or a check already speaks for the path: the word adds nothing to either.
      if (conn.follow !== undefined) return false;
      if (conn.resumed !== undefined) {
        this.#removedAfterResume(conn, conn.resumed);
        return true;
      }
      this.#beginCheck("none", conn.via);
      // The server says the file is gone, so T may be its only copy: it is stored now, as a stop stores it, while the check finds out.
      this.#host.storeNow();
      return true;
    }
    if (conn.follow !== undefined) return this.#followAnswer(conn, conn.follow, f);
    switch (f.type) {
      case "moved":
        return this.#moved(conn, f);
      case "error":
        return this.#error(conn, f);
    }
    return conn.phase === "answer" ? this.#answer(conn, f) : this.#live(conn, f);
  }

  /// A frame that is no answer the attempt can stand on: outside a follow its attempt ends in backoff; in a follow it is no proof of where the document went.
  #refuse(conn: Conn): boolean {
    if (conn.follow === undefined) return this.#invalid(conn);
    this.#stopUnverified();
    return true;
  }

  /// A move on an attempt outside a follow, or on any attempt ahead of its hello. Only two are words to follow: a `done:false` on a live attachment, for the path it dialed and the epoch the replica names now, and a `done:true` as the first answer to an attach, for the path it dialed and the epoch its query named (a redirect, which is confirmed). A replica that names no epoch has no history to follow: a frame well formed for its attempt's path and phase stops it as a move does, the text kept. Any other `moved`, malformed, for another path or epoch or in another phase, ahead of the hello included, is invalid evidence of a move: the stop that keeps the text as unverified, which no later answer, a late 200 included, retargets.
  #moved(conn: Conn, f: Record<string, unknown>): boolean {
    const moved = readMovedFrame(f);
    const epoch = epochOf(this.#host.replica());
    if (moved !== null && moved.from === conn.path && epoch !== null) {
      if (conn.phase === "live" && !moved.done && moved.epoch === epoch) {
        this.#beginFollow("provisional", null, true);
        return false;
      }
      if (conn.phase === "answer" && moved.done && moved.epoch === conn.sent.epoch) {
        this.#beginFollow("done", moved, false);
        return false;
      }
    }
    if (epoch === null && moved !== null && moved.from === conn.path && ((conn.phase === "live" && !moved.done) || (conn.phase === "answer" && moved.done))) {
      this.#stopAs("moved");
      return true;
    }
    this.#stopUnverified();
    return true;
  }

  // Following a moved document.

  /// Starts a follow at the old path holding `evidence`, or, from a redirect, at the probe of its destination. The attempt, its timers and any probe end, and nothing of the replica changes: its text, base, queue, held input, question, numbering and sent bounds stay, typing goes on, and nothing is pushed or flushed until the follow ends. The first dial goes after the follow's backoff where the move may still be under way (`later`), else at once.
  #beginFollow(evidence: MoveEvidence, hop: MovedFrame | null, later: boolean): void {
    const follow = startFollow(this.#host.address(), evidence);
    // A check the follow cancels hands it the word of a move it held.
    if (this.#check !== null) raiseEvidence(follow, this.#check.follow.evidence);
    this.#check = null;
    this.#holdSaves();
    this.#follow = follow;
    this.#followDelay = ATTACH_RETRY_MIN_MS;
    this.#invalidate();
    if (hop !== null && !takeHop(follow, hop)) {
      this.#stopUnverified();
      return;
    }
    if (later) this.#followRetry();
  }

  /// The follow's attach: the replica's own query, which asks for a snapshot once the follow's one retry is taken. Computed for each attempt and each answer, never installed until an answer is accepted.
  #followAttach(): Step<"attaching"> & { query: AttachQuery } {
    const attach = beginAttach(this.#host.replica());
    return this.#follow?.snapshot === true ? { ...attach, query: { ...attach.query, snapshot: 1 } } : attach;
  }

  /// The current phase is dialed again after the follow's backoff.
  #followRetry(): void {
    if (!this.#canSend() || this.#timers.has("attach-retry")) return;
    this.#arm("attach-retry", this.#followDelay, null, () => this.#dial());
    this.#followDelay = Math.min(this.#followDelay * 2, ATTACH_RETRY_MAX_MS);
  }

  /// A follow attempt's hello changes nothing of the replica: it proves the caps, and that the replica still names the query the attempt sent.
  #followHello(conn: Conn, caps: readonly string[]): boolean {
    if (JSON.stringify(this.#followAttach().query) !== JSON.stringify(conn.sent)) {
      this.#drop(conn, "now");
      return false;
    }
    conn.caps = caps;
    conn.phase = "answer";
    return true;
  }

  /// The answer to a follow's attempt, judged (`judgeAnswer`) before anything of it is installed. A resume or snapshot is evaluated over the replica the attach and its hello would leave, computed now and installed only with an answer the follow accepts, so a rejection installs nothing.
  #followAnswer(conn: Conn, follow: Follow, f: Record<string, unknown>): boolean {
    const check = conn.check ?? null;
    if (check !== null) check.via = conn.via;
    let answer: FollowAnswer;
    let attach: Step<string> | null = null;
    let noted: Step<string> | null = null;
    const expected = this.#host.verify();
    if (f.type === "updates" || f.type === "snapshot") {
      const a = this.#followAttach();
      if (JSON.stringify(a.query) !== JSON.stringify(conn.sent)) {
        this.#drop(conn, "now");
        return false;
      }
      attach = a;
      noted = noteHello(a.replica, conn.caps);
      answer = { kind: "state", frame: f, evaluation: evaluateAnswer(noted.replica, f, expected) };
    } else if (f.type === "moved" || f.type === "error") {
      answer = { kind: f.type, frame: f };
    } else {
      answer = { kind: "other" };
    }
    const verdict = judgeAnswer(follow, { path: conn.path, query: conn.sent }, answer);
    switch (verdict.kind) {
      case "hop":
        // A redirect ends a check: a follow takes over from it, holding the word of a move the check held.
        if (check !== null) {
          this.#check = null;
          this.#follow = follow;
        }
        if (!takeHop(follow, verdict.moved)) {
          this.#stopUnverified();
          return true;
        }
        this.#followDelay = ATTACH_RETRY_MIN_MS;
        // The drive at the end of this transition dials the new target.
        this.#invalidate();
        return false;
      case "retry":
        follow.snapshot = true;
        this.#drop(conn, "now");
        return false;
      case "redial":
        this.#drop(conn, "backoff");
        return false;
      case "absence":
        // At the old path a follow hands what it holds to the check; a check's own refusal ends its cycle.
        if (check !== null) this.#checkRefused(conn, check);
        else this.#beginCheck(follow.evidence, conn.via);
        return true;
      case "unverified":
        this.#stopUnverified();
        return true;
      case "engine": {
        // Judged over the replica the attach would leave, before anything of it goes in.
        if (answer.kind === "state" && !this.#keepsColdText(conn, f, answer.evaluation)) return false;
        // A resume of the socket a current 404 entitled may still have `removed` behind it, and nothing on a socket marks the end of that burst: the check holds that socket until an answer settles it (`#resumed`).
        const holds = check !== null && conn.via === "ws" && conn.proves === true;
        this.#endFollow(conn, holds);
        if (check !== null) this.#resumed(conn, check, holds);
        this.#host.apply(attach!);
        this.#host.apply(noted!);
        return this.#answer(conn, f, true);
      }
      case "stop":
        if (verdict.step === null) {
          this.#stopAs("version-overflow");
          return true;
        }
        this.#endFollow(conn);
        this.#host.apply(attach!);
        this.#host.apply(noted!);
        return this.#install(conn, f, verdict.step, expected);
      case "accept":
        return this.#accept(conn, follow, f, attach!, noted!, verdict.step, expected);
    }
  }

  /// A probe answer that proves the document at the attempt's path. At a destination the host moves the load there first (`moveTo`), and only then is the step installed, once, the one the answer was judged by; at the old path itself nothing moves. A hold defers the commit to the probe the thaw dials; a load that no longer stands where the follow started ends the follow with nothing installed. The install's listeners may close the tab or move it: the load is checked again after them, and a load still standing at the destination stores its copy there in this turn, the move's one store, before anything is sent from there.
  #accept(conn: Conn, follow: Follow, f: Record<string, unknown>, attach: Step<string>, noted: Step<string>, step: Step<AnswerOutcome>, expected: string | null): boolean {
    const moves = conn.path !== follow.from.path;
    if (moves) {
      const moved = this.#host.moveTo(follow.from, conn.path);
      if (moved === "held") {
        this.#invalidate();
        return false;
      }
      if (moved === "lost") {
        this.#endFollow(conn);
        this.#invalidate();
        return false;
      }
    }
    this.#endFollow(conn);
    // Every intent the follow took is followed now, a return to the old path's too, which rekeys nothing: a later word of one of them is stale (`followed`).
    for (const intent of follow.hops) this.#followed.add(intent);
    this.#host.apply(attach);
    this.#host.apply(noted);
    const handled = this.#install(conn, f, step, expected, !moves);
    // The copy follows the tab to its new path: the store writes it there in the history it had, at its next generation, and removes the old path's key only once the new one reads back. A copy storage refuses leaves the old key, and the move stands. The store's own listeners may close or move the tab too.
    if (moves && this.#host.alive()) this.#host.storeNow();
    if (!this.#host.alive()) this.retire();
    return handled;
  }

  /// The attempt's answer ended its follow, and its check unless `keepCheck`.
  #endFollow(conn: Conn, keepCheck = false): void {
    this.#follow = null;
    if (!keepCheck && conn.check !== undefined && this.#check === conn.check) this.#check = null;
    conn.follow = undefined;
    conn.check = undefined;
    this.#disarm("deadline");
  }

  /// The stop of a move that could not be verified: the stop a move takes (T kept and stored, nothing sent again), named as unverified.
  #stopUnverified(): void {
    this.#unverified = true;
    this.#follow = null;
    this.#stopAs("moved");
  }

  #hello(conn: Conn, caps: readonly string[]): boolean {
    if (conn.query !== undefined) {
      const attach = beginAttach(this.#host.replica());
      // The server registered the identity the socket opened with; one the replica no longer names would answer for neither.
      if (JSON.stringify(attach.query) !== JSON.stringify(conn.query)) {
        this.#drop(conn, "now");
        return false;
      }
      this.#host.apply(attach);
    }
    this.#host.apply(noteHello(this.#host.replica(), caps));
    conn.phase = "answer";
    return true;
  }

  /// Installs the step the answer is judged to be (`evaluateAnswer`, against the text the host verifies, where it verifies one), whatever its outcome, and goes on as that outcome says. A cold load's T is kept apart first where the step needs it (`#keepsColdText`), unless the follow that hands the answer on already judged it (`coldJudged`).
  #answer(conn: Conn, f: Record<string, unknown>, coldJudged = false): boolean {
    const expected = this.#host.verify();
    const answer = evaluateAnswer(this.#host.replica(), f, expected);
    if (answer.kind === "invalid") return this.#invalid(conn);
    if (answer.kind === "snapshot") return this.#forceSnapshot(conn);
    if (!coldJudged && !this.#keepsColdText(conn, f, answer)) return false;
    return this.#install(conn, f, answer.step, expected);
  }

  /// Whether the step `evaluation` holds may go in. Until a cold load has an answer accepted, T is a closed page's copy that may be its only one, and the engine adopts any differing snapshot over an empty queue: a snapshot of an epoch other than the one the attach named whose text is not T is another file put at the address. T is first written and read back as a copy no lifetime owns and every page offers (`keepOfferCopy`), whether or not the claimed copy is still stored. Where storage refuses it nothing goes in: the attempt ends as an invalid answer's does, keeping the follow or the check, the unchecked reading and the close risk, so the next answer in the backoff meets this again.
  #keepsColdText(conn: Conn, f: Record<string, unknown>, evaluation: Evaluation): boolean {
    if (!this.#cold || evaluation.kind !== "step" || evaluation.step.outcome !== "adopted") return true;
    if (f.type !== "snapshot" || f.epoch === conn.sent.epoch) return true;
    if (f.doc === replicaText(this.#host.replica())) return true;
    if (this.#host.keepOfferCopy?.() === true) return true;
    return this.#invalid(conn);
  }

  /// Installs `step`, the answer's, and goes on as its outcome says. A snapshot the engine took is a reset settled, and its copy is stored before the attempt goes live, unless `storeReset` is false: a follow's commit at a new path stores it itself, once the load is checked after the install.
  #install(conn: Conn, f: Record<string, unknown>, step: Step<AnswerOutcome>, expected: string | null, storeReset = true): boolean {
    this.#host.apply(step);
    switch (step.outcome) {
      case "resync":
        return this.#resync(conn);
      case "mismatch":
        this.#drop(conn, "now");
        return false;
      case "stopped":
        this.#halt();
        return true;
    }
    if (!ANSWERED.has(step.outcome)) return this.#invalid(conn);
    if (expected !== null) this.#host.verified();
    // A reset settled: the copy of what it left (a question, a merged or kept queue at the new position, or the adopted text) is stored now, in this turn, so nothing is published from a position storage does not hold yet.
    if (f.type === "snapshot" && storeReset) this.#host.storeNow();
    this.#answered(conn, f);
    return true;
  }

  /// Ends the attempt and attaches again for a snapshot at once; a snapshot already asked for and answered otherwise is a server the pump cannot follow, so that attempt ends in backoff.
  #forceSnapshot(conn: Conn): boolean {
    const r = this.#host.replica();
    if (r.pendingReset) return this.#invalid(conn);
    this.#host.apply(requestSnapshot(r));
    this.#drop(conn, "now");
    return false;
  }

  #answered(conn: Conn, f: Record<string, unknown>): void {
    conn.phase = "live";
    this.#resyncs = 0;
    // An attach that stands takes the backoff back to its floor. A check's resumed attach is not known to stand while a `removed` may still follow it: the cycle such a word starts goes in the backoff the attach found (`#burstRead`).
    if (conn.resumed === undefined) this.#attachDelay = ATTACH_RETRY_MIN_MS;
    this.#serverTooLarge = false;
    // The server took the attach, so the file a refusal or a cold load left unchecked is there; a resume on the socket a check holds settles nothing until an answer settles the check.
    if (this.#check === null) {
      this.#unchecked = false;
      this.#cold = false;
    }
    if (conn.via === "ws") {
      this.#silentRedials = 0;
      this.#wsDelay = WS_RETRY_MIN_MS;
      this.#syncLed = false;
    }
    const ex = this.#http?.conn === conn ? this.#http : null;
    if (f.type === "updates" && ex !== null) ex.resumed = true;
    if (f.type === "snapshot") {
      // The answer passed the snapshot's checks, so a conflict it reports names its disk side, a time or null and a name.
      const snap = f as unknown as SnapshotFrame;
      this.#conflict = snap.conflicted;
      this.#conflictDisk = snap.conflicted ? { mtimeNs: snap.conflict_disk_mtime_ns ?? null, side: snap.conflict_disk_side } : null;
      if (!snap.conflicted) this.#host.diskStat?.(snap.mtime_ns, snap.size);
      this.#presence(conn, { kind: "seed", cursors: snap.cursors.map(peerCursor) });
      // A reset skips the push a sync request carried.
      if (this.#slot?.gen === conn.gen) this.#slot = null;
      this.#markPushAnswered(conn, false);
      if (ex !== null) {
        ex.stateRead = true;
        ex.restating = true;
      }
    }
  }

  #live(conn: Conn, f: Record<string, unknown>): boolean {
    switch (f.type) {
      case "updates": {
        // A live frame before the check clears would move T unverified.
        if (this.#host.verify() !== null) return this.#forceSnapshot(conn);
        const step = receiveUpdates(this.#host.replica(), f as unknown as UpdatesFrame);
        this.#host.apply(step);
        switch (step.outcome) {
          case "resync":
            return this.#resync(conn);
          case "mismatch":
            this.#drop(conn, "now");
            return false;
          case "stopped":
            this.#halt();
            return true;
        }
        return STEPPED.has(step.outcome) ? true : this.#invalid(conn);
      }
      case "push-ok":
      case "push-stale":
        return isPushReplyFrame(f) ? this.#pushAnswer(conn, f) : this.#invalid(conn);
      case "push-failed":
        return isPushFailedFrame(f) ? this.#pushAnswer(conn, f) : this.#invalid(conn);
      case "flush":
        if (!isFlushFrame(f)) return this.#invalid(conn);
        if (f.error !== undefined) this.#flushError = f.error;
        else if (!f.dirty) this.#flushError = null;
        // A flush that failed wrote nothing, and one that names no time names no file.
        if (f.error === undefined && f.mtime_ns !== undefined && !this.#conflict) this.#host.diskStat?.(f.mtime_ns, f.size);
        if (this.#http?.conn === conn) this.#flushIn(this.#http, f);
        return true;
      case "conflict":
        if (!isConflictFrame(f)) return this.#invalid(conn);
        this.#conflict = f.active;
        // A side that names no time is a conflict over a file that is gone: an Overwrite names that as an explicit null.
        this.#conflictDisk = f.active ? { mtimeNs: f.disk_mtime_ns ?? null, side: f.disk_side } : null;
        if (this.#http?.conn === conn) this.#http.conflictRead = true;
        return true;
      case "closed":
        if (!isClosedFrame(f)) return this.#invalid(conn);
        this.#drop(conn, "backoff");
        return false;
      case "cursor":
        if (!isCursorFrame(f)) return this.#invalid(conn);
        this.#presence(conn, { kind: "moved", cursor: peerCursor(f) });
        return true;
      case "cursor-gone":
        if (!isVersion(f.id)) return this.#invalid(conn);
        this.#presence(conn, { kind: "gone", id: f.id });
        return true;
      case "snapshot":
        return this.#invalid(conn);
      default:
        // A frame a later server adds carries nothing here, and proves nothing either.
        return false;
    }
  }

  /// An exchange's flush frames in the order its request asked for them: a resume's own flush state comes first, then any flush error the server restates, then the push's reply, and only a flush after all of them can be the forced final one.
  #flushIn(ex: Exchange, f: FlushFrame): void {
    if (ex.resumed && !ex.stateRead) {
      // Only an ordinary flush after the conflict state completes the resume's own state: a flush ahead of the conflict state, or a restated error, is not it.
      if (ex.conflictRead && f.error === undefined) {
        ex.stateRead = true;
        ex.restating = true;
      }
      return;
    }
    if (ex.pushed && !ex.pushAnswered) return;
    if (ex.restating) {
      ex.restating = false;
      if (f.error !== undefined) return;
    }
    ex.final = f;
  }

  #pushAnswer(conn: Conn, f: PushOkFrame | PushStaleFrame | PushFailedFrame): boolean {
    const ex = this.#http?.conn === conn ? this.#http : null;
    // The push's reply comes after the resume's own disk state: one ahead of it answers nothing the exchange can stand on, whatever position it names, so it ends the exchange before it changes anything, and the next attach settles the push.
    if (ex !== null && ex.resumed && !ex.stateRead) return this.#invalid(conn);
    const step = noteServerFrame(this.#host.replica(), f);
    // A reply at a position no page can name stops the load whether or not a push is in flight.
    if (step.outcome === "stopped") {
      this.#host.apply(step);
      this.#halt();
      return true;
    }
    const slot = this.#slot;
    if (slot === null || slot.gen !== conn.gen) return this.#invalid(conn);
    this.#host.apply(step);
    if (step.outcome === "resync") return this.#resync(conn);
    const r = this.#host.replica();
    if (f.type === "push-ok") {
      // The echo comes first and settles the batch; an ok without it, or at a head this replica has not reached, means frames went missing.
      const echoPending = queueOf(r).some((u) => u.client === slot.client && u.seq <= slot.upTo);
      if (echoPending || targetVersion(r) < f.version) return this.#invalid(conn);
      this.#slot = null;
      this.#markPushAnswered(conn, false);
      this.#pushDelay = PUSH_RETRY_MIN_MS;
      this.#pushRetryAt = null;
      return true;
    }
    this.#slot = null;
    if (f.type === "push-stale") {
      this.#markPushAnswered(conn, false);
      // Short of the head the stale reply names, only a reattach catches up.
      if (targetVersion(r) < f.version) {
        this.#drop(conn, "backoff");
        return false;
      }
      // A server's stale follows a catch-up, so each names a newer head of its lineage, or a head in a new lineage; one at or below a head a stale already named in the same lineage repeats a refusal, never takes the push, and the resend waits for the push retry backoff, on either transport.
      const last = this.#staleAt;
      if (last !== null && last.epoch === f.epoch && f.version <= last.version) {
        this.#pushRetryAt = this.#clock.now() + this.#pushDelay;
        this.#pushDelay = Math.min(this.#pushDelay * 2, PUSH_RETRY_MAX_MS);
      } else {
        this.#staleAt = { epoch: f.epoch, version: f.version };
      }
      return true;
    }
    this.#markPushAnswered(conn, true);
    this.#recordFailure = { message: f.message, client: slot.client, upTo: slot.upTo };
    // The queue, its sent bound and the transport stay. One deadline holds the retry back on both transports, through any change of transport, and no kick cuts it short.
    this.#pushRetryAt = this.#clock.now() + this.#pushDelay;
    this.#pushDelay = Math.min(this.#pushDelay * 2, PUSH_RETRY_MAX_MS);
    return true;
  }

  /// Presence comes from a socket alone.
  #presence(conn: Conn, p: Presence): void {
    if (conn.via === "ws") this.#host.presence?.(p);
  }

  #markPushAnswered(conn: Conn, failed: boolean): void {
    const ex = this.#http;
    if (ex === null || ex.conn !== conn) return;
    ex.pushAnswered = true;
    ex.restating = false;
    if (failed) ex.pushFailed = true;
  }

  #error(conn: Conn, f: Record<string, unknown>): boolean {
    if (!isErrorFrame(f) || typeof f.message !== "string") return this.#invalid(conn);
    // The reason alone decides; the message is for people.
    const reason = f.reason;
    switch (reason) {
      case "version-overflow":
        this.#stopAs("version-overflow");
        return true;
      case "attach-failed":
        this.#attachFailed(conn);
        return true;
      case "move-unverified":
        // The server could not verify a move of this file: nothing proves where it is, so live editing stops here, the text kept.
        this.#stopUnverified();
        return true;
      case "not-recorded":
        // The push task failed after the frame was read: whether its prefix landed is settled by echo or receipt on a reattach under the same client, not by a resend.
        this.#host.apply(noteError(this.#host.replica(), reason));
        this.#drop(conn, "now");
        return false;
    }
    this.#host.apply(noteError(this.#host.replica(), reason));
    if (reason === "malformed-frame" || reason === "bad-changeset") this.#host.apply(requestSnapshot(this.#host.replica()));
    // The document is larger than the server keeps live: named as a size block, so the tab offers its copy and download, while the attach is tried again in backoff.
    if (reason === "doc-too-large") this.#serverTooLarge = true;
    this.#drop(conn, "backoff");
    return false;
  }

  /// A refused attach proves nothing about the file by itself: the absence check finds out whether it is gone.
  #attachFailed(conn: Conn): void {
    this.#host.apply(noteError(this.#host.replica(), "attach-failed"));
    this.#beginCheck("none", conn.via);
  }

  // The absence check.

  /// Starts an absence check holding `evidence`, or raises the word a running one holds. The attempt, its timers and any GET end, a Save is held (`#holdSaves`), and the file reads unchecked until the check resolves: an answer the engine takes at the address, a redirect the follow takes over, the stop that keeps the text, or the proof that the file is gone. `via` is the transport the word came over, which the check's requests take first. The first GET goes at once, or with `later` after the attach backoff.
  #beginCheck(evidence: MoveEvidence, via: Via, later = false): void {
    if (this.#check !== null) {
      raiseEvidence(this.#check.follow, evidence);
      return;
    }
    this.#unchecked = true;
    // The route that refused leads nothing: the check's own cycle says what goes next.
    this.#syncLed = false;
    this.#holdSaves();
    this.#follow = null;
    this.#check = { follow: startFollow(this.#host.address(), evidence), stage: "attach", via, entitled: null, proof: null };
    this.#invalidate();
    if (later) this.#checkRetry(() => this.#checkCycle());
    else this.#checkCycle();
  }

  /// The engine took a check's answer at the address. A server that keeps a removed session resumes the check's attach and writes `removed` behind the answer, where a later one refuses the attach before registering it, and on a socket nothing marks where that burst ends. On the socket a current 404 entitled (`holds`) the check stands and nothing is sent: a `removed` there speaks for it (`#removedAfterResume`), and with none by `ASK_AFTER_RESUME_MS` the check asks over the sync route (`#askAfterResume`). Any other resume ended the check; a `removed` in that span still carries the word of a move the check held.
  #resumed(conn: Conn, check: Check, holds: boolean): void {
    conn.resumed = { check, burst: true };
    if (holds) this.#arm("deadline", ASK_AFTER_RESUME_MS, conn.gen, () => this.#askAfterResume(check));
    else this.#arm("deadline", ASK_AFTER_RESUME_MS, conn.gen, () => this.#burstRead(conn));
  }

  /// No `removed` came on the socket the check holds. The same attach-only request goes once more over the sync route, whose answer is one delimited body: a `removed` or a refusal in it proves the file gone, and a resume read whole without either ends the check at the address, the socket dialed again at once when the exchange ends. Asking closes the held socket. A request that cannot go now (a name not held, nothing to be sent) ends that socket too, and the check dials attach-only in the backoff.
  #askAfterResume(check: Check): void {
    // The request carries the 404's entitlement: it is the same check's fresh request at the same address, asked again where its answer has an end, so it answers what the held socket could not delimit. It carries it only while nothing has changed since the 404: this timer runs only under the attempt the 404 entitled (no freeze, wake, move of the page's own, error or redial since), the bound the 404 was heard under (address, renames, base or question, captures) holds now with no such move out, and the answer proves only under that bound again (`#removedAfterResume`, `#checkRefused`). Any other change of transport voids the 404.
    if (check.proof !== null && sameBound(check.proof, this.#checkBound()) && !this.#host.leaving()) check.entitled = this.#generation;
    if (this.#exchange("fallback", null)) this.#wsDue = true;
    else this.#redial("backoff");
  }

  /// The span after a resume that ended its check passed with no `removed`: the attach stood, so the backoff goes back to its floor, and a later `removed` there is a word of its own.
  #burstRead(conn: Conn): void {
    if (conn.resumed !== undefined) conn.resumed.burst = false;
    this.#attachDelay = ATTACH_RETRY_MIN_MS;
  }

  /// A `removed` on an attempt whose answer the engine took for a check. On the fresh request a current 404 entitled (the socket the check holds, or the sync request that carries its entitlement), under the same bound (no move of the page's own captured the load since the 404) and with no such move out, it is the refusal a later server sends there: the file is proved gone with that refusal's outcome. Nothing can come between: such an attach sends nothing, and a live update moves the bound. Any other such word takes the check up again, its GET after the attach backoff, which that answer did not reset: a session that keeps saying `removed` is asked in backoff, never at once. The next cycle holds the word of a move the check held only while the answer's burst may still be read; after it the attach stood, and the word is a new one.
  #removedAfterResume(conn: Conn, resumed: Resumed): void {
    const check = resumed.check;
    if (conn.proves === true && check.proof !== null && sameBound(check.proof, this.#checkBound()) && !this.#host.leaving()) {
      // Unresolved again until the proof settles it, as when a refusal comes.
      this.#unchecked = true;
      this.#invalidate();
      this.#provenGone(check);
      return;
    }
    // A check still holding this socket ends with this cycle, so the next one begins afresh.
    if (this.#check === check) this.#check = null;
    this.#beginCheck(resumed.burst ? check.follow.evidence : "none", conn.via, true);
    // The server says the file is gone, so T may be its only copy: it is stored now, as a stop stores it, while the check finds out.
    this.#host.storeNow();
  }

  /// A cycle of the check begins with a GET of the address, bound to the attempt and to `#checkBound` as it goes out. While a move of the page's own takes the address away nothing is asked: the check waits for that move's end (`absenceHint`). While nothing may be sent the cycle goes on attach-only once it may.
  #checkCycle(): void {
    const check = this.#check!;
    check.entitled = null;
    check.proof = null;
    if (this.#host.leaving()) {
      check.stage = "deferred";
      return;
    }
    check.stage = "attach";
    if (!this.#canSend()) return;
    check.stage = "get";
    const gen = this.#generation;
    const bound = this.#checkBound();
    const controller = new AbortController();
    const timer = this.#clock.setTimeout(() => this.#continue(gen, () => this.#gotten("unknown", bound)), PROBE_TIMEOUT_MS);
    this.#probe = { gen, controller, timer };
    let probe: Promise<ProbeResult>;
    try {
      probe = this.#host.probeFile(controller.signal);
    } catch {
      probe = Promise.resolve("unknown");
    }
    probe.then(
      (found) => this.#continue(gen, () => this.#gotten(found, bound)),
      () => this.#continue(gen, () => this.#gotten("unknown", bound)),
    );
  }

  /// The check's GET answered, or ran past its deadline as unknown. A current 404 under the binding it went out under entitles the fresh attach-only request sent at once to prove the file gone. Any other answer proves nothing either way: a file there may still be refused, and a lost answer says nothing. The cycle then goes on attach-only in the attach backoff, never with another GET first.
  #gotten(found: ProbeResult, bound: CheckBound): void {
    const probe = this.#probe;
    // An answer after the deadline, or after the attempt changed, finds the GET already ended.
    if (probe === null) return;
    this.#probe = null;
    this.#endProbe(probe);
    const check = this.#check;
    if (check === null) return;
    check.stage = "attach";
    if (found === "absent" && sameBound(bound, this.#checkBound())) {
      check.entitled = this.#generation;
      check.proof = bound;
      this.#checkDial();
      return;
    }
    this.#checkRetry();
  }

  /// The check's attach was refused. Only the fresh request a current 404 entitled, with the attempt and the binding unchanged since that 404 and no move of the page's own taking the address away, proves the file gone; a refusal before the GET, beside it, after any change of attempt or while such a move is out starts the next cycle, which waits for that move's end.
  #checkRefused(conn: Conn, check: Check): void {
    const proved = conn.proves === true && check.proof !== null && sameBound(check.proof, this.#checkBound()) && !this.#host.leaving();
    this.#invalidate();
    if (proved) this.#provenGone(check);
    else this.#checkCycle();
  }

  /// The file is proved gone. After a word that the document moved, nothing proves where it went: the stop that keeps the text. Otherwise the file is missing, its text kept.
  #provenGone(check: Check): void {
    this.#check = null;
    if (check.follow.evidence !== "none") this.#stopUnverified();
    else this.#enterMissing();
  }

  /// The check's next request goes after the attach backoff, doubling, as any attach that was refused: an attach-only dial, unless `next` is the next cycle's GET.
  #checkRetry(next: () => void = () => this.#dial()): void {
    if (!this.#canSend() || this.#timers.has("attach-retry")) return;
    this.#arm("attach-retry", this.#attachDelay, this.#generation, next);
    this.#attachDelay = Math.min(this.#attachDelay * 2, ATTACH_RETRY_MAX_MS);
  }

  /// The fresh request a current 404 entitles goes over the transport the check's last attempt went over: a switch of transport on the way would void it.
  #checkDial(): void {
    if (this.#check?.via === "http") this.#exchange("fallback", null);
    else this.#dial();
  }

  /// The next attach: the fresh request a 404 entitled goes the check's way, any other on a socket first.
  #dialNext(): void {
    if (this.#check !== null && this.#check.entitled === this.#generation) this.#checkDial();
    else this.#dial();
  }

  /// Whether the attempt about to go out is the one a current 404 entitled: no attempt has ended since that 404. Asked once per attempt, which takes the entitlement either way.
  #entitled(): boolean {
    const check = this.#check;
    if (check === null) return false;
    const entitled = check.entitled === this.#generation;
    check.entitled = null;
    return entitled;
  }

  /// The fields of an attempt that dials for the check, if one runs.
  #checkOf(proves: boolean): Pick<Conn, "check" | "proves"> {
    return this.#check === null ? {} : { check: this.#check, proves };
  }

  /// What a 404 of the check is bound to now.
  #checkBound(): CheckBound {
    const at = this.#host.address();
    const r = this.#host.replica();
    return { path: at.path, renames: at.renames, epoch: epochOf(r), version: targetVersion(r), captures: this.#captures };
  }

  /// A follow or a check begins: a Save whose exchange it cuts short answers what that exchange already read of a failure, else unknown, never what the cut decides; a Save still waiting to go answers `moving`, and is never sent after.
  #holdSaves(): void {
    const ex = this.#http;
    if (ex?.save != null) {
      ex.save.resolve(ex.pushFailed ? "record-failed" : ex.final?.error !== undefined ? "flush-error" : "unknown");
      ex.save = null;
    }
    this.#saveWaiting?.resolve("moving");
    this.#saveWaiting = null;
  }

  /// Where the load's file is, or whether it is, is being found out.
  #placeUnresolved(): boolean {
    return this.#follow !== null || this.#check !== null;
  }

  /// What judges the next attempt's answer before anything of it is installed: the follow's record or the check's, null for an ordinary attach.
  #judge(): Follow | null {
    return this.#follow ?? this.#check?.follow ?? null;
  }

  #endProbe(probe: Probe): void {
    this.#clock.clearTimeout(probe.timer);
    probe.controller.abort();
  }

  #resync(conn: Conn): boolean {
    // Answers that keep naming a position this replica cannot follow call for a snapshot rather than another attempt at the same position.
    this.#resyncs += 1;
    if (this.#resyncs >= 2) this.#host.apply(requestSnapshot(this.#host.replica()));
    this.#drop(conn, "backoff");
    return false;
  }

  #invalid(conn: Conn): boolean {
    this.#drop(conn, "backoff");
    return false;
  }

  /// Ends `conn`'s attempt and goes on as `next` says.
  #drop(conn: Conn, next: Next): void {
    const ex = this.#http;
    if (ex !== null && ex.conn === conn) {
      this.#endExchange(ex, "dropped", next);
      return;
    }
    this.#redial(next);
  }

  #redial(next: Next): void {
    this.#invalidate();
    if (next === "now") this.#dialNext();
    else if (next === "backoff") this.#scheduleWs();
  }

  /// Arms the socket's retry in backoff, unless one is already on its way: exchanges in a row never push it further out.
  #scheduleWs(): void {
    if (this.#follow !== null) {
      this.#followRetry();
      return;
    }
    if (this.#check !== null) {
      this.#checkRetry();
      return;
    }
    if (!this.#canSend() || this.#timers.has("ws-retry")) return;
    this.#armWsRetry(this.#clock.now() + this.#wsDelay);
    this.#wsDelay = Math.min(this.#wsDelay * 2, WS_RETRY_MAX_MS);
  }

  #armWsRetry(at: number): void {
    this.#arm("ws-retry", Math.max(0, at - this.#clock.now()), null, () => this.#retryWs());
    this.#wsRetryAt = at;
  }

  /// The socket's retry came due. It never cuts an exchange short: the socket dials when that exchange ends.
  #retryWs(): void {
    if (this.#http !== null) {
      this.#wsDue = true;
      return;
    }
    if (this.#ws === null && this.#probe === null) this.#dial();
  }

  // The sync route.

  /// One finite attach over `POST /api/doc/sync`. It carries a push only from a proven attachment at head (a live socket's, or the one a whole exchange left), planned as the socket plans one, and selects and marks the prefix before `beginAttach` clears that attachment. A push in flight leaves its outcome open, so the exchange attaches only and settles it by echo or receipt; the push retry deadline holds back every push, an explicit Save's too, which then asks for its flush alone; and a refused request's push goes again only with an explicit Save, as on the socket. A carry that cannot go answers false and starts nothing. A socket retry armed before it stays armed.
  ///
  /// During a follow every exchange, a Save's included, is the follow's attempt at its phase's path: it carries no push and asks no flush, and it records the follow's query instead of installing it, so its answer is judged before anything of it goes in.
  #exchange(kind: "fallback" | "carry" | "save", save: SaveRun | null): boolean {
    if (!this.#canSend() || this.#check?.stage === "deferred") {
      save?.resolve(this.#haltVerdict() ?? "unavailable");
      return false;
    }
    // Under a name the page does not hold nothing attaches, so a Save meanwhile is held back, not lost.
    if (!this.#owned(attachIdOf(this.#host.replica()))) {
      save?.resolve("blocked");
      return false;
    }
    const follow = this.#judge();
    const path = follow?.target ?? this.#host.address().path;
    const fields = this.#net.syncFields(path);
    const flush = follow === null && kind === "save";
    let built: Built | null = null;
    if (follow === null && this.#slot === null && !this.#pushHeld() && (kind === "save" || this.#exchangeRefused === null)) {
      built = this.#build("http", () => this.#syncBounds(fields, flush));
    }
    // A repair in the build can move the allocator at the last number, and the attach then names the fresh id: its name is waited for as any attach's, before anything is marked sent.
    if (!this.#owned(attachIdOf(this.#host.replica()))) {
      save?.resolve("blocked");
      return false;
    }
    let push: PushFrame | null = null;
    if (built !== null) {
      this.#host.apply(built);
      push = built.batch;
    }
    if (kind === "carry" && push === null) return false;
    const proves = this.#entitled();
    const retryAt = this.#wsRetryAt;
    this.#invalidate();
    if (retryAt !== null) this.#armWsRetry(retryAt);
    const gen = ++this.#generation;
    let conn: Conn;
    if (follow === null) {
      const attach = beginAttach(this.#host.replica());
      this.#host.apply(attach);
      conn = { via: "http", gen, phase: "hello", path, sent: attach.query };
    } else {
      conn = { via: "http", gen, phase: "hello", path, sent: this.#followAttach().query, follow, ...this.#checkOf(proves) };
    }
    const body = syncBody(fields, conn.sent, push, flush);
    const controller = new AbortController();
    const ex: Exchange = {
      conn,
      controller,
      timer: null,
      pushed: push !== null,
      flush,
      save,
      resumed: false,
      conflictRead: false,
      stateRead: false,
      restating: false,
      pushAnswered: false,
      pushFailed: false,
      final: null,
    };
    ex.timer = this.#clock.setTimeout(() => this.#continue(gen, () => this.#endExchange(ex, "unknown", "backoff")), SYNC_TIMEOUT_MS);
    this.#http = ex;
    // The Save goes out here, and only here: its answer is this exchange's.
    for (const note of save?.notes ?? []) note.sent = true;
    if (push !== null) {
      this.#slot = { gen, client: push.updates[0].clientID, upTo: push.updates[push.updates.length - 1].seq };
    }
    let reply: Promise<SyncReply>;
    try {
      reply = this.#net.postSync(body, controller.signal);
    } catch (e) {
      reply = Promise.reject(e);
    }
    reply.then(
      (res) => this.#continue(gen, () => this.#replied(ex, res)),
      () => this.#continue(gen, () => this.#endExchange(ex, "unknown", "backoff")),
    );
    return true;
  }

  #replied(ex: Exchange, res: SyncReply): void {
    if (this.#fenced()) return;
    const { status, body } = res;
    if (status === 200 && isSyncResponse(body)) {
      // An answer lifts the refusal of a request that carried no push. A refused push stays refused through any answer short of a whole Save, a carrying Save's included: one cut short proves nothing of that body.
      if (this.#refusedPush === null) this.#exchangeRefused = null;
      for (const frame of body.frames) {
        if (this.#http !== ex) return;
        this.#frame(ex.conn, frame);
        // Only the reply's last frame can be its final flush: once a frame after it is read, it is not. A terminal behind it is read while it still stands, so a Save that terminal cuts short answers the error the flush carried.
        if (!isRecord(frame) || frame.type !== "flush") ex.final = null;
      }
      // The last frame may have ended the exchange as any earlier one could: then nothing of it is read as whole.
      if (this.#http !== ex) return;
      // A Save the server answered whole lifts any refusal, whether or not it carried the refused work.
      if (ex.flush && this.#whole(ex)) {
        this.#exchangeRefused = null;
        this.#refusedPush = null;
      }
      this.#endExchange(ex, "complete", "backoff");
      return;
    }
    if (status === 404) {
      this.#stopAs("older-server");
      return;
    }
    if (REFUSED_STATUSES.includes(status)) {
      const slot = this.#slot?.gen === ex.conn.gen ? this.#slot : null;
      // A request that carried no push says nothing of the run a refused push carried: that refusal stands as it was.
      if (slot !== null || this.#refusedPush === null) {
        this.#exchangeRefused = status;
        this.#refusedPush = slot === null ? null : { client: slot.client, upTo: slot.upTo };
      }
      this.#endExchange(ex, "refused", "backoff");
      return;
    }
    if (DENIED_STATUSES.includes(status)) {
      this.#exchangeRefused = status;
      this.#refusedPush = null;
      this.#denied = true;
      this.#endExchange(ex, "refused", "none");
      return;
    }
    this.#endExchange(ex, "unknown", "backoff");
  }

  /// The reply answered all its request asked, in order: the attach with its disk state, the push it carried (or a reset that skipped it) and, unless a failed push suppressed it, the forced final flush.
  #whole(ex: Exchange): boolean {
    return ex.conn.phase === "live" && ex.stateRead && (!ex.pushed || ex.pushAnswered) && (!ex.flush || ex.pushFailed || ex.final !== null);
  }

  /// An exchange is a finite attachment. A complete reply that answered all its request asked leaves its attachment proven, so the next exchange can carry the prefix even when no socket ever opens, and leaves the sync route the transport that last answered. Anything less detaches: a push it left unanswered is settled by the next attach.
  #endExchange(ex: Exchange, ending: Ending, next: Next): void {
    if (this.#http !== ex) return;
    this.#http = null;
    this.#generation += 1;
    this.#clock.clearTimeout(ex.timer);
    ex.controller.abort();
    if (this.#slot?.gen === ex.conn.gen) this.#slot = null;
    const proven = ending === "complete" && this.#whole(ex);
    if (!proven) this.#host.apply(noteDetached(this.#host.replica()));
    this.#syncLed = proven;
    if (ex.save !== null) ex.save.resolve(this.#verdict(ex, ending));
    if (this.#isHalted() || this.#saveWaiting !== null) return;
    // After a Save, or with the socket's retry come due meanwhile, the socket comes back at once; otherwise in backoff. A follow's phase keeps its own backoff whatever ended.
    const due = this.#wsDue;
    this.#wsDue = false;
    const then = this.#judge() === null && (ex.save !== null || due) && next !== "none" ? "now" : next;
    if (then === "now") this.#dial();
    else if (then === "backoff") this.#scheduleWs();
  }

  // Save.

  #dispatchSave(): void {
    const run = this.#saveWaiting!;
    this.#saveWaiting = null;
    if (!this.#canSend()) {
      run.resolve(this.#haltVerdict() ?? "unavailable");
      return;
    }
    this.#host.drainInput();
    this.#exchange("save", run);
  }

  /// A Save's result comes from its own exchange alone: settled local work and its distinct final flush, clean, or dirty with no error, which only says something newer may be on its way to disk. A reply short of that final flush is unknown.
  #verdict(ex: Exchange, ending: Ending): SaveResult {
    const final = ex.final;
    // The error of the Save's own forced flush answers it ahead of any stop: a terminal read behind that flush (a stop frame, a move nothing proves) halts the load, but the write the Save asked for failed all the same. A failed push suppresses that flush, so a Save whose push failed answers the stop, else the record failure, whatever flush follows. Neither a resume's or snapshot's own disk state nor an error the server restates is ever `final` (`#flushIn`).
    if (!ex.pushFailed && final?.error !== undefined) return "flush-error";
    const halted = this.#haltVerdict();
    if (halted !== null) return halted;
    if (ending === "refused") return "refused";
    if (ex.pushFailed) return "record-failed";
    if (this.#serverTooLarge) return "blocked";
    if (ending !== "complete" || !this.#whole(ex) || final === null) return "unknown";
    const r = this.#host.replica();
    if (blocksPublication(r) || this.#pushBlocked()) return "blocked";
    if (hasWork(r)) return "unsettled";
    return final.dirty ? "unproved-concurrent-activity" : "saved";
  }

  #haltVerdict(): "stopped" | "missing" | null {
    if (this.#missing) return "missing";
    return this.#isHalted() ? "stopped" : null;
  }

  // Stops.

  #stopAs(why: StopReason): void {
    this.#host.apply(stopReplica(this.#host.replica(), why));
    this.#halt();
  }

  #enterMissing(): void {
    // Missing is the answer an unchecked file waited for, and a risk of its own.
    this.#unchecked = false;
    this.#missing = true;
    this.#halt();
  }

  /// Terminal for this load: both transports and every timer end, nothing is dialed or pushed again, and T is stored at once.
  #halt(): void {
    this.#halted = true;
    this.#follow = null;
    this.#check = null;
    // Nothing attaches again and no retirement is tried again, so no name is waited for.
    this.#awaiting = null;
    this.#retireAwaiting = null;
    this.#retireFailed = false;
    this.#invalidate();
    this.#disarmAll();
    this.#saveWaiting?.resolve(this.#haltVerdict() ?? "stopped");
    this.#saveWaiting = null;
    this.#host.storeNow();
  }

  /// Ends the current attempt, whichever transport it is on, and any probe: a later callback of either finds a newer generation. A push in flight stays marked sent in the engine, and the next attach settles it. Only an attempt the server registered detaches the replica: a socket that never got its hello changed nothing, and a proven attachment outlives it.
  #invalidate(detach = true): void {
    this.#generation += 1;
    this.#disarm("ws-retry");
    this.#disarm("attach-retry");
    this.#disarm("deadline");
    const probe = this.#probe;
    if (probe !== null) {
      this.#probe = null;
      this.#endProbe(probe);
      // A change of attempt voids the check's GET: the cycle goes on attach-only, never with a GET first.
      if (this.#check?.stage === "get") this.#check.stage = "attach";
    }
    this.#slot = null;
    let registered = false;
    const ws = this.#ws;
    if (ws !== null) {
      this.#ws = null;
      registered = ws.conn.phase !== "hello";
      try {
        ws.socket.close();
      } catch {
        // Already closed.
      }
      // No word of the carets that socket relayed follows its end.
      this.#host.presence?.({ kind: "clear" });
    }
    const ex = this.#http;
    if (ex !== null) {
      this.#http = null;
      registered = true;
      this.#clock.clearTimeout(ex.timer);
      ex.controller.abort();
      ex.save?.resolve(this.#verdict(ex, "overtaken"));
    }
    if (detach && registered) this.#host.apply(noteDetached(this.#host.replica()));
  }

  // Timers.

  #arm(name: TimerName, ms: number, gen: number | null, fn: () => void): void {
    this.#disarm(name);
    const id = this.#clock.setTimeout(() => {
      if (this.#timers.get(name) !== id) return;
      this.#timers.delete(name);
      if (name === "ws-retry") this.#wsRetryAt = null;
      this.#continue(gen, fn);
    }, ms);
    this.#timers.set(name, id);
  }

  #disarm(name: TimerName): void {
    if (name === "ws-retry") this.#wsRetryAt = null;
    if (!this.#timers.has(name)) return;
    this.#clock.clearTimeout(this.#timers.get(name));
    this.#timers.delete(name);
  }

  #disarmAll(): void {
    for (const name of [...this.#timers.keys()]) this.#disarm(name);
    this.#wsDue = false;
  }

  /// One clock from the first pending work, including before any socket opens. Only a valid inbound frame for the current attempt restarts it (by disarming it, so this arms a fresh one); typing, sending, opening and an invalid frame never do. Work the pump holds back itself, behind a push deadline, a size block, a name it waits for or numbering the host does not allow, waits on nothing from the server, so it counts only while a push is in flight: a quiet server there is no reason to give up a socket that answered.
  #syncSilence(): void {
    const r = this.#host.replica();
    const pushWaits = this.#pushRetryAt !== null && this.#clock.now() < this.#pushRetryAt;
    const heldBack = this.#pushBlocked() || pushWaits || this.#awaiting !== null;
    const owed = queueOf(r).length > 0 || (r.heldInput !== null && this.#host.numberingAllowed());
    const pending = this.#slot !== null || this.#saveOpen() || (owed && !heldBack);
    if (!pending || !this.#started || this.#isHalted() || this.#isFrozen()) {
      this.#disarm("silence");
      return;
    }
    if (this.#timers.has("silence")) return;
    const dueAt = this.#clock.now() + SILENCE_MS;
    this.#arm("silence", SILENCE_MS, null, () => this.#silent(dueAt));
  }

  // State.

  #canSend(): boolean {
    return this.#started && !this.#retired && !this.#isHalted() && !this.#denied && !this.#isFrozen();
  }

  #isHalted(): boolean {
    return this.#halted || this.#host.replica().stopped !== null;
  }

  #isFrozen(): boolean {
    return this.#frozen || this.#host.frozen(this.#follow?.target ?? null);
  }

  #saveOpen(): boolean {
    return this.#saveWaiting !== null || this.#http?.save != null;
  }

  /// A live socket or an exchange in flight; a socket still dialing is not.
  #transportUp(): boolean {
    return this.#ws?.conn.phase === "live" || this.#http !== null;
  }

  /// An unchecked file, its probe out or not, counts with the rest, and so does a text still to be verified (until the first answer matches it, T may be the file's only copy) and a retirement not yet proved spent (a restored copy could send those numbers again).
  #outstanding(r: Replica): boolean {
    return hasWork(r) || r.question !== null || r.pendingReset || r.poisoned || r.distrusted.size > 0 ||
      r.stopped !== null || this.#halted || this.#missing || this.#unchecked || this.#saveOpen() ||
      this.#host.verify() !== null || unprovedRetirements(r).length > 0;
  }

  #read(): PumpReading {
    const r = this.#host.replica();
    const sizeBlocked = this.#sizeBlocked();
    const failure = this.#recordFailure !== null || this.#flushError !== null || this.#conflict || sizeBlocked !== null;
    // Live protocol progress on either leg: a socket that answered its attach, the sync route while it is the transport that last answered, or this pump's own Save exchange on its way.
    const usable = this.#ws?.conn.phase === "live" || this.#syncLed || this.#http?.save != null;
    // A wait for a name holds back only work there is: with none the tab is saved; with some it is the page's own wait, not the network's, so unsaved, never offline.
    const awaiting = this.#awaited();
    const status = !this.#outstanding(r) && !failure ? "saved" : usable || awaiting !== null ? "unsaved" : "offline";
    return {
      status,
      recordFailure: this.#recordFailure?.message ?? null,
      flushError: this.#flushError,
      conflict: this.#conflict,
      conflictDisk: this.#conflictDisk,
      stop: r.stopped,
      missing: this.#missing,
      unchecked: this.#unchecked,
      sizeBlocked,
      exchangeRefused: this.#exchangeRefused,
      numberingHeld: r.heldInput !== null,
      awaitingOwner: awaiting,
      verifying: this.#host.verify() !== null,
      unverified: this.#unverified,
      checking: this.#check !== null,
    };
  }
}
