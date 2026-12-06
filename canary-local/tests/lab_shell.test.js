// Gates for the Lab shell (assets/lab-shell.js + lab-shell.css) — the app's
// own frame: sidebar, phone tab bar, and the pane that holds a bench.
//
// The shell used to answer a bench selection with a CARD about the bench and
// an "Open bench" button that navigated away. In the native app that read as a
// table of contents rather than a workshop, and it left most of a Mac window
// empty. Now the bench itself is framed in the pane and the shell keeps a slim
// toolbar above it. Four things that redesign depends on can rot silently —
// each fails a real surface, none fails loudly on its own — so each gets a
// test here:
//
//   1. every page the shell frames must be FRAMEABLE. A bench that grows a
//      frame-buster or a frame-ancestors CSP renders as a blank pane inside
//      the app, and nothing in the build would say so;
//   2. the inner page's own "still on SecuraCV" bar must be hidden with an
//      important inline style, not `hidden` alone. Every page styles
//      `.scv-bar { display: flex }`, and a class selector outranks the
//      [hidden] UA rule — the attribute alone reports hidden === true while
//      the bar stays on screen, stealing a strip off every bench;
//   3. a depth label's HEAD (the part before the em dash) has to fit a tab.
//      The tail is authored as a sentence, so the strip shows the head only —
//      a new depth with a long head clips instead of switching;
//   4. the phone tab bar's height lives in ONE token, because a full-bleed
//      bench has no padding of its own and must reserve exactly it. Hand-
//      guessing that reserve is what put the tab bar on top of the framed
//      page's last strip.
//
// Runs under "page logic tests" (.github/workflows/canary-local.yml). Reads
// source text only — no browser, no toolchain beyond the test runner.

const { test } = require("node:test");
const assert = require("node:assert");
const { readFileSync, existsSync, readdirSync } = require("node:fs");
const { join } = require("node:path");

const CANARY = join(__dirname, "..");
const read = (p) => readFileSync(p, "utf8");

const manifest = JSON.parse(read(join(CANARY, "build-line.json")));
const shellJs = read(join(CANARY, "assets/lab-shell.js"));
const shellCss = read(join(CANARY, "assets/lab-shell.css"));
// Rules only. These files explain themselves at length, and the comments name
// the very selectors some of these tests forbid — matching against them would
// fail on the sentence that says why the thing is banned.
const shellRules = shellCss.replace(/\/\*[\s\S]*?\*\//g, "");
const navJs = read(join(CANARY, "assets/lab-nav.js"));

// Every page the shell can frame: a bench's own page and each of its depths.
// (The onramp and the Overview's page, room.html, are framed too, so they
// come along.)
const framedPages = new Set([manifest.onramp.lab, "room.html"]);
for (const stage of manifest.stages) {
  const benches = stage.tracks ? stage.tracks.flatMap((t) => t.benches) : stage.benches || [];
  for (const b of benches) {
    framedPages.add(b.lab);
    for (const d of b.depths || []) framedPages.add(d.lab);
  }
}

test("the shell frames the bench itself rather than describing it", () => {
  assert.match(shellJs, /class: "bench-frame"/,
    "benchView must build the <iframe class=\"bench-frame\"> that IS the bench");
  assert.match(shellRules, /\.bench-frame\{/,
    "lab-shell.css must size .bench-frame, or the bench renders at the iframe default 150px");
  // The full-bleed toggle is a class, not `.content:has(.bench-wrap)`: the app
  // supports macOS 10.15 (tauri.conf.json minimumSystemVersion), whose WebView
  // predates :has(), where the selector no-ops and leaves the bench in a
  // reading column. A "simplification" back to :has() would look right on the
  // machine that made it and be wrong on the oldest Mac we ship to.
  assert.match(shellJs, /classList\.toggle\("content-full"/,
    "the full-bleed bench must be toggled by class");
  assert.doesNotMatch(shellRules, /:has\(/,
    "lab-shell.css must not rely on :has() — macOS 10.15's WebView silently ignores it");
});

test("the setup guide is framed under the bar, not linked out of the shell", () => {
  // "Open the setup guide" used to be a plain link that left lab.html — in
  // the app, the sidebar, the strip and the shortcuts all vanished a click
  // into the path a new person is most likely to take.
  const start = shellJs.slice(shellJs.indexOf("function startView("), shellJs.indexOf("function allView("));
  assert.match(start, /benchFrame\(o\.lab, o\.noun\)/, "startView must frame the onramp page");
  assert.doesNotMatch(start, /href: o\.lab(?![\s\S]{0,80}target: "_blank")/, "no plain link to start.html that navigates the shell away");
  assert.match(shellJs, /classList\.toggle\("content-full", view === "bench" \|\| view === "start" \|\| view === "overview"\)/,
    "the framed guide (and the framed Overview) must fill the pane like a bench");
  // The bar names what a bench is and the way onward.
  assert.match(shellJs, /class: "bb-desc", title: desc/, "the bench bar must carry the manifest's one-line description");
  assert.match(shellJs, /"Next: " \+ e\.bench\.noun/, "the next stepper must name the next bench");
  assert.match(shellJs, /class: "trackbar"/, "a stage with tracks must render its tracks as a picker");
});

test("the Overview is one page, framed like a bench, and the shell keeps no second copy of it", () => {
  // The Overview used to be three things stacked: the illustrated room in a
  // fixed-height box, a row of chips, and a grid of stage cards, each naming
  // the six stages again in its own words. It is one page now (room.html),
  // and the shell frames it exactly as it frames a bench, so the links inside
  // it reach the shell through the same hand-off and it reads the same on its
  // own address as in the app.
  const ov = shellJs.slice(shellJs.indexOf("function overviewView("), shellJs.indexOf("function startView("));
  assert.match(ov, /benchFrame\("room\.html",/, "overviewView must frame room.html with benchFrame()");
  assert.doesNotMatch(ov, /M\.stages/,
    "overviewView lists the stages itself again; the Overview's page draws them, from the same manifest");
  // The old room told the shell where to go with a message of its own
  // ("canary-room"), a second door beside the hand-off every bench uses.
  assert.doesNotMatch(shellJs, /canary-room/, "the shell still listens for the old room's own message");
  // And the rules that staged the old one are gone with it, not orphaned.
  for (const gone of [".ov-glow", ".scard", ".stage-cards", ".room-wrap"]) {
    assert.ok(!shellRules.includes(gone + "{") && !shellRules.includes(gone + ":") && !shellRules.includes(gone + " "),
      `lab-shell.css still styles ${gone}, which nothing renders`);
  }
});

test("the shell says stage and bench the same way everywhere, and never the retired names", () => {
  // The words, once: the Lab is six STAGES; a stage has BENCHES. The sidebar
  // header, the Overview and the bench bar's crumb used to say "the build
  // line", "the workshop" (also a bench's name: The Workshop, stage 2) and
  // "the guided thread" for the same two ideas.
  const strings = [...shellJs.matchAll(/"((?:[^"\\\n]|\\.)*)"/g)].map((m) => m[1]);
  for (const retired of [/build line/i, /workshop map/i, /guided thread/i, /the workshop\b/i, /family map/i]) {
    const hit = strings.find((t) => retired.test(t));
    assert.ok(!hit, `lab-shell.js still shows "${hit}" (matches ${retired}); say stage, bench, Overview or setup guide`);
  }
  assert.match(shellJs, /class: "side-sec" \}, "The six stages"\)/, "the sidebar's list is headed by what it lists");
  assert.match(shellJs, /"Stage " \+ stage\.n \+ " of " \+ M\.stages\.length/,
    "a bench's crumb must say which stage of how many it belongs to");
  // "● offline" read as a fault on the phone top bar; it meant the opposite.
  assert.doesNotMatch(shellJs, /"● offline"/, "the phone top bar says what is true in plain words");
});

test("every page the shell frames can actually be framed", () => {
  const busters = [/\btop\.location\s*=/, /window\.top\s*!==\s*window\.self/, /self\s*!==\s*top\b/];
  for (const page of [...framedPages].sort()) {
    const p = join(CANARY, page);
    assert.ok(existsSync(p), `${page} is in the manifest but not on disk`);
    const src = read(p);
    for (const re of busters) {
      assert.doesNotMatch(src, re,
        `${page} looks like it busts out of frames — the shell would show a blank pane`);
    }
    // A meta CSP cannot set frame-ancestors at all (it is ignored there), so
    // one appearing in a directive list is a promise the browser won't keep.
    const meta = src.match(/http-equiv="Content-Security-Policy"[^>]*content="([^"]*)"/);
    if (meta) {
      assert.doesNotMatch(meta[1], /frame-ancestors/,
        `${page}'s <meta> CSP names frame-ancestors, which meta CSP ignores — ` +
        `if framing must be restricted it has to be a real header`);
    }
  }
});

test("an embedded page's own bar is hidden by more than the hidden attribute", () => {
  const embedded = navJs.slice(navJs.indexOf("window !== window.top"));
  assert.match(embedded, /setProperty\("display",\s*"none",\s*"important"\)/,
    "lab-nav.js must force the inner .scv-bar down with an important inline style: " +
    "canary-local.css sets .scv-bar{display:flex}, which outranks [hidden], so the " +
    "attribute alone leaves the bar visible while reporting hidden === true");
});

test("every depth head fits the tab strip it is shown in", () => {
  // The strip shows the head only; the full label rides the title attribute.
  const MAX = 28;
  const heads = [];
  for (const stage of manifest.stages) {
    const benches = stage.tracks ? stage.tracks.flatMap((t) => t.benches) : stage.benches || [];
    for (const b of benches) {
      if (!b.depths || !b.depths.length) continue;
      // depthsFor() synthesizes a parent option labeled with the bench's noun
      // when no depth points back at the bench's own page, so the noun lands in
      // the same strip and is held to the same bar.
      if (!b.depths.some((d) => d.lab === b.lab)) heads.push([b.slug, b.noun]);
      for (const d of b.depths) heads.push([b.slug, d.label.split(" — ")[0]]);
    }
  }
  assert.ok(heads.length > 0, "no depths found — the manifest shape changed under this test");
  for (const [slug, head] of heads) {
    assert.ok(head.length <= MAX,
      `${slug}: depth tab "${head}" is ${head.length} chars (max ${MAX}). ` +
      `Put the long form after " — " — the strip shows the head, the tooltip shows all of it.`);
  }
});

test("a framed bench hands its local links up instead of taking them", () => {
  // Both halves, or the frame swallows clicks / the shell mis-captions itself.
  assert.match(navJs, /window\.parent\.postMessage\(\{ source: "scv-lab", type: "navigate"/,
    "lab-nav.js must hand same-origin destinations up to the shell when embedded");
  assert.match(navJs, /if \(url\.pathname === location\.pathname\) return;/,
    "an anchor inside the framed page must stay in the frame, not bounce the shell");
  assert.match(shellJs, /addEventListener\("message"/,
    "lab-shell.js must listen for the hand-off");
  // A message listener without an origin check is a same-page XSS vector: any
  // framed or opener window could drive the shell's navigation.
  const listener = shellJs.slice(shellJs.indexOf('addEventListener("message"'));
  assert.match(listener.slice(0, 400), /e\.origin !== location\.origin/,
    "the shell's message listener must reject other origins before reading the payload");
  assert.match(listener.slice(0, 700), /e\.source !== frame\.contentWindow/,
    "the shell must only take navigation from the bench it is actually showing");
  const navListener = navJs.slice(navJs.indexOf('window.addEventListener("message"'));
  assert.match(navListener.slice(0, 400), /e\.origin !== location\.origin \|\| e\.source !== window\.parent/,
    "the frame must only accept the shell's answer from its own parent, same origin");
});

test("every local link inside a framed bench is a place the shell can go", () => {
  // The bug this pins: a link inside the frame that the shell has no route for
  // falls back to navigating the frame alone, which is exactly the desync the
  // hand-off exists to end — the sidebar, crumbs and prev/next keep describing
  // the bench you left. Today every local link resolves, so the fallback is
  // unreachable; a new link to a page outside the manifest is a decision to
  // make (add it to the manifest, or allowlist it here with the reason), not
  // something to discover from a stale toolbar.
  const ALLOWED = new Map([
    // file -> why it is fine for the frame to navigate to it on its own
  ]);
  const routable = new Set(["lab.html", manifest.onramp.lab]);
  for (const stage of manifest.stages) {
    const benches = stage.tracks ? stage.tracks.flatMap((t) => t.benches) : stage.benches || [];
    for (const b of benches) {
      routable.add(b.lab);
      for (const d of b.depths || []) routable.add(d.lab);
    }
  }

  const offenders = [];
  for (const page of [...framedPages].sort()) {
    const src = read(join(CANARY, page));
    for (const m of src.matchAll(/<a\b[^>]*\shref="([^"]+)"/g)) {
      const href = m[1];
      if (/^(#|https?:|mailto:|tel:|data:|\/\/)/.test(href)) continue; // anchors and off-origin
      const file = href.split(/[#?]/)[0];
      if (!file || !file.endsWith(".html")) continue;
      if (routable.has(file) || ALLOWED.has(file)) continue;
      offenders.push(`${page} → ${href}`);
    }
  }
  assert.deepStrictEqual(offenders, [],
    "these links inside framed benches have no shell route, so following one would " +
    "leave the sidebar and toolbar describing the bench you left");
});

test("every shell view VALID_IDS admits renders as itself, not as the Overview", () => {
  // The bug this pins: navigate() maps a route id to a view through a ternary
  // chain that ends in "overview", and "family" had no link in it. VALID_IDS
  // admitted it, renderContent() had a branch for it, the topbar had a title
  // for it, and the sidebar's "SecuraCV everywhere" and site-map.html's
  // lab.html#family both rendered the Overview — nothing in between said so.
  const nav = shellJs.slice(shellJs.indexOf("function navigate("));
  const chain = nav.slice(0, nav.indexOf("BY_SLUG.has(id)"));
  assert.ok(chain.length > 0 && chain.length < nav.length,
    "navigate() lost its `BY_SLUG.has(id)` bench test — this gate reads the chain before it");
  const mapped = new Map([...chain.matchAll(/id === "([a-z-]+)" \? "([a-z-]+)"/g)].map((m) => [m[1], m[2]]));
  const line = shellJs.match(/\n\s+VALID_IDS = \[(.*)\];/); // the assignment in boot(), not the `let`
  assert.ok(line, "lab-shell.js lost its VALID_IDS literal");
  const ids = [...line[1].matchAll(/"([a-z-]+)"/g)].map((m) => m[1]);
  assert.ok(ids.includes("family") && ids.includes("overview"), `VALID_IDS literals changed shape: ${ids}`);
  const content = shellJs.slice(shellJs.indexOf("function renderContent("));
  const contentBody = content.slice(0, content.indexOf("\n}\n"));
  const topbar = shellJs.slice(shellJs.indexOf("function renderTopbar("));
  const topbarBody = topbar.slice(0, topbar.indexOf("\n}\n"));
  for (const id of ids) {
    // "overview" is the chain's fallback, so it needs no link of its own.
    const view = id === "overview" ? "overview" : mapped.get(id);
    assert.ok(view, `navigate() maps "${id}" to no view, so it renders the Overview — ` +
      `add \`id === "${id}" ? "${id}" :\` to its chain`);
    assert.ok(contentBody.includes(`view === "${view}"`),
      `renderContent() has no branch for the "${view}" view`);
    if (view !== "overview") {
      assert.ok(topbarBody.includes(`view === "${view}"`),
        `renderTopbar() has no title for the "${view}" view, so the phone bar says "The Lab"`);
    }
  }
});

test("every lab.html#… link in a Lab page names a place the shell can show", () => {
  // routeId() turns an unknown hash into the Overview, silently: witness-
  // wall.html's "back to the Lab" pointed at lab.html#home, a STAGE id rather
  // than a route, and landed on the Overview instead of its bench. A literal
  // deep link has to be a shell view, a bench (or the onramp), a redirect
  // source, or a site link the shell forwards (build_line.test.js holds those).
  const routes = new Set(["overview", "start", "all", "family", "settings", manifest.onramp.slug]);
  for (const stage of manifest.stages) {
    const benches = stage.tracks ? stage.tracks.flatMap((t) => t.benches) : stage.benches || [];
    for (const b of benches) routes.add(b.slug);
    for (const x of stage.site || []) if (x.slug) routes.add(x.slug);
  }
  for (const from of Object.keys(manifest.redirects || {})) routes.add(from);
  const SKIP = new Set(["tests", "node_modules", "third_party", ".build", "dist"]);
  const pages = [];
  const walk = (dir) => {
    for (const e of readdirSync(dir, { withFileTypes: true })) {
      if (SKIP.has(e.name)) continue;
      const p = join(dir, e.name);
      if (e.isDirectory()) walk(p);
      else if (/\.(html|js)$/.test(e.name)) pages.push(p);
    }
  };
  walk(CANARY);
  const offenders = [];
  for (const p of pages) {
    // Quoted, so an href or a string literal, not a comment that says "lab.html#slug".
    for (const m of read(p).matchAll(/["']lab\.html#([A-Za-z0-9_-]+)/g)) {
      if (!routes.has(m[1])) offenders.push(`${p.slice(CANARY.length + 1)} → lab.html#${m[1]}`);
    }
  }
  assert.deepStrictEqual(offenders, [],
    "these deep links name no shell route, so each one opens the Overview instead");
});

test("the phone tab bar's height is one token, used by both sides", () => {
  assert.match(shellRules, /--tabbar-h:/,
    "the tab bar's box must be declared once as --tabbar-h");
  assert.match(shellRules, /\.tabbar\{[^}]*height:var\(--tabbar-h\)/,
    "the tab bar must take its height FROM the token, or the token is a description that drifts");
  assert.match(shellRules, /\.content\.content-full\{padding-bottom:var\(--tabbar-h\);?\}/,
    "a full-bleed bench must reserve exactly --tabbar-h — it has no padding of its own, " +
    "and a guessed reserve puts the tab bar on top of the framed page");
});
