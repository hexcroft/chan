// Wall-clock-gap sleep/wake detector and shared resume-wake listener bundle.
//
// Desktop WKWebView can hold a window "visible" across a sleep (so only a
// wall-clock gap catches it), while mobile iOS/Android WebViews fire
// `visibilitychange` (`hidden` -> `visible`), persisted `pageshow`, or
// `online` on short background/resume cycles well below `WAKE_GAP_MS`.
//
// A page the browser froze (Page Lifecycle) hears `freeze` at its document, runs no timers while frozen and hears `resume` there as it thaws, however short the freeze; the browser may end the page's sockets then. A thaw from a hidden freeze can fire `visibilitychange` before `resume`.

export interface WakeGapOptions {
  /** How often to sample the wall clock. */
  probeMs?: number;
  /** A gap beyond this (several missed ticks) is a wake. */
  gapMs?: number;
  /** Coalesce burst signals belonging to one wake within this window. */
  coalesceMs?: number;
  /** Wall-clock source. Defaults to `Date.now`; injectable for tests. */
  now?: () => number;
}

export const WAKE_PROBE_MS = 2000;
export const WAKE_GAP_MS = 6000;
export const WAKE_COALESCE_MS = 250;

/** Why a resume wake fired: a wall-clock gap between two probe ticks, a return to visible, a persisted `pageshow`, a return online, or a thaw from a freeze (`resume` at the document, or whichever signal is the first after a `freeze`). A burst of signals coalesced into one wake carries the first signal's reason. */
export type WakeReason = "gap" | "visible" | "pageshow" | "online" | "resume";

/** Call `onWake()` once per detected wall-clock jump greater than `gapMs`. */
export function installWakeGapDetector(
  onWake: () => void,
  options: WakeGapOptions = {},
): () => void {
  const probeMs = options.probeMs ?? WAKE_PROBE_MS;
  const gapMs = options.gapMs ?? WAKE_GAP_MS;
  const now = options.now ?? (() => Date.now());

  let last = now();
  const timer = setInterval(() => {
    const t = now();
    const gap = t - last;
    last = t;
    if (gap > gapMs) onWake();
  }, probeMs);

  return () => clearInterval(timer);
}

function createResumeWakeDetector(
  onWake: (reason: WakeReason) => void,
  options: WakeGapOptions,
): () => void {
  const probeMs = options.probeMs ?? WAKE_PROBE_MS;
  const gapMs = options.gapMs ?? WAKE_GAP_MS;
  const coalesceMs = options.coalesceMs ?? WAKE_COALESCE_MS;
  const now = options.now ?? (() => Date.now());

  let lastSample = now();
  let lastWakeAt = Number.NEGATIVE_INFINITY;
  // A `freeze` was heard and no wake has followed it yet.
  let frozen = false;

  const triggerWake = (reason: WakeReason, resetSample: boolean): void => {
    const t = now();
    if (resetSample) lastSample = t;
    const sinceLast = t - lastWakeAt;
    // A negative delta means the wall clock stepped backwards: treat as not recent.
    if (sinceLast >= 0 && sinceLast < coalesceMs) return;
    lastWakeAt = t;
    // The first wake after a freeze is the thaw, whichever signal brings it, so its subscribers hear the suspension even when `visibilitychange` beats `resume`.
    const thaw = frozen;
    frozen = false;
    onWake(thaw ? "resume" : reason);
  };

  const timer = setInterval(() => {
    const t = now();
    const gap = t - lastSample;
    lastSample = t;
    if (gap > gapMs) triggerWake("gap", false);
  }, probeMs);

  const disposeTimer = (): void => clearInterval(timer);
  if (typeof document === "undefined" || typeof window === "undefined") {
    return disposeTimer;
  }

  let wasHidden = document.visibilityState === "hidden";
  const onVisibility = (): void => {
    if (document.visibilityState === "hidden") {
      wasHidden = true;
      return;
    }
    if (document.visibilityState === "visible" && wasHidden) {
      wasHidden = false;
      triggerWake("visible", true);
    }
  };
  const onPageshow = (event: Event): void => {
    if ((event as PageTransitionEvent).persisted) triggerWake("pageshow", true);
  };
  const onOnline = (): void => {
    triggerWake("online", true);
  };
  // A frozen page's interval did not tick, so the thaw resets the sample: the next tick would otherwise read the frozen spell as a second wake.
  const onResume = (): void => {
    triggerWake("resume", true);
  };
  // A thaw is a new wake however soon after the last one it comes, so a freeze ends that wake's coalescing window: only the signals of one thaw are a burst.
  const onFreeze = (): void => {
    lastWakeAt = Number.NEGATIVE_INFINITY;
    frozen = true;
  };

  document.addEventListener("visibilitychange", onVisibility);
  // The browser fires `freeze` and `resume` at the document, without bubbling, so a window listener never hears them.
  document.addEventListener("freeze", onFreeze);
  document.addEventListener("resume", onResume);
  window.addEventListener("pageshow", onPageshow);
  window.addEventListener("online", onOnline);
  return () => {
    disposeTimer();
    document.removeEventListener("visibilitychange", onVisibility);
    document.removeEventListener("freeze", onFreeze);
    document.removeEventListener("resume", onResume);
    window.removeEventListener("pageshow", onPageshow);
    window.removeEventListener("online", onOnline);
  };
}

// Shared detector for default-option callers (doc/scene/root/launcher watches)
// so many mounted sessions share one 2 s interval and one set of DOM listeners.
const sharedResumeListeners = new Set<(reason: WakeReason) => void>();
let disposeSharedResume: (() => void) | null = null;

function notifySharedResume(reason: WakeReason): void {
  for (const cb of [...sharedResumeListeners]) {
    if (sharedResumeListeners.has(cb)) {
      try {
        cb(reason);
      } catch (err) {
        console.error("[chan] resume wake listener failed", err);
      }
    }
  }
}

/** Call `onWake(reason)` once per resume of a suspended, backgrounded or frozen page: a wall-clock jump, a `hidden` -> `visible` transition, a persisted `pageshow`, the browser returning `online`, or a thaw from a Page Lifecycle freeze (`resume` at the document). Plain focus changes while already visible do not trigger it.
 *  Burst signals belonging to one wake are coalesced into the first one's wake, and every event-driven wake resets the wall-clock gap sample so the delayed interval tick does not fire a second time. A `freeze` at the document starts a new wake: the first signal after it, whichever it is, wakes with the reason `"resume"`, and the rest of that thaw's signals coalesce into it. Default-option callers share a single underlying detector and timer, and each hears every wake's reason. */
export function installResumeWakeListeners(
  onWake: (reason: WakeReason) => void,
  options: WakeGapOptions = {},
): () => void {
  const usesDefaults =
    options.probeMs === undefined &&
    options.gapMs === undefined &&
    options.coalesceMs === undefined &&
    options.now === undefined;
  if (!usesDefaults) {
    return createResumeWakeDetector(onWake, options);
  }
  sharedResumeListeners.add(onWake);
  if (disposeSharedResume === null) {
    disposeSharedResume = createResumeWakeDetector(notifySharedResume, {});
  }
  return () => {
    sharedResumeListeners.delete(onWake);
    if (!sharedResumeListeners.size && disposeSharedResume) {
      const dispose = disposeSharedResume;
      disposeSharedResume = null;
      dispose();
    }
  };
}
