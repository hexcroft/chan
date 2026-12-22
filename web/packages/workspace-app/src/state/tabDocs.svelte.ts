/// Which tabs' text a hub holds. A tab whose successful load found its text eligible, in a page that had not opted out of live sync as that load started (`liveSyncOptedOut`), holds a Mirror from then on: its editor views mirror the hub's replica and every write of its text goes through the hub. Any other tab is "legacy", or has no entry before its first load installs, and its editors keep their own value sync.
///
/// The load that installs a hub binds a pump to it where the sync module is loaded: the pump is the tab's one writer, and nothing writes the tab's text whole. With no sync module (a test that never loads it) the hub saves classically with no live session. Whether a tab holds a hub, and which of the two the hub is, the load decides at its install and nothing else changes: a stored key, a remount, a rename or a lost transport leaves it as it is until the tab's next successful load or its end.
///
/// The entry sits beside the tab, keyed by its id, never on the tab object:
/// a move or a step of Hybrid Nav puts a copy of the tab in its place, and
/// the copy keeps the entry. Each publication of a hub finds its tab again by
/// id, so the copy the layout holds now takes the write, and a hub that is no
/// longer its id's entry writes nothing.
///
/// This module imports nothing at runtime from the tab or session modules or the network: the tab module hands it the resolver and the two writers once, at load, and the sync module hands it the pump factory at its own. A pumped hub numbers its edits under its lifetime's allocator, which the recovery registry owns: the hub asks it whether numbering is allowed and for a fresh allocator.

import { untrack } from "svelte";
import { createSubscriber } from "svelte/reactivity";
import type { FileResponse } from "../api/types";
import { isEditableText, isExcalidraw } from "./fileTypes";
import { newUuid } from "./ids";
import { freshAllocator, numberingAllowed } from "./recoveryCopies.svelte";
import { createMirror, type Mirror } from "./replica/mirror";
import type { PumpReading, ReplicaPump } from "./replica/pump";
import { isReplicaEligible, loadReplica, queueOf, unprovedRetirements, type AskWhy, type Replica, type ReplicaLoad } from "./replica/replica";
import { readStorageFlag } from "./storage";
import type { FileTab } from "./tabs.svelte";
import { windowCaps } from "./windowCaps";
import { isDraftPath } from "./workspace.svelte";

export type TabDoc = Mirror | "legacy";

export interface TabDocsDeps {
  /// The file tab the layout holds for `id` now.
  liveTab(id: string): FileTab | undefined;
  setContent(tab: FileTab, text: string): void;
  setCaret(tab: FileTab, from: number, to: number): void;
}

export type InstallEnd = "created" | "reseeded" | "retired" | "legacy" | "busy" | "ineligible";

/// The load an install comes from: the tab's load counter for it, whether it replaces the tab's only copy by the person's choice, and whether the tab holds text its classic writer has not written (`holdsUnsavedText` of a tab no pump holds). `optedOut` is what the load found as it started (`liveSyncOptedOut`): the install never asks again, so the load that took no turn at its path and leased no allocator installs no pump. `clientId` is the allocator the load leased for a pumped install (`leaseAllocator`): the new replica numbers under it from 1. A classic install, or a pumped one with none, numbers under an id of its own. `verify` is the text the file must hold before a pumped load may stand on it (a load after Save here): its pump checks the first attach answer against it.
export interface InstallLoad {
  readonly version: number;
  readonly discard: boolean;
  readonly unsaved?: boolean;
  readonly clientId?: string;
  readonly verify?: string;
  readonly optedOut?: boolean;
}

/// The load a pump serves: a tab, the lifetime and load counter of the tab then, and the path its load read. `verify` is the text the file must hold before the load may stand on it, where the load was reserved to verify one.
export interface PumpBinding {
  readonly tabId: string;
  readonly tabLifetimeId: string;
  readonly version: number;
  readonly path: string;
  readonly verify?: string;
}

/// What the sync module hands the registry, once, at its load.
export interface ReplicaSync {
  /// A pump, not started, for the pumped load `binding` names over `hub`. `alive` answers whether the binding still stands; `changed` says the pump's reading may have moved.
  create(binding: PumpBinding, hub: Mirror, hooks: { alive(): boolean; changed(): void }): ReplicaPump;
  /// Stores the tab's recovery copy now: true once it is proved.
  storeNow(tabId: string): boolean;
  /// The reading of a pumped tab may have moved. Called outside every view's update, so the sync module may write the tab's own fields.
  readingMoved(tabId: string): void;
}

/// Why a pumped tab's text may be lost if the page went away now, from its replica and its pump.
export type ReplicaRisk =
  | "queued"
  | "held-input"
  | "question"
  | "reset"
  | "stopped"
  | "missing"
  | "record-failure"
  | "flush-error"
  | "conflict"
  | "size-block"
  | "unsettled";

/// One tab id's entry, which a reader in a derived or an effect follows
/// alone: another id's entry coming or going re-runs nothing of this one's.
///
/// The value is a plain field whose readers subscribe, and not a `$state`:
/// an id is often first read in a derived or an effect, and a source made
/// while one runs belongs to that run, which never comes to depend on it.
/// Made on its first read or write, an entry writes nothing as it is made.
class Entry {
  #doc: TabDoc | undefined = undefined;
  #changed: (() => void) | null = null;
  readonly #follow = createSubscriber((changed) => {
    this.#changed = changed;
    return () => {
      this.#changed = null;
    };
  });
  #readingChanged: (() => void) | null = null;
  readonly #followReading = createSubscriber((changed) => {
    this.#readingChanged = changed;
    return () => {
      this.#readingChanged = null;
    };
  });

  /// Tracked where it is read in a derived or an effect.
  read(): TabDoc | undefined {
    this.#follow();
    return this.#doc;
  }

  peek(): TabDoc | undefined {
    return this.#doc;
  }

  write(doc: TabDoc | undefined): void {
    if (doc === this.#doc) return;
    this.#doc = doc;
    this.#changed?.();
  }

  /// Follows the id's pump reading where it is read in a derived or an effect: its binding coming or going, and every move of its reading.
  followReading(): void {
    this.#followReading();
  }

  readingMoved(): void {
    this.#readingChanged?.();
  }

  /// Empties an entry that has left the registry and tells its readers so,
  /// even where it held nothing: a reader that runs again finds its id's
  /// entry anew, where one that kept this one would miss every later write.
  evict(): void {
    this.#doc = undefined;
    this.#changed?.();
    this.#readingChanged?.();
  }
}

/// A pump and the load it is bound to.
interface Bound {
  readonly binding: PumpBinding;
  readonly hub: Mirror;
  readonly pump: ReplicaPump;
  /// The tab left the path or the lifetime the pump was bound to while the hub still holds it: the pump has retired, or does at its next turn.
  lost: boolean;
  /// The load started the pump (`startReplicaSync`): until then it dials nothing.
  started: boolean;
}

let deps: TabDocsDeps | null = null;
let sync: ReplicaSync | null = null;
const entries = new Map<string, Entry>();
/// The pump of each pumped hub, by tab id. An entry here never outlives its hub's entry above.
const bound = new Map<string, Bound>();
/// Every hub a pump was ever bound to. Its base is the server's word alone, whatever binding it holds now, so nothing reinstalls it from the tab's fields and a whole-text write into it is numbered as one built update.
const pumpedHubs = new WeakSet<Mirror>();
/// Hubs whose pump has a kick queued for the end of the current turn.
const kicksQueued = new Set<Mirror>();
/// Per tab id, whether its mounted editor holds the focus, as the tab's host
/// answers it: undefined while no editor is mounted.
const focusProbes = new Map<string, () => boolean | undefined>();
/// Per tab id, the probe's answer taken just before its entry changed
/// between a hub and none, for the mount that replaces the editor.
const focusHandoffs = new Map<string, boolean>();

export function configureTabDocs(d: TabDocsDeps): void {
  deps = d;
}

/// The sync module hands over its pump factory here (null: none, as in a test that never loads it). Without one no load is pumped.
export function configureReplicaSync(s: ReplicaSync | null): void {
  sync = s;
}

/// Read inside a derived or an effect, it follows this id's entry alone,
/// whether the id has one or not.
export function tabDocFor(id: string): TabDoc | undefined {
  return entryOf(id).read();
}

export function hubFor(id: string): Mirror | undefined {
  const doc = tabDocFor(id);
  return doc === "legacy" ? undefined : doc;
}

/// Whether the page has opted out of live sync: `chan.docsync` stored as "0", "off" or "false", or a page whose storage is missing or whose read throws. A load asks once, as it starts, and carries the answer to its install (`InstallLoad.optedOut`). Nothing else asks, so a tab keeps what its load gave it whatever the key says later.
export function liveSyncOptedOut(): boolean {
  return !readStorageFlag("chan.docsync", true);
}

/// The server's cap on editable text, where it is one: a positive safe
/// integer. Nothing is coerced, so a cap that is missing or malformed leaves
/// the text with no hub.
export function replicaBudget(v: unknown): number | null {
  return typeof v === "number" && Number.isSafeInteger(v) && v > 0 ? v : null;
}

/// The load a hub takes `content` from, or null where the text may not have
/// one: no valid budget, a board, a window with no workspace, a draft, a
/// drawing or a path with no text, a carriage return (the replica splits
/// lines on "\n" alone, the editors on every line end), or more UTF-8 bytes
/// than the budget.
function hubLoad(tab: FileTab, content: string, budget: number | null, tokens: Pick<ReplicaLoad, "authorityEpoch" | "authorityVersion" | "mtimeNs">): ReplicaLoad | null {
  if (budget === null || tab.mode === "canvas") return null;
  const load: ReplicaLoad = {
    workspaceWindow: windowCaps.workspace,
    draft: isDraftPath(tab.path),
    editableText: isEditableText(tab.path) && !isExcalidraw(tab.path),
    content,
    ...tokens,
    maxEditableBytes: budget,
  };
  return isReplicaEligible(load) ? load : null;
}

/// Decides the tab's entry at a load's install, before the load writes the tab's text. A created or reseeded hub writes that text through its sink, so the load leaves `content` alone; after "retired" or "legacy" the load writes it as it always has. "busy" installs nothing: a view still composes or holds input CodeMirror has not read, or the tab's pump still holds work the server has not settled and the load is not the person's choice to replace it (`load.discard`). The load ends as one whose tab was edited while it read.
///
/// A load of a page that had opted out of live sync as it started (`load.optedOut`) installs no hub, as one whose text may not have a hub does: the tab is "legacy" from there and saves classically.
///
/// The load picks the hub's kind: pumped where the sync module is loaded, classic otherwise. A reseed keeps the hub where the kind stays; a change of kind gives the tab a new hub, whose options and sinks are the new kind's. The pump of the load before retires before the new replica goes in, so nothing of it reads or sends over that replica, and the new one is bound here and started by the load once it has written the tab's tokens (`startReplicaSync`).
///
/// A load that would make a pump the writer of a tab whose classic writer holds unsaved text is "busy" too, unless the person chose to replace that text: a pumped load starts from the file's text alone and never takes a classic buffer into its queue, so its install would drop the text. The text is stored first, as a pumped predecessor's is.
///
/// A pumped replica numbers from 1 under the allocator the load leased (`load.clientId`), never under its predecessor's id, whose numbers the server may already hold. Its hub asks the tab's lifetime whether numbering is allowed and for a fresh allocator at the last number.
///
/// A load reserved to verify a text (`load.verify`) installs a pumped hub or nothing: only a pump checks the first attach answer against that text. Where the text may not have a hub (the file read is not editable, or the text is over its budget), or the load would not be pumped (the page had opted out, or the sync module is not loaded), it ends "ineligible" with the tab's text stored and its hub, pump and entry as they were. No other load ends so.
export function installTabDoc(tab: FileTab, r: FileResponse, load: InstallLoad = { version: 0, discard: false }): InstallEnd {
  const before = entries.get(tab.id)?.peek();
  const hub = before === "legacy" ? undefined : before;
  if (hub?.busy()) return "busy";
  const prior = hub === undefined ? undefined : boundTo(tab.id, hub);
  if (prior !== undefined && !load.discard && !boundSettled(prior)) {
    // The text past the server's word is the person's: it is stored before the load is refused, so it is kept whatever the page does next.
    sync?.storeNow(tab.id);
    return "busy";
  }
  const eligible = load.optedOut === true ? null : hubLoad(tab, r.content, replicaBudget(r.max_editable_bytes), {
    authorityEpoch: r.authority_epoch ?? null,
    authorityVersion: r.authority_version ?? null,
    mtimeNs: r.mtime_ns ?? null,
  });
  const pumped = sync !== null;
  if (load.verify !== undefined && (eligible === null || !pumped)) {
    // Retiring the hub here would leave the text the load was to verify with no pump to check it and no writer that holds it as unsaved. It is stored, and the hub that holds it stays.
    sync?.storeNow(tab.id);
    return "ineligible";
  }
  if (eligible === null) {
    if (hub === undefined) {
      entryOf(tab.id).write("legacy");
      return "legacy";
    }
    retireHub(tab.id, hub, "legacy");
    return "retired";
  }
  if (pumped && prior === undefined && load.unsaved === true && !load.discard) {
    sync?.storeNow(tab.id);
    return "busy";
  }
  const replica = loadReplica(eligible, pumped ? load.clientId ?? newUuid() : newUuid());
  if (hub !== undefined && pumped === (prior !== undefined)) {
    unbind(tab.id);
    if (hub.install(replica, eligible.maxEditableBytes) !== "applied") return "busy";
    if (pumped) bindPump(tab, hub, load.version, load.verify);
    return "reseeded";
  }
  if (hub !== undefined) retireHub(tab.id, hub, null);
  else noteFocus(tab.id);
  const created = createMirror(replica, eligible.maxEditableBytes, sinksFor(tab.id, () => created, pumped),
    pumped ? allocatorOptions(tab.tabLifetimeId) : {});
  entryOf(tab.id).write(created);
  installProbe();
  publishText(tab.id, created, created.text());
  if (pumped) bindPump(tab, created, load.version, load.verify);
  return "created";
}

/// Starts the pump the tab's last install bound, once the load has written the tab's tokens and its sweep of recovery copies has ended. Nothing for a tab no pump holds; a pump already started goes on as it is.
export function startReplicaSync(tabId: string): void {
  const b = bound.get(tabId);
  if (b === undefined) return;
  b.started = true;
  b.pump.start();
}

/// Whether a load that found `optedOut` as it started installs a pump where its text may have a hub: the page had not opted out and the sync module is loaded. A load leases an allocator only then.
export function loadsPumped(optedOut: boolean): boolean {
  return sync !== null && !optedOut;
}

/// Whether a load of `path` that found `optedOut` as it started may install a pumped hub, by what is known before its read: it would be pumped (`loadsPumped`), in a workspace window, and the path is a file's editable text, not a draft or a drawing. The read may still find the text ineligible (its size, a carriage return, a board).
export function loadMayBePumped(path: string, optedOut: boolean): boolean {
  return loadsPumped(optedOut) && windowCaps.workspace && !isDraftPath(path) && isEditableText(path) && !isExcalidraw(path);
}

/// Whether a pump was ever bound to `hub`: its queue numbers under its lifetime's allocator, so a write of a whole text into it is one built update (`personBuiltWrite`).
export function hubWasPumped(hub: Mirror): boolean {
  return pumpedHubs.has(hub);
}

/// Puts `replica`, rebuilt from a recovery copy, into the hub of `tab`'s pumped load `version` in place of what that load installed (a resume). The load's pump retires before the replica goes in, so nothing of it reads or sends over the new one, and a new pump is bound to the same load, started at once where the one it replaces had started; a load still sweeping starts it when the sweep ends (`startReplicaSync`). "busy" changes nothing and keeps the old binding: no pump of `tab`'s lifetime and of that load holds the tab's hub, the tab left the binding's path, or a view still composes or holds input CodeMirror has not read.
export function resumeTabDoc(tab: FileTab, replica: Replica, version: number): "resumed" | "busy" {
  const b = untrack(() => boundOf(tab.id));
  if (sync === null || b === undefined || b.lost || leftBinding(b)) return "busy";
  if (b.binding.tabLifetimeId !== tab.tabLifetimeId || b.binding.path !== tab.path || b.binding.version !== version) return "busy";
  const hub = b.hub;
  if (hub.retired || hub.busy()) return "busy";
  unbind(tab.id);
  // The checks above leave install nothing to refuse it for.
  if (hub.install(replica, hub.budget) !== "applied") return "busy";
  bindPump(tab, hub, version);
  if (b.started) startReplicaSync(tab.id);
  return "resumed";
}

/// S of the pumped hub of `tabId`: the text the server held at its base, or the loaded text before any attach; null where its replica holds none (a plain state), undefined for a tab no pump holds. Untracked. A recovery copy of a pumped tab is equal to its file when it equals this, never the tab's saved text.
export function replicaSynced(tabId: string): string | null | undefined {
  return untrack(() => {
    const b = boundOf(tabId);
    return b === undefined ? undefined : b.hub.replica().synced?.toString() ?? null;
  });
}

/// The allocator the replica of the pump bound to `tab`'s lifetime numbers under, with the highest number it still has unconfirmed under it, queued or retired and not yet proved spent: what an install that replaces that replica throws away. The id is named because it need not be the lifetime's copy id: a lifetime that moved to a fresh allocator its replica has not taken still holds the run under the allocator before. Null where nothing is, or no pump holds the tab. Untracked.
export function unconfirmedUnderAllocator(tab: FileTab): { id: string; upTo: number } | null {
  const b = untrack(() => boundOf(tab.id));
  if (b === undefined || b.binding.tabLifetimeId !== tab.tabLifetimeId) return null;
  const r = b.hub.replica();
  let upTo = 0;
  for (const u of queueOf(r)) if (u.client === r.clientId && u.seq > upTo) upTo = u.seq;
  for (const s of unprovedRetirements(r)) if (s.id === r.clientId && s.upTo > upTo) upTo = s.upTo;
  return upTo > 0 ? { id: r.clientId, upTo } : null;
}

/// The runs the pump bound to `tab`'s lifetime still has unconfirmed under ids other than its replica's allocator (a resumed copy's), queued or retired and not yet proved spent, each id by its highest number: what an install that replaces that replica throws away beside `unconfirmedUnderAllocator`. Empty where nothing is, or no pump holds the tab. Untracked.
export function unconfirmedInherited(tab: FileTab): Array<{ id: string; upTo: number }> {
  const b = untrack(() => boundOf(tab.id));
  if (b === undefined || b.binding.tabLifetimeId !== tab.tabLifetimeId) return [];
  const r = b.hub.replica();
  const top = new Map<string, number>();
  for (const u of queueOf(r)) if (u.client !== r.clientId && u.seq > (top.get(u.client) ?? 0)) top.set(u.client, u.seq);
  for (const s of unprovedRetirements(r)) if (s.id !== r.clientId && s.upTo > (top.get(s.id) ?? 0)) top.set(s.id, s.upTo);
  return [...top].map(([id, upTo]) => ({ id, upTo }));
}

/// The hub of the pump bound to `tab`'s lifetime, with the load generation that pump serves; null where none is. What the recovery registry stores a full copy from. Tracked as `replicaReading` is.
export function replicaOf(tab: FileTab): { hub: Mirror; load: number } | null {
  entryOf(tab.id).followReading();
  const b = boundOf(tab.id);
  return b === undefined || b.binding.tabLifetimeId !== tab.tabLifetimeId ? null : { hub: b.hub, load: b.binding.version };
}

/// A file install that is not a load (a conflict's answer, a sibling's save) over the hub `tab` holds. The caller has already found the hub not busy and written the tab's saved text and tokens, from which the new replica takes its base. "reseeded": the hub took `text` and its sink wrote `content`. "retired": the text may not have a hub, the tab is legacy from here, and the caller writes `content` itself. "kept": a pump holds the hub, or held it once, whose base is the server's word alone, never the tab's fields, so nothing is installed and the caller leaves the tab's text and tokens as they are. null: the tab holds no hub and the caller keeps its own path, since only a load creates one. A replica rebuilt from a recovery copy goes in through `resumeTabDoc`, never here.
export function reinstallTabDoc(tab: FileTab, text: string, budget: number): "reseeded" | "retired" | "kept" | null {
  const hub = hubFor(tab.id);
  if (hub === undefined) return null;
  if (boundTo(tab.id, hub) !== undefined || pumpedHubs.has(hub)) return "kept";
  const load = hubLoad(tab, text, budget, {
    authorityEpoch: tab.authorityEpoch ?? null,
    authorityVersion: tab.authorityVersion ?? null,
    mtimeNs: tab.savedMtimeNs ?? null,
  });
  if (load !== null && hub.install(loadReplica(load, newUuid()), budget) === "applied") return "reseeded";
  retireHub(tab.id, hub, "legacy");
  return "retired";
}

/// The tab is leaving the paths a hub may hold (a save as a new draft): its
/// hub retires and the tab is legacy until a load says otherwise.
export function retireTabDoc(id: string): void {
  const hub = hubFor(id);
  if (hub !== undefined) retireHub(id, hub, "legacy");
}

/// Keeps an entry exactly while its id is a file tab of the layout. Called
/// once at the end of each operation that removes tabs, never inside one,
/// where a tab parked or matched elsewhere is out of the layout for a moment.
/// An entry that goes leaves the map before its readers hear of it, so a
/// reader that runs again finds a new entry for its id, never the old one.
export function reapTabDocs(liveIds: ReadonlySet<string>): void {
  for (const [id, entry] of [...entries]) {
    if (liveIds.has(id)) continue;
    unbind(id);
    const doc = entry.peek();
    if (doc !== undefined && doc !== "legacy") doc.retire();
    entries.delete(id);
    entry.evict();
    focusHandoffs.delete(id);
  }
}

/// The pump of the hub `tabId` holds, or undefined for a classic hub or a tab with none. Read untracked: a caller that must follow the tab's pump reads `replicaReading`.
export function pumpFor(tabId: string): ReplicaPump | undefined {
  return untrack(() => boundOf(tabId)?.pump);
}

/// The reading of the pump of the hub `tabId` holds, or null for a classic hub or a tab with none. Read inside a derived or an effect, it follows that tab's pump alone: one bound or let go, and each move of its reading.
export function replicaReading(tabId: string): PumpReading | null {
  entryOf(tabId).followReading();
  const b = boundOf(tabId);
  return b === undefined ? null : readingOf(b);
}

/// `replicaReading` of `tab`, or null where its pump was bound to another life of its id.
export function replicaReadingOf(tab: FileTab): PumpReading | null {
  entryOf(tab.id).followReading();
  const b = boundOf(tab.id);
  return b === undefined || b.binding.tabLifetimeId !== tab.tabLifetimeId ? null : readingOf(b);
}

/// The binding of the pump that holds `tab`'s text now, or null where none is bound to `tab`'s lifetime: the lifetime and the load generation that pump serves. One binding object stands for one load, so a caller that keeps it can tell whether a later load replaced it. Untracked.
export function pumpBindingOf(tab: FileTab): PumpBinding | null {
  const b = untrack(() => boundOf(tab.id));
  return b === undefined || b.binding.tabLifetimeId !== tab.tabLifetimeId ? null : b.binding;
}

/// Whether nothing the pump of `tabId` holds is left to settle: no queue, held input, open question, reset, stop, missing or unchecked file, or Save in flight. Null for a tab no pump holds. Tracked as `replicaReading` is.
export function replicaSettled(tabId: string): boolean | null {
  entryOf(tabId).followReading();
  const b = boundOf(tabId);
  return b === undefined ? null : boundSettled(b);
}

/// Why `tab`'s text may be lost if the page went away now, from its pump's replica and reading; empty where its text is settled, null where no pump holds it. A fresh load's base alone is no risk. A retirement whose numbers storage has not yet proved spent is work the pump has not settled, so the list is never empty while one stands and a close keeps the tab's copy until it is proved. Tracked as `replicaReading` is.
export function replicaRisks(tab: FileTab): ReplicaRisk[] | null {
  entryOf(tab.id).followReading();
  const b = boundOf(tab.id);
  if (b === undefined || b.binding.tabLifetimeId !== tab.tabLifetimeId) return null;
  const reading = readingOf(b);
  const r = b.hub.replica();
  const out: ReplicaRisk[] = [];
  if (queueOf(r).length > 0) out.push("queued");
  if (r.heldInput !== null) out.push("held-input");
  if (r.question !== null) out.push("question");
  if (r.pendingReset || r.poisoned || r.distrusted.size > 0) out.push("reset");
  if (reading.stop !== null) out.push("stopped");
  if (reading.missing) out.push("missing");
  if (reading.recordFailure !== null) out.push("record-failure");
  if (reading.flushError !== null) out.push("flush-error");
  if (reading.conflict) out.push("conflict");
  if (reading.sizeBlocked !== null) out.push("size-block");
  if (out.length === 0 && (reading.status !== "saved" || !boundSettled(b))) out.push("unsettled");
  return out;
}

/// The epoch and version of the server text the pumped hub of `tabId` last took (S), null where it has taken none, or undefined for a tab no pump holds. What a resolution of the tab names as the text it chose over.
export function replicaBase(tabId: string): { epoch: string; version: number } | null | undefined {
  const b = untrack(() => boundOf(tabId));
  return b === undefined ? undefined : b.hub.replica().base;
}

/// Every bound pump with its binding, untracked: the sync module wakes, holds and kicks them from here.
export function boundPumps(): Array<{ binding: PumpBinding; pump: ReplicaPump }> {
  return [...bound.values()].map(({ binding, pump }) => ({ binding, pump }));
}

/// The tab's host registers how to read whether its editor holds the focus;
/// the answer is taken when the entry changes, before the editor is
/// replaced, since a view being destroyed has already given the focus up.
/// Returns the call that removes it.
export function registerFocusProbe(id: string, probe: () => boolean | undefined): () => void {
  focusProbes.set(id, probe);
  if (readStorageFlag(TAB_TEXT_PROBE_KEY, false)) installTabTextProbe();
  return () => {
    if (focusProbes.get(id) === probe) focusProbes.delete(id);
  };
}

/// Whether the editor this tab's new mount replaces held the focus, once:
/// undefined where nothing was recorded.
export function takeFocusHandoff(id: string): boolean | undefined {
  const handoff = focusHandoffs.get(id);
  focusHandoffs.delete(id);
  return handoff;
}

export function resetTabDocsForTests(): void {
  for (const id of [...bound.keys()]) unbind(id);
  kicksQueued.clear();
  for (const [id, entry] of [...entries]) {
    const doc = entry.peek();
    if (doc !== undefined && doc !== "legacy") doc.retire();
    entries.delete(id);
    entry.evict();
  }
  focusProbes.clear();
  focusHandoffs.clear();
  delete (globalThis as ProbeHost).__chanReplicaProbe;
  delete (globalThis as ProbeHost).__chanTabTextProbe;
}

function entryOf(id: string): Entry {
  let entry = entries.get(id);
  if (entry === undefined) {
    entry = new Entry();
    entries.set(id, entry);
  }
  return entry;
}

function noteFocus(id: string): void {
  const focused = focusProbes.get(id)?.();
  if (focused === undefined) focusHandoffs.delete(id);
  else focusHandoffs.set(id, focused);
}

/// Retires the hub of `id` with its pump, noting first whether its editor holds the focus, and leaves `next` as the entry: "legacy", or none.
function retireHub(id: string, hub: Mirror, next: "legacy" | null): void {
  noteFocus(id);
  unbind(id);
  hub.retire();
  entryOf(id).write(next ?? undefined);
}

/// The binding of the hub `id` holds now, untracked.
function boundOf(id: string): Bound | undefined {
  const b = bound.get(id);
  return b !== undefined && entries.get(id)?.peek() === b.hub ? b : undefined;
}

function boundTo(id: string, hub: Mirror): Bound | undefined {
  const b = bound.get(id);
  return b?.hub === hub ? b : undefined;
}

/// Binds a new pump to the load that just installed `hub` for `tab`, checking its first attach answer against `verify` where the load was reserved to verify a text.
function bindPump(tab: FileTab, hub: Mirror, version: number, verify?: string): void {
  if (sync === null) return;
  const binding: PumpBinding = { tabId: tab.id, tabLifetimeId: tab.tabLifetimeId, version, path: tab.path, ...(verify === undefined ? {} : { verify }) };
  const b: Bound = {
    binding,
    hub,
    pump: sync.create(binding, hub, {
      alive: () => stillBound(b),
      changed: () => readingMoved(tab.id),
    }),
    lost: false,
    started: false,
  };
  pumpedHubs.add(hub);
  bound.set(tab.id, b);
  entryOf(tab.id).readingMoved();
}

/// Retires the pump bound to `id`, if any: its generation ends and its transports close. The hub stays.
function unbind(id: string): void {
  const b = bound.get(id);
  if (b === undefined) return;
  bound.delete(id);
  b.pump.retire();
  entries.get(id)?.readingMoved();
}

/// Whether `b`'s binding still stands: it is still the tab's pump over the tab's hub, and the tab the layout holds for its id is of the same lifetime and at the same path. A tab that left the path keeps its hub, whose pump is then done for good: the hub stays pumped and reads as stopped until a load installs again. The pump asks this before every continuation.
function stillBound(b: Bound): boolean {
  if (bound.get(b.binding.tabId) !== b || entries.get(b.binding.tabId)?.peek() !== b.hub || b.hub.retired) return false;
  if (!leftBinding(b)) return true;
  if (!b.lost) {
    b.lost = true;
    // Called from inside the pump's turn: its readers hear of it after.
    queueMicrotask(() => readingMoved(b.binding.tabId));
  }
  return false;
}

function leftBinding(b: Bound): boolean {
  const tab = untrack(() => deps?.liveTab(b.binding.tabId));
  return tab === undefined || tab.tabLifetimeId !== b.binding.tabLifetimeId || tab.path !== b.binding.path;
}

function boundSettled(b: Bound): boolean {
  return !b.lost && !leftBinding(b) && b.pump.settledNow();
}

/// A pump whose tab left its binding stops as the server stops one whose file moved: nothing it holds is sent again, and nothing reads saved.
function readingOf(b: Bound): PumpReading {
  const reading = b.pump.reading();
  if (!b.lost && !leftBinding(b)) return reading;
  return { ...reading, status: "offline", stop: reading.stop ?? "moved" };
}

/// Tells the readers of `id`'s pump reading, and the sync module, that it may have moved.
function readingMoved(id: string): void {
  entries.get(id)?.readingMoved();
  sync?.readingMoved(id);
}

/// A pumped hub's revision moved inside a view's update, which takes no dispatch until it ends, while a step the pump installs may dispatch into every view: the kick waits for the end of the turn. Its readers hear at once, since the text they read moved already.
function revisionMoved(id: string, hub: Mirror): void {
  entries.get(id)?.readingMoved();
  if (kicksQueued.has(hub)) return;
  kicksQueued.add(hub);
  queueMicrotask(() => {
    kicksQueued.delete(hub);
    const b = boundTo(id, hub);
    if (b === undefined) return;
    b.pump.kick();
    sync?.readingMoved(id);
  });
}

/// A pumped hub's numbering follows its lifetime's allocator: edits are held unnumbered while that allocator's lock is pending or in doubt, and the fresh allocator at the last number is one the registry leases and locks, never an id no page holds. Read untracked: a local transaction can run inside a component's effect.
function allocatorOptions(lifetime: string) {
  return {
    numbering: () => untrack(() => numberingAllowed(lifetime)),
    freshClientId: () => untrack(() => freshAllocator(lifetime)),
  };
}

function sinksFor(id: string, self: () => Mirror, pumped: boolean) {
  return {
    text: (text: string) => publishText(id, self(), text),
    caret: (from: number, to: number) =>
      untrack(() => {
        const tab = tabHeldBy(id, self());
        if (tab !== undefined) deps?.setCaret(tab, from, to);
      }),
    ...(pumped ? { changed: () => revisionMoved(id, self()) } : {}),
  };
}

function publishText(id: string, hub: Mirror, text: string): void {
  untrack(() => {
    const tab = tabHeldBy(id, hub);
    if (tab !== undefined) deps?.setContent(tab, text);
  });
}

/// The tab `hub` publishes to: the one the layout holds for `id` now, while
/// `hub` is still that id's entry. A publication can run inside an editor's
/// dispatch from a component's effect, so its callers read untracked, and
/// that effect does not come to follow the entry or the layout.
function tabHeldBy(id: string, hub: Mirror): FileTab | undefined {
  return entries.get(id)?.peek() === hub ? deps?.liveTab(id) : undefined;
}

interface ProbeHub {
  tabId: string;
  key: string;
  text: string;
  /// The text of the tab the layout holds for the id now, or null where it
  /// holds none: a check compares it with `text` and the editor's.
  content: string | null;
  queue: Array<{ client: string; seq: number }>;
  views: number;
  /// The hub's pump, with the load counter it is bound to; absent for a classic hub, whose entry reads as it always has.
  pump?: { load: number; reading: PumpReading };
  /// The question the tab's editor asks of its pumped text, read where its banner reads it (`shownReplicaQuestion`): the question of the replica whose pump is bound to the life of the tab the layout holds for the id now, null where none is open. A stop, a missing file or an unchecked one outranks the question in that banner, and `pump.reading` says which. Absent with `pump`.
  readonly question?: { why: AskWhy; unknownOutcome: boolean } | null;
}

interface ProbeTab {
  tabId: string;
  path: string;
  content: string;
}

type ProbeHost = typeof globalThis & {
  __chanReplicaProbe?: { hubs(): ProbeHub[] };
  __chanTabTextProbe?: { tabs(): ProbeTab[] };
};

/// A read-only view of every hub for the browser checks, installed once a hub exists, so a page whose tabs are all classic never has one.
function installProbe(): void {
  const host = globalThis as ProbeHost;
  if (host.__chanReplicaProbe !== undefined) return;
  host.__chanReplicaProbe = {
    hubs: () =>
      untrack(() =>
        [...entries].flatMap(([tabId, entry]) => {
          const doc = entry.peek();
          return doc === undefined || doc === "legacy"
            ? []
            : [{
              tabId,
              key: doc.key,
              text: doc.text(),
              content: deps?.liveTab(tabId)?.content ?? null,
              queue: queueOf(doc.replica()).map(({ client, seq }) => ({ client, seq })),
              views: doc.views().length,
              ...probePump(tabId),
            }];
        }),
      ),
  };
}

function probePump(tabId: string): Pick<ProbeHub, "pump" | "question"> {
  const b = boundOf(tabId);
  return b === undefined ? {} : { pump: { load: b.binding.version, reading: readingOf(b) }, question: probeQuestion(tabId) };
}

function probeQuestion(tabId: string): ProbeHub["question"] {
  const tab = deps?.liveTab(tabId);
  const q = tab === undefined ? null : replicaOf(tab)?.hub.replica().question ?? null;
  return q === null ? null : { why: q.why, unknownOutcome: q.unknownOutcome };
}

/// The storage key a browser check sets to have the tab text probe: no page has it otherwise, whatever its tabs hold.
const TAB_TEXT_PROBE_KEY = "chan.tabTextProbe";

/// A read-only view of the text of each file tab whose body is mounted, as
/// the layout holds the tab now, hub or not, for the browser checks. A page
/// of classic tabs has no hub probe, and a check reads a tab's text there
/// from this one. Installed when a body registers while the check's key is
/// on, and on no other page. Each call reads the key again and lists nothing
/// once it is off, so a reference kept from the check's run reads no text
/// after it.
function installTabTextProbe(): void {
  const host = globalThis as ProbeHost;
  if (host.__chanTabTextProbe !== undefined) return;
  host.__chanTabTextProbe = {
    tabs: () =>
      !readStorageFlag(TAB_TEXT_PROBE_KEY, false)
        ? []
        : untrack(() =>
          [...focusProbes.keys()].flatMap((tabId) => {
            const tab = deps?.liveTab(tabId);
            return tab === undefined ? [] : [{ tabId, path: tab.path, content: tab.content }];
          }),
        ),
  };
}
