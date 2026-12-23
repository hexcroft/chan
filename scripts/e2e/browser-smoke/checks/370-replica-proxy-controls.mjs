// The fault proxy's two controls, so the replica checks' clean verdicts mean
// something: a run through the proxy with nothing armed changes nothing, and
// an armed rule that never acted is a failure the proxy reports.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Pass-through: a page on the proxy's origin opens a Markdown file, which
// loads as a replica (a hub on the probe with a pump), and types a marker.
// With no rule armed the tab must settle saved with an empty queue, the
// marker once in the editor and once on disk, at least one document socket
// through the proxy, no PUT of the file (a forbid rule makes any PUT a
// violation), no prompt and no banner in the page's whole history, and
// `verifyArms()` and `assertClean()` both clean.
//
// Negative control: the same flow over a second proxy and file, with a hold
// on the file's pushes armed and then disabled before anything is typed. The
// push must pass (the proxy's trace shows it forwarded and the marker lands),
// and `verifyArms()` must then throw `ARMS_NOT_CLEAN` naming that rule as
// unused, as must `assertClean()`. The check fails if either returns: a proxy
// that cannot report an armed rule that did nothing would let every other
// replica check pass without its fault ever happening.
//
// Departing banner: the prompt history (`readPrompts` in
// `lib/replica-e2e.mjs`) must keep what a document showed however briefly,
// and across the document's own departure, or a banner shown just before a
// reload would never fail a check. On a page of the server's origin the
// check adds a recovery-banner-shaped element for about 5 ms and removes it,
// then adds a plain banner and a question banner, removes them about 5 ms
// later and reloads the page in the same task. Each was on screen well under
// the 50 ms a sampling watcher waits between looks. After the reload the
// history must hold all three, from the first document, with their buttons,
// and `assertNoPrompt` must throw on the question.

import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { check, until } from "../lib/hybrid-nav-files.mjs";
import {
  assertNoPrompt, assertQuiet, countIn, diskText, insertAt, openAttempts, openFileInPage, openReplicaPage, proxiedUrl, readHubs,
  readPrompts, waitSettled,
} from "../lib/replica-e2e.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const C2S = "client->server";

/// Open `doc` on a page of the proxy's origin, type `marker` at the end of
/// its first line and wait for it to settle. Answers the readings.
async function flow(ctx, proxy, doc, seed, marker, windowId, pages) {
  const { page, wire } = await openReplicaPage(ctx.browser, proxiedUrl(ctx.serverUrl, proxy.url, windowId));
  pages.push(page);
  const tabId = await openFileInPage(page, doc, seed);
  await waitSettled(page, { tabId, path: doc, want: seed, label: `${doc} settled after its load` });
  const [head, ...rest] = seed.split("\n");
  const want = [head + marker, ...rest].join("\n");
  await insertAt(page, doc, 1, marker);
  const settled = await waitSettled(page, { tabId, path: doc, want, label: `${doc} settled with the marker` });
  const file = join(ctx.workspaceDir, doc);
  await until(`the marker in ${doc} on disk`, 20_000, () => diskText(file) === want, () => ({ disk: diskText(file), want }));
  const prompts = await assertQuiet(page, doc);
  return {
    tabId, settled, prompts,
    sockets: wire.socketsFor(doc).length,
    pushes: wire.sent(doc, "push").length,
    once: { editor: countIn(settled.doc, marker.trim()), disk: countIn(diskText(file), marker.trim()) },
    hubs: await readHubs(page),
    openAttempts: openAttempts(page),
  };
}

export default {
  name: "replica-proxy-controls",
  async run(ctx) {
    const dir = `replica-370-${RUN}`;
    mkdirSync(join(ctx.workspaceDir, dir));
    const record = { legs: {} };
    const proxies = [];
    const pages = [];
    try {
      // Pass-through.
      {
        const proxy = await startDocHoldProxy({ targetUrl: new URL(ctx.serverUrl).origin + "/" });
        proxies.push(proxy);
        const doc = `${dir}/pass-${RUN}.md`;
        const seed = `pass through ${RUN}\n\nsecond line\n`;
        writeFileSync(join(ctx.workspaceDir, doc), seed);
        proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
        const leg = await flow(ctx, proxy, doc, seed, ` P${RUN}p`, `replica-370-pass-${RUN}`, pages);
        const proxySockets = proxy.trace().filter((e) => e.event === "connection" && e.path === doc).length;
        const forwardedPushes = proxy.trace().filter((e) => e.event === "forward" && e.path === doc && e.direction === C2S && e.type === "push").length;
        Object.assign(leg, { proxySockets, forwardedPushes, putCount: proxy.putCount(doc), arms: proxy.verifyArms() });
        record.legs.passThrough = leg;
        check(leg.sockets >= 1 && proxySockets >= 1, `pass-through: no document socket crossed the proxy: ${JSON.stringify({ page: leg.sockets, proxy: proxySockets })}`);
        check(forwardedPushes >= 1, "pass-through: the proxy forwarded no push of the marker");
        check(leg.putCount === 0, `pass-through: ${leg.putCount} PUT of the replica file`);
        check(leg.once.editor === 1 && leg.once.disk === 1, `pass-through: the marker is in the editor ${leg.once.editor} and on disk ${leg.once.disk} times`);
        proxy.assertClean();
        leg.clean = true;
      }

      // Negative control: an armed rule that never acts must fail verifyArms.
      {
        const proxy = await startDocHoldProxy({ targetUrl: new URL(ctx.serverUrl).origin + "/" });
        proxies.push(proxy);
        const doc = `${dir}/negative-${RUN}.md`;
        const seed = `negative control ${RUN}\n\nsecond line\n`;
        writeFileSync(join(ctx.workspaceDir, doc), seed);
        proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
        const rule = "disabled-push-hold";
        const hold = proxy.armFrame({ id: rule, path: doc, direction: C2S, type: "push", action: "hold", deadlineMs: 120_000 });
        hold.disable();
        const leg = await flow(ctx, proxy, doc, seed, ` N${RUN}n`, `replica-370-negative-${RUN}`, pages);
        const forwardedPushes = proxy.trace().filter((e) => e.event === "forward" && e.path === doc && e.direction === C2S && e.type === "push").length;
        Object.assign(leg, { rule, hits: hold.hits, forwardedPushes, putCount: proxy.putCount(doc) });
        record.legs.negative = leg;
        check(forwardedPushes >= 1, "negative control: the push the disabled rule names never crossed the proxy, so the control proves nothing");
        check(hold.hits === 0, `negative control: the disabled rule took ${hold.hits} hit(s)`);
        check(leg.once.editor === 1 && leg.once.disk === 1, `negative control: the marker is in the editor ${leg.once.editor} and on disk ${leg.once.disk} times`);
        let verify = null;
        try {
          proxy.verifyArms();
        } catch (error) {
          verify = { code: error.code, problems: error.problems };
        }
        leg.verifyArms = verify;
        check(verify !== null, "negative control: verifyArms() returned clean with a disabled rule that never acted");
        check(verify.code === "ARMS_NOT_CLEAN", `negative control: verifyArms() threw ${verify.code}`);
        check(verify.problems?.some((p) => p.code === "ARM_UNUSED" && p.rule === rule && p.disabled === true),
          `negative control: verifyArms() did not name the disabled rule as unused: ${JSON.stringify(verify.problems)}`);
        let clean = null;
        try {
          proxy.assertClean();
        } catch (error) {
          clean = { code: error.code, rules: (error.problems ?? []).map((p) => p.rule ?? p.code) };
        }
        leg.assertClean = clean;
        check(clean?.code === "PROXY_NOT_CLEAN" && clean.rules.includes(rule), `negative control: assertClean() did not fail on the disabled rule: ${JSON.stringify(clean)}`);
      }

      // Departing banner: the history keeps what a departing document showed.
      {
        const { page } = await openReplicaPage(ctx.browser, proxiedUrl(ctx.serverUrl, ctx.serverUrl, `replica-370-departing-${RUN}`));
        pages.push(page);
        const brief = { text: `Brief banner ${RUN}.`, buttons: ["Restore"] };
        const plain = { text: `Departing banner ${RUN}.`, buttons: ["Restore", "Discard"] };
        const question = { text: `Departing question ${RUN}?`, buttons: ["Keep my edits", "Use the current text"] };
        const leg = { documentsBefore: (await readPrompts(page)).documents };
        record.legs.departing = leg;
        check((await readPrompts(page)).banners.length === 0, "departing banner: the page showed a banner before the control");
        leg.briefMs = await page.evaluate(async (b) => {
          const el = document.createElement("div");
          el.className = "recovery-banner";
          el.append(Object.assign(document.createElement("span"), { className: "recovery-banner-text", textContent: b.text }));
          for (const label of b.buttons) el.append(Object.assign(document.createElement("button"), { textContent: label }));
          document.body.append(el);
          const from = performance.now();
          await new Promise((resolve) => setTimeout(resolve, 5));
          el.remove();
          return performance.now() - from;
        }, brief);
        const loaded = page.waitForNavigation({ waitUntil: "domcontentloaded", timeout: 30_000 });
        await page.evaluate((shown, key) => {
          const make = (b, question) => {
            const el = document.createElement("div");
            el.className = question ? "recovery-banner recovery-banner-question" : "recovery-banner";
            el.append(Object.assign(document.createElement("span"), { className: "recovery-banner-text", textContent: b.text }));
            for (const label of b.buttons) el.append(Object.assign(document.createElement("button"), { textContent: label }));
            return el;
          };
          const els = [make(shown[0], false), make(shown[1], true)];
          document.body.append(...els);
          const from = performance.now();
          setTimeout(() => {
            for (const el of els) el.remove();
            sessionStorage.setItem(key, String(performance.now() - from));
            location.reload();
          }, 5);
        }, [plain, question], `smoke370-${RUN}`);
        await loaded;
        await page.waitForSelector(".pane", { timeout: 30_000 });
        leg.departingMs = Number(await page.evaluate((key) => sessionStorage.getItem(key), `smoke370-${RUN}`));
        const seen = await readPrompts(page);
        leg.seen = seen;
        const held = (list, kind, b) => list.find((e) => e.kind === kind && e.text === b.text && JSON.stringify(e.buttons) === JSON.stringify(b.buttons));
        const heldBrief = held(seen.banners, "banner", brief);
        const heldPlain = held(seen.banners, "banner", plain);
        const heldQuestion = held(seen.prompts, "question-banner", question);
        check(leg.briefMs < 50 && leg.departingMs > 0 && leg.departingMs < 50,
          `departing banner: the elements were shown too long to prove anything: ${JSON.stringify({ brief: leg.briefMs, departing: leg.departingMs })}`);
        check(seen.documents === leg.documentsBefore + 1, `departing banner: the page did not load exactly once more: ${seen.documents} documents after ${leg.documentsBefore}`);
        check(heldBrief?.load === leg.documentsBefore, `departing banner: the history lost the brief banner: ${JSON.stringify(seen.banners)}`);
        check(heldPlain?.load === leg.documentsBefore, `departing banner: the history lost the banner shown before the reload: ${JSON.stringify(seen.banners)}`);
        check(heldQuestion?.load === leg.documentsBefore, `departing banner: the history lost the question shown before the reload: ${JSON.stringify(seen.prompts)}`);
        let refused = null;
        try {
          await assertNoPrompt(page, "departing banner");
        } catch (error) {
          refused = error.message;
        }
        leg.assertNoPrompt = refused;
        check(refused?.includes(question.text), `departing banner: assertNoPrompt passed over the departed question: ${refused}`);
      }
      return JSON.parse(maskTokens(JSON.stringify(record)));
    } catch (error) {
      record.traces = proxies.map((proxy) => JSON.parse(proxy.dumpTrace()).slice(-200));
      error.smokeDetails = JSON.parse(maskTokens(JSON.stringify(record)));
      for (const [i, page] of pages.entries()) if (!page.isClosed()) await ctx.shot(`370-failure-${i}`, page).catch(() => {});
      throw error;
    } finally {
      for (const page of pages) if (!page.isClosed()) await page.close().catch(() => {});
      for (const proxy of proxies) await proxy.close().catch(() => {});
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
