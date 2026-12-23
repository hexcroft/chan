// Read-only bridge so `api/` window transports and `reloadWindow()` can check
// `isWindowDiscardedByLibrary()` from `state/store.svelte.ts` without
// introducing an `api/ -> state/` import edge. Registered at module load by
// `state/windowReload.ts`, which the store loads with the close controller.

let reader: (() => boolean) | null = null;

export function setWindowDiscardedReader(fn: () => boolean): void {
  reader = fn;
}

export function isWindowDiscarded(): boolean {
  return reader?.() === true;
}
