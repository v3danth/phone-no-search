//! The read-only snapshot the server answers from, loaded from SQLite.
//!
//! The database is reference data that changes only when
//! `scripts/build_db.py` runs, so it is read once into memory and every
//! request is answered without a query, a lock or a refcount. A rebuild is
//! picked up with SIGHUP (see main.rs), which swaps in a new snapshot.

use std::error::Error;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, OpenFlags};
use rustc_hash::FxHashMap;

use crate::json;

/// The table layout this build understands; matches build_db.SCHEMA_VERSION.
pub const SCHEMA_VERSION: i64 = 1;
/// 10-digit Indian mobiles start with 6-9, so blocks run 60000..=99999.
pub const FIRST_BLOCK: u64 = 60_000;
pub const BLOCK_COUNT: usize = 40_000;

pub type LoadError = Box<dyn Error + Send + Sync>;

/// What the offline sources say about one 5-digit India mobile block.
pub enum Block {
    /// A source names an operator. `body` is the encoded
    /// `"location":..,"carrier":..,"line_type":"mobile"` plus every member
    /// after it, ready to copy into a response.
    Known { body: Box<[u8]> },
    /// As Known, but the newest source has no operator name, so the
    /// number's own libphonenumber carrier goes between the two parts.
    KnownWithoutCarrier {
        location: Box<[u8]>,
        tail: Box<[u8]>,
    },
    /// No source has the block; `note` is the encoded `,"note":".."` member.
    Unknown { note: Box<[u8]> },
}

/// Longest-prefix lookup over E.164 digits, like libphonenumber's
/// geocoder and carrier mappers.
pub struct PrefixMap {
    /// Prefix digits read as an integer -> index into `names`. Prefixes start
    /// with a country code, never with 0, so the integer is unique per prefix.
    index: FxHashMap<u64, u32>,
    /// Interned names, each already a JSON string literal.
    names: Vec<Box<[u8]>>,
    longest: usize,
}

impl PrefixMap {
    pub fn new(rows: impl IntoIterator<Item = (u64, String)>, longest: usize) -> Self {
        let mut index = FxHashMap::default();
        let mut names = Vec::new();
        let mut interned: FxHashMap<String, u32> = FxHashMap::default();
        for (prefix, name) in rows {
            let id = *interned.entry(name).or_insert_with_key(|name| {
                names.push(json::quoted(name));
                (names.len() - 1) as u32
            });
            index.insert(prefix, id);
        }
        index.shrink_to_fit();
        Self {
            index,
            names,
            longest,
        }
    }

    /// The encoded name for the longest listed prefix of `digits`.
    ///
    /// Dropping the last digit of the integer is the same as shortening the
    /// prefix by one, so each step is a division and one hash probe.
    pub fn longest_match(&self, digits: &[u8]) -> Option<&[u8]> {
        let len = digits.len().min(self.longest);
        let mut value = digits_value(&digits[..len])?;
        for _ in 0..len {
            if let Some(&id) = self.index.get(&value) {
                return Some(&self.names[id as usize]);
            }
            value /= 10;
        }
        None
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }
}

/// ASCII digits as an integer, or None for any other byte or overflow.
fn digits_value(digits: &[u8]) -> Option<u64> {
    digits.iter().try_fold(0u64, |acc, &d| {
        if !d.is_ascii_digit() {
            return None;
        }
        acc.checked_mul(10)?.checked_add(u64::from(d - b'0'))
    })
}

pub struct Snapshot {
    blocks: Box<[Block]>,
    pub geo: PrefixMap,
    pub carrier: PrefixMap,
    /// Region code -> encoded English name.
    regions: FxHashMap<Box<str>, Box<[u8]>>,
    /// Number (country code + national) -> encoded `"reported_spam":true,..`.
    spam: FxHashMap<Box<str>, Box<[u8]>>,
    /// Encoded `,"note":".."` for a mobile outside every block.
    pub note_unallocated: Box<[u8]>,
    /// The /healthz body.
    pub health: bytes::Bytes,
    /// libphonenumber's PhoneNumberMetadata.xml from the release the Python
    /// package uses. Each worker thread parses its own copy (see lookup.rs).
    pub metadata_xml: Box<str>,
    /// Unique per load, so a thread can tell its parsed metadata is stale.
    pub generation: u64,
}

const EMPTY_NAME: &[u8] = b"\"\"";

impl Snapshot {
    /// The block for a 10-digit national number starting 6-9.
    pub fn block(&self, national: u64) -> Option<&Block> {
        let index = (national / 100_000).checked_sub(FIRST_BLOCK)?;
        self.blocks.get(index as usize)
    }

    /// Encoded English name of a region, or `""` when it has none.
    pub fn region_name(&self, region: &str) -> &[u8] {
        self.regions
            .get(region)
            .map_or(EMPTY_NAME, |name| &name[..])
    }

    pub fn spam_report(&self, number: &str) -> Option<&[u8]> {
        self.spam.get(number).map(|fields| &fields[..])
    }
}

/// Reads the whole database into a snapshot.
///
/// # Errors
/// The file is missing or unreadable, has another schema version, or holds
/// rows this server does not expect.
///
/// Opened read-only and `immutable=1`: the file is replaced atomically by the
/// build script and never written in place, so SQLite can skip locking.
pub fn load(path: &Path) -> Result<Snapshot, LoadError> {
    let uri = format!("file:{}?immutable=1", uri_path(path));
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&uri, flags)
        .map_err(|err| format!("open {}: {err}", path.display()))?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(format!(
            "{} has schema {version}, this server reads {SCHEMA_VERSION}; rerun scripts/build_db.py",
            path.display()
        )
        .into());
    }
    let meta = load_meta(&conn)?;
    let setting = |key: &str| -> Result<&str, LoadError> {
        meta.get(key)
            .map(String::as_str)
            .ok_or_else(|| format!("meta.{key} missing").into())
    };
    let blocks = load_blocks(&conn)?;
    let geo = PrefixMap::new(
        load_prefixes(&conn, "geo")?,
        setting("geo_longest_prefix")?.parse()?,
    );
    let carrier = PrefixMap::new(
        load_prefixes(&conn, "carrier")?,
        setting("carrier_longest_prefix")?.parse()?,
    );
    let regions = load_regions(&conn)?;
    let spam = load_spam(&conn)?;
    let note_unallocated = note_member(setting("note_unallocated")?);
    let health = health_body(
        setting("built_at")?,
        setting("phonenumbers_version")?,
        &blocks,
    );
    let metadata_xml: Box<str> = setting("libphonenumber_xml")?.into();
    // Parse once here so a bad file fails the load, not the first request.
    phonenumber::metadata::Database::parse(&*metadata_xml)
        .map_err(|err| format!("libphonenumber metadata: {err}"))?;
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    Ok(Snapshot {
        blocks,
        geo,
        carrier,
        regions,
        spam,
        note_unallocated,
        health,
        metadata_xml,
        generation,
    })
}

static GENERATION: AtomicU64 = AtomicU64::new(1);

/// A filesystem path made safe inside a `file:` URI.
fn uri_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            _ => out.push(ch),
        }
    }
    out
}

fn load_meta(conn: &Connection) -> Result<FxHashMap<String, String>, LoadError> {
    let mut stmt = conn.prepare("SELECT key, value FROM meta")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn load_blocks(conn: &Connection) -> Result<Box<[Block]>, LoadError> {
    let mut stmt = conn.prepare(
        "SELECT block, kind, location, carrier, tail, note FROM in_block ORDER BY block",
    )?;
    let mut rows = stmt.query([])?;
    let mut blocks = Vec::with_capacity(BLOCK_COUNT);
    while let Some(row) = rows.next()? {
        let block = u64::try_from(row.get::<_, i64>(0)?)?;
        if block != FIRST_BLOCK + blocks.len() as u64 {
            return Err(format!("in_block is not contiguous at {block}").into());
        }
        let kind: i64 = row.get(1)?;
        let location: Option<String> = row.get(2)?;
        let carrier: Option<String> = row.get(3)?;
        let tail: Option<String> = row.get(4)?;
        let note: Option<String> = row.get(5)?;
        blocks.push(match (kind, location, tail) {
            (1, Some(location), Some(tail)) => known_block(&location, carrier.as_deref(), &tail),
            (0, _, _) => Block::Unknown {
                note: note_member(&note.ok_or_else(|| format!("block {block}: no note"))?),
            },
            _ => return Err(format!("block {block}: unexpected row shape").into()),
        });
    }
    if blocks.len() != BLOCK_COUNT {
        return Err(format!("in_block has {} rows, want {BLOCK_COUNT}", blocks.len()).into());
    }
    Ok(blocks.into_boxed_slice())
}

fn known_block(location: &str, carrier: Option<&str>, tail: &str) -> Block {
    let location = json::quoted(location);
    let Some(carrier) = carrier else {
        return Block::KnownWithoutCarrier {
            location,
            tail: tail.as_bytes().into(),
        };
    };
    let mut body = Vec::with_capacity(location.len() + carrier.len() + tail.len() + 48);
    body.extend_from_slice(b"\"location\":");
    body.extend_from_slice(&location);
    body.extend_from_slice(b",\"carrier\":");
    json::push_str(&mut body, carrier);
    body.extend_from_slice(b",\"line_type\":\"mobile\"");
    body.extend_from_slice(tail.as_bytes());
    Block::Known {
        body: body.into_boxed_slice(),
    }
}

fn note_member(note: &str) -> Box<[u8]> {
    let mut out = b",\"note\":".to_vec();
    json::push_str(&mut out, note);
    out.into_boxed_slice()
}

fn load_prefixes(conn: &Connection, table: &str) -> Result<Vec<(u64, String)>, LoadError> {
    // `table` is one of two literals from this file, never caller input.
    let mut stmt = conn.prepare(&format!("SELECT prefix, name FROM {table}"))?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.map(|row| {
        let (prefix, name) = row?;
        Ok((
            u64::try_from(prefix).map_err(|_| format!("{table}: negative prefix {prefix}"))?,
            name,
        ))
    })
    .collect()
}

fn load_regions(conn: &Connection) -> Result<FxHashMap<Box<str>, Box<[u8]>>, LoadError> {
    let mut stmt = conn.prepare("SELECT code, name FROM region")?;
    let rows = stmt.query_map([], |row| {
        let code: String = row.get(0)?;
        let name: String = row.get(1)?;
        Ok((code.into_boxed_str(), json::quoted(&name)))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn load_spam(conn: &Connection) -> Result<FxHashMap<Box<str>, Box<[u8]>>, LoadError> {
    let mut stmt = conn.prepare("SELECT number, source, updated FROM spam")?;
    let rows = stmt.query_map([], |row| {
        let number: String = row.get(0)?;
        let source: String = row.get(1)?;
        let updated: String = row.get(2)?;
        Ok((number.into_boxed_str(), spam_fields(&source, &updated)))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Encoded members for a reported number, skipping empty ones as spam.py does.
fn spam_fields(source: &str, updated: &str) -> Box<[u8]> {
    let mut out = b"\"reported_spam\":true".to_vec();
    if !source.is_empty() {
        out.extend_from_slice(b",\"spam_source\":");
        json::push_str(&mut out, source);
    }
    if !updated.is_empty() {
        out.extend_from_slice(b",\"spam_updated\":");
        json::push_str(&mut out, updated);
    }
    out.into_boxed_slice()
}

fn health_body(built_at: &str, data_version: &str, blocks: &[Block]) -> bytes::Bytes {
    let known = blocks
        .iter()
        .filter(|b| !matches!(b, Block::Unknown { .. }))
        .count();
    let mut out = b"{\"ok\":true,\"built_at\":".to_vec();
    json::push_str(&mut out, built_at);
    out.extend_from_slice(b",\"libphonenumber\":");
    json::push_str(&mut out, data_version);
    out.extend_from_slice(b",\"known_blocks\":");
    out.extend_from_slice(itoa::Buffer::new().format(known).as_bytes());
    out.push(b'}');
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> PrefixMap {
        PrefixMap::new(
            [(91, "India".to_string()), (9180, "Bangalore".to_string())],
            9,
        )
    }

    #[test]
    fn longest_prefix_wins() {
        assert_eq!(
            map().longest_match(b"918012345678"),
            Some(&b"\"Bangalore\""[..])
        );
        assert_eq!(
            map().longest_match(b"919912345678"),
            Some(&b"\"India\""[..])
        );
        assert_eq!(map().longest_match(b"4420"), None);
    }

    #[test]
    fn short_input_matches_whole() {
        assert_eq!(map().longest_match(b"91"), Some(&b"\"India\""[..]));
        assert_eq!(map().longest_match(b""), None);
    }

    #[test]
    fn non_digits_never_match() {
        assert_eq!(map().longest_match(b"91a0"), None);
    }

    #[test]
    fn uri_path_escapes_query_characters() {
        assert_eq!(
            uri_path(Path::new("/a b/x?y#z%.db")),
            "/a b/x%3fy%23z%25.db"
        );
    }
}
