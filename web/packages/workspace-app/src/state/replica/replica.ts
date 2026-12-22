/// The document replica, headless: the page's text T over the last text S it
/// knows the server held at a version, the numbered edits between them, and
/// what every attach answer and frame does to them. Values are immutable:
/// each operation returns the next replica, the change the view must apply
/// to move from the old T (`viewChange`, null when T is unchanged or the
/// view made the change itself) and a named outcome.
///
/// Invariant: while `synced` is non-null, T is `synced` with the queue applied in order, then any held input; while it is null (asking, stopped, or a copy that held only its text) the queue is empty, no input is held and the state carries no collab.
///
/// No number is ever minted at or past `MAX_SEQ`, so `nextSeq` is always `minted + 1` and stays representable.
///
/// Edits ride `@codemirror/collab` under one private client id. collab
/// matches own entries by id and position only and ignores their changes,
/// and composes a frame's peers before mapping the queue, which can differ
/// from mapping entry by entry. So the replica decides what is its own,
/// compares each own echo with the queued form itself, and hands collab one
/// entry at a time: a queued update's form is then a function of the log
/// alone, the same on the page that sent it and on a page that restored it.

import { ChangeSet, EditorState, StateEffect, Text } from "@codemirror/state";
import { collab, getSyncedVersion, receiveUpdates as collabReceive, sendableUpdates } from "@codemirror/collab";
import { keptLines, lineChange, lineCount } from "./lines";
import { merge3 } from "./merge3";
import { sha256Hex } from "./sha256";
import {
  isSeq,
  isUpdatesFrame,
  isVersion,
  isWireChanges,
  MAX_SEQ,
  readNamedReset,
  type AskWhyCopy,
  type AttachQuery,
  type HeldCopy,
  type Landed,
  type PushFailedFrame,
  type PushFrame,
  type PushOkFrame,
  type PushStaleFrame,
  type ReplicaCopy,
  type SnapshotFrame,
  type UpdateJson,
  type UpdatesFrame,
} from "./wire";

export { MAX_SEQ };

/// What `GET /api/fs` and the tab tell a page about a document it opens.
export interface ReplicaLoad {
  workspaceWindow: boolean;
  draft: boolean;
  /// An editable text kind that is not a drawing.
  editableText: boolean;
  content: string;
  authorityEpoch: string | null;
  authorityVersion: number | null;
  mtimeNs: string | null;
  maxEditableBytes: number;
}

export type AskWhy = AskWhyCopy;
export type StopReason = "older-server" | "crlf" | "moved" | "version-overflow";

/// The account of one client id the replica numbers or once numbered under.
export interface Held {
  /// The highest number given out under this id.
  readonly minted: number;
  /// The highest number a push under this id carried.
  readonly sentUpTo: number;
  /// The highest number confirmed landed, counted in `landedEpoch`.
  readonly landedUpTo: number;
  readonly landedEpoch: string | null;
  /// Brought by a restored copy, or an id whose lock the page lost: it
  /// resends only its own queued numbers and numbers nothing new.
  readonly inherited: boolean;
}

export interface Question {
  readonly why: AskWhy;
  /// S when the question was asked, or null where the replica knows no text
  /// the server still holds (no synced text, or a `lost` answer). It words
  /// the question; no choice reads it.
  readonly base: Text | null;
  readonly theirs: { readonly epoch: string; readonly version: number; readonly text: Text };
  /// Whether some local edit may or may not have landed.
  readonly unknownOutcome: boolean;
}

export interface Replica {
  /// Holds T: a collab state at `base.version` (0 before any attach) while
  /// `synced` is non-null, a plain one otherwise.
  readonly state: EditorState;
  /// The allocator: the only id new edits are numbered under.
  readonly clientId: string;
  readonly held: ReadonlyMap<string, Held>;
  readonly nextSeq: number;
  readonly base: { readonly epoch: string; readonly version: number } | null;
  /// S, the text the server held at `base` (or the loaded text before any
  /// lineage is named).
  readonly synced: Text | null;
  /// The load's `mtime_ns`, sent while neither a base nor a question names
  /// the attach.
  readonly token: string | null;
  readonly lineageServer: boolean;
  readonly attachingClient: string | null;
  readonly attachedClient: string | null;
  readonly pendingReset: boolean;
  readonly poisoned: boolean;
  readonly question: Question | null;
  readonly stopped: StopReason | null;
  /// While numbering is halted at the last number: the local change from the numbered text (`state.doc`) to T, which no number covers yet. Null otherwise.
  readonly heldInput: ChangeSet | null;
  /// The highest number dropped unconfirmed under each id: by an ask, an adopt or a rebuild over a queue, a combine, a stop, or an oversize run replaced by one built update. No push carries these numbers again, and the id's lineage counts them whether proved or not.
  readonly retired: ReadonlyMap<string, number>;
  /// The bound through which storage proves each id's numbers spent (`markRetirementSpent`). A retirement above its id's bound is unproved, and nothing may be published until storage holds it.
  readonly retiredProved: ReadonlyMap<string, number>;
  /// Ids whose queued run may have reached the server in a form no push can carry again. Until a snapshot answers, nothing is pushed or stepped, and a reset asks unless a receipt or equality settles them.
  readonly distrusted: ReadonlySet<string>;
  /// Proved spent bounds by id, from `markSpent`: storage holds a record that no number under the id through the bound is ever pushed again, so neither is any queued update under it. A bound stays while a queued update under its id is at or under it.
  readonly spent: ReadonlyMap<string, number>;
  /// Grows on every change a recovery copy records.
  readonly revision: number;
  /// The last revision stored. A restored replica starts at -1: the copy it
  /// came from names the lost page's allocator, not this one.
  readonly storedRevision: number;
}

export interface QueuedUpdate {
  readonly client: string;
  readonly seq: number;
  readonly changes: ChangeSet;
  /// Built from two texts (a merge, or Keep mine) rather than typed: it says
  /// only which whole lines differ, so it is never rebased under a peer that
  /// touches those lines.
  readonly built: boolean;
}

/// The queue's leading updates under one id, the only ones a push carries.
export interface Run {
  readonly client: string;
  readonly updates: readonly QueuedUpdate[];
}

export interface Step<O extends string> {
  readonly replica: Replica;
  readonly viewChange: ChangeSet | null;
  readonly outcome: O;
}

export type ReceiveOutcome = "resumed" | "applied" | "ignored" | "resync" | "mismatch" | "refreshed" | "withdrawn" | "stopped" | "asked";
export type ResetOutcome = "ignored" | "resync" | "stopped" | "adopted" | "push" | "merged" | "asked" | "refreshed" | "withdrawn";
export type LocalOutcome = "queued" | "plain" | "withdrawn" | "none" | "held" | "rekey";
export type ErrorOutcome = "detached" | "mismatch";
export type ResolveOutcome = "adopted" | "push" | "ignored";
export type BuiltOutcome = "queued" | "plain" | "withdrawn" | "none" | "no-number";
export type AgainstOutcome = "asked" | "adopted" | "stopped" | "resync" | "ignored";
export type PushOutcome = "sent" | "none" | "too-large-text" | "too-large-frame" | "spent";

/// What a push may carry, in UTF-8 bytes.
export interface PushBounds {
  /// No text the server passes through while applying the batch may be larger than this.
  readonly maxEditableBytes: number;
  /// The whole request a batch fills up to, inclusive.
  readonly target: number;
  /// The whole request one update alone may reach past `target`, inclusive.
  readonly ceiling: number;
  /// The whole request as sent around `push`: the socket frame itself, or the sync body that embeds it.
  wrap(push: PushFrame): string;
}

/// A queued update by its number.
export interface UpdateId {
  readonly client: string;
  readonly seq: number;
}

/// The numbers a repair retires or distrusts, through `upTo`: the store must hold this record before the repair takes effect, so a restored page never sends one of them again.
export interface Spent {
  readonly id: string;
  readonly upTo: number;
}

export type OversizeRepair =
  | { readonly kind: "none" }
  | { readonly kind: "wait" }
  | { readonly kind: "rekey" }
  | { readonly kind: "replace"; readonly spent: Spent; readonly step: Step<"replaced"> }
  | { readonly kind: "distrust"; readonly spent: Spent };

// collab sees two ids only; who an entry belongs to is the replica's call.
const OWN = "own";
const PEER = "peer";

/// The `{client, seq}` of a queued update, and `built` on one built from two
/// texts. With no `map`, it rides every rebase unchanged, and as a shared
/// effect it keeps an update queued even when mapping empties its changes,
/// so its number is still pushed.
const queuedId = StateEffect.define<{ readonly client: string; readonly seq: number; readonly built?: true }>();

const FRESH: Held = { minted: 0, sentUpTo: 0, landedUpTo: 0, landedEpoch: null, inherited: false };
const NO_LANDED: ReadonlyMap<string, number> = new Map();
const NO_RETIRED: ReadonlyMap<string, number> = new Map();
const NO_SPENT: ReadonlyMap<string, number> = new Map();
const NO_IDS: ReadonlySet<string> = new Set();

function textOf(s: string): Text {
  return Text.of(s.split("\n"));
}

function plainState(doc: Text): EditorState {
  return EditorState.create({ doc });
}

function liveState(doc: Text, version: number, queue: readonly QueuedUpdate[]): EditorState {
  let state = EditorState.create({
    doc,
    extensions: collab({
      startVersion: version,
      clientID: OWN,
      sharedEffects: (tr) => tr.effects.filter((e) => e.is(queuedId)),
    }),
  });
  for (const u of queue) {
    const id = u.built ? { client: u.client, seq: u.seq, built: true as const } : { client: u.client, seq: u.seq };
    state = state.update({ changes: u.changes, effects: queuedId.of(id) }).state;
  }
  return state;
}

function queueIn(state: EditorState): QueuedUpdate[] {
  return sendableUpdates(state).map((u) => {
    for (const e of u.effects ?? []) {
      if (e.is(queuedId)) return { client: e.value.client, seq: e.value.seq, changes: u.changes, built: e.value.built === true };
    }
    throw new Error("replica: a queued update carries no id");
  });
}

/// T, the page's text, as a `Text`.
export function replicaDoc(r: Replica): Text {
  return r.heldInput === null ? r.state.doc : r.heldInput.apply(r.state.doc);
}

/// T, the page's text.
export function replicaText(r: Replica): string {
  return replicaDoc(r).toString();
}

/// The queued updates in order, each in its current form over S.
export function queueOf(r: Replica): QueuedUpdate[] {
  return r.synced === null ? [] : queueIn(r.state);
}

export function headRun(r: Replica): Run | null {
  const queue = queueOf(r);
  if (queue.length === 0) return null;
  const client = queue[0].client;
  let end = 1;
  while (end < queue.length && queue[end].client === client) end += 1;
  return { client, updates: queue.slice(0, end) };
}

/// Once the attached id's run has settled, its attachment can push nothing
/// more: the next run needs an attach under its own id.
export function needsReattach(r: Replica): boolean {
  return r.attachedClient !== null && r.attachedClient !== (headRun(r)?.client ?? r.clientId);
}

function utf8Length(s: string): number {
  let n = 0;
  for (let i = 0; i < s.length; i += 1) {
    const u = s.charCodeAt(i);
    if (u < 0x80) n += 1;
    else if (u < 0x800) n += 2;
    else if (u >= 0xd800 && u <= 0xdbff && i + 1 < s.length && (s.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
      n += 4;
      i += 1;
    } else n += 3;
  }
  return n;
}

/// The server budgets a document in UTF-8 bytes; a UTF-16 unit is at least
/// one byte, so a text longer in units than the budget is over it uncounted.
export function isReplicaEligible(l: ReplicaLoad): boolean {
  if (!l.workspaceWindow || l.draft || !l.editableText || l.content.includes("\r")) return false;
  return l.content.length <= l.maxEditableBytes && utf8Length(l.content) <= l.maxEditableBytes;
}

/// A load names a lineage only with its epoch: a version alone counts in
/// no lineage the page could name back.
///
/// A version that is not a safe position starts the replica stopped as `version-overflow`, holding the loaded text: no attach could name it and no later version could follow it.
export function loadReplica(load: ReplicaLoad, clientId: string): Replica {
  const text = textOf(load.content);
  const unsafe = load.authorityVersion !== null && !isVersion(load.authorityVersion);
  const base = !unsafe && load.authorityEpoch !== null && load.authorityVersion !== null
    ? { epoch: load.authorityEpoch, version: load.authorityVersion }
    : null;
  const r: Replica = {
    state: liveState(text, base?.version ?? 0, []),
    clientId,
    held: new Map([[clientId, FRESH]]),
    nextSeq: 1,
    base,
    synced: text,
    token: load.mtimeNs,
    lineageServer: false,
    attachingClient: null,
    attachedClient: null,
    pendingReset: false,
    poisoned: false,
    question: null,
    stopped: null,
    heldInput: null,
    retired: NO_RETIRED,
    retiredProved: NO_RETIRED,
    distrusted: NO_IDS,
    spent: NO_SPENT,
    revision: 0,
    storedRevision: 0,
  };
  return unsafe ? stop(r, "version-overflow") : r;
}

/// Whether `b` differs from `a` in anything its recovery copy (`serializeForRecovery`) or its lineage (`lineageOf`) is made from: T, S and its base, the queue, held input, the held counters, the allocator and its next number, the file time, the question, a pending or poisoned reset, a stop, retirements and distrust. Proof marks (spent bounds, proved retirements, the stored revision) and the attachment are not content. Compared by reference, like `finish`.
export function contentChanged(a: Replica, b: Replica): boolean {
  if (a === b) return false;
  const queueA = a.synced === null ? null : sendableUpdates(a.state);
  const queueB = b.synced === null ? null : sendableUpdates(b.state);
  return a.state.doc !== b.state.doc || queueA !== queueB || a.synced !== b.synced || a.base !== b.base ||
    a.clientId !== b.clientId || a.held !== b.held || a.nextSeq !== b.nextSeq || a.token !== b.token ||
    a.pendingReset !== b.pendingReset || a.poisoned !== b.poisoned || a.question !== b.question ||
    a.heldInput !== b.heldInput || a.stopped !== b.stopped || a.retired !== b.retired || a.distrusted !== b.distrusted;
}

function copyChanged(a: Replica, b: Replica): boolean {
  return contentChanged(a, b) || a.spent !== b.spent || a.retiredProved !== b.retiredProved;
}

// Compared by reference: a spurious bump costs one extra store, a missed one
// loses an edit at a crash.
function finish<O extends string>(old: Replica, next: Replica, viewChange: ChangeSet | null, outcome: O): Step<O> {
  const kept = next === old ? next : keepSpent(next);
  const replica = kept !== old && copyChanged(old, kept) ? { ...kept, revision: old.revision + 1 } : kept;
  return { replica, viewChange: viewChange === null || viewChange.empty ? null : viewChange, outcome };
}

/// Drops each spent bound whose run has left the queue (replaced, settled by a receipt or an echo, or gone at a reset or a question): numbers are never given out again under an id at or below what it minted, so nothing it covered can come back. Done at every step, so no path that empties a run can leave its bound behind.
function keepSpent(r: Replica): Replica {
  if (r.spent.size === 0) return r;
  const queue = queueOf(r);
  let next: Map<string, number> | null = null;
  for (const [id, upTo] of r.spent) {
    if (queue.some((u) => u.client === id && u.seq <= upTo)) continue;
    next ??= new Map(r.spent);
    next.delete(id);
  }
  return next === null ? r : { ...r, spent: next };
}

function withHeld(held: ReadonlyMap<string, Held>, id: string, patch: Partial<Held>): ReadonlyMap<string, Held> {
  const h = held.get(id);
  if (h === undefined) return held;
  const next = new Map(held);
  next.set(id, { ...h, ...patch });
  return next;
}

/// Settles every held id on `epoch`. A watermark counts only in its own
/// epoch, so an id counted in another (or none) starts again from 0 there,
/// while an id already in `epoch` keeps its watermark. `landed` holds the
/// numbers this settle confirms.
function settle(held: ReadonlyMap<string, Held>, epoch: string, landed: ReadonlyMap<string, number>): ReadonlyMap<string, Held> {
  let next: Map<string, Held> | null = null;
  for (const [id, h] of held) {
    const confirmed = landed.get(id);
    const landedUpTo = confirmed ?? (h.landedEpoch === epoch ? h.landedUpTo : 0);
    if (landedUpTo === h.landedUpTo && h.landedEpoch === epoch) continue;
    next ??= new Map(held);
    next.set(id, { ...h, landedUpTo, landedEpoch: epoch });
  }
  return next ?? held;
}

/// Drops the inherited ids with nothing queued once the allocator has an
/// update confirmed in the epoch the replica stands on. A lost page's
/// request can land only at the head, which is then past every version
/// that page knew. Until then a delayed request may still attach under an
/// inherited id, and its entries must read as own (and fail as such), never
/// as a peer's.
function dropInherited(r: Replica): Replica {
  if (r.base === null || r.question !== null) return r;
  const own = r.held.get(r.clientId);
  if (own === undefined || own.landedEpoch !== r.base.epoch || own.landedUpTo <= 0) return r;
  const queued = new Set(queueOf(r).map((u) => u.client));
  let next: Map<string, Held> | null = null;
  for (const [id, h] of r.held) {
    if (!h.inherited || queued.has(id)) continue;
    next ??= new Map(r.held);
    next.delete(id);
  }
  return next === null ? r : { ...r, held: next };
}

/// Records `dropped`, queued updates leaving the queue unconfirmed, as retired: each id's highest number merged into `retired`. An echo or a receipt confirms what it settles, so callers pass only what is left after them.
function retire(r: Replica, dropped: readonly QueuedUpdate[]): Replica {
  let next: Map<string, number> | null = null;
  for (const u of dropped) {
    if (u.seq <= ((next ?? r.retired).get(u.client) ?? 0)) continue;
    next ??= new Map(r.retired);
    next.set(u.client, u.seq);
  }
  return next === null ? r : { ...r, retired: next };
}

/// Stopping keeps T and drops everything that would sync it: the copy
/// becomes text only, nothing is pushed again, and the queue's numbers retire.
function stop(r: Replica, why: StopReason): Replica {
  const stopped: Replica = { ...r, state: plainState(replicaDoc(r)), heldInput: null, base: null, synced: null, question: null, stopped: why };
  return retire(stopped, queueOf(r));
}

/// Entering a question drops the queue: T stays as typed over a plain
/// state, and held watermarks stay for the receipts to come. The caller
/// retires the numbers it drops.
function ask(r: Replica, why: AskWhy, base: Text | null, theirs: Question["theirs"], unknownOutcome: boolean): Replica {
  return {
    ...r, state: plainState(replicaDoc(r)), heldInput: null, base: null, synced: null,
    question: { why, base, theirs, unknownOutcome },
  };
}

function adopt(r: Replica, text: Text, epoch: string, version: number, landed: ReadonlyMap<string, number>): Replica {
  return dropInherited({
    ...r,
    state: liveState(text, version, []),
    heldInput: null,
    base: { epoch, version },
    synced: text,
    question: null,
    held: settle(r.held, epoch, landed),
  });
}

function rebuild(r: Replica, text: Text, epoch: string, version: number, queue: readonly QueuedUpdate[],
  landed: ReadonlyMap<string, number>): Replica {
  return dropInherited({
    ...r,
    state: liveState(text, version, queue),
    base: { epoch, version },
    synced: text,
    question: null,
    held: settle(r.held, epoch, landed),
  });
}

/// The next number under the allocator. Every caller first takes another way at `MAX_SEQ`, so reaching it here is a bug in the replica, never an input to handle.
function mint(r: Replica): number {
  if (r.nextSeq >= MAX_SEQ) throw new RangeError("replica: the allocator has no number left to mint");
  return r.nextSeq;
}

/// Rebuilds at `text` with one fresh update to `target` under the allocator,
/// built from the two texts; every number queued before stays retired.
function rebuildOver(r: Replica, text: Text, epoch: string, version: number, target: string,
  landed: ReadonlyMap<string, number>): Replica {
  const seq = mint(r);
  const update = { client: r.clientId, seq, changes: lineChange(text.toString(), target), built: true };
  return rebuild({ ...r, heldInput: null, nextSeq: seq + 1, held: withHeld(r.held, r.clientId, { minted: seq }) },
    text, epoch, version, [update], landed);
}

/// A question ends by itself once T equals theirs: nothing is left to ask.
function withdrawIfEqual(r: Replica): Replica | null {
  const q = r.question;
  if (q === null || !replicaDoc(r).eq(q.theirs.text)) return null;
  return adopt(r, q.theirs.text, q.theirs.epoch, q.theirs.version, NO_LANDED);
}

/// Whether the allocator has an update in the queue. A fresh allocator can take over only once it has none, so no run is left without its owner.
function allocatorQueued(r: Replica): boolean {
  return queueOf(r).some((u) => u.client === r.clientId);
}

/// Numbering moves to `freshId` from 1; the old id stays held as an own id (never inherited), for the receipts and late echoes that still name it. No attachment stands under the new id yet.
function withAllocator(r: Replica, freshId: string): Replica {
  const held = new Map(r.held);
  held.set(freshId, FRESH);
  return { ...r, clientId: freshId, held, nextSeq: 1, attachingClient: null, attachedClient: null };
}

/// The attach query. The identity is theirs while asking, else the base
/// with the hash of S (so the server can tell a forked history at that
/// version), else the load's file time. `snapshot: 1` rides on top of the
/// identity: the server still classifies the attach by it.
export function beginAttach(r: Replica): Step<"attaching"> & { query: AttachQuery } {
  const client = headRun(r)?.client ?? r.clientId;
  const query: AttachQuery = { client };
  if (r.question !== null) {
    const { epoch, version, text } = r.question.theirs;
    query.epoch = epoch;
    query.version = version;
    query.base_sha256 = sha256Hex(text.toString());
  } else if (r.base !== null && r.synced !== null) {
    query.epoch = r.base.epoch;
    query.version = r.base.version;
    query.base_sha256 = sha256Hex(r.synced.toString());
  } else if (r.token !== null) {
    query.mtime_ns = r.token;
  }
  if (r.pendingReset || r.distrusted.size > 0) query.snapshot = 1;
  return { ...finish(r, { ...r, attachingClient: client, attachedClient: null }, null, "attaching"), query };
}

/// Without the `lineage` cap the server would drop `seq`, so nothing may be
/// pushed to it.
export function noteHello(r: Replica, caps: readonly string[] | undefined): Step<"lineage" | "stopped" | "ignored"> {
  if (r.stopped !== null) return finish(r, r, null, "ignored");
  if (caps?.includes("lineage")) return finish(r, { ...r, lineageServer: true }, null, "lineage");
  return finish(r, stop(r, "older-server"), null, "stopped");
}

export function noteSyncRoute404(r: Replica): Step<"stopped" | "ignored"> {
  return stopReplica(r, "older-server");
}

/// Ends live editing for this load: T stays, as text, and nothing is pushed or stepped again. The first stop's reason is kept.
export function stopReplica(r: Replica, why: StopReason): Step<"stopped" | "ignored"> {
  if (r.stopped !== null) return finish(r, r, null, "ignored");
  return finish(r, stop(r, why), null, "stopped");
}

/// Hands numbering to a fresh allocator, from 1, once the current one has nothing queued: the way on past `MAX_SEQ`.
///
/// `lost` names ids whose lock the page no longer holds. Each held one becomes inherited, every number it gave out counted as sent, so it resends only its queued run and numbers nothing new; the queue, T and every other bound stay. A lost allocator moves to `freshId` even with its run queued, which stays queued ahead of anything the fresh one numbers. An allocator that is not lost still moves only once nothing of it is queued.
export function rekey(r: Replica, freshId: string, lost: readonly string[] = []): Step<"rekeyed" | "ignored"> {
  if (r.held.has(freshId) || (!lost.includes(r.clientId) && allocatorQueued(r))) return finish(r, r, null, "ignored");
  let held = r.held;
  for (const id of lost) {
    const h = held.get(id);
    if (h !== undefined) held = withHeld(held, id, { inherited: true, sentUpTo: h.minted });
  }
  return finish(r, withAllocator({ ...r, held }, freshId), null, "rekeyed");
}

/// Every error closes the socket. `bad-seq` and `behind-receipt` also mean
/// the page's own account is wrong, so the next attach forces a snapshot.
export function noteError(r: Replica, reason: string): Step<ErrorOutcome> & { reason: string } {
  const detached: Replica = { ...r, attachingClient: null, attachedClient: null, lineageServer: false };
  if (reason === "bad-seq" || reason === "behind-receipt") {
    return { ...finish(r, { ...detached, pendingReset: true, poisoned: true }, null, "mismatch"), reason };
  }
  return { ...finish(r, detached, null, "detached"), reason };
}

export function noteDetached(r: Replica): Step<"detached"> {
  return finish(r, { ...r, attachingClient: null, attachedClient: null, lineageServer: false }, null, "detached");
}

/// Asks the next attach for a snapshot. Unlike a mismatch this poisons nothing: the page's own account still stands, only the positions the server keeps answering at cannot be followed, so the reset judges the queue as it would any other.
export function requestSnapshot(r: Replica): Step<"requested" | "ignored"> {
  if (r.stopped !== null || r.pendingReset) return finish(r, r, null, "ignored");
  return finish(r, { ...r, pendingReset: true }, null, "requested");
}

/// A live replica numbers the edit under the allocator. Asking, stopped or
/// holding only its text, it takes the edit unnumbered; asking, the edit
/// may end the question.
///
/// At `MAX_SEQ` no number is left. With nothing of the allocator's queued the outcome is `rekey` and nothing changes: a fresh allocator takes the same edit. Otherwise the edit is held unnumbered behind the queue, and so is every later one until `numberHeldInput`, so input keeps its order.
export function applyLocalTransaction(r: Replica, changes: ChangeSet): Step<LocalOutcome> {
  if (changes.empty) return finish(r, r, null, "none");
  if (r.synced !== null) {
    if (r.heldInput !== null) return finish(r, { ...r, heldInput: r.heldInput.compose(changes) }, null, "held");
    if (r.nextSeq >= MAX_SEQ) {
      if (!allocatorQueued(r)) return finish(r, r, null, "rekey");
      return finish(r, { ...r, heldInput: changes }, null, "held");
    }
    const seq = mint(r);
    const state = r.state.update({ changes, effects: queuedId.of({ client: r.clientId, seq }) }).state;
    return finish(r, { ...r, state, nextSeq: seq + 1, held: withHeld(r.held, r.clientId, { minted: seq }) }, null, "queued");
  }
  const plain: Replica = { ...r, state: r.state.update({ changes }).state };
  const withdrawn = withdrawIfEqual(plain);
  return withdrawn === null ? finish(r, plain, null, "plain") : finish(r, withdrawn, null, "withdrawn");
}

/// Queues the held input as one update under the allocator once it has a number to give, after a rekey.
export function numberHeldInput(r: Replica): Step<"queued" | "none"> {
  if (r.heldInput === null || r.synced === null || r.nextSeq >= MAX_SEQ) return finish(r, r, null, "none");
  const seq = mint(r);
  const state = r.state.update({ changes: r.heldInput, effects: queuedId.of({ client: r.clientId, seq }) }).state;
  const next: Replica = { ...r, state, heldInput: null, nextSeq: seq + 1, held: withHeld(r.held, r.clientId, { minted: seq }) };
  return finish(r, next, null, "queued");
}

/// Holds a local change unnumbered where no allocator can number it: at the last number with no fresh id to move to. T advances with it, and it joins any input already held, so input keeps its order until `numberHeldInput` queues it. A replica that is not live takes the change as `applyLocalTransaction` does.
export function holdInput(r: Replica, changes: ChangeSet): Step<LocalOutcome> {
  if (changes.empty || r.synced === null) return applyLocalTransaction(r, changes);
  const heldInput = r.heldInput === null ? changes : r.heldInput.compose(changes);
  return finish(r, { ...r, heldInput }, null, "held");
}

/// Replaces T with `target` (LF only, as the caller normalizes it) as one update under the allocator built from the two texts, as a restore does: built, it says only which whole lines differ, so no peer's edit is rebased into the lines it replaces. Held input is taken into it, since the update ends at `target` from the numbered text. As with a local edit, the caller has made or makes the change in its views, so `viewChange` is null.
///
/// Asking, stopped or holding only its text, the replica takes `target` as plain text, and asking, the question ends if `target` equals theirs. At `MAX_SEQ` with nothing of the allocator's queued, numbering moves to `freshId` from 1; with a run queued, or no usable `freshId`, the outcome is `no-number` and nothing changes.
export function applyBuiltText(r: Replica, target: string, freshId?: string): Step<BuiltOutcome> {
  if (target === replicaText(r)) return finish(r, r, null, "none");
  if (r.synced === null) {
    const plain: Replica = { ...r, state: plainState(textOf(target)) };
    const withdrawn = withdrawIfEqual(plain);
    return withdrawn === null ? finish(r, plain, null, "plain") : finish(r, withdrawn, null, "withdrawn");
  }
  let from = r;
  if (r.nextSeq >= MAX_SEQ) {
    if (allocatorQueued(r) || freshId === undefined || r.held.has(freshId)) return finish(r, r, null, "no-number");
    from = withAllocator(r, freshId);
  }
  const seq = mint(from);
  const changes = lineChange(from.state.doc.toString(), target);
  const state = from.state.update({ changes, effects: queuedId.of({ client: from.clientId, seq, built: true }) }).state;
  const next: Replica = { ...from, state, heldInput: null, nextSeq: seq + 1, held: withHeld(from.held, from.clientId, { minted: seq }) };
  return finish(r, next, null, "queued");
}

/// Whether nothing may be published: an open question, a pending or poisoned reset, a distrusted id or a stop each wait on the person or on a snapshot first.
export function blocksPublication(r: Replica): boolean {
  return r.question !== null || r.pendingReset || r.poisoned || r.distrusted.size > 0 || r.stopped !== null;
}

/// The head run's longest prefix that fits `bounds`, and only on an attachment made under its id: a push under any other attachment is refused as `bad-seq`. Mapped-empty updates go too, so their numbers land and the receipt passes them. An update that cannot go, because the text it leaves is over the budget or it alone is over the ceiling, stays queued and unmarked, and the batch stops before it; with nothing before it the outcome names it.
///
/// A run with any update at or under its id's spent bound sends nothing, whatever the bounds, and the outcome `spent` names the first such update: storage holds that its number never goes out again, so only `planOversizeRepair` can move the run on.
export function buildPushBatch(r: Replica, bounds: PushBounds):
  Step<PushOutcome> & { batch: PushFrame | null; blocking: UpdateId | null } {
  const run = headRun(r);
  if (blocksPublication(r) || r.synced === null || r.base === null || !r.lineageServer || run === null ||
    r.attachedClient !== run.client) {
    return { ...finish(r, r, null, "none"), batch: null, blocking: null };
  }
  const refuse = (outcome: "too-large-text" | "too-large-frame" | "spent", u: QueuedUpdate) =>
    ({ ...finish(r, r, null, outcome), batch: null, blocking: { client: u.client, seq: u.seq } });
  const spentUpTo = r.spent.get(run.client) ?? 0;
  const spent = run.updates.find((u) => u.seq <= spentUpTo);
  if (spent !== undefined) return refuse("spent", spent);
  const updates: PushFrame["updates"] = [];
  const frame: PushFrame = { type: "push", version: r.base.version, epoch: r.base.epoch, updates: [] };
  // The request is its envelope around the array, every update and a comma between two, each as escaped UTF-8 JSON.
  let cost = utf8Length(bounds.wrap(frame));
  let text = r.synced;
  let bytes = textBytes(text);
  for (const u of run.updates) {
    bytes += changeBytes(u.changes, text);
    if (bytes > bounds.maxEditableBytes) {
      if (updates.length === 0) return refuse("too-large-text", u);
      break;
    }
    const wire = { clientID: u.client, changes: u.changes.toJSON(), seq: u.seq };
    const next = cost + utf8Length(JSON.stringify(wire)) + (updates.length > 0 ? 1 : 0);
    if (next > bounds.target && (updates.length > 0 || next > bounds.ceiling)) {
      if (updates.length === 0) return refuse("too-large-frame", u);
      break;
    }
    updates.push(wire);
    cost = next;
    text = u.changes.apply(text);
  }
  // A shorter retry never lowers the bound: every number below it may already have gone out.
  const last = updates[updates.length - 1].seq;
  const sent = r.held.get(run.client)?.sentUpTo ?? 0;
  const held = last > sent ? withHeld(r.held, run.client, { sentUpTo: last }) : r.held;
  return { ...finish(r, { ...r, held }, null, "sent"), batch: { ...frame, updates }, blocking: null };
}

const textBytesOf = new WeakMap<Text, number>();

/// A text's size in UTF-8 bytes, kept per text: every push measures S again.
function textBytes(t: Text): number {
  let n = textBytesOf.get(t);
  if (n === undefined) {
    n = rangeBytes(t, 0, t.length);
    textBytesOf.set(t, n);
  }
  return n;
}

function rangeBytes(t: Text, from: number, to: number): number {
  let n = 0;
  for (const it = t.iterRange(from, to); !it.next().done;) n += utf8Length(it.value);
  return n;
}

/// The UTF-8 bytes `changes` adds to `doc`: each insert less the span it replaces. Measured per change, so a push never measures a whole text past S.
function changeBytes(changes: ChangeSet, doc: Text): number {
  let n = 0;
  changes.iterChanges((fromA, toA, _fromB, _toB, inserted) => {
    n += rangeBytes(inserted, 0, inserted.length) - rangeBytes(doc, fromA, toA);
  });
  return n;
}

function parseChanges(json: unknown): ChangeSet | null {
  try {
    return ChangeSet.fromJSON(json);
  } catch {
    return null;
  }
}

/// A peer's change with each inserted line split at its LFs. The wire
/// carries an insert as a list of lines, and a peer can send one line that
/// holds an LF: kept whole, it builds a text whose lines differ from the
/// ones its string spells, and two equal texts then compare unequal. An own
/// entry is never split, since it must equal the queued form exactly.
function parsePeerChanges(json: unknown): ChangeSet | null {
  return parseChanges(Array.isArray(json) ? json.map(splitInsertedLines) : json);
}

function splitInsertedLines(section: unknown): unknown {
  if (!Array.isArray(section)) return section;
  const [deleted, ...lines] = section;
  return [deleted, ...lines.flatMap((line) => (typeof line === "string" ? line.split("\n") : [line]))];
}

function insertsCR(json: unknown): boolean {
  const cs = parseChanges(json);
  if (cs === null) return false;
  let found = false;
  cs.iterChanges((_fromA, _toA, _fromB, _toB, inserted) => {
    if (!found && inserted.toString().includes("\r")) found = true;
  });
  return found;
}

interface Target {
  readonly epoch: string;
  readonly version: number;
}

function targetOf(r: Replica): Target | null {
  if (r.question !== null) return { epoch: r.question.theirs.epoch, version: r.question.theirs.version };
  return r.base;
}

/// The answer to `beginAttach`: exactly the attach's version, `updates: []` when current. Only a snapshot settles a requested reset or a distrusted run, so a resume is ignored while either is pending.
export function applyResume(r: Replica, frame: UpdatesFrame): Step<ReceiveOutcome> {
  if (r.stopped !== null || r.pendingReset || r.distrusted.size > 0) return finish(r, r, null, "ignored");
  const target = targetOf(r);
  if (target === null) return finish(r, r, null, "resync");
  if (r.attachingClient === null) return finish(r, r, null, "ignored");
  if (!isUpdatesFrame(frame)) return finish(r, r, null, "resync");
  if (!isVersion(frame.version)) return overflow(r);
  if (frame.epoch !== target.epoch || frame.version !== target.version) return finish(r, r, null, "resync");
  return step(r, frame.updates, target, true);
}

/// A live frame. One version names one log position in one lineage, so the
/// entries at or below the target are already taken and are skipped.
export function receiveUpdates(r: Replica, frame: UpdatesFrame): Step<ReceiveOutcome> {
  if (r.stopped !== null || r.pendingReset || r.distrusted.size > 0) return finish(r, r, null, "ignored");
  const target = targetOf(r);
  if (target === null) return finish(r, r, null, "resync");
  if (r.attachedClient === null) return finish(r, r, null, "ignored");
  if (!isUpdatesFrame(frame)) return finish(r, r, null, "resync");
  if (!isVersion(frame.version)) return overflow(r);
  if (frame.epoch !== target.epoch || frame.version > target.version) return finish(r, r, null, "resync");
  // Every entry is checked in the wire's shape, the taken ones too: a frame whose changes no writer made is not the server's log, and skipped whole it would read as handled.
  if (!frame.updates.every((e) => isWireChanges(e.changes))) return mismatch(r);
  const taken = target.version - frame.version;
  if (frame.updates.length <= taken) return finish(r, r, null, "ignored");
  return step(r, frame.updates.slice(taken), target, false);
}

/// A position past the safe integers is one the page cannot name or count from, so it ends live editing for this load with T kept.
function overflow(r: Replica): Step<"stopped"> {
  return finish(r, stop(r, "version-overflow"), null, "stopped");
}

/// What the replica does with a frame that cannot be its server's log: nothing of the frame lands. Live, the history is poisoned and the next attach forces a snapshot. Asking, whether an edit landed becomes unknown and the next attach forces a snapshot.
function mismatch(r: Replica): Step<"mismatch"> {
  const q = r.question;
  if (q !== null) return finish(r, { ...r, question: { ...q, unknownOutcome: true }, pendingReset: true }, null, "mismatch");
  return finish(r, { ...r, pendingReset: true, poisoned: true }, null, "mismatch");
}

/// Steps `entries` from the target one at a time on locals and commits only
/// when every one passes; a failure changes nothing but the flags it names.
function step(r: Replica, entries: readonly UpdateJson[], target: Target, resume: boolean): Step<ReceiveOutcome> {
  // Every entry's changes are checked in the wire's shape before any is stepped: `ChangeSet.fromJSON` builds a change from a fractional length, and one that also fits the text would land.
  if (!entries.every((e) => isWireChanges(e.changes))) return mismatch(r);
  // The version the frame ends at must still be a safe position; checked before the sum, which past it would lose precision.
  if (entries.length > Number.MAX_SAFE_INTEGER - target.version) return overflow(r);
  // A carriage return from any writer stops the replica before anything of
  // the frame lands. Own entries must equal the queued form, which holds none.
  if (entries.some((e) => !r.held.has(e.clientID) && insertsCR(e.changes))) {
    return finish(r, stop(r, "crlf"), null, "stopped");
  }
  // An accepted resume answers the attach once; a later answer finds none.
  const answered: Replica = resume ? { ...r, attachedClient: r.attachingClient, attachingClient: null } : r;
  if (entries.length === 0) return finish(r, answered, null, "resumed");
  const version = target.version + entries.length;

  const q = r.question;
  if (q !== null) {
    // Asking, the queue is empty: an own entry is one the page cannot place,
    // so whether an edit landed is unknown.
    let text = q.theirs.text;
    for (const e of entries) {
      const cs = r.held.has(e.clientID) ? null : parsePeerChanges(e.changes);
      if (cs === null || cs.length !== text.length) return mismatch(r);
      text = cs.apply(text);
    }
    const asking: Replica = { ...answered, question: { ...q, theirs: { epoch: target.epoch, version, text } } };
    const withdrawn = withdrawIfEqual(asking);
    if (withdrawn !== null) return finish(r, withdrawn, null, "withdrawn");
    return finish(r, asking, null, resume ? "resumed" : "refreshed");
  }

  let synced = r.synced!;
  let state = r.state;
  let input = r.heldInput;
  let view = ChangeSet.empty(replicaDoc(r).length);
  const landed = new Map<string, number>();
  for (let i = 0; i < entries.length; i += 1) {
    const e = entries[i];
    const held = r.held.get(e.clientID);
    if (held !== undefined) {
      const queue = queueIn(state);
      if (queue.length === 0) return mismatch(r);
      const head = queue[0];
      if (head.client !== e.clientID || head.seq !== e.seq || head.seq > held.sentUpTo) return mismatch(r);
      if (JSON.stringify(e.changes) !== JSON.stringify(head.changes.toJSON())) return mismatch(r);
      synced = head.changes.apply(synced);
      state = collabReceive(state, [{ clientID: OWN, changes: head.changes }]).state;
      landed.set(head.client, head.seq);
      continue;
    }
    const cs = parsePeerChanges(e.changes);
    if (cs === null || cs.length !== synced.length) return mismatch(r);
    if (touchesBuilt(queueIn(state), cs)) {
      return combine(r, answered, state, input, synced, view, landed, entries.slice(i), { epoch: target.epoch, version }, resume);
    }
    const tr = collabReceive(state, [{ clientID: PEER, changes: cs }]);
    // Held input stays ahead of the numbered text as a view's lag stays ahead of the view: the peer reaches T mapped over it, and it moves on past the peer.
    view = view.compose(input === null ? tr.changes : tr.changes.map(input));
    if (input !== null) input = input.map(tr.changes, true);
    synced = cs.apply(synced);
    state = tr.state;
  }
  const held = landed.size === 0 ? r.held : settle(r.held, target.epoch, landed);
  const next = dropInherited({ ...answered, state, heldInput: input, synced, base: { epoch: target.epoch, version }, held });
  return finish(r, next, view, resume ? "resumed" : "applied");
}

/// Whether `peer`, a change to the text the queue starts from, touches an
/// update built from two texts: it changes a range that overlaps or abuts a
/// range the built update replaces. A change strictly inside lines the built
/// update keeps commutes with it, each to its own lines, so collab's mapping
/// loses and doubles nothing. One at a replaced line, or at either end of a
/// run, could belong on either side. A built update behind another queued
/// update is not in the peer's coordinates, so any peer touches it.
function touchesBuilt(queue: readonly QueuedUpdate[], peer: ChangeSet): boolean {
  return queue.some((u, i) => {
    if (!u.built) return false;
    if (i > 0) return true;
    let touches = false;
    u.changes.iterChangedRanges((builtFrom, builtTo) => {
      peer.iterChangedRanges((peerFrom, peerTo) => {
        if (peerFrom <= builtTo && builtFrom <= peerTo) touches = true;
      });
    });
    return touches;
  });
}

/// A peer entry touches a built update's lines: mapping one under the other could double a line or move the peer's edit onto another, so stepping stops there. `state`, `input`, `synced`, `view` and `landed` are the frame's entries before it, stepped as any frame's; the rest must still fit the server's text, or nothing of the frame commits. The server's text at the end of the frame is theirs. When it equals T, before those entries or after them, nothing is left to ask and the replica adopts it. Otherwise the entries before the touch commit, as they would in a frame of their own, and the person chooses between T and theirs over S at the touch, which T descends from by the queue and any held input. A push lands only at the head, so a head this page numbered has not landed; the lost page may have sent a head numbered under an inherited id, so that outcome is unknown.
function combine(r: Replica, answered: Replica, state: EditorState, input: ChangeSet | null, synced: Text,
  view: ChangeSet, landed: ReadonlyMap<string, number>, rest: readonly UpdateJson[], at: Target,
  resume: boolean): Step<ReceiveOutcome> {
  let text = synced;
  for (const e of rest) {
    const cs = r.held.has(e.clientID) ? null : parsePeerChanges(e.changes);
    if (cs === null || cs.length !== text.length) return mismatch(r);
    text = cs.apply(text);
  }
  const outcome = resume ? "resumed" : "applied";
  // The echoes before the touch confirmed their numbers; what is still queued retires with the queue.
  const left = queueIn(state);
  if (replicaDoc(r).eq(text)) return finish(r, adopt(retire(answered, left), text, at.epoch, at.version, landed), null, outcome);
  const local = input === null ? state.doc : input.apply(state.doc);
  if (local.eq(text)) return finish(r, adopt(retire(answered, left), text, at.epoch, at.version, landed), view, outcome);
  const head = left[0];
  const h = r.held.get(head.client);
  const unknownOutcome = r.pendingReset || r.poisoned || (h !== undefined && h.inherited && head.seq <= h.sentUpTo);
  const held = landed.size === 0 ? r.held : settle(r.held, at.epoch, landed);
  const theirs = { epoch: at.epoch, version: at.version, text };
  const asking = retire({ ...answered, state, heldInput: input, held }, left);
  return finish(r, ask(asking, "combine", synced, theirs, unknownOutcome), view, "asked");
}

/// A receipt for `c`, read in the snapshot's epoch: the prior watermark, or
/// the number of one of `c`'s queued updates that a push carried, and for
/// an inherited id never above what it numbered. Anything else is unknown.
function readReceipt(r: Replica, c: string, epoch: string, landed: Landed): number | null {
  if (landed === "unknown") return null;
  const h = r.held.get(c);
  if (h === undefined || (h.inherited && landed > h.minted)) return null;
  if (landed === (h.landedEpoch === epoch ? h.landedUpTo : 0)) return landed;
  return landed <= h.sentUpTo && queueOf(r).some((u) => u.client === c && u.seq === landed) ? landed : null;
}

/// The answer to an attach by `c = attachingClient`, tried in order:
///
///  0. stopped: ignored, nothing changes.
///  -. malformed: resync, a requested reset stays requested.
///  -. a version that is not a safe position: stop as `version-overflow`.
///  -. no attach pending: resync while attached (a snapshot sent mid-session answers nothing), else ignored.
///     Every later rule attaches `c`, consumes the attach and clears `pendingReset` and `poisoned`, carrying them into `unknownOutcome` where it asks, and clears every distrusted id.
///  1. N holds a carriage return: stop.
///  2. asking: theirs becomes N (and `lost` clears the base, which names a text the rewound server no longer holds); the question may withdraw.
///  3. no synced text: adopt N if T equals it, else ask with no base.
///  4. `lost`: adopt N if T equals it, else ask with no base.
///  5. `gap` on the synced base with a positive receipt, not poisoned: `c`'s updates through it come off the queue into S. Continue.
///  6. T equals N, or the queue is empty with no input held: adopt N.
///  7. poisoned, some queued update's outcome unknown, or an update queued under a distrusted id: ask.
///  8. N equals S: rebuild at N with the queue and any held input; it pushes.
///  9. `lineage`: ask.
/// 10. the reset keeps fewer than half of S's lines: ask.
/// 11. merging S, T and N conflicts: ask.
/// 12. the clean merge R: adopt N if R equals it and no input is held; ask with input held or no number left to mint; else rebuild at N with one update to R.
///
/// Held input has no number, so only rows that keep T's numbered text in place (8) or end at T (6) can keep or settle it; every other row asks.
///
/// A row that leaves the queue (an adopt, an ask, a merge's rebuild, a stop) retires what is still queued once a receipt has taken off its prefix.
export function applyReset(r: Replica, frame: SnapshotFrame): Step<ResetOutcome> {
  if (r.stopped !== null) return finish(r, r, null, "ignored");
  const snap = readNamedReset(frame);
  if (snap === null) return finish(r, r, null, "resync");
  if (!isVersion(snap.version)) return overflow(r);
  const c = r.attachingClient;
  if (c === null) return finish(r, r, null, r.attachedClient !== null ? "resync" : "ignored");
  const carried = r.pendingReset || r.poisoned;
  const at: Replica = {
    ...r, attachedClient: c, attachingClient: null, pendingReset: false, poisoned: false, distrusted: NO_IDS,
  };

  if (snap.doc.includes("\r")) return finish(r, stop(at, "crlf"), null, "stopped");

  const T = replicaText(r);
  const N = textOf(snap.doc);
  const { epoch, version } = snap;
  const theirs = { epoch, version, text: N };
  const receipt = readReceipt(r, c, epoch, snap.landed);
  const landed: ReadonlyMap<string, number> = receipt === null ? NO_LANDED : new Map([[c, receipt]]);
  // What is queued when a row leaves the queue retires: the closures read `queue` as it stands at that row, after a receipt has taken off the prefix it confirms. An adopt also settles `c` as landed through the receipt, so those numbers are confirmed even where no prefix came off.
  let queue = queueOf(r);
  const adopted = (from: Replica): Step<ResetOutcome> => {
    const dropped = receipt === null ? queue : queue.filter((u) => u.client !== c || u.seq > receipt);
    return finish(r, adopt(retire(from, dropped), N, epoch, version, landed), lineChange(T, snap.doc), "adopted");
  };
  const asked = (from: Replica, why: AskWhy, base: Text | null, unknownOutcome: boolean): Step<ResetOutcome> =>
    finish(r, ask(retire(from, queue), why, base, theirs, unknownOutcome), null, "asked");

  const q = r.question;
  if (q !== null) {
    const lost = snap.reset === "lost";
    const inherited = [...r.held.values()].some((h) => h.inherited);
    const unknownOutcome = q.unknownOutcome || lost || carried || receipt === null || inherited;
    const asking: Replica = { ...at, question: { why: q.why, base: lost ? null : q.base, theirs, unknownOutcome } };
    const withdrawn = withdrawIfEqual(asking);
    return withdrawn === null ? finish(r, asking, null, "refreshed") : finish(r, withdrawn, null, "withdrawn");
  }

  if (r.synced === null) return T === snap.doc ? adopted(at) : asked(at, "no-base", null, true);
  if (snap.reset === "lost") return T === snap.doc ? adopted(at) : asked(at, "lost", null, true);

  // `gap` on the base the attach named is the only reset whose receipt
  // names a position in the page's own history.
  const onBase = snap.reset === "gap" && r.base !== null && r.base.epoch === epoch;
  let S = r.synced;
  let cur = at;
  if (!r.poisoned && onBase && receipt !== null && receipt > 0) {
    let off = 0;
    while (off < queue.length && queue[off].client === c && queue[off].seq <= receipt) {
      S = queue[off].changes.apply(S);
      off += 1;
    }
    queue = queue.slice(off);
    cur = { ...at, held: withHeld(at.held, c, { landedUpTo: receipt, landedEpoch: epoch }) };
  }

  if (T === snap.doc || (queue.length === 0 && r.heldInput === null)) return adopted(cur);

  // Known: never sent; `c`'s under a valid receipt on the synced base; or
  // `c`'s under a valid 0 of `first` or `lineage`, where nothing of `c` is
  // in the log. A positive receipt there names no position to rebuild from.
  const known = (u: QueuedUpdate): boolean => {
    const h = cur.held.get(u.client);
    if (h !== undefined && u.seq > h.sentUpTo) return true;
    if (u.client !== c || receipt === null) return false;
    return onBase || ((snap.reset === "first" || snap.reset === "lineage") && receipt === 0);
  };
  if (r.poisoned || !queue.every(known) || queue.some((u) => r.distrusted.has(u.client))) {
    return asked(cur, "unknown-outcome", S, true);
  }

  const s = S.toString();
  if (snap.doc === s) return finish(r, rebuild(cur, N, epoch, version, queue, landed), null, "push");
  if (snap.reset === "lineage") return asked(cur, "lineage", S, carried);
  if (2 * keptLines(s, snap.doc) < lineCount(s)) return asked(cur, "mostly-replaced", S, carried);
  const merged = merge3(s, T, snap.doc);
  if (merged.conflicts > 0) return asked(cur, "conflict", S, carried);
  if (merged.text === snap.doc && r.heldInput === null) return adopted(cur);
  if (r.heldInput !== null || r.nextSeq >= MAX_SEQ) return asked(cur, "conflict", S, carried);
  return finish(r, rebuildOver(retire(cur, queue), N, epoch, version, merged.text, landed), lineChange(T, merged.text), "merged");
}

/// The answer to a verification attach, the first after a load that wrote `expected` itself, when it is a snapshot of another text: someone else's text came back, and the page cannot tell which is current. It consumes the attach as `applyReset` does and asks with no base, theirs the snapshot's text and pair, keeping T whatever the queue holds: an empty queue or an empty T is no reason to take theirs. The queue's effect stays in T and its numbers retire, as at every question. Whether an edit may already have landed is unknown only for a poisoned history, a question already unsure, or a queued number a push may have carried: a snapshot asked for by `requestSnapshot` alone, as the pump asks for one to judge a resume, says nothing of what landed.
///
/// Outcomes: `asked`; `adopted` when T already equals the snapshot (local edits reached it), which then asks nothing; `stopped` for a carriage return in it or a version that is not a safe position; `resync` for a malformed snapshot, or one that answers no pending attach on an attached replica; `ignored` when stopped, when no attach is pending or attached, or when the snapshot holds `expected` itself, which is `applyReset`'s case and changes nothing here.
export function askAgainst(r: Replica, frame: SnapshotFrame, expected: string): Step<AgainstOutcome> {
  if (r.stopped !== null) return finish(r, r, null, "ignored");
  const snap = readNamedReset(frame);
  if (snap === null) return finish(r, r, null, "resync");
  if (!isVersion(snap.version)) return overflow(r);
  const c = r.attachingClient;
  if (c === null) return finish(r, r, null, r.attachedClient !== null ? "resync" : "ignored");
  if (snap.doc === expected) return finish(r, r, null, "ignored");
  const carried = r.poisoned || r.question?.unknownOutcome === true;
  const at: Replica = {
    ...r, attachedClient: c, attachingClient: null, pendingReset: false, poisoned: false, distrusted: NO_IDS,
  };
  if (snap.doc.includes("\r")) return finish(r, stop(at, "crlf"), null, "stopped");
  const queue = queueOf(r);
  const N = textOf(snap.doc);
  if (replicaText(r) === snap.doc) return finish(r, adopt(retire(at, queue), N, snap.epoch, snap.version, NO_LANDED), null, "adopted");
  // Only a number a push may have carried can have landed.
  const unknownOutcome = carried || queue.some((u) => {
    const h = r.held.get(u.client);
    return h === undefined || h.inherited || u.seq <= h.sentUpTo;
  });
  const theirs = { epoch: snap.epoch, version: snap.version, text: N };
  return finish(r, ask(retire(at, queue), "no-base", null, theirs, unknownOutcome), null, "asked");
}

/// Push replies only pace; one from another lineage than the replica's target (theirs while asking, else the base) means the attachment no longer stands where the replica thinks. A push that a peer's entry overtook and turned into a question is answered `push-stale` in the lineage the question names. A `push-failed` on the target recorded nothing and proves no receipt, so it changes nothing here either: the queue, its sent bound and the attachment stay for the retry.
///
/// A reply at a version that is not a safe position, in any lineage, stops the replica as `version-overflow`.
export function noteServerFrame(r: Replica, frame: PushOkFrame | PushStaleFrame | PushFailedFrame):
  Step<"ignored" | "resync" | "failed" | "stopped"> {
  if (r.stopped !== null) return finish(r, r, null, "ignored");
  if (!isVersion(frame.version)) return overflow(r);
  const target = targetOf(r);
  if (target === null || frame.epoch !== target.epoch) return finish(r, r, null, "resync");
  return finish(r, r, null, frame.type === "push-failed" ? "failed" : "ignored");
}

/// Keep mine puts T over theirs, whatever the question asked. A line merge
/// with conflicts resolved to mine can split one server edit into a part it
/// keeps and a part it overrules, dropping text neither side removed, and
/// can bring back an edit that already landed; T over theirs does neither.
/// Theirs' text comes back as `notChosen`. Use the current text adopts
/// theirs and hands back T. Either choice settles on theirs.
///
/// With no number left, Keep mine numbers its update under `freshId` from 1: asking holds no queue, so the allocator can move. Without a fresh id it does nothing and the question stays.
///
/// `asked` is the question the person answered. An answer to a question that has since been refreshed or replaced is ignored, so a choice is never applied to another side than the one shown.
export function resolveQuestion(r: Replica, choice: "mine" | "theirs", freshId?: string, asked?: Question):
  Step<ResolveOutcome> & { notChosen: string | null } {
  const q = r.question;
  const ignored = { ...finish(r, r, null, "ignored" as const), notChosen: null };
  if (q === null || (asked !== undefined && asked !== q)) return ignored;
  const T = replicaText(r);
  const theirs = q.theirs.text.toString();
  const { epoch, version, text } = q.theirs;
  if (choice === "theirs") {
    return { ...finish(r, adopt(r, text, epoch, version, NO_LANDED), lineChange(T, theirs), "adopted"), notChosen: T };
  }
  if (T === theirs) return { ...finish(r, adopt(r, text, epoch, version, NO_LANDED), null, "adopted"), notChosen: theirs };
  let from = r;
  if (r.nextSeq >= MAX_SEQ) {
    if (freshId === undefined || r.held.has(freshId)) return ignored;
    from = withAllocator(r, freshId);
  }
  return { ...finish(r, rebuildOver(from, text, epoch, version, T, NO_LANDED), null, "push"), notChosen: theirs };
}

const NO_REPAIR: OversizeRepair = { kind: "none" };

/// What to do about the first queued update no push can carry: one whose intermediate text is over the server's budget, or one at or under its id's spent bound whatever its size (a peer's rebase may have brought its text back under). Nothing while T itself is over: only the person can bring it back under.
///
/// An unsent update of the allocator's starts a run that can be replaced: once no earlier update of the allocator's is queued (until then pushes carry those and stop before it), the run's numbers retire and one update built from the text before the run to T takes the next number. A sent or inherited update may already stand on the server in a form the page cannot send again, so its id is distrusted instead, for a snapshot to settle by receipt or equality, or to ask.
///
/// At `MAX_SEQ` the replacement needs a fresh allocator, which `rekey` cannot install while the run is queued: without `freshId` the plan is `rekey`, and with one the step itself moves numbering to it and numbers the built update 1 under it.
export function planOversizeRepair(r: Replica, maxEditableBytes: number, freshId?: string): OversizeRepair {
  const queue = queueOf(r);
  if (r.synced === null || queue.length === 0 || textBytes(replicaDoc(r)) > maxEditableBytes) return NO_REPAIR;
  let before = r.synced;
  let bytes = textBytes(before);
  let first = 0;
  for (; first < queue.length; first += 1) {
    const u = queue[first];
    if (u.seq <= (r.spent.get(u.client) ?? 0)) break;
    bytes += changeBytes(u.changes, before);
    if (bytes > maxEditableBytes) break;
    before = u.changes.apply(before);
  }
  if (first === queue.length) return NO_REPAIR;
  const over = queue[first];
  const h = r.held.get(over.client);
  if (over.client !== r.clientId || h === undefined || h.inherited || over.seq <= h.sentUpTo) {
    if (r.distrusted.has(over.client)) return NO_REPAIR;
    const upTo = queue.reduce((top, u) => (u.client === over.client && u.seq > top ? u.seq : top), 0);
    return { kind: "distrust", spent: { id: over.client, upTo } };
  }
  if (queue.slice(0, first).some((u) => u.client === r.clientId)) return { kind: "wait" };
  // The allocator's updates are the queue's tail: they are appended under it, a restore queues every inherited run before them, and the allocator moves only once none is queued. So the run from `over` on is all the allocator's, and all unsent.
  const spent: Spent = { id: r.clientId, upTo: queue[queue.length - 1].seq };
  const retired = new Map(r.retired);
  retired.set(spent.id, Math.max(r.retired.get(spent.id) ?? 0, spent.upTo));
  // The step goes in only once storage proves `spent`, so its retirement is proved as it is made.
  const retiredProved = new Map(r.retiredProved);
  retiredProved.set(spent.id, Math.max(r.retiredProved.get(spent.id) ?? 0, spent.upTo));
  let from: Replica = { ...r, retired, retiredProved };
  if (r.nextSeq >= MAX_SEQ) {
    if (freshId === undefined || r.held.has(freshId)) return { kind: "rekey" };
    from = withAllocator(from, freshId);
  }
  const seq = mint(from);
  const built: QueuedUpdate = { client: from.clientId, seq, changes: lineChange(before.toString(), replicaText(r)), built: true };
  const next: Replica = {
    ...from,
    state: liveState(r.synced, getSyncedVersion(r.state), [...queue.slice(0, first), built]),
    heldInput: null,
    nextSeq: seq + 1,
    held: withHeld(from.held, from.clientId, { minted: seq }),
  };
  return { kind: "replace", spent, step: finish(r, next, null, "replaced") };
}

/// Marks ids whose queued run may stand on the server in a form no push can carry again. Neither poisoned nor a pending reset: a receipt or equality can still settle the run at the next snapshot without asking.
export function distrust(r: Replica, ids: readonly string[]): Step<"distrusted" | "ignored"> {
  if (r.stopped !== null || ids.every((id) => r.distrusted.has(id))) return finish(r, r, null, "ignored");
  return finish(r, { ...r, distrusted: new Set([...r.distrusted, ...ids]) }, null, "distrusted");
}

/// Records a spent bound once storage proves it (`proveSpent`): from then on `buildPushBatch` carries no update under `spent.id` numbered at or under `spent.upTo`, on either transport, and `planOversizeRepair` plans a repair for that run whatever its size. Ignored when no such update is queued, which leaves nothing to fence, or when a bound at least as high is already recorded.
export function markSpent(r: Replica, spent: Spent): Step<"marked" | "ignored"> {
  const { id, upTo } = spent;
  if (!isVersion(upTo) || upTo <= (r.spent.get(id) ?? 0)) return finish(r, r, null, "ignored");
  if (!queueOf(r).some((u) => u.client === id && u.seq <= upTo)) return finish(r, r, null, "ignored");
  const next = new Map(r.spent);
  next.set(id, upTo);
  return finish(r, { ...r, spent: next }, null, "marked");
}

function byId(a: { readonly id: string }, b: { readonly id: string }): number {
  return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
}

/// Every retirement storage does not yet prove, as the spent record to prove: per id, its highest retired number, sorted by id.
export function unprovedRetirements(r: Replica): Spent[] {
  const out: Spent[] = [];
  for (const [id, upTo] of r.retired) if (upTo > (r.retiredProved.get(id) ?? 0)) out.push({ id, upTo });
  return out.sort(byId);
}

/// Records that storage proves `s.id`'s numbers spent through `s.upTo` (`proveSpent`). Ignored when nothing unproved of that id's retirement is at or below `s.upTo`. The retirement itself stays, so lineage still counts it.
export function markRetirementSpent(r: Replica, s: Spent): Step<"marked" | "ignored"> {
  const proved = r.retiredProved.get(s.id) ?? 0;
  if (!isVersion(s.upTo) || s.upTo <= proved || (r.retired.get(s.id) ?? 0) <= proved) return finish(r, r, null, "ignored");
  const next = new Map(r.retiredProved);
  next.set(s.id, s.upTo);
  return finish(r, { ...r, retiredProved: next }, null, "marked");
}

/// The highest number each id may have put on the wire, for a recovery copy's envelope: per id, the most of its queued numbers, its retirements (proved or not), the allocator's minted numbers, and the number held input will take, which is never past the last one the allocator can give. Ids with no number are left out; sorted by id.
export function lineageOf(r: Replica): { id: string; upTo: number }[] {
  const top = new Map<string, number>();
  const raise = (id: string, n: number): void => {
    if (n > (top.get(id) ?? 0)) top.set(id, n);
  };
  for (const u of queueOf(r)) raise(u.client, u.seq);
  for (const [id, upTo] of r.retired) raise(id, upTo);
  raise(r.clientId, r.held.get(r.clientId)?.minted ?? 0);
  if (r.heldInput !== null) raise(r.clientId, Math.min(r.nextSeq, MAX_SEQ - 1));
  return [...top].map(([id, upTo]) => ({ id, upTo })).sort(byId);
}

/// The ids whose lock the page still needs: the allocator, every id with a queued run or an unproved retirement, and the id an attach stands or is pending under.
export function actingIds(r: Replica): ReadonlySet<string> {
  const ids = new Set<string>([r.clientId]);
  for (const u of queueOf(r)) ids.add(u.client);
  for (const s of unprovedRetirements(r)) ids.add(s.id);
  if (r.attachingClient !== null) ids.add(r.attachingClient);
  if (r.attachedClient !== null) ids.add(r.attachedClient);
  return ids;
}

/// A store finished for revision `rev`. A revision the replica has not
/// reached, or one no newer than the last stored, says nothing.
export function markRecoveryStored(r: Replica, rev: number): Step<"stored" | "ignored"> {
  if (rev > r.revision || rev <= r.storedRevision) return finish(r, r, null, "ignored");
  return finish(r, { ...r, storedRevision: rev }, null, "stored");
}

/// The copy a crashed page restores from. With input held, T is stored as text alone, like a stopped replica's: held input has no number to store it under, and the numbered queue without it is not T.
export function serializeForRecovery(r: Replica): ReplicaCopy {
  // Defined as own keys: assigning `__proto__`, a valid client id, would
  // set the object's prototype instead, and the id would vanish from JSON.
  const held: Record<string, HeldCopy> = Object.fromEntries([...r.held].map(([id, h]) =>
    [id, { minted: h.minted, sentUpTo: h.sentUpTo, landedUpTo: h.landedUpTo, landedEpoch: h.landedEpoch }]));
  const q = r.question;
  const synced = r.heldInput === null ? r.synced : null;
  return {
    format: 2,
    clientId: r.clientId,
    nextSeq: r.nextSeq,
    held,
    base: r.base === null || synced === null ? null : { epoch: r.base.epoch, version: r.base.version },
    synced: synced === null ? null : synced.toString(),
    token: r.token,
    queue: synced === null ? [] : queueOf(r).map((u) => (u.built
      ? { client: u.client, seq: u.seq, changes: u.changes.toJSON(), built: true as const }
      : { client: u.client, seq: u.seq, changes: u.changes.toJSON() })),
    text: synced === null ? replicaText(r) : null,
    pendingReset: r.pendingReset,
    poisoned: r.poisoned,
    question: q === null ? null : {
      why: q.why,
      base: q.base === null ? null : q.base.toString(),
      theirs: { epoch: q.theirs.epoch, version: q.theirs.version, text: q.theirs.text.toString() },
      unknownOutcome: q.unknownOutcome,
    },
  };
}

/// Rebuilds a crashed page's replica under a fresh allocator. Every id the
/// copy held is inherited and counts its queued numbers as sent, since the
/// lost page may have pushed them. A question or a copy with no synced text
/// comes back as a plain state over its text, so T is never replaced by S.
/// A question whose text already equals theirs ends there, as it would at
/// the next edit: nothing is left to ask.
///
/// `lineage` is the copy's envelope lineage. Each entry above the highest number the restored replica queues under that id names numbers the lost page may have sent that no queue carries any more, so it comes back as an unproved retirement.
export function restoreFromRecovery(copy: ReplicaCopy, freshClientId: string,
  lineage: readonly { readonly id: string; readonly upTo: number }[] = []): Replica {
  const held = new Map<string, Held>();
  for (const [id, h] of Object.entries(copy.held)) {
    held.set(id, { minted: h.minted, sentUpTo: h.minted, landedUpTo: h.landedUpTo, landedEpoch: h.landedEpoch, inherited: true });
  }
  held.set(freshClientId, FRESH);
  const q = copy.question;
  const common = {
    clientId: freshClientId,
    held,
    nextSeq: 1,
    token: copy.token,
    lineageServer: false,
    attachingClient: null,
    attachedClient: null,
    pendingReset: copy.pendingReset,
    poisoned: copy.poisoned,
    question: q === null ? null : {
      why: q.why,
      base: q.base === null ? null : textOf(q.base),
      theirs: { epoch: q.theirs.epoch, version: q.theirs.version, text: textOf(q.theirs.text) },
      unknownOutcome: q.unknownOutcome,
    },
    stopped: null,
    heldInput: null,
    retired: NO_RETIRED,
    retiredProved: NO_RETIRED,
    distrusted: NO_IDS,
    spent: NO_SPENT,
    revision: 0,
    // No copy exists under the fresh id yet, so the replica reads unstored.
    storedRevision: -1,
  };
  if (copy.synced === null || q !== null) {
    if (copy.text === null) throw new TypeError("replica copy holds no text to restore");
    const plain = retireLineage({ ...common, state: plainState(textOf(copy.text)), base: null, synced: null }, lineage);
    return withdrawIfEqual(plain) ?? plain;
  }
  const synced = textOf(copy.synced);
  const queue = copy.queue.map((u) => ({
    client: u.client, seq: u.seq, changes: ChangeSet.fromJSON(u.changes), built: u.built === true,
  }));
  return retireLineage({
    ...common,
    state: liveState(synced, copy.base?.version ?? 0, queue),
    base: copy.base === null ? null : { epoch: copy.base.epoch, version: copy.base.version },
    synced,
  }, lineage);
}

/// `r` with every `lineage` entry above its id's highest queued number retired, unproved. An entry that is not a number the wire can carry says nothing.
function retireLineage(r: Replica, lineage: readonly { readonly id: string; readonly upTo: number }[]): Replica {
  const queued = new Map<string, number>();
  for (const u of queueOf(r)) queued.set(u.client, Math.max(queued.get(u.client) ?? 0, u.seq));
  let retired: Map<string, number> | null = null;
  for (const { id, upTo } of lineage) {
    if (!isSeq(upTo) || upTo <= (queued.get(id) ?? 0) || upTo <= ((retired ?? r.retired).get(id) ?? 0)) continue;
    retired ??= new Map(r.retired);
    retired.set(id, upTo);
  }
  return retired === null ? r : { ...r, retired };
}
