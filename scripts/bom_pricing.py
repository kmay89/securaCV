#!/usr/bin/env python3
"""scripts/bom_pricing.py — the supply chain, fetched — never hand-typed.

The BOM CSVs (docs/hardware/bom_*.csv) state design intent: RefDes, qty,
required-vs-optional, manufacturer + MPN. Everything a distributor knows
better than we do — verified SKUs, live stock, price breaks, lifecycle —
is FETCHED into docs/hardware/pricing.json by this script and never edited
by hand. The one-person rule: humans state intent, systems fetch facts,
and a human only shows up when an exception fires.

Modes:
  --seed          build/refresh the snapshot offline from the CSVs alone
                  (provenance "csv-seed"; no network, no keys needed).
                  Non-destructive: live fields already present in
                  pricing.json are preserved for known MPNs.
  (default)       fetch live data with whichever credentials exist:
                    DIGIKEY_CLIENT_ID / DIGIKEY_CLIENT_SECRET
                      → Product Information V4 keyword search
                        (client-credentials OAuth2)
                    MOUSER_API_KEY
                      → Mouser Search API (part-number search)
                  With no credentials at all it exits 0 without touching
                  the snapshot, so the nightly workflow simply no-ops
                  until the keys are added (documented in
                  docs/hardware/bom_pipeline.md).
  --exceptions-out FILE
                  write supply-chain exceptions as JSON — out-of-stock,
                  price jump >15%, lifecycle no longer Active, expected
                  MPN no longer matching — for the nightly workflow to
                  turn into deduplicated GitHub issues. Exceptions are
                  signals, not failures: the script still exits 0.

A match is the row's part number at the row's manufacturer. A Digi-Key
listing with the same part number by another manufacturer is passed over
(see "whose listing is it?" below); the run log names each one.

"Generic" rows (mfr Generic/SecuraCV, or pseudo-MPNs with spaces) are
commodity parts with no canonical distributor listing; they keep their
CSV price with sourcing "generic" and are never fetched or flagged.

Run:  python3 scripts/bom_pricing.py --seed
CI:   .github/workflows/bom-pricing.yml (nightly cron)
"""
import csv
import json
import os
import re
import sys
import time
import unicodedata
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
HW = REPO / "docs/hardware"
OUT = HW / "pricing.json"

PRICE_JUMP = 0.15  # |Δ|/old beyond this is an exception…
PRICE_JUMP_MIN_USD = 0.50  # …but only when the move itself is real money.
# A $0.02 resistor doubling is a 100% "jump" worth $0.02 — waking a human
# for that is how exception queues turn into noise and noise into a
# maintenance headache. Both thresholds must trip.
GENERIC_MFRS = ("generic", "securacv")

DK_TOKEN_URL = "https://api.digikey.com/v1/oauth2/token"
DK_SEARCH_URL = "https://api.digikey.com/products/v4/search/keyword"
MOUSER_URL = "https://api.mouser.com/api/v1/search/partnumber"

# A product URL is the one field we fetch that becomes an `href` a visitor
# clicks. It arrives as third-party text, so it is checked here — at the
# boundary, once — and only an https link at the distributor we actually
# asked is ever written to the snapshot. Anything else (javascript:, a
# redirector on another host, a scheme we don't recognize) becomes None and
# the row simply renders without a link. See docs/hardware/bom_pipeline.md.
DISTRIBUTOR_DOMAIN = {"digikey": "digikey.com", "mouser": "mouser.com"}
DISTRIBUTOR_ORIGIN = {"digikey": "https://www.digikey.com",
                      "mouser": "https://www.mouser.com"}

# Python's urlsplit and a browser's WHATWG parser do NOT agree on every
# string, and an attacker gets to pick a string where they differ:
#
#     https://evil.example\@digikey.com/x
#
# urlsplit calls the host digikey.com — a backslash is an ordinary character
# to it, so the authority runs to the last "@". A browser normalizes the
# backslash to "/", making the host evil.example and "@digikey.com/x" a mere
# path. Validating with one parser and handing the raw string to the other is
# the whole bug. Rather than trying to model both, refuse any URL containing
# a character they can disagree about: backslash, and the whitespace/control
# characters WHATWG strips but Python keeps.
_URL_AMBIGUOUS = re.compile(r"[\\\s\x00-\x1f\x7f]")


def safe_product_url(url, src):
    """The distributor product URL, iff we're willing to publish it as a link."""
    base = DISTRIBUTOR_DOMAIN.get(src)
    if not base or not isinstance(url, str):
        return None
    url = url.strip()
    if not url or _URL_AMBIGUOUS.search(url):
        return None
    # Some responses hand back a root-relative path ("/en/products/detail/…");
    # "//host/…" is protocol-relative and is NOT that, so it stays untrusted.
    if url.startswith("/") and not url.startswith("//"):
        url = DISTRIBUTOR_ORIGIN[src] + url
    try:
        parts = urllib.parse.urlsplit(url)
    except ValueError:
        return None
    # Userinfo is the other way to make a host read one way to a human (or a
    # lax parser) and resolve another. A product listing never needs it.
    if "@" in parts.netloc:
        return None
    host = (parts.hostname or "").lower()
    if parts.scheme != "https" or not (host == base
                                       or host.endswith("." + base)):
        return None
    return url


# ── whose listing is it? ─────────────────────────────────────────────────
# A part number is not one manufacturer's. "2N7002" is a JEDEC registration
# that a dozen houses make, and a keyword search for it returns whichever of
# them the distributor ranks first. The BOM row names a manufacturer, and a
# listing by another one is a different part with its own price, stock and
# lifecycle: however exactly the part number agrees, it is not the row's.
#
# The maker of a listing is read from the one place this pipeline has seen
# it: the product URL Digi-Key returns, whose path is
# /products/detail/<maker>/<part>/<id> on every Digi-Key row of the
# committed snapshot (test_bom_pricing.py holds that shape). The response
# also has a manufacturer object, and Mouser's has a manufacturer field;
# neither has been observed here, and a guessed response shape never ships
# (docs/hardware/bom_pipeline_setup.md), so Mouser listings are not checked
# until a Mouser row has been committed.
#
# Names say nothing with these words alone: "Diotec Semiconductor" and
# "Rohm Semiconductor" share one of them and are two houses.
_MFR_FILLER = frozenset((
    "inc", "incorporated", "ltd", "limited", "llc", "corp", "corporation",
    "company", "gmbh", "the", "and", "formerly", "usa", "devices",
    "technology", "technologies", "semiconductor", "semiconductors",
    "electronics", "electronic", "components", "manufacturing", "systems",
    "studio", "industries", "international", "group", "products",
))
_DK_MAKER = re.compile(r"/products/detail/([^/?#]+)/[^/?#]+/")


def _fold(name) -> str:
    """Lowercase, accents dropped: Würth and WURTH are one name."""
    text = unicodedata.normalize("NFKD", name or "")
    return "".join(c for c in text if not unicodedata.combining(c)).lower()


def _mfr_words(name):
    """The words of a manufacturer name that say who it is."""
    return {w for w in re.findall(r"[a-z0-9]+", _fold(name))
            if len(w) >= 3 and w not in _MFR_FILLER}


def mfr_agrees(row_mfr, listing_mfr) -> bool:
    """Could these two names be one manufacturer?

    Generous on purpose. The question is whether the names are evidence of
    two houses, and only a clear yes turns a listing away: a wrong "same"
    leaves a row as it would have been without this check, while a wrong
    "different" takes a correct row off its live numbers. So a name with no
    telling word, a row that allows a generic part, and any shared word all
    agree. Words are also looked for in the other name run together, which
    is how "ON Semi" meets "onsemi" and "STMicro" meets
    "stmicroelectronics".
    """
    row, listing = _mfr_words(row_mfr), _mfr_words(listing_mfr)
    if not row or not listing or "generic" in row:
        return True
    row_text = "".join(re.findall(r"[a-z0-9]+", _fold(row_mfr)))
    listing_text = "".join(re.findall(r"[a-z0-9]+", _fold(listing_mfr)))
    return (any(w in listing_text for w in row)
            or any(w in row_text for w in listing))


def _digikey_maker(url):
    """The maker a Digi-Key product URL names, or None."""
    m = _DK_MAKER.search(url) if isinstance(url, str) else None
    return m.group(1) if m else None


def _other_maker(row_mfr, url):
    """The maker a Digi-Key product URL names, iff it is not the row's."""
    maker = _digikey_maker(url)
    if maker and row_mfr and not mfr_agrees(row_mfr, maker):
        return maker
    return None


def _fetched_from(prev):
    """The distributor a snapshot row's numbers were fetched from, or None.

    A live row says so in its provenance. A "carried" row no longer does,
    so the product link it kept is read instead, through the allowlist
    that decided the link could be published.
    """
    provenance = prev.get("provenance")
    if provenance in DISTRIBUTOR_DOMAIN:
        return provenance
    url = prev.get("url")
    if (provenance == "carried" and isinstance(url, str)
            and url.startswith("https://")):
        for src in DISTRIBUTOR_DOMAIN:
            if safe_product_url(url, src):
                return src
    return None


def now_utc() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def is_generic(mfr: str, mpn: str) -> bool:
    low = mfr.strip().lower()
    if any(low.startswith(g) for g in GENERIC_MFRS):
        return True
    # Pseudo-MPNs ("M5X25+NUT", "LIFEPO4-PCM+CTRL or …", "XIAO-… / …")
    # aren't canonical manufacturer part numbers — nothing to fetch.
    return " " in mpn.strip()


def read_boms():
    """All bom_*.csv rows → one part record per unique MPN."""
    parts = {}
    for path in sorted(HW.glob("bom_*.csv")):
        with open(path, newline="", encoding="utf-8") as f:
            for r in csv.DictReader(f):
                mpn = (r.get("MPN") or "").strip()
                if not r.get("RefDes") or not mpn:
                    continue
                try:
                    seed = float(r.get("UnitUSD") or 0)
                except ValueError:
                    seed = 0.0
                p = parts.setdefault(mpn, {
                    "mfr": (r.get("Manufacturer") or "").strip(),
                    "desc": (r.get("Description") or "").strip(),
                    "sourcing": ("generic" if is_generic(
                        r.get("Manufacturer") or "", mpn) else "orderable"),
                    "seed_usd": seed,
                    "sku": {},
                    "boms": [],
                })
                for col, key in (("Mouser", "mouser"), ("DigiKey", "digikey"),
                                 ("LCSC", "lcsc")):
                    v = (r.get(col) or "").strip()
                    if v and key not in p["sku"]:
                        p["sku"][key] = v
                if path.name not in p["boms"]:
                    p["boms"].append(path.name)
    return parts


def http_json(url, data=None, headers=None, form=False, timeout=20,
              label="request"):
    """POST/GET JSON. The error path logs ONLY the caller's label and the
    exception class — never the URL or exception text, which can carry
    credentials (the Mouser key travels as a query parameter)."""
    body = None
    headers = dict(headers or {})
    if data is not None:
        if form:
            body = urllib.parse.urlencode(data).encode()
            headers.setdefault("Content-Type",
                               "application/x-www-form-urlencoded")
        else:
            body = json.dumps(data).encode()
            headers.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=body, headers=headers)
    for attempt in (1, 2):
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return json.loads(resp.read().decode())
        except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as e:
            if attempt == 2:
                print(f"  ! {label} failed: {type(e).__name__}",
                      file=sys.stderr)
                return None
            time.sleep(2)


# ── Digi-Key (Product Information V4) ────────────────────────────────────
def digikey_token(client_id, client_secret):
    tok = http_json(DK_TOKEN_URL, form=True, label="digikey token", data={
        "client_id": client_id,
        "client_secret": client_secret,
        "grant_type": "client_credentials",
    })
    return (tok or {}).get("access_token")


def digikey_lookup(token, client_id, mpn, mfr=None):
    res = http_json(DK_SEARCH_URL, label="digikey search",
                    data={"Keywords": mpn, "Limit": 5}, headers={
        "Authorization": f"Bearer {token}",
        "X-DIGIKEY-Client-Id": client_id,
        "X-DIGIKEY-Locale-Site": "US",
        "X-DIGIKEY-Locale-Language": "en",
        "X-DIGIKEY-Locale-Currency": "USD",
    })
    return _parse_digikey(res, mpn, mfr)


def _parse_digikey(res, mpn, mfr=None):
    """Response → snapshot fields. Split from the fetch so the field parsing
    — the part the setup guide flags as unexercised until real credentials
    land — is testable against a canned response.

    `mfr` is the manufacturer the BOM row names. A listing whose link names
    another one is passed over, and the search's later results are still
    read: the row's own listing can sit below a namesake's.
    """
    for prod in (res or {}).get("Products") or []:
        if (prod.get("ManufacturerProductNumber") or "").lower() != mpn.lower():
            continue
        url = safe_product_url(prod.get("ProductUrl"), "digikey")
        other = _other_maker(mfr, url)
        if other:
            print(f"  - {mpn}: passed over Digi-Key's listing by {other!r}; "
                  f"the BOM row names {mfr!r}")
            continue
        variations = prod.get("ProductVariations") or []
        # Prefer the lowest-MOQ variation (cut tape over full reel).
        variations.sort(key=lambda v: v.get("MinimumOrderQuantity") or 1)
        var = variations[0] if variations else {}
        breaks = [{"qty": b.get("BreakQuantity"), "usd": b.get("UnitPrice")}
                  for b in var.get("StandardPricing") or []
                  if b.get("BreakQuantity") and b.get("UnitPrice") is not None]
        unit = breaks[0]["usd"] if breaks else prod.get("UnitPrice")
        return {
            "provenance": "digikey",
            "unit_usd": unit,
            "stock": prod.get("QuantityAvailable"),
            "lifecycle": ((prod.get("ProductStatus") or {}).get("Status")
                          or None),
            "sku_digikey": var.get("DigiKeyProductNumber"),
            "breaks": breaks,
            "url": url,
        }
    return None


# ── Mouser (Search API) ──────────────────────────────────────────────────
def mouser_lookup(api_key, mpn):
    url = f"{MOUSER_URL}?apiKey={urllib.parse.quote(api_key)}"
    res = http_json(url, label="mouser search", data={"SearchByPartRequest": {
        "mouserPartNumber": mpn, "partSearchOptions": "",
    }})
    return _parse_mouser(res, mpn)


def _parse_mouser(res, mpn):
    """Response → snapshot fields (see _parse_digikey on why this is split)."""
    for part in ((res or {}).get("SearchResults") or {}).get("Parts") or []:
        if (part.get("ManufacturerPartNumber") or "").lower() != mpn.lower():
            continue
        breaks = []
        for b in part.get("PriceBreaks") or []:
            m = re.search(r"[\d.]+", b.get("Price") or "")
            if m and b.get("Quantity"):
                breaks.append({"qty": b["Quantity"], "usd": float(m.group())})
        stock_m = re.match(r"\s*([\d,]+)", part.get("Availability") or "")
        return {
            "provenance": "mouser",
            "unit_usd": breaks[0]["usd"] if breaks else None,
            "stock": (int(stock_m.group(1).replace(",", ""))
                      if stock_m else None),
            "lifecycle": part.get("LifecycleStatus") or None,
            "sku_mouser": part.get("MouserPartNumber"),
            "breaks": breaks,
            "url": safe_product_url(part.get("ProductDetailUrl"), "mouser"),
        }
    return None


# ── snapshot assembly ────────────────────────────────────────────────────
def load_existing():
    if OUT.exists():
        return json.loads(OUT.read_text(encoding="utf-8"))
    return {}


def assemble(parts, old, fetched, note, attempted=None):
    """CSV intent + previous snapshot + fresh fetches → the new snapshot.

    `attempted` is the set of MPNs actually queried this run (None on
    --seed / no-fetch runs). A previously-live MPN that was ATTEMPTED and
    missed must not keep its distributor provenance — that would hide the
    miss, suppress the documented no-match exception, and republish stale
    stock/prices as if fresh. Instead it becomes provenance "carried":
    last-known numbers retained for reference, but no longer trusted as
    live anywhere downstream (the Build-it overlay only honors
    digikey/mouser provenance).

    The one thing a miss does not carry is another manufacturer's numbers.
    A row that was matched to a namesake's listing before the maker check
    existed has nothing last-known of its own, so when its fetch misses it
    goes back to the CSV's indicative price (provenance "csv-seed") and
    find_exceptions() says so.
    """
    old_parts = old.get("parts") or {}
    out_parts = {}
    for mpn in sorted(parts):
        p = parts[mpn]
        prev = old_parts.get(mpn) or {}
        hit = fetched.get(mpn)
        entry = {
            "mfr": p["mfr"],
            "desc": p["desc"],
            "sourcing": p["sourcing"],
            "seed_usd": p["seed_usd"],
            "unit_usd": p["seed_usd"],
            "provenance": "csv-seed",
            "stock": None,
            "lifecycle": None,
            "sku": dict(p["sku"]),
            "breaks": [],
            "url": None,
            "boms": p["boms"],
        }
        prev_has_data = prev.get("provenance") in ("digikey", "mouser",
                                                   "carried")
        carry = None
        provenance = None
        if hit:
            carry, provenance = hit, hit["provenance"]
        elif prev_has_data and (attempted is None or mpn not in attempted):
            # seed / no-fetch run: preserve the previous snapshot verbatim
            carry, provenance = prev, prev["provenance"]
        elif prev_has_data and not _other_maker(p["mfr"], prev.get("url")):
            # attempted and missed: keep last-known numbers, demote them
            carry, provenance = prev, "carried"
        if carry:
            entry.update({
                "unit_usd": (carry["unit_usd"] if carry.get("unit_usd")
                             is not None else p["seed_usd"]),
                "provenance": provenance,
                "stock": carry.get("stock"),
                "lifecycle": carry.get("lifecycle"),
                "breaks": carry.get("breaks") or [],
                "url": carry.get("url"),
            })
            for k in ("sku_digikey", "sku_mouser"):
                if carry.get(k):
                    entry["sku"][k.split("_")[1]] = carry[k]
            prev_sku = prev.get("sku") or {}
            if carry is prev:
                # The price, stock and link above are one listing's, and so
                # is the part number they were fetched under. The CSV's is
                # design intent and can differ from it (the same digits
                # without the distributor's house prefix, a second number
                # for the part), so it does not replace the one that
                # answered.
                src = _fetched_from(prev)
                if src and prev_sku.get(src):
                    entry["sku"][src] = prev_sku[src]
            # a distributor the CSV names no number for keeps the last one
            for k, v in prev_sku.items():
                entry["sku"].setdefault(k, v)
        out_parts[mpn] = entry
    return {
        "generated_by": "scripts/bom_pricing.py",
        "as_of": now_utc(),
        "note": note,
        "sources": {
            "csv": "docs/hardware/bom_*.csv (design intent + indicative seed prices)",
            "digikey": bool(os.environ.get("DIGIKEY_CLIENT_ID")),
            "mouser": bool(os.environ.get("MOUSER_API_KEY")),
        },
        "parts": out_parts,
    }


def find_exceptions(old, new):
    """What changed that a human should decide about."""
    exceptions = []
    old_parts = old.get("parts") or {}
    for mpn, e in (new.get("parts") or {}).items():
        if e["sourcing"] != "orderable":
            continue
        prev = old_parts.get(mpn) or {}
        live = e["provenance"] in ("digikey", "mouser")
        expected = bool(e["sku"].get("digikey") or e["sku"].get("mouser"))
        # Fires exactly on the transition out of live (an attempted fetch
        # missed a previously-matching MPN); repeats are deduped by the
        # workflow's open-issue check. The row is "carried" afterwards,
        # or back on "csv-seed" when what it held was another
        # manufacturer's listing (see assemble()).
        if (not live and expected
                and prev.get("provenance") in ("digikey", "mouser")):
            other = _other_maker(e["mfr"], prev.get("url"))
            if e["provenance"] == "carried":
                detail = (f"{mpn} ({e['desc']}) previously matched at a "
                          f"distributor but no longer does — renamed, "
                          f"delisted, or API trouble. Last-known numbers "
                          f"are retained with provenance 'carried' and no "
                          f"longer shown as live.")
            else:
                detail = (f"{mpn} ({e['desc']}) has no distributor listing "
                          f"by {e['mfr']}. The match it held was a listing "
                          f"by another manufacturer"
                          f"{f' ({other})' if other else ''}, so those "
                          f"numbers are not carried and the row is back on "
                          f"the CSV's indicative price. Either the row's "
                          f"part number is not one {e['mfr']} lists, or "
                          f"the row should name the manufacturer whose "
                          f"part is meant.")
            exceptions.append({
                "kind": "no-match", "mpn": mpn, "detail": detail})
        if live and e.get("stock") == 0:
            exceptions.append({
                "kind": "out-of-stock", "mpn": mpn,
                "detail": f"{mpn} ({e['desc']}) shows 0 stock at "
                          f"{e['provenance']}."})
        lc = (e.get("lifecycle") or "").lower()
        if live and lc and lc not in ("active", "new product", "new"):
            exceptions.append({
                "kind": "lifecycle", "mpn": mpn,
                "detail": f"{mpn} ({e['desc']}) lifecycle is "
                          f"'{e['lifecycle']}' at {e['provenance']}."})
        if (live and prev.get("provenance") in ("digikey", "mouser")
                and prev.get("unit_usd") and e.get("unit_usd")):
            moved = abs(e["unit_usd"] - prev["unit_usd"])
            delta = moved / prev["unit_usd"]
            if delta > PRICE_JUMP and moved >= PRICE_JUMP_MIN_USD:
                exceptions.append({
                    "kind": "price-jump", "mpn": mpn,
                    "detail": f"{mpn} ({e['desc']}) moved "
                              f"${prev['unit_usd']:.2f} → "
                              f"${e['unit_usd']:.2f} "
                              f"({delta * 100:.0f}%)."})
    return exceptions


def main() -> int:
    seed_only = "--seed" in sys.argv
    exc_out = None
    if "--exceptions-out" in sys.argv:
        exc_out = Path(sys.argv[sys.argv.index("--exceptions-out") + 1])

    parts = read_boms()
    old = load_existing()

    dk_id = os.environ.get("DIGIKEY_CLIENT_ID")
    dk_secret = os.environ.get("DIGIKEY_CLIENT_SECRET")
    mouser_key = os.environ.get("MOUSER_API_KEY")

    fetched = {}
    attempted = None
    if not seed_only:
        if not (dk_id and dk_secret) and not mouser_key:
            print("bom_pricing.py: no distributor credentials in the "
                  "environment — snapshot left untouched (add "
                  "DIGIKEY_CLIENT_ID/SECRET and/or MOUSER_API_KEY; see "
                  "docs/hardware/bom_pipeline.md).")
            return 0
        token = digikey_token(dk_id, dk_secret) if dk_id and dk_secret else None
        if dk_id and dk_secret and token is None and not mouser_key:
            print("bom_pricing.py: Digi-Key token request failed and no "
                  "Mouser key configured — snapshot left untouched.")
            return 1
        orderable = [m for m, p in parts.items()
                     if p["sourcing"] == "orderable"]
        attempted = set(orderable)
        print(f"bom_pricing.py: fetching {len(orderable)} orderable MPNs "
              f"(digikey={'yes' if token else 'no'}, "
              f"mouser={'yes' if mouser_key else 'no'})")
        for mpn in orderable:
            hit = (digikey_lookup(token, dk_id, mpn, parts[mpn]["mfr"])
                   if token else None)
            if not hit and mouser_key:
                hit = mouser_lookup(mouser_key, mpn)
            if hit:
                fetched[mpn] = hit
            time.sleep(0.35)  # polite pacing — both APIs allow far more
        prev_live = sum(1 for p in (old.get("parts") or {}).values()
                        if p.get("provenance") in ("digikey", "mouser"))
        if not fetched and prev_live:
            # Zero matches across the board is an API/auth outage, not
            # fifty simultaneous delistings — don't demote the world.
            print(f"bom_pricing.py: fetch matched nothing while the "
                  f"previous snapshot holds {prev_live} live parts — "
                  f"treating as an outage; snapshot left untouched.")
            return 1

    note = ("Offline seed from the BOM CSVs — prices are the CSVs' "
            "indicative values until distributor credentials are configured."
            if seed_only or not fetched else
            "Nightly distributor snapshot; provenance marks which rows are "
            "distributor-verified vs csv-seed.")
    new = assemble(parts, old, fetched, note, attempted)

    exceptions = find_exceptions(old, new) if not seed_only else []
    if exc_out:
        exc_out.write_text(json.dumps(exceptions, indent=1) + "\n")
    for e in exceptions:
        print(f"  EXCEPTION [{e['kind']}] {e['detail']}")

    OUT.write_text(json.dumps(new, indent=1, ensure_ascii=False) + "\n")
    live = sum(1 for p in new["parts"].values()
               if p["provenance"] in ("digikey", "mouser"))
    print(f"OK: {len(new['parts'])} parts ({live} distributor-verified, "
          f"{len(exceptions)} exception(s)) → {OUT.relative_to(REPO)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
