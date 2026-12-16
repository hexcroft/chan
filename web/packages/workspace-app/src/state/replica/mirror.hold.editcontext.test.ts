// @vitest-environment jsdom
//
// The composition hold on Android Chrome with EditContext, where a
// composition ends with no DOM signal and no view update: CodeMirror's
// context handler only resets its composing count. CodeMirror decides on
// EditContext from the user agent and `window.EditContext` when a view is
// built, and reads the agent once, when it loads, so both are set before
// anything imports it.

import { vi } from "vitest";

const contextListeners = vi.hoisted(() => {
  Object.defineProperty(navigator, "userAgent", {
    configurable: true,
    value: "Mozilla/5.0 (Linux; Android 15; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36",
  });
  const listeners: string[] = [];
  /// The part of EditContext CodeMirror drives: its text and selection, and
  /// the events it listens to. Bounds updates do nothing in a page with no
  /// layout.
  class EditContextShim extends EventTarget {
    text: string;
    selectionStart: number;
    selectionEnd: number;
    constructor(init: { text?: string; selectionStart?: number; selectionEnd?: number } = {}) {
      super();
      this.text = init.text ?? "";
      this.selectionStart = init.selectionStart ?? 0;
      this.selectionEnd = init.selectionEnd ?? 0;
    }
    override addEventListener(...args: Parameters<EventTarget["addEventListener"]>): void {
      listeners.push(args[0]);
      super.addEventListener(...args);
    }
    updateText(start: number, end: number, text: string): void {
      this.text = this.text.slice(0, start) + text + this.text.slice(end);
    }
    updateSelection(start: number, end: number): void {
      this.selectionStart = start;
      this.selectionEnd = end;
    }
    updateSelectionBounds(): void {}
    updateControlBounds(): void {}
    updateCharacterBounds(): void {}
    attachedElements(): Element[] {
      return [];
    }
  }
  Object.defineProperty(window, "EditContext", { configurable: true, value: EditContextShim });
  return listeners;
});

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, type MockInstance } from "vitest";
import { cmInternalsFound } from "./cmInput";
import { createMirror, type Mirror } from "./mirror";
import { loadReplica } from "./replica";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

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

type Side = { view: EditorView; updates: () => number };

function open(hub: Mirror): Side {
  let updates = 0;
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({
    state: EditorState.create({
      doc: hub.text(),
      extensions: [hub.extension(), EditorView.updateListener.of(() => void (updates += 1))],
    }),
    parent,
  });
  views.push(view);
  return { view, updates: () => updates };
}

function contextOf(view: EditorView): EventTarget {
  const context = (view.contentDOM as HTMLElement & { editContext?: EventTarget }).editContext;
  if (!context) throw new Error("no EditContext on the view");
  return context;
}

function contextEvent(type: string, fields: Record<string, unknown> = {}): Event {
  return Object.assign(new Event(type), fields);
}

/// A composition through the context: its start and a preedit `x` typed
/// at 2, read by CodeMirror's own handlers. The view composes after it.
function composeX(view: EditorView): void {
  const context = contextOf(view);
  context.dispatchEvent(contextEvent("compositionstart"));
  context.dispatchEvent(contextEvent("textupdate", {
    updateRangeStart: 2,
    updateRangeEnd: 2,
    text: "x",
    selectionStart: 3,
    selectionEnd: 3,
  }));
}

/// One release tick: its frame, then its timeout.
async function tick(): Promise<void> {
  vi.advanceTimersToNextFrame();
  await vi.advanceTimersByTimeAsync(1);
}

function expectInStep(hub: Mirror, text: string): void {
  expect(hub.text()).toBe(text);
  for (const view of hub.views()) {
    expect(view.state.doc.toString()).toBe(text);
    expect(hub.lagOf(view)).toBeNull();
  }
}

describe("EditContext composition hold", () => {
  test("CodeMirror takes its EditContext input path", () => {
    const { view } = open(newHub("abc"));
    expect(navigator.userAgent).toContain("Chrome/131");
    expect(contextOf(view)).toBeInstanceOf(EventTarget);
  });

  test("an end with no update and no DOM signal is released within two ticks", async () => {
    const hub = newHub("abc");
    const sibling = open(hub);
    const b = open(hub);
    contextListeners.length = 0;
    b.view.dispatch({ selection: { anchor: 2 } });
    const context = contextOf(b.view);
    composeX(b.view);
    expect(b.view.composing).toBe(true);
    expect(b.view.state.doc.toString()).toBe("abxc");
    expect(hub.text()).toBe("abxc");

    sibling.view.dispatch({ changes: { from: 0, insert: "Z" } });
    expect(hub.lagOf(b.view)).not.toBeNull();
    await tick();
    await tick();
    expect(hub.lagOf(b.view)).not.toBeNull();

    const updates = b.updates();
    context.dispatchEvent(contextEvent("compositionend"));
    expect(b.view.composing).toBe(false);
    await tick();
    await tick();
    expectInStep(hub, "Zabxc");
    // The release is the only update after the end.
    expect(b.updates()).toBe(updates + 1);
    // Nothing of the hub's listens on the context.
    expect(contextListeners).toEqual([]);
    expect(errors).not.toHaveBeenCalled();
  });

  test("with CodeMirror's flags missing, an end holds for two frames from its first reading, then releases", async () => {
    const hub = newHub("abc");
    const sibling = open(hub);
    const b = open(hub);
    const observer = (b.view as unknown as { observer: Record<string, unknown> }).observer;
    delete observer.delayedAndroidKey;
    delete observer.flushingAndroidKey;
    expect(cmInternalsFound(b.view)).toMatchObject({ delayedAndroidKey: false, flushingAndroidKey: false });

    b.view.dispatch({ selection: { anchor: 2 } });
    composeX(b.view);
    sibling.view.dispatch({ changes: { from: 0, insert: "Z" } });
    await tick();
    contextOf(b.view).dispatchEvent(contextEvent("compositionend"));

    // Frames far apart in wall time, so only the frame count keeps the
    // window open: the first reading after the end and the next one hold.
    let wall = Date.now();
    vi.spyOn(Date, "now").mockImplementation(() => wall);
    for (const held of [true, true, false]) {
      wall += 60;
      await tick();
      expect(hub.lagOf(b.view) !== null).toBe(held);
    }
    expectInStep(hub, "Zabxc");
  });

  // Nothing is delivered to the view while it composes, so no hold reads
  // its composition: only the view's own updates see it start, and the end
  // that follows, with no update of its own, is known by that alone.
  test("with CodeMirror's flags missing, a change that arrives just after an end, with nothing delivered during the composition, is held for the window", async () => {
    const hub = newHub("abc");
    const sibling = open(hub);
    const b = open(hub);
    const observer = (b.view as unknown as { observer: Record<string, unknown> }).observer;
    delete observer.delayedAndroidKey;
    delete observer.flushingAndroidKey;

    b.view.dispatch({ selection: { anchor: 2 } });
    composeX(b.view);
    contextOf(b.view).dispatchEvent(contextEvent("compositionend"));
    const ended = { composing: b.view.composing, lag: hub.lagOf(b.view) };
    sibling.view.dispatch({ changes: { from: 0, insert: "Z" } });
    const arrived = { lag: hub.lagOf(b.view)?.toJSON() ?? null, doc: b.view.state.doc.toString() };
    // Two frames and 50 ms past the end, it is released.
    for (let i = 0; i < 4; i += 1) await tick();

    expect({ ended, arrived }).toEqual({ ended: { composing: false, lag: null }, arrived: { lag: [[0, "Z"], 4], doc: "abxc" } });
    expectInStep(hub, "Zabxc");
  });
});
