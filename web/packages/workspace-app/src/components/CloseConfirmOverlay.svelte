<script lang="ts">
  // The window's close prompt. On a desktop with the close preflight it
  // shows the close controller's question, the window's own or the host's:
  // with nothing at risk the window's question is the prompt an older
  // desktop shows (Hide, Close, Detach, and Cancel or Keep Window as the
  // default); with edits at risk it names the tabs, says why Keep is not
  // offered when it is not, and offers the controller's buttons in order,
  // the first (Keep editing) being the default and the one Escape answers.
  // Older desktops and the phone's title-bar close keep the
  // Hide / Close / Cancel prompt, Cancel or Keep Window being the safe
  // default and Escape action.
  //
  // Beside the prompt: the notice of a close that went or may have gone,
  // which offers each at-risk tab's text to copy or download and never
  // leads back to editing here, and the controller's status line.

  import X from "@lucide/svelte/icons/x";
  import {
    cancelCloseConfirmForConnectionChange,
    answerCloseConfirm,
    closeConfirmState,
    copyRecoveryText,
    downloadRecoveryText,
    flushAndCloseWindow,
    flushAndHideWindow,
    resolveCloseConfirm,
    shownCloseQuestion,
  } from "../state/closeConfirm.svelte";
  import { answerHostQuestion, answerWindowQuestion, closeView, dismissCloseStatus } from "../state/closePreflight.svelte";
  import type { CloseButtonId, CloseQuestion } from "../state/closePreflightQuestion";
  import { mayMutateServerBeforeHost } from "../state/closePreflightRegistration";
  import { appInputBlocked, discardWindowSession, setTransientStatus, topCoverRoot, ui } from "../state/store.svelte";
  import { tmuxPaneTabs } from "../state/tabs.svelte";
  import { api } from "../api/client";
  import { errorText } from "../api/errors";
  import { isTauriMobileShell, type ClosePreflightAction } from "../api/desktop";
  import { connectionHealth } from "../state/connectionHealth.svelte";
  import {
    CLOSE_RECOVERY_TAG,
    coverTabRing,
    handKeyboardToTopCover,
    mayFocus,
    ownerTag,
    registerKeyboardTaker,
    stepTabRing,
  } from "../state/keyboardOwner.svelte";
  import { canTakeFocus } from "@chan/web-shared/modal-focus";
  import { untrack } from "svelte";

  let overlayEl: HTMLDivElement | null = $state(null);

  const question = $derived(shownCloseQuestion());
  const legacyOpen = $derived(question === null && closeConfirmState.prompt);
  const open = $derived(question !== null || legacyOpen);
  // A tmux window offers Detach: the connection ends and tmux keeps running,
  // so every chan window of the connection goes while the control terminal
  // stays. Read when the prompt opens; the tabs do not change under it.
  const tmuxWindow = $derived(open && tmuxPaneTabs().length > 0);

  // A pending decision belongs to the connection it opened under. Redial
  // status changes within one outage do not invalidate a later prompt.
  let observedCover = ui.disconnectBlocking;
  $effect(() => {
    const covered = ui.disconnectBlocking;
    if (
      legacyOpen &&
      (connectionHealth.outageEpoch !== closeConfirmState.outageEpochAtOpen ||
        (covered && !observedCover && !closeConfirmState.coveredAtOpen))
    ) {
      cancelCloseConfirmForConnectionChange();
    }
    observedCover = covered;
  });

  // The controller's question answers as the older prompt cancels: at an
  // outage edge, or when a cover appears over it that was not up when it
  // was asked. The window's question keeps editing, the host's cancels.
  let questionSeen: { serial: number; outage: number; covered: boolean } | null = null;
  $effect(() => {
    const covered = ui.disconnectBlocking;
    const outage = connectionHealth.outageEpoch;
    const shown = question;
    if (shown === null) {
      questionSeen = null;
      return;
    }
    const seen = questionSeen;
    if (seen === null || seen.serial !== shown.serial) {
      questionSeen = { serial: shown.serial, outage, covered };
      return;
    }
    if (outage !== seen.outage || (covered && !seen.covered)) {
      untrack(() => answer(shown, shown.owner === "local" ? "keep-editing" : "cancel"));
      return;
    }
    seen.covered = covered;
  });

  const refusal = $derived(closeConfirmState.refusal);
  const lastShown = $derived(question?.lastShown ?? closeConfirmState.native?.last_shown ?? false);
  const terminalExit = $derived(closeConfirmState.native?.terminal_exit ?? false);
  const twoChoice = $derived(closeConfirmState.twoChoice);

  // With nothing at risk the window's question keeps the older prompt's
  // order, its default (Cancel or Keep Window) last; any other question
  // reads in the controller's order, its default first.
  const clean = $derived(question !== null && question.owner === "local" && question.atRisk.length === 0);
  const buttons = $derived.by(() => {
    if (question === null) return [];
    const all = question.buttons;
    return clean ? [...all.slice(1), all[0]!] : all;
  });

  const HOST_TITLES: Record<ClosePreflightAction, string> = {
    hide: "Hide this window?",
    close: "Close this window?",
    quit: "Quit chan?",
    restart_update: "Restart chan to update?",
    detach: "Detach this window?",
    disconnect: "Disconnect this window?",
    switch_computers: "Leave this window for Computers?",
    switch_window: "Switch to another window?",
    reload: "Reload this window?",
  };

  function title(shown: CloseQuestion | null): string {
    if (shown?.owner === "host") return HOST_TITLES[shown.action];
    return lastShown ? "Close this window and quit chan?" : "close this window?";
  }

  // The safe answers keep the quiet style, the destructive ones its accent.
  function buttonClass(id: CloseButtonId): string {
    if (id === "cancel" || id === "keep-editing" || id === "keep-open") return "cancel";
    if (id === "close" || id === "discard" || id === "cancel-transfer-close") return "close";
    return id;
  }

  function answer(shown: CloseQuestion, id: CloseButtonId): void {
    if (shown.owner === "local") answerWindowQuestion(id);
    else answerHostQuestion(id);
  }

  // Hide: bury the window (sessions stay warm, reopenable from the Window menu).
  // The desktop refuses chan's last shown window while terminals would end with
  // it, and the prompt then stays up with its reason.
  async function hide(): Promise<void> {
    const prompt = closeConfirmState.resolve;
    const refused = await flushAndHideWindow();
    if (closeConfirmState.resolve !== prompt) return;
    // A phone with the close preflight reports a stay on the status line.
    // An older phone still needs the prompt to show the refusal.
    if (refused && isTauriMobileShell() && !mayMutateServerBeforeHost()) {
      resolveCloseConfirm("cancel");
      return;
    }
    if (refused) {
      closeConfirmState.refusal = refused;
      return;
    }
    resolveCloseConfirm("hide");
  }

  // Close: discard this window's session blob (the server reaps its terminals)
  // and ask the host to destroy the window, so it leaves no hidden/empty row.
  // The desktop is asked first whether it refuses (flushAndCloseWindow), and
  // a refusal keeps the prompt up with its reason; a prompt cancelled while
  // the desktop answered closes nothing. Each path writes the tabs' unsaved
  // input where its host needs it written, so nothing is sent from here: a
  // phone app that asks the page before it closes drains the page itself.
  async function close(): Promise<void> {
    if (await answerCloseConfirm(true)) return;
    const prompt = closeConfirmState.resolve;
    const wanted = (): boolean => closeConfirmState.resolve === prompt;
    const refused = await flushAndCloseWindow({
      discard: () => discardWindowSession({ reap: true }),
      stillWanted: wanted,
    });
    if (!wanted()) return;
    if (refused) {
      closeConfirmState.refusal = refused;
      return;
    }
    resolveCloseConfirm("close");
  }

  // Cancel: the window is already prevent_closed and stays visible; just drop
  // the overlay. Escape maps here too.
  async function cancel(): Promise<void> {
    if (await answerCloseConfirm(false)) return;
    resolveCloseConfirm("cancel");
  }

  // Detach: ask the connection to detach through one of this window's pane
  // sessions. The server ends the connection, which closes its windows; this
  // prompt only goes, since the window's own close follows from the server.
  function detach(): void {
    const carrier = tmuxPaneTabs()[0];
    if (carrier?.terminalSessionId) {
      void api
        .tmuxRequest(carrier.terminalSessionId, { request: "detach" })
        .catch((error) => setTransientStatus(`tmux detach failed: ${errorText(error)}`));
    }
    resolveCloseConfirm("cancel");
  }

  function defaultButton(): HTMLButtonElement | null {
    return overlayEl?.querySelector<HTMLButtonElement>("button[data-default]") ?? null;
  }

  // Steal focus onto the default button when a prompt or a question
  // appears: the backdrop stops clicks but keystrokes still flow to
  // whatever was focused (a terminal / editor), so park focus on the safe
  // default and trap Tab over the visible buttons below. It takes the
  // keyboard once per showing, and again for each new question, where the
  // keyboard's owner lets it (not under the Computers launcher, a cover or
  // an owner painted above it); asking reads the owners' state, so this
  // runs again when one lets go, and a hand-back to it lands on the
  // default too. What had the keyboard gets it back when the prompt goes.
  const showing = $derived(question !== null ? `question-${question.serial}` : legacyOpen ? "prompt" : null);
  let tookKeyboard: string | null = null;
  let returnFocus: HTMLElement | null = null;
  $effect(() => {
    const shown = showing;
    if (shown === null) {
      tookKeyboard = null;
      return;
    }
    if (tookKeyboard === shown || !mayFocus(overlayEl)) return;
    tookKeyboard = shown;
    const active = document.activeElement as HTMLElement | null;
    if (returnFocus === null && canTakeFocus(active) && !overlayEl?.contains(active)) returnFocus = active;
    active?.blur();
    queueMicrotask(() => (defaultButton() ?? overlayEl)?.focus());
  });
  $effect(() => {
    if (!overlayEl) return;
    return registerKeyboardTaker(overlayEl, () => (defaultButton() ?? overlayEl)?.focus());
  });

  // Closing over a cover leaves the keyboard at large, the prompt's buttons
  // gone with it: the cover on top takes it, as its surface does. Closing
  // over the page gives it back to what held it before the prompt, unless
  // something else took it meanwhile.
  let wasOpen = false;
  $effect(() => {
    if (open) {
      wasOpen = true;
      return;
    }
    if (!wasOpen) return;
    wasOpen = false;
    const back = returnFocus;
    returnFocus = null;
    if (untrack(() => appInputBlocked())) {
      queueMicrotask(() => {
        if (!canTakeFocus(document.activeElement)) handKeyboardToTopCover();
      });
      return;
    }
    queueMicrotask(() => {
      if (back !== null && !canTakeFocus(document.activeElement) && canTakeFocus(back) && mayFocus(back)) back.focus();
    });
  });

  // Escape answers the default; Tab/Shift+Tab cycle the visible buttons and
  // never leak focus to the blocked UI behind the backdrop.
  function onKeydown(e: KeyboardEvent): void {
    if (e.key === "Escape") {
      // The answer closes the prompt before the key would bubble on, so the
      // key stops here: past the prompt, the window would read it as its own.
      e.preventDefault();
      e.stopPropagation();
      const shown = question;
      if (shown !== null) answer(shown, shown.buttons[0]!.id);
      else void cancel();
      return;
    }
    if (e.key !== "Tab") return;
    e.preventDefault();
    const order = [...(overlayEl?.querySelectorAll<HTMLButtonElement>(".actions button") ?? [])];
    if (order.length === 0) {
      overlayEl?.focus();
      return;
    }
    const active = document.activeElement as HTMLElement | null;
    const idx = order.findIndex((b) => b === active);
    const step = e.shiftKey ? -1 : 1;
    const next = order[(idx + step + order.length) % order.length] ?? order[0]!;
    next.focus();
  }

  // The notice of a close that went, or that nobody knows went: the page
  // stays inert, and each at-risk tab's text can still leave it.
  const notice = $derived(closeView.phase === "inert" || closeView.phase === "departed");
  let recoveryNote = $state<string | null>(null);
  $effect(() => {
    if (!notice) recoveryNote = null;
  });

  async function copyText(tab: { tabId: string; name: string }): Promise<void> {
    const failure = await copyRecoveryText(tab.tabId);
    recoveryNote = failure === null ? `Copied the text of ${tab.name}.` : `Could not copy ${tab.name}: ${failure}`;
  }

  async function download(tab: { tabId: string; name: string }): Promise<void> {
    const failure = await downloadRecoveryText(tab.tabId);
    recoveryNote = failure === null ? `Saved the text of ${tab.name}.` : `Could not save ${tab.name}: ${failure}`;
  }

  // Over a cover the window's key guard cancels Tab's own move, so a
  // recovery button walks the ring the notice shares with the cover: the
  // cover's buttons, then the notice's. Under a cover that paints over the
  // notice the ring is that cover's alone. With no cover up Tab is left to
  // the page's own order.
  function onRecoveryKeydown(e: KeyboardEvent): void {
    if (e.key !== "Tab" || !appInputBlocked()) return;
    e.preventDefault();
    stepTabRing(coverTabRing(topCoverRoot()), e.shiftKey);
  }

  // The notice going while a cover is up leaves the keyboard at large when
  // one of its buttons held it: the cover on top takes it, as it does when
  // the prompt closes over it.
  let noticeShown = false;
  $effect(() => {
    if (notice) {
      noticeShown = true;
      return;
    }
    if (!noticeShown) return;
    noticeShown = false;
    if (!untrack(() => appInputBlocked())) return;
    queueMicrotask(() => {
      if (!canTakeFocus(document.activeElement)) handKeyboardToTopCover();
    });
  });
</script>

{#if open}
  <div
    class="overlay"
    role="alertdialog"
    aria-modal="true"
    aria-label={question?.owner === "host" ? title(question) : "Close this window?"}
    data-keyboard-owner={ownerTag("modal")}
    tabindex="-1"
    bind:this={overlayEl}
    onkeydown={onKeydown}
  >
    <div class="card">
      <div class="title">{title(question)}</div>
      {#if question === null || question.owner === "local"}
        <div class="subline">
          {#if lastShown}
            This is chan's last shown window. Closing it quits chan and ends
            {question?.otherSessions ?? closeConfirmState.native?.other_sessions ?? 0} other live terminal sessions owned by this app.
          {:else if tmuxWindow}
            Hide keeps the tmux window running, Close kills it, Detach drops the whole tmux connection and leaves tmux running
          {:else}
            Hide it to keep its tabs and terminals warm, or close to discard
          {/if}
        </div>
      {/if}
      {#if question !== null && question.atRisk.length > 0}
        <div class="edits">
          <div class="edits-title">These tabs have unconfirmed edits:</div>
          <ul class="edit-tabs">
            {#each question.atRisk as tab (tab.tabId)}
              <li>{tab.name}</li>
            {/each}
          </ul>
        </div>
      {/if}
      {#if question?.sentence}
        <div class="sentence" role="alert">{question.sentence}</div>
      {/if}
      {#if question?.saveSentence}
        <div class="save-running">{question.saveSentence}</div>
      {/if}
      {#if refusal && question === null}
        <div class="refusal" role="alert">{refusal}</div>
      {/if}
      {#if question?.transferSentence}
        <div class="transfer">{question.transferSentence}</div>
      {/if}
      <div class="actions">
        {#if question !== null}
          {#each buttons as button (button.id)}
            <button
              class={buttonClass(button.id)}
              data-default={button.id === question.buttons[0]!.id ? "" : undefined}
              onclick={() => answer(question, button.id)}
            >
              {button.label}
            </button>
          {/each}
        {:else}
          {#if !twoChoice}
            <button class="hide" onclick={() => void hide()}> Hide </button>
          {/if}
          <button class="close" onclick={() => void close()}> {lastShown ? "Close and Quit" : "Close"} </button>
          {#if tmuxWindow && !twoChoice}
            <button class="detach" onclick={detach}> Detach </button>
          {/if}
          <button class="cancel" data-default onclick={() => void cancel()}> {terminalExit ? "Keep Window" : "Cancel"} </button>
        {/if}
      </div>
    </div>
  </div>
{/if}

{#if notice || closeView.status}
  <div class="close-notices" class:recovery={notice}>
    {#if notice}
      <section class="inert-notice" aria-label="Editing is off in this window" data-keyboard-owner={CLOSE_RECOVERY_TAG}>
        <div class="title">
          {closeView.phase === "inert" ? "The app did not say whether this window closed" : "This window is closing"}
        </div>
        <p class="subline">Editing stays off here, so this window writes nothing more.</p>
        {#if closeView.recovery.length > 0}
          <p class="subline">Copy or download the text of these tabs to keep it:</p>
          <ul class="recovery">
            {#each closeView.recovery as tab (tab.tabId)}
              <li>
                <span class="name">{tab.name}</span>
                <button class="recover" onclick={() => void copyText(tab)} onkeydown={onRecoveryKeydown}>Copy text</button>
                <button class="recover" onclick={() => void download(tab)} onkeydown={onRecoveryKeydown}>Download</button>
              </li>
            {/each}
          </ul>
        {/if}
        {#if recoveryNote}
          <div class="note" role="status">{recoveryNote}</div>
        {/if}
      </section>
    {/if}
    {#if closeView.status}
      <div class="close-status" role="status">
        <span class="status-text">{closeView.status}</span>
        <button class="status-dismiss" aria-label="dismiss close status" title="Dismiss" onclick={dismissCloseStatus}>
          <X size={14} />
        </button>
      </div>
    {/if}
  </div>
{/if}

<style>
  /* Model on DisconnectOverlay: full-viewport backdrop, centered card, but a
     DECISION (no spinner) stacked ABOVE the reconnect (30000) and session-ended
     (30001) overlays, below the 39000/40000 menu band. */
  .overlay {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.62);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 30002;
    backdrop-filter: blur(2px);
  }
  .card {
    background: var(--bg-elev);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 8px;
    box-shadow: 0 14px 44px rgba(0, 0, 0, 0.5);
    padding: 18px 22px;
    max-width: 420px;
    text-align: center;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .title {
    font-size: 16px;
    font-weight: 600;
  }
  .subline {
    font-size: 14px;
    color: var(--text-secondary);
    line-height: 1.4;
  }
  .refusal,
  .sentence,
  .save-running {
    font-size: 13px;
    color: var(--warn-text);
    line-height: 1.4;
  }
  .edits {
    text-align: left;
    font-size: 13px;
    line-height: 1.4;
  }
  .edit-tabs {
    margin: 4px 0 0;
    padding-left: 18px;
    max-height: 30vh;
    overflow-y: auto;
    overflow-wrap: anywhere;
  }
  .transfer {
    font-size: 13px;
    color: var(--text-secondary);
    line-height: 1.4;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    justify-content: center;
    margin-top: 4px;
  }
  .hide,
  .close,
  .detach,
  .cancel,
  .keep,
  .recover {
    background: transparent;
    color: var(--text-secondary);
    border: 1px solid var(--border);
    border-radius: 4px;
    padding: 6px 14px;
    font: inherit;
    cursor: pointer;
  }
  .hide:hover,
  .detach:hover,
  .cancel:hover,
  .keep:hover,
  .recover:hover {
    border-color: var(--link);
    color: var(--link);
  }
  /* Close discards the window's tabs + terminals: the destructive accent, and
     never the default focus / Enter target. */
  .close:hover {
    border-color: var(--danger);
    color: var(--danger);
  }
  /* The status line sits with the status bar's band: over the overlays and
     the dialogs, under the covers over the window. Neither it nor the
     notice is modal, so terminals and selection stay usable beside them. */
  .close-notices {
    position: fixed;
    left: 50%;
    bottom: 16px;
    margin-bottom: env(safe-area-inset-bottom, 0px);
    transform: translateX(-50%);
    z-index: 28000;
    display: flex;
    flex-direction: column;
    gap: 8px;
    width: min(480px, calc(100vw - 24px));
  }
  /* With the recovery notice the band rises to the prompt's layer, over
     the reconnect (30000) and session-ended (30001) covers and under the
     screen lock: its Copy text and Download must take a click and the
     keyboard while the connection is down. */
  .close-notices.recovery {
    z-index: 30002;
  }
  .inert-notice {
    background: var(--bg-elev);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 8px;
    box-shadow: 0 14px 44px rgba(0, 0, 0, 0.5);
    padding: 14px 18px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .inert-notice .subline {
    margin: 0;
  }
  .recovery {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-height: 30vh;
    overflow-y: auto;
  }
  .recovery li {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .recovery .name {
    flex: 1;
    min-width: 0;
    overflow-wrap: anywhere;
    font-size: 13px;
  }
  .recover {
    padding: 4px 10px;
  }
  .note {
    font-size: 13px;
    color: var(--text-secondary);
  }
  .close-status {
    display: flex;
    align-items: center;
    gap: 8px;
    align-self: center;
    padding: 6px 10px;
    background: color-mix(in srgb, var(--bg-elev) 88%, transparent);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 999px;
    font-size: 13px;
  }
  .status-dismiss {
    display: inline-flex;
    border: 0;
    background: transparent;
    padding: 0 2px;
    color: var(--muted);
    cursor: pointer;
  }
  .status-dismiss:hover {
    color: var(--text);
  }
  .status-dismiss:focus-visible,
  .recover:focus-visible {
    outline: 2px solid var(--link);
    outline-offset: 2px;
  }
</style>
