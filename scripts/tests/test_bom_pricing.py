#!/usr/bin/env python3
"""scripts/tests/test_bom_pricing.py — the pricing engine's contract, pinned.

The nightly supply-chain pipeline only earns "no humans managing it" if its
edge cases are locked down: a distributor miss must demote (never silently
republish stale data as live), a seed run must never destroy fetched
history, a recovery must go quiet, and every exception kind must fire when
— and only when — its condition holds. These tests run in Repo Lints on
every PR, so the contract can't regress unnoticed.

Run:  python3 scripts/tests/test_bom_pricing.py
CI:   .github/workflows/lint.yml (Repo Lints)
"""
import contextlib
import importlib.util
import io
import json
import os
import tempfile
import unittest
import urllib.parse
from pathlib import Path
from unittest import mock

REPO = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    "bom_pricing", REPO / "scripts/bom_pricing.py")
bp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bp)


def part(mpn="MR60BHA2", **over):
    base = {"mfr": "Seeed Studio", "desc": "kit", "sourcing": "orderable",
            "seed_usd": 24.9, "sku": {"digikey": "X-ND"}, "boms": ["bom_canary_sense.csv"]}
    base.update(over)
    return {mpn: base}


def snapshot(provenance="digikey", unit=23.5, stock=100, lifecycle="Active"):
    return {"parts": {"MR60BHA2": {
        "provenance": provenance, "unit_usd": unit, "stock": stock,
        "lifecycle": lifecycle, "sku": {"digikey": "X-ND"},
        "breaks": [], "url": "u"}}}


HIT = {"provenance": "digikey", "unit_usd": 23.9, "stock": 50,
       "lifecycle": "Active", "sku_digikey": "X-ND", "breaks": [], "url": "u"}


class CarryDemote(unittest.TestCase):
    """An attempted fetch miss must demote, fire once, and recover quietly."""

    def test_attempted_miss_demotes_and_fires_no_match(self):
        old = snapshot()
        new = bp.assemble(part(), old, {}, "n", attempted={"MR60BHA2"})
        e = new["parts"]["MR60BHA2"]
        self.assertEqual(e["provenance"], "carried")
        self.assertEqual(e["unit_usd"], 23.5)  # last-known retained
        kinds = [x["kind"] for x in bp.find_exceptions(old, new)]
        self.assertEqual(kinds, ["no-match"])

    def test_repeat_miss_stays_carried_no_refire(self):
        old = snapshot("carried")
        new = bp.assemble(part(), old, {}, "n", attempted={"MR60BHA2"})
        self.assertEqual(new["parts"]["MR60BHA2"]["provenance"], "carried")
        self.assertEqual(bp.find_exceptions(old, new), [])

    def test_seed_preserves_live_and_carried_verbatim(self):
        for prov in ("digikey", "carried"):
            new = bp.assemble(part(), snapshot(prov), {}, "n", attempted=None)
            self.assertEqual(new["parts"]["MR60BHA2"]["provenance"], prov)

    def test_recovery_returns_live_silently(self):
        old = snapshot("carried")
        new = bp.assemble(part(), old, {"MR60BHA2": HIT}, "n",
                          attempted={"MR60BHA2"})
        self.assertEqual(new["parts"]["MR60BHA2"]["provenance"], "digikey")
        self.assertEqual(bp.find_exceptions(old, new), [])

    def test_never_seen_part_seeds_quietly(self):
        new = bp.assemble(part(), {}, {}, "n", attempted={"MR60BHA2"})
        self.assertEqual(new["parts"]["MR60BHA2"]["provenance"], "csv-seed")
        self.assertEqual(bp.find_exceptions({}, new), [])


class ExceptionKinds(unittest.TestCase):
    def test_out_of_stock_fires_on_live_zero(self):
        old = snapshot()
        hit = dict(HIT, stock=0)
        new = bp.assemble(part(), old, {"MR60BHA2": hit}, "n",
                          attempted={"MR60BHA2"})
        kinds = [x["kind"] for x in bp.find_exceptions(old, new)]
        self.assertIn("out-of-stock", kinds)

    def test_price_jump_fires_over_15pct_only(self):
        old = snapshot(unit=20.0)
        calm = bp.assemble(part(), old, {"MR60BHA2": dict(HIT, unit_usd=22.0)},
                           "n", attempted={"MR60BHA2"})
        self.assertEqual([x["kind"] for x in bp.find_exceptions(old, calm)], [])
        spike = bp.assemble(part(), old, {"MR60BHA2": dict(HIT, unit_usd=24.0)},
                            "n", attempted={"MR60BHA2"})
        self.assertIn("price-jump",
                      [x["kind"] for x in bp.find_exceptions(old, spike)])

    def test_price_jump_needs_real_money_not_just_percent(self):
        # A $0.02 passive doubling to $0.04 is 100% but $0.02 — never an
        # exception. The noise floor keeps the queue meaningful.
        old = snapshot(unit=0.02)
        doubled = bp.assemble(part(), old,
                              {"MR60BHA2": dict(HIT, unit_usd=0.04)},
                              "n", attempted={"MR60BHA2"})
        self.assertEqual(
            [x["kind"] for x in bp.find_exceptions(old, doubled)], [])

    def test_lifecycle_fires_on_nrnd(self):
        old = snapshot()
        hit = dict(HIT, lifecycle="Not For New Designs")
        new = bp.assemble(part(), old, {"MR60BHA2": hit}, "n",
                          attempted={"MR60BHA2"})
        self.assertIn("lifecycle",
                      [x["kind"] for x in bp.find_exceptions(old, new)])

    def test_generic_parts_never_flag(self):
        p = part(sourcing="generic")
        old = snapshot()
        new = bp.assemble(p, old, {}, "n", attempted={"MR60BHA2"})
        self.assertEqual(bp.find_exceptions(old, new), [])


class GenericDetection(unittest.TestCase):
    def test_rules(self):
        self.assertTrue(bp.is_generic("Generic", "USB-C-DATA-1M"))
        self.assertTrue(bp.is_generic("SecuraCV", "canary_wap_enclosure.scad"))
        self.assertTrue(bp.is_generic("Seeed/Generic", "A / B"))  # spaced MPN
        self.assertFalse(bp.is_generic("Seeed Studio", "MR60BHA2"))
        self.assertFalse(bp.is_generic("Littelfuse", "59140-1-S-02-A"))


class RealData(unittest.TestCase):
    """The committed CSVs and snapshot stay coherent with the engine."""

    def test_read_boms_covers_all_csvs(self):
        parts = bp.read_boms()
        self.assertGreater(len(parts), 50)
        self.assertIn("MR60BHA2", parts)
        self.assertEqual(parts["MR60BHA2"]["sourcing"], "orderable")
        self.assertEqual(parts["USB-C-DATA-1M"]["sourcing"], "generic")
        self.assertTrue(all(m.strip() for m in parts))

class ProductUrlSafety(unittest.TestCase):
    """A fetched product URL becomes an href. Only https at that distributor.

    This is the one field that crosses from a third-party response into
    something a visitor clicks, so the check lives at the fetch boundary and
    a rejection is always "no link", never a broken or hostile one.
    """

    def test_accepts_distributor_https(self):
        for src, url in (
                ("digikey", "https://www.digikey.com/en/products/detail/x"),
                ("digikey", "https://digikey.com/short"),
                ("mouser", "https://www.mouser.com/ProductDetail/x"),
        ):
            self.assertEqual(bp.safe_product_url(url, src), url)

    def test_joins_root_relative_path(self):
        self.assertEqual(
            bp.safe_product_url("/en/products/detail/x", "digikey"),
            "https://www.digikey.com/en/products/detail/x")

    def test_rejects_hostile_and_malformed(self):
        for src, url in (
                ("digikey", "javascript:alert(1)"),
                ("digikey", "http://www.digikey.com/x"),      # not https
                ("digikey", "https://evil.example/x"),         # wrong host
                ("digikey", "https://notdigikey.com/x"),       # suffix trick
                ("digikey", "https://digikey.com.evil.io/x"),  # subdomain trick
                ("digikey", "//evil.example/x"),               # protocol-rel
                ("digikey", "https://user@digikey.com/x"),     # userinfo
                ("digikey", "https://evil.example@digikey.com/x"),
                ("digikey", "https://www.mouser.com/x"),       # wrong source
                ("mouser", "https://www.digikey.com/x"),
                ("digikey", ""),
                ("digikey", "   "),
                ("digikey", None),
                ("digikey", 42),
                ("bogus-src", "https://www.digikey.com/x"),
        ):
            self.assertIsNone(bp.safe_product_url(url, src),
                              f"{src} accepted {url!r}")

    def test_rejects_urls_python_and_a_browser_parse_differently(self):
        """The parser-differential class, refused rather than modeled.

        urlsplit reports the host of `https://evil.example\\@digikey.com/x`
        as digikey.com (backslash is an ordinary character, so the authority
        runs to the last "@"); a browser normalizes the backslash to "/" and
        navigates to evil.example. Validating with one parser and publishing
        the raw string for the other is the bug, so any character the two can
        disagree about disqualifies the URL outright.
        """
        for url in ("https://evil.example\\@digikey.com/x",
                    "https://evil.example\\.digikey.com/x",
                    "https://digikey.com\\@evil.example/x",
                    "https://digikey.com/x\twith-tab",
                    "https://digikey.com/x\nwith-newline",
                    "https://digikey.com/x\rwith-cr",
                    "https://digikey.com/x with-space"):
            self.assertIsNone(bp.safe_product_url(url, "digikey"),
                              f"accepted {url!r}")
        # Pin the differential itself, so a future stdlib change is visible.
        self.assertEqual(
            urllib.parse.urlsplit("https://evil.example\\@digikey.com/x").hostname,
            "digikey.com", "urlsplit stopped disagreeing — recheck this rule")

    def test_lookup_drops_a_hostile_url_from_the_snapshot(self):
        """The parser must sanitize, not just the helper — pinned end to end."""
        res = {"Products": [{
            "ManufacturerProductNumber": "MR60BHA2",
            "ProductUrl": "javascript:alert(1)",
            "QuantityAvailable": 5,
            "ProductStatus": {"Status": "Active"},
            "ProductVariations": [{
                "DigiKeyProductNumber": "X-ND",
                "MinimumOrderQuantity": 1,
                "StandardPricing": [{"BreakQuantity": 1, "UnitPrice": 23.9}],
            }],
        }]}
        hit = bp._parse_digikey(res, "MR60BHA2")
        self.assertIsNone(hit["url"])
        self.assertEqual(hit["unit_usd"], 23.9)  # the rest still lands


# ── whose listing is it? ─────────────────────────────────────────────────
# The row these tests are built on is real: Q1 of the WAP's BOM names onsemi
# and the part number 2N7002, and for a while the snapshot priced it from
# Diotec's 2N7002, the first exact part number Digi-Key's search returned.
Q1_ROW = {"mfr": "onsemi",
          "desc": "N-channel MOSFET (only needed for MAGNETIC buzzers)",
          "sourcing": "orderable", "seed_usd": 0.10,
          "sku": {"mouser": "512-2N7002LT1G", "digikey": "2N7002LT1GOSCT-ND",
                  "lcsc": "C8545"},
          "boms": ["bom_canary_wap.csv"]}


def dk_url(maker, mpn="2N7002", ident="13163336"):
    """A Digi-Key product URL in the shape every committed row has."""
    return f"https://www.digikey.com/en/products/detail/{maker}/{mpn}/{ident}"


def dk_product(maker, mpn="2N7002", unit=0.16, sku="4878-2N7002CT-ND",
               stock=185514, url=None):
    """One product of a Digi-Key keyword-search response."""
    return {
        "ManufacturerProductNumber": mpn,
        "ProductUrl": dk_url(maker, mpn) if url is None else url,
        "QuantityAvailable": stock,
        "ProductStatus": {"Status": "Active"},
        "ProductVariations": [{
            "DigiKeyProductNumber": sku,
            "MinimumOrderQuantity": 1,
            "StandardPricing": [{"BreakQuantity": 1, "UnitPrice": unit}],
        }],
    }


def held(maker, provenance="digikey", unit=0.16):
    """A previous snapshot whose 2N7002 row holds `maker`'s listing."""
    return {"parts": {"2N7002": {
        "provenance": provenance, "unit_usd": unit, "stock": 185514,
        "lifecycle": "Active",
        "sku": {"mouser": "512-2N7002LT1G", "digikey": "4878-2N7002CT-ND",
                "lcsc": "C8545"},
        "breaks": [{"qty": 1, "usd": unit}], "url": dk_url(maker)}}}


def parse_quietly(res, mpn, mfr=None):
    """(_parse_digikey's result, what it printed)."""
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        hit = bp._parse_digikey(res, mpn, mfr)
    return hit, out.getvalue()


class MakerMatch(unittest.TestCase):
    """A match is the row's part number at the row's manufacturer."""

    def test_agrees_with_every_way_the_snapshot_spells_a_house(self):
        # Each pair is a committed row: the CSV's name, Digi-Key's URL name.
        for row, listing in (
                ("Seeed Studio", "seeed-technology-co-ltd"),
                ("Hammond", "hammond-manufacturing"),
                ("onsemi", "onsemi"),
                ("Littelfuse", "littelfuse-inc"),
                ("Diodes Inc", "diodes-incorporated"),
                ("Omron", "aratas-formerly-omron-components"),
                ("Yageo", "yageo"),
                ("Samsung", "samsung-electro-mechanics"),
                ("CUI Devices", "same-sky-formerly-cui-devices"),
                ("Espressif", "espressif-systems"),
                ("Bivar", "bivar-inc"),
        ):
            self.assertTrue(bp.mfr_agrees(row, listing), f"{row} / {listing}")

    def test_two_houses_disagree(self):
        for row, listing in (
                ("onsemi", "diotec-semiconductor"),
                ("Yageo", "vishay-dale"),
                ("Samsung", "murata-electronics"),
                ("Littelfuse", "standex-meder-electronics"),
        ):
            self.assertFalse(bp.mfr_agrees(row, listing), f"{row} / {listing}")

    def test_a_word_every_house_uses_is_not_evidence(self):
        # Sharing "Semiconductor", "Electronics" or "Inc" says nothing.
        for row, listing in (
                ("Rohm Semiconductor", "diotec-semiconductor"),
                ("Murata Electronics", "panasonic-electronic-components"),
                ("Acme Devices Inc", "other-devices-inc"),
        ):
            self.assertFalse(bp.mfr_agrees(row, listing), f"{row} / {listing}")

    def test_a_name_with_no_telling_word_turns_nothing_away(self):
        # Wrongly "different" costs a correct row its live numbers, so a name
        # that cannot be read is no evidence at all.
        for row, listing in (
                ("", "diotec-semiconductor"),
                (None, "diotec-semiconductor"),
                ("TI", "texas-instruments"),            # two letters
                ("onsemi", ""),
                ("onsemi", None),
                ("onsemi", "on-semiconductor"),         # "on" + a filler word
                ("Semiconductor Components", "diotec-semiconductor"),
        ):
            self.assertTrue(bp.mfr_agrees(row, listing), f"{row} / {listing}")

    def test_a_row_that_allows_a_generic_part_takes_any_maker(self):
        self.assertTrue(
            bp.mfr_agrees("Seeed/Generic", "adafruit-industries-llc"))
        self.assertTrue(bp.mfr_agrees("Generic", "diotec-semiconductor"))

    def test_names_run_together_still_meet(self):
        # Looked for in the other name with its separators removed, in both
        # directions: the short spelling inside the long one, whichever side
        # wrote the long one.
        for row, listing in (
                ("ON Semi", "onsemi"),
                ("STMicro", "stmicroelectronics"),
                ("ST Microelectronics", "stmicroelectronics"),
                ("ROHMSemiconductor", "rohm"),
                ("NXPSemiconductors", "nxp-usa-inc"),
        ):
            self.assertTrue(bp.mfr_agrees(row, listing), f"{row} / {listing}")

    def test_an_accent_neither_splits_a_name_nor_hides_it(self):
        self.assertTrue(bp.mfr_agrees("Würth Elektronik", "wurth-elektronik"))
        self.assertTrue(bp.mfr_agrees("WURTH", "würth-elektronik"))
        # Unfolded, "Röhm" is the letters r and hm: no telling word, and so
        # no evidence against Diotec's listing.
        self.assertEqual(bp._mfr_words("Röhm Semiconductor"), {"rohm"})
        self.assertFalse(
            bp.mfr_agrees("Röhm Semiconductor", "diotec-semiconductor"))
        self.assertTrue(
            bp.mfr_agrees("Röhm Semiconductor", "rohm-semiconductor"))

    def test_the_maker_is_read_from_the_product_url(self):
        self.assertEqual(bp._digikey_maker(dk_url("diotec-semiconductor")),
                         "diotec-semiconductor")
        self.assertEqual(
            bp._digikey_maker("https://www.digikey.com/en/products/detail/"
                              "onsemi/1N4148/458603?s=N4IgTCBcDa"), "onsemi")
        for url in (None, "", 7, "https://www.digikey.com/short",
                    "https://www.digikey.com/en/products/detail/onsemi",
                    "https://www.mouser.com/ProductDetail/onsemi/2N7002"):
            self.assertIsNone(bp._digikey_maker(url), repr(url))

    def test_other_maker_names_the_house_only_when_it_is_another(self):
        diotec = dk_url("diotec-semiconductor")
        self.assertEqual(bp._other_maker("onsemi", diotec),
                         "diotec-semiconductor")
        self.assertIsNone(bp._other_maker("onsemi", dk_url("onsemi")))
        self.assertIsNone(bp._other_maker("Diotec", diotec))
        self.assertIsNone(bp._other_maker("onsemi", None))
        self.assertIsNone(bp._other_maker(None, diotec))
        self.assertIsNone(bp._other_maker("", diotec))

    def test_a_listing_by_another_maker_is_passed_over(self):
        res = {"Products": [dk_product("diotec-semiconductor")]}
        hit, said = parse_quietly(res, "2N7002", "onsemi")
        self.assertIsNone(hit)
        self.assertIn("passed over Digi-Key's listing by "
                      "'diotec-semiconductor'", said)
        self.assertIn("'onsemi'", said)

    def test_the_rows_own_listing_wins_below_a_namesake(self):
        res = {"Products": [
            dk_product("diotec-semiconductor"),
            dk_product("onsemi", unit=0.21, sku="2N7002FSCT-ND", stock=42),
        ]}
        hit, said = parse_quietly(res, "2N7002", "onsemi")
        self.assertEqual(hit["unit_usd"], 0.21)
        self.assertEqual(hit["sku_digikey"], "2N7002FSCT-ND")
        self.assertEqual(hit["stock"], 42)
        self.assertEqual(hit["url"], dk_url("onsemi"))
        self.assertIn("diotec-semiconductor", said)

    def test_the_rows_own_listing_is_taken_without_comment(self):
        res = {"Products": [dk_product("onsemi", unit=0.21)]}
        hit, said = parse_quietly(res, "2N7002", "onsemi")
        self.assertEqual(hit["unit_usd"], 0.21)
        self.assertEqual(said, "")

    def test_with_no_manufacturer_the_first_exact_part_number_matches(self):
        # The parser as it was: callers that name no manufacturer are not
        # second-guessed.
        res = {"Products": [dk_product("diotec-semiconductor")]}
        hit, said = parse_quietly(res, "2N7002")
        self.assertEqual(hit["unit_usd"], 0.16)
        self.assertEqual(said, "")

    def test_a_listing_whose_link_cannot_be_read_is_still_a_match(self):
        # No link, no evidence of another house. The row lands without one.
        for url in ("javascript:alert(1)", "https://www.digikey.com/short",
                    "https://evil.example/en/products/detail/"
                    "diotec-semiconductor/2N7002/1"):
            res = {"Products": [dk_product("diotec-semiconductor", url=url)]}
            hit, said = parse_quietly(res, "2N7002", "onsemi")
            self.assertIsNotNone(hit, url)
            self.assertEqual(said, "", url)
        self.assertIsNone(hit["url"])   # the hostile one never becomes a link

    def test_another_part_number_is_not_rescued_by_the_right_maker(self):
        res = {"Products": [dk_product("onsemi", mpn="2N7002LT1G")]}
        hit, _ = parse_quietly(res, "2N7002", "onsemi")
        self.assertIsNone(hit)


class NightlyRun(unittest.TestCase):
    """What a fetch run does with a row that held a namesake's listing."""

    def miss(self, old):
        """A run that attempted 2N7002 and matched nothing for it."""
        return bp.assemble({"2N7002": Q1_ROW}, old, {}, "n",
                           attempted={"2N7002"})

    def test_another_makers_numbers_are_not_carried(self):
        e = self.miss(held("diotec-semiconductor"))["parts"]["2N7002"]
        self.assertEqual(e["provenance"], "csv-seed")
        self.assertEqual(e["unit_usd"], 0.10)       # the CSV's own figure
        self.assertIsNone(e["stock"])
        self.assertIsNone(e["lifecycle"])
        self.assertIsNone(e["url"])
        self.assertEqual(e["breaks"], [])
        # …and the SKUs are the CSV's again, not the namesake's.
        self.assertEqual(e["sku"], Q1_ROW["sku"])

    def test_dropping_them_raises_no_match_once_and_says_why(self):
        old = held("diotec-semiconductor")
        new = self.miss(old)
        found = bp.find_exceptions(old, new)
        self.assertEqual([x["kind"] for x in found], ["no-match"])
        self.assertEqual(found[0]["mpn"], "2N7002")
        detail = found[0]["detail"]
        self.assertIn("another manufacturer (diotec-semiconductor)", detail)
        self.assertIn("by onsemi", detail)
        self.assertNotIn("carried' and", detail)
        # The night after, the row is already on the CSV price: silence.
        self.assertEqual(bp.find_exceptions(new, self.miss(new)), [])

    def test_the_rows_own_numbers_are_still_carried(self):
        old = held("onsemi")
        new = self.miss(old)
        e = new["parts"]["2N7002"]
        self.assertEqual(e["provenance"], "carried")
        self.assertEqual(e["unit_usd"], 0.16)
        self.assertEqual(e["url"], dk_url("onsemi"))
        found = bp.find_exceptions(old, new)
        self.assertEqual([x["kind"] for x in found], ["no-match"])
        self.assertIn("provenance 'carried'", found[0]["detail"])

    def test_a_carried_namesake_drops_without_a_second_exception(self):
        # The transition out of live already raised its issue.
        old = held("diotec-semiconductor", provenance="carried")
        new = self.miss(old)
        self.assertEqual(new["parts"]["2N7002"]["provenance"], "csv-seed")
        self.assertEqual(bp.find_exceptions(old, new), [])

    def test_a_seed_run_changes_nothing(self):
        # --seed is offline and non-destructive: it never decides a match.
        old = held("diotec-semiconductor")
        new = bp.assemble({"2N7002": Q1_ROW}, old, {}, "n", attempted=None)
        e = new["parts"]["2N7002"]
        self.assertEqual(e["provenance"], "digikey")
        self.assertEqual(e["unit_usd"], 0.16)
        self.assertEqual(e["url"], dk_url("diotec-semiconductor"))
        # Nothing includes the part number: the row still names the
        # listing its price, stock and link are that of.
        self.assertEqual(e["sku"], old["parts"]["2N7002"]["sku"])

    def test_a_fresh_hit_replaces_the_namesake_quietly(self):
        old = held("diotec-semiconductor")
        hit, _ = parse_quietly(
            {"Products": [dk_product("onsemi", unit=0.21,
                                     sku="2N7002FSCT-ND")]},
            "2N7002", "onsemi")
        new = bp.assemble({"2N7002": Q1_ROW}, old, {"2N7002": hit}, "n",
                          attempted={"2N7002"})
        e = new["parts"]["2N7002"]
        self.assertEqual(e["provenance"], "digikey")
        self.assertEqual(e["unit_usd"], 0.21)
        self.assertEqual(e["sku"]["digikey"], "2N7002FSCT-ND")
        self.assertEqual(bp.find_exceptions(old, new), [])

    def run_main(self, responses, old):
        """main() against canned Digi-Key responses.

        Returns (exit code, the snapshot written, the exceptions written,
        what the run printed). Nothing leaves the process: the token and the
        searches are answered from `responses`, keyed by the keyword asked.
        """
        asked = []

        def fake_http_json(url, data=None, headers=None, form=False,
                           timeout=20, label="request"):
            if url == bp.DK_TOKEN_URL:
                return {"access_token": "t"}
            self.assertEqual(url, bp.DK_SEARCH_URL)
            asked.append(data["Keywords"])
            return responses.get(data["Keywords"])

        parts = {"2N7002": dict(Q1_ROW),
                 "1N4148": dict(Q1_ROW, desc="diode", seed_usd=0.05,
                                sku={"digikey": "1N4148FS-ND"})}
        with tempfile.TemporaryDirectory() as tmp:
            out, exc = Path(tmp) / "pricing.json", Path(tmp) / "exc.json"
            said = io.StringIO()
            env = {"DIGIKEY_CLIENT_ID": "id", "DIGIKEY_CLIENT_SECRET": "s"}
            with mock.patch.object(bp, "http_json", fake_http_json), \
                    mock.patch.object(bp, "read_boms", lambda: parts), \
                    mock.patch.object(bp, "load_existing", lambda: old), \
                    mock.patch.object(bp, "OUT", out), \
                    mock.patch.object(bp, "REPO", Path(tmp)), \
                    mock.patch.object(bp.time, "sleep", lambda s: None), \
                    mock.patch.object(bp.sys, "argv",
                                      ["bom_pricing.py", "--exceptions-out",
                                       str(exc)]), \
                    mock.patch.dict(os.environ, env, clear=False), \
                    contextlib.redirect_stdout(said):
                os.environ.pop("MOUSER_API_KEY", None)
                code = bp.main()
            self.assertEqual(sorted(asked), ["1N4148", "2N7002"])
            return (code, json.loads(out.read_text()),
                    json.loads(exc.read_text()), said.getvalue())

    def test_main_hands_each_rows_manufacturer_to_the_lookup(self):
        """End to end: the unit tests above hold only if main() passes it."""
        responses = {
            "2N7002": {"Products": [dk_product("diotec-semiconductor")]},
            "1N4148": {"Products": [dk_product(
                "onsemi", mpn="1N4148", unit=0.1, sku="1N4148FS-ND")]},
        }
        old = held("diotec-semiconductor")
        code, snap, exceptions, said = self.run_main(responses, old)
        self.assertEqual(code, 0)
        q1 = snap["parts"]["2N7002"]
        self.assertEqual(q1["provenance"], "csv-seed")
        self.assertEqual(q1["unit_usd"], 0.10)
        self.assertEqual(q1["sku"]["digikey"], "2N7002LT1GOSCT-ND")
        self.assertEqual(snap["parts"]["1N4148"]["provenance"], "digikey")
        self.assertEqual([(x["kind"], x["mpn"]) for x in exceptions],
                         [("no-match", "2N7002")])
        self.assertIn("2N7002: passed over Digi-Key's listing by "
                      "'diotec-semiconductor'", said)

    def test_main_takes_the_rows_own_listing_when_the_search_has_it(self):
        responses = {
            "2N7002": {"Products": [
                dk_product("diotec-semiconductor"),
                dk_product("onsemi", unit=0.21, sku="2N7002FSCT-ND")]},
            "1N4148": {"Products": [dk_product(
                "onsemi", mpn="1N4148", unit=0.1, sku="1N4148FS-ND")]},
        }
        code, snap, exceptions, _ = self.run_main(
            responses, held("diotec-semiconductor"))
        self.assertEqual(code, 0)
        q1 = snap["parts"]["2N7002"]
        self.assertEqual((q1["provenance"], q1["unit_usd"]),
                         ("digikey", 0.21))
        self.assertEqual(q1["url"], dk_url("onsemi"))
        self.assertEqual(exceptions, [])


class CarriedPartNumbers(unittest.TestCase):
    """A row carried from the previous snapshot keeps the part number its
    numbers were fetched under.

    The CSV's distributor number is design intent; a hit records the number
    of the listing that answered, and the two can differ (the same digits
    under the distributor's house prefix, a second number for the part,
    another maker's part). A row that is carried used to take the CSV's
    number back while keeping the listing's price, stock and link, so a
    `--seed` run rewrote those rows and a missed fetch left a last-known
    price under a number it was never fetched under."""

    MPN = "102010469"
    DK = "https://www.digikey.com/en/products/detail/seeed-technology-co-ltd/102010469/13168642"
    MO = "https://www.mouser.com/ProductDetail/Seeed-Studio/102010469"

    def row(self, **sku):
        base = {"digikey": "102010469-ND", "mouser": "713-102010469",
                "lcsc": "C2000"}
        base.update(sku)
        return {self.MPN: {
            "mfr": "Seeed Studio", "desc": "module", "sourcing": "orderable",
            "seed_usd": 5.0, "sku": base, "boms": ["bom_canary_wap.csv"]}}

    def old(self, provenance="digikey", url=None, **sku):
        held_sku = {"digikey": "1597-102010469-ND", "mouser": "713-102010469",
                    "lcsc": "C1000"}
        held_sku.update(sku)
        return {"parts": {self.MPN: {
            "provenance": provenance, "unit_usd": 4.2, "stock": 31,
            "lifecycle": "Active", "sku": held_sku,
            "breaks": [{"qty": 1, "usd": 4.2}],
            "url": self.DK if url is None else url}}}

    def sku(self, old, fetched=None, attempted=None):
        new = bp.assemble(self.row(), old, fetched or {}, "n",
                          attempted=attempted)
        return new["parts"][self.MPN]

    def test_a_seed_run_keeps_the_number_of_the_listing_that_answered(self):
        e = self.sku(self.old())
        self.assertEqual(e["provenance"], "digikey")
        self.assertEqual(e["sku"]["digikey"], "1597-102010469-ND")
        self.assertEqual((e["unit_usd"], e["stock"], e["url"]),
                         (4.2, 31, self.DK))

    def test_a_missed_fetch_that_carries_keeps_it_too(self):
        e = self.sku(self.old(), attempted={self.MPN})
        self.assertEqual(e["provenance"], "carried")
        self.assertEqual(e["sku"]["digikey"], "1597-102010469-ND")

    def test_the_csv_still_decides_the_distributors_nobody_fetched(self):
        # The numbers came from Digi-Key. Mouser's and LCSC's part numbers
        # in the snapshot are the CSV's own, so an edit to the CSV shows.
        e = self.sku(self.old())
        self.assertEqual(e["sku"]["lcsc"], "C2000")
        e = bp.assemble(self.row(mouser="713-NEW"), self.old(), {}, "n",
                        attempted=None)["parts"][self.MPN]
        self.assertEqual(e["sku"]["mouser"], "713-NEW")
        self.assertEqual(e["sku"]["digikey"], "1597-102010469-ND")

    def test_a_row_fetched_from_mouser_keeps_mousers_number(self):
        old = self.old("mouser", url=self.MO, mouser="713-102010469-R",
                       digikey="OLD-ND")
        e = self.sku(old)
        self.assertEqual(e["sku"]["mouser"], "713-102010469-R")
        # ...and Digi-Key's, which answered nothing, is the CSV's.
        self.assertEqual(e["sku"]["digikey"], "102010469-ND")

    def test_a_carried_row_is_read_by_the_link_it_kept(self):
        # "carried" does not say which distributor the numbers came from;
        # the product link does.
        for url, kept, value in ((self.DK, "digikey", "1597-102010469-ND"),
                                 (self.MO, "mouser", "713-102010469-R")):
            old = self.old("carried", url=url, mouser="713-102010469-R")
            for attempted in (None, {self.MPN}):
                e = self.sku(old, attempted=attempted)
                self.assertEqual(e["provenance"], "carried")
                self.assertEqual(e["sku"][kept], value, (url, attempted))

    def test_a_carried_row_with_no_link_it_can_read_follows_the_csv(self):
        for url in (None, "", "https://example.com/x",
                    "/en/products/detail/seeed/102010469/1",
                    "http://www.digikey.com/en/products/detail/x/y/1",
                    "https://evil.example\\@digikey.com/x"):
            old = self.old("carried")
            old["parts"][self.MPN]["url"] = url
            e = self.sku(old)
            self.assertEqual(e["sku"]["digikey"], "102010469-ND", url)

    def test_a_number_the_snapshot_lacks_is_not_invented(self):
        old = self.old()
        del old["parts"][self.MPN]["sku"]["digikey"]
        e = self.sku(old)
        self.assertEqual(e["sku"]["digikey"], "102010469-ND")

    def test_a_hit_names_its_own_listing_as_before(self):
        hit = {"provenance": "digikey", "unit_usd": 4.4, "stock": 9,
               "lifecycle": "Active", "sku_digikey": "1597-NEW-ND",
               "breaks": [], "url": self.DK}
        e = self.sku(self.old(), fetched={self.MPN: hit},
                     attempted={self.MPN})
        self.assertEqual(e["sku"]["digikey"], "1597-NEW-ND")
        self.assertEqual(e["sku"]["mouser"], "713-102010469")

    def test_a_row_with_nothing_fetched_is_the_csvs(self):
        old = self.old("csv-seed")
        e = self.sku(old)
        self.assertEqual(e["provenance"], "csv-seed")
        self.assertEqual(e["sku"]["digikey"], "102010469-ND")

    def test_a_seed_run_over_the_committed_files_keeps_every_fetched_number(self):
        # The committed CSVs and snapshot, as `--seed` reads them. A row a
        # distributor answered keeps that distributor's part number.
        old = json.loads(bp.OUT.read_text(encoding="utf-8"))
        new = bp.assemble(bp.read_boms(), old, {}, "n", attempted=None)
        for mpn, e in new["parts"].items():
            prev = old["parts"].get(mpn) or {}
            src = prev.get("provenance")
            held_number = (prev.get("sku") or {}).get(src)
            if src in ("digikey", "mouser") and held_number:
                self.assertEqual(e["sku"][src], held_number, mpn)


class SnapshotSchema(unittest.TestCase):

    def test_every_digikey_row_names_its_maker_in_its_link(self):
        """The shape the maker check reads, held on the committed data.

        mfr_agrees() is generous when a link names no maker, so a change in
        Digi-Key's URL shape would switch the check off without a sound.
        The nightly snapshot lands through a PR that runs this test.
        """
        snap = json.loads((REPO / "docs/hardware/pricing.json").read_text())
        rows = {mpn: e for mpn, e in snap["parts"].items()
                if e["provenance"] == "digikey"}
        self.assertGreater(len(rows), 20)
        for mpn, e in rows.items():
            self.assertTrue(bp._digikey_maker(e["url"]),
                            f"{mpn}: no maker in {e['url']!r}")

    def test_committed_snapshot_schema(self):
        snap = json.loads((REPO / "docs/hardware/pricing.json").read_text())
        self.assertEqual(snap["generated_by"], "scripts/bom_pricing.py")
        self.assertIn("as_of", snap)
        for mpn, e in snap["parts"].items():
            for key in ("mfr", "desc", "sourcing", "seed_usd", "unit_usd",
                        "provenance", "stock", "lifecycle", "sku", "breaks",
                        "url", "boms"):
                self.assertIn(key, e, f"{mpn} missing {key}")
            self.assertIn(e["sourcing"], ("orderable", "generic"))
            self.assertIn(e["provenance"],
                          ("digikey", "mouser", "carried", "csv-seed"))
            self.assertTrue(e["boms"], f"{mpn} belongs to no BOM")


if __name__ == "__main__":
    unittest.main(verbosity=1)
