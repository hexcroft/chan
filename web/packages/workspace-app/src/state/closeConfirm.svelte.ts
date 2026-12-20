// Managed desktop closes prepare a native decision before any discard. The
// page supplies occupancy; native code supplies actual visibility, identity
// and process-owned sessions. On a desktop with the close preflight every
// close and hide of the window goes through the close controller
// (`closePreflight.svelte.ts`), which drains, asks and hands the finish to the
// desktop, and nothing here sends an edit or touches the server first. Older
// desktops keep the Hide / Close / Cancel flow below. A standalone terminal
// with the preflight leaves the entire close to its host.

import { untrack } from "svelte";

import {
  closeWindowRefusal,
  prepareNativeWindowClose,
  isManagedNativeCloseSurface,
  answerNativeWindowClose,
  type NativeCloseDecision,
  type MovedNativeTerminal,
  hideWindowFromCloseConfirm,
  isTauriDesktop,
  isTauriMobileShell,
  requestCloseWindow,
  requestMobileReturnToComputers,
  saveBytesToDownloads,
} from "../api/desktop";
import { downloadBytes } from "../api/download";
import { errorText } from "../api/errors";
import { hostRunsTransfer, hostSavesPageBytes } from "../api/nativeVocabulary";
import {
  answerWindowQuestion,
  beginWindowClose,
  closeView,
  refuseUnconfirmed,
  requestHostWindowClose,
  type WindowCloseRequest,
  type WindowCloseStart,
} from "./closePreflight.svelte";
import type { CloseQuestion } from "./closePreflightQuestion";
import { closeHostMode, mayMutateServerBeforeHost, retryRegistration } from "./closePreflightRegistration";
import { basename } from "./format";
import {
  copyTextToClipboard,
  discardWindowSessionLocal,
  retainNativeTerminalExit,
  recoverFailedWindowClose,
  setTransientStatus,
  ui,
} from "./store.svelte";
import { connectionHealth } from "./connectionHealth.svelte";
import {
  allPaneTabs,
  consumeLastMovedOutSession,
  flushEditsBeforeLeave,
  hasAnyTab,
  layout,
  openFileTabs,
  peekLastMovedOutSession,
  terminalCloseIdentity,
  tmuxPaneTabs,
} from "./tabs.svelte";

export type CloseConfirmChoice = "hide" | "close" | "cancel";

class CloseConfirmState {
  /// The older desktop's prompt (or the page's own, off a managed window) is
  /// on screen.
  prompt = $state(false);
  native = $state<NativeCloseDecision | null>(null);
  /// Exit and empty-close requests only offer Keep/Cancel or Close. Title-bar
  /// requests keep Hide and tmux Detach even when the window is empty.
  twoChoice = $state(false);
  moved = $state<MovedNativeTerminal | null>(null);
  resolve = $state<((choice: CloseConfirmChoice) => void) | null>(null);
  /// Why the desktop refused the choice just made, shown on the prompt
  /// until it closes; `null` while nothing was refused.
  refusal = $state<string | null>(null);
  /// The connection and cover seen when this decision was requested.
  outageEpochAtOpen = $state(0);
  coveredAtOpen = $state(false);

  /// A close prompt is on screen: the older prompt, or a question of the
  /// close controller. The page's modal dialogs read this, so either holds
  /// the keyboard and the window's commands as a dialog does.
  get open(): boolean {
    return this.prompt || shownCloseQuestion() !== null;
  }

  set open(value: boolean) {
    this.prompt = value;
  }
}

export const closeConfirmState = new CloseConfirmState();

/// Open the close-confirm overlay and resolve when the user picks Hide / Close /
/// Cancel. A pending prompt from an earlier red-dot resolves as "cancel" first
/// so it never leaks its resolver (the window is still open, so cancel is the
/// truthful outcome for the superseded ask).
function openConfirm(native: NativeCloseDecision | null, moved: MovedNativeTerminal | null, twoChoice = false): Promise<CloseConfirmChoice> {
  return new Promise((resolve) => {
    closeConfirmState.resolve?.("cancel");
    closeConfirmState.resolve = resolve;
    closeConfirmState.native = native;
    closeConfirmState.twoChoice = twoChoice;
    closeConfirmState.moved = moved;
    closeConfirmState.refusal = null;
    closeConfirmState.outageEpochAtOpen = connectionHealth.outageEpoch;
    closeConfirmState.coveredAtOpen = ui.disconnectBlocking;
    closeConfirmState.prompt = true;
  });
}

/// Focus and titles do not change the answer's occupancy. A replacement tab,
/// shell generation, pane, outage or cover does, on both Keep and Close.
export function nativeCloseOccupancy(): string {
  return JSON.stringify({
    root: layout.rootId,
    panes: Object.values(layout.nodes).map((node) => node.kind === "leaf"
      ? [node.id, allPaneTabs(node).map((tab) => tab.kind === "terminal"
        ? [tab.id, tab.kind, ...terminalCloseIdentity(tab)]
        : [tab.id, tab.kind])]
      : [node.id, node.kind]),
    outage: connectionHealth.outageEpoch,
    covered: ui.disconnectBlocking,
  });
}

function movedTerminalForClose(moved: MovedNativeTerminal | null): MovedNativeTerminal | null {
  // An unnamed move protects an emptied source, never other tabs' live PTYs.
  return moved && (moved.session !== null || !hasAnyTab()) ? moved : null;
}

// ---------------------------------------------------------------------------
// The close controller's side.

/// Hand the window's close to the close controller. A `red-dot` close (the
/// title bar, the last pane) always asks; an `explicit` one (an emptied
/// window, the close command) or a `terminal-exit` asks only on the last
/// shown window or with edits at risk, and offers only Close or Cancel once
/// the window is empty. `legacy` and `unmanaged` leave the close to the
/// caller's own flow.
export function startWindowClose(
  source: WindowCloseRequest["source"],
  options: { moved?: MovedNativeTerminal | null } = {},
): WindowCloseStart {
  return beginWindowClose({
    source,
    twoChoice: source === "terminal-exit" || (source === "explicit" && !hasAnyTab()),
    moved: movedTerminalForClose(options.moved ?? peekLastMovedOutSession()),
    tmuxSessionId: tmuxPaneTabs()[0]?.terminalSessionId ?? null,
  });
}

/// A hide asked for without the prompt (the hide chord, the Hide command):
/// the question the window's close shows for it is answered Hide when
/// nothing is at risk and Hide is offered. With edits at risk the question
/// stays up, so the person sees which tabs and what a Hide keeps.
let hideGesture = $state(false);
/// The watch that answers it, started at the first such hide and kept for
/// the page's life.
let hideGestureWatch: (() => void) | null = null;

/// The window's own question with nothing at risk, which a title-bar
/// close always asks with Hide among its buttons.
function takesHideGesture(question: CloseQuestion): boolean {
  return question.owner === "local" && question.atRisk.length === 0;
}

/// The controller's question as the page shows it: none while the hide a
/// gesture asked for is about to answer it.
export function shownCloseQuestion(): CloseQuestion | null {
  const question = closeView.question;
  if (question !== null && hideGesture && takesHideGesture(question)) return null;
  return question;
}

function armHideGesture(): void {
  hideGesture = true;
  // Answered as the question appears, before it paints, so the prompt never
  // flashes or takes the keyboard for a hide the person already asked for.
  hideGestureWatch ??= $effect.root(() => {
    $effect(() => {
      if (!hideGesture) return;
      const question = closeView.question;
      if (question === null) {
        if (closeView.phase === "idle") hideGesture = false;
        return;
      }
      hideGesture = false;
      if (takesHideGesture(question)) untrack(() => answerWindowQuestion("hide"));
    });
  });
}

// ---------------------------------------------------------------------------
// The window's close and hide.

/// The title bar's close. On a desktop with the close preflight it is the
/// controller's: its question, or its refusal while the desktop has not
/// confirmed the page, and the answer is `null`. Otherwise it opens the
/// prompt and resolves with the choice.
export async function uiCloseConfirm(): Promise<CloseConfirmChoice | null> {
  if (!isManagedNativeCloseSurface()) {
    if (isTauriMobileShell() || mayMutateServerBeforeHost()) return openConfirm(null, null);
    await requestHostWindowClose();
    return null;
  }
  if (startWindowClose("red-dot") !== "legacy") return null;
  try {
    const native = await prepareNativeWindowClose(nativeCloseOccupancy());
    const moved = movedTerminalForClose(peekLastMovedOutSession());
    return await openConfirm(native, native ? moved : null);
  } catch (error) {
    setTransientStatus(`close unavailable: ${String(error)}`);
    return "cancel";
  }
}

/// Handle an explicit/empty close or the owning host's terminal exit. True
/// means the native protocol handled the request, including a safe refusal,
/// and on a desktop with the close preflight that the controller took it.
/// An older host returns false and keeps its existing close flow.
export async function requestNativeWindowClose(options: {
  terminalExit?: boolean;
  moved?: MovedNativeTerminal | null;
} = {}): Promise<boolean> {
  if (!isManagedNativeCloseSurface()) {
    // The boot probe asks about a pending terminal exit. Only a managed
    // desktop can answer it, and a probe must never start a close.
    if (options.terminalExit || mayMutateServerBeforeHost()) return false;
    await requestHostWindowClose();
    return true;
  }
  const start = startWindowClose(options.terminalExit ? "terminal-exit" : "explicit", { moved: options.moved });
  if (start !== "legacy") return true;
  return olderDesktopClose(options);
}

/// The close of a window on a desktop older than the close preflight.
async function olderDesktopClose(options: {
  terminalExit?: boolean;
  moved?: MovedNativeTerminal | null;
}): Promise<boolean> {
  if (closeConfirmState.prompt && closeConfirmState.native) return true;
  try {
    const native = await prepareNativeWindowClose(nativeCloseOccupancy(), options.terminalExit);
    if (!native) return false;
    const moved = movedTerminalForClose(options.moved ?? peekLastMovedOutSession());
    if (options.terminalExit) retainNativeTerminalExit();
    const hasOtherContent = Object.values(layout.nodes).some((node) =>
      node.kind === "leaf" && allPaneTabs(node).some((tab) => tab.kind !== "terminal"));
    if (options.terminalExit && hasOtherContent) {
      await answerNativeWindowClose(native.id, nativeCloseOccupancy(), false);
    } else if (native.last_shown) {
      await openConfirm(native, moved, !!options.terminalExit || !hasAnyTab());
    } else {
      flushEditsBeforeLeave();
      const answer = await answerNativeWindowClose(native.id, nativeCloseOccupancy(), true, moved);
      if (answer === "closed") {
        consumeLastMovedOutSession();
        discardWindowSessionLocal();
      }
      else if (answer === "stale") setTransientStatus("Window changed; close it again to confirm.");
    }
    return true;
  } catch (error) {
    recoverFailedWindowClose(String(error));
    return true;
  }
}

/// The modal consumes its prepared decision once. A stale answer closes the
/// question without discarding; another gesture or exit feed asks afresh.
/// The controller's question takes Close or Cancel as its own answers, and
/// a Close it does not offer (edits at risk) is no answer.
export async function answerCloseConfirm(close: boolean): Promise<boolean> {
  const question = closeView.question;
  if (question?.owner === "local") {
    if (!close) answerWindowQuestion(question.buttons[0]!.id);
    else if (question.buttons.some((b) => b.id === "close")) answerWindowQuestion("close");
    return true;
  }
  const native = closeConfirmState.native;
  if (!native) return false;
  const prompt = closeConfirmState.resolve;
  if (close) flushEditsBeforeLeave();
  try {
    const answer = await answerNativeWindowClose(native.id, nativeCloseOccupancy(), close, closeConfirmState.moved);
    if (answer === "closed") {
      consumeLastMovedOutSession();
      discardWindowSessionLocal();
    }
    if (closeConfirmState.resolve !== prompt) return true;
    resolveCloseConfirm(answer === "closed" ? "close" : "cancel");
    if (answer === "stale") setTransientStatus("Window changed; close it again to confirm.");
  } catch (error) {
    if (closeConfirmState.resolve === prompt) resolveCloseConfirm("cancel");
    recoverFailedWindowClose(String(error));
  }
  return true;
}

/// Close the overlay and resolve the pending prompt with the chosen action.
/// Idempotent: a second call with no pending resolver is a no-op.
export function resolveCloseConfirm(choice: CloseConfirmChoice): void {
  const r = closeConfirmState.resolve;
  closeConfirmState.resolve = null;
  closeConfirmState.prompt = false;
  closeConfirmState.native = null;
  closeConfirmState.twoChoice = false;
  closeConfirmState.moved = null;
  closeConfirmState.refusal = null;
  r?.(choice);
}

/// Cancel any pending close prompt at an outage edge or when its cover appears.
/// Idempotent when both conditions arrive together.
export function cancelCloseConfirmForConnectionChange(): void {
  resolveCloseConfirm("cancel");
}

/// Hide this window. On a desktop with the close preflight the controller
/// prepares the hide and the hide goes ahead unasked when nothing is at
/// risk; with edits at risk the window's question asks first. A phone with
/// the preflight leaves for Computers through its own question and reports
/// a stay. On an older host, write every tab's unsaved input, then ask the
/// desktop to bury this window. The prompt's Hide, the hide chord, the host's
/// hide command and the command deck's row all hide through here. The bury
/// closes a workspace window's webview, and the page cannot count on an
/// unload event then; a control terminal's window is hidden in place, where
/// the write costs nothing. Off the desktop only the write happens. Resolves
/// with why the desktop kept the window shown, which also goes to the status
/// bar so a hide from the chord or the command deck reads it, or with `null`
/// (always `null` from the controller, whose status line says why).
export async function flushAndHideWindow(): Promise<string | null> {
  if (isManagedNativeCloseSurface()) {
    const start = startWindowClose("red-dot");
    if (start === "started") armHideGesture();
    if (start !== "legacy") return null;
  }
  if (!mayMutateServerBeforeHost()) {
    if (closeHostMode() !== "preflight") return refuseUnconfirmed();
    if (!isTauriMobileShell()) {
      closeView.status = "This window cannot be hidden.";
      return closeView.status;
    }
    retryRegistration();
    const result = await requestMobileReturnToComputers();
    if (result?.outcome === "navigated") return null;
    const reason = result === null ? "unreadable answer" : result.reason || "The app kept this window open";
    if (reason !== "user_cancelled") closeView.status = `hide kept: ${reason}`;
    return reason;
  }
  flushEditsBeforeLeave();
  const refusal = await hideWindowFromCloseConfirm();
  if (refusal) setTransientStatus(refusal);
  return refusal;
}

/// Close this window. On a desktop with the close preflight the controller
/// drains, asks and has the desktop close it, and the caller's discard never
/// runs: the desktop removes the window's record itself. A phone or a
/// standalone terminal with the preflight is asked to close: it asks the page
/// about its edits and handles any cleanup itself, so no edit is
/// sent, no refusal asked for and nothing discarded ahead of it, and a
/// window it keeps is left as it was. A discard before the app asked would
/// end the window's terminals even when the person then keeps the window.
/// While a phone app has not confirmed the page the close is refused with
/// the controller's status line. Older hosts save unsaved input and ask
/// native admission before discarding, or keep the existing refusal check
/// and caller-owned discard. A cancelled or superseded legacy prompt leaves
/// the window alone; native answers recheck the page's occupancy and the
/// host's current consequence themselves.
export async function flushAndCloseWindow(options?: {
  /// The caller's discard of the window's session (`discardWindowSession`
  /// with its options), run only once the desktop has not refused.
  discard: () => void;
  stillWanted?: () => boolean;
}): Promise<string | null> {
  if (isManagedNativeCloseSurface() && startWindowClose("explicit") !== "legacy") return null;
  if (!mayMutateServerBeforeHost()) {
    await requestHostWindowClose();
    return null;
  }
  flushEditsBeforeLeave();
  if (isManagedNativeCloseSurface() && await olderDesktopClose({})) return null;
  if (options) {
    const refusal = await closeWindowRefusal();
    if (options.stillWanted && !options.stillWanted()) return null;
    if (refusal) {
      setTransientStatus(refusal);
      return refusal;
    }
    options.discard();
  }
  if (isTauriDesktop()) {
    const result = await requestCloseWindow();
    if (!result.ok) recoverFailedWindowClose(result.reason);
  }
  return null;
}

// ---------------------------------------------------------------------------
// An inert page's recovery.

/// The text the tab `tabId` holds now and the file name a download takes;
/// null once the tab is gone.
function recoveryText(tabId: string): { text: string; filename: string } | null {
  const tab = openFileTabs().find((t) => t.id === tabId);
  return tab ? { text: tab.content, filename: basename(tab.path) } : null;
}

/// Copy the text the tab `tabId` holds now to the clipboard, which resumes
/// no write in this window. Resolves with why it failed, or `null`.
export async function copyRecoveryText(tabId: string): Promise<string | null> {
  const found = recoveryText(tabId);
  if (found === null) return "the tab is gone";
  let failure: string | null = null;
  await copyTextToClipboard(found.text, { onError: (message) => (failure = message) });
  return failure;
}

/// Save the text the tab `tabId` holds now as a file: the desktop's
/// Downloads, or a browser download. Resolves with why it failed, or `null`.
export async function downloadRecoveryText(tabId: string): Promise<string | null> {
  const found = recoveryText(tabId);
  if (found === null) return "the tab is gone";
  const bytes = new TextEncoder().encode(found.text);
  try {
    if (hostRunsTransfer("begin_generated_download")) await saveBytesToDownloads(bytes, found.filename);
    else if (hostSavesPageBytes()) downloadBytes(bytes, found.filename, "text/plain");
    else return "not available in the Android app yet";
  } catch (err) {
    return errorText(err);
  }
  return null;
}
