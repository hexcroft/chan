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
  /// The offer was answered by a Restore whose copy could not be proved:
  /// the claim stays, hidden, so the key is neither offered nor removed.
  hidden: boolean;
  ended: boolean;
}

const claims = new Map<string, Claim>();
const offers = new SvelteMap<string, readonly CopyOffer[]>();
/// Offers whose Restore was refused by a name another window holds, by key.
const blocked = new SvelteMap<string, string>();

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
  return { copies, superseded };
}

/// The text an offer of `c` shows, or null when it holds none it can show.
function offerText(c: Scanned): { text: string; checked: boolean } | null {
  if (c.value === null) return c.unchecked === null ? null : { text: c.unchecked, checked: false };
  if (c.value.kind !== "replica") return { text: c.value.text, checked: true };
  try {
    return { text: replicaText(restoreFromRecovery(c.value.copy, "recovery-offer")), checked: true };
  } catch {
    const copy = c.value.copy as { text?: unknown; synced?: unknown };
    const text = typeof copy.text === "string" ? copy.text : typeof copy.synced === "string" ? copy.synced : null;
    return text === null ? null : { text, checked: false };
  }
}

/// A copy holding nothing to recover once its text is the loaded text: a
/// text form with no lineage, or a replica with nothing queued, asked,
/// pending or inherited over a known base.
function inert(value: CopyValue): boolean {
  if (!("copy" in value)) return Array.isArray(value.lineage) && value.lineage.length === 0;
  const copy = value.copy;
  if (copy.queue.length > 0 || copy.question !== null || copy.base === null) return false;
  if ((copy as { pendingReset?: unknown }).pendingReset || (copy as { poisoned?: unknown }).poisoned) return false;
  return Object.values(copy.held).every((h) => !(h as { inherited?: boolean }).inherited);
}

function loaded(tab: FileTab): boolean {
  return tab.saved !== undefined && !tab.loading;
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
  const tabs = lifetimeTabs().filter((t) => loaded(t.tab));
  const byPrefix = new Map<string, Array<{ lifetime: string; tab: FileTab }>>();
  for (const t of tabs) {
    const path = copyPathOf(t.tab.path);
    if (!path) continue;
    const prefix = copyPathPrefix(path);
    const list = byPrefix.get(prefix) ?? [];
    list.push(t);
    byPrefix.set(prefix, list);
  }
  const canClaim = pageLockManager() !== null;
  const candidates = new Map<string, Scanned[]>();
  const loose = new Map<string, Array<{ c: Scanned; text: string; checked: boolean }>>();
  for (const c of copies) {
    if (superseded.has(c.key) || isOwnCopyId(c.envelope.id) || ownedByThisPage(c.key) || hiddenLoose.has(c.key)) continue;
    const prefix = copyPathPrefix(c.envelope);
    if (!byPrefix.has(prefix)) continue;
    if (canClaim && c.envelope.lock && c.envelope.kind !== "not-chosen") {
      const list = candidates.get(prefix) ?? [];
      list.push(c);
      candidates.set(prefix, list);
      continue;
    }
    const shown = offerText(c);
    if (!shown) continue;
    const list = loose.get(prefix) ?? [];
    list.push({ c, ...shown });
    loose.set(prefix, list);
  }

  // Claims of keys no longer candidates, or of paths no loaded tab shows,
  // end; their copies stay stored.
  const wanted = new Set<string>();
  for (const list of candidates.values()) for (const c of list) wanted.add(c.key);
  for (const claim of [...claims.values()]) {
    if (!wanted.has(claim.key) && !claim.hidden) dropClaim(claim);
  }

  for (const [prefix, list] of candidates) {
    list.sort((a, b) => b.envelope.writtenAt - a.envelope.writtenAt);
    assign(prefix, list, byPrefix.get(prefix) ?? []);
  }

  const next = new Map<string, CopyOffer[]>();
  for (const claim of claims.values()) {
    if (!claim.offer || claim.hidden || claim.lifetime === null) continue;
    const list = next.get(claim.lifetime) ?? [];
    list.push(claim.offer);
    next.set(claim.lifetime, list);
  }
  for (const [prefix, tabsOfPath] of byPrefix) {
    const extra = (loose.get(prefix) ?? []).sort((a, b) => Number(b.checked) - Number(a.checked) || b.c.envelope.writtenAt - a.c.envelope.writtenAt);
    for (const { lifetime, tab } of tabsOfPath) {
      const list = next.get(lifetime) ?? [];
      for (const { c, text, checked } of extra) {
        if (text === tab.saved) continue;
        list.push({
          key: c.key,
          source: checked ? "loose" : "unchecked",
          text,
          writer: "unknown",
          lineage: checked ? c.envelope.lineage : "unknown",
        });
      }
      next.set(lifetime, list);
    }
  }
  for (const lifetime of [...offers.keys()]) if (!next.has(lifetime)) offers.delete(lifetime);
  for (const [lifetime, list] of next) {
    const before = offers.get(lifetime) ?? [];
    if (before.length !== list.length || before.some((o, i) => o !== list[i] && !sameOffer(o, list[i]))) {
      offers.set(lifetime, list);
    }
  }
}

function sameOffer(a: CopyOffer, b: CopyOffer): boolean {
  return a.key === b.key && a.source === b.source && a.text === b.text && a.writer === b.writer;
}

/// One candidate per loading tab of the path, newest first in load order,
/// before any tab shows a second; the rest are extras the path's first tab
/// shows. A tab that arrives later takes over an extra, the oldest first,
/// never another tab's own candidate.
function assign(prefix: string, list: Scanned[], tabsOfPath: Array<{ lifetime: string; tab: FileTab }>): void {
  const lifetimesOfPath = new Set(tabsOfPath.map((t) => t.lifetime));
  const ofPath = list.map((c) => claims.get(c.key) ?? newClaim(c, prefix));
  for (const claim of ofPath) {
    if (claim.lifetime !== null && !lifetimesOfPath.has(claim.lifetime)) claim.lifetime = null;
  }
  for (const { lifetime } of tabsOfPath) {
    if (ofPath.some((c) => c.lifetime === lifetime && c.role === "own")) continue;
    const free = ofPath.find((c) => c.lifetime === null);
    const taken = free ?? [...ofPath].reverse().find((c) => c.role === "extra" && !c.hidden);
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
    hidden: false,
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

/// Decides a held claim on the value its key holds now.
function decide(claim: Claim): void {
  if (!claim.hold || claim.ended) return;
  const read = readRaw(claim.key);
  if (!("raw" in read)) return;
  if (read.raw === null) {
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
  if (!entry || !tab) {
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
  if (shown && shown.checked && entry.value !== null && inert(entry.value) && shown.text === tab.saved) {
    removeHeldKey(claim.key, read.raw);
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  if (!shown) {
    dropClaim(claim);
    scheduleRefresh();
    return;
  }
  claim.value = read.raw;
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
export async function restoreCopyOffer(lifetime: string, offer: CopyOffer, apply: () => boolean): Promise<RestoreAnswer> {
  if (doubtArmed()) return "doubt";
  const tab = tabOfLifetime(lifetime);
  if (!tab) return "gone";
  if (tabBusy(tab.id)) return "busy";
  const pressRevision = localEditRevision(lifetime);
  const pressText = tab.content;
  const claim = claims.get(offer.key) ?? null;
  // A secure page whose manager failed mid-life cannot tell which window of
  // its origin carries these edits, so Restore of a copy that may carry some
  // stays off; an insecure origin never had locks and applies the text.
  const carries = offer.lineage === "unknown" || offer.lineage.length > 0;
  if (carries && lockFree() && pageLockManager() === null && failedMidLife()) return "held";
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
        probe(entry.id, offer.key);
        return "held";
      }
      hold.release();
    }
  }
  if (doubtArmed()) return "doubt";
  // A claim whose lock went while the press waited no longer speaks for
  // the key: another window may hold it now.
  if (claim && (claim.ended || claim.hold === null)) return "gone";
  const now = tabOfLifetime(lifetime);
  if (!now || tabBusy(now.id) || localEditRevision(lifetime) !== pressRevision || now.content !== pressText) return "changed";
  if (!apply()) return "refused";
  retire(lifetime, offer, claim);
  return "applied";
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

/// Removes an answered offer's key: a protected key only under the live
/// claim that holds its lock (a page that cannot prove the lock leaves it
/// and stops showing it), an unprotected key by its exact key.
function removeOffered(offer: CopyOffer, claim: Claim | null): void {
  const parts = parseCopyKey(offer.key);
  const protectedKey = parts === null || parts.gen === null;
  if (claim && claim.hold !== null && !claim.ended) {
    if (claim.value !== null) removeHeldKey(claim.key, claim.value);
    dropClaim(claim);
    hiddenLoose.delete(offer.key);
  } else if (!protectedKey) {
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
/// could not be kept then are retired now.
function retireAnswered(lifetime: string): void {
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
function probe(id: string, key: string): void {
  blocked.set(key, id);
  const locks = pageLockManager();
  if (!locks || probes.has(id)) return;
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
/// again when a tab of a path loads or closes, when another window changes a
/// recovery key, when a doubt ends and when a claim's lock is lost.
export function installRecoveryOffers(): () => void {
  if (installed) return () => {};
  installed = true;
  const stops: Array<() => void> = [];
  stops.push(onRecoveryKeyChange(() => scheduleRefresh()));
  stops.push(
    onLifetimeChange((event, lifetime) => {
      if (event === "doubt-ended") {
        for (const claim of claims.values()) if (claim.hold && !claim.offer) decide(claim);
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
          void tab.path;
          void tab.saved;
          void tab.loading;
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
    installed = false;
  };
}
