// @vitest-environment jsdom
//
// The hub at the last number: an edit moves numbering to a fresh allocator
// when the hub has one to give, and is held unnumbered in T when it has not,
// so no view's edit ever misses T. With input held, T is the numbered text
// plus that input, and every change the hub measures is over T.

import { ChangeSet, EditorState, type ChangeSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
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

/// `r` with `next - 1` numbers given out under its allocator, every one
/// landed: a page that has numbered that many edits before.
function numbered(r: Replica, next: number): Replica {
  const held = new Map(r.held);
  held.set(r.clientId, { minted: next - 1, sentUpTo: next - 1, landedUpTo: next - 1, landedEpoch: L1, inherited: false });
  return { ...r, nextSeq: next, held };
}

function attached(r: Replica): Replica {
  const hello = noteHello(beginAttach(r).replica, ["lineage"]).replica;
  return applyResume(hello, { type: "updates", version: 1, epoch: L1, updates: [] }).replica;
}

/// A hub over `text` whose allocator has given out its last number and has
/// nothing queued.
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

function seqs(r: Replica): [string, number][] {
  return queueOf(r).map((u) => [u.client, u.seq]);
}

/// Every view shows T.
function inStep(hub: Mirror, text: string): void {
  expect(hub.text()).toBe(text);
  for (const view of hub.views()) expect(view.state.doc.toString()).toBe(text);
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
  /// T `ZZYabc\ndef`: `Y` numbered at the last number and `ZZ` held behind
  /// it, the numbered text `Yabc\ndef`.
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
