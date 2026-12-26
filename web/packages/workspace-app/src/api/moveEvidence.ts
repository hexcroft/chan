// What a move's answer says moved, for the tabs the page captured when it sent
// the move.
//
// A 200 to `/api/move` or to an `op:"move"` `/api/fs/transfer` may name, in
// `items`, each top-level item that moved: where it went and the intent the
// server recorded for it, or `null` where it moved with none. That list is the
// only word of which items moved and how; `renamed` is per-file link data and
// `moved` lists copies too. A list is read only when every rule here holds
// against the request it answers: one the page had to read in part would be
// one more way to move a tab to the wrong place, so any other list leaves the
// whole answer unknown. A body with no `items` is from a server that names
// none, and keeps the mapping it always had.

import { isCanonicalPath, isIntentId } from "../state/replica/wire";
import { ApiError, isUncertainOutcome } from "./errors";

/// What a move's answer says of one source its request named, read against that request:
/// - `durable`: the item moved to `to` under the intent `intent` the server recorded, which a live document can be followed by;
/// - `legacy`: the item moved to `to` with no intent recorded (`intent_id: null`), as every move did before intents;
/// - `older`: a server that names no items mapped the source to `to`;
/// - `unmoved`: nothing moved for the source: a no-op, a skip, or a refusal answered before any rename;
/// - `unknown`: the answer says nothing the page can stand on, and the item may or may not have moved.
export type SourceEvidence =
  | { readonly kind: "durable"; readonly to: string; readonly intent: string }
  | { readonly kind: "legacy" | "older"; readonly to: string }
  | { readonly kind: "unmoved" | "unknown" };

const UNMOVED: SourceEvidence = { kind: "unmoved" };
const UNKNOWN: SourceEvidence = { kind: "unknown" };

/// One item an answer names: the source and destination paths in the workspace, and its intent or null.
interface Item {
  readonly from: string;
  readonly to: string;
  readonly intent: string | null;
}

/// The answer of `/api/move` for the request that moved `from` to `to`. Its `items` is either `[]`, the server's word that the move was a no-op (the same path, or a hard link to it), or exactly the request's own pair.
export function readMoveAnswer(from: string, to: string, answer: unknown): SourceEvidence {
  if (!isRecord(answer)) return UNKNOWN;
  if (!("items" in answer)) return { kind: "older", to };
  const items = readItems(answer.items);
  if (items === null || items.length > 1) return UNKNOWN;
  const item = items[0];
  if (item === undefined) return UNMOVED;
  if (item.from !== from || item.to !== to) return UNKNOWN;
  return movedTo(to, item.intent);
}

/// A failed `/api/move`. The server answers 409 and 503 before it renames anything, so either one, read whole or by its status alone, moved nothing. Any other failure, a lost or late answer included, may have come after the rename.
export function readMoveRefusal(error: unknown): SourceEvidence {
  const refused = error instanceof ApiError && !isUncertainOutcome(error) && (error.status === 409 || error.status === 503);
  return refused ? UNMOVED : UNKNOWN;
}

/// The answer of an `op:"move"` `/api/fs/transfer` of `sources` into `destDir`, for each requested source. `items` pairs with `moved` one to one and in order; the moved sources are requested ones, each once and in request order, and each landed directly in `destDir` (a suffixed name is that item's destination, never a second item); `skipped` names only requested sources that did not move. A requested source the answer neither moved nor skipped is unknown alone. A transfer that failed may have moved earlier items, so a failure is unknown for every source.
export function readTransferAnswer(sources: readonly string[], destDir: string, answer: unknown): Map<string, SourceEvidence> {
  const read = new Map<string, SourceEvidence>(sources.map((source) => [source, UNKNOWN]));
  if (!isRecord(answer)) return read;
  const moved = readPairs(answer.moved);
  const skipped = readStrings(answer.skipped);
  if (moved === null || skipped === null) return read;
  if (!("items" in answer)) {
    for (const source of skipped) if (read.has(source)) read.set(source, UNMOVED);
    for (const { from, to } of moved) if (read.has(from)) read.set(from, { kind: "older", to });
    return read;
  }
  const items = readItems(answer.items);
  if (items === null || items.length !== moved.length) return read;
  let last = -1;
  for (const [i, item] of items.entries()) {
    const pair = moved[i]!;
    const at = sources.indexOf(item.from);
    if (item.from !== pair.from || item.to !== pair.to || at <= last || parentOf(item.to) !== destDir) return read;
    last = at;
  }
  if (skipped.some((source) => !sources.includes(source) || items.some((item) => item.from === source))) return read;
  for (const source of skipped) read.set(source, UNMOVED);
  for (const item of items) read.set(item.from, movedTo(item.to, item.intent));
  return read;
}

/// An item that moved to `to`, under `intent` or with none recorded.
function movedTo(to: string, intent: string | null): SourceEvidence {
  return intent === null ? { kind: "legacy", to } : { kind: "durable", to, intent };
}

/// The `items` of an answer, each entry well formed, with no destination and no recorded intent named twice; null for any other value.
function readItems(raw: unknown): Item[] | null {
  if (!Array.isArray(raw)) return null;
  const items: Item[] = [];
  for (const entry of raw) {
    const item = readItem(entry);
    if (item === null) return null;
    items.push(item);
  }
  const intents = items.flatMap((item) => (item.intent === null ? [] : [item.intent]));
  if (new Set(items.map((item) => item.to)).size !== items.length || new Set(intents).size !== intents.length) return null;
  return items;
}

/// One entry of `items`: `from` and `to` each a workspace path, unlike each other, and `intent_id` present, an intent id or null. Fields it does not name are ignored.
function readItem(raw: unknown): Item | null {
  if (!isRecord(raw) || !("intent_id" in raw)) return null;
  const from = readWorkspacePath(raw.from);
  const to = readWorkspacePath(raw.to);
  const intent = raw.intent_id;
  if (from === null || to === null || from === to || (intent !== null && !isIntentId(intent))) return null;
  return { from, to, intent };
}

/// `{root, path}` naming a canonical path in the workspace, the only root a move names.
function readWorkspacePath(raw: unknown): string | null {
  return isRecord(raw) && raw.root === "workspace" && isCanonicalPath(raw.path) ? raw.path : null;
}

function readPairs(raw: unknown): { from: string; to: string }[] | null {
  if (!Array.isArray(raw)) return null;
  const pairs: { from: string; to: string }[] = [];
  for (const pair of raw) {
    if (!isRecord(pair) || typeof pair.from !== "string" || typeof pair.to !== "string") return null;
    pairs.push({ from: pair.from, to: pair.to });
  }
  return pairs;
}

function readStrings(raw: unknown): string[] | null {
  return Array.isArray(raw) && raw.every((x) => typeof x === "string") ? raw : null;
}

/// The folder `path` is directly in, "" for the workspace's top.
function parentOf(path: string): string {
  const at = path.lastIndexOf("/");
  return at < 0 ? "" : path.slice(0, at);
}

function isRecord(x: unknown): x is Record<string, unknown> {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}
