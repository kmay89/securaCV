// canary-local/tests/overview_probe.mjs — the Overview's keyboard focus, in a browser.
//
// The Overview (room.html, drawn by assets/room.js) rebuilds its whole list of
// stages on every change: picking a stage, closing one in the stacked layout,
// "Clear my progress", and a storage event from another tab or from the shell
// that frames it. A rebuild replaces the control that had focus with a copy of
// itself, and for a while nothing put focus back: a keyboard user who pressed
// Enter on a stage heading was left on <body>, and the arrow keys that walk
// the stages stopped reaching the headings. The page logic tests read the
// source and cannot see where focus is; this probe can.
//
// What it holds, in headless Chromium, with zero page errors:
//   1. wide: Enter and Space on a stage heading open the stage and focus stays
//      on that heading, so Left and Right still walk the line; the walk button
//      inside a stage hands focus to the heading of the stage it opens;
//   2. a redraw (a storage event) leaves focus on the same bench link and the
//      same secondary link, takes it from nothing outside the list, and gives
//      it to nothing when nothing in the list had it;
//   3. a mouse click on a heading keeps focus there and draws no keyboard ring;
//   4. stacked (a phone's width): Enter on the open stage's heading closes it,
//      Enter again opens it, focus on the heading both times;
//   5. "Clear my progress" hides itself, so the line beside it says the
//      progress is cleared and takes focus; the next redraw puts the standing
//      sentence back;
//   6. framed by the shell (lab.html): a redraw of the Overview does not pull
//      focus out of the shell around it.
//
// Stage ids and bench slugs are read from build-line.json and from the page,
// never typed here.
//
// Uses playwright (or playwright-core with PW_EXECUTABLE set), like the other
// probes. Prints OVERVIEW_PROBE_OK / exits 0 on success.

import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { readFileSync } from "node:fs";
import { extname, join, dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { indexTree, lookup } from "./probe_server.mjs";

const ROOT = resolve(join(dirname(fileURLToPath(import.meta.url)), "../.."));
const FILES = indexTree(ROOT);
const TYPES = {
  ".html": "text/html", ".js": "text/javascript", ".mjs": "text/javascript",
  ".json": "application/json", ".css": "text/css", ".svg": "image/svg+xml",
  ".png": "image/png", ".woff2": "font/woff2",
};

const pw = await (async () => {
  try { return await import("playwright"); }
  catch { return await import("playwright-core"); }
})();

const fail = (m) => { console.error("OVERVIEW_PROBE_FAIL:", m); process.exit(1); };

const manifest = JSON.parse(readFileSync(join(ROOT, "canary-local", "build-line.json"), "utf8"));
const firstStage = manifest.stages[0];
const firstBench = (firstStage.benches || firstStage.tracks[0].benches)[0];

const server = createServer(async (req, res) => {
  try {
    if (req.url.split("?")[0] === "/favicon.ico") { res.writeHead(204); return res.end(); }
    // the URL never becomes a path: it is looked up in the tree's index
    // (probe_server.mjs), so the path that reaches readFile is the index's
    const file = lookup(FILES, req.url);
    if (!file) { res.writeHead(404); return res.end("not found"); }
    const body = await readFile(file);
    res.writeHead(200, { "content-type": TYPES[extname(file)] || "application/octet-stream" });
    res.end(body);
  } catch { res.writeHead(404); res.end("not found"); }
});
await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
const base = `http://127.0.0.1:${server.address().port}/canary-local/`;

const browser = await pw.chromium.launch(
  process.env.PW_EXECUTABLE ? { executablePath: process.env.PW_EXECUTABLE } : {}
);
const errors = [];

// A page on its own context, so one walk's stored progress is not the next one's.
async function open(path, width, seed) {
  const ctx = await browser.newContext({ viewport: { width, height: 900 } });
  const page = await ctx.newPage();
  page.on("console", (m) => { if (m.type() === "error") errors.push(`${path}: console: ${m.text()}`); });
  page.on("pageerror", (e) => errors.push(`${path}: pageerror: ${String(e)}`));
  if (seed) await page.addInitScript((kv) => { for (const k of Object.keys(kv)) localStorage.setItem(k, kv[k]); }, seed);
  await page.goto(base + path, { waitUntil: "load", timeout: 45000 });
  return { ctx, page };
}

// Where focus is, in the terms the checks below compare.
const where = (frame) => frame.evaluate(() => {
  const a = document.activeElement;
  return {
    tag: a.tagName, id: a.id || "", cls: String(a.className || ""),
    href: a.getAttribute("href"), expanded: a.getAttribute("aria-expanded"),
    ring: a.matches(":focus-visible"),
  };
});
const show = (w) => JSON.stringify(w);
const redraw = (frame, key) => frame.evaluate((k) => { window.dispatchEvent(new StorageEvent("storage", { key: k })); }, key);

try {
  // ── 1 and 2: wide ─────────────────────────────────────────────────────────
  {
    const { ctx, page } = await open("room.html", 1440);
    await page.waitForSelector(".st-head", { timeout: 15000 });
    const ids = await page.$$eval(".st-head", (xs) => xs.map((x) => x.getAttribute("data-stage")));
    if (ids.length !== manifest.stages.length) fail(`the Overview drew ${ids.length} stage headings for ${manifest.stages.length} stages`);
    if (ids.length < 4) fail("this probe walks four stages; the manifest has fewer");
    const head = (i) => `st-head-${ids[i]}`;

    await page.focus("#" + head(2));
    await page.keyboard.press("Enter");
    let w = await where(page);
    if (w.id !== head(2) || w.expanded !== "true") fail(`Enter on stage 3's heading should open it and leave focus there; focus is on ${show(w)}`);
    await page.keyboard.press("ArrowRight");
    w = await where(page);
    if (w.id !== head(3) || w.expanded !== "true") fail(`ArrowRight after Enter should move to stage 4's heading and open it; focus is on ${show(w)}`);
    await page.keyboard.press("Space");
    w = await where(page);
    if (w.id !== head(3) || w.expanded !== "true") fail(`Space on the open stage's heading should leave it open with focus there; focus is on ${show(w)}`);
    await page.keyboard.press("ArrowLeft");
    w = await where(page);
    if (w.id !== head(2)) fail(`ArrowLeft should still walk back to stage 3; focus is on ${show(w)}`);

    // the walk button inside the open stage
    await page.focus(`#st-body-${ids[2]} .walk [data-go="${ids[3]}"]`);
    await page.keyboard.press("Enter");
    w = await where(page);
    if (w.id !== head(3) || w.expanded !== "true") fail(`the walk button to stage 4 should hand focus to stage 4's heading; focus is on ${show(w)}`);

    // a redraw under a focused bench link
    const main = `#st-body-${ids[3]} a.bench-main`;
    const mainHref = await page.$eval(main, (a) => a.getAttribute("href"));
    await page.focus(main);
    await redraw(page, "scv-lab-benches");
    w = await where(page);
    if (w.tag !== "A" || w.href !== mainHref || !w.cls.includes("bench-main")) fail(`a redraw should leave focus on the same bench link (${mainHref}); focus is on ${show(w)}`);

    // … and under a secondary link, on whichever open stage has one
    let side = null;
    for (const id of ids) {
      await page.focus(`#st-head-${id}`);
      await page.keyboard.press("Enter");
      side = await page.$(`#st-body-${id} .bench-more a, #st-body-${id} .site a`);
      if (side) break;
    }
    if (!side) fail("no stage has a secondary link (a depth page or a securacv.com link) to hold focus on");
    const sideHref = await side.getAttribute("href");
    await side.focus();
    await redraw(page, "scv-lab-progress");
    w = await where(page);
    if (w.tag !== "A" || w.href !== sideHref) fail(`a redraw should leave focus on the same secondary link (${sideHref}); focus is on ${show(w)}`);

    // … takes focus from nothing outside the list, and gives it to nothing
    await page.focus("#cta");
    await redraw(page, "scv-lab-last");
    w = await where(page);
    if (w.id !== "cta") fail(`a redraw took focus from the Start button; focus is on ${show(w)}`);
    await page.evaluate(() => { document.activeElement.blur(); });
    await redraw(page, "scv-lab-last");
    w = await where(page);
    if (w.tag !== "BODY") fail(`a redraw gave focus to ${show(w)} when nothing had it`);

    // ── 3: a mouse click keeps focus on the heading and draws no ring ───────
    const box = await (await page.$("#" + head(1))).boundingBox();
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    w = await where(page);
    if (w.id !== head(1) || w.expanded !== "true") fail(`a click on stage 2's heading should open it and leave focus there; focus is on ${show(w)}`);
    if (w.ring) fail("a mouse click on a stage heading drew the keyboard focus ring");
    await ctx.close();
  }

  // ── 4: stacked ────────────────────────────────────────────────────────────
  {
    const { ctx, page } = await open("room.html", 390);
    await page.waitForSelector('.st-head[aria-expanded="true"]', { timeout: 15000 });
    const id = await page.$eval('.st-head[aria-expanded="true"]', (x) => x.id);
    await page.focus("#" + id);
    await page.keyboard.press("Enter");
    let w = await where(page);
    if (w.id !== id || w.expanded !== "false") fail(`stacked: Enter on the open stage's heading should close it and leave focus there; focus is on ${show(w)}`);
    await page.keyboard.press("Enter");
    w = await where(page);
    if (w.id !== id || w.expanded !== "true") fail(`stacked: Enter again should open it, focus still there; focus is on ${show(w)}`);
    await ctx.close();
  }

  // ── 5: "Clear my progress" ────────────────────────────────────────────────
  {
    const { ctx, page } = await open("room.html", 1440, {
      "scv-lab-progress": JSON.stringify([firstStage.id]),
      "scv-lab-benches": JSON.stringify([firstBench.slug]),
    });
    await page.waitForSelector(".st-head", { timeout: 15000 });
    if (await page.$eval("#reset", (b) => b.hidden)) fail("with a bench opened, the Clear my progress button should show");
    const standing = (t) => /saved in this browser only/.test(t);
    if (!standing(await page.$eval("#progress", (p) => p.textContent))) fail("the progress line lost its standing sentence");
    await page.focus("#reset");
    await page.keyboard.press("Enter");
    const w = await where(page);
    if (!(await page.$eval("#reset", (b) => b.hidden))) fail("after clearing, the Clear my progress button should hide");
    if (w.id !== "progress") fail(`after clearing, focus should be on the line that says so; focus is on ${show(w)}`);
    const said = await page.$eval("#progress", (p) => p.textContent);
    if (!/progress is cleared/i.test(said)) fail(`after clearing, the line should say the progress is cleared; it says "${said}"`);
    if (await page.$(".stage.is-done")) fail("after clearing, a stage still shows as opened");
    // the next redraw puts the standing sentence back
    await redraw(page, "scv-lab-progress");
    const back = await page.$eval("#progress", (p) => p.textContent);
    if (!standing(back) || /cleared/i.test(back)) fail(`the next redraw should put the standing sentence back; the line says "${back}"`);
    await ctx.close();
  }

  // ── 6: framed by the shell ────────────────────────────────────────────────
  {
    const { ctx, page } = await open("lab.html", 1440);
    const frameEl = await page.waitForSelector("iframe", { timeout: 15000 });
    const frame = await frameEl.contentFrame();
    if (!frame || !/\/room\.html(?:$|[?#])/.test(frame.url())) fail(`the shell should open on the Overview; its frame holds ${frame ? frame.url() : "nothing"}`);
    await frame.waitForSelector(".st-head", { timeout: 15000 });
    const id = await frame.$eval(".st-head", (x) => x.id);
    await frame.focus("#" + id);
    await page.keyboard.press("Enter");
    const inFrame = await where(frame);
    if (inFrame.id !== id) fail(`framed: Enter on a stage heading should leave focus there; focus is on ${show(inFrame)}`);
    // focus moves to a control of the shell, then the Overview redraws
    const held = await page.evaluate(() => {
      const x = document.querySelector("a[href], button");
      x.focus();
      return document.activeElement === x ? x.tagName + ":" + x.textContent.trim().slice(0, 40) : "";
    });
    if (!held) fail("framed: could not put focus on a control of the shell");
    await redraw(frame, "scv-lab-benches");
    const after = await page.evaluate(() => {
      const a = document.activeElement;
      return a.tagName + ":" + a.textContent.trim().slice(0, 40);
    });
    if (after !== held) fail(`framed: a redraw of the Overview took focus from the shell (${held}); focus is on ${after}`);
    await ctx.close();
  }

  if (errors.length) fail("page errors:\n  " + errors.join("\n  "));
  console.log("OVERVIEW_PROBE_OK focus survives every redraw of the stage list (wide, stacked, cleared, framed), a click draws no ring, zero page errors");
} finally {
  await browser.close();
  server.close();
}
