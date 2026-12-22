// @vitest-environment jsdom
//
// The hub's revision and its `changed` sink: one bump for each change of the replica or of T, each followed by one call, made only once every view and the text sink already show the change.

import { ChangeSet, EditorState, type ChangeSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { createMirror, type Mirror, type MirrorOptions } from "./mirror";
import {
  applyResume,
  beginAttach,
  buildPushBatch,
  loadReplica,
  markRecoveryStored,
  markRetirementSpent,
  markSpent,
  noteDetached,
  noteHello,
  queueOf,
  receiveUpdates,
  restoreFromRecovery,
  serializeForRecovery,
  type Replica,
  type Step,
} from "./replica";
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const BUDGET = 1 << 21;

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

function replicaOf(text: string, client = "self"): Replica {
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

/// What the hub looked like at one `changed` call.
interface Seen {
  revision: number;
  text: string;
  replica: Replica;
  /// Every registered view's document.
  views: string[];
}

interface Watched {
  hub: Mirror;
  seen: Seen[];
  /// Every sink call in order, `text` and `changed` alike.
  calls: string[];
}

function watched(text: string): Watched {
  const seen: Seen[] = [];
  const calls: string[] = [];
  const hub: Mirror = createMirror(replicaOf(text), BUDGET, {
    text: (t) => calls.push(`text ${t}`),
    caret() {},
    changed: () => {
      calls.push("changed");
      seen.push({ revision: hub.revision(), text: hub.text(), replica: hub.replica(), views: hub.views().map((v) => v.state.doc.toString()) });
    },
  });
  return { hub, seen, calls };
}

function open(hub: Mirror): EditorView {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc: hub.text(), extensions: [hub.extension()] }), parent });
  views.push(view);
  return view;
}

/// The test seam on `composing`.
function composing(view: EditorView): void {
  Object.defineProperty(view, "composing", { configurable: true, get: () => true });
}

function type(view: EditorView, changes: ChangeSpec): void {
  view.dispatch({ changes, userEvent: "input.type" });
}

describe("an engine step", () => {
  test("that leaves T as it is still bumps once and calls changed once, with no text published", () => {
    const { hub, seen, calls } = watched("abc");
    open(hub);
    const step = beginAttach(hub.replica());
    expect(step.viewChange).toBeNull();

    hub.applyStep(step);

    expect(hub.revision()).toBe(1);
    expect(calls).toEqual(["changed"]);
    expect(seen).toEqual([{ revision: 1, text: "abc", replica: step.replica, views: ["abc"] }]);
  });

  test("that changes T calls changed after every view and the text sink show it", () => {
    const { hub, seen, calls } = watched("ab");
    open(hub);
    open(hub);
    const step: Step<string> = { replica: replicaOf("abX", "engine"), viewChange: ChangeSet.of({ from: 2, insert: "X" }, 2), outcome: "applied" };

    hub.applyStep(step);

    expect(calls).toEqual(["text abX", "changed"]);
    expect(seen).toEqual([{ revision: 1, text: "abX", replica: step.replica, views: ["abX", "abX"] }]);
  });

  test("into a composing view calls changed with the change held in its lag, the replica already the step's", () => {
    const { hub, seen } = watched("ab");
    const busy = open(hub);
    composing(busy);
    const step: Step<string> = { replica: replicaOf("Xab", "engine"), viewChange: ChangeSet.of({ from: 0, insert: "X" }, 2), outcome: "applied" };

    hub.applyStep(step);

    expect(seen).toEqual([{ revision: 1, text: "Xab", replica: step.replica, views: ["ab"] }]);
    expect(hub.lagOf(busy)?.apply(busy.state.doc).toString()).toBe("Xab");
  });

  test("each step counts, and a retired hub counts none", () => {
    const { hub, seen } = watched("abc");
    hub.applyStep(beginAttach(hub.replica()));
    hub.applyStep({ replica: hub.replica(), viewChange: null, outcome: "ignored" });
    expect(seen.map((s) => s.revision)).toEqual([1, 2]);

    hub.retire();
    hub.applyStep(beginAttach(hub.replica()));
    expect(hub.revision()).toBe(2);
    expect(seen).toHaveLength(2);
  });
});

describe("a view's own edits", () => {
  test("one update carrying several transactions bumps once, with changed after the last of them reached T and the other view", () => {
    const { hub, seen, calls } = watched("ab");
    const typing = open(hub);
    open(hub);
    const first = typing.state.update({ changes: { from: 0, insert: "1" }, userEvent: "input.type" });
    const second = first.state.update({ changes: { from: 3, insert: "2" }, userEvent: "input.type" });

    typing.update([first, second]);

    expect(calls).toEqual(["text 1ab2", "changed"]);
    expect(seen).toEqual([{ revision: 1, text: "1ab2", replica: hub.replica(), views: ["1ab2", "1ab2"] }]);
  });

  test("each typed update counts once; a selection, a hub dispatch into a sibling and an empty change count none", () => {
    const { hub, seen } = watched("ab");
    const typing = open(hub);
    open(hub);

    type(typing, { from: 2, insert: "c" });
    type(typing, { from: 3, insert: "d" });
    typing.dispatch({ selection: { anchor: 1 } });
    typing.dispatch({ changes: [] });

    expect(hub.text()).toBe("abcd");
    expect(seen.map((s) => [s.revision, s.text])).toEqual([[1, "abc"], [2, "abcd"]]);
  });
});

describe("a person's write", () => {
  test("with no view open bumps once per write", () => {
    const { hub, seen, calls } = watched("ab");

    expect(hub.personWrite("abc")).toBe("applied");
    expect(hub.personChange(ChangeSet.of({ from: 0, insert: "X" }, 3))).toBe("applied");

    expect(calls).toEqual(["text abc", "changed", "text Xabc", "changed"]);
    expect(seen.map((s) => [s.revision, s.text])).toEqual([[1, "abc"], [2, "Xabc"]]);
  });

  test("through the owner view bumps once, as that view's update", () => {
    const { hub, seen } = watched("ab");
    open(hub);
    open(hub);

    expect(hub.personWrite("abc")).toBe("applied");
    expect(hub.personChange(ChangeSet.of({ from: 0, insert: "X" }, 3))).toBe("applied");

    expect(seen).toEqual([
      { revision: 1, text: "abc", replica: expect.anything(), views: ["abc", "abc"] },
      { revision: 2, text: "Xabc", replica: hub.replica(), views: ["Xabc", "Xabc"] },
    ]);
  });

  test("a deletion beside a busy view is applied and counts once", () => {
    const { hub, seen } = watched("abc");
    composing(open(hub));

    expect(hub.personWrite("ab")).toBe("applied");

    expect(seen.map((s) => [s.revision, s.text])).toEqual([[1, "ab"]]);
  });

  test("that changes nothing or is refused counts none", () => {
    const { hub, seen } = watched("ab");
    expect(hub.personWrite("ab")).toBe("applied");
    expect(hub.personChange(ChangeSet.empty(2))).toBe("applied");
    composing(open(hub));
    expect(hub.personWrite("abc")).toBe("refused");
    expect(hub.personChange(ChangeSet.of({ from: 0, insert: "X" }, 2))).toBe("refused");

    expect(hub.revision()).toBe(0);
    expect(seen).toEqual([]);
  });
});

describe("an install", () => {
  test("bumps once, after every view holds the new text", () => {
    const { hub, seen, calls } = watched("ab");
    open(hub);
    open(hub);
    const next = replicaOf("xyz", "fresh");

    expect(hub.install(next, BUDGET)).toBe("applied");

    expect(calls).toEqual(["text xyz", "changed"]);
    expect(seen).toEqual([{ revision: 1, text: "xyz", replica: next, views: ["xyz", "xyz"] }]);
  });

  test("refused while a view is busy counts none", () => {
    const { hub, seen } = watched("ab");
    composing(open(hub));

    expect(hub.install(replicaOf("xyz", "fresh"), BUDGET)).toBe("refused");

    expect(hub.revision()).toBe(0);
    expect(seen).toEqual([]);
  });
});

test("a hub with no changed sink still counts its revisions", () => {
  const hub = createMirror(replicaOf("ab"), BUDGET, { text() {}, caret() {} });
  const view = open(hub);

  type(view, { from: 2, insert: "c" });
  hub.applyStep(beginAttach(hub.replica()));

  expect(hub.revision()).toBe(2);
});

describe("the content revision", () => {
  const L1 = "1".repeat(32);

  /// A replica attached at (L1, 1) on a server that numbers edits.
  function attachedOf(text: string): Replica {
    const r = loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: text,
      authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: BUDGET,
    }, "self");
    const at = noteHello(beginAttach(r).replica, ["lineage"]).replica;
    return applyResume(at, { type: "updates", version: 1, epoch: L1, updates: [] }).replica;
  }

  function hubOver(r: Replica, options: MirrorOptions = {}): Mirror {
    return createMirror(r, BUDGET, { text() {}, caret() {} }, options);
  }

  test("stays across attach bookkeeping, store and spent marks and a step that changes nothing, while the revision counts each", () => {
    const hub = hubOver(attachedOf("abc"));
    type(open(hub), { from: 3, insert: "d" });
    expect([hub.contentRevision(), hub.revision()]).toEqual([1, 1]);
    const steps: [(r: Replica) => Step<string>, string][] = [
      [(r) => beginAttach(r), "attaching"],
      [(r) => noteHello(r, ["lineage"]), "lineage"],
      [(r) => markRecoveryStored(r, r.revision), "stored"],
      [(r) => markSpent(r, { id: "self", upTo: 1 }), "marked"],
      [(r) => noteDetached(r), "detached"],
      [(r) => ({ replica: r, viewChange: null, outcome: "ignored" }), "ignored"],
    ];
    for (const [make, outcome] of steps) {
      const step = make(hub.replica());
      expect(step.outcome).toBe(outcome);
      hub.applyStep(step);
      expect(hub.contentRevision(), outcome).toBe(1);
    }
    expect(hub.revision()).toBe(1 + steps.length);
  });

  test("moves once for an echo that settles the queue with T unchanged", () => {
    const hub = hubOver(attachedOf("abc"));
    type(open(hub), { from: 3, insert: "d" });
    hub.applyStep(buildPushBatch(hub.replica(), OPEN_BOUNDS));
    const before = hub.contentRevision();
    const u = queueOf(hub.replica())[0]!;
    const echo = receiveUpdates(hub.replica(), { type: "updates", version: 1, epoch: L1, updates: [{ clientID: u.client, changes: u.changes.toJSON(), seq: u.seq }] });
    expect(echo.outcome).toBe("applied");
    hub.applyStep(echo);
    expect(queueOf(hub.replica())).toEqual([]);
    expect(hub.text()).toBe("abcd");
    expect(hub.contentRevision()).toBe(before + 1);
  });

  test("moves once for an install, even of an equal text", () => {
    const hub = hubOver(attachedOf("abc"));
    open(hub);
    expect(hub.install(replicaOf("abc", "fresh"), BUDGET)).toBe("applied");
    expect(hub.contentRevision()).toBe(1);
    expect(hub.install(replicaOf("abc", "fresh"), BUDGET)).toBe("applied");
    expect(hub.contentRevision()).toBe(2);
  });

  test("moves once for each edit held unnumbered", () => {
    const hub = hubOver(attachedOf("abc"), { numbering: () => false });
    const view = open(hub);
    type(view, { from: 3, insert: "d" });
    expect(hub.replica().heldInput).not.toBeNull();
    expect(hub.contentRevision()).toBe(1);
    type(view, { from: 4, insert: "e" });
    expect(hub.contentRevision()).toBe(2);
  });

  test("stays when a retirement is proved", () => {
    const restored = restoreFromRecovery(serializeForRecovery(attachedOf("abc")), "fresh", [{ id: "self", upTo: 3 }]);
    const hub = hubOver(attachedOf("abc"));
    expect(hub.install(restored, BUDGET)).toBe("applied");
    const before = hub.contentRevision();
    const proved = markRetirementSpent(hub.replica(), { id: "self", upTo: 3 });
    expect(proved.outcome).toBe("marked");
    hub.applyStep(proved);
    expect(hub.contentRevision()).toBe(before);
  });

  test("has moved by the time changed is called", () => {
    const at: number[] = [];
    const hub: Mirror = createMirror(attachedOf("abc"), BUDGET, { text() {}, caret() {}, changed: () => at.push(hub.contentRevision()) });
    type(open(hub), { from: 3, insert: "d" });
    hub.applyStep(beginAttach(hub.replica()));
    expect(at).toEqual([1, 1]);
  });
});
