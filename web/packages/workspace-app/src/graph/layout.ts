import { forceCollide, forceLink, forceManyBody, forceSimulation, forceX, forceY, type SimulationNodeDatum } from "d3-force";
import type { GraphForce } from "./force";

export interface LayoutNode extends SimulationNodeDatum {
  id: string;
  parentId: string | null;
  depth: number;
  linkedDepth: number;
  radius: number;
}

export type LayoutEdge<N extends LayoutNode = LayoutNode> = { source: string | N; target: string | N; kind: string };
export type LayoutJob = { nodes: LayoutNode[]; edges: LayoutEdge[]; force: GraphForce; alpha: number };
export type LayoutFrame = { xy: Float32Array; done: boolean };

export function yBand(node: LayoutNode, force: GraphForce): number {
  if (node.depth >= 0) return node.depth;
  return force.metaLift > 0 && node.linkedDepth >= 0 ? node.linkedDepth + force.metaLift : -1;
}

/// Use the same forces for interactive graphs and for layouts computed in a worker.
export function layoutSimulation<N extends LayoutNode, E extends LayoutEdge<N>>(
  nodes: N[], edges: E[], force: GraphForce, alpha: number,
) {
  const index = new Map(nodes.map((n) => [n.id, n]));
  return forceSimulation<N>(nodes)
    .force("link", forceLink<N, E>(edges)
      .id((d) => d.id)
      .distance((d) => d.kind === "link" ? force.linkDistance : force.linkDistanceTag)
      .strength(force.linkStrength))
    .force("charge", forceManyBody<N>().strength(force.chargeStrength))
    .force("collide", forceCollide<N>().radius((d) => d.radius + force.collidePad))
    .force("x", forceX<N>(0).strength(force.centerStrength))
    .force("y", forceY<N>((d) => -Math.max(0, yBand(d, force)) * force.hierarchyYSpacing)
      .strength((d) => yBand(d, force) < 0 ? force.centerStrength : force.hierarchyYStrength))
    .force("parentX", (a: number) => {
      for (const n of nodes) {
        if (n.parentId === null) continue;
        const parent = index.get(n.parentId);
        if (parent?.x !== undefined) {
          n.vx = (n.vx ?? 0) + (parent.x - (n.x ?? 0)) * force.parentXStrength * a;
        }
      }
    })
    .velocityDecay(force.velocityDecay)
    .alpha(alpha);
}

/// Place subtrees in path order, with a separate right margin at each level.
/// An isolated chain can fill the space beside a wide branch at another depth.
export function layoutTree(nodes: readonly LayoutNode[]): void {
  const children = new Map<string | null, LayoutNode[]>();
  const ids = new Set(nodes.map((n) => n.id));
  for (const n of nodes) {
    const parent = n.parentId !== null && ids.has(n.parentId) ? n.parentId : null;
    const list = children.get(parent);
    if (list) list.push(n);
    else children.set(parent, [n]);
  }
  const right: number[] = [];
  const levels = new Map<LayoutNode, number>();
  function place(n: LayoutNode, level: number): void {
    levels.set(n, level);
    const group = children.get(n.id);
    const left = (right[level] ?? 0) + n.radius;
    if (group) {
      right[level + 1] = Math.max(right[level + 1] ?? 0, left - group[0].radius);
      for (const child of group) place(child, level + 1);
      n.x = (group[0].x! + group[group.length - 1].x!) / 2;
    } else {
      n.x = left;
    }
    right[level] = n.x + n.radius + 10;
    n.vx = n.vy = 0;
  }
  const roots = children.get(null) ?? [];
  for (const root of roots) place(root, 0);
  const width = Math.max(0, ...right);
  const spacing = Math.max(90, Math.min(260, width / (1.9 * Math.max(1, right.length - 1))));
  const center = roots.length === 1 ? roots[0].x! : width / 2;
  for (const [n, level] of levels) {
    n.x! -= center;
    n.y = -level * spacing;
  }
}
