// @vitest-environment jsdom
//
// Writes that meet a live preedit: person writes, file installs and engine
// steps, each checked by the exact text after the composition commits and
// after it is cancelled.

import { history, historyField, undo } from "@codemirror/commands";
import { ChangeSet, EditorState, type ChangeSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { pendingTimers } from "../../__tests__/fakeTimers";
import { removeTrailingWhitespace, stripTrailingWhitespaceText, trailingWhitespaceChange } from "../../editor/tools";
import { deletesOnly, lineChange } from "./lines";
import { createMirror, type Mirror } from "./mirror";
import {
  applyReset,
  beginAttach,
  buildPushBatch,
  loadReplica,
  noteDetached,
  noteHello,
  queueOf,
  receiveUpdates,
  type Replica,
  type Step,
} from "./replica";
import type { UpdateJson } from "./wire";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const J = "\u65e5\u672c";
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

function newHub(text: string): { hub: Mirror; texts: string[] } {
  const texts: string[] = [];
  const hub = createMirror(replicaOf(text), BUDGET, { text: (t) => texts.push(t), caret() {} });
  return { hub, texts };
}

function open(hub: Mirror, withHistory = true): EditorView {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({
    state: EditorState.create({ doc: hub.text(), extensions: [withHistory ? history() : [], hub.extension()] }),
    parent,
  });
  views.push(view);
  return view;
}

/// The test seam on `composing`.
function seam(view: EditorView): { composing: boolean } {
  const state = { composing: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => state.composing });
  return state;
}

function edit(view: EditorView, changes: ChangeSpec, userEvent = "input.type"): void {
  view.dispatch({ changes, userEvent });
}

/// An engine step to `text`, carrying `viewChange` as the engine built it.
function stepTo(text: string, viewChange: ChangeSet): Step<string> {
  return { replica: replicaOf(text, "engine"), viewChange, outcome: "applied" };
}

async function release(): Promise<void> {
  for (let i = 0; i < 3; i += 1) await vi.advanceTimersByTimeAsync(17);
}

function expectInStep(hub: Mirror, text: string): void {
  expect(hub.text()).toBe(text);
  for (const view of hub.views()) {
    expect(view.state.doc.toString()).toBe(text);
    expect(hub.lagOf(view)).toBeNull();
  }
}

/// A sibling in step and a view composing `nih` into `text` at `at`.
function composeInto(text: string, at: number): { hub: Mirror; composing: EditorView; ime: { composing: boolean } } {
  const { hub } = newHub(text);
  open(hub);
  const composing = open(hub);
  const ime = seam(composing);
  ime.composing = true;
  edit(composing, { from: at, insert: "nih" }, "input.type.compose");
  return { hub, composing, ime };
}

/// The IME's end: the preedit at `from` replaced by `commit`.
async function end(v: { hub: Mirror; composing: EditorView; ime: { composing: boolean } }, from: number, to: number, commit: string): Promise<void> {
  edit(v.composing, { from, to, insert: commit }, "input.type.compose");
  v.ime.composing = false;
  await release();
}

const WRITES: Array<[string, (hub: Mirror) => void, string, string]> = [
  [
    "a trailing-whitespace strip is held and rebased",
    (hub) => expect(hub.personWrite(stripTrailingWhitespaceText(hub.text()))).toBe("applied"),
    `a${J}b`,
    "ab",
  ],
  ["a restore to another text is refused", (hub) => expect(hub.personWrite("xyz")).toBe("refused"), `a${J}b `, "ab "],
  [
    "a file reseed is refused",
    (hub) => expect(hub.install(replicaOf("xyz"), BUDGET)).toBe("refused"),
    `a${J}b `,
    "ab ",
  ],
  [
    "an engine reset to Zanihb is narrowed to its insert",
    (hub) => hub.applyStep(stepTo("Zanihb ", lineChange("anihb ", "Zanihb "))),
    `Za${J}b `,
    "Zab ",
  ],
];

describe("writes over a preedit in `ab `", () => {
  for (const [name, write, committed, cancelled] of WRITES) {
    for (const [ending, commit, expected] of [["commit", J, committed], ["cancel", "", cancelled]] as const) {
      test(`${name}: ${ending} gives ${JSON.stringify(expected)}`, async () => {
        const v = composeInto("ab ", 1);
        expect(v.hub.text()).toBe("anihb ");
        write(v.hub);
        await vi.advanceTimersByTimeAsync(17);
        const lag = v.hub.lagOf(v.composing);
        if (lag !== null) expect(lag.apply(v.composing.state.doc).toString()).toBe(v.hub.text());
        await end(v, 1, 4, commit);
        expectInStep(v.hub, expected);
      });
    }
  }

  test("a reset that rewrites the preedit's own characters lands the commit beside its replacement", async () => {
    for (const [commit, expected] of [[J, `aX${J}b `], ["", "aXb "]] as const) {
      const v = composeInto("ab ", 1);
      v.hub.applyStep(stepTo("aXb ", lineChange("anihb ", "aXb ")));
      await end(v, 1, 4, commit);
      expectInStep(v.hub, expected);
      expect(v.hub.text().split("nih")).toHaveLength(1);
      expect(v.hub.text().split(J).length).toBeLessThanOrEqual(2);
    }
  });
});

describe("a strip over several lines with the preedit in the last", () => {
  const CASES: Array<[string, string, string]> = [
    ["  \n\nab ", "\n\na", "b"],
    ["x \nx\nab ", "x\nx\na", "b"],
    ["- \n-\nab ", "-\n-\na", "b"],
  ];
  for (const [text, head, tail] of CASES) {
    for (const [ending, commit] of [["commit", J], ["cancel", ""]] as const) {
      test(`${JSON.stringify(text)}: ${ending}`, async () => {
        const at = text.lastIndexOf("a") + 1;
        const v = composeInto(text, at);
        const before = v.hub.text();

        // The ranges the in-editor command removes over the same text.
        const scratch = new EditorView({ state: EditorState.create({ doc: before }) });
        let removed: ChangeSet | null = null;
        scratch.dispatch = ((tr: { changes: ChangeSpec }) => {
          removed = ChangeSet.of(tr.changes, before.length);
        }) as unknown as EditorView["dispatch"];
        expect(removeTrailingWhitespace(scratch)).toBe(true);
        scratch.destroy();

        expect(v.hub.personWrite(stripTrailingWhitespaceText(before))).toBe("applied");
        const applied = queueOf(v.hub.replica()).at(-1)!.changes;
        expect(deletesOnly(applied)).toBe(true);
        expect(applied.toJSON()).toEqual(removed!.toJSON());

        await end(v, at, at + 3, commit);
        expectInStep(v.hub, `${head}${commit}${tail}`);
      });
    }
  }
});

describe("an engine step with two hunks around a preedit", () => {
  for (const [ending, commit, expected] of [
    ["commit", J, `hellZZ${J}rld composition line`],
    ["cancel", "", "hellZZrld composition line"],
  ] as const) {
    test(`is narrowed hunk by hunk: ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const v = composeInto("hello world composition line", 6);
      expect(v.hub.text()).toBe("hello nihworld composition line");
      // The server's "o wo" -> "ZZ", rebased over the queued preedit.
      const change = ChangeSet.of([{ from: 4, to: 6, insert: "ZZ" }, { from: 9, to: 11 }], 31);
      v.hub.applyStep(stepTo("hellZZnihrld composition line", change));
      expect(v.hub.text()).toBe("hellZZnihrld composition line");

      edit(v.composing, { from: 9, insert: "o" }, "input.type.compose");
      expect(v.hub.text()).toBe("hellZZnihorld composition line");
      await end(v, 6, 10, commit);
      expectInStep(v.hub, expected);
    });
  }

  // One hunk inserts the preedit's text before it, so the whole new text
  // holds that text twice and tells no occurrence apart; hunk by hunk, the
  // preedit lies in neither hunk and is never touched.
  for (const [ending, commit, expected] of [
    ["commit", J, `nihx ${J}z`],
    ["cancel", "", "nihx z"],
  ] as const) {
    test(`that also inserts the preedit's text elsewhere keeps the preedit in place: ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const v = composeInto("x y", 2);
      expect(v.hub.text()).toBe("x nihy");
      v.hub.applyStep(stepTo("nihx nihz", ChangeSet.of([{ from: 0, insert: "nih" }, { from: 5, to: 6, insert: "z" }], 6)));
      expect(v.hub.text()).toBe("nihx nihz");

      await end(v, 2, 5, commit);
      expectInStep(v.hub, expected);
    });
  }
});

describe("person writes", () => {
  const lf = (text: string): string => text.replace(/\r\n?/g, "\n");

  test("a restore of the same text with CRLF breaks, normalized, changes nothing", () => {
    const { hub, texts } = newHub("line1\nline2");
    const view = open(hub);
    expect(hub.personWrite(lf("line1\r\nline2"))).toBe("applied");
    expectInStep(hub, "line1\nline2");
    expect(queueOf(hub.replica())).toHaveLength(0);
    expect(texts).toEqual([]);
    expect(undo(view)).toBe(false);
  });

  test("a restore with CRLF breaks, normalized, gives the exact text", () => {
    const { hub } = newHub("a\nc");
    open(hub);
    expect(hub.personWrite(lf("a\r\nb\r\nc"))).toBe("applied");
    expectInStep(hub, "a\nb\nc");
  });

  test("a text with a carriage return throws", () => {
    const { hub } = newHub("a\nc");
    open(hub);
    expect(() => hub.personWrite("a\r\nb\r\nc")).toThrow(TypeError);
    expectInStep(hub, "a\nc");
  });

  test("with no view busy, a write is an ordinary edit of the owner view, in its history", () => {
    const { hub, texts } = newHub("one two ");
    const other = open(hub);
    const owner = open(hub);
    expect(hub.personWrite("one two")).toBe("applied");
    expectInStep(hub, "one two");
    expect(texts).toEqual(["one two"]);
    expect(queueOf(hub.replica())).toHaveLength(1);
    expect(undo(other)).toBe(false);
    expect(undo(owner)).toBe(true);
    expectInStep(hub, "one two ");
  });

  test("with no view, a write goes to the replica and is published", () => {
    const { hub, texts } = newHub("a,b\n");
    expect(hub.personWrite("a,c\n")).toBe("applied");
    expect(hub.text()).toBe("a,c\n");
    expect(texts).toEqual(["a,c\n"]);
    expect(queueOf(hub.replica()).map((u) => u.changes.toJSON())).toEqual([[2, [1, "c"], 1]]);
  });

  test("while a view composes, a write that inserts changes nothing", async () => {
    const v = composeInto("ab ", 1);
    const queued = queueOf(v.hub.replica()).length;
    expect(v.hub.personWrite("anihb x")).toBe("refused");
    expect(v.hub.text()).toBe("anihb ");
    expect(queueOf(v.hub.replica())).toHaveLength(queued);
    expect(v.hub.lagOf(v.composing)).toBeNull();
    await end(v, 1, 4, J);
    expectInStep(v.hub, `a${J}b `);
  });
});

describe("file installs", () => {
  test("each install empties every view's history, the second as the first", () => {
    const { hub, texts } = newHub("foo bar");
    const view = open(hub);
    const fresh = replicaOf("foo bar", "reload");

    edit(view, { from: 4, to: 7 });
    expect(hub.text()).toBe("foo ");
    expect(hub.install(fresh, 100)).toBe("applied");
    expect(hub.budget).toBe(100);
    expect(hub.replica()).toBe(fresh);
    expectInStep(hub, "foo bar");
    expect(undo(view)).toBe(false);
    expectInStep(hub, "foo bar");

    edit(view, { from: 4, to: 7 });
    expect(hub.install(replicaOf("foo bar", "reload-2"), 200)).toBe("applied");
    expectInStep(hub, "foo bar");
    expect(undo(view)).toBe(false);
    expectInStep(hub, "foo bar");
    expect(texts.at(-1)).toBe("foo bar");
  });

  test("an install narrows its change and keeps each view's caret mapped", () => {
    const { hub } = newHub("alpha\nbeta\n");
    const view = open(hub);
    view.dispatch({ selection: { anchor: 8 } });
    expect(hub.install(replicaOf("alpha\nXbeta\n", "reload"), BUDGET)).toBe("applied");
    expectInStep(hub, "alpha\nXbeta\n");
    expect(view.state.selection.main.head).toBe(9);
  });

  test("a view without history gets none from an install", () => {
    const { hub } = newHub("a");
    const view = open(hub, false);
    expect(hub.install(replicaOf("ab", "reload"), BUDGET)).toBe("applied");
    expectInStep(hub, "ab");
    expect(view.state.field(historyField, false)).toBeUndefined();
  });
});

type Composing = { hub: Mirror; composing: EditorView; ime: { composing: boolean } };

/// A hub on `text` (`ab` by default) attached to its server, a view
/// composing `preedit` at 1, and that preedit pushed: T is `anihb` by
/// default.
function pushed(preedit = "nih", text = "ab"): { v: Composing; updates: UpdateJson[] } {
  const { hub } = newHub(text);
  hub.applyStep(beginAttach(hub.replica()));
  hub.applyStep(noteHello(hub.replica(), ["lineage"]));
  hub.applyStep(applyReset(hub.replica(), { type: "snapshot", epoch: "L", version: 0, reset: "first", landed: 0, doc: text }));
  const composing = open(hub);
  const ime = seam(composing);
  ime.composing = true;
  edit(composing, { from: 1, insert: preedit }, "input.type.compose");
  const sent = buildPushBatch(hub.replica());
  expect(sent.batch?.updates).toHaveLength(1);
  hub.applyStep(sent);
  return { v: { hub, composing, ime }, updates: sent.batch!.updates };
}

/// Another view on `hub` composing `text` at `at`, that preedit pushed and
/// echoed.
function composedElsewhere(hub: Mirror, at: number, text: string): Composing {
  const composing = open(hub);
  const ime = seam(composing);
  ime.composing = true;
  edit(composing, { from: at, insert: text }, "input.type.compose");
  const sent = buildPushBatch(hub.replica());
  expect(sent.batch?.updates).toHaveLength(1);
  hub.applyStep(sent);
  echo(hub, sent.batch!.updates);
  return { hub, composing, ime };
}

/// The server's echo of pushed `updates`: the queue empties.
function echo(hub: Mirror, updates: UpdateJson[]): void {
  hub.applyStep(receiveUpdates(hub.replica(), { type: "updates", epoch: "L", version: hub.replica().base!.version, updates }));
  expect(queueOf(hub.replica())).toHaveLength(0);
}

/// A peer's `changes` to the server's text, in a live frame at the version
/// the replica stands on.
function peerUpdate(hub: Mirror, changes: ChangeSet): void {
  const step = receiveUpdates(hub.replica(), {
    type: "updates",
    epoch: "L",
    version: hub.replica().base!.version,
    updates: [{ clientID: "$disk", changes: changes.toJSON() }],
  });
  expect(step.outcome).toBe("applied");
  hub.applyStep(step);
}

/// A reattach answered by a gap snapshot of `doc` that says every update
/// pushed landed.
function gapSnapshot(hub: Mirror, doc: string): void {
  const r = hub.replica();
  const version = r.base!.version + 515;
  const landed = r.held.get(r.clientId)!.sentUpTo;
  hub.applyStep(noteDetached(hub.replica()));
  hub.applyStep(beginAttach(hub.replica()));
  hub.applyStep(noteHello(hub.replica(), ["lineage"]));
  const reset = applyReset(hub.replica(), { type: "snapshot", epoch: "L", version, reset: "gap", landed, doc });
  expect(reset.outcome).toBe("adopted");
  hub.applyStep(reset);
}

/// The ways a peer's insertion of `text` at `at` into the pushed `anihb`
/// reaches the hub.
const PEER_INSERTS: Array<[string, (v: Composing, updates: UpdateJson[], at: number, text: string) => void]> = [
  [
    "a peer's whole-line update after the echo",
    (v, updates, at, text) => {
      echo(v.hub, updates);
      const t = v.hub.text();
      peerUpdate(v.hub, lineChange(t, t.slice(0, at) + text + t.slice(at)));
    },
  ],
  [
    "a gap snapshot with the echo lost",
    (v, _updates, at, text) => {
      const t = v.hub.text();
      gapSnapshot(v.hub, t.slice(0, at) + text + t.slice(at));
    },
  ],
  [
    "a peer's insert after the echo",
    (v, updates, at, text) => {
      echo(v.hub, updates);
      peerUpdate(v.hub, ChangeSet.of({ from: at, insert: text }, v.hub.text().length));
    },
  ],
];

/// The ways a peer's later change of the line to `line` reaches the hub.
const PEER_LINES: Array<[string, (hub: Mirror, line: string) => void]> = [
  ["a peer's whole-line update", (hub, line) => peerUpdate(hub, lineChange(hub.text(), line))],
  ["a gap snapshot", (hub, line) => gapSnapshot(hub, line)],
];

describe("a preedit the server holds, then its line replaced whole", () => {
  const ARRIVALS: Array<[string, (v: Composing, updates: UpdateJson[], line: string) => void]> = [
    [
      "after its echo, a peer's whole-line update",
      (v, updates, line) => {
        v.hub.applyStep(receiveUpdates(v.hub.replica(), { type: "updates", epoch: "L", version: 0, updates }));
        expect(queueOf(v.hub.replica())).toHaveLength(0);
        v.hub.applyStep(receiveUpdates(v.hub.replica(), {
          type: "updates",
          epoch: "L",
          version: 1,
          updates: [{ clientID: "$disk", changes: [[5, line]] }],
        }));
      },
    ],
    [
      "with its echo lost, a gap snapshot that says it landed",
      (v, _updates, line) => {
        v.hub.applyStep(noteDetached(v.hub.replica()));
        v.hub.applyStep(beginAttach(v.hub.replica()));
        v.hub.applyStep(noteHello(v.hub.replica(), ["lineage"]));
        const reset = applyReset(v.hub.replica(), { type: "snapshot", epoch: "L", version: 515, reset: "gap", landed: 1, doc: line });
        expect(reset.outcome).toBe("adopted");
        v.hub.applyStep(reset);
      },
    ],
  ];

  for (const [arrival, arrive] of ARRIVALS) {
    // `Zanihb` changes only the line's start; `ZanihbX` changes both ends,
    // so the line's one hunk holds the preedit.
    for (const right of ["", "X"]) {
      for (const [ending, commit] of [["commit", J], ["cancel", ""]] as const) {
        test(`${arrival} to Zanihb${right} keeps the preedit in place: ${ending} gives Za${commit === "" ? "" : "<J>"}b${right}`, async () => {
          const { v, updates } = pushed();
          arrive(v, updates, `Zanihb${right}`);
          expect(v.hub.text()).toBe(`Zanihb${right}`);
          const lag = v.hub.lagOf(v.composing);
          expect(lag?.toJSON()).toEqual(right === "" ? [[0, "Z"], 5] : [[0, "Z"], 5, [0, "X"]]);
          await end(v, 1, 4, commit);
          expectInStep(v.hub, `Za${commit}b${right}`);
        });
      }
    }

    // `anXihb` only inserts inside the preedit and deletes none of it, so
    // the preedit is not replaced: the insertion stays and the end lands
    // over the preedit alone.
    for (const [ending, commit, expected] of [["commit", J, `a${J}Xb`], ["cancel", "", "aXb"]] as const) {
      test(`${arrival} to anXihb keeps the insertion inside the preedit: ${ending} gives ${JSON.stringify(expected)}`, async () => {
        const { v, updates } = pushed();
        arrive(v, updates, "anXihb");
        expect(v.hub.text()).toBe("anXihb");
        expect(v.hub.lagOf(v.composing)?.toJSON()).toEqual([2, [0, "X"], 3]);
        await end(v, 1, 4, commit);
        expectInStep(v.hub, expected);
      });
    }
  }
});

describe("two compositions side by side in two views, then their line replaced whole", () => {
  // `nih` composed in one view and `ka` right after it in another give
  // `anihkab`. `ZaXkabY` holds `ka` once and `nih` not at all, so `ka` is
  // kept in place and only `nih` is replaced.
  for (const [ending, commit, expected] of [["commit", "KA", "ZaXKAbY"], ["cancel", "", "ZaXbY"]] as const) {
    test(`the second keeps its own text: its ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const { hub } = newHub("ab");
      const first = open(hub);
      const second = open(hub);
      const firstIme = seam(first);
      const secondIme = seam(second);
      firstIme.composing = true;
      edit(first, { from: 1, insert: "nih" }, "input.type.compose");
      secondIme.composing = true;
      edit(second, { from: 4, insert: "ka" }, "input.type.compose");
      expect(hub.text()).toBe("anihkab");

      hub.applyStep(stepTo("ZaXkabY", lineChange("anihkab", "ZaXkabY")));
      expect(hub.text()).toBe("ZaXkabY");
      expect(hub.lagOf(second)?.toJSON()).toEqual([[4, "ZaX"], 3, [0, "Y"]]);

      await end({ hub, composing: second, ime: secondIme }, 4, 6, commit);
      expect(hub.text()).toBe(expected);
      // The first view's cancel removes nothing more: the update replaced
      // its preedit.
      await end({ hub, composing: first, ime: firstIme }, 1, 4, "");
      expectInStep(hub, expected);
    });
  }
});

describe("a peer's text inside a live preedit, changed again", () => {
  // The peer's `X` between `n` and `ih` is not the composition's. A later
  // change to it, turning it into `Q` or taking it out as the line changes
  // at both ends, leaves `n` and `ih` where they are, so the composition's
  // end replaces them alone.
  const LATER: Array<[string, string, string]> = [
    ["anQihb", `a${J}Qb`, "aQb"],
    ["ZanihbY", `Za${J}bY`, "ZabY"],
  ];
  for (const [first, insert] of PEER_INSERTS) {
    for (const [then, change] of PEER_LINES) {
      for (const [line, committed, cancelled] of LATER) {
        for (const [ending, commit, expected] of [["commit", J, committed], ["cancel", "", cancelled]] as const) {
          test(`X put there by ${first}, then ${line} by ${then}, leaves the composition's characters alone: ${ending} gives ${JSON.stringify(expected)}`, async () => {
            const { v, updates } = pushed();
            insert(v, updates, 2, "X");
            expect(v.hub.text()).toBe("anXihb");
            change(v.hub, line);
            expect(v.hub.text()).toBe(line);
            await end(v, 1, 4, commit);
            expectInStep(v.hub, expected);
          });
        }
      }
    }
  }
});

describe("a strip of a peer's whitespace inside a live preedit", () => {
  // The peer's ` \n` between `n` and `ih` is not the composition's, so its
  // space is the file's trailing whitespace and the strip may delete it.
  for (const [first, insert] of PEER_INSERTS) {
    for (const [ending, commit] of [["commit", J], ["cancel", ""]] as const) {
      test(`after ${first} puts a space and a line break there, applies and keeps the composition: ${ending} gives ${JSON.stringify(`a${commit}\nb`)}`, async () => {
        const { v, updates } = pushed();
        insert(v, updates, 2, " \n");
        expect(v.hub.text()).toBe("an \nihb");
        expect(v.hub.personChange(trailingWhitespaceChange(v.hub.text()))).toBe("applied");
        expect(v.hub.text()).toBe("an\nihb");
        await end(v, 1, 4, commit);
        expectInStep(v.hub, `a${commit}\nb`);
      });
    }
  }
});

describe("a composition inside another view's preedit, then their line replaced whole", () => {
  // `ka` composed in a second view between `n` and `ih` of the first view's
  // `nih` gives `ankaihb`. The update replaces `ka` with `X`, which is
  // neither composition's, so the first view's end replaces `n` and `ih`
  // alone.
  for (const [ending, commit, expected] of [["commit", J, `a${J}Xb`], ["cancel", "", "aXb"]] as const) {
    test(`after the second view's cancel, the first view's ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const { hub } = newHub("ab");
      const first = open(hub);
      const second = open(hub);
      const firstIme = seam(first);
      const secondIme = seam(second);
      firstIme.composing = true;
      edit(first, { from: 1, insert: "nih" }, "input.type.compose");
      secondIme.composing = true;
      edit(second, { from: 2, insert: "ka" }, "input.type.compose");
      expect(hub.text()).toBe("ankaihb");

      hub.applyStep(stepTo("anXihb", lineChange("ankaihb", "anXihb")));
      expect(hub.text()).toBe("anXihb");

      await end({ hub, composing: second, ime: secondIme }, 2, 4, "");
      expect(hub.text()).toBe("anXihb");
      await end({ hub, composing: first, ime: firstIme }, 1, 4, commit);
      expectInStep(hub, expected);
    });
  }
});

describe("an engine step that changes text another writer put inside or beside a live preedit", () => {
  for (const [ending, commit, expected] of [["commit", J, `a${J}Qb`], ["cancel", "", "aQb"]] as const) {
    test(`text another view types inside the preedit, changed again, leaves the composition alone: ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const v = composeInto("ab", 1);
      const sibling = v.hub.views()[0]!;
      edit(sibling, { from: 2, insert: "X" });
      expect(v.hub.text()).toBe("anXihb");
      v.hub.applyStep(stepTo("anQihb", lineChange("anXihb", "anQihb")));
      expect(v.hub.text()).toBe("anQihb");
      await end(v, 1, 4, commit);
      expectInStep(v.hub, expected);
    });

    // The composition's `o`, typed after `ih`, joins it; the step's `X`
    // between `n` and `ih` stays apart.
    test(`text the composition types after a step put X inside it stays the composition's when X changes: ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const v = composeInto("ab", 1);
      v.hub.applyStep(stepTo("anXihb", ChangeSet.of({ from: 2, insert: "X" }, 5)));
      edit(v.composing, { from: 4, insert: "o" }, "input.type.compose");
      expect(v.hub.text()).toBe("anXihob");
      v.hub.applyStep(stepTo("anQihob", lineChange("anXihob", "anQihob")));
      expect(v.hub.text()).toBe("anQihob");
      await end(v, 1, 5, commit);
      expectInStep(v.hub, expected);
    });
  }

  // Text at either edge was never inside the preedit, so a later change to
  // it leaves the composition alone whether or not text inside a preedit
  // splits it.
  for (const [edge, at, put, changed, committed] of [
    ["before", 1, "aXnihb", "aQnihb", `aQ${J}b`],
    ["after", 4, "anihXb", "anihQb", `a${J}Qb`],
  ] as const) {
    for (const [ending, commit, expected] of [["commit", J, committed], ["cancel", "", "aQb"]] as const) {
      test(`text a step puts right ${edge} the preedit, changed again, leaves the composition alone: ${ending} gives ${JSON.stringify(expected)}`, async () => {
        const v = composeInto("ab", 1);
        v.hub.applyStep(stepTo(put, ChangeSet.of({ from: at, insert: "X" }, 5)));
        v.hub.applyStep(stepTo(changed, lineChange(put, changed)));
        expect(v.hub.text()).toBe(changed);
        await end(v, 1, 4, commit);
        expectInStep(v.hub, expected);
      });
    }
  }

  // Taken out again, the step's `X` leaves `n` and `ih` side by side, one
  // preedit again: `ihnZanihbY` holds `n` and `ih` twice each but `nih`
  // once, so the composition is found there and kept in place.
  for (const [ending, commit, expected] of [["commit", J, `ihnZa${J}bY`], ["cancel", "", "ihnZabY"]] as const) {
    test(`text a step puts inside the preedit and takes out again leaves the preedit whole: ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const v = composeInto("ab", 1);
      v.hub.applyStep(stepTo("anXihb", ChangeSet.of({ from: 2, insert: "X" }, 5)));
      v.hub.applyStep(stepTo("anihb", ChangeSet.of({ from: 2, to: 3 }, 6)));
      v.hub.applyStep(stepTo("ihnZanihbY", lineChange("anihb", "ihnZanihbY")));
      expect(v.hub.text()).toBe("ihnZanihbY");
      await end(v, 1, 4, commit);
      expectInStep(v.hub, expected);
    });
  }
});

describe("a split composition's piece found by chance elsewhere in a changed line is not kept there", () => {
  // The peer's `X` splits `nih` into `n` and `ih`. A line that holds `n`
  // once with no `ih` after it, or `ih` once with no `n` before it, has no
  // place for the whole composition, so the line replaces its text: a
  // cancel leaves exactly the line, and a commit lands beside it.
  const CHANCE: Array<[string, string]> = [
    ["aXihb_n", `a${J}Xihb_n`],
    ["aXihbn", `a${J}Xihbn`],
    ["ihXbn", `ihXbn${J}`],
  ];
  for (const [then, change] of PEER_LINES) {
    for (const [line, committed] of CHANCE) {
      for (const [ending, commit, expected] of [["commit", J, committed], ["cancel", "", line]] as const) {
        test(`${line} by ${then} is the peer's text, none of it the composition's: ${ending} gives ${JSON.stringify(expected)}`, async () => {
          const { v, updates } = pushed();
          echo(v.hub, updates);
          peerUpdate(v.hub, ChangeSet.of({ from: 2, insert: "X" }, 5));
          expect(v.hub.text()).toBe("anXihb");
          change(v.hub, line);
          expect(v.hub.text()).toBe(line);
          await end(v, 1, 4, commit);
          expectInStep(v.hub, expected);
        });
      }
    }
  }

  // A guard: `_n` added after the line's end leaves the composition whole
  // where it was, though the line now holds `n` twice.
  for (const [then, change] of PEER_LINES) {
    for (const [ending, commit, expected] of [["commit", J, `a${J}Xb_n`], ["cancel", "", "aXb_n"]] as const) {
      test(`anXihb_n by ${then} keeps the composition in place: ${ending} gives ${JSON.stringify(expected)}`, async () => {
        const { v, updates } = pushed();
        echo(v.hub, updates);
        peerUpdate(v.hub, ChangeSet.of({ from: 2, insert: "X" }, 5));
        change(v.hub, "anXihb_n");
        expect(v.hub.text()).toBe("anXihb_n");
        await end(v, 1, 4, commit);
        expectInStep(v.hub, expected);
      });
    }
  }

  // A second view composes `ka` before the split `n` and `ih`, and that
  // push lands. `QkaXihb_n` holds `ka` once, so it is kept in place; after
  // it `n` occurs once with no `ih` following, so the rest of the line is
  // still none of the first composition's.
  for (const [then, change] of PEER_LINES) {
    for (const [second, secondCommit, first, firstCommit, expected] of [
      ["cancel", "", "cancel", "", "QXihb_n"],
      ["cancel", "", "commit", J, `QXihb_n${J}`],
      ["commit", "KA", "cancel", "", "QKAXihb_n"],
    ] as const) {
      test(`QkaXihb_n by ${then}, with ka composed in another view kept, is none of the split composition's: the second view's ${second} and the first's ${first} give ${JSON.stringify(expected)}`, async () => {
        const { v, updates } = pushed();
        echo(v.hub, updates);
        peerUpdate(v.hub, ChangeSet.of({ from: 2, insert: "X" }, 5));
        const other = composedElsewhere(v.hub, 0, "ka");
        expect(v.hub.text()).toBe("kaanXihb");
        change(v.hub, "QkaXihb_n");
        expect(v.hub.text()).toBe("QkaXihb_n");

        await end(other, 0, 2, secondCommit);
        await end(v, 1, 4, firstCommit);
        expectInStep(v.hub, expected);
      });
    }
  }
});

describe("a split composition is kept only where its pieces stand in order, each in text of its own", () => {
  // The peer's `X` and `Y` split `nih` into `n`, `i` and `h`, and `nii`
  // into `n`, `i` and `i`. `ZnhiYb` holds `h` before `i`, and `ZniYb` one
  // `i` for two pieces: neither line has a place for the composition, so
  // the line replaces its text, a cancel leaves exactly the line, and a
  // commit lands beside it.
  const UNPLACED: Array<[string, string, string]> = [
    ["nih", "ZnhiYb", `ZnhiY${J}b`],
    ["nii", "ZniYb", `ZniY${J}b`],
  ];
  for (const [then, change] of PEER_LINES) {
    for (const [preedit, line, committed] of UNPLACED) {
      for (const [ending, commit, expected] of [["commit", J, committed], ["cancel", "", line]] as const) {
        test(`${preedit} split by X and Y, then ${line} by ${then}, is none of the composition's: ${ending} gives ${JSON.stringify(expected)}`, async () => {
          const { v, updates } = pushed(preedit);
          echo(v.hub, updates);
          peerUpdate(v.hub, ChangeSet.of({ from: 2, insert: "X" }, 5));
          peerUpdate(v.hub, ChangeSet.of({ from: 4, insert: "Y" }, 6));
          expect(v.hub.text()).toBe(`anX${preedit[1]}Y${preedit[2]}b`);
          change(v.hub, line);
          expect(v.hub.text()).toBe(line);
          await end(v, 1, 4, commit);
          expectInStep(v.hub, expected);
        });
      }
    }
  }

  // `ka` composed in a second view between `n` and `ih` gives `ankaihb`.
  // `ZnQkaRb` holds `ka` once and no `ih`: `ka` is kept, and `n` and `ih`
  // are replaced on both sides of it. `ZanQkaRihb` holds `n`, `ka` and
  // `ih` in order in one way: all three are kept. `ZanQkaRnihb` holds `n`
  // before `ih` in two ways, but one `n` before the kept `ka`: all three
  // are kept.
  for (const [then, change] of PEER_LINES) {
    for (const [line, second, secondCommit, between, first, firstCommit, expected] of [
      ["ZnQkaRb", "cancel", "", "ZnQRb", "cancel", "", "ZnQRb"],
      ["ZnQkaRb", "commit", "KA", "ZnQKARb", "cancel", "", "ZnQKARb"],
      ["ZanQkaRihb", "cancel", "", "ZanQRihb", "cancel", "", "ZaQRb"],
      ["ZanQkaRihb", "cancel", "", "ZanQRihb", "commit", J, `Za${J}QRb`],
      ["ZanQkaRihb", "commit", "KA", "ZanQKARihb", "cancel", "", "ZaQKARb"],
      ["ZanQkaRnihb", "cancel", "", "ZanQRnihb", "cancel", "", "ZaQRnb"],
      ["ZanQkaRnihb", "cancel", "", "ZanQRnihb", "commit", J, `Za${J}QRnb`],
    ] as const) {
      test(`${line} by ${then} after another view composed ka inside nih: the second view's ${second} gives ${JSON.stringify(between)}, then the first's ${first} ${JSON.stringify(expected)}`, async () => {
        const { v, updates } = pushed();
        echo(v.hub, updates);
        const other = composedElsewhere(v.hub, 2, "ka");
        expect(v.hub.text()).toBe("ankaihb");
        change(v.hub, line);
        expect(v.hub.text()).toBe(line);
        await end(other, 2, 4, secondCommit);
        expect(v.hub.text()).toBe(between);
        await end(v, 1, 4, firstCommit);
        expectInStep(v.hub, expected);
      });
    }
  }
});

describe("a split composition whose pieces repeat is kept where they stand in order in exactly one way", () => {
  // The peer's `X` splits `nn` (or two kana) into two equal pieces.
  // `ZannbY` holds them in order in one way only, so both are kept in
  // place, whether the line comes as one change or after `X` is taken out
  // as a change of its own.
  for (const [then, change] of PEER_LINES) {
    for (const piece of ["n", "\u3053"]) {
      for (const [delivery, separate] of [["in one change", false], ["after X is taken out on its own", true]] as const) {
        for (const [ending, commit, expected] of [["commit", J, `Za${J}bY`], ["cancel", "", "ZabY"]] as const) {
          test(`${piece}${piece} split by X, then Za${piece}${piece}bY by ${then} ${delivery}: ${ending} gives ${JSON.stringify(expected)}`, async () => {
            const preedit = piece + piece;
            const { v, updates } = pushed(preedit);
            echo(v.hub, updates);
            peerUpdate(v.hub, ChangeSet.of({ from: 2, insert: "X" }, 4));
            expect(v.hub.text()).toBe(`a${piece}X${piece}b`);
            if (separate) {
              change(v.hub, `a${preedit}b`);
              expect(v.hub.text()).toBe(`a${preedit}b`);
            }
            change(v.hub, `Za${preedit}bY`);
            expect(v.hub.text()).toBe(`Za${preedit}bY`);
            await end(v, 1, 3, commit);
            expectInStep(v.hub, expected);
          });
        }
      }
    }
  }
});

describe("a split composition that two hunks of one change touch is placed in neither", () => {
  // The peer's `X` splits `nih` into `n` and `ih`. A live update in two
  // hunks, `an` to `nP` and `ih` deleted, shows each hunk one piece; the
  // line it leaves, `nPXb`, has no `ih` after `n`, so as a whole-line
  // update or a gap snapshot it replaces the composition's text, and so
  // does the live update. A commit lands after the text that replaced the
  // composition's first piece: the live update leaves `X` out of it.
  const ARMS: Array<[string, (hub: Mirror) => void, string]> = [
    ["a peer's live update in two hunks", (hub) => peerUpdate(hub, ChangeSet.of([{ from: 0, to: 2, insert: "nP" }, { from: 3, to: 5 }], 6)), `nP${J}Xb`],
    ["a peer's whole-line update", (hub) => peerUpdate(hub, lineChange(hub.text(), "nPXb")), `nPX${J}b`],
    ["a gap snapshot", (hub) => gapSnapshot(hub, "nPXb"), `nPX${J}b`],
  ];
  for (const [arm, deliver, committed] of ARMS) {
    for (const [ending, commit, expected] of [["commit", J, committed], ["cancel", "", "nPXb"]] as const) {
      test(`nPXb by ${arm} is none of the composition's: ${ending} gives ${JSON.stringify(expected)}`, async () => {
        const { v, updates } = pushed();
        echo(v.hub, updates);
        peerUpdate(v.hub, ChangeSet.of({ from: 2, insert: "X" }, 5));
        deliver(v.hub);
        expect(v.hub.text()).toBe("nPXb");
        await end(v, 1, 4, commit);
        expectInStep(v.hub, expected);
      });
    }
  }

  // A guard: a live update whose second hunk, `Y` after `b`, is away from
  // the composition keeps it as the one-hunk update of the same line does.
  const AWAY: Array<[string, (hub: Mirror) => void]> = [
    ["a peer's live update in two hunks, one away from it,", (hub) => peerUpdate(hub, ChangeSet.of([{ from: 0, to: 3, insert: "Zan" }, { from: 6, insert: "Y" }], 6))],
    ["a peer's whole-line update", (hub) => peerUpdate(hub, lineChange(hub.text(), "ZanihbY"))],
  ];
  for (const [arm, deliver] of AWAY) {
    for (const [ending, commit, expected] of [["commit", J, `Za${J}bY`], ["cancel", "", "ZabY"]] as const) {
      test(`ZanihbY by ${arm} keeps the composition in place: ${ending} gives ${JSON.stringify(expected)}`, async () => {
        const { v, updates } = pushed();
        echo(v.hub, updates);
        peerUpdate(v.hub, ChangeSet.of({ from: 2, insert: "X" }, 5));
        deliver(v.hub);
        expect(v.hub.text()).toBe("ZanihbY");
        await end(v, 1, 4, commit);
        expectInStep(v.hub, expected);
      });
    }
  }
});

describe("a split composition beside text a change only inserts or deletes", () => {
  /// `nika` composed and pushed on `ay`, and a peer's `b\nx` inserted
  /// between `ni` and `ka`: T is `anib\nxkay`.
  function split(): Composing {
    const { v, updates } = pushed("nika", "ay");
    echo(v.hub, updates);
    peerUpdate(v.hub, ChangeSet.of({ from: 3, insert: "b\nx" }, 6));
    expect(v.hub.text()).toBe("anib\nxkay");
    return v;
  }

  // The first line's change only inserts inside `ni` or only deletes from
  // it, while the second replaces the text around `ka`. `ni` split by `Y`
  // stands where the change puts its pieces, so the composition is placed
  // with `ka`; `ni` the change deletes from is no longer the composition's,
  // so nothing of it is searched for on the second line.
  const LINES: Array<[string, string, string]> = [
    ["anYib\nZnikaW", `a${J}Yb\nZniW`, "aYb\nZniW"],
    ["anb\nZnikaW", `a${J}b\nZnikaW`, "ab\nZnikaW"],
    ["anYib\nZkaW", `a${J}Yb\nZW`, "aYb\nZW"],
  ];
  for (const [then, change] of PEER_LINES) {
    for (const [line, committed, cancelled] of LINES) {
      for (const [ending, commit, expected] of [["commit", J, committed], ["cancel", "", cancelled]] as const) {
        test(`${JSON.stringify(line)} by ${then}: ${ending} gives ${JSON.stringify(expected)}`, async () => {
          const v = split();
          change(v.hub, line);
          expect(v.hub.text()).toBe(line);
          await end(v, 1, 5, commit);
          expectInStep(v.hub, expected);
        });
      }
    }
  }

  // A guard: text inserted after `ni`, not inside it, leaves `ni` whole
  // where it stands.
  for (const [then, change] of PEER_LINES) {
    for (const [ending, commit, expected] of [["commit", J, `a${J}bY\nZniW`], ["cancel", "", "abY\nZniW"]] as const) {
      test(`"anibY\\nZnikaW" by ${then} keeps ni where it stands: ${ending} gives ${JSON.stringify(expected)}`, async () => {
        const v = split();
        change(v.hub, "anibY\nZnikaW");
        expect(v.hub.text()).toBe("anibY\nZnikaW");
        await end(v, 1, 5, commit);
        expectInStep(v.hub, expected);
      });
    }
  }

  // A live update in two hunks: `Y` inserted inside `nih`, then `hb` to
  // `Qh`. The insertion takes none of the composition, so only the second
  // hunk touches it and keeps `h` where `Qh` holds it once.
  for (const [ending, commit, expected] of [["commit", J, `a${J}YQ`], ["cancel", "", "aYQ"]] as const) {
    test(`"anYiQh" by a peer's live update in two hunks, the first only inserting: ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const { v, updates } = pushed();
      echo(v.hub, updates);
      peerUpdate(v.hub, ChangeSet.of([{ from: 2, insert: "Y" }, { from: 3, to: 5, insert: "Qh" }], 5));
      expect(v.hub.text()).toBe("anYiQh");
      await end(v, 1, 4, commit);
      expectInStep(v.hub, expected);
    });
  }
});

describe("a whole-line update whose text tells no preedit occurrence apart", () => {
  // The preedit's text twice in the new line, or gone from it with only its
  // middle replaced: the update replaces the whole preedit, so the commit
  // lands beside the server's text, adds no copy of the preedit, and a
  // cancel leaves exactly the server's text.
  const CASES: Array<[string, string, string, string]> = [
    ["the preedit's text twice", "nihZanihbX ", `nihZanihbX${J} `, "nihZanihbX "],
    ["a character inside the preedit replaced", "anXhb ", `anXh${J}b `, "anXhb "],
  ];
  for (const [name, line, committed, cancelled] of CASES) {
    for (const [ending, commit, expected] of [["commit", J, committed], ["cancel", "", cancelled]] as const) {
      test(`${name}: ${ending} gives ${JSON.stringify(expected)}`, async () => {
        const v = composeInto("ab ", 1);
        v.hub.applyStep(stepTo(line, lineChange("anihb ", line)));
        expect(v.hub.text()).toBe(line);
        await end(v, 1, 4, commit);
        expectInStep(v.hub, expected);
        expect(v.hub.text().split("nih").length).toBe(line.split("nih").length);
      });
    }
  }
});

describe("an engine step that moves a preedit, then one that replaces its line whole", () => {
  // The second step finds the preedit where the first moved it, not where
  // it was when the composition wrote it.
  for (const [ending, commit, expected] of [
    ["commit", J, `QQQQZa${J}bX`],
    ["cancel", "", "QQQQZabX"],
  ] as const) {
    test(`keeps the preedit in place: ${ending} gives ${JSON.stringify(expected)}`, async () => {
      const v = composeInto("ab", 1);
      v.hub.applyStep(stepTo("QQQQanihb", ChangeSet.of([{ from: 0, insert: "QQQQ" }], 5)));
      v.hub.applyStep(stepTo("QQQQZanihbX", ChangeSet.of([{ from: 0, to: 9, insert: "QQQQZanihbX" }], 9)));
      expect(v.hub.text()).toBe("QQQQZanihbX");

      await end(v, 1, 4, commit);
      expectInStep(v.hub, expected);
    });
  }
});

describe("the timed window when CodeMirror's internals are missing", () => {
  test("closes on an idle hub after two frames and 50 ms, so a write that inserts applies", async () => {
    const { hub } = newHub("abc");
    const view = open(hub);
    delete (view as unknown as { inputState: Record<string, unknown> }).inputState.pendingIOSKey;
    const ime = seam(view);
    ime.composing = true;
    edit(view, { from: 3, insert: "a" });
    ime.composing = false;
    expect(hub.busy()).toBe(true);
    expect(hub.lagOf(view)).toBeNull();

    for (const busy of [true, true, false]) {
      await vi.advanceTimersByTimeAsync(17);
      expect(hub.busy()).toBe(busy);
    }
    await vi.advanceTimersByTimeAsync(10_000);
    expect(pendingTimers()).toBe(0);
    expect(hub.personWrite("abcad")).toBe("applied");
    expectInStep(hub, "abcad");
  });

  test("stops counting when the view leaves", () => {
    const { hub } = newHub("abc");
    const view = open(hub);
    delete (view as unknown as { inputState: Record<string, unknown> }).inputState.pendingIOSKey;
    const ime = seam(view);
    ime.composing = true;
    edit(view, { from: 3, insert: "a" });
    ime.composing = false;
    expect(hub.busy()).toBe(true);
    expect(pendingTimers()).toBeGreaterThan(0);
    view.destroy();
    views = views.filter((v) => v !== view);
    expect(pendingTimers()).toBe(0);
  });
});

describe("a strip of one line that a line separator splits, while composing", () => {
  // U+2028 ends a line for the strip's pattern but not for CodeMirror, so
  // the strip deletes two runs of one editor line around the preedit.
  const LS = "\u2028";
  for (const [ending, commit] of [["commit", J], ["cancel", ""]] as const) {
    test(`as a whole-text write, keeps the preedit and deletes only the two runs: ${ending}`, async () => {
      const v = composeInto(`a ${LS}b `, 3);
      expect(v.hub.text()).toBe(`a ${LS}nihb `);
      const stripped = stripTrailingWhitespaceText(v.hub.text());
      expect(stripped).toBe(`a${LS}nihb`);
      expect(v.hub.personWrite(stripped)).toBe("applied");
      expect(queueOf(v.hub.replica()).at(-1)!.changes.toJSON()).toEqual([1, [1], 5, [1]]);
      expect(v.hub.text()).toBe(`a${LS}nihb`);
      await end(v, 3, 6, commit);
      expectInStep(v.hub, `a${LS}${commit}b`);
    });
  }
});

describe("a change built by the person", () => {
  const LS = "\u2028";
  /// The ranges of the strip's two runs in `a <LS>nihb `.
  const runs = (): ChangeSet => ChangeSet.of([{ from: 1, to: 2 }, { from: 7, to: 8 }], 8);

  test("while composing, deleting the runs beside the preedit applies to the hub and every view", async () => {
    const v = composeInto(`a ${LS}b `, 3);
    const sibling = v.hub.views()[0]!;
    expect(v.hub.personChange(runs())).toBe("applied");
    expect(v.hub.text()).toBe(`a${LS}nihb`);
    expect(sibling.state.doc.toString()).toBe(`a${LS}nihb`);
    expect(v.hub.lagOf(v.composing)!.apply(v.composing.state.doc).toString()).toBe(`a${LS}nihb`);
    // The composition ends with the preedit as typed.
    v.ime.composing = false;
    await release();
    expectInStep(v.hub, `a${LS}nihb`);
  });

  for (const [ending, commit] of [["commit", J], ["cancel", ""]] as const) {
    test(`while composing, the deleted runs and the composition's ${ending} both land`, async () => {
      const v = composeInto(`a ${LS}b `, 3);
      expect(v.hub.personChange(runs())).toBe("applied");
      await end(v, 3, 6, commit);
      expectInStep(v.hub, `a${LS}${commit}b`);
    });
  }

  test("while composing, a change that inserts changes nothing", async () => {
    const v = composeInto("ab ", 1);
    const queued = queueOf(v.hub.replica()).length;
    expect(v.hub.personChange(ChangeSet.of([{ from: 5, to: 6 }, { from: 6, insert: "x" }], 6))).toBe("refused");
    expect(v.hub.text()).toBe("anihb ");
    expect(queueOf(v.hub.replica())).toHaveLength(queued);
    await end(v, 1, 4, J);
    expectInStep(v.hub, `a${J}b `);
  });

  test("while composing, a deletion of a preedit character changes nothing", async () => {
    const v = composeInto("ab ", 1);
    const queued = queueOf(v.hub.replica()).length;
    expect(v.hub.personChange(ChangeSet.of([{ from: 3, to: 6 }], 6))).toBe("refused");
    expect(v.hub.text()).toBe("anihb ");
    expect(queueOf(v.hub.replica())).toHaveLength(queued);
    await end(v, 1, 4, J);
    expectInStep(v.hub, `a${J}b `);
  });

  test("with no view busy, it is an ordinary edit of the owner view, in its history", () => {
    const { hub, texts } = newHub("one two ");
    const other = open(hub);
    const owner = open(hub);
    expect(hub.personChange(ChangeSet.of([{ from: 3, to: 4, insert: "_" }, { from: 7, to: 8 }], 8))).toBe("applied");
    expectInStep(hub, "one_two");
    expect(texts).toEqual(["one_two"]);
    expect(undo(other)).toBe(false);
    expect(undo(owner)).toBe(true);
    expectInStep(hub, "one two ");
  });

  test("text another view types at a preedit's edges is not part of it", async () => {
    const v = composeInto("ab", 1);
    const sibling = v.hub.views()[0]!;
    edit(sibling, { from: 1, insert: "<" });
    edit(sibling, { from: 5, insert: ">" });
    expect(v.hub.text()).toBe("a<nih>b");
    expect(v.hub.personChange(ChangeSet.of([{ from: 1, to: 2 }, { from: 5, to: 6 }], 7))).toBe("applied");
    expect(v.hub.text()).toBe("anihb");
    await end(v, 1, 4, J);
    expectInStep(v.hub, `a${J}b`);
  });

  test("text a composition wrote and the view has read is no longer held off from deletion", async () => {
    const { hub } = newHub("ab ");
    // Opened first, so `busy()` stops at it before reading the other.
    const other = open(hub);
    const done = open(hub);
    const doneIme = seam(done);
    const otherIme = seam(other);
    doneIme.composing = true;
    edit(done, { from: 1, insert: "nih" }, "input.type.compose");
    otherIme.composing = true;
    edit(other, { from: 6, insert: "ka" }, "input.type.compose");
    edit(done, { from: 1, to: 4, insert: J }, "input.type.compose");
    doneIme.composing = false;
    // The commit is read and the held `ka` released; `other` still composes.
    await release();
    expect(hub.lagOf(done)).toBeNull();
    expect(hub.text()).toBe(`a${J}b ka`);

    expect(hub.personChange(ChangeSet.of([{ from: 1, to: 3 }], 7))).toBe("applied");
    expect(hub.text()).toBe("ab ka");
    // `other` still shows `anihb ka` behind its lag; its cancel removes `ka`.
    edit(other, { from: 6, to: 8, insert: "" }, "input.type.compose");
    otherIme.composing = false;
    await release();
    expectInStep(hub, "ab ");
  });

  test("a new composition in the same view keeps only its own text as its preedit", async () => {
    const { hub } = newHub("ab");
    const view = open(hub);
    const ime = seam(view);
    ime.composing = true;
    edit(view, { from: 1, insert: "nih" }, "input.type.compose");
    edit(view, { from: 1, to: 4, insert: J }, "input.type.compose");
    ime.composing = false;
    edit(view, { from: 4, insert: " " });
    ime.composing = true;
    edit(view, { from: 5, insert: "ka" }, "input.type.compose");
    expect(hub.text()).toBe(`a${J}b ka`);

    // The line replaced whole: the first commit's text gone, `ka` kept once.
    hub.applyStep(stepTo(`QaXb kaZ`, lineChange(`a${J}b ka`, "QaXb kaZ")));
    expect(hub.lagOf(view)?.toJSON()).toEqual([[3, "QaX"], 4, [0, "Z"]]);
    await end({ hub, composing: view, ime }, 5, 7, "KA");
    expectInStep(hub, "QaXb KAZ");
  });

  test("a retired hub refuses it, and a change over another length throws", () => {
    const { hub } = newHub("abc");
    open(hub);
    expect(() => hub.personChange(ChangeSet.of([{ from: 0, to: 1 }], 4))).toThrow(RangeError);
    hub.retire();
    expect(hub.personChange(ChangeSet.of([{ from: 0, to: 1 }], 3))).toBe("refused");
    expect(hub.text()).toBe("abc");
  });
});
