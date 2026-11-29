//! Binary API log format (`MLOG`).
//!
//! Chat APIs are stateless: every turn re-sends the entire conversation plus the
//! (identical) tool and system blocks. Logging each request verbatim is O(K²) in
//! turns and mostly duplicate bytes. This format stores each request/response
//! once and byte-exactly, so the raw wire message is always recoverable for
//! debugging, while repeated content is deduplicated.
//!
//! Two dedup strategies share one file:
//! - **Fragment interning** (providers that hand us [`Fragments`], e.g. Anthropic):
//!   the `messages` array is split at message boundaries, each fragment interned
//!   once as a `DEF` and referenced by id. Immune to Anthropic's sliding
//!   `cache_control` window — only the messages whose bytes actually changed get
//!   re-emitted.
//! - **Byte diff** (every other provider): each request is stored as a
//!   prefix/suffix patch against the previous request's raw bytes.
//!
//! Either way the reconstructed bytes equal exactly what went over the wire.
//!
//! ## Layout (little-endian)
//! ```text
//! File:   "MLOG" | u8 version
//! Record: u64 ts_ms | u8 type | u32 len | payload      (type & 0x80 => payload is zstd)
//!   REQ_FULL  (1)  u32 uri_len | uri | body
//!   REQ_PATCH (2)  u32 uri_len | uri | u32 prefix | u32 suffix | diff   (patch over body)
//!   RESPONSE  (3)  u16 status  | u32 ct_len | content_type | body
//!   DEF       (4)  u32 id | blob                                        (intern one fragment)
//!   REQ_REFS  (5)  u32 uri_len | uri | u32 pre_id | u32 n | n×u32 msg_id | u32 post_id
//!   REQ_HEAD  (6)  u32 method_len | method | headers                    (head of the next REQ_*)
//!   RESP_HEAD (7)  lp remote | lp local | lp version | headers          (head of the next RESPONSE)
//!   WIRE      (8)  u64 transfer | u8 kind | payload                     (one curl debug event)
//!     INFO       (0)  text                                              (resolve, connect, TLS, reuse)
//!     HEADER_OUT (1)  bytes                                             (request head as sent)
//!     DATA_OUT   (2)  u32 len                                           (bytes are the REQ_* body)
//!     IN         (3)  bytes                                             (received, before decoding)
//!   TRANSFER  (9)  u64 transfer                                         (correlates next REQ/RESP with WIRE)
//!   headers:       u32 n | n×(lp name | lp value)                       (lp = u32 len | bytes)
//! ```
//! A `REQ_REFS` body reconstructs as `pre + messages.join(",") + post`.
//!
//! A head record is written in the same locked append as the record it
//! describes. `remote`/`local` are the socket addresses (`ip:port`) curl
//! reported for the connection that carried the response, empty when unknown.
//! Headers are the ones handed to and returned by the HTTP client; credential
//! values ([`SECRET_HEADERS`]) are replaced by their length.
//!
//! `WIRE` records are curl's own account of a transfer, in the order and at the
//! time it happened, between the request and response records they belong to.
//! `transfer` tells concurrent requests of one session apart. Sent body bytes
//! are counted, not repeated: storing them per chunk would bring back the
//! O(K²) growth this format exists to avoid. Readers skip
//! record types they do not know, so files written before head records
//! existed, and files with later additions, both stay readable.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::mem;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::Value;

pub const MAGIC: &[u8; 4] = b"MLOG";
pub const VERSION: u8 = 1;

const REQ_FULL: u8 = 1;
const REQ_PATCH: u8 = 2;
const RESPONSE: u8 = 3;
const DEF: u8 = 4;
const REQ_REFS: u8 = 5;
const REQ_HEAD: u8 = 6;
const RESP_HEAD: u8 = 7;
const WIRE: u8 = 8;
const TRANSFER: u8 = 9;
const COMPRESSED: u8 = 0x80;
const TYPE_MASK: u8 = 0x7f;

/// Only bother compressing payloads above this size; below it zstd framing
/// overhead usually outweighs the gain.
const COMPRESS_THRESHOLD: usize = 256;
const ZSTD_LEVEL: i32 = 3;

const CONTENT_TYPE_HEADER: &str = "content-type";

const WIRE_INFO: u8 = 0;
const WIRE_HEADER_OUT: u8 = 1;
const WIRE_DATA_OUT: u8 = 2;
const WIRE_IN: u8 = 3;

/// isahc reports curl's sent and received bytes on this target, escaped with
/// [`std::ascii::escape_default`] behind a direction prefix. Everything else it
/// logs for a transfer is one of curl's informational lines.
pub const CURL_BYTES_TARGET: &str = "isahc::wire";
const CURL_OUT_PREFIX: &str = ">> ";
const CURL_IN_PREFIX: &str = "<< ";
const HEAD_END: &[u8] = b"\r\n\r\n";
const LINE_END: &[u8] = b"\r\n";

/// Headers whose value is a credential. The log keeps the name and the value's
/// length, never the value.
pub const SECRET_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
    "x-amz-security-token",
    "cookie",
    "set-cookie",
];

pub type Headers = Vec<(String, Vec<u8>)>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestHead {
    pub transfer: Option<u64>,
    pub method: String,
    pub headers: Headers,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponseHead {
    pub transfer: Option<u64>,
    pub remote_addr: Option<SocketAddr>,
    pub local_addr: Option<SocketAddr>,
    pub version: String,
    pub headers: Headers,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireEvent {
    Info(String),
    HeaderOut(Vec<u8>),
    DataOut(u32),
    In(Vec<u8>),
}

impl WireEvent {
    /// Decode one isahc debug event. A request head is the only thing curl
    /// sends that ends in a blank line: the JSON bodies that follow it cannot
    /// contain a raw CR.
    pub fn from_curl(target: &str, message: &str) -> Option<Self> {
        if target != CURL_BYTES_TARGET {
            return Some(Self::Info(message.to_owned()));
        }
        if let Some(sent) = message.strip_prefix(CURL_OUT_PREFIX) {
            let bytes = unescape_ascii(sent);
            return Some(if bytes.ends_with(HEAD_END) {
                Self::HeaderOut(redact_header_lines(&bytes))
            } else {
                Self::DataOut(bytes.len() as u32)
            });
        }
        let bytes = unescape_ascii(message.strip_prefix(CURL_IN_PREFIX)?);
        let is_header_line =
            bytes.iter().filter(|&&b| b == b'\n').count() == 1 && bytes.ends_with(LINE_END);
        Some(Self::In(if is_header_line {
            redact_header_lines(&bytes)
        } else {
            bytes
        }))
    }
}

/// Inverse of [`std::ascii::escape_default`].
fn unescape_ascii(escaped: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(escaped.len());
    let mut bytes = escaped.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        match bytes.next() {
            Some(b't') => out.push(b'\t'),
            Some(b'r') => out.push(b'\r'),
            Some(b'n') => out.push(b'\n'),
            Some(b'x') => {
                let hex = [bytes.next(), bytes.next()].map(|d| {
                    d.and_then(|d| char::from(d).to_digit(16))
                        .unwrap_or_default() as u8
                });
                out.push(hex[0] << 4 | hex[1]);
            }
            Some(literal) => out.push(literal),
            None => out.push(byte),
        }
    }
    out
}

fn redact_header_lines(head: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(head.len());
    for line in head.split_inclusive(|&b| b == b'\n') {
        let body = line.strip_suffix(LINE_END).unwrap_or(line);
        let mask = body.iter().position(|&b| b == b':').and_then(|colon| {
            let name = std::str::from_utf8(&body[..colon]).ok()?;
            let value = body[colon + 1..].trim_ascii();
            Some((name, redacted(name, value)?))
        });
        match mask {
            Some((name, mask)) => {
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(b": ");
                out.extend_from_slice(mask.as_bytes());
                out.extend_from_slice(&line[body.len()..]);
            }
            None => out.extend_from_slice(line),
        }
    }
    out
}

impl ResponseHead {
    fn content_type(&self) -> &[u8] {
        self.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(CONTENT_TYPE_HEADER))
            .map_or(&[], |(_, value)| value)
    }
}

/// Per-message wire fragments whose concatenation is byte-identical to the sent
/// body: `preamble + messages.join(",") + postamble`. Produced by
/// [`fragment_body`]; the caller verifies the reconstruction before use.
pub struct Fragments {
    pub preamble: Vec<u8>,
    pub messages: Vec<Vec<u8>>,
    pub postamble: Vec<u8>,
}

impl Fragments {
    /// Reconstruct the exact body bytes these fragments came from.
    pub fn reconstruct(&self) -> Vec<u8> {
        let sep = self.messages.len().saturating_sub(1);
        let cap = self.preamble.len()
            + self.postamble.len()
            + sep
            + self.messages.iter().map(Vec::len).sum::<usize>();
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&self.preamble);
        for (i, m) in self.messages.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            out.extend_from_slice(m);
        }
        out.extend_from_slice(&self.postamble);
        out
    }

    /// Zero-allocation byte-exact check against `raw`.
    pub fn matches_raw(&self, raw: &[u8]) -> bool {
        let sep = self.messages.len().saturating_sub(1);
        let expected_len = self.preamble.len()
            + self.postamble.len()
            + sep
            + self.messages.iter().map(Vec::len).sum::<usize>();
        if raw.len() != expected_len {
            return false;
        }
        let Some(mut rest) = raw.strip_prefix(self.preamble.as_slice()) else {
            return false;
        };
        for (i, m) in self.messages.iter().enumerate() {
            if i > 0 {
                let Some(after_comma) = rest.strip_prefix(b",") else {
                    return false;
                };
                rest = after_comma;
            }
            let Some(after_msg) = rest.strip_prefix(m.as_slice()) else {
                return false;
            };
            rest = after_msg;
        }
        rest == self.postamble.as_slice()
    }
}

/// Borrows a JSON object and serializes `array_key` as `[]` without cloning
/// the rest of the body (notably the growing `messages` array).
struct EmptyArrayTemplate<'a> {
    map: &'a serde_json::Map<String, Value>,
    array_key: &'a str,
}

impl Serialize for EmptyArrayTemplate<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut ser = serializer.serialize_map(Some(self.map.len()))?;
        for (k, v) in self.map {
            if k == self.array_key {
                ser.serialize_entry(k, &[0u8; 0][..])?;
            } else {
                ser.serialize_entry(k, v)?;
            }
        }
        ser.end()
    }
}

/// Split a request body into interned-per-message fragments.
///
/// `array_key` names the messages array (`"messages"`, `"contents"`, …). Returns
/// `None` if the body has no such array or the boundaries can't be located; the
/// caller then falls back to a full/patch record. The result is only trusted
/// after checking [`Fragments::matches_raw`] equals the real bytes, so a wrong
/// guess degrades compression but never fidelity.
pub fn fragment_body(body: &Value, array_key: &str) -> Option<Fragments> {
    let map = body.as_object()?;
    let arr = map.get(array_key)?.as_array()?;
    let messages: Vec<Vec<u8>> = arr
        .iter()
        .map(serde_json::to_vec)
        .collect::<Result<_, _>>()
        .ok()?;

    // Serialize the same body with an empty array in place of the messages,
    // without cloning the messages array itself. Everything outside the array
    // keeps byte-identical serialization; split around the `[]` bytes.
    let tmpl = serde_json::to_vec(&EmptyArrayTemplate { map, array_key }).ok()?;

    let needle = format!("\"{array_key}\":[]");
    let pos = find(&tmpl, needle.as_bytes())?;
    let bracket_open = pos + needle.len() - 2; // index of '['
    let preamble = tmpl[..=bracket_open].to_vec(); // ends with '['
    let postamble = tmpl[bracket_open + 1..].to_vec(); // starts with ']'

    Some(Fragments {
        preamble,
        messages,
        postamble,
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SessionLog {
    /// Raw bytes of the previous request, for prefix/suffix diffing.
    last_body: Vec<u8>,
    /// Interned fragment bytes -> id.
    blobs: HashMap<Vec<u8>, u32>,
    next_id: u32,
    /// Handle kept open across records; `with_session_file` reopens it when
    /// `None` (first use, or after an error dropped it).
    file: Option<File>,
    /// Reusable zstd compression context so records above `COMPRESS_THRESHOLD`
    /// do not reallocate a `ZSTD_CCtx` on every write.
    compressor: Option<zstd::bulk::Compressor<'static>>,
    /// Reusable framing buffer so header + payload land in one atomic append.
    frame_buf: Vec<u8>,
}

/// Keyed by the session's current log file.
static SESSIONS: LazyLock<Mutex<HashMap<PathBuf, SessionLog>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Longest common prefix/suffix diff of `new` against `old`.
pub fn compute_patch(old: &[u8], new: &[u8]) -> (u32, u32, Vec<u8>) {
    let min_len = old.len().min(new.len());
    let mut prefix = 0;
    while prefix < min_len && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let max_suffix = min_len - prefix;
    let mut suffix = 0;
    while suffix < max_suffix && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
        suffix += 1;
    }
    let diff = new[prefix..new.len() - suffix].to_vec();
    (prefix as u32, suffix as u32, diff)
}

fn open_append(path: &Path) -> std::io::Result<(File, bool)> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let existing = file.metadata()?.len() > 0;
    if !existing {
        let mut hdr = [0u8; 5];
        hdr[..4].copy_from_slice(MAGIC);
        hdr[4] = VERSION;
        file.write_all(&hdr)?;
    }
    Ok((file, existing))
}

/// Hydrate interning and diff state from an existing `.mlog` file when a new
/// process resumes appending to it, so `DEF` ids never collide and shared
/// context (system prompt, tools, prior turns) is deduplicated immediately.
fn hydrate_session(path: &Path, sess: &mut SessionLog) {
    let Ok(data) = std::fs::read(path) else {
        return;
    };
    let mut cur = Cursor { buf: &data, pos: 0 };
    let Some(magic) = cur.take(4) else {
        return;
    };
    let Some(ver) = cur.take(1) else {
        return;
    };
    if magic != MAGIC || ver[0] != VERSION {
        return;
    }

    let mut id_to_blob: HashMap<u32, Vec<u8>> = HashMap::new();
    let mut max_id: Option<u32> = None;
    let mut last_body: Vec<u8> = Vec::new();

    while cur.pos < data.len() {
        let Some(_ts_ms) = cur.u64() else { break };
        let Some(rtype_slice) = cur.take(1) else {
            break;
        };
        let rtype = rtype_slice[0];
        let Some(len) = cur.u32().map(|n| n as usize) else {
            break;
        };
        let Some(raw) = cur.take(len) else { break };
        let payload = if rtype & COMPRESSED != 0 {
            match zstd::stream::decode_all(raw) {
                Ok(p) => p,
                Err(_) => break,
            }
        } else {
            raw.to_vec()
        };
        let mut p = Cursor {
            buf: &payload,
            pos: 0,
        };
        match rtype & TYPE_MASK {
            DEF => {
                if let Some(id) = p.u32() {
                    let blob = payload[p.pos..].to_vec();
                    max_id = Some(max_id.map_or(id, |m| m.max(id)));
                    id_to_blob.insert(id, blob);
                }
            }
            REQ_FULL => {
                if p.lp().is_some() {
                    last_body = payload[p.pos..].to_vec();
                }
            }
            REQ_PATCH => {
                if p.lp().is_some()
                    && let (Some(prefix), Some(suffix)) = (p.u32(), p.u32())
                {
                    let (prefix, suffix) = (prefix as usize, suffix as usize);
                    let diff = &payload[p.pos..];
                    if prefix + suffix <= last_body.len() {
                        let mut body = Vec::with_capacity(prefix + diff.len() + suffix);
                        body.extend_from_slice(&last_body[..prefix]);
                        body.extend_from_slice(diff);
                        body.extend_from_slice(&last_body[last_body.len() - suffix..]);
                        last_body = body;
                    }
                }
            }
            REQ_REFS => {
                if p.lp().is_some()
                    && let (Some(pre_id), Some(n)) = (p.u32(), p.u32())
                    && let Some(pre) = id_to_blob.get(&pre_id)
                {
                    let mut msgs = Vec::with_capacity(n as usize);
                    let mut ok = true;
                    for _ in 0..n {
                        match p.u32().and_then(|id| id_to_blob.get(&id)) {
                            Some(m) => msgs.push(m.clone()),
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok
                        && let Some(post_id) = p.u32()
                        && let Some(post) = id_to_blob.get(&post_id)
                    {
                        last_body = Fragments {
                            preamble: pre.clone(),
                            messages: msgs,
                            postamble: post.clone(),
                        }
                        .reconstruct();
                    }
                }
            }
            _ => {}
        }
    }

    sess.blobs.clear();
    for (id, blob) in id_to_blob {
        sess.blobs.insert(blob, id);
    }
    sess.next_id = max_id.map_or(0, |m| m.saturating_add(1));
    sess.last_body = last_body;
}

fn write_record_with(
    file: &mut File,
    compressor: &mut Option<zstd::bulk::Compressor<'static>>,
    frame_buf: &mut Vec<u8>,
    ts_ms: u64,
    rtype: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let compressed = if payload.len() > COMPRESS_THRESHOLD {
        if compressor.is_none() {
            *compressor = zstd::bulk::Compressor::new(ZSTD_LEVEL).ok();
        }
        compressor
            .as_mut()
            .and_then(|c| c.compress(payload).ok())
            .filter(|c| c.len() < payload.len())
    } else {
        None
    };
    let (rtype, bytes) = match &compressed {
        Some(c) => (rtype | COMPRESSED, c.as_slice()),
        None => (rtype, payload),
    };
    frame_buf.clear();
    frame_buf.reserve(13 + bytes.len());
    frame_buf.extend_from_slice(&ts_ms.to_le_bytes());
    frame_buf.push(rtype);
    frame_buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    frame_buf.extend_from_slice(bytes);
    file.write_all(frame_buf)
}

#[cfg(test)]
fn write_record(file: &mut File, ts_ms: u64, rtype: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut compressor = None;
    let mut frame_buf = Vec::new();
    write_record_with(file, &mut compressor, &mut frame_buf, ts_ms, rtype, payload)
}

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(buf: &mut Vec<u8>, b: &[u8]) {
    put_u32(buf, b.len() as u32);
    buf.extend_from_slice(b);
}

fn redacted(name: &str, value: &[u8]) -> Option<String> {
    SECRET_HEADERS
        .iter()
        .any(|secret| name.eq_ignore_ascii_case(secret))
        .then(|| format!("<redacted {} bytes>", value.len()))
}

fn put_headers(buf: &mut Vec<u8>, headers: &Headers) {
    put_u32(buf, headers.len() as u32);
    for (name, value) in headers {
        put_bytes(buf, name.as_bytes());
        match redacted(name, value) {
            Some(mask) => put_bytes(buf, mask.as_bytes()),
            None => put_bytes(buf, value),
        }
    }
}

fn put_addr(buf: &mut Vec<u8>, addr: Option<SocketAddr>) {
    put_bytes(
        buf,
        addr.map(|a| a.to_string()).unwrap_or_default().as_bytes(),
    );
}

/// Run `f` with the session's open log file. The handle stays open across
/// records so a record costs no open/stat syscalls. Any error resets the whole
/// session state: the interning table must never disagree with what reached
/// the disk, and reopening re-hydrates from what is on disk.
fn with_session_file<T>(
    path: &Path,
    f: impl FnOnce(&mut File, &mut SessionLog) -> std::io::Result<T>,
) -> Option<T> {
    let Ok(mut map) = SESSIONS.lock() else {
        return None;
    };
    let sess = map.entry(path.to_path_buf()).or_default();
    let mut held = match sess.file.take() {
        Some(file) => Some(file),
        None => {
            let (file, existing) = open_append(path).ok()?;
            if existing && sess.blobs.is_empty() && sess.last_body.is_empty() {
                hydrate_session(path, sess);
            }
            Some(file)
        }
    };
    let file = held.as_mut()?;
    match f(file, sess) {
        Ok(v) => {
            sess.file = held;
            Some(v)
        }
        Err(_) => {
            *sess = SessionLog::default();
            None
        }
    }
}

/// Log a request. `fragments` (verified byte-exact by `matches_raw`) enables
/// message interning; otherwise the request is diffed against the previous one.
/// Errors are swallowed — logging must never break a request.
pub fn log_request(
    path: &Path,
    ts_ms: u64,
    uri: &str,
    head: &RequestHead,
    raw_body: &[u8],
    fragments: Option<Fragments>,
) {
    // Never trust fragments that don't reproduce the exact bytes: fall back to
    // a byte-exact diff/full record instead.
    let fragments = fragments.filter(|f| f.matches_raw(raw_body));
    let mut head_payload = Vec::new();
    put_bytes(&mut head_payload, head.method.as_bytes());
    put_headers(&mut head_payload, &head.headers);
    let _ = with_session_file(path, |file, sess| {
        if let Some(transfer) = head.transfer {
            write_record_with(
                file,
                &mut sess.compressor,
                &mut sess.frame_buf,
                ts_ms,
                TRANSFER,
                &transfer.to_le_bytes(),
            )?;
        }
        write_record_with(
            file,
            &mut sess.compressor,
            &mut sess.frame_buf,
            ts_ms,
            REQ_HEAD,
            &head_payload,
        )?;
        let written = match fragments {
            Some(frags) => write_refs(file, ts_ms, uri, &frags, sess),
            None => write_diff(file, ts_ms, uri, raw_body, sess),
        };
        if written.is_ok() {
            sess.last_body = raw_body.to_vec();
        }
        written
    });
}

fn write_refs(
    file: &mut File,
    ts_ms: u64,
    uri: &str,
    frags: &Fragments,
    sess: &mut SessionLog,
) -> std::io::Result<()> {
    let pre = intern(file, ts_ms, &frags.preamble, sess)?;
    let mut msg_ids = Vec::with_capacity(frags.messages.len());
    for m in &frags.messages {
        msg_ids.push(intern(file, ts_ms, m, sess)?);
    }
    let post = intern(file, ts_ms, &frags.postamble, sess)?;

    let mut payload = Vec::new();
    put_bytes(&mut payload, uri.as_bytes());
    put_u32(&mut payload, pre);
    put_u32(&mut payload, msg_ids.len() as u32);
    for id in msg_ids {
        put_u32(&mut payload, id);
    }
    put_u32(&mut payload, post);
    write_record_with(
        file,
        &mut sess.compressor,
        &mut sess.frame_buf,
        ts_ms,
        REQ_REFS,
        &payload,
    )
}

/// Return the id for `bytes`, emitting a `DEF` record first if it's novel.
fn intern(
    file: &mut File,
    ts_ms: u64,
    bytes: &[u8],
    sess: &mut SessionLog,
) -> std::io::Result<u32> {
    if let Some(&id) = sess.blobs.get(bytes) {
        return Ok(id);
    }
    let id = sess.next_id;
    sess.next_id += 1;
    let mut payload = Vec::with_capacity(4 + bytes.len());
    put_u32(&mut payload, id);
    payload.extend_from_slice(bytes);
    write_record_with(
        file,
        &mut sess.compressor,
        &mut sess.frame_buf,
        ts_ms,
        DEF,
        &payload,
    )?;
    sess.blobs.insert(bytes.to_vec(), id);
    Ok(id)
}

fn write_diff(
    file: &mut File,
    ts_ms: u64,
    uri: &str,
    raw_body: &[u8],
    sess: &mut SessionLog,
) -> std::io::Result<()> {
    let mut payload = Vec::new();
    put_bytes(&mut payload, uri.as_bytes());

    if sess.last_body.is_empty() {
        payload.extend_from_slice(raw_body);
        return write_record_with(
            file,
            &mut sess.compressor,
            &mut sess.frame_buf,
            ts_ms,
            REQ_FULL,
            &payload,
        );
    }
    let (prefix, suffix, diff) = compute_patch(&sess.last_body, raw_body);
    // Keyframe when the patch saves little, so a corrupt patch can't poison a
    // long chain and reconstruction stays cheap.
    if diff.len() + 8 >= raw_body.len() {
        payload.extend_from_slice(raw_body);
        write_record_with(
            file,
            &mut sess.compressor,
            &mut sess.frame_buf,
            ts_ms,
            REQ_FULL,
            &payload,
        )
    } else {
        put_u32(&mut payload, prefix);
        put_u32(&mut payload, suffix);
        payload.extend_from_slice(&diff);
        write_record_with(
            file,
            &mut sess.compressor,
            &mut sess.frame_buf,
            ts_ms,
            REQ_PATCH,
            &payload,
        )
    }
}

/// Log a response: the connection it arrived on, its headers, and the exact
/// received body. Errors are swallowed — logging must never break a request.
pub fn log_response(path: &Path, ts_ms: u64, status: u16, head: &ResponseHead, raw_body: &[u8]) {
    let mut head_payload = Vec::new();
    put_addr(&mut head_payload, head.remote_addr);
    put_addr(&mut head_payload, head.local_addr);
    put_bytes(&mut head_payload, head.version.as_bytes());
    put_headers(&mut head_payload, &head.headers);

    let mut payload = Vec::with_capacity(8 + raw_body.len());
    payload.extend_from_slice(&status.to_le_bytes());
    put_bytes(&mut payload, head.content_type());
    payload.extend_from_slice(raw_body);
    let _ = with_session_file(path, |file, sess| {
        if let Some(transfer) = head.transfer {
            write_record_with(
                file,
                &mut sess.compressor,
                &mut sess.frame_buf,
                ts_ms,
                TRANSFER,
                &transfer.to_le_bytes(),
            )?;
        }
        write_record_with(
            file,
            &mut sess.compressor,
            &mut sess.frame_buf,
            ts_ms,
            RESP_HEAD,
            &head_payload,
        )?;
        write_record_with(
            file,
            &mut sess.compressor,
            &mut sess.frame_buf,
            ts_ms,
            RESPONSE,
            &payload,
        )
    });
}

/// Log one curl debug event of the transfer tagged `transfer`. Errors are
/// swallowed — logging must never break a request.
pub fn log_wire(path: &Path, ts_ms: u64, transfer: u64, event: &WireEvent) {
    let mut payload = transfer.to_le_bytes().to_vec();
    match event {
        WireEvent::Info(text) => {
            payload.push(WIRE_INFO);
            payload.extend_from_slice(text.as_bytes());
        }
        WireEvent::HeaderOut(bytes) => {
            payload.push(WIRE_HEADER_OUT);
            payload.extend_from_slice(bytes);
        }
        WireEvent::DataOut(len) => {
            payload.push(WIRE_DATA_OUT);
            put_u32(&mut payload, *len);
        }
        WireEvent::In(bytes) => {
            payload.push(WIRE_IN);
            payload.extend_from_slice(bytes);
        }
    }
    let _ = with_session_file(path, |file, sess| {
        write_record_with(
            file,
            &mut sess.compressor,
            &mut sess.frame_buf,
            ts_ms,
            WIRE,
            &payload,
        )
    });
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// A decoded record with its bytes reconstructed byte-exactly.
pub enum Record {
    Request {
        ts_ms: u64,
        uri: String,
        head: RequestHead,
        body: Vec<u8>,
    },
    Response {
        ts_ms: u64,
        status: u16,
        content_type: String,
        head: ResponseHead,
        body: Vec<u8>,
    },
    Wire {
        ts_ms: u64,
        transfer: u64,
        event: WireEvent,
    },
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn lp(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn text(&mut self) -> Option<String> {
        Some(String::from_utf8_lossy(self.lp()?).into_owned())
    }
    fn headers(&mut self) -> Option<Headers> {
        (0..self.u32()?)
            .map(|_| Some((self.text()?, self.lp()?.to_vec())))
            .collect()
    }
}

/// How a request's body was encoded on disk before reconstruction into a whole
/// segment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StorageKind {
    Full {
        stored_bytes: usize,
    },
    Patch {
        prefix: u32,
        suffix: u32,
        diff_bytes: usize,
        stored_bytes: usize,
    },
    Refs {
        messages: usize,
        new_defs: usize,
        stored_bytes: usize,
    },
}

/// Summary of on-disk storage efficiency vs. reconstructed raw wire volume.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LogStats {
    pub file_bytes: usize,
    pub total_records: usize,
    pub compressed_records: usize,
    pub def_records: usize,
    pub req_full_records: usize,
    pub req_patch_records: usize,
    pub req_refs_records: usize,
    pub response_records: usize,
    pub wire_records: usize,
    pub reconstructed_request_bytes: usize,
    pub reconstructed_response_bytes: usize,
    pub truncated_tail: bool,
}

/// One wire-level curl trace event belonging to a [`Segment`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireEntry {
    pub ts_ms: u64,
    pub transfer: u64,
    pub event: WireEvent,
}

/// Full reconstructed HTTP request within a [`Segment`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestSegment {
    pub ts_ms: u64,
    pub uri: String,
    pub head: RequestHead,
    pub body: Vec<u8>,
    pub storage: StorageKind,
}

/// Full reconstructed HTTP response within a [`Segment`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseSegment {
    pub ts_ms: u64,
    pub status: u16,
    pub content_type: String,
    pub head: ResponseHead,
    pub body: Vec<u8>,
}

/// One complete HTTP exchange reconstructed as a whole, parsable segment:
/// full request (rebuilt from diff/interned refs), wire-level curl trace, and
/// full response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub index: usize,
    pub transfer: Option<u64>,
    pub request: Option<RequestSegment>,
    pub wire: Vec<WireEntry>,
    pub response: Option<ResponseSegment>,
}

/// Everything decoded from a `.mlog` file: raw record stream, grouped whole
/// segments, and storage/dedup statistics.
pub struct ParsedLog {
    pub records: Vec<Record>,
    pub segments: Vec<Segment>,
    pub stats: LogStats,
}

impl Segment {
    /// Structured JSON representation of this whole reconstructed segment,
    /// suitable for JSONL output (`mlog --jsonl`, `jq`, `hl`).
    pub fn to_json_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("segment".into(), Value::from(self.index));
        if let Some(transfer) = self.transfer {
            obj.insert("transfer".into(), Value::from(transfer));
        }
        if let Some(req) = &self.request {
            obj.insert("ts_ms".into(), Value::from(req.ts_ms));
            let body_str = String::from_utf8_lossy(&req.body);
            let body_json = serde_json::from_slice::<Value>(&req.body).ok();
            let mut r = serde_json::Map::new();
            r.insert("ts_ms".into(), Value::from(req.ts_ms));
            r.insert(
                "method".into(),
                Value::String(if req.head.method.is_empty() {
                    "POST".into()
                } else {
                    req.head.method.clone()
                }),
            );
            r.insert("uri".into(), Value::String(req.uri.clone()));
            r.insert("headers".into(), headers_to_json(&req.head.headers));
            r.insert("body_bytes".into(), Value::from(req.body.len()));
            r.insert(
                "storage".into(),
                serde_json::to_value(&req.storage).unwrap_or(Value::Null),
            );
            if let Some(parsed) = body_json {
                r.insert("body".into(), parsed);
            } else {
                r.insert("body".into(), Value::String(body_str.into_owned()));
            }
            obj.insert("request".into(), Value::Object(r));
        }
        if !self.wire.is_empty() {
            let wire: Vec<Value> = self
                .wire
                .iter()
                .map(|w| {
                    let mut m = serde_json::Map::new();
                    m.insert("ts_ms".into(), Value::from(w.ts_ms));
                    m.insert("transfer".into(), Value::from(w.transfer));
                    match &w.event {
                        WireEvent::Info(text) => {
                            m.insert("kind".into(), Value::String("info".into()));
                            m.insert("text".into(), Value::String(text.clone()));
                        }
                        WireEvent::HeaderOut(bytes) => {
                            m.insert("kind".into(), Value::String("header_out".into()));
                            m.insert(
                                "raw".into(),
                                Value::String(String::from_utf8_lossy(bytes).into_owned()),
                            );
                        }
                        WireEvent::DataOut(len) => {
                            m.insert("kind".into(), Value::String("data_out".into()));
                            m.insert("bytes".into(), Value::from(*len));
                        }
                        WireEvent::In(bytes) => {
                            m.insert("kind".into(), Value::String("in".into()));
                            m.insert("bytes".into(), Value::from(bytes.len()));
                            m.insert(
                                "raw".into(),
                                Value::String(String::from_utf8_lossy(bytes).into_owned()),
                            );
                        }
                    }
                    Value::Object(m)
                })
                .collect();
            obj.insert("wire".into(), Value::Array(wire));
        }
        if let Some(resp) = &self.response {
            let body_str = String::from_utf8_lossy(&resp.body);
            let mut r = serde_json::Map::new();
            r.insert("ts_ms".into(), Value::from(resp.ts_ms));
            r.insert("status".into(), Value::from(resp.status));
            r.insert(
                "content_type".into(),
                Value::String(resp.content_type.clone()),
            );
            if let Some(addr) = resp.head.remote_addr {
                r.insert("remote_addr".into(), Value::String(addr.to_string()));
            }
            if let Some(addr) = resp.head.local_addr {
                r.insert("local_addr".into(), Value::String(addr.to_string()));
            }
            if !resp.head.version.is_empty() {
                r.insert("version".into(), Value::String(resp.head.version.clone()));
            }
            r.insert("headers".into(), headers_to_json(&resp.head.headers));
            r.insert("body_bytes".into(), Value::from(resp.body.len()));
            r.insert("body_raw".into(), Value::String(body_str.to_string()));
            r.insert(
                "body_reconstructed".into(),
                clean_response_body(&body_str, Some(&resp.content_type)),
            );
            obj.insert("response".into(), Value::Object(r));
        }
        Value::Object(obj)
    }

    /// Reconstructs the segment as an HTTP wire transcript: raw request head +
    /// full reconstructed body, followed by raw response head + full body.
    pub fn format_raw_wire(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(req) = &self.request {
            let wire_head = self.wire.iter().find_map(|w| match &w.event {
                WireEvent::HeaderOut(bytes) => Some(bytes.as_slice()),
                _ => None,
            });
            if let Some(head_bytes) = wire_head {
                out.extend_from_slice(head_bytes);
            } else {
                let method = if req.head.method.is_empty() {
                    "POST"
                } else {
                    &req.head.method
                };
                out.extend_from_slice(format!("{method} {} HTTP/1.1\r\n", req.uri).as_bytes());
                for (name, val) in &req.head.headers {
                    out.extend_from_slice(name.as_bytes());
                    out.extend_from_slice(b": ");
                    out.extend_from_slice(val);
                    out.extend_from_slice(LINE_END);
                }
                out.extend_from_slice(LINE_END);
            }
            out.extend_from_slice(&req.body);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
        if let Some(resp) = &self.response {
            out.push(b'\n');
            let version = if resp.head.version.is_empty() {
                "HTTP/1.1"
            } else {
                &resp.head.version
            };
            out.extend_from_slice(format!("{version} {}\r\n", resp.status).as_bytes());
            if resp.head.headers.is_empty() && !resp.content_type.is_empty() {
                out.extend_from_slice(
                    format!("content-type: {}\r\n", resp.content_type).as_bytes(),
                );
            } else {
                for (name, val) in &resp.head.headers {
                    out.extend_from_slice(name.as_bytes());
                    out.extend_from_slice(b": ");
                    out.extend_from_slice(val);
                    out.extend_from_slice(LINE_END);
                }
            }
            out.extend_from_slice(LINE_END);
            out.extend_from_slice(&resp.body);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
        out
    }
}

fn headers_to_json(headers: &Headers) -> Value {
    let mut map = serde_json::Map::new();
    for (name, val) in headers {
        let s = String::from_utf8_lossy(val).into_owned();
        match map.get_mut(name) {
            Some(Value::Array(arr)) => arr.push(Value::String(s)),
            Some(existing) => {
                let prev = existing.take();
                *existing = Value::Array(vec![prev, Value::String(s)]);
            }
            None => {
                map.insert(name.clone(), Value::String(s));
            }
        }
    }
    Value::Object(map)
}

/// Decode a whole `.mlog` file into ordered records.
pub fn read_file(path: &Path) -> std::io::Result<Vec<Record>> {
    Ok(parse_file(path)?.records)
}

/// Decode a whole `.mlog` file into structured whole segments (each pairing
/// reconstructed request, wire events, and response).
pub fn read_segments(path: &Path) -> std::io::Result<Vec<Segment>> {
    Ok(parse_file(path)?.segments)
}

/// Decode a whole `.mlog` file into records, grouped segments, and storage
/// statistics. Tolerates a truncated trailing record (e.g. after a crash).
pub fn parse_file(path: &Path) -> std::io::Result<ParsedLog> {
    let data = std::fs::read(path)?;
    parse_bytes(&data)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed MLOG file"))
}

/// Decode in-memory `.mlog` bytes into records, grouped segments, and stats.
pub fn parse_bytes(data: &[u8]) -> Option<ParsedLog> {
    let mut cur = Cursor { buf: data, pos: 0 };
    if cur.take(4)? != MAGIC || cur.take(1)?[0] != VERSION {
        return None;
    }

    let mut blobs: HashMap<u32, Vec<u8>> = HashMap::new();
    let mut last_body: Vec<u8> = Vec::new();
    let mut pending_transfer: Option<u64> = None;
    let mut pending_defs: usize = 0;
    let mut request_head = RequestHead::default();
    let mut response_head = ResponseHead::default();
    let mut records = Vec::new();
    let mut segments: Vec<Segment> = Vec::new();
    let mut by_transfer: HashMap<u64, usize> = HashMap::new();
    let mut stats = LogStats {
        file_bytes: data.len(),
        ..LogStats::default()
    };

    while cur.pos < data.len() {
        let Some(ts_ms) = cur.u64() else {
            stats.truncated_tail = true;
            break;
        };
        let Some(rtype_slice) = cur.take(1) else {
            stats.truncated_tail = true;
            break;
        };
        let rtype = rtype_slice[0];
        let Some(len) = cur.u32().map(|n| n as usize) else {
            stats.truncated_tail = true;
            break;
        };
        let Some(raw) = cur.take(len) else {
            stats.truncated_tail = true;
            break;
        };
        stats.total_records += 1;
        let payload = if rtype & COMPRESSED != 0 {
            stats.compressed_records += 1;
            match zstd::stream::decode_all(raw) {
                Ok(p) => p,
                Err(_) if cur.pos == data.len() => {
                    stats.truncated_tail = true;
                    break;
                }
                Err(_) => return None,
            }
        } else {
            raw.to_vec()
        };
        let stored_bytes = 13 + len;
        let mut p = Cursor {
            buf: &payload,
            pos: 0,
        };

        match rtype & TYPE_MASK {
            TRANSFER => {
                pending_transfer = Some(p.u64()?);
            }
            DEF => {
                let id = p.u32()?;
                blobs.insert(id, payload[p.pos..].to_vec());
                stats.def_records += 1;
                pending_defs += 1;
            }
            REQ_HEAD => {
                request_head = RequestHead {
                    transfer: pending_transfer.take(),
                    method: p.text()?,
                    headers: p.headers()?,
                };
            }
            RESP_HEAD => {
                response_head = ResponseHead {
                    transfer: pending_transfer.take(),
                    remote_addr: p.text()?.parse().ok(),
                    local_addr: p.text()?.parse().ok(),
                    version: p.text()?,
                    headers: p.headers()?,
                };
            }
            REQ_FULL => {
                let uri = String::from_utf8_lossy(p.lp()?).into_owned();
                let body = payload[p.pos..].to_vec();
                last_body = body.clone();
                let mut head = mem::take(&mut request_head);
                if head.transfer.is_none() {
                    head.transfer = pending_transfer.take();
                }
                pending_defs = 0;
                stats.req_full_records += 1;
                stats.reconstructed_request_bytes += body.len();
                let storage = StorageKind::Full { stored_bytes };
                push_request_segment(
                    &mut segments,
                    &mut by_transfer,
                    RequestSegment {
                        ts_ms,
                        uri: uri.clone(),
                        head: head.clone(),
                        body: body.clone(),
                        storage,
                    },
                );
                records.push(Record::Request {
                    ts_ms,
                    uri,
                    head,
                    body,
                });
            }
            REQ_PATCH => {
                let uri = String::from_utf8_lossy(p.lp()?).into_owned();
                let prefix = p.u32()?;
                let suffix = p.u32()?;
                let diff = &payload[p.pos..];
                let (pre_len, suf_len) = (prefix as usize, suffix as usize);
                if pre_len + suf_len > last_body.len() {
                    return None;
                }
                let mut body = Vec::with_capacity(pre_len + diff.len() + suf_len);
                body.extend_from_slice(&last_body[..pre_len]);
                body.extend_from_slice(diff);
                body.extend_from_slice(&last_body[last_body.len() - suf_len..]);
                last_body = body.clone();
                let mut head = mem::take(&mut request_head);
                if head.transfer.is_none() {
                    head.transfer = pending_transfer.take();
                }
                pending_defs = 0;
                stats.req_patch_records += 1;
                stats.reconstructed_request_bytes += body.len();
                let storage = StorageKind::Patch {
                    prefix,
                    suffix,
                    diff_bytes: diff.len(),
                    stored_bytes,
                };
                push_request_segment(
                    &mut segments,
                    &mut by_transfer,
                    RequestSegment {
                        ts_ms,
                        uri: uri.clone(),
                        head: head.clone(),
                        body: body.clone(),
                        storage,
                    },
                );
                records.push(Record::Request {
                    ts_ms,
                    uri,
                    head,
                    body,
                });
            }
            REQ_REFS => {
                let uri = String::from_utf8_lossy(p.lp()?).into_owned();
                let pre = blobs.get(&p.u32()?)?.clone();
                let n = p.u32()? as usize;
                let mut msgs = Vec::with_capacity(n);
                for _ in 0..n {
                    msgs.push(blobs.get(&p.u32()?)?.clone());
                }
                let post = blobs.get(&p.u32()?)?.clone();
                let frags = Fragments {
                    preamble: pre,
                    messages: msgs,
                    postamble: post,
                };
                let body = frags.reconstruct();
                last_body = body.clone();
                let mut head = mem::take(&mut request_head);
                if head.transfer.is_none() {
                    head.transfer = pending_transfer.take();
                }
                let new_defs = mem::take(&mut pending_defs);
                stats.req_refs_records += 1;
                stats.reconstructed_request_bytes += body.len();
                let storage = StorageKind::Refs {
                    messages: n,
                    new_defs,
                    stored_bytes,
                };
                push_request_segment(
                    &mut segments,
                    &mut by_transfer,
                    RequestSegment {
                        ts_ms,
                        uri: uri.clone(),
                        head: head.clone(),
                        body: body.clone(),
                        storage,
                    },
                );
                records.push(Record::Request {
                    ts_ms,
                    uri,
                    head,
                    body,
                });
            }
            RESPONSE => {
                let status = p.u16()?;
                let content_type = String::from_utf8_lossy(p.lp()?).into_owned();
                let body = payload[p.pos..].to_vec();
                let mut head = mem::take(&mut response_head);
                if head.transfer.is_none() {
                    head.transfer = pending_transfer.take();
                }
                stats.response_records += 1;
                stats.reconstructed_response_bytes += body.len();
                push_response_segment(
                    &mut segments,
                    &mut by_transfer,
                    ResponseSegment {
                        ts_ms,
                        status,
                        content_type: content_type.clone(),
                        head: head.clone(),
                        body: body.clone(),
                    },
                );
                records.push(Record::Response {
                    ts_ms,
                    status,
                    content_type,
                    head,
                    body,
                });
            }
            WIRE => {
                let transfer = p.u64()?;
                let kind = p.take(1)?[0];
                let rest = &payload[p.pos..];
                let event = match kind {
                    WIRE_INFO => WireEvent::Info(String::from_utf8_lossy(rest).into_owned()),
                    WIRE_HEADER_OUT => WireEvent::HeaderOut(rest.to_vec()),
                    WIRE_DATA_OUT => WireEvent::DataOut(p.u32()?),
                    WIRE_IN => WireEvent::In(rest.to_vec()),
                    _ => continue,
                };
                stats.wire_records += 1;
                push_wire_entry(
                    &mut segments,
                    &mut by_transfer,
                    WireEntry {
                        ts_ms,
                        transfer,
                        event: event.clone(),
                    },
                );
                records.push(Record::Wire {
                    ts_ms,
                    transfer,
                    event,
                });
            }
            _ => {}
        }
    }
    Some(ParsedLog {
        records,
        segments,
        stats,
    })
}

fn push_request_segment(
    segments: &mut Vec<Segment>,
    by_transfer: &mut HashMap<u64, usize>,
    req: RequestSegment,
) {
    if let Some(t) = req.head.transfer {
        if let Some(&idx) = by_transfer.get(&t)
            && segments[idx].request.is_none()
        {
            segments[idx].request = Some(req);
            return;
        }
        let idx = segments.len();
        by_transfer.insert(t, idx);
        segments.push(Segment {
            index: idx,
            transfer: Some(t),
            request: Some(req),
            wire: Vec::new(),
            response: None,
        });
    } else {
        let idx = segments.len();
        segments.push(Segment {
            index: idx,
            transfer: None,
            request: Some(req),
            wire: Vec::new(),
            response: None,
        });
    }
}

fn push_wire_entry(
    segments: &mut Vec<Segment>,
    by_transfer: &mut HashMap<u64, usize>,
    entry: WireEntry,
) {
    let t = entry.transfer;
    if let Some(&idx) = by_transfer.get(&t) {
        segments[idx].wire.push(entry);
        return;
    }
    // Legacy files without `TRANSFER` on `Request`: attach to the most recent
    // open segment that has no transfer assigned yet.
    if let Some(seg) = segments
        .iter_mut()
        .rev()
        .find(|s| s.transfer.is_none() && s.response.is_none())
    {
        seg.transfer = Some(t);
        by_transfer.insert(t, seg.index);
        seg.wire.push(entry);
        return;
    }
    let idx = segments.len();
    by_transfer.insert(t, idx);
    segments.push(Segment {
        index: idx,
        transfer: Some(t),
        request: None,
        wire: vec![entry],
        response: None,
    });
}

fn push_response_segment(
    segments: &mut Vec<Segment>,
    by_transfer: &mut HashMap<u64, usize>,
    resp: ResponseSegment,
) {
    if let Some(t) = resp.head.transfer
        && let Some(&idx) = by_transfer.get(&t)
        && segments[idx].response.is_none()
    {
        segments[idx].response = Some(resp);
        return;
    }
    // Sequential fallback for files without `TRANSFER` on `Response`: attach
    // to the most recent segment awaiting a response.
    if let Some(seg) = segments
        .iter_mut()
        .rev()
        .find(|s| s.request.is_some() && s.response.is_none())
    {
        seg.response = Some(resp);
        return;
    }
    let idx = segments.len();
    if let Some(t) = resp.head.transfer {
        by_transfer.insert(t, idx);
    }
    segments.push(Segment {
        index: idx,
        transfer: resp.head.transfer,
        request: None,
        wire: Vec::new(),
        response: Some(resp),
    });
}

#[cfg(test)]
fn read_bytes(data: &[u8]) -> Option<Vec<Record>> {
    Some(parse_bytes(data)?.records)
}

/// Collapse an SSE `event-stream` response into a compact reconstruction of the
/// assistant turn (text/reasoning/usage). Used by the viewer for readability;
/// non-SSE bodies are returned parsed as-is. Byte-exact recovery still lives in
/// the record itself.
pub fn clean_response_body(body_str: &str, content_type: Option<&str>) -> Value {
    let is_sse =
        content_type.is_some_and(|ct| ct.contains("event-stream")) || body_str.contains("data: ");
    if !is_sse {
        return serde_json::from_str(body_str)
            .unwrap_or_else(|_| Value::String(body_str.to_string()));
    }

    let mut assistant = String::new();
    let mut reasoning = String::new();
    let mut usage = Value::Null;
    let mut model = String::new();

    for line in body_str.lines() {
        let Some(data) = line.trim().strip_prefix("data: ") else {
            continue;
        };
        if data.trim() == "[DONE]" {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(m) = val["model"].as_str().filter(|_| model.is_empty()) {
            model = m.to_string();
        }
        // OpenAI-style streaming delta.
        if let Some(delta) = val["choices"][0].get("delta") {
            if let Some(c) = delta["content"].as_str() {
                assistant.push_str(c);
            }
            if let Some(r) = delta["reasoning"].as_str() {
                reasoning.push_str(r);
            } else if let Some(r) = delta["reasoning_content"].as_str() {
                reasoning.push_str(r);
            }
        }
        // Anthropic-style content_block_delta.
        if let Some(delta) = val.get("delta") {
            if let Some(t) = delta["text"].as_str() {
                assistant.push_str(t);
            }
            if let Some(t) = delta["thinking"].as_str() {
                reasoning.push_str(t);
            }
        }
        if val.get("usage").is_some() {
            usage = val["usage"].clone();
        }
    }

    let mut map = serde_json::Map::new();
    map.insert("stream_reconstructed".into(), Value::Bool(true));
    if !model.is_empty() {
        map.insert("model".into(), Value::String(model));
    }
    map.insert("content".into(), Value::String(assistant));
    if !reasoning.is_empty() {
        map.insert("reasoning".into(), Value::String(reasoning));
    }
    if !usage.is_null() {
        map.insert("usage".into(), usage);
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use test_case::test_case;

    const URI: &str = "https://api/v1/messages";
    const SSE_BODY: &[u8] = b"data: {\"x\":1}\n";
    const SSE_CONTENT_TYPE: &str = "text/event-stream";
    const REMOTE_ADDR: &str = "160.79.104.10:443";
    const LOCAL_ADDR: &str = "[fe80::1]:51234";
    const HTTP_VERSION: &str = "HTTP/1.1";
    const API_KEY: &[u8] = b"sk-secret";
    const REDACTED_API_KEY: &[u8] = b"<redacted 9 bytes>";
    const UNKNOWN_RECORD_TYPE: u8 = 0x7e;
    const CURL_INFO_TARGET: &str = "isahc::handler";
    const CONNECT_INFO: &str = "Connected to api (160.79.104.10) port 443";
    const TRANSFER: u64 = 7;

    fn header(name: &str, value: &[u8]) -> (String, Vec<u8>) {
        (name.to_owned(), value.to_vec())
    }

    #[test]
    fn patch_roundtrip() {
        let old = b"the quick brown fox";
        let new = b"the very quick brown fox";
        let (prefix, suffix, diff) = compute_patch(old, new);
        let mut rebuilt = Vec::new();
        rebuilt.extend_from_slice(&old[..prefix as usize]);
        rebuilt.extend_from_slice(&diff);
        rebuilt.extend_from_slice(&old[old.len() - suffix as usize..]);
        assert_eq!(rebuilt, new);
    }

    #[test]
    fn fragments_are_byte_exact() {
        let body = json!({
            "max_tokens": 100,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
            ],
            "model": "claude",
            "tools": [{"name": "read"}],
        });
        let expected = serde_json::to_vec(&body).unwrap();
        let frags = fragment_body(&body, "messages").unwrap();
        assert_eq!(frags.reconstruct(), expected);
        assert_eq!(frags.messages.len(), 2);
    }

    #[test]
    fn fragments_empty_messages() {
        let body = json!({"messages": [], "model": "x"});
        let expected = serde_json::to_vec(&body).unwrap();
        let frags = fragment_body(&body, "messages").unwrap();
        assert_eq!(frags.reconstruct(), expected);
    }

    fn request_bodies(records: &[Record]) -> Vec<Vec<u8>> {
        records
            .iter()
            .filter_map(|r| match r {
                Record::Request { body, .. } => Some(body.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn file_roundtrip_dedups_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roundtrip.mlog");
        SESSIONS.lock().unwrap().remove(&path);

        // A realistically large, identical tool block: the whole point is that
        // this is stored once, not re-sent whole every turn.
        let big_tool = json!({
            "name": "read_file",
            "description": "x".repeat(4096),
        });
        let body1 = json!({
            "messages": [{"role": "user", "content": "one"}],
            "tools": [big_tool.clone()],
        });
        let body2 = json!({
            "messages": [
                {"role": "user", "content": "one"},
                {"role": "assistant", "content": "two"},
            ],
            "tools": [big_tool],
        });
        let raw1 = serde_json::to_vec(&body1).unwrap();
        let raw2 = serde_json::to_vec(&body2).unwrap();

        let f1 = fragment_body(&body1, "messages").unwrap();
        assert_eq!(f1.reconstruct(), raw1);
        log_request(&path, 1000, URI, &RequestHead::default(), &raw1, Some(f1));

        let f2 = fragment_body(&body2, "messages").unwrap();
        assert_eq!(f2.reconstruct(), raw2);
        log_request(&path, 2000, URI, &RequestHead::default(), &raw2, Some(f2));

        log_response(&path, 2500, 200, &ResponseHead::default(), SSE_BODY);

        let requests = request_bodies(&read_file(&path).unwrap());
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], raw1);
        assert_eq!(requests[1], raw2);

        // The shared user message + tools blob must be interned once: the file
        // is far smaller than storing both bodies whole.
        let file_len = std::fs::metadata(&path).unwrap().len() as usize;
        assert!(file_len < raw1.len() + raw2.len());

        SESSIONS.lock().unwrap().remove(&path);
    }

    #[test]
    fn diff_path_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("diff.mlog");
        SESSIONS.lock().unwrap().remove(&path);

        let raw1 = br#"{"messages":[{"role":"user","content":"aaaa"}],"model":"gpt"}"#.to_vec();
        let raw2 =
            br#"{"messages":[{"role":"user","content":"aaaa"},{"role":"assistant","content":"b"}],"model":"gpt"}"#
                .to_vec();
        log_request(&path, 1, URI, &RequestHead::default(), &raw1, None);
        log_request(&path, 2, URI, &RequestHead::default(), &raw2, None);

        let requests = request_bodies(&read_file(&path).unwrap());
        assert_eq!(requests, vec![raw1, raw2]);
        SESSIONS.lock().unwrap().remove(&path);
    }

    #[test]
    fn heads_roundtrip_with_addresses_and_headers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heads.mlog");
        let request_head = RequestHead {
            transfer: None,
            method: "POST".into(),
            headers: vec![header("anthropic-version", b"2023-06-01")],
        };
        let response_head = ResponseHead {
            transfer: None,
            remote_addr: REMOTE_ADDR.parse().ok(),
            local_addr: LOCAL_ADDR.parse().ok(),
            version: HTTP_VERSION.into(),
            headers: vec![
                header("content-type", SSE_CONTENT_TYPE.as_bytes()),
                header("request-id", b"req_1"),
            ],
        };
        log_request(&path, 1, URI, &request_head, b"{}", None);
        log_response(&path, 2, 200, &response_head, SSE_BODY);

        let records = read_file(&path).unwrap();
        let [
            Record::Request {
                head: read_request, ..
            },
            Record::Response {
                head: read_response,
                content_type,
                body,
                ..
            },
        ] = records.as_slice()
        else {
            panic!("expected one request and one response");
        };
        assert_eq!(read_request, &request_head);
        assert_eq!(read_response, &response_head);
        assert_eq!(content_type, SSE_CONTENT_TYPE);
        assert_eq!(body, SSE_BODY);
    }

    #[test_case("x-api-key" ; "lowercase")]
    #[test_case("Authorization" ; "mixed_case")]
    #[test_case("set-cookie" ; "response_side")]
    fn secret_header_values_never_reach_the_file(name: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.mlog");
        let headers = vec![header(name, API_KEY), header("user-agent", b"maki")];
        let request_head = RequestHead {
            transfer: None,
            method: "POST".into(),
            headers: headers.clone(),
        };
        let response_head = ResponseHead {
            headers,
            ..ResponseHead::default()
        };
        log_request(&path, 1, URI, &request_head, b"{}", None);
        log_response(&path, 2, 200, &response_head, b"");

        let raw = std::fs::read(&path).unwrap();
        assert_eq!(find(&raw, API_KEY), None);
        for record in read_file(&path).unwrap() {
            let headers = match record {
                Record::Request { head, .. } => head.headers,
                Record::Response { head, .. } => head.headers,
                Record::Wire { .. } => panic!("no wire event was logged"),
            };
            assert_eq!(
                headers,
                vec![
                    header(name, REDACTED_API_KEY),
                    header("user-agent", b"maki")
                ]
            );
        }
    }

    #[test_case(None ; "file_without_head_records")]
    #[test_case(Some(UNKNOWN_RECORD_TYPE) ; "file_with_an_unknown_record_type")]
    fn reads_files_from_other_writers(extra_record: Option<u8>) {
        let mut data = Vec::new();
        data.extend_from_slice(MAGIC);
        data.push(VERSION);
        let mut file = tempfile::tempfile().unwrap();
        if let Some(rtype) = extra_record {
            write_record(&mut file, 1, rtype, b"future").unwrap();
        }
        let mut request = Vec::new();
        put_bytes(&mut request, URI.as_bytes());
        request.extend_from_slice(b"{}");
        write_record(&mut file, 2, REQ_FULL, &request).unwrap();
        std::io::Seek::rewind(&mut file).unwrap();
        std::io::Read::read_to_end(&mut file, &mut data).unwrap();

        let records = read_bytes(&data).unwrap();
        let [
            Record::Request {
                uri, head, body, ..
            },
        ] = records.as_slice()
        else {
            panic!("expected one request");
        };
        assert_eq!(uri, URI);
        assert_eq!(head, &RequestHead::default());
        assert_eq!(body, b"{}");
    }

    #[test_case(CURL_INFO_TARGET, CONNECT_INFO, WireEvent::Info(CONNECT_INFO.into()) ; "info_line")]
    #[test_case(
        CURL_BYTES_TARGET,
        r">> POST /v1 HTTP/1.1\r\nHost: api\r\nx-api-key: sk-secret\r\n\r\n",
        WireEvent::HeaderOut(b"POST /v1 HTTP/1.1\r\nHost: api\r\nx-api-key: <redacted 9 bytes>\r\n\r\n".to_vec())
        ; "request_head_with_a_credential"
    )]
    #[test_case(CURL_BYTES_TARGET, r#">> {\"a\":\"\xc3\xa9\"}"#, WireEvent::DataOut(10) ; "sent_body_is_counted")]
    #[test_case(
        CURL_BYTES_TARGET,
        r"<< Set-Cookie: sk-secret\r\n",
        WireEvent::In(b"Set-Cookie: <redacted 9 bytes>\r\n".to_vec())
        ; "received_credential_header"
    )]
    #[test_case(
        CURL_BYTES_TARGET,
        r"<< data: {\'t\':\t\\\x00}\n\n",
        WireEvent::In(b"data: {'t':\t\\\x00}\n\n".to_vec())
        ; "received_bytes_are_unescaped"
    )]
    fn curl_events_decode(target: &str, message: &str, expected: WireEvent) {
        assert_eq!(WireEvent::from_curl(target, message), Some(expected));
    }

    #[test]
    fn curl_bytes_without_a_direction_are_dropped() {
        assert_eq!(WireEvent::from_curl(CURL_BYTES_TARGET, "noise"), None);
    }

    #[test]
    fn unescape_inverts_escape_default_for_every_byte() {
        let bytes: Vec<u8> = (0..=u8::MAX).collect();
        assert_eq!(unescape_ascii(&bytes.escape_ascii().to_string()), bytes);
    }

    #[test]
    fn wire_events_roundtrip_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wire.mlog");
        let events = [
            WireEvent::Info(CONNECT_INFO.into()),
            WireEvent::HeaderOut(b"POST / HTTP/1.1\r\n\r\n".to_vec()),
            WireEvent::DataOut(2),
            WireEvent::In(SSE_BODY.to_vec()),
        ];
        for event in &events {
            log_wire(&path, 1, TRANSFER, event);
        }

        let read: Vec<WireEvent> = read_file(&path)
            .unwrap()
            .into_iter()
            .map(|record| match record {
                Record::Wire {
                    transfer: TRANSFER,
                    event,
                    ..
                } => event,
                _ => panic!("expected only wire events of one transfer"),
            })
            .collect();
        assert_eq!(read, events);
    }

    #[test]
    fn fragments_matches_raw_without_reconstructing() {
        let body = json!({
            "model": "claude",
            "messages": [
                {"role": "user", "content": "one"},
                {"role": "assistant", "content": "two"},
            ],
            "tools": [{"name": "bash"}],
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let frags = fragment_body(&body, "messages").unwrap();
        assert!(frags.matches_raw(&raw));
        let mut altered = raw.clone();
        altered[0] = b'[';
        assert!(!frags.matches_raw(&altered));
        assert!(!frags.matches_raw(&raw[..raw.len() - 1]));
    }

    #[test]
    fn reopen_hydrates_interning_table_without_reemitting_shared_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resume.mlog");
        SESSIONS.lock().unwrap().remove(&path);

        let big_tool = json!({ "name": "read", "description": "y".repeat(4096) });
        let body1 = json!({
            "messages": [{"role": "user", "content": "turn 1"}],
            "tools": [big_tool.clone()],
        });
        let body2 = json!({
            "messages": [
                {"role": "user", "content": "turn 1"},
                {"role": "assistant", "content": "reply 1"},
                {"role": "user", "content": "turn 2"},
            ],
            "tools": [big_tool],
        });
        let raw1 = serde_json::to_vec(&body1).unwrap();
        let raw2 = serde_json::to_vec(&body2).unwrap();

        log_request(
            &path,
            1000,
            URI,
            &RequestHead::default(),
            &raw1,
            fragment_body(&body1, "messages"),
        );
        let defs_after_turn1 = parse_file(&path).unwrap().stats.def_records;

        // Simulate process restart by dropping in-memory session state.
        SESSIONS.lock().unwrap().remove(&path);

        log_request(
            &path,
            2000,
            URI,
            &RequestHead::default(),
            &raw2,
            fragment_body(&body2, "messages"),
        );

        let parsed = parse_file(&path).unwrap();
        // Only the 2 novel messages ("reply 1" and "turn 2") should emit new DEFs;
        // preamble, postamble, and "turn 1" were hydrated from disk.
        assert_eq!(parsed.stats.def_records, defs_after_turn1 + 2);
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(parsed.segments[0].request.as_ref().unwrap().body, raw1);
        assert_eq!(parsed.segments[1].request.as_ref().unwrap().body, raw2);

        SESSIONS.lock().unwrap().remove(&path);
    }

    #[test]
    fn segments_correlate_interleaved_transfers_and_export_structured_wire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.mlog");
        SESSIONS.lock().unwrap().remove(&path);

        let req_a_head = RequestHead {
            transfer: Some(101),
            method: "POST".into(),
            headers: vec![header("content-type", b"application/json")],
        };
        let req_b_head = RequestHead {
            transfer: Some(202),
            method: "POST".into(),
            headers: vec![header("content-type", b"application/json")],
        };
        let resp_a_head = ResponseHead {
            transfer: Some(101),
            version: HTTP_VERSION.into(),
            headers: vec![header("content-type", SSE_CONTENT_TYPE.as_bytes())],
            ..ResponseHead::default()
        };
        let resp_b_head = ResponseHead {
            transfer: Some(202),
            version: HTTP_VERSION.into(),
            headers: vec![header("content-type", b"application/json")],
            ..ResponseHead::default()
        };

        log_request(&path, 1, URI, &req_a_head, br#"{"id":"a"}"#, None);
        log_request(&path, 2, URI, &req_b_head, br#"{"id":"b"}"#, None);
        log_wire(&path, 3, 202, &WireEvent::Info("connected b".into()));
        log_wire(&path, 4, 101, &WireEvent::Info("connected a".into()));
        log_response(&path, 5, 201, &resp_b_head, br#"{"ok":"b"}"#);
        log_response(&path, 6, 200, &resp_a_head, SSE_BODY);

        let parsed = parse_file(&path).unwrap();
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(parsed.segments[0].transfer, Some(101));
        assert_eq!(
            parsed.segments[0].request.as_ref().unwrap().body,
            br#"{"id":"a"}"#
        );
        assert_eq!(parsed.segments[0].response.as_ref().unwrap().status, 200);
        assert_eq!(parsed.segments[0].wire.len(), 1);

        assert_eq!(parsed.segments[1].transfer, Some(202));
        assert_eq!(
            parsed.segments[1].request.as_ref().unwrap().body,
            br#"{"id":"b"}"#
        );
        assert_eq!(parsed.segments[1].response.as_ref().unwrap().status, 201);
        assert_eq!(parsed.segments[1].wire.len(), 1);

        let json_val = parsed.segments[0].to_json_value();
        assert_eq!(json_val["request"]["body"]["id"], "a");
        assert_eq!(json_val["response"]["status"], 200);

        let raw_wire = String::from_utf8_lossy(&parsed.segments[0].format_raw_wire()).into_owned();
        assert!(raw_wire.contains("POST https://api/v1/messages HTTP/1.1"));
        assert!(raw_wire.contains(r#"{"id":"a"}"#));
        assert!(raw_wire.contains("HTTP/1.1 200"));

        SESSIONS.lock().unwrap().remove(&path);
    }

    #[test]
    fn truncated_trailing_record_is_recovered_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("truncated.mlog");
        SESSIONS.lock().unwrap().remove(&path);

        log_request(&path, 1, URI, &RequestHead::default(), br#"{"ok":1}"#, None);
        let mut bytes = std::fs::read(&path).unwrap();
        // Append a half-written record header + partial payload.
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.push(REQ_FULL);
        bytes.extend_from_slice(&500u32.to_le_bytes());
        bytes.extend_from_slice(b"partial");

        let parsed = parse_bytes(&bytes).unwrap();
        assert!(parsed.stats.truncated_tail);
        assert_eq!(parsed.segments.len(), 1);
        assert_eq!(
            parsed.segments[0].request.as_ref().unwrap().body,
            br#"{"ok":1}"#
        );

        SESSIONS.lock().unwrap().remove(&path);
    }
}
