/// Which tabs' text a hub holds. A tab whose successful load found its text
/// eligible holds a Mirror from then on: its editor views mirror the hub's
/// replica, every write of its text goes through the hub, and it saves
/// classically with no live session. Any other tab is "legacy" or has no
/// entry, and its editors keep their own value sync.
///
/// The entry sits beside the tab, keyed by its id, never on the tab object:
/// a move or a step of Hybrid Nav puts a copy of the tab in its place, and
/// the copy keeps the entry. Each publication of a hub finds its tab again by
/// id, so the copy the layout holds now takes the write, and a hub that is no
/// longer its id's entry writes nothing.
///
/// This module imports nothing at runtime from the tab or session modules:
/// the tab module hands it the resolver and the two writers once, at load.

import { untrack } from "svelte";
import { createSubscriber } from "svelte/reactivity";
import type { FileResponse } from "../api/types";
import { isEditableText, isExcalidraw } from "./fileTypes";
import { newUuid } from "./ids";
import { createMirror, type Mirror } from "./replica/mirror";
import { isReplicaEligible, loadReplica, queueOf, type ReplicaLoad } from "./replica/replica";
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

export type InstallEnd = "created" | "reseeded" | "retired" | "legacy" | "busy";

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

  /// Empties an entry that has left the registry and tells its readers so,
  /// even where it held nothing: a reader that runs again finds its id's
  /// entry anew, where one that kept this one would miss every later write.
  evict(): void {
    this.#doc = undefined;
    this.#changed?.();
  }
}

let deps: TabDocsDeps | null = null;
const entries = new Map<string, Entry>();
/// Per tab id, whether its mounted editor holds the focus, as the tab's host
/// answers it: undefined while no editor is mounted.
const focusProbes = new Map<string, () => boolean | undefined>();
/// Per tab id, the probe's answer taken just before its entry changed
/// between a hub and none, for the mount that replaces the editor.
const focusHandoffs = new Map<string, boolean>();

export function configureTabDocs(d: TabDocsDeps): void {
  deps = d;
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

/// Off wherever storage is missing or its read throws.
export function replicaFlagOn(): boolean {
  return readStorageFlag("chan.replica", false);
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

/// Decides the tab's entry at a load's install, before the load writes the
/// tab's text. A created or reseeded hub writes that text through its sink,
/// so the load leaves `content` alone; after "retired" or "legacy" the load
/// writes it as it always has. "busy" installs nothing: a view still composes
/// or holds input CodeMirror has not read, and the load ends as one whose
/// tab was edited while it read.
export function installTabDoc(tab: FileTab, r: FileResponse): InstallEnd {
  const before = entries.get(tab.id)?.peek();
  const hub = before === "legacy" ? undefined : before;
  if (hub?.busy()) return "busy";
  if (!replicaFlagOn()) {
    // With the flag off the page keeps no entry, so nothing routes a tab
    // through a hub left from when it was on.
    if (hub !== undefined) {
      retireHub(tab.id, hub, null);
      return "retired";
    }
    entries.get(tab.id)?.write(undefined);
    return "legacy";
  }
  const load = hubLoad(tab, r.content, replicaBudget(r.max_editable_bytes), {
    authorityEpoch: r.authority_epoch ?? null,
    authorityVersion: r.authority_version ?? null,
    mtimeNs: r.mtime_ns ?? null,
  });
  if (load === null) {
    if (hub === undefined) {
      entryOf(tab.id).write("legacy");
      return "legacy";
    }
    retireHub(tab.id, hub, "legacy");
    return "retired";
  }
  const replica = loadReplica(load, newUuid());
  if (hub !== undefined) return hub.install(replica, load.maxEditableBytes) === "applied" ? "reseeded" : "busy";
  noteFocus(tab.id);
  const created = createMirror(replica, load.maxEditableBytes, sinksFor(tab.id, () => created));
  entryOf(tab.id).write(created);
  installProbe();
  publishText(tab.id, created, created.text());
  return "created";
}

/// A file install that is not a load (a conflict's answer, a sibling's
/// save) over the hub `tab` holds. The caller has already found the hub not
/// busy and written the tab's saved text and tokens, from which the new
/// replica takes its base. "reseeded": the hub took `text` and its sink wrote
/// `content`. "retired": the text may not have a hub, the tab is legacy from
/// here, and the caller writes `content` itself. null: the tab holds no hub
/// and the caller keeps its own path, since only a load creates one.
export function reinstallTabDoc(tab: FileTab, text: string, budget: number): "reseeded" | "retired" | null {
  const hub = hubFor(tab.id);
  if (hub === undefined) return null;
  if (!replicaFlagOn()) {
    retireHub(tab.id, hub, null);
    return "retired";
  }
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
    const doc = entry.peek();
    if (doc !== undefined && doc !== "legacy") doc.retire();
    entries.delete(id);
    entry.evict();
    focusHandoffs.delete(id);
  }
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

/// Retires the hub of `id`, noting first whether its editor holds the focus,
/// and leaves `next` as the entry: "legacy", or none.
function retireHub(id: string, hub: Mirror, next: "legacy" | null): void {
  noteFocus(id);
  hub.retire();
  entryOf(id).write(next ?? undefined);
}

function sinksFor(id: string, self: () => Mirror) {
  return {
    text: (text: string) => publishText(id, self(), text),
    caret: (from: number, to: number) =>
      untrack(() => {
        const tab = tabHeldBy(id, self());
        if (tab !== undefined) deps?.setCaret(tab, from, to);
      }),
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

/// A read-only view of every hub for the browser checks, installed once a hub
/// exists, so a page with the flag off never has one.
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
            }];
        }),
      ),
  };
}

/// The storage key a browser check sets to have the tab text probe: no page
/// has it otherwise, whatever the replica flag says.
const TAB_TEXT_PROBE_KEY = "chan.tabTextProbe";

/// A read-only view of the text of each file tab whose body is mounted, as
/// the layout holds the tab now, hub or not, for the browser checks. A page
/// with the flag off has no hub probe, and a check reads a tab's text there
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
