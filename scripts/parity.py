"""Compare the Rust server's answers with the Python `lookup` on the same numbers.

Python is the reference. The sample covers libphonenumber's example number for
every region and number type, in E.164 and in written forms (spaces and
dashes, tel: URIs, Arabic-Indic digits, which the server parses another
way), random numbers in every 5-digit India mobile block, and malformed
input. For valid numbers every field must match. For
invalid ones only `valid` and `number` are compared, because the two parsers
word their error messages differently. Exits 1 on any mismatch.

    .venv/bin/python -m scripts.parity                     # server on :8090
    .venv/bin/python -m scripts.parity --url http://127.0.0.1:8090 --per-block 3
"""

from __future__ import annotations

import argparse
import json
import logging
import random
import sys
import urllib.request
from collections import Counter
from collections.abc import Iterator

import phonenumbers
from phonenumbers import PhoneNumberFormat, PhoneNumberType

from phonelookup import lookup

logger = logging.getLogger("parity")

BATCH = 1000  # the server's MAX_BATCH_NUMBERS
EXAMPLES_SHOWN = 5
MALFORMED = ["", "abc", "+", "91", "0", "+0000", "9" * 20, "+91 98 765",
             "+1 (650) 253-0000", "91-97384-00000", "٩١"]


def example_numbers() -> Iterator[str]:
    """libphonenumber's example number for every region and type, E.164."""
    for region in sorted(phonenumbers.SUPPORTED_REGIONS):
        for kind in vars(PhoneNumberType).values():
            if not isinstance(kind, int):
                continue
            example = phonenumbers.example_number_for_type(region, kind)
            if example is not None:
                yield phonenumbers.format_number(example, PhoneNumberFormat.E164)
    for code in sorted(phonenumbers.COUNTRY_CODES_FOR_NON_GEO_REGIONS):
        example = phonenumbers.example_number_for_non_geo_entity(code)
        if example is not None:
            yield phonenumbers.format_number(example, PhoneNumberFormat.E164)


ARABIC_INDIC = str.maketrans("0123456789", "\u0660\u0661\u0662\u0663\u0664"
                                           "\u0665\u0666\u0667\u0668\u0669")


def written_forms(numbers: list[str]) -> Iterator[str]:
    """Each example as people write it, plus forms only the server's general
    parser takes: a tel: URI and Arabic-Indic digits."""
    for e164 in numbers:
        number = phonenumbers.parse(e164)
        international = phonenumbers.format_number(number, PhoneNumberFormat.INTERNATIONAL)
        yield international
        yield phonenumbers.format_number(number, PhoneNumberFormat.RFC3966)
        yield international.translate(ARABIC_INDIC)


def india_block_numbers(per_block: int, rng: random.Random) -> Iterator[str]:
    """`per_block` random synthetic numbers in each block 60000-99999."""
    for block in range(60000, 100000):
        for _ in range(per_block):
            yield f"91{block}{rng.randrange(100000):05d}"


def server_lookup(url: str, numbers: list[str]) -> list[dict]:
    """Rust results for `numbers`, sent in batches over POST /v1/lookup."""
    results: list[dict] = []
    for start in range(0, len(numbers), BATCH):
        body = json.dumps(numbers[start:start + BATCH]).encode()
        request = urllib.request.Request(f"{url}/v1/lookup", data=body, method="POST",
                                         headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(request, timeout=60) as response:
            results.extend(json.load(response))
    return results


def differing_fields(python: dict, rust: dict) -> list[str]:
    """Names of fields whose values differ; '' marks a missing or extra key."""
    if not python.get("valid"):
        keys = ("valid", "number")
    else:
        keys = tuple(sorted(set(python) | set(rust)))
    return [key for key in keys if python.get(key, "<absent>") != rust.get(key, "<absent>")]


def main(argv: list[str] | None = None) -> int:
    """Command-line entry point."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--url", default="http://127.0.0.1:8090")
    parser.add_argument("--per-block", type=int, default=2,
                        help="random numbers per India block (default 2)")
    parser.add_argument("--seed", type=int, default=7)
    args = parser.parse_args(argv)
    logging.basicConfig(level=logging.INFO, format="%(levelname)s %(message)s")

    rng = random.Random(args.seed)
    examples = list(example_numbers())
    numbers = [*MALFORMED, *examples, *written_forms(examples),
               *india_block_numbers(args.per_block, rng)]
    logger.info("comparing %d numbers", len(numbers))
    rust = server_lookup(args.url.rstrip("/"), numbers)
    if len(rust) != len(numbers):
        logger.error("server returned %d results for %d numbers", len(rust), len(numbers))
        return 1

    by_field: Counter[str] = Counter()
    examples: dict[str, list[tuple[str, object, object]]] = {}
    mismatched = 0
    for number, theirs in zip(numbers, rust):
        ours = lookup(number)
        fields = differing_fields(ours, theirs)
        mismatched += bool(fields)
        for field in fields:
            by_field[field] += 1
            shown = examples.setdefault(field, [])
            if len(shown) < EXAMPLES_SHOWN:
                shown.append((number, ours.get(field, "<absent>"), theirs.get(field, "<absent>")))

    logger.info("%d of %d numbers differ", mismatched, len(numbers))
    for field, count in by_field.most_common():
        logger.info("  %s: %d", field, count)
        for number, ours, theirs in examples[field]:
            logger.info("    %s python=%s rust=%s", number,
                        json.dumps(ours, ensure_ascii=False)[:160],
                        json.dumps(theirs, ensure_ascii=False)[:160])
    return 1 if mismatched else 0


if __name__ == "__main__":
    sys.exit(main())
