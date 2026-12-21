// The page's standing with the host's close preflight: its registration, and
// the replay of transport replacements every registration answer carries.
//
// A page takes an older app's paths only on positive evidence: the app's
// vocabulary was read and lacks `close_preflight_register`. A read or a
// registration that fails leaves the page indeterminate; it is tried again
// (on focus, on becoming visible, on a close the person starts, at most once
// a second), and meanwhile the page takes no destructive step on its own.
//
// The page's recovery listener has two facts kept apart: that it is
// installed on the host's event bridge, and that the host has accepted a
// registration saying so. Only the second ends the page's part: until then
// the host replays no replacement to the page, so a ready registration that
// failed is sent again on the same occasions, and an acknowledgement counts
// only when it rode a registration that said the listener was ready, which
// is the only kind the host credits.
//
// Every registration answer is consumed. A replacement generation the page
// has not acknowledged is delivered to every transport consumer (the
// document and drawing sessions and the watches, through
// `api/mobileRecovery.ts`), and acknowledged to the host only once all of
// them took it, which the fan-out reports, so a consumer that threw is owed
// the replacement again and the host hears nothing until it took it.

import {
  closePreflightStanding,
  hasTauriEventBridge,
  isTauriDesktop,
  registerClosePreflight,
  setClosePreflightStanding,
  type ClosePreflightRegistration,
} from "../api/desktop";
import {
  consumedReplacementGeneration,
  deliverTransportReplacement,
  listenForTransportReplacement,
  onReplacementGenerationConsumed,
} from "../api/mobileRecovery";
import { closePreflightSupport, hostVocabulary } from "../api/nativeVocabulary";

/// A failed vocabulary read or registration is tried again at most this
/// often.
export const REGISTRATION_RETRY_MS = 1_000;

/// How the page may close against its host:
/// - `browser`: there is no app; the page's own paths apply;
/// - `legacy`: the app's vocabulary was read and has no preflight, so the
///   older app's paths apply;
/// - `preflight`: the app accepted this page's registration, so every close
///   goes through it;
/// - `indeterminate`: the page could not learn which (a failed read or
///   registration, or one not made yet), and takes no destructive step on
///   its own.
export type CloseHostMode = "browser" | "legacy" | "preflight" | "indeterminate";

export function closeHostMode(): CloseHostMode {
  if (!isTauriDesktop()) return "browser";
  if (closePreflightStanding() === "registered") return "preflight";
  return closePreflightSupport() === "legacy" ? "legacy" : "indeterminate";
}

/// Whether a close or a hide of this window may change the server before the
/// host's preflight asked the page: only in a browser or on an older app.
export function mayMutateServerBeforeHost(): boolean {
  const mode = closeHostMode();
  return mode === "browser" || mode === "legacy";
}

let documentId: string | null = null;
/// The strict recovery listener is installed on the host's event bridge.
let listenerInstalled = false;
/// The host accepted a registration that said the listener is ready.
let listenerReported = false;
let lastAttempt = Number.NEGATIVE_INFINITY;
let attempt: Promise<void> | null = null;
/// The highest replacement generation the host has heard this page take.
let ackedGeneration = 0;
let acking: number | null = null;
let stopConsumed: (() => void) | null = null;

/// Register `id` with the host: read the vocabulary, register, then (where
/// the page has an event bridge) install the strict transport recovery
/// listener and register again saying it is ready. The caller installs its
/// host event listeners first. Returns the teardown.
export function startRegistration(id: string): () => void {
  documentId = id;
  stopConsumed?.();
  stopConsumed = onReplacementGenerationConsumed((generation) => void acknowledge(generation));
  if (isTauriDesktop()) void establish();
  return stopRegistration;
}

function stopRegistration(): void {
  stopConsumed?.();
  stopConsumed = null;
  documentId = null;
}

/// Try again, at most once per `REGISTRATION_RETRY_MS`, while the standing
/// is indeterminate, the host has not heard that the registered page's
/// recovery listener is ready, or an acknowledgement's answer was lost. The
/// listener's report goes first: the host credits no acknowledgement before
/// it, and its answer replays the replacement an acknowledgement would name.
export function retryRegistration(): void {
  if (documentId === null || attempt !== null || !isTauriDesktop()) return;
  if (Date.now() - lastAttempt < REGISTRATION_RETRY_MS) return;
  const standing = closePreflightStanding();
  if (standing === "registered") {
    if (!needsListener()) {
      const owed = consumedReplacementGeneration();
      if (owed <= ackedGeneration) return;
      lastAttempt = Date.now();
      void acknowledge(owed);
      return;
    }
  } else if (standing !== "indeterminate") {
    return;
  }
  void establish();
}

/// Whether the host is still to hear that the recovery listener is ready,
/// on a page that has an event bridge to install it on.
function needsListener(): boolean {
  return !listenerReported && hasTauriEventBridge();
}

function establish(): Promise<void> {
  lastAttempt = Date.now();
  const id = documentId;
  const run = (async () => {
    const vocabulary = await hostVocabulary();
    if (documentId !== id) return;
    if (vocabulary === null) {
      setClosePreflightStanding("indeterminate", retryRegistration);
      return;
    }
    if (!vocabulary.has("close_preflight_register")) {
      setClosePreflightStanding("undeclared");
      return;
    }
    if (closePreflightStanding() !== "registered" && !(await register(undefined))) return;
    if (!needsListener()) return;
    if (!listenerInstalled) {
      try {
        await listenForTransportReplacement();
      } catch (err) {
        console.warn("[chan] close preflight: the transport recovery listener failed", err);
        return;
      }
      if (documentId !== id) return;
      listenerInstalled = true;
    }
    await register(undefined);
  })().finally(() => {
    attempt = null;
  });
  attempt = run;
  return run;
}

/// One registration, its answer consumed. It says the listener is ready
/// exactly when the listener is installed, and only its success makes that
/// heard. False when it failed: the standing is then indeterminate unless
/// the page is already registered, which a later refusal does not undo. An
/// acknowledgement is counted as heard only on a registration that said the
/// listener was ready: the host drops one that comes before.
async function register(acknowledged: number | undefined): Promise<boolean> {
  const id = documentId;
  if (id === null) return false;
  const ready = listenerInstalled;
  let answer: ClosePreflightRegistration;
  try {
    answer = await registerClosePreflight({
      documentId: id,
      recoveryListenerReady: ready,
      ...(acknowledged === undefined ? {} : { acknowledgedReplacementGeneration: acknowledged }),
    });
  } catch (err) {
    console.warn("[chan] close preflight: registration failed", err);
    if (closePreflightStanding() !== "registered") setClosePreflightStanding("indeterminate", retryRegistration);
    return false;
  }
  if (documentId !== id) return false;
  if (ready) {
    listenerReported = true;
    if (acknowledged !== undefined) ackedGeneration = Math.max(ackedGeneration, acknowledged);
  }
  consumeRegistration(answer);
  return true;
}

/// A generation above the acknowledged one goes to every consumer, and is
/// acknowledged once all took it (now, or when the fan-out finishes its
/// retries). Generation 0 and a null generation name no replacement.
function consumeRegistration(answer: ClosePreflightRegistration): void {
  const generation = answer.replacementGeneration;
  if (generation === null || generation <= ackedGeneration) return;
  if (deliverTransportReplacement(generation)) void acknowledge(generation);
}

async function acknowledge(generation: number): Promise<void> {
  if (generation <= ackedGeneration || closePreflightStanding() !== "registered") return;
  if (acking !== null && acking >= generation) return;
  acking = generation;
  try {
    await register(generation);
  } finally {
    if (acking === generation) acking = null;
  }
}

/// Test seam: forget the registration and its generations. Never called in
/// production.
export function resetRegistrationForTests(): void {
  stopRegistration();
  listenerInstalled = false;
  listenerReported = false;
  lastAttempt = Number.NEGATIVE_INFINITY;
  attempt = null;
  ackedGeneration = 0;
  acking = null;
}
