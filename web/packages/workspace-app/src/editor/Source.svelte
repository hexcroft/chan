<script lang="ts">
  // CodeMirror 6 source mode. Same backing buffer as the WYSIWYG view; the
  // user toggles per-tab. Syntax highlighting follows the file's
  // extension (markdown for .md/.txt; lazy-loaded language packs for
  // .py / .rs / .json / ... via `editor/markdown/code_languages.ts`).
  //
  // Compartments keep us from rebuilding the editor across toggles:
  //   - theme: app theme flips (light <-> dark).
  //   - language: syntax-highlight toggle + per-tab path change.

  import { onDestroy, onMount, untrack } from "svelte";
  import { Compartment, EditorState, type Extension, Prec, type StateEffect } from "@codemirror/state";
  import { EditorView, keymap, lineNumbers, placeholder } from "@codemirror/view";
  import {
    history,
    historyKeymap,
    indentWithTab,
  } from "@codemirror/commands";
  import { markdown } from "@codemirror/lang-markdown";
  import { currentPreferences, effectiveHybridSurfaceTheme } from "../state/store.svelte";
  import {
    createValueSync,
    createViewInputWatch,
    dispatchAfterInput,
    findField,
    frozenEditFilter,
    isLocalEdit,
    makeFindAdapter,
    makeThemeCompartment,
  } from "./base";
  import { cmInputPending, newInputWatch } from "../state/replica/cmInput";
  import type { FindAdapter } from "./find";
  import { breathingRoom } from "./breathing_room";
  import { editorDefaultKeymap } from "./editorKeymap";
  import { codeLanguages } from "./markdown/code_languages";
  import {
    removeTrailingWhitespace,
    toggleCodeBlocks,
    trailingWhitespaceHighlight,
  } from "./tools";
  import { rightClickNoSelect } from "./right_click_no_select";
  import * as clip from "./clipboard";
  import { externalUrlAtCoords as resolveExternalUrlAtCoords } from "./external_links";

  // Editor density follows the user's line_spacing pref. Same hook
  // the Wysiwyg side uses, exposed here as a `data-density` attribute
  // on .md-source so CSS can dial line-height without rebuilding the
  // CodeMirror editor. A stored `tight` reads as `compact`.
  function editorDensity(value: string | null | undefined): "standard" | "compact" {
    if (value === "compact" || value === "tight") return "compact";
    return "standard";
  }
  const density = $derived(editorDensity(currentPreferences()?.line_spacing));

  let {
    value = $bindable(""),
    path = "",
    readonly = false,
    syntaxHighlight = true,
    highlightTrailingWhitespace = false,
    initialCaret = null,
    autoFocus = true,
    mayTakeFocus = () => autoFocus,
    placeholderText,
    extraExtensions = [],
    valueSync = true,
    onCaretChange,
    onLocalEdit,
    onSubmit,
    surface = "editor",
    frozen = () => false,
  }: {
    value: string;
    /// Workspace-relative file path. Drives the language pack picked for
    /// syntax highlighting. Empty / pathless callers get plain text.
    path?: string;
    readonly?: boolean;
    /// User-toggled syntax highlighting. When false the language
    /// compartment reconfigures to an empty extension array so CM
    /// renders plain text. Default true.
    syntaxHighlight?: boolean;
    highlightTrailingWhitespace?: boolean;
    initialCaret?: { from: number; to: number } | null;
    /// When false, skip the mount-time `view.focus()`. Hosts
    /// that own their own focus policy pass false to keep the
    /// editor unfocused on mount; otherwise the unconditional
    /// mount focus would race past the host's gate.
    autoFocus?: boolean;
    /// Decides a delayed focus at the moment it would run. Defaults to the
    /// host's `autoFocus` as it reads when the frame runs.
    mayTakeFocus?: () => boolean;
    /// Empty-state placeholder text. Mirrors the same prop on
    /// `Wysiwyg.svelte` so a mode-toggle keeps the placeholder
    /// visible in either mode. Unset = no placeholder (the file
    /// editor's source view doesn't want one).
    placeholderText?: string;
    /// Host-provided CM6 extensions for editor variants that need one-off
    /// keymaps or event handlers while still using the full source stack.
    /// Mirrors the same prop on `Wysiwyg.svelte` so hosts can wire both
    /// editors identically.
    extraExtensions?: Extension[];
    /// When false, the editor neither writes `value` on a document change
    /// nor replaces its document from `value`: an extension in
    /// `extraExtensions` keeps the document. `value` and `initialCaret` then
    /// seed the state once, at mount, with nothing dispatched. Default true.
    valueSync?: boolean;
    onCaretChange?: (from: number, to: number) => void;
    /// Called once for each transaction of the person's own that changes
    /// the document (`isLocalEdit`), never for one a peer, a session, the
    /// bound value or a hub brought.
    onLocalEdit?: () => void;
    /// Chat-style send chord. When wired, plain Enter calls this
    /// (Shift+Enter still inserts a newline via CM6 default). The
    /// file editor's source view leaves it unset so Enter keeps
    /// inserting a newline.
    onSubmit?: () => void;
    /// Hybrid-theme surface whose light/dark this editor's syntax highlight
    /// follows, as on `Wysiwyg.svelte`: file tabs are the "editor" surface,
    /// the Rich Prompt the "terminal" one beneath it.
    surface?: "editor" | "terminal";
    /// Whether a close holds this editor's tab frozen, asked at each
    /// transaction: while it answers true the person's own edits are dropped
    /// (`frozenEditFilter`). The host asks for its own tab only, so a close
    /// of another pane's tab never freezes this editor.
    frozen?: () => boolean;
  } = $props();

  /// True once we've placed the caret at `initialCaret` after the
  /// first non-empty content apply. Prevents the next external
  /// content update (autosave echo, sibling mirror) from snapping
  /// the caret back to the saved position.
  let caretRestored = false;
  /// Snapshot of the prop captured at mount; see Wysiwyg.svelte for
  /// why we cannot read `initialCaret` directly inside
  /// `maybeRestoreCaret` (CM6 dispatches fire `onCaretChange(0, 0)`,
  /// which overwrites `tab.caret` and the prop re-evaluates to the
  /// doc-start fallback before we get to use it).
  // svelte-ignore state_referenced_locally
  let caretPending: { from: number; to: number } | null = initialCaret;

  let host: HTMLDivElement | undefined;
  let view: EditorView | undefined;
  const inputWatch = createViewInputWatch();

  /// Focus frames requested and not yet run. One that ran after the editor
  /// is destroyed would ask a host that no longer exists whether it may take
  /// focus, so the destroy cancels them.
  const focusFrames = new Set<number>();

  /// Take focus in the next frame if the host allows it when the frame runs,
  /// once the view has read the input it holds, as `focus` does.
  function focusNextFrame(): void {
    // A frame that runs before its handle is returned (a test's synchronous
    // frame) leaves nothing pending, and has no handle of its own to drop.
    let ran = false;
    let handle: number | undefined;
    handle = requestAnimationFrame(() => {
      ran = true;
      if (handle !== undefined) focusFrames.delete(handle);
      if (!view || !mayTakeFocus()) return;
      drainInput();
      view.focus();
    });
    if (!ran) focusFrames.add(handle);
  }

  const sync = createValueSync(drainFrozenInput);
  // svelte-ignore state_referenced_locally
  const theme = makeThemeCompartment(effectiveHybridSurfaceTheme(surface));
  // Language compartment lets the syntax-highlight toggle + per-tab
  // path change re-pick the active language pack without rebuilding
  // the editor. Initial extension covers the synchronous cases
  // (markdown + "no highlight"); text-class language packs land via
  // an async reconfigure after mount.
  const language = new Compartment();
  const trailingWhitespace = new Compartment();
  const editableCompartment = new Compartment();
  const readOnlyCompartment = new Compartment();
  const extraExtensionsCompartment = new Compartment();
  // Track the language we last asked for; used to dedupe redundant
  // reconfigures when reactive deps re-fire without an actual change
  // (Svelte runs $effect on any prop touch).
  let lastLanguageKey: string | null = null;
  let languageRequest = 0;

  /// Find-on-page adapter. FileEditorTab passes whichever editor is
  /// currently visible to FindBar; the bar drives matches + decorations
  /// through this surface. Shared shape with the WYSIWYG adapter via
  /// base.ts.
  export const findAdapter: FindAdapter = makeFindAdapter(() => view, drainFrozenInput);

  /// Scroll to a specific line (0-based). Called by the inspector
  /// (outline view) when the user picks a heading and this tab is
  /// in source mode.
  export function scrollToLine(line: number): void {
    if (!view) return;
    dispatchAfterInput(view, drainInput, (doc) => {
      const pos = doc.line(Math.min(Math.max(0, line), doc.lines - 1) + 1).from;
      return { selection: { anchor: pos }, effects: EditorView.scrollIntoView(pos, { y: "start" }) };
    });
    view.focus();
  }

  /// Focus the editor without changing the selection. Used by
  /// FileEditorTab on chord-driven tab switches to land the
  /// caret on the editor surface immediately. Returns true if
  /// the view was ready; caller can short-circuit otherwise.
  /// Also calls `requestMeasure()` for viewport parity with
  /// Wysiwyg's `focus()`.
  export function focus(): boolean {
    if (!view) return false;
    // `view.focus()` discards the DOM input CodeMirror has not read yet, so
    // the view reads it first.
    drainInput();
    view.focus();
    view.requestMeasure();
    return true;
  }

  /// Re-measure without focusing. Used by FileEditorTab's keep-alive
  /// host when this tab becomes active WITHOUT gaining keyboard focus
  /// (flip-back, pane-mode exit, tab switch in a non-active pane):
  /// the visibility flip alone fires no resize/focus event, so this
  /// nudges CM6 to converge any viewport work deferred while hidden.
  export function remeasure(): void {
    view?.requestMeasure();
  }

  /// Place caret at a specific document offset and focus. Used by
  /// prompt surfaces that programmatically seed text before the
  /// editor mounts.
  export function focusAt(pos: number): void {
    if (!view) return;
    dispatchAfterInput(view, drainInput, (doc) => ({
      selection: { anchor: Math.min(Math.max(0, pos), doc.length) },
    }));
    view.focus();
  }

  /// Place the caret at the end of the document and focus.
  export function focusEnd(): void {
    if (!view) return;
    dispatchAfterInput(view, drainInput, (doc) => ({ selection: { anchor: doc.length } }));
    view.focus();
  }

  /// Imperatively re-place the caret at a doc-offset range, scrolling it
  /// into view and refocusing. Unlike `maybeRestoreCaret` this is NOT gated
  /// by the one-shot `caretRestored` latch - it is the live channel the tab
  /// host drives on an explicit reopen of this kept-alive editor (the prop
  /// `initialCaret` was snapshotted once at mount and can no longer move the
  /// caret). Clamps to the current doc, so a command that arrives before
  /// content streams in is a harmless near-no-op; the real placement then
  /// still comes from `maybeRestoreCaret` once content lands.
  export function resetCaret(from: number, to: number): void {
    if (!view) return;
    dispatchAfterInput(view, drainInput, (doc) => {
      const anchor = Math.min(Math.max(0, from), doc.length);
      const head = Math.min(Math.max(0, to), doc.length);
      return { selection: { anchor, head }, effects: EditorView.scrollIntoView(anchor, { y: "nearest" }) };
    });
    if (autoFocus) {
      focusNextFrame();
    }
  }

  /// Has the view read, now, the DOM input CodeMirror still holds: on
  /// Android a composition's commit waits for the next frame. The host calls
  /// it before a move of the tab, whose copy must hold that input, and
  /// before a recovery copy is written, which must not claim to hold input
  /// the view could not read: true while some stays unread, false with no
  /// view. It reads untracked, so an effect that drains does not come to
  /// follow the text and caret the read writes.
  export function drainInput(): boolean {
    const v = view;
    if (!v) return false;
    return untrack(() => inputWatch.drain(v, frozen()));
  }

  // A search or external fill can update a read-only view without a
  // caret move. Preserve the close's record of unread input there too.
  function drainFrozenInput(): void {
    if (untrack(() => frozen())) drainInput();
  }

  /// Whether input waits in the DOM or was blocked while the view was
  /// frozen. The watch it reads by is one whose timed window is open:
  /// where an internal the reading needs is missing nothing here can tell,
  /// and the answer is that input may be held.
  export function inputPending(): boolean {
    const v = view;
    if (!v) return false;
    if (inputWatch.blocked) return true;
    const now = Date.now();
    return cmInputPending(v, { ...newInputWatch(), endedAt: now }, now);
  }

  function reconfigure(effects: StateEffect<unknown> | readonly StateEffect<unknown>[]): void {
    if (view) dispatchAfterInput(view, drainInput, () => ({ effects }));
  }

  export function removeTrailingWhitespaceInEditor(): boolean {
    if (!view) return false;
    drainInput();
    return removeTrailingWhitespace(view);
  }

  export function toggleCodeBlocksInEditor(): boolean {
    if (!view) return false;
    drainInput();
    return toggleCodeBlocks(view);
  }

  // Body-context-menu clipboard entries (mirror Wysiwyg). Keyboard
  // Cmd+C/X/V keep their own handlers; these back the right-click menu.
  export function selectionText(): string {
    return view ? clip.selectionText(view) : "";
  }
  export function copySelection(): Promise<void> {
    return view ? clip.copySelection(view) : Promise.resolve();
  }
  export function cutSelection(): Promise<void> {
    return view ? clip.cutSelection(view) : Promise.resolve();
  }
  export function pasteClipboard(): Promise<void> {
    return view ? clip.pasteClipboard(view) : Promise.resolve();
  }
  // Body-context-menu link affordances: the openable external URL under
  // the right-click point (the body menu anchors there), or null.
  export function externalUrlAtCoords(x: number, y: number): string | null {
    return view ? resolveExternalUrlAtCoords(view, x, y) : null;
  }

  onMount(() => {
    if (!host) return;
    // Seed the language compartment with whatever we can resolve
    // synchronously (markdown for .md/.txt; empty for everything
    // else, including text-class langs that load async below). The
    // async pass kicks in immediately after mount via applyLanguage.
    const { extension: initialLang, key: initialKey } = pickInitialLanguage();
    lastLanguageKey = initialKey;
    const state = EditorState.create({
      doc: value,
      selection: valueSync ? undefined : seedSelection(value),
      extensions: [
        lineNumbers(),
        history(),
        // `indentWithTab` first so Tab inserts an indent everywhere
        // in source mode (raw-text editing - no list / fence
        // detection like the WYSIWYG side). Shift-Tab outdents.
        keymap.of([indentWithTab, ...editorDefaultKeymap, ...historyKeymap]),
        // Chat-style send chord. High-prec so it beats defaultKeymap's
        // Enter -> insertNewlineAndIndent. Shift+Enter is registered
        // separately by CM6 as `"Shift-Enter"` (defaultKeymap `shift:`
        // alt), so the newline chord is unaffected. Falls through with
        // false when no host wired `onSubmit`, leaving the editor's
        // Enter behaviour as plain newline for file-editor callers.
        Prec.high(
          keymap.of([
            {
              key: "Enter",
              run: () => {
                if (!onSubmit) return false;
                onSubmit();
                return true;
              },
            },
          ]),
        ),
        language.of(initialLang),
        trailingWhitespace.of(highlightTrailingWhitespace ? trailingWhitespaceHighlight() : []),
        editableCompartment.of(EditorView.editable.of(!readonly)),
        readOnlyCompartment.of(EditorState.readOnly.of(readonly)),
        theme.extension,
        EditorView.lineWrapping,
        // Optional empty-state placeholder. Same shape as
        // Wysiwyg.svelte's wiring; both modes expose the prop
        // so a mode-toggle keeps the placeholder visible in
        // either.
        ...(placeholderText ? [placeholder(placeholderText)] : []),
        extraExtensionsCompartment.of(extraExtensions),
        breathingRoom(),
        findField,
        rightClickNoSelect(),
        frozenEditFilter(() => frozen(), inputWatch.block),
        EditorView.updateListener.of((u) => {
          inputWatch.note(u.view);
          if (onLocalEdit) for (const tr of u.transactions) if (isLocalEdit(tr)) onLocalEdit();
          if (valueSync) sync.onDocChanged(u, (s) => (value = s));
          if (u.selectionSet && onCaretChange) {
            const sel = u.state.selection.main;
            onCaretChange(sel.from, sel.to);
          }
        }),
      ],
    });
    view = new EditorView({
      state,
      parent: host,
      // A seeded state already holds its caret, so the view opens on it.
      scrollTo: valueSync ? undefined : EditorView.scrollIntoView(state.selection.main.head, { y: "center" }),
    });
    inputWatch.bind(view, () => untrack(() => frozen()));
    // Drop cursor at start of doc and focus so the editor is ready to
    // type immediately after opening / switching tabs. The restore
    // pass (below) will move it again once the persisted caret is
    // available and the doc is non-empty.
    if (valueSync) dispatchAfterInput(view, drainInput, () => ({ selection: { anchor: 0 } }));
    if (autoFocus) view.focus();
    if (valueSync) maybeRestoreCaret();
    // Unconditional deferred focus so brand-new docs (no persisted
    // caret) also re-claim focus once content has streamed in. The
    // mount-time view.focus() above runs while the doc is still
    // empty; by the time content arrives the New Draft chord handler
    // has parked focus on <body>, leaving the editor unfocused.
    // Gated on autoFocus so hosts that own their focus policy stay
    // unfocused.
    if (autoFocus) {
      focusNextFrame();
    }
    // Kick off the async resolve for text-class langs. No-op for
    // markdown (already seeded) and for "no extension" / unknown
    // extensions (the initial empty stays).
    void applyLanguage();
  });

  /// Pick the synchronous language extension for the current path +
  /// syntaxHighlight prop. Returns `key` alongside so $effect can
  /// dedupe when nothing meaningful changed.
  ///
  /// `addKeymap: false` keeps source mode as a raw editor:
  /// `@codemirror/lang-markdown` defaults to wiring `Enter` to
  /// `insertNewlineContinueMarkup` (auto-continue lists + quotes).
  /// Wysiwyg lives in a separate component with its own
  /// `chanMarkdown()` (also addKeymap=false), so this only affects
  /// source mode.
  function pickInitialLanguage(): { extension: Extension; key: string } {
    if (!syntaxHighlight) return { extension: [], key: "off" };
    const ext = extOf(path);
    if (ext === "md" || ext === "txt") {
      return { extension: markdown({ addKeymap: false }), key: "markdown" };
    }
    return { extension: [], key: ext ? `pending:${ext}` : "plain" };
  }

  function extOf(p: string): string | null {
    const dot = p.lastIndexOf(".");
    if (dot < 0 || dot === p.length - 1) return null;
    return p.slice(dot + 1).toLowerCase();
  }

  /// Resolve the language for the current props and reconfigure the
  /// compartment. Markdown is synchronous (statically imported);
  /// every other language pack lives in `codeLanguages` and loads
  /// via dynamic import on first use. The function is idempotent:
  /// `lastLanguageKey` dedupes a redundant call when Svelte re-runs
  /// the $effect without an actual prop change.
  async function applyLanguage(): Promise<void> {
    if (!view) return;
    const request = ++languageRequest;
    const target = await resolveLanguage();
    if (!view || request !== languageRequest) return;
    if (target.key === lastLanguageKey) return;
    lastLanguageKey = target.key;
    reconfigure(language.reconfigure(target.extension));
  }

  async function resolveLanguage(): Promise<{ extension: Extension; key: string }> {
    if (!syntaxHighlight) return { extension: [], key: "off" };
    const ext = extOf(path);
    if (!ext) return { extension: [], key: "plain" };
    if (ext === "md" || ext === "txt") {
      return { extension: markdown({ addKeymap: false }), key: "markdown" };
    }
    const desc = codeLanguages.find((l) => l.extensions?.includes(ext));
    if (!desc) return { extension: [], key: `unknown:${ext}` };
    try {
      const support = await desc.load();
      return { extension: support, key: `lang:${desc.name}` };
    } catch (err) {
      console.error("[chan] language pack failed to load", ext, err);
      return { extension: [], key: `failed:${ext}` };
    }
  }

  /// The first selection of a state seeded from `text`: `initialCaret`
  /// clamped to the document, where a CRLF is one line break.
  function seedSelection(text: string): { anchor: number; head: number } {
    const lim = text.replace(/\r\n?/g, "\n").length;
    const at = initialCaret ?? { from: 0, to: 0 };
    return { anchor: Math.min(Math.max(0, at.from), lim), head: Math.min(Math.max(0, at.to), lim) };
  }

  /// Apply `initialCaret` once we have a doc to land it in. Idempotent;
  /// subsequent calls no-op via the `caretRestored` flag.
  function maybeRestoreCaret(): void {
    if (caretRestored || !view) return;
    if (view.state.doc.length === 0) return;
    // No persisted caret (a plain open via the File Browser / `cs open`):
    // default to document start so the editor still places a caret AND
    // re-claims focus once content lands, mirroring the Draft path that
    // passes initialSelection. Without this an opener that omits a caret
    // leaves the file unfocused (caret unusable until the user clicks in).
    const target = caretPending ?? { from: 0, to: 0 };
    // A mount's first caret goes to the middle of the view, as a seeded
    // mount's does (Wysiwyg.svelte).
    dispatchAfterInput(view, drainInput, (doc) => {
      const anchor = Math.min(Math.max(0, target.from), doc.length);
      const head = Math.min(Math.max(0, target.to), doc.length);
      return { selection: { anchor, head }, effects: EditorView.scrollIntoView(anchor, { y: "center" }) };
    });
    caretRestored = true;
    caretPending = null;
    // The mount-time `view.focus()` runs on an empty doc; content
    // arrives async so focus falls back to <body> by the time it
    // lands. Re-assert focus once the caret is placed so a freshly-
    // opened source-mode file is typeable right away. Deferred past
    // the current frame so it lands after any same-tick blur in the
    // open path. Gated on `autoFocus` to respect hosts that own
    // their focus policy.
    if (autoFocus) {
      focusNextFrame();
    }
  }

  onDestroy(() => {
    for (const handle of focusFrames) cancelAnimationFrame(handle);
    focusFrames.clear();
    // What the view has not read yet reaches the tab before the view goes.
    drainInput();
    inputWatch.stop();
    view?.destroy();
  });

  $effect(() => {
    if (!valueSync) return;
    const before = view?.state.doc.toString();
    sync.applyExternal(view, value, { focus: autoFocus });
    // Only (re)place the caret when an EXTERNAL value change actually
    // applied content (the async file load), not on the keystroke echo
    // that writes `value` back from the live doc. Re-running on a keystroke
    // yanks the caret to document start mid-typing: on a new empty file the
    // first character flips the doc empty -> non-empty, maybeRestoreCaret
    // then resets the caret to 0, and the text reorders ("Hello" ->
    // "elloH"). We read `initialCaret` lazily (no $effect dep) so a later
    // prop update doesn't re-restore.
    if (view && before !== view.state.doc.toString()) maybeRestoreCaret();
  });

  // Reconfigure the theme compartment whenever the editor body
  // theme flips.
  $effect(() => {
    if (!view) return;
    drainInput();
    theme.reconfigure(view, effectiveHybridSurfaceTheme(surface));
  });

  // Re-pick the language pack when either the file path (different
  // extension => different language) or the user-toggled
  // syntaxHighlight switch changes. `applyLanguage` dedupes via
  // `lastLanguageKey` so a repeated re-run with no real change is
  // a no-op rather than a CM6 dispatch.
  $effect(() => {
    void path;
    void syntaxHighlight;
    void applyLanguage();
  });

  $effect(() => {
    if (!view) return;
    reconfigure(
      trailingWhitespace.reconfigure(
        highlightTrailingWhitespace ? trailingWhitespaceHighlight() : [],
      ),
    );
  });

  // A tab that starts loading turns read-only here, possibly in the frame
  // between an IME's commit and CodeMirror's read of it.
  $effect(() => {
    if (!view) return;
    reconfigure([
      editableCompartment.reconfigure(EditorView.editable.of(!readonly)),
      readOnlyCompartment.reconfigure(EditorState.readOnly.of(readonly)),
    ]);
  });

  // Read mode can keep the tab read-only across the entire close.
  $effect(() => {
    if (!frozen() && inputWatch.blocked) drainInput();
  });

  $effect(() => {
    if (!view) return;
    reconfigure(extraExtensionsCompartment.reconfigure(extraExtensions));
  });
</script>

<div class="md-source" data-density={density} data-file-drop-zone bind:this={host}></div>

<style>
  /* Keep the CodeMirror chrome wrapper themed. */
  .md-source {
    /* `flex: 1` so the wrapper always spans the full pane width
       (matches `.md-wysiwyg`). Without it, the wrapper shrinks to
       its content's intrinsic width - and once we cap `.cm-editor`
       via `--chan-page-max-width`, that intrinsic width becomes
       the cap, leaving the source view left-aligned in the pane
       instead of centered within the page-width column. */
    flex: 1;
    min-height: 0;
    height: 100%;
    overflow: auto;
    background: var(--bg);
    box-sizing: border-box;
  }
  /* Source mode uses the workspace's "code" font preference (it is
     a code editor, after all). */
  :global(.md-source .cm-editor) {
    height: 100%;
    font-size: var(--chan-editor-source-size, 14px);
    /* Center the whole CM editor (gutter + content together) within
       the cap when --chan-page-max-width is set (per-device pref
       written by state/pageWidth). Putting the cap on .cm-content
       instead would only narrow where lines wrap, leaving the
       gutter glued to the left edge and an empty band on the
       right. The scroll container .md-source stays full-width so
       the scrollbar sits at the viewport edge, matching the
       Wysiwyg side. */
    max-width: var(--chan-page-max-width, none);
    margin-inline: auto;
  }
  :global(.md-source .cm-content) {
    font-family: var(--chan-editor-code-family);
    /* The host reserves space for its floating toolbar; other source
       editors keep CodeMirror's default top padding. */
    padding-top: var(--editor-top-pad, 4px) !important;
    /* Always keep 60px below the last line. See the matching rule
       in Wysiwyg.svelte for rationale. */
    padding-bottom: 60px;
  }
  /* No `scroll-behavior: smooth` on `.cm-scroller`. `smooth` animates
     EVERY scrollTop write, including CM6's own height-estimation
     corrections while scrolling a tall doc; during a trackpad pan those
     animated corrections fight the pan (the "hang, jump opposite,
     settle" stall). Wysiwyg.svelte's `.cm-scroller` leaves it off for
     the same reason. The 60px bottom padding keeps the off-the-edge
     clearance. */
  /* Force every CM internal that could paint a background to
     transparent so `.md-source`'s `var(--bg)` shows uniformly,
     even past the longest line. CM injects theme rules as
     generated classes whose ordering we can't depend on; an
     `!important` at this static layer wins regardless. The
     gutter keeps its own bg (set on `.cm-gutters` in the theme
     extension) because its rule has higher specificity than
     these. */
  :global(.md-source .cm-editor),
  :global(.md-source .cm-editor .cm-scroller),
  :global(.md-source .cm-editor .cm-content),
  :global(.md-source .cm-editor .cm-line),
  :global(.md-source .cm-editor .cm-activeLine) {
    background-color: transparent !important;
  }
  /* Off-page tint while the page-width cap is active. See the
     matching rule in Wysiwyg.svelte for rationale. */
  :global(.chan-page-capped .md-source) {
    background: var(--page-shade);
  }
  :global(.chan-page-capped .md-source .cm-editor) {
    background-color: var(--bg) !important;
  }
  /* Line-spacing pref. Mirrors the Wysiwyg data-density rules so
     standard and compact flip both editors in lockstep. */
  :global(.md-source[data-density="standard"] .cm-line) { line-height: 1.7; }
  :global(.md-source[data-density="compact"] .cm-line) { line-height: 1.55; }

  /* Find-on-page highlight (mirror of the Wysiwyg rule). The
     CodeMirror Decoration.mark wraps each match in a <span> with
     these classes; the active match also picks up the orange ring.
     Same CSS variables as the WYSIWYG side so both modes look the
     same across a Wysiwyg <-> Source toggle. */
  :global(.md-source .find-match) {
    background: var(--find-match-bg, rgba(255, 213, 0, 0.45));
    border-radius: 2px;
  }
  :global(.md-source .find-match--current) {
    background: var(--find-match-current-bg, rgba(255, 140, 0, 0.65));
    outline: 1px solid var(--find-match-current-border, rgba(180, 80, 0, 0.9));
  }
  :global(.md-source .cm-trailing-whitespace) {
    background: rgba(220, 38, 38, 0.22);
    border-radius: 2px;
  }
</style>
