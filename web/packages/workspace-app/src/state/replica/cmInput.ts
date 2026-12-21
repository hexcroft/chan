/// Whether a CodeMirror view still holds input it has not read into its
/// state, and the means to make it read that input now.
///
/// A transaction dispatched into a view while CodeMirror holds unread DOM
/// input throws that input away: `EditorView.update` calls `observer.clear()`,
/// which drops the queued mutation records, and a delayed Android Enter or
/// Backspace goes with them. A view torn down before its next frame loses
/// them the same way. The public API has no signal for this, so this
/// module, and only this module, reads the few internals that hold it. Each
/// is detected by its type. When any the reading needs is missing, as after
/// an upgrade that renames one, the answer degrades to a timed window after
/// each composition end the caller reports; when any the drain needs is
/// missing, the drain does nothing and CodeMirror reads the input at its own
/// next frame.

import type { EditorView } from "@codemirror/view";

/// One view's composition history, kept by the caller across calls.
export interface InputWatch {
  /// `view.composing` as of the last `noteComposing`.
  wasComposing: boolean;
  /// When the last composition end was seen, or null when no window is open.
  endedAt: number | null;
  /// Animation frames counted by `noteFrame` since that end.
  endFrames: number;
}

/// The timed window after a composition end: two frames, by which time
/// CodeMirror has read an end it put off to the next animation frame, and
/// 50 ms, the span in which it still treats a change as the composition's.
const FALLBACK_FRAMES = 2;
const FALLBACK_MS = 50;

type Fields = Record<string, unknown>;

export function newInputWatch(): InputWatch {
  return { wasComposing: false, endedAt: null, endFrames: 0 };
}

/// Records a composing true -> false transition. Call it at every plugin
/// update and every release tick, before anything that short-circuits on
/// `view.composing`, so an end that brings no view update is still seen.
export function noteComposing(view: EditorView, watch: InputWatch, now: number): void {
  const composing = view.composing;
  if (watch.wasComposing && !composing) {
    watch.endedAt = now;
    watch.endFrames = 0;
  }
  watch.wasComposing = composing;
}

/// Counts one animation frame passed since the last end. The caller counts
/// on the view's own frames, once per frame, while `fallbackCounting` holds,
/// so the window closes whether or not anything else waits on the view.
/// Frames are counted here and not per reading, because a view's pending
/// state is read many times in one frame.
export function noteFrame(watch: InputWatch): void {
  if (watch.endedAt !== null && watch.endFrames < FALLBACK_FRAMES) watch.endFrames += 1;
}

/// Whether the caller should count the view's next frame: the timed window
/// is in use for this view, since an internal the reading needs is missing,
/// and has not yet counted its frames.
export function fallbackCounting(view: EditorView, watch: InputWatch): boolean {
  return watch.endedAt !== null && watch.endFrames < FALLBACK_FRAMES && Object.values(internals(view).found).includes(false);
}

/// Whether CodeMirror still holds input it has not read. The flags that are
/// only read come first; the mutation records come last, because taking them
/// is not read-only and would make a pending Android key's own flush give up.
/// When any internal is missing, it is also pending while the window after
/// the last end is open: until `noteFrame` has counted two frames and 50 ms
/// have passed. It reads the watch and never changes it.
export function cmInputPending(view: EditorView, watch: InputWatch, now: number): boolean {
  const cm = internals(view);
  return deferred(cm, watch, now) || unreadRecords(view, cm.observer, cm.input);
}

/// The signals a drain can clear without reading any mutation records.
export function cmInputDeferred(view: EditorView, watch: InputWatch, now: number): boolean {
  return deferred(internals(view), watch, now);
}

function deferred({ observer, input, found }: ReturnType<typeof internals>, watch: InputWatch, now: number): boolean {
  return (
    (typeof observer.delayedFlush === "number" && observer.delayedFlush >= 0) ||
    Boolean(observer.delayedAndroidKey) ||
    (typeof observer.flushingAndroidKey === "number" && observer.flushingAndroidKey >= 0) ||
    Boolean(input.pendingIOSKey) ||
    (Object.values(found).includes(false) && fallbackOpen(watch, now))
  );
}

/// Both a browser flush and a view update consume records, even when
/// read-only mode prevents a transaction. Only CodeMirror's content range
/// counts as input: rendering a widget or changing attributes has none.
export function watchFrozenInput(
  view: EditorView,
  watch: InputWatch,
  frozen: () => boolean,
  block: () => void,
): () => void {
  const { observer } = internals(view);
  const undo: (() => void)[] = [];
  type Method = (this: unknown, ...args: unknown[]) => unknown;
  function wrap(name: string, build: (original: Method) => Method): boolean {
    const original = observer[name];
    if (typeof original !== "function") return false;
    const own = Object.hasOwn(observer, name);
    const wrapped = build(original as Method);
    if (!Reflect.set(observer, name, wrapped)) return false;
    undo.push(() => {
      if (observer[name] !== wrapped) return;
      if (own) observer[name] = original;
      else delete observer[name];
    });
    return true;
  }
  const watchingRecords = wrap("processRecords", (process) => function (...args) {
    const result = process.apply(this, args);
    const from = fields(result).from;
    if (typeof from === "number" && from > -1 && frozen()) block();
    return result;
  });
  wrap("clearDelayedAndroidKey", (clear) => function (...args) {
    if (observer.delayedAndroidKey && frozen()) block();
    return clear.apply(this, args);
  });
  wrap("flush", (flush) => function (...args) {
    if (frozen()) {
      // Never schedule a frame from inside flush: that defers this very read.
      const take = observer.pendingRecords;
      if (cmInputDeferred(view, watch, Date.now()) ||
        (!watchingRecords && typeof take === "function" && take.call(observer)?.length)) block();
    }
    return flush.apply(this, args);
  });
  return () => { for (const restore of undo) restore(); };
}

/// Makes the view read, now, every DOM mutation it has not read and any
/// delayed Android key, as its own next frame would, so `view.state` holds
/// what the DOM shows; what it reads reaches its plugins and listeners like
/// any input. Nothing happens when nothing waits, when the view is destroyed
/// or in an update or a measure (where it cannot take a transaction), or
/// when an internal the drain needs is missing.
///
/// A delayed key is handled as CodeMirror's own frame handles it: the key is
/// cleared, the DOM is read, and when that read changes nothing and the key
/// is one CodeMirror would force, the key is dispatched to the content DOM.
export function cmDrainInput(view: EditorView): void {
  const { observer, input, found, drain } = internals(view);
  const ready = found.delayedFlush && found.delayedAndroidKey && found.pendingRecords &&
    found.processRecords && found.readMutation && found.clearDelayedAndroidKey && !Object.values(drain).includes(false);
  if (!ready) return;
  const loose = view as unknown as Fields;
  if (loose.destroyed !== false || loose.updateState !== 0) return;
  const key = observer.delayedAndroidKey;
  const records: unknown = (observer.pendingRecords as () => unknown).call(observer);
  const unread = Array.isArray(records) && records.length > 0;
  if ((observer.delayedFlush as number) < 0 && key === null && !unread) return;
  // Cancels a scheduled frame flush and reads the records, unless a key
  // waits: then it reads nothing, and the key's turn below reads them.
  (observer.forceFlush as () => void).call(observer);
  if (!isDelayedKey(key)) return;
  (observer.clearDelayedAndroidKey as () => void).call(observer);
  input.lastKeyCode = key.keyCode;
  input.lastKeyTime = Date.now();
  const read = (observer.flush as () => unknown).call(observer) === true;
  if (!read && key.force === true) dispatchKey(view.contentDOM, key.key, key.keyCode);
}

/// Which internals this view carries, by name: those the reading needs, then
/// those the drain needs.
export function cmInternalsFound(view: EditorView): Record<string, boolean> {
  const { found, drain } = internals(view);
  return { ...found, ...drain };
}

function internals(view: EditorView): { observer: Fields; input: Fields; found: Record<string, boolean>; drain: Record<string, boolean> } {
  const loose = view as unknown as Fields;
  const observer = fields(loose.observer);
  const input = fields(loose.inputState);
  return {
    observer,
    input,
    found: {
      delayedFlush: typeof observer.delayedFlush === "number",
      // null at rest, an object while a key waits.
      delayedAndroidKey: typeof observer.delayedAndroidKey === "object",
      flushingAndroidKey: typeof observer.flushingAndroidKey === "number",
      pendingRecords: typeof observer.pendingRecords === "function",
      processRecords: typeof observer.processRecords === "function",
      readMutation: typeof observer.readMutation === "function",
      clearDelayedAndroidKey: typeof observer.clearDelayedAndroidKey === "function",
      flushSoon: typeof observer.flushSoon === "function",
      // undefined at rest, so only its presence tells it exists.
      pendingIOSKey: "pendingIOSKey" in input,
      compositionPendingChange: typeof input.compositionPendingChange === "boolean",
    },
    drain: {
      flush: typeof observer.flush === "function",
      forceFlush: typeof observer.forceFlush === "function",
      lastKeyCode: typeof input.lastKeyCode === "number",
      lastKeyTime: typeof input.lastKeyTime === "number",
      destroyed: typeof loose.destroyed === "boolean",
      updateState: typeof loose.updateState === "number",
    },
  };
}

function fields(value: unknown): Fields {
  return typeof value === "object" && value !== null ? (value as Fields) : {};
}

type DelayedKey = { key: string; keyCode: number; force?: unknown };

function isDelayedKey(value: unknown): value is DelayedKey {
  const key = fields(value);
  return typeof key.key === "string" && typeof key.keyCode === "number";
}

/// A key as CodeMirror dispatches a delayed one: a keydown and a keyup
/// marked `synthetic`, which its Android key handler takes as already
/// delayed, so the key runs the keymap instead of waiting again.
function dispatchKey(target: HTMLElement, key: string, keyCode: number): void {
  for (const type of ["keydown", "keyup"]) {
    const event = new KeyboardEvent(type, { key, code: key, keyCode, which: keyCode, cancelable: true });
    (event as KeyboardEvent & { synthetic?: boolean }).synthetic = true;
    target.dispatchEvent(event);
  }
}

/// Taking the records moves them out of the MutationObserver into
/// CodeMirror's queue, so its observer callback never sees them; a flush at
/// the next frame makes CodeMirror read them. Not while a composition end has
/// a flush queued for the current microtask: a frame flush scheduled first
/// would hold that one off by a frame. That flag stays set after an end whose
/// DOM matched the state, though, with no flush queued at all; so the records
/// are checked again in a microtask queued after the end's, and a frame
/// flush is scheduled then if they still wait and nothing else will read
/// them.
function unreadRecords(view: EditorView, observer: Fields, input: Fields): boolean {
  const take = observer.pendingRecords;
  if (typeof take !== "function") return false;
  const records: unknown = take.call(observer);
  if (!Array.isArray(records) || records.length === 0) return false;
  // A close can check before the observer callback. readMutation marks
  // affected tiles dirty but leaves the queue intact. Let CodeMirror retire
  // a purely decorative batch now, without scheduling a frame that would
  // itself count as deferred input. Leave every actual edit, and every
  // record it fails to read, in the queue.
  const { readMutation, processRecords } = observer;
  if (typeof readMutation === "function" && typeof processRecords === "function" &&
    decorative(records, (record) => readMutation.call(observer, record))) {
    processRecords.call(observer);
    return false;
  }
  const flushSoon = observer.flushSoon;
  if (typeof flushSoon !== "function") return true;
  if (!input.compositionPendingChange) {
    flushSoon.call(observer);
    return true;
  }
  queueMicrotask(() => {
    if ((view as unknown as Fields).destroyed === true) return;
    const waiting: unknown = take.call(observer);
    if (!Array.isArray(waiting) || waiting.length === 0) return;
    if (typeof observer.delayedFlush === "number" && observer.delayedFlush >= 0) return;
    if (observer.delayedAndroidKey) return;
    flushSoon.call(observer);
  });
  return true;
}

/// Whether CodeMirror reads every record as one with no content range. A
/// record it throws on proves nothing, so the batch counts as input.
function decorative(records: unknown[], read: (record: unknown) => unknown): boolean {
  try {
    return records.every((record) => read(record) === null);
  } catch {
    return false;
  }
}

function fallbackOpen(watch: InputWatch, now: number): boolean {
  if (watch.endedAt === null) return false;
  return watch.endFrames < FALLBACK_FRAMES || now - watch.endedAt < FALLBACK_MS;
}
