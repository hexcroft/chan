/// Recovery copies other page loads left, offered in the tabs of their path.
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
} from "./recoveryCodec";
import {
  copyLockName,
  copyStatus,
  copyPathOf,
  doubtArmed,
  failedMidLife,
  isOwnCopyId,
  lifeGen,
  lifetimeTabs,
  localEditRevision,
  lockFree,
  needsCopy,
  onLifetimeChange,
  onLocksLost,
  onRecoveryKeyChange,
  ownedByThisPage,
  pageLockManager,
  removeHeldKey,
  removeKey,
  storeCopyNow,
  tabBusy,
  tabOfLifetime,
  trackLifetimeSet,
} from "./recoveryCopies.svelte";
import { replicaText, restoreFromRecovery } from "./replica/replica";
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
}

const claims = new Map<string, Claim>();
const offers = new SvelteMap<string, readonly CopyOffer[]>();
/// Offers whose Restore was refused by a name another window holds, by key.
const blocked = new SvelteMap<string, string>();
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

function recoveryKeys(): string[] {
  const keys: string[] = [];
  try {
    const s = globalThis.localStorage;
    for (let i = 0; i < s.length; i++) {
      const key = s.key(i);
      if (key !== null && key.startsWith(RECOVERY_PREFIX)) keys.push(key);
    }
  } catch {
    // A store that refuses the walk offers what it listed.
  }
  return keys;
}

interface Scanned {
  key: string;
  envelope: CopyEnvelope;
  value: CopyValue | null;
  unchecked: string | null;
  raw: string;
}

/// Every readable copy, and the keys no reader may offer: a key a stored
/// copy's `preds` names at its generation, and every generation of a
/// history below its highest.
function scan(): { copies: Scanned[]; superseded: Set<string> } {
  const copies: Scanned[] = [];
  const named = new Set<string>();
  const top = new Map<string, number>();
  for (const key of recoveryKeys()) {
    const read = readRaw(key);
    if (!("raw" in read) || read.raw === null) continue;
    const c = classifyStored(key, read);
    let entry: Scanned | null = null;
    if (c.class === "valid") entry = { key, envelope: c.value, value: c.value, unchecked: null, raw: read.raw };
    else if (c.class === "unchecked" && c.envelope) entry = { key, envelope: c.envelope, value: null, unchecked: c.text, raw: read.raw };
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
  return { copies, superseded };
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

function loaded(tab: FileTab): boolean {
  return tab.saved !== undefined && !tab.loading;
}

/// The key prefix of the tab's path now, or null while it has none.
function prefixOf(tab: FileTab): string | null {
  const path = copyPathOf(tab.path);
  return path ? copyPathPrefix(path) : null;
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
  c.take?.abort();
  c.take = null;
  c.hold?.release();
  c.hold = null;
  claims.delete(c.key);
}

/// Decides every path's offers again from storage as it is now.
function refresh(): void {
  const { copies, superseded } = scan();
  const byPrefix = new Map<string, Array<{ lifetime: string; tab: FileTab }>>();
  // Tabs not loaded now, by lifetime, with their path's prefix.
  const reloading = new Map<string, string>();
  for (const { lifetime, tab } of lifetimeTabs()) {
    const prefix = prefixOf(tab);
    if (!prefix) continue;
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
    if (superseded.has(c.key) || isOwnCopyId(c.envelope.id) || ownedByThisPage(c.key) || hiddenLoose.has(c.key)) continue;
    const prefix = copyPathPrefix(c.envelope);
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

  // A tab reloading in place keeps each claim whose offer it showed while
  // the key stays a candidate, so its lock stays with this page. Other
  // claims of keys no longer candidates, or of paths no loaded tab shows,
  // end; their copies stay stored.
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
    if (claim.hidden) continue;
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
      if (!claim.redecide || kept.has(claim.key)) continue;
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
    if (!claim.offer || claim.hidden || claim.redecide || claim.lifetime === null || kept.has(claim.key)) continue;
    const role = claim.role === "own" ? 0 : 1;
    add(claim.lifetime, claim.offer, claim.offer.source === "unchecked" ? 3 + role : role, claim.writtenAt);
  }
  for (const [prefix, tabsOfPath] of byPrefix) {
    for (const { lifetime, tab } of tabsOfPath) {
      if (!ranked.has(lifetime)) ranked.set(lifetime, []);
      for (const { c, text, checked } of loose.get(prefix) ?? []) {
        if (text === tab.saved) continue;
        const offer: CopyOffer = {
          key: c.key,
          source: checked ? "loose" : "unchecked",
          text,
          writer: "unknown",
          lineage: checked ? c.envelope.lineage : "unknown",
        };
        add(lifetime, offer, checked ? 2 : 5, c.envelope.writtenAt);
      }
    }
  }
  for (const lifetime of [...offers.keys()]) if (!ranked.has(lifetime)) offers.delete(lifetime);
  for (const [lifetime, entries] of ranked) {
    const list = entries.sort((a, b) => a.rank - b.rank || b.writtenAt - a.writtenAt).map((e) => e.offer);
    const before = offers.get(lifetime) ?? [];
    if (before.length !== list.length || before.some((o, i) => o !== list[i] && !sameOffer(o, list[i]))) {
      offers.set(lifetime, list);
    }
  }
}

/// Whether `claim` showed its offer in a tab that is reloading the same
/// path now.
function keptAcrossReload(claim: Claim, reloading: ReadonlyMap<string, string>): boolean {
  return (
    claim.lifetime !== null &&
    reloading.get(claim.lifetime) === claim.prefix &&
    claim.hold !== null &&
    claim.offer !== null &&
    !claim.ended
  );
}

function sameOffer(a: CopyOffer, b: CopyOffer): boolean {
  return a.key === b.key && a.source === b.source && a.text === b.text && a.writer === b.writer && sameLineage(a.lineage, b.lineage);
}

function sameLineage(a: Lineage, b: Lineage): boolean {
  if (a === "unknown" || b === "unknown") return a === b;
  return a.length === b.length && a.every((e, i) => e.id === b[i].id && e.upTo === b[i].upTo);
}

/// One candidate per loading tab of the path, valid copies first and newest
/// first in load order, before any tab shows a second; the rest are extras
/// the path's first tab shows. A tab that arrives later takes over an
/// extra, the next in that order first, never another tab's own candidate.
/// A held claim that moves to another tab is decided again on that tab's
/// text, which may be the copy's own.
function assign(prefix: string, list: Scanned[], tabsOfPath: Array<{ lifetime: string; tab: FileTab }>): void {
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
    if (!claim.hold && !claim.take && !claim.ended) startClaim(claim);
  }
}

function newClaim(c: Scanned, prefix: string): Claim {
  const claim: Claim = {
    key: c.key,
    id: c.envelope.id,
    prefix,
    lifetime: null,
    role: "own",
    hold: null,
    take: null,
    value: null,
    offer: null,
    writtenAt: c.envelope.writtenAt,
    hidden: false,
    redecide: false,
    ended: false,
  };
  claims.set(c.key, claim);
  return claim;
}

/// Takes the claim's id: at once when free, else by one waiting request.
function startClaim(claim: Claim): void {
  const locks = pageLockManager();
  if (!locks) return;
  const name = copyLockName(claim.id);
  const gen = lifeGen();
  const waiting = new AbortController();
  claim.take = waiting;
  void locks.take(name, claim, { ifAvailable: true }).then((hold) => {
    if (claim.ended || claim.take !== waiting) {
      hold?.release();
      return;
    }
    if (hold) {
      claim.take = null;
      granted(claim, hold, gen);
      return;
    }
    locks.take(name, claim, { signal: waiting.signal }).then(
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
  });
}

function granted(claim: Claim, hold: Hold, gen: number): void {
  claim.hold = hold;
  // A grant during a doubt decides once the doubt ends; one that came
  // across an arm whose check has already answered decides now, on what it
  // reads under the hold: nothing read before the arm is acted on.
  void gen;
  if (doubtArmed()) return;
  decide(claim);
}

/// Decides a held claim on the value its key holds now: never while a doubt
/// is armed, and only for a loaded tab that still shows the claim's path (a
/// tab that reloads or moved compares its text with another file's copy).
function decide(claim: Claim): void {
  if (!claim.hold || claim.ended || doubtArmed()) return;
  const read = readRaw(claim.key);
  if (!("raw" in read) || read.raw === null) {
    // A key gone, or one this page cannot read, is neither offered nor
    // removed here; its lock goes.
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  const c = classifyStored(claim.key, read);
  const tab = claim.lifetime === null ? null : tabOfLifetime(claim.lifetime);
  const entry: Scanned | null =
    c.class === "valid"
      ? { key: claim.key, envelope: c.value, value: c.value, unchecked: null, raw: read.raw }
      : c.class === "unchecked" && c.envelope
        ? { key: claim.key, envelope: c.envelope, value: null, unchecked: c.text, raw: read.raw }
        : null;
  if (!entry || !tab || !loaded(tab) || prefixOf(tab) !== claim.prefix) {
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  const { superseded } = scan();
  if (superseded.has(claim.key)) {
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  const shown = offerText(entry);
  if (!shown) {
    leftAlone.set(claim.key, read.raw);
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  if (shown.checked && entry.value !== null && inert(entry.value) && shown.text === tab.saved) {
    if (!removeHeldKey(claim.key, read.raw)) leftAlone.set(claim.key, read.raw);
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  claim.value = read.raw;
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

/// Restores `offer` into the tab of `lifetime`: one attempt that never
/// waits. It refuses while the tab's editor is mid-input or the page is in
/// doubt, and while another window holds an id the copy's text may carry
/// (Restore then stays disabled until that id is free). `apply` puts the
/// text in the tab and reports whether it did. Once the tab's own copy is
/// proved, the offered key is removed and its claim let go.
///
/// Whatever the press waited on, it applies only if the page did not sleep
/// meanwhile, the tab is loaded and still shows the same path and text, a
/// claimed offer's claim still holds its lock and shows that offer in this
/// tab, and any other offer is still offered as it was read.
export async function restoreCopyOffer(lifetime: string, offer: CopyOffer, apply: () => boolean): Promise<RestoreAnswer> {
  if (doubtArmed()) return "doubt";
  const tab = tabOfLifetime(lifetime);
  if (!tab || !loaded(tab)) return "gone";
  if (tabBusy(tab.id)) return "busy";
  const pressRevision = localEditRevision(lifetime);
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
  if (offer.lineage === "unknown") {
    if (!(await uiConfirm(UNKNOWN_LINEAGE_CONFIRM))) return "cancelled";
  } else {
    const press = {};
    for (const entry of offer.lineage) {
      if (claim && entry.id === claim.id) continue;
      const locks = pageLockManager();
      if (!locks) continue;
      const hold = await locks.take(copyLockName(entry.id), press, { ifAvailable: true });
      if (!hold) {
        // A manager that failed during the take answers no probe.
        if (failedMidLife()) return "held";
        probe(entry.id, offer.key);
        return "held";
      }
      hold.release();
    }
  }
  if (carries && failedMidLife()) return "held";
  if (doubtArmed() || lifeGen() !== pressGen) return "doubt";
  if ((claimed || claim !== null) && !holdingFor(claim, lifetime, offer)) return "gone";
  const now = tabOfLifetime(lifetime);
  if (!now || !loaded(now) || prefixOf(now) !== pressPrefix || tabBusy(now.id) || localEditRevision(lifetime) !== pressRevision || now.content !== pressText) {
    return "changed";
  }
  if (!claimed && !stillOffered(lifetime, offer)) return "gone";
  if (!apply()) return "refused";
  retire(lifetime, offer, claim);
  return "applied";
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

const probes = new Set<string>();

/// Waits, through the page's one request for the name, until the id that
/// refused a Restore is free, then lets it go and re-enables Restore.
/// A page with no manager has no probe to run, so it disables nothing.
function probe(id: string, key: string): void {
  const locks = pageLockManager();
  if (!locks) return;
  blocked.set(key, id);
  if (probes.has(id)) return;
  probes.add(id);
  const owner = {};
  locks.take(copyLockName(id), owner).then(
    (hold) => {
      hold?.release();
      probes.delete(id);
      for (const [k, v] of [...blocked]) if (v === id) blocked.delete(k);
    },
    () => probes.delete(id),
  );
}

let installed = false;

/// Installs the offers once, after `installRecoveryCopies`: they are decided
/// again when a tab of a path loads, moves or closes, when the workspace
/// root arrives, when another window changes a recovery key, when a doubt
/// ends, when a claim's lock is lost and when the lock manager fails.
export function installRecoveryOffers(): () => void {
  if (installed) return () => {};
  installed = true;
  const stops: Array<() => void> = [];
  stops.push(onRecoveryKeyChange(() => scheduleRefresh()));
  stops.push(
    onLifetimeChange((event, lifetime) => {
      if (event === "doubt-ended") {
        for (const claim of [...claims.values()]) if (claim.hold && !claim.offer) decide(claim);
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
        probes.clear();
        blocked.clear();
      }
      if (event === "ended") {
        for (const claim of [...claims.values()]) if (claim.lifetime === lifetime) dropClaim(claim);
        for (const [key, entry] of [...hiddenLoose]) if (entry.lifetime === lifetime) hiddenLoose.delete(key);
      }
      if (event === "stored") {
        retireAnswered(lifetime);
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
      scheduleRefresh();
    }),
  );
  stops.push(
    $effect.root(() => {
      $effect(() => {
        trackLifetimeSet();
        for (const { tab } of lifetimeTabs()) {
          void tab.saved;
          void tab.loading;
          void copyPathOf(tab.path);
        }
        untrack(scheduleRefresh);
      });
    }),
  );
  scheduleRefresh();
  return () => {
    for (const stop of stops) stop();
    for (const claim of [...claims.values()]) dropClaim(claim);
    offers.clear();
    blocked.clear();
    hiddenLoose.clear();
    leftAlone.clear();
    installed = false;
  };
}
