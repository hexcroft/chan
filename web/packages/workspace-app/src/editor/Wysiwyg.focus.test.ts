// @vitest-environment jsdom
//
// The editors' focus() export, which the tab host calls on a chord-driven tab
// switch, focuses the view and re-measures it, so decorations laid out while
// the tab was hidden (images among them) are evaluated again. Both editors are
// mounted and their exported focus() is called.
//
// Each editor also takes focus a frame after it mounts, places a caret, or
// has its caret reset, asking its host first. A frame still pending when the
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
/// once more. `destroy` unmounts it ahead of the file's teardown.
type Mounted = { editor: Record<string, unknown>; view: EditorView; destroy: () => void };

const editors: Array<[string, (mayTakeFocus: () => boolean) => Promise<Mounted>]> = [
  ["Wysiwyg", async (mayTakeFocus) => {
    const { view, editor } = await mountWysiwyg({ value: "text", autoFocus: true, mayTakeFocus });
    return { editor, view, destroy: unmountWysiwygs };
  }],
  ["Source", async (mayTakeFocus) => {
    const target = document.createElement("div");
    document.body.append(target);
    const editor = mount(SourceComponent, {
      target,
      props: { autoFocus: true, mayTakeFocus, path: "note.md", value: "text" } as ComponentProps<typeof SourceComponent>,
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
});
