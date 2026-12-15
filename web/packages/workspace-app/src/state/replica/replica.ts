/// The document replica, headless: the page's text T over the last text S it
/// knows the server held at a version, the numbered edits between them, and
/// what every attach answer and frame does to them. Values are immutable:
/// each operation returns the next replica, the change the view must apply
/// to move from the old T (`viewChange`, null when T is unchanged or the
/// view made the change itself) and a named outcome.
///
/// Invariant: while `synced` is non-null, T is `synced` with the queue
/// applied in order; while it is null (asking, stopped, or a copy that held
/// only its text) the queue is empty and the state carries no collab.
///
/// Edits ride `@codemirror/collab` under one private client id. collab
/// matches own entries by id and position only and ignores their changes,
/// and composes a frame's peers before mapping the queue, which can differ
/// from mapping entry by entry. So the replica decides what is its own,
/// compares each own echo with the queued form itself, and hands collab one
/// entry at a time: a queued update's form is then a function of the log
/// alone, the same on the page that sent it and on a page that restored it.

import { ChangeSet, EditorState, StateEffect, Text } from "@codemirror/state";
import { collab, receiveUpdates as collabReceive, sendableUpdates } from "@codemirror/collab";
import { keptLines, lineChange, lineCount } from "./lines";
import { merge3 } from "./merge3";
import { sha256Hex } from "./sha256";
import {
  isUpdatesFrame,
  readNamedReset,
  type AskWhyCopy,
  type AttachQuery,
  type HeldCopy,
  type Landed,
  type PushFrame,
  type PushOkFrame,
  type PushStaleFrame,
  type ReplicaCopy,
  type SnapshotFrame,
  type UpdateJson,
  type UpdatesFrame,
} from "./wire";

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
export type StopReason = "older-server" | "crlf";

/// The account of one client id the replica numbers or once numbered under.
export interface Held {
  /// The highest number given out under this id.
  readonly minted: number;
  /// The highest number a push under this id carried.
  readonly sentUpTo: number;
  /// The highest number confirmed landed, counted in `landedEpoch`.
  readonly landedUpTo: number;
  readonly landedEpoch: string | null;
  /// Brought by a restored copy: it resends only its own queued numbers and
  /// numbers nothing new.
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
export type LocalOutcome = "queued" | "plain" | "withdrawn" | "none";
export type ErrorOutcome = "detached" | "mismatch";
export type ResolveOutcome = "adopted" | "push" | "ignored";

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

/// T, the page's text.
export function replicaText(r: Replica): string {
  return r.state.doc.toString();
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
export function loadReplica(load: ReplicaLoad, clientId: string): Replica {
  const text = textOf(load.content);
  const base = load.authorityEpoch !== null && load.authorityVersion !== null
    ? { epoch: load.authorityEpoch, version: load.authorityVersion }
    : null;
  return {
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
    revision: 0,
    storedRevision: 0,
  };
}

function copyChanged(a: Replica, b: Replica): boolean {
  const queueA = a.synced === null ? null : sendableUpdates(a.state);
  const queueB = b.synced === null ? null : sendableUpdates(b.state);
  return a.state.doc !== b.state.doc || queueA !== queueB || a.synced !== b.synced || a.base !== b.base ||
    a.held !== b.held || a.nextSeq !== b.nextSeq || a.token !== b.token || a.pendingReset !== b.pendingReset ||
    a.poisoned !== b.poisoned || a.question !== b.question;
}

// Compared by reference: a spurious bump costs one extra store, a missed one
// loses an edit at a crash.
function finish<O extends string>(old: Replica, next: Replica, viewChange: ChangeSet | null, outcome: O): Step<O> {
  const replica = next !== old && copyChanged(old, next) ? { ...next, revision: old.revision + 1 } : next;
  return { replica, viewChange: viewChange === null || viewChange.empty ? null : viewChange, outcome };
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

/// Stopping keeps T and drops everything that would sync it: the copy
/// becomes text only and nothing is pushed again.
function stop(r: Replica, why: StopReason): Replica {
  return { ...r, state: plainState(r.state.doc), base: null, synced: null, question: null, stopped: why };
}

/// Entering a question retires the queue's numbers: T stays as typed over a
/// plain state, and held watermarks stay for the receipts to come.
function ask(r: Replica, why: AskWhy, base: Text | null, theirs: Question["theirs"], unknownOutcome: boolean): Replica {
  return { ...r, state: plainState(r.state.doc), base: null, synced: null, question: { why, base, theirs, unknownOutcome } };
}

function adopt(r: Replica, text: Text, epoch: string, version: number, landed: ReadonlyMap<string, number>): Replica {
  return dropInherited({
    ...r,
    state: liveState(text, version, []),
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

/// Rebuilds at `text` with one fresh update to `target` under the allocator,
/// built from the two texts; every number queued before stays retired.
function rebuildOver(r: Replica, text: Text, epoch: string, version: number, target: string,
  landed: ReadonlyMap<string, number>): Replica {
  const seq = r.nextSeq;
  const update = { client: r.clientId, seq, changes: lineChange(text.toString(), target), built: true };
  return rebuild({ ...r, nextSeq: seq + 1, held: withHeld(r.held, r.clientId, { minted: seq }) },
    text, epoch, version, [update], landed);
}

/// A question ends by itself once T equals theirs: nothing is left to ask.
function withdrawIfEqual(r: Replica): Replica | null {
  const q = r.question;
  if (q === null || !r.state.doc.eq(q.theirs.text)) return null;
  return adopt(r, q.theirs.text, q.theirs.epoch, q.theirs.version, NO_LANDED);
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
  if (r.pendingReset) query.snapshot = 1;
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
  if (r.stopped !== null) return finish(r, r, null, "ignored");
  return finish(r, stop(r, "older-server"), null, "stopped");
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

/// A live replica numbers the edit under the allocator. Asking, stopped or
/// holding only its text, it takes the edit unnumbered; asking, the edit
/// may end the question.
export function applyLocalTransaction(r: Replica, changes: ChangeSet): Step<LocalOutcome> {
  if (changes.empty) return finish(r, r, null, "none");
  if (r.synced !== null) {
    const seq = r.nextSeq;
    const state = r.state.update({ changes, effects: queuedId.of({ client: r.clientId, seq }) }).state;
    return finish(r, { ...r, state, nextSeq: seq + 1, held: withHeld(r.held, r.clientId, { minted: seq }) }, null, "queued");
  }
  const plain: Replica = { ...r, state: r.state.update({ changes }).state };
  const withdrawn = withdrawIfEqual(plain);
  return withdrawn === null ? finish(r, plain, null, "plain") : finish(r, withdrawn, null, "withdrawn");
}

/// The head run, and only on an attachment made under its id: a push under
/// any other attachment is refused as `bad-seq`. Mapped-empty updates go
/// too, so their numbers land and the receipt passes them.
export function buildPushBatch(r: Replica): Step<"sent" | "none"> & { batch: PushFrame | null } {
  const run = headRun(r);
  if (r.synced === null || r.base === null || r.pendingReset || !r.lineageServer || run === null ||
    r.attachedClient !== run.client) {
    return { ...finish(r, r, null, "none"), batch: null };
  }
  const last = run.updates[run.updates.length - 1].seq;
  const sent = r.held.get(run.client)?.sentUpTo ?? 0;
  const held = last > sent ? withHeld(r.held, run.client, { sentUpTo: last }) : r.held;
  const batch: PushFrame = {
    type: "push",
    version: r.base.version,
    epoch: r.base.epoch,
    updates: run.updates.map((u) => ({ clientID: u.client, changes: u.changes.toJSON(), seq: u.seq })),
  };
  return { ...finish(r, { ...r, held }, null, "sent"), batch };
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

/// The answer to `beginAttach`: exactly the attach's version, `updates: []`
/// when current. Only a snapshot settles a requested reset, so a resume is
/// ignored while one is pending.
export function applyResume(r: Replica, frame: UpdatesFrame): Step<ReceiveOutcome> {
  if (r.stopped !== null || r.pendingReset) return finish(r, r, null, "ignored");
  const target = targetOf(r);
  if (target === null) return finish(r, r, null, "resync");
  if (r.attachingClient === null) return finish(r, r, null, "ignored");
  if (!isUpdatesFrame(frame) || frame.epoch !== target.epoch || frame.version !== target.version) {
    return finish(r, r, null, "resync");
  }
  return step(r, frame.updates, target, true);
}

/// A live frame. One version names one log position in one lineage, so the
/// entries at or below the target are already taken and are skipped.
export function receiveUpdates(r: Replica, frame: UpdatesFrame): Step<ReceiveOutcome> {
  if (r.stopped !== null || r.pendingReset) return finish(r, r, null, "ignored");
  const target = targetOf(r);
  if (target === null) return finish(r, r, null, "resync");
  if (r.attachedClient === null) return finish(r, r, null, "ignored");
  if (!isUpdatesFrame(frame) || frame.epoch !== target.epoch || frame.version > target.version) {
    return finish(r, r, null, "resync");
  }
  const taken = target.version - frame.version;
  if (frame.updates.length <= taken) return finish(r, r, null, "ignored");
  return step(r, frame.updates.slice(taken), target, false);
}

/// Steps `entries` from the target one at a time on locals and commits only
/// when every one passes; a failure changes nothing but the flags it names.
function step(r: Replica, entries: readonly UpdateJson[], target: Target, resume: boolean): Step<ReceiveOutcome> {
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
      if (cs === null || cs.length !== text.length) {
        const unknown: Replica = { ...r, question: { ...q, unknownOutcome: true }, pendingReset: true };
        return finish(r, unknown, null, "mismatch");
      }
      text = cs.apply(text);
    }
    const asking: Replica = { ...answered, question: { ...q, theirs: { epoch: target.epoch, version, text } } };
    const withdrawn = withdrawIfEqual(asking);
    if (withdrawn !== null) return finish(r, withdrawn, null, "withdrawn");
    return finish(r, asking, null, resume ? "resumed" : "refreshed");
  }

  const mismatch = (): Step<ReceiveOutcome> => finish(r, { ...r, pendingReset: true, poisoned: true }, null, "mismatch");
  let synced = r.synced!;
  let state = r.state;
  let view = ChangeSet.empty(state.doc.length);
  const landed = new Map<string, number>();
  for (let i = 0; i < entries.length; i += 1) {
    const e = entries[i];
    const held = r.held.get(e.clientID);
    if (held !== undefined) {
      const queue = queueIn(state);
      if (queue.length === 0) return mismatch();
      const head = queue[0];
      if (head.client !== e.clientID || head.seq !== e.seq || head.seq > held.sentUpTo) return mismatch();
      if (JSON.stringify(e.changes) !== JSON.stringify(head.changes.toJSON())) return mismatch();
      synced = head.changes.apply(synced);
      state = collabReceive(state, [{ clientID: OWN, changes: head.changes }]).state;
      landed.set(head.client, head.seq);
      continue;
    }
    const cs = parsePeerChanges(e.changes);
    if (cs === null || cs.length !== synced.length) return mismatch();
    if (touchesBuilt(queueIn(state), cs)) {
      return combine(r, answered, state, synced, view, landed, entries.slice(i), { epoch: target.epoch, version }, resume);
    }
    const tr = collabReceive(state, [{ clientID: PEER, changes: cs }]);
    view = view.compose(tr.changes);
    synced = cs.apply(synced);
    state = tr.state;
  }
  const held = landed.size === 0 ? r.held : settle(r.held, target.epoch, landed);
  const next = dropInherited({ ...answered, state, synced, base: { epoch: target.epoch, version }, held });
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

/// A peer entry touches a built update's lines: mapping one under the other
/// could double a line or move the peer's edit onto another, so stepping
/// stops there. `state`, `synced`, `view` and `landed` are the frame's
/// entries before it, stepped as any frame's; the rest must still fit the
/// server's text, or nothing of the frame commits. The server's text at the
/// end of the frame is theirs. When it equals T, before those entries or
/// after them, nothing is left to ask and the replica adopts it. Otherwise
/// the entries before the touch commit, as they would in a frame of their
/// own, and the person chooses between T and theirs over S at the touch,
/// which T descends from by the queue. A push lands only at the head, so a
/// head this page numbered has not landed; the lost page may have sent a
/// head numbered under an inherited id, so that outcome is unknown.
function combine(r: Replica, answered: Replica, state: EditorState, synced: Text, view: ChangeSet,
  landed: ReadonlyMap<string, number>, rest: readonly UpdateJson[], at: Target, resume: boolean): Step<ReceiveOutcome> {
  let text = synced;
  for (const e of rest) {
    const cs = r.held.has(e.clientID) ? null : parsePeerChanges(e.changes);
    if (cs === null || cs.length !== text.length) {
      return finish(r, { ...r, pendingReset: true, poisoned: true }, null, "mismatch");
    }
    text = cs.apply(text);
  }
  const outcome = resume ? "resumed" : "applied";
  if (r.state.doc.eq(text)) return finish(r, adopt(answered, text, at.epoch, at.version, landed), null, outcome);
  if (state.doc.eq(text)) return finish(r, adopt(answered, text, at.epoch, at.version, landed), view, outcome);
  const head = queueIn(state)[0];
  const h = r.held.get(head.client);
  const unknownOutcome = r.pendingReset || r.poisoned || (h !== undefined && h.inherited && head.seq <= h.sentUpTo);
  const held = landed.size === 0 ? r.held : settle(r.held, at.epoch, landed);
  const theirs = { epoch: at.epoch, version: at.version, text };
  return finish(r, ask({ ...answered, state, held }, "combine", synced, theirs, unknownOutcome), view, "asked");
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
///  -. no attach pending: resync while attached (a snapshot sent mid-session
///     answers nothing), else ignored.
///     Every later rule attaches `c`, consumes the attach and clears
///     `pendingReset` and `poisoned`, carrying them into `unknownOutcome`
///     where it asks.
///  1. N holds a carriage return: stop.
///  2. asking: theirs becomes N (and `lost` clears the base, which names a
///     text the rewound server no longer holds); the question may
///     withdraw.
///  3. no synced text: adopt N if T equals it, else ask with no base.
///  4. `lost`: adopt N if T equals it, else ask with no base.
///  5. `gap` on the synced base with a positive receipt, not poisoned: `c`'s
///     updates through it come off the queue into S. Continue.
///  6. queue empty, or T equals N: adopt N.
///  7. poisoned, or some queued update's outcome unknown: ask.
///  8. N equals S: rebuild at N with the queue; it pushes.
///  9. `lineage`: ask.
/// 10. the reset keeps fewer than half of S's lines: ask.
/// 11. merging S, T and N conflicts: ask.
/// 12. the clean merge R: adopt N if R equals it, else rebuild at N with one
///     update to R.
export function applyReset(r: Replica, frame: SnapshotFrame): Step<ResetOutcome> {
  if (r.stopped !== null) return finish(r, r, null, "ignored");
  const snap = readNamedReset(frame);
  if (snap === null) return finish(r, r, null, "resync");
  const c = r.attachingClient;
  if (c === null) return finish(r, r, null, r.attachedClient !== null ? "resync" : "ignored");
  const carried = r.pendingReset || r.poisoned;
  const at: Replica = { ...r, attachedClient: c, attachingClient: null, pendingReset: false, poisoned: false };

  if (snap.doc.includes("\r")) return finish(r, stop(at, "crlf"), null, "stopped");

  const T = replicaText(r);
  const N = textOf(snap.doc);
  const { epoch, version } = snap;
  const theirs = { epoch, version, text: N };
  const receipt = readReceipt(r, c, epoch, snap.landed);
  const landed: ReadonlyMap<string, number> = receipt === null ? NO_LANDED : new Map([[c, receipt]]);
  const adopted = (from: Replica): Step<ResetOutcome> =>
    finish(r, adopt(from, N, epoch, version, landed), lineChange(T, snap.doc), "adopted");
  const asked = (from: Replica, why: AskWhy, base: Text | null, unknownOutcome: boolean): Step<ResetOutcome> =>
    finish(r, ask(from, why, base, theirs, unknownOutcome), null, "asked");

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
  let queue = queueOf(r);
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

  if (queue.length === 0 || T === snap.doc) return adopted(cur);

  // Known: never sent; `c`'s under a valid receipt on the synced base; or
  // `c`'s under a valid 0 of `first` or `lineage`, where nothing of `c` is
  // in the log. A positive receipt there names no position to rebuild from.
  const known = (u: QueuedUpdate): boolean => {
    const h = cur.held.get(u.client);
    if (h !== undefined && u.seq > h.sentUpTo) return true;
    if (u.client !== c || receipt === null) return false;
    return onBase || ((snap.reset === "first" || snap.reset === "lineage") && receipt === 0);
  };
  if (r.poisoned || !queue.every(known)) return asked(cur, "unknown-outcome", S, true);

  const s = S.toString();
  if (snap.doc === s) return finish(r, rebuild(cur, N, epoch, version, queue, landed), null, "push");
  if (snap.reset === "lineage") return asked(cur, "lineage", S, carried);
  if (2 * keptLines(s, snap.doc) < lineCount(s)) return asked(cur, "mostly-replaced", S, carried);
  const merged = merge3(s, T, snap.doc);
  if (merged.conflicts > 0) return asked(cur, "conflict", S, carried);
  if (merged.text === snap.doc) return adopted(cur);
  return finish(r, rebuildOver(cur, N, epoch, version, merged.text, landed), lineChange(T, merged.text), "merged");
}

/// Push replies only pace; one from another lineage than the replica's
/// target (theirs while asking, else the base) means the attachment no
/// longer stands where the replica thinks. A push that a peer's entry
/// overtook and turned into a question is answered `push-stale` in the
/// lineage the question names.
export function noteServerFrame(r: Replica, frame: PushOkFrame | PushStaleFrame): Step<"ignored" | "resync"> {
  if (r.stopped !== null) return finish(r, r, null, "ignored");
  const target = targetOf(r);
  return finish(r, r, null, target !== null && frame.epoch === target.epoch ? "ignored" : "resync");
}

/// Keep mine puts T over theirs, whatever the question asked. A line merge
/// with conflicts resolved to mine can split one server edit into a part it
/// keeps and a part it overrules, dropping text neither side removed, and
/// can bring back an edit that already landed; T over theirs does neither.
/// Theirs' text comes back as `notChosen`. Use the current text adopts
/// theirs and hands back T. Either choice settles on theirs.
export function resolveQuestion(r: Replica, choice: "mine" | "theirs"): Step<ResolveOutcome> & { notChosen: string | null } {
  const q = r.question;
  if (q === null) return { ...finish(r, r, null, "ignored"), notChosen: null };
  const T = replicaText(r);
  const theirs = q.theirs.text.toString();
  const { epoch, version, text } = q.theirs;
  if (choice === "theirs") {
    return { ...finish(r, adopt(r, text, epoch, version, NO_LANDED), lineChange(T, theirs), "adopted"), notChosen: T };
  }
  if (T === theirs) return { ...finish(r, adopt(r, text, epoch, version, NO_LANDED), null, "adopted"), notChosen: theirs };
  return { ...finish(r, rebuildOver(r, text, epoch, version, T, NO_LANDED), null, "push"), notChosen: theirs };
}

/// A store finished for revision `rev`. A revision the replica has not
/// reached, or one no newer than the last stored, says nothing.
export function markRecoveryStored(r: Replica, rev: number): Step<"stored" | "ignored"> {
  if (rev > r.revision || rev <= r.storedRevision) return finish(r, r, null, "ignored");
  return finish(r, { ...r, storedRevision: rev }, null, "stored");
}

export function serializeForRecovery(r: Replica): ReplicaCopy {
  // Defined as own keys: assigning `__proto__`, a valid client id, would
  // set the object's prototype instead, and the id would vanish from JSON.
  const held: Record<string, HeldCopy> = Object.fromEntries([...r.held].map(([id, h]) =>
    [id, { minted: h.minted, sentUpTo: h.sentUpTo, landedUpTo: h.landedUpTo, landedEpoch: h.landedEpoch }]));
  const q = r.question;
  return {
    format: 2,
    clientId: r.clientId,
    nextSeq: r.nextSeq,
    held,
    base: r.base === null ? null : { epoch: r.base.epoch, version: r.base.version },
    synced: r.synced === null ? null : r.synced.toString(),
    token: r.token,
    queue: queueOf(r).map((u) => (u.built
      ? { client: u.client, seq: u.seq, changes: u.changes.toJSON(), built: true as const }
      : { client: u.client, seq: u.seq, changes: u.changes.toJSON() })),
    text: r.synced === null ? replicaText(r) : null,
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
export function restoreFromRecovery(copy: ReplicaCopy, freshClientId: string): Replica {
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
    revision: 0,
    // No copy exists under the fresh id yet, so the replica reads unstored.
    storedRevision: -1,
  };
  if (copy.synced === null || q !== null) {
    if (copy.text === null) throw new TypeError("replica copy holds no text to restore");
    const plain: Replica = { ...common, state: plainState(textOf(copy.text)), base: null, synced: null };
    return withdrawIfEqual(plain) ?? plain;
  }
  const synced = textOf(copy.synced);
  const queue = copy.queue.map((u) => ({
    client: u.client, seq: u.seq, changes: ChangeSet.fromJSON(u.changes), built: u.built === true,
  }));
  return {
    ...common,
    state: liveState(synced, copy.base?.version ?? 0, queue),
    base: copy.base === null ? null : { epoch: copy.base.epoch, version: copy.base.version },
    synced,
  };
}
