// Hold a wide root's next page. The preview must already run the bundled
// layout worker and admit a search while Cancel still has a read to stop.
// Only the paged root is staged. The window's shared graph is the server's.

import assert from "node:assert/strict";

const field = '.graph-tab input[aria-label="Find in graph"]';
const kind = '.graph-tab select[aria-label="Node type"]';
const cancel = ".graph-tab .stream-status button";
const dialog = '[role="dialog"][aria-labelledby="confirm-title"]';

async function confirmCancel(page, choice) {
  await page.click(cancel);
  await page.waitForSelector(dialog, { visible: true });
  assert.deepEqual(await page.$$eval(`${dialog} .title, ${dialog} button`,
    (els) => els.map((el) => el.textContent.trim())), ["Close the tab?", "Keep loading", "Close tab"]);
  await page.click(`${dialog} button.${choice}`);
  await page.waitForSelector(dialog, { hidden: true });
}

export default {
  name: "graph-find-cancel",
  async run({ page, shot }) {
    await page.evaluate(() => {
      const log = window.__smoke366 = { held: false, aborted: false, settled: 0, stopped: 0 };
      const fetch = window.fetch.bind(window);
      window.fetch = async (input, init) => {
        const url = new URL(input instanceof Request ? input.url : input, location.href);
        const p = url.searchParams;
        if (!url.pathname.endsWith("/api/fs-graph") || p.get("path") !== "" || !p.has("limit")) {
          return fetch(input, init);
        }
        const start = Number(p.get("cursor"));
        if (start >= 256) {
          log.held = true;
          return new Promise((_, reject) => init.signal.addEventListener("abort", () => {
            log.aborted = true;
            reject(init.signal.reason);
          }, { once: true }));
        }
        const nodes = Array.from({ length: Number(p.get("limit")) }, (_, i) => {
          const n = i + start;
          const path = n === 0 ? "" : n === 254 ? "Find366" : n === 255 ? "Find366.md" : `branch366-${n}`;
          return { id: path, path, name: path, size: 0, kind: n === 255 ? "file" : "directory" };
        });
        const edges = nodes.filter((n) => n.id).map((n) => ({ source: "", target: n.id, kind: "contains" }));
        return Response.json({ root: "", scope: "directory", path: "", depth: 1, nodes, edges,
          truncated: false, done: false, cursor: String(start + nodes.length) });
      };

      // A worker that fails to load can fall back to the main thread. Count
      // a finished frame for the staged nodes and termination of that worker.
      const post = Worker.prototype.postMessage;
      Worker.prototype.postMessage = function (job, ...args) {
        if (job?.nodes?.some?.((node) => node.id === "Find366.md")) {
          log.sent = job.nodes.length;
          this.addEventListener("error", (e) => { log.error = e.message || e.type; });
          // The application's onmessage handler can terminate this worker
          // before our listener observes the final frame from it.
          let done = false;
          let stopped = false;
          this.addEventListener("message", ({ data }) => {
            if (data.done && data.xy.length === job.nodes.length * 2) {
              done = true;
              log.settled++;
              if (stopped) log.stopped++;
            }
          }, { capture: true });
          const stop = this.terminate;
          this.terminate = () => {
            if (done) log.stopped++;
            stopped = true;
            stop.call(this);
          };
        }
        return post.call(this, job, ...args);
      };
      window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.graph.toggle" } }));
    });
    try {
      await page.waitForFunction(() => window.__smoke366.held && window.__smoke366.stopped, { timeout: 8000 });
    } catch (err) {
      const observed = await page.evaluate(() => window.__smoke366);
      throw new Error("Layout did not settle during the preview " + JSON.stringify(observed), { cause: err });
    }
    await page.waitForSelector(cancel, { visible: true });
    assert.equal(await page.$eval(cancel, (el) => el.textContent.trim()), "Cancel");
    // Observe this canvas's latest frame. The other discs must stay drawn.
    await page.$eval(".graph-tab canvas", (canvas) => {
      const ctx = canvas.getContext("2d");
      const { clearRect, arc } = ctx;
      ctx.clearRect = function (...args) {
        window.__smoke366.paint = { lit: 0, dim: 0 };
        return clearRect.apply(this, args);
      };
      ctx.arc = function (...args) {
        window.__smoke366.paint[this.globalAlpha === 1 ? "lit" : "dim"]++;
        return arc.apply(this, args);
      };
    });
    await page.type(field, "find366");
    const matches = (text, lit) => page.waitForFunction((expected, n) => {
      const paint = window.__smoke366.paint;
      return document.querySelector(".graph-tab .match-count")?.textContent.trim() === expected &&
        paint?.lit === n && paint.dim >= 254;
    }, {}, text, lit);
    await matches("2 matches", 2);
    await page.select(kind, "folder");
    await matches("1 match", 1);
    await shot("366-filtered-preview");
    await page.focus(field);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".graph-tab .match-count").textContent.trim());
    assert.equal(await page.$eval(field, (el) => el.value), "");
    assert.equal(await page.$eval(kind, (el) => el.value), "all");

    await confirmCancel(page, "cancel");
    assert.equal(await page.evaluate(() => window.__smoke366.aborted), false);
    await confirmCancel(page, "ok");
    await page.waitForFunction(() => !document.querySelector(".graph-tab") && window.__smoke366.aborted);
    return page.evaluate(() => window.__smoke366);
  },
};
