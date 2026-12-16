/// The reader of format-1 recovery entries, the ones earlier releases wrote.
///
/// An earlier release kept one entry per file under `chan:editor-buffer:`
/// (or `chan:editor-buffer-draft:` for a draft), keyed by the workspace root
/// and the file's path: `{ content, updatedAt, path, sessionId, liveness? }`.
/// This page writes none (its copies are `recoveryCopies.svelte.ts`'s), and
/// it never deletes one: an older page open beside it may replace that key
/// at any moment, and its own prune removes its own entries. An entry is
/// offered by today's rules:
///
///   * its path matches the tab (an entry stored for another path, as the
///     unescaped key lets root `/w` with `p:q` and root `/w:p` with `q`
///     collide, is ignored and left as it is);
///   * its content differs from the file's;
///   * its writer is known gone: a stamped entry's writer holds the lock
///     `chan:editor-load:<sessionId>` for its life, so a held lock means the
///     writer lives and nothing is offered until it goes; an unstamped entry,
///     or any entry read in a page without Web Locks, is offered in words
///     that say its writer may still be open;
///   * it was not consumed: a Discard, or a Restore whose copy was proved,
///     records the exact version (`{ key, sessionId, updatedAt }`) in this
///     page's memory and in `chan:recovery-legacy-consumed`, so it is not
///     offered again. A lost update to that list only offers an entry again.

import { storageKeyPart } from "../api/fileIdentity";
import { workspace } from "./workspace.svelte";
import { browserLockManager, probeWriter, writerGone } from "./editorLiveness";
import { LEGACY_CONSUMED_KEY } from "./recoveryCodec";

const BUFFER_KEY_PREFIX = "chan:editor-buffer:";
const BUFFER_DRAFT_PREFIX = "chan:editor-buffer-draft:";

export interface EditorBuffer {
  /// Unsaved content as of the writer's last write.
  content: string;
  /// Wall-clock ms of that write, part of the version a consumption names.
  updatedAt: number;
  /// Workspace-relative path of the tab that wrote it.
  path: string;
  /// SESSION_ID of the page load that wrote it.
  sessionId: string;
  /// "lock" when the writer held its load lock as it wrote, so its lock
  /// tells whether it is still open.
  liveness?: "lock";
}

/// This page's lock manager, or null where the page has none.
const locks = browserLockManager();
/// This page's window, for the `storage` events other windows fire here.
const page: EventTarget | null =
  typeof window !== "undefined" && typeof window.addEventListener === "function" ? window : null;

export function bufferKey(key: string): string {
  const { draft, part } = storageKeyPart(key);
  const prefix = draft ? BUFFER_DRAFT_PREFIX : BUFFER_KEY_PREFIX;
  const root = workspace.info?.root;
  return root ? `${prefix}${root}:${part}` : `${prefix}${part}`;
}

/// The entry stored for `key`, or null when there is none this reader can
/// use. A malformed entry is ignored, never removed.
export function readEditorBuffer(key: string): EditorBuffer | null {
  let raw: string | null;
  try {
    raw = localStorage.getItem(bufferKey(key));
  } catch {
    return null;
  }
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as Partial<EditorBuffer>;
    if (
      typeof parsed?.content !== "string" ||
      typeof parsed?.updatedAt !== "number" ||
      typeof parsed?.path !== "string" ||
      typeof parsed?.sessionId !== "string"
    ) {
      return null;
    }
    return {
      content: parsed.content,
      updatedAt: parsed.updatedAt,
      path: parsed.path,
      sessionId: parsed.sessionId,
      ...(parsed.liveness === "lock" ? { liveness: "lock" as const } : {}),
    };
  } catch {
    return null;
  }
}

interface Consumed {
  key: string;
  sessionId: string;
  updatedAt: number;
}

/// Versions this page consumed: kept even when the shared list cannot be
/// written, so this page does not offer them again.
const consumedHere: Consumed[] = [];

function sameVersion(a: Consumed, b: Consumed): boolean {
  return a.key === b.key && a.sessionId === b.sessionId && a.updatedAt === b.updatedAt;
}

function consumedList(): Consumed[] {
  try {
    const parsed: unknown = JSON.parse(localStorage.getItem(LEGACY_CONSUMED_KEY) ?? "[]");
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (c): c is Consumed =>
        typeof c?.key === "string" && typeof c?.sessionId === "string" && typeof c?.updatedAt === "number",
    );
  } catch {
    return [];
  }
}

function isConsumed(version: Consumed): boolean {
  return consumedHere.some((c) => sameVersion(c, version)) || consumedList().some((c) => sameVersion(c, version));
}

/// Records that the offered entry `buffer` of `key` was answered (a Discard,
/// or a Restore whose copy was proved), first in this page's memory and then
/// in the shared list. The entry itself stays stored.
export function consumeLegacyEntry(key: string, buffer: EditorBuffer): void {
  const version: Consumed = { key: bufferKey(key), sessionId: buffer.sessionId, updatedAt: buffer.updatedAt };
  if (!consumedHere.some((c) => sameVersion(c, version))) consumedHere.push(version);
  try {
    const list = consumedList();
    if (!list.some((c) => sameVersion(c, version))) list.push(version);
    localStorage.setItem(LEGACY_CONSUMED_KEY, JSON.stringify(list));
  } catch (error) {
    console.warn("[chan] recovery: the consumed-entry list could not be written; this page still remembers it", error);
  }
}

/// Whether a stored entry is a candidate for the offer, before its writer's
/// liveness is asked: an unconsumed entry for the tab's path whose content
/// the file lacks.
export function divergentBufferOrNull(key: string, tabPath: string, diskContent: string): EditorBuffer | null {
  const buf = readEditorBuffer(key);
  if (!buf || buf.path !== tabPath || buf.content === diskContent) return null;
  if (isConsumed({ key: bufferKey(key), sessionId: buf.sessionId, updatedAt: buf.updatedAt })) return null;
  return buf;
}

/// Whether the writer of an offered entry is known to be gone, or this page
/// cannot tell.
export type RecoveryWriter = "gone" | "unknown";

export interface RecoveryOffer {
  buffer: EditorBuffer;
  writer: RecoveryWriter;
}

/// Decide what the tab on `tabPath` offers from its format-1 entry, given its
/// saved text, and hand each decision to `onDecision`. The decision is
/// handed over synchronously when no liveness needs asking. A stamped entry,
/// read in a page with Web Locks, asks its writer's lock: free, the writer
/// is gone and the entry is offered; held, the writer lives, nothing is
/// offered, and a request queued on that lock decides again when the writer
/// goes. An entry of unknown liveness is offered as such.
///
/// The decision also listens for the `storage` event other windows' writes
/// to this entry fire here, and decides again: a new or changed stamped
/// entry is asked about as above, an offered entry that is gone or replaced
/// is withdrawn, and an entry of unknown liveness raises no offer from the
/// event alone (its writer wrote a moment ago); it is offered at the tab's
/// next ordinary decision.
///
/// The returned function withdraws the decision: its lock request is
/// aborted, its listener removed, and nothing more is handed over.
export function watchRecoveryOffer(
  key: string,
  tabPath: string,
  saved: string,
  onDecision: (offer: RecoveryOffer | null) => void,
): () => void {
  const controller = new AbortController();
  const { signal } = controller;
  /// Loads whose lock this decision has seen free.
  const gone = new Set<string>();
  /// Writers this decision has a request queued on.
  const waiting = new Set<string>();
  let shown: RecoveryOffer | null = null;
  let handed = false;
  /// Bumped by each decision, so an answer to a superseded one is dropped.
  let generation = 0;

  const hand = (offer: RecoveryOffer | null): void => {
    shown = offer;
    handed = true;
    onDecision(offer);
  };

  const isShown = (buf: EditorBuffer | null): boolean =>
    shown !== null &&
    buf !== null &&
    buf.sessionId === shown.buffer.sessionId &&
    buf.updatedAt === shown.buffer.updatedAt &&
    buf.content === shown.buffer.content &&
    buf.liveness === shown.buffer.liveness;

  const unknown = (buf: EditorBuffer | null, quiet: boolean): void => {
    if (buf && !quiet) hand({ buffer: buf, writer: "unknown" });
    else if (shown !== null || !quiet) hand(null);
  };

  const decide = (fromEvent: boolean): void => {
    if (signal.aborted) return;
    const quiet = fromEvent && handed;
    const buf = divergentBufferOrNull(key, tabPath, saved);
    if (fromEvent && isShown(buf)) return;
    const run = ++generation;
    if (!buf) return hand(null);
    if (buf.liveness !== "lock" || !locks) return unknown(buf, quiet);
    if (gone.has(buf.sessionId)) return hand({ buffer: buf, writer: "gone" });
    const writer = buf.sessionId;
    if (waiting.has(writer)) {
      if (shown !== null) hand(null);
      return;
    }
    void (async () => {
      if ((await probeWriter(locks, writer, signal)) === "gone") {
        gone.add(writer);
        if (run === generation) decide(quiet);
        return;
      }
      if (run !== generation || waiting.has(writer)) return;
      hand(null);
      waiting.add(writer);
      try {
        await writerGone(locks, writer, signal);
      } finally {
        waiting.delete(writer);
      }
      gone.add(writer);
      decide(false);
    })().catch((error: unknown) => {
      if (signal.aborted) return;
      // A lock manager that refuses the request leaves the writer's
      // liveness unknown, never gone.
      console.warn("[chan] recovery: format-1 writer liveness check failed", error);
      if (run !== generation) return;
      unknown(divergentBufferOrNull(key, tabPath, saved), quiet);
    });
  };

  const storageKey = bufferKey(key);
  const onStorage = (event: Event): void => {
    const { key: changed, storageArea } = event as StorageEvent;
    if (storageArea && storageArea !== localStorage) return;
    if (changed === null || changed === storageKey || changed === LEGACY_CONSUMED_KEY) decide(true);
  };
  page?.addEventListener("storage", onStorage);
  signal.addEventListener("abort", () => page?.removeEventListener("storage", onStorage), { once: true });

  decide(false);
  return () => controller.abort();
}
