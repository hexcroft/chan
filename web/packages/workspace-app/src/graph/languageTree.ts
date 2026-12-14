import type { LanguageGraphDetailDirectory } from "../api/types";
import { basename, parentDir } from "../state/format";
import { directoryNodeId, type CanvasEdge, type CanvasNode } from "./canvasNodes";

export type LanguageMetric = "files" | "code";

/// A page limits both the number of labels to place and the size of a fan
/// of siblings. The report keeps all ranks available to Details.
export const LANGUAGE_PAGE = 128;

export function rankDirectories(
  directories: readonly LanguageGraphDetailDirectory[],
  metric: LanguageMetric,
): readonly LanguageGraphDetailDirectory[] {
  // Keep the server's stable file-count order for ties on SLOC.
  return metric === "files" ? directories : [...directories].sort((a, b) => b.code - a.code);
}

/// Distinguish e.g. server/src and client/src without repeating the whole
/// workspace prefix on every node. The shorter path in a suffix pair is
/// already complete.
export function directoryLabels(paths: readonly string[]): Map<string, string> {
  const counts = new Map<string, number>();
  for (const path of paths) {
    for (let i = 0; i <= path.length; ) {
      const part = path.slice(i);
      counts.set(part, (counts.get(part) ?? 0) + 1);
      const next = path.indexOf("/", i);
      if (next === -1) break;
      i = next + 1;
    }
  }
  const labels = new Map<string, string>();
  for (const path of paths) {
    let i = path.length;
    do {
      i = path.lastIndexOf("/", i - 1);
      const part = path.slice(i + 1);
      if (i < 0 || counts.get(part) === 1) {
        labels.set(path, part || "/");
        break;
      }
    } while (i > 0);
  }
  return labels;
}

/// Build just the containment tree for one page of the language report.
/// Weights are direct counts. An ancestor exists to connect its children
/// and never borrows their counts or competes with them for rank.
export function languageTree(
  directories: readonly LanguageGraphDetailDirectory[],
  metric: LanguageMetric,
  paths?: readonly string[],
) {
  const nodes: CanvasNode[] = [];
  const edges: CanvasEdge[] = [];
  const weights = new Map<string, number>();
  const byPath = new Map(directories.map((dir) => [dir.path, dir]));
  const folders = new Set([""]);
  for (const start of paths ? paths.map(parentDir) : byPath.keys()) {
    for (let dir = start; !folders.has(dir); dir = parentDir(dir)) folders.add(dir);
  }
  const labels = directoryLabels([...folders]);
  for (const path of folders) {
    const id = directoryNodeId(path);
    const dir = byPath.get(path);
    let label = labels.get(path)!;
    if (dir) {
      const count = dir[metric];
      weights.set(id, count);
      label += ` · ${count.toLocaleString()}`;
    }
    nodes.push({ kind: "folder", id, path, label, files: dir?.files ?? 0, code: dir?.code ?? 0 });
    if (path) edges.push({ kind: "contains", source: directoryNodeId(parentDir(path)), target: id });
  }
  for (const path of paths ?? []) {
    // Files compete for the available label space with equal priority.
    weights.set(path, 1);
    nodes.push({ kind: "file", id: path, path, label: basename(path) });
    edges.push({ kind: "contains", source: directoryNodeId(parentDir(path)), target: path });
  }
  const ids = new Set(nodes.map((n) => n.id));
  return { nodes, edges, ids, weights };
}
