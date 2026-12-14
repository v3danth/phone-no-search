//! Routes and request handling for the lookup API.
//!
//!   GET  /v1/lookup/{number}      one result object
//!   GET  /v1/lookup?number=...    the same, for clients that prefer a query
//!   POST /v1/lookup               a JSON array of strings, or one number per
//!                                 line; returns an array in the same order
//!   GET  /healthz                 data versions and block count

use std::borrow::Cow;
use std::convert::Infallible;
use std::path::PathBuf;

use arc_swap::ArcSwap;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{HeaderValue, CONTENT_TYPE};
use hyper::{Method, Request, Response, StatusCode};

use crate::data::Snapshot;
use crate::lookup::write_lookup;

pub type Body = Full<Bytes>;

/// A batch is bounded in bytes and in numbers so one request cannot hold a
/// worker for long.
pub const MAX_BATCH_BYTES: usize = 64 * 1024;
pub const MAX_BATCH_NUMBERS: usize = 1000;
/// India answers measured 239 B (p10), 827 B (median), 1.5 KB (p90) and
/// 2.3 KB (largest), with the block history making up most of it.
/// One reservation of the largest size means a single lookup never regrows
/// its buffer.
const SINGLE_CAPACITY: usize = 2304;
/// A batch reserves about the median per number and lets the Vec grow.
const BATCH_CAPACITY_PER_NUMBER: usize = 1024;

const PATH_PREFIX: &str = "/v1/lookup/";

// Error bodies are constants, built at compile time.
const NOT_FOUND: &[u8] = br#"{"error":"not found"}"#;
const METHOD_NOT_ALLOWED: &[u8] = br#"{"error":"method not allowed"}"#;
const MISSING_NUMBER: &[u8] = br#"{"error":"pass ?number= or /v1/lookup/{number}"}"#;
const BAD_ENCODING: &[u8] = br#"{"error":"number is not valid percent-encoded UTF-8"}"#;
const TOO_LARGE: &[u8] = br#"{"error":"batch body over 64 KiB"}"#;
const TOO_MANY: &[u8] = br#"{"error":"batch over 1000 numbers"}"#;
const BAD_BATCH: &[u8] =
    br#"{"error":"send a JSON array of strings or one number per line, as UTF-8"}"#;

/// Server state shared by every connection. Leaked once at startup, so
/// handlers hold a plain `&'static` with no refcount traffic.
pub struct App {
    pub snapshot: ArcSwap<Snapshot>,
    pub db_path: PathBuf,
}

enum Route {
    Health,
    LookupQuery,
    LookupPath,
    LookupBatch,
    MethodNotAllowed,
    NotFound,
}

fn route(method: &Method, path: &str) -> Route {
    match (method, path) {
        (&Method::GET, "/healthz") => Route::Health,
        (&Method::GET, "/v1/lookup") => Route::LookupQuery,
        (&Method::POST, "/v1/lookup") => Route::LookupBatch,
        (&Method::GET, p) if p.starts_with(PATH_PREFIX) => Route::LookupPath,
        (_, "/healthz" | "/v1/lookup") => Route::MethodNotAllowed,
        (_, p) if p.starts_with(PATH_PREFIX) => Route::MethodNotAllowed,
        _ => Route::NotFound,
    }
}

pub async fn handle(
    app: &'static App,
    req: Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    let response = match route(req.method(), req.uri().path()) {
        Route::Health => json(StatusCode::OK, app.snapshot.load().health.clone()),
        Route::LookupQuery => match query_number(req.uri().query()) {
            Param::Value(raw) => single(app, &raw),
            Param::BadEncoding => constant(StatusCode::BAD_REQUEST, BAD_ENCODING),
            Param::Absent => constant(StatusCode::BAD_REQUEST, MISSING_NUMBER),
        },
        Route::LookupPath => match &req.uri().path()[PATH_PREFIX.len()..] {
            "" => constant(StatusCode::BAD_REQUEST, MISSING_NUMBER),
            segment => match percent_decode(segment) {
                Some(raw) => single(app, &raw),
                None => constant(StatusCode::BAD_REQUEST, BAD_ENCODING),
            },
        },
        Route::LookupBatch => batch(app, req).await,
        Route::MethodNotAllowed => constant(StatusCode::METHOD_NOT_ALLOWED, METHOD_NOT_ALLOWED),
        Route::NotFound => constant(StatusCode::NOT_FOUND, NOT_FOUND),
    };
    Ok(response)
}

fn single(app: &App, raw: &str) -> Response<Body> {
    let snapshot = app.snapshot.load();
    let mut out = Vec::with_capacity(SINGLE_CAPACITY);
    write_lookup(&snapshot, raw, &mut out);
    json(StatusCode::OK, out.into())
}

async fn batch(app: &App, req: Request<Incoming>) -> Response<Body> {
    let body = match Limited::new(req.into_body(), MAX_BATCH_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => return constant(StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE),
    };
    let Some(numbers) = batch_numbers(&body) else {
        return constant(StatusCode::BAD_REQUEST, BAD_BATCH);
    };
    if numbers.len() > MAX_BATCH_NUMBERS {
        return constant(StatusCode::PAYLOAD_TOO_LARGE, TOO_MANY);
    }
    let snapshot = app.snapshot.load();
    let mut out = Vec::with_capacity(2 + numbers.len() * BATCH_CAPACITY_PER_NUMBER);
    out.push(b'[');
    for (i, raw) in numbers.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_lookup(&snapshot, raw, &mut out);
    }
    out.push(b']');
    json(StatusCode::OK, out.into())
}

/// The numbers in a batch body: a JSON array of strings, or one per line
/// (blank lines skipped). None when the body is neither.
fn batch_numbers(body: &[u8]) -> Option<Vec<Cow<'_, str>>> {
    let text = std::str::from_utf8(body).ok()?;
    if text.trim_start().starts_with('[') {
        let list: Vec<String> = serde_json::from_str(text).ok()?;
        return Some(list.into_iter().map(Cow::Owned).collect());
    }
    Some(
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(Cow::Borrowed)
            .collect(),
    )
}

#[derive(Debug, PartialEq)]
enum Param {
    Absent,
    BadEncoding,
    Value(String),
}

/// The decoded `number` query parameter. '+' stays '+' (not a space),
/// because callers write "?number=+91..." and mean the plus sign.
fn query_number(query: Option<&str>) -> Param {
    let raw = query.and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("number=")));
    match raw.map(percent_decode) {
        None => Param::Absent,
        Some(None) => Param::BadEncoding,
        Some(Some(value)) => Param::Value(value),
    }
}

/// Percent-decodes `s` into UTF-8; None on a bad escape or invalid UTF-8.
pub fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if !bytes.contains(&b'%') {
        return Some(s.to_owned());
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            out.push(hex_value(hex[0])? << 4 | hex_value(hex[1])?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn json(status: StatusCode, body: Bytes) -> Response<Body> {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn constant(status: StatusCode, body: &'static [u8]) -> Response<Body> {
    json(status, Bytes::from_static(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_escapes_and_keeps_plus() {
        assert_eq!(percent_decode("%2B91%2098").as_deref(), Some("+91 98"));
        assert_eq!(percent_decode("+9198").as_deref(), Some("+9198"));
    }

    #[test]
    fn rejects_bad_escapes() {
        assert_eq!(percent_decode("%2"), None);
        assert_eq!(percent_decode("%zz"), None);
        assert_eq!(percent_decode("%ff"), None);
    }

    #[test]
    fn finds_number_parameter() {
        assert_eq!(
            query_number(Some("a=1&number=%2B1650")),
            Param::Value("+1650".into())
        );
        assert_eq!(query_number(Some("number=%zz")), Param::BadEncoding);
        assert_eq!(query_number(Some("a=1")), Param::Absent);
        assert_eq!(query_number(None), Param::Absent);
    }

    #[test]
    fn batch_accepts_json_or_lines() {
        let json = batch_numbers(br#"["91", "+1"]"#).unwrap();
        assert_eq!(json, ["91", "+1"]);
        let lines = batch_numbers(b"91\n\n +1 \n").unwrap();
        assert_eq!(lines, ["91", "+1"]);
        assert!(batch_numbers(b"[1, 2]").is_none());
        assert!(batch_numbers(b"\xff").is_none());
    }

    #[test]
    fn routes() {
        assert!(matches!(
            route(&Method::GET, "/v1/lookup/919"),
            Route::LookupPath
        ));
        assert!(matches!(
            route(&Method::POST, "/v1/lookup/919"),
            Route::MethodNotAllowed
        ));
        assert!(matches!(
            route(&Method::DELETE, "/v1/lookup"),
            Route::MethodNotAllowed
        ));
        assert!(matches!(route(&Method::GET, "/nope"), Route::NotFound));
    }
}
