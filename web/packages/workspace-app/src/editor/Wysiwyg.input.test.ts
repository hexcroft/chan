// @vitest-environment jsdom
//
// What each editor reports of its view's input, Source and Wysiwyg alike:
// `drainInput()` answers whether CodeMirror still holds input it could not
// read, through the same readings the hub makes of its views, with the timed
// window after a composition end standing in for an internal it cannot find;
// and `onLocalEdit` hears each transaction of the person's own that changes
// the document, never one a peer update, the bound value, a live session or
// a hub brought into the view.

import { ChangeSet, Transaction, type Extension } from "@codemirror/state";
import { Decoration, EditorView, WidgetType } from "@codemirror/view";
import { flushSync, mount, tick, unmount, type Component } from "svelte";
// @ts-expect-error Svelte publishes no type for the reactive prop proxy used by its rune transform.
import { proxy } from "svelte/internal/client";
import { afterEach, describe, expect, test, vi } from "vitest";
import { installEditorDom, settle } from "../__tests__/wysiwyg";
import { createMirror, mirrored, type Mirror } from "../state/replica/mirror";
import { loadReplica } from "../state/replica/replica";
import { externalValue, sessionChange } from "./base";
import type { FindAdapter } from "./find";
import Source from "./Source.svelte";
import Wysiwyg from "./Wysiwyg.svelte";

installEditorDom();

type Editor = {
  findAdapter: FindAdapter;
  drainInput(): boolean;
  inputPending(): boolean;
  focus(): boolean;
  focusAt(pos: number): void;
  focusEnd(): void;
  resetCaret(from: number, to: number): void;
  scrollToLine(line: number): void;
  toggleCodeBlocksInEditor(): boolean;
  removeTrailingWhitespaceInEditor(): boolean;
};
type Props = {
  value: string;
  path?: string;
  autoFocus: boolean;
  readonly?: boolean;
  initialCaret?: { from: number; to: number };
  valueSync?: boolean;
  frozen?: () => boolean;
  extraExtensions?: Extension[];
  onLocalEdit?: () => void;
};

const EDITORS = [
  ["Source", Source],
  ["Wysiwyg", Wysiwyg],
] as unknown as ReadonlyArray<readonly [string, Component<Props, Editor>]>;

const mounted: Array<Record<string, unknown>> = [];
const views: EditorView[] = [];

afterEach(() => {
  for (const component of mounted.splice(0)) unmount(component);
  for (const view of views.splice(0)) view.destroy();
  document.body.innerHTML = "";
  vi.useRealTimers();
  vi.restoreAllMocks();
});

async function open(
  component: Component<Props, Editor>,
  over: Partial<Props> = {},
): Promise<{ editor: Editor; view: EditorView; props: Props }> {
  const props = proxy({ value: "abc", autoFocus: false, ...over }) as Props;
  const target = document.createElement("div");
  document.body.append(target);
  const editor = mount(component, { target, props }) as unknown as Editor;
  mounted.push(editor as unknown as Record<string, unknown>);
  for (let i = 0; i < 20 && !target.querySelector(".cm-content"); i += 1) await tick();
  flushSync();
  const view = EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
  return { editor, view, props };
}

function inputState(view: EditorView): Record<string, unknown> {
  return (view as unknown as { inputState: Record<string, unknown> }).inputState;
}

function observer(view: EditorView): Record<string, unknown> {
  return (view as unknown as { observer: Record<string, unknown> }).observer;
}

/// The test seam on `composing`.
function seam(view: EditorView): { composing: boolean } {
  const state = { composing: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => state.composing });
  return state;
}

/// A composition that inserts `x` at the end and ends, with the update an
/// end brings.
function composeAndEnd(view: EditorView): void {
  const ime = seam(view);
  ime.composing = true;
  view.dispatch({ changes: { from: view.state.doc.length, insert: "x" }, userEvent: "input.type.compose" });
  ime.composing = false;
  view.dispatch({});
}

function type(view: EditorView, text: string): void {
  for (const ch of text) view.dispatch({ ...view.state.replaceSelection(ch), userEvent: "input.type" });
}

function hubOver(text: string): Mirror {
  const replica = loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: text, authorityEpoch: null,
    authorityVersion: null, mtimeNs: null, maxEditableBytes: 1 << 21,
  }, "self");
  return createMirror(replica, 1 << 21, { text() {}, caret() {} });
}

describe.each(EDITORS)("%s", (_name, component) => {
  test.each(["highlightAll", "clearHighlights", "placeCursor", "scrollIntoView"] as const)(
    "Find's %s remembers unread input in a frozen editor",
    async (action) => {
      const { editor, view } = await open(component, { readonly: true, frozen: () => true });
      const { findAdapter } = editor;
      const matches = findAdapter.scan("b", { caseSensitive: true });
      expect(matches).toEqual([{ from: 1, to: 2 }]);
      if (action !== "highlightAll") findAdapter.highlightAll(matches, 0);
      expect(view.state.readOnly).toBe(true);
      expect(editor.inputPending()).toBe(false);
      view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));
      expect(view.contentDOM.textContent).toBe("abcX");

      const before = view.state;
      if (action === "highlightAll") findAdapter.highlightAll(matches, 0);
      else if (action === "clearHighlights") findAdapter.clearHighlights();
      else findAdapter[action](0);
      expect(view.state).not.toBe(before);
      expect(findAdapter.painted()).toEqual(action === "clearHighlights" ? [] : matches);
      if (action === "placeCursor") expect(view.state.selection.main.head).toBe(1);
      expect({ doc: view.state.doc.toString(), shown: view.contentDOM.textContent,
        pending: editor.inputPending(), drained: editor.drainInput() }).toEqual({
        doc: "abc", shown: "abc", pending: true, drained: true,
      });
    },
  );

  test("the first external fill remembers input already waiting in a frozen editor", async () => {
    const { editor, view, props } = await open(component, { value: "", readonly: true, frozen: () => true });
    expect(view.state.readOnly).toBe(true);
    expect(editor.inputPending()).toBe(false);
    view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));
    expect(view.contentDOM.textContent).toBe("X");
    // Apply the deferred load before the browser delivers the mutation.
    props.value = "abc";
    flushSync();

    expect({ doc: view.state.doc.toString(), shown: view.contentDOM.textContent,
      pending: editor.inputPending(), drained: editor.drainInput() }).toEqual({
      doc: "abc", shown: "abc", pending: true, drained: true,
    });
  });

  test.each([
    ["frozen", true, "abc"],
    ["unfrozen", false, "abcX"],
  ] as const)("toggleCodeBlocksInEditor drains unread DOM input while %s", async (_mode, frozen, expected) => {
    const block = "\n```\ncode\n```";
    const { editor, view } = await open(component, {
      value: "abc" + block, path: "note.md", readonly: frozen, frozen: () => frozen,
    });
    expect(editor.inputPending()).toBe(false);
    view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));

    expect(editor.toggleCodeBlocksInEditor()).toBe(true);
    expect({ doc: view.state.doc.toString(), pending: editor.inputPending(), drained: editor.drainInput() }).toEqual({
      doc: expected + block, pending: frozen, drained: frozen,
    });
  });

  test.each([
    ["frozen", true, "abc \ndef"],
    ["unfrozen", false, "abc\ndefX"],
  ] as const)("removeTrailingWhitespaceInEditor drains unread DOM input while %s", async (_mode, frozen, expected) => {
    const { editor, view } = await open(component, { value: "abc \ndef", readonly: frozen, frozen: () => frozen });
    expect(editor.inputPending()).toBe(false);
    view.contentDOM.querySelectorAll(".cm-line")[1]!.append(document.createTextNode("X"));

    expect(editor.removeTrailingWhitespaceInEditor()).toBe(true);
    expect({ doc: view.state.doc.toString(), pending: editor.inputPending(), drained: editor.drainInput() }).toEqual({
      doc: expected, pending: frozen, drained: frozen,
    });
  });

  // While frozen, the strip's own refused change also marks input refused, so only a key the strip's drain reads shows the drain: CodeMirror drops the held key at its own turn, and the record of it must outlive the key.
  test("removeTrailingWhitespaceInEditor keeps the record of a key CodeMirror holds while frozen, with nothing to strip", async () => {
    const { editor, view } = await open(component, { value: "abc\ndef", readonly: true, frozen: () => true });
    expect(editor.inputPending()).toBe(false);
    const input = inputState(view);
    input.pendingIOSKey = { key: "Enter", keyCode: 13, mods: {} };

    const stripped = editor.removeTrailingWhitespaceInEditor();
    (input.flushIOSKey as () => boolean).call(input);

    expect({ stripped, key: input.pendingIOSKey ?? null, doc: view.state.doc.toString(), pending: editor.inputPending(), drained: editor.drainInput() })
      .toEqual({ stripped: false, key: null, doc: "abc\ndef", pending: true, drained: true });
  });

  test.each([
    ["frozen", true, "abc"],
    ["unfrozen", false, "abcX"],
  ] as const)("focus drains unread DOM input while %s", async (_mode, frozen, expected) => {
    const { editor, view } = await open(component, { readonly: frozen, frozen: () => frozen });
    expect(editor.inputPending()).toBe(false);
    view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));

    expect(editor.focus()).toBe(true);
    expect({
      doc: view.state.doc.toString(), focused: view.hasFocus, pending: editor.inputPending(), drained: editor.drainInput(),
    }).toEqual({ doc: expected, focused: true, pending: frozen, drained: frozen });
  });

  describe.each(["widget SVG", "line attribute"] as const)("frozen %s update", (change) => {
    test.each(["observer", "drainInput", "inputPending"] as const)(
      "leaves no pending input when %s reads the mutation first",
      async (first) => {
        const diagram = document.createElement("span");
        class Diagram extends WidgetType {
          toDOM(): HTMLElement { return diagram; }
        }
        const widget = Decoration.widget({ widget: new Diagram(), side: 1 }).range(3);
        const { editor, view } = await open(component, {
          readonly: true, frozen: () => true,
          extraExtensions: change === "widget SVG" ? [EditorView.decorations.of(Decoration.set(widget))] : [],
        });
        expect(editor.inputPending()).toBe(false);
        if (change === "widget SVG") {
          expect(view.contentDOM.contains(diagram)).toBe(true);
          diagram.innerHTML = "<svg><rect width='10' height='10'/></svg>";
        } else {
          view.contentDOM.querySelector(".cm-line")!.setAttribute("data-rendered", "true");
        }

        if (first === "observer") await settle(2);
        else expect(editor[first]()).toBe(false);
        expect({ pending: editor.inputPending(), drained: editor.drainInput(), doc: view.state.doc.toString() }).toEqual({
          pending: false, drained: false, doc: "abc",
        });
      },
    );
  });

  describe("caret moves with unread DOM input", () => {
    test("focusEnd places the caret after an unread unfrozen insertion", async () => {
      const { editor, view } = await open(component);
      view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));
      editor.focusEnd();

      expect(view.state.doc.toString()).toBe("abcX");
      expect(view.state.selection.main).toMatchObject({ anchor: 4, head: 4 });
      expect(view.hasFocus).toBe(true);
      expect(editor.inputPending()).toBe(false);
    });

    test.each([
      ["focusAt", (editor: Editor) => editor.focusAt(2), 2, 2],
      ["resetCaret", (editor: Editor) => editor.resetCaret(1, 3), 1, 3],
      ["scrollToLine", (editor: Editor) => editor.scrollToLine(1), 4, 4],
    ] as const)("%s remembers input blocked while frozen", async (_name, move, anchor, head) => {
      const { editor, view } = await open(component, { value: "abc\ndef", readonly: true, frozen: () => true });
      expect(editor.inputPending()).toBe(false);
      view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));
      move(editor);
      expect(view.state.selection.main).toMatchObject({ anchor, head });
      expect(view.contentDOM.querySelector(".cm-line")!.textContent).toBe("abc");

      expect({ pending: editor.inputPending(), drained: editor.drainInput(), text: view.state.doc.toString() }).toEqual({
        pending: true, drained: true, text: "abc\ndef",
      });
    });

    test("restoring the first caret remembers input blocked as the frozen document fills", async () => {
      // Deliver the DOM change between the external fill and its caret restore.
      const onFill = EditorView.updateListener.of((update) => {
        if (update.docChanged) update.view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));
      });
      const { editor, view, props } = await open(component, {
        value: "", readonly: true, frozen: () => true, initialCaret: { from: 1, to: 2 }, extraExtensions: [onFill],
      });
      expect(editor.inputPending()).toBe(false);
      props.value = "abc";
      flushSync();
      expect(view.state.selection.main).toMatchObject({ anchor: 1, head: 2 });
      expect(view.contentDOM.querySelector(".cm-line")!.textContent).toBe("abc");

      expect({ pending: editor.inputPending(), drained: editor.drainInput(), text: view.state.doc.toString() }).toEqual({
        pending: true, drained: true, text: "abc",
      });
    });

    test("resetCaret clamps to the shorter document after reading an unfrozen deletion", async () => {
      const { editor, view } = await open(component);
      view.contentDOM.querySelector(".cm-line")!.textContent = "a";
      editor.resetCaret(3, 3);
      await tick();

      expect(view.state.doc.toString()).toBe("a");
      expect(view.state.selection.main).toMatchObject({ anchor: 1, head: 1 });
      expect(editor.inputPending()).toBe(false);
    });
  });

  describe("drainInput()", () => {
    test("unmount restores all the observer's inherited methods", async () => {
      const { view } = await open(component);
      const watcher = observer(view);
      const methods = ["processRecords", "clearDelayedAndroidKey", "flush"];
      expect(methods.map((name) => Object.hasOwn(watcher, name))).toEqual([true, true, true]);
      await unmount(mounted.pop()!);
      expect(methods.map((name) => Object.hasOwn(watcher, name))).toEqual([false, false, false]);
    });

    test("a frozen drain retains a scheduled flush even without a content range", async () => {
      const { editor, view } = await open(component, { readonly: true, frozen: () => true });
      const watcher = observer(view);
      (watcher as unknown as { flushSoon(): void }).flushSoon();
      expect(watcher.delayedFlush).not.toBe(-1);
      expect(editor.drainInput()).toBe(true);
      expect(watcher.delayedFlush).toBe(-1);
      expect(editor.inputPending()).toBe(true);
    });

    test("a frozen drain retains unread input if the view cannot flush it", async () => {
      const { editor, view } = await open(component, { readonly: true, frozen: () => true });
      const watcher = observer(view);
      watcher.forceFlush = undefined;
      view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));
      expect(editor.drainInput()).toBe(true);
      delete watcher.forceFlush;
      // Even if the underlying queue disappears, the failed read still counts.
      (watcher as unknown as { pendingRecords(): unknown[] }).pendingRecords().length = 0;
      cancelAnimationFrame(watcher.delayedFlush as number);
      watcher.delayedFlush = -1;
      expect(editor.inputPending()).toBe(true);
    });

    test("reports a DOM edit blocked during reconfiguration until the view thaws", async () => {
      let frozen = false;
      const { editor, view, props } = await open(component, { frozen: () => frozen });
      frozen = true;
      view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));
      props.extraExtensions = [];
      flushSync();
      const pending = editor.inputPending();
      const drained = editor.drainInput();
      const text = view.state.doc.toString();
      frozen = false;

      expect({ pending, drained, text, retry: editor.drainInput(), after: editor.inputPending() }).toEqual({
        pending: true, drained: true, text: "abc", retry: false, after: false,
      });
    });

    test("reads false while CodeMirror holds nothing unread", async () => {
      const { editor } = await open(component);
      expect(editor.drainInput()).toBe(false);
    });

    test("reads true while a pending iOS key waits, and false once CodeMirror reads it with no document change", async () => {
      const { editor, view } = await open(component);
      inputState(view).pendingIOSKey = { key: "Enter", keyCode: 13, mods: 0 };
      const pending = editor.drainInput();
      inputState(view).pendingIOSKey = undefined;

      expect({ pending, read: editor.drainInput(), doc: view.state.doc.toString() }).toEqual({ pending: true, read: false, doc: "abc" });
    });

    test("reads true for a delayed key the drain cannot read, an internal it needs being missing", async () => {
      const { editor, view } = await open(component);
      const watcher = observer(view);
      watcher.clearDelayedAndroidKey = undefined;
      watcher.delayedAndroidKey = { key: "Enter", keyCode: 13, force: false };
      const pending = editor.drainInput();
      watcher.delayedAndroidKey = null;
      delete watcher.clearDelayedAndroidKey;

      expect({ pending, doc: view.state.doc.toString() }).toEqual({ pending: true, doc: "abc" });
    });

    test("with every internal found, a composition end opens no window", async () => {
      const { editor, view } = await open(component);
      composeAndEnd(view);
      expect(editor.drainInput()).toBe(false);
    });

    test("with an internal missing, a composition end opens the timed window, which closes after two frames and 50 ms, with no frame left asked for", async () => {
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame", "Date"] });
      const { editor, view } = await open(component);
      delete inputState(view).pendingIOSKey;
      await vi.advanceTimersByTimeAsync(1000);
      composeAndEnd(view);
      const read: boolean[] = [editor.drainInput()];
      for (let i = 0; i < 3; i += 1) {
        await vi.advanceTimersByTimeAsync(17);
        read.push(editor.drainInput());
      }
      await vi.advanceTimersByTimeAsync(1000);

      expect({ read, frames: vi.getTimerCount() }).toEqual({ read: [true, true, true, false], frames: 0 });
    });

    test("with an internal missing, sees itself a composition end no update reported", async () => {
      const { editor, view } = await open(component);
      delete inputState(view).pendingIOSKey;
      const ime = seam(view);
      ime.composing = true;
      view.dispatch({ changes: { from: 3, insert: "x" }, userEvent: "input.type.compose" });
      ime.composing = false;

      expect(editor.drainInput()).toBe(true);
    });

    test("the window's frames stop when the editor goes", async () => {
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame", "Date"] });
      const { view } = await open(component);
      delete inputState(view).pendingIOSKey;
      await vi.advanceTimersByTimeAsync(1000);
      composeAndEnd(view);
      const windowOpen = (mounted.at(-1) as unknown as Editor).drainInput();
      unmount(mounted.pop()!);

      expect({ windowOpen, frames: vi.getTimerCount() }).toEqual({ windowOpen: true, frames: 0 });
    });

    test("reads false once the editor has no view", async () => {
      const { editor } = await open(component);
      unmount(mounted.pop()!);
      expect(editor.drainInput()).toBe(false);
    });
  });

  describe("onLocalEdit", () => {
    test("is called once for each transaction of the person's that changes the document, and for no selection move", async () => {
      const onLocalEdit = vi.fn();
      const { view } = await open(component, { onLocalEdit });
      type(view, "de");
      view.dispatch({ selection: { anchor: 0 } });

      expect(onLocalEdit).toHaveBeenCalledTimes(2);
    });

    test.each([
      ["a peer update (Transaction.remote)", Transaction.remote.of(true)],
      ["the bound value applied from outside (externalValue)", externalValue.of(true)],
      ["a live session's own change (sessionChange)", sessionChange.of(true)],
      ["a hub's change (mirrored)", mirrored.of(true)],
    ] as const)("is not called for %s", async (_what, annotation) => {
      const onLocalEdit = vi.fn();
      const { view } = await open(component, { onLocalEdit });
      view.dispatch({ changes: { from: 3, insert: "!" }, annotations: annotation });

      expect({ doc: view.state.doc.toString(), calls: onLocalEdit.mock.calls.length }).toEqual({ doc: "abc!", calls: 0 });
    });

    test("is not called when the bound value changes from outside", async () => {
      const onLocalEdit = vi.fn();
      const { view, props } = await open(component, { onLocalEdit });
      props.value = "from outside";
      flushSync();

      expect({ doc: view.state.doc.toString(), calls: onLocalEdit.mock.calls.length }).toEqual({ doc: "from outside", calls: 0 });
    });

    test("on a hub's view, is not called for another view's typing or an engine step the hub brings, and is for its own typing", async () => {
      const hub = hubOver("abc");
      const onLocalEdit = vi.fn();
      const { view } = await open(component, { value: "abc", valueSync: false, extraExtensions: [hub.extension()], onLocalEdit });
      const parent = document.body.appendChild(document.createElement("div"));
      const other = new EditorView({ doc: "abc", extensions: [hub.extension()], parent });
      views.push(other);
      hub.applyStep({
        replica: loadReplica({
          workspaceWindow: true, draft: false, editableText: true, content: "Yabc", authorityEpoch: null,
          authorityVersion: null, mtimeNs: null, maxEditableBytes: 1 << 21,
        }, "engine"),
        viewChange: ChangeSet.of({ from: 0, insert: "Y" }, 3),
        outcome: "applied",
      });
      other.dispatch({ changes: { from: other.state.doc.length, insert: "Z" }, userEvent: "input.type" });
      const brought = { doc: view.state.doc.toString(), calls: onLocalEdit.mock.calls.length };
      view.dispatch({ changes: { from: 0, insert: "!" }, userEvent: "input.type" });

      expect({ brought, own: onLocalEdit.mock.calls.length }).toEqual({ brought: { doc: "YabcZ", calls: 0 }, own: 1 });
    });
  });
});
