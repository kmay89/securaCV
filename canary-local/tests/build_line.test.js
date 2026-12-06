// canary-local/tests/build_line.test.js — the build line's completeness gate.
//
// build-line.README.md makes a structural promise: "If it's not in here, it
// doesn't appear on the line. That's the point: nothing gets orphaned." And
// the cross-surface standard (docs/design/help_ecosystem_layout.md, rule 1)
// says a surface's map lives in one machine-readable place and CI FAILS when
// the map and the surface disagree. The website repo has that gate
// (tests/site-map.test.mjs); until this file, the Lab did not — which is how
// three finished, tested benches (catalog.html, find.html, smoke.html) sat
// off the line, invisible to the shell, the room, the site map, and the
// desktop app, while remaining perfectly functional. This test makes that
// class of drift impossible: every committed page must be on the manifest,
// every manifest reference must resolve, and the manifest's own invariants
// (unique slugs, resolvable redirects, one map of the stages that the
// Overview draws from and never copies) hold by construction.
const { test } = require("node:test");
const assert = require("node:assert");
const { readFileSync, readdirSync } = require("node:fs");
const { join, relative, sep, basename } = require("node:path");

const ROOT = join(__dirname, "..");            // canary-local/
const REPO = join(ROOT, "..");
const read = (p) => readFileSync(p, "utf8");
const M = JSON.parse(read(join(ROOT, "build-line.json")));

// ── helpers over the manifest ────────────────────────────────────────────────

const stageBenches = (s) =>
  s.tracks ? s.tracks.flatMap((t) => t.benches) : s.benches || [];
const allBenches = M.stages.flatMap(stageBenches);
const allSite = M.stages.flatMap((s) => s.site || []);
const allDepths = allBenches.flatMap((b) => b.depths || []);
const docItems = M.htmlDocumentation.groups.flatMap((g) => g.items);

// Every local page the manifest can put on a surface.
const referencedPages = new Set(
  [
    M.onramp.lab,
    ...allBenches.map((b) => b.lab),
    ...allDepths.map((d) => d.lab),
    ...docItems.map((i) => i.href).filter((h) => !/^https?:/.test(h)),
  ].map((p) => p.split("#")[0]),
);

// ── the manifest's own invariants ────────────────────────────────────────────

test("six stages, 1..6, ids unique; every stage has benches or tracks", () => {
  assert.strictEqual(M.stages.length, 6);
  assert.deepStrictEqual(M.stages.map((s) => s.n), [1, 2, 3, 4, 5, 6]);
  assert.strictEqual(new Set(M.stages.map((s) => s.id)).size, 6);
  for (const s of M.stages) {
    assert.ok(stageBenches(s).length > 0, `stage ${s.id} has no benches`);
    for (const b of stageBenches(s)) {
      for (const k of ["noun", "slug", "lab", "desc"]) {
        assert.ok(b[k], `stage ${s.id} bench ${b.slug || b.noun}: missing ${k}`);
      }
    }
  }
});

test("slugs are unique across benches and site links (the shell's route space)", () => {
  const slugs = [
    M.onramp.slug,
    ...allBenches.map((b) => b.slug),
    ...allSite.map((x) => x.slug).filter(Boolean),
  ];
  const dupes = slugs.filter((s, i) => slugs.indexOf(s) !== i);
  assert.deepStrictEqual(dupes, [], `duplicate slugs: ${dupes}`);
  // Reserved shell views can never be shadowed by a bench. ("start" is the
  // onramp's own slug, so it is in `slugs` by design.)
  for (const reserved of ["overview", "all", "family", "settings"]) {
    assert.ok(!slugs.includes(reserved), `slug "${reserved}" shadows a shell view`);
  }
});

test("every lab page the manifest names exists on disk", () => {
  for (const page of referencedPages) {
    let ok = true;
    try { readFileSync(join(ROOT, page)); } catch { ok = false; }
    assert.ok(ok, `build-line.json names "${page}", which is not on disk`);
  }
});

test("every redirect target resolves to a defined slug ($redirects_note, enforced)", () => {
  const known = new Set([
    M.onramp.slug,
    ...allBenches.map((b) => b.slug),
    ...allSite.map((x) => x.slug).filter(Boolean),
  ]);
  for (const [from, to] of Object.entries(M.redirects)) {
    assert.ok(known.has(to), `redirect "${from}" → "${to}" points at no defined slug`);
    assert.ok(!known.has(from), `redirect source "${from}" is also a live slug`);
  }
});

test("every redirect lands where it says: on its bench, or on the securacv.com page that replaced it", () => {
  // The site map promises old bookmarks "do not rot", and the test above only
  // proves a target is DEFINED. Five targets are site links, not benches, and
  // the shell's route allowlist (routeId) admits benches only — so for a
  // while every one of those five opened the Overview. A site-link target has
  // to be a securacv.com path (that is all lab-shell.js will leave for), and
  // both renderers have to treat it as a page rather than a bench.
  const benchSlugs = new Set([M.onramp.slug, ...allBenches.map((b) => b.slug)]);
  const siteBySlug = new Map(allSite.filter((x) => x.slug).map((x) => [x.slug, x]));
  for (const [from, to] of Object.entries(M.redirects)) {
    if (benchSlugs.has(to)) continue;
    const site = siteBySlug.get(to);
    assert.ok(site, `redirect "${from}" → "${to}" is neither a bench nor a site link`);
    assert.match(site.href, /^\/[^/]/,
      `redirect "${from}" → "${to}": site link href "${site.href}" must be a securacv.com path ` +
        `("/…"), the only kind lab-shell.js forwards to`);
  }
  if ([...Object.values(M.redirects)].some((to) => siteBySlug.has(to))) {
    const shell = read(join(ROOT, "assets/lab-shell.js"));
    assert.match(shell, /for \(const x of stage\.site \|\| \[\]\)[\s\S]{0,160}SITE_BY_SLUG\.set\(x\.slug, x\)/,
      "lab-shell.js flatten() must index the stages' slugged site links (SITE_BY_SLUG)");
    const arrive = shell.slice(shell.indexOf("function arrive()"));
    assert.match(arrive.slice(0, 300), /siteRoute\(raw\)[\s\S]*goToSite\(site, true\)/,
      "lab-shell.js arrive() must forward a hash that names a site link before the bench allowlist");
    assert.match(shell, /addEventListener\("hashchange", arrive\)/,
      "a hash edited in place must go through the same arrive() as the first load");
    const map = read(join(ROOT, "assets/site-map.js"));
    assert.match(map, /siteBySlug\.has\(to\)\?siteHref\(/,
      "site-map.js must link a redirect onto a site link straight to that page, not to lab.html#slug");
  }
});

test("no documentation entry links into tests/, which neither deploy ships", () => {
  // pages.yml deletes canary-local/tests and the Lab app prunes it
  // (desktop-lab/frontend-stage.json), so a relative link under tests/ is a
  // 404 on the hosted Lab and in the app alike. Link the GitHub source.
  for (const i of docItems) {
    assert.ok(!/^(\.\/)?tests\//.test(i.href),
      `htmlDocumentation "${i.noun}" links ${i.href}, which is not deployed — ` +
        `point it at https://github.com/kmay89/securaCV/blob/main/canary-local/${i.href.replace(/^\.\//, "")}`);
  }
});

test("the stages are one map: each says what you do there, and no second map of stations exists", () => {
  // The manifest used to carry a `room` key: a second list of the six
  // stations, with its own bench assignments, for the illustrated Overview.
  // It drifted from `stages` in the one way a person notices: the room and
  // the sidebar gave the same six things different names and different
  // contents. The Overview now draws a station per entry of `stages`.
  assert.ok(!("room" in M),
    "build-line.json grew a `room` map again: the Overview reads `stages`, and a second map is a second set of names");
  for (const s of M.stages) {
    // `verb` is the few-word task under a stage's name (the Overview's
    // headings, the app's chips); it has a narrow column to fit.
    assert.ok(typeof s.verb === "string" && s.verb.length >= 6 && s.verb.length <= 24,
      `stage ${s.id}: verb "${s.verb}" must be a few words (6 to 24 characters)`);
    // `summary` is the sentence or two shown when the stage is picked.
    assert.ok(typeof s.summary === "string" && s.summary.length >= 60 && s.summary.length <= 200,
      `stage ${s.id}: summary must be one or two sentences (60 to 200 characters), got ${(s.summary || "").length}`);
    assert.match(s.summary, /\.[”"]?$/, `stage ${s.id}: summary is a sentence and ends like one`);
    // The Overview shades its drawing from the accent, so it has to be a
    // plain six-digit hex color.
    assert.match(s.accent || "", /^#[0-9a-f]{6}$/i, `stage ${s.id}: accent must be #rrggbb`);
    if (s.tracks) {
      assert.ok(s.optionsNote, `stage ${s.id} has tracks, so it needs an optionsNote that says they are options`);
    }
  }
});

test("a realNote only names what is real where something is flagged real, in a badge's width", () => {
  // `real` puts a badge on a bench. It reads "Real firmware" unless realNote
  // says what is real there instead (a board on a cable, real signatures):
  // the flasher and the vault were both badged "Real firmware" for years,
  // and neither runs firmware in the page.
  const flagged = [...allBenches, ...allDepths].filter((x) => "realNote" in x);
  assert.ok(flagged.length > 0, "no realNote left: the flasher at least is real hardware, not firmware in the page");
  for (const x of flagged) {
    const name = x.noun || x.label;
    assert.strictEqual(x.real, true, `"${name}" carries a realNote but is not flagged real`);
    assert.match(x.realNote, /^Real \S/, `"${name}": a realNote starts "Real …", like the default it replaces`);
    assert.ok(x.realNote.length <= 32, `"${name}": realNote "${x.realNote}" is a badge, 32 characters at most`);
  }
  for (const consumer of ["assets/lab-shell.js", "assets/room.js"]) {
    assert.match(read(join(ROOT, consumer)), /realNote/,
      `${consumer} shows the real badge, so it must read realNote and not say "Real firmware" of everything`);
  }
});

// ── the completeness gate: no committed page may be off the line ────────────

// Pages that are legitimately not navigable surfaces: embedded documents and
// test fixtures. Everything else committed under canary-local must be a
// bench, a depth, the onramp, or an htmlDocumentation entry.
const NOT_A_SURFACE = new Set([
  // The vendored Witness Wall emulator (see witness/PROVENANCE.txt): an
  // embedded asset iframed by the witness-wall.html bench, not a nav surface.
  // scripts/check_witness_emulator_sync.sh keeps it byte-identical to the
  // Flasher's copy.
  "witness/witness.html",
]);
const SKIP_DIRS = new Set(["tests", "node_modules", "third_party", ".build"]);

function htmlPages(dir, out = []) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (SKIP_DIRS.has(entry.name)) continue;
    const p = join(dir, entry.name);
    if (entry.isDirectory()) htmlPages(p, out);
    else if (entry.name.endsWith(".html")) out.push(relative(ROOT, p).split(sep).join("/"));
  }
  return out;
}

test("every committed page is on the build line (bench, depth, onramp, or documentation)", () => {
  for (const page of htmlPages(ROOT)) {
    if (NOT_A_SURFACE.has(page)) continue;
    assert.ok(
      referencedPages.has(page),
      `${page} is committed but appears nowhere in build-line.json — add it as a ` +
        `bench/depth under the right stage if it's part of the build journey, or ` +
        `under htmlDocumentation.groups if it's a support page ` +
        `(see build-line.README.md, "HTML documentation inventory")`,
    );
  }
});

// ── the once-orphaned benches stay registered (eyes.test.js house style) ────

test("the Case Catalog is a Build bench and the guided finder is its depth", () => {
  const build = M.stages.find((s) => s.id === "build");
  const cat = build.benches.find((b) => b.slug === "catalog");
  assert.ok(cat, "catalog.html must be registered as a bench under Build");
  assert.strictEqual(cat.lab, "catalog.html");
  assert.ok(
    (cat.depths || []).some((d) => d.lab === "find.html"),
    "find.html must be a depth of The Case Catalog",
  );
});

test("the smoke-alarm listener is a Sound-track bench, marked real", () => {
  const sense = M.stages.find((s) => s.id === "sense");
  const sound = (sense.tracks || []).find((t) => t.track === "sound");
  assert.ok(sound, "stage 4 must carry a sound track — 'more senses will dock here'");
  const smoke = sound.benches.find((b) => b.lab === "smoke.html");
  assert.ok(smoke, "smoke.html must be registered under the sound track");
  assert.strictEqual(smoke.real, true, "the bench boots real firmware wasm — say so");
  assert.match(
    sense.optionsNote || "",
    /sound/i,
    "stage 4's optionsNote must name every docked sense, including sound",
  );
});

test("the Lab's own site map page is in the manifest it renders", () => {
  assert.ok(
    docItems.some((i) => i.href === "site-map.html"),
    "site-map.html must be listed in htmlDocumentation — a map that omits itself is off the line",
  );
});

// ── the Overview draws from the manifest and keeps no copy of it ────────────

test("the Overview (assets/room.js) reads the manifest and names no bench page itself", () => {
  // The Overview's script is an external file (the page carries a
  // no-inline-script CSP). It used to hold a FILE2SLUG table, a hand copy of
  // which page belongs to which bench, checked against the manifest by this
  // test. A copy that needs a test to stay true is worth less than no copy:
  // the script now builds every link from the manifest it fetches.
  const room = read(join(ROOT, "assets/room.js"));
  assert.match(room, /"build-line\.json"/, "room.js must fetch build-line.json");
  for (const page of [M.onramp.lab, ...allBenches.map((b) => b.lab), ...allDepths.map((d) => d.lab)]) {
    assert.ok(!room.includes(page),
      `room.js names "${page}" itself; a bench's page comes from the manifest (bench.lab), never from a literal`);
  }
  for (const b of allBenches) {
    assert.ok(!new RegExp(`["']${b.slug}["']`).test(room) || M.stages.some((s) => s.id === b.slug),
      `room.js names the bench slug "${b.slug}" itself; benches come from the manifest`);
  }
  // What it does own is the drawing: one per stage, keyed by the stage's id,
  // so a stage added to the manifest without a drawing fails here and not as
  // a blank tile on the page.
  const art = room.slice(room.indexOf("var ART = {"));
  assert.ok(art.length > 20, "room.js lost its ART table (the drawing for each stage)");
  for (const s of M.stages) {
    assert.match(art, new RegExp(`\\n\\s+${s.id}: function \\(`),
      `room.js has no drawing for stage "${s.id}" (ART.${s.id})`);
  }
});

test("every material the Overview draws with has its three tones in the stylesheet", () => {
  // box() and cyl() take a material by name and look its face classes up in
  // FACES. A name missing from the table draws a face with no fill class
  // (solid black on the page), and a class missing from room.css draws one
  // with no tone. Neither throws in a browser, so both fail here. The names
  // are written out in the table for tools/lint_css_selectors.mjs, which
  // cannot see a class a script builds as material + "-t".
  const room = read(join(ROOT, "assets/room.js"));
  const css = read(join(ROOT, "assets/room.css"));
  const table = room.slice(room.indexOf("var FACES = {"), room.indexOf("function face("));
  const mats = [...table.matchAll(/^\s+(\w+):\s*\{ t: "([\w-]+)",\s*l: "([\w-]+)",\s*r: "([\w-]+)" \}/gm)];
  assert.ok(mats.length >= 6, "room.js lost its FACES table");
  const known = new Set(mats.map((m) => m[1]));
  for (const [, mat, ...faces] of mats) {
    for (const cls of faces) {
      assert.match(css, new RegExp(`\\.${cls}\\b`), `room.css has no rule for .${cls} (material "${mat}")`);
    }
  }
  assert.doesNotMatch(room, /mat \+ "-/, "room.js builds a face class from the material's name again");
  const calls = [...room.matchAll(/\.(?:box|cyl)\(([^;]*?)\);/g)];
  assert.ok(calls.length > 10, "found no box()/cyl() calls to check");
  for (const [whole, args] of calls) {
    const m = /^"(\w+)"$/.exec(args.split(",").pop().trim());
    assert.ok(m && known.has(m[1]), `${whole.slice(0, 80)} names a material FACES does not have`);
  }
});

test("the Overview keeps one progress record: the shell's, and no key of its own", () => {
  const room = read(join(ROOT, "assets/room.js"));
  const shell = read(join(ROOT, "assets/lab-shell.js"));
  const pkey = (shell.match(/const PKEY = "([^"]+)"/) || [])[1];
  assert.ok(pkey, "lab-shell.js lost its PKEY (the stages-opened record)");
  assert.ok(room.includes(`"${pkey}"`),
    `room.js must read the shell's progress record ("${pkey}"), not keep its own`);
  // The old room counted "stations visited" under its own key, so the room
  // said 2 of 6 while the sidebar ticked 4.
  assert.ok(!/scv-lab-3d/.test(room), "room.js reads the retired scv-lab-3d key again");
  // And it tells the shell nothing by message: its links are plain links,
  // handed up by lab-nav.js like every framed page's.
  assert.ok(!/postMessage/.test(room), "room.js posts messages again; a framed page's links go through lab-nav.js");
  assert.ok(!/canary-room/.test(shell), "lab-shell.js still listens for the old room's own message");
});

test("lab.html's no-JavaScript list names every bench, under its stage, in the manifest's order", () => {
  // The shell draws its menu with a script. Without one, this list is the
  // Lab. It was a hand copy and it had drifted: three benches (the Case
  // Catalog, the smoke-alarm listener, the Witness Wall) were on the line and
  // not in it, and the lines carried no stage names.
  const lab = read(join(ROOT, "lab.html"));
  const ns = (lab.match(/<noscript>([\s\S]*?)<\/noscript>/) || [])[1] || "";
  const rows = [...ns.matchAll(/<li>([\s\S]*?)<\/li>/g)].map((m) => m[1]);
  assert.strictEqual(rows.length, M.stages.length, "one line per stage, in order");
  M.stages.forEach((s, i) => {
    assert.ok(rows[i].includes(`<b>${s.name}.</b>`), `line ${i + 1} must be headed by its stage name, "${s.name}"`);
    const links = [...rows[i].matchAll(/<a href="([^"]+)">([^<]+)<\/a>/g)].map((m) => [m[1], m[2]]);
    assert.deepStrictEqual(links, stageBenches(s).map((b) => [b.lab, b.noun]),
      `stage ${s.id}: the no-JavaScript line must link exactly this stage's benches, by their manifest names`);
  });
  assert.ok(ns.includes(`<a href="${M.onramp.lab}">${M.onramp.noun}</a>`), "the list must also point at the setup guide");
});

// ── CI wiring: this gate cannot be silently dropped ─────────────────────────

test("CI runs this gate", () => {
  const workflow = read(join(REPO, ".github/workflows/canary-local.yml"));
  assert.ok(
    workflow.includes("canary-local/tests/build_line.test.js"),
    "build_line.test.js is not wired into canary-local.yml",
  );
});
