import { describe, expect, test } from "vitest";
import { activityDirs, dirsAbove, IndexSpine, projectSpine } from "./indexingSpine";

function spine(paths: string[]) {
  const tree = new IndexSpine();
  for (const path of paths) {
    tree.put({ path, state: "pending", children_count: 0, indexable_files: 0, indexed_files: 0 });
  }
  return tree;
}

const tree = spine(["", "docs", "notes", "docs/api", "docs/api/v1", "notes/deep"]);

describe("the directory spine", () => {
  test("coverage updates replace discovery rows without duplicating children", () => {
    const partial = spine(["", "docs", "docs/api"]);
    const row = { path: "docs", state: "indexed" as const, children_count: 1, indexable_files: 3, indexed_files: 3 };
    partial.put(row);
    partial.put(row);
    expect(partial.rows.get("docs")).toEqual(row);
    expect(partial.children.get("")).toEqual(["docs"]);
    expect(partial.children.get("docs")).toEqual(["docs/api"]);
    expect(partial.children.get("docs/api")).toBeUndefined();
  });

  test("shows every level by default with a single parent edge for each directory", () => {
    const view = projectSpine(tree, "chan", [], [], null, 512);
    expect(view.nodes.map((n) => n.label)).toEqual(["chan", "docs", "notes", "api", "deep", "v1"]);
    expect(view.edges).toEqual([
      { kind: "contains", source: "", target: "directory:docs" },
      { kind: "contains", source: "", target: "directory:notes" },
      { kind: "contains", source: "directory:docs", target: "directory:docs/api" },
      { kind: "contains", source: "directory:notes", target: "directory:notes/deep" },
      { kind: "contains", source: "directory:docs/api", target: "directory:docs/api/v1" },
    ]);
    expect(view.folded.size).toBe(0);
  });

  test("a collapse overrides a previously opened or zoomed descendant", () => {
    const view = projectSpine(tree, "chan", ["docs/api"], ["docs"], "docs/api/v1", 512);
    expect(view.folded).toEqual(new Set(["docs"]));
    expect(view.nodes.map((n) => n.label)).toEqual(["chan", "docs +", "notes", "deep"]);
    expect(view.ids.has("directory:docs/api")).toBe(false);
  });

  test("uses breadth first within the budget and marks grouped children", () => {
    const view = projectSpine(tree, "chan", [], [], null, 4);
    expect(view.nodes.map((n) => n.label)).toEqual(["chan", "docs", "notes +", "api +"]);
    expect(view.folded).toEqual(new Set(["notes", "docs/api"]));
    expect(view.edges.every((e) => view.ids.has(e.source) && view.ids.has(e.target))).toBe(true);
  });

  test("prioritizes a zoomed or explicitly opened branch and preserves the path to it", () => {
    for (const view of [
      projectSpine(tree, "chan", [], [], "notes", 4),
      projectSpine(tree, "chan", ["notes", "notes", "gone"], [], null, 4),
    ]) {
      expect(view.ids).toEqual(new Set(["", "directory:docs", "directory:notes", "directory:notes/deep"]));
      expect(view.folded).toEqual(new Set(["docs"]));
    }
    const path = projectSpine(tree, "chan", [], [], "docs/api/v1", 4);
    expect(path.nodes.map((n) => n.id)).toEqual(["", "directory:docs", "directory:docs/api", "directory:docs/api/v1"]);
  });

  test("preview, cached snapshot and a reopened branch keep the same sibling order", () => {
    const shuffled = spine(["", "notes", "docs", "notes/deep", "docs/api", "docs/api/v1"]);
    expect(projectSpine(shuffled, "chan", ["notes"], [], "notes", 512))
      .toEqual(projectSpine(tree, "chan", [], [], null, 512));
  });

  test("handles directories named for object members", () => {
    const named = spine(["", "constructor", "constructor/toString", "__proto__"]);
    const view = projectSpine(named, "chan", [], [], null, 512);
    expect(view.nodes.map((n) => n.label)).toEqual(["chan", "__proto__", "constructor", "toString"]);
  });
});

describe("the directories above a path", () => {
  test("run from the root's own directory down to the path's parent", () => {
    expect(dirsAbove("docs/api/v1")).toEqual(["docs", "docs/api"]);
    expect(dirsAbove("docs")).toEqual([]);
    expect(dirsAbove("")).toEqual([]);
    expect(dirsAbove("__proto__/constructor/x")).toEqual(["__proto__", "__proto__/constructor"]);
  });

  test("lights only visible ancestors, including the closed ancestor of a hidden file", () => {
    const all = projectSpine(tree, "chan", [], [], null, 512);
    const closed = projectSpine(tree, "chan", [], ["docs"], null, 512);
    const file = "docs/api/guide.md";
    expect(activityDirs(file, all.ids)).toEqual(new Set(["directory:docs", "directory:docs/api"]));
    expect(activityDirs(file, closed.ids)).toEqual(new Set(["directory:docs"]));
    for (const other of [null, "", "README.md", "doc/file.md", "docs-other/a.md"]) {
      expect(activityDirs(other, all.ids).size).toBe(0);
    }
  });
});
