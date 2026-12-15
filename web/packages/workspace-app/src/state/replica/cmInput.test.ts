// @vitest-environment jsdom

import { afterEach, describe, expect, test, vi } from "vitest";
import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { cmInputPending, cmInternalsFound, newInputWatch, noteComposing, noteFrame, type InputWatch } from "./cmInput";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

type Fields = Record<string, unknown>;
interface Methods {
  pendingRecords(): unknown[];
  flushSoon(): void;
}

const mounted: { view: EditorView; parent: HTMLElement }[] = [];

function mount(doc = "abc"): EditorView {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc }), parent });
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
  flushSoon: true,
  pendingIOSKey: true,
  compositionPendingChange: true,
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
    expect(typeof observer.flushSoon).toBe("function");
    expect("pendingIOSKey" in input).toBe(true);
    expect(input.pendingIOSKey).toBeUndefined();
    expect(input.compositionPendingChange).toBe(false);
    expect((observer as unknown as Methods).pendingRecords()).toEqual([]);
  });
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
        flushSoon: false,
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
