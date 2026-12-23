// The page's close controller. Every close of this page runs here as one
// operation: a close the person starts on the page (the window's close or
// hide, a tab's or a pane's) or one the host asks the page about (a hide, a
// close, a quit, a reload, a switch, a disconnect). One slot is held while an
// operation drains, asks and captures, so two closes never decide the same
// edits at once. Every step that runs after an await names its operation and
// does nothing once that operation is no longer the current one.
//
// The order of a close:
// - drain: the tabs in scope take no classic write until the close ends
//   (a close of tabs or panes holds them in `tabs.svelte.ts`), the editors'
//   input is read and stored as recovery copies, each tab's pending edits
//   are sent, the sync sessions and any classic save already running are
//   waited on within a budget, and the page is read again (`readClose`);
// - consent: what a question showed, or a decision taken without one, is
//   recorded once and never replaced, so a new reading starts a new question;
// - capture check: in one JavaScript turn, just before the first step that
//   cannot be undone, the input is read again, the close barrier is raised,
//   the live page is compared with the consent and the copies are proved;
// - the host finishes the close through its finalize steps, and nothing
//   restores a page that gave its final proof except what can only come from
//   a host that did not commit.
//
// The page's own reading lives in `closeState`, the copies and their discard
// fence in `recoveryCopies`, the barrier in `closeBarrier`, the wire in
// `api/desktop`. This module holds the protocol between them.

import { flushSync, untrack } from "svelte";

import {
  CLOSE_PREFLIGHT_EVENT,
  CLOSE_PREFLIGHT_FINALIZE_EVENT,
  ackClosePreflight,
  answerNativeWindowClose,
  closeDecisionJoined,
  hideWindowFromCloseConfirm,
  isManagedNativeCloseSurface,
  parseClosePreflightFinalize,
  parseClosePreflightRequest,
  prepareNativeWindowClose,
  replyClosePreflightFinalized,
  reportClosePreflight,
  requestCloseWindow,
  requestTmuxDetach,
  returnMobileToComputersIfSupported,
  setClosePreflightStanding,
  type ClosePreflightAction,
  type ClosePreflightDecision,
  type ClosePreflightFinalize,
  type ClosePreflightFinalizedInput,
  type ClosePreflightIntent,
  type ClosePreflightMode,
  type ClosePreflightReportInput,
  type ClosePreflightRequest,
  type ForcedComputersReturn,
  type MovedNativeTerminal,
  type NativeCloseAnswer,
  type NativeCloseDecision,
  type NativeHideResult,
  type VerifiedTargetInput,
} from "../api/desktop";
import { errorText } from "../api/errors";
import { consumedReplacementGeneration } from "../api/mobileRecovery";
import { isLifetimeFrozen, closeBarrierOp, lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { nativeCloseOccupancy } from "./closeConfirm.svelte";
import { readClose, type CloseReading, type CloseScope } from "./closeState.svelte";
import { connectionHealth } from "./connectionHealth.svelte";
// Loaded with the close controller, which the store loads at startup, so the pumps' live session kind is registered before any tab loads.
import "./docSyncReplica.svelte";
import { newUuid } from "./ids";
import {
  clearDiscardFences,
  commitDiscard,
  COPY_FAILURE_SENTENCES,
  copyStatus,
  documentEditRevision,
  inputUncaptured,
  noteInputHold,
  prepareDiscard,
  registerCloseBarrier,
  releaseReloadReservations,
  storeAllCopiesNow,
  storeCopyNow,
  type CopyFailure,
  type DiscardCommit,
  type VerifiedTarget,
} from "./recoveryCopies.svelte";
import type { ReplicaPump } from "./replica/pump";
import { sceneSessionForClose } from "./sceneSync.svelte";
import { pumpFor } from "./tabDocs.svelte";
import { discardWindowSessionLocal, retainNativeTerminalExit } from "./store.svelte";
import {
  allPaneTabs,
  consumeLastMovedOutSession,
  drainWaitsOnSaves,
  editFlushTabIds,
  flushEditsBeforeLeave,
  flushEditsToRecovery,
  holdPageClassicWrites,
  holdTabEdits,
  layout,
  openFileTabs,
  releaseClassicWrites,
  resetPageHoldsForTests,
  runningClassicSave,
  saveMayComplete,
  sendTabEdits,
  tabInputAtRisk,
  type FileTab,
} from "./tabs.svelte";
import {
  atRiskTabs,
  failureSentence,
  hostAsksAboutTransfer,
  hostQuestionButtons,
  keepSentence,
  NO_DECISION_SENTENCE,
  RESTORED_SENTENCE,
  SAVE_RUNNING_SENTENCE,
  STALE_WINDOW_SENTENCE,
  TRANSFER_SENTENCE,
  UNCONFIRMED_SENTENCE,
  windowQuestionButtons,
  windowQuestionSentence,
  type CloseButtonId,
  type CloseQuestion,
} from "./closePreflightQuestion";
import { closeHostMode, resetRegistrationForTests, retryRegistration, startRegistration } from "./closePreflightRegistration";
import { runReloadDepartureSteps } from "./windowReload";

// ---------------------------------------------------------------------------
// Budgets.

/// A close the person starts on the page waits this long, from the gesture,
/// for its edits to settle before it asks.
export const LOCAL_DRAIN_MS = 2_000;
/// A window's close that has handed its finish to the desktop and heard no
/// freeze naming it in this long is over: the desktop's own admission lease
/// (5000 ms) ran out first, so it can no longer commit.
export const NO_PROOF_MS = 6_000;
/// How long after its final proof a window's close waits for the desktop's
/// answer before the page offers its recovery buffers: the desktop commits
/// within this window of the first freeze that disarmed a page, or not at
/// all.
export const COMMIT_WINDOW_MS = 15_000;
/// How long a report that holds the page's classic writes waits for a freeze
/// naming it. The host sends a page nothing when it drops a report it never
/// froze (a quit the person cancelled in the host's own dialog), so the page
/// ends the wait itself, after as long as a frozen page waits on a host gone
/// silent.
export const REPORT_LIFE_MS = 180_000;

// ---------------------------------------------------------------------------
// What the page shows.

export interface CloseView {
  /// `busy` while a close drains or waits on the host; `handoff` while the
  /// window's close is handed to the host's own question; `departed` once the
  /// page is going; `inert` once nobody knows whether it went.
  phase: "idle" | "busy" | "asking" | "handoff" | "departed" | "inert";
  question: CloseQuestion | null;
  /// The tabs an inert page offers to copy or download, which resumes no
  /// write of this window.
  recovery: ReadonlyArray<{ readonly tabId: string; readonly name: string }>;
  /// A line for the status bar; null once dismissed.
  status: string | null;
}

export const closeView: CloseView = $state({ phase: "idle", question: null, recovery: [], status: null });

/// Clear the status line.
export function dismissCloseStatus(): void {
  closeView.status = null;
}

// ---------------------------------------------------------------------------
// Operations and consent.

/// What an operation acts on: every open file tab of the page, or the named
/// tab lifetimes and panes of a tab's or a pane's close.
export type CloseOpScope =
  | { kind: "page" }
  | { kind: "lifetimes"; lifetimes: readonly string[]; panes: readonly string[] };

const PAGE: CloseOpScope = { kind: "page" };

type Phase =
  | "draining"
  | "asking"
  | "admitting"
  | "reported"
  | "frozen"
  | "departing"
  | "restored"
  | "departed"
  | "inert";

/// What a question showed, or what a decision without one was taken on.
/// Recorded once and never changed.
export interface Consent {
  readonly documentId: string;
  /// The full `nativeCloseOccupancy()` string at the time.
  readonly occupancy: string;
  /// Every file tab lifetime in scope, sorted.
  readonly lifetimes: readonly string[];
  readonly localRevisions: ReadonlyArray<readonly [string, number]>;
  readonly atRisk: readonly string[];
  readonly documentEditRevision: number;
  /// The desktop's prepared decision for a window's close.
  readonly decision: NativeCloseDecision | null;
  readonly reading: CloseReading;
  /// The transport replacement every consumer had taken.
  readonly replacementGeneration: number;
}

interface OpBase {
  readonly id: string;
  readonly scope: CloseOpScope;
  phase: Phase;
  /// Ends the drain's waits.
  drain: AbortController | null;
  consent: Consent | null;
  /// The serial of the question this operation shows, if any.
  question: number | null;
}

interface HostOp extends OpBase {
  readonly owner: "host";
  readonly request: ClosePreflightRequest;
  /// True once the ACK's invoke resolved, false when it erred.
  readonly ack: Promise<boolean>;
  /// A newer request took over: an asking already sent ends with `cancel`
  /// once the host accepted it.
  superseded: boolean;
  /// The decision the matched report carried, once a freeze matched it.
  decision: ClosePreflightDecision | null;
}

/// The window's close or hide as the person started it.
export interface WindowCloseRequest {
  /// The title bar's close (the last pane's too), an explicit close (the
  /// last tab, the close command), or the owning host's terminal exit.
  source: "red-dot" | "explicit" | "terminal-exit";
  /// Offer only Close or Cancel.
  twoChoice?: boolean;
  moved?: MovedNativeTerminal | null;
  /// The tmux session a Detach would hand to the desktop, when the window
  /// shows a tmux window.
  tmuxSessionId?: string | null;
}

interface LocalOp extends OpBase {
  readonly owner: "local";
  readonly gestureAt: number;
  readonly window: WindowCloseRequest | null;
  /// The gate receipt while this close is in the desktop's hands: the
  /// decision id a freeze names, and when the wait for that freeze ends
  /// (epoch ms). Null once retired.
  gate: { readonly decisionId: string; readonly until: number } | null;
  /// The operation the desktop's freeze bound this close to.
  bound: string | null;
  finalProof: boolean;
  timers: Array<ReturnType<typeof setTimeout>>;
}

type Op = HostOp | LocalOp;

/// A report the host may name in a freeze. One that named tabs at risk
/// keeps, until a freeze matches it or it is retired, the hold on the page's
/// classic writes that its operation took at its drain, so no write lands
/// between what the report said and the freeze that acts on it. One that
/// named nothing at risk keeps no hold: no freeze naming it can discard
/// anything (a tab at risk by then is new to the host, which is told so and
/// asks again), so a write meanwhile saves nothing a person gave up.
interface Receipt {
  readonly requestId: string;
  readonly action: ClosePreflightAction;
  readonly mode: ClosePreflightMode;
  readonly consent: Consent;
  readonly decision: ClosePreflightDecision | null;
  /// The operation whose hold on the classic writes the receipt keeps, or
  /// null when it keeps none.
  readonly holder: string | null;
  /// When a receipt that keeps a hold is retired if no freeze matched it
  /// (epoch ms); one that keeps none waits without an end.
  readonly until: number;
  timer: ReturnType<typeof setTimeout> | null;
}

/// The page frozen for one host operation, from the freeze that matched a
/// report or a window's gate until the host commits or the page restores.
interface Frozen {
  readonly op: Op;
  readonly operationId: string;
  readonly intent: ClosePreflightIntent;
  readonly targets: readonly VerifiedTarget[];
  /// The action of the report the freeze matched; null for a window's gate.
  readonly action: ClosePreflightAction | null;
  /// The short lease's end (epoch ms) while it is armed.
  leaseUntil: number | null;
  leaseTimer: ReturnType<typeof setTimeout> | null;
  backstopTimer: ReturnType<typeof setTimeout> | null;
  finalProof: boolean;
  /// The targets a committed discard removed.
  discarded: readonly VerifiedTarget[] | null;
}

/// A window close handed to the host's own question, suspended outside the
/// slot until the host answers.
interface Handoff {
  readonly consent: Consent;
  readonly request: WindowCloseRequest;
  /// A host operation froze the page since the gesture.
  frozenSince: boolean;
  /// The host's answer came; the page waits for the frozen operation's end.
  waiting: boolean;
}

let documentId: string | null = null;
let slot: Op | null = null;
let frozen: Frozen | null = null;
const receipts = new Map<string, Receipt>();
let handoff: Handoff | null = null;
/// Set once the host answered a handoff as gone: the page stays inert for
/// good. Nothing restores a host operation still frozen on it (a page shown
/// again, the operation's timers, a newer freeze), since the window it would
/// hand back to the person has gone.
let departedByHandoff = false;
/// The operation a tab's or a pane's discard binds for its one synchronous
/// commit.
let discardingFor: string | null = null;
/// A capture check runs in one turn; nothing re-enters it.
let checking = false;
/// The owning terminal's exit is being asked of the desktop.
let probing = false;
let questionSerial = 0;

/// This page's document id for the host, once the controller started.
export function closeDocumentId(): string | null {
  return documentId;
}

function isCurrent(op: Op): boolean {
  return slot === op;
}

function scopeTabs(scope: CloseOpScope): FileTab[] {
  const tabs = openFileTabs();
  if (scope.kind === "page") return tabs;
  const wanted = new Set(scope.lifetimes);
  return tabs.filter((t) => wanted.has(t.tabLifetimeId));
}

function readingScope(scope: CloseOpScope): CloseScope {
  return scope.kind === "page" ? { kind: "page" } : { kind: "lifetimes", lifetimes: scope.lifetimes };
}

function snapshot(reading: CloseReading, occupancy: string, decision: NativeCloseDecision | null): Consent {
  return Object.freeze({
    documentId: documentId ?? "",
    occupancy,
    lifetimes: Object.freeze(reading.localRevisions.map(([lifetime]) => lifetime)),
    localRevisions: Object.freeze(reading.localRevisions.map(([l, r]) => Object.freeze([l, r] as const))),
    atRisk: Object.freeze([...reading.atRisk]),
    documentEditRevision: reading.documentEditRevision,
    decision,
    reading,
    replacementGeneration: consumedReplacementGeneration(),
  });
}

/// A transport replacement opens its watch socket in outage until its first
/// pong, which moves the outage epoch; that is not an outage of the close.
function withoutOutage(occupancy: string): string {
  try {
    const parsed = JSON.parse(occupancy) as Record<string, unknown>;
    delete parsed.outage;
    return JSON.stringify(parsed);
  } catch {
    return occupancy;
  }
}

function occupancyMoved(consent: Consent): boolean {
  const now = nativeCloseOccupancy();
  if (now === consent.occupancy) return false;
  if (consumedReplacementGeneration() === consent.replacementGeneration || connectionHealth.outage !== null) return true;
  return withoutOutage(now) !== withoutOutage(consent.occupancy);
}

/// Whether two sorted lists name the same tab lifetimes at the same edit
/// counts: none opened, closed, reopened under its id, or edited.
function sameRevisions(a: ReadonlyArray<readonly [string, number]>, b: ReadonlyArray<readonly [string, number]>): boolean {
  return a.length === b.length && a.every(([lifetime, revision], i) => b[i]![0] === lifetime && b[i]![1] === revision);
}

/// Whether the page moved since `consent` in a way a person's answer to it
/// does not cover: a tab opened, closed or edited in scope, a new edit at
/// risk, and for a close of the whole page any person's edit, and with
/// `occupancy` the window's occupancy. An edit outside a tab's or a pane's
/// close is none of its business, and edits that sync settled meanwhile
/// leave fewer targets and are no change. `departed` holds lifetimes this
/// operation itself removed, which neither side counts.
export function consentMoved(
  consent: Consent,
  reading: CloseReading,
  opts: { page: boolean; occupancy: boolean; departed?: ReadonlySet<string> },
): boolean {
  const departed = opts.departed ?? new Set<string>();
  if (opts.page && reading.documentEditRevision !== consent.documentEditRevision) return true;
  const before = consent.localRevisions.filter(([l]) => !departed.has(l));
  const now = reading.localRevisions.filter(([l]) => !departed.has(l));
  if (!sameRevisions(before, now)) return true;
  const consented = new Set(consent.atRisk);
  if (reading.atRisk.some((l) => !departed.has(l) && !consented.has(l))) return true;
  return opts.occupancy && departed.size === 0 && occupancyMoved(consent);
}

// ---------------------------------------------------------------------------
// Capture, drain and the capture check.

/// Reads every mounted editor's input in `tabs` with nothing sent, records
/// each hold, and runs Svelte's pending updates. False when an editor kept
/// input it could not read, its hold threw, a drawing's count threw, or the
/// flush threw.
function capture(tabs: readonly FileTab[]): boolean {
  const mounted = new Set(editFlushTabIds());
  let read = true;
  for (const tab of tabs) {
    if (!mounted.has(tab.id)) continue;
    const pending = holdTabEdits(tab.id);
    noteInputHold(tab.id, pending);
    if (pending) read = false;
  }
  return flushPending() && read;
}

/// Runs Svelte's pending updates. False when that threw.
function flushPending(): boolean {
  try {
    flushSync();
  } catch (err) {
    console.error("[chan] close: flushing pending updates failed", err);
    return false;
  }
  return true;
}

/// Behind the barrier a drain would drop local edits. Check both what an
/// earlier hold could not read and what reached the editor since that hold.
///
/// Either way the check ends on the whole of each tab's input (`tabInputAtRisk`): every mounted body of it, and every view of its hub, which can compose or lag where no body's own check looks.
function captureForCheck(op: Op): boolean {
  const tabs = scopeTabs(op.scope);
  if (closeBarrierOp() !== op.id) return capture(tabs) && !tabs.some((t) => tabInputAtRisk(t.id));
  if (tabs.some((t) => inputUncaptured(t.tabLifetimeId))) return false;
  if (tabs.some((t) => tabInputAtRisk(t.id))) return false;
  return flushPending();
}

/// Raise the barrier over `op`'s scope, unless `op` already holds it.
function raiseBarrierFor(op: Op): void {
  if (closeBarrierOp() !== op.id) raiseCloseBarrier(op.id, barrierScope(op.scope));
}

/// The drain's capture: the input read, then each tab's copy stored now.
/// False when the input was not all read (`capture`); the copies are stored
/// either way.
function captureAndStore(tabs: readonly FileTab[]): boolean {
  const read = capture(tabs);
  for (const tab of tabs) storeCopyNow(tab.tabLifetimeId);
  return read;
}

type Settles = { settledNow(): "settled" | "down" | null; whenSettled(deadline: number, signal?: AbortSignal): Promise<unknown> };

/// A pump as the drain waits on it: settled, or a wait that ends on its settling, its transport down, the drain's abort or the deadline.
function pumpSettles(pump: ReplicaPump): Settles {
  return {
    settledNow: () => (pump.settledNow() ? "settled" : null),
    whenSettled: (deadline, signal) => pump.whenSettled(deadline, signal ?? new AbortController().signal),
  };
}

/// The sync sessions and pumps in scope that may still settle.
function pendingSessions(tabs: readonly FileTab[]): Settles[] {
  const out: Settles[] = [];
  for (const tab of tabs) {
    const pump = pumpFor(tab.id);
    const sessions: Array<Settles | undefined> = [
      sceneSessionForClose(tab.id),
      pump === undefined ? undefined : pumpSettles(pump),
    ];
    for (const s of sessions) if (s !== undefined && s.settledNow() === null) out.push(s);
  }
  return out;
}

/// The classic saves of `tabs` running now. A close of the page holds every
/// tab's writes before it reads them, so none starts later in its drain.
function runningSaves(tabs: readonly FileTab[]): Promise<void>[] {
  return tabs.flatMap((tab) => runningClassicSave(tab.id) ?? []);
}

/// Wait until every save of `saves` ended, `deadline` passed or `signal`
/// aborted, with the timer and the listener released on every exit. With no
/// save it resolves at once and takes no timer.
function savesSettled(saves: readonly Promise<void>[], deadline: number, signal: AbortSignal): Promise<void> {
  if (saves.length === 0) return Promise.resolve();
  return new Promise((resolve) => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const end = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", end);
      resolve();
    };
    timer = setTimeout(end, Math.max(0, deadline - Date.now()));
    signal.addEventListener("abort", end);
    void Promise.all(saves).then(end);
  });
}

/// A page close also holds tabs opened while it waits for another save.
/// A close of tabs or panes holds its own.
function holdPageWrites(op: Op): void {
  if (op.scope.kind === "page") holdPageClassicWrites(op.id);
}

/// End `op`'s hold where the page goes on: a tab it held that is still open
/// with a change to save is autosaved again. A close that departed never
/// calls this, so a page that is going arms nothing.
function releasePageWrites(op: Op): void {
  if (op.scope.kind === "page") releaseClassicWrites(op.id);
}

/// The drain: a close of the page holds its tabs' classic writes, then the
/// capture, each tab's pending edits sent (one failure per tab), then a wait
/// on every session in scope until it settles, its transport is down or
/// `deadline` passes, and, for a close of the page, on every classic save
/// already running until it ends or `deadline` passes; then the capture
/// again. With nothing to wait on it takes no timer and no microtask. False
/// once `op` is not current.
async function drain(op: Op, deadline: number): Promise<boolean> {
  holdPageWrites(op);
  const tabs = scopeTabs(op.scope);
  captureAndStore(tabs);
  const mounted = new Set(editFlushTabIds());
  for (const tab of tabs) {
    if (!mounted.has(tab.id)) continue;
    try {
      sendTabEdits(tab.id);
    } catch (err) {
      console.error("[chan] close: sending a tab's pending edits failed", err);
    }
  }
  // Every target's pump sends what the capture read, mounted or not; a pump with nothing to send does nothing.
  for (const tab of tabs) pumpFor(tab.id)?.kick();
  const waits = pendingSessions(tabs);
  // A close of tabs or panes waits on its own tabs' saves (`tabs.svelte.ts`).
  const saves = op.scope.kind === "page" ? runningSaves(tabs) : [];
  if (waits.length > 0 || saves.length > 0) {
    const ctl = new AbortController();
    op.drain = ctl;
    // A save already running is left to finish while the drain waits on it (`drainWaitsOnSaves`).
    const saving = savesSettled(saves, deadline, ctl.signal);
    await Promise.all([...waits.map((s) => s.whenSettled(deadline, ctl.signal)), saves.length > 0 ? drainWaitsOnSaves(op.id, saving) : saving]);
    ctl.abort();
    if (op.drain === ctl) op.drain = null;
    if (!isCurrent(op)) return false;
  }
  captureAndStore(scopeTabs(op.scope));
  return true;
}

type CheckResult =
  | { kind: "input" }
  | { kind: "moved"; reading: CloseReading }
  | { kind: "storage"; reading: CloseReading; failure: CopyFailure }
  | { kind: "policy"; reading: CloseReading }
  | { kind: "ok"; reading: CloseReading };

/// The capture check of a close the person answered, in one turn: the input read and checked before any barrier, the barrier raised over the scope, the page compared with the consent, and with `needStored` the Keep policy of this shell and every target's copy proved now. A policy that withholds Keep refuses with no copy failure claimed, since none happened. Every failure past the barrier lowers it again, also the barrier an earlier check of this close left up.
function checkLocal(op: LocalOp, consent: Consent, needStored: boolean, departed?: ReadonlySet<string>, allowUncapturedInput = false): CheckResult {
  checking = true;
  try {
    if (!captureForCheck(op) && !allowUncapturedInput) {
      lowerCloseBarrier(op.id);
      return { kind: "input" };
    }
    raiseBarrierFor(op);
    const reading = readClose(readingScope(op.scope));
    const page = op.scope.kind === "page";
    if (consentMoved(consent, reading, { page, occupancy: page, departed })) {
      lowerCloseBarrier(op.id);
      return { kind: "moved", reading };
    }
    for (const lifetime of reading.atRisk) storeCopyNow(lifetime);
    const proved = readClose(readingScope(op.scope));
    if (needStored && !proved.policy) {
      lowerCloseBarrier(op.id);
      return { kind: "policy", reading: proved };
    }
    if (needStored && proved.atRisk.some((l) => !copyStatus(l).stored)) {
      lowerCloseBarrier(op.id);
      const failure = proved.proofFailures[0]?.failure ?? "error";
      return { kind: "storage", reading: proved, failure };
    }
    return { kind: "ok", reading: proved };
  } finally {
    checking = false;
  }
}

function barrierScope(scope: CloseOpScope) {
  return scope.kind === "page"
    ? ({ kind: "page" } as const)
    : ({ kind: "targets", lifetimes: new Set(scope.lifetimes), panes: new Set(scope.panes) } as const);
}

// ---------------------------------------------------------------------------
// Reports.

function windowTitle(): string {
  return typeof document === "undefined" ? "" : document.title;
}

function reportFor(
  request: ClosePreflightRequest,
  reading: CloseReading,
  phase: "asking" | "done",
  decision: ClosePreflightDecision | null,
): ClosePreflightReportInput {
  return {
    requestId: request.requestId,
    documentId: documentId ?? "",
    phase,
    windowTitle: windowTitle(),
    unconfirmedCount: reading.unconfirmedCount,
    allCopiesStored: reading.allCopiesStored,
    documentEditRevision: reading.documentEditRevision,
    copyFailureReasons: [...reading.copyFailureReasons],
    tabNames: [...reading.tabNames],
    tabs: reading.tabs.map((t) => ({ ...t })),
    decision,
  };
}

/// Take `receipt` out of the live ones and end its timer. False when it was
/// no longer live.
function takeReceipt(receipt: Receipt): boolean {
  if (receipts.get(receipt.requestId) !== receipt) return false;
  receipts.delete(receipt.requestId);
  if (receipt.timer !== null) clearTimeout(receipt.timer);
  receipt.timer = null;
  return true;
}

/// Retire `receipt` while it is live: a freeze naming it is stale from now
/// on, so nothing can act on what it reported, and the hold it kept on the
/// page's classic writes ends.
function retireReceipt(receipt: Receipt): void {
  if (takeReceipt(receipt) && receipt.holder !== null) releaseClassicWrites(receipt.holder);
}

function retireReceipts(): void {
  for (const receipt of [...receipts.values()]) retireReceipt(receipt);
}

/// The `done` report: its receipt (none for `cancel`) installed and the slot
/// released before the invoke, since the host can wake its waiter before
/// the invoke resolves. A report freezes nothing: the editors go on taking
/// input. A `cancel` ends the close, and its hold on the classic writes with
/// it, as does a report that names nothing at risk. A report that names tabs
/// at risk leaves that hold to its receipt, until a freeze matches the
/// receipt (and holds the writes itself) or the receipt is retired: by a
/// report the host refused, by a newer close, or `REPORT_LIFE_MS` after the
/// report with no freeze.
function reportDone(op: HostOp, consent: Consent, decision: ClosePreflightDecision | null): void {
  if (departedByHandoff) return;
  let receipt: Receipt | null = null;
  if (decision !== "cancel") {
    const holds = consent.reading.unconfirmedCount > 0;
    const made: Receipt = {
      requestId: op.request.requestId,
      action: op.request.action,
      mode: op.request.mode,
      consent,
      decision,
      holder: holds ? op.id : null,
      until: holds ? Date.now() + REPORT_LIFE_MS : Number.POSITIVE_INFINITY,
      timer: null,
    };
    if (holds) {
      const retire = () => retireReceipt(made);
      holdPageClassicWrites(op.id, { lifetimes: new Set(consent.lifetimes), retire });
      made.timer = setTimeout(retire, REPORT_LIFE_MS);
    }
    receipts.set(made.requestId, made);
    receipt = made;
  }
  if (slot === op) slot = null;
  if (receipt === null || receipt.holder === null) releasePageWrites(op);
  op.phase = "reported";
  clearQuestion(op);
  reportClosePreflight(reportFor(op.request, consent.reading, "done", decision)).catch((err) => {
    if (receipt !== null) retireReceipt(receipt);
    console.warn("[chan] close preflight: the host refused the report", err);
  });
}

// ---------------------------------------------------------------------------
// Host requests.

function onPreflight(event: Event): void {
  const request = parseClosePreflightRequest((event as CustomEvent).detail);
  if (request === null || documentId === null) return;
  if (request.documentId !== null && request.documentId !== documentId) return;
  // Acknowledged in the event's own task: the host's ACK deadline is short.
  const ack = ackClosePreflight({ requestId: request.requestId, documentId }).then(
    () => true,
    (err) => {
      console.warn("[chan] close preflight: the ACK failed", err);
      return false;
    },
  );
  runHostRequest(request, ack, Date.now());
}

/// Whether a local operation holds the page past the point where it can
/// still give way: in the desktop's hands, gone, or unknown.
function localPastAsking(op: Op | null): boolean {
  return op !== null && op.owner === "local" && op.phase !== "draining" && op.phase !== "asking";
}

function runHostRequest(request: ClosePreflightRequest, ack: Promise<boolean>, receivedAt: number): void {
  retireReceipts();
  const held = slot;
  if (departedByHandoff || localPastAsking(held) || (frozen !== null && frozen.op.owner === "local")) {
    void reportTruth(request, ack);
    return;
  }
  if (held !== null && held.owner === "local") endLocal(held, null);
  if (held !== null && held.owner === "host" && held.phase !== "frozen" && held.phase !== "departing") supersede(held);
  const op: HostOp = {
    owner: "host",
    id: newUuid(),
    scope: PAGE,
    phase: "draining",
    drain: null,
    consent: null,
    question: null,
    request,
    ack,
    superseded: false,
    decision: null,
  };
  slot = op;
  void hostDrainAndReport(op, receivedAt + request.drainMs);
}

/// A request that comes while a local close is in the desktop's hands or
/// past it: its true state, with `cancel` when it asks and no decision
/// otherwise, and no receipt, so a freeze for it is stale.
async function reportTruth(request: ClosePreflightRequest, ack: Promise<boolean>): Promise<void> {
  if (!(await ack)) return;
  const reading = readClose({ kind: "page" });
  const decision = request.mode === "interactive" ? "cancel" : null;
  await reportClosePreflight(reportFor(request, reading, "done", decision)).catch((err) =>
    console.warn("[chan] close preflight: the host refused the report", err),
  );
}

function supersede(op: HostOp): void {
  op.superseded = true;
  op.drain?.abort();
  if (slot === op) slot = null;
  releasePageWrites(op);
  if (op.phase === "asking") reportCancel(op);
}

/// `done` with `cancel` for an asking the host accepted, so its unbounded
/// wait for this page always ends.
function reportCancel(op: HostOp): void {
  op.phase = "reported";
  if (!departedByHandoff) clearQuestion(op);
  const reading = op.consent?.reading ?? readClose({ kind: "page" });
  reportClosePreflight(reportFor(op.request, reading, "done", "cancel")).catch((err) =>
    console.warn("[chan] close preflight: the host refused the report", err),
  );
}

async function hostDrainAndReport(op: HostOp, deadline: number): Promise<void> {
  if (!(await drain(op, deadline))) return;
  if (!(await op.ack)) {
    if (slot === op) slot = null;
    releasePageWrites(op);
    return;
  }
  if (departedByHandoff || !isCurrent(op)) return;
  captureAndStore(scopeTabs(op.scope));
  const reading = readClose({ kind: "page" });
  const consent = snapshot(reading, nativeCloseOccupancy(), null);
  op.consent = consent;
  const { request } = op;
  if (request.mode !== "interactive") {
    reportDone(op, consent, null);
    return;
  }
  if (!hostAsks(request, reading)) {
    reportDone(op, consent, reading.unconfirmedCount === 0 ? "clean" : "keep_on_device");
    return;
  }
  await askHost(op, consent, null);
}

/// Whether an interactive request needs the person: a
/// local transfer on a hide or a close, a remote one on a close, any edit at
/// risk, and for a reload only edits not all kept on this device.
function hostAsks(request: ClosePreflightRequest, reading: CloseReading): boolean {
  if (hostAsksAboutTransfer(request.action, request.activeTransfer)) return true;
  if (reading.unconfirmedCount === 0) return false;
  if (request.action === "reload") return !reading.allCopiesStored;
  return true;
}

/// `asking` first, the question only once the host accepted it. A refused
/// asking clears this request alone; a superseded one that is accepted late
/// ends with `cancel`.
async function askHost(op: HostOp, consent: Consent, sentence: string | null): Promise<void> {
  let accepted: boolean;
  try {
    await reportClosePreflight(reportFor(op.request, consent.reading, "asking", null));
    accepted = true;
  } catch (err) {
    console.warn("[chan] close preflight: the host refused the asking report", err);
    accepted = false;
  }
  if (!accepted) {
    if (slot === op) slot = null;
    releasePageWrites(op);
    return;
  }
  if (departedByHandoff || op.superseded || !isCurrent(op)) {
    reportCancel(op);
    return;
  }
  showHostQuestion(op, consent, sentence);
}

function showHostQuestion(op: HostOp, consent: Consent, sentence: string | null): void {
  if (departedByHandoff) return;
  holdPageWrites(op);
  op.consent = consent;
  op.phase = "asking";
  const reading = consent.reading;
  const transfer = hostAsksAboutTransfer(op.request.action, op.request.activeTransfer);
  showQuestion(op, {
    serial: ++questionSerial,
    owner: "host",
    action: op.request.action,
    transfer: op.request.activeTransfer,
    lastShown: false,
    otherSessions: 0,
    twoChoice: false,
    atRisk: atRiskTabs(reading),
    sentence: sentence ?? keepSentence(reading),
    transferSentence: transfer ? TRANSFER_SENTENCE : null,
    saveSentence: saveSentence(reading),
    buttons: hostQuestionButtons(transfer, reading),
  });
}

/// The sentence a question adds while a save of a tab it names at risk is still out as it is shown and may still write the tab's text once the person answers (`saveMayComplete`), as a tab's own close asks: that save was not waited out. A classic save that has not handed its request to fetch is not one, since the close's hold refuses that request once the drain is over, and nor is a save still with the tab's live session: the session writes for it, and the reading already answers for the session.
function saveSentence(reading: CloseReading): string | null {
  return reading.tabs.some((t) => t.needsCopy && untrack(() => saveMayComplete(t.tabLifetimeId))) ? SAVE_RUNNING_SENTENCE : null;
}

/// The person's answer to the host's question. Cancel resolves at once. Any
/// other answer reads the page again. Input an editor could not give up is a
/// new question that says so: a report sent over it would only come back
/// from the freeze as stale, with nothing said to the person. A reading that
/// moved, or a Keep whose copies are no longer all kept, is a new question
/// too, unless the page as it reads now would not have been asked about (its
/// edits settled meanwhile): the report then says so with no question over
/// an empty list. Otherwise the report carries the answer and the consent
/// the question showed.
export function answerHostQuestion(choice: CloseButtonId): void {
  const op = slot;
  if (departedByHandoff || checking || op === null || op.owner !== "host" || op.phase !== "asking" || op.consent === null) return;
  if (choice === "keep-editing" || choice === "keep-open" || choice === "cancel") {
    reportDone(op, op.consent, "cancel");
    return;
  }
  const captured = captureAndStore(scopeTabs(op.scope));
  const reading = readClose({ kind: "page" });
  const consent = op.consent;
  if (!captured) {
    showHostQuestion(op, snapshot(reading, nativeCloseOccupancy(), null), COPY_FAILURE_SENTENCES.input);
    return;
  }
  const moved = consentMoved(consent, reading, { page: true, occupancy: false });
  const keepLost = choice === "keep" && !reading.allCopiesStored;
  const cleanLost = choice === "cancel-transfer-close" && reading.unconfirmedCount > 0;
  if (moved || keepLost || cleanLost) {
    const now = snapshot(reading, nativeCloseOccupancy(), null);
    if (!hostAsks(op.request, reading)) {
      reportDone(op, now, reading.unconfirmedCount === 0 ? "clean" : "keep_on_device");
      return;
    }
    showHostQuestion(op, now, keepLost ? failureSentence(reading) : null);
    return;
  }
  const decision: ClosePreflightDecision =
    choice === "keep" ? "keep_on_device" : choice === "discard" ? "discard" : "clean";
  reportDone(op, consent, decision);
}

// ---------------------------------------------------------------------------
// Finalize steps.

function onFinalize(event: Event): void {
  const step = parseClosePreflightFinalize((event as CustomEvent).detail);
  if (step === null || documentId === null) return;
  // Another document's step is not this page's, and is never answered.
  if (step.documentId !== documentId) return;
  switch (step.action) {
    case "resume":
    case "resume_and_restore":
      if (frozen !== null && frozen.operationId === step.operationId) restore(frozen, null);
      return;
    case "commit_point":
      return;
    case "renew_lease":
      renewLease(step);
      return;
    case "commit_discard":
      commitStep(step);
      return;
    case "freeze_and_verify":
      freezeStep(step);
      return;
  }
}

function reply(step: ClosePreflightFinalize, rest: ReplyBody): void {
  replyClosePreflightFinalized({
    operationId: step.operationId,
    requestId: step.requestId,
    documentId: step.documentId,
    ...rest,
  }).catch((err) => {
    console.warn("[chan] close preflight: the host refused a finalize reply", err);
    onReplyFailed(step, rest);
  });
}

/// A window close whose final proof the desktop refused to hear can no longer
/// be told from one that went: the page stays inert.
function onReplyFailed(step: ClosePreflightFinalize, rest: { shortLeaseDisarmed?: boolean }): void {
  const f = frozen;
  if (rest.shortLeaseDisarmed !== true || f === null || f.operationId !== step.operationId) return;
  if (f.op.owner === "local" && isCurrent(f.op)) becomeInert(f.op);
}

type ReplyBody = Omit<ClosePreflightFinalizedInput, "operationId" | "requestId" | "documentId">;

/// The refusal of a step for an operation the page is not frozen for, which
/// changes nothing.
function notFrozen(): ReplyBody {
  return { status: "error", reasons: ["not-frozen"] };
}

/// The short lease ran out, judged by the clock before anything is touched,
/// so a lease whose timer has not fired yet is no less expired.
function leaseExpired(f: Frozen): boolean {
  return f.leaseUntil !== null && Date.now() >= f.leaseUntil;
}

function renewLease(step: Extract<ClosePreflightFinalize, { action: "renew_lease" }>): void {
  const f = frozen;
  if (f === null || f.operationId !== step.operationId || f.leaseUntil === null) {
    reply(step, notFrozen());
    return;
  }
  if (leaseExpired(f)) {
    expireLease(f);
    reply(step, notFrozen());
    return;
  }
  armLease(f, step.leaseMs);
  reply(step, { status: "lease_renewed" });
}

function commitStep(step: Extract<ClosePreflightFinalize, { action: "commit_discard" }>): void {
  const f = frozen;
  if (f !== null && f.operationId === step.operationId && f.discarded !== null) {
    reply(step, { status: "discarded_ok", shortLeaseDisarmed: true, verifiedTargets: [...f.discarded] });
    return;
  }
  if (f === null || f.operationId !== step.operationId) {
    reply(step, notFrozen());
    return;
  }
  if (leaseExpired(f)) {
    expireLease(f);
    reply(step, notFrozen());
    return;
  }
  // Only a discard freeze with targets and its short lease armed is ready
  // for a commit; anything else changes nothing.
  if (f.intent !== "discard" || f.targets.length === 0 || f.leaseUntil === null) {
    reply(step, notFrozen());
    return;
  }
  const commit = commitDiscard(step.operationId, step.documentId, step.expectedDocumentEditRevision, step.targets);
  if (commit.aborted === "not-frozen") {
    reply(step, notFrozen());
    return;
  }
  if (commit.aborted !== null || commit.results.some((r) => r.status !== "success")) {
    restore(f, null);
    reply(step, discardRefusal(commit));
    return;
  }
  f.discarded = [...step.targets];
  giveFinalProof(f, step.deadHostBackstopMs);
  reply(step, { status: "discarded_ok", shortLeaseDisarmed: true, verifiedTargets: [...step.targets] });
}

function discardRefusal(commit: DiscardCommit): ReplyBody {
  if (commit.aborted === "stale") return { status: "stale" };
  if (commit.aborted === "in-doubt") return { status: "remove_failed", reasons: ["in-doubt"] };
  const reasons = commit.results.filter((r) => r.status !== "success").map((r) => r.error ?? "not-removed");
  return { status: "remove_failed", reasons: [...new Set(reasons)] };
}

type Matched = { kind: "receipt"; receipt: Receipt } | { kind: "gate"; op: LocalOp };

function matchFreeze(reportRequestId: string | undefined): Matched | null {
  if (reportRequestId === undefined) return null;
  const receipt = receipts.get(reportRequestId);
  if (receipt !== undefined) return { kind: "receipt", receipt };
  const op = slot;
  if (op !== null && op.owner === "local" && op.gate?.decisionId === reportRequestId && op.bound === null && op.phase === "admitting") {
    return { kind: "gate", op };
  }
  return null;
}

/// End every wait for a freeze that ran out, judged by the clock before a
/// freeze is matched: a wait whose timer has not fired yet is no less over.
function retireOverdue(): void {
  const now = Date.now();
  const op = slot;
  if (op !== null && op.owner === "local" && op.gate !== null && now >= op.gate.until) retireGate(op);
  for (const receipt of [...receipts.values()]) if (now >= receipt.until) retireReceipt(receipt);
}

/// A freeze: matched strictly by the report it names (or a window's gate),
/// then the capture check in one turn, and the answer by precedence.
function freezeStep(step: Extract<ClosePreflightFinalize, { action: "freeze_and_verify" }>): void {
  retireOverdue();
  const matched = matchFreeze(step.reportRequestId);
  const holder = closeBarrierOp();
  const ownBarrier = matched?.kind === "gate" ? matched.op.id : frozen?.op.owner === "host" ? frozen.op.id : null;
  if (matched === null || departedByHandoff || (holder !== null && holder !== ownBarrier)) {
    reply(step, { status: "stale" });
    return;
  }
  let op: Op;
  let consent: Consent;
  let action: ClosePreflightAction | null;
  if (matched.kind === "receipt") {
    takeReceipt(matched.receipt);
    retireReceipts();
    consent = matched.receipt.consent;
    action = matched.receipt.action;
    op = {
      owner: "host",
      id: newUuid(),
      scope: PAGE,
      phase: "frozen",
      drain: null,
      consent,
      question: null,
      request: {
        requestId: matched.receipt.requestId,
        documentId,
        action: matched.receipt.action,
        mode: matched.receipt.mode,
        drainMs: 0,
        activeTransfer: "none",
      },
      ack: Promise.resolve(true),
      superseded: false,
      decision: matched.receipt.decision,
    };
    // A freeze matched to a newer report replaces a page left frozen by an
    // older operation whose end was lost, with no answer to the older one.
    // The newer operation takes the slot first and the older one ends as
    // replaced, so nothing that waited on the older one's end (a handoff the
    // host cancelled) starts in the middle of this freeze: it waits for the
    // newer operation's end instead.
    const replaced = frozen !== null && frozen.op.owner === "host" ? frozen : null;
    const prior = slot;
    slot = op;
    if (replaced !== null) restore(replaced, null, true);
    if (prior !== null && prior.owner === "host" && prior !== replaced?.op) supersede(prior);
    // From the freeze the host commits or restores; until then no classic
    // write lands under it. The matched report's own hold ends under this
    // one, so no tab is let go in between.
    holdPageWrites(op);
    if (matched.receipt.holder !== null) releaseClassicWrites(matched.receipt.holder);
  } else {
    op = matched.op;
    consent = op.consent!;
    action = null;
  }
  const verdict = checkFreeze(op, consent, step);
  if (verdict.kind !== "ok") {
    failFreeze(op, step, verdict);
    return;
  }
  const targets = prepareDiscard(step.operationId, verdict.targets);
  const f: Frozen = {
    op,
    operationId: step.operationId,
    intent: step.intent,
    targets,
    action,
    leaseUntil: null,
    leaseTimer: null,
    backstopTimer: null,
    finalProof: false,
    discarded: null,
  };
  // Bound before the reply leaves: the registry and every later step name
  // this operation from here on.
  frozen = f;
  if (op.owner === "local") op.bound = step.operationId;
  else op.phase = "frozen";
  if (handoff !== null && op.owner === "host") handoff.frozenSince = true;
  if (action === "reload") runReloadDepartureSteps();
  if (step.intent === "discard" && targets.length > 0) {
    armLease(f, step.leaseMs);
    reply(step, { status: "frozen_ok", shortLeaseDisarmed: false, verifiedTargets: [...targets] });
    return;
  }
  giveFinalProof(f, step.deadHostBackstopMs);
  reply(step, { status: "frozen_ok", shortLeaseDisarmed: true, verifiedTargets: step.intent === "discard" ? [] : [...targets] });
}

type FreezeVerdict =
  | { kind: "ok"; targets: string[] }
  | { kind: "stale" }
  | { kind: "newly_protected"; reading: CloseReading }
  | { kind: "copy_unavailable"; reasons: string[]; failure: CopyFailure };

function checkFreeze(
  op: Op,
  consent: Consent,
  step: Extract<ClosePreflightFinalize, { action: "freeze_and_verify" }>,
): FreezeVerdict {
  checking = true;
  try {
    if (!captureForCheck(op)) return { kind: "stale" };
    raiseBarrierFor(op);
    const reading = readClose(readingScope(op.scope));
    const open = new Set(reading.localRevisions.map(([l]) => l));
    const live = new Map(reading.localRevisions);
    const moved =
      reading.documentEditRevision !== consent.documentEditRevision ||
      step.expectedDocumentEditRevision !== consent.documentEditRevision ||
      consent.localRevisions.some(([l, r]) => live.has(l) && live.get(l) !== r) ||
      step.targets.some((t) => live.has(t.tabLifetimeId) && live.get(t.tabLifetimeId) !== t.localEditRevision) ||
      step.expectedProtectedTabLifetimeIds.some((l) => !open.has(l)) ||
      (op.owner === "local" && gateMoved(consent, reading));
    if (moved) return { kind: "stale" };
    const expected = new Set(step.expectedProtectedTabLifetimeIds);
    const fresh = reading.atRisk.filter((l) => !expected.has(l));
    if (fresh.length > 0) {
      for (const l of fresh) storeCopyNow(l);
      return { kind: "newly_protected", reading: readClose(readingScope(op.scope)) };
    }
    const targets = reading.atRisk.filter((l) => expected.has(l));
    for (const l of targets) storeCopyNow(l);
    if (step.intent === "keep_on_device") {
      const failures = targets.filter((l) => !copyStatus(l).stored).map((l) => copyStatus(l).failure ?? "error");
      if (failures.length > 0) return { kind: "copy_unavailable", reasons: [...new Set(failures)], failure: failures[0]! };
    }
    return { kind: "ok", targets };
  } finally {
    checking = false;
  }
}

/// Whether the page is no longer the window the person's answer was about,
/// for a freeze naming a window's gate: the answer covered its tabs as they
/// were (none opened, closed or reopened under its id since) and the
/// window's occupancy (its panes, their tabs, each terminal's shell, an
/// outage, a cover). The desktop closes the whole window, so the answer
/// does not cover a tab or a shell that was not there when it was given.
function gateMoved(consent: Consent, reading: CloseReading): boolean {
  return !sameRevisions(consent.localRevisions, reading.localRevisions) || occupancyMoved(consent);
}

/// A freeze that cannot hold: the barrier lowered with nothing fenced, the
/// short lease never armed, and the answer that says why.
function failFreeze(op: Op, step: Extract<ClosePreflightFinalize, { action: "freeze_and_verify" }>, verdict: Exclude<FreezeVerdict, { kind: "ok" }>): void {
  lowerCloseBarrier(op.id);
  if (op.owner === "local") {
    endLocal(op, verdict.kind === "copy_unavailable" ? COPY_FAILURE_SENTENCES[verdict.failure] : STALE_WINDOW_SENTENCE);
  } else {
    if (slot === op) {
      slot = null;
      op.phase = "restored";
    }
    releasePageWrites(op);
    // The host hears the reason in the reply; the person, whose page stays,
    // reads it here, also when the tab it names is not the one in view.
    if (verdict.kind === "copy_unavailable") closeView.status = COPY_FAILURE_SENTENCES[verdict.failure];
  }
  if (verdict.kind === "stale") {
    reply(step, { status: "stale" });
  } else if (verdict.kind === "newly_protected") {
    const request: ClosePreflightRequest =
      op.owner === "host"
        ? op.request
        : { requestId: step.reportRequestId ?? "", documentId, action: "close", mode: "interactive", drainMs: 0, activeTransfer: "none" };
    const decision = op.owner === "host" ? op.decision : null;
    reply(step, { status: "newly_protected", updatedReport: reportFor(request, verdict.reading, "done", decision) });
  } else {
    reply(step, { status: "copy_unavailable", reasons: verdict.reasons });
  }
  // A handoff that waited on an operation this freeze replaced waits on
  // nothing now: no host operation is frozen on the page any more.
  if (op.owner === "host" && handoff?.waiting === true && frozen === null) resumeHandoff(handoff);
}

function armLease(f: Frozen, leaseMs: number): void {
  if (f.leaseTimer !== null) clearTimeout(f.leaseTimer);
  f.leaseUntil = Date.now() + leaseMs;
  f.leaseTimer = setTimeout(() => {
    if (frozen === f) expireLease(f);
  }, leaseMs);
}

function expireLease(f: Frozen): void {
  if (frozen !== f || f.finalProof) return;
  restore(f, RESTORED_SENTENCE);
}

/// The final proof leaves: the short lease is cancelled, and a host
/// operation's backstop is armed. A local close's backstop restores nothing,
/// so none is armed for it.
function giveFinalProof(f: Frozen, backstopMs: number): void {
  if (f.leaseTimer !== null) clearTimeout(f.leaseTimer);
  f.leaseTimer = null;
  f.leaseUntil = null;
  f.finalProof = true;
  if (f.op.owner === "host") {
    f.op.phase = "departing";
    if (f.backstopTimer !== null) clearTimeout(f.backstopTimer);
    f.backstopTimer = setTimeout(() => {
      if (frozen === f) restore(f, RESTORED_SENTENCE);
    }, backstopMs);
  } else {
    f.op.finalProof = true;
    const op = f.op;
    op.timers.push(
      setTimeout(() => {
        if (isCurrent(op) && op.phase === "admitting") becomeInert(op);
      }, COMMIT_WINDOW_MS),
    );
  }
}

/// The page's restore for a frozen operation: its fences lifted, every copy
/// stored, a reload's reservations taken back, the freeze and its timers
/// ended. Idempotent: a second call for an operation no longer frozen
/// changes nothing. `replaced` is the end of a host operation a newer freeze
/// takes the page from: a handoff that waited on its end goes on waiting,
/// for the newer one's.
function restore(f: Frozen, notice: string | null, replaced = false): void {
  // A committed departure stays inert for good.
  if (frozen !== f || departedByHandoff || (f.op.owner === "local" && f.op.phase === "departed")) return;
  frozen = null;
  if (f.leaseTimer !== null) clearTimeout(f.leaseTimer);
  if (f.backstopTimer !== null) clearTimeout(f.backstopTimer);
  clearDiscardFences(f.operationId, f.targets.map((t) => t.tabLifetimeId));
  storeAllCopiesNow();
  // A reload's departure steps reserved the copies for a next page load
  // that is not coming: the page keeps their ids, so none stays reserved.
  if (f.action === "reload") releaseReloadReservations();
  lowerCloseBarrier(f.op.id);
  if (f.op.owner === "local") {
    endLocal(f.op, notice);
  } else {
    if (slot === f.op) slot = null;
    f.op.phase = "restored";
    releasePageWrites(f.op);
    if (slot === null && handoff === null) closeView.phase = "idle";
    if (notice !== null) closeView.status = notice;
  }
  if (!replaced && handoff?.waiting === true && f.op.owner === "host") resumeHandoff(handoff);
}

function onPageShow(event: Event): void {
  const f = frozen;
  if (f === null || (event as PageTransitionEvent).persisted !== true) return;
  // A local close that gave its final proof may have gone: nothing but the
  // host restores it.
  if (f.op.owner === "local" && f.finalProof) return;
  restore(f, null);
}

// ---------------------------------------------------------------------------
// The window's own close and hide.

/// What `beginWindowClose` did: took the close (`started`), found one already
/// running (`busy`), left it to the caller's own flow because the window has
/// no native decision (`unmanaged`) or the app predates the preflight
/// (`legacy`), or refused it while the app has not confirmed the page
/// (`refused`, with a status line).
export type WindowCloseStart = "started" | "busy" | "unmanaged" | "legacy" | "refused";

/// Start the window's close or hide: drain within `LOCAL_DRAIN_MS` of the
/// gesture, prepare the desktop's decision, then ask (or, for a clean close
/// of a window that is not the last shown, decide without asking). The
/// owning terminal's exit asks the desktop first (`probeTerminalExit`).
export function beginWindowClose(request: WindowCloseRequest): WindowCloseStart {
  if (!isManagedNativeCloseSurface()) return "unmanaged";
  const mode = closeHostMode();
  if (mode === "legacy") return "legacy";
  if (mode !== "preflight") {
    refuseUnconfirmed();
    return "refused";
  }
  // A registered page that still owes the host a word (its recovery
  // listener's readiness, an acknowledgement) says it at a close too.
  retryRegistration();
  if (slot !== null || frozen !== null || handoff !== null || departedByHandoff) return "busy";
  if (request.source === "terminal-exit") {
    if (probing) return "busy";
    void probeTerminalExit(request, Date.now());
    return "started";
  }
  void runWindowClose(takeWindowSlot(request, Date.now()), null);
  return "started";
}

function takeWindowSlot(request: WindowCloseRequest, gestureAt: number): LocalOp {
  const op = newLocalOp(PAGE, request, gestureAt);
  slot = op;
  retireReceipts();
  closeView.phase = "busy";
  return op;
}

function newLocalOp(scope: CloseOpScope, request: WindowCloseRequest | null, gestureAt = Date.now()): LocalOp {
  return {
    owner: "local",
    id: newUuid(),
    scope,
    phase: "draining",
    drain: null,
    consent: null,
    question: null,
    gestureAt,
    window: request,
    gate: null,
    bound: null,
    finalProof: false,
    timers: [],
  };
}

async function runWindowClose(op: LocalOp, prepared: Prepared | null): Promise<void> {
  if (!(await drain(op, op.gestureAt + LOCAL_DRAIN_MS))) return;
  await prepareAndAsk(op, null, prepared);
}

/// A decision the desktop prepared, with what the page told it then.
interface Prepared {
  readonly decision: NativeCloseDecision;
  readonly occupancy: string;
  readonly documentEditRevision: number;
}

/// The owning terminal's exit, at the app's boot or when the terminal
/// ended: the desktop is asked first whether an exit is pending, with
/// nothing taken. With none pending it has no decision, and the close ends
/// there with nothing drained, held or said and the slot never taken, so
/// any other close goes ahead meanwhile. With a decision the close takes
/// the slot, drains within the budget of the exit and goes on with that
/// decision while the page still reads as the desktop was told; a page that
/// moved meanwhile is prepared again. One ask is in flight at a time, so
/// two exits never prepare two decisions for one close.
async function probeTerminalExit(request: WindowCloseRequest, gestureAt: number): Promise<void> {
  const occupancy = nativeCloseOccupancy();
  const revision = documentEditRevision();
  let decision: NativeCloseDecision | null;
  probing = true;
  try {
    decision = await prepareNativeWindowClose({ occupancy, terminalExit: true, documentEditRevision: revision });
  } catch (err) {
    closeView.status = `close unavailable: ${errorText(err)}`;
    return;
  } finally {
    probing = false;
  }
  // Another close took the page while the desktop answered: the exit is left
  // to the desktop, as one that comes while another close holds the page is.
  if (decision === null || slot !== null || frozen !== null || handoff !== null || departedByHandoff) return;
  await runWindowClose(takeWindowSlot(request, gestureAt), { decision, occupancy, documentEditRevision: revision });
}

function hasOtherContent(): boolean {
  return Object.values(layout.nodes).some((node) => node.kind === "leaf" && allPaneTabs(node).some((t) => t.kind !== "terminal"));
}

/// Prepare the desktop's decision for the page as it reads now and record
/// the consent: shown as a question, or taken without one. A decision
/// `prepared` for the same occupancy and edit revision is the desktop's
/// answer for the page as it reads now, and is taken as it is. With
/// `mustAsk` the question is always shown: the close is prepared a second
/// time, after an answer the person gave or a page that moved, and nothing
/// taken without asking stands in for the person's answer; the editors are
/// captured again before the page is read for it.
async function prepareAndAsk(
  op: LocalOp,
  sentence: string | null,
  prepared: Prepared | null = null,
  mustAsk = false,
): Promise<void> {
  // A close a newer one displaced since its last await takes no hold and
  // asks the desktop nothing: the page's writes are its successor's to hold.
  if (!isCurrent(op)) return;
  holdPageWrites(op);
  // The first prepare follows its drain's capture in the same turn. A second
  // one has had no capture since its question was shown: an edit made
  // meanwhile is read and stored first, so a copy that only waits for its
  // timer is not read as one that failed.
  if (mustAsk) captureAndStore(scopeTabs(op.scope));
  const request = op.window!;
  const reading = readClose({ kind: "page" });
  const occupancy = nativeCloseOccupancy();
  let decision: NativeCloseDecision | null;
  if (prepared !== null && prepared.occupancy === occupancy && prepared.documentEditRevision === reading.documentEditRevision) {
    decision = prepared.decision;
  } else {
    try {
      decision = await prepareNativeWindowClose({
        occupancy,
        terminalExit: request.source === "terminal-exit",
        documentEditRevision: reading.documentEditRevision,
      });
    } catch (err) {
      if (isCurrent(op)) endLocal(op, `close unavailable: ${errorText(err)}`);
      return;
    }
  }
  if (!isCurrent(op)) return;
  // A desktop with no decision never gets an unguarded close. For a
  // terminal exit no decision means no exit is pending (the app's boot asks
  // the same way), so there is nothing to close and nothing to say.
  if (decision === null) {
    endLocal(op, request.source === "terminal-exit" ? null : NO_DECISION_SENTENCE);
    return;
  }
  const consent = snapshot(reading, occupancy, decision);
  op.consent = consent;
  // While the desktop holds the exit, the window's session record stays and
  // no fresh terminal is seeded in the exited one's place.
  if (request.source === "terminal-exit") retainNativeTerminalExit();
  if (request.source === "terminal-exit" && hasOtherContent()) {
    keepWindow(consent);
    endLocal(op, null);
    return;
  }
  const asks = mustAsk || request.source === "red-dot" || decision.last_shown || reading.unconfirmedCount > 0;
  if (!asks) {
    // A control terminal's Close is the host's to ask about, for every
    // window it ends: nothing is frozen or proved on this page first, and
    // the desktop refuses a local finish for it.
    if (closeDecisionJoined(decision) && decision.close_redirects_to_host) void handOff(op, "control-close");
    else void admit(op, consent, "keep_on_device", "close");
    return;
  }
  showWindowQuestion(op, consent, sentence);
}

/// Answer the desktop's decision of `consent` as kept. The answer states the
/// occupancy and the edit revision the decision was prepared for: the
/// desktop takes a Keep, and lets go of the terminal exit it holds for the
/// window, only when both are the ones it was told then, and a revision
/// left out is not the revision 0 it was told.
function keepWindow(consent: Consent): void {
  answerNativeWindowClose({
    decision: consent.decision!.id,
    occupancy: consent.occupancy,
    close: false,
    documentEditRevision: consent.documentEditRevision,
  }).catch(() => {});
}

function showWindowQuestion(op: LocalOp, consent: Consent, sentence: string | null): void {
  op.phase = "asking";
  const request = op.window!;
  const decision = consent.decision!;
  showQuestion(op, {
    serial: ++questionSerial,
    owner: "local",
    action: "close",
    transfer: "none",
    lastShown: decision.last_shown,
    otherSessions: decision.other_sessions,
    twoChoice: request.twoChoice === true,
    atRisk: atRiskTabs(consent.reading),
    sentence: sentence ?? windowQuestionSentence(decision, consent.reading),
    transferSentence: null,
    saveSentence: saveSentence(consent.reading),
    buttons: windowQuestionButtons({
      decision,
      reading: consent.reading,
      twoChoice: request.twoChoice === true,
      terminalExit: request.source === "terminal-exit",
      tmux: Boolean(request.tmuxSessionId),
    }),
  });
}

/// The person's answer to the window's question. Cancel and Keep editing
/// resolve at once and never re-ask.
export function answerWindowQuestion(choice: CloseButtonId): void {
  const op = slot;
  if (checking || op === null || op.owner !== "local" || op.phase !== "asking" || op.consent === null) return;
  const consent = op.consent;
  const decision = consent.decision!;
  const request = op.window!;
  if (choice === "cancel" || choice === "keep-editing") {
    keepWindow(consent);
    endLocal(op, null);
    return;
  }
  const joined = closeDecisionJoined(decision);
  if (choice === "detach") {
    if (request.tmuxSessionId) void handOff(op, "detach");
    return;
  }
  if (!joined) {
    void unjoinedAnswer(op, choice === "hide" ? "hide" : "close");
    return;
  }
  if (choice === "hide") {
    const consequence = decision.hide_consequence;
    if (consequence === "detach_tmux") void handOff(op, "hide-detach");
    else if (consequence === "departing") void admit(op, consent, "keep_on_device", "burial");
    else void liveHide(op, consent);
    return;
  }
  if (choice === "close" && decision.close_redirects_to_host) {
    void handOff(op, "control-close");
    return;
  }
  if (choice === "keep") void admit(op, consent, "keep_on_device", "close");
  else if (choice === "discard") void admit(op, consent, "discard", "close");
  else if (choice === "close" && consent.reading.unconfirmedCount === 0) void admit(op, consent, "keep_on_device", "close");
}

/// A close or a burial the person agreed to: the capture check, the gate
/// receipt keyed by the decision, then the desktop drives the finish on this
/// page and answers. Five outcomes: refused before admission, no proof in
/// time, a proven abort (each restores), a committed departure, and an
/// outcome nobody knows after the final proof (both inert). A burial refused
/// as stale before admission restores and is then prepared again.
async function admit(op: LocalOp, consent: Consent, intent: ClosePreflightIntent, kind: "close" | "burial"): Promise<void> {
  const keeps = intent === "keep_on_device" && consent.reading.unconfirmedCount > 0;
  const check = checkLocal(op, consent, keeps);
  if (check.kind === "input") {
    showWindowQuestion(op, consent, COPY_FAILURE_SENTENCES.input);
    return;
  }
  if (check.kind === "moved") {
    // The page is not the one the consent read: it is prepared again and
    // asked about, whatever the new decision would take without asking.
    op.phase = "draining";
    clearQuestion(op);
    await prepareAndAsk(op, null, null, true);
    return;
  }
  if (check.kind === "storage") {
    showWindowQuestion(op, snapshot(check.reading, consent.occupancy, consent.decision), COPY_FAILURE_SENTENCES[check.failure]);
    return;
  }
  if (check.kind === "policy") {
    // The question read again offers no Keep and says why in the policy's own sentence.
    showWindowQuestion(op, snapshot(check.reading, consent.occupancy, consent.decision), null);
    return;
  }
  const decision = consent.decision!;
  op.phase = "admitting";
  op.gate = { decisionId: decision.id, until: Date.now() + NO_PROOF_MS };
  clearQuestion(op);
  closeView.phase = "busy";
  // The targets as the check left them: proving a copy can store it again,
  // which moves the copy fields the question read.
  const finalize = {
    documentId: documentId ?? "",
    intent,
    expectedDocumentEditRevision: consent.documentEditRevision,
    expectedProtectedTabLifetimeIds: [...consent.atRisk],
    targets: check.reading.tabs.map(targetOf),
  };
  op.timers.push(setTimeout(() => retireGate(op), NO_PROOF_MS));
  let outcome: Outcome;
  try {
    if (kind === "close") {
      outcome = await answerNativeWindowClose({
        decision: decision.id,
        occupancy: consent.occupancy,
        close: true,
        ...(op.window?.moved === undefined ? {} : { moved: op.window.moved }),
        documentEditRevision: consent.documentEditRevision,
        finalize,
      });
    } else {
      outcome = hideOutcome(
        await hideWindowFromCloseConfirm({
          decision: decision.id,
          occupancy: consent.occupancy,
          documentEditRevision: consent.documentEditRevision,
          expectedConsequence: "departing",
          finalize,
        }),
      );
    }
  } catch (err) {
    outcome = { error: errorText(err) };
  }
  settleAdmission(op, outcome, kind);
}

/// No freeze named `op`'s gate in time: the gate is retired, so a late freeze
/// naming it is stale and the desktop restores and cannot commit, and the
/// page restores. Nothing once a freeze bound the close.
function retireGate(op: LocalOp): void {
  if (!isCurrent(op) || op.bound !== null) return;
  op.gate = null;
  endLocal(op, null);
}

type Outcome = NativeCloseAnswer | "departing" | "kept_open" | "hidden_live" | "cancelled" | { error: string };

function hideOutcome(result: NativeHideResult): Outcome {
  if (result === null) return { error: "the app answered without saying what the hide did" };
  if ("refusal" in result) return { error: result.refusal };
  return result.answer;
}

function targetOf(token: VerifiedTargetInput): VerifiedTargetInput {
  return {
    tabId: token.tabId,
    tabLifetimeId: token.tabLifetimeId,
    localEditRevision: token.localEditRevision,
    copyId: token.copyId ?? null,
    storageKey: token.storageKey ?? null,
    revision: token.revision ?? 0,
  };
}

function settleAdmission(op: LocalOp, outcome: Outcome, kind: "close" | "burial"): void {
  if (!isCurrent(op)) return;
  if (outcome === "closed" || outcome === "departing") {
    if (outcome === "closed") forgetClosedWindow();
    depart(op);
    return;
  }
  if (outcome === "indeterminate") {
    becomeInert(op);
    return;
  }
  if (typeof outcome === "object") {
    // An error after the final proof says nothing about whether the close
    // went; before it the desktop could not commit.
    if (op.finalProof) becomeInert(op);
    else restoreLocal(op, outcome.error);
    return;
  }
  // No freeze bound a burial the desktop answers as stale: what a hide does
  // changed since the decision.
  if (kind === "burial" && outcome === "stale" && op.bound === null) {
    void askAgainAfterStaleBurial(op);
    return;
  }
  // kept, stale, cancelled, or a live answer: the desktop restored or never
  // admitted, so the page restores.
  restoreLocal(op, outcome === "stale" ? STALE_WINDOW_SENTENCE : null);
}

function restoreLocal(op: LocalOp, notice: string | null): void {
  if (frozen !== null && frozen.op === op) restore(frozen, notice);
  else endLocal(op, notice);
}

/// A burial refused as stale before any freeze named it: nothing is fenced,
/// so the page restores, with its wait for a freeze ended, its gate retired
/// and its barrier down. The close keeps the slot, prepares again and follows
/// the new decision, always with a question: the person chose Hide, so no
/// close goes ahead unasked. The answer given is spent: the question shown
/// again takes its own.
async function askAgainAfterStaleBurial(op: LocalOp): Promise<void> {
  clearTimers(op);
  op.gate = null;
  lowerCloseBarrier(op.id);
  op.phase = "draining";
  await prepareAndAsk(op, null, null, true);
}

/// The window closed (a burial keeps it, hidden): its moved-out terminal is
/// spent, and its session is discarded on this side too, so the page's exit
/// flush cannot write the closed window's session again.
function forgetClosedWindow(): void {
  consumeLastMovedOutSession();
  discardWindowSessionLocal();
}

/// The page is going: it stays inert for good.
function depart(op: LocalOp): void {
  op.phase = "departed";
  clearTimers(op);
  closeView.phase = "departed";
  closeView.question = null;
  closeView.recovery = atRiskTabs(op.consent?.reading ?? readClose({ kind: "page" }));
}

/// Nobody knows whether the page went: it stays inert, offering its
/// recovery buffers, until the host restores this exact operation.
function becomeInert(op: LocalOp): void {
  op.phase = "inert";
  closeView.phase = "inert";
  closeView.question = null;
  closeView.recovery = atRiskTabs(op.consent?.reading ?? readClose({ kind: "page" }));
}

function clearTimers(op: LocalOp): void {
  for (const t of op.timers.splice(0)) clearTimeout(t);
}

/// End a local operation where the page goes on: its timers, its barrier,
/// its hold on classic writes and the slot released, the question closed,
/// and `notice` on the status line.
function endLocal(op: LocalOp, notice: string | null): void {
  clearTimers(op);
  op.drain?.abort();
  op.gate = null;
  op.phase = "restored";
  lowerCloseBarrier(op.id);
  releasePageWrites(op);
  if (slot === op) slot = null;
  clearQuestion(op, true);
  if (notice !== null) closeView.status = notice;
}

/// A hide that leaves the page alive: no capture check, barrier or discard.
async function liveHide(op: LocalOp, consent: Consent): Promise<void> {
  const decision = consent.decision as NativeCloseDecision & { hide_consequence: "kept_open" | "hidden_live" };
  op.phase = "admitting";
  clearQuestion(op);
  closeView.phase = "busy";
  const result = await hideWindowFromCloseConfirm({
    decision: decision.id,
    occupancy: consent.occupancy,
    documentEditRevision: consent.documentEditRevision,
    expectedConsequence: decision.hide_consequence,
  });
  if (!isCurrent(op)) return;
  if (result === null || "refusal" in result) {
    endLocal(op, result === null ? null : result.refusal);
    return;
  }
  if (result.answer === "stale") {
    // What a hide does changed since the decision: prepare again and follow
    // the new one, always with a question. The person chose Hide, so no
    // close goes ahead unasked.
    op.phase = "draining";
    await prepareAndAsk(op, null, null, true);
    return;
  }
  if (result.answer === "departing") depart(op);
  else if (result.answer === "indeterminate") becomeInert(op);
  else endLocal(op, null);
}

/// A desktop without the native join: no copy is removed before the window
/// closes, and a hide keeps its flush, store and hide with no barrier.
async function unjoinedAnswer(op: LocalOp, kind: "close" | "hide"): Promise<void> {
  const consent = op.consent!;
  op.phase = "admitting";
  clearQuestion(op);
  if (kind === "hide") {
    flushEditsBeforeLeave();
    const refusal = await hideWindowFromCloseConfirm();
    if (isCurrent(op)) endLocal(op, refusal);
    return;
  }
  storeAllCopiesNow();
  try {
    const answer = await answerNativeWindowClose({
      decision: consent.decision!.id,
      occupancy: consent.occupancy,
      close: true,
      ...(op.window?.moved === undefined ? {} : { moved: op.window.moved }),
    });
    if (!isCurrent(op)) return;
    if (answer === "closed") {
      forgetClosedWindow();
      depart(op);
    } else {
      endLocal(op, answer === "stale" ? STALE_WINDOW_SENTENCE : null);
    }
  } catch (err) {
    if (isCurrent(op)) endLocal(op, errorText(err));
  }
}

// ---------------------------------------------------------------------------
// Handoffs to the host's own question.

type HandoffKind = "detach" | "hide-detach" | "control-close";

/// Hand the window to a host-owned operation that asks about every window
/// it ends: no capture check, barrier, fence or discard first. The question
/// steps out of the slot, so a host request meanwhile is answered as any
/// other, matched by its own report.
async function handOff(op: LocalOp, kind: HandoffKind): Promise<void> {
  const consent = op.consent!;
  const decision = consent.decision!;
  const request = op.window!;
  const h: Handoff = { consent, request, frozenSince: false, waiting: false };
  clearTimers(op);
  op.phase = "restored";
  if (slot === op) slot = null;
  // The host's operation holds the page's writes itself while it drains,
  // asks and freezes.
  releasePageWrites(op);
  handoff = h;
  clearQuestion(op);
  closeView.phase = "handoff";
  let departed = false;
  try {
    if (kind === "detach") {
      const answer = await requestTmuxDetach({ terminalSessionId: request.tmuxSessionId! });
      departed = answer.outcome === "detached";
    } else if (kind === "hide-detach") {
      const result = await hideWindowFromCloseConfirm({
        decision: decision.id,
        occupancy: consent.occupancy,
        documentEditRevision: consent.documentEditRevision,
        expectedConsequence: "detach_tmux",
      });
      departed = result !== null && "answer" in result && (result.answer === "departing" || result.answer === "indeterminate");
    } else {
      const answer = await answerNativeWindowClose({
        decision: decision.id,
        occupancy: consent.occupancy,
        close: true,
        documentEditRevision: consent.documentEditRevision,
      });
      departed = answer === "closed" || answer === "indeterminate";
      if (answer === "closed") forgetClosedWindow();
    }
  } catch (err) {
    console.warn("[chan] close: the host's own close failed", err);
  }
  if (handoff !== h) return;
  if (departed) {
    handoff = null;
    // The departure is committed: a host operation still frozen on the page
    // keeps its barrier and fences, and from here nothing of its own (its
    // backstop, its lease, a page shown again) restores it.
    departedByHandoff = true;
    // Take over the writes before releasing any overlapping close, so its
    // release cannot rearm autosave.
    holdPageWrites(op);
    retireReceipts();
    if (frozen !== null) {
      if (frozen.leaseTimer !== null) clearTimeout(frozen.leaseTimer);
      if (frozen.backstopTimer !== null) clearTimeout(frozen.backstopTimer);
      frozen.leaseTimer = null;
      frozen.backstopTimer = null;
      // A late renewal or discard must not act on the cancelled lease.
      frozen.leaseUntil = null;
    }
    if (slot !== null && slot.owner === "local") {
      // A tab or pane close can hold a narrower barrier. Retire it before
      // taking the page so its next check and cleanup find no operation.
      if (slot.scope.kind === "lifetimes") clearDiscardFences(slot.id, slot.scope.lifetimes);
      endLocal(slot, null);
    }
    if (closeBarrierOp() === null) raiseCloseBarrier(op.id, { kind: "page" });
    closeView.phase = "departed";
    closeView.question = null;
    closeView.recovery = atRiskTabs(frozen?.op.consent?.reading ?? consent.reading);
    if (slot !== null && slot.owner === "host") supersede(slot);
    return;
  }
  // A host operation that froze this page meanwhile ends by its own steps:
  // the handoff's answer restores nothing, and waits for that end.
  if (h.frozenSince && frozen !== null && frozen.op.owner === "host") {
    h.waiting = true;
    return;
  }
  resumeHandoff(h);
}

/// After a handoff that did not depart: ask again only if the slot is free
/// and the page still reads as it did at the gesture; otherwise drop it. The
/// question is always shown: the person never chose Close, so no close goes
/// ahead unasked.
function resumeHandoff(h: Handoff): void {
  if (handoff !== h) return;
  handoff = null;
  if (closeView.phase === "handoff") closeView.phase = "idle";
  if (slot !== null || frozen !== null) return;
  const reading = readClose({ kind: "page" });
  if (consentMoved(h.consent, reading, { page: true, occupancy: true })) return;
  // The slot is taken as any window close takes it, so every report the
  // host's cancelled operation left behind is retired with it: a late freeze
  // naming one is stale and cannot take the page from under the question.
  void prepareAndAsk(takeWindowSlot(h.request, Date.now()), null, null, true);
}

// ---------------------------------------------------------------------------
// A tab's or a pane's close.

/// A close of tabs or panes the page runs itself (`tabs.svelte.ts`). The
/// caller decides first, with no budget and nothing irreversible; then,
/// just before its first irreversible step, the capture check takes
/// ownership over its targets.
export interface LocalClose {
  readonly opId: string;
}

/// Take the slot for a close of `lifetimes` in `panes`, or null while another
/// close holds the page. `receivedAt` is when the page took the request for
/// the close (epoch ms), where that was before this call: the drain's budget
/// runs from it.
export function beginLocalClose(
  lifetimes: readonly string[],
  panes: readonly string[],
  receivedAt: number = Date.now(),
): LocalClose | null {
  if (slot !== null || frozen !== null || departedByHandoff) return null;
  const op = newLocalOp({ kind: "lifetimes", lifetimes: [...lifetimes], panes: [...panes] }, null, receivedAt);
  slot = op;
  retireReceipts();
  return { opId: op.id };
}

function localOf(close: LocalClose): LocalOp | null {
  const op = slot;
  return op !== null && op.owner === "local" && op.id === close.opId ? op : null;
}

/// Sending pending editor changes can synchronously displace the drain.
export function ownsLocalTarget(close: LocalClose, lifetime: string): boolean {
  const op = localOf(close);
  return op?.scope.kind === "lifetimes" && op.scope.lifetimes.includes(lifetime);
}

/// The drain of a local close, within `LOCAL_DRAIN_MS` of its start (or of
/// the earlier time `beginLocalClose` was given): the reading of its targets
/// afterwards, or null once it is no longer current.
export async function drainLocalClose(close: LocalClose): Promise<CloseReading | null> {
  const op = localOf(close);
  if (op === null) return null;
  if (!(await drain(op, op.gestureAt + LOCAL_DRAIN_MS)) || !isCurrent(op)) return null;
  return readClose(readingScope(op.scope));
}

/// Record what the caller's question showed (or its decision without one):
/// the consent the capture check compares with.
export function recordLocalConsent(close: LocalClose, reading: CloseReading): Consent | null {
  const op = localOf(close);
  if (op === null) return null;
  op.consent = snapshot(reading, nativeCloseOccupancy(), null);
  op.phase = "asking";
  return op.consent;
}

export type LocalCheck =
  | { kind: "input" }
  | { kind: "moved"; reading: CloseReading }
  | { kind: "storage"; reading: CloseReading; failure: CopyFailure }
  | { kind: "policy"; reading: CloseReading }
  | { kind: "ok"; reading: CloseReading }
  | { kind: "gone" };

/// The capture check over the close's targets, in one turn, immediately
/// before its first irreversible step: on `ok` the barrier is up over them
/// and the caller holds ownership until `finishLocalClose`. `departed` holds
/// the lifetimes this close itself already removed.
export function checkLocalClose(
  close: LocalClose,
  opts: { needStored: boolean; departed?: ReadonlySet<string>; allowUncapturedInput?: boolean },
): LocalCheck {
  const op = localOf(close);
  if (op === null || op.consent === null || checking) return { kind: "gone" };
  const result = checkLocal(op, op.consent, opts.needStored, opts.departed, opts.allowUncapturedInput);
  if (result.kind === "ok") op.phase = "admitting";
  return result;
}

/// Remove the copies of the close's targets that `prepareDiscard` reads now,
/// all or none, under this close's own operation. Call only after an `ok`
/// check, in the same synchronous step as the splice.
export function discardLocalCopies(close: LocalClose, lifetimes: readonly string[]): DiscardCommit {
  const op = localOf(close);
  if (op === null || op.phase !== "admitting") return { aborted: "not-frozen", results: [] };
  discardingFor = op.id;
  try {
    const targets = prepareDiscard(op.id, lifetimes);
    // The check just before compared the targets' own edits; an edit in a
    // tab that stays moves the page's count and is no reason to refuse.
    return commitDiscard(op.id, documentId ?? "", documentEditRevision(), targets);
  } finally {
    discardingFor = null;
  }
}

/// End a local close. `removed`: its targets are gone, so their fences lift
/// and the barrier lowers for every editor that stays. `restored`: the page
/// continues as it was, with every copy stored again.
export function finishLocalClose(close: LocalClose, outcome: "removed" | "restored"): void {
  const op = localOf(close);
  if (op === null) return;
  if (op.scope.kind === "lifetimes") clearDiscardFences(op.id, op.scope.lifetimes);
  if (outcome === "restored") storeAllCopiesNow();
  endLocal(op, null);
}

// ---------------------------------------------------------------------------
// Questions on screen.

function showQuestion(op: Op, question: CloseQuestion): void {
  op.question = question.serial;
  closeView.question = question;
  closeView.phase = "asking";
}

/// Take down `op`'s question; another operation's stays.
function clearQuestion(op: Op, endingLocal = false): void {
  if (op.question !== null && closeView.question?.serial === op.question) closeView.question = null;
  op.question = null;
  if (departedByHandoff) return;
  if (closeView.phase === "asking" && closeView.question === null) {
    closeView.phase = slot === null ? "idle" : "busy";
  }
  if (endingLocal) {
    if (slot === null && handoff === null) closeView.phase = "idle";
    closeView.recovery = [];
  }
}

// ---------------------------------------------------------------------------
// The host's standing, for the call sites.

/// A destructive step refused while the app has not confirmed the page: the
/// status line says so, and the registration is tried again.
export function refuseUnconfirmed(): string {
  closeView.status = UNCONFIRMED_SENTENCE;
  retryRegistration();
  return UNCONFIRMED_SENTENCE;
}

/// A phone or a standalone terminal host owns the whole close. Its command
/// asks the page about edits. A stay or an error keeps the page and tries
/// nothing else. Only a stay the person did not choose says why.
export async function requestHostWindowClose(): Promise<boolean> {
  if (closeHostMode() !== "preflight") {
    refuseUnconfirmed();
    return false;
  }
  retryRegistration();
  const result = await requestCloseWindow();
  if (result.ok) return true;
  if (result.reason !== "user_cancelled") closeView.status = `close kept: ${result.reason}`;
  return false;
}

/// The server's own discard or hide of this window: every copy flushed with
/// fenced lifetimes skipped, then the phone returns to Computers without
/// asking.
export async function returnToComputersForced(forced: ForcedComputersReturn): Promise<boolean> {
  flushEditsToRecovery();
  return returnMobileToComputersIfSupported(forced);
}

// ---------------------------------------------------------------------------
// Start.

let stopCallbacks: Array<() => void> = [];

/// Start the controller once, at the app's mount, after the root watch is
/// open (a replacement the host replays at registration is delivered to the
/// consumers installed by then). Installs both host event listeners, then
/// registers this document (`closePreflightRegistration.ts`). Returns the
/// teardown.
export function startClosePreflight(page: Window = window): () => void {
  if (documentId !== null) return stopClosePreflight;
  documentId = newUuid();
  registerCloseBarrier({
    frozenFor: () =>
      frozen !== null
        ? { operationId: frozen.operationId, documentId: documentId ?? "" }
        : discardingFor !== null
          ? { operationId: discardingFor, documentId: documentId ?? "" }
          : null,
    covers: isLifetimeFrozen,
  });
  const listen = (target: EventTarget, type: string, fn: (e: Event) => void) => {
    target.addEventListener(type, fn);
    stopCallbacks.push(() => target.removeEventListener(type, fn));
  };
  listen(page, CLOSE_PREFLIGHT_EVENT, onPreflight);
  listen(page, CLOSE_PREFLIGHT_FINALIZE_EVENT, onFinalize);
  listen(page, "pageshow", onPageShow);
  listen(page, "focus", () => retryRegistration());
  listen(page.document, "visibilitychange", () => {
    if (page.document.visibilityState === "visible") retryRegistration();
  });
  stopCallbacks.push(startRegistration(documentId));
  return stopClosePreflight;
}

function stopClosePreflight(): void {
  for (const stop of stopCallbacks.splice(0)) stop();
  registerCloseBarrier(null);
  documentId = null;
}

/// Test seam: forget every operation, receipt, freeze and registration.
/// Never called in production.
export function resetClosePreflightForTests(): void {
  stopClosePreflight();
  resetPageHoldsForTests();
  if (frozen !== null) {
    if (frozen.leaseTimer !== null) clearTimeout(frozen.leaseTimer);
    if (frozen.backstopTimer !== null) clearTimeout(frozen.backstopTimer);
    lowerCloseBarrier(frozen.op.id);
  }
  if (slot !== null) {
    if (slot.owner === "local") clearTimers(slot);
    lowerCloseBarrier(slot.id);
  }
  slot = null;
  frozen = null;
  for (const receipt of receipts.values()) if (receipt.timer !== null) clearTimeout(receipt.timer);
  receipts.clear();
  handoff = null;
  departedByHandoff = false;
  discardingFor = null;
  checking = false;
  probing = false;
  resetRegistrationForTests();
  setClosePreflightStanding("undeclared");
  closeView.phase = "idle";
  closeView.question = null;
  closeView.recovery = [];
  closeView.status = null;
}
