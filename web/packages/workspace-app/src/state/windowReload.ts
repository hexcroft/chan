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
