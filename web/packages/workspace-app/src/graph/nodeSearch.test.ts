import { expect, test } from "vitest";
import { matchingNodes, type SearchKind } from "./nodeSearch";
import type { DrawnNode } from "./canvasNodes";

const nodes: DrawnNode[] = [
  { kind: "folder", id: "", label: "workspace/", path: "", files: 0, code: 0 },
  { kind: "file", id: "f", label: "main.rs", path: "src/main.rs" },
  { kind: "file", id: "doc", label: "Readme", path: "README.md" },
  { kind: "file", id: "person", label: "Alice", path: "alice.md", node_kind: "contact" },
  { kind: "file", id: "img", label: "Plan", path: "plan.pdf" },
  { kind: "file", id: "bin", label: "Bundle", path: "bundle.zip" },
  { kind: "draft", id: "drafts:", label: "Drafts", group: true },
  { kind: "draft", id: "draft:x", label: "x", group: false },
  { kind: "language", id: "lang", label: "Rust", language: "Rust", files: 1, code: 1 },
  { kind: "tag", id: "#rust", label: "#rust" },
  { kind: "mention", id: "@@alice", label: "@@alice" },
];

test.each<[SearchKind, string, string[]]>([
  ["all", "  RuST ", ["lang", "#rust"]],
  ["folder", "", ["", "drafts:"]],
  ["file", "", ["f", "doc", "person", "img", "bin"]],
  ["source", "src/main", ["f"]],
  ["doc", ".md", ["doc"]],
  ["img", "Plan", ["img"]],
  ["binary", ".zip", ["bin"]],
  ["contact", "Alice", ["person"]],
  ["draft", "", ["draft:x"]],
  ["language", "st", ["lang"]],
  ["tag", "#", ["#rust"]],
  ["mention", "alice", ["@@alice"]],
])("matches %s nodes for %s", (kind, query, ids) => {
  expect(matchingNodes(nodes, query, kind)).toEqual(new Set(ids));
});
