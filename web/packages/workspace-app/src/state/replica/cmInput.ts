/// Whether a CodeMirror view still holds input it has not read into its
/// state.
///
/// A transaction dispatched into a view while CodeMirror holds unread DOM
/// input throws that input away: `EditorView.update` calls `observer.clear()`,
/// which drops the queued mutation records, and a delayed Android Enter or
/// Backspace goes with them. The public API has no signal for this, so this
/// module, and only this module, reads the few internals that hold it. Each
/// is detected by its type. When any is missing, as after an upgrade that
/// renames one, the answer degrades to a timed window after each composition
/// end the caller reports.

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

/// Counts one animation frame passed since the last end. The caller's
/// release tick calls it once per tick, after that tick's own
/// `cmInputPending` reading, so the window spans the end's frame and the
/// next. Frames are counted here and not per reading, because a view's
/// pending state is read many times in one frame.
export function noteFrame(watch: InputWatch): void {
  if (watch.endedAt !== null && watch.endFrames < FALLBACK_FRAMES) watch.endFrames += 1;
}

/// Whether CodeMirror still holds input it has not read. The flags that are
/// only read come first; the mutation records come last, because taking them
/// is not read-only and would make a pending Android key's own flush give up.
/// When any internal is missing, it is also pending while the window after
/// the last end is open: until `noteFrame` has counted two frames and 50 ms
/// have passed. It reads the watch and never changes it.
export function cmInputPending(view: EditorView, watch: InputWatch, now: number): boolean {
  const { observer, input, found } = internals(view);
  const windowOpen = Object.values(found).includes(false) && fallbackOpen(watch, now);
  if (
    (typeof observer.delayedFlush === "number" && observer.delayedFlush >= 0) ||
    Boolean(observer.delayedAndroidKey) ||
    (typeof observer.flushingAndroidKey === "number" && observer.flushingAndroidKey >= 0) ||
    Boolean(input.pendingIOSKey)
  ) {
    return true;
  }
  if (unreadRecords(observer, input)) return true;
  return windowOpen;
}

/// Which internals this view carries, by name.
export function cmInternalsFound(view: EditorView): Record<string, boolean> {
  return { ...internals(view).found };
}

function internals(view: EditorView): { observer: Fields; input: Fields; found: Record<string, boolean> } {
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
      flushSoon: typeof observer.flushSoon === "function",
      // undefined at rest, so only its presence tells it exists.
      pendingIOSKey: "pendingIOSKey" in input,
      compositionPendingChange: typeof input.compositionPendingChange === "boolean",
    },
  };
}

function fields(value: unknown): Fields {
  return typeof value === "object" && value !== null ? (value as Fields) : {};
}

/// Taking the records moves them out of the MutationObserver into
/// CodeMirror's queue, so its observer callback never sees them; a flush at
/// the next frame makes CodeMirror read them. Not while a composition end has
/// a flush queued for the current microtask: a frame flush scheduled first
/// would hold that one off by a frame.
function unreadRecords(observer: Fields, input: Fields): boolean {
  const take = observer.pendingRecords;
  if (typeof take !== "function") return false;
  const records: unknown = take.call(observer);
  if (!Array.isArray(records) || records.length === 0) return false;
  const flushSoon = observer.flushSoon;
  if (!input.compositionPendingChange && typeof flushSoon === "function") flushSoon.call(observer);
  return true;
}

function fallbackOpen(watch: InputWatch, now: number): boolean {
  if (watch.endedAt === null) return false;
  return watch.endFrames < FALLBACK_FRAMES || now - watch.endedAt < FALLBACK_MS;
}
