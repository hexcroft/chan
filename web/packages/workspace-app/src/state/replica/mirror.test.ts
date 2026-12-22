// @vitest-environment jsdom
//
// The real Source and Wysiwyg editors, value sync off, mirroring one hub: local edits, the two annotations on every hub dispatch, filters, undo, remounts, the caret sink, and the person's writes, which the editors' count of local edits leaves to their callers.

import { redo, undo } from "@codemirror/commands";
import { Annotation, ChangeSet, Transaction, type ChangeSpec, type Extension } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { flushSync, mount, unmount, type ComponentProps } from "svelte";
// @ts-expect-error Svelte publishes no type for the reactive prop proxy used by its rune transform.
import { proxy } from "svelte/internal/client";
import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";

vi.mock("../../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../api/client")>();
  return {
    ...actual,
    api: {
      ...actual.api,
      resolveLink: vi.fn(async (target: string) => ({ path: target, kind: "file", is_dir: false })),
    },
  };
});

import { installEditorDom, settle } from "../../__tests__/wysiwyg";
import Source from "../../editor/Source.svelte";
import Wysiwyg from "../../editor/Wysiwyg.svelte";
import { createMirror, mirrored, type Mirror } from "./mirror";
import { loadReplica, queueOf, type Replica, type Step } from "./replica";

installEditorDom();

const BUDGET = 1 << 21;
/// Marks the edits the test makes as the person.
const person = Annotation.define<boolean>();

type Kind = "source" | "wysiwyg";
type Side = {
  view: EditorView;
  component: ReturnType<typeof mount>;
  transactions: Transaction[];
  /// Doc changes the view applied that neither the person made (typing,
  /// undo, redo) nor the hub marked as its own: a hub dispatch read back as
  /// a local edit.
  feedback: () => number;
};
type Hub = { hub: Mirror; texts: string[]; carets: Array<[number, number]> };

const mounted: Array<ReturnType<typeof mount>> = [];
let errors: MockInstance<typeof console.error>;

beforeEach(() => {
  errors = vi.spyOn(console, "error");
});

afterEach(() => {
  for (const component of mounted.splice(0)) unmount(component);
  document.body.innerHTML = "";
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

function newHub(text: string): Hub {
  const texts: string[] = [];
  const carets: Array<[number, number]> = [];
  const hub = createMirror(replicaOf(text), BUDGET, {
    text: (t) => texts.push(t),
    caret: (from, to) => carets.push([from, to]),
  });
  return { hub, texts, carets };
}

async function viewIn(target: HTMLElement): Promise<EditorView> {
  for (let i = 0; i < 20 && !target.querySelector(".cm-content"); i += 1) await settle(1);
  const content = target.querySelector<HTMLElement>(".cm-content");
  const view = content ? EditorView.findFromDOM(content) : null;
  if (!view) throw new Error("no editor view");
  return view;
}

/// Mounts an editor as a hub tab does: value sync off, seeded once from T.
async function open(
  kind: Kind,
  { hub }: Hub,
  initialCaret: { from: number; to: number } | null = null,
  onCaretChange?: (from: number, to: number) => void,
  more: { onLocalEdit?: () => void; frozen?: () => boolean } = {},
): Promise<Side> {
  const transactions: Transaction[] = [];
  let feedback = 0;
  const recorder: Extension = EditorView.updateListener.of((u) => {
    for (const tr of u.transactions) {
      transactions.push(tr);
      if (!tr.docChanged || tr.annotation(mirrored) === true) continue;
      if (tr.annotation(person) === true || tr.isUserEvent("undo") || tr.isUserEvent("redo")) continue;
      feedback += 1;
      if (feedback > 8) throw new Error("mirror feedback loop");
    }
  });
  const extraExtensions = [hub.extension(), recorder];
  const common = { value: hub.text(), autoFocus: false, valueSync: false, extraExtensions, initialCaret, onCaretChange, ...more };
  const target = document.createElement("div");
  document.body.append(target);
  const component =
    kind === "source"
      ? mount(Source, { target, props: { ...common, path: "note.md" } satisfies ComponentProps<typeof Source> })
      : mount(Wysiwyg, { target, props: { ...common, currentPath: "note.md" } satisfies ComponentProps<typeof Wysiwyg> });
  mounted.push(component);
  flushSync();
  const view = await viewIn(target);
  return { view, component, transactions, feedback: () => feedback };
}

function close(side: Side): void {
  mounted.splice(mounted.indexOf(side.component), 1);
  unmount(side.component);
}

/// Typing as CodeMirror's input handler dispatches it: one transaction per
/// character at the caret.
function type(view: EditorView, text: string): void {
  for (const ch of text) {
    const at = view.state.selection.main.head;
    view.dispatch({
      changes: { from: at, insert: ch },
      selection: { anchor: at + ch.length },
      userEvent: "input.type",
      annotations: person.of(true),
    });
  }
}

function caret(view: EditorView, pos: number): void {
  view.dispatch({ selection: { anchor: pos }, annotations: person.of(true) });
}

function stepTo(text: string, changes: ChangeSpec, from: string): Step<string> {
  return { replica: replicaOf(text, "engine"), viewChange: ChangeSet.of(changes, from.length), outcome: "applied" };
}

/// An engine step inserting `insert` at `at` of T.
function engineInsert(hub: Mirror, at: number, insert: string): void {
  const t = hub.text();
  hub.applyStep(stepTo(t.slice(0, at) + insert + t.slice(at), { from: at, insert }, t));
}

/// Animation frames, each followed by a zero timeout, as a release tick runs.
async function frames(n: number): Promise<void> {
  for (let i = 0; i < n; i += 1) await new Promise((r) => requestAnimationFrame(() => setTimeout(r, 0)));
}

function composing(view: EditorView): { on: boolean } {
  const state = { on: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => state.on });
  return state;
}

function expectMirrored(hub: Mirror, sides: Side[], text: string): void {
  expect(hub.text()).toBe(text);
  for (const side of sides) {
    expect(side.view.state.doc.toString()).toBe(text);
    expect(hub.lagOf(side.view)).toBeNull();
    expect(side.feedback()).toBe(0);
  }
  expect(errors).not.toHaveBeenCalled();
}

function queueIds(hub: Mirror): Array<[string, number]> {
  return queueOf(hub.replica()).map((u) => [u.client, u.seq]);
}

describe("the valueSync prop", () => {
  for (const [name, Comp] of [["Source", Source], ["Wysiwyg", Wysiwyg]] as const) {
    for (const valueSync of [true, false]) {
      test(`${name} with valueSync ${valueSync} ${valueSync ? "writes" : "neither writes nor reads"} value after mount`, async () => {
        // A $state proxy as mount props receives the editor's writes to the
        // bindable `value`, and a write to it reaches the editor as a prop change.
        const props = proxy({ value: "abc", path: "note.md", currentPath: "note.md", autoFocus: false, valueSync });
        const target = document.createElement("div");
        document.body.append(target);
        mounted.push(mount(Comp as typeof Source, { target, props: props as ComponentProps<typeof Source> }));
        flushSync();
        const view = await viewIn(target);

        view.dispatch({ selection: { anchor: 3 } });
        type(view, "X");
        expect(view.state.doc.toString()).toBe("abcX");
        expect(props.value).toBe(valueSync ? "abcX" : "abc");

        props.value = "external";
        flushSync();
        await settle();
        expect(view.state.doc.toString()).toBe(valueSync ? "external" : "abcX");
        expect(errors).not.toHaveBeenCalled();
      });
    }

    test(`${name} with valueSync false opens on the initial caret, clamped, with no caret write`, async () => {
      for (const [value, initialCaret, anchor, head] of [
        ["hello world", { from: 2, to: 7 }, 2, 7],
        ["a\r\nb", { from: 1, to: 40 }, 1, 3],
      ] as const) {
        const onCaretChange = vi.fn();
        const props = { value, path: "note.md", currentPath: "note.md", autoFocus: false, valueSync: false, initialCaret, onCaretChange };
        const target = document.createElement("div");
        document.body.append(target);
        mounted.push(mount(Comp as typeof Source, { target, props: props as ComponentProps<typeof Source> }));
        flushSync();
        const view = await viewIn(target);
        await settle();
        expect(view.state.selection.main.anchor).toBe(anchor);
        expect(view.state.selection.main.head).toBe(head);
        expect(onCaretChange).not.toHaveBeenCalled();
      }
    });
  }
});

describe("views mirror the hub", () => {
  test("typing in Source reaches Wysiwyg and the replica, one queued update per transaction", async () => {
    const h = newHub("# Title\n\nhello\n");
    const source = await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    caret(source.view, "# Title\n\nhello".length);
    type(source.view, "abc");

    expectMirrored(h.hub, [source, wysiwyg], "# Title\n\nhelloabc\n");
    expect(queueOf(h.hub.replica())).toHaveLength(3);
    expect(h.texts).toEqual(["# Title\n\nhelloa\n", "# Title\n\nhelloab\n", "# Title\n\nhelloabc\n"]);
    const echoes = wysiwyg.transactions.filter((tr) => tr.docChanged);
    expect(echoes).toHaveLength(3);
    for (const tr of echoes) {
      expect(tr.annotation(mirrored)).toBe(true);
      expect(tr.annotation(Transaction.addToHistory)).toBe(false);
      expect(tr.annotation(Transaction.remote)).toBeUndefined();
    }
  });

  test("typing in Wysiwyg reaches Source and the replica", async () => {
    const h = newHub("- one\n");
    const source = await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    caret(wysiwyg.view, 5);
    type(wysiwyg.view, "xy");
    expectMirrored(h.hub, [source, wysiwyg], "- onexy\n");
    expect(queueOf(h.hub.replica())).toHaveLength(2);
  });

  test("one dispatch of two transactions reaches the replica as two updates, in order", async () => {
    const h = newHub("abc");
    const source = await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    const first = source.view.state.update({ changes: { from: 0, insert: "X" }, annotations: person.of(true) });
    const second = first.state.update({ changes: { from: 2, to: 3 }, annotations: person.of(true) });
    source.view.dispatch([first, second]);

    expectMirrored(h.hub, [source, wysiwyg], "Xac");
    expect(queueOf(h.hub.replica()).map((u) => u.changes.toJSON())).toEqual([
      first.changes.toJSON(),
      second.changes.toJSON(),
    ]);
  });

  test("no hub dispatch comes back as a local edit", async () => {
    const h = newHub("one\ntwo\n");
    const source = await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    caret(source.view, 3);
    type(source.view, "S");
    caret(wysiwyg.view, 8);
    type(wysiwyg.view, "W");
    expectMirrored(h.hub, [source, wysiwyg], "oneS\ntwoW\n");

    engineInsert(h.hub, 0, "E");
    expectMirrored(h.hub, [source, wysiwyg], "EoneS\ntwoW\n");

    // A held deletion and its release.
    const ime = composing(wysiwyg.view);
    ime.on = true;
    expect(h.hub.personWrite("EoneS\ntwo\n")).toBe("applied");
    expect(h.hub.lagOf(wysiwyg.view)).not.toBeNull();
    ime.on = false;
    await frames(2);
    expectMirrored(h.hub, [source, wysiwyg], "EoneS\ntwo\n");

    expect(h.hub.install(replicaOf("fresh\n", "reload"), BUDGET)).toBe("applied");
    expectMirrored(h.hub, [source, wysiwyg], "fresh\n");
    expect(queueOf(h.hub.replica())).toHaveLength(0);
  });

  test("each view undoes only its own edits, and redoes them across a sibling's", async () => {
    const h = newHub("one\ntwo\nthree\n");
    const a = await open("source", h);
    const b = await open("wysiwyg", h);
    caret(b.view, 3);
    type(b.view, "B");
    caret(a.view, "oneB\ntwo".length);
    type(a.view, "A");
    expectMirrored(h.hub, [a, b], "oneB\ntwoA\nthree\n");

    expect(undo(b.view)).toBe(true);
    expectMirrored(h.hub, [a, b], "one\ntwoA\nthree\n");
    expect(undo(b.view)).toBe(false);

    caret(a.view, "one\ntwoA\nthree".length);
    type(a.view, "C");
    expect(redo(b.view)).toBe(true);
    expectMirrored(h.hub, [a, b], "oneB\ntwoA\nthreeC\n");

    expect(undo(a.view)).toBe(true);
    expectMirrored(h.hub, [a, b], "oneB\ntwoA\nthree\n");
  });

  test("an engine step is in no view's history", async () => {
    const h = newHub("alpha\nbeta\n");
    const source = await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    caret(source.view, 5);
    type(source.view, "S");
    engineInsert(h.hub, "alphaS\nbeta".length, "R");
    expectMirrored(h.hub, [source, wysiwyg], "alphaS\nbetaR\n");

    expect(undo(source.view)).toBe(true);
    expectMirrored(h.hub, [source, wysiwyg], "alpha\nbetaR\n");
    expect(undo(source.view)).toBe(false);
    expect(undo(wysiwyg.view)).toBe(false);
    expectMirrored(h.hub, [source, wysiwyg], "alpha\nbetaR\n");
  });

  test("a mirrored change runs through each editor's filters and leaves its document equal to T", async () => {
    const doc = "# Heading\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\n- one\n- two\n\nsee [[x]] here\n";
    const h = newHub(doc);
    const source = await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    await settle(6);
    expect(wysiwyg.view.dom.querySelector(".cm-md-h1")).toBeTruthy();
    expect(wysiwyg.view.dom.querySelector(".cm-md-table")).toBeTruthy();

    engineInsert(h.hub, "# He".length, "X");
    engineInsert(h.hub, h.hub.text().indexOf("| 1") + 3, "Y");
    engineInsert(h.hub, h.hub.text().indexOf("- two"), "- new\n");
    engineInsert(h.hub, h.hub.text().indexOf("[[x") + 3, "Z");
    await settle(6);
    expectMirrored(h.hub, [source, wysiwyg], "# HeXading\n\n| a | b |\n| - | - |\n| 1Y | 2 |\n\n- one\n- new\n- two\n\nsee [[xZ]] here\n");
    expect(wysiwyg.view.dom.querySelector(".cm-md-table")?.textContent).toContain("1Y");
  });

  test("a remount starts with empty history and keeps the exact queue", async () => {
    const h = newHub("text");
    const source = await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    caret(wysiwyg.view, 4);
    type(wysiwyg.view, "!?");
    const ids = queueIds(h.hub);
    expect(ids).toHaveLength(2);

    close(wysiwyg);
    const again = await open("source", h);
    expect(h.hub.views()).toEqual([source.view, again.view]);
    expect(queueIds(h.hub)).toEqual(ids);
    expect(undo(again.view)).toBe(false);
    expectMirrored(h.hub, [source, again], "text!?");
  });
});

describe("the caret sink", () => {
  test("follows the owner's caret when a mirrored insert lands before it", async () => {
    const h = newHub("hello world");
    const source = await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    caret(wysiwyg.view, 5);
    expect(h.carets.at(-1)).toEqual([5, 5]);
    const writes = h.carets.length;

    caret(source.view, 0);
    expect(h.carets).toHaveLength(writes);
    type(source.view, "XY");
    expect(h.carets.slice(writes)).toEqual([[6, 6], [7, 7]]);
  });

  test("reports where the list-prefix filter moves the caret out of a new marker", async () => {
    const h = newHub("- one\n- two\n\nplain\n");
    await open("source", h);
    const wysiwyg = await open("wysiwyg", h);
    const plain = "- one\n- two\n\n".length;
    caret(wysiwyg.view, plain);

    engineInsert(h.hub, plain, "- ");
    expect(h.hub.text()).toBe("- one\n- two\n\n- plain\n");
    expect(wysiwyg.view.state.selection.main.head).toBe(plain + 2);
    expect(h.carets.at(-1)).toEqual([plain + 2, plain + 2]);
  });

  test("projects a held change through the lag, and a mode switch opens on the projected caret", async () => {
    const h = newHub("hello world");
    const source = await open("source", h);
    caret(source.view, 5);
    const ime = composing(source.view);
    ime.on = true;

    engineInsert(h.hub, 0, "ZZZZ");
    expect(h.hub.lagOf(source.view)).not.toBeNull();
    expect(source.view.state.doc.toString()).toBe("hello world");
    expect(h.carets.at(-1)).toEqual([9, 9]);

    const [from, to] = h.carets.at(-1)!;
    close(source);
    const wysiwyg = await open("wysiwyg", h, { from, to });
    expect(wysiwyg.view.state.doc.toString()).toBe("ZZZZhello world");
    expect(wysiwyg.view.state.selection.main.head).toBe(9);
  });

  test("a new instance owns the caret from its registration; the old one never writes", async () => {
    const h = newHub("0123456789");
    const old = await open("source", h);
    caret(old.view, 3);
    expect(h.carets.at(-1)).toEqual([3, 3]);
    const writes = h.carets.length;

    const fresh = await open("source", h, { from: 8, to: 8 });
    expect(h.carets).toHaveLength(writes);
    engineInsert(h.hub, 0, "XX");
    expect(old.view.state.selection.main.head).toBe(5);
    expect(fresh.view.state.selection.main.head).toBe(10);
    expect(h.carets.slice(writes)).toEqual([[10, 10]]);
    type(old.view, "o");
    expect(h.carets.slice(writes)).toEqual([[10, 10], [11, 11]]);
  });

  test("ownership moves to a view that gains focus", async () => {
    const h = newHub("0123456789");
    const first = await open("source", h);
    const second = await open("wysiwyg", h);
    caret(first.view, 2);
    caret(second.view, 6);
    const writes = h.carets.length;

    first.view.focus();
    await settle(2);
    expect(first.view.hasFocus).toBe(true);
    engineInsert(h.hub, 0, "X");
    expect(h.carets.slice(writes).at(-1)).toEqual([3, 3]);
  });

  test("a destroyed owner passes the caret to the latest registered view without a write", async () => {
    const h = newHub("0123456789");
    const a = await open("source", h);
    const b = await open("source", h, { from: 4, to: 4 });
    const c = await open("wysiwyg", h, { from: 7, to: 7 });
    a.view.focus();
    await settle(2);
    caret(a.view, 1);
    expect(h.carets.at(-1)).toEqual([1, 1]);
    const writes = h.carets.length;

    close(a);
    expect(h.carets).toHaveLength(writes);
    engineInsert(h.hub, 0, "X");
    expect(b.view.state.selection.main.head).toBe(5);
    expect(h.carets.slice(writes)).toEqual([[8, 8]]);
    expect(c.view.state.selection.main.head).toBe(8);
  });
});

describe("a person's write on a mounted editor", () => {
  const writes: Array<[string, (hub: Mirror) => string]> = [
    ["personWrite", (hub) => hub.personWrite("abc!")],
    ["personBuiltWrite", (hub) => hub.personBuiltWrite("abc!")],
    ["personChange", (hub) => hub.personChange(ChangeSet.of({ from: 3, insert: "!" }, 3))],
  ];

  for (const [first, owner] of [["source", "wysiwyg"], ["wysiwyg", "source"]] as const) {
    test.each(writes)(`%s through a ${owner} owner reaches every view and T as no local edit of any editor, while typing in either counts once`, async (_name, write) => {
      const h = newHub("abc");
      const onLocalEdit = vi.fn();
      const a = await open(first, h, null, undefined, { onLocalEdit });
      const b = await open(owner, h, null, undefined, { onLocalEdit });

      const result = write(h.hub);
      const written = { result, text: h.hub.text(), a: a.view.state.doc.toString(), b: b.view.state.doc.toString(), calls: onLocalEdit.mock.calls.length };
      caret(b.view, 4);
      type(b.view, "B");
      const ownerTyped = onLocalEdit.mock.calls.length;
      caret(a.view, 0);
      type(a.view, "A");

      expect({ written, ownerTyped, typed: onLocalEdit.mock.calls.length, text: h.hub.text() }).toEqual({
        written: { result: "applied", text: "abc!", a: "abc!", b: "abc!", calls: 0 },
        ownerTyped: 1,
        typed: 2,
        text: "Aabc!B",
      });
      expect(errors).not.toHaveBeenCalled();
    });
  }

  test.each(["source", "wysiwyg"] as const)("is dropped by a frozen %s owner, as the person's typing is, and leaves its input pending", async (kind) => {
    const h = newHub("abc");
    let frozen = false;
    const side = await open(kind, h, null, undefined, { frozen: () => frozen });
    const editor = side.component as unknown as { inputPending(): boolean };
    frozen = true;

    h.hub.personWrite("abc!");

    expect({ text: h.hub.text(), doc: side.view.state.doc.toString(), pending: editor.inputPending() }).toEqual({ text: "abc", doc: "abc", pending: true });
  });
});
