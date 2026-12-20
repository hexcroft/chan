// Shared fan-out for native mobile recovery events indicating that a listener
// or WireGuard tunnel backing THIS page was actually replaced. Keeps one Tauri
// event listener regardless of how many doc, scene, and root watches are open,
// with no static import edge from `api/transport.ts` back to `api/desktop.ts`.
//
// A host that numbers its replacements names each one by a generation. The
// page consumes a generation once every consumer has taken it: each consumer
// keeps its own record, a consumer that throws stays owed and is tried again
// alone, and the consumed generation moves (so the page may acknowledge it to
// the host) only when none is owed. A host of the previous release names no
// generation; its replacements are told apart by their sequence and are
// delivered the same way, with nothing to acknowledge.

export interface MobileRecoveryStatePayload {
  phase?: "connecting" | "retrying" | "listeners-ready" | "ready" | string;
  sequence?: number;
  affectsCurrentPage?: boolean;
  gatewayId?: string | null;
  error?: string | null;
  replaced?: boolean;
  /// The host's count of the replacements backing this page, on a `ready`
  /// that says one happened. Null or absent from a host that counts none.
  replacementGeneration?: number | null;
}

/// Installs the handler on the host's event bridge and resolves with its
/// unlisten, or with null when the page has no event bridge to install it
/// on: nothing was installed, and nothing may be taken for a listener.
type RecoveryEventBridge = (
  handler: (payload: MobileRecoveryStatePayload) => void,
) => Promise<(() => void) | null>;

/// A consumer of replacements and whether a replacement is still owed to it:
/// set for every consumer when one arrives, cleared once its callback returned.
type Consumer = { cb: () => void; owed: boolean };

/// The first wait before a consumer that threw is tried again, doubled per
/// try up to the cap.
const REDELIVER_MIN_MS = 500;
const REDELIVER_MAX_MS = 8_000;

const consumers = new Set<Consumer>();
const consumedListeners = new Set<(generation: number) => void>();
let bridge: RecoveryEventBridge | null = null;
let unlisten: (() => void) | null = null;
let attaching: Promise<void> | null = null;
let listenEpoch = 0;
/// Whether the page's controller asked for the listener to stay installed
/// whatever the consumers (`listenForTransportReplacement`).
let listenerPinned = false;
let attachFailureLogged = false;
let lastPageSequence = Number.NEGATIVE_INFINITY;
/// The highest generation asked for and the highest every consumer took.
/// Page-lifetime: a listener that comes and goes keeps them.
let requestedGeneration = 0;
let consumedGeneration = 0;
let redeliverTimer: ReturnType<typeof setTimeout> | null = null;
let redeliverMs = REDELIVER_MIN_MS;

function validGeneration(g: unknown): g is number {
  return typeof g === "number" && Number.isSafeInteger(g) && g >= 0;
}

function dispatch(payload: MobileRecoveryStatePayload): void {
  if (payload?.affectsCurrentPage !== true) return;
  const generation = payload.replacementGeneration;
  const hasSequence = typeof payload.sequence === "number" && Number.isFinite(payload.sequence);
  if (validGeneration(generation)) {
    // A counted replacement is judged by its generation alone: a replay of
    // the same one, live or answered at a registration, is a duplicate
    // whatever sequence it rides.
    if (hasSequence) lastPageSequence = Math.max(lastPageSequence, payload.sequence!);
    if (payload.phase === "ready" && payload.replaced === true) deliverTransportReplacement(generation);
    return;
  }
  if (hasSequence) {
    if (payload.sequence! <= lastPageSequence) return;
    lastPageSequence = payload.sequence!;
  }
  if (payload.phase === "ready" && payload.replaced === true) {
    for (const c of consumers) c.owed = true;
    deliverOwed();
  }
}

/// Run every owed consumer once. One that throws stays owed and the others
/// are not run again for it; with none owed, the generation asked for is
/// consumed and its listeners told.
function deliverOwed(): void {
  for (const c of [...consumers]) {
    if (!c.owed || !consumers.has(c)) continue;
    try {
      c.cb();
      c.owed = false;
    } catch (err) {
      console.error("[chan] mobile transport replacement consumer failed; it is tried again", err);
    }
  }
  settleDeliveries();
}

/// Consume the generation asked for once no consumer is owed, or arm the
/// retry of the owed ones.
function settleDeliveries(): void {
  let owed = false;
  for (const c of consumers) if (c.owed) owed = true;
  if (owed) {
    if (redeliverTimer === null) {
      const delay = redeliverMs;
      redeliverMs = Math.min(redeliverMs * 2, REDELIVER_MAX_MS);
      redeliverTimer = setTimeout(() => {
        redeliverTimer = null;
        deliverOwed();
      }, delay);
    }
    return;
  }
  if (redeliverTimer !== null) clearTimeout(redeliverTimer);
  redeliverTimer = null;
  redeliverMs = REDELIVER_MIN_MS;
  if (requestedGeneration <= consumedGeneration) return;
  consumedGeneration = requestedGeneration;
  for (const cb of [...consumedListeners]) {
    try {
      cb(consumedGeneration);
    } catch (err) {
      console.error("[chan] mobile transport replacement acknowledgement failed", err);
    }
  }
}

/// Deliver replacement `generation` to every consumer that has not taken it.
/// True once every consumer has taken it, now or before: the page may then
/// acknowledge it to the host. A generation at or below the consumed one is
/// a duplicate and runs nothing, so an acknowledgement whose reply was lost
/// can be sent again. One still owed to some consumer tries those again only.
export function deliverTransportReplacement(generation: number): boolean {
  if (!validGeneration(generation)) return false;
  if (generation <= consumedGeneration) return true;
  if (generation > requestedGeneration) {
    requestedGeneration = generation;
    for (const c of consumers) c.owed = true;
  }
  deliverOwed();
  return consumedGeneration >= generation;
}

/// The highest replacement generation every consumer has taken; 0 before
/// any.
export function consumedReplacementGeneration(): number {
  return consumedGeneration;
}

/// Hear each generation as it is consumed, which is when the page may
/// acknowledge it to the host.
export function onReplacementGenerationConsumed(cb: (generation: number) => void): () => void {
  consumedListeners.add(cb);
  return () => {
    consumedListeners.delete(cb);
  };
}

function stopListening(): void {
  listenEpoch += 1;
  attaching = null;
  lastPageSequence = Number.NEGATIVE_INFINITY;
  const dispose = unlisten;
  unlisten = null;
  dispose?.();
}

function wanted(): boolean {
  return listenerPinned || consumers.size > 0;
}

/// Ask `useBridge` for the listener. A registered bridge is asked in the
/// caller's own task, so an event the host sends right after is heard.
function listenWith(useBridge: RecoveryEventBridge): Promise<(() => void) | null> {
  try {
    return useBridge(dispatch);
  } catch (err) {
    return Promise.reject(err);
  }
}

function loadBridge(): Promise<RecoveryEventBridge> {
  return import("./desktop").then(({ listenTauriEventStrict }) => {
    const resolved: RecoveryEventBridge = (handler) =>
      listenTauriEventStrict<MobileRecoveryStatePayload>("mobile-recovery-state", handler);
    bridge ??= resolved;
    return bridge;
  });
}

/// Install the listener once, whoever asks. A failed install, and a page
/// with no event bridge to install on, leave nothing installed and nothing
/// pending, so the next ask tries again: a bridge that comes later is
/// listened to then.
function attach(): Promise<void> {
  if (unlisten !== null) return Promise.resolve();
  if (attaching !== null) return attaching;
  const epoch = ++listenEpoch;
  const listening = bridge !== null ? listenWith(bridge) : loadBridge().then(listenWith);
  const pending = listening
    .then((fn) => {
      if (fn === null) return;
      if (epoch !== listenEpoch || !wanted()) {
        fn();
        return;
      }
      unlisten = fn;
      attachFailureLogged = false;
    })
    .finally(() => {
      if (attaching === pending) attaching = null;
    });
  attaching = pending;
  return pending;
}

function ensureListening(): void {
  if (unlisten !== null || !wanted()) return;
  attach().catch((err) => {
    if (attachFailureLogged) return;
    attachFailureLogged = true;
    console.warn("[chan] mobile recovery event listener failed", err);
  });
}

/// Install the page's `mobile-recovery-state` listener and keep it for the
/// page's life. Resolves once the host's event bridge has installed it, and
/// rejects when the bridge refused or failed it or the page has none:
/// nothing is installed then, and a later call tries again.
export function listenForTransportReplacement(): Promise<void> {
  listenerPinned = true;
  return attach().then(() => {
    if (unlisten === null) throw new Error("no transport recovery listener was installed");
  });
}

/// Register the desktop/mobile Tauri event bridge synchronously when
/// `api/desktop.ts` loads.
export function setMobileRecoveryEventBridge(next: RecoveryEventBridge): void {
  bridge = next;
  if (wanted() && unlisten === null) {
    ensureListening();
  }
}

/// Subscribe to native mobile recovery completions that actually replaced a
/// listener or tunnel backing the current page. A consumer that subscribes
/// after a replacement dials after it, so nothing is owed to it yet. A
/// callback that throws keeps the replacement owed to it, and it alone is
/// called again later.
export function onMobileTransportReplaced(cb: () => void): () => void {
  const consumer: Consumer = { cb, owed: false };
  consumers.add(consumer);
  ensureListening();
  return () => {
    if (!consumers.delete(consumer)) return;
    // A consumer that leaves owes nothing: what it was owed may be all that
    // held the generation back.
    if (consumer.owed) settleDeliveries();
    if (!wanted()) stopListening();
  };
}

/// Test seam: forget every consumer, listener and generation. Never called
/// in production.
export function resetMobileRecoveryForTests(): void {
  consumers.clear();
  consumedListeners.clear();
  listenerPinned = false;
  stopListening();
  attachFailureLogged = false;
  requestedGeneration = 0;
  consumedGeneration = 0;
  if (redeliverTimer !== null) clearTimeout(redeliverTimer);
  redeliverTimer = null;
  redeliverMs = REDELIVER_MIN_MS;
}
