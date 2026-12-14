import { layoutSimulation, type LayoutJob, type LayoutFrame } from "./layout";

self.onmessage = ({ data }: MessageEvent<LayoutJob>) => {
  const { nodes, edges, force, alpha } = data;
  const sim = layoutSimulation(nodes, edges, force, alpha).stop();
  // Leave the UI enough time to paint a frame before handing it another.
  let publishAt = 0;
  for (;;) {
    sim.tick();
    const done = sim.alpha() <= sim.alphaMin();
    const now = performance.now();
    if (!done && now < publishAt) continue;
    const xy = new Float32Array(nodes.length * 2);
    for (let i = 0; i < nodes.length; i++) {
      xy[i * 2] = nodes[i].x!;
      xy[i * 2 + 1] = nodes[i].y!;
    }
    const frame: LayoutFrame = { xy, done };
    self.postMessage(frame, { transfer: [xy.buffer] });
    if (done) return;
    publishAt = now + 50;
  }
};
