// @vitest-environment jsdom
//
// The composition hold on desktop Chrome, where CodeMirror reads a
// composition's end in a microtask. CodeMirror reads the user agent once, when
// it loads, so the agent is set before anything imports it.

import { vi } from "vitest";

vi.hoisted(() => {
  Object.defineProperty(navigator, "userAgent", {
    configurable: true,
    value: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
  });
});

import { history, undo } from "@codemirror/commands";
import { EditorState, Transaction } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, type MockInstance } from "vitest";
import { pendingTimers } from "../../__tests__/fakeTimers";
import { createMirror, mirrored, type Mirror, type MirrorOptions } from "./mirror";
import { loadReplica, queueOf } from "./replica";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const J = "\u65e5\u672c";
const N = "\u4f60";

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

function newHub(text: string, options?: MirrorOptions): Mirror {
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
  return createMirror(loadReplica(load, "self"), 1 << 21, { text() {}, caret() {} }, options);
}

type Side = { view: EditorView; transactions: Transaction[] };

function open(hub: Mirror, doc = hub.text()): Side {
  const transactions: Transaction[] = [];
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({
    state: EditorState.create({
      doc,
      extensions: [
        history(),
        hub.extension(),
        EditorView.updateListener.of((u) => transactions.push(...u.transactions)),
      ],
    }),
    parent,
  });
  views.push(view);
  return { view, transactions };
}

/// The test seam on `composing` (and `compositionStarted`): the view answers
/// what the test sets.
function seam(view: EditorView): { composing: boolean; started: boolean } {
  const state = { composing: false, started: false };
  Object.defineProperty(view, "composing", { configurable: true, get: () => state.composing });
  Object.defineProperty(view, "compositionStarted", { configurable: true, get: () => state.started || state.composing });
  return state;
}

function insert(view: EditorView, at: number, text: string, userEvent = "input.type"): void {
  view.dispatch({ changes: { from: at, insert: text }, selection: { anchor: at + text.length }, userEvent });
}

function replace(view: EditorView, from: number, to: number, text: string): void {
  view.dispatch({ changes: { from, to, insert: text }, selection: { anchor: from + text.length }, userEvent: "input.type.compose" });
}

/// Every view maps to T through its lag.
function expectInvariant(hub: Mirror): void {
  for (const view of hub.views()) {
    const lag = hub.lagOf(view);
    expect(lag === null ? view.state.doc.toString() : lag.apply(view.state.doc).toString()).toBe(hub.text());
  }
}

function expectInStep(hub: Mirror, text: string): void {
  expect(hub.text()).toBe(text);
  for (const view of hub.views()) {
    expect(view.state.doc.toString()).toBe(text);
    expect(hub.lagOf(view)).toBeNull();
  }
}

function flushes(side: Side): Transaction[] {
  return side.transactions.filter((tr) => tr.annotation(mirrored) === true);
}

/// One release tick: its frame, then its timeout, with microtasks between.
async function frame(): Promise<void> {
  await vi.advanceTimersByTimeAsync(17);
}

describe("desktop composition hold", () => {
  test("CodeMirror takes its desktop input path", () => {
    const { view } = open(newHub("abc"));
    expect(navigator.userAgent).toContain("Chrome/131");
    expect(navigator.userAgent).not.toContain("Android");
    expect((view.contentDOM as HTMLElement & { editContext?: unknown }).editContext ?? null).toBeNull();
  });

  test("a sibling edit after the end and before the release is held: ZaY", async () => {
    const hub = newHub("a");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.composing = true;
    insert(a.view, 0, "Z");
    expect(hub.lagOf(b.view)?.toJSON()).toEqual([[0, "Z"], 1]);
    expect(b.view.state.doc.toString()).toBe("a");
    expectInvariant(hub);

    // The view no longer composes, but it lags: a direct insert at 2 would
    // be past the end of its document.
    ime.composing = false;
    insert(a.view, 2, "Y");
    expect(b.view.state.doc.toString()).toBe("a");
    expectInvariant(hub);

    await frame();
    expectInStep(hub, "ZaY");
    expect(flushes(b)).toHaveLength(1);
    expect(errors).not.toHaveBeenCalled();
  });

  test("a held insert and the view's own insert at the same point keep one order in T and the view", async () => {
    const hub = newHub("ab");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.composing = true;
    insert(a.view, 1, "Z");
    expect(hub.lagOf(b.view)?.toJSON()).toEqual([1, [0, "Z"], 1]);
    insert(b.view, 1, "Y", "input.type.compose");
    expect(hub.text()).toBe("aZYb");
    expectInvariant(hub);
    ime.composing = false;

    await frame();
    expectInStep(hub, "aZYb");
  });

  test("a composition that restarts before the release keeps the hold and maps the second commit", async () => {
    const hub = newHub("ab");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.composing = true;
    insert(b.view, 1, "ni", "input.type.compose");
    insert(a.view, 0, "Z");
    replace(b.view, 1, 3, N);
    expect(hub.text()).toBe(`Za${N}b`);
    ime.composing = false;
    // A new composition starts before the tick.
    ime.composing = true;
    insert(b.view, 2, "ha", "input.type.compose");
    expectInvariant(hub);
    await frame();
    await frame();
    expect(hub.lagOf(b.view)).not.toBeNull();
    insert(a.view, hub.text().length, "Y");
    replace(b.view, 2, 4, J);
    expectInvariant(hub);
    ime.composing = false;

    await frame();
    expectInStep(hub, `Za${N}${J}bY`);
    expect(flushes(b)).toHaveLength(1);
  });

  test("a blur that commits the preedit as typed releases once, with the exact text", async () => {
    const hub = newHub("ab ");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.composing = true;
    insert(b.view, 1, "nih", "input.type.compose");
    insert(a.view, 0, "Z");
    // The blur ends the composition with the preedit left as it stands.
    ime.composing = false;
    b.view.contentDOM.dispatchEvent(new FocusEvent("blur"));
    expectInvariant(hub);

    await frame();
    await frame();
    expectInStep(hub, "Zanihb ");
    expect(flushes(b)).toHaveLength(1);
  });

  test("a cancelled composition releases once, with the preedit gone", async () => {
    const hub = newHub("ab ");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.composing = true;
    insert(b.view, 1, "nih", "input.type.compose");
    insert(a.view, 0, "Z");
    replace(b.view, 1, 4, "");
    ime.composing = false;
    expectInvariant(hub);

    await frame();
    await frame();
    expectInStep(hub, "Zab ");
    expect(flushes(b)).toHaveLength(1);
  });

  test("a view destroyed before its release leaves no tick, and a new view seeds from T", async () => {
    const hub = newHub("ab  ");
    const b = open(hub);
    const ime = seam(b.view);
    ime.composing = true;
    insert(b.view, 1, "nih", "input.type.compose");
    expect(hub.personWrite("anihb")).toBe("applied");
    expect(hub.lagOf(b.view)).not.toBeNull();
    await frame();
    expect(hub.lagOf(b.view)).not.toBeNull();

    b.view.destroy();
    views = views.filter((v) => v !== b.view);
    expect(hub.views()).toEqual([]);
    expect(pendingTimers()).toBe(0);

    const c = open(hub);
    expectInStep(hub, "anihb");
    expect(hub.views()).toEqual([c.view]);
    await frame();
    expect(flushes(c)).toHaveLength(0);
  });

  test("a composition started on an idle word holds nothing: a sibling's change lands at once", () => {
    const hub = newHub("one two");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.started = true;
    expect(b.view.compositionStarted).toBe(true);
    expect(b.view.composing).toBe(false);
    insert(a.view, 0, "Z");
    expectInStep(hub, "Zone two");
    expect(flushes(b)).toHaveLength(1);
    expect(hub.busy()).toBe(false);
  });

  test("the lag maps to T at every step, and the release is one transaction outside history", async () => {
    const hub = newHub("ab ");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.composing = true;
    insert(b.view, 1, "nih", "input.type.compose");
    expectInvariant(hub);
    insert(a.view, 0, "Z");
    expectInvariant(hub);
    insert(a.view, hub.text().length, "Y");
    expectInvariant(hub);
    insert(b.view, 4, "o", "input.type.compose");
    expectInvariant(hub);
    await frame();
    expectInvariant(hub);
    replace(b.view, 1, 5, J);
    expectInvariant(hub);
    ime.composing = false;
    expect(b.view.state.doc.toString()).toBe(`a${J}b `);

    const before = flushes(b).length;
    await frame();
    expectInStep(hub, `Za${J}b Y`);
    expect(flushes(b).length - before).toBe(1);
    expect(flushes(b).at(-1)?.annotation(Transaction.addToHistory)).toBe(false);

    // Undo in the view takes back its own composition, never the release.
    expect(undo(b.view)).toBe(true);
    expectInStep(hub, "Zab Y");
    expect(undo(b.view)).toBe(false);
    expectInStep(hub, "Zab Y");
  });

  test("a release whose dispatch throws keeps the lag and releases at the next tick", async () => {
    const hub = newHub("ab");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);
    ime.composing = true;
    insert(a.view, 0, "Z");
    ime.composing = false;

    errors.mockImplementation(() => {});
    const real = b.view.dispatch;
    let thrown = 0;
    b.view.dispatch = ((...args: Parameters<EditorView["dispatch"]>) => {
      if (thrown === 0) {
        thrown += 1;
        throw new Error("dispatch failed");
      }
      return (real as (...a: unknown[]) => void)(...args);
    }) as EditorView["dispatch"];

    await frame();
    expect(thrown).toBe(1);
    expect(errors).toHaveBeenCalledTimes(1);
    errors.mockClear();
    expect(hub.lagOf(b.view)?.toJSON()).toEqual([[0, "Z"], 2]);
    expect(b.view.state.doc.toString()).toBe("ab");
    expectInvariant(hub);

    await frame();
    expectInStep(hub, "Zab");
  });

  test("a composition end inside the tick's window is read in its microtask before the release", async () => {
    const hub = newHub("ab");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.composing = true;
    insert(b.view, 1, "nih", "input.type.compose");
    insert(a.view, 0, "Z");
    expect(hub.lagOf(b.view)).not.toBeNull();

    // The tick's frame runs while the view still composes.
    vi.advanceTimersToNextFrame();
    expect(hub.lagOf(b.view)).not.toBeNull();

    // The IME writes its commit into the DOM and ends the composition
    // before the tick's timeout; CodeMirror reads the commit in a microtask.
    const line = b.view.contentDOM.querySelector(".cm-line");
    const node = line?.firstChild;
    if (!(node instanceof Text)) throw new Error("no text in the line");
    node.data = `a${J}b`;
    ime.composing = false;
    b.view.contentDOM.dispatchEvent(new CompositionEvent("compositionend", { data: J }));
    expect(b.view.state.doc.toString()).toBe("anihb");

    await vi.advanceTimersByTimeAsync(1);
    expectInStep(hub, `Za${J}b`);
    expect(hub.text().split(J)).toHaveLength(2);
    expect(errors).not.toHaveBeenCalled();
  });

  test("a sibling edit right after a composition end leaves the commit to the end's own microtask", async () => {
    const hub = newHub("ab");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);

    ime.composing = true;
    insert(b.view, 1, "nih", "input.type.compose");
    expect(hub.lagOf(b.view)).toBeNull();

    const node = b.view.contentDOM.querySelector(".cm-line")?.firstChild;
    if (!(node instanceof Text)) throw new Error("no text in the line");
    node.data = `a${J}b`;
    ime.composing = false;
    b.view.contentDOM.dispatchEvent(new CompositionEvent("compositionend", { data: J }));
    // The edit reads the view's pending input in the same task, while
    // CodeMirror's read of the end is queued for the microtask.
    insert(a.view, 0, "Z");
    expect(hub.lagOf(b.view)).not.toBeNull();
    expect(b.view.state.doc.toString()).toBe("anihb");

    await Promise.resolve();
    expect(b.view.state.doc.toString()).toBe(`a${J}b`);
    expect(hub.text()).toBe(`Za${J}b`);

    await frame();
    expectInStep(hub, `Za${J}b`);
    expect(hub.text().split(J)).toHaveLength(2);
  });

  test("a view opened on a text other than T catches up at its release", async () => {
    const hub = newHub("abc");
    const b = open(hub, "ab");
    expect(hub.lagOf(b.view)?.toJSON()).toEqual([2, [0, "c"]]);
    expect(hub.busy()).toBe(true);
    insert(b.view, 0, "X");
    expect(hub.text()).toBe("Xabc");
    await frame();
    expectInStep(hub, "Xabc");
  });

  test("with the hold off, a change reaches a composing view at once", () => {
    const hub = newHub("ab", { hold: false });
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);
    ime.composing = true;
    insert(a.view, 0, "Z");
    expect(hub.lagOf(b.view)).toBeNull();
    expect(b.view.state.doc.toString()).toBe("Zab");
  });

  test("a retired hub drops its lags and ticks and ignores every later update", async () => {
    const hub = newHub("ab");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);
    ime.composing = true;
    insert(a.view, 0, "Z");
    const queued = queueOf(hub.replica()).length;

    hub.retire();
    expect(hub.retired).toBe(true);
    expect(hub.lagOf(b.view)).toBeNull();
    expect(hub.busy()).toBe(false);
    insert(a.view, 0, "Q");
    expect(hub.text()).toBe("Zab");
    expect(b.view.state.doc.toString()).toBe("ab");
    expect(queueOf(hub.replica())).toHaveLength(queued);
    expect(hub.personWrite("")).toBe("refused");
    expect(hub.install(hub.replica(), 1)).toBe("refused");
    await frame();
    expect(b.view.state.doc.toString()).toBe("ab");
  });

  test("a held change counts toward busy until the release", async () => {
    const hub = newHub("ab");
    const a = open(hub);
    const b = open(hub);
    const ime = seam(b.view);
    expect(hub.busy()).toBe(false);
    ime.composing = true;
    expect(hub.busy()).toBe(true);
    insert(a.view, 0, "Z");
    ime.composing = false;
    expect(hub.busy()).toBe(true);
    await frame();
    expect(hub.busy()).toBe(false);
  });
});
