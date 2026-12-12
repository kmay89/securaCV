/* The Lab's Overview (room.html): the six stages of build-line.json drawn as
   a line of benches, and under the stage you pick, the benches it opens.

   One rule holds the page together: a station here IS a stage of the
   manifest. Its number, name, task, summary, benches, depth pages and
   securacv.com links are all read from build-line.json at load, so this page
   cannot name a stage differently from the sidebar, list a bench the stage
   does not have, or leave one out. The only thing owned here is the drawing
   of each bench (ART below), keyed by stage id; tests/build_line.test.js
   fails when a stage has no drawing or this file names a bench page itself.

   Progress is the shell's record, read and never invented: opening a bench
   is what marks a stage (lab-shell.js and lab-nav.js write the keys below).
   Picking a stage on this page marks nothing.

   Links are plain links to the bench pages. Framed by the shell, lab-nav.js
   hands them up and the whole Lab moves; opened on its own, they simply go.

   No build step, no dependencies, no inline style (the page's policy is
   style-src 'self'): colors are classes in room.css, and the one value that
   comes from data, a stage's accent, is set through the CSSOM. */
(function () {
  "use strict";

  var MANIFEST_URL = "build-line.json";
  var SITE_ORIGIN = "https://securacv.com";
  var PKEY = "scv-lab-progress";   // stage ids with a bench opened
  var BKEY = "scv-lab-benches";    // bench slugs opened
  var LKEY = "scv-lab-last";       // the bench opened last: { slug, noun, stage, n, at }
  var SVG_NS = "http://www.w3.org/2000/svg";

  /* ---- small helpers ---- */
  function el(tag, attrs) {
    var n = document.createElement(tag);
    if (attrs) Object.keys(attrs).forEach(function (k) {
      var v = attrs[k];
      if (v == null || v === false) return;
      if (k === "class") n.className = v;
      else n.setAttribute(k, v === true ? "" : v);
    });
    for (var i = 2; i < arguments.length; i++) add(n, arguments[i]);
    return n;
  }
  function add(parent, kid) {
    if (kid == null || kid === false) return;
    if (Array.isArray(kid)) { kid.forEach(function (k) { add(parent, k); }); return; }
    parent.appendChild(kid.nodeType ? kid : document.createTextNode(String(kid)));
  }
  function sv(tag, attrs) {
    var n = document.createElementNS(SVG_NS, tag);
    if (attrs) Object.keys(attrs).forEach(function (k) { n.setAttribute(k, attrs[k]); });
    return n;
  }
  function icon(path, cls) {
    var s = sv("svg", { viewBox: "0 0 24 24", "aria-hidden": "true", focusable: "false", "class": cls || "ico" });
    s.appendChild(sv("path", { d: path }));
    return s;
  }
  var ARROW = "M5 12h14M13 6l6 6-6 6";
  var CHECK = "M5 12.5l4.5 4.5L19 7.5";
  var OUT = "M8 16L16 8M9.5 8H16v6.5";

  function load(key, fallback) {
    try { var v = JSON.parse(localStorage.getItem(key)); return v == null ? fallback : v; }
    catch { return fallback; }
  }
  function loadSet(key) { var v = load(key, []); return Array.isArray(v) ? v : []; }

  // A darker step of a #rrggbb color, for the two side faces of a solid.
  function shade(hex, by) {
    var c = String(hex || "").replace("#", "");
    if (!/^[0-9a-fA-F]{6}$/.test(c)) return hex;
    var out = "#";
    for (var i = 0; i < 6; i += 2) {
      var v = Math.round(parseInt(c.slice(i, i + 2), 16) * (1 - by));
      out += (v < 16 ? "0" : "") + v.toString(16);
    }
    return out;
  }
  // The ink that reads on an accent (WCAG contrast), as lab-shell.js picks it.
  function inkOn(hex) {
    var c = String(hex || "").replace("#", "");
    if (!/^[0-9a-fA-F]{6}$/.test(c)) return "#fff";
    function lin(v) { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); }
    var L = 0.2126 * lin(parseInt(c.slice(0, 2), 16)) + 0.7152 * lin(parseInt(c.slice(2, 4), 16)) + 0.0722 * lin(parseInt(c.slice(4, 6), 16));
    return 1.05 / (L + 0.05) >= (L + 0.05) / 0.058 ? "#fff" : "#1f1608";
  }

  /* ---- the drawing kit ----
     A 2:1 dimetric projection, the usual "isometric" of a technical
     illustration: x runs down to the right, y down to the left, z up. Every
     solid is three flat faces (top lightest, +y side, +x side darkest) with
     one hairline outline, drawn back to front. Fills are classes: room.css
     gives each material its three tones, in light and in dark. */
  var UX = 14, UY = 7, UZ = 14;
  function P(x, y, z) { return [(x - y) * UX, (x + y) * UY - (z || 0) * UZ]; }
  function fmt(points) {
    return points.map(function (p) { return p[0].toFixed(1) + "," + p[1].toFixed(1); }).join(" ");
  }
  /* The three tones of each material, by face: its top, the side looking
     toward +y, the side looking toward +x. The class names are written out,
     not built from the material's name, so the selector lint
     (tools/lint_css_selectors.mjs) can match every rule in room.css to this
     script. A material missing here draws a face with no tone, which shows. */
  var FACES = {
    top:   { t: "top-t",   l: "top-l",   r: "top-r" },
    steel: { t: "steel-t", l: "steel-l", r: "steel-r" },
    shelf: { t: "shelf-t", l: "shelf-l", r: "shelf-r" },
    dark:  { t: "dark-t",  l: "dark-l",  r: "dark-r" },
    lite:  { t: "lite-t",  l: "lite-l",  r: "lite-r" },
    paper: { t: "paper-t", l: "paper-l", r: "paper-r" },
    pcb:   { t: "pcb-t",   l: "pcb-l",   r: "pcb-r" },
    ac:    { t: "ac-t",    l: "ac-l",    r: "ac-r" },
  };
  function face(mat, side) { var m = FACES[mat]; return m ? "f " + m[side] : "f"; }
  function Draw(svg) { this.svg = svg; }
  Draw.prototype.poly = function (points, cls) {
    var n = sv("polygon", { points: fmt(points), "class": cls });
    this.svg.appendChild(n);
    return n;
  };
  Draw.prototype.line = function (points, cls) {
    var n = sv("polyline", { points: fmt(points), "class": cls });
    this.svg.appendChild(n);
    return n;
  };
  // A solid: x, y, z of its near-origin corner, then width (x), depth (y), height (z).
  Draw.prototype.box = function (x, y, z, w, d, h, mat) {
    this.poly([P(x + w, y, z + h), P(x + w, y + d, z + h), P(x + w, y + d, z), P(x + w, y, z)], face(mat, "r"));
    this.poly([P(x, y + d, z + h), P(x + w, y + d, z + h), P(x + w, y + d, z), P(x, y + d, z)], face(mat, "l"));
    this.poly([P(x, y, z + h), P(x + w, y, z + h), P(x + w, y + d, z + h), P(x, y + d, z + h)], face(mat, "t"));
  };
  // Flat marks on a face. top: lying at height z. left: on a face looking
  // toward +y (spans x and z at a fixed y). right: looking toward +x.
  Draw.prototype.top = function (x, y, z, w, d, cls) {
    return this.poly([P(x, y, z), P(x + w, y, z), P(x + w, y + d, z), P(x, y + d, z)], cls);
  };
  Draw.prototype.left = function (x, z, y, w, h, cls) {
    return this.poly([P(x, y, z + h), P(x + w, y, z + h), P(x + w, y, z), P(x, y, z)], cls);
  };
  Draw.prototype.right = function (y, z, x, d, h, cls) {
    return this.poly([P(x, y, z + h), P(x, y + d, z + h), P(x, y + d, z), P(x, y, z)], cls);
  };
  function ring(n, f) { var a = []; for (var i = 0; i < n; i++) a.push(f(i / n * Math.PI * 2)); return a; }
  Draw.prototype.discTop = function (cx, cy, z, r, cls) {
    return this.poly(ring(32, function (t) { return P(cx + r * Math.cos(t), cy + r * Math.sin(t), z); }), cls);
  };
  Draw.prototype.discLeft = function (cx, cz, y, r, cls) {
    return this.poly(ring(28, function (t) { return P(cx + r * Math.cos(t), y, cz + r * Math.sin(t)); }), cls);
  };
  // Part of a circle lying at height z, from angle a0 to a1 (radians; 0 is +x, a quarter turn is +y).
  Draw.prototype.arcTop = function (cx, cy, z, r, a0, a1, cls) {
    var a = [];
    for (var i = 0; i <= 18; i++) { var t = a0 + (a1 - a0) * i / 18; a.push(P(cx + r * Math.cos(t), cy + r * Math.sin(t), z)); }
    return this.line(a, cls);
  };
  Draw.prototype.path3 = function (points, cls) {
    return this.line(points.map(function (p) { return P(p[0], p[1], p[2]); }), cls);
  };
  // An upright cylinder: the silhouette between its two edges, then its top.
  Draw.prototype.cyl = function (cx, cy, z, r, h, mat) {
    var a = Math.SQRT2 * r * UX, b = Math.SQRT2 * r * UY;
    var c0 = P(cx, cy, z), c1 = P(cx, cy, z + h);
    var side = sv("path", {
      d: "M" + (c1[0] - a).toFixed(1) + " " + c1[1].toFixed(1) +
         "L" + (c0[0] - a).toFixed(1) + " " + c0[1].toFixed(1) +
         "A" + a.toFixed(1) + " " + b.toFixed(1) + " 0 0 0 " + (c0[0] + a).toFixed(1) + " " + c0[1].toFixed(1) +
         "L" + (c1[0] + a).toFixed(1) + " " + c1[1].toFixed(1) + "Z",
      "class": face(mat, "l"),
    });
    this.svg.appendChild(side);
    this.svg.appendChild(sv("ellipse", { cx: c1[0].toFixed(1), cy: c1[1].toFixed(1), rx: a.toFixed(1), ry: b.toFixed(1), "class": face(mat, "t") }));
  };

  // The floor plate a bench stands on: a slab with eased corners.
  function eased(points, r) {
    var d = "";
    for (var i = 0; i < points.length; i++) {
      var p = points[i], prev = points[(i + points.length - 1) % points.length], next = points[(i + 1) % points.length];
      var a = toward(p, prev, r), b = toward(p, next, r);
      d += (i ? "L" : "M") + a[0].toFixed(1) + " " + a[1].toFixed(1) +
           "Q" + p[0].toFixed(1) + " " + p[1].toFixed(1) + " " + b[0].toFixed(1) + " " + b[1].toFixed(1);
    }
    return d + "Z";
  }
  function toward(p, q, r) {
    var dx = q[0] - p[0], dy = q[1] - p[1], len = Math.sqrt(dx * dx + dy * dy) || 1;
    return [p[0] + dx / len * r, p[1] + dy / len * r];
  }
  var PAD_X = 0.4, PAD_Y = 0.95, PAD_W = 8.2, PAD_D = 4.15;
  function pad(d) {
    var c = [P(PAD_X, PAD_Y, 0), P(PAD_X + PAD_W, PAD_Y, 0), P(PAD_X + PAD_W, PAD_Y + PAD_D, 0), P(PAD_X, PAD_Y + PAD_D, 0)];
    var low = c.map(function (p) { return [p[0], p[1] + 5]; });
    d.svg.appendChild(sv("path", { d: eased(low, 9), "class": "pad-side" }));
    d.svg.appendChild(sv("path", { d: eased(c, 9), "class": "pad-top" }));
    d.svg.appendChild(sv("path", { d: eased(c, 9), "class": "pad-tint" }));
  }

  // The bench itself, the same at every stage: a steel frame, a shelf, a
  // light top. Returns the height of the working surface.
  var BX = 1, BY = 1.5, BW = 7, BD = 3, BH = 2.25, BT = 0.22, LEG = 0.24;
  function bench(d) {
    d.top(BX - 0.2, BY + 0.2, 0.01, BW + 0.5, BD + 0.3, "shadow");
    d.box(BX + 0.15, BY + 0.15, 0, LEG, LEG, BH, "steel");
    d.box(BX + BW - LEG - 0.15, BY + 0.15, 0, LEG, LEG, BH, "steel");
    d.box(BX + 0.3, BY + 0.4, 0.7, BW - 0.6, BD - 0.8, 0.1, "shelf");
    d.box(BX + 0.15, BY + BD - LEG - 0.15, 0, LEG, LEG, BH, "steel");
    d.box(BX + BW - LEG - 0.15, BY + BD - LEG - 0.15, 0, LEG, LEG, BH, "steel");
    d.box(BX, BY, BH, BW, BD, BT, "top");
    return BH + BT;
  }
  // A small circuit board, used at more than one stage.
  function board(d, x, y, s) {
    d.box(x, y, s, 2.0, 1.3, 0.08, "pcb");
    d.top(x + 0.26, y + 0.28, s + 0.082, 0.66, 0.62, "chip");
    d.top(x + 1.16, y + 0.24, s + 0.082, 0.58, 0.3, "chip-2");
    d.top(x + 1.16, y + 0.7, s + 0.082, 0.58, 0.3, "chip-2");
    for (var i = 0; i < 7; i++) d.top(x + 0.16 + i * 0.25, y + 1.1, s + 0.082, 0.12, 0.09, "pin");
  }

  /* One drawing per stage id. `s` is the bench's working surface. What sits
     on each bench is the stage's own equipment:
       choose  three Canary models, one of them picked
       build   a 3D printer with a case on its bed, and a circuit board
       flash   a laptop writing to a board over a USB cable
       sense   a camera, a radar and a microphone
       home    a hub and a screen showing the house
       prove   a vault and a sealed record */
  var ART = {
    choose: function (d, s) {
      // a round desk display
      d.cyl(2.05, 3.0, s, 0.76, 0.4, "lite");
      d.discTop(2.05, 3.0, s + 0.402, 0.56, "screen");
      d.arcTop(2.05, 3.0, s + 0.404, 0.34, -0.4, 2.2, "glyph");
      // the one that is picked: a small camera, on a marked spot
      d.discTop(4.5, 3.0, s + 0.004, 1.2, "pick");
      d.box(3.88, 2.45, s, 1.25, 1.1, 1.0, "ac");
      d.discLeft(4.5, s + 0.52, 3.552, 0.33, "lens-rim");
      d.discLeft(4.5, s + 0.52, 3.554, 0.18, "lens");
      // a wall panel on its foot
      d.box(6.0, 2.7, s, 1.6, 0.6, 0.09, "dark");
      d.box(5.8, 2.9, s + 0.09, 2.0, 0.16, 1.36, "dark");
      d.left(5.9, s + 0.2, 3.062, 1.8, 1.14, "screen");
      d.left(6.02, s + 0.8, 3.064, 0.72, 0.42, "tile");
      d.left(6.86, s + 0.8, 3.064, 0.72, 0.42, "tile");
      d.left(6.02, s + 0.32, 3.064, 1.56, 0.36, "tile");
    },
    build: function (d, s) {
      var px = 1.3, py = 1.85, pw = 3.4, pd = 2.4, mid = py + pd / 2;
      d.box(px, py, s, pw, pd, 0.36, "dark");
      d.box(px + 0.45, py + 0.34, s + 0.36, pw - 0.9, pd - 0.68, 0.08, "lite");
      d.box(px + 0.08, mid - 0.13, s + 0.36, 0.24, 0.26, 2.6, "steel");
      // the print: a case, open at the top
      d.box(px + 1.02, py + 0.66, s + 0.44, 1.32, 1.06, 0.6, "ac");
      d.top(px + 1.15, py + 0.79, s + 0.942 + 0.1, 1.06, 0.8, "ac-in");
      // the gantry and its head
      d.box(px + 0.08, mid - 0.1, s + 1.78, pw - 0.16, 0.2, 0.17, "steel");
      d.box(px + 1.44, mid - 0.02, s + 1.44, 0.5, 0.46, 0.54, "dark");
      d.box(px + pw - 0.32, mid - 0.13, s + 0.36, 0.24, 0.26, 2.6, "steel");
      d.box(px + 0.08, mid - 0.13, s + 2.96, pw - 0.16, 0.26, 0.2, "steel");
      board(d, 5.4, 2.5, s);
    },
    flash: function (d, s) {
      // the laptop
      d.box(1.3, 1.95, s, 3.3, 2.25, 0.13, "lite");
      d.box(1.3, 1.95, s + 0.13, 3.3, 0.13, 2.08, "lite");
      d.left(1.43, s + 0.28, 2.082, 3.04, 1.8, "screen");
      d.left(1.7, s + 1.64, 2.084, 1.3, 0.12, "glyph-f");
      d.left(1.7, s + 1.36, 2.084, 2.0, 0.12, "glyph-f");
      d.left(1.7, s + 0.68, 2.084, 2.5, 0.27, "bar");
      d.left(1.7, s + 0.68, 2.086, 1.62, 0.27, "ac-flat");
      d.top(1.6, 2.42, s + 0.132, 2.7, 1.0, "keys");
      d.top(2.5, 3.6, s + 0.132, 0.9, 0.4, "keys");
      // the board, and the cable between them
      board(d, 5.45, 2.6, s);
      d.path3([[4.6, 3.3, s + 0.07], [4.95, 3.75, s + 0.02], [5.2, 3.6, s + 0.02], [5.45, 3.25, s + 0.07]], "cable");
      d.top(7.05, 2.78, s + 0.084, 0.17, 0.17, "led");
    },
    sense: function (d, s) {
      // camera
      d.box(1.98, 2.86, s, 0.32, 0.32, 0.42, "steel");
      d.box(1.52, 2.42, s + 0.42, 1.22, 1.18, 1.05, "dark");
      d.discLeft(2.13, s + 0.95, 3.602, 0.37, "lens-rim");
      d.discLeft(2.13, s + 0.95, 3.604, 0.2, "lens");
      // radar: a flat module and the field in front of it
      d.arcTop(4.6, 2.75, s + 0.004, 0.8, 0.5, 2.64, "wave w1");
      d.arcTop(4.6, 2.75, s + 0.004, 1.2, 0.56, 2.58, "wave w2");
      d.arcTop(4.6, 2.75, s + 0.004, 1.6, 0.68, 2.46, "wave w3");
      d.box(3.9, 1.95, s, 1.4, 0.9, 0.18, "lite");
      d.top(4.2, 2.1, s + 0.182, 0.8, 0.6, "ac-flat");
      // microphone
      d.box(6.76, 2.96, s, 0.18, 0.18, 0.55, "steel");
      d.cyl(6.85, 3.05, s + 0.55, 0.34, 0.9, "dark");
      d.arcTop(6.85, 3.05, s + 0.004, 0.7, 0.3, 2.9, "wave w2");
    },
    home: function (d, s) {
      // a screen on a stand, showing the house
      d.box(2.45, 2.45, s, 1.5, 0.95, 0.08, "dark");
      d.box(3.06, 2.84, s + 0.08, 0.26, 0.22, 0.5, "dark");
      d.box(1.35, 2.8, s + 0.5, 3.6, 0.16, 2.16, "dark");
      d.left(1.47, s + 0.62, 2.962, 3.36, 1.92, "screen");
      for (var r = 0; r < 2; r++) for (var c = 0; c < 3; c++) {
        d.left(1.67 + c * 1.04, s + 0.8 + r * 0.86, 2.964, 0.88, 0.7, r === 1 && c === 0 ? "ac-flat" : "tile");
      }
      // the hub: a small computer with its ports and a status light
      d.box(5.5, 2.4, s, 1.9, 1.3, 0.6, "lite");
      d.left(5.68, s + 0.16, 3.702, 0.56, 0.24, "port");
      d.left(6.4, s + 0.16, 3.702, 0.36, 0.24, "port");
      d.discLeft(7.12, s + 0.4, 3.702, 0.08, "led");
      d.path3([[4.3, 3.2, s + 0.03], [4.8, 3.6, s + 0.02], [5.2, 3.5, s + 0.02], [5.5, 3.25, s + 0.12]], "cable");
    },
    prove: function (d, s) {
      // the vault, its door toward you
      d.box(1.35, 1.9, s, 2.9, 2.3, 2.45, "dark");
      d.left(1.58, s + 0.22, 4.202, 2.44, 2.02, "door");
      d.discLeft(2.62, s + 1.23, 4.204, 0.6, "dial");
      d.discLeft(2.62, s + 1.23, 4.206, 0.36, "ac-flat");
      d.left(3.5, s + 1.12, 4.204, 0.32, 0.22, "handle");
      // the sealed record
      d.box(5.25, 2.35, s, 2.1, 1.6, 0.05, "paper");
      for (var i = 0; i < 3; i++) d.top(5.52, 2.62 + i * 0.29, s + 0.052, i === 2 ? 0.78 : 1.28, 0.1, "rule");
      d.discTop(6.7, 3.42, s + 0.052, 0.35, "ac-flat");
      d.path3([[6.53, 3.44, s + 0.054], [6.66, 3.58, s + 0.054], [6.9, 3.28, s + 0.054]], "tick");
    },
  };

  function drawStage(stage) {
    var svg = sv("svg", { viewBox: "-69 -50 180 156", "class": "art", "aria-hidden": "true", focusable: "false" });
    var d = new Draw(svg);
    pad(d);
    var s = bench(d);
    var art = ART[stage.id];
    if (art) art(d, s);
    return svg;
  }

  /* ---- the manifest, as this page reads it ---- */
  function benchesOf(stage) {
    if (stage.tracks) {
      var out = [];
      stage.tracks.forEach(function (t) { (t.benches || []).forEach(function (b) { out.push({ bench: b, track: t }); }); });
      return out;
    }
    return (stage.benches || []).map(function (b) { return { bench: b, track: null }; });
  }
  // What a bench's `real` flag says, in a word a person can check. Most are
  // the device's firmware running in the page; a bench that is real in some
  // other way says which (the manifest's realNote).
  function realText(x) { return x.realNote || "Real firmware"; }

  var M = null, STAGES = [], OPEN = null;
  // room.css stacks the stages below this width; the same number, in one place here.
  var STACKED = matchMedia("(max-width: 760px)");
  var host = document.getElementById("stages");

  function stageBody(stage, i) {
    var done = loadSet(BKEY);
    var list = el("ul", { "class": "benches" });
    benchesOf(stage).forEach(function (e) {
      var b = e.bench;
      var more = (b.depths || []).filter(function (x) { return x.lab !== b.lab; });
      list.appendChild(el("li", { "class": "bench" },
        el("a", { "class": "bench-main", href: b.lab },
          el("span", { "class": "bench-top" },
            e.track ? el("span", { "class": "tag" }, e.track.label) : null,
            el("span", { "class": "bench-name" }, b.noun),
            b.real ? el("span", { "class": "real" }, realText(b)) : null,
            done.indexOf(b.slug) >= 0 ? el("span", { "class": "seen" }, icon(CHECK, "ico tick-ico"), "Opened") : null),
          el("span", { "class": "bench-desc" }, b.desc),
          el("span", { "class": "bench-go", "aria-hidden": "true" }, "Open", icon(ARROW))),
        more.length
          ? el("p", { "class": "bench-more" },
              el("span", { "class": "k" }, "Also at this bench:"),
              more.map(function (x) { return el("a", { href: x.lab, title: x.desc || null }, x.label); }))
          : null));
    });

    var prev = STAGES[i - 1], next = STAGES[i + 1];
    var walk = el("div", { "class": "walk" },
      prev ? el("button", { type: "button", "class": "btn quiet", "data-go": prev.id }, "‹ Stage " + prev.n + ": " + prev.name) : null,
      next ? el("button", { type: "button", "class": "btn quiet", "data-go": next.id }, "Stage " + next.n + ": " + next.name + " ›") : null,
      !next && M.onramp ? el("a", { "class": "btn quiet", href: M.onramp.lab }, "Ready to set one up? " + M.onramp.noun + " ›") : null);

    var site = (stage.site || []).filter(function (x) { return typeof x.href === "string"; });
    var count = benchesOf(stage).length;
    return el("div", { "class": "st-body", id: "st-body-" + stage.id, role: "region", "aria-labelledby": "st-head-" + stage.id },
      el("div", { "class": "st-about" },
        el("p", { "class": "st-kicker" }, "Stage " + stage.n + " of " + STAGES.length),
        el("p", { "class": "st-title" }, stage.name, el("span", {}, stage.verb)),
        stage.summary ? el("p", { "class": "st-sum" }, stage.summary) : null),
      el("div", { "class": "st-list" },
        el("p", { "class": "st-k" }, stage.tracks
          ? (stage.optionsNote || "Pick one")
          : count === 1 ? "The bench at this stage" : "The " + count + " benches at this stage"),
        list,
        site.length
          ? el("p", { "class": "site" },
              el("span", { "class": "k" }, "Related on securacv.com:"),
              site.map(function (x) {
                return el("a", { href: x.href.charAt(0) === "/" ? SITE_ORIGIN + x.href : x.href, target: "_blank", rel: "noopener" },
                  x.noun, icon(OUT));
              }))
          : null),
      walk);
  }

  // render() rebuilds every stage, so the control that had focus inside the
  // list is replaced by a copy of itself. Note where focus was in terms the
  // copy can be found by, and put it back. Without this, a keyboard user who
  // presses Enter on a stage heading is left on <body> and the arrow keys stop
  // reaching the headings; a redraw from another tab did the same.
  function focusMark() {
    var a = document.activeElement;
    // Framed by the shell, this document can remember a focused heading while
    // the reader is in the shell's sidebar. Putting focus "back" then would
    // pull it out of the sidebar, so only a document that has focus keeps it.
    if (!a || !document.hasFocus() || !host.contains(a)) return null;
    var section = a.closest(".stage");
    var head = section ? section.querySelector(".st-head") : null;
    if (!head) return null;
    return { stage: head.getAttribute("data-stage"), head: a === head,
             go: a.getAttribute("data-go"), href: a.getAttribute("href") };
  }
  function focusBack(mark) {
    if (!mark) return;
    var again = null;
    var body = mark.head ? null : document.getElementById("st-body-" + mark.stage);
    if (body) Array.prototype.some.call(body.querySelectorAll("a[href], button"), function (x) {
      var same = mark.go ? x.getAttribute("data-go") === mark.go
        : mark.href !== null && x.getAttribute("href") === mark.href;
      if (same) again = x;
      return same;
    });
    // Its stage closed, so the control is gone: that stage's heading is the
    // nearest thing left.
    again = again || document.getElementById("st-head-" + mark.stage);
    if (again) again.focus({ preventScroll: true });
  }

  function render() {
    var opened = loadSet(PKEY);
    var kids = STAGES.map(function (stage, i) {
      var isOpen = stage.id === OPEN, isDone = opened.indexOf(stage.id) >= 0;
      var head = el("button", {
          type: "button", "class": "st-head", id: "st-head-" + stage.id, "data-stage": stage.id,
          "aria-expanded": isOpen ? "true" : "false", "aria-controls": "st-body-" + stage.id,
        },
        el("span", { "class": "st-art" }, drawStage(stage)),
        el("span", { "class": "st-label" },
          el("span", { "class": "st-n" }, String(stage.n)),
          el("span", { "class": "st-name" }, stage.name),
          isDone ? el("span", { "class": "st-done", title: "You have opened a bench at this stage" },
            icon(CHECK, "ico tick-ico"), el("span", { "class": "sr" }, "opened")) : null),
        el("span", { "class": "st-verb" }, stage.verb));
      var section = el("section", { "class": "stage" + (isOpen ? " is-open" : "") + (isDone ? " is-done" : "") },
        el("h2", { "class": "st-h" }, head),
        isOpen ? stageBody(stage, i) : null);
      // The one value that comes from data. CSSOM, not a style attribute.
      section.style.setProperty("--ac", stage.accent);
      section.style.setProperty("--ac-l", shade(stage.accent, 0.16));
      section.style.setProperty("--ac-r", shade(stage.accent, 0.3));
      section.style.setProperty("--ac-ink", inkOn(stage.accent));
      section.style.setProperty("--i", String(i));
      return section;
    });
    var mark = focusMark();
    host.replaceChildren.apply(host, kids);
    focusBack(mark);
    host.removeAttribute("aria-busy");
    host.style.setProperty("--open", String(Math.max(0, STAGES.findIndex(function (s) { return s.id === OPEN; }))));
    renderNext(opened);
  }

  // The one thing to do next, said once at the top.
  function renderNext(opened) {
    var box = document.getElementById("next"), cta = document.getElementById("cta");
    var guide = document.getElementById("guide");
    if (!box || !cta) return;
    var last = load(LKEY, null), target = null, text = "";
    if (last && typeof last.slug === "string") {
      STAGES.forEach(function (stage) {
        benchesOf(stage).forEach(function (e) { if (e.bench.slug === last.slug) target = { stage: stage, bench: e.bench }; });
      });
    }
    if (target) text = "Continue: " + target.bench.noun;
    else {
      var first = STAGES[0];
      target = { stage: first, bench: benchesOf(first)[0].bench };
      text = "Start at stage " + first.n + ": " + first.name;
    }
    cta.setAttribute("href", target.bench.lab);
    cta.replaceChildren(document.createTextNode(text), icon(ARROW));
    if (guide && M.onramp) { guide.setAttribute("href", M.onramp.lab); guide.textContent = M.onramp.noun; }
    box.hidden = false;

    var n = STAGES.filter(function (s) { return opened.indexOf(s.id) >= 0; }).length;
    var prog = document.getElementById("progress"), reset = document.getElementById("reset");
    if (prog) prog.textContent = (n
      ? "You have opened benches at " + n + " of the " + STAGES.length + " stages. "
      : "") + "Your place is saved in this browser only. Nothing is uploaded.";
    if (reset) reset.hidden = !n && !load(LKEY, null);
  }

  function open(id, focus) {
    if (!STAGES.some(function (s) { return s.id === id; })) return;
    OPEN = id;
    render();
    var head = document.getElementById("st-head-" + id);
    if (!head) return;
    if (focus) head.focus({ preventScroll: true });
    // In the stacked layout the open stage can move as the one above it
    // closes; keep its heading on screen.
    if (head.scrollIntoView && STACKED.matches) head.scrollIntoView({ block: "nearest" });
  }

  host.addEventListener("click", function (e) {
    var t = e.target && e.target.closest ? e.target.closest("[data-stage],[data-go]") : null;
    if (!t || !host.contains(t)) return;
    var id = t.getAttribute("data-stage") || t.getAttribute("data-go");
    if (id === OPEN && t.getAttribute("data-stage") && STACKED.matches) { OPEN = null; render(); return; }
    open(id, !!t.getAttribute("data-go"));
  });
  // Left and right walk the line of stage headings, as the eye does.
  host.addEventListener("keydown", function (e) {
    if (e.key !== "ArrowRight" && e.key !== "ArrowLeft") return;
    var t = e.target && e.target.closest ? e.target.closest(".st-head") : null;
    if (!t) return;
    var i = STAGES.findIndex(function (s) { return s.id === t.getAttribute("data-stage"); });
    var to = STAGES[i + (e.key === "ArrowRight" ? 1 : -1)];
    if (!to) return;
    e.preventDefault();
    open(to.id, true);
  });

  var resetBtn = document.getElementById("reset");
  if (resetBtn) resetBtn.addEventListener("click", function () {
    var held = document.activeElement === resetBtn;
    [PKEY, BKEY, LKEY].forEach(function (k) { try { localStorage.removeItem(k); } catch { /* nothing was kept */ } });
    OPEN = STAGES.length ? STAGES[0].id : null;
    render();
    // The button hides itself once there is nothing left to clear. Say what
    // happened on the line beside it, and hand focus to that line instead of
    // dropping it. The next redraw puts the standing sentence back.
    var prog = document.getElementById("progress");
    if (!prog || !resetBtn.hidden) return;
    prog.textContent = "Your progress is cleared. Your place is only ever saved in this browser, and nothing is uploaded.";
    if (held) prog.focus({ preventScroll: true });
  });
  // Another tab, or the shell around this frame, opened a bench.
  window.addEventListener("storage", function (e) {
    if (STAGES.length && (e.key === null || e.key === PKEY || e.key === BKEY || e.key === LKEY)) render();
  });

  function fail() {
    host.removeAttribute("aria-busy");
    host.replaceChildren(el("p", { "class": "loading" },
      "The list of stages did not load. Reload this page, or ",
      el("a", { href: "lab.html" }, "open the Lab"), "."));
  }

  fetch(MANIFEST_URL, { cache: "no-cache" })
    .then(function (r) { if (!r.ok) throw new Error("manifest " + r.status); return r.json(); })
    .then(function (m) {
      M = m;
      STAGES = (m.stages || []).filter(function (s) { return benchesOf(s).length > 0; });
      if (!STAGES.length) throw new Error("no stages");
      // Open on the stage you were last at; a first visit opens stage 1.
      var last = load(LKEY, null), opened = loadSet(PKEY), start = null;
      if (last && typeof last.slug === "string") {
        STAGES.forEach(function (s) {
          if (benchesOf(s).some(function (e) { return e.bench.slug === last.slug; })) start = s.id;
        });
      }
      if (!start && opened.length) {
        var next = STAGES.filter(function (s) { return opened.indexOf(s.id) < 0; })[0];
        start = next ? next.id : null;
      }
      OPEN = start || STAGES[0].id;
      render();
    })
    .catch(fail);
})();
