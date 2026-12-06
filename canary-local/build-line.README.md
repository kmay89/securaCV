# `build-line.json` — the Lab's single source of truth

One file describes the whole Lab as six stages. **Every surface reads
it** so they can never drift apart:

- the **Overview** (`room.html`) — one drawn bench per stage, and under the
  stage you pick, the benches it holds
- the shell's **sidebar** and phone **tab bar**, and the **all-benches index**
- the **desktop app** (`desktop-lab/`), which opens the same adaptive shell in
  a native window (`app.nav: "lab-shell"` — the sidebar/tab bar the shell
  already renders from this manifest, not a second native nav)
- the marketing site's **`/lab`** page (the linear "stops"), through a
  carried copy that a test there holds the page to (see "The website's copy")

If it's not in here, it doesn't appear in the Lab. That's the point: nothing gets
orphaned, and the surfaces stay in lockstep. **This is enforced, not hoped:**
`tests/build_line.test.js` fails CI if a committed page is missing from the
manifest, a manifest reference points at nothing, a redirect target doesn't
resolve, a stage is missing the words a person reads, or a second map of the
stages appears anywhere (the manifest once carried a `room` key that named
the six stations differently from `stages`; the Overview now draws from
`stages` alone).

## Shape

```
{
  "stages": [ { id, n, name, verb, summary, accent, icon, benches:[…], site:[…], options?, optionsNote?, tracks? } … ],
  "onramp":  { the "Get started" guided path },
  "siteNav": [ the tightened top nav ],
  "footerNav": [ … ],
  "redirects": { "old-slug": "new-slug", … }
}
```

### A stage's words

`name` is one word (Choose). `verb` is the task in a few words, shown under
the name wherever stages are listed ("Pick a Canary"). `summary` is the
sentence or two the Overview shows when the stage is picked. Write them the
way you would say them to someone who has never seen a Canary: what to do
here, no metaphor, and nothing the benches do not do. The test holds `verb`
to 6–24 characters and `summary` to 60–200.

### A bench

```jsonc
{
  "noun": "Boards",            // what people SEE (product noun, not the file name)
  "slug": "boards",            // stable id / URL
  "lab":  "boards.html",       // the canary-local page it opens
  "real": false,               // true = boots the actual firmware (WASM) or real hardware
  "realNote": "Real hardware", // optional, only with real: the badge's words when
                               // "Real firmware" (the default) would be wrong
  "kind": "viewer",            // firmware | hardware | sim | configurator | chooser | setup | crypto
  "status": "rename",          // keep (name stands) | rename (new noun, old slug
                               // redirected) | fold (became a depth of another
                               // bench) | promote (grew from a sub-page to a bench)
  "redirectFrom": "board-room",// old slug → auto-redirect (only when renamed)
  "wasNamed": "The Board Room",// for the changelog / redirect note
  "desc": "Turn each circuit board around in 3D and see what every pin does. “Wire it” shows where each wire goes.",
  "depths": [ … ]              // optional basic/advanced tabs (see below)
}
```

### Stage 4 is options, not a fork

Stage 4 (`Sense`) sets `"options": true` and uses `tracks` instead of
`benches` — one track per sense (camera, radar and sound today; whatever
docks next).
The line of stages stays straight: tracks are options **at** the stage,
never separate paths **through** it, so renderers draw one line 1→6 and
list the senses side by side. `optionsNote` carries the one-line explainer
the Overview shows above them.

### Depths = one node, two tabs

Where two pages were near-duplicates, they become **one bench with `depths`** (a
basic↔advanced or understand↔do toggle) instead of two competing entries:

- `sense.html` + `senselab.html` → **The Sense** (Basic ↔ Advanced)
- `house.html` + `scenes.html` → **The Canary House** (+ "Watch it work")
- `vault.html` + `operator.html` → **The Vault** (Understand it ↔ Set up break-glass)
- `catalog.html` + `find.html` → **The Case Catalog** (Browse ↔ the guided finder)

## HTML documentation inventory

The manifest also carries `htmlDocumentation.groups`: standalone HTML docs,
runbooks, fixtures, and operator pages that are **not** primary Lab benches. The
visible [`site-map.html`](site-map.html) reads that list next to the six
stages so iPad/native/web navigation, docs handoffs, and HTML-only support
pages stay discoverable without turning every support fixture into a stage.

When adding any new committed `.html` page:

1. If it is part of the user's build journey, add it as a `bench` or `depths`
   item under the right stage.
2. If it is supporting documentation, a native/mobile runbook, an evidence page,
   or a test/dev harness, add it under `htmlDocumentation.groups`. A page under
   `tests/` (a test fixture) links to its GitHub source, never to the relative
   path: neither the hosted Lab nor the Lab app ships `tests/`
   (`.github/workflows/pages.yml` deletes it, `desktop-lab/frontend-stage.json`
   prunes it), so a relative link is a 404 on both. A generator input (a
   template a build step fills) is not a page and is not listed.
3. If it replaces an old page or slug, add the old slug to `redirects`.

This keeps the sitemap expandable with one manifest edit and preserves the
"same pixels, native frame" iPad promise: the shell renders by width from the
same source of truth instead of maintaining a separate tablet map.

## Add a bench in 3 steps

1. **Add one entry** to the right stage's `benches` (or a `depths` item) here.
2. **Drop the page** — add the HTML, or let `tools/gen_*.py` generate its
   `devices/*.json` from firmware, exactly as today.
3. **Done.** It appears on the Overview, in the sidebar, the index and the
   desktop app, correctly named and placed. If you renamed a slug, add it to
   `redirects` so the old URL still resolves. (A whole new *stage* also needs a
   drawing: an entry in `assets/room.js`'s `ART` table. The test names it.)
   The website's `/lab` page is the one surface that does not follow by
   itself: see the next section.

## The website's copy

securacv.com's `/lab` page draws the same six stages for someone who has not
opened the Lab yet. It is a hand-written page in another repository
(`kmay89/securacv_website`), so it cannot read this file. It is held to a
carried copy instead:

- `python3 scripts/carry_to_site.py --site <website checkout> --only lab-stages`
  writes `lab-stages.json` there: each stage's number, `name`, `verb` and
  `summary`, every page filed under it (each bench, and each depth that opens
  a page of its own), and its `site` links. The website's weekly "Update
  everything" job runs every carry, this one included.
- The website's `tests/lab-stages.test.mjs` holds the page to that file: the
  names on its map, each card's headline (`verb`) and line (`summary`), and
  that each card opens that stage's benches under their `noun`s.

So a stage or bench renamed here, a bench added, or a bench moved to another
stage, turns the website's carry pull request red until its page is edited to
match. That is the signal working. Nothing in this repository's CI waits on
it, and `scripts/tests/test_carry_to_site.py` pins what the carry writes.

## Naming rule

`noun` is what a first-time visitor already pictures; the file name is plumbing.
Where they diverged (`homeassistant.html` = "The Hub", `wap.html` = "First boot"),
the manifest carries the real noun and a redirect, and `wasNamed` records what
the page used to call itself so old references stay traceable.
