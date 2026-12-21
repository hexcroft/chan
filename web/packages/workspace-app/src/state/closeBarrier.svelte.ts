// The close barrier. A close that has captured what its question was about
// raises it just before its first irreversible step, so nothing the person
// or the page does after that capture changes the text or the layout the
// close is about to keep, discard or remove. While it is up, the editors in
// its scope take no edit of the person's and the entry points that would
// change their text, or the panes and tabs around them, refuse and do
// nothing. A close of the window or one the host asks for covers the whole
// page; a close of a tab or a pane covers its own tabs and panes only, so an
// editor in a pane that stays keeps taking input.
//
// One close holds the barrier at a time, named by its operation id. Only
// that operation lowers it, when the page is restored or, for a tab or a
// pane, once its tabs are gone; and only that operation's own steps pass the
// refusal while it is up.
//
// What must stop with the editors hears of each raise and lower in the same call (`onCloseBarrierMoved`): a document's transport fenced only at a later effect could still apply a frame between the capture check and the close's next step.

/// What a raised barrier covers: the whole page, or the editors of the named
/// tab lifetimes and the named panes.
export type BarrierScope =
  | { kind: "page" }
  | { kind: "targets"; lifetimes: ReadonlySet<string>; panes: ReadonlySet<string> };

type Raised = { opId: string; scope: BarrierScope };

// A raw state: the scope's sets are read whole and replaced whole, never
// changed in place, so the editors' read-only state follows each raise and
// lower.
let raised: Raised | null = $state.raw(null);

const movedHooks = new Set<() => void>();

/// `hook` runs at every raise and every lower that changed the barrier, once the new barrier is in place and before the call returns. Returns the call that removes it.
export function onCloseBarrierMoved(hook: () => void): () => void {
  movedHooks.add(hook);
  return () => {
    movedHooks.delete(hook);
  };
}

/// One hook that throws leaves the barrier as it is and the other hooks run: the close that moved it goes on with its own steps.
function barrierMoved(): void {
  for (const hook of [...movedHooks]) {
    try {
      hook();
    } catch (err) {
      console.error("[chan] close barrier: a hook failed", err);
    }
  }
}

/// Raised by the op that owns the close at its capture check, once the
/// capture held. A raise by the op that holds the barrier replaces its scope;
/// a raise while another op holds it throws, since two closes never own the
/// page at once.
export function raiseCloseBarrier(opId: string, scope: BarrierScope): void {
  if (raised !== null && raised.opId !== opId) {
    throw new Error(`close barrier raised for ${opId} while ${raised.opId} holds it`);
  }
  raised = {
    opId,
    scope:
      scope.kind === "page"
        ? { kind: "page" }
        : { kind: "targets", lifetimes: new Set(scope.lifetimes), panes: new Set(scope.panes) },
  };
  barrierMoved();
}

/// Lowered at the page's restore, or at the successful removal of a tab's or
/// a pane's targets. Does nothing unless `opId` holds the barrier, so a late
/// step of an op that no longer holds it cannot lower another op's.
export function lowerCloseBarrier(opId: string): void {
  if (raised?.opId !== opId) return;
  raised = null;
  barrierMoved();
}

/// The op holding the barrier, or null.
export function closeBarrierOp(): string | null {
  return raised?.opId ?? null;
}

/// True while a barrier over the whole page is up (a window's close, or one
/// the host asks for).
export function isPageFrozen(): boolean {
  return raised?.scope.kind === "page";
}

/// True while the editors of `tabLifetimeId` are frozen: a page barrier, or a
/// targets barrier naming that lifetime.
export function isLifetimeFrozen(tabLifetimeId: string): boolean {
  const r = raised;
  if (r === null) return false;
  return r.scope.kind === "page" || r.scope.lifetimes.has(tabLifetimeId);
}

/// The check every guarded entry point makes first: true means refuse and
/// do nothing. A page barrier refuses everything; a targets barrier refuses
/// what touches one of its lifetimes or panes, and what touches the whole
/// page (`pageWide`). `byOp` is the caller's op id where the caller is a step
/// of the op holding the barrier, which is never refused.
export function closeBarrierRefuses(
  touch: { lifetimes?: Iterable<string>; panes?: Iterable<string>; pageWide?: boolean },
  byOp?: string,
): boolean {
  const r = raised;
  if (r === null) return false;
  if (byOp !== undefined && byOp === r.opId) return false;
  if (r.scope.kind === "page" || touch.pageWide === true) return true;
  for (const lifetime of touch.lifetimes ?? []) if (r.scope.lifetimes.has(lifetime)) return true;
  for (const pane of touch.panes ?? []) if (r.scope.panes.has(pane)) return true;
  return false;
}
