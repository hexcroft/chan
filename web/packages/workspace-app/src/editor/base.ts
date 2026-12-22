// Shared CodeMirror 6 plumbing for both editors (Source + WYSIWYG).
//
// Source.svelte and Wysiwyg.svelte share the theme handling, the
// find-on-page state and the external-sync guard defined here. See
// design.md beside this file for the invariants this module helps
// enforce (in particular #1: the doc IS the markdown source).

import {
  Annotation,
  Compartment,
  EditorState,
  RangeSetBuilder,
  StateEffect,
  StateField,
  Transaction,
  type Extension,
  type Text,
  type TransactionSpec,
} from "@codemirror/state";
import {
  Decoration,
  type DecorationSet,
  EditorView,
} from "@codemirror/view";
import { syntaxHighlighting } from "@codemirror/language";
import { githubDarkHighlight, githubLightHighlight } from "./highlight";
import {
  scanMatches,
  type FindAdapter,
  type FindOptions,
  type FindRange,
} from "./find";
import {
  cmDrainInput,
  cmInputDeferred,
  cmInputPending,
  fallbackCounting,
  newInputWatch,
  noteComposing,
  noteFrame,
  watchFrozenInput,
} from "../state/replica/cmInput";
import { mirrored, personWritten } from "../state/replica/mirror";

export type ChanTheme = "light" | "dark";

/// Build the theme extensions for the given app theme. The CM theme block
/// only carries non-bg styling; the actual transparency rule lives in the
/// host CSS (see Source.svelte's <style> block) because CM injects theme
/// rules as generated classes whose ordering we cannot rely on.
export function themeExtensions(theme: ChanTheme): Extension[] {
  // The editor-theme dimension (github / google_docs / word) flows
  // through CSS vars on documentElement, which both .cm-content
  // (typography) and the host CSS (chrome) read. The syntax-
  // highlight palette is deliberately NOT per-editor-theme - all
  // three editor themes share a single GitHub Primer palette,
  // branching only on light / dark. This keeps code snippets
  // reading the same regardless of which document chrome is
  // active (gh is the de-facto reference for syntax color).
  const palette = theme === "dark" ? githubDarkHighlight : githubLightHighlight;
  return [
    syntaxHighlighting(palette, { fallback: true }),
    EditorView.theme({
      // Ink follows the active editor theme; falls back to the
      // app's --text so a partial theme override still reads.
      "&": { color: "var(--chan-editor-body-color, var(--text))" },
      // Caret color. The browser's native caret on .cm-content
      // honors `caret-color`; CM6's synthetic cursor (used for
      // multi-select etc.) reads `borderLeftColor` on .cm-cursor.
      // Both pull from --chan-editor-body-color so the caret
      // flips with the active editor theme + color scheme.
      ".cm-content": {
        caretColor: "var(--chan-editor-body-color, var(--text))",
      },
      ".cm-cursor, .cm-dropCursor": {
        borderLeftColor: "var(--chan-editor-body-color, var(--text))",
      },
      ".cm-gutters": {
        backgroundColor: "var(--bg-card)",
        color: "var(--text-secondary)",
        border: "none",
      },
      ".cm-activeLineGutter": { backgroundColor: "var(--hover-bg)" },
    }),
  ];
}

/// Compartment factory for the theme so callers can `reconfigure()` on
/// app-theme flips without rebuilding the editor. Returned together so the
/// caller can both seed the initial extensions AND keep the handle for
/// later reconfiguration.
export function makeThemeCompartment(initial: ChanTheme): {
  compartment: Compartment;
  extension: Extension;
  reconfigure(view: EditorView, theme: ChanTheme): void;
} {
  const compartment = new Compartment();
  return {
    compartment,
    extension: compartment.of(themeExtensions(initial)),
    reconfigure(view, theme) {
      view.dispatch({
        effects: compartment.reconfigure(themeExtensions(theme)),
      });
    },
  };
}

// ---- find-on-page state field ---------------------------------------------
// The FindBar dispatches setFindEffect with the latest ranges
// + the active index; the StateField turns those into a Decoration.mark set
// so CodeMirror paints `.find-match` / `.find-match--current`.

export type FindFieldState = {
  ranges: FindRange[];
  currentIndex: number;
  decos: DecorationSet;
};

export const setFindEffect = StateEffect.define<{
  ranges: FindRange[];
  currentIndex: number;
}>();

const findMarkMatch = Decoration.mark({ class: "find-match" });
const findMarkCurrent = Decoration.mark({
  class: "find-match find-match--current",
});

export function buildFindDecos(
  ranges: FindRange[],
  currentIndex: number,
  docLen: number,
): DecorationSet {
  if (ranges.length === 0) return Decoration.none;
  const b = new RangeSetBuilder<Decoration>();
  for (let i = 0; i < ranges.length; i++) {
    const r = ranges[i]!;
    if (r.from >= r.to) continue;
    if (r.from < 0 || r.to > docLen) continue;
    b.add(r.from, r.to, i === currentIndex ? findMarkCurrent : findMarkMatch);
  }
  return b.finish();
}

export const findField = StateField.define<FindFieldState>({
  create(): FindFieldState {
    return { ranges: [], currentIndex: -1, decos: Decoration.none };
  },
  update(prev, tr): FindFieldState {
    let ranges = prev.ranges;
    let currentIndex = prev.currentIndex;
    let dirty = false;
    for (const e of tr.effects) {
      if (e.is(setFindEffect)) {
        ranges = e.value.ranges;
        currentIndex = e.value.currentIndex;
        dirty = true;
      }
    }
    if (!dirty && !tr.docChanged) return prev;
    if (tr.docChanged && !dirty) {
      // Map existing ranges through the edit so highlights track local
      // insertions without a synchronous rescan. The FindBar's debounced
      // rescan replaces them shortly after.
      const mapped: FindRange[] = [];
      for (const r of ranges) {
        const from = tr.changes.mapPos(r.from, 1);
        const to = tr.changes.mapPos(r.to, -1);
        if (to > from) mapped.push({ from, to });
      }
      ranges = mapped;
    }
    return {
      ranges,
      currentIndex,
      decos: buildFindDecos(ranges, currentIndex, tr.state.doc.length),
    };
  },
  provide: (f) => EditorView.decorations.from(f, (s) => s.decos),
});

/// Build a FindAdapter against an EditorView accessor. The accessor pattern
/// (rather than a direct view ref) lets Svelte components hand in their
/// ref-bound view without a stale closure when the editor remounts.
export function makeFindAdapter(getView: () => EditorView | undefined, drainFrozenInput?: () => void): FindAdapter {
  return {
    scan(query: string, opts: FindOptions): FindRange[] {
      const view = getView();
      if (!view) return [];
      return scanMatches(view.state.doc.toString(), query, opts);
    },
    highlightAll(matches: FindRange[], currentIndex: number): void {
      const view = getView();
      if (!view) return;
      dispatchAfterInput(view, drainFrozenInput, () => ({
        effects: setFindEffect.of({ ranges: matches, currentIndex }),
      }));
    },
    clearHighlights(): void {
      const view = getView();
      if (!view) return;
      dispatchAfterInput(view, drainFrozenInput, () => ({
        effects: setFindEffect.of({ ranges: [], currentIndex: -1 }),
      }));
    },
    scrollIntoView(currentIndex: number): void {
      const view = getView();
      if (!view) return;
      const f = view.state.field(findField, false);
      if (!f) return;
      const r = f.ranges[currentIndex];
      if (!r) return;
      dispatchAfterInput(view, drainFrozenInput, () => ({
        effects: EditorView.scrollIntoView(r.from, { y: "center" }),
      }));
    },
    placeCursor(currentIndex: number): void {
      const view = getView();
      if (!view) return;
      const f = view.state.field(findField, false);
      if (!f) return;
      const r = f.ranges[currentIndex];
      if (!r) return;
      // Set a zero-width selection at the match start. Skipping
      // `view.focus()` keeps the FindBar input focused so the user
      // can step through more matches; Esc later returns focus to
      // the editor and the caret is already on the match.
      dispatchAfterInput(view, drainFrozenInput, () => ({
        selection: { anchor: r.from, head: r.from },
      }));
    },
    painted(): FindRange[] {
      const view = getView();
      if (!view) return [];
      return view.state.field(findField, false)?.ranges ?? [];
    },
  };
}

/// Two-way sync helper for `$bindable` Svelte props. The caller wraps both
/// the updateListener (doc → prop) and the $effect (prop → doc) so this
/// helper centralizes the `applyingExternal` guard and the scoped flag.
///
/// Usage:
///   const sync = createValueSync();
///   // in EditorView extensions:
///   EditorView.updateListener.of((u) => sync.onDocChanged(u, (s) => value = s)),
///   // in $effect:
///   $effect(() => sync.applyExternal(view, value));
///
/// The guard prevents the prop-write triggered by the user's own typing
/// from re-applying as an "external" change (which would clobber the cursor
/// and re-render).
/// Marks a change of an editor's document that the tab's text made, applied
/// from outside the editor (`applyExternal`): no edit of the person's.
export const externalValue = Annotation.define<boolean>();

/// Marks a change of an editor's document that a live session dispatches
/// itself (its seed, its replace and replay at an attach): no edit of the
/// person's, so a count of local edits skips it.
export const sessionChange = Annotation.define<boolean>();

/// Whether `tr` is the person's own edit of the view's document: a change no peer update (`Transaction.remote`), outside value (`externalValue`), live session (`sessionChange`) or hub (`mirrored`) brought into it.
///
/// A person's write a hub dispatches through the view (`personWritten`) is not one either: the caller of the write counts it itself where it is the person's edit, so a count of local edits that took it too would count it twice.
export function isLocalEdit(tr: Transaction): boolean {
  return (
    tr.docChanged &&
    tr.annotation(Transaction.remote) !== true &&
    tr.annotation(externalValue) !== true &&
    tr.annotation(sessionChange) !== true &&
    tr.annotation(mirrored) !== true &&
    tr.annotation(personWritten) !== true
  );
}

/// Drops each of the person's own edits (`isLocalEdit`), and each write of the person's a hub dispatches through the view (`personWritten`), while `frozen` answers true: a close has captured the editor's text and is about to keep or discard it, so a key that lands after that capture must not change the text it captured. Read-only mode alone does not stop a key CodeMirror reads late, nor a widget's dispatch. What a peer, the bound value, a live session or a hub brings still applies, and so does a change of the selection.
export function frozenEditFilter(frozen: () => boolean, blocked: () => void): Extension {
  return EditorState.transactionFilter.of((tr) => {
    const byPerson = isLocalEdit(tr) || (tr.docChanged && tr.annotation(personWritten) === true);
    if (!byPerson || !frozen()) return tr;
    blocked();
    return [];
  });
}

/// One editor's watch on the input its view has not read, as the hub keeps
/// one for each view it holds (`state/replica/mirror.ts`): the composition
/// ends it saw, and the frames counted since, which close the timed window
/// that stands in for a CodeMirror internal the reading cannot find.
export interface ViewInputWatch {
  /// Watch the view consume input until this editor unmounts.
  bind(view: EditorView, frozen: () => boolean): void;
  /// An edit refused since the close captured this view.
  readonly blocked: boolean;
  block(): void;
  /// Records whether the view composes; called at every view update, so an
  /// end is seen even when nothing else reads the view.
  note(view: EditorView): void;
  /// Has the view read, now, the input CodeMirror still holds, and answers
  /// whether some stays unread (`cmInputPending`).
  drain(view: EditorView, frozen: boolean): boolean;
  /// Detaches the watch and stops counting frames.
  stop(): void;
}

export function createViewInputWatch(): ViewInputWatch {
  const watch = newInputWatch();
  let blocked = false;
  let frame: { win: Window; handle: number } | null = null;
  let stopped = false;
  let unbind: (() => void) | undefined;
  // One frame at a time, on the view's own window, while the window is in
  // use: a view's pending state is read many times in one frame.
  function countFrames(view: EditorView): void {
    if (stopped || frame !== null || !fallbackCounting(view, watch)) return;
    const win = view.dom.ownerDocument.defaultView ?? window;
    // A frame that runs before its handle is returned (a test's synchronous
    // frame) leaves nothing to cancel.
    let ran = false;
    const handle = win.requestAnimationFrame(() => {
      ran = true;
      frame = null;
      noteFrame(watch);
      countFrames(view);
    });
    if (!ran) frame = { win, handle };
  }
  function note(view: EditorView): void {
    noteComposing(view, watch, Date.now());
    countFrames(view);
  }
  return {
    bind(view, frozen) {
      unbind?.();
      unbind = watchFrozenInput(view, watch, frozen, this.block);
    },
    get blocked() {
      return blocked;
    },
    block() {
      blocked = true;
    },
    note,
    drain(view, frozen) {
      // The observer classifies DOM records during the drain. Keep the
      // deferred signals it can clear and any input it could not read.
      if (!frozen) blocked = false;
      else if (cmInputDeferred(view, watch, Date.now())) blocked = true;
      cmDrainInput(view);
      note(view);
      const pending = blocked || cmInputPending(view, watch, Date.now());
      if (frozen && pending) blocked = true;
      return pending;
    },
    stop() {
      unbind?.();
      unbind = undefined;
      stopped = true;
      if (frame !== null) frame.win.cancelAnimationFrame(frame.handle);
      frame = null;
    },
  };
}

/// A dispatch clears the view's unread DOM input. Drain first, then
/// resolve positions against the document that the drain left behind.
export function dispatchAfterInput(
  view: EditorView,
  drainInput: (() => void) | undefined,
  build: (doc: Text) => TransactionSpec,
): void {
  drainInput?.();
  view.dispatch(build(view.state.doc));
}

export function createValueSync(drainFrozenInput?: () => void): {
  onDocChanged(
    update: { docChanged: boolean; state: { doc: { toString(): string } } },
    write: (s: string) => void,
  ): void;
  applyExternal(
    view: EditorView | undefined,
    value: string,
    opts?: { focus?: boolean },
  ): void;
} {
  let applying = false;
  // True until this editor has seen real content. The editor mounts
  // before the file's async load resolves, so the FIRST apply that
  // fills the empty doc is the load itself, not a user-visible change:
  // it must NOT enter the undo history. Without the annotation, Cmd+Z
  // can walk back past the load boundary to the empty pre-load doc,
  // and autosave then persists the EMPTY file to disk (data loss).
  // Scope is deliberately the initial fill ONLY: a dedupe
  // on non-empty content (doc seeded at EditorState.create, e.g. mode
  // toggle remounts) also clears the flag, so every LATER external
  // apply -- file-watch reload, sibling mirror -- stays undoable;
  // whether reloads should also be non-undoable is an open product
  // question this helper does not decide.
  let initialFillPending = true;
  return {
    onDocChanged(update, write) {
      if (applying) return;
      if (update.docChanged) write(update.state.doc.toString());
    },
    applyExternal(view, value, opts) {
      if (!view) return;
      // CodeMirror stores its document with '\n' line endings (CM6
      // normalizes any '\r\n' / '\r' on the way in). Compare and insert
      // against the same normalization. A file checked out with CRLF
      // endings (the Windows default) would otherwise leave `cur` (LF,
      // from the live doc) permanently unequal to `value` (CRLF, from
      // disk), so this guard never short-circuits: applyExternal
      // re-dispatches on every run of the prop->doc $effect, and each
      // dispatch's selectionSet write (onSelectionChange / onCaretChange)
      // re-triggers that effect, an unbounded reactive loop that trips
      // Svelte's effect_update_depth_exceeded and freezes the editor.
      const normalized =
        value.indexOf("\r") === -1 ? value : value.replace(/\r\n?/g, "\n");
      const cur = view.state.doc.toString();
      if (cur === normalized) {
        if (normalized !== "") initialFillPending = false;
        return;
      }
      const initialFill = initialFillPending && cur === "";
      initialFillPending = false;
      applying = true;
      try {
        // Preserve the user's selection across the external replace.
        // We clamp to the new doc length so a shorter incoming value
        // cannot place the caret past the end.
        const prev = view.state.selection.main;
        const lim = normalized.length;
        dispatchAfterInput(view, drainFrozenInput, (doc) => ({
          changes: { from: 0, to: doc.length, insert: normalized },
          selection: {
            anchor: Math.min(prev.anchor, lim),
            head: Math.min(prev.head, lim),
          },
          annotations: initialFill
            ? [Transaction.addToHistory.of(false), externalValue.of(true)]
            : externalValue.of(true),
        }));
      } finally {
        applying = false;
      }
      if (opts?.focus !== false) view.focus();
    },
  };
}
