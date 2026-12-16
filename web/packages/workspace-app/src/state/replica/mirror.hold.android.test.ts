// @vitest-environment jsdom
//
// The composition hold on Android Chrome without EditContext, where
// CodeMirror reads a composition's end, and a delayed Enter or Backspace, at
// the next animation frame. A transaction dispatched before that read throws
// the input away. CodeMirror reads the user agent once, when it loads, so the
// agent is set before anything imports it.

import { vi } from "vitest";

vi.hoisted(() => {
  Object.defineProperty(navigator, "userAgent", {
    configurable: true,
    value: "Mozilla/5.0 (Linux; Android 15; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.6367.219 Mobile Safari/537.36",
  });
});

import { insertNewline } from "@codemirror/commands";
import { EditorState, type Extension } from "@codemirror/state";
import { EditorView, ViewPlugin, keymap, type ViewUpdate } from "@codemirror/view";
import { flushSync, mount, unmount, type ComponentProps } from "svelte";
import { afterEach, beforeEach, describe, expect, test, type MockInstance } from "vitest";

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

import { pendingTimers } from "../../__tests__/fakeTimers";
import { installEditorDom } from "../../__tests__/wysiwyg";
import Source from "../../editor/Source.svelte";
import Wysiwyg from "../../editor/Wysiwyg.svelte";
import { cmDrainInput } from "./cmInput";
import { createMirror, type Mirror } from "./mirror";
import { loadReplica } from "./replica";

installEditorDom();

const N = "\u4f60";

let views: EditorView[] = [];
const mounted: Array<ReturnType<typeof mount>> = [];
let errors: MockInstance<typeof console.error>;

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame", "Date"] });
  errors = vi.spyOn(console, "error");
});

afterEach(() => {
  for (const component of mounted.splice(0)) unmount(component);
  for (const view of views.splice(0)) view.destroy();
  document.body.innerHTML = "";
  vi.useRealTimers();
  // A test that expects an error counts it and clears the spy; any other
  // error, a plugin's crash or a held change that did not apply, fails it.
  const logged = errors.mock.calls.map((call) => call.map(String).join(" "));
  errors.mockRestore();
  expect(logged, "an error was logged").toEqual([]);
});

function newHub(text: string): Mirror {
  const load = {
    workspaceWindow: true,
    draft: false,
    editableText: true,
    content: text,
    authorityEpoch: null,
    authorityVersion: null,
    mtimeNs: null,
    maxEditableBytes: 1 << 21,
  };
  return createMirror(loadReplica(load, "self"), 1 << 21, { text() {}, caret() {} });
}

function open(hub: Mirror, extensions: Extension = []): EditorView {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({
    state: EditorState.create({ doc: hub.text(), extensions: [extensions, hub.extension()] }),
    parent,
  });
  views.push(view);
  return view;
}

type Kind = "plain" | "Source" | "Wysiwyg";

/// A view of `hub` as each surface builds it: a bare CodeMirror view, or the
/// real editor component with value sync off.
async function openAs(kind: Kind, hub: Mirror): Promise<EditorView> {
  if (kind === "plain") return open(hub);
  const target = document.createElement("div");
  document.body.append(target);
  const common = { value: hub.text(), autoFocus: false, valueSync: false, extraExtensions: [hub.extension()] };
  mounted.push(
    kind === "Source"
      ? mount(Source, { target, props: { ...common, path: "note.txt" } satisfies ComponentProps<typeof Source> })
      : mount(Wysiwyg, { target, props: { ...common, currentPath: "note.md" } satisfies ComponentProps<typeof Wysiwyg> }),
  );
  flushSync();
  const content = target.querySelector<HTMLElement>(".cm-content");
  const view = content ? EditorView.findFromDOM(content) : null;
  if (!view) throw new Error("no editor view");
  return view;
}

/// The test seam on `composing`, for a view that only needs to hold.
function seam(view: EditorView): { composing: boolean } {
  const state = { composing: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => state.composing });
  return state;
}

function lineText(view: EditorView): Text {
  const node = view.contentDOM.querySelector(".cm-line")?.firstChild;
  if (!(node instanceof Text)) throw new Error("no text in the first line");
  return node;
}

/// What the browser does to the DOM for an IME on Android: a composition
/// start, then the preedit written into the line's text.
async function startPreedit(view: EditorView, preedit: string): Promise<void> {
  view.contentDOM.dispatchEvent(new CompositionEvent("compositionstart"));
  lineText(view).data = preedit;
  await vi.advanceTimersByTimeAsync(0);
}

/// The commit written into the DOM and the composition ended in the same
/// task, as Android's IME does.
function commitInDom(view: EditorView, text: string, data: string): void {
  lineText(view).data = text;
  view.contentDOM.dispatchEvent(new CompositionEvent("compositionend", { data }));
}

/// A key event as Android Chrome sends it, with its legacy key code.
function androidKey(view: EditorView, key: string, keyCode: number): void {
  const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
  Object.defineProperty(event, "keyCode", { value: keyCode });
  view.contentDOM.dispatchEvent(event);
}

type Observer = { delayedFlush: number; delayedAndroidKey: unknown; flushingAndroidKey: number; pendingRecords(): unknown[] };

function observerOf(view: EditorView): Observer {
  return (view as unknown as { observer: Observer }).observer;
}

async function frame(): Promise<void> {
  await vi.advanceTimersByTimeAsync(17);
}

function expectInStep(hub: Mirror, text: string): void {
  expect(hub.text()).toBe(text);
  for (const view of hub.views()) {
    expect(view.state.doc.toString()).toBe(text);
    expect(view.contentDOM.textContent).toBe(text.replace(/\n/g, ""));
    expect(hub.lagOf(view)).toBeNull();
  }
}

describe("Android composition hold", () => {
  test("CodeMirror takes its content-DOM input path, with no EditContext", () => {
    const view = open(newHub("abc"));
    expect(navigator.userAgent).toContain("Android");
    expect("EditContext" in window).toBe(false);
    expect((view.contentDOM as HTMLElement & { editContext?: unknown }).editContext ?? null).toBeNull();
  });

  for (const kind of ["plain", "Source", "Wysiwyg"] as const) {
    test(`a commit CodeMirror reads at the next frame lands once over a held prefix (${kind})`, async () => {
      const hub = newHub("abc");
      const sibling = open(hub);
      const view = await openAs(kind, hub);
      view.dispatch({ selection: { anchor: 2 } });

      await startPreedit(view, "abnihc");
      expect(view.composing).toBe(true);
      expect(hub.text()).toBe("abnihc");

      sibling.dispatch({ changes: { from: 0, insert: "Z" } });
      expect(hub.lagOf(view)?.toJSON()).toEqual([[0, "Z"], 6]);

      commitInDom(view, `ab${N}c`, N);
      expect(view.composing).toBe(false);
      expect(observerOf(view).delayedFlush).toBeGreaterThanOrEqual(0);
      await vi.advanceTimersByTimeAsync(0);
      expect(view.state.doc.toString()).toBe("abnihc");

      await frame();
      await frame();
      expectInStep(hub, `Zab${N}c`);
      expect(errors).not.toHaveBeenCalled();
    });
  }

  test("a composition end between the tick's frame and its timeout is read before the release", async () => {
    const hub = newHub("abc");
    const sibling = open(hub);
    const view = open(hub);
    view.dispatch({ selection: { anchor: 2 } });
    await startPreedit(view, "abnihc");
    sibling.dispatch({ changes: { from: 0, insert: "Z" } });

    // The tick's frame runs while the view composes.
    vi.advanceTimersToNextFrame();
    expect(hub.lagOf(view)).not.toBeNull();

    // The end comes before the tick's timeout, and CodeMirror puts its read
    // off to the next frame.
    commitInDom(view, `ab${N}c`, N);
    await vi.advanceTimersByTimeAsync(1);
    expect(hub.lagOf(view)).not.toBeNull();
    expect(view.state.doc.toString()).toBe("abnihc");

    await frame();
    await frame();
    expectInStep(hub, `Zab${N}c`);
    expect(hub.text().split(N)).toHaveLength(2);
  });

  test("a delayed Enter in the tick's window lands once, after the hold", async () => {
    const hub = newHub("ab");
    const sibling = open(hub);
    const view = open(hub, keymap.of([{ key: "Enter", run: insertNewline }]));
    view.dispatch({ selection: { anchor: 2 } });
    const ime = seam(view);
    ime.composing = true;
    sibling.dispatch({ changes: { from: 0, insert: "Z" } });
    ime.composing = false;

    vi.advanceTimersToNextFrame();
    androidKey(view, "Enter", 13);
    expect(observerOf(view).delayedAndroidKey).not.toBeNull();
    await vi.advanceTimersByTimeAsync(1);
    expect(hub.lagOf(view)).not.toBeNull();
    expect(observerOf(view).delayedAndroidKey).not.toBeNull();

    await frame();
    await frame();
    expectInStep(hub, "Zab\n");
  });

  test("a delayed Enter with unread DOM input keeps both", async () => {
    const hub = newHub("abc");
    const sibling = open(hub);
    const view = open(hub, keymap.of([{ key: "Enter", run: insertNewline }]));
    view.dispatch({ selection: { anchor: 2 } });
    const ime = seam(view);
    ime.composing = true;
    sibling.dispatch({ changes: { from: 0, insert: "Z" } });
    ime.composing = false;

    vi.advanceTimersToNextFrame();
    // The key, then what the browser wrote for the typing and the key: X
    // and a new line holding the rest.
    androidKey(view, "Enter", 13);
    const line = view.contentDOM.querySelector(".cm-line")!;
    lineText(view).data = "abX";
    const next = document.createElement("div");
    next.className = "cm-line";
    next.textContent = "c";
    line.after(next);
    await vi.advanceTimersByTimeAsync(1);
    expect(observerOf(view).delayedAndroidKey).not.toBeNull();
    expect(observerOf(view).pendingRecords().length).toBeGreaterThan(0);
    expect(hub.lagOf(view)).not.toBeNull();

    await frame();
    await frame();
    expect(hub.text()).toBe("ZabX\nc");
    expect(view.state.doc.toString()).toBe("ZabX\nc");
    expect(hub.lagOf(view)).toBeNull();
  });
});

describe("Android input read before a view goes", () => {
  for (const kind of ["Source", "Wysiwyg"] as const) {
    test(`a commit CodeMirror would read at the next frame reaches T when the ${kind} editor is replaced first`, async () => {
      const hub = newHub("abc");
      const sibling = open(hub);
      const view = await openAs(kind, hub);
      view.dispatch({ selection: { anchor: 2 } });
      await startPreedit(view, "abnihc");
      expect(view.composing).toBe(true);
      sibling.dispatch({ changes: { from: 0, insert: "Z" } });
      commitInDom(view, `ab${N}c`, N);
      expect(observerOf(view).delayedFlush).toBeGreaterThanOrEqual(0);
      await vi.advanceTimersByTimeAsync(0);
      expect(hub.busy()).toBe(true);

      // A mode switch: the editor goes before its frame, and the other
      // editor opens on T.
      await unmount(mounted.pop()!);
      expect(hub.text()).toBe(`Zab${N}c`);
      await openAs(kind === "Source" ? "Wysiwyg" : "Source", hub);
      await frame();
      await frame();
      expectInStep(hub, `Zab${N}c`);
      expect(hub.text().split(N)).toHaveLength(2);
    });
  }

  test("a plain view destroyed with a commit unread hands it to T and leaves no timer", async () => {
    const hub = newHub("abc");
    const view = open(hub);
    view.dispatch({ selection: { anchor: 2 } });
    await startPreedit(view, "abnihc");
    commitInDom(view, `ab${N}c`, N);
    expect(observerOf(view).delayedFlush).toBeGreaterThanOrEqual(0);
    view.destroy();
    views = views.filter((v) => v !== view);
    expect(hub.views()).toEqual([]);
    expect(hub.text()).toBe(`ab${N}c`);
    expect(pendingTimers()).toBe(0);
  });

  test("the input a destroyed view reads reaches every other plugin before that plugin goes", async () => {
    const hub = newHub("abc");
    const seen: string[] = [];
    let gone = false;
    // Listed before the hub's extension, so at the same precedence it would
    // be destroyed before the hub's plugin reads the view's input.
    const watcher = ViewPlugin.define(() => ({
      update(u: ViewUpdate): void {
        if (u.docChanged) seen.push(gone ? "after its destroy" : u.state.doc.toString());
      },
      destroy(): void {
        gone = true;
      },
    }));
    const view = open(hub, watcher);
    view.dispatch({ selection: { anchor: 2 } });
    await startPreedit(view, "abnihc");
    seen.length = 0;
    commitInDom(view, `ab${N}c`, N);
    view.destroy();
    views = views.filter((v) => v !== view);
    expect(seen).toEqual([`ab${N}c`]);
    expect(hub.text()).toBe(`ab${N}c`);
  });

  test("drainInput reads a deferred commit at once and sends it to T and the other views", async () => {
    const hub = newHub("abc");
    const sibling = open(hub);
    const view = open(hub);
    view.dispatch({ selection: { anchor: 2 } });
    await startPreedit(view, "abnihc");
    sibling.dispatch({ changes: { from: 0, insert: "Z" } });
    commitInDom(view, `ab${N}c`, N);
    expect(observerOf(view).delayedFlush).toBeGreaterThanOrEqual(0);

    hub.drainInput();
    expect(observerOf(view).delayedFlush).toBe(-1);
    expect(view.state.doc.toString()).toBe(`ab${N}c`);
    expect(hub.text()).toBe(`Zab${N}c`);
    expect(sibling.state.doc.toString()).toBe(`Zab${N}c`);

    await frame();
    await frame();
    expectInStep(hub, `Zab${N}c`);
    expect(hub.text().split(N)).toHaveLength(2);
  });

  test("a delayed Enter the DOM never showed runs once when drained", async () => {
    const hub = newHub("ab");
    const view = open(hub, keymap.of([{ key: "Enter", run: insertNewline }]));
    view.dispatch({ selection: { anchor: 2 } });
    androidKey(view, "Enter", 13);
    expect(observerOf(view).delayedAndroidKey).not.toBeNull();

    cmDrainInput(view);
    expect(observerOf(view).delayedAndroidKey).toBeNull();
    expect(observerOf(view).flushingAndroidKey).toBe(-1);
    expect(view.state.doc.toString()).toBe("ab\n");
    expect(hub.text()).toBe("ab\n");

    await frame();
    await frame();
    expectInStep(hub, "ab\n");
  });

  test("a delayed Enter whose effect is in the DOM is read once when drained", async () => {
    const hub = newHub("abc");
    const view = open(hub, keymap.of([{ key: "Enter", run: insertNewline }]));
    view.dispatch({ selection: { anchor: 2 } });
    androidKey(view, "Enter", 13);
    const line = view.contentDOM.querySelector(".cm-line")!;
    lineText(view).data = "abX";
    const next = document.createElement("div");
    next.className = "cm-line";
    next.textContent = "c";
    line.after(next);

    cmDrainInput(view);
    expect(observerOf(view).delayedAndroidKey).toBeNull();
    expect(view.state.doc.toString()).toBe("abX\nc");

    await frame();
    await frame();
    expectInStep(hub, "abX\nc");
  });
});

describe("unread input after a composition end that left CodeMirror's flag set", () => {
  // A commit whose text equals the preedit gives CodeMirror nothing to
  // apply, so its flag for the end's change stays set after its frame read.
  for (const yielded of [false, true]) {
    test(`input typed next is read and lands over a held prefix${yielded ? ", with a microtask before the prefix" : ""}`, async () => {
      const hub = newHub("abc");
      const sibling = open(hub);
      const view = open(hub);
      view.dispatch({ selection: { anchor: 2 } });
      await startPreedit(view, "abnihc");
      commitInDom(view, "abnihc", "nih");
      await vi.advanceTimersByTimeAsync(120);
      expect(observerOf(view).delayedFlush).toBe(-1);
      expect((view as unknown as { inputState: { compositionPendingChange: boolean } }).inputState.compositionPendingChange).toBe(true);

      lineText(view).data = "abnihXc";
      if (yielded) await Promise.resolve();
      sibling.dispatch({ changes: { from: 0, insert: "Z" } });
      await vi.advanceTimersByTimeAsync(150);
      expectInStep(hub, "ZabnihXc");
      expect(hub.busy()).toBe(false);
    });
  }
});
