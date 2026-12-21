// A Svelte update that waits for the next flush: a value handed in is
// applied by an effect, as an editor hands what it read to the page through
// state a component's effect carries on. Until Svelte flushes, the value is
// queued and nothing of it shows on the page.

import { untrack } from "svelte";

export type PendingUpdate = {
  /// Hand `text` to the effect: `apply` gets it at Svelte's next flush.
  queue(text: string): void;
  stop(): void;
};

/// Starts the effect that applies each queued text once.
export function pendingUpdate(apply: (text: string) => void): PendingUpdate {
  let queued = $state<string | null>(null);
  let applied: string | null = null;
  const stop = $effect.root(() => {
    $effect(() => {
      const text = queued;
      if (text === null || text === applied) return;
      applied = text;
      untrack(() => apply(text));
    });
  });
  return {
    queue: (text) => {
      queued = text;
    },
    stop,
  };
}
