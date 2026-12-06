# 32 — One story on every surface

**Thesis.** Thirty-one documents in this series decided what SecuraCV is, who
it is for and how it makes a living. None of them decided what a stranger
reads first. By November 2026 the project spoke from six places — the website,
the Lab, three READMEs, two Home Assistant store pages, the apps' own atlases
and the devices' screens — and each had been written when it was built, by
whoever built it. The product was coherent. The account of it was not.

This document is the read of all of it, the direction that read supports, and
what was changed the same week. It is written the way docs 20 and 31 are: the
decision first, then the evidence, then what holds it in place.

## What was read

- every page on securacv.com (sixty on its map at the start, sixty-one now),
  with a census of each page's title, description, canonical link, share
  tags and structured data;
- the Lab (`canary-local/`, twenty-six pages), its manifest and its room;
- the three READMEs a newcomer lands on, the Home Assistant app's store page
  and the HACS mirror's;
- the desktop Flasher's atlas, the iPhone app's family map, the firmware's
  boot banner and help QR codes, and the back office's outgoing mail;
- docs 01–31 here, [`BRAND.md`](../BRAND.md), the claims and legal audits and
  the 2026-09 TODO sweep.

Eight reviewers read in parallel, each with one surface and the same rules;
every defect below was then checked against the code before anything moved.

## The diagnosis

**1. The people the project reaches first had no door.** Doc 08 names the
beachhead (a household already running Home Assistant and cameras); doc 17
names Home Assistant as the distribution. The app and the integration are
released, and the install is two buttons with nothing to type. On the
website, fourteen pages mentioned Home Assistant and none of them was about
it. The site's own search answered "home assistant" with the Apple Home
page. The HACS store page had no link to the website at all, and "set up
Home Assistant" led to five different places depending on where you asked.

**2. Three families of pitch.** GitHub and the store pages said *witness
layer* and *witness log*. `BRAND.md` and the launch kit said *a security
camera that…*. The website said *a camera, a notary and a vault*. The word
"notary" appeared nowhere in this repository. `BRAND.md` itself warns that
five taglines are zero; there were more than twenty.

**3. Four maps, and names that changed between them.** The site's journey
page, the Lab's shell, the Lab's room and the Lab's site map each drew the
six stages with different stage names. A page was "Makers" in the footer,
"Build" in the header and "Are you a maker?" at the top of itself. "Help"
in the Lab's live bar and "Help" in its static bar opened different pages.

**4. Whatever was typed by hand had drifted.** Every page's `<head>` was
hand-written: six had no share URL, none named the site, one page of sixty
had structured data, the privacy policy was marked `noindex` while the
sitemap offered it, and the page a customer sees after paying was offered to
search engines. Across repositories it was worse, because nothing connected
them: the Lab's footer opened a page that had never existed, the welcome
mail linked a 404, the desktop atlas opened an anchor the home page lacks.

**5. Claims the code does not back.** Not many, and each one specific:
a demo on the home page printing event types the kernel does not have; a
store listing saying the WAP has no camera and no microphone (it has both);
an untested ingress rating on two cases; "signed self-test" (the self-test
is plain JSON; the boot record is what is signed); a first-device answer
recommending a Canary with no released firmware; "verified" used for a
board tier on a site that reserves the word for a checked signature; and
one sentence, repeated on four pages, that fused a Canary's single-key
snapshot with the kernel's quorum vault.

**6. Things a visitor could not open.** The website's repository is private,
and seventeen public links pointed into it: the security policy named in
`security.txt`, the feedback desk's only button, the gallery's "share your
build", the vendors' "add your listing". The hosted copy of the Witness Wall
cannot reach a hub (a browser rule), and four pages offered it as working.
With scripts off, seven pages rendered blank. And every page fetched its
typeface from Google while the privacy policy said it fetched nothing.

None of this is a product problem. All of it is what happens when a project
that builds carefully publishes one surface at a time.

## The direction

**SecuraCV is the witness layer.** Home Assistant is how it reaches people
today. Canaries are the hardware you build now and buy later. The Lab is the
proof. One sentence says it, everywhere:

> SecuraCV is an open-source witness for the cameras and sensors you already
> own: it keeps a signed, tamper-evident record of what happened — never a
> face, a plate or a cloud archive.

This is doc 17's "kernel with a Prusa attached" turned to face the reader:
neutral software first, hardware as the thing that makes it tangible.

### Decision 1 — one message ladder

| Rung | Words | Where it goes |
|---|---|---|
| Signature | Witnessing without watching. | under the name, anywhere |
| Hook | Records what happened. Never who. | the home page headline, the share card |
| The sentence | (above) | the first paragraph, anywhere |
| For Home Assistant | Keep Frigate. Add proof. | the Home Assistant page, the store listings |
| The explanation | Three things, one witness: it sees, it proves, it protects. | the long form |

A surface picks the rung that fits its room. It does not write a sixth.
[`BRAND.md`](../BRAND.md) now carries this table and retires the sentence it
used to call the homepage's.

### Decision 2 — the witness in front, the Canary as the device

`BRAND.md` said the hero noun was the Canary. Three things moved it.

- What ships is software, and it involves no Canary. Leading with a device
  nobody can buy hid the product somebody can install tonight.
- [`TRADEMARK.md`](../../TRADEMARK.md) already says the word is used only in
  combination, because others hold rights in it for security cameras. The
  2026-09 sweep left this open as W15 and named three ways out; this is the
  one that needs no rename. **The clearance question itself is still the
  owner's**, and nothing here settles it.
- A witness is not always a camera: the WAP senses a Wi-Fi field, the Sense
  is radar, and beside Frigate the kernel keeps no video.

So: SecuraCV on the door, *witness* for what it is, *Canary* for the thing
in your hand. "One witness", never "one device".

### Decision 3 — the header is the audience order

Lab · How It Works · Home Assistant · Build · Store · Help. The order people
arrive in, per doc 08: see it, understand it, install it on what you have,
build one, buy one, get help. On the site this is a rank in the page map,
not a list someone types, so the header cannot drift from the decision.

### Decision 4 — one name per thing

| Thing | Its name | Names retired |
|---|---|---|
| The software | SecuraCV; the *witness kernel* when the part matters | "Privacy Witness Kernel" in running copy, "PWK" |
| The device | a Canary | bare "the Canary" as the project's name |
| The company | Errer Labs | "ERRERlabs", "ERRER Labs" |
| A plastic set | enclosure set | "kit" for anything without electronics |
| The page a header link opens | the name on the site's map | a second name in the page's own headline |

Home Assistant's own word is now *app* (it was *add-on*); copy says "app" and,
where a reader may be on an older release, says so once.

### Decision 5 — the experiment is over

The home page carried a dormant A/B test of two heroes. The site has no
analytics by policy, so the test could never be read. It is removed, and the
headline is the hook.

### Decision 6 — nothing a visitor cannot open

- The typeface is served by the site. The claims audit had left "self-host,
  or say so in the policy" as an owner's call; this project's guarantees are
  meant to be *can't*, and a content policy that names no Google host is a
  can't.
- The feedback and build-submission forms live in this repository, the
  public one, and the security policy the site names is this repository's.
- The Engine Room keeps its links to the website's own CI and marks each as
  collaborator-only, with the reason, until the owner decides whether that
  repository becomes public.

## What changed

| Surface | Change |
|---|---|
| Home page | one headline; the install card leads with the two buttons; the demo prints the kernel's real nine event types; readable with scripts off |
| A new page | `/home-assistant`: what the install adds, the three ways in, what "Sealed", "Verified" and "Failed" mean, what it does not do |
| Every page | title starts with the page's map name; a description a search result can show whole; one derived block for canonical, robots, share tags and structured data with breadcrumbs |
| Site map | generated from the page map; a page marked not-for-index leaves both |
| Journeys | Build opens five steps before a sign-up; Choose leads with what exists today; "Keep exploring" leads forward |
| Find Your Path | doors for Home Assistant, a new owner, and proving a record; every mapped page has a door |
| Claims | each item in finding 5, corrected, on the site and in the glossary and FAQ sources |
| The Witness Wall | the emulator's "verified" line no longer survives a live fleet; the hosted copy says why it cannot search |
| Privacy policy | says what pages do fetch, names the waitlist, re-dated |
| The Lab | Help opens the Help Desk from all three bars; the manifest's site links use routes; its site nav is the site's header; every page has a canonical link and share tags, a title that says SecuraCV, and a description a result can show |
| Desktop Flasher | four atlas cards whose blurb described another page; the dead anchor |
| iPhone app, family map | the Hub opens the Home Assistant page |
| Back office | the welcome mail's two links |
| This repository | the two issue forms; `SECURITY.md` covers the website; the kernel explainer's dead links |
| Brand | `BRAND.md` and the glossary's naming table carry decisions 1 and 2 |
| HACS mirror | links the site's Home Assistant page and Help Desk; says what is released |

## What holds it

A direction that lives in a document is the thing this document found
broken. Each decision above has a gate.

- **The site's head and site map are generated** from its page map and each
  page's own title and description, and byte-checked.
- **The site states every address it answers** — routes, redirecting short
  links, published files, each page's anchors — in the contract it already
  published for the files it fetches from here. The carry brings that to
  `canary-local/devices/site_contract.json`.
- **[`scripts/lint_site_links.py`](../../scripts/lint_site_links.py)** holds
  every securacv.com link in this tree to that list: literal URLs, an origin
  constant joined to a path, and the Lab manifest's hrefs. It was written
  against the four dead links in finding 4 and found them.
- **The anchors a Canary prints** as help QR codes are pinned on both sides.
  A device in the field keeps printing them, so they are permanent.
- **The issue forms the site opens** are paths in the same contract; a
  renamed form fails here.
- **The Lab's head is split the same way the site's is**
  (`canary-local/tools/gen_head.py`): the canonical link and share tags are
  stamped, and the hand-written title and description are checked.
- On the site: one headline, the header order, no link into a private
  repository, no font from another host, internal links by route, every
  install-story page linking the page that owns it.

## What only the owner can decide

Listed once, in the order they block something. Three items that stood here
were not the owner's after all and are closed below.

1. **Make the website repository public, or keep it private.** Public makes
   the Engine Room's promise true and removes the marks. Private is a
   legitimate choice; the site now behaves correctly either way.
2. **Re-affirm the warrant canary.** It is dated 2026-07-24, states no
   cadence and is unsigned. Only the owner can truthfully re-date it.
3. **The trademark clearance** (W15). Decision 2 lowers the exposure; it does
   not remove it, and the audit's advice not to scale store sales before it
   is settled stands.
4. **Prices.** The store data lists the WAP and Vision kits lower than doc 23
   models them. One of the two is stale.
5. **The store's opening sequence**: the first authorized radio SKU, the
   entity, insurance (docs 27, 29).
6. **One origin for the Lab.** It lives on a GitHub Pages address under a
   different name than the site. A subdomain would let the two share a
   header, a search and a share card.
7. **Store listings**: the App Store for the two Apple apps, HACS's default
   catalog for the integration.
8. **A name and an address.** No page names a person, an entity's state or
   a mailing address, and every "talk to us" is one Gmail address.
9. **The WAP on arduino-esp32 4.x.** The sketch does not compile on the new
   core major (the first error is an mbedTLS header). The PR build now
   floats on the 3.x line, so nothing is red; the port is a project with a
   decision in front of it (`firmware/PLATFORMS.md`).
10. **Release the Home Assistant app on its new base image.** All four
    bases, the stated Python and jq, and the CI pins moved to Alpine 3.24
    together in #2017 (2026-12-04), and the change sits under Unreleased in
    the app's changelog. `addon-image.yml` refuses to publish new bytes
    over a version people already run, so its two build jobs are red on
    main until the app's version moves past 0.9.3
    (`scripts/bump_version.sh`). Cutting a release is the owner's.
11. **Let Actions open pull requests, in both repositories.** The website's
    weekly "Update everything" job builds the carry, pushes it to a branch,
    and then fails at the step that opens its pull request: on 2026-11-16
    the API answered HTTP 403, "GitHub Actions is not permitted to create
    or approve pull requests", and the same step failed on 2026-11-09. This
    repository's freshness jobs meet the same refusal and fall back to an
    issue with a compare link, and each issue waits for a person. #1662
    (the Hub's Home Assistant snapshot) waited from 2026-09-07 and #1641
    (the nightly BOM pricing snapshot) from 2026-09-03, until both branches
    were opened as pull requests by hand on 2026-11-21; the jobs filed the
    next pair, #2014 and #2015, within two days. The setting is Settings →
    Actions → General → Workflow permissions. Until it is on, generated
    facts go stale quietly and someone has to notice.

## Closed since (2026-11-21)

- **The device's own words.** The boot banner and the console greeting say
  *tamper-evident*; a display no longer promises to "never phone home", the
  WAP no longer says nobody can alter a record, and no setup page says
  "nothing leaves your home" without a scope. `scripts/lint_tamper_word.py`
  and `scripts/tests/test_device_copy_claims.py` hold both, across firmware
  strings, portal pages, the Lab and the desktop app, and the six display
  emulator bundles were rebuilt.
- **Labels.** Nine labels the issue forms apply are declared in
  `.github/labels.yml`. Three sign-up flows on the site relied on a label in
  a URL, which GitHub applies only for someone allowed to label issues; each
  has a form now. `scripts/tests/test_issue_labels.py` holds forms, labels
  and the site's list to each other.
- **The social queue.** The three drafts that carried retired claims were
  rewritten to the ladder and the retention facts.
- **The Lab's footers and its "released".** Seventeen pages end "runs in
  your browser · nothing is uploaded"; "released" means a print-validated
  case and published firmware, never "shipping".
- **A flashing path with no detour.** The home page's "Flash it" and the
  site's Lab page open the flasher.
- **`launch_posts.md` and the READMEs** (in #1967).
- **The page-level claims the audit listed** on the site (its PR #267), and
  five stale statements in this repository's docs.
- **News with nothing in it.** Every footer on the site linked a page that
  says "Nothing announced yet". The site's registry keeps `/news` off the
  footer until its ledger records a delivered post, and a test puts it back
  that day (the site's PR #267).
- **What the site carries from this repository.** Its download buttons were
  three releases behind, and the Witness Wall's vendored verifier predated
  the handoff-sidecar work, so the hosted Wall called a genuine export from
  a current kernel a failed one. `scripts/carry_to_site.py` was run from
  main and its output is in the site's PR #267. The CAD carry was stale the
  same way (four case sources and the builder data, since at least
  2026-11-16, when the job built the carry and could not open its pull
  request) and is the site's PR #268. The cause is in the owner's list
  above, item 11.
- **The social queue, again.** Two queued posts still said "a 24-hour
  memory" and "clips auto-delete after 24 hours" in a title, a card and two
  by-hand channels. The site's social desk now refuses the claim the way its
  pages do.
- **Lab bench names.** The manifest had renamed seven benches (it keeps the
  old names as `wasNamed`) and the page titles had followed; the pages' own
  headlines had not, so a tab that said "Flash over USB" opened "The Canary
  Nursery" and "Boards" opened "The Board Room". The room led with "Canary
  Lab" under an "ERRERLabs" kicker and the site map with a slogan. Each
  headline now leads with the name its title leads with, the links between
  benches use it, and `canary-local/tools/gen_head.py --check` refuses a
  headline that does not. The flasher's own screens still call it the
  Nursery, a nickname its lede now introduces.
- **iOS and tvOS strings.** Two iPhone screens said "nothing leaves your
  home" about a Bluetooth search, and the Wall's searching card said
  "nothing leaves this room" where a hub address somewhere else is a
  supported input. Each now says what the search does, and
  `scripts/tests/test_device_copy_claims.py` reads the three apps' sources.
  The edits are string literals; nothing here could build the apps, and
  their own workflows do.

## Backlog, in order

The first three are choices about how the product is drawn and named, not
defects with one right fix; each is stated as the choice it is.

1. **One map for the six stages.** Done, in two pull requests that land
   together. Three surfaces drew the journey and no two agreed. Inside the
   Lab, the stage rail, the sidebar and the Overview
   (`canary-local/room.html`, drawn by `assets/room.js`) all read `stages` in
   `canary-local/build-line.json`: Choose, Build, Flash, Sense, Home, Prove.
   The room that said Choose, Enclosure, Board, Sense, Home, Proof is gone,
   along with the landing page that showed both sets at once, and
   `canary-local/tests/build_line.test.js` refuses a second map of stations.
   The site's `/lab` deck said Pick, Case, Wire, Switch on, Home, Check and
   put flashing under "Switch on", so its stop 4 opened a page the Lab files
   under stage 3. It now carries the Lab's six: Case and Wire became one
   Build stop, Switch on split into Flash and Sense, and "Watch it work"
   moved to Home. The deck is not restated by hand any more:
   `scripts/carry_to_site.py --only lab-stages` carries the stages to the
   site as `lab-stages.json`, and the site's `tests/lab-stages.test.mjs`
   holds the deck's names, order, words and links to it. What the deck keeps
   of its own is its look (the egg, the nest, the stars), which the Lab's
   plain Overview does not share. Whether those two should look like one
   product is a design question this item did not settle.
2. **The device status vocabulary.** The site's four words (Available, Maker
   build, Preview, Concept) are each mapped onto the ladder
   `canary-local/devices/figures.json` derives. The Lab has two more
   vocabularies. Its catalogs carry a status key (`released`,
   `in-development`, `coming-soon`) that pages branch on and print as
   "released · print-validated", "in development" and "coming soon ·
   concept". Its device registry carries a sentence that leads with the
   same three words, except two entries that fit none ("phase 2 complete"
   for the Sense, "adapter shipped" for the vehicle adapter). The three
   line up with Maker build, Preview and Concept; choosing one set is a
   change to code and tests as well as copy.
3. **Fold four pages.** The Story into the Showroom, the Maker Corps into
   Build, Feedback into Contact, the Demo Board into News. Each is a page
   that exists because it was built, not because a reader needs two. It
   removes pages someone made, so it waits for a yes.
4. **The Home Assistant app's own store text.** Its documentation tab ends in
   a link to the issue tracker and nothing else, and two option descriptions
   still say "add-on". It should link the site's Home Assistant page and the
   Help Desk. Left for the change that moves the base image (owner item 10):
   any edit under `privacy_witness_kernel/` republishes its image on merge,
   and a wording fix is not a reason to ship one.

## The test

Ask three people who have never seen the project to open any one surface —
the store page, the README, the home page, the Lab — and then say what it
is. Before this pass they would have given three answers. The direction is
working when they give one, and it is the sentence above.
