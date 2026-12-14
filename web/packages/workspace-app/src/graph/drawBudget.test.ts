// @vitest-environment node

import { expect, test } from "vitest";
import { limitCanvas } from "./drawBudget";
import type { CanvasEdge } from "./canvasNodes";

test("a wide root reserves space for a selection, its spine and a linked file", () => {
  const children = Array.from({ length: 5000 }, (_, i) => "folder-" + i);
  const visible = new Set(["", ...children, "a", "b"]);
  const edges: CanvasEdge[] = children.map((target) => ({ source: "", target, kind: "contains" }));
  edges.push({ source: children[4999], target: "a", kind: "contains" },
    { source: children[4998], target: "b", kind: "contains" }, { source: "a", target: "b", kind: "link" });
  const drawn = limitCanvas(visible, edges, "a", [""], 6);
  expect(drawn).toEqual(new Set(["", children[0], children[4999], "a", children[4998], "b"]));
  expect(limitCanvas(visible, edges, "a", [""], visible.size)).toBeNull();
});
