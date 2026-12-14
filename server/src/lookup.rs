//! The offline lookup, writing the same JSON as `phonelookup.lookup`.
//!
//! Mirrors core.lookup, india.india_overrides and spam.spam_signal. The India
//! ranking is not repeated here: build_db.py ran it per block, so this only
//! picks the block and copies its encoded answer. scripts/parity.py checks
//! the output against the Python function.

use std::borrow::Cow;
use std::cell::RefCell;

use phonenumber::{metadata::Database, Type};

use crate::data::{Block, Snapshot};
use crate::json;
use crate::numbering::{Numbering, ParseError, Parsed};

/// Longer input is refused before parsing, as python-phonenumbers refuses
/// more than 250 characters (counted here in bytes, so never more lenient).
pub const MAX_INPUT: usize = 250;

/// libphonenumber geocodes mobiles only in these country calling codes
/// (`_GEO_MOBILE_COUNTRIES`); build_db.py fails if that set changes.
const GEO_MOBILE_COUNTRIES: [u16; 5] = [52, 54, 55, 62, 86];
/// Argentina writes a mobile token before the area code; geocoding drops it.
const MOBILE_TOKEN_COUNTRY: u16 = 54;
const MOBILE_TOKEN: u8 = b'9';

/// India mobiles are the 10-digit national numbers starting 6-9.
const INDIA_MOBILES: std::ops::Range<u64> = 6_000_000_000..10_000_000_000;

/// Appends the lookup result for `raw` (a number with its country code) as
/// one JSON object.
pub fn write_lookup(snap: &Snapshot, raw: &str, out: &mut Vec<u8>) {
    let input = raw.trim();
    if input.len() > MAX_INPUT {
        return write_invalid(
            out,
            input,
            Some("(4) The string supplied was too long to parse."),
        );
    }
    with_numbering(snap, |numbering| match parse(numbering, input) {
        Err(message) => write_invalid(out, input, Some(&message)),
        Ok(parsed) => match facts(snap, numbering, &parsed) {
            Some(facts) => write_valid(snap, numbering, facts, out),
            None => write_invalid(out, input, None),
        },
    })
}

/// Parses input that includes its country code, '+' optional: users paste
/// 91XXXXXXXXXX, and reading it as "+91..." stops libphonenumber guessing a
/// region from the leading digits (core.parse_number).
///
/// Digits with separators, the usual API input, go through the
/// libphonenumber port in numbering.rs. Anything else (letters, extensions,
/// tel: URIs) goes through the crate's general parser.
fn parse(numbering: &Numbering, input: &str) -> Result<Parsed, Cow<'static, str>> {
    if let Some(digits) = plain_digits(input) {
        return numbering
            .parse_digits(digits.as_str())
            .map_err(|err| Cow::Borrowed(err.message()));
    }
    let text = if input.starts_with('+') {
        Cow::Borrowed(input)
    } else {
        Cow::Owned(format!("+{input}"))
    };
    let number = phonenumber::parse_with(&numbering.db, None, &*text)
        .map_err(|err| Cow::Owned(err.to_string()))?;
    // Display writes the national number with its Italian leading zeros.
    let nsn = number.national().to_string();
    Parsed::new(number.code().value(), &nsn).ok_or(Cow::Borrowed(ParseError::NotANumber.message()))
}

/// The digits of input that is an optional plus sign then digits and
/// separators, as ASCII; None for anything else.
///
/// Digits from any script (Devanagari, Arabic-Indic, fullwidth...) count, and
/// the separators are python-phonenumbers' VALID_PUNCTUATION minus "x" (which
/// starts an extension), so this takes what Python's parse normalizes away.
fn plain_digits(input: &str) -> Option<DigitBuf> {
    let body = input.strip_prefix(['+', '\u{FF0B}']).unwrap_or(input);
    let mut digits = DigitBuf {
        bytes: [0; MAX_INPUT],
        len: 0,
    };
    for ch in body.chars() {
        if let Some(digit) = decimal_digit(ch) {
            digits.bytes[digits.len] = b'0' + digit;
            digits.len += 1;
        } else if !SEPARATORS.contains(&ch) {
            return None;
        }
    }
    Some(digits)
}

const SEPARATORS: [char; 27] = [
    ' ', '-', '.', '(', ')', '[', ']', '/', '~', '\u{A0}', '\u{AD}', '\u{200B}', '\u{2060}',
    '\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2014}', '\u{2015}', '\u{2212}', '\u{30FC}',
    '\u{FF0D}', '\u{FF0F}', '\u{3000}', '\u{FF08}', '\u{FF09}', '\u{FF5E}',
];

/// Code point of the digit zero of every Unicode decimal-digit script; its
/// 1-9 follow in order. Generated from Python's unicodedata (Unicode 13).
const DIGIT_ZEROS: [u32; 65] = [
    0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66,
    0xDE6, 0xE50, 0xED0, 0xF20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90,
    0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0, 0xFF10,
    0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0, 0x11650,
    0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0, 0x16A60, 0x16B50, 0x1D7CE,
    0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E950, 0x1FBF0,
];

/// The value of a decimal digit in any script, like `unicodedata.digit`.
fn decimal_digit(ch: char) -> Option<u8> {
    if ch.is_ascii_digit() {
        return Some(ch as u8 - b'0');
    }
    let code = u32::from(ch);
    let zero = DIGIT_ZEROS[DIGIT_ZEROS
        .partition_point(|&zero| zero <= code)
        .checked_sub(1)?];
    u8::try_from(code - zero).ok().filter(|&digit| digit < 10)
}

/// Up to MAX_INPUT ASCII digits on the stack.
struct DigitBuf {
    bytes: [u8; MAX_INPUT],
    len: usize,
}

impl DigitBuf {
    fn as_str(&self) -> &str {
        // Only ASCII digits are stored.
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

thread_local! {
    /// This thread's metadata, tagged with the snapshot generation it came from.
    static NUMBERING: RefCell<Option<(u64, Numbering)>> = const { RefCell::new(None) };
}

/// Runs `f` with this thread's libphonenumber metadata.
///
/// The crate's Database keeps its compiled regexes behind one Mutex, so a
/// shared one would make every worker thread queue on that lock; one per
/// thread keeps it uncontended (see numbering.rs). It is rebuilt only when a
/// reload brings a new snapshot.
fn with_numbering<R>(snap: &Snapshot, f: impl FnOnce(&Numbering) -> R) -> R {
    NUMBERING.with(|cell| {
        let mut slot = cell.borrow_mut();
        let stale = slot
            .as_ref()
            .is_none_or(|(generation, _)| *generation != snap.generation);
        if stale {
            // data::load parsed this same text, so it cannot fail here.
            let db = Database::parse(&*snap.metadata_xml).expect("metadata validated at load");
            *slot = Some((snap.generation, Numbering::new(db)));
        }
        match slot.as_ref() {
            Some((_, numbering)) => f(numbering),
            None => unreachable!("slot filled above"),
        }
    })
}

/// Parses this thread's metadata ahead of the first request.
pub fn warm(snap: &Snapshot) {
    with_numbering(snap, |_| ());
}

fn write_invalid(out: &mut Vec<u8>, input: &str, error: Option<&str>) {
    out.extend_from_slice(b"{\"valid\":false,\"number\":");
    json::push_str(out, input);
    if let Some(error) = error {
        out.extend_from_slice(b",\"error\":");
        json::push_str(out, error);
    }
    out.push(b'}');
}

/// The digits of a number in the forms the response needs, kept on the stack.
struct Digits {
    /// Country calling code, e.g. "91".
    code: itoa::Buffer,
    code_value: u16,
    /// National significant number without Italian leading zeros (Python's
    /// `str(num.national_number)`).
    national: itoa::Buffer,
    national_value: u64,
    /// Country code + leading zeros + national number: E.164 without '+'.
    e164: [u8; 40],
    e164_len: usize,
}

impl Digits {
    fn new(parsed: &Parsed) -> Self {
        let code_value = parsed.code;
        // At most 17 digits (MAX_NSN), so it fits a u64.
        let national_value = parsed.nsn().parse().unwrap_or(0);
        let mut code = itoa::Buffer::new();
        let national = itoa::Buffer::new();
        let mut e164 = [0u8; 40];
        let mut e164_len = 0;
        for part in [code.format(code_value).as_bytes(), parsed.nsn().as_bytes()] {
            e164[e164_len..e164_len + part.len()].copy_from_slice(part);
            e164_len += part.len();
        }
        Self {
            code,
            code_value,
            national,
            national_value,
            e164,
            e164_len,
        }
    }

    fn code(&mut self) -> &str {
        self.code.format(self.code_value)
    }

    fn national(&mut self) -> &str {
        self.national.format(self.national_value)
    }

    fn e164(&self) -> &[u8] {
        &self.e164[..self.e164_len]
    }

    /// National significant number with leading zeros: E.164 minus the code.
    fn nsn(&self) -> &str {
        let code_len = if self.code_value >= 100 {
            3
        } else if self.code_value >= 10 {
            2
        } else {
            1
        };
        // Only ASCII digits are ever written to the buffer.
        std::str::from_utf8(&self.e164[code_len..self.e164_len]).unwrap_or_default()
    }
}

/// libphonenumber's answer for a valid number, before the India overrides.
/// Names are borrowed already JSON-encoded from the snapshot.
struct Facts<'a> {
    region: &'a str,
    line_type: &'static str,
    country_name: &'a [u8],
    location: &'a [u8],
    carrier: &'a [u8],
    digits: Digits,
}

/// What libphonenumber says about `parsed` (core.lookup before the India
/// merge), or None when the number is not valid.
fn facts<'a>(snap: &'a Snapshot, numbering: &'a Numbering, parsed: &Parsed) -> Option<Facts<'a>> {
    let digits = Digits::new(parsed);
    let (meta, kind) = numbering.classify(digits.code_value, digits.nsn())?;
    let country_name = numbering
        .country_region(digits.code_value, digits.nsn())
        .map_or(&b"\"\""[..], |id| snap.region_name(id));
    Some(Facts {
        region: meta.id(),
        line_type: line_type(kind),
        country_name,
        location: location(snap, kind, &digits, country_name),
        carrier: carrier(snap, kind, &digits),
        digits,
    })
}

fn write_valid(snap: &Snapshot, numbering: &Numbering, mut facts: Facts<'_>, out: &mut Vec<u8>) {
    out.extend_from_slice(b"{\"valid\":true,\"number\":\"");
    out.extend_from_slice(facts.digits.code().as_bytes());
    out.extend_from_slice(facts.digits.national().as_bytes());
    out.extend_from_slice(b"\",\"local_format\":\"");
    numbering.national_digits(facts.digits.code_value, facts.digits.nsn(), out);
    out.extend_from_slice(b"\",\"international_format\":\"+");
    out.extend_from_slice(facts.digits.e164());
    out.extend_from_slice(b"\",\"country_prefix\":\"+");
    out.extend_from_slice(facts.digits.code().as_bytes());
    out.extend_from_slice(b"\",\"country_code\":");
    json::push_str(out, facts.region);
    out.extend_from_slice(b",\"country_name\":");
    out.extend_from_slice(facts.country_name);
    out.push(b',');
    if facts.region == "IN" {
        write_india(snap, &facts, out);
    } else {
        write_place(out, facts.location, facts.carrier, facts.line_type);
    }
    write_spam(snap, facts.region, &mut facts.digits, out);
    out.push(b'}');
}

/// The `india_overrides` merge: a block a source knows replaces location,
/// carrier and line_type and adds its history; otherwise libphonenumber's
/// answer stands, with a note for a mobile no source has.
fn write_india(snap: &Snapshot, facts: &Facts<'_>, out: &mut Vec<u8>) {
    let national = facts.digits.national_value;
    let block = if INDIA_MOBILES.contains(&national) {
        snap.block(national)
    } else {
        None
    };
    let Facts {
        line_type,
        location,
        carrier,
        country_name,
        ..
    } = *facts;
    match block {
        Some(Block::Known { body }) => out.extend_from_slice(body),
        Some(Block::KnownWithoutCarrier { location, tail }) => {
            write_place(out, location, carrier, "mobile");
            out.extend_from_slice(tail);
        }
        _ => {
            let location = if line_type == "landline_or_mobile" {
                country_name
            } else {
                location
            };
            write_place(out, location, carrier, line_type);
            if line_type == "mobile" {
                match block {
                    Some(Block::Unknown { note }) => out.extend_from_slice(note),
                    _ => out.extend_from_slice(&snap.note_unallocated),
                }
            }
        }
    }
}

fn write_place(out: &mut Vec<u8>, location: &[u8], carrier: &[u8], line_type: &str) {
    out.extend_from_slice(b"\"location\":");
    out.extend_from_slice(location);
    out.extend_from_slice(b",\"carrier\":");
    out.extend_from_slice(carrier);
    out.extend_from_slice(b",\"line_type\":\"");
    out.extend_from_slice(line_type.as_bytes());
    out.push(b'"');
}

/// The TRAI caller category (India) and any local spam report, as
/// spam.spam_signal gives them; nothing when neither applies.
fn write_spam(snap: &Snapshot, region: &str, digits: &mut Digits, out: &mut Vec<u8>) {
    let category = if region == "IN" {
        caller_category(digits.national())
    } else {
        None
    };
    let mut key = [0u8; 40];
    let code = digits.code().len();
    key[..code].copy_from_slice(digits.code().as_bytes());
    let national = digits.national().len();
    key[code..code + national].copy_from_slice(digits.national().as_bytes());
    // Both parts are ASCII digits, so this cannot fail.
    let number = std::str::from_utf8(&key[..code + national]).unwrap_or_default();
    let reported = snap.spam_report(number);
    if category.is_none() && reported.is_none() {
        return;
    }
    out.extend_from_slice(b",\"spam\":{");
    if let Some(category) = category {
        out.extend_from_slice(b"\"category\":");
        out.extend_from_slice(category.as_bytes());
        if reported.is_some() {
            out.push(b',');
        }
    }
    if let Some(reported) = reported {
        out.extend_from_slice(reported);
    }
    out.push(b'}');
}

/// india.caller_category, already JSON-encoded.
fn caller_category(national: &str) -> Option<&'static str> {
    if national.starts_with("1600") {
        Some("\"transactional / service caller (TRAI 1600 series)\"")
    } else if national.starts_with("140") {
        Some("\"registered telemarketing / promotional caller (TRAI 140 series)\"")
    } else {
        None
    }
}

/// constants.LINE_TYPES; anything else is "unknown".
fn line_type(kind: Type) -> &'static str {
    match kind {
        Type::Mobile => "mobile",
        Type::FixedLine => "landline",
        Type::FixedLineOrMobile => "landline_or_mobile",
        Type::TollFree => "toll_free",
        Type::PremiumRate => "premium_rate",
        Type::SharedCost => "shared_cost",
        Type::Voip => "voip",
        Type::PersonalNumber => "personal_number",
        Type::Pager => "pager",
        Type::Uan => "uan",
        Type::Voicemail => "voicemail",
        _ => "unknown",
    }
}

/// geocoder.description_for_number in English.
fn location<'a>(
    snap: &'a Snapshot,
    kind: Type,
    digits: &Digits,
    country_name: &'a [u8],
) -> &'a [u8] {
    let geographical = matches!(kind, Type::FixedLine | Type::FixedLineOrMobile)
        || (kind == Type::Mobile && GEO_MOBILE_COUNTRIES.contains(&digits.code_value));
    if kind == Type::Unknown {
        return b"\"\"";
    }
    if !geographical {
        return country_name;
    }
    let e164 = digits.e164();
    let found = if digits.code_value == MOBILE_TOKEN_COUNTRY && e164.get(2) == Some(&MOBILE_TOKEN) {
        let mut stripped = [0u8; 40];
        stripped[..2].copy_from_slice(&e164[..2]);
        stripped[2..e164.len() - 1].copy_from_slice(&e164[3..]);
        snap.geo.longest_match(&stripped[..e164.len() - 1])
    } else {
        snap.geo.longest_match(e164)
    };
    match found {
        Some(name) if name != b"\"\"" => name,
        _ => country_name,
    }
}

/// carrier.name_for_number in English: only mobile-like types have one.
fn carrier<'a>(snap: &'a Snapshot, kind: Type, digits: &Digits) -> &'a [u8] {
    if !matches!(kind, Type::Mobile | Type::FixedLineOrMobile | Type::Pager) {
        return b"\"\"";
    }
    snap.carrier.longest_match(digits.e164()).unwrap_or(b"\"\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::path::PathBuf;

    /// The built database, or None so the test is skipped before the first build.
    fn snapshot() -> Option<Snapshot> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../data/phonelookup.db");
        path.exists()
            .then(|| crate::data::load(&path).expect("load snapshot"))
    }

    fn lookup(snap: &Snapshot, raw: &str) -> Value {
        let mut out = Vec::new();
        write_lookup(snap, raw, &mut out);
        serde_json::from_slice(&out).unwrap_or_else(|err| {
            panic!(
                "{raw}: invalid JSON ({err}): {}",
                String::from_utf8_lossy(&out)
            )
        })
    }

    #[test]
    fn too_long_input_is_invalid() {
        let Some(snap) = snapshot() else { return };
        let result = lookup(&snap, &"9".repeat(MAX_INPUT + 1));
        assert_eq!(result["valid"], false);
    }

    #[test]
    fn garbage_is_invalid_and_echoed() {
        let Some(snap) = snapshot() else { return };
        let result = lookup(&snap, " abc\"\\ ");
        assert_eq!(result["valid"], false);
        assert_eq!(result["number"], "abc\"\\");
    }

    #[test]
    fn any_script_digits_read_as_ascii() {
        assert_eq!(decimal_digit('7'), Some(7));
        assert_eq!(decimal_digit('\u{0969}'), Some(3)); // Devanagari three
        assert_eq!(decimal_digit('\u{FF19}'), Some(9)); // fullwidth nine
        assert_eq!(decimal_digit('a'), None);
        assert_eq!(decimal_digit('\u{096F}'), Some(9));
        assert_eq!(decimal_digit('\u{0970}'), None); // just past Devanagari nine
    }

    #[test]
    fn devanagari_input_matches_ascii() {
        let Some(snap) = snapshot() else { return };
        let ascii = lookup(&snap, "+91 97384 00000");
        let devanagari = lookup(&snap, "+\u{096F}\u{0967} \u{096F}\u{096D}\u{0969}\u{096E}\u{096A} \u{0966}\u{0966}\u{0966}\u{0966}\u{0966}");
        assert_eq!(
            ascii["international_format"],
            devanagari["international_format"]
        );
    }

    #[test]
    fn plus_is_optional() {
        let Some(snap) = snapshot() else { return };
        assert_eq!(lookup(&snap, "16502530000"), lookup(&snap, "+16502530000"));
    }

    #[test]
    fn india_mobile_has_india_fields() {
        let Some(snap) = snapshot() else { return };
        let result = lookup(&snap, "919738400000");
        assert_eq!(result["valid"], true);
        assert_eq!(result["country_code"], "IN");
        assert_eq!(result["line_type"], "mobile");
        assert_eq!(result["international_format"], "+919738400000");
        assert_eq!(result["local_format"], "09738400000");
    }
}
