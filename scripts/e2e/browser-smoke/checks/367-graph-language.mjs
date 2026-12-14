// From a source file's Details, see its language by directory, then open
// a directory on the canvas. The matching file page must be searchable.
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import { navigateFiles, selectFile } from "../lib/files.mjs";
import { graphDiscPoints, steadyGraphDiscs, traceGraphDiscs, untraceGraphDiscs } from "../lib/graph-discs.mjs";

const host = ".graph-tab.active";
const toolbar = host + ' [aria-label="Language view"]';
const metric = toolbar + ' [aria-label="Size directories by"]';

export default {
  name: "graph-language",
  async run({ page, workspaceDir, shot }) {
    const fixture = mkdtempSync(join(workspaceDir, "language367-"));
    await traceGraphDiscs(page, host);
    try {
      for (const group of ["client", "server"]) {
        const src = join(fixture, group, "src");
        mkdirSync(src, { recursive: true });
        for (let i = 0; i < (group === "client" ? 12 : 4); i++) {
          writeFileSync(join(src, "module367_" + i + ".rs"), "fn example() {}\n");
        }
      }
      const dir = basename(fixture) + "/client/src";
      await navigateFiles(page, dir);
      await selectFile(page, dir + "/module367_0.rs", { details: true });
      const link = 'aside[aria-label="Details"] button.lang-link';
      await page.waitForSelector(link, { visible: true });
      await page.click(link);
      await page.waitForSelector(metric, { visible: true });
      assert.equal(await page.$eval(metric, (el) => el.value), "files");
      assert.equal(await page.$eval(toolbar + " strong", (el) => el.textContent), "Rust");
      await page.select(metric, "code");
      await steadyGraphDiscs(page, host);
      await shot("367-directories");
      // The only Rust files in this fixture sit in two leaf directories.
      // The two leaves share a depth and either one admits a drilldown.
      const points = await graphDiscPoints(page, host);
      assert.ok(points.length >= 6, "the Rust view includes both src directories and their ancestors");
      const leaf = points.sort((a, b) => a.y - b.y)[0];
      await page.mouse.click(leaf.x, leaf.y, { count: 2 });
      await page.waitForSelector(toolbar + ' button[title="Show workspace graph"]');
      await page.waitForSelector(metric, { hidden: true });
      await page.waitForFunction((selector) => /(?:4|12) files/.test(document.querySelector(selector)?.textContent), {}, toolbar);
      await page.type(host + ' input[aria-label="Find in graph"]', "module367_0.rs");
      await page.waitForFunction((selector) => document.querySelector(selector)?.textContent.trim() === "1 match", {}, host + " .match-count");
      await shot("367-files");
      // The same report supplies Search, including counts for files whose
      // directories have never been expanded in the file browser.
      await page.evaluate(() => window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.search.toggle" } })));
      const panel = '[role="dialog"][aria-label="Search"]';
      const field = panel + " .search input";
      await page.waitForSelector(field, { visible: true });
      await page.click(field, { count: 3 });
      await page.keyboard.press("Backspace");
      await page.type(field, "language:Rust");
      await page.waitForFunction((selector, path) => [...document.querySelectorAll(selector)].some((row) =>
        row.querySelector(".path")?.textContent === path && row.querySelector(".preview")?.textContent === "1 SLOC"
      ), {}, panel + " .hits li", basename(fixture) + "/server/src/module367_0.rs");
      await shot("367-language-search");
      await page.keyboard.press("Escape");
      return { directoriesAndAncestors: points.length };
    } finally {
      await untraceGraphDiscs(page);
      rmSync(fixture, { recursive: true, force: true });
    }
  },
};
