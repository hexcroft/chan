import { GRAPH_DRAWN_NODE_BUDGET } from "./selectionView";
import type { CanvasEdge } from "./canvasNodes";
import { containmentParents } from "./containmentSpine";

/// The opened-folder budget cannot limit a wide root or the neighbours
/// revealed by a selection. Always reserve the selection and its path home.
export function limitCanvas(
  visible: ReadonlySet<string>, edges: readonly CanvasEdge[], selected: string | null,
  focal: readonly string[], limit = GRAPH_DRAWN_NODE_BUDGET,
): Set<string> | null {
  if (visible.size <= limit) return null;
  const parents = containmentParents(edges);
  const keep = new Set<string>();
  const add = (id: string) => {
    const chain: string[] = [];
    for (let p: string | undefined = id; p !== undefined && visible.has(p) && !keep.has(p); p = parents.get(p)) {
      if (keep.size + chain.length === limit || chain.includes(p)) return;
      chain.push(p);
    }
    for (let i = chain.length - 1; i >= 0; i--) keep.add(chain[i]);
  };
  for (const id of focal) add(id);
  if (selected !== null) {
    add(selected);
    for (const e of edges) {
      if (keep.size === limit) break;
      if (e.source === selected) add(e.target);
      else if (e.target === selected) add(e.source);
    }
  }
  for (const id of visible) {
    if (keep.size === limit) break;
    add(id);
  }
  return keep;
}
