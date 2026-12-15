// @vitest-environment jsdom
//
// Random schedules over one hub and three views in two modes, from fixed
// seeds: local edits, compositions forced through the seam on `composing`
// (with and without a window in which CodeMirror still holds input), engine
// steps, person writes of both kinds, installs, destroys and remounts, undo
// and redo. After every step each view maps to T through its lag, no hub
// dispatch comes back as a local edit, the queue holds exactly the local and
// person changes, and no preedit character outlives its composition.
//
// Preedits are drawn from hiragana and commits from CJK ideographs, one pair
// per commit, which no other step inserts, and no other step deletes either.

import { receiveUpdates } from "@codemirror/collab";
import { history, redo, undo } from "@codemirror/commands";
import { markdown } from "@codemirror/lang-markdown";
import { Annotation, ChangeSet, EditorState, Text, type ChangeSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { createMirror, mirrored, type Mirror } from "./mirror";
import { loadReplica, queueOf, replicaText, type Replica } from "./replica";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const SEEDS = [1, 7, 42, 99, 1234, 2024, 31337, 65535];
const STEPS = 220;
const BUDGET = 1 << 21;

/// Marks the edits the schedule makes as the person.
const person = Annotation.define<boolean>();

const isPreedit = (unit: number): boolean => unit >= 0x3041 && unit <= 0x3096;
const isCommitted = (unit: number): boolean => unit >= 0x4e00 && unit <= 0x9fff;
const isMarker = (unit: number): boolean => isPreedit(unit) || isCommitted(unit);

let errors: MockInstance<typeof console.error>;

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame", "Date"] });
  errors = vi.spyOn(console, "error");
});

afterEach(() => {
  document.body.innerHTML = "";
  vi.useRealTimers();
  errors.mockRestore();
});

/// mulberry32: small, fast, and the same sequence on every run.
function prng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function replicaOf(text: string, client: string): Replica {
  return loadReplica({
    workspaceWindow: true,
    draft: false,
    editableText: true,
    content: text,
    authorityEpoch: null,
    authorityVersion: null,
    mtimeNs: null,
    maxEditableBytes: BUDGET,
  }, client);
}

type Composition = { from: number; to: number; phase: "composing" | "window" };

/// One of the three view slots. Slot 0 never composes and is the one that
/// undoes and redoes: its history holds only text no step treats as a marker.
type Slot = {
  view: EditorView | null;
  composes: boolean;
  ime: { composing: boolean };
  composition: Composition | null;
};

class Schedule {
  readonly rand: () => number;
  hub: Mirror;
  /// The server's text: the load and every engine change, never a local one.
  server: Text;
  readonly slots: Slot[];
  /// Queue entries expected since the last install.
  queued = 0;
  feedback = 0;
  /// The hub's own dispatch of a person write into its owner view.
  writing = false;
  commits = 0;
  installs = 0;
  /// Local edits made while their view lagged.
  rebased = 0;
  readonly committed = new Map<string, number>();
  readonly log: string[] = [];

  constructor(seed: number) {
    this.rand = prng(seed);
    const text = "alpha beta\n\ngamma  \ndelta";
    this.hub = createMirror(replicaOf(text, "self"), BUDGET, { text() {}, caret() {} });
    this.server = Text.of(text.split("\n"));
    this.slots = [0, 1, 2].map((i) => ({ view: null, composes: i > 0, ime: { composing: false }, composition: null }));
    for (const slot of this.slots) this.mount(slot);
  }

  int(n: number): number {
    return Math.floor(this.rand() * n);
  }

  pick<T>(items: readonly T[]): T {
    return items[this.int(items.length)]!;
  }

  ascii(): string {
    const n = 1 + this.int(3);
    let s = "";
    for (let i = 0; i < n; i += 1) s += this.pick(["a", "b", "x", " ", "\n", "-", "z"]);
    return s;
  }

  preedit(): string {
    const n = 1 + this.int(3);
    let s = "";
    for (let i = 0; i < n; i += 1) s += String.fromCharCode(0x3041 + this.int(80));
    return s;
  }

  commitText(): string {
    const k = this.commits++;
    return String.fromCharCode(0x4e00 + 2 * k, 0x4e01 + 2 * k);
  }

  mount(slot: Slot): void {
    const parent = document.createElement("div");
    document.body.append(parent);
    const rich = this.rand() < 0.5;
    const view = new EditorView({
      state: EditorState.create({
        doc: this.hub.text(),
        extensions: [
          history(),
          rich ? [markdown(), EditorView.lineWrapping] : [],
          this.hub.extension(),
          EditorView.updateListener.of((u) => {
            for (const tr of u.transactions) {
              if (!tr.docChanged || tr.annotation(mirrored) === true || tr.annotation(person) === true) continue;
              if (this.writing || tr.isUserEvent("undo") || tr.isUserEvent("redo")) continue;
              this.feedback += 1;
              if (this.feedback > 8) throw new Error("mirror feedback loop");
            }
          }),
        ],
      }),
      parent,
    });
    Object.defineProperty(view, "composing", { configurable: true, get: () => slot.ime.composing });
    slot.view = view;
  }

  /// A position in the view's document, drawn more often where edits
  /// collide: where the view's lag changes it, and at either end.
  at(view: EditorView): number {
    const length = view.state.doc.length;
    const lag = this.hub.lagOf(view);
    const roll = this.rand();
    if (lag !== null && roll < 0.35) {
      const points: number[] = [];
      lag.iterChangedRanges((fromA, toA) => points.push(fromA, toA));
      return this.pick(points);
    }
    if (roll < 0.45) return this.rand() < 0.5 ? 0 : length;
    return this.int(length + 1);
  }

  /// A deletable span of `text` near `at`: up to three characters that are
  /// not markers, or null.
  asciiSpan(text: string, at: number): [number, number] | null {
    let from = Math.min(at, text.length);
    while (from < text.length && isMarker(text.charCodeAt(from))) from += 1;
    let to = from;
    const most = 1 + this.int(3);
    while (to < text.length && to - from < most && !isMarker(text.charCodeAt(to))) to += 1;
    return to > from ? [from, to] : null;
  }

  /// A local step: T changes by it or not, and the queue grows by one
  /// exactly when it does.
  local(run: () => void): void {
    const before = this.hub.text();
    const length = queueOf(this.hub.replica()).length;
    run();
    if (this.hub.text() !== before) this.queued += 1;
    expect(queueOf(this.hub.replica()).length - length).toBe(this.hub.text() !== before ? 1 : 0);
  }

  dispatchLocal(view: EditorView, changes: ChangeSpec, userEvent: string): void {
    if (this.hub.lagOf(view) !== null) this.rebased += 1;
    this.local(() => view.dispatch({ changes, userEvent, annotations: person.of(true) }));
  }

  idle(): Slot[] {
    return this.slots.filter((s) => s.view !== null && s.composition === null);
  }

  step(): void {
    const roll = this.rand();
    if (roll < 0.22) this.typeOrDelete();
    else if (roll < 0.47) this.compose();
    else if (roll < 0.57) this.engine();
    else if (roll < 0.69) this.personWrite();
    else if (roll < 0.73) this.install();
    else if (roll < 0.8) this.destroyOrMount();
    else if (roll < 0.88) this.undoRedo();
  }

  typeOrDelete(): void {
    const idle = this.idle();
    if (idle.length === 0) return;
    const view = this.pick(idle).view!;
    const doc = view.state.doc.toString();
    if (this.rand() < 0.6) {
      const at = this.at(view);
      const text = this.ascii();
      this.log.push(`type ${JSON.stringify(text)} at ${at}`);
      this.dispatchLocal(view, { from: at, insert: text }, "input.type");
    } else {
      const span = this.asciiSpan(doc, this.at(view));
      if (span === null) return;
      this.log.push(`delete ${span}`);
      this.dispatchLocal(view, { from: span[0], to: span[1] }, "delete");
    }
  }

  compose(): void {
    const able = this.slots.filter((s) => s.composes && s.view !== null);
    if (able.length === 0) return;
    const slot = this.pick(able);
    const view = slot.view!;
    const c = slot.composition;
    if (c === null) {
      const at = this.at(view);
      const text = this.preedit();
      this.log.push(`compose start ${JSON.stringify(text)} at ${at}`);
      slot.ime.composing = true;
      this.dispatchLocal(view, { from: at, insert: text }, "input.type.compose");
      slot.composition = { from: at, to: at + text.length, phase: "composing" };
      return;
    }
    if (c.phase === "window") {
      this.finish(slot);
      return;
    }
    const roll = this.rand();
    if (roll < 0.4) {
      let text = this.preedit();
      while (text === view.state.sliceDoc(c.from, c.to)) text = this.preedit();
      this.log.push(`compose update ${JSON.stringify(text)}`);
      this.dispatchLocal(view, { from: c.from, to: c.to, insert: text }, "input.type.compose");
      c.to = c.from + text.length;
    } else if (roll < 0.7) {
      // The end, read at once.
      this.finish(slot);
      slot.ime.composing = false;
    } else {
      // The end, with CodeMirror still holding the commit for a while. A
      // pending iOS key is the one input flag nothing else in this page
      // reads or clears.
      this.log.push("compose end, read later");
      slot.ime.composing = false;
      inputOf(view).pendingIOSKey = { key: "Enter", keyCode: 13 };
      c.phase = "window";
    }
  }

  /// Commits or cancels the slot's preedit.
  finish(slot: Slot): void {
    const view = slot.view!;
    const c = slot.composition!;
    const commit = this.rand() < 0.7 ? this.commitText() : "";
    this.log.push(`compose ${commit === "" ? "cancel" : `commit ${JSON.stringify(commit)}`}`);
    this.dispatchLocal(view, { from: c.from, to: c.to, insert: commit }, "input.type.compose");
    for (const ch of commit) this.committed.set(ch, (this.committed.get(ch) ?? 0) + 1);
    if (c.phase === "window") inputOf(view).pendingIOSKey = undefined;
    slot.composition = null;
  }

  /// A peer's change over the server's text, rebased over the queue as the
  /// engine does it: one or two hunks, inserts and spans of plain text.
  engine(): void {
    const s = this.server.toString();
    const specs: { from: number; to: number; insert: string }[] = [];
    let at = 0;
    for (let hunks = 1 + this.int(2); hunks > 0 && at <= s.length; hunks -= 1) {
      const from = at + this.int(s.length - at + 1);
      if (this.rand() < 0.5) {
        specs.push({ from, to: from, insert: this.ascii() });
        at = from + 1;
      } else {
        const span = this.asciiSpan(s, from);
        if (span === null) break;
        specs.push({ from: span[0], to: span[1], insert: this.rand() < 0.5 ? "" : this.ascii() });
        at = span[1] + 1;
      }
    }
    if (specs.length === 0) return;
    const changes = ChangeSet.of(specs, s.length);
    const r = this.hub.replica();
    const tr = receiveUpdates(r.state, [{ changes, clientID: "peer" }]);
    this.server = changes.apply(this.server);
    this.log.push(`engine ${JSON.stringify(changes.toJSON())}`);
    const length = queueOf(r).length;
    this.hub.applyStep({ replica: { ...r, state: tr.state }, viewChange: tr.changes.empty ? null : tr.changes, outcome: "applied" });
    expect(this.hub.text()).toBe(tr.state.doc.toString());
    expect(queueOf(this.hub.replica())).toHaveLength(length);
  }

  personWrite(): void {
    const t = this.hub.text();
    let next: string;
    let deletes: boolean;
    if (this.rand() < 0.5) {
      deletes = true;
      const strip = this.rand() < 0.4;
      const span = this.asciiSpan(t, this.int(t.length + 1));
      if (strip) next = t.replace(/[ \t]+$/gm, "");
      else if (span !== null) next = t.slice(0, span[0]) + t.slice(span[1]);
      else return;
    } else {
      deletes = false;
      const at = this.int(t.length + 1);
      next = t.slice(0, at) + this.ascii() + t.slice(at);
    }
    if (next === t) return;
    const busy = this.hub.busy();
    this.log.push(`person ${deletes ? "delete" : "insert"} busy=${busy}`);
    const length = queueOf(this.hub.replica()).length;
    this.writing = true;
    const result = this.hub.personWrite(next);
    this.writing = false;
    if (busy && !deletes) {
      expect(result).toBe("refused");
      expect(this.hub.text()).toBe(t);
      expect(queueOf(this.hub.replica())).toHaveLength(length);
      return;
    }
    expect(result).toBe("applied");
    expect(this.hub.text()).toBe(next);
    this.queued += 1;
  }

  install(): void {
    const t = this.hub.text();
    const at = this.int(t.length + 1);
    const next = t.slice(0, at) + this.ascii() + t.slice(at);
    const busy = this.hub.busy();
    this.log.push(`install busy=${busy}`);
    this.writing = true;
    const result = this.hub.install(replicaOf(next, `reload-${++this.installs}`), BUDGET);
    this.writing = false;
    if (busy) {
      expect(result).toBe("refused");
      expect(this.hub.text()).toBe(t);
      return;
    }
    expect(result).toBe("applied");
    expect(this.hub.text()).toBe(next);
    this.server = Text.of(next.split("\n"));
    this.queued = 0;
    for (const slot of this.slots) if (slot.view) expect(undo(slot.view)).toBe(false);
  }

  destroyOrMount(): void {
    const slot = this.pick(this.slots);
    if (slot.view === null) {
      this.log.push(`mount ${this.slots.indexOf(slot)}`);
      this.mount(slot);
      expect(slot.view!.state.doc.toString()).toBe(this.hub.text());
    } else if (slot.composition === null) {
      this.log.push(`destroy ${this.slots.indexOf(slot)}`);
      slot.view.destroy();
      slot.view = null;
      slot.ime.composing = false;
    }
  }

  undoRedo(): void {
    const view = this.slots[0]!.view;
    if (view === null) return;
    const back = this.rand() < 0.6;
    this.log.push(back ? "undo" : "redo");
    this.local(() => void (back ? undo(view) : redo(view)));
  }

  async frames(): Promise<void> {
    for (let n = this.int(3); n > 0; n -= 1) await vi.advanceTimersByTimeAsync(17);
  }

  check(): void {
    const t = this.hub.text();
    expect(this.hub.replica()).toBeDefined();
    expect(replicaText(this.hub.replica())).toBe(t);
    for (const view of this.hub.views()) {
      const lag = this.hub.lagOf(view);
      expect(lag === null ? view.state.doc.toString() : lag.apply(view.state.doc).toString()).toBe(t);
    }
    expect(this.feedback).toBe(0);
    const queue = queueOf(this.hub.replica());
    expect(queue.map((u) => [u.client, u.seq])).toEqual(
      Array.from({ length: this.queued }, (_, i) => [this.hub.replica().clientId, i + 1]),
    );
    // Preedit text lives only inside a live composition.
    let open = 0;
    for (const slot of this.slots) if (slot.composition) open += slot.composition.to - slot.composition.from;
    let preedit = 0;
    const seen = new Map<string, number>();
    for (const ch of t) {
      if (isPreedit(ch.charCodeAt(0))) preedit += 1;
      if (isCommitted(ch.charCodeAt(0))) seen.set(ch, (seen.get(ch) ?? 0) + 1);
    }
    expect(preedit).toBe(open);
    expect(seen).toEqual(this.committed);
    expect(errors).not.toHaveBeenCalled();
  }

  /// Ends every composition and lets every lag release.
  async settle(): Promise<void> {
    for (const slot of this.slots) {
      if (slot.composition === null) continue;
      this.finish(slot);
      slot.ime.composing = false;
    }
    for (let i = 0; i < 6; i += 1) await vi.advanceTimersByTimeAsync(17);
    this.check();
    for (const view of this.hub.views()) {
      expect(this.hub.lagOf(view)).toBeNull();
      expect(view.state.doc.toString()).toBe(this.hub.text());
    }
    expect(this.hub.busy()).toBe(false);
  }

  destroy(): void {
    for (const slot of this.slots) slot.view?.destroy();
  }
}

function inputOf(view: EditorView): { pendingIOSKey: unknown } {
  return (view as unknown as { inputState: { pendingIOSKey: unknown } }).inputState;
}

describe("random schedules over three views", () => {
  for (const seed of SEEDS) {
    test(`seed ${seed}`, async () => {
      const s = new Schedule(seed);
      try {
        for (let i = 0; i < STEPS; i += 1) {
          s.step();
          await s.frames();
          s.check();
        }
        await s.settle();
      } catch (err) {
        throw new Error(`seed ${seed} after:\n${s.log.slice(-12).join("\n")}\n${String(err)}`, { cause: err });
      } finally {
        s.destroy();
      }
      // The schedule reached the cases it is for.
      expect(s.commits).toBeGreaterThan(5);
      expect(s.rebased).toBeGreaterThan(5);
    });
  }
});
