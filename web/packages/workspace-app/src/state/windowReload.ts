// Register the synchronous pre-recovery editor flush and reload-boundary
// departure hooks once on import, so reload entry points opt in without
// pulling store modules into `api/desktop.ts`.

import {
  registerBeforeReloadHook,
  registerPreRecoveryFlushHook,
} from "../api/reloadHooks";
import { setWindowDiscardedReader } from "../api/windowDiscard";
import {
  flushSessionSaveOnExit,
  isWindowDiscardedByLibrary,
  persistLayoutToHash,
} from "./store.svelte";
import { flushEditsBeforeLeave } from "./tabs.svelte";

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

registerBeforeReloadHook(() => {
  if (discardedByLibrary()) return;
  persistLayoutToHash({ exiting: true });
});

registerBeforeReloadHook(() => {
  if (discardedByLibrary()) return;
  flushSessionSaveOnExit();
});

/// The departure steps of a reload the host asked this page about: the
/// layout hash written for the reload and the session's save, and never an
/// edit's send, since the page is frozen for the host's operation and what
/// leaves with its edits is that operation's to decide. The close
/// controller runs them once, inside the host's freeze for that reload,
/// after its checks have passed and before it answers. A page registered
/// with the host runs nothing before `reload_window` itself
/// (`reloadWindow` in `api/desktop.ts`), so these are its only departure
/// steps. Each step runs on its own: a throw in one is logged and cannot
/// skip the next or the answer.
export function runReloadDepartureSteps(): void {
  if (discardedByLibrary()) return;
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
