/// The views that mirror a replica. A hub holds one tab's replica, whose text
/// T is the tab's text, and every editor view open on that tab. A view's own
/// edit goes to the replica and to every other view; a change from anywhere
/// else (an engine step, a person write, a file install) goes to every view.
/// Each view keeps its own state, selection and undo history.
///
/// A view that is composing, or whose CodeMirror still holds input it has not
/// read, takes no dispatch: a transaction then would throw the preedit or the
/// unread input away. The hub holds the change instead, as that view's lag P
/// (`P.apply(view doc)` is T), rebases the view's own edits over it as collab
/// rebases a queue, and releases it in one transaction once the view has read
/// everything.
///
/// The hub also keeps each view's live preedit, the characters of T its
/// composition wrote, so a change that replaces a stretch of text holding it
/// keeps the preedit in place where it can (`textChange`), and a view that
/// leaves first makes CodeMirror read what its DOM still holds, so a commit
/// written there reaches T before the view goes.

import {
  Annotation,
  ChangeSet,
  Compartment,
  EditorState,
  Prec,
  Transaction,
  type AnnotationType,
  type ChangeDesc,
  type Extension,
  type TransactionSpec,
} from "@codemirror/state";
import { EditorView, ViewPlugin, type PluginValue, type ViewUpdate } from "@codemirror/view";
import { history, historyField } from "@codemirror/commands";
import { cmDrainInput, cmInputPending, fallbackCounting, newInputWatch, noteComposing, noteFrame, type InputWatch } from "./cmInput";
import { deletesOnly, narrowPerHunk, textChange, type PreeditSpan, type Span } from "./lines";
import {
  applyBuiltText,
  applyLocalTransaction,
  contentChanged,
  holdInput,
  queueOf,
  rekey,
  replicaDoc,
  replicaText,
  type Replica,
  type Step,
} from "./replica";

/// Marks a transaction the hub dispatched into a view. Its change is already
/// in T, so the view's update passes it by; without the mark it would read as
/// the view's own edit and go round again.
export const mirrored: AnnotationType<boolean> = Annotation.define<boolean>();

/// Marks the owner view's transaction that carries a person's write (`personWrite`, `personBuiltWrite`, `personChange`). It is the view's own edit, in its history like typing, but the view's count of local edits leaves it out (`isLocalEdit` in `editor/base.ts`): the caller of the write counts it as the person's edit where it is one, so it is counted once, mounted or not.
export const personWritten: AnnotationType<boolean> = Annotation.define<boolean>();

/// Where a whole text the person writes takes its number: the allocator's next, or at the last number the first of `freshId`, the fresh allocator the write was granted.
interface BuiltNumber {
  readonly freshId: string | undefined;
}

/// Marks the owner view's transaction that carries `personBuiltWrite`, with the number it was granted, so its update numbers the change as one built update rather than as typing.
const builtWrite: AnnotationType<BuiltNumber> = Annotation.define<BuiltNumber>();

export type WriteResult = "applied" | "refused";

export interface MirrorSinks {
  /// T changed, for any reason.
  text(text: string): void;
  /// The caret owner's main selection, `from` and `to`, in T's coordinates.
  caret(from: number, to: number): void;
  /// `revision()` moved. Called once the hub is whole again: after a step's views and text are updated, and once at the end of a view's update, never between its transactions. That last call runs inside CodeMirror's update of the view, which takes no dispatch until it ends.
  changed?(): void;
}

export interface MirrorOptions {
  /// False delivers every change at once, composing or not. Only a harness
  /// that shows what the hold prevents turns it off.
  hold?: boolean;
  /// An id no replica has numbered under, for the allocator that takes over once the current one has given out its last number. Without it, or while it answers null, an edit at that limit is held unnumbered, in T, until something rekeys, and a `personBuiltWrite` there is refused.
  freshClientId?: () => string | null;
  /// Whether edits may be numbered now. While it answers false every typed change and every `personWrite` or `personChange` is held unnumbered in T and in every view, as at the last number, until something numbers the held input; a `personBuiltWrite` is refused, also where it turns false as the write asks for a fresh id.
  numbering?: () => boolean;
}

export interface Mirror {
  /// Unique per hub, stable for its life.
  readonly key: string;
  /// The validated byte cap of the load that made or last reseeded it.
  readonly budget: number;
  readonly retired: boolean;
  /// T.
  text(): string;
  replica(): Replica;
  /// The same value for the hub's life; each view builds its own plugin
  /// from it.
  extension(): Extension;
  /// Whether any view composes, holds unread input or lags.
  busy(): boolean;
  /// Grows by one at each change of the replica or of T: an engine step taken (even one that leaves T as it is), a view's update that carried its own edits, a person's write and an install. `changed` follows each.
  revision(): number;
  /// Grows, over the hub's life, at each install and at each step, local change or person's write that changes what a recovery copy or its lineage is made from (`contentChanged`), T or not. Proof marks (a store, a proved spent record or retirement) and attach bookkeeping leave it as it is, so a proof bound to it outlives them. It has moved by the time `changed` is called.
  contentRevision(): number;
  /// Takes an engine step: its replica, and its view change narrowed hunk
  /// by hunk around every live preedit.
  applyStep(step: Step<string>): void;
  /// A whole-text write by the person (a restore, a strip, a table cell),
  /// normalized to LF by the caller. While a view is busy it is applied
  /// only when its change, narrowed around every live preedit, inserts
  /// nothing.
  personWrite(next: string): WriteResult;
  /// `personWrite` for a text that replaces T as a whole, as a restore does: the same refusals, history and view dispatch, with the change numbered as one built update (`applyBuiltText`). Where no number can be given now (numbering held, or the last number with a run queued, no fresh id the engine can move to, or a fresh id that may not number yet) it is refused and nothing changes, in the replica or any view: held, it would be numbered later as typing, and a peer's edit inside the lines it replaces would merge into it unasked. The caller tries again later.
  personBuiltWrite(next: string): WriteResult;
  /// A change by the person built over T (`change.length` is T's length;
  /// a `RangeError` otherwise), with the same history and refusals as
  /// `personWrite`, except that while a view is busy it is applied only when
  /// it inserts nothing and deletes no character of a live preedit.
  personChange(change: ChangeSet): WriteResult;
  /// Makes every view read, now, the DOM input and delayed keys CodeMirror
  /// still holds (`cmDrainInput`), so what they read reaches T and the other
  /// views as any edit does. Safe at any time: a view that cannot take a
  /// transaction is left as it is.
  drainInput(): void;
  /// A file install: a new replica and an emptied history in every view.
  install(replica: Replica, budget: number): WriteResult;
  /// Calls `listener`, for the hub's life, with each change of T, over T as it was before: an engine step's, a view's own edit, a person's write and an install's, with a view mounted or none. It hears of a change once every view has it or holds it as lag, and it can run inside a view's update, so it may read the hub and may dispatch nothing.
  onTextChange(listener: (change: ChangeDesc) => void): void;
  retire(): void;
  /// For tests: the registered views, in registration order.
  views(): readonly EditorView[];
  /// For tests: a view's lag, or null when it shows T.
  lagOf(view: EditorView): ChangeSet | null;
}

export function createMirror(replica: Replica, budget: number, sinks: MirrorSinks, options: MirrorOptions = {}): Mirror {
  return new Hub(replica, budget, sinks, options.hold !== false, options.freshClientId ?? null, options.numbering ?? null);
}

/// The history a fresh view starts with, which an install puts back.
const emptyHistory = EditorState.create({ extensions: history() }).field(historyField);

let hubCount = 0;

/// One registered view.
interface Member {
  readonly view: EditorView;
  /// The change from the view's document to T, or null while the view
  /// shows T.
  lag: ChangeSet | null;
  readonly watch: InputWatch;
  /// The armed release: a frame, then a zero timeout.
  tick: { frame: number | null; timer: number | null } | null;
  /// The frame that counts the timed window after a composition end, armed
  /// while `fallbackCounting` holds.
  frames: number | null;
  /// The view's live preedit in T: the characters its composition wrote,
  /// as spans in order with other text between any two, mapped through
  /// every change of T until the view is next seen idle (empty then). Text
  /// another writer inserts inside a span splits it, so a later change to
  /// that text does not reach the composition's characters.
  preedit: Span[];
  /// The composition end the watch had seen when input made while composing
  /// last grew the preedit; input made while composing after a later end
  /// starts a new preedit.
  preeditEnd: number | null;
  /// Set while the release applies the lag, so the view's own update does
  /// not map the caret through the lag it is applying.
  releasing: boolean;
}

/// Every change the hub dispatches into a view: already in T, so not the
/// view's own edit, and not the view's to undo.
function hubSpec(changes: ChangeSet, extra: Partial<TransactionSpec> = {}): TransactionSpec {
  return { changes, annotations: [mirrored.of(true), Transaction.addToHistory.of(false)], ...extra };
}

class Hub implements Mirror {
  readonly key = `hub-${++hubCount}`;
  #budget: number;
  #retired = false;
  #replica: Replica;
  readonly #sinks: MirrorSinks;
  readonly #hold: boolean;
  readonly #freshClientId: (() => string | null) | null;
  readonly #numbering: (() => boolean) | null;
  #revision = 0;
  #contentRevision = 0;
  /// In registration order, so the last is the latest registered.
  readonly #members = new Map<EditorView, Member>();
  /// The view whose selection is the tab's caret: the latest to register or
  /// gain focus.
  #owner: Member | null = null;
  readonly #history = new Compartment();
  readonly #extension: Extension;
  readonly #textListeners: Array<(change: ChangeDesc) => void> = [];

  constructor(replica: Replica, budget: number, sinks: MirrorSinks, hold: boolean, freshClientId: (() => string | null) | null,
    numbering: (() => boolean) | null) {
    this.#replica = replica;
    this.#budget = budget;
    this.#sinks = sinks;
    this.#hold = hold;
    this.#freshClientId = freshClientId;
    this.#numbering = numbering;
    // The plugin goes first, so that when a view is destroyed it leaves, and
    // drains, before any other plugin is gone that the drain's update reaches.
    this.#extension = [this.#history.of([]), Prec.highest(ViewPlugin.define((view) => new MirrorPlugin(this, this.join(view))))];
  }

  get budget(): number {
    return this.#budget;
  }

  get retired(): boolean {
    return this.#retired;
  }

  text(): string {
    return replicaText(this.#replica);
  }

  replica(): Replica {
    return this.#replica;
  }

  extension(): Extension {
    return this.#extension;
  }

  busy(): boolean {
    if (this.#retired) return false;
    for (const m of this.#members.values()) if (this.#busyView(m)) return true;
    return false;
  }

  revision(): number {
    return this.#revision;
  }

  contentRevision(): number {
    return this.#contentRevision;
  }

  views(): readonly EditorView[] {
    return [...this.#members.keys()];
  }

  lagOf(view: EditorView): ChangeSet | null {
    return this.#members.get(view)?.lag ?? null;
  }

  applyStep(step: Step<string>): void {
    if (this.#retired) return;
    // A whole-text diff would fold two hunks and a preedit kept between them into one replacement, and a hunk replaced whole would delete and re-insert a preedit inside it. The view change is over T, held input included, not over the numbered text alone.
    const change = step.viewChange === null ? null : narrowPerHunk(step.viewChange, replicaDoc(this.#replica), this.#preedits());
    this.#take(step.replica);
    if (change !== null) {
      this.#mapPreedits(change);
      for (const m of this.#members.values()) this.#deliver(m, change);
      this.#textChanged(change);
      this.#sinks.text(this.text());
    }
    this.#bump();
  }

  personWrite(next: string): WriteResult {
    return this.#personWrite(next, false);
  }

  personBuiltWrite(next: string): WriteResult {
    return this.#personWrite(next, true);
  }

  personChange(change: ChangeSet): WriteResult {
    const length = replicaDoc(this.#replica).length;
    if (change.length !== length) {
      throw new RangeError(`personChange: a change over ${change.length} characters for a text of ${length}`);
    }
    if (this.#retired) return "refused";
    if (change.empty) return "applied";
    if (!this.busy()) return this.#personEdit(change, null);
    // The caller's change says nothing of a preedit, so it may not delete
    // one: only the composition's own end replaces it.
    if (!deletesOnly(change) || touches(change, this.#preedits())) return "refused";
    this.#applyPersonChange(change, null);
    return "applied";
  }

  drainInput(): void {
    for (const m of [...this.#members.values()]) cmDrainInput(m.view);
  }

  install(replica: Replica, budget: number): WriteResult {
    if (this.#retired || this.busy()) return "refused";
    const change = textChange(this.text(), replicaText(replica));
    this.#replica = replica;
    this.#contentRevision += 1;
    this.#budget = budget;
    for (const m of this.#members.values()) {
      m.view.dispatch(hubSpec(change, { effects: this.#history.reconfigure(freshHistory(m.view)) }));
    }
    this.#textChanged(change);
    this.#sinks.text(this.text());
    this.#bump();
    return "applied";
  }

  onTextChange(listener: (change: ChangeDesc) => void): void {
    this.#textListeners.push(listener);
  }

  retire(): void {
    this.#retired = true;
    for (const m of this.#members.values()) this.#drop(m);
  }

  /// Registers a view as its plugin is built; the newest view owns the
  /// caret. A view seeded from a text other than T lags behind it from the
  /// start and catches up at its release, so its edits still land in T's
  /// coordinates.
  join(view: EditorView): Member {
    const m: Member = { view, lag: null, watch: newInputWatch(), tick: null, frames: null, preedit: [], preeditEnd: null, releasing: false };
    this.#members.set(view, m);
    this.#owner = m;
    const seeded = view.state.doc.toString();
    if (!this.#retired && seeded !== this.text()) {
      m.lag = textChange(seeded, this.text());
      this.#arm(m);
    }
    return m;
  }

  /// Ownership passes to the latest registered view left, with no write:
  /// its caret is published at its next change. The view first reads what
  /// its DOM still holds, a commit CodeMirror would read at its next frame
  /// among it, so that input reaches T before the view goes; a view left
  /// inside an update reads nothing, as CodeMirror's update has already
  /// dealt with its DOM.
  leave(m: Member): void {
    if (this.#members.get(m.view) === m) cmDrainInput(m.view);
    this.#drop(m);
    this.#members.delete(m.view);
    if (this.#owner === m) this.#owner = [...this.#members.values()].pop() ?? null;
  }

  viewUpdated(m: Member, u: ViewUpdate): void {
    if (this.#retired || this.#members.get(m.view) !== m) return;
    this.#noteComposing(m, Date.now());
    if (u.focusChanged && m.view.hasFocus) this.#owner = m;
    let local = false;
    // One at a time: each transaction's changes start from the document
    // the one before it left.
    for (const tr of u.transactions) {
      if (!tr.docChanged || tr.annotation(mirrored) === true) continue;
      let change = tr.changes;
      if (m.lag !== null) {
        // The edit was made over the view's document; T is that document
        // with the lag applied, which stays ahead of the edit.
        const lag = m.lag;
        change = tr.changes.map(lag);
        m.lag = lag.map(tr.changes, true);
      }
      this.#applyLocal(change, tr.annotation(builtWrite) ?? null);
      this.#mapPreedits(change);
      if (m.view.composing || tr.isUserEvent("input.type.compose")) notePreedit(m, change);
      for (const other of this.#members.values()) if (other !== m) this.#deliver(other, change);
      this.#textChanged(change);
      local = true;
    }
    if (local) this.#sinks.text(this.text());
    if ((u.docChanged || u.selectionSet) && this.#owner === m && !m.releasing) this.#publishCaret(m);
    if (local) this.#bump();
  }

  #personWrite(next: string, built: boolean): WriteResult {
    if (this.#retired) return "refused";
    const busy = this.busy();
    const change = textChange(this.text(), next, busy ? this.#preedits() : []);
    if (change.empty) return "applied";
    // Applied over a preedit, an insert would replay a stale text over the
    // commit; a deletion is rebased at the commit like any held change.
    if (busy && !deletesOnly(change)) return "refused";
    const number = built ? this.#builtNumber(change) : null;
    if (built && number === null) return "refused";
    if (!busy) return this.#personEdit(change, number);
    this.#applyPersonChange(change, number);
    return "applied";
  }

  /// A person's change while no view is busy, typed (`built` null) or a whole text with the number it was granted.
  #personEdit(change: ChangeSet, built: BuiltNumber | null): WriteResult {
    // An edit of the owner view, in its history like typing; its update carries the change to the replica and the other views. The mark leaves its count to the caller (`personWritten`).
    const annotations = built === null ? [personWritten.of(true)] : [personWritten.of(true), builtWrite.of(built)];
    if (this.#owner !== null) this.#owner.view.dispatch({ changes: change, annotations });
    else this.#applyPersonChange(change, built);
    return "applied";
  }

  /// The number a whole text written as `change` over T can take now, or null when none can be given: numbering is held, or at the last number the allocator has a run queued, the host has no fresh id the engine can move to, or the fresh id it gave may not number yet. A fresh id is asked for only where the engine can move to one, with nothing of the allocator's queued.
  #builtNumber(change: ChangeSet): BuiltNumber | null {
    if (this.#numbering !== null && !this.#numbering()) return null;
    const r = this.#replica;
    const target = change.apply(replicaDoc(r)).toString();
    if (applyBuiltText(r, target).outcome !== "no-number") return { freshId: undefined };
    if (queueOf(r).some((u) => u.client === r.clientId)) return null;
    const freshId = this.#freshClientId?.() ?? null;
    if (freshId === null || applyBuiltText(r, target, freshId).outcome === "no-number") return null;
    // Asking for the fresh id may have moved the host onto it before the page holds it. Numbering is asked again, and where it is now held the write is refused whole rather than numbered under an id not yet the page's or held unnumbered as typing; the host answers the same id to the next try.
    if (this.#numbering !== null && !this.#numbering()) return null;
    return { freshId };
  }

  #applyPersonChange(change: ChangeSet, built: BuiltNumber | null): void {
    this.#applyLocal(change, built);
    this.#mapPreedits(change);
    for (const m of this.#members.values()) this.#deliver(m, change);
    this.#textChanged(change);
    this.#sinks.text(this.text());
    this.#bump();
  }

  /// Takes a local change of T, which a view or the person has already made, into the replica: typed, or `built` as one update that replaces T under the number `#builtNumber` granted it in this same turn, which the engine gives as granted. A typed change at the last number changes nothing in the engine, which asks for a fresh allocator; with none to be had, the change is held unnumbered as the engine holds one behind a queue, since the views already show it and T must too. While numbering is not allowed every typed change is held so.
  #applyLocal(change: ChangeSet, built: BuiltNumber | null): void {
    const r = this.#replica;
    if (built !== null) {
      this.#take(applyBuiltText(r, change.apply(replicaDoc(r)).toString(), built.freshId).replica);
      return;
    }
    if (this.#numbering !== null && !this.#numbering()) {
      this.#take(holdInput(r, change).replica);
      return;
    }
    let step = applyLocalTransaction(r, change);
    if (step.outcome === "rekey") {
      const freshId = this.#freshClientId?.() ?? null;
      const rekeyed = freshId === null ? null : rekey(r, freshId);
      step = rekeyed?.outcome === "rekeyed" ? applyLocalTransaction(rekeyed.replica, change) : holdInput(r, change);
    }
    this.#take(step.replica);
  }

  /// Installs the replica a step or a local change made, counting a change of content.
  #take(next: Replica): void {
    if (contentChanged(this.#replica, next)) this.#contentRevision += 1;
    this.#replica = next;
  }

  /// Tells every listener of a change of T (`onTextChange`).
  #textChanged(change: ChangeDesc): void {
    for (const listener of this.#textListeners) listener(change);
  }

  #bump(): void {
    this.#revision += 1;
    this.#sinks.changed?.();
  }

  /// Every busy view's preedit, in T, each span marked with its view. Each
  /// view that holds one is read again here, so one that has gone idle
  /// since (its preedit dropped) is not counted even when `busy()` stopped
  /// at an earlier view.
  #preedits(): PreeditSpan[] {
    const out: PreeditSpan[] = [];
    for (const m of this.#members.values()) {
      if (m.preedit.length > 0) this.#busyView(m);
      for (const s of m.preedit) out.push({ from: s.from, to: s.to, composition: m });
    }
    return out;
  }

  /// Moves every live preedit through a change of T (`mapSpans`).
  #mapPreedits(change: ChangeSet): void {
    for (const m of this.#members.values()) if (m.preedit.length > 0) m.preedit = mapSpans(m.preedit, change);
  }

  /// Sends `change`, in T's coordinates, to one view: at once, or held in
  /// its lag while it is busy.
  #deliver(m: Member, change: ChangeSet): void {
    if (change.empty) return;
    if (!this.#hold || !this.#busyView(m)) {
      m.view.dispatch(hubSpec(change));
      return;
    }
    m.lag = m.lag === null ? change : m.lag.compose(change);
    this.#arm(m);
    // The caret moves in T with no update of the view to say so.
    if (this.#owner === m) this.#publishCaret(m);
  }

  /// Whether the view composes, holds unread input or lags. A view found
  /// idle has read its composition's end, so its preedit is no longer live.
  #busyView(m: Member): boolean {
    this.#noteComposing(m, Date.now());
    const busy = m.lag !== null || m.view.composing || cmInputPending(m.view, m.watch, Date.now());
    if (!busy) m.preedit = [];
    return busy;
  }

  #noteComposing(m: Member, now: number): void {
    noteComposing(m.view, m.watch, now);
    this.#countFrames(m);
  }

  /// Counts the timed window's frames on the view's own frames, apart from
  /// any release, so the window closes on an idle hub as on a lagging one.
  #countFrames(m: Member): void {
    if (m.frames !== null || !fallbackCounting(m.view, m.watch)) return;
    m.frames = windowOf(m.view).requestAnimationFrame(() => {
      m.frames = null;
      noteFrame(m.watch);
      if (this.#members.get(m.view) === m) this.#countFrames(m);
    });
  }

  #publishCaret(m: Member): void {
    const sel = m.view.state.selection.main;
    const inT = m.lag === null ? sel : sel.map(m.lag);
    this.#sinks.caret(inT.from, inT.to);
  }

  /// One frame and then a zero timeout: the timeout runs after every frame
  /// callback, CodeMirror's own frame flush among them, and after the
  /// microtask in which it reads a composition's end. The release waits
  /// for the tick; nothing else releases, since a DOM event can arrive
  /// before CodeMirror has read the input it ends.
  #arm(m: Member): void {
    if (m.tick !== null) return;
    const win = windowOf(m.view);
    const tick: NonNullable<Member["tick"]> = { frame: null, timer: null };
    m.tick = tick;
    tick.frame = win.requestAnimationFrame(() => {
      tick.frame = null;
      tick.timer = win.setTimeout(() => {
        m.tick = null;
        this.#release(m);
      }, 0);
    });
  }

  #release(m: Member): void {
    if (this.#retired || this.#members.get(m.view) !== m || m.lag === null) {
      m.lag = null;
      return;
    }
    const now = Date.now();
    this.#noteComposing(m, now);
    const pending = m.view.composing || cmInputPending(m.view, m.watch, now);
    if (pending) {
      this.#arm(m);
      return;
    }
    m.releasing = true;
    try {
      m.view.dispatch(hubSpec(m.lag));
    } catch (err) {
      // The lag stays, so the view still maps to T, and the next frame
      // tries again.
      console.error("[chan] mirror: a held change did not apply; retrying", err);
      this.#arm(m);
      return;
    } finally {
      m.releasing = false;
    }
    m.lag = null;
    if (this.#owner === m) this.#publishCaret(m);
  }

  #drop(m: Member): void {
    const win = windowOf(m.view);
    if (m.tick !== null) {
      if (m.tick.frame !== null) win.cancelAnimationFrame(m.tick.frame);
      if (m.tick.timer !== null) win.clearTimeout(m.tick.timer);
      m.tick = null;
    }
    if (m.frames !== null) {
      win.cancelAnimationFrame(m.frames);
      m.frames = null;
    }
    m.lag = null;
    m.preedit = [];
  }
}

/// Grows a view's preedit by what its own composing transaction inserted,
/// `change` being that transaction in T, after the preedit was mapped
/// through it. Input after the end, as a commit CodeMirror reads late,
/// grows the preedit it ends. Only spans that overlap or touch join: text
/// between two of them is another writer's.
function notePreedit(m: Member, change: ChangeSet): void {
  if (m.view.composing) {
    if (m.watch.endedAt !== m.preeditEnd) m.preedit = [];
    m.preeditEnd = m.watch.endedAt;
  }
  const spans = [...m.preedit];
  change.iterChangedRanges((_fromA, _toA, fromB, toB) => {
    if (toB > fromB) spans.push({ from: fromB, to: toB });
  });
  spans.sort((x, y) => x.from - y.from);
  m.preedit = joinTouching(spans);
}

/// `spans` (in order, apart from each other) through a change of the text
/// they lie in: each span less the characters the change deletes, cut at
/// every hunk inside it, so that what the change inserts there, or at
/// either edge, falls outside every span. Pieces a deletion brings
/// together join.
function mapSpans(spans: readonly Span[], change: ChangeSet): Span[] {
  const pieces: Span[] = [];
  for (const s of spans) {
    let cur = s.from;
    change.iterChangedRanges((fromA, toA) => {
      if (fromA >= s.to || toA < cur) return;
      if (fromA > cur) pieces.push({ from: cur, to: fromA });
      cur = Math.max(cur, toA);
    });
    if (cur < s.to) pieces.push({ from: cur, to: s.to });
  }
  // No hunk lies inside a piece, so its characters stay together, after
  // whatever the change inserts at its start.
  return joinTouching(pieces.map((p) => {
    const from = change.mapPos(p.from, 1);
    return { from, to: from + p.to - p.from };
  }));
}

/// `spans`, in order, with those that overlap or touch joined.
function joinTouching(spans: readonly Span[]): Span[] {
  const out: Span[] = [];
  for (const s of spans) {
    const last = out[out.length - 1];
    if (last !== undefined && s.from <= last.to) last.to = Math.max(last.to, s.to);
    else out.push({ from: s.from, to: s.to });
  }
  return out;
}

/// Whether `change` deletes any character of `spans`.
function touches(change: ChangeSet, spans: readonly Span[]): boolean {
  let hit = false;
  change.iterChanges((fromA, toA) => {
    if (toA > fromA && spans.some((s) => fromA < s.to && toA > s.from)) hit = true;
  });
  return hit;
}

/// The window the view lives in, whose frames its CodeMirror runs on.
function windowOf(view: EditorView): Window {
  return view.dom.ownerDocument.defaultView ?? window;
}

/// A new history init each time: a state reconfigured with the init it
/// already holds keeps the field as it is, so one shared init would empty
/// the history only at the first install.
function freshHistory(view: EditorView): Extension {
  return view.state.field(historyField, false) === undefined ? [] : historyField.init(() => emptyHistory);
}

/// The hub's side of one view.
class MirrorPlugin implements PluginValue {
  constructor(
    private readonly hub: Hub,
    private readonly member: Member,
  ) {}

  update(u: ViewUpdate): void {
    this.hub.viewUpdated(this.member, u);
  }

  destroy(): void {
    this.hub.leave(this.member);
  }
}
