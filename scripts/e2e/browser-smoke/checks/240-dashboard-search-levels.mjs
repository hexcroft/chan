// A small directory tree loads in full, including nested paths. Double-clicks
// collapse and expand branches locally. Each tab remembers its collapsed
// branches in its session. The last leg double-clicks a node under Details
// to exercise the short window in which the second click passes through.
//
// Disc positions come from the canvas. A click verifies the directory by
// its Details title, even if the stream order differs from the draw order.

import assert from "node:assert/strict";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { request } from "../lib/drafts.mjs";
import { graphDiscPoints, steadyGraphDiscs, traceGraphDiscs, untraceGraphDiscs } from "../lib/graph-discs.mjs";

const RUN = Date.now().toString(36);
const DIR = `search-levels-${RUN}`;
/// The fixture: DIR holds alpha and beta, alpha holds one and three, and one
/// holds two. Each leaf carries a note, so every directory has text to index.
const LEAVES = ["alpha/one/two", "alpha/three", "beta"];
const DEEPEST = `${DIR}/${LEAVES[0]}`;
const HOST = ".slide-indexing .indexing-graph-host";
const HINT = "double-click a directory to collapse or expand it";
/// Longer than the session save's debounce and its write, on a loaded host.
const SAVED_WITHIN_MS = 10_000;
/// The room Details takes at the canvas's right side: its default width and
/// the margin on either side of it.
const DETAILS_ROOM = 320 + 24;
const delay = (ms) => new Promise((done) => setTimeout(done, ms));

function windowUrl(ctx, windowId, layout) {
  const url = new URL(ctx.serverUrl);
  url.searchParams.set("w", windowId);
  if (layout) url.hash = "s=" + encodeURIComponent(JSON.stringify(layout));
  return url.href;
}

/// The stream sends a row during discovery and again with its final counts.
async function indexingState(ctx) {
  const reply = await request(ctx, "/api/indexing/state?stream=1");
  assert.equal(reply.status, 200, `GET /api/indexing/state: ${reply.status} ${reply.text?.slice(0, 200)}`);
  const events = reply.text.trim().split("\n").map((line) => JSON.parse(line));
  assert.equal(events[0].mode, "replace");
  assert.equal(events.at(-1).type, "done");
  const paths = new Set(events.flatMap((event) => (event.nodes ?? []).map((node) => node.path)));
  return [...paths].sort((a, b) => a.split("/").length - b.split("/").length);
}

/// The Dashboard tab of the window's saved session, or null.
async function savedDashboard(ctx, windowId) {
  const reply = await request(ctx, `/api/session?w=${encodeURIComponent(windowId)}`);
  if (reply.status === 204) return null;
  assert.equal(reply.status, 200, `GET /api/session: ${reply.status}`);
  const find = (node) => {
    if (!node) return null;
    if (node.k === "s") return find(node.a) ?? find(node.b);
    return [...(node.t ?? []), ...(node.bt ?? [])].find((tab) => tab.k === "d") ?? null;
  };
  return find(reply.json.layout);
}

async function showSlide(page, label, selector) {
  const clicked = await page.evaluate((dotLabel) => {
    const dot = document.querySelector(`.dashboard.active .dot-btn[aria-label="${dotLabel}"]`);
    if (!(dot instanceof HTMLElement)) return false;
    dot.click();
    return true;
  }, label);
  if (!clicked) throw new Error(`carousel dot not found: ${label}`);
  await page.waitForSelector(`.dashboard.active ${selector}`, { timeout: 15_000 });
}

/// The discs once they hold still and number `want`.
async function discs(page, want, what) {
  const deadline = Date.now() + 30_000;
  for (;;) {
    const read = await steadyGraphDiscs(page, HOST);
    if (read.count === want) return read;
    if (Date.now() > deadline) throw new Error(`${what}: the slide draws ${read.count} discs, not ${want}`);
    await delay(300);
  }
}

/// The title of the slide's Details panel, which names the selected
/// directory, or null while nothing is selected.
function selectedName(page) {
  return page.evaluate(async () => {
    const frame = () => new Promise((done) => requestAnimationFrame(() => done()));
    await frame();
    await frame();
    return document.querySelector(".slide-indexing aside.inspector .title-text")?.textContent?.trim() ?? null;
  });
}

/// Select the directory named `name` by clicking the slide's discs in turn,
/// the one at `likely` first, and answer its place among the discs.
async function select(page, name, likely) {
  const seen = [];
  const total = (await steadyGraphDiscs(page, HOST)).count;
  const others = Array.from({ length: total }, (_, i) => i).filter((i) => i !== likely);
  for (const i of [likely, ...others]) {
    await steadyGraphDiscs(page, HOST);
    const at = (await graphDiscPoints(page, HOST))[i];
    if (!at) continue;
    await page.mouse.click(at.x, at.y);
    const title = await selectedName(page);
    seen.push(title);
    if (title === name) return i;
  }
  throw new Error(`no disc selects ${name}: the discs select ${JSON.stringify(seen)}`);
}

/// Close Details by its own button, which clears the selection.
async function closeDetails(page) {
  await page.evaluate(() => document.querySelector(".slide-indexing aside.inspector button.close")?.click());
  await page.waitForFunction(() => !document.querySelector(".slide-indexing aside.inspector"), { timeout: 5_000 });
}

/// Allow 100 ms for observing the class after the 500 ms timer starts.
/// Earlier clearing is a defect; a later read cannot rule out delivery lag.
function expiredDetails(reading) {
  const last = reading.after ?? reading.before;
  if (typeof last.enteredAt === "number" && last.readAt - last.enteredAt < 400) {
    const error = new Error(`DETAILS_SETTLE_ENDED_EARLY: Details' settle window cleared before its duration: ${JSON.stringify(reading)}`);
    error.code = "DETAILS_SETTLE_ENDED_EARLY";
    return error;
  }
  const error = new Error(`ENVIRONMENT_DETAILS_SETTLE_ELAPSED: Details' observed settle window cleared before the second click reached it: ${JSON.stringify(reading)}`);
  error.code = "ENVIRONMENT_DETAILS_SETTLE_ELAPSED";
  return error;
}

/// Two clicks at one point a tenth of a second apart. The overlay leg also
/// observes the class before the first click, so a slow round trip cannot
/// mislabel an absent settle window as one that already expired.
export async function pressTwice(page, at, underDetails = false) {
  const reading = {};
  if (underDetails) {
    await page.waitForFunction(() => {
      const row = document.querySelector(".slide-indexing .indexing-row");
      return row && !row.classList.contains("details-settling") && !row.querySelector("aside.inspector");
    }, { timeout: 5_000 });
    await page.evaluate(() => {
      const row = document.querySelector(".slide-indexing .indexing-row");
      const state = { entered: false, enteredAt: null, firstAt: null, secondAt: null, secondSettling: null };
      const sample = (records = []) => {
        const settling = row.classList.contains("details-settling");
        if (settling || records.some((record) => record.oldValue?.split(/\s+/).includes("details-settling"))) {
          state.entered = true;
          state.enteredAt ??= performance.now();
        }
        return settling;
      };
      const observer = new MutationObserver(sample);
      observer.observe(row, { attributes: true, attributeFilter: ["class"], attributeOldValue: true });
      const press = (event) => {
        if (event.detail === 1) state.firstAt = performance.now();
        if (event.detail === 2) {
          state.secondAt = performance.now();
          state.secondSettling = sample(observer.takeRecords());
        }
      };
      row.addEventListener("mousedown", press, true);
      window.__smokeDetailsPress = {
        read: () => {
          const settling = sample(observer.takeRecords());
          return { ...state, settling, readAt: performance.now() };
        },
        stop: () => { observer.disconnect(); row.removeEventListener("mousedown", press, true); },
      };
    });
  }
  try {
    await page.mouse.click(at.x, at.y);
    await delay(100);
    if (underDetails) {
      reading.before = await page.evaluate(() => window.__smokeDetailsPress.read());
      assert.ok(reading.before.entered, `Details never entered its settle window after the first click: ${JSON.stringify(reading.before)}`);
      if (!reading.before.settling) throw expiredDetails(reading);
    }
    await page.mouse.down({ clickCount: 2 });
    await page.mouse.up({ clickCount: 2 });
    if (underDetails) {
      reading.after = await page.evaluate(() => window.__smokeDetailsPress.read());
      assert.notEqual(reading.after.secondSettling, null, "the second mousedown was not observed on the indexing row");
      if (!reading.after.secondSettling) throw expiredDetails(reading);
    }
    return reading;
  } catch (error) {
    error.smokeDetails = { detailsPress: reading };
    throw error;
  } finally {
    if (underDetails) await page.evaluate(() => {
      window.__smokeDetailsPress?.stop();
      delete window.__smokeDetailsPress;
    });
  }
}

/// The disc of the directory at `path`, with Details closed and the layout
/// at rest. The likely order is a hint until the inspector confirms the name.
async function discOf(page, path, paths) {
  const likely = paths.indexOf(path);
  const index = await select(page, path.split("/").at(-1), likely);
  await closeDetails(page);
  await steadyGraphDiscs(page, HOST);
  return { index, at: (await graphDiscPoints(page, HOST))[index] };
}

async function doubleClick(page, path, paths) {
  await pressTwice(page, (await discOf(page, path, paths)).at);
  assert.equal(await selectedName(page), path.split("/").at(-1));
  await closeDetails(page);
}

/// Pan the spine to the right until the disc at `at` lies where Details
/// opens over the canvas, and answer where the disc is then. The press
/// starts on a point no disc is near and ends inside the canvas, which is
/// what makes it a pan.
async function panUnderDetails(page, at) {
  const box = await page.evaluate((host) => {
    const r = document.querySelector(`${host} canvas`).getBoundingClientRect();
    return { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
  }, HOST);
  const dx = Math.max(0, box.right - DETAILS_ROOM + 80 - at.x);
  const points = await graphDiscPoints(page, HOST);
  const clear = (p) => points.every((d) => Math.hypot(d.x - p.x, d.y - p.y) > 40);
  const starts = [];
  for (let y = box.top + 20; y < box.bottom - 20; y += 40) starts.push({ x: box.left + 20, y });
  const from = starts.find(clear);
  if (!from || from.x + dx > box.right - 10) {
    throw new Error(`no room to pan the spine by ${dx} px: ${JSON.stringify({ box, at })}`);
  }
  await page.mouse.move(from.x, from.y);
  await page.mouse.down();
  await page.mouse.move(from.x + dx, from.y, { steps: 8 });
  await page.mouse.up();
  await steadyGraphDiscs(page, HOST);
  // A disc panned out of view is no longer painted, so the disc is found
  // again by where the pan put it, not by its place among the discs.
  const moved = (await graphDiscPoints(page, HOST)).find((d) => Math.hypot(d.x - (at.x + dx), d.y - at.y) < 8);
  const covered = moved && moved.x > box.right - DETAILS_ROOM + 20 && moved.x < box.right - 20;
  if (!covered) {
    throw new Error(`the pan did not put the disc under Details: ${JSON.stringify({ box, at, dx, moved })}`);
  }
  return moved;
}

export default {
  name: "dashboard-search-levels",
  async run(ctx) {
    for (const leaf of LEAVES) {
      mkdirSync(join(ctx.workspaceDir, DIR, leaf), { recursive: true });
      writeFileSync(join(ctx.workspaceDir, DIR, leaf, "note.md"), `# ${leaf}\n`);
    }
    const windowId = `smoke-240-${RUN}`;
    const pages = [];
    const errors = [];
    const asked = [];
    const open = async (href) => {
      const page = await ctx.browser.newPage();
      pages.push(page);
      page.on("pageerror", (error) => errors.push(error.message));
      page.on("request", (sent) => {
        const url = new URL(sent.url());
        if (url.pathname.endsWith("/api/indexing/state")) {
          asked.push({ stream: url.searchParams.get("stream"), since: url.searchParams.get("since"), open: url.searchParams.has("open") });
        }
      });
      await page.setViewport({ width: 1280, height: 800 });
      await page.goto(href, { waitUntil: "domcontentloaded", timeout: 60_000 });
      await page.waitForSelector(".dashboard.active .carousel", { timeout: 30_000 });
      // The trace sees a frame only as it is painted, and a spine at rest
      // paints none: it goes in before the Search slide mounts its canvas.
      await showSlide(page, "Metrics", ".metrics-slide");
      await traceGraphDiscs(page, HOST);
      await showSlide(page, "Search", `${HOST} canvas`);
      return page;
    };
    try {
      const start = Date.now();
      let paths;
      for (;;) {
        paths = await indexingState(ctx);
        if (paths.includes(DEEPEST)) break;
        if (Date.now() - start > 30_000) throw new Error(`the indexing state never listed ${DEEPEST}`);
        await delay(250);
      }
      const folded = paths.filter((path) => !path.startsWith(`${DIR}/`));
      assert.equal(paths.length - folded.length, 5, "all five fixture descendants are in the stream");
      assert.ok(paths.length <= 512, "the small workspace fits the initial draw budget");
      const first = await open(windowUrl(ctx, windowId, { k: "l", f: 1, t: [{ k: "d", cs: 3, ar: false, a: 1 }] }));
      const full = await discs(first, paths.length, "the full directory tree");
      await ctx.shot("240-full-tree", first);
      assert.equal(
        await first.evaluate(() => document.querySelector(".slide-indexing .indexing-hint")?.textContent?.trim() ?? null),
        HINT,
        "the slide names the gesture while a directory holds directories",
      );
      await doubleClick(first, DIR, paths);
      const collapsed = await discs(first, folded.length, `${DIR} collapsed`);
      await ctx.shot("240-collapsed", first);
      await doubleClick(first, DIR, folded);
      const expanded = await discs(first, paths.length, `${DIR} expanded`);
      await ctx.shot("240-expanded", first);

      // Persist a collapsed branch and reload the window from its session.
      await doubleClick(first, DIR, paths);
      await discs(first, folded.length, `${DIR} collapsed again`);
      const start2 = Date.now();
      let saved = null;
      for (;;) {
        saved = await savedDashboard(ctx, windowId);
        if (saved?.dc?.includes(DIR) && !saved?.de?.includes(DIR)) break;
        if (Date.now() - start2 > SAVED_WITHIN_MS) {
          throw new Error(`the saved session did not hold the collapsed directory: ${JSON.stringify(saved)}`);
        }
        await delay(200);
      }
      await untraceGraphDiscs(first);
      await first.close();

      const again = await open(windowUrl(ctx, windowId));
      const restored = await discs(again, folded.length, "the window opened again from its session");
      await ctx.shot("240-reopened", again);

      const under = await panUnderDetails(again, (await discOf(again, DIR, folded)).at);
      await ctx.shot("240-under-details", again);
      const detailsPress = await pressTwice(again, under, true);
      assert.equal(await selectedName(again), DIR, "Details is open for the directory");
      await ctx.shot("240-opened-under-details", again);
      const start3 = Date.now();
      for (;;) {
        const reopened = await savedDashboard(ctx, windowId);
        if (reopened?.de?.includes(DIR) && !reopened?.dc?.includes(DIR)) break;
        if (Date.now() - start3 > SAVED_WITHIN_MS) {
          throw new Error(`a double-click through Details did not expand the directory: ${JSON.stringify(reopened)}`);
        }
        await delay(200);
      }
      assert.ok(asked.length > 0 && asked.every((ask) => ask.stream === "1" && !ask.open), "the slide streams the tree without per-directory queries");
      assert.ok(asked.some((ask) => ask.since), "a refresh requests only changes since the last revision");
      await untraceGraphDiscs(again);
      assert.deepEqual(errors, []);
      return {
        full: full.count,
        collapsed: collapsed.count,
        expanded: expanded.count,
        saved: saved.dc,
        restored: restored.count,
        underDetails: under,
        detailsPress,
        requests: asked.length,
      };
    } catch (error) {
      error.smokeDetails = { ...error.smokeDetails, requests: asked, pageErrors: errors };
      for (const [index, page] of pages.entries()) {
        if (!page.isClosed()) await ctx.shot(`240-failure-${index}`, page).catch(() => {});
      }
      throw error;
    } finally {
      for (const page of pages) await page.close().catch(() => {});
      // The runner keeps one server and one workspace for every check: the
      // fixture and the saved window go with this one.
      rmSync(join(ctx.workspaceDir, DIR), { recursive: true, force: true });
      await request(ctx, `/api/session?w=${encodeURIComponent(windowId)}`, { method: "DELETE" }).catch(() => {});
    }
  },
};
