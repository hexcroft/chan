<script lang="ts">
  import { onDestroy } from "svelte";
  import ArrowDown from "@lucide/svelte/icons/arrow-down";
  import ArrowLeft from "@lucide/svelte/icons/arrow-left";
  import ArrowRight from "@lucide/svelte/icons/arrow-right";
  import ArrowUp from "@lucide/svelte/icons/arrow-up";
  import ChevronDown from "@lucide/svelte/icons/chevron-down";
  import Keyboard from "@lucide/svelte/icons/keyboard";
  import type { LatchMode } from "../terminal/mobileKeyboard";
  import {
    VNC_FUNCTION_KEYS,
    VNC_MODIFIERS,
    type VncBarKeyId,
    type VncModifierId,
  } from "../vnc/keys";

  let {
    modifiers,
    fnOpen = $bindable(false),
    viewOnly = false,
    touchHost = false,
    softKeyboardOpen = false,
    onToggleModifier,
    onKey,
    onCtrlAltDel,
    onPaste,
    onToggleSoftKeyboard,
  }: {
    modifiers: Record<VncModifierId, LatchMode>;
    fnOpen?: boolean;
    viewOnly?: boolean;
    touchHost?: boolean;
    softKeyboardOpen?: boolean;
    onToggleModifier: (id: VncModifierId) => void;
    onKey: (key: VncBarKeyId) => void;
    onCtrlAltDel: () => void;
    onPaste: () => void;
    onToggleSoftKeyboard?: () => void;
  } = $props();

  const REPEAT_DELAY_MS = 350;
  const REPEAT_INTERVAL_MS = 65;

  let repeatDelayTimer: ReturnType<typeof setTimeout> | null = null;
  let repeatIntervalTimer: ReturnType<typeof setInterval> | null = null;
  let suppressClickKey: VncBarKeyId | null = null;

  function clearRepeatTimers(): void {
    if (repeatDelayTimer !== null) {
      clearTimeout(repeatDelayTimer);
      repeatDelayTimer = null;
    }
    if (repeatIntervalTimer !== null) {
      clearInterval(repeatIntervalTimer);
      repeatIntervalTimer = null;
    }
  }

  onDestroy(clearRepeatTimers);

  // Keeping mousedown/pointerdown from moving focus ensures clicking a bar
  // button never steals focus from the VNC canvas or mobile input textarea.
  function preserveFocus(e: Event): void {
    e.preventDefault();
  }

  function startArrowRepeat(e: PointerEvent, key: VncBarKeyId): void {
    e.preventDefault();
    if (viewOnly) return;
    if (typeof e.button === "number" && e.button !== 0) return;
    clearRepeatTimers();
    suppressClickKey = key;
    onKey(key);
    repeatDelayTimer = setTimeout(() => {
      repeatDelayTimer = null;
      onKey(key);
      repeatIntervalTimer = setInterval(() => {
        onKey(key);
      }, REPEAT_INTERVAL_MS);
    }, REPEAT_DELAY_MS);
  }

  function endArrowPointerUp(): void {
    clearRepeatTimers();
  }

  function cancelArrowRepeat(): void {
    clearRepeatTimers();
    suppressClickKey = null;
  }

  function handleArrowClick(key: VncBarKeyId): void {
    if (suppressClickKey === key) {
      suppressClickKey = null;
      return;
    }
    suppressClickKey = null;
    if (!viewOnly) onKey(key);
  }
</script>

<div class="vnc-key-bar-wrap">
  {#if fnOpen && !viewOnly}
    <div class="vnc-fn-row" role="toolbar" aria-label="VNC function keys">
      {#each VNC_FUNCTION_KEYS as fn (fn.id)}
        <button
          type="button"
          class="key-btn fn-btn"
          tabindex="-1"
          data-vnc-key={fn.id}
          aria-label={fn.label}
          onpointerdown={preserveFocus}
          onmousedown={preserveFocus}
          onclick={() => onKey(fn.id)}
        >
          {fn.label}
        </button>
      {/each}
    </div>
  {/if}
  <div class="vnc-key-bar" role="toolbar" aria-label="VNC keyboard keys">
    <button
      type="button"
      class="key-btn"
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-key="esc"
      aria-label="Escape"
      onpointerdown={preserveFocus}
      onmousedown={preserveFocus}
      onclick={() => onKey("esc")}
    >
      Esc
    </button>
    <button
      type="button"
      class="key-btn"
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-key="tab"
      aria-label="Tab"
      onpointerdown={preserveFocus}
      onmousedown={preserveFocus}
      onclick={() => onKey("tab")}
    >
      Tab
    </button>
    {#each VNC_MODIFIERS as mod (mod.id)}
      {@const mode = modifiers[mod.id]}
      <button
        type="button"
        class="key-btn modifier"
        class:active={mode !== "off"}
        class:locked={mode === "locked"}
        tabindex="-1"
        disabled={viewOnly}
        data-vnc-modifier={mod.id}
        data-latch-mode={mode}
        aria-label={mod.ariaLabel}
        aria-pressed={mode !== "off"}
        onpointerdown={preserveFocus}
        onmousedown={preserveFocus}
        onclick={() => onToggleModifier(mod.id)}
      >
        {mod.label}
      </button>
    {/each}
    <button
      type="button"
      class="key-btn"
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-action="ctrl-alt-del"
      aria-label="Send Ctrl+Alt+Del"
      title="Send Ctrl+Alt+Del"
      onpointerdown={preserveFocus}
      onmousedown={preserveFocus}
      onclick={onCtrlAltDel}
    >
      CAD
    </button>
    <button
      type="button"
      class="key-btn modifier"
      class:active={fnOpen && !viewOnly}
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-action="fn"
      aria-label="Function keys"
      aria-pressed={fnOpen && !viewOnly}
      title="Show or hide F1-F12 keys"
      onpointerdown={preserveFocus}
      onmousedown={preserveFocus}
      onclick={() => {
        fnOpen = !fnOpen;
      }}
    >
      Fn
    </button>
    <button
      type="button"
      class="key-btn"
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-action="paste"
      aria-label="Paste clipboard to VNC"
      title="Paste clipboard to VNC"
      onpointerdown={preserveFocus}
      onmousedown={preserveFocus}
      onclick={onPaste}
    >
      Paste
    </button>
    <div class="spacer" aria-hidden="true"></div>
    <button
      type="button"
      class="key-btn icon-btn"
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-key="left"
      aria-label="Left arrow"
      onpointerdown={(e) => startArrowRepeat(e, "left")}
      onpointerup={endArrowPointerUp}
      onpointercancel={cancelArrowRepeat}
      onpointerleave={cancelArrowRepeat}
      onmousedown={preserveFocus}
      onclick={() => handleArrowClick("left")}
    >
      <ArrowLeft size={16} strokeWidth={2} aria-hidden="true" />
    </button>
    <button
      type="button"
      class="key-btn icon-btn"
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-key="down"
      aria-label="Down arrow"
      onpointerdown={(e) => startArrowRepeat(e, "down")}
      onpointerup={endArrowPointerUp}
      onpointercancel={cancelArrowRepeat}
      onpointerleave={cancelArrowRepeat}
      onmousedown={preserveFocus}
      onclick={() => handleArrowClick("down")}
    >
      <ArrowDown size={16} strokeWidth={2} aria-hidden="true" />
    </button>
    <button
      type="button"
      class="key-btn icon-btn"
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-key="up"
      aria-label="Up arrow"
      onpointerdown={(e) => startArrowRepeat(e, "up")}
      onpointerup={endArrowPointerUp}
      onpointercancel={cancelArrowRepeat}
      onpointerleave={cancelArrowRepeat}
      onmousedown={preserveFocus}
      onclick={() => handleArrowClick("up")}
    >
      <ArrowUp size={16} strokeWidth={2} aria-hidden="true" />
    </button>
    <button
      type="button"
      class="key-btn icon-btn"
      tabindex="-1"
      disabled={viewOnly}
      data-vnc-key="right"
      aria-label="Right arrow"
      onpointerdown={(e) => startArrowRepeat(e, "right")}
      onpointerup={endArrowPointerUp}
      onpointercancel={cancelArrowRepeat}
      onpointerleave={cancelArrowRepeat}
      onmousedown={preserveFocus}
      onclick={() => handleArrowClick("right")}
    >
      <ArrowRight size={16} strokeWidth={2} aria-hidden="true" />
    </button>
    {#if touchHost && onToggleSoftKeyboard}
      <button
        type="button"
        class="key-btn icon-btn keyboard-btn"
        class:active={softKeyboardOpen}
        tabindex="-1"
        disabled={viewOnly}
        data-vnc-action="soft-keyboard"
        aria-label={softKeyboardOpen ? "Hide keyboard" : "Show keyboard"}
        aria-pressed={softKeyboardOpen}
        onpointerdown={preserveFocus}
        onmousedown={preserveFocus}
        onclick={onToggleSoftKeyboard}
      >
        {#if softKeyboardOpen}
          <ChevronDown size={16} strokeWidth={2} aria-hidden="true" />
        {:else}
          <Keyboard size={16} strokeWidth={2} aria-hidden="true" />
        {/if}
      </button>
    {/if}
  </div>
</div>

<style>
  .vnc-key-bar-wrap {
    flex: none;
    display: flex;
    flex-direction: column;
    background: var(--bg-card);
    border-top: 1px solid var(--border);
    user-select: none;
    -webkit-user-select: none;
  }

  .vnc-fn-row,
  .vnc-key-bar {
    display: flex;
    align-items: center;
    gap: 5px;
    padding: 4px 6px;
    overflow-x: auto;
    overflow-y: hidden;
    scrollbar-width: none;
    -webkit-overflow-scrolling: touch;
  }

  .vnc-fn-row {
    border-bottom: 1px solid var(--border);
  }

  .vnc-fn-row::-webkit-scrollbar,
  .vnc-key-bar::-webkit-scrollbar {
    display: none;
  }

  .spacer {
    flex: 1 0 4px;
  }

  .key-btn {
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 34px;
    height: 30px;
    padding: 0 8px;
    border: 1px solid var(--btn-border);
    border-radius: 6px;
    background: var(--btn-bg);
    color: var(--text);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12.5px;
    font-weight: 500;
    line-height: 1;
    touch-action: manipulation;
    cursor: pointer;
  }

  .key-btn.fn-btn {
    min-width: 32px;
    height: 26px;
    padding: 0 6px;
    font-size: 11.5px;
  }

  .key-btn.icon-btn {
    min-width: 34px;
    padding: 0 6px;
  }

  .key-btn:active:not(:disabled) {
    background: var(--hover-bg);
  }

  .key-btn:disabled {
    opacity: 0.45;
    cursor: not-allowed;
  }

  .key-btn.modifier.active {
    background: color-mix(in srgb, var(--link) 18%, var(--btn-bg));
    border-color: var(--link);
    color: var(--link);
  }

  .key-btn.modifier.locked {
    background: var(--link);
    border-color: var(--link);
    color: #ffffff;
    font-weight: 600;
    box-shadow: inset 0 -2px 0 rgba(255, 255, 255, 0.75);
  }

  .key-btn.keyboard-btn {
    color: var(--text-secondary);
  }

  .key-btn.keyboard-btn.active {
    color: var(--link);
    border-color: var(--link);
  }
</style>
