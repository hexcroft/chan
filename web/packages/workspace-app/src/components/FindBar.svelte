<script lang="ts">
  // Find-on-page bar. Floats top-right of the editor canvas; one
  // per tab, mounted by FileEditorTab when `tab.find?.open` is set.
  // Host-driven only: the chan side binds no chord to opening
  // Find - browser users get Cmd+F natively, chan-desktop fires
  // `app.find.open` via the chan:command bridge.
  //
  // FindBar is the policy layer; both editor adapters are pure
  // imperative surfaces (FindAdapter in editor/find.ts). The bar
  // owns: debounce, currentIndex clamping across rescans, kbd
  // handling, and the highlight + scroll dispatch after every
  // mutation, which waits while the editor is busy (`busy`).

  import { onDestroy, tick, untrack } from "svelte";
  import { MAX_FIND_MATCHES, type FindAdapter, type FindRange } from "../editor/find";
  import {
    closeFind,
    setFindCaseSensitive,
    setFindCurrentIndex,
    setFindQuery,
    setFindResults,
    type FindState,
  } from "../state/tabs.svelte";

  let {
    find,
    adapter,
    docText,
    tabId,
    busy,
    mayTakeFocus,
  }: {
    find: FindState;
    adapter: FindAdapter | undefined;
    docText: string;
    tabId: string;
    /// Whether the editor holds input it has not read yet or has not caught
    /// up with `docText`; while it does, the bar dispatches nothing into it
    /// and takes no focus from it. Absent, it never does.
    busy?: () => boolean;
    /// Whether the input may take the keyboard now, asked at the moment it
    /// would: the host's answer for its tab and the keyboard's owner. Read
    /// as reactive state, so a change to no also ends a focus that waits.
    /// Absent, it may.
    mayTakeFocus?: () => boolean;
  } = $props();

  // Input ref for focus-on-mount + focus-back-on-mode-flip.
  let inputEl: HTMLInputElement | undefined = $state();

  // Debounce timer for rescan. Killed on every state change that
  // would re-trigger a scan; latest one wins.
  let scanTimer: ReturnType<typeof setTimeout> | undefined;
  const SCAN_DEBOUNCE_MS = 150;

  /// What the bar owes the editor from a time it was busy, when any dispatch
  /// into it (a highlight, a clear, a scroll, a caret) would have thrown away
  /// input it had not read: the steps Next (+1) and Prev (-1) asked for
  /// meanwhile under the query and case flag now set, in order. The scan
  /// that runs once the editor has caught up paints the matches of the text
  /// it then shows and takes these steps over them. Null while nothing
  /// waits.
  let owed: { steps: Array<1 | -1> } | null = null;

  /// Whether an action that dispatches into the editor waits: the editor is
  /// busy, or an earlier action waits, which it must not overtake.
  function waiting(): boolean {
    return owed !== null || busy?.() === true;
  }

  /// Leaves an action, and the step it takes if any, to the scan that runs
  /// once the editor has caught up.
  function owe(step?: 1 | -1): void {
    owed ??= { steps: [] };
    if (step !== undefined) owed.steps.push(step);
    scheduleScan();
  }

  /// The index a step of Next (+1) or Prev (-1) moves to from `idx` among
  /// `n` matches.
  function stepIndex(idx: number, dir: 1 | -1, n: number): number {
    if (dir === 1) return (Math.max(0, idx) + 1) % n;
    return ((idx < 0 ? 0 : idx) - 1 + n) % n;
  }

  function clamp(idx: number, len: number): number {
    if (len === 0) return -1;
    if (idx < 0) return 0;
    if (idx >= len) return len - 1;
    return idx;
  }

  /// Pick the new currentIndex after a rescan. Goal: keep the
  /// user looking at the same spot they were on. Strategy:
  ///   - if the previous current match has an identical-range
  ///     survivor in the new list, jump to it
  ///   - otherwise, land on the new match whose start offset is
  ///     closest to the previous current's start
  ///   - if there was no previous current (-1) or no matches,
  ///     return -1 / 0 appropriately
  function reanchorIndex(
    prevIdx: number,
    prevMatches: FindRange[],
    next: FindRange[],
  ): number {
    if (next.length === 0) return -1;
    if (prevIdx < 0 || prevIdx >= prevMatches.length) return 0;
    const prev = prevMatches[prevIdx]!;
    let best = 0;
    let bestDelta = Math.abs(next[0]!.from - prev.from);
    for (let i = 1; i < next.length; i++) {
      const d = Math.abs(next[i]!.from - prev.from);
      if (d < bestDelta) {
        best = i;
        bestDelta = d;
      }
    }
    return best;
  }

  function doScan(): void {
    if (!adapter) return;
    // A busy editor's text is about to change under the scan, and the
    // highlight dispatch would throw away the input it has not read. The
    // scan waits a delay at a time, and then reads the text the editor
    // shows once it has caught up, which `docText` may already have held.
    if (busy?.()) {
      owe();
      return;
    }
    const debt = owed;
    owed = null;
    // After a wait the bar's matches are offsets in the text as it was. The
    // ranges the view paints have followed every change since, so they find
    // the current match again in the text the editor shows.
    const prev = debt === null ? find.matches : adapter.painted();
    const prevIdx = find.currentIndex;
    const next = adapter.scan(find.query, { caseSensitive: find.caseSensitive });
    let idx = reanchorIndex(prevIdx, prev, next);
    if (debt !== null && next.length > 0) {
      for (const dir of debt.steps) idx = stepIndex(idx, dir, next.length);
    }
    setFindResults(find, next, idx, next.length >= MAX_FIND_MATCHES);
    adapter.highlightAll(next, find.currentIndex);
    if (find.currentIndex >= 0) adapter.scrollIntoView(find.currentIndex);
    if (debt === null) return;
    lastPaintedIndex = find.currentIndex;
    if (debt.steps.length > 0 && find.currentIndex >= 0) adapter.placeCursor(find.currentIndex);
  }

  function scheduleScan(): void {
    if (scanTimer) clearTimeout(scanTimer);
    scanTimer = setTimeout(() => {
      scanTimer = undefined;
      doScan();
    }, SCAN_DEBOUNCE_MS);
  }

  /// The query and case flag the scan effect last ran with.
  let searched: { query: string; caseSensitive: boolean } | undefined;

  // Re-scan whenever the query, the case-sensitivity flag, the
  // adapter (mode toggle), the doc text (edits / external reloads),
  // or the tab id changes. The tabId dependency is so a fresh
  // FindBar mount (different tab) treats its first scan as
  // immediate state, not a continuation.
  $effect(() => {
    // Read every dependency so Svelte tracks them.
    find.query;
    find.caseSensitive;
    docText;
    adapter;
    tabId;
    // A step owed is one over the matches of the query and case flag it was
    // asked under. Taken over the matches of others, it would move the
    // current match and the caret where no step was asked, so a change to
    // either drops it, whether or not the editor is still busy: the scan
    // owed may not have run yet once it is idle.
    const changed = searched !== undefined && (searched.query !== find.query || searched.caseSensitive !== find.caseSensitive);
    if (changed && owed !== null) owed.steps.length = 0;
    searched = { query: find.query, caseSensitive: find.caseSensitive };
    if (!find.open) return;
    if (!adapter) return;
    if (find.query === "") {
      // An empty query paints nothing. The view may still paint highlights
      // the bar holds no matches for: a bar closed while the editor was busy
      // leaves their clear to the one opened before the editor is idle.
      const painted = adapter.painted().length > 0;
      if (find.matches.length > 0 || painted) {
        if (find.matches.length > 0) setFindResults(find, [], -1, false);
        if (untrack(waiting)) owe();
        else adapter.clearHighlights();
      }
      return;
    }
    scheduleScan();
  });

  // When currentIndex changes via prev/next, repaint + scroll.
  // Wrapped in untrack-ish via a previous-value memo so this
  // doesn't fight the scan effect (which also calls highlightAll).
  // While the editor is busy the scan that runs once it has caught up paints
  // the index, and records it here.
  let lastPaintedIndex = -1;
  $effect(() => {
    if (!adapter) return;
    if (!find.open) return;
    if (find.currentIndex === lastPaintedIndex) return;
    if (untrack(waiting)) {
      owe();
      return;
    }
    lastPaintedIndex = find.currentIndex;
    if (find.matches.length === 0) return;
    if (find.currentIndex < 0) return;
    adapter.highlightAll(find.matches, find.currentIndex);
    adapter.scrollIntoView(find.currentIndex);
  });

  // Auto-focus the input on mount + whenever it comes back into
  // the DOM after a mode switch. `focusNonce` also bumps when the
  // bar is already open and the host sends app.find.open again.
  // Each run asks for the focus for this mount and this nonce; the run's
  // cleanup ends what it asked for, at the next run, at a close and at
  // teardown.
  $effect(() => {
    const input = inputEl;
    if (!input || !find.open) return;
    // Touch tabId so the focus runs on every fresh mount.
    tabId;
    const nonce = find.focusNonce;
    // Asked while the host already says no, the request is not made: no
    // change follows for the effect below to hear, and an answer that turns
    // back before the first look must not find a request waiting.
    if (untrack(() => mayTakeFocus?.() === false)) return;
    const ask = { input, nonce, dropped: false };
    currentAsk = ask;
    void tick().then(() => focusOnceIdle(ask));
    return dropFocusRequest;
  });

  // The host's answer ends a request the moment it turns to no (the tab left
  // the focused pane's front, an owner above the panes took the keyboard),
  // so an answer that turns back before the request's first look, or before
  // the editor is idle, does not revive it.
  $effect(() => {
    if (mayTakeFocus?.() === false) dropFocusRequest();
  });

  /// A request for the focus: the mount and the focus nonce it was made for,
  /// and whether it has ended.
  type FocusAsk = { input: HTMLInputElement; nonce: number; dropped: boolean };

  // A waiting request holds a retry and a watch of the keyboard, and ending
  // it drops both. Before it waits it holds only its first look, queued on
  // a tick, where nothing shows that it ended: the host's answer can turn to
  // no and back within that tick, and the look would find a request that
  // looks current. So ending a request also marks it dropped, and a dropped
  // request stays ended.
  let currentAsk: FocusAsk | undefined;
  let focusTimer: ReturnType<typeof setTimeout> | undefined;
  let unwatchKeyboard: (() => void) | undefined;

  function dropFocusRequest(): void {
    if (currentAsk) currentAsk.dropped = true;
    currentAsk = undefined;
    if (focusTimer) clearTimeout(focusTimer);
    focusTimer = undefined;
    unwatchKeyboard?.();
    unwatchKeyboard = undefined;
  }

  function stillAsked(ask: FocusAsk): boolean {
    return !ask.dropped && ask.input === inputEl && ask.input.isConnected && ask.nonce === find.focusNonce;
  }

  /// Whether the keyboard has left `from`, where it was when a request
  /// began to wait; never, for a request that has not waited.
  function keyboardLeft(from: Element | null | undefined): boolean {
    return from !== undefined && document.activeElement !== from;
  }

  // Focus taken from a busy editor makes CodeMirror redraw it for the blur
  // before it has read its input, which throws that input away, so the
  // input takes focus once the editor is idle. That wait outlasts the
  // person's next move: a focus taken after the keyboard has moved on would
  // take it from wherever it went, another pane's editor holding an unread
  // commit of its own among them. So the request ends once the keyboard
  // leaves where it was when the wait began, and the host's answer is read
  // again at every look: it can turn to no after the request is made and
  // before the effect above has run.
  function focusOnceIdle(ask: FocusAsk, from?: Element | null): void {
    focusTimer = undefined;
    if (!stillAsked(ask)) return;
    // A focused node removed from the page fires no focusout, so the
    // keyboard's place is read again here as well as watched.
    if (keyboardLeft(from) || mayTakeFocus?.() === false) {
      dropFocusRequest();
      return;
    }
    if (busy?.() === true) {
      const at = from === undefined ? document.activeElement : from;
      if (from === undefined) watchKeyboard(ask, at);
      focusTimer = setTimeout(() => focusOnceIdle(ask, at), SCAN_DEBOUNCE_MS);
      return;
    }
    dropFocusRequest();
    ask.input.focus();
    if (find.query) ask.input.select();
  }

  /// Ends the waiting request once the keyboard has left `from`, even if it
  /// comes back before the editor is idle. The place is read after the
  /// event, so a window that loses and regains focus, leaving the keyboard
  /// where it was, ends nothing. A check ends only the request it watches
  /// for: a later request, made before the check runs, was asked with the
  /// keyboard where it is now.
  function watchKeyboard(ask: FocusAsk, from: Element | null): void {
    const check = (): void => {
      queueMicrotask(() => {
        if (currentAsk === ask && keyboardLeft(from)) dropFocusRequest();
      });
    };
    document.addEventListener("focusin", check, true);
    document.addEventListener("focusout", check, true);
    unwatchKeyboard = () => {
      document.removeEventListener("focusin", check, true);
      document.removeEventListener("focusout", check, true);
    };
  }

  onDestroy(() => {
    if (scanTimer) clearTimeout(scanTimer);
    clearOnceIdle(adapter, find, busy);
  });

  /// Clears the highlights once the editor can take the dispatch. The bar is
  /// gone by then, so the wait runs on timers of its own, and it ends with
  /// nothing cleared once Find is open on the tab again: that bar paints.
  function clearOnceIdle(on: FindAdapter | undefined, state: FindState, isBusy: (() => boolean) | undefined): void {
    if (!on) return;
    const attempt = (): void => {
      if (isBusy?.() !== true) {
        on.clearHighlights();
        return;
      }
      setTimeout(() => {
        if (!state.open) attempt();
      }, SCAN_DEBOUNCE_MS);
    };
    attempt();
  }

  /// Next (+1) or Prev (-1): the index moves and the caret goes to the
  /// match, or, while an action waits, the step waits with it.
  function step(dir: 1 | -1): void {
    const n = find.matches.length;
    if (n === 0) return;
    if (waiting()) {
      owe(dir);
      return;
    }
    setFindCurrentIndex(find, stepIndex(find.currentIndex, dir, n));
    adapter?.placeCursor(find.currentIndex);
  }
  function goNext(): void {
    step(1);
  }
  function goPrev(): void {
    step(-1);
  }
  function close(): void {
    closeFind(tabId);
  }

  function onKeydown(e: KeyboardEvent): void {
    if (e.key === "Escape") {
      e.preventDefault();
      close();
      return;
    }
    if (e.key === "Enter") {
      e.preventDefault();
      if (e.shiftKey) goPrev();
      else goNext();
      return;
    }
  }

  function onCaseToggle(): void {
    setFindCaseSensitive(find, !find.caseSensitive);
  }

  // Counter label. "10000+" when truncated; "0 of 0" with red
  // ring when query is set but produced nothing; "N of M"
  // otherwise; blank placeholder when query is empty.
  const counter = $derived.by(() => {
    if (find.query === "") return "";
    const n = find.matches.length;
    if (find.truncated) return `${find.currentIndex + 1} of ${MAX_FIND_MATCHES}+`;
    if (n === 0) return "0 of 0";
    return `${clamp(find.currentIndex, n) + 1} of ${n}`;
  });
  const noMatches = $derived(find.query !== "" && find.matches.length === 0);
  const stateMessage = $derived.by(() => {
    if (find.query === "") return "Empty search, type something";
    if (find.matches.length === 0) return "No matches in this document.";
    return "";
  });
</script>

<div class="find-bar" role="search" aria-label="find in document">
  <div class="find-row">
    <input
      bind:this={inputEl}
      bind:value={() => find.query, (query) => setFindQuery(find, query)}
      onkeydown={onKeydown}
      class="find-input"
      class:no-matches={noMatches}
      type="text"
      placeholder="Find in document"
      aria-label="find query"
      spellcheck="false"
      autocomplete="off"
    />
    <span class="find-counter" aria-live="polite">{counter}</span>
    <button
      class="find-btn"
      onclick={onCaseToggle}
      class:on={find.caseSensitive}
      title="match case"
      aria-label="match case"
      aria-pressed={find.caseSensitive}
    >Aa</button>
    <button
      class="find-btn"
      onclick={goPrev}
      disabled={find.matches.length === 0}
      title="previous match (Shift+Enter)"
      aria-label="previous match"
    >▲</button>
    <button
      class="find-btn"
      onclick={goNext}
      disabled={find.matches.length === 0}
      title="next match (Enter)"
      aria-label="next match"
    >▼</button>
    <button
      class="find-btn"
      onclick={close}
      title="close (Esc)"
      aria-label="close find bar"
    >×</button>
  </div>
  {#if stateMessage}
    <div class="find-state" aria-live="polite">{stateMessage}</div>
  {/if}
</div>

<style>
  .find-bar {
    position: absolute;
    top: 8px;
    right: 8px;
    z-index: 40;
    display: flex;
    flex-direction: column;
    align-items: stretch;
    gap: 4px;
    padding: 4px 6px;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 8px;
    box-shadow: 0 4px 14px rgba(0, 0, 0, 0.18);
    font-size: 13px;
    color: var(--text);
  }
  .find-row {
    display: flex;
    align-items: center;
    gap: 4px;
  }
  .find-input {
    width: 280px;
    background: var(--bg);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 4px;
    padding: 4px 6px;
    font: inherit;
    outline: none;
  }
  .find-input:focus {
    border-color: var(--accent, var(--btn-hover));
  }
  .find-input.no-matches {
    box-shadow: 0 0 0 1px #d33 inset;
  }
  .find-counter {
    min-width: 56px;
    text-align: right;
    font-variant-numeric: tabular-nums;
    color: var(--text-secondary);
    font-size: 12px;
    padding: 0 2px;
  }
  .find-btn {
    background: none;
    border: 1px solid transparent;
    border-radius: 4px;
    color: var(--text-secondary);
    cursor: pointer;
    font: inherit;
    font-size: 13px;
    line-height: 1;
    padding: 3px 6px;
  }
  .find-btn:hover:not(:disabled) {
    background: var(--hover-bg);
    color: var(--text);
  }
  .find-btn.on {
    background: var(--hover-bg);
    color: var(--text);
  }
  .find-btn:disabled {
    opacity: 0.4;
    cursor: default;
  }
  .find-state {
    color: var(--text-secondary);
    font-size: 12px;
    padding: 1px 2px 0;
  }
</style>
