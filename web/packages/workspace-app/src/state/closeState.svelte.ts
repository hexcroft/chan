// What a close reads of the page now: which file tabs may lose text if the
// page went away, the tokens a report carries for its tabs, and whether every
// copy that would keep the text of the tabs at risk is stored. A pure reader:
// it stores no copy, sends no edit, holds no editor and writes no state. The
// close controller captures input, stores copies and waits on the live
// sessions first, then reads here.

import { isTauriDesktop, isTauriMobileShell } from "../api/desktop";
import { docSessionFor } from "./docSync.svelte";
import {
  copyFieldsOf,
  copyStatus,
  documentEditRevision,
  inputUncaptured,
  localEditRevision,
  type CopyFailure,
} from "./recoveryCopies.svelte";
import { sceneSessionForClose } from "./sceneSync.svelte";
import { currentIsIOS, currentOS } from "./shortcuts";
import {
  holdsGoneDraftText,
  holdsMissingFileText,
  holdsUncheckedFileText,
  isLocalUnflushed,
  layout,
  pumpedTabRisks,
  registerCloseRisk,
  saveInFlightOrFailed,
  tabLabel,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";

/// What a close acts on: every open file tab of the page (window and host
/// ops), or the named tab lifetimes (tab and pane ops).
export type CloseScope =
  | { kind: "page" }
  | { kind: "lifetimes"; lifetimes: readonly string[] };

/// Why a tab may lose text if the page went away now.
export type RiskReason =
  // The tab's own terms, whatever holds its text.
  /// Its text is not its saved text.
  | "unsaved-text"
  /// Its unsaved mark stands: a save was withheld for a push in doubt, and
  /// no write is known to hold the text since.
  | "unsaved-mark"
  /// Its file is missing and it holds text.
  | "missing-file"
  /// It is a draft whose file is gone, holding text of its own.
  | "gone-draft"
  /// A check of whether its file is there has not answered.
  | "unchecked-file"
  /// A save of it is out that can still write its text by a request of its
  /// own (a classic save past its live session's answer, a Save as new
  /// draft), or one failed over text not its saved text. A save that waits
  /// on the tab's live session is not one: the session's terms below say
  /// what it has not settled.
  | "save"
  /// A first attach asks the person which text to keep.
  | "first-attach"
  /// A push of its text whose outcome is not known.
  | "unresolved-push"
  /// With no live session for it: a change of this window's no file is
  /// known to hold.
  | "unflushed"
  /// Its editor holds input the last hold could not read.
  | "input"
  // A document's live session.
  /// An edit the server has not echoed.
  | "doc-unechoed"
  /// A batch given up for the server's text that can still land.
  | "doc-discard-fence"
  /// The server could not write the document.
  | "doc-write-error"
  /// The server holds a conflict with the disk.
  | "doc-conflict"
  /// A stale answer named an update the session has not heard.
  | "doc-stale-latch"
  /// A landed push not known written, and no exact echo after a durable
  /// `hello` on the current socket covers it.
  | "doc-disk-only"
  // A drawing's session.
  | "scene-push-in-flight"
  | "scene-queued"
  | "scene-unbound-claims"
  | "scene-app-state-claim"
  | "scene-own-push-unflushed"
  | "scene-pending-canvas"
  | "scene-released-answer-wait"
  | "scene-unflushed-handoff"
  // A pumped hub's replica and pump (`replicaRisks`).
  /// Updates the server has not confirmed, mapped-empty ones included.
  | "replica-queued"
  /// Input held unnumbered at the numbering limit.
  | "replica-held-input"
  /// A choice between this tab's text and the server's is open.
  | "replica-question"
  /// A reset, a poisoned state or a distrusted run waits for the server's
  /// snapshot.
  | "replica-reset"
  /// The pump stopped for good, or its tab left the path it was bound to.
  | "replica-stopped"
  /// The file is gone.
  | "replica-missing"
  /// The server could not record a push.
  | "replica-record-failure"
  /// The server could not write the document.
  | "replica-flush-error"
  /// The server holds a conflict with the disk.
  | "replica-conflict"
  /// A queued update cannot go out under the size budget.
  | "replica-size-block"
  /// Anything else the pump has not settled, such as a Save in flight.
  | "replica-unsettled";

/// The reasons a tab is at risk, but unread input. A tab whose text has not
/// arrived (its first load runs or failed) holds a placeholder, never text of
/// its own, so its text terms say nothing. A document with a live session
/// reads its push and first-attach terms from the session, whose exact echo
/// on a durable socket is the only proof that narrows them; the tab's
/// unsaved mark is never narrowed. A drawing has no such proof.
///
/// A tab a pump holds is read from its pump and its only-copy terms alone
/// (`pumpedTabRisks`): its saved text and marks are projections the pump
/// writes for older readers, and a fresh load's base is no risk.
function reasonsBesideInput(tab: FileTab): RiskReason[] {
  const pumped = pumpedTabRisks(tab);
  if (pumped !== null) return pumped;
  const out: RiskReason[] = [];
  if (tab.saved !== undefined) {
    if (tab.content !== tab.saved) out.push("unsaved-text");
    if (tab.unresolvedLiveSave === true) out.push("unsaved-mark");
    if (holdsMissingFileText(tab)) out.push("missing-file");
    if (holdsGoneDraftText(tab)) out.push("gone-draft");
    if (holdsUncheckedFileText(tab)) out.push("unchecked-file");
  }
  if (saveInFlightOrFailed(tab)) out.push("save");
  const doc = docSessionFor(tab.id);
  if (doc !== undefined) {
    const r = doc.closeReading();
    if (r.firstAttachChoice) out.push("first-attach");
    if (r.unresolved) out.push("unresolved-push");
    if (r.unechoed) out.push("doc-unechoed");
    if (r.discardFence) out.push("doc-discard-fence");
    if (r.writeError) out.push("doc-write-error");
    if (r.conflict) out.push("doc-conflict");
    if (r.staleLatch) out.push("doc-stale-latch");
    if (r.diskOnly && !r.diskOnlyNarrowable) out.push("doc-disk-only");
    return out;
  }
  if (tab.doc?.firstAttachChoice === true) out.push("first-attach");
  const scene = sceneSessionForClose(tab.id)?.closeReading();
  // A released drawing session no longer reads the tab's mark of a push in
  // doubt, so the tab's own mark is read beside it.
  if (tab.unresolvedLivePush === true || scene?.unresolved === true) out.push("unresolved-push");
  if (scene === undefined) {
    if (isLocalUnflushed(tab.id)) out.push("unflushed");
    return out;
  }
  if (scene.pushInFlight) out.push("scene-push-in-flight");
  if (scene.queued) out.push("scene-queued");
  if (scene.unboundClaims) out.push("scene-unbound-claims");
  if (scene.appStateClaim) out.push("scene-app-state-claim");
  if (scene.ownPushUnflushed) out.push("scene-own-push-unflushed");
  if (scene.pendingCanvas) out.push("scene-pending-canvas");
  if (scene.releasedAnswerWait) out.push("scene-released-answer-wait");
  if (scene.unflushedHandoff) out.push("scene-unflushed-handoff");
  return out;
}

/// The reasons behind `atRisk`, in a fixed order; empty exactly when
/// `atRisk` is false.
export function riskReasons(tab: FileTab): readonly RiskReason[] {
  const out = reasonsBesideInput(tab);
  if (inputUncaptured(tab.tabLifetimeId)) out.push("input");
  return out;
}

/// Whether the tab's text may be lost if this page went away now.
export function atRisk(tab: FileTab): boolean {
  return riskReasons(tab).length > 0;
}

// The registry's copy protection covers every tab at risk, or Keep could
// never be proved for one. The registry counts unread input itself, so it
// takes the reasons but that one.
registerCloseRisk((tab) => reasonsBesideInput(tab).length > 0);

/// The wire token of one file tab.
export interface TabToken {
  tabId: string;
  tabLifetimeId: string;
  localEditRevision: number;
  /// `atRisk` of the tab.
  needsCopy: boolean;
  /// The registry's copy fields of the tab's lifetime (`copyFieldsOf`): its
  /// copy id, the key whose proof names the tab's text now, and the
  /// generation of its latest proved write; null, null and 0 before its
  /// lifetime starts here.
  copyId: string | null;
  storageKey: string | null;
  revision: number;
}

export interface CloseReading {
  documentEditRevision: number;
  /// Every open file tab in scope, in layout order.
  tabs: TabToken[];
  /// Lifetimes of the at-risk tabs in scope, sorted.
  atRisk: string[];
  /// [tabLifetimeId, localEditRevision] for every file tab in scope, sorted
  /// by lifetime.
  localRevisions: Array<[string, number]>;
  /// Display names of the at-risk tabs, in layout order.
  tabNames: string[];
  /// Count of tokens with `needsCopy` true.
  unconfirmedCount: number;
  /// Every at-risk target's copy reads `stored` now.
  proof: boolean;
  /// At-risk targets without stored proof, in layout order, with the
  /// registry's failure: "input" where input is uncaptured, "error" where the
  /// registry names none.
  proofFailures: Array<{ lifetime: string; failure: CopyFailure }>;
  /// `keepPolicy` of the current platform.
  policy: boolean;
  /// `proof` and `policy`.
  allCopiesStored: boolean;
  /// The distinct failures of `proofFailures`, as the registry names them,
  /// in their order: the host renders these words in its sentence that the
  /// copies could not be saved. Empty whenever `proof` is true, also where
  /// the policy alone withholds Keep, so no failure is claimed that did not
  /// happen.
  copyFailureReasons: string[];
}

/// Every file tab the layout holds, in layout order: the panes as the
/// splits order them (a split's first child, then its second), each pane's
/// first side then its second, each in strip order. A pane the splits do not
/// reach comes after them, so the reading holds every tab the registry
/// counts as open.
function fileTabsInLayoutOrder(): FileTab[] {
  const leaves: LeafNode[] = [];
  const reached = new Set<string>();
  const walk = (id: string): void => {
    const node = layout.nodes[id];
    if (node === undefined) return;
    if (node.kind === "leaf") {
      leaves.push(node);
      reached.add(node.id);
      return;
    }
    walk(node.a);
    walk(node.b);
  };
  walk(layout.rootId);
  for (const node of Object.values(layout.nodes)) {
    if (node.kind === "leaf" && !reached.has(node.id)) leaves.push(node);
  }
  const out: FileTab[] = [];
  for (const leaf of leaves) {
    for (const tab of [...leaf.tabs, ...(leaf.bTabs ?? [])]) if (tab.kind === "file") out.push(tab);
  }
  return out;
}

/// Reads the scope now. No side effects: a token's copy fields are read as
/// they stand, never through a discard's read, so a reading between that
/// read and its commit leaves the commit as it was.
export function readClose(scope: CloseScope): CloseReading {
  const wanted = scope.kind === "lifetimes" ? new Set(scope.lifetimes) : null;
  const inScope = fileTabsInLayoutOrder().filter((tab) => wanted === null || wanted.has(tab.tabLifetimeId));
  const tabs: TabToken[] = [];
  const risky: FileTab[] = [];
  for (const tab of inScope) {
    const needs = atRisk(tab);
    if (needs) risky.push(tab);
    tabs.push({
      tabId: tab.id,
      tabLifetimeId: tab.tabLifetimeId,
      localEditRevision: localEditRevision(tab.tabLifetimeId),
      needsCopy: needs,
      ...copyFieldsOf(tab.tabLifetimeId),
    });
  }
  const proofFailures: CloseReading["proofFailures"] = [];
  for (const tab of risky) {
    const status = copyStatus(tab.tabLifetimeId);
    if (!status.stored) proofFailures.push({ lifetime: tab.tabLifetimeId, failure: status.failure ?? "error" });
  }
  const proof = proofFailures.length === 0;
  const policy = keepPolicy(currentKeepPlatform());
  return {
    documentEditRevision: documentEditRevision(),
    tabs,
    atRisk: risky.map((tab) => tab.tabLifetimeId).sort(),
    localRevisions: tabs
      .map((token): [string, number] => [token.tabLifetimeId, token.localEditRevision])
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)),
    tabNames: risky.map((tab) => tabLabel(tab)),
    unconfirmedCount: tabs.filter((token) => token.needsCopy).length,
    proof,
    proofFailures,
    policy,
    allCopiesStored: proof && policy,
    copyFailureReasons: [...new Set(proofFailures.map((f) => f.failure))],
  };
}

/// The shells the page can tell apart: a browser, chan-desktop by its
/// operating system's webview (WKWebView, WebView2, WebKitGTK), and the
/// phone apps by theirs (iOS and iPadOS WKWebView, the Android WebView).
export type KeepPlatform =
  | "browser"
  | "desktop-macos"
  | "desktop-windows"
  | "desktop-linux"
  | "mobile-ios"
  | "mobile-android";

/// Whether each shell offers "Keep on this device and close", apart from the
/// proof that the copies are stored: on for every shell.
const KEEP_POLICY: Readonly<Record<KeepPlatform, boolean>> = Object.freeze({
  browser: true,
  "desktop-macos": true,
  "desktop-windows": true,
  "desktop-linux": true,
  "mobile-ios": true,
  "mobile-android": true,
});

let keepPolicyOverride: Partial<Record<KeepPlatform, boolean>> | null = null;

/// Whether `platform` offers "Keep on this device and close".
export function keepPolicy(platform: KeepPlatform): boolean {
  return keepPolicyOverride?.[platform] ?? KEEP_POLICY[platform];
}

/// Test seam: answers `keepPolicy` from `table` where it names the platform
/// (null: the shipped table alone). Never called in production.
export function setKeepPolicyForTests(table: Partial<Record<KeepPlatform, boolean>> | null): void {
  keepPolicyOverride = table;
}

/// The shell this page runs in.
export function currentKeepPlatform(): KeepPlatform {
  if (!isTauriDesktop()) return "browser";
  if (isTauriMobileShell()) return currentIsIOS() ? "mobile-ios" : "mobile-android";
  const os = currentOS();
  if (os === "mac") return "desktop-macos";
  if (os === "windows") return "desktop-windows";
  return "desktop-linux";
}
