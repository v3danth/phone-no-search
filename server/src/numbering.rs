//! libphonenumber's number classification: `region_code_for_number`,
//! `number_type`, `is_valid_number` and the region choice behind
//! `country_name_for_number`, on the `phonenumber` crate's public metadata.
//!
//! Ported because the crate (0.3.10) differs from libphonenumber in three
//! ways that changed answers in scripts/parity.py:
//! - it matches a type's pattern as a prefix, where libphonenumber requires a
//!   full match;
//! - it drops Italian leading zeros before matching (+39 02..., +229 01...);
//! - it picks a region for shared country codes without libphonenumber's
//!   leading-digits rule.
//!
//! `parse_digits` ports `parse` for the common API input (digits after an
//! optional '+'). Besides skipping the crate's general-purpose parser, it
//! keeps libphonenumber's rule that a national prefix is not stripped when
//! stripping would break a valid number: the crate strips the leading 8 of
//! Russian toll-free numbers (+7 800...) and then calls them invalid.
//!
//! The crate also keeps compiled regexes behind one Mutex with a 100-entry
//! LRU. Here each thread owns a `Numbering`, so its regex cache has no lock
//! and no limit (about 3,000 patterns, compiled on first use).

use std::borrow::Cow;
use std::cell::RefCell;

use phonenumber::metadata::{Database, Descriptor, Metadata};
use phonenumber::Type;
use regex::{Regex, RegexBuilder};
use rustc_hash::FxHashMap;

/// Region id of non-geographic entities such as +800.
const NON_GEO: &str = "001";
/// libphonenumber's bounds on a national significant number and on input.
const MIN_NSN: usize = 2;
pub const MAX_NSN: usize = 17;
const MIN_VIABLE_DIGITS: usize = 3;
const MAX_COUNTRY_CODE_DIGITS: usize = 3;
const MAX_COUNTRY_CODE: u16 = 999;

/// Why input is not a phone number. `message` is python-phonenumbers' text
/// for the same NumberParseException, so both servers word errors alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    NotANumber,
    UnknownCountryCode,
    TooShort,
    TooLong,
}

impl ParseError {
    pub fn message(self) -> &'static str {
        match self {
            Self::NotANumber => "(1) The string supplied did not seem to be a phone number.",
            Self::UnknownCountryCode => "(0) Could not interpret numbers after plus-sign.",
            Self::TooShort => "(3) The string supplied is too short to be a phone number.",
            Self::TooLong => "(4) The string supplied is too long to be a phone number.",
        }
    }
}

/// A parsed number as libphonenumber stores it: the country code and the
/// national significant number, Italian leading zeros included.
pub struct Parsed {
    pub code: u16,
    nsn: [u8; MAX_NSN],
    nsn_len: usize,
}

impl Parsed {
    /// None when `nsn` is not 2-17 ASCII digits.
    pub fn new(code: u16, nsn: &str) -> Option<Self> {
        if !(MIN_NSN..=MAX_NSN).contains(&nsn.len()) || !nsn.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut buf = [0u8; MAX_NSN];
        buf[..nsn.len()].copy_from_slice(nsn.as_bytes());
        Some(Self {
            code,
            nsn: buf,
            nsn_len: nsn.len(),
        })
    }

    pub fn nsn(&self) -> &str {
        // `new` only stores ASCII digits.
        std::str::from_utf8(&self.nsn[..self.nsn_len]).unwrap_or_default()
    }
}

pub struct Numbering {
    pub db: Database,
    /// Country code -> its region ids, main country first, then by id: the
    /// order libphonenumber tries them in.
    regions: FxHashMap<u16, Box<[Box<str>]>>,
    /// Compiled patterns keyed by the address of their source text, which
    /// is stable while `db` lives. None for a pattern `regex` rejects.
    compiled: RefCell<FxHashMap<usize, Option<Regex>>>,
}

impl Numbering {
    pub fn new(db: Database) -> Self {
        // Database::iter walks regions by id, and every non-geographic
        // entity shares the id "001", so codes are enumerated instead.
        let regions = (1..=MAX_COUNTRY_CODE)
            .filter_map(|code| {
                let mut ids: Vec<(bool, Box<str>)> = db
                    .by_code(&code)?
                    .into_iter()
                    .map(|meta| (!meta.is_main_country_for_code(), meta.id().into()))
                    .collect();
                ids.sort();
                ids.dedup();
                Some((code, ids.into_iter().map(|(_, id)| id).collect()))
            })
            .collect();
        Self {
            db,
            regions,
            compiled: RefCell::default(),
        }
    }

    /// libphonenumber's `parse("+" + digits)` for ASCII digits: the country
    /// code, then the national prefix stripped when that leaves a number of
    /// a possible length.
    pub fn parse_digits(&self, digits: &str) -> Result<Parsed, ParseError> {
        if digits.len() < MIN_VIABLE_DIGITS {
            return Err(ParseError::NotANumber);
        }
        let (code, national) = self
            .split_country_code(digits)
            .ok_or(ParseError::UnknownCountryCode)?;
        let main = self
            .regions
            .get(&code)
            .and_then(|ids| self.metadata(code, ids.first()?));
        let national = match main {
            Some(meta) => {
                let stripped = self.strip_national_prefix(meta, national);
                if keeps_stripped(meta, &stripped) {
                    stripped
                } else {
                    Cow::Borrowed(national)
                }
            }
            None => Cow::Borrowed(national),
        };
        if national.len() < MIN_NSN {
            return Err(ParseError::TooShort);
        }
        if national.len() > MAX_NSN {
            return Err(ParseError::TooLong);
        }
        Parsed::new(code, &national).ok_or(ParseError::NotANumber)
    }

    /// _extract_country_code: the shortest leading 1-3 digits that are a
    /// country code. Codes never start with 0.
    fn split_country_code<'d>(&self, digits: &'d str) -> Option<(u16, &'d str)> {
        if digits.starts_with('0') {
            return None;
        }
        (1..=MAX_COUNTRY_CODE_DIGITS.min(digits.len())).find_map(|len| {
            let code: u16 = digits[..len].parse().ok()?;
            self.regions
                .contains_key(&code)
                .then(|| (code, &digits[len..]))
        })
    }

    /// _maybe_strip_national_prefix_carrier_code, without the carrier code
    /// (nothing here formats with one). Keeps the number as it is when it
    /// was valid and stripping would make it invalid.
    fn strip_national_prefix<'n>(&self, meta: &Metadata, number: &'n str) -> Cow<'n, str> {
        // Without nationalPrefixForParsing the national prefix itself is the
        // pattern, as libphonenumber's metadata build does.
        let pattern = meta
            .national_prefix_for_parsing()
            .map(|re| re.as_str())
            .or(meta.national_prefix())
            .filter(|p| !p.is_empty());
        let Some(pattern) = pattern.filter(|_| !number.is_empty()) else {
            return Cow::Borrowed(number);
        };
        let Some(prefix) = self.with_regex(pattern, false, |re| re.captures(number)) else {
            return Cow::Borrowed(number);
        };
        let general = meta.descriptors().general().national_number().as_str();
        let viable_original = self.is_match(general, number, true);
        let groups = prefix.len() - 1;
        let rule = meta
            .national_prefix_transform_rule()
            .filter(|rule| !rule.is_empty());
        let end = prefix.get(0).map_or(0, |m| m.end());
        let candidate = match rule {
            Some(rule) if groups > 0 && prefix.get(groups).is_some() => {
                let mut transformed = String::with_capacity(number.len());
                prefix.expand(&braced_groups(rule), &mut transformed);
                transformed.push_str(&number[end..]);
                Cow::Owned(transformed)
            }
            _ => Cow::Borrowed(&number[end..]),
        };
        if viable_original && !self.is_match(general, &candidate, true) {
            Cow::Borrowed(number)
        } else {
            candidate
        }
    }

    /// The metadata a valid number belongs to and its type; None when the
    /// number is not valid. `nsn` is the national significant number,
    /// leading zeros included.
    pub fn classify(&self, code: u16, nsn: &str) -> Option<(&Metadata, Type)> {
        let meta = self.region(code, nsn)?;
        let kind = self.number_type(meta, nsn);
        (kind != Type::Unknown).then_some((meta, kind))
    }

    /// The single region the number is valid in, which names its country;
    /// None when it is valid in several (libphonenumber then gives "").
    pub fn country_region(&self, code: u16, nsn: &str) -> Option<&str> {
        let ids = self.regions.get(&code)?;
        if let [only] = &ids[..] {
            return Some(only);
        }
        let mut found = None;
        for id in ids.iter() {
            let Some(meta) = self.metadata(code, id) else {
                continue;
            };
            if self.number_type(meta, nsn) != Type::Unknown {
                if found.is_some() {
                    return None;
                }
                found = Some(&**id);
            }
        }
        found
    }

    /// region_code_for_number: the only region for the code, else the first
    /// whose leading digits match, or (without leading digits) whose
    /// patterns accept the number.
    fn region(&self, code: u16, nsn: &str) -> Option<&Metadata> {
        let ids = self.regions.get(&code)?;
        if let [only] = &ids[..] {
            return self.metadata(code, only);
        }
        ids.iter()
            .filter_map(|id| self.metadata(code, id))
            .find(|meta| match meta.leading_digits() {
                Some(leading) => self.is_match(leading.as_str(), nsn, false),
                None => self.number_type(meta, nsn) != Type::Unknown,
            })
    }

    fn metadata(&self, code: u16, id: &str) -> Option<&Metadata> {
        if id == NON_GEO {
            // Every non-geographic entity shares the id, so look up by code.
            self.db.by_code(&code)?.into_iter().next()
        } else {
            self.db.by_id(id)
        }
    }

    /// _number_type_helper: the first type whose pattern fully matches.
    fn number_type(&self, meta: &Metadata, nsn: &str) -> Type {
        let d = meta.descriptors();
        if !self.matches(Some(d.general()), nsn) {
            return Type::Unknown;
        }
        let ordered = [
            (d.premium_rate(), Type::PremiumRate),
            (d.toll_free(), Type::TollFree),
            (d.shared_cost(), Type::SharedCost),
            (d.voip(), Type::Voip),
            (d.personal_number(), Type::PersonalNumber),
            (d.pager(), Type::Pager),
            (d.uan(), Type::Uan),
            (d.voicemail(), Type::Voicemail),
        ];
        if let Some(&(_, kind)) = ordered.iter().find(|(desc, _)| self.matches(*desc, nsn)) {
            return kind;
        }
        let mobile = d.mobile();
        if self.matches(d.fixed_line(), nsn) {
            let same_pattern = mobile.is_some_and(|mobile| {
                d.fixed_line().map(|f| f.national_number().as_str())
                    == Some(mobile.national_number().as_str())
            });
            return if same_pattern || self.matches(mobile, nsn) {
                Type::FixedLineOrMobile
            } else {
                Type::FixedLine
            };
        }
        if self.matches(mobile, nsn) {
            Type::Mobile
        } else {
            Type::Unknown
        }
    }

    /// _is_number_matching_desc: an allowed length and a full match.
    fn matches(&self, desc: Option<&Descriptor>, nsn: &str) -> bool {
        let Some(desc) = desc else { return false };
        let lengths = desc.possible_length();
        if !lengths.is_empty() && !lengths.contains(&(nsn.len() as u16)) {
            return false;
        }
        self.is_match(desc.national_number().as_str(), nsn, true)
    }

    /// The digits of libphonenumber's NATIONAL format of a valid number
    /// (`format_number(..., NATIONAL)` with everything but digits dropped),
    /// e.g. "09738412345" for +91 97384 12345.
    ///
    /// Only digits are needed, so the format's group template and its
    /// national-prefix rule are expanded straight into digits; separators
    /// never get written.
    pub fn national_digits(&self, code: u16, nsn: &str, out: &mut Vec<u8>) {
        let main = self
            .regions
            .get(&code)
            .and_then(|ids| self.metadata(code, ids.first()?));
        let written = main.is_some_and(|meta| self.write_formatted_digits(meta, nsn, out));
        if !written {
            out.extend_from_slice(nsn.as_bytes());
        }
    }

    /// _choose_formatting_pattern_for_number then _format_nsn_using_pattern;
    /// false when no format applies (the number is then written unformatted).
    fn write_formatted_digits(&self, meta: &Metadata, nsn: &str, out: &mut Vec<u8>) -> bool {
        for format in meta.formats() {
            let leading_ok = format
                .leading_digits()
                .last()
                .is_none_or(|leading| self.is_match(leading.as_str(), nsn, false));
            if !leading_ok {
                continue;
            }
            let written = self.with_regex(format.pattern().as_str(), true, |pattern| {
                let groups = pattern.captures(nsn)?;
                let rule = format.national_prefix().filter(|rule| !rule.is_empty());
                let national_prefix = meta.national_prefix().unwrap_or("");
                expand_digits(format.format(), &groups, rule, national_prefix, out);
                Some(())
            });
            if written.is_some() {
                return true;
            }
        }
        false
    }

    /// Whether `pattern` matches at the start of `text` (`re.match`), or the
    /// whole of it when `whole` (`re.fullmatch`).
    fn is_match(&self, pattern: &str, text: &str, whole: bool) -> bool {
        self.with_regex(pattern, whole, |regex| regex.is_match(text).then_some(()))
            .is_some()
    }

    /// Runs `f` with `pattern` compiled and anchored; None when the pattern
    /// does not compile or `f` returns None.
    fn with_regex<R>(
        &self,
        pattern: &str,
        whole: bool,
        f: impl FnOnce(&Regex) -> Option<R>,
    ) -> Option<R> {
        // One entry per (pattern, anchoring): the address is shifted left to
        // make room for the anchoring flag in the low bit.
        let key = (pattern.as_ptr() as usize) << 1 | usize::from(whole);
        let mut compiled = self.compiled.borrow_mut();
        let regex = compiled.entry(key).or_insert_with(|| {
            let anchored = if whole {
                format!("^(?:{pattern})$")
            } else {
                format!("^(?:{pattern})")
            };
            RegexBuilder::new(&anchored)
                .ignore_whitespace(true)
                .build()
                .ok()
        });
        f(regex.as_ref()?)
    }
}

/// Writes the digits of a format template such as "$1 $2". The first group
/// goes through the national-prefix rule ("$NP$FG", "0$FG", ...) when there
/// is one; "$CC" (carrier code) is empty because parsed numbers carry none.
fn expand_digits(
    template: &str,
    groups: &regex::Captures<'_>,
    rule: Option<&str>,
    national_prefix: &str,
    out: &mut Vec<u8>,
) {
    let mut rule = rule;
    let mut bytes = template.bytes().peekable();
    while let Some(byte) = bytes.next() {
        let group_index = (byte == b'$')
            .then(|| bytes.next_if(u8::is_ascii_digit))
            .flatten()
            .map(|digit| usize::from(digit - b'0'));
        match group_index {
            Some(index) => {
                let group = groups.get(index).map_or("", |m| m.as_str());
                match rule.take() {
                    Some(rule) => expand_rule(rule, group, national_prefix, out),
                    None => push_digits(group, out),
                }
            }
            None => push_digits_byte(byte, out),
        }
    }
}

/// Writes the digits of a national-prefix formatting rule.
fn expand_rule(rule: &str, first_group: &str, national_prefix: &str, out: &mut Vec<u8>) {
    let mut rest = rule;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("$NP") {
            push_digits(national_prefix, out);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("$FG") {
            push_digits(first_group, out);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("$CC") {
            rest = after;
        } else {
            push_digits_byte(rest.as_bytes()[0], out);
            rest = &rest[1..];
        }
    }
}

fn push_digits(text: &str, out: &mut Vec<u8>) {
    out.extend(text.bytes().filter(u8::is_ascii_digit));
}

fn push_digits_byte(byte: u8, out: &mut Vec<u8>) {
    if byte.is_ascii_digit() {
        out.push(byte);
    }
}

/// Whether a stripped national number is kept: _test_number_length on the
/// general description must not say too short, local-only or invalid
/// length (too long is kept, as in libphonenumber).
fn keeps_stripped(meta: &Metadata, national: &str) -> bool {
    let general = meta.descriptors().general();
    let length = u16::try_from(national.len()).unwrap_or(u16::MAX);
    if general.possible_local_length().contains(&length) {
        return false;
    }
    let possible = general.possible_length();
    let (Some(&shortest), Some(&longest)) = (possible.first(), possible.last()) else {
        return true;
    };
    length == shortest || length > longest || (length > shortest && possible.contains(&length))
}

/// A libphonenumber transform rule ("9$1") in `regex` replacement syntax:
/// "$1" becomes "${1}", so a digit after it is not read as part of the name.
fn braced_groups(rule: &str) -> String {
    let mut out = String::with_capacity(rule.len() + 4);
    let mut chars = rule.chars().peekable();
    while let Some(ch) = chars.next() {
        match chars.peek() {
            Some(digit) if ch == '$' && digit.is_ascii_digit() => {
                out.push_str("${");
                out.push(*digit);
                out.push('}');
                chars.next();
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_groups_are_braced() {
        assert_eq!(braced_groups("9$1"), "9${1}");
        assert_eq!(braced_groups("$1$2 x$"), "${1}${2} x$");
    }

    #[test]
    fn errors_use_python_wording() {
        assert!(ParseError::TooLong.message().starts_with("(4) "));
    }
}
