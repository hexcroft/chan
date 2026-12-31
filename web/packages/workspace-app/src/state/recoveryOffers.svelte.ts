/// Recovery copies other page loads left, resumed by the loads of their path or offered in its tabs.
///
/// A pumped load takes its place among its path's loads as it begins (`beginLoadSlot`) and sweeps the path once its hub is installed, before its pump dials (`sweepAtInstall`). The sweep never waits on a lock: it asks for each protected copy's id once, `ifAvailable`. Each full replica copy it was granted that still reads the same under the grant, numbers under its own id and has a lineage covering its whole queue is paired, newest first, with the path's loads still to sweep in the order they began: the load resumes its own under its fresh allocator and keeps the claimed id held until its run has gone, and one paired with a load still reading is held for that load. Whatever no load resumes is offered, and each tab's own offer is chosen only once the page knows which ids it holds, so a copy another window holds never displaces a free one. A copy refused at once waits for its id: a grant soon after the load, while the tab is untouched, still resumes it; any other grant offers it. While a load of a path runs, nothing else claims that path's copies. A copy its writer's window reserved across a reload it ran itself is that window's next page load's first: that load pairs it before any other copy, and a page of another window that is granted its id gives the id back and asks once more when the reservation ends (`yieldsToReload`). A page that may be put to sleep (a doubt armed) withdraws every request it has waiting and gives back, untouched, any id granted to it before its wake check answers: a sleeping page then holds no copy's id it did not already hold, and its claims ask again once it has woken. A load whose read finds no file, at a tab that had no hub, pump or buffer as it began, takes the one full copy at its path that names an epoch in the same turn, under the same grant rules, and binds it into a hub of its own, whose pump looks the file up from that copy's history (`claimColdCopy`).
///
/// A protected copy (written under its id's lock) is claimed before it is
/// offered: the page takes the id's lock, first `ifAvailable` and then by one
/// waiting request when another window holds it, so a live writer's copy is
/// never offered and a closed writer's is offered as soon as the browser lets
/// its lock go. Under the grant the exact key is read again and decided on
/// that value. A claim keeps the lock while its offer is shown, and is the
/// only page that may remove the key. Each loading tab of a path takes one
/// candidate, newest first, before any tab takes a second.
///
/// An unprotected copy (written before a grant, during a doubt, or by a page
/// without Web Locks) is offered in every tab of its path without a claim,
/// in words that say its writer may still be open, and removed only by its
/// exact key. A format-2 value this version cannot fully check is offered
/// last, behind a confirmation. A key that a stored copy's `preds` names, or
/// that a later generation of its history replaced, is never offered.

import { untrack } from "svelte";
import { SvelteMap } from "svelte/reactivity";
import { closeBarrierRefuses } from "./closeBarrier.svelte";
import { uiConfirm } from "./confirm.svelte";
import type { Hold } from "./editorLiveness";
import { newUuid } from "./ids";
import {
  classifyStored,
  copyPathPrefix,
  parseCopyKey,
  RECOVERY_PREFIX,
  type CopyEnvelope,
  type CopyValue,
  type Lineage,
  type LineageEntry,
} from "./recoveryCodec";
import {
  adoptClaimHold,
  copyFieldsOf,
  copyLockName,
  copyStatus,
  copyPathOf,
  doubtArmed,
  failedMidLife,
  isOwnCopyId,
  isWriteFenced,
  lifeGen,
  lifetimeTabs,
  localEditRevision,
  lockFree,
  needsCopy,
  onLifetimeChange,
  onLocksLost,
  onRecoveryKeyChange,
  ownedByThisPage,
  ownsName,
  pageLockManager,
  proveSpentHeld,
  removeHeldKey,
  removeKey,
  storeCopyNow,
  tabBusy,
  tabOfLifetime,
  takeReloadReservation,
  trackLifetimeSet,
} from "./recoveryCopies.svelte";
import type { PumpAddress } from "./replica/pump";
import { lineageOf, queueOf, replicaText, restoreFromRecovery } from "./replica/replica";
import { readSpent, writeSpent } from "./replica/spent";
import type { ReplicaCopy } from "./replica/wire";
import {
  hubFor,
  pumpBindingOf,
  replicaOf,
  replicaReading,
  replicaSettled,
  replicaSynced,
  resumeTabDoc,
  startReplicaSync,
} from "./tabDocs.svelte";
import type { FileTab } from "./tabs.svelte";

/// Whether the writer of an offered copy is known to be gone, or this page
/// cannot tell.
export type OfferWriter = "gone" | "unknown";

export interface CopyOffer {
  readonly key: string;
  /// "claim": a protected copy this page holds the lock of while it is
  /// shown; "loose": an unprotected copy; "unchecked": a value this version
  /// could not fully check.
  readonly source: "claim" | "loose" | "unchecked";
  readonly text: string;
  readonly writer: OfferWriter;
  /// The ids whose edits the copy's text may carry; "unknown" when they
  /// could not be listed or read.
  readonly lineage: Lineage;
  /// The text an answered question did not keep: an alternative to the tab's text, not edits the tab lost.
  readonly alternative?: true;
}

/// A copy a load could not take at once: a grant soon after that load's sweep may still resume it there.
interface LateResume {
  readonly slot: LoadSlot;
  /// When the sweep ended, and the tab's local edit revision then; null while it runs.
  endedAt: number | null;
  editRevision: number;
  /// The address of the load's pump when the sweep ended: its path and the renames its tab had followed. Null while the sweep runs, or where the tab held no pump then.
  address: PumpAddress | null;
}

interface Claim {
  readonly key: string;
  readonly id: string;
  readonly prefix: string;
  lifetime: string | null;
  /// "own": the one candidate its tab took; "extra": shown by the path's
  /// first tab until a tab that arrives later takes it over.
  role: "own" | "extra";
  hold: Hold | null;
  take: AbortController | null;
  /// The bytes read under the hold, which a removal must find again.
  value: string | null;
  offer: CopyOffer | null;
  /// When the copy was written, which orders a tab's claimed offers.
  writtenAt: number;
  /// The offer was answered by a Restore whose copy could not be proved:
  /// the claim stays, hidden, so the key is neither offered nor removed.
  hidden: boolean;
  /// The claim's tab reloaded in place while it showed the offer: the
  /// claim is decided again on the text the reload brought.
  redecide: boolean;
  ended: boolean;
  /// The load whose sweep was refused this copy at once, while its grant may still resume it there.
  late: LateResume | null;
  /// Armed while the claim gave its id back to the window that reserved the copy across its reload: it asks for the id once more when it fires, and nothing asks before.
  retry: ReturnType<typeof setTimeout> | null;
  /// This window reserved the copy across its own reload: a load here pairs it before any other copy.
  ours: boolean;
}

const claims = new Map<string, Claim>();
const offers = new SvelteMap<string, readonly CopyOffer[]>();
/// Offers whose Restore was refused by a name another window holds, by key, with the lineage entry that needed the name: a spent record that comes to cover that entry lifts the block, as the name's release does.
const blocked = new SvelteMap<string, LineageEntry>();
/// Protected keys a claim decided to leave as they are (nothing to show, or
/// an equal copy whose removal failed), with the bytes it read: not claimed
/// again until storage holds other bytes there or none.
const leftAlone = new Map<string, string>();

/// The offers the tab of `lifetime` shows, first to last; read reactively.
export function copyOffers(lifetime: string): readonly CopyOffer[] {
  return offers.get(lifetime) ?? [];
}

/// Whether Restore of `offer` waits for a name another window holds.
export function offerBlocked(offer: CopyOffer): boolean {
  return blocked.has(offer.key);
}

function readRaw(key: string): { raw: string | null } | { error: unknown } {
  try {
    return { raw: globalThis.localStorage.getItem(key) };
  } catch (error) {
    return { error };
  }
}

/// Every recovery key the store lists, and whether it listed them all. A store that refuses the walk offers what it listed, and says nothing of the rest.
function recoveryKeys(): { keys: string[]; complete: boolean } {
  const keys: string[] = [];
  try {
    const s = globalThis.localStorage;
    for (let i = 0; i < s.length; i++) {
      const key = s.key(i);
      if (key !== null && key.startsWith(RECOVERY_PREFIX)) keys.push(key);
    }
  } catch {
    return { keys, complete: false };
  }
  return { keys, complete: true };
}

interface Scanned {
  key: string;
  envelope: CopyEnvelope;
  value: CopyValue | null;
  unchecked: string | null;
  raw: string;
}

/// What `key` holds now, as a scan reads it; null when nothing there can be read as a copy. A read that threw is null too, and leaves `seen` incomplete where one is given: the key may hold any copy, a later generation of another's history among them.
function readEntry(key: string, seen?: { complete: boolean }): Scanned | null {
  const read = readRaw(key);
  if (!("raw" in read)) {
    if (seen !== undefined) seen.complete = false;
    return null;
  }
  if (read.raw === null) return null;
  const c = classifyStored(key, read);
  if (c.class === "valid") return { key, envelope: c.value, value: c.value, unchecked: null, raw: read.raw };
  if (c.class === "unchecked" && c.envelope) return { key, envelope: c.envelope, value: null, unchecked: c.text, raw: read.raw };
  return null;
}

/// What a scan of the store found.
interface Scan {
  copies: Scanned[];
  superseded: Set<string>;
  /// Every recovery key was listed and read. Where one was not, a copy that reads as the highest of its history may have a successor the scan never saw: what it found may be offered, never resumed on its word.
  complete: boolean;
}

/// Every readable copy, and the keys no reader may offer: a key a stored
/// copy's `preds` names at its generation, and every generation of a
/// history below its highest.
function scan(): Scan {
  const copies: Scanned[] = [];
  const named = new Set<string>();
  const top = new Map<string, number>();
  const listed = recoveryKeys();
  const seen = { complete: listed.complete };
  for (const key of listed.keys) {
    const entry = readEntry(key, seen);
    if (!entry) continue;
    copies.push(entry);
    for (const p of entry.envelope.preds) named.add(`${p.key}#${p.gen}`);
    const h = entry.envelope.history;
    top.set(h, Math.max(top.get(h) ?? -1, entry.envelope.gen));
  }
  const superseded = new Set<string>();
  for (const c of copies) {
    if (named.has(`${c.key}#${c.envelope.gen}`) || c.envelope.gen < (top.get(c.envelope.history) ?? 0)) {
      superseded.add(c.key);
    }
  }
  for (const [key, raw] of [...leftAlone]) {
    const now = readRaw(key);
    if ("raw" in now && now.raw !== raw) leftAlone.delete(key);
  }
  return { copies, superseded, complete: seen.complete };
}

/// The text an offer of `c` shows, or null when it holds none it can show.
/// A replica is rebuilt under a fresh allocator, which no stored copy's
/// `held` can name.
function offerText(c: Scanned): { text: string; checked: boolean } | null {
  if (c.value === null) return c.unchecked === null ? null : { text: c.unchecked, checked: false };
  if (c.value.kind !== "replica") return { text: c.value.text, checked: true };
  try {
    return { text: replicaText(restoreFromRecovery(c.value.copy, newUuid())), checked: true };
  } catch {
    const copy = c.value.copy as { text?: unknown; synced?: unknown };
    const text = typeof copy.text === "string" ? copy.text : typeof copy.synced === "string" ? copy.synced : null;
    return text === null ? null : { text, checked: false };
  }
}

/// A copy holding nothing to recover once its text is the loaded text: no
/// lineage, and for a replica nothing queued, asked, pending or poisoned,
/// a known base, and no held id but its own allocator (another one is an
/// id it inherited, whose edits may not have landed).
function inert(value: CopyValue): boolean {
  if (!Array.isArray(value.lineage) || value.lineage.length > 0) return false;
  if (!("copy" in value)) return true;
  const copy = value.copy;
  if (copy.queue.length > 0 || copy.question !== null || copy.base === null) return false;
  if (copy.pendingReset || copy.poisoned) return false;
  return Object.keys(copy.held).every((id) => id === copy.clientId);
}

type ReplicaValue = Extract<CopyValue, { kind: "replica" }>;

/// The copy a load may resume: a valid full replica copy under its protected key, whose replica numbers under the copy's own id and whose lineage is known and covers every queued number.
function fullCopy(c: Scanned): ReplicaValue | null {
  const v = c.value;
  if (v === null || v.kind !== "replica" || !v.lock || parseCopyKey(c.key)?.gen !== null) return null;
  if (v.copy.clientId !== v.id || v.lineage === "unknown") return null;
  const lineage = v.lineage;
  for (const u of v.copy.queue) {
    if (!lineage.some((e) => e.id === u.client && e.upTo >= u.seq)) return null;
  }
  return v;
}

/// Whether the tab holds a load's text, with no load reading: a pumped tab once a load bound its pump (`pumpBindingOf`), whose classic saved text says nothing of it, and any other once a load gave it saved text.
function loaded(tab: FileTab): boolean {
  if (tab.loading) return false;
  return pumpBindingOf(tab) !== null || tab.saved !== undefined;
}

/// The key prefix of the tab's path now, or null while it has none.
function prefixOf(tab: FileTab): string | null {
  const path = copyPathOf(tab.path);
  return path ? copyPathPrefix(path) : null;
}

/// What a copy's text is compared with to tell that it holds nothing new: a pumped tab's S, the server's text its replica last took (null while it holds none, which no text equals), else the tab's saved text. A tab whose load installed nothing holds no load's text, only the placeholder its open gave it: null.
function loadedText(tab: FileTab): string | null | undefined {
  const synced = replicaSynced(tab.id);
  if (synced !== undefined) return synced;
  // No pump binding and none of the marks every install sets (a file token, an authority version, `openedEmpty`): an empty copy is not this tab's text, however empty its placeholder.
  if (installedNothing(tab)) return null;
  return tab.saved;
}

/// Whether no load installed into `tab`: no pump is bound to it, and it holds none of the marks every install writes.
function installedNothing(tab: FileTab): boolean {
  return pumpBindingOf(tab) === null && tab.savedMtimeNs == null && tab.savedMtime == null && tab.authorityVersion == null && tab.openedEmpty === undefined;
}

/// Whether an unprotected copy says nothing the tab does not already show: its text is the loaded text and it names no numbered edit, whose landing equal text does not prove. An alternative is never such a copy: it is the other side of an answered question.
function sameAsLoaded(c: Scanned, text: string, tab: FileTab): boolean {
  if (c.envelope.kind === "not-chosen") return false;
  const lineage = c.envelope.lineage;
  return lineage !== "unknown" && lineage.length === 0 && text === loadedText(tab);
}

let refreshQueued = false;

function scheduleRefresh(): void {
  if (refreshQueued) return;
  refreshQueued = true;
  queueMicrotask(() => {
    refreshQueued = false;
    refresh();
  });
}

function dropClaim(c: Claim): void {
  c.ended = true;
  // A grant can be parked here until the rest of a sweep answers.
  sweepGrants.get(c)?.release();
  sweepGrants.delete(c);
  c.take?.abort();
  c.take = null;
  if (c.retry !== null) clearTimeout(c.retry);
  c.retry = null;
  c.hold?.release();
  c.hold = null;
  c.late = null;
  if (claims.get(c.key) === c) claims.delete(c.key);
}

/// Ends `claim` and hands its hold to the caller instead of letting it go.
function detach(claim: Claim): Hold | null {
  const hold = claim.hold;
  claim.hold = null;
  dropClaim(claim);
  return hold;
}

/// Decides every path's offers again from storage as it is now. A path one of whose loads is running is left as it is: its sweep decides its copies, and the tabs of the path keep what they show until the load ends.
function refresh(): void {
  const { copies, superseded } = scan();
  const byPrefix = new Map<string, Array<{ lifetime: string; tab: FileTab }>>();
  // Tabs not loaded now, by lifetime, with their path's prefix.
  const reloading = new Map<string, string>();
  // Loaded tabs of a path a load is sweeping, which keep their offers.
  const fencedLifetimes = new Set<string>();
  for (const { lifetime, tab } of lifetimeTabs()) {
    const prefix = prefixOf(tab);
    if (!prefix) continue;
    if (fenced(prefix)) {
      if (loaded(tab)) fencedLifetimes.add(lifetime);
      continue;
    }
    if (!loaded(tab)) {
      reloading.set(lifetime, prefix);
      continue;
    }
    const list = byPrefix.get(prefix) ?? [];
    list.push({ lifetime, tab });
    byPrefix.set(prefix, list);
  }
  const reloadingPrefixes = new Set(reloading.values());
  const canClaim = pageLockManager() !== null;
  const candidates = new Map<string, Scanned[]>();
  const loose = new Map<string, Array<{ c: Scanned; text: string; checked: boolean }>>();
  for (const c of copies) {
    if (superseded.has(c.key) || ownedByThisPage(c.key) || hiddenLoose.has(c.key)) continue;
    // An alternative is no tab's own: every tab of its path offers it, the one whose question it answered included.
    if (c.envelope.kind !== "not-chosen" && isOwnCopyId(c.envelope.id)) continue;
    const prefix = copyPathPrefix(c.envelope);
    if (fenced(prefix)) continue;
    if (!byPrefix.has(prefix) && !reloadingPrefixes.has(prefix)) continue;
    if (canClaim && c.envelope.lock && c.envelope.kind !== "not-chosen") {
      // A value with no text to show, or one a claim left as it is, would
      // end every claim the way the last one ended.
      if ((c.value === null && c.unchecked === null) || leftAlone.get(c.key) === c.raw) continue;
      const list = candidates.get(prefix) ?? [];
      list.push(c);
      candidates.set(prefix, list);
      continue;
    }
    if (!byPrefix.has(prefix)) continue;
    const shown = offerText(c);
    if (!shown) continue;
    const list = loose.get(prefix) ?? [];
    list.push({ c, ...shown });
    loose.set(prefix, list);
  }

  // A tab reloading in place keeps each claim it held while the key stays a candidate, so its lock stays with this page. Other claims of keys no longer candidates, or of paths no loaded tab shows, end; their copies stay stored.
  const candidateKeys = new Set<string>();
  const wanted = new Set<string>();
  for (const [prefix, list] of candidates) {
    for (const c of list) {
      candidateKeys.add(c.key);
      if (byPrefix.has(prefix)) wanted.add(c.key);
    }
  }
  const kept = new Set<string>();
  for (const claim of [...claims.values()]) {
    if (claim.hidden || fenced(claim.prefix)) continue;
    if (candidateKeys.has(claim.key) && keptAcrossReload(claim, reloading)) {
      kept.add(claim.key);
      claim.redecide = true;
      continue;
    }
    if (!wanted.has(claim.key)) dropClaim(claim);
  }

  for (const [prefix, list] of candidates) {
    const tabsOfPath = byPrefix.get(prefix);
    if (!tabsOfPath) continue;
    // A valid copy before one this version cannot check, then newest first.
    list.sort((a, b) => Number(b.value !== null) - Number(a.value !== null) || b.envelope.writtenAt - a.envelope.writtenAt);
    assign(prefix, list.filter((c) => !kept.has(c.key)), tabsOfPath);
  }

  // A claim kept across a reload is decided again once its tab loaded, on
  // the text the reload brought; never while a doubt is armed.
  if (!doubtArmed()) {
    for (const claim of [...claims.values()]) {
      if (!claim.redecide || kept.has(claim.key) || fenced(claim.prefix)) continue;
      claim.redecide = false;
      claim.offer = null;
      decide(claim);
    }
  }

  // Each tab's offers: its own claimed copy, then extras, then unprotected
  // copies, and every value this version could not fully check last. A
  // claim still to be decided again shows nothing: its offer was decided on
  // a text its tab does not show now.
  const ranked = new Map<string, Array<{ offer: CopyOffer; rank: number; writtenAt: number }>>();
  const add = (lifetime: string, offer: CopyOffer, rank: number, writtenAt: number): void => {
    const list = ranked.get(lifetime) ?? [];
    list.push({ offer, rank, writtenAt });
    ranked.set(lifetime, list);
  };
  for (const claim of claims.values()) {
    if (!claim.offer || claim.hidden || claim.redecide || claim.lifetime === null || kept.has(claim.key) || fenced(claim.prefix)) continue;
    const role = claim.role === "own" ? 0 : 1;
    add(claim.lifetime, claim.offer, claim.offer.source === "unchecked" ? 3 + role : role, claim.writtenAt);
  }
  for (const [prefix, tabsOfPath] of byPrefix) {
    for (const { lifetime, tab } of tabsOfPath) {
      if (!ranked.has(lifetime)) ranked.set(lifetime, []);
      for (const { c, text, checked } of loose.get(prefix) ?? []) {
        if (sameAsLoaded(c, text, tab)) continue;
        const offer: CopyOffer = {
          key: c.key,
          source: checked ? "loose" : "unchecked",
          text,
          writer: "unknown",
          lineage: checked ? c.envelope.lineage : "unknown",
          ...(c.envelope.kind === "not-chosen" ? { alternative: true as const } : {}),
        };
        add(lifetime, offer, checked ? 2 : 5, c.envelope.writtenAt);
      }
    }
  }
  for (const lifetime of [...offers.keys()]) if (!ranked.has(lifetime) && !fencedLifetimes.has(lifetime)) offers.delete(lifetime);
  for (const [lifetime, entries] of ranked) {
    const list = entries.sort((a, b) => a.rank - b.rank || b.writtenAt - a.writtenAt).map((e) => e.offer);
    const before = offers.get(lifetime) ?? [];
    if (before.length !== list.length || before.some((o, i) => o !== list[i] && !sameOffer(o, list[i]))) {
      offers.set(lifetime, list);
    }
  }
  liftCovered();
}

/// Whether `claim` holds its lock for a tab that is reloading the same path now.
function keptAcrossReload(claim: Claim, reloading: ReadonlyMap<string, string>): boolean {
  return (
    claim.lifetime !== null &&
    reloading.get(claim.lifetime) === claim.prefix &&
    claim.hold !== null &&
    !claim.ended
  );
}

function sameOffer(a: CopyOffer, b: CopyOffer): boolean {
  return a.key === b.key && a.source === b.source && a.text === b.text && a.writer === b.writer &&
    a.alternative === b.alternative && sameLineage(a.lineage, b.lineage);
}

function sameLineage(a: Lineage, b: Lineage): boolean {
  if (a === "unknown" || b === "unknown") return a === b;
  return a.length === b.length && a.every((e, i) => e.id === b[i].id && e.upTo === b[i].upTo);
}

/// One candidate per loading tab of the path, valid copies first and newest first in load order, before any tab shows a second; the rest are extras the path's first tab shows. A tab that arrives later takes over an extra, the next in that order first, never another tab's own candidate. A held claim that moves to another tab is decided again on that tab's text, which may be the copy's own. A path one of whose loads is running is its sweep's.
function assign(prefix: string, list: Scanned[], tabsOfPath: Array<{ lifetime: string; tab: FileTab }>): void {
  if (fenced(prefix)) return;
  const lifetimesOfPath = new Set(tabsOfPath.map((t) => t.lifetime));
  const ofPath = list.map((c) => claims.get(c.key) ?? newClaim(c, prefix));
  const shownIn = new Map(ofPath.map((c) => [c, c.lifetime]));
  for (const claim of ofPath) {
    if (claim.lifetime !== null && !lifetimesOfPath.has(claim.lifetime)) claim.lifetime = null;
  }
  for (const { lifetime } of tabsOfPath) {
    if (ofPath.some((c) => c.lifetime === lifetime && c.role === "own")) continue;
    const free = ofPath.find((c) => c.lifetime === null);
    const taken = free ?? ofPath.find((c) => c.role === "extra" && !c.hidden);
    if (!taken) continue;
    taken.lifetime = lifetime;
    taken.role = "own";
  }
  const first = tabsOfPath[0]?.lifetime ?? null;
  for (const claim of ofPath) {
    if (claim.lifetime === null) {
      claim.lifetime = first;
      claim.role = "extra";
    }
    if (claim.hold && !claim.hidden && claim.lifetime !== shownIn.get(claim)) claim.redecide = true;
    if (!claim.hold && !claim.take && claim.retry === null && !claim.ended) startClaim(claim);
  }
}

function makeClaim(key: string, id: string, prefix: string, writtenAt: number): Claim {
  const claim: Claim = {
    key,
    id,
    prefix,
    lifetime: null,
    role: "own",
    hold: null,
    take: null,
    value: null,
    offer: null,
    writtenAt,
    hidden: false,
    redecide: false,
    ended: false,
    late: null,
    retry: null,
    ours: false,
  };
  claims.set(key, claim);
  return claim;
}

function newClaim(c: Scanned, prefix: string): Claim {
  return makeClaim(c.key, c.envelope.id, prefix, c.envelope.writtenAt);
}

/// Takes the claim's id: at once when free, else by one waiting request. A path one of whose loads is running takes nothing: its sweep does. A page in doubt asks for nothing: a request left waiting through its sleep could be granted to it there, and would keep the id from every window until it woke.
function startClaim(claim: Claim): void {
  const locks = pageLockManager();
  if (!locks || fenced(claim.prefix) || doubtArmed()) return;
  const name = copyLockName(claim.id);
  const gen = lifeGen();
  const asking = new AbortController();
  claim.take = asking;
  void locks.take(name, claim, { ifAvailable: true }).then((hold) => {
    if (claim.ended || claim.take !== asking) {
      hold?.release();
      return;
    }
    if (hold) {
      claim.take = null;
      granted(claim, hold, gen);
      return;
    }
    waitFor(claim);
  });
}

/// Waits for the claim's id by one request, which the page shares with its other owners of the name. A page in doubt leaves no request waiting (`startClaim`).
function waitFor(claim: Claim): void {
  const locks = pageLockManager();
  if (!locks || doubtArmed()) {
    claim.take = null;
    return;
  }
  const waiting = new AbortController();
  claim.take = waiting;
  locks.take(copyLockName(claim.id), claim, { signal: waiting.signal }).then(
    (later) => {
      if (claim.take === waiting) claim.take = null;
      if (!later) return;
      if (claim.ended) {
        later.release();
        return;
      }
      granted(claim, later, lifeGen());
    },
    () => {
      if (claim.take === waiting) claim.take = null;
    },
  );
}

function granted(claim: Claim, hold: Hold, gen: number): void {
  // A grant that reaches the page in doubt goes back at once, the copy
  // untouched and its reservation unread: the page may have slept since it
  // asked, and an id it kept through that sleep is one the copy's own
  // window could not take meanwhile. The claim asks again once the doubt
  // has ended. A grant that came across an arm whose check has already
  // answered decides now, on what it reads under the hold: nothing read
  // before the arm is acted on.
  void gen;
  if (doubtArmed()) {
    hold.release();
    return;
  }
  claim.hold = hold;
  settleGrant(claim);
}

/// Reads, under the hold the claim was just granted, what its copy's reload reservation asks. A copy another window reserved is that window's next page load's: the claim gives the hold back with the copy untouched (not resumed, offered, removed or left alone) and asks for the id once more when the reservation ends, by a timer and not a waiting request, which the browser would grant again at once while the reserving window's next page is still loading. A copy this window reserved is marked for the load that pairs it first. Answers whether the hold went back.
function yieldsToReload(claim: Claim): boolean {
  const reserved = takeReloadReservation(claim.id);
  if (reserved === null) return false;
  if (reserved === "own") {
    claim.ours = true;
    return false;
  }
  claim.hold?.release();
  claim.hold = null;
  // The claim's end clears the timer (`dropClaim`), so it fires only for a claim that still stands.
  claim.retry = setTimeout(() => {
    claim.retry = null;
    startClaim(claim);
  }, reserved.waitMs);
  return true;
}

/// Acts on a held claim: one whose copy another window reserved across its reload gives its hold back (`yieldsToReload`); a copy a load could not take at once resumes into that load if it still may, else the claim is decided. While that load still runs (sweeping, or its tab still loading), the claim keeps its hold and waits for the load's end (`endLoadSlot`), which tries the resume again.
function settleGrant(claim: Claim): void {
  if (yieldsToReload(claim)) return;
  if (claim.late !== null) {
    if (slotStates.has(claim.late.slot)) return;
    if (resumeLate(claim)) return;
  }
  decide(claim);
}

/// Decides a held claim on the value its key holds now: never while a doubt
/// is armed, and only for a loaded tab that still shows the claim's path (a
/// tab that moved compares its text with another file's copy). A tab still loading that path keeps the claim, held, to be decided once it shows the text its load brought, or taken by that load's sweep.
function decide(claim: Claim): void {
  if (!claim.hold || claim.ended || doubtArmed()) return;
  const entry = readEntry(claim.key);
  if (entry === null) {
    // A key gone, or one this page cannot read, is neither offered nor
    // removed here; its lock goes.
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  const tab = claim.lifetime === null ? null : tabOfLifetime(claim.lifetime);
  if (tab !== null && tab.loading && prefixOf(tab) === claim.prefix) {
    claim.offer = null;
    claim.redecide = true;
    return;
  }
  if (!tab || !loaded(tab) || prefixOf(tab) !== claim.prefix) {
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  const scanned = scan();
  if (scanned.superseded.has(claim.key)) {
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  const shown = offerText(entry);
  if (!shown) {
    leftAlone.set(claim.key, entry.raw);
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  // An equal copy that names no edit is removed only on a scan that listed and read every key. A key the scan missed may hold a later generation of the copy's history that this page cannot read; the copy is then all of that history it can offer, so it stays offered until a scan reads every key.
  if (scanned.complete && shown.checked && entry.value !== null && inert(entry.value) && shown.text === loadedText(tab)) {
    if (!removeHeldKey(claim.key, entry.raw)) leftAlone.set(claim.key, entry.raw);
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  claim.value = entry.raw;
  claim.writtenAt = entry.envelope.writtenAt;
  claim.offer = {
    key: claim.key,
    source: shown.checked ? "claim" : "unchecked",
    text: shown.text,
    writer: "gone",
    lineage: shown.checked ? entry.envelope.lineage : "unknown",
  };
  scheduleRefresh();
}

export type RestoreAnswer = "applied" | "busy" | "held" | "changed" | "cancelled" | "doubt" | "refused" | "gone";

const UNKNOWN_LINEAGE_CONFIRM = {
  title: "Restore text this version could not fully check?",
  message:
    "This recovery copy could not be read in full, so this page cannot tell which edits it carries. Restoring it may send some edits a second time.",
  confirmLabel: "Restore",
  cancelLabel: "Keep it for later",
};

/// Lifetimes with a Restore under way: a second press waits for nothing and answers "busy".
const restoring = new Set<string>();

/// Restores `offer` into the tab of `lifetime`: one attempt that never waits, and one at a time per tab. It refuses while the tab's editor is mid-input or the page is in doubt, and while another window holds an id the copy's text may carry (Restore then stays disabled until that id is free, or until a spent record covers what the copy carries of it). Before it applies, every id of the copy's lineage that the tab's replica does not queue that far and no spent record covers gets its record proved under that id's lock: the claim's own, the one the tab itself holds (its allocator, a copy it resumed, a name it took), or one taken at once and given back. The text goes in through `apply`, which writes it as the person's edit (a pumped tab's as one built update, `keepTabText`) and reports whether it did; nothing is applied while a close's barrier covers the tab. A refusal keeps the offer. Once the tab's own copy is proved, the offered key is removed and its claim let go.
///
/// Whatever the press waited on, it writes a record under the grant it waited for, and applies, only if the page did not sleep meanwhile, the tab is loaded and still shows the same path, text and content, a claimed offer's claim still holds its lock and shows that offer in this tab, and any other offer is still offered as it was read.
export async function restoreCopyOffer(lifetime: string, offer: CopyOffer, apply: () => boolean): Promise<RestoreAnswer> {
  if (restoring.has(lifetime)) return "busy";
  restoring.add(lifetime);
  try {
    return await restoreOnce(lifetime, offer, apply);
  } finally {
    restoring.delete(lifetime);
  }
}

async function restoreOnce(lifetime: string, offer: CopyOffer, apply: () => boolean): Promise<RestoreAnswer> {
  if (doubtArmed()) return "doubt";
  const tab = tabOfLifetime(lifetime);
  if (!tab || !loaded(tab)) return "gone";
  if (tabBusy(tab.id)) return "busy";
  const pressRevision = localEditRevision(lifetime);
  const pressContent = contentRevisionOf(tab);
  const pressText = tab.content;
  const pressGen = lifeGen();
  const pressPrefix = prefixOf(tab);
  const claim = claims.get(offer.key) ?? null;
  // A secure page whose manager failed mid-life cannot tell which window of
  // its origin carries these edits, so Restore of a copy that may carry some
  // stays off; an insecure origin never had locks and applies the text.
  const carries = offer.lineage === "unknown" || offer.lineage.length > 0;
  if (carries && lockFree() && pageLockManager() === null && failedMidLife()) return "held";
  // An offer shown under a claim speaks for its key only while that claim
  // holds the lock and shows it in this tab: once the lock went, another
  // window may hold the key; once the claim moved to another tab, was
  // answered, waits to be decided on a reloaded text, or was decided again
  // on a value its key holds since, the offer read here is not the one it
  // shows.
  const claimed = offer.source === "claim" || offer.writer === "gone";
  if (claimed && !holdingFor(claim, lifetime, offer)) return "gone";
  // Whether the press still stands after an await: a claim still shows the offer in this tab, any other offer is still offered as it was read, and the tab is loaded with the same path, text and content, no input under way and no edit since. Answers the tab to go on with, or why not.
  const stands = (): FileTab | "gone" | "changed" => {
    if ((claimed || claim !== null) && !holdingFor(claim, lifetime, offer)) return "gone";
    const now = tabOfLifetime(lifetime);
    if (
      !now || !loaded(now) || prefixOf(now) !== pressPrefix || tabBusy(now.id) ||
      localEditRevision(lifetime) !== pressRevision || now.content !== pressText || contentRevisionOf(now) !== pressContent
    ) {
      return "changed";
    }
    if (!claimed && !stillOffered(lifetime, offer)) return "gone";
    return now;
  };
  if (offer.lineage === "unknown") {
    if (!(await uiConfirm(UNKNOWN_LINEAGE_CONFIRM))) return "cancelled";
  } else {
    const press = {};
    for (const entry of offer.lineage) {
      const locks = pageLockManager();
      // A page without a lock manager writes no record: no other page can carry what it numbered.
      if (!locks || coveredFor(tab, entry)) continue;
      if (holding(claim) && entry.id === claim.id) {
        // The claim holds this id already: its record is written under that hold.
        if (!recordSpent(entry)) return "refused";
        continue;
      }
      if (ownsName(lifetime, entry.id)) {
        // The tab holds this id itself, which an `ifAvailable` take would read as refused: its record is written under the tab's hold.
        if (!proveSpentHeld(lifetime, entry.id, entry.upTo)) return "refused";
        continue;
      }
      const hold = await locks.take(copyLockName(entry.id), press, { ifAvailable: true });
      // A manager that failed during the take answers no probe.
      if (failedMidLife()) {
        hold?.release();
        return "held";
      }
      // Nothing answered across a sleep is acted on, a refusal included.
      if (doubtArmed() || lifeGen() !== pressGen) {
        hold?.release();
        return "doubt";
      }
      if (!hold) {
        probe(entry, offer.key);
        return "held";
      }
      try {
        // A press whose tab closed, moved or changed while the take waited writes no record under the grant.
        const after = stands();
        if (typeof after === "string") return after;
        if (!recordSpent(entry)) return "refused";
      } finally {
        hold.release();
      }
    }
  }
  if (carries && failedMidLife()) return "held";
  if (doubtArmed() || lifeGen() !== pressGen) return "doubt";
  const now = stands();
  if (typeof now === "string") return now;
  if (!applyText(now, apply)) return "refused";
  retire(lifetime, offer, claim);
  return "applied";
}

/// The content revision of a pumped tab's hub, or null for any other tab.
function contentRevisionOf(tab: FileTab): number | null {
  return untrack(() => replicaOf(tab))?.hub.contentRevision() ?? null;
}

/// Whether nothing of `entry` needs a record before a Restore into `tab`: the tab's replica queues its id that far or proved it spent that far, or a stored record covers it. A record that cannot be read covers nothing.
function coveredFor(tab: FileTab, entry: LineageEntry): boolean {
  const r = untrack(() => replicaOf(tab))?.hub.replica() ?? null;
  if (r !== null) {
    let queued = 0;
    for (const u of queueOf(r)) if (u.client === entry.id && u.seq > queued) queued = u.seq;
    if (queued >= entry.upTo || (r.spent.get(entry.id) ?? 0) >= entry.upTo) return true;
  }
  const read = readSpent(entry.id);
  return read.state === "spent" && read.record.upTo >= entry.upTo;
}

/// Proves `entry`'s numbers spent; the caller holds its id. A store the page may not use at all waives the record: no other page can read a copy this page writes either.
function recordSpent(entry: LineageEntry): boolean {
  const written = writeSpent(entry.id, entry.upTo);
  return written === "proved" || written === "unavailable";
}

/// Puts a Restore's text in `tab` through the caller's `apply`, which writes it as the person's edit and reports whether it did: a pumped tab's hub takes it through `keepTabText`, LF line ends, as one built update that no peer's edit of the same lines is merged into, counted as the person's, and refuses where it cannot number one now.
function applyText(tab: FileTab, apply: () => boolean): boolean {
  // A close that has captured this tab's text keeps or discards that text.
  if (closeBarrierRefuses({ lifetimes: [tab.tabLifetimeId] })) return false;
  return apply();
}

function holding(claim: Claim | null): claim is Claim {
  return claim !== null && !claim.ended && claim.hold !== null;
}

/// Whether `claim` holds its lock and shows `offer` in the tab of
/// `lifetime`: not moved to another tab, not answered, not waiting to be
/// decided again on the text its tab shows now, and showing that very offer
/// (a claim decided again on what its key holds since shows another).
function holdingFor(claim: Claim | null, lifetime: string, offer: CopyOffer): claim is Claim {
  return (
    holding(claim) &&
    claim.lifetime === lifetime &&
    !claim.hidden &&
    !claim.redecide &&
    claim.offer !== null &&
    sameOffer(claim.offer, offer)
  );
}

/// Whether storage still holds an unclaimed offer's key and the tab still
/// offers it as it was read: a key rewritten in place since holds other
/// text, which the press never saw.
function stillOffered(lifetime: string, offer: CopyOffer): boolean {
  const read = readRaw(offer.key);
  if (!("raw" in read) || read.raw === null) return false;
  return (offers.get(lifetime) ?? []).some((o) => sameOffer(o, offer));
}

/// After a Restore applied: the tab's copy is stored now, and only once it
/// is proved (or the tab needs none) does the offered key go.
function retire(lifetime: string, offer: CopyOffer, claim: Claim | null): void {
  const status = storeCopyNow(lifetime);
  const tab = tabOfLifetime(lifetime);
  if (tab && needsCopy(tab) && !status.stored) {
    // The key stays until the tab's own copy holds the text; the offer is
    // answered, so this page shows it no more.
    if (claim) claim.hidden = true;
    hiddenLoose.set(offer.key, { lifetime, offer });
    scheduleRefresh();
    return;
  }
  removeOffered(offer, claim);
}

/// Offers a Restore applied whose key stays until the tab's copy is proved,
/// by key; and offers this page answered whose key it may not remove.
const hiddenLoose = new Map<string, { lifetime: string | null; offer: CopyOffer }>();

/// A key with no generation, written only under its id's lock.
function isProtectedKey(key: string): boolean {
  const parts = parseCopyKey(key);
  return parts === null || parts.gen === null;
}

/// Removes an answered offer's key: a protected key only under the live
/// claim that holds its lock, while the page's locks stand and no doubt is
/// armed (a page that cannot prove the lock leaves it and stops showing
/// it), an unprotected key by its exact key.
function removeOffered(offer: CopyOffer, claim: Claim | null): void {
  if (!lockFree() && !doubtArmed() && holding(claim)) {
    if (claim.value !== null) removeHeldKey(claim.key, claim.value);
    dropClaim(claim);
    hiddenLoose.delete(offer.key);
  } else if (!isProtectedKey(offer.key)) {
    removeKey(offer.key);
    hiddenLoose.delete(offer.key);
  } else {
    if (claim) dropClaim(claim);
    hiddenLoose.set(offer.key, { lifetime: null, offer });
  }
  blocked.delete(offer.key);
  scheduleRefresh();
}

/// A tab's copy was proved: offers it answered with a Restore whose copy
/// could not be kept then are retired now. Nothing is retired while a doubt
/// is armed, when no key may be removed and none but the page's own read,
/// protected or not; the doubt's end retires them.
function retireAnswered(lifetime: string): void {
  if (doubtArmed()) return;
  for (const [key, entry] of [...hiddenLoose]) {
    if (entry.lifetime !== lifetime) continue;
    const tab = tabOfLifetime(lifetime);
    const status = untrack(() => copyStatus(lifetime));
    if (tab && needsCopy(tab) && !status.stored) continue;
    hiddenLoose.delete(key);
    removeOffered(entry.offer, claims.get(key) ?? null);
  }
}

/// Removes the offered copy: a claimed key under its lock, any other by its
/// exact key. Refused while the page is in doubt.
export function discardCopyOffer(offer: CopyOffer): "discarded" | "doubt" {
  if (doubtArmed()) return "doubt";
  removeOffered(offer, claims.get(offer.key) ?? null);
  return "discarded";
}

/// The probes out, by id, each with the means to withdraw its request.
const probes = new Map<string, AbortController>();

/// Waits, through the page's one request for the name, until the id that
/// refused a Restore of `entry` is free, then lets it go and re-enables
/// Restore. A page with no manager has no probe to run, so it disables
/// nothing. A page that may be put to sleep withdraws the request, as it
/// does a claim's, and probes again for what is still blocked once it has
/// woken.
function probe(entry: LineageEntry, key: string): void {
  const locks = pageLockManager();
  if (!locks) return;
  const id = entry.id;
  blocked.set(key, entry);
  if (probes.has(id)) return;
  const asking = new AbortController();
  probes.set(id, asking);
  const done = (): void => {
    if (probes.get(id) === asking) probes.delete(id);
  };
  locks.take(copyLockName(id), asking, { signal: asking.signal }).then((hold) => {
    hold?.release();
    done();
    for (const [k, v] of [...blocked]) if (v.id === id) blocked.delete(k);
  }, done);
}

/// Re-enables each Restore whose blocking entry a spent record now covers: the press needs that id's lock no more, however long its holder keeps it. Read untracked: a store that calls it from an effect does not come to follow the blocks.
function liftCovered(): void {
  for (const [key, entry] of untrack(() => [...blocked])) {
    const read = readSpent(entry.id);
    if (read.state === "spent" && read.record.upTo >= entry.upTo) blocked.delete(key);
  }
}

// ---------------------------------------------------------------------------
// The loads of a path: their slots and the sweep at install.

/// How long a sweep waits for the page's answer to one `ifAvailable` request before it counts the name refused. An answer that comes later is the claim's, as a waiting claim's grant is.
const IMMEDIATE_TAKE_MS = 1_000;
/// A copy a load could not take at once resumes into it on a grant this soon after the load's sweep ended, while the tab is untouched; a later grant offers it.
const LATE_GRANT_MS = 10_000;

/// A pumped load's place among the loads of its path, taken when the load begins.
export interface LoadSlot {
  readonly tabId: string;
  readonly lifetime: string;
  readonly version: number;
  readonly prefix: string;
}

interface SlotState {
  readonly slot: LoadSlot;
  /// The load verifies a Save here: it resumes no copy, and its sweep offers what it finds.
  readonly verify: boolean;
  phase: "reading" | "sweeping" | "swept";
  /// A newer load of the same tab began: this one is paired with no copy.
  superseded: boolean;
  /// A copy an earlier sweep of the path paired with this load while it still read, held for it.
  reserved: Taken | null;
}

/// A protected copy this page holds for a load: its key and id, the hold, and when it was written.
interface Taken {
  readonly key: string;
  readonly id: string;
  readonly hold: Hold;
  readonly writtenAt: number;
}

/// The grants a sweep's takes brought that the sweep has not acted on yet, by claim: it acts on none before every take of its batch has answered, and a page told meanwhile that it may sleep gives each back unread.
const sweepGrants = new Map<Claim, Hold>();
/// Each path's running loads, in the order they began.
const slotsOf = new Map<string, SlotState[]>();
const slotStates = new Map<LoadSlot, SlotState>();
/// The last sweep of each path: sweeps of one path run one after another, so each sees what the one before it holds.
const sweepTails = new Map<string, Promise<void>>();
/// Loads that resumed a copy, as `lifetime#version`: none takes a second.
const resumedLoads = new Set<string>();

function loadKey(slot: LoadSlot): string {
  return `${slot.lifetime}#${slot.version}`;
}

/// Whether a load of the path behind `prefix` is running: the ordinary claims leave the path's copies to its sweep until it ends.
function fenced(prefix: string): boolean {
  return (slotsOf.get(prefix)?.length ?? 0) > 0;
}

/// Whether a copy may still be paired with the load of `s`: it has not swept, is the newest load of its tab, verifies nothing and holds no copy yet.
function pairable(s: SlotState): boolean {
  return s.phase !== "swept" && !s.superseded && !s.verify && s.reserved === null;
}

/// Registers a pumped load of `path` as it begins, after the loads of that path that began before it. `verify` marks a load reserved to verify a Save here. A newer load of the same tab supersedes its earlier ones, and a copy held for one of those goes to the next load of its path.
export function beginLoadSlot(tabId: string, lifetime: string, version: number, path: string, opts: { verify?: boolean } = {}): LoadSlot {
  const at = copyPathOf(path);
  const slot: LoadSlot = { tabId, lifetime, version, prefix: at === null ? "" : copyPathPrefix(at) };
  const state: SlotState = { slot, verify: opts.verify === true, phase: "reading", superseded: false, reserved: null };
  const list = slotsOf.get(slot.prefix) ?? [];
  list.push(state);
  slotsOf.set(slot.prefix, list);
  slotStates.set(slot, state);
  for (const older of [...slotStates.values()]) {
    if (older === state || older.slot.tabId !== tabId || older.superseded) continue;
    older.superseded = true;
    handOn(older);
  }
  return slot;
}

/// The load of `slot` ended, however it ended. A copy held for it that it did not resume goes to the next load of its path still to sweep, or is offered; a copy its sweep could not take at once, granted while the load still ran, resumes into it now if it still may, or is decided; a claim its tab held across a load that ended before its sweep is decided again on the text the load left; once no load of the path runs, its offers are decided again.
export function endLoadSlot(slot: LoadSlot): void {
  const state = slotStates.get(slot);
  if (state === undefined) return;
  slotStates.delete(slot);
  if (state.phase === "reading") {
    // No sweep took these claims over (the load installed no hub, failed, or a newer load superseded it), and the fence kept the offers from deciding them while it ran: an offer decided on the text the tab showed before the load is withdrawn until the claim is decided again.
    for (const claim of claims.values()) {
      if (claim.lifetime !== slot.lifetime || claim.prefix !== slot.prefix || claim.hold === null || claim.hidden || claim.ended) continue;
      claim.redecide = true;
      claim.offer = null;
    }
  }
  state.phase = "swept";
  state.superseded = true;
  const list = slotsOf.get(slot.prefix) ?? [];
  const at = list.indexOf(state);
  if (at >= 0) list.splice(at, 1);
  if (list.length === 0) slotsOf.delete(slot.prefix);
  handOn(state);
  if (!doubtArmed()) {
    for (const claim of [...claims.values()]) {
      if (claim.late?.slot === slot && claim.hold !== null && !claim.ended) settleGrant(claim);
    }
  }
  scheduleRefresh();
}

/// Passes the copy held for `state` on: to the first load of its path still to be paired, else to the path's offers.
function handOn(state: SlotState): void {
  const taken = state.reserved;
  if (taken === null) return;
  state.reserved = null;
  const next = (slotsOf.get(state.slot.prefix) ?? []).find(pairable);
  if (next !== undefined) next.reserved = taken;
  else heldClaim(taken, state.slot.prefix, null, "own");
}

/// A copy this page holds that no load resumes, as a claim of its path: decided once a tab of the path shows it.
function heldClaim(t: Taken, prefix: string, lifetime: string | null, role: "own" | "extra"): Claim {
  const prior = claims.get(t.key);
  if (prior !== undefined && prior.hold !== t.hold) dropClaim(prior);
  const claim = makeClaim(t.key, t.id, prefix, t.writtenAt);
  claim.lifetime = lifetime;
  claim.role = role;
  claim.hold = t.hold;
  claim.redecide = true;
  scheduleRefresh();
  return claim;
}

/// What a load hands its sweep: its slot, the text it loaded, whether it still stands, and how to install a claimed copy into it.
export interface InstallSweep {
  readonly slot: LoadSlot;
  /// The hub's synced text S as loaded (equality compares against this, never tab.saved).
  readonly loaded: string;
  /// The load still stands: same tab, lifetime and load version, still loading.
  current(): boolean;
  /// Installs a claimed copy into this load with a fresh allocator; "busy" leaves the load as it is.
  resume(copy: ReplicaCopy, envelope: { id: string; lineage: readonly { id: string; upTo: number }[] }): "resumed" | "busy";
}

export type SweepEnd = "resumed" | "offered" | "none" | "ended";

/// What a pumped load whose read found no file hands the claim of a copy a closed page left at its path (`claimColdCopy`): its slot, whether it still stands, and how to bind a claimed copy into a hub of its own.
export interface ColdClaim {
  readonly slot: LoadSlot;
  /// The load still stands: the same tab, lifetime, load version, path and renames, untouched since it began, with no close holding its writes.
  current(): boolean;
  /// Restores the claimed copy into a hub of the tab's own, bound to the load, under an allocator the load leased, and commits that lease with its tail held (`AllocatorLease.commit`'s `holdTail`): answers that tail, which the claim runs once however it ends, after the copy's adoption where it adopts it. "busy" where nothing of it was bound, with no tail held.
  bind(copy: ReplicaCopy, envelope: { id: string; lineage: readonly { id: string; upTo: number }[] }): (() => void) | "busy";
}

/// The sweep of a pumped load's path, run once its hub is installed and before its pump dials; it answers once both of its passes are done. Sweeps of one path run in turn. It waits on no lock: every take is `ifAvailable`, and an answer slow to come counts as a refusal. After each await and before its one install it checks that the load still stands. A page without Web Locks, in doubt, or whose offers are not installed resumes nothing; its copies are offered once the tab shows its text.
///
/// The first pass pairs the full replica copies the page could take at once, newest first, with the path's loads still to be paired in the order they began (a claim this page already held for the load's tab, or an extra it showed, counts as taken): the load's own is resumed through `resume`, its id's hold kept with the tab until its run has gone, and one paired with a load still reading is held for that load. A copy equal to the loaded text is removed instead only when it is inert with an empty lineage. It pairs and removes only on a scan under the grants that listed and read every key; on one that did not, every copy taken goes to the second pass as it is. A copy this window reserved across its own reload is paired before any other, and one another window reserved is given back at once and counts as refused, as does an id granted once the page is in doubt or given back when a doubt was armed before the last take answered. The second pass leaves the rest to the offers: each copy taken becomes a claim of this tab, its own offer the newest taken, and each refused one waits for its id (one given back to a reload, for its reservation's end), a replica copy among them still able to resume into this load on a grant soon after it.
export async function sweepAtInstall(s: InstallSweep): Promise<SweepEnd> {
  const state = slotStates.get(s.slot);
  if (state === undefined || state.phase !== "reading") return s.current() ? "none" : "ended";
  state.phase = "sweeping";
  const prefix = s.slot.prefix;
  const before = sweepTails.get(prefix);
  let finish = (): void => {};
  const tail = new Promise<void>((resolve) => {
    finish = resolve;
  });
  sweepTails.set(prefix, tail);
  const late: Claim[] = [];
  let end: SweepEnd = "ended";
  try {
    if (before !== undefined) await before;
    end = await sweep(s, state, late);
    return end;
  } finally {
    state.phase = "swept";
    if (sweepTails.get(prefix) === tail) sweepTails.delete(prefix);
    const at = Date.now();
    const revision = localEditRevision(s.slot.lifetime);
    const address = loadAddress(s.slot);
    for (const claim of late) {
      if (claim.late?.slot !== s.slot) continue;
      if (end === "ended" || end === "resumed") {
        claim.late = null;
        // One granted while the sweep ran waited for it: it is decided as any other grant.
        if (claim.hold !== null) decide(claim);
      } else {
        claim.late.endedAt = at;
        claim.late.editRevision = revision;
        claim.late.address = address;
      }
    }
    handOn(state);
    finish();
    scheduleRefresh();
  }
}

async function sweep(s: InstallSweep, state: SlotState, late: Claim[]): Promise<SweepEnd> {
  const slot = s.slot;
  const prefix = slot.prefix;
  if (!s.current()) return "ended";
  const locks = pageLockManager();
  if (!installed || prefix === "" || locks === null || doubtArmed()) return "none";
  const gen = lifeGen();
  const { copies, superseded } = scan();
  // A copy held for this load by an earlier sweep is this load's first candidate.
  const reserved = state.reserved;
  state.reserved = null;
  const mine = reserved === null ? null : heldClaim(reserved, prefix, slot.lifetime, "own");
  const held: Claim[] = mine === null ? [] : [mine];
  const asked: Array<{ claim: Claim; answer: Promise<Hold | null> }> = [];
  let found = false;
  for (const c of copies) {
    if (copyPathPrefix(c.envelope) !== prefix || superseded.has(c.key)) continue;
    if (ownedByThisPage(c.key) || hiddenLoose.has(c.key)) continue;
    if (c.envelope.kind !== "not-chosen" && isOwnCopyId(c.envelope.id)) continue;
    found = true;
    // An unprotected copy is offered without a lock.
    if (!c.envelope.lock || c.envelope.kind === "not-chosen") continue;
    if ((c.value === null && c.unchecked === null) || leftAlone.get(c.key) === c.raw) continue;
    if (mine?.key === c.key || reservedFor(c.key)) continue;
    const existing = claims.get(c.key);
    if (existing === undefined) {
      const claim = newClaim(c, prefix);
      claim.lifetime = slot.lifetime;
      claim.role = "extra";
      asked.push({ claim, answer: takeNow(claim) });
      continue;
    }
    if (existing.hidden || existing.ended) continue;
    const ours = existing.lifetime === slot.lifetime || existing.lifetime === null || existing.role === "extra";
    if (!ours) continue;
    // A claim this page holds for this tab (kept across its reload), or an extra it shows, is taken already: this load takes it over.
    existing.lifetime = slot.lifetime;
    existing.offer = null;
    existing.redecide = true;
    if (existing.hold !== null) held.push(existing);
    else if (existing.take !== null && !state.verify && fullCopy(c) !== null) {
      existing.late = { slot, endedAt: null, editRevision: 0, address: null };
      late.push(existing);
    }
  }
  const answers = await Promise.all(asked.map((a) => a.answer));
  const refused: Claim[] = [];
  asked.forEach(({ claim }, i) => {
    // A grant the page gave back when a doubt was armed since is none: the name may be another window's now.
    const hold = sweepGrants.get(claim) === answers[i] ? answers[i] : null;
    sweepGrants.delete(claim);
    if (claim.ended) {
      hold?.release();
      return;
    }
    if (!hold) {
      refused.push(claim);
      return;
    }
    claim.hold = hold;
    if (yieldsToReload(claim)) refused.push(claim);
    else held.push(claim);
  });
  const standing = s.current() && !doubtArmed() && lifeGen() === gen;

  // The first pass: under each grant the key is read again; a full replica copy that still reads as one is paired, newest first, with the loads still to be paired, in the order they began. A scan under the grants that did not list and read every key pairs and removes nothing: a key it missed may hold a later generation that supersedes a copy, whose queued edits would then be sent again. Each copy held then goes to the second pass as it is, to be offered.
  const fresh = scan();
  const full: Array<{ claim: Claim; value: ReplicaValue; raw: string }> = [];
  for (const claim of held) {
    // A claim that ended or lost its hold while the sweep waited speaks for its key no more: another window may hold that id now.
    if (claim.ended || claim.hold === null) continue;
    const entry = readEntry(claim.key);
    if (entry === null || !fresh.complete || fresh.superseded.has(claim.key) || isOwnCopyId(claim.id)) continue;
    const value = state.verify ? null : fullCopy(entry);
    if (value === null) continue;
    if (standing && inert(value) && offerText(entry)?.text === s.loaded) {
      // Equal to what the load brought and naming no edit: nothing to resume or offer.
      if (!removeHeldKey(claim.key, entry.raw)) leftAlone.set(claim.key, entry.raw);
      dropClaim(claim);
      continue;
    }
    full.push({ claim, value, raw: entry.raw });
  }
  // The copy held for this load, then the copies this window reserved across its own reload, then the rest newest first.
  full.sort((a, b) => Number(b.claim === mine) - Number(a.claim === mine) || Number(b.claim.ours) - Number(a.claim.ours) || b.value.writtenAt - a.value.writtenAt);
  let resumed = false;
  if (standing) {
    // The copy held for this load is its own; any other goes to the loads still to be paired in the order they began, this one in its turn.
    const ownHeld = mine !== null && full[0]?.claim === mine;
    const order = (slotsOf.get(prefix) ?? []).filter((x) => pairable(x) && (x !== state || !ownHeld));
    if (ownHeld) order.unshift(state);
    for (const f of full) {
      const target = order.shift();
      if (target === undefined) break;
      if (target === state) {
        resumed = resumeInto(s, f.claim, f.value, f.raw);
        continue;
      }
      const hold = detach(f.claim);
      if (hold !== null) target.reserved = { key: f.claim.key, id: f.claim.id, hold, writtenAt: f.value.writtenAt };
    }
  }

  // The second pass: what no load resumed is this tab's to offer, its own offer the newest copy it holds; what was refused waits for its id.
  const taken = held.filter((c) => !c.ended && c.hold !== null).sort((a, b) => b.writtenAt - a.writtenAt);
  let hasOwn = [...claims.values()].some((c) => c.lifetime === slot.lifetime && c.role === "own" && !c.ended && !taken.includes(c));
  for (const claim of taken) {
    claim.lifetime = standing ? slot.lifetime : null;
    claim.role = hasOwn ? "extra" : "own";
    claim.redecide = true;
    claim.offer = null;
    hasOwn = true;
  }
  for (const claim of refused) {
    if (!state.verify && standing) {
      const entry = readEntry(claim.key);
      if (entry !== null && fullCopy(entry) !== null) {
        claim.late = { slot, endedAt: null, editRevision: 0, address: null };
        late.push(claim);
      }
    }
    if (claim.take === null && claim.retry === null) waitFor(claim);
  }
  if (!s.current()) return "ended";
  if (resumed) return "resumed";
  return found ? "offered" : "none";
}

/// Whether `key` is held for a load of its path that has not swept yet.
function reservedFor(key: string): boolean {
  for (const state of slotStates.values()) if (state.reserved?.key === key) return true;
  return false;
}

/// Asks for the claim's id once, `ifAvailable`, and answers its hold, or null when the name was refused or no answer came within `IMMEDIATE_TAKE_MS`; an answer that comes later is then the claim's, as a waiting claim's grant is. A grant that reaches the page in doubt goes back here, untouched, and answers null: the sweep waits for its other takes before it acts on any, and a page asleep meanwhile would keep the id from every window. A grant answered is the sweep's to act on (`sweepGrants`).
function takeNow(claim: Claim): Promise<Hold | null> {
  const locks = pageLockManager();
  if (locks === null) return Promise.resolve(null);
  const asking = new AbortController();
  claim.take = asking;
  return new Promise((resolve) => {
    let counted = false;
    const timer = setTimeout(() => {
      counted = true;
      resolve(null);
    }, IMMEDIATE_TAKE_MS);
    void locks.take(copyLockName(claim.id), claim, { ifAvailable: true }).then((hold) => {
      clearTimeout(timer);
      if (!counted) {
        if (claim.take === asking) claim.take = null;
        if (hold !== null && (claim.ended || doubtArmed())) {
          hold.release();
          resolve(null);
          return;
        }
        if (hold !== null) sweepGrants.set(claim, hold);
        resolve(hold);
        return;
      }
      if (claim.ended || claim.take !== asking) {
        hold?.release();
        return;
      }
      claim.take = null;
      if (hold) granted(claim, hold, lifeGen());
      else waitFor(claim);
    });
  });
}

/// Installs the claimed copy into the load of `s` under its fresh allocator. The tab's lifetime keeps the claim's hold until the copy's run has gone, the claimed key goes once the tab's own copy is proved, and the copy is stored now.
function resumeInto(s: InstallSweep, claim: Claim, value: ReplicaValue, raw: string): boolean {
  if (!s.current() || doubtArmed() || resumedLoads.has(loadKey(s.slot))) return false;
  if (s.resume(value.copy, { id: value.id, lineage: value.lineage as readonly LineageEntry[] }) !== "resumed") return false;
  adopt(s.slot, claim, value, raw);
  return true;
}

function adopt(slot: LoadSlot, claim: Claim, value: ReplicaValue, raw: string): void {
  adoptHold(slot, claim, value, raw);
  storeCopyNow(slot.lifetime);
}

/// The claim ends, and the tab's lifetime keeps its hold, its key to remove once a later copy of its own is proved, and its loss evidence (`adoptClaimHold`).
function adoptHold(slot: LoadSlot, claim: Claim, value: ReplicaValue, raw: string): void {
  const hold = detach(claim);
  resumedLoads.add(loadKey(slot));
  if (hold !== null) {
    adoptClaimHold(slot.lifetime, value.id, hold, { key: claim.key, gen: value.gen, value: raw, unverifiedLost: value.unverifiedLost });
  }
}

/// The grant of a copy a load could not take at once. Within `LATE_GRANT_MS` of that load's sweep, with the claim still that tab's and the tab untouched since (the same load's pump, at the address it held as the sweep ended, over an idle hub that resumed nothing, numbered nothing and asks nothing, no local edit, no save running or failed, no close that captured its text or discarded its copies), the copy resumes there: the load's pump is let go and a new one serves the resumed replica. It resumes only on a scan that listed and read every key and found no later generation of its history. A pump that follows its moved file or checks whether it is gone keeps the tab (`resumeTabDoc`). Answers whether it settled the claim; a claim whose tab is gone is let go untouched. Otherwise the caller offers the copy.
function resumeLate(claim: Claim): boolean {
  const late = claim.late!;
  claim.late = null;
  const { slot } = late;
  const tab = tabOfLifetime(slot.lifetime);
  if (tab === null || tab.id !== slot.tabId) {
    dropClaim(claim);
    scheduleRefresh();
    return true;
  }
  if (late.endedAt === null || Date.now() - late.endedAt > LATE_GRANT_MS) return false;
  if (claim.lifetime !== slot.lifetime || resumedLoads.has(loadKey(slot))) return false;
  if (localEditRevision(slot.lifetime) !== late.editRevision || !untouched(tab, slot, late.address)) return false;
  const entry = readEntry(claim.key);
  const value = entry === null ? null : fullCopy(entry);
  if (entry === null || value === null) return false;
  // Only a scan that listed and read every key lets the copy resume: a key it missed may hold a later generation that supersedes it, whose queued edits would then be sent again.
  const scanned = scan();
  if (!scanned.complete || scanned.superseded.has(claim.key) || isOwnCopyId(value.id)) return false;
  const hub = untrack(() => hubFor(tab.id));
  const allocator = copyFieldsOf(slot.lifetime).copyId;
  if (hub === undefined || allocator === null || hub.replica().clientId !== allocator) return false;
  const restored = restoreFromRecovery(value.copy, allocator, value.lineage as readonly LineageEntry[]);
  if (resumeTabDoc(tab, restored, slot.version) !== "resumed") return false;
  adopt(slot, claim, value, entry.raw);
  startReplicaSync(tab.id);
  scheduleRefresh();
  return true;
}

/// Whether the tab of a load is as that load left it: the load's pump still serves an idle hub that holds no number and asks nothing, at `address`, with no save running, failed or stopped, and no close has captured the tab's text (its barrier) or discarded its copies (the write fence).
function untouched(tab: FileTab, slot: LoadSlot, address: PumpAddress | null): boolean {
  if (tab.loading || tab.saveError) return false;
  if (closeBarrierRefuses({ lifetimes: [slot.lifetime] }) || isWriteFenced(slot.lifetime)) return false;
  return untrack(() => {
    const binding = pumpBindingOf(tab);
    if (binding?.version !== slot.version) return false;
    // A follow since moved the load's address, to another path or away and back: the tab no longer stands where the copy's text was written.
    if (!sameAddress(binding.address(), address)) return false;
    const hub = hubFor(tab.id);
    if (hub === undefined || hub.busy()) return false;
    const r = hub.replica();
    if (r.question !== null || lineageOf(r).length > 0) return false;
    const reading = replicaReading(tab.id);
    if (reading === null || reading.recordFailure !== null || reading.flushError !== null || reading.conflict || reading.stop !== null) return false;
    return replicaSettled(tab.id) === true;
  });
}

/// The address of the pump bound to the tab of `slot`'s load, or null where it holds none.
function loadAddress(slot: LoadSlot): PumpAddress | null {
  const tab = tabOfLifetime(slot.lifetime);
  const binding = tab === null ? null : untrack(() => pumpBindingOf(tab));
  return binding === null ? null : { ...binding.address() };
}

/// Whether `a` names the path and rename count `b` names: a return to the same path by renames counts as another address.
function sameAddress(a: PumpAddress, b: PumpAddress | null): boolean {
  return b !== null && a.path === b.path && a.renames === b.renames;
}

/// A copy a load whose read found no file may follow that file from: a whole replica under its protected key at the path (`fullCopy`), the highest of its history and named by no other's `preds`, naming the epoch it was synced in (its question's other side, else the base of the text it holds), neither this page's own nor held for another load of the path. Null unless exactly one copy is such: two, of one history or two, leave the page no way to tell which is the file's. Null too where the scan did not list and read every key, before the claim and under its grant alike: a key it missed may hold a later generation that supersedes the copy, whose edits would then be sent again.
function coldCandidate(scanned: Scan, prefix: string, state: SlotState): { c: Scanned; value: ReplicaValue } | null {
  if (!scanned.complete) return null;
  const found: Array<{ c: Scanned; value: ReplicaValue }> = [];
  for (const c of scanned.copies) {
    if (copyPathPrefix(c.envelope) !== prefix || scanned.superseded.has(c.key)) continue;
    const value = fullCopy(c);
    if (value === null || namedEpoch(value.copy) === null) continue;
    if (ownedByThisPage(c.key) || isOwnCopyId(value.id)) continue;
    if (state.reserved?.key !== c.key && reservedFor(c.key)) continue;
    found.push({ c, value });
  }
  return found.length === 1 ? found[0]! : null;
}

/// The epoch a copy's attach would name: its question's other side, else the base of the text it holds; null where it names none, a copy with no history to look up.
function namedEpoch(copy: ReplicaCopy): string | null {
  if (copy.question !== null) return copy.question.theirs.epoch;
  return copy.synced !== null && copy.base !== null ? copy.base.epoch : null;
}

/// A claim this load holds and installed nothing from is the tab's to offer: decided once the tab shows the text its load left.
function offerHeld(claim: Claim, slot: LoadSlot): void {
  const hasOwn = [...claims.values()].some((c) => c !== claim && c.lifetime === slot.lifetime && c.role === "own" && !c.ended);
  claim.lifetime = slot.lifetime;
  claim.role = hasOwn ? "extra" : "own";
  claim.redecide = true;
  claim.offer = null;
  scheduleRefresh();
}

/// The claim of a load whose read found no file at its path, where the tab had no hub, pump or buffer as the load began: the one copy a closed page left there that may say where the file went (`coldCandidate`) is claimed and bound into the load, whose pump then looks the file up from that copy's history. It takes the path's turn among its loads' sweeps, as a sweep does, and a copy an earlier sweep held for this load is taken as any other candidate is. Its id is asked for once, `ifAvailable`, as a sweep asks; a refusal or no answer within `IMMEDIATE_TAKE_MS` leaves the claim waiting, and its grant is decided as an offer. Nothing read before the grant is acted on: under it the copies are scanned and the key read again, and the grant goes to the offers with nothing installed where the key is gone, superseded or other bytes, another copy now qualifies, a key could not be listed or read, the copy is this page's own, the page may have slept or is in doubt, or the load no longer stands. A copy bound is adopted in that turn, before anything is stored: the tab's lifetime keeps the claim's hold and the copy's loss evidence, so the bound replica distrusts what the lost page may have sent; then the lease's held tail runs, so the first copy written names the claimed key in `preds`, and the tab's copy is stored. The load is checked again after the commit, after the adoption and after the store. True once the copy is bound, adopted and stored with the load still standing.
export async function claimColdCopy(s: ColdClaim): Promise<boolean> {
  const state = slotStates.get(s.slot);
  if (state === undefined || state.phase !== "reading") return false;
  state.phase = "sweeping";
  const prefix = s.slot.prefix;
  const before = sweepTails.get(prefix);
  let finish = (): void => {};
  const tail = new Promise<void>((resolve) => {
    finish = resolve;
  });
  sweepTails.set(prefix, tail);
  let bound = false;
  try {
    if (before !== undefined) await before;
    bound = await claimCold(s, state);
    return bound;
  } finally {
    // A load that bound nothing ends as any load that installed nothing: its slot reads as still reading until the load ends.
    state.phase = bound ? "swept" : "reading";
    if (sweepTails.get(prefix) === tail) sweepTails.delete(prefix);
    finish();
  }
}

async function claimCold(s: ColdClaim, state: SlotState): Promise<boolean> {
  const slot = s.slot;
  const prefix = slot.prefix;
  if (!s.current()) return false;
  const locks = pageLockManager();
  if (!installed || prefix === "" || locks === null || doubtArmed()) return false;
  const gen = lifeGen();
  const found = coldCandidate(scan(), prefix, state);
  if (found === null) return false;
  let claim: Claim;
  const reserved = state.reserved;
  if (reserved !== null && reserved.key === found.c.key) {
    state.reserved = null;
    claim = heldClaim(reserved, prefix, slot.lifetime, "own");
  } else {
    const existing = claims.get(found.c.key);
    if (existing !== undefined) {
      // A claim this page holds of the copy for this tab, or as an extra it shows, is taken over; one another tab shows, or one still waiting for its id, is left as it is.
      const ours = existing.lifetime === slot.lifetime || existing.lifetime === null || existing.role === "extra";
      if (existing.ended || existing.hidden || existing.hold === null || !ours) return false;
      claim = existing;
    } else {
      claim = newClaim(found.c, prefix);
      claim.lifetime = slot.lifetime;
      const answer = await takeNow(claim);
      // A grant the page gave back when a doubt was armed since is none: the name may be another window's now.
      const hold = sweepGrants.get(claim) === answer ? answer : null;
      sweepGrants.delete(claim);
      if (claim.ended) {
        hold?.release();
        return false;
      }
      if (hold === null) {
        if (claim.take === null && claim.retry === null) waitFor(claim);
        return false;
      }
      claim.hold = hold;
      if (yieldsToReload(claim)) return false;
    }
  }
  // Under the grant: the copies as they are now, and the key's own bytes.
  const now = coldCandidate(scan(), prefix, state);
  const entry = readEntry(claim.key);
  const value = entry === null ? null : fullCopy(entry);
  if (
    now?.c.key !== claim.key || entry === null || value === null || entry.raw !== found.c.raw ||
    lifeGen() !== gen || doubtArmed() || !s.current() || resumedLoads.has(loadKey(slot))
  ) {
    offerHeld(claim, slot);
    return false;
  }
  const tail = s.bind(value.copy, { id: value.id, lineage: value.lineage as readonly LineageEntry[] });
  if (tail === "busy") {
    offerHeld(claim, slot);
    return false;
  }
  // The commit's tail runs once on every way out, and after the adoption where there is one: run before it, its write would be the lifetime's first copy, naming no claimed key in `preds`, and proved current it would not be written again.
  let standing = false;
  try {
    // A load that no longer stands once the lease is committed gives the copy back unadopted.
    if (!s.current()) {
      offerHeld(claim, slot);
      return false;
    }
    adoptHold(slot, claim, value, entry.raw);
    // Checked again after the adoption's listeners (its distrust step): a load that no longer stands leaves the adopted copy with the tab's lifetime and starts nothing.
    standing = s.current();
  } finally {
    tail();
  }
  if (!standing) return false;
  storeCopyNow(slot.lifetime);
  // And after the store's listeners, before the load's end starts the pump.
  return s.current();
}

let installed = false;

/// Installs the offers once, after `installRecoveryCopies`: they are decided
/// again when a tab of a path loads, moves or closes, when the workspace
/// root arrives, when another window changes a recovery key, when a doubt
/// ends, when a claim's lock is lost and when the lock manager fails. A
/// doubt armed withdraws every request they have waiting.
export function installRecoveryOffers(): () => void {
  if (installed) return () => {};
  installed = true;
  const stops: Array<() => void> = [];
  stops.push(onRecoveryKeyChange(() => scheduleRefresh()));
  stops.push(
    onLifetimeChange((event, lifetime) => {
      if (event === "doubt-armed") {
        // The page may be put to sleep now. A request left waiting would be granted to it in its sleep the moment the id came free, and would keep the id from every other window, the copy's own next page load among them, until this page woke. Each claim stands with nothing asked, and asks again when the offers are next decided after the doubt.
        for (const claim of claims.values()) {
          claim.take?.abort();
          claim.take = null;
        }
        for (const asking of probes.values()) asking.abort();
        probes.clear();
        // A grant a sweep still waits to act on is held by nothing the page has read: it goes back as a request does.
        for (const hold of sweepGrants.values()) hold.release();
        sweepGrants.clear();
        return;
      }
      if (event === "doubt-ended") {
        for (const claim of [...claims.values()]) {
          if (!claim.hold || claim.offer) continue;
          settleGrant(claim);
        }
        // The probes withdrawn when the doubt was armed are sent again for what they still block.
        for (const [key, entry] of untrack(() => [...blocked])) probe(entry, key);
        const waiting = new Set<string>();
        for (const entry of hiddenLoose.values()) if (entry.lifetime !== null) waiting.add(entry.lifetime);
        for (const answered of waiting) retireAnswered(answered);
      }
      if (event === "lock-failed") {
        // The manager's word on every hold is gone: no claim speaks for its
        // key now, and no probe will answer. Each claim still gives its
        // hold back, so a window whose manager works can claim the copy;
        // this page removes no protected key without a lock it can prove.
        for (const claim of [...claims.values()]) dropClaim(claim);
        for (const state of slotStates.values()) {
          state.reserved?.hold.release();
          state.reserved = null;
        }
        probes.clear();
        blocked.clear();
      }
      if (event === "ended") {
        for (const claim of [...claims.values()]) if (claim.lifetime === lifetime) dropClaim(claim);
        for (const key of [...resumedLoads]) if (key.startsWith(`${lifetime}#`)) resumedLoads.delete(key);
        for (const [key, entry] of [...hiddenLoose]) if (entry.lifetime === lifetime) hiddenLoose.delete(key);
      }
      if (event === "stored") {
        retireAnswered(lifetime);
        // A tab's copy is stored again once a record of its own is proved.
        liftCovered();
        return;
      }
      scheduleRefresh();
    }),
  );
  stops.push(
    onLocksLost((names) => {
      for (const claim of [...claims.values()]) {
        if (names.has(copyLockName(claim.id))) {
          claim.hold = null;
          dropClaim(claim);
        }
      }
      for (const state of slotStates.values()) {
        if (state.reserved !== null && names.has(copyLockName(state.reserved.id))) state.reserved = null;
      }
      scheduleRefresh();
    }),
  );
  stops.push(
    $effect.root(() => {
      $effect(() => {
        trackLifetimeSet();
        for (const { tab } of lifetimeTabs()) {
          // A pumped tab is loaded by its load's end alone (`loaded`), and its classic saved text decides nothing of its offers. Only a load binds a pump, and its end moves `loading`, which runs this again, as the tab's close and a move of it to another path do.
          if (pumpBindingOf(tab) === null) void tab.saved;
          void tab.loading;
          void copyPathOf(tab.path);
        }
        untrack(scheduleRefresh);
      });
      // A pumped tab's loaded text is the server's text its replica last took (`loadedText`), which no field of the tab follows: the offers are decided again when it moves, by its identity, and not at every reading in between (a keystroke moves the reading and leaves it).
      let synced = new Map<string, unknown>();
      $effect(() => {
        trackLifetimeSet();
        const now = new Map<string, unknown>();
        for (const { lifetime, tab } of lifetimeTabs()) now.set(lifetime, replicaOf(tab)?.hub.replica().synced);
        const moved = [...now].some(([lifetime, text]) => synced.get(lifetime) !== text);
        synced = now;
        if (moved) untrack(scheduleRefresh);
      });
    }),
  );
  scheduleRefresh();
  return () => {
    for (const stop of stops) stop();
    for (const claim of [...claims.values()]) dropClaim(claim);
    for (const state of slotStates.values()) {
      state.reserved?.hold.release();
      state.reserved = null;
    }
    slotsOf.clear();
    slotStates.clear();
    sweepTails.clear();
    resumedLoads.clear();
    restoring.clear();
    offers.clear();
    blocked.clear();
    hiddenLoose.clear();
    leftAlone.clear();
    installed = false;
  };
}
