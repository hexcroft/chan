/// Synchronous hooks around `reloadWindow()`.
///
/// Pre-recovery hooks run before awaiting `mobile_recover_connection` and must
/// stay non-destructive (such as flushing unsaved editor recovery buffers to
/// localStorage so they survive if recovery hangs). Departure hooks run only at
/// the actual reload boundary once recovery has succeeded and the page is
/// leaving (never when recovery refuses), because native WebView reloads on
/// mobile do not reliably fire `beforeunload` or `pagehide`. Kept-page hooks
/// run when the page stays after the departure hooks ran (the host refused
/// the reload or kept the page, or the page's edits were not proved kept),
/// so what a departure hook wrote only for the next page load can be taken
/// back. Edit proofs run after the departure hooks of a reload that may not
/// cost a tab its text, and say why the page must stay.

const preRecoveryFlushHooks = new Set<() => void>();
const beforeReloadHooks = new Set<() => void>();
const reloadKeptPageHooks = new Set<() => void>();
const reloadEditProofs = new Set<() => string | null>();

export function registerPreRecoveryFlushHook(hook: () => void): () => void {
  preRecoveryFlushHooks.add(hook);
  return () => {
    preRecoveryFlushHooks.delete(hook);
  };
}

export function runPreRecoveryFlushHooks(): void {
  for (const hook of preRecoveryFlushHooks) {
    try {
      hook();
    } catch (err) {
      console.error("[chan] pre-recovery flush hook failed", err);
    }
  }
}

export function registerBeforeReloadHook(hook: () => void): () => void {
  beforeReloadHooks.add(hook);
  return () => {
    beforeReloadHooks.delete(hook);
  };
}

export function runBeforeReloadHooks(): void {
  for (const hook of beforeReloadHooks) {
    try {
      hook();
    } catch (err) {
      console.error("[chan] pre-reload departure hook failed", err);
    }
  }
}

export function registerReloadKeptPageHook(hook: () => void): () => void {
  reloadKeptPageHooks.add(hook);
  return () => {
    reloadKeptPageHooks.delete(hook);
  };
}

export function runReloadKeptPageHooks(): void {
  for (const hook of reloadKeptPageHooks) {
    try {
      hook();
    } catch (err) {
      console.error("[chan] reload kept-page hook failed", err);
    }
  }
}

/// Register what proves, once the departure hooks ran, that a reload loses
/// no edit: null when every open tab's edits are kept for the next page
/// load, or the reason one is not.
export function registerReloadEditProof(proof: () => string | null): () => void {
  reloadEditProofs.add(proof);
  return () => {
    reloadEditProofs.delete(proof);
  };
}

/// Why a reload would lose edits, or null when every registered proof holds.
/// A proof that throws has proved nothing, so its failure is a reason too.
export function unprovedReloadEdits(): string | null {
  for (const proof of reloadEditProofs) {
    try {
      const reason = proof();
      if (reason !== null) return reason;
    } catch (err) {
      console.error("[chan] reload edit proof failed", err);
      return "unsaved edits could not be checked";
    }
  }
  return null;
}
