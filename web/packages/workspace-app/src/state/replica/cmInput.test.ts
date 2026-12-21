// @vitest-environment jsdom

import { afterEach, describe, expect, test, vi } from "vitest";
import { EditorState, type Extension } from "@codemirror/state";
import { EditorView, ViewPlugin } from "@codemirror/view";
import {
  cmDrainInput,
  cmInputPending,
  cmInternalsFound,
  fallbackCounting,
  newInputWatch,
  noteComposing,
  noteFrame,
  watchFrozenInput,
  type InputWatch,
} from "./cmInput";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

type Fields = Record<string, unknown>;
interface Methods {
  pendingRecords(): unknown[];
  flushSoon(): void;
}

const mounted: { view: EditorView; parent: HTMLElement }[] = [];

function mount(doc = "abc", extensions: Extension = []): EditorView {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc, extensions }), parent });
  mounted.push({ view, parent });
  return view;
}

afterEach(() => {
  vi.restoreAllMocks();
  for (const { view, parent } of mounted.splice(0)) {
    view.destroy();
    parent.remove();
  }
});

function observerOf(view: EditorView): Fields {
  return (view as unknown as { observer: Fields }).observer;
}

function inputOf(view: EditorView): Fields {
  return (view as unknown as { inputState: Fields }).inputState;
}

/// Makes `view.composing` answer `composing()` on this one view; returns the
/// restore.
function fakeComposing(view: EditorView, composing: () => boolean): () => void {
  Object.defineProperty(view, "composing", { configurable: true, get: composing });
  return () => {
    delete (view as unknown as Fields).composing;
  };
}

/// Runs a composition on `view` that ends at `endedAt`, as the caller's
/// plugin updates would report it.
function endComposition(view: EditorView, watch: InputWatch, endedAt: number): void {
  let composing = true;
  const restore = fakeComposing(view, () => composing);
  try {
    noteComposing(view, watch, endedAt - 16);
    composing = false;
    noteComposing(view, watch, endedAt);
  } finally {
    restore();
  }
}

/// Writes into the content DOM behind CodeMirror's back, so its
/// MutationObserver holds records it has not delivered yet.
function typeIntoDom(view: EditorView, text: string): void {
  const line = view.contentDOM.querySelector(".cm-line");
  if (!line) throw new Error("no line in the content DOM");
  line.append(document.createTextNode(text));
}

function nextFrame(): Promise<void> {
  return new Promise((resolve) => requestAnimationFrame(() => resolve()));
}

const ALL_FOUND = {
  delayedFlush: true,
  delayedAndroidKey: true,
  flushingAndroidKey: true,
  pendingRecords: true,
  processRecords: true,
  readMutation: true,
  flushSoon: true,
  pendingIOSKey: true,
  compositionPendingChange: true,
  flush: true,
  forceFlush: true,
  clearDelayedAndroidKey: true,
  lastKeyCode: true,
  lastKeyTime: true,
  destroyed: true,
  updateState: true,
};

describe("CodeMirror internals on the locked package", () => {
  test("a fresh view carries every internal read, each of the expected type", () => {
    const view = mount();
    const observer = observerOf(view);
    const input = inputOf(view);

    expect(cmInternalsFound(view)).toEqual(ALL_FOUND);
    expect(observer.delayedFlush).toBe(-1);
    expect(observer.delayedAndroidKey).toBeNull();
    expect(observer.flushingAndroidKey).toBe(-1);
    expect(typeof observer.pendingRecords).toBe("function");
    expect(typeof observer.processRecords).toBe("function");
    expect(typeof observer.readMutation).toBe("function");
    expect(typeof observer.flushSoon).toBe("function");
    expect("pendingIOSKey" in input).toBe(true);
    expect(input.pendingIOSKey).toBeUndefined();
    expect(input.compositionPendingChange).toBe(false);
    expect((observer as unknown as Methods).pendingRecords()).toEqual([]);
    expect(typeof observer.flush).toBe("function");
    expect(typeof observer.forceFlush).toBe("function");
    expect(typeof observer.clearDelayedAndroidKey).toBe("function");
    expect(input.lastKeyCode).toBe(0);
    expect(input.lastKeyTime).toBe(0);
    const loose = view as unknown as Fields;
    expect(loose.destroyed).toBe(false);
    expect(loose.updateState).toBe(0);
  });
});

describe("watchFrozenInput", () => {
  test("restores inherited and own methods and leaves a later replacement in place", () => {
    const view = mount();
    const observer = observerOf(view);
    const process = observer.processRecords;
    const clear = observer.clearDelayedAndroidKey;
    observer.clearDelayedAndroidKey = clear;
    const stop = watchFrozenInput(view, newInputWatch(), () => true, vi.fn());
    expect(observer.processRecords).not.toBe(process);
    expect(observer.clearDelayedAndroidKey).not.toBe(clear);
    const replacement = vi.fn();
    observer.flush = replacement;
    stop();
    expect(observer.processRecords).toBe(process);
    expect(Object.hasOwn(observer, "processRecords")).toBe(false);
    expect(observer.clearDelayedAndroidKey).toBe(clear);
    expect(Object.hasOwn(observer, "clearDelayedAndroidKey")).toBe(true);
    expect(observer.flush).toBe(replacement);
    delete observer.flush;
  });

  test("a frozen flush remembers a pending iOS key even without a content range", () => {
    const view = mount();
    const block = vi.fn();
    const stop = watchFrozenInput(view, newInputWatch(), () => true, block);
    inputOf(view).pendingIOSKey = { key: "Enter", keyCode: 13, mods: 0 };
    (observerOf(view) as unknown as { flush(): void }).flush();
    stop();
    expect(block).toHaveBeenCalled();
  });

  test("a frozen flush falls back to unread records when the record processor is missing", () => {
    const view = mount();
    const observer = observerOf(view);
    const block = vi.fn();
    // An observer with its own flush implementation and no processRecords.
    observer.processRecords = undefined;
    observer.flush = vi.fn(() => false);
    const stop = watchFrozenInput(view, newInputWatch(), () => true, block);
    try {
      typeIntoDom(view, "X");
      expect((observer as unknown as { flush(): boolean }).flush()).toBe(false);
      expect(block).toHaveBeenCalled();
      expect(observer.delayedFlush).toBe(-1);
    } finally {
      stop();
      delete observer.flush;
      delete observer.processRecords;
    }
  });

  test.each(["processRecords", "clearDelayedAndroidKey", "readMutation"])(
    "a missing %s opens the composition fallback window",
    (name) => {
      const view = mount();
      const observer = observerOf(view);
      observer[name] = undefined;
      try {
        const watch = newInputWatch();
        endComposition(view, watch, 1000);
        expect(cmInputPending(view, watch, 1001)).toBe(true);
        expect(fallbackCounting(view, watch)).toBe(true);
      } finally {
        delete observer[name];
      }
    },
  );
});

describe("noteComposing", () => {
  test("opens a window only on a composing true-to-false transition", () => {
    const view = mount();
    const watch = newInputWatch();
    let composing = false;
    const restore = fakeComposing(view, () => composing);
    try {
      noteComposing(view, watch, 10);
      expect(watch.endedAt).toBeNull();
      composing = true;
      noteComposing(view, watch, 20);
      noteComposing(view, watch, 30);
      expect(watch.endedAt).toBeNull();
      expect(watch.wasComposing).toBe(true);
      composing = false;
      watch.endFrames = 5;
      noteComposing(view, watch, 40);
      expect(watch).toEqual({ wasComposing: false, endedAt: 40, endFrames: 0 });
      noteComposing(view, watch, 50);
      expect(watch.endedAt).toBe(40);
    } finally {
      restore();
    }
  });
});

describe("cmInputPending", () => {
  test("an attribute and text in the same batch leave the edit unread until the next frame", async () => {
    const view = mount();
    const line = view.contentDOM.querySelector(".cm-line")!;
    line.setAttribute("data-loading", "1");
    typeIntoDom(view, "X");
    expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
    expect({ shown: line.textContent, doc: view.state.doc.toString() }).toEqual({ shown: "abcX", doc: "abc" });
    await nextFrame();
    expect(view.state.doc.toString()).toBe("abcX");
  });

  test("a fresh idle view holds nothing, and a composition end opens no timed window", () => {
    const view = mount();
    const watch = newInputWatch();
    expect(cmInputPending(view, watch, 1000)).toBe(false);

    endComposition(view, watch, 1000);
    expect(watch.endedAt).toBe(1000);
    expect(cmInputPending(view, watch, 1000)).toBe(false);
    expect(cmInputPending(view, watch, 1001)).toBe(false);
  });

  test.each([
    ["a scheduled frame flush", "observer", "delayedFlush", 0],
    ["a delayed Android key", "observer", "delayedAndroidKey", { key: "Enter", keyCode: 13, force: true }],
    ["an Android key flush in flight", "observer", "flushingAndroidKey", 0],
    ["a pending iOS key", "input", "pendingIOSKey", { key: "Enter", keyCode: 13, mods: 0 }],
  ] as const)("%s alone is pending, and the records are left untaken", (_name, owner, field, value) => {
    const view = mount();
    typeIntoDom(view, "x");
    const target = owner === "observer" ? observerOf(view) : inputOf(view);
    const take = vi.spyOn(observerOf(view) as unknown as Methods, "pendingRecords");
    const rest = target[field];
    target[field] = value;
    try {
      expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
      expect(take).not.toHaveBeenCalled();
    } finally {
      target[field] = rest;
    }
    expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
    expect(take).toHaveBeenCalledTimes(1);
  });

  test("unread mutation records are pending, and CodeMirror reads them at the next frame", async () => {
    const view = mount("abc");
    const flushSoon = vi.spyOn(observerOf(view) as unknown as Methods, "flushSoon");
    typeIntoDom(view, "X");

    expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
    expect(flushSoon).toHaveBeenCalledTimes(1);
    expect(observerOf(view).delayedFlush).not.toBe(-1);

    await nextFrame();
    expect(view.state.doc.toString()).toBe("abcX");
    expect(cmInputPending(view, newInputWatch(), 0)).toBe(false);
  });

  test.each([
    ["for every record", () => true],
    ["after a record it reads as decoration", (call: number) => call > 1],
  ] as const)("a batch CodeMirror fails to read %s is pending and kept for the next frame", async (_name, fails) => {
    const view = mount("abc");
    const observer = observerOf(view);
    const flushSoon = vi.spyOn(observer as unknown as Methods, "flushSoon");
    const process = vi.spyOn(observer as unknown as { processRecords(): unknown }, "processRecords");
    view.contentDOM.querySelector(".cm-line")!.setAttribute("data-loading", "1");
    typeIntoDom(view, "X");
    let calls = 0;
    observer.readMutation = () => {
      calls += 1;
      if (fails(calls)) throw new Error("unreadable record");
      return null;
    };
    try {
      expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
      expect({
        processed: process.mock.calls.length,
        queued: (observer as unknown as Methods).pendingRecords().length,
        flushes: flushSoon.mock.calls.length,
      }).toEqual({ processed: 0, queued: 2, flushes: 1 });
    } finally {
      delete observer.readMutation;
    }

    await nextFrame();
    expect(view.state.doc.toString()).toBe("abcX");
  });

  test("unread records after a composition end with a flush queued are pending without a frame flush", () => {
    const view = mount("abc");
    const input = inputOf(view);
    const flushSoon = vi.spyOn(observerOf(view) as unknown as Methods, "flushSoon");
    typeIntoDom(view, "X");
    input.compositionPendingChange = true;
    try {
      expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
      expect(flushSoon).not.toHaveBeenCalled();
      expect(observerOf(view).delayedFlush).toBe(-1);
    } finally {
      input.compositionPendingChange = false;
    }
  });

  test("records an end's own microtask reads are left to it", async () => {
    const view = mount("abc");
    const observer = observerOf(view) as unknown as Methods & { flush(): void };
    const flushSoon = vi.spyOn(observer, "flushSoon");
    typeIntoDom(view, "X");
    inputOf(view).compositionPendingChange = true;
    // CodeMirror's flush for the end, queued as its compositionend queues it.
    void Promise.resolve().then(() => observer.flush());

    expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
    await Promise.resolve();
    expect(view.state.doc.toString()).toBe("abcX");
    expect(flushSoon).not.toHaveBeenCalled();
    expect(observerOf(view).delayedFlush).toBe(-1);
  });

  test("records taken while a stale end flag is set are read at the next frame", async () => {
    const view = mount("abc");
    const flushSoon = vi.spyOn(observerOf(view) as unknown as Methods, "flushSoon");
    typeIntoDom(view, "X");
    // Left set by an earlier end that brought no change, with no flush queued.
    inputOf(view).compositionPendingChange = true;

    expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
    expect(flushSoon).not.toHaveBeenCalled();
    await Promise.resolve();
    expect(flushSoon).toHaveBeenCalledTimes(1);
    expect(observerOf(view).delayedFlush).not.toBe(-1);

    await nextFrame();
    expect(view.state.doc.toString()).toBe("abcX");
    expect(cmInputPending(view, newInputWatch(), 0)).toBe(false);
  });

  test("records taken while a stale end flag is set schedule nothing once the view is destroyed", async () => {
    const view = mount("abc");
    const flushSoon = vi.spyOn(observerOf(view) as unknown as Methods, "flushSoon");
    typeIntoDom(view, "X");
    inputOf(view).compositionPendingChange = true;
    expect(cmInputPending(view, newInputWatch(), 0)).toBe(true);
    view.destroy();
    await Promise.resolve();
    expect(flushSoon).not.toHaveBeenCalled();
  });
});

describe("cmDrainInput", () => {
  test.each(["processRecords", "readMutation"])("leaves unread edits alone without %s", (name) => {
    const view = mount();
    const observer = observerOf(view);
    const flush = vi.fn();
    observer.forceFlush = flush;
    typeIntoDom(view, "X");
    observer[name] = undefined;
    try {
      cmDrainInput(view);
      expect(flush).not.toHaveBeenCalled();
      expect(view.state.doc.toString()).toBe("abc");
    } finally {
      delete observer[name];
      delete observer.forceFlush;
    }
    cmDrainInput(view);
    expect(view.state.doc.toString()).toBe("abcX");
  });

  test("reads unread DOM input into the state at once", () => {
    const view = mount("abc");
    typeIntoDom(view, "X");
    cmDrainInput(view);
    expect(view.state.doc.toString()).toBe("abcX");
    expect(observerOf(view).delayedFlush).toBe(-1);
    expect((observerOf(view) as unknown as Methods).pendingRecords()).toEqual([]);
  });

  test("reads input held for a frame flush at once, and cancels that flush", () => {
    const view = mount("abc");
    typeIntoDom(view, "X");
    (observerOf(view) as unknown as Methods).flushSoon();
    expect(observerOf(view).delayedFlush).not.toBe(-1);
    cmDrainInput(view);
    expect(view.state.doc.toString()).toBe("abcX");
    expect(observerOf(view).delayedFlush).toBe(-1);
  });

  test("dispatches nothing when nothing waits", () => {
    const view = mount("abc");
    const state = view.state;
    cmDrainInput(view);
    expect(view.state).toBe(state);
  });

  test("does nothing to a destroyed view", () => {
    const view = mount("abc");
    typeIntoDom(view, "X");
    view.destroy();
    const state = view.state;
    expect(() => cmDrainInput(view)).not.toThrow();
    expect(view.state).toBe(state);
  });

  test("does nothing inside the view's own update", () => {
    let drainDuringUpdate = false;
    const outcomes: string[] = [];
    const view = mount("abc", ViewPlugin.define((v) => ({
      update(): void {
        if (!drainDuringUpdate) return;
        drainDuringUpdate = false;
        typeIntoDom(v, "X");
        try {
          cmDrainInput(v);
          outcomes.push(v.state.doc.toString());
        } catch (err) {
          outcomes.push(String(err));
        }
      },
    })));
    drainDuringUpdate = true;
    view.dispatch({ selection: { anchor: 1 } });
    expect(outcomes).toEqual(["abc"]);
  });

  test("does nothing when an internal it needs is missing", () => {
    const view = mount("abc");
    const observer = observerOf(view);
    observer.forceFlush = undefined;
    try {
      expect(cmInternalsFound(view)).toEqual({ ...ALL_FOUND, forceFlush: false });
      typeIntoDom(view, "X");
      cmDrainInput(view);
      expect(view.state.doc.toString()).toBe("abc");
    } finally {
      delete observer.forceFlush;
    }
  });
});

describe("fallbackCounting", () => {
  test("asks for frames after an end only while an internal is missing and two frames are not yet counted", () => {
    const view = mount();
    const watch = newInputWatch();
    endComposition(view, watch, 1000);
    expect(fallbackCounting(view, watch)).toBe(false);

    const input = inputOf(view);
    delete input.pendingIOSKey;
    try {
      expect(fallbackCounting(view, newInputWatch())).toBe(false);
      expect(fallbackCounting(view, watch)).toBe(true);
      noteFrame(watch);
      expect(fallbackCounting(view, watch)).toBe(true);
      noteFrame(watch);
      expect(fallbackCounting(view, watch)).toBe(false);
    } finally {
      input.pendingIOSKey = undefined;
    }
  });
});

describe("cmInputPending with internals missing", () => {
  /// Swaps the view's observer for one that carries none of the fields.
  function withoutObserver(view: EditorView, run: () => void): void {
    const loose = view as unknown as Fields;
    const real = loose.observer;
    loose.observer = {};
    try {
      run();
    } finally {
      loose.observer = real;
    }
  }

  test("a composition end holds for two frames and 50 ms, then releases", () => {
    const view = mount();
    withoutObserver(view, () => {
      expect(cmInternalsFound(view)).toEqual({
        ...ALL_FOUND,
        delayedFlush: false,
        delayedAndroidKey: false,
        flushingAndroidKey: false,
        pendingRecords: false,
        processRecords: false,
        readMutation: false,
        flushSoon: false,
        flush: false,
        forceFlush: false,
        clearDelayedAndroidKey: false,
      });
      const watch = newInputWatch();
      expect(cmInputPending(view, watch, 900)).toBe(false);

      endComposition(view, watch, 1000);
      expect(cmInputPending(view, watch, 1000)).toBe(true);
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1016)).toBe(true);
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1032)).toBe(true);
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1050)).toBe(false);
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1066)).toBe(false);
    });
  });

  test("many readings within one frame do not close the window", () => {
    const view = mount();
    withoutObserver(view, () => {
      const watch = newInputWatch();
      endComposition(view, watch, 1000);
      for (let reading = 0; reading < 10; reading += 1) {
        expect(cmInputPending(view, watch, 1100)).toBe(true);
      }
      noteFrame(watch);
      for (let reading = 0; reading < 10; reading += 1) {
        expect(cmInputPending(view, watch, 1116)).toBe(true);
      }
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1132)).toBe(false);
    });
  });

  test("the window lasts two frames even when 50 ms passed before the first", () => {
    const view = mount();
    withoutObserver(view, () => {
      const watch = newInputWatch();
      endComposition(view, watch, 1000);
      expect(cmInputPending(view, watch, 1100)).toBe(true);
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1200)).toBe(true);
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1300)).toBe(false);
    });
  });

  test("one missing input field is enough to use the window", () => {
    const view = mount();
    const input = inputOf(view);
    delete input.pendingIOSKey;
    try {
      expect(cmInternalsFound(view)).toEqual({ ...ALL_FOUND, pendingIOSKey: false });
      const watch = newInputWatch();
      expect(cmInputPending(view, watch, 900)).toBe(false);
      endComposition(view, watch, 1000);
      expect(cmInputPending(view, watch, 1000)).toBe(true);
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1016)).toBe(true);
      noteFrame(watch);
      expect(cmInputPending(view, watch, 1050)).toBe(false);
    } finally {
      input.pendingIOSKey = undefined;
    }
  });
});
