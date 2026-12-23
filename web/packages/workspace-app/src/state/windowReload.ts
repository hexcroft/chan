// Register the synchronous pre-recovery editor flush and reload-boundary
// departure hooks once on import, so reload entry points opt in without
// pulling store modules into `api/desktop.ts`.

import {
  registerBeforeReloadHook,
  registerPreRecoveryFlushHook,
  registerReloadEditProof,
  registerReloadKeptPageHook,
} from "../api/reloadHooks";
import { setWindowDiscardedReader } from "../api/windowDiscard";
import {
  COPY_FAILURE_SENTENCES,
  releaseReloadReservations,
  reserveCopiesForReload,
  storeAllCopiesNow,
} from "./recoveryCopies.svelte";
import {
  flushSessionSaveOnExit,
  isWindowDiscardedByLibrary,
  persistLayoutToHash,
} from "./store.svelte";
import { flushEditsBeforeLeave, openFileTabs, tabInputAtRisk } from "./tabs.svelte";

function discardedByLibrary(): boolean {
  return typeof isWindowDiscardedByLibrary === "function" && isWindowDiscardedByLibrary();
}

setWindowDiscardedReader(discardedByLibrary);

registerPreRecoveryFlushHook(() => {
  if (discardedByLibrary()) return;
  flushEditsBeforeLeave();
});

// Registered separately in departure order so a throw in one step cannot skip
// the remaining steps or block reloadWindow().
registerBeforeReloadHook(() => {
  if (discardedByLibrary()) return;
  flushEditsBeforeLeave();
});

// After the flush, which stores the copies: the reservation names the copy
// ids the page holds then, so this window's next page load takes them
// before a window showing the same file is handed them.
registerBeforeReloadHook(() => {
  if (discardedByLibrary()) return;
  reserveCopiesForReload();
});

registerBeforeReloadHook(() => {
  if (discardedByLibrary()) return;
  persistLayoutToHash({ exiting: true });
});

registerBeforeReloadHook(() => {
  if (discardedByLibrary()) return;
  flushSessionSaveOnExit();
});

// The page stays after its departure hooks ran: it holds its copy ids
// still, and a reservation left standing would delay the copies' offer to
// another window if the person closed this one right after.
registerReloadKeptPageHook(() => {
  releaseReloadReservations();
});

// The proof a reload nobody chose needs before the page goes: after the
// departure flush, every tab that may hold text no other place keeps has a
// recovery copy that matches it, read back from storage, and no editor
// holds input its tab's text lacks, as a close that keeps the tab's text on
// the device requires. The reservations are no part of it: a copy that is
// stored and not reserved is still recovered.
registerReloadEditProof(() => {
  const failure =
    storeAllCopiesNow().failures[0]?.failure ?? (openFileTabs().some((t) => tabInputAtRisk(t.id)) ? "input" : undefined);
  return failure === undefined ? null : `unsaved edits would be lost. ${COPY_FAILURE_SENTENCES[failure]}`;
});

/// The departure steps of a reload the host asked this page about: the
/// page's recovery copies reserved for its next load (the operation's
/// checks stored them), the layout hash written for the reload and the
/// session's save, and never an edit's send, since the page is frozen for
/// the host's operation and what leaves with its edits is that operation's
/// to decide. The close
/// controller runs them once, inside the host's freeze for that reload,
/// after its checks have passed and before it answers. A page registered
/// with the host runs nothing before `reload_window` itself
/// (`reloadWindow` in `api/desktop.ts`), so these are its only departure
/// steps. Each step runs on its own: a throw in one is logged and cannot
/// skip the next or the answer.
export function runReloadDepartureSteps(): void {
  if (discardedByLibrary()) return;
  try {
    reserveCopiesForReload();
  } catch (err) {
    console.error("[chan] reload departure: reserving the recovery copies failed", err);
  }
  try {
    persistLayoutToHash({ exiting: true });
  } catch (err) {
    console.error("[chan] reload departure: writing the layout hash failed", err);
  }
  try {
    flushSessionSaveOnExit();
  } catch (err) {
    console.error("[chan] reload departure: saving the session failed", err);
  }
}
