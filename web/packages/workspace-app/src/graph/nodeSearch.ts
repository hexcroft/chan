import type { DrawnNode } from "./canvasNodes";
import { fileBucket, type FileBucket } from "../state/kinds";

export type SearchKind = "all" | DrawnNode["kind"] | FileBucket;

export const SEARCH_KINDS: Record<SearchKind, string> = {
  all: "All types",
  folder: "Directory",
  file: "File",
  doc: "Document",
  source: "Source",
  img: "Media",
  contact: "Contact",
  binary: "Binary",
  tag: "Tag",
  mention: "Mention",
  language: "Language",
  draft: "Draft",
};

/// A search changes only emphasis. Its input is the set already drawn,
/// including drafts and any directories in a language overview.
export function matchingNodes(nodes: readonly DrawnNode[], query: string, kind: SearchKind): Set<string> {
  const needle = query.trim().toLowerCase();
  const matches = new Set<string>();
  for (const node of nodes) {
    const type = node.kind === "draft" && node.group ? "folder" : node.kind;
    if (kind !== "all" && type !== kind &&
        (node.kind !== "file" || fileBucket(node.path, node.node_kind) !== kind)) continue;
    if (node.label.toLowerCase().includes(needle) ||
        ("path" in node && node.path.toLowerCase().includes(needle))) {
      matches.add(node.id);
    }
  }
  return matches;
}
