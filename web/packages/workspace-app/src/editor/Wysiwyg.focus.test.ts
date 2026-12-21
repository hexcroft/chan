// @vitest-environment jsdom
//
// The editors' focus() export, which the tab host calls on a chord-driven tab
// switch, focuses the view and re-measures it, so decorations laid out while
// the tab was hidden (images among them) are evaluated again. Both editors are
// mounted and their exported focus() is called.
//
// Each editor also takes focus a frame after it mounts, places a caret, or
// has its caret reset, asking its host first, and has the view read the DOM
// input it still holds before it focuses. A frame still pending when the
// editor is destroyed must not run: it would ask a host that is gone. The
// frames are queued here and run by hand.

import { EditorView } from "@codemirror/view";
import { flushSync, mount, unmount, type ComponentProps } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import SourceComponent from "./Source.svelte";
import { installEditorDom, mountWysiwyg, unmountWysiwygs } from "../__tests__/wysiwyg";

installEditorDom();

const mounted: Array<Record<string, unknown>> = [];

afterEach(() => {
  for (const c of mounted.splice(0)) unmount(c);
  unmountWysiwygs();
  document.body.innerHTML = "";
  vi.restoreAllMocks();
});

type Focusable = { focus(): boolean };

describe("focus()", () => {
  test("in Wysiwyg focuses the view and re-measures it", async () => {
    const { view, editor } = await mountWysiwyg({ value: "![](photo.png)\n\ntext", autoFocus: false });
    const measure = vi.spyOn(view, "requestMeasure");
    const focus = vi.spyOn(view, "focus");

    expect((editor as unknown as Focusable).focus()).toBe(true);
    expect(focus).toHaveBeenCalledTimes(1);
    expect(measure).toHaveBeenCalled();
  });

  test("in Source does the same", () => {
    const target = document.createElement("div");
    document.body.append(target);
    const editor = mount(SourceComponent, {
      target,
      props: { autoFocus: false, path: "note.md", value: "text" } as ComponentProps<typeof SourceComponent>,
    });
    mounted.push(editor);
    flushSync();
    const view = EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-editor")!)!;
    const measure = vi.spyOn(view, "requestMeasure");
    const focus = vi.spyOn(view, "focus");

    expect((editor as unknown as Focusable).focus()).toBe(true);
    expect(focus).toHaveBeenCalledTimes(1);
    expect(measure).toHaveBeenCalled();
  });
});

type CaretReset = { resetCaret(from: number, to: number): void };

/// One editor mounted with autoFocus over a non-empty document, so its mount
/// and its caret placement each ask for a focus frame, and its caret reset
/// once more; held by a close while `frozen`. `destroy` unmounts it ahead of
/// the file's teardown.
type Mounted = { editor: Record<string, unknown>; view: EditorView; destroy: () => void };

const editors: Array<[string, (mayTakeFocus: () => boolean, frozen?: boolean) => Promise<Mounted>]> = [
  ["Wysiwyg", async (mayTakeFocus, frozen = false) => {
    const { view, editor } = await mountWysiwyg({
      value: "text", autoFocus: true, mayTakeFocus, readonly: frozen, frozen: () => frozen,
    });
    return { editor, view, destroy: unmountWysiwygs };
  }],
  ["Source", async (mayTakeFocus, frozen = false) => {
    const target = document.createElement("div");
    document.body.append(target);
    const editor = mount(SourceComponent, {
      target,
      props: {
        autoFocus: true, mayTakeFocus, path: "note.md", value: "text", readonly: frozen, frozen: () => frozen,
      } as ComponentProps<typeof SourceComponent>,
    });
    mounted.push(editor);
    flushSync();
    return {
      editor,
      view: EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-editor")!)!,
      destroy: () => {
        mounted.splice(mounted.indexOf(editor), 1);
        unmount(editor);
      },
    };
  }],
];

describe.each(editors)("a focus frame %s asked for", (_name, mountEditor) => {
  const page = { request: globalThis.requestAnimationFrame, cancel: globalThis.cancelAnimationFrame };
  const frames = new Map<number, FrameRequestCallback>();
  let last = 0;

  beforeEach(() => {
    frames.clear();
    globalThis.requestAnimationFrame = ((callback: FrameRequestCallback) => {
      frames.set(++last, callback);
      return last;
    }) as typeof requestAnimationFrame;
    globalThis.cancelAnimationFrame = ((id: number) => {
      frames.delete(id);
    }) as typeof cancelAnimationFrame;
  });

  afterEach(() => {
    globalThis.requestAnimationFrame = page.request;
    globalThis.cancelAnimationFrame = page.cancel;
  });

  function runFrames(): void {
    for (const [id, callback] of [...frames]) {
      frames.delete(id);
      callback(0);
    }
  }

  test("takes focus when it runs while the editor is mounted", async () => {
    const mayTakeFocus = vi.fn(() => true);
    const { editor, view } = await mountEditor(mayTakeFocus);
    (editor as unknown as CaretReset).resetCaret(0, 0);
    const focus = vi.spyOn(view, "focus");
    expect(frames.size, "the editor asked for focus frames").toBeGreaterThan(0);

    runFrames();

    expect(mayTakeFocus).toHaveBeenCalled();
    expect(focus).toHaveBeenCalled();
  });

  test.each([
    ["frozen", true, "text"],
    ["unfrozen", false, "textX"],
  ] as const)("drains unread DOM input before it takes focus while %s", async (_mode, frozen, expected) => {
    const { editor, view } = await mountEditor(() => true, frozen);
    const earlier = new Set(frames.keys());
    (editor as unknown as CaretReset).resetCaret(0, 0);
    // The reset asks for its focus frame last, after any its dispatch asks for.
    const id = Math.max(...[...frames.keys()].filter((key) => !earlier.has(key)));
    const frame = frames.get(id);
    expect(frame, "the reset asked for a focus frame").toBeDefined();
    frames.delete(id);
    view.contentDOM.querySelector(".cm-line")!.append(document.createTextNode("X"));
    const focus = vi.spyOn(view, "focus");

    frame!(0);

    const input = editor as unknown as { inputPending(): boolean; drainInput(): boolean };
    expect({
      doc: view.state.doc.toString(), focused: focus.mock.calls.length, pending: input.inputPending(), drained: input.drainInput(),
    }).toEqual({ doc: expected, focused: 1, pending: frozen, drained: frozen });
  });

  test("is cancelled when the editor is destroyed and never asks its host", async () => {
    const mayTakeFocus = vi.fn(() => true);
    const { editor, view, destroy } = await mountEditor(mayTakeFocus);
    (editor as unknown as CaretReset).resetCaret(0, 0);
    const focus = vi.spyOn(view, "focus");
    expect(frames.size, "the editor asked for focus frames").toBeGreaterThan(0);

    destroy();
    runFrames();

    expect(mayTakeFocus).not.toHaveBeenCalled();
    expect(focus).not.toHaveBeenCalled();
  });

  /// A scheduler that queues the frames asked for while `queueing()` holds and
  /// runs any other before it returns. The first frame, CodeMirror's measure
  /// as the view is built, gets 1000 and the rest count up from 0, so the
  /// editor's own first focus frame is 0: the id a handle not yet returned
  /// must not be mistaken for. (CodeMirror reads a negative id as none.)
  function mixedScheduler(queueing: () => boolean): void {
    let next = 0;
    let first = true;
    globalThis.requestAnimationFrame = ((callback: FrameRequestCallback) => {
      const id = first ? 1000 : next++;
      first = false;
      if (queueing()) frames.set(id, callback);
      else callback(0);
      return id;
    }) as typeof requestAnimationFrame;
  }

  test("queued as 0 under a mixed scheduler, is the editor's own focus frame", async () => {
    mixedScheduler(() => true);
    const mayTakeFocus = vi.fn(() => true);
    await mountEditor(mayTakeFocus);
    const frame = frames.get(0);
    expect(frame, "a frame queued as 0").toBeDefined();
    frames.delete(0);
    frame!(0);
    expect(mayTakeFocus, "it asks the host").toHaveBeenCalledOnce();
  });

  test("run at once by a mixed scheduler, leaves the one queued as 0 to be cancelled", async () => {
    let queueing = true;
    mixedScheduler(() => queueing);
    const mayTakeFocus = vi.fn(() => true);
    const { editor, destroy } = await mountEditor(mayTakeFocus);
    expect(frames.has(0), "the editor's first focus frame is queued as 0").toBe(true);

    queueing = false;
    (editor as unknown as CaretReset).resetCaret(0, 0);
    expect(mayTakeFocus, "the reset's frame ran at once").toHaveBeenCalledOnce();
    destroy();
    runFrames();

    expect(mayTakeFocus, "no queued frame ran after the destroy").toHaveBeenCalledOnce();
  });
});
