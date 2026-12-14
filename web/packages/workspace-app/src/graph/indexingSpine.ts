import type { IndexingStateNode } from "../api/types";
import { basename, parentDir } from "../state/format";
import { directoryNodeId, type CanvasEdge, type CanvasNode } from "./canvasNodes";

export function dirsAbove(path: string): string[] {
  const above: string[] = [];
  for (let dir = parentDir(path); dir !== ""; dir = parentDir(dir)) above.unshift(dir);
  return above;
}

/// The stream sends parents before their children, then updates subtree
/// counts. Each batch extends the same index without copying earlier rows.
export class IndexSpine {
  readonly rows = new Map<string, IndexingStateNode>();
  readonly children = new Map<string, string[]>();

  put(row: IndexingStateNode): void {
    if (row.path && !this.rows.has(row.path)) {
      const parent = parentDir(row.path);
      const list = this.children.get(parent);
      if (list) list.push(row.path);
      else this.children.set(parent, [row.path]);
    }
    this.rows.set(row.path, row);
  }
}

/// Draw the shallow branches first. A zoomed or explicitly expanded branch
/// has priority over its siblings' deeper levels. Counts stay subtree-wide
/// even when there are too many descendants to distinguish on screen.
export function projectSpine(
  tree: IndexSpine,
  label: string,
  opened: readonly string[],
  collapsed: readonly string[],
  focus: string | null,
  limit: number,
) {
  const known = new Set<string>();
  const folded = new Set<string>();
  const closed = new Set(collapsed);
  const add = (path: string) => {
    if (known.size < limit && tree.rows.has(path)) known.add(path);
  };
  add("");
  const requested = new Set([focus, ...opened]);
  for (const path of requested) {
    if (!path || !tree.rows.has(path)) continue;
    for (const dir of [...dirsAbove(path), path]) {
      add(dir);
      if (closed.has(dir)) break;
    }
  }
  function children(path: string) {
    const list = tree.children.get(path);
    if (!list) return;
    if (!closed.has(path)) {
      for (const child of list) {
        if (known.size >= limit) break;
        add(child);
      }
    }
    if (list.some((c) => !known.has(c))) folded.add(path);
  }
  // Give an explicitly opened branch room even under a very wide root.
  for (const path of requested) if (path && known.has(path)) children(path);
  children("");
  for (const path of known) if (path && !requested.has(path)) children(path);
  // Discovery and cached responses can have different sibling orders.
  // Sort just the drawn paths so a refresh never swaps sibling positions.
  const levels: string[][] = [];
  for (const path of known) {
    const depth = path ? path.split("/").length : 0;
    (levels[depth] ??= []).push(path);
  }
  const nodes: CanvasNode[] = [];
  const edges: CanvasEdge[] = [];
  const ids = new Set<string>();
  for (const level of levels) {
    for (const path of level.sort()) {
      const id = directoryNodeId(path);
      ids.add(id);
      const title = (path ? basename(path) : label) + (folded.has(path) ? " +" : "");
      nodes.push({ kind: "folder", id, path, label: title, files: 0, code: 0 });
      if (path) edges.push({ kind: "contains", source: directoryNodeId(parentDir(path)), target: id });
    }
  }
  return { nodes, edges, folded, ids };
}

export function activityDirs(file: string | null, visible: ReadonlySet<string>): Set<string> {
  const ids = new Set<string>();
  if (file) {
    for (const dir of dirsAbove(file)) {
      const id = directoryNodeId(dir);
      if (visible.has(id)) ids.add(id);
    }
  }
  return ids;
}
