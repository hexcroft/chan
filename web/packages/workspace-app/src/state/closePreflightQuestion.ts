// What a close's question shows: its sentences, the tabs it names and its
// buttons, in order, the first being the default and the one Escape answers.
// These are pure readings of a close reading and the desktop's decision; the
// close controller (`closePreflight.svelte.ts`) decides when a question is
// shown and what an answer does.

import { closeDecisionJoined, type ClosePreflightAction, type ClosePreflightTransfer, type NativeCloseDecision } from "../api/desktop";
import type { CloseReading } from "./closeState.svelte";
import { COPY_FAILURE_SENTENCES } from "./recoveryCopies.svelte";

export const STALE_WINDOW_SENTENCE = "Window changed; close it again to confirm.";
export const RESTORED_SENTENCE = "Close did not complete; editing has been restored.";
export const UNCONFIRMED_SENTENCE =
  "the app has not confirmed this window yet, so it was not closed; try again in a moment";
export const NO_DECISION_SENTENCE = "close unavailable: the app did not prepare this window's close";
export const POLICY_SENTENCE = "Keeping edits on this device is not available on this platform yet.";
export const UNJOINED_SENTENCE = "Its recovery copy stays on this device until you discard it.";
export const TRANSFER_SENTENCE = "A transfer is still running in this window.";
export const SAVE_RUNNING_SENTENCE = "A save is still running and may still complete.";

export type CloseButtonId =
  | "keep-editing"
  | "keep"
  | "hide"
  | "discard"
  | "close"
  | "detach"
  | "cancel"
  | "keep-open"
  | "cancel-transfer-close";

export interface CloseButton {
  readonly id: CloseButtonId;
  readonly label: string;
}

/// A question the page shows. The first button is the default, and the one
/// Escape answers.
export interface CloseQuestion {
  /// Moves with each new question, so a reading that changed is never
  /// answered with an older question's buttons.
  readonly serial: number;
  readonly owner: "local" | "host";
  /// The host's action, or `close` for the window's own close.
  readonly action: ClosePreflightAction;
  readonly transfer: ClosePreflightTransfer;
  /// The last shown window: its close quits.
  readonly lastShown: boolean;
  /// The other live terminal sessions the desktop counted that a quit ends;
  /// 0 for the host's question, which carries no decision.
  readonly otherSessions: number;
  /// An exit or an empty window's close, which offers only Close or Cancel.
  readonly twoChoice: boolean;
  /// The tabs whose edits are at risk, in layout order.
  readonly atRisk: ReadonlyArray<{ readonly tabId: string; readonly name: string }>;
  /// Why Keep is not offered, why the question came back, or what a desktop
  /// without the native join keeps.
  readonly sentence: string | null;
  /// Said above the edit buttons while a transfer runs.
  readonly transferSentence: string | null;
  /// Said while a classic save of a tab at risk still runs past the drain:
  /// the tab is named, and its save may still land.
  readonly saveSentence: string | null;
  readonly buttons: readonly CloseButton[];
}

/// The at-risk tabs of `reading`, in layout order, with their names.
export function atRiskTabs(reading: CloseReading): Array<{ tabId: string; name: string }> {
  return reading.tabs
    .filter((t) => t.needsCopy)
    .map((t, i) => ({ tabId: t.tabId, name: reading.tabNames[i] ?? t.tabId }));
}

/// The sentence of the first copy that is not stored.
export function failureSentence(reading: CloseReading): string {
  return COPY_FAILURE_SENTENCES[reading.proofFailures[0]?.failure ?? "error"];
}

/// Why Keep is withheld from a question with edits at risk: the copy that
/// failed, or the platform's policy alone; null when Keep is offered or
/// nothing is at risk.
export function keepSentence(reading: CloseReading): string | null {
  if (reading.unconfirmedCount === 0 || reading.allCopiesStored) return null;
  return reading.proof ? POLICY_SENTENCE : failureSentence(reading);
}

/// Whether a host's interactive request is about a transfer as well: a local
/// one on a hide or a close, a remote one on a close.
export function hostAsksAboutTransfer(action: ClosePreflightAction, transfer: ClosePreflightTransfer): boolean {
  return (transfer === "local" && (action === "hide" || action === "close")) || (transfer === "remote" && action === "close");
}

/// A host question's buttons: Keep open or Cancel transfer & close for a
/// transfer with nothing at risk; otherwise the edit buttons, Keep only when
/// every copy is kept on this device and the platform allows it.
export function hostQuestionButtons(transfer: boolean, reading: CloseReading): CloseButton[] {
  if (transfer && reading.unconfirmedCount === 0) {
    return [
      { id: "keep-open", label: "Keep open" },
      { id: "cancel-transfer-close", label: "Cancel transfer & close" },
    ];
  }
  const buttons: CloseButton[] = [{ id: "keep-editing", label: "Keep editing" }];
  if (reading.allCopiesStored) buttons.push({ id: "keep", label: "Keep on this device and close" });
  buttons.push({ id: "discard", label: "Close without these edits" });
  return buttons;
}

export interface WindowQuestionInput {
  decision: NativeCloseDecision;
  reading: CloseReading;
  twoChoice: boolean;
  terminalExit: boolean;
  /// The window shows a tmux window, which offers Detach.
  tmux: boolean;
}

/// The window's own question. With nothing at risk it is the plain
/// overlay: Cancel (or Keep Window on an exit), Hide, Close, Detach. With
/// edits at risk: Keep editing; Keep on this device and close when every
/// copy is kept and the platform allows it; Hide when it leaves the page
/// alive, hands the window to a tmux detach, or buries a page whose copies
/// are all kept; then Close without these edits. A control terminal's Close,
/// Detach, and a Hide that detaches are plain actions with no Keep or
/// Discard of their own: the host's question asks about the edits.
export function windowQuestionButtons(input: WindowQuestionInput): CloseButton[] {
  const { decision, reading, twoChoice, terminalExit, tmux } = input;
  const joined = closeDecisionJoined(decision);
  const consequence = joined ? decision.hide_consequence : null;
  const redirects = joined && decision.close_redirects_to_host;
  const closeLabel = decision.last_shown ? "Close and Quit" : "Close";
  const buttons: CloseButton[] = [];
  if (reading.unconfirmedCount === 0) {
    buttons.push({ id: "cancel", label: terminalExit ? "Keep Window" : "Cancel" });
    if (!twoChoice) buttons.push({ id: "hide", label: "Hide" });
    buttons.push({ id: "close", label: closeLabel });
    if (!twoChoice && tmux) buttons.push({ id: "detach", label: "Detach" });
    return buttons;
  }
  buttons.push({ id: "keep-editing", label: "Keep editing" });
  if (!redirects && reading.allCopiesStored) buttons.push({ id: "keep", label: "Keep on this device and close" });
  const liveHide = consequence === "kept_open" || consequence === "hidden_live";
  const burial = consequence === "departing" && reading.allCopiesStored;
  if (!twoChoice && (liveHide || burial || consequence === "detach_tmux" || !joined)) {
    buttons.push({ id: "hide", label: "Hide" });
  }
  if (redirects) buttons.push({ id: "close", label: closeLabel });
  else {
    buttons.push({
      id: "discard",
      label: decision.last_shown ? "Close without these edits and Quit" : "Close without these edits",
    });
  }
  if (!twoChoice && tmux) buttons.push({ id: "detach", label: "Detach" });
  return buttons;
}

/// The window question's sentence when no other reason is given: what a
/// desktop without the native join keeps, or why Keep is withheld.
export function windowQuestionSentence(decision: NativeCloseDecision, reading: CloseReading): string | null {
  if (reading.unconfirmedCount === 0) return null;
  if (!closeDecisionJoined(decision)) return UNJOINED_SENTENCE;
  if (decision.close_redirects_to_host) return null;
  return keepSentence(reading);
}
