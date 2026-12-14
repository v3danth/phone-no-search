"""Compile the offline lookup data into one read-only SQLite file for the server.

The Rust API server (server/) answers from this file and never reads the CSVs.
The India answer depends only on a number's first five national digits (every
table is keyed by a 4- or 5-digit prefix), so this runs the Python ranking
logic once per block and stores the encoded result. The server then copies
bytes; it never ranks history per request. libphonenumber's English geocoder,
carrier and region-name data are exported alongside, so the server gives the
same location and carrier text as `phonenumbers` without bundling Python.

    .venv/bin/python -m scripts.build_db            # writes data/phonelookup.db
    .venv/bin/python -m scripts.build_db --out /tmp/x.db
"""

from __future__ import annotations

import argparse
import json
import logging
import os
import sqlite3
import sys
import time
import urllib.request
from collections.abc import Iterator
from pathlib import Path

import phonenumbers
from phonenumbers import geocoder
from phonenumbers import phonenumberutil as pu
from phonenumbers import prefix as pn_prefix
from phonenumbers.carrierdata import CARRIER_DATA, CARRIER_LONGEST_PREFIX
from phonenumbers.geodata import GEOCODE_DATA, GEOCODE_LONGEST_PREFIX
from phonenumbers.geodata.locale import LOCALE_DATA

from phonelookup import constants as c
from phonelookup import history, tables
from phonelookup.india import india_overrides, unallocated_note

logger = logging.getLogger("build_db")

# The Rust server validates and formats with libphonenumber's own metadata
# file from the release the Python package is built from, so both read the
# same rules. Fetched once per version and kept beside the data.
METADATA_URL = ("https://raw.githubusercontent.com/google/libphonenumber/"
                "v{version}/resources/PhoneNumberMetadata.xml")
METADATA_DIR = c.DATA / "libphonenumber"
METADATA_FETCH_TIMEOUT = 60

# Bump when the table layout changes; the server refuses any other version.
SCHEMA_VERSION = 1
DEFAULT_OUT = c.DATA / "phonelookup.db"

FIRST_BLOCK, LAST_BLOCK = 60000, 99999  # 10-digit mobiles start with 6-9
# Stands in for libphonenumber's carrier so a block whose newest source has
# no operator name can be told apart, and the server falls back per number.
CARRIER_FROM_LIBPHONENUMBER = "\x00libphonenumber"
COUNTRY_NAME_IN = "India"

# The server hard-codes these two libphonenumber rules. If an upgrade changes
# them, the build stops here instead of the server answering differently.
EXPECTED_MOBILE_TOKENS = {54: "9"}
EXPECTED_GEO_MOBILE_COUNTRIES = frozenset({52, 54, 55, 62, 86})
# Keys the merge writes in place over libphonenumber's; everything else the
# override adds goes after line_type, in this order.
IN_PLACE_KEYS = ("location", "carrier", "line_type")

SCHEMA = """
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
-- One row per 5-digit India mobile block (60000-99999). kind 1: sources name
-- an operator, and location/carrier/tail replace libphonenumber's answer.
-- kind 0: no source has the block, and note explains why.
CREATE TABLE in_block (
    block INTEGER PRIMARY KEY,
    kind INTEGER NOT NULL,
    location TEXT,
    carrier TEXT,          -- NULL: use libphonenumber's carrier for the number
    tail TEXT,             -- JSON members after line_type, starting with ','
    note TEXT
);
-- libphonenumber English prefix data, keyed by the E.164 digits of the prefix.
CREATE TABLE geo (prefix INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE carrier (prefix INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE region (code TEXT PRIMARY KEY, name TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE spam (number TEXT PRIMARY KEY, source TEXT NOT NULL,
                   updated TEXT NOT NULL) WITHOUT ROWID;
"""


def check_assumptions() -> None:
    """Stop the build if the data no longer fits what the server assumes.

    The per-block precompute is only exact while no source keys a number by
    more than five national digits.
    """
    longest = max((len(p) for p in tables.libpn_table()), default=0)
    if longest > 5:
        raise SystemExit(f"libphonenumber history has a {longest}-digit prefix; "
                         "per-block precompute would be wrong")
    if pu._MOBILE_TOKEN_MAPPINGS != EXPECTED_MOBILE_TOKENS:
        raise SystemExit(f"mobile tokens changed: {pu._MOBILE_TOKEN_MAPPINGS}")
    if frozenset(pu._GEO_MOBILE_COUNTRIES) != EXPECTED_GEO_MOBILE_COUNTRIES:
        raise SystemExit(f"geo mobile countries changed: {pu._GEO_MOBILE_COUNTRIES}")
    if geocoder._region_display_name("IN", "en") != COUNTRY_NAME_IN:
        raise SystemExit("libphonenumber no longer calls IN 'India'")


def block_row(block: int) -> tuple[int, int, str | None, str | None, str | None, str | None]:
    """One in_block row, from the same functions `lookup` calls."""
    national = f"{block}00000"
    if not history.india_mobile_history(national):
        return (block, 0, None, None, None, unallocated_note(national))
    base = {"country_name": COUNTRY_NAME_IN, "carrier": CARRIER_FROM_LIBPHONENUMBER,
            "line_type": "mobile"}
    fields = india_overrides(base, national)
    if fields.get("line_type") != "mobile":
        raise SystemExit(f"block {block}: override is not a mobile answer")
    carrier = fields["carrier"]
    extra = {k: v for k, v in fields.items() if k not in IN_PLACE_KEYS}
    tail = json.dumps(extra, ensure_ascii=False, separators=(",", ":"))
    return (block, 1, fields["location"],
            None if carrier == CARRIER_FROM_LIBPHONENUMBER else carrier,
            "," + tail[1:-1] if extra else "", None)


def prefix_rows(data: dict, longest: int) -> Iterator[tuple[int, str]]:
    """(prefix, English name) for every prefix libphonenumber would answer in
    English; `_find_lang` applies the same language fallback the library does."""
    for key, names in data.items():
        if not key.isdigit() or len(key) > longest:
            raise SystemExit(f"unexpected prefix key {key!r}")
        name = pn_prefix._find_lang(names, "en", None, None)
        if name is not None:
            yield int(key), name


def region_rows() -> Iterator[tuple[str, str]]:
    """English display name of every region libphonenumber names."""
    for code in sorted(LOCALE_DATA):
        name = geocoder._region_display_name(code, "en")
        if name:
            yield code, name


def spam_rows() -> Iterator[tuple[str, str, str]]:
    """Rows of the optional local spam list; nothing when the file is absent."""
    for number, row in tables.spam_table().items():
        yield number, row.get("source", ""), row.get("updated", "")


def metadata_xml(version: str) -> str:
    """libphonenumber's PhoneNumberMetadata.xml for `version`, cached on disk."""
    path = METADATA_DIR / f"PhoneNumberMetadata-{version}.xml"
    if not path.exists():
        url = METADATA_URL.format(version=version)
        logger.info("fetching %s", url)
        with urllib.request.urlopen(url, timeout=METADATA_FETCH_TIMEOUT) as response:
            content = response.read()
        METADATA_DIR.mkdir(exist_ok=True)
        path.write_bytes(content)
    text = path.read_text(encoding="utf-8")
    if "<phoneNumberMetadata>" not in text:
        raise SystemExit(f"{path} is not libphonenumber metadata; delete it and rerun")
    return text


def write_db(out: Path) -> dict[str, int]:
    """Build the database next to `out`, then swap it in atomically, so a
    running server never opens a half-written file."""
    tmp = out.with_suffix(".db.tmp")
    tmp.unlink(missing_ok=True)
    db = sqlite3.connect(tmp)
    counts: dict[str, int] = {}
    try:
        db.executescript("PRAGMA page_size = 4096; PRAGMA journal_mode = OFF;"
                         "PRAGMA synchronous = OFF;")
        db.executescript(SCHEMA)
        blocks = [block_row(b) for b in range(FIRST_BLOCK, LAST_BLOCK + 1)]
        db.executemany("INSERT INTO in_block VALUES (?,?,?,?,?,?)", blocks)
        counts["in_block_known"] = sum(row[1] for row in blocks)
        geo = list(prefix_rows(GEOCODE_DATA, GEOCODE_LONGEST_PREFIX))
        db.executemany("INSERT INTO geo VALUES (?,?)", geo)
        carriers = list(prefix_rows(CARRIER_DATA, CARRIER_LONGEST_PREFIX))
        db.executemany("INSERT INTO carrier VALUES (?,?)", carriers)
        regions = list(region_rows())
        db.executemany("INSERT INTO region VALUES (?,?)", regions)
        spam = list(spam_rows())
        db.executemany("INSERT INTO spam VALUES (?,?,?)", spam)
        counts |= {"geo": len(geo), "carrier": len(carriers),
                   "region": len(regions), "spam": len(spam)}
        meta = {
            "schema_version": str(SCHEMA_VERSION),
            "phonenumbers_version": phonenumbers.__version__,
            "built_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "note_unallocated": unallocated_note("6000000000"),
            "geo_longest_prefix": str(GEOCODE_LONGEST_PREFIX),
            "carrier_longest_prefix": str(CARRIER_LONGEST_PREFIX),
            "libphonenumber_xml": metadata_xml(phonenumbers.__version__),
        }
        db.executemany("INSERT INTO meta VALUES (?,?)", meta.items())
        db.execute(f"PRAGMA user_version = {SCHEMA_VERSION}")
        db.commit()
        db.execute("VACUUM")
    finally:
        db.close()
    os.replace(tmp, out)
    return counts


def main(argv: list[str] | None = None) -> int:
    """Command-line entry point."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT,
                        help=f"database path (default {DEFAULT_OUT})")
    args = parser.parse_args(argv)
    logging.basicConfig(level=logging.INFO, format="%(levelname)s %(message)s")
    check_assumptions()
    started = time.perf_counter()
    counts = write_db(args.out)
    logger.info("wrote %s in %.1fs: %s (%d bytes)", args.out,
                time.perf_counter() - started, counts, args.out.stat().st_size)
    return 0


if __name__ == "__main__":
    sys.exit(main())
