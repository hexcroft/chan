// @vitest-environment jsdom
//
// The hub at the last number: an edit moves numbering to a fresh allocator when the hub has one to give, and is held unnumbered in T when it has not, so no view's edit ever misses T. With input held, T is the numbered text plus that input, and every change the hub measures is over T. While its host holds numbering every edit is held the same way. A whole text the person writes is numbered as one built update where a number can be given, and refused, with nothing changed, where none can.

import { ChangeSet, EditorState, type ChangeSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { undoDepth } from "@codemirror/commands";
import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { createMirror, type Mirror, type MirrorOptions } from "./mirror";
import {
  applyResume,
  beginAttach,
  loadReplica,
  MAX_SEQ,
  noteHello,
  numberHeldInput,
  queueOf,
  receiveUpdates,
  rekey,
  replicaText,
  type Replica,
} from "./replica";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const BUDGET = 1 << 21;
const L1 = "1".repeat(32);

let views: EditorView[] = [];
let errors: MockInstance<typeof console.error>;

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame", "Date"] });
  errors = vi.spyOn(console, "error");
});

afterEach(() => {
  for (const view of views.splice(0)) view.destroy();
  document.body.innerHTML = "";
  vi.useRealTimers();
  expect(errors).not.toHaveBeenCalled();
  errors.mockRestore();
});

function loaded(text: string): Replica {
  return loadReplica({
    workspaceWindow: true,
    draft: false,
    editableText: true,
    content: text,
    authorityEpoch: L1,
    authorityVersion: 1,
    mtimeNs: "100",
    maxEditableBytes: BUDGET,
  }, "c1");
}

/// `r` with `next - 1` numbers given out under its allocator, every one landed: a page that has numbered that many edits before.
function numbered(r: Replica, next: number): Replica {
  const held = new Map(r.held);
  held.set(r.clientId, { minted: next - 1, sentUpTo: next - 1, landedUpTo: next - 1, landedEpoch: L1, inherited: false });
  return { ...r, nextSeq: next, held };
}

function attached(r: Replica): Replica {
  const hello = noteHello(beginAttach(r).replica, ["lineage"]).replica;
  return applyResume(hello, { type: "updates", version: 1, epoch: L1, updates: [] }).replica;
}

/// A hub over `text` whose allocator has given out its last number and has nothing queued.
function atLimit(text: string, options: MirrorOptions = {}): Mirror {
  return createMirror(attached(numbered(loaded(text), MAX_SEQ)), BUDGET, { text() {}, caret() {} }, options);
}

function open(hub: Mirror): EditorView {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
  views.push(view);
  return view;
}

function type(view: EditorView, changes: ChangeSpec): void {
  view.dispatch({ changes, userEvent: "input.type" });
}

/// The test seam on `composing`.
function composing(view: EditorView): void {
  Object.defineProperty(view, "composing", { configurable: true, get: () => true });
}

function seqs(r: Replica): [string, number][] {
  return queueOf(r).map((u) => [u.client, u.seq]);
}

/// Every view shows T.
function inStep(hub: Mirror, text: string): void {
  expect(hub.text()).toBe(text);
  for (const view of hub.views()) expect(view.state.doc.toString()).toBe(text);
}

/// A check that what follows changes nothing: the same replica, the same counts, T, and every view's text and history.
function unchanged(hub: Mirror): () => void {
  const read = () => ({
    revision: hub.revision(), content: hub.contentRevision(), text: hub.text(),
    views: hub.views().map((v) => [v.state.doc.toString(), undoDepth(v.state)]),
  });
  const replica = hub.replica();
  const before = read();
  return () => {
    expect(hub.replica()).toBe(replica);
    expect(read()).toEqual(before);
  };
}

describe("a typed edit at the last number", () => {
  test("with a fresh id moves numbering to it and numbers the edit there, asking for one id only", () => {
    const freshClientId = vi.fn(() => "c2");
    const hub = atLimit("abc", { freshClientId });
    const view = open(hub);
    open(hub);

    type(view, { from: 3, insert: "d" });
    type(view, { from: 4, insert: "e" });

    inStep(hub, "abcde");
    expect(freshClientId).toHaveBeenCalledTimes(1);
    expect(hub.replica().clientId).toBe("c2");
    expect(seqs(hub.replica())).toEqual([["c2", 1], ["c2", 2]]);
    expect(hub.replica().heldInput).toBeNull();
    expect(hub.revision()).toBe(2);
  });

  test("without a fresh id is held unnumbered in T, and later edits join it", () => {
    const hub = atLimit("abc");
    const view = open(hub);
    open(hub);
    const before = hub.replica();

    type(view, { from: 3, insert: "d" });
    type(view, { from: 0, insert: "Z" });

    inStep(hub, "Zabcd");
    const r = hub.replica();
    expect(r.clientId).toBe("c1");
    expect(seqs(r)).toEqual([]);
    expect(r.heldInput?.apply(r.state.doc).toString()).toBe("Zabcd");
    expect(r.state.doc.toString()).toBe("abc");
    // A store records it: the copy's revision grows as for any held input.
    expect(r.revision).toBeGreaterThan(before.revision);
    expect(hub.revision()).toBe(2);
  });

  test("held without a fresh id is numbered as one update once an allocator takes over", () => {
    const hub = atLimit("abc");
    const view = open(hub);
    type(view, { from: 3, insert: "d" });
    type(view, { from: 4, insert: "e" });

    const rekeyed = rekey(hub.replica(), "c2");
    expect(rekeyed.outcome).toBe("rekeyed");
    const queued = numberHeldInput(rekeyed.replica);
    expect(queued.outcome).toBe("queued");
    hub.applyStep(queued);

    inStep(hub, "abcde");
    expect(seqs(hub.replica())).toEqual([["c2", 1]]);
    expect(queueOf(hub.replica())[0]!.changes.apply(hub.replica().synced!).toString()).toBe("abcde");
  });

  test("with a fresh id the replica already holds is held rather than lost", () => {
    const hub = atLimit("abc", { freshClientId: () => "c1" });
    const view = open(hub);

    type(view, { from: 0, insert: "x" });

    inStep(hub, "xabc");
    expect(hub.replica().clientId).toBe("c1");
    expect(replicaText(hub.replica())).toBe("xabc");
    expect(hub.replica().heldInput).not.toBeNull();
  });
});

describe("a person's write at the last number with no view open", () => {
  test("with a fresh id is numbered under it", () => {
    const hub = atLimit("abc", { freshClientId: () => "c2" });

    expect(hub.personWrite("abc!")).toBe("applied");

    expect(hub.text()).toBe("abc!");
    expect(seqs(hub.replica())).toEqual([["c2", 1]]);
  });

  test("without one is held in T", () => {
    const hub = atLimit("abc");

    expect(hub.personChange(ChangeSet.of({ from: 0, insert: "!" }, 3))).toBe("applied");

    expect(hub.text()).toBe("!abc");
    expect(hub.replica().heldInput).not.toBeNull();
  });
});

describe("with input held behind a queued edit", () => {
  /// T `ZZYabc\ndef`: `Y` numbered at the last number and `ZZ` held behind it, the numbered text `Yabc\ndef`.
  function holding(): { hub: Mirror; views: EditorView[] } {
    const hub = createMirror(attached(numbered(loaded("abc\ndef"), MAX_SEQ - 1)), BUDGET, { text() {}, caret() {} });
    const pair = [open(hub), open(hub)];
    type(pair[0]!, { from: 0, insert: "Y" });
    type(pair[0]!, { from: 0, insert: "ZZ" });
    expect(seqs(hub.replica())).toEqual([["c1", MAX_SEQ - 1]]);
    expect(hub.replica().state.doc.toString()).toBe("Yabc\ndef");
    inStep(hub, "ZZYabc\ndef");
    return { hub, views: pair };
  }

  test("a peer's step is narrowed over T and reaches every view whole", () => {
    const { hub } = holding();
    const peer = ChangeSet.of({ from: 4, to: 7, insert: "dEf" }, 7);
    const step = receiveUpdates(hub.replica(), { type: "updates", version: 1, epoch: L1, updates: [{ clientID: "p", changes: peer.toJSON() }] });
    expect(step.outcome).toBe("applied");

    hub.applyStep(step);

    inStep(hub, "ZZYabc\ndEf");
    expect(replicaText(hub.replica())).toBe("ZZYabc\ndEf");
  });

  test("a person's change is measured over T", () => {
    const { hub } = holding();

    expect(hub.personChange(ChangeSet.of({ from: 10, insert: "!" }, 10))).toBe("applied");
    expect(() => hub.personChange(ChangeSet.of({ from: 8, insert: "!" }, 8))).toThrow(RangeError);

    inStep(hub, "ZZYabc\ndef!");
  });
});

describe("a typed edit with a fresh id the host cannot give", () => {
  test("at the last number is held unnumbered, under no made-up allocator", () => {
    const freshClientId = vi.fn((): string | null => null);
    const hub = atLimit("abc", { freshClientId });
    const view = open(hub);
    open(hub);

    type(view, { from: 3, insert: "d" });

    inStep(hub, "abcd");
    expect(freshClientId).toHaveBeenCalledTimes(1);
    const r = hub.replica();
    expect(r.clientId).toBe("c1");
    expect([...r.held.keys()]).toEqual(["c1"]);
    expect(seqs(r)).toEqual([]);
    expect(r.heldInput?.apply(r.state.doc).toString()).toBe("abcd");
  });
});

describe("while the host holds numbering", () => {
  test("a typed edit is held unnumbered in every view, and numbered once, in order, when numbering returns", () => {
    let allowed = false;
    const hub = createMirror(attached(loaded("abc")), BUDGET, { text() {}, caret() {} }, { numbering: () => allowed });
    const view = open(hub);
    open(hub);

    type(view, { from: 3, insert: "d" });
    type(view, { from: 0, insert: "Z" });

    inStep(hub, "Zabcd");
    let r = hub.replica();
    expect(seqs(r)).toEqual([]);
    expect(r.state.doc.toString()).toBe("abc");
    expect(r.nextSeq).toBe(1);

    // Input typed once numbering returns joins what is held, so order is kept until the held input is numbered.
    allowed = true;
    type(view, { from: 5, insert: "!" });
    expect(seqs(hub.replica())).toEqual([]);
    const queued = numberHeldInput(hub.replica());
    expect(queued.outcome).toBe("queued");
    hub.applyStep(queued);
    r = hub.replica();
    expect(seqs(r)).toEqual([["c1", 1]]);
    expect(r.heldInput).toBeNull();
    expect(queueOf(r)[0]!.changes.apply(r.synced!).toString()).toBe("Zabcd!");
    expect(numberHeldInput(r).outcome).toBe("none");
    inStep(hub, "Zabcd!");

    type(view, { from: 6, insert: "?" });
    expect(seqs(hub.replica())).toEqual([["c1", 1], ["c1", 2]]);
  });

  test("a person's write is held as typing is", () => {
    const hub = createMirror(attached(loaded("abc")), BUDGET, { text() {}, caret() {} }, { numbering: () => false });

    expect(hub.personWrite("abc!")).toBe("applied");

    expect(hub.text()).toBe("abc!");
    expect(seqs(hub.replica())).toEqual([]);
    expect(hub.replica().heldInput).not.toBeNull();
  });

  test("a whole text the person writes is refused with nothing changed, and written again once numbering returns it is one built update that a peer's edit inside its lines cannot merge into", () => {
    let allowed = false;
    const hub = createMirror(attached(loaded("hello world")), BUDGET, { text() {}, caret() {} }, { numbering: () => allowed });
    open(hub);
    open(hub);
    const same = unchanged(hub);

    expect(hub.personBuiltWrite("goodbye world")).toBe("refused");

    same();
    allowed = true;
    expect(hub.personBuiltWrite("goodbye world")).toBe("applied");
    inStep(hub, "goodbye world");
    expect(queueOf(hub.replica()).map((u) => [u.client, u.seq, u.built])).toEqual([["c1", 1, true]]);
    // A peer turns "hello" into "help" meanwhile: the line the write replaced asks rather than merging.
    const peer = ChangeSet.of({ from: 3, to: 5, insert: "p" }, 11).toJSON();
    hub.applyStep(receiveUpdates(hub.replica(), { type: "updates", version: 1, epoch: L1, updates: [{ clientID: "p", changes: peer }] }));
    expect([hub.replica().question?.why, hub.text()]).toEqual(["combine", "goodbye world"]);
  });
});

describe("a whole text written by the person", () => {
  test("through the owner view is numbered as one built update after the queue", () => {
    const hub = createMirror(attached(loaded("a\nb\nc")), BUDGET, { text() {}, caret() {} });
    const view = open(hub);
    open(hub);
    type(view, { from: 5, insert: "X" });

    expect(hub.personBuiltWrite("A\nb\nZ")).toBe("applied");

    inStep(hub, "A\nb\nZ");
    const queue = queueOf(hub.replica());
    expect(queue.map((u) => [u.client, u.seq, u.built])).toEqual([["c1", 1, false], ["c1", 2, true]]);
    expect(queue[1]!.changes.apply(queue[0]!.changes.apply(hub.replica().synced!)).toString()).toBe("A\nb\nZ");
  });

  test("with no view open is numbered as one built update", () => {
    const hub = createMirror(attached(loaded("abc")), BUDGET, { text() {}, caret() {} });

    expect(hub.personBuiltWrite("xyz")).toBe("applied");

    expect(hub.text()).toBe("xyz");
    expect(queueOf(hub.replica()).map((u) => [u.client, u.seq, u.built])).toEqual([["c1", 1, true]]);
  });

  test("at the last number moves to a fresh id only with nothing queued, asking for one only then", () => {
    const below = vi.fn(() => "c9");
    const plain = createMirror(attached(loaded("abc")), BUDGET, { text() {}, caret() {} }, { freshClientId: below });
    expect(plain.personBuiltWrite("xyz")).toBe("applied");
    expect(below).not.toHaveBeenCalled();

    const freshClientId = vi.fn(() => "c2");
    const hub = atLimit("abc", { freshClientId });
    expect(hub.personBuiltWrite("xyz")).toBe("applied");
    expect(freshClientId).toHaveBeenCalledTimes(1);
    expect(hub.replica().clientId).toBe("c2");
    expect(queueOf(hub.replica()).map((u) => [u.client, u.seq, u.built])).toEqual([["c2", 1, true]]);
  });

  test("at the last number with no fresh id, one the replica already holds, or a queued run, is refused with nothing changed", () => {
    for (const fresh of [null, "c1"]) {
      const hub = atLimit("abc", { freshClientId: () => fresh });
      open(hub);
      const same = unchanged(hub);
      expect(hub.personBuiltWrite("xyz"), String(fresh)).toBe("refused");
      same();
    }

    const freshClientId = vi.fn(() => "c2");
    const hub = createMirror(attached(numbered(loaded("abc"), MAX_SEQ - 1)), BUDGET, { text() {}, caret() {} }, { freshClientId });
    const view = open(hub);
    type(view, { from: 3, insert: "Y" });
    expect(seqs(hub.replica())).toEqual([["c1", MAX_SEQ - 1]]);
    const same = unchanged(hub);
    expect(hub.personBuiltWrite("xyz")).toBe("refused");
    same();
    expect(freshClientId).not.toHaveBeenCalled();
  });

  test("at the last number is refused with nothing changed while the fresh id it was given may not number yet, and is one built update under that id once it may", () => {
    for (const withView of [true, false]) {
      // A host whose fresh allocator is the page's only once its lock is granted: asking for one moves the host onto it, numbering is held until the grant, and every later ask answers the same id.
      let moved = false;
      let granted = false;
      const asked = vi.fn(() => {
        moved = true;
        return "c2";
      });
      const hub = atLimit("abc", { freshClientId: asked, numbering: () => !moved || granted });
      if (withView) open(hub);
      const same = unchanged(hub);
      expect(hub.personBuiltWrite("xyz"), `view: ${withView}`).toBe("refused");
      same();
      expect([hub.replica().heldInput, hub.replica().clientId, asked.mock.calls.length]).toEqual([null, "c1", 1]);

      granted = true;
      expect(hub.personBuiltWrite("xyz")).toBe("applied");
      inStep(hub, "xyz");
      expect([hub.replica().heldInput, hub.replica().clientId]).toEqual([null, "c2"]);
      expect(queueOf(hub.replica()).map((u) => [u.client, u.seq, u.built])).toEqual([["c2", 1, true]]);
    }
  });

  test("is refused as personWrite is while a view composes, unless it only deletes", () => {
    const hub = createMirror(attached(loaded("abc")), BUDGET, { text() {}, caret() {} });
    composing(open(hub));

    expect(hub.personBuiltWrite("abcX")).toBe("refused");
    expect(hub.text()).toBe("abc");
    expect(hub.personBuiltWrite("ab")).toBe("applied");

    expect(hub.text()).toBe("ab");
    expect(queueOf(hub.replica()).map((u) => [u.client, u.seq, u.built])).toEqual([["c1", 1, true]]);
  });
});
