// Recovery copies as storage holds them, read the way a later page load reads
// them, and copies planted as another page load leaves them.
//
// The app installs the recovery modules from its root; a test that mounts a
// tab body alone installs them with `installRecovery` and tears them down
// after, so each test starts with no lifetime of an earlier one.
//
// The readers here go through `Storage.prototype` like any other caller, so a
// test that spies on storage reads them too: read after collecting the calls.

import { storageKeyPart } from "../api/fileIdentity";
import { newUuid } from "../state/ids";
import { classifyStored, copyKey, encodeCopy, RECOVERY_PREFIX, type CopyValue, type Lineage } from "../state/recoveryCodec";
import { installRecoveryCopies } from "../state/recoveryCopies.svelte";
import { installRecoveryOffers } from "../state/recoveryOffers.svelte";
import { replicaText, restoreFromRecovery } from "../state/replica/replica";

/// Installs the recovery copies and their offers as `App.svelte` does;
/// returns their teardown.
export function installRecovery(): () => void {
  const stopCopies = installRecoveryCopies();
  const stopOffers = installRecoveryOffers();
  return () => {
    stopOffers();
    stopCopies();
  };
}

export interface StoredCopy {
  key: string;
  /// The text the copy keeps: a text copy's own, or the T a whole replica copy rebuilds to.
  text: string;
  /// "replica" for a pumped tab's whole replica, "text" for its text alone or a classic tab's copy, "not-chosen" for the side an answer did not keep.
  kind: "replica" | "text" | "not-chosen";
  id: string;
  gen: number;
  /// Written under its id's lock (a protected key).
  lock: boolean;
  writtenAt: number;
  root: string;
}

function keys(): string[] {
  const out: string[] = [];
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i);
    if (key !== null) out.push(key);
  }
  return out;
}

/// The text a valid copy keeps, read with the engine's own codec for a whole replica: what a restore of it would hold.
function keptText(v: CopyValue): string {
  if (v.kind !== "replica") return v.text;
  // The restore needs an allocator the copy does not hold; it only rebuilds T here.
  let reader = newUuid();
  while (Object.hasOwn(v.copy.held, reader)) reader = newUuid();
  return replicaText(restoreFromRecovery(v.copy, reader));
}

/// Every copy storage holds for `path`, in any workspace root, that a later load can read as valid, a whole replica included, each with the text it keeps; the latest write first.
export function storedCopies(path: string): StoredCopy[] {
  const { draft, part } = storageKeyPart(path);
  const out: StoredCopy[] = [];
  for (const key of keys()) {
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const c = classifyStored(key, { raw: localStorage.getItem(key) });
    if (c.class !== "valid") continue;
    const v = c.value;
    if (v.draft !== draft || v.part !== part) continue;
    out.push({ key, text: keptText(v), kind: v.kind, id: v.id, gen: v.gen, lock: v.lock, writtenAt: v.writtenAt, root: v.root });
  }
  return out.sort((a, b) => b.writtenAt - a.writtenAt || b.gen - a.gen);
}

/// The text of the latest copy stored for `path`, or null when there is none.
export function storedCopyText(path: string): string | null {
  return storedCopies(path)[0]?.text ?? null;
}

/// Every recovery key storage holds, whatever it holds.
export function recoveryKeys(): string[] {
  return keys().filter((key) => key.startsWith(RECOVERY_PREFIX));
}

export interface PlantedCopy {
  /// The workspace root the copy names: the demo workspace's, or "" for a
  /// standalone window.
  root: string;
  /// Protected (written under the id's lock, and claimed before it is
  /// offered) or unprotected (offered as of unknown liveness).
  lock?: boolean;
  id?: string;
  gen?: number;
  history?: string;
  writtenAt?: number;
  lineage?: Lineage;
}

/// Stores a text copy of `path` as another page load leaves it; returns its
/// key.
export function plantCopy(path: string, text: string, over: PlantedCopy): string {
  const { draft, part } = storageKeyPart(path);
  const lock = over.lock ?? true;
  const id = over.id ?? newUuid();
  const gen = over.gen ?? 1;
  const at = { root: over.root, draft, part };
  const key = copyKey(at, id, lock ? null : gen);
  localStorage.setItem(
    key,
    encodeCopy({
      format: 2,
      kind: "text",
      ...at,
      id,
      history: over.history ?? newUuid(),
      gen,
      preds: [],
      writtenAt: over.writtenAt ?? Date.now(),
      lock,
      lineage: over.lineage ?? [],
      unverifiedLost: [],
      text,
    }),
  );
  return key;
}
