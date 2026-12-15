// @vitest-environment jsdom
//
// Writes that meet a live preedit: person writes, file installs and engine
// steps, each checked by the exact text after the composition commits and
// after it is cancelled.

import { history, historyField, undo } from "@codemirror/commands";
import { ChangeSet, EditorState, type ChangeSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { removeTrailingWhitespace, stripTrailingWhitespaceText } from "../../editor/tools";
import { deletesOnly, lineChange } from "./lines";
import { createMirror, type Mirror } from "./mirror";
import { loadReplica, queueOf, type Replica, type Step } from "./replica";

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
