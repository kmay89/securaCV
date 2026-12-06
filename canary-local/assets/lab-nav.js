/* lab-nav — the one bar every Lab page shares, rendered from build-line.json.
   No build step; pure ES module; one line per page to include it.

   Why it exists: every bench page used to hand-write its own "still on
   SecuraCV" bar and its own back-links, and they drifted — some pages had no
   way back to the Lab at all, and inside the native app (Tauri serves the
   staged bundle as the whole origin, with no browser chrome) an external link
   navigated the webview off the bundle and stranded the user with no Back
   button. This module upgrades the static bar in place from the SAME manifest
   the Lab shell, the Overview and the site map render from, so the nav
   cannot rot or disagree across pages, and it routes external links through
   the OS browser when running inside the app.

   Modes, decided at boot:
   - shell/minimal (lab.html itself, or an embedded frame): keep the bar as
     authored; only apply the app adaptations.
   - bench (page found in the manifest): rebuild the bar — back to the Lab in
     context, stage › bench breadcrumb, the bench before and the bench after.
   - support (any other page carrying the bar, e.g. site-map.html): rebuild
     with back-to-Lab + brand, no crumbs.

   tests/lab_nav.test.js is the parity gate: every page the manifest reaches
   must include this module and the canonical static bar (the no-JS fallback). */

const MANIFEST_URL = "build-line.json";
const SITE_ORIGIN = "https://securacv.com";
const PKEY = "scv-lab-progress"; // shared with lab-shell.js — same key, same shape
const BKEY = "scv-lab-benches";  // every bench opened, by slug   } shared with lab-app.js
const LKEY = "scv-lab-last";     // the bench opened last         } rememberBench()

const IN_APP = !!window.__TAURI__;

/* ---- tiny hyperscript (same idiom as lab-shell.js) ---- */
function h(tag, attrs, ...kids) {
  const n = document.createElement(tag);
  if (attrs) for (const [k, v] of Object.entries(attrs)) {
    if (v == null || v === false) continue;
    if (k === "class") n.className = v;
    // CSSOM, never a style= attribute: every page carries a CSP whose style-src
    // has no 'unsafe-inline', and setAttribute("style") is what it blocks.
    else if (k === "style") n.style.cssText = v;
    else n.setAttribute(k, v === true ? "" : v);
  }
  for (const c of kids.flat()) {
    if (c == null || c === false) continue;
    n.append(c.nodeType ? c : document.createTextNode(String(c)));
  }
  return n;
}

/* ---- app adaptations (run on every page, every mode) ----
   1. Truthful tagline: "runs in your browser" is wrong inside the app.
   2. External links open in the OS browser via the opener plugin; the
      webview never leaves the bundled Lab. Capture phase so a page can't
      accidentally re-route an external link into the webview first. */
function appAdapt() {
  if (!IN_APP) return;
  document.documentElement.classList.add("scv-app");
  const where = document.querySelector(".scv-bar .scv-where");
  if (where) where.textContent = "canary.local — runs on this device, nothing uploaded";

  const opener = window.__TAURI__.opener;
  if (!opener || !opener.openUrl) return; // capability missing: leave links alone
  document.addEventListener("click", (e) => {
    const a = e.target && e.target.closest && e.target.closest("a[href]");
    if (!a) return;
    let url;
    try { url = new URL(a.getAttribute("href"), location.href); } catch { return; }
    if ((url.protocol === "http:" || url.protocol === "https:") && url.origin !== location.origin) {
      e.preventDefault();
      e.stopPropagation();
      opener.openUrl(url.href);
    }
  }, true);
}

/* ---- embedded: local links belong to the shell, not to this frame ----
   A bench is a whole page with its own links — to other benches (fleet.html
   points at flash.html and house.html), and the "‹ The Lab" back-link every
   one of them carries. Followed inside the frame they navigate only the frame:
   the shell's sidebar, crumbs, depth control, prev/next and the address hash
   all stay on the bench you left, so the app claims to be somewhere it isn't.
   The back-link is worse — lab.html inside the frame loads a SECOND complete
   Lab shell inside the first.

   So the frame doesn't take a same-origin destination, it hands it up and lets
   the shell move. If nothing up there answers within HANDOFF_MS — a plain
   <iframe> on some other page, a shell too old to know the protocol — the
   click goes through here after all. A hand-off that can swallow a link would
   be a worse bug than the duplicate chrome this module exists to remove. */
const HANDOFF_MS = 400;

function handOffLocalLinks() {
  let pending = null;

  // The shell's answer when it has no place for the destination. Note what
  // does NOT cross back: the URL. The frame navigates using the href it read
  // from its own DOM, so nothing from outside this document steers it.
  window.addEventListener("message", (e) => {
    if (e.origin !== location.origin || e.source !== window.parent) return;
    const d = e.data;
    if (!d || d.source !== "scv-lab-shell" || d.type !== "proceed" || !pending) return;
    const go = pending;
    pending = null;
    location.href = go;
  });

  document.addEventListener("click", (e) => {
    if (e.defaultPrevented || e.button !== 0) return;
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return; // "open in a new tab" means it
    const a = e.target && e.target.closest && e.target.closest("a[href]");
    if (!a || a.hasAttribute("download")) return;
    const target = a.getAttribute("target");
    if (target && target !== "_self") return;
    let url;
    try { url = new URL(a.getAttribute("href"), location.href); } catch { return; }
    if (url.origin !== location.origin) return;      // appAdapt's handler owns those
    if (url.pathname === location.pathname) return;  // an anchor inside this very page

    e.preventDefault();
    pending = url.href;
    window.parent.postMessage({ source: "scv-lab", type: "navigate", href: url.href }, location.origin);
    setTimeout(() => {
      if (pending !== url.href) return;              // the shell took it; this frame is gone
      pending = null;
      location.href = url.href;
    }, HANDOFF_MS);
  }, true);
}

/* ---- embedded: the shell's shortcuts work from inside a bench too ----
   Keyboard focus lands in the frame the moment a bench is clicked, and a
   keydown inside a frame never reaches the parent document — so ⌘K and the
   rest worked only until the first click, which is to say almost never. The
   frame forwards the chords the shell owns (lab-app.js handleShortcut() is
   the one list) and takes the browser default off them. What crosses is the
   key, the shift state and whether the person was typing — never a target,
   never anything read from this document. The shell acts, or ignores it.

   Armed only by the shell: the website's shell installs no receiver (the
   shortcuts are the app's), and a frame that took ⌘R or ⌘K off the browser
   there would be canceling real browser shortcuts for nothing. So nothing
   is forwarded, and no default is touched, until the shell that framed this
   page says it listens (a "shortcuts" message from the parent, same origin,
   sent after the frame loads). */
const SHELL_CHORDS = /^[kr,[\]1-6]$/;   // plus ⇧H; the shell's handleShortcut() has the same set
function forwardShortcuts() {
  let armed = false;
  window.addEventListener("message", (e) => {
    if (e.origin !== location.origin || e.source !== window.parent) return;
    const d = e.data;
    if (d && d.source === "scv-lab-shell" && d.type === "shortcuts") armed = true;
  });
  document.addEventListener("keydown", (e) => {
    if (!armed) return;
    const mod = e.metaKey || e.ctrlKey;
    if (!mod || e.altKey) return;
    const key = e.key.toLowerCase();
    if (key === "h" ? !e.shiftKey : !SHELL_CHORDS.test(key)) return;
    const t = e.target;
    const typing = !!t && (/^(input|textarea|select)$/i.test(t.tagName || "") || t.isContentEditable === true);
    // A digit or a bracket while typing is the person's own text; the shell
    // applies the same rule, so the default is left alone here too.
    if (typing && /^[[\]1-6]$/.test(key)) return;
    e.preventDefault();
    window.parent.postMessage({ source: "scv-lab", type: "key", key, shiftKey: e.shiftKey, typing }, location.origin);
  }, true);
}

/* ---- progress (shared with the shell's sidebar checkmarks) ----
   One record, whichever way a bench was reached. Inside the shell, the shell
   writes it (lab-shell.js navigate()). A bench opened on its own address has
   no shell, so it writes the same three keys in the same shapes here; without
   that, the Overview's "Opened" marks and its "Continue" button knew only
   about benches opened through the sidebar. */
function markVisited(entry) {
  try {
    const stages = new Set(JSON.parse(localStorage.getItem(PKEY) || "[]"));
    stages.add(entry.stage.id);
    localStorage.setItem(PKEY, JSON.stringify([...stages]));
    const benches = new Set(JSON.parse(localStorage.getItem(BKEY) || "[]"));
    benches.add(entry.bench.slug);
    localStorage.setItem(BKEY, JSON.stringify([...benches]));
    localStorage.setItem(LKEY, JSON.stringify({
      slug: entry.bench.slug, noun: entry.bench.noun, stage: entry.stage.name, n: entry.stage.n, at: Date.now(),
    }));
  } catch { /* private mode: progress just isn't remembered */ }
}

/* ---- model: flatten the manifest into the walkable line ---- */
function flatten(M) {
  const route = [];
  for (const stage of M.stages) {
    const benches = stage.tracks
      ? stage.tracks.flatMap((t) => t.benches.map((b) => ({ stage, track: t, bench: b })))
      : (stage.benches || []).map((b) => ({ stage, bench: b }));
    route.push(...benches);
  }
  return route;
}

// Which manifest entry is THIS page? Bench pages match on bench.lab; folded
// depth pages (e.g. senselab.html under sense) match a depth and inherit the
// parent bench's place on the line.
function locate(M, route, file) {
  if (M.onramp && M.onramp.lab === file) return { onramp: true };
  for (const e of route) {
    if (e.bench.lab === file) return { entry: e };
    for (const d of e.bench.depths || []) {
      if (d.lab === file) return { entry: e, depth: d };
    }
  }
  return null;
}

const ellip = (s, n) => (s.length > n ? s.slice(0, n - 1).trimEnd() + "…" : s);

/* ---- the upgraded bar ---- */
function rebuildBar(bar, M, route, at) {
  const entry = at && at.entry;
  const slug = entry ? entry.bench.slug : at && at.onramp ? "start" : null;
  const whereText = IN_APP
    ? "canary.local — runs on this device, nothing uploaded"
    : "canary.local — runs in your browser, nothing uploaded";

  const crumbs = [];
  if (entry) {
    crumbs.push(
      h("span", { class: "scv-sep", "aria-hidden": "true" }, "/"),
      h("span", { class: "scv-crumb scv-stage" }, "Stage " + entry.stage.n + " · " + entry.stage.name),
      h("span", { class: "scv-sep", "aria-hidden": "true" }, "›"),
    );
    if (at.depth) {
      crumbs.push(
        h("a", { class: "scv-crumb", href: entry.bench.lab }, entry.bench.noun),
        h("span", { class: "scv-sep", "aria-hidden": "true" }, "›"),
        h("b", { class: "scv-cur" }, ellip(at.depth.label, 34)),
      );
    } else {
      crumbs.push(h("b", { class: "scv-cur" }, entry.bench.noun));
    }
  } else if (at && at.onramp) {
    crumbs.push(
      h("span", { class: "scv-sep", "aria-hidden": "true" }, "/"),
      h("b", { class: "scv-cur" }, M.onramp.noun),
    );
  }

  const nav = h("span", { class: "scv-nav" });
  if (entry) {
    const i = route.indexOf(entry);
    const prev = route[i - 1], next = route[i + 1];
    // The title says which bench and where it sits, since the label is cut
    // short on a narrow bar.
    const where = (e) => e.bench.noun + " (stage " + e.stage.n + ", " + e.stage.name + ")";
    if (prev) nav.append(h("a", { class: "scv-pn", href: prev.bench.lab, title: "Previous bench: " + where(prev) }, "‹ ", h("span", { class: "scv-pn-lb" }, prev.bench.noun)));
    if (next) nav.append(h("a", { class: "scv-pn", href: next.bench.lab, title: "Next bench: " + where(next) }, h("span", { class: "scv-pn-lb" }, next.bench.noun), " ›"));
  }
  nav.append(
    h("a", { class: "scv-gloss", href: SITE_ORIGIN + "/glossary" }, "Glossary"),
    // "Help" opens the Help Desk — the same page the static bar this module
    // replaces says, and the same page securacv.com's own header opens. It
    // used to open /canary here, the page a plugged-in Canary opens for
    // itself, so the link changed destination the moment the script ran.
    h("a", { href: SITE_ORIGIN + "/help" }, "Help"),
    h("span", { class: "scv-where" }, whereText),
  );

  // A depth page carries three crumbs (stage › bench › this page), and the bar
  // never wraps: lab-nav.css drops the stage crumb first on such a page.
  const fresh = h("nav", { class: "scv-bar scv-bar-lab" + (at && at.depth ? " scv-deep" : ""), "aria-label": "Lab navigation" },
    h("a", { class: "scv-back", href: slug ? "lab.html#" + slug : "lab.html" }, "‹ The Lab"),
    h("span", { class: "scv-sep", "aria-hidden": "true" }, "·"),
    h("a", { class: "scv-home", href: SITE_ORIGIN + "/" }, "SecuraCV"),
    ...crumbs,
    nav,
  );
  bar.replaceWith(fresh);
  if (entry) markVisited(entry);
}

/* ---- boot ---- */
async function boot() {
  appAdapt();

  if (document.getElementById("lab-shell")) return;   // the shell has a sidebar

  const bar = document.querySelector("nav.scv-bar");
  if (!bar) return;

  // Embedded in the Lab shell (which frames a bench so it can be USED rather
  // than described): the shell already shows where you are and the way onward,
  // so a second bar inside the frame is duplicate chrome that also steals a
  // strip off every bench. Hide it and leave the rest of the page alone —
  // `document` is enough to mark, so a page with its own styles can key off it.
  if (window !== window.top) {
    document.documentElement.classList.add("scv-embedded");
    // `hidden` alone loses: every page styles `.scv-bar { display: flex }`, and
    // a class selector outranks the [hidden] UA rule, so the bar stays visible
    // while reporting hidden === true. An important inline style is the one
    // thing no page stylesheet can outrank.
    bar.hidden = true;
    bar.style.setProperty("display", "none", "important");
    handOffLocalLinks();
    forwardShortcuts();
    return;
  }

  // Layout for the rebuilt bar rides its own stylesheet (a real file, not an
  // injected <style> block — flash.html's CSP allows only same-origin sheets).
  if (!document.querySelector('link[href$="lab-nav.css"]')) {
    document.head.append(h("link", { rel: "stylesheet", href: "assets/lab-nav.css" }));
  }

  let M;
  try {
    const res = await fetch(MANIFEST_URL, { cache: "no-cache" });
    if (!res.ok) throw new Error("manifest " + res.status);
    M = await res.json();
  } catch {
    return; // manifest unreachable: the static bar keeps working as authored
  }
  const route = flatten(M);
  const file = (location.pathname.split("/").pop() || "index.html");
  rebuildBar(bar, M, route, locate(M, route, file));
}
boot();
