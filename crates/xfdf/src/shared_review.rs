//! Shared review (SMB / shared folder RSS 2.0 + XFDF) discovery, sync, and XML codec.
//!
//! Pure in-memory protocol layer (no filesystem I/O, `wasm32`-compatible):
//! - Discovers embedded `Collab.registerReview(...)` metadata in `/Root -> /Names -> /JavaScript`
//!   (with trailing incremental-update object scan fallback) and resolves `smb://` URIs to Windows
//!   UNC paths (`\\host\share\path`) and `file://` URIs to local folder paths.
//! - Parses per-reviewer RSS 2.0 + XFDF XML files (preserving `m:` namespaces, XFA XHTML
//!   `<description>` payloads with decimal numeric entities and `&#13;` line breaks, `reftype`
//!   and `replyType`, grouped text replacements, replies, and review states).
//! - Merges all reviewers' comments into a [`pdfcraft_cos::Document`] with cross-reviewer `/IRT`
//!   linking and server-side deletion tracking.
//! - Plans Read-Modify-Write updates to the current reviewer's `{email}.xml` while preserving
//!   existing `<channel>` headers, `<m:reviewInfo>`, and `<readcomments>`, bumping timestamps
//!   monotonically, enforcing cross-user reply protection on deletion, and validating XML before
//!   returning bytes to write.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};
use craft_xfdf::grammar::{SUBTYPES, format_flags, format_pairs};
use pdfcraft_cos::{Dict, Document, ObjRef, Object, PdfString};

use crate::DataError;
use crate::common::{check_form_xml_depth, csv, el_text, esc, hex, n, nums_of, parse_form_xml, text_of};
use crate::xfdf::{add_popup, annot_from_xml, annotation_names, find_by_name, format_attrs, place};

/// XML namespace used by `<m:reviewInfo>` channel headers.
pub const REVIEW_NS: &str = "http://ns.adobe.com/Acrobat/RSS/Reviews/";
/// XML namespace used by `<m:{annot}>` elements inside RSS `<item>` nodes.
pub const XFDF_NS: &str = "http://ns.adobe.com/xfdf/";

/// Transport kind discovered from a PDF's embedded shared-review metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewMode {
    /// Network share (`smb://host/share/path/`).
    SharedSmb,
    /// Local or mapped folder (`file:///...`).
    SharedFolder,
    /// Another shared-review driver/URI not backed by a directly reachable folder.
    SharedOther,
}

impl ReviewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ReviewMode::SharedSmb => "shared_smb",
            ReviewMode::SharedFolder => "shared_folder",
            ReviewMode::SharedOther => "shared_other",
        }
    }
}

/// Shared-review metadata discovered inside a PDF document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedReviewMetadata {
    pub mode: ReviewMode,
    pub review_id: String,
    pub initiator: String,
    pub source_uri: String,
    pub driver: String,
    pub version_info: String,
    /// Resolved folder path (`\\host\share\path` for `smb://`, local path for `file://`, empty otherwise).
    pub server_dir: String,
}

/// Reviewer identity used for authoring and selecting the user's own `{email}.xml` file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewerIdentity {
    pub author: String,
    pub email: String,
    pub corporation: String,
    pub title: String,
}

impl ReviewerIdentity {
    pub fn new(author: impl Into<String>, email: impl Into<String>) -> Self {
        Self { author: author.into().trim().to_owned(), email: email.into().trim().to_owned(), corporation: String::new(), title: String::new() }
    }

    /// Validate that `email` is usable and maps safely to a single XML filename.
    pub fn validate(&self) -> Result<(), DataError> {
        let _ = self.xml_filename()?;
        Ok(())
    }

    /// The per-reviewer XML filename (`alice@example.com` → `alice.at.example.com.xml`).
    pub fn xml_filename(&self) -> Result<String, DataError> {
        email_to_xml_filename(&self.email)
    }

    /// Display string used in RSS `<author>` and XFDF `title` (`Name (email)`).
    pub fn review_author(&self) -> String {
        format_review_author(&self.author, &self.email)
    }

    /// Whether an annotation's `/T` author string identifies this reviewer.
    pub fn matches_author(&self, raw: &str) -> bool {
        let t = raw.trim();
        if t.is_empty() {
            return false;
        }
        let email = self.email.trim();
        if !email.is_empty() {
            let low = t.to_ascii_lowercase();
            let elow = email.to_ascii_lowercase();
            if low == elow || low.contains(&format!("({elow})")) {
                return true;
            }
        }
        let author = self.author.trim();
        !author.is_empty() && t.eq_ignore_ascii_case(author)
    }
}

/// One reviewer XML file read from a shared review directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewFileInput {
    pub filename: String,
    pub xml: String,
    pub is_mine: bool,
}

/// A parsed `<item>` from a shared-review RSS+XFDF XML file.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewCommentItem {
    pub uuid: String,
    pub guid: String,
    pub tag: String,
    pub intent: String,
    /// 0-based page index.
    pub page: usize,
    pub author: String,
    pub subject: String,
    pub color: String,
    pub opacity: String,
    pub contents: String,
    pub created: String,
    pub modified: String,
    pub pub_date: String,
    pub in_reply_to: String,
    pub ref_type: String,
    pub state: String,
    pub state_model: String,
    pub flags: String,
    pub rect: Vec<f64>,
    pub rect_str: String,
    pub coords: String,
    pub popup_rect: String,
    pub source_file: String,
    pub is_mine: bool,
}

/// One review-status transition attached to a comment thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewStatusEntry {
    pub uuid: String,
    pub state: String,
    pub author: String,
    pub modified: String,
    pub source_file: String,
}

/// Top-level comment thread with nested replies, grouped items (such as Replace Text strikeout),
/// and review status history.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewThread {
    pub root: ReviewCommentItem,
    pub replies: Vec<ReviewCommentItem>,
    pub group_items: Vec<ReviewCommentItem>,
    pub review_status: String,
    pub status_history: Vec<ReviewStatusEntry>,
}

/// Parsed contents of one reviewer's RSS+XFDF file.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedReviewFile {
    pub source_file: String,
    pub last_build_date: Option<String>,
    pub review_id: String,
    pub initiator: String,
    pub reviewer_email: String,
    pub reviewer_name: String,
    pub items: Vec<ReviewCommentItem>,
}

/// In-memory tracking of synced remote comments on an open document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncTracker {
    /// Comment `/NM` UUIDs loaded from *other* reviewers' server XML files (never published to mine).
    pub remote_others: HashSet<String>,
    /// Comment `/NM` UUIDs known to be in *my* server XML at the last pull or publish.
    pub remote_mine: HashSet<String>,
    /// Semantic fingerprints of my comments at the last pull or publish, for live pending counts.
    pub mine_fingerprints: HashMap<String, String>,
    /// Comment `/NM` UUIDs already embedded in the PDF before any sync (used to avoid claiming
    /// foreign cached comments embedded by another reviewer).
    pub initial_embedded: HashMap<String, String>,
    /// Whether at least one pull or publish has completed in this session.
    pub synced_once: bool,
    /// Total number of server items seen on the last pull.
    pub last_sync_count: usize,
    /// Number of reviewer XML files seen on the last pull.
    pub last_reviewer_count: usize,
}

impl SyncTracker {
    /// Snapshot the document's pre-existing annotation `/NM` -> `/T` map at open time.
    pub fn from_document(doc: &Document) -> Self {
        let mut initial_embedded = HashMap::new();
        for p in pdfcraft_model::pages(doc) {
            let annots = p.dict.get(b"Annots").map(|a| doc.resolve(a)).and_then(|a| a.as_array().cloned()).unwrap_or_default();
            for a in annots {
                let Some(d) = doc.resolve(&a).as_dict().cloned() else { continue };
                if let Some(nm) = text_of(doc, &d, b"NM").filter(|s| !s.is_empty()) {
                    let author = text_of(doc, &d, b"T").unwrap_or_default();
                    initial_embedded.insert(nm, author);
                }
            }
        }
        Self { initial_embedded, ..Default::default() }
    }

    /// Every remote UUID previously pulled into this document.
    pub fn previously_synced(&self) -> HashSet<String> {
        self.remote_others.iter().chain(&self.remote_mine).cloned().collect()
    }
}

/// Summary of merging shared-review server files into an open PDF document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncPullReport {
    pub reviewers: usize,
    pub total_server_items: usize,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub unchanged: usize,
    pub remote_others: HashSet<String>,
    pub remote_mine: HashSet<String>,
    pub mine_fingerprints: HashMap<String, String>,
    pub warnings: Vec<String>,
}

/// Pending local comment changes relative to the last synced/published state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingChanges {
    pub added: usize,
    pub updated: usize,
    pub deleted: usize,
}

impl PendingChanges {
    pub fn total(self) -> usize {
        self.added + self.updated + self.deleted
    }

    pub fn is_empty(self) -> bool {
        self.total() == 0
    }
}

/// Warning emitted when deleting one of the current user's comments would orphan another
/// reviewer's reply on the shared-review server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherReplyWarning {
    pub target_uuid: String,
    pub reply_uuid: String,
    pub reply_author: String,
    pub reply_content: String,
}

/// Inputs for planning a safe Read-Modify-Write update to the current reviewer's XML file.
pub struct PublishRequest<'a> {
    pub review: &'a SharedReviewMetadata,
    pub pdf_name: &'a str,
    pub identity: &'a ReviewerIdentity,
    pub existing_my_xml: Option<&'a str>,
    pub other_xmls: &'a [(String, String)],
    pub tracker: &'a SyncTracker,
    pub now: DateTime<FixedOffset>,
    pub force_delete: bool,
}

/// Result of [`plan_publish_xml`]: validated XML ready for atomic write plus change details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishPlan {
    pub target_filename: String,
    /// `Some(xml)` only when there are actual changes to write; `None` if already up to date.
    pub xml: Option<String>,
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub deleted: Vec<String>,
    pub unchanged: usize,
    pub blocked_deletes: Vec<OtherReplyWarning>,
    pub synced_mine: HashSet<String>,
    pub mine_fingerprints: HashMap<String, String>,
}

// ── identity & URI helpers ──────────────────────────────────────────────────────────────────

/// Convert a reviewer's email to the shared-review XML filename (`a@b.com` → `a.at.b.com.xml`).
pub fn email_to_xml_filename(email: &str) -> Result<String, DataError> {
    let trimmed = email.trim();
    let Some((local, domain)) = trimmed.split_once('@') else {
        return Err(DataError::Malformed("a valid email address containing '@' is required".into()));
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return Err(DataError::Malformed("a valid email address containing '@' is required".into()));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
        || trimmed.chars().any(char::is_control)
    {
        return Err(DataError::Malformed("the email address contains characters that cannot be used in a filename".into()));
    }
    Ok(format!("{local}.at.{domain}.xml"))
}

/// Format display name and email as `Name (email)` (or `Name` if `email` is empty, or `email` if
/// `name` is empty), avoiding double-appending `(email)`.
pub fn format_review_author(author: &str, email: &str) -> String {
    let author = author.trim();
    let email = email.trim();
    if email.is_empty() {
        return author.to_owned();
    }
    if author.is_empty() {
        return email.to_owned();
    }
    let needle = format!("({email})");
    if author.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()) {
        author.to_owned()
    } else {
        format!("{author} ({email})")
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Convert `smb://host/share/path/` to a Windows UNC path `\\host\share\path`.
pub fn smb_uri_to_unc(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    let rest = trimmed.get(..6)?.eq_ignore_ascii_case("smb://").then(|| trimmed.get(6..))??;
    // Strip optional query/fragment.
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    // Strip optional `user@` and `:port` from authority.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().unwrap_or(host_port).trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty() {
        return None;
    }
    let decoded = percent_decode(raw_path).replace('/', "\\");
    let path = decoded.trim_matches('\\');
    if path.is_empty() { Some(format!(r"\\{host}")) } else { Some(format!(r"\\{host}\{path}")) }
}

/// Convert a `file://` URI into a filesystem path (supports `file:///C:/...`, `file://localhost/...`,
/// `file:///tmp/...`, and `file://host/share/...`).
pub fn file_uri_to_path(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    let rest = trimmed.get(..7)?.eq_ignore_ascii_case("file://").then(|| trimmed.get(7..))??;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    if let Some(after_local) = rest.strip_prefix('/') {
        let decoded = percent_decode(after_local);
        // Windows drive form `file:///C:/path` -> `C:\path` (or `/path` on Unix).
        let bytes = decoded.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let trimmed_slash = decoded.trim_end_matches(['/', '\\']);
            return Some(if cfg!(windows) { trimmed_slash.replace('/', "\\") } else { trimmed_slash.to_owned() });
        }
        return Some(format!("/{}", decoded.trim_end_matches('/')));
    }
    if let Some(after_localhost) = rest.strip_prefix("localhost/").or_else(|| rest.strip_prefix("LOCALHOST/")) {
        return file_uri_to_path(&format!("file:///{after_localhost}"));
    }
    // UNC-like `file://host/share/path`
    let (host, raw_path) = rest.split_once('/')?;
    if host.is_empty() {
        return None;
    }
    let decoded = percent_decode(raw_path).replace('/', "\\");
    let path = decoded.trim_matches('\\');
    Some(if path.is_empty() { format!(r"\\{host}") } else { format!(r"\\{host}\{path}") })
}

// ── PDF discovery ───────────────────────────────────────────────────────────────────────────

/// Inspect a PDF document for embedded `Collab.registerReview(...)` shared-review metadata.
pub fn discover_review(doc: &Document) -> Option<SharedReviewMetadata> {
    let js = find_shared_review_js(doc)?;
    parse_register_review_js(&js)
}

fn find_shared_review_js(doc: &Document) -> Option<String> {
    for (_, script) in pdfcraft_forms::document_scripts_named(doc) {
        if script.contains("Collab.registerReview") {
            return Some(script);
        }
    }
    // Fallback: scan up to the last 200 indirect objects (incremental updates typically sit at the tail).
    let mut nums: Vec<u32> = doc.object_numbers();
    nums.sort_unstable();
    let start = nums.len().saturating_sub(200);
    let mut budget = pdfcraft_cos::DecodeBudget::new(1 << 20, 1024);
    for &num in nums[start..].iter().rev() {
        let obj = doc.get(ObjRef::new(num, doc.generation(num)));
        let Some(dict) = obj.as_dict() else { continue };
        let Some(js_obj) = dict.get(b"JS") else { continue };
        let text = match &*doc.resolve(js_obj) {
            Object::String(s) => s.to_text(),
            Object::Stream(st) => budget.decode(st).ok().map(|b| decode_js_bytes(&b)).unwrap_or_default(),
            _ => continue,
        };
        if text.contains("Collab.registerReview") {
            return Some(text);
        }
    }
    None
}

fn decode_js_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..].as_chunks::<2>().0.iter().map(|&c| u16::from_be_bytes(c)).collect();
        String::from_utf16_lossy(&units)
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..].as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Parse a `Collab.registerReview(...)` script snippet into [`SharedReviewMetadata`].
pub fn parse_register_review_js(js: &str) -> Option<SharedReviewMetadata> {
    if !js.contains("Collab.registerReview") {
        return None;
    }
    let review_id = parse_js_field(js, "id").unwrap_or_default();
    let initiator = parse_js_field(js, "initiator").unwrap_or_default();
    let source_uri = parse_js_field(js, "source").unwrap_or_default();
    let driver = parse_js_field(js, "driver").unwrap_or_default();
    let version_info = parse_js_field(js, "versionInfo").unwrap_or_default();

    let (mode, server_dir) = if let Some(unc) = smb_uri_to_unc(&source_uri) {
        (ReviewMode::SharedSmb, unc)
    } else if let Some(path) = file_uri_to_path(&source_uri) {
        (ReviewMode::SharedFolder, path)
    } else {
        (ReviewMode::SharedOther, String::new())
    };
    Some(SharedReviewMetadata { mode, review_id, initiator, source_uri, driver, version_info, server_dir })
}

/// Extract a property value (`key : (new String("..."))`, `key : "..."`, `key : (new Number(26))`)
/// from an object literal inside `Collab.registerReview`.
fn parse_js_field(js: &str, key: &str) -> Option<String> {
    let bytes = js.as_bytes();
    let kbytes = key.as_bytes();
    let mut pos = 0;
    while let Some(rel) = js[pos..].find(key) {
        let start = pos + rel;
        let end = start + kbytes.len();
        let left_ok = start == 0 || !is_js_ident(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_js_ident(bytes[end]);
        pos = end;
        if !left_ok || !right_ok {
            continue;
        }
        let after_ws = js[end..].trim_start();
        let Some(after_colon) = after_ws.strip_prefix(':') else { continue };
        if let Some(val) = parse_js_value(after_colon.trim_start()) {
            return Some(val);
        }
    }
    None
}

fn is_js_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn parse_js_value(mut s: &str) -> Option<String> {
    while let Some(inner) = s.strip_prefix('(') {
        s = inner.trim_start();
    }
    if let Some(rest) = s.strip_prefix("new")
        && rest.as_bytes().first().is_some_and(u8::is_ascii_whitespace)
    {
        let rest = rest.trim_start();
        if let Some(after_ctor) = rest.strip_prefix("String").or_else(|| rest.strip_prefix("Number")) {
            let after_ctor = after_ctor.trim_start();
            if let Some(inside) = after_ctor.strip_prefix('(') {
                return parse_js_literal(inside.trim_start());
            }
        }
    }
    parse_js_literal(s)
}

fn parse_js_literal(s: &str) -> Option<String> {
    let first = *s.as_bytes().first()?;
    if first == b'"' || first == b'\'' {
        let quote = first as char;
        let mut chars = s[1..].chars();
        let mut out = String::new();
        while let Some(ch) = chars.next() {
            if ch == quote {
                return Some(out);
            }
            if ch == '\\' {
                match chars.next()? {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if hex.len() == 4
                            && let Ok(code) = u32::from_str_radix(&hex, 16)
                            && let Some(c) = char::from_u32(code)
                        {
                            out.push(c);
                        }
                    }
                    other => out.push(other),
                }
            } else {
                out.push(ch);
            }
        }
        return None;
    }
    let num_end = s.bytes().take_while(|b| b.is_ascii_digit() || *b == b'.').count();
    (num_end > 0).then(|| s[..num_end].to_owned())
}

// ── timestamps (chrono) ─────────────────────────────────────────────────────────────────────

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Build a fixed-offset `DateTime` from Unix epoch seconds and seconds east of UTC (falls back to
/// UTC Unix epoch if the inputs are out of range).
pub fn datetime_from_unix(unix_secs: i64, offset_secs: i32) -> DateTime<FixedOffset> {
    let utc = DateTime::from_timestamp(unix_secs, 0).unwrap_or(DateTime::UNIX_EPOCH);
    match FixedOffset::east_opt(offset_secs.clamp(-86_399, 86_399)) {
        Some(offset) => utc.with_timezone(&offset),
        None => utc.fixed_offset(),
    }
}

/// Format an RFC 2822 timestamp with a colon timezone offset (`Thu, 17 Dec 2026 17:29:14 +08:00`),
/// matching the format shared-review RSS feeds use.
pub fn format_rfc2822_review(dt: DateTime<FixedOffset>) -> String {
    let wd = WEEKDAYS[dt.weekday().num_days_from_monday() as usize];
    let mo = MONTHS[(dt.month() - 1) as usize];
    let offset_secs = dt.offset().local_minus_utc();
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    let tz_h = abs / 3600;
    let tz_m = (abs % 3600) / 60;
    format!(
        "{wd}, {:02} {mo} {:04} {:02}:{:02}:{:02} {sign}{tz_h:02}:{tz_m:02}",
        dt.day(),
        dt.year(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

/// Parse an RFC 2822 timestamp (with `+08:00`, `+0800`, or `GMT`/`UTC`).
pub fn parse_rfc2822_review(s: &str) -> Option<DateTime<FixedOffset>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    // `chrono::DateTime::parse_from_rfc2822` expects `+HHMM` without colon.
    let normalized = if trimmed.len() >= 6 {
        let tail = &trimmed[trimmed.len() - 6..];
        let b = tail.as_bytes();
        if matches!(b[0], b'+' | b'-')
            && b[1].is_ascii_digit()
            && b[2].is_ascii_digit()
            && b[3] == b':'
            && b[4].is_ascii_digit()
            && b[5].is_ascii_digit()
        {
            format!("{}{}{}", &trimmed[..trimmed.len() - 6], &tail[..3], &tail[4..])
        } else {
            trimmed.to_owned()
        }
    } else {
        trimmed.to_owned()
    };
    DateTime::parse_from_rfc2822(&normalized).ok()
}

/// Format a PDF date matching XFDF shared-review attributes (`D:20261217172914+08'00'`).
pub fn format_pdf_date_review(dt: DateTime<FixedOffset>) -> String {
    let offset_secs = dt.offset().local_minus_utc();
    let tz = if offset_secs == 0 {
        "Z".to_owned()
    } else {
        let sign = if offset_secs < 0 { '-' } else { '+' };
        let abs = offset_secs.unsigned_abs();
        format!("{sign}{:02}'{:02}'", abs / 3600, (abs % 3600) / 60)
    };
    format!("D:{:04}{:02}{:02}{:02}{:02}{:02}{tz}", dt.year(), dt.month(), dt.day(), dt.hour(), dt.minute(), dt.second())
}

/// Parse a PDF date string (`D:YYYYMMDDHHMMSS+HH'MM'` or `D:YYYYMMDDHHMMSSZ`).
pub fn parse_pdf_date_review(s: &str) -> Option<DateTime<FixedOffset>> {
    let raw = s.trim();
    let body = raw.strip_prefix("D:").unwrap_or(raw);
    if body.len() < 14 {
        return None;
    }
    let yr: i32 = body.get(0..4)?.parse().ok()?;
    let mo: u32 = body.get(4..6)?.parse().ok()?;
    let dy: u32 = body.get(6..8)?.parse().ok()?;
    let hr: u32 = body.get(8..10)?.parse().ok()?;
    let mi: u32 = body.get(10..12)?.parse().ok()?;
    let sc: u32 = body.get(12..14)?.parse().ok()?;
    let naive = NaiveDateTime::new(NaiveDate::from_ymd_opt(yr, mo, dy)?, NaiveTime::from_hms_opt(hr, mi, sc)?);
    let tz = body.get(14..).unwrap_or("");
    let offset = if tz.is_empty() || tz == "Z" || tz == "z" {
        FixedOffset::east_opt(0)?
    } else {
        let sign: i32 = match tz.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let rest = tz.get(1..)?.replace('\'', "");
        let tzh: i32 = rest.get(0..2)?.parse().ok()?;
        let tzm: i32 = rest.get(2..4).and_then(|m| m.parse().ok()).unwrap_or(0);
        FixedOffset::east_opt(sign * (tzh * 3600 + tzm * 60))?
    };
    offset.from_local_datetime(&naive).single()
}

// ── XML & XFA XHTML description encoding ────────────────────────────────────────────────────

/// Escape XML special characters and encode non-ASCII codepoints as decimal numeric entities
/// (`&#xxxx;`), preventing CJK garbling in shared-review clients.
pub fn xml_escape_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) > 127 => {
                let _ = write!(out, "&#{};", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Build the inner XFA XHTML `<body>` string stored (XML-escaped) inside RSS `<description>`.
pub fn build_description_xhtml(text: &str) -> String {
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    let inner: String = norm.split('\n').map(xml_escape_ascii).collect::<Vec<_>>().join("&#13;");
    if inner.is_empty() {
        String::from(
            "<?xml version=\"1.0\"?><body xmlns=\"http://www.w3.org/1999/xhtml\" \
             xmlns:xfa=\"http://www.xfa.org/schema/xfa-data/1.0/\" \
             xfa:APIVersion=\"Acrobat:25.1.0\" xfa:spec=\"2.0.2\" ><p></p></body>",
        )
    } else {
        format!(
            "<?xml version=\"1.0\"?><body xmlns=\"http://www.w3.org/1999/xhtml\" \
             xmlns:xfa=\"http://www.xfa.org/schema/xfa-data/1.0/\" \
             xfa:APIVersion=\"Acrobat:25.1.0\" xfa:spec=\"2.0.2\" >\
             <p dir=\"ltr\"><span dir=\"ltr\" style=\"font-size:10.5pt;text-align:left;color:#000000;\
             font-weight:normal;font-style:normal\">{inner}</span></p></body>"
        )
    }
}

/// Extract plain text from an RSS `<description>` XHTML payload.
pub fn parse_description_xhtml(desc: &str) -> String {
    let trimmed = desc.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let unescaped = if !trimmed.contains("<body") && trimmed.contains("&lt;body") {
        craft_xml::unescape(trimmed)
    } else {
        trimmed.to_owned()
    };
    let clean = strip_xml_decl(&unescaped);
    if check_form_xml_depth(clean).is_ok()
        && let Ok(root) = parse_form_xml(clean)
    {
        let mut paragraphs = Vec::new();
        collect_paragraphs(&root, &mut paragraphs);
        if !paragraphs.is_empty() {
            return paragraphs.join("\n").trim().to_owned();
        }
        return root.deep_text().replace('\r', "\n").trim().to_owned();
    }
    // Fallback: strip tags and unescape entities.
    strip_tags_fallback(clean)
}

fn strip_xml_decl(s: &str) -> &str {
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix("<?xml")
        && let Some(end) = rest.find("?>")
    {
        return rest[end + 2..].trim_start();
    }
    t
}

fn collect_paragraphs(el: &craft_xml::El, out: &mut Vec<String>) {
    if el.local().eq_ignore_ascii_case("p") {
        out.push(el.deep_text().replace('\r', "\n"));
        return;
    }
    for child in el.elements() {
        collect_paragraphs(child, out);
    }
}

fn strip_tags_fallback(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    craft_xml::unescape(&out).replace('\r', "\n").trim().to_owned()
}

// ── RSS 2.0 + XFDF reader ───────────────────────────────────────────────────────────────────

/// Parse a single reviewer's RSS 2.0 + XFDF XML file.
pub fn parse_review_xml(xml: &str, source_file: &str, is_mine: bool) -> Result<ParsedReviewFile, DataError> {
    let clean = xml.trim_start_matches('\u{feff}');
    check_form_xml_depth(clean)?;
    let root = parse_form_xml(clean).map_err(|e| DataError::Malformed(e.to_string()))?;
    if !root.local().eq_ignore_ascii_case("rss") {
        return Err(DataError::UnknownFormat);
    }
    let Some(channel) = root.child(craft_xml::Local("channel")) else {
        return Err(DataError::Malformed("shared review XML is missing <channel>".into()));
    };
    let last_build_date = channel.child(craft_xml::Local("lastBuildDate")).map(|e| e.text().trim().to_owned()).filter(|s| !s.is_empty());
    let (mut review_id, mut initiator, mut reviewer_email, mut reviewer_name) = (String::new(), String::new(), String::new(), String::new());
    if let Some(ri) = channel.child(craft_xml::Local("reviewInfo")) {
        review_id = ri.child(craft_xml::Local("reviewID")).map(|e| e.text().trim().to_owned()).unwrap_or_default();
        initiator = ri.child(craft_xml::Local("initiator")).map(|e| e.text().trim().to_owned()).unwrap_or_default();
        if let Some(rev) = ri.child(craft_xml::Local("reviewer")) {
            reviewer_email = rev.child(craft_xml::Local("email")).map(|e| e.text().trim().to_owned()).unwrap_or_default();
            reviewer_name = rev.child(craft_xml::Local("displayName")).map(|e| e.text().trim().to_owned()).unwrap_or_default();
        }
    }
    let mut items = Vec::new();
    for item_el in channel.children(craft_xml::Local("item")) {
        if let Some(item) = parse_item_element(item_el, source_file, is_mine) {
            items.push(item);
        }
    }
    Ok(ParsedReviewFile { source_file: source_file.to_owned(), last_build_date, review_id, initiator, reviewer_email, reviewer_name, items })
}

fn find_annot_element(item_el: &craft_xml::El) -> Option<(&craft_xml::El, &'static str, String)> {
    for child in item_el.elements() {
        let local = child.local().to_ascii_lowercase();
        if let Some((subtype, _)) = SUBTYPES.iter().find(|(_, tag)| *tag == local) {
            return Some((child, *subtype, local));
        }
    }
    None
}

fn parse_item_element(item_el: &craft_xml::El, source_file: &str, is_mine: bool) -> Option<ReviewCommentItem> {
    let (annot_el, _, tag) = find_annot_element(item_el)?;
    let guid = item_el.child(craft_xml::Local("guid")).map(|e| e.text().trim().to_owned()).unwrap_or_default();
    let author_rss = item_el.child(craft_xml::Local("author")).map(|e| e.text().trim().to_owned()).unwrap_or_default();
    let pub_date = item_el.child(craft_xml::Local("pubDate")).map(|e| e.text().trim().to_owned()).unwrap_or_default();
    let desc_raw = item_el.child(craft_xml::Local("description")).map(|e| e.text().into_owned()).unwrap_or_default();

    let contents = annot_el
        .child(craft_xml::Local("contents"))
        .map(|e| e.text().replace("\r\n", "\n").replace('\r', "\n"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| parse_description_xhtml(&desc_raw));

    let page = annot_el
        .attr("page")
        .and_then(|p| p.parse::<usize>().ok())
        .or_else(|| guid.split_once('-').and_then(|(p, _)| p.parse::<usize>().ok()))
        .unwrap_or(0);
    let uuid = annot_el
        .attr("name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| guid.split_once('-').map(|(_, id)| id.to_owned()))
        .unwrap_or_default();
    let rect_str = annot_el.attr("rect").unwrap_or_default().to_owned();
    let rect = csv(&rect_str);
    let popup_rect = annot_el.child(craft_xml::Local("popup")).and_then(|p| p.attr("rect")).unwrap_or_default().to_owned();
    let author = annot_el.attr("title").filter(|s| !s.is_empty()).map(str::to_owned).unwrap_or(author_rss);
    let ref_type = annot_el.attr("reftype").or_else(|| annot_el.attr("replyType")).unwrap_or_default().to_owned();
    let intent = annot_el.attr("intent").or_else(|| annot_el.attr("IT")).unwrap_or_default().to_owned();

    Some(ReviewCommentItem {
        uuid,
        guid,
        tag,
        intent,
        page,
        author,
        subject: annot_el.attr("subject").unwrap_or_default().to_owned(),
        color: annot_el.attr("color").unwrap_or_default().to_owned(),
        opacity: annot_el.attr("opacity").unwrap_or_default().to_owned(),
        contents,
        created: annot_el.attr("creationdate").unwrap_or_default().to_owned(),
        modified: annot_el.attr("date").unwrap_or_default().to_owned(),
        pub_date,
        in_reply_to: annot_el.attr("inreplyto").unwrap_or_default().to_owned(),
        ref_type,
        state: annot_el.attr("state").unwrap_or_default().to_owned(),
        state_model: annot_el.attr("statemodel").unwrap_or_default().to_owned(),
        flags: annot_el.attr("flags").unwrap_or_default().to_owned(),
        rect,
        rect_str,
        coords: annot_el.attr("coords").unwrap_or_default().to_owned(),
        popup_rect,
        source_file: source_file.to_owned(),
        is_mine,
    })
}

/// Group flat shared-review items into top-level threads with nested replies, grouped items, and
/// review status history.
pub fn build_comment_threads(items: &[ReviewCommentItem]) -> Vec<ReviewThread> {
    let mut idx_by_uuid: HashMap<&str, usize> = HashMap::new();
    let mut threads: Vec<ReviewThread> = Vec::new();
    let mut child_indices: Vec<usize> = Vec::new();

    for (i, item) in items.iter().enumerate() {
        if item.in_reply_to.is_empty() {
            let pos = threads.len();
            if !item.uuid.is_empty() {
                idx_by_uuid.insert(item.uuid.as_str(), pos);
            }
            threads.push(ReviewThread {
                root: item.clone(),
                replies: Vec::new(),
                group_items: Vec::new(),
                review_status: String::new(),
                status_history: Vec::new(),
            });
        } else {
            child_indices.push(i);
        }
    }

    // Resolve multi-level parent chains back to their root thread (bounded to avoid cycles).
    let parent_of: HashMap<&str, &str> =
        items.iter().filter(|i| !i.uuid.is_empty() && !i.in_reply_to.is_empty()).map(|i| (i.uuid.as_str(), i.in_reply_to.as_str())).collect();

    let mut orphans = Vec::new();
    for i in child_indices {
        let item = &items[i];
        let mut cursor = item.in_reply_to.as_str();
        let mut root_pos = idx_by_uuid.get(cursor).copied();
        let mut hops = 0;
        while root_pos.is_none() && hops < 64 {
            let Some(&next) = parent_of.get(cursor) else { break };
            cursor = next;
            root_pos = idx_by_uuid.get(cursor).copied();
            hops += 1;
        }
        let Some(pos) = root_pos else {
            orphans.push(ReviewThread {
                root: item.clone(),
                replies: Vec::new(),
                group_items: Vec::new(),
                review_status: String::new(),
                status_history: Vec::new(),
            });
            continue;
        };
        let thread = &mut threads[pos];
        if item.state_model.eq_ignore_ascii_case("Review") && !item.state.is_empty() {
            thread.status_history.push(ReviewStatusEntry {
                uuid: item.uuid.clone(),
                state: item.state.clone(),
                author: item.author.clone(),
                modified: item.modified.clone(),
                source_file: item.source_file.clone(),
            });
        } else if item.ref_type.eq_ignore_ascii_case("Group") {
            thread.group_items.push(item.clone());
        } else {
            thread.replies.push(item.clone());
        }
    }

    for t in &mut threads {
        t.replies.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.modified.cmp(&b.modified)));
        if !t.status_history.is_empty() {
            t.status_history.sort_by(|a, b| a.modified.cmp(&b.modified));
            if let Some(last) = t.status_history.last() {
                t.review_status = last.state.clone();
            }
        }
    }
    threads.extend(orphans);
    threads.sort_by(|a, b| a.root.page.cmp(&b.root.page).then_with(|| a.root.created.cmp(&b.root.created)));
    threads
}

// ── semantic fingerprinting ─────────────────────────────────────────────────────────────────

fn normalize_fingerprint_subject<'a>(sub: &str, subj: &'a str) -> &'a str {
    let trimmed = subj.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(title_type_label(sub)) { "" } else { trimmed }
}

fn annot_fingerprint_from_dict(doc: &Document, page: usize, d: &Dict, irt_nm: Option<&str>) -> String {
    let sub = d.name(b"Subtype").map(|s| String::from_utf8_lossy(s).to_ascii_lowercase()).unwrap_or_default();
    let contents_raw = text_of(doc, d, b"Contents").unwrap_or_default().replace("\r\n", "\n").replace('\r', "\n");
    let contents = contents_raw.trim();
    let subj_raw = text_of(doc, d, b"Subj").unwrap_or_default();
    let subj = normalize_fingerprint_subject(&sub, &subj_raw);
    let color = hex(&nums_of(doc, d.get(b"C"))).unwrap_or_default().to_ascii_lowercase();
    let rect_nums = nums_of(doc, d.get(b"Rect"));
    let rect = fingerprint_rect(&sub, irt_nm.unwrap_or(""), &rect_nums);
    let coords = quantize_nums(&nums_of(doc, d.get(b"QuadPoints")));
    let state = text_of(doc, d, b"State").unwrap_or_default();
    let state_model = text_of(doc, d, b"StateModel").unwrap_or_default();
    let rt = match d.name(b"RT") {
        Some(b"Group") => "Group",
        _ => "",
    };
    let it = d.name(b"IT").map(|s| String::from_utf8_lossy(s).into_owned()).unwrap_or_default();
    let opacity = d
        .get(b"CA")
        .and_then(|o| doc.resolve(o).as_f64())
        .filter(|v| v.is_finite())
        .map(|v| format!("{v:.2}"))
        .filter(|s| s != "1.00")
        .unwrap_or_default();
    format!("{page}|{sub}|{contents}|{subj}|{color}|{rect}|{coords}|{state}|{state_model}|{rt}|{it}|{opacity}|{}", irt_nm.unwrap_or(""))
}

fn annot_fingerprint_from_item(item: &ReviewCommentItem) -> String {
    let sub = item.tag.to_ascii_lowercase();
    let contents_raw = item.contents.replace("\r\n", "\n").replace('\r', "\n");
    let contents = contents_raw.trim();
    let subj = normalize_fingerprint_subject(&sub, &item.subject);
    let color = item.color.trim().to_ascii_lowercase();
    let rect = fingerprint_rect(&sub, &item.in_reply_to, &item.rect);
    let coords = quantize_nums(&csv(&item.coords));
    let rt = if item.ref_type.eq_ignore_ascii_case("group") { "Group" } else { "" };
    let opacity = item
        .opacity
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| format!("{v:.2}"))
        .filter(|s| s != "1.00")
        .unwrap_or_default();
    format!(
        "{}|{sub}|{contents}|{subj}|{color}|{rect}|{coords}|{}|{}|{rt}|{}|{opacity}|{}",
        item.page, item.state, item.state_model, item.intent, item.in_reply_to
    )
}

/// Normalize rect for fingerprinting:
/// - Text replies (`sub == "text"` with `inreplyto`) have no independent page geometry.
/// - Standalone sticky notes (`sub == "text"`) are anchored by upper-left `(x0, y1)` because
///   viewers normalize icon boxes to fixed sizes (`NOTE_SIZE` vs Acrobat's 24pt).
fn fingerprint_rect(sub: &str, in_reply_to: &str, rect: &[f64]) -> String {
    if sub == "text" {
        if !in_reply_to.is_empty() {
            return String::new();
        }
        if rect.len() == 4 {
            let x0 = rect[0].min(rect[2]);
            let y1 = rect[1].max(rect[3]);
            return quantize_nums(&[x0, y1]);
        }
    }
    if rect.len() == 4 {
        quantize_nums(&[rect[0].min(rect[2]), rect[1].min(rect[3]), rect[0].max(rect[2]), rect[1].max(rect[3])])
    } else {
        quantize_nums(rect)
    }
}

fn quantize_nums(nums: &[f64]) -> String {
    nums.iter().map(|v| format!("{:.2}", if v.is_finite() { *v } else { 0.0 })).collect::<Vec<_>>().join(",")
}

// ── sync pull into COS Document ─────────────────────────────────────────────────────────────

/// Merge comments from all shared-review reviewer XML files into `doc`.
///
/// Transactional: on error, `doc` is left untouched. Removes comments that were in
/// `previously_synced` and are no longer present in any server file, updates changed comments by
/// `/NM`, adds new ones, and links `/IRT` across all reviewers' files in one pass.
pub fn sync_from_review_files(
    doc: &mut Document,
    files: &[ReviewFileInput],
    previously_synced: &HashSet<String>,
) -> Result<SyncPullReport, DataError> {
    let mut work = doc.clone();
    let report = sync_from_review_files_into(&mut work, files, previously_synced)?;
    *doc = work;
    Ok(report)
}

fn sync_from_review_files_into(
    doc: &mut Document,
    files: &[ReviewFileInput],
    previously_synced: &HashSet<String>,
) -> Result<SyncPullReport, DataError> {
    let pages: Vec<ObjRef> = pdfcraft_model::pages(doc).iter().map(|p| p.obj).collect();
    let mut report = SyncPullReport::default();

    // Parse all XML files first and collect root XML trees so `annot_from_xml` sees every attribute/child.
    let mut parsed_trees: Vec<(String, bool, craft_xml::El)> = Vec::new();
    for file in files {
        let clean = file.xml.trim_start_matches('\u{feff}');
        if let Err(err) = check_form_xml_depth(clean) {
            report.warnings.push(format!("{}: {err}", file.filename));
            continue;
        }
        match parse_form_xml(clean) {
            Ok(root) if root.local().eq_ignore_ascii_case("rss") => {
                report.reviewers += 1;
                parsed_trees.push((file.filename.clone(), file.is_mine, root));
            }
            Ok(_) => report.warnings.push(format!("{}: not a shared-review RSS feed", file.filename)),
            Err(err) => report.warnings.push(format!("{}: {err}", file.filename)),
        }
    }

    // Collect every server UUID so we know which previously-synced comments were deleted remotely.
    let mut seen_server_uuids: HashSet<String> = HashSet::new();
    for (filename, is_mine, root) in &parsed_trees {
        let Some(channel) = root.child(craft_xml::Local("channel")) else { continue };
        for item_el in channel.children(craft_xml::Local("item")) {
            let Some(parsed) = parse_item_element(item_el, filename, *is_mine) else { continue };
            if !parsed.uuid.is_empty() {
                seen_server_uuids.insert(parsed.uuid.clone());
                if *is_mine {
                    report.remote_mine.insert(parsed.uuid.clone());
                    report.mine_fingerprints.insert(parsed.uuid.clone(), annot_fingerprint_from_item(&parsed));
                } else {
                    report.remote_others.insert(parsed.uuid.clone());
                }
            }
        }
    }

    // Remove annotations that were previously synced from server files and no longer exist on the server.
    let to_remove: HashSet<String> = previously_synced.difference(&seen_server_uuids).cloned().collect();
    if !to_remove.is_empty() {
        report.removed = remove_annotations_by_nm(doc, &pages, &to_remove)?;
    }

    // Snapshot existing annotations by `/NM` so unchanged ones aren't unnecessarily churned.
    let existing_fp = existing_annotation_fingerprints(doc);

    let mut by_name: HashMap<String, ObjRef> = HashMap::new();
    let mut later_irt: HashMap<ObjRef, String> = HashMap::new();
    let mut appearance_budget = crate::appearance::MAX_IMPORT_APPEARANCE_BYTES;

    for (filename, is_mine, root) in &parsed_trees {
        let root_ns: Vec<(String, String)> = root.ns_decls().map(|(p, u)| (p.to_owned(), u.to_owned())).collect();
        let Some(channel) = root.child(craft_xml::Local("channel")) else { continue };
        for item_el in channel.children(craft_xml::Local("item")) {
            let Some((annot_el, subtype, _)) = find_annot_element(item_el) else { continue };
            let Some(parsed) = parse_item_element(item_el, filename, *is_mine) else { continue };
            report.total_server_items += 1;
            let Some(&page_ref) = pages.get(parsed.page) else {
                report.warnings.push(format!("{}: comment {} references page {} outside document", filename, parsed.uuid, parsed.page + 1));
                continue;
            };

            let item_fp = annot_fingerprint_from_item(&parsed);
            if !parsed.uuid.is_empty()
                && let Some((existing_ref, existing_page, old_fp)) = existing_fp.get(&parsed.uuid)
                && *existing_page == parsed.page
                && *old_fp == item_fp
            {
                by_name.insert(parsed.uuid.clone(), *existing_ref);
                report.unchanged += 1;
                continue;
            }

            let mut item_ns = root_ns.clone();
            item_ns.extend(channel.ns_decls().map(|(p, u)| (p.to_owned(), u.to_owned())));
            item_ns.extend(item_el.ns_decls().map(|(p, u)| (p.to_owned(), u.to_owned())));
            let Some(mut dict) = annot_from_xml(annot_el, &item_ns, subtype, page_ref) else { continue };

            if !parsed.uuid.is_empty() && !dict.contains(b"NM") {
                dict.set(b"NM".to_vec(), PdfString::text(&parsed.uuid));
            }
            if !parsed.author.is_empty() && !dict.contains(b"T") {
                dict.set(b"T".to_vec(), PdfString::text(&parsed.author));
            }
            if !parsed.contents.is_empty() && !dict.contains(b"Contents") {
                let pdf_text = parsed.contents.replace("\r\n", "\r").replace('\n', "\r");
                dict.set(b"Contents".to_vec(), PdfString::text(&pdf_text));
            }
            // Carry optional embedded appearance (skipping Redact, matching `import_xfdf_with`).
            if let Some(ap) = annot_el.child(craft_xml::Local("appearance")).filter(|_| subtype != "Redact") {
                let text = el_text(ap);
                if let Ok(tree) = crate::appearance::decode(&text, &mut appearance_budget) {
                    let ap_obj = crate::appearance::materialize(doc, tree);
                    dict.set(b"AP".to_vec(), ap_obj);
                }
            }

            // Replies (`Text` with `inreplyto` and not `/RT /Group`) live in the comment panel,
            // never as floating page icons: give them an empty 0×0 normal appearance like `add_reply`.
            if subtype == "Text"
                && !parsed.in_reply_to.is_empty()
                && !parsed.ref_type.eq_ignore_ascii_case("group")
                && !dict.contains(b"AP")
            {
                let mut stream_dict = Dict::new();
                stream_dict.set(b"Type".to_vec(), Object::name("XObject"));
                stream_dict.set(b"Subtype".to_vec(), Object::name("Form"));
                stream_dict.set(b"BBox".to_vec(), Object::Array(vec![0.into(), 0.into(), 0.into(), 0.into()]));
                let form_ref = doc.add(Object::Stream(pdfcraft_cos::Stream { dict: stream_dict, raw: Vec::new().into() }));
                let mut ap = Dict::new();
                ap.set(b"N".to_vec(), Object::Ref(form_ref));
                dict.set(b"AP".to_vec(), Object::Dict(ap));
            }

            let existed_before = !parsed.uuid.is_empty() && existing_fp.contains_key(&parsed.uuid);
            // If an existing annotation moved pages, remove the stale copy from its old page first.
            if let Some((_, old_page, _)) = existing_fp.get(&parsed.uuid)
                && *old_page != parsed.page
            {
                let mut single = HashSet::new();
                single.insert(parsed.uuid.clone());
                let _ = remove_annotations_by_nm(doc, &pages, &single)?;
            }

            let obj_ref = place(doc, page_ref, dict)?;
            later_irt.remove(&obj_ref);
            if !parsed.uuid.is_empty() {
                by_name.insert(parsed.uuid.clone(), obj_ref);
            }
            if !parsed.in_reply_to.is_empty() {
                later_irt.insert(obj_ref, parsed.in_reply_to.clone());
            }
            if let Some(pop) = annot_el.child(craft_xml::Local("popup"))
                && let Some(rect) = pop.attr("rect").map(csv).filter(|r| r.len() == 4)
            {
                add_popup(doc, page_ref, obj_ref, &rect, pop.attr("open") == Some("yes"))?;
            }

            if existed_before {
                report.updated += 1;
            } else {
                report.added += 1;
            }
        }
    }

    // Wire cross-reviewer `/IRT` references after every annotation is placed.
    for (r, irt) in later_irt {
        if let Some(parent) = by_name.get(&irt).copied().or_else(|| find_by_name(doc, &irt)) {
            doc.update_dict(r, |d| d.set(b"IRT".to_vec(), Object::Ref(parent)))?;
        }
    }

    Ok(report)
}

fn existing_annotation_fingerprints(doc: &Document) -> HashMap<String, (ObjRef, usize, String)> {
    let pages = pdfcraft_model::pages(doc);
    let names = annotation_names(doc, &pages, None);
    let mut out = HashMap::new();
    for (pi, p) in pages.iter().enumerate() {
        let annots = p.dict.get(b"Annots").map(|a| doc.resolve(a)).and_then(|a| a.as_array().cloned()).unwrap_or_default();
        for a in annots {
            let Some(r) = a.as_ref() else { continue };
            let Some(d) = doc.get(r).as_dict().cloned() else { continue };
            let Some(nm) = text_of(doc, &d, b"NM").filter(|s| !s.is_empty()) else { continue };
            let irt_nm = d.get(b"IRT").and_then(Object::as_ref).and_then(|p| names.get(&p)).map(String::as_str);
            let fp = annot_fingerprint_from_dict(doc, pi, &d, irt_nm);
            out.insert(nm, (r, pi, fp));
        }
    }
    out
}

fn remove_annotations_by_nm(doc: &mut Document, pages: &[ObjRef], target_nms: &HashSet<String>) -> Result<usize, DataError> {
    let mut removed_count = 0usize;
    for &page_ref in pages {
        let annots: Vec<Object> = doc
            .get(page_ref)
            .as_dict()
            .and_then(|p| p.get(b"Annots").cloned())
            .map(|a| doc.resolve(&a))
            .and_then(|a| a.as_array().cloned())
            .unwrap_or_default();
        if annots.is_empty() {
            continue;
        }
        let mut removed_refs: HashSet<ObjRef> = HashSet::new();
        let mut kept: Vec<Object> = Vec::with_capacity(annots.len());
        for a in annots {
            let held = a.as_ref().map(|r| doc.get(r));
            let dict = held.as_deref().and_then(Object::as_dict);
            let matched = dict
                .and_then(|d| text_of(doc, d, b"NM"))
                .is_some_and(|nm| target_nms.contains(&nm));
            if matched {
                if let Some(r) = a.as_ref() {
                    removed_refs.insert(r);
                }
                removed_count += 1;
            } else {
                kept.push(a);
            }
        }
        if !removed_refs.is_empty() {
            // Also drop Popups whose `/Parent` was removed.
            kept.retain(|a| {
                let Some(held) = a.as_ref().map(|r| doc.get(r)) else { return true };
                let Some(d) = held.as_dict() else { return true };
                d.name(b"Subtype") != Some(b"Popup".as_slice()) || d.reference(b"Parent").is_none_or(|p| !removed_refs.contains(&p))
            });
            doc.update_dict(page_ref, |p| p.set(b"Annots".to_vec(), Object::Array(kept)))?;
        }
    }
    Ok(removed_count)
}

// ── ownership & pending changes ─────────────────────────────────────────────────────────────

struct OwnedAnnot {
    uuid: String,
    page: usize,
    page_width: f64,
    tag: &'static str,
    subtype: Vec<u8>,
    dict: Dict,
    in_reply_to: Option<String>,
    fingerprint: String,
}

fn is_owned_by_me(
    nm: &str,
    author: &str,
    identity: &ReviewerIdentity,
    tracker: &SyncTracker,
    existing_server_mine: Option<&HashSet<String>>,
) -> bool {
    if tracker.remote_others.contains(nm) {
        return false;
    }
    if tracker.remote_mine.contains(nm) || existing_server_mine.is_some_and(|s| s.contains(nm)) {
        return true;
    }
    // If this annotation was already embedded in the PDF before syncing, only claim it when its
    // author matches our identity (never claim a foreign cached comment).
    if let Some(embedded_author) = tracker.initial_embedded.get(nm) {
        return embedded_author.is_empty() || identity.matches_author(embedded_author);
    }
    // Newly created in this session: if it carries an explicit foreign author (not matching ours),
    // still check if it matches ours or was created without an email configured yet.
    author.is_empty() || identity.matches_author(author) || !tracker.initial_embedded.contains_key(nm)
}

fn collect_owned_annotations(
    doc: &Document,
    identity: &ReviewerIdentity,
    tracker: &SyncTracker,
    existing_server_mine: Option<&HashSet<String>>,
) -> Vec<OwnedAnnot> {
    let pages = pdfcraft_model::pages(doc);
    let names = annotation_names(doc, &pages, None);
    let mut out = Vec::new();
    for (pi, p) in pages.iter().enumerate() {
        let mb = nums_of(doc, p.dict.get(b"MediaBox"));
        let page_width = if mb.len() == 4 { (mb[2] - mb[0]).abs().max(1.0) } else { 612.0 };
        let annots = p.dict.get(b"Annots").map(|a| doc.resolve(a)).and_then(|a| a.as_array().cloned()).unwrap_or_default();
        for a in annots {
            let Some(d) = doc.resolve(&a).as_dict().cloned() else { continue };
            let Some(sub) = d.name(b"Subtype") else { continue };
            let Some((_, tag)) = SUBTYPES.iter().find(|(s, _)| s.as_bytes() == sub) else { continue };
            let Some(nm) = a.as_ref().and_then(|r| names.get(&r)).cloned().or_else(|| text_of(doc, &d, b"NM")).filter(|s| !s.is_empty()) else {
                continue;
            };
            let author = text_of(doc, &d, b"T").unwrap_or_default();
            if !is_owned_by_me(&nm, &author, identity, tracker, existing_server_mine) {
                continue;
            }
            let in_reply_to = d.get(b"IRT").and_then(Object::as_ref).and_then(|r| names.get(&r)).cloned();
            let fingerprint = annot_fingerprint_from_dict(doc, pi, &d, in_reply_to.as_deref());
            out.push(OwnedAnnot {
                uuid: nm,
                page: pi,
                page_width,
                tag,
                subtype: sub.to_vec(),
                dict: d,
                in_reply_to,
                fingerprint,
            });
        }
    }
    out
}

/// Fast in-memory count of unpublished additions, edits, and deletions owned by `identity`.
pub fn pending_changes(doc: &Document, identity: &ReviewerIdentity, tracker: &SyncTracker) -> PendingChanges {
    let owned = collect_owned_annotations(doc, identity, tracker, None);
    let mut current_ids = HashSet::with_capacity(owned.len());
    let mut pending = PendingChanges::default();
    for a in &owned {
        current_ids.insert(a.uuid.as_str());
        match tracker.mine_fingerprints.get(&a.uuid) {
            None => pending.added += 1,
            Some(old_fp) if *old_fp != a.fingerprint => pending.updated += 1,
            Some(_) => {}
        }
    }
    for old_id in &tracker.remote_mine {
        if !current_ids.contains(old_id.as_str()) {
            pending.deleted += 1;
        }
    }
    pending
}

// ── RSS 2.0 + XFDF writer (Read-Modify-Write) ───────────────────────────────────────────────

/// Create a fresh RSS 2.0 + XFDF channel skeleton for a reviewer who has no server XML yet.
pub fn build_channel_skeleton(review: &SharedReviewMetadata, pdf_name: &str, identity: &ReviewerIdentity, when: DateTime<FixedOffset>) -> String {
    let now_rfc = format_rfc2822_review(when);
    let pdf_esc = xml_escape_ascii(pdf_name);
    let email_esc = xml_escape_ascii(identity.email.trim());
    let author_esc = xml_escape_ascii(if identity.author.trim().is_empty() { identity.email.trim() } else { identity.author.trim() });
    let corp_esc = xml_escape_ascii(identity.corporation.trim());
    let title_esc = xml_escape_ascii(identity.title.trim());
    let init_esc = xml_escape_ascii(review.initiator.trim());
    let rid_esc = xml_escape_ascii(review.review_id.trim());
    let version = if review.version_info.trim().is_empty() { "26" } else { review.version_info.trim() };
    let ver_esc = xml_escape_ascii(version);

    format!(
        "<?xml version=\"1.0\"?>\n\
         <rss version=\"2.0\"><channel>\
         <title>Comments on {pdf_esc} by {email_esc}</title>\n\
         <link>acrobat:Review?reviewID={rid_esc}</link>\n\
         <ttl>60</ttl>\n\
         <description>These are comments made by {email_esc} for the review of {pdf_esc}</description>\n\
         <lastBuildDate>{now_rfc}</lastBuildDate>\n\
         <generator>Acrobat SOAP </generator>\n\
         <m:reviewInfo xmlns:m=\"{REVIEW_NS}\">\
         <m:initiator>{init_esc}</m:initiator>\n\
         <m:reviewID>{rid_esc}</m:reviewID>\n\
         <m:reviewer><m:corporation>{corp_esc}</m:corporation>\n\
         <m:displayName>{author_esc}</m:displayName>\n\
         <m:email>{email_esc}</m:email>\n\
         <m:isAdmin>false</m:isAdmin>\n\
         <m:title>{title_esc}</m:title>\n\
         </m:reviewer>\n\
         <m:versionInfo>{ver_esc}</m:versionInfo>\n\
         </m:reviewInfo>\n\
         </channel>\n\
         </rss>\n"
    )
}

/// Plan a safe Read-Modify-Write update to the current reviewer's XML file.
pub fn plan_publish_xml(doc: &Document, req: &PublishRequest<'_>) -> Result<PublishPlan, DataError> {
    let target_filename = req.identity.xml_filename()?;
    let base_xml = match req.existing_my_xml {
        Some(existing) if !existing.trim().is_empty() => existing.to_owned(),
        _ => build_channel_skeleton(req.review, req.pdf_name, req.identity, req.now),
    };
    let (mut header, existing_raw_items, footer) = split_xml_header_and_items(&base_xml)?;

    // Parse existing items in my XML while keeping their verbatim XML snippets.
    let mut existing_items: Vec<(String, Option<ReviewCommentItem>)> = Vec::with_capacity(existing_raw_items.len());
    let mut existing_by_uuid: HashMap<String, (usize, ReviewCommentItem)> = HashMap::new();
    let mut existing_mine_ids: HashSet<String> = HashSet::new();
    for raw in existing_raw_items {
        let parsed = parse_single_item_snippet(&raw, &target_filename);
        let idx = existing_items.len();
        if let Some(p) = &parsed
            && !p.uuid.is_empty()
        {
            existing_mine_ids.insert(p.uuid.clone());
            existing_by_uuid.insert(p.uuid.clone(), (idx, p.clone()));
        }
        existing_items.push((raw, parsed));
    }

    let owned = collect_owned_annotations(doc, req.identity, req.tracker, Some(&existing_mine_ids));
    let owned_ids: HashSet<&str> = owned.iter().map(|a| a.uuid.as_str()).collect();

    // Candidate deletions: items that were in `tracker.remote_mine` (and still exist in my server
    // XML) that have been deleted from `doc`.
    let candidate_deletes: HashSet<String> = req
        .tracker
        .remote_mine
        .iter()
        .filter(|id| existing_mine_ids.contains(*id) && !owned_ids.contains(id.as_str()))
        .cloned()
        .collect();

    // Cross-user reply guard: inspect other reviewers' XML files for replies targeting candidate deletes.
    let mut blocked_ids: HashSet<String> = HashSet::new();
    let mut blocked_deletes: Vec<OtherReplyWarning> = Vec::new();
    if !candidate_deletes.is_empty() {
        for (other_name, other_xml) in req.other_xmls {
            if other_name.eq_ignore_ascii_case(&target_filename) {
                continue;
            }
            let Ok(parsed) = parse_review_xml(other_xml, other_name, false) else { continue };
            for item in parsed.items {
                if candidate_deletes.contains(&item.in_reply_to) {
                    if !req.force_delete {
                        blocked_ids.insert(item.in_reply_to.clone());
                    }
                    blocked_deletes.push(OtherReplyWarning {
                        target_uuid: item.in_reply_to,
                        reply_uuid: item.uuid,
                        reply_author: item.author,
                        reply_content: item.contents.chars().take(80).collect(),
                    });
                }
            }
        }
    }

    let mut to_delete: HashSet<String> = candidate_deletes.difference(&blocked_ids).cloned().collect();
    // Cascade-delete my own group subordinates / own replies whose parent is being deleted.
    loop {
        let before = to_delete.len();
        for (_, parsed) in &existing_items {
            if let Some(p) = parsed
                && !p.uuid.is_empty()
                && to_delete.contains(&p.in_reply_to)
                && !owned_ids.contains(p.uuid.as_str())
            {
                to_delete.insert(p.uuid.clone());
            }
        }
        if to_delete.len() == before {
            break;
        }
    }

    let (bumped_header, mut effective_ts) = bump_last_build_date(&header, req.now);
    header = bumped_header;

    let mut added = Vec::new();
    let mut updated = Vec::new();
    let mut deleted = Vec::new();
    let mut unchanged = 0usize;
    let mut synced_mine = HashSet::new();
    let mut mine_fingerprints = HashMap::new();

    // Track updated replacements by index into `existing_items`.
    let mut replacements: HashMap<usize, String> = HashMap::new();
    let mut new_items: Vec<String> = Vec::new();

    for annot in &owned {
        synced_mine.insert(annot.uuid.clone());
        mine_fingerprints.insert(annot.uuid.clone(), annot.fingerprint.clone());
        if let Some((idx, prev)) = existing_by_uuid.get(&annot.uuid) {
            let prev_fp = annot_fingerprint_from_item(prev);
            if prev_fp == annot.fingerprint {
                unchanged += 1;
            } else {
                // Ensure modified timestamp strictly increases past previous modified date.
                if let Some(prev_mod) = parse_pdf_date_review(&prev.modified)
                    && effective_ts <= prev_mod
                {
                    effective_ts = prev_mod + Duration::seconds(2);
                    let (h, ts) = bump_last_build_date(&header, effective_ts);
                    header = h;
                    effective_ts = ts;
                }
                let creation = (!prev.created.is_empty()).then_some(prev.created.as_str());
                let xml = serialize_annot_item(doc, annot, req.identity, effective_ts, creation);
                replacements.insert(*idx, xml);
                updated.push(annot.uuid.clone());
            }
        } else {
            let xml = serialize_annot_item(doc, annot, req.identity, effective_ts, None);
            new_items.push(xml);
            added.push(annot.uuid.clone());
        }
    }

    let mut final_items: Vec<String> = Vec::with_capacity(existing_items.len() + new_items.len());
    for (idx, (raw, parsed)) in existing_items.into_iter().enumerate() {
        if let Some(p) = &parsed
            && to_delete.contains(&p.uuid)
        {
            deleted.push(p.uuid.clone());
            continue;
        }
        if let Some(replaced) = replacements.remove(&idx) {
            final_items.push(replaced);
        } else {
            // Keep untouched or externally-added server items in our XML.
            if let Some(p) = &parsed
                && !p.uuid.is_empty()
                && !synced_mine.contains(&p.uuid)
            {
                synced_mine.insert(p.uuid.clone());
                mine_fingerprints.insert(p.uuid.clone(), annot_fingerprint_from_item(p));
            }
            final_items.push(raw);
        }
    }
    final_items.extend(new_items);

    let has_changes = !added.is_empty() || !updated.is_empty() || !deleted.is_empty() || req.existing_my_xml.is_none();
    let xml = if has_changes && (!added.is_empty() || !updated.is_empty() || !deleted.is_empty()) {
        if !deleted.is_empty() {
            let del_set: HashSet<String> = deleted.iter().cloned().collect();
            header = prune_readcomments(&header, &del_set);
        }
        let body = if final_items.is_empty() { String::new() } else { format!("{}\n", final_items.join("\n")) };
        let final_xml = format!("{}\n{}{}", header.trim_end_matches('\n'), body, footer.trim_start_matches('\n'));
        // Hard safety gate: verify generated XML is well-formed before returning it to write.
        check_form_xml_depth(&final_xml)?;
        parse_form_xml(&final_xml).map_err(|e| DataError::Malformed(format!("generated shared-review XML failed validation: {e}")))?;
        Some(final_xml)
    } else {
        None
    };

    Ok(PublishPlan { target_filename, xml, added, updated, deleted, unchanged, blocked_deletes, synced_mine, mine_fingerprints })
}

fn parse_single_item_snippet(item_xml: &str, source_file: &str) -> Option<ReviewCommentItem> {
    let wrapped = format!("<rss><channel>{item_xml}</channel></rss>");
    let root = parse_form_xml(&wrapped).ok()?;
    let item_el = root.child(craft_xml::Local("channel"))?.child(craft_xml::Local("item"))?;
    parse_item_element(item_el, source_file, true)
}

fn split_xml_header_and_items(xml_text: &str) -> Result<(String, Vec<String>, String), DataError> {
    let close_pos = find_channel_rss_close(xml_text)
        .ok_or_else(|| DataError::Malformed("invalid shared-review XML: missing </channel></rss> closing tags".into()))?;

    let mut items = Vec::new();
    let mut first_item_start: Option<usize> = None;
    let mut cursor = 0usize;
    while cursor < close_pos {
        let Some(rel_start) = xml_text[cursor..close_pos].find("<item>") else { break };
        let start = cursor + rel_start;
        let Some(rel_end) = xml_text[start..close_pos].find("</item>") else {
            return Err(DataError::Malformed("invalid shared-review XML: unclosed <item> tag".into()));
        };
        let end = start + rel_end + "</item>".len();
        if first_item_start.is_none() {
            first_item_start = Some(start);
        }
        items.push(xml_text[start..end].to_owned());
        cursor = end;
    }

    let header_end = first_item_start.unwrap_or(close_pos);
    Ok((xml_text[..header_end].to_owned(), items, xml_text[close_pos..].to_owned()))
}

fn find_channel_rss_close(xml: &str) -> Option<usize> {
    let ch_pos = xml.rfind("</channel>")?;
    let after = xml[ch_pos + "</channel>".len()..].trim();
    after.starts_with("</rss>").then_some(ch_pos)
}

fn bump_last_build_date(header: &str, when: DateTime<FixedOffset>) -> (String, DateTime<FixedOffset>) {
    let open_tag = "<lastBuildDate>";
    let close_tag = "</lastBuildDate>";
    let mut effective = when;
    if let Some(start) = header.find(open_tag) {
        let val_start = start + open_tag.len();
        if let Some(rel_end) = header[val_start..].find(close_tag) {
            let val_end = val_start + rel_end;
            let prev_str = &header[val_start..val_end];
            if let Some(prev) = parse_rfc2822_review(prev_str)
                && effective <= prev
            {
                effective = prev + Duration::seconds(2);
            }
            let new_str = format_rfc2822_review(effective);
            let mut out = String::with_capacity(header.len() + 16);
            out.push_str(&header[..val_start]);
            out.push_str(&new_str);
            out.push_str(&header[val_end..]);
            return (out, effective);
        }
    }
    let new_str = format_rfc2822_review(effective);
    (format!("{}\n<lastBuildDate>{new_str}</lastBuildDate>\n", header.trim_end()), effective)
}

fn comment_snippet_matches_uuid(snippet: &str, uid: &str) -> bool {
    if snippet.contains(&format!(">{uid}<")) || snippet.contains(&format!("-{uid}<")) {
        return true;
    }
    snippet.contains(&format!("\"{uid}\"")) || snippet.contains(&format!("-{uid}\""))
}

fn prune_tag_matching(out: &mut String, open_tag: &str, close_tag: &str, removed_uuids: &HashSet<String>) {
    let mut scan = 0usize;
    while let Some(rel) = out[scan..].find(open_tag) {
        let open = scan + rel;
        let next_byte = out.as_bytes().get(open + open_tag.len()).copied();
        if !matches!(next_byte, Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n')) {
            scan = open + open_tag.len();
            continue;
        }
        let Some(gt_rel) = out[open..].find('>') else { break };
        let gt_pos = open + gt_rel;
        let self_closing = out.as_bytes().get(gt_pos.saturating_sub(1)) == Some(&b'/');
        let mut end = if self_closing {
            gt_pos + 1
        } else if let Some(close_rel) = out[gt_pos + 1..].find(close_tag) {
            gt_pos + 1 + close_rel + close_tag.len()
        } else {
            break;
        };
        let matched = removed_uuids.iter().any(|uid| comment_snippet_matches_uuid(&out[open..end], uid));
        if matched {
            while out.as_bytes().get(end).is_some_and(u8::is_ascii_whitespace) {
                end += 1;
            }
            out.replace_range(open..end, "");
        } else {
            scan = end;
        }
    }
}

fn prune_readcomments(header: &str, removed_uuids: &HashSet<String>) -> String {
    if removed_uuids.is_empty() || !header.contains("<readcomments>") {
        return header.to_owned();
    }
    let mut out = header.to_owned();
    prune_tag_matching(&mut out, "<Comment", "</Comment>", removed_uuids);
    prune_tag_matching(&mut out, "<readcomment", "</readcomment>", removed_uuids);
    // Remove now-empty <readcommentsOnPage ...></readcommentsOnPage> blocks.
    let mut scan = 0usize;
    while let Some(rel_pos) = out[scan..].find("<readcommentsOnPage") {
        let pos = scan + rel_pos;
        let Some(gt_rel) = out[pos..].find('>') else { break };
        let inner_start = pos + gt_rel + 1;
        let close_tag = "</readcommentsOnPage>";
        let Some(close_rel) = out[inner_start..].find(close_tag) else { break };
        let mut end = inner_start + close_rel + close_tag.len();
        if out[inner_start..inner_start + close_rel].trim().is_empty() {
            while out.as_bytes().get(end).is_some_and(u8::is_ascii_whitespace) {
                end += 1;
            }
            out.replace_range(pos..end, "");
        } else {
            scan = end;
        }
    }
    // Remove now-empty <readcomments></readcomments>.
    if let Some(pos) = out.find("<readcomments>") {
        let inner_start = pos + "<readcomments>".len();
        let close_tag = "</readcomments>";
        if let Some(close_rel) = out[inner_start..].find(close_tag)
            && out[inner_start..inner_start + close_rel].trim().is_empty()
        {
            let mut end = inner_start + close_rel + close_tag.len();
            while out.as_bytes().get(end).is_some_and(u8::is_ascii_whitespace) {
                end += 1;
            }
            out.replace_range(pos..end, "");
        }
    }
    out
}

fn title_type_label(tag: &str) -> &str {
    match tag {
        "highlight" => "Highlight",
        "underline" => "Underline",
        "strikeout" => "StrikeOut",
        "squiggly" => "Squiggly",
        "text" => "Text",
        "caret" => "Caret",
        "square" => "Square",
        "circle" => "Circle",
        "freetext" => "FreeText",
        "line" => "Line",
        "ink" => "Ink",
        "polygon" => "Polygon",
        "polyline" => "PolyLine",
        "stamp" => "Stamp",
        other => other,
    }
}

fn serialize_annot_item(
    doc: &Document,
    annot: &OwnedAnnot,
    identity: &ReviewerIdentity,
    when: DateTime<FixedOffset>,
    preserve_creation: Option<&str>,
) -> String {
    let d = &annot.dict;
    let review_author = identity.review_author();
    let guid = format!("{}-{}", annot.page, annot.uuid);
    let pub_date = format_rfc2822_review(when);
    let mod_pdf_date = format_pdf_date_review(when);
    let create_pdf_date = preserve_creation
        .map(str::to_owned)
        .or_else(|| text_of(doc, d, b"CreationDate").filter(|s| !s.is_empty()))
        .unwrap_or_else(|| mod_pdf_date.clone());

    let contents = text_of(doc, d, b"Contents").unwrap_or_default().replace("\r\n", "\n").replace('\r', "\n");
    let desc_xhtml = build_description_xhtml(&contents);
    let desc_escaped = esc(&desc_xhtml);

    let rss_title = xml_escape_ascii(&format!("{} Annotation by {review_author}", title_type_label(annot.tag)));
    let rss_author = xml_escape_ascii(&review_author);

    let mut attrs: BTreeMap<String, String> = BTreeMap::new();
    let rect = nums_of(doc, d.get(b"Rect"));
    let norm_rect = if rect.len() == 4 {
        [rect[0].min(rect[2]), rect[1].min(rect[3]), rect[0].max(rect[2]), rect[1].max(rect[3])]
    } else {
        [0.0, 0.0, 24.0, 24.0]
    };
    attrs.insert("rect".into(), format!("{:.6},{:.6},{:.6},{:.6}", norm_rect[0], norm_rect[1], norm_rect[2], norm_rect[3]));
    attrs.insert("page".into(), annot.page.to_string());
    attrs.insert("name".into(), annot.uuid.clone());
    attrs.insert("title".into(), review_author);
    attrs.insert("creationdate".into(), create_pdf_date);
    attrs.insert("date".into(), mod_pdf_date);

    let flags = d.get(b"F").and_then(|f| doc.resolve(f).as_int()).unwrap_or(4);
    attrs.insert("flags".into(), format_flags(flags));

    if let Some(color) = hex(&nums_of(doc, d.get(b"C"))) {
        attrs.insert("color".into(), color.to_ascii_lowercase());
    }
    if let Some(ic) = hex(&nums_of(doc, d.get(b"IC"))) {
        attrs.insert("interior-color".into(), ic.to_ascii_lowercase());
    }
    if let Some(ca) = d.get(b"CA").and_then(|o| doc.resolve(o).as_f64()).filter(|v| v.is_finite()) {
        attrs.insert("opacity".into(), format!("{ca:.6}"));
    }
    let subj = text_of(doc, d, b"Subj").unwrap_or_else(|| title_type_label(annot.tag).to_owned());
    attrs.insert("subject".into(), subj);

    if let Some(it) = d.get(b"IT").and_then(|o| doc.resolve(o).as_name().map(|b| String::from_utf8_lossy(b).into_owned())) {
        attrs.insert("intent".into(), it);
    }
    if let Some(icon) = text_of(doc, d, b"Name").filter(|s| !s.is_empty()) {
        attrs.insert("icon".into(), icon);
    }
    if let Some(irt) = &annot.in_reply_to {
        attrs.insert("inreplyto".into(), irt.clone());
    }
    let reftype = match d.name(b"RT") {
        Some(b"Group") => "Group",
        _ => "R",
    };
    attrs.insert("reftype".into(), reftype.into());
    if let Some(state) = text_of(doc, d, b"State").filter(|s| !s.is_empty()) {
        attrs.insert("state".into(), state);
    }
    if let Some(model) = text_of(doc, d, b"StateModel").filter(|s| !s.is_empty()) {
        attrs.insert("statemodel".into(), model);
    }
    let quads = nums_of(doc, d.get(b"QuadPoints"));
    if !quads.is_empty() {
        attrs.insert("coords".into(), quads.iter().map(|v| format!("{v:.6}")).collect::<Vec<_>>().join(","));
    }
    let line = nums_of(doc, d.get(b"L"));
    if line.len() == 4 {
        attrs.insert("start".into(), format!("{},{}", n(line[0]), n(line[1])));
        attrs.insert("end".into(), format!("{},{}", n(line[2]), n(line[3])));
    }
    if let Some(le) = d.get(b"LE").map(|o| doc.resolve(o)).and_then(|o| o.as_array().cloned())
        && le.len() == 2
    {
        let nm = |o: &Object| o.as_name().map(|x| String::from_utf8_lossy(x).into_owned()).unwrap_or_else(|| "None".into());
        attrs.insert("head".into(), nm(&le[0]));
        attrs.insert("tail".into(), nm(&le[1]));
    }
    let cl = nums_of(doc, d.get(b"CL"));
    if cl.len() == 4 || cl.len() == 6 {
        attrs.insert("callout".into(), cl.iter().map(|v| n(*v)).collect::<Vec<_>>().join(","));
        if let Some(le) = d.get(b"LE").and_then(|o| doc.resolve(o).as_name().map(|x| String::from_utf8_lossy(x).into_owned())) {
            attrs.insert("head".into(), le);
        }
    }

    // Collect additional XFDF formatting attributes (border width/style/dashes, symbol, fringe, etc.).
    let mut extra_fmt = String::new();
    format_attrs(doc, d, &annot.subtype, &mut extra_fmt);

    let mut attr_str = attrs.iter().map(|(k, v)| format!("{k}=\"{}\"", esc(v))).collect::<Vec<_>>().join(" ");
    if !extra_fmt.is_empty() {
        attr_str.push_str(&extra_fmt);
    }
    let _ = write!(attr_str, " xmlns:m=\"{XFDF_NS}\"");

    // Child elements inside `<m:{tag}>`.
    let mut children = String::new();
    if let Some(da) = text_of(doc, d, b"DA").filter(|s| !s.is_empty()) {
        let _ = write!(children, "<m:defaultappearance>{}</m:defaultappearance>", esc(&da));
    }
    if let Some(ds) = text_of(doc, d, b"DS").filter(|s| !s.is_empty()) {
        let _ = write!(children, "<m:defaultstyle>{}</m:defaultstyle>", esc(&ds));
    }
    let ink = d.get(b"InkList").map(|o| doc.resolve(o)).and_then(|o| o.as_array().cloned()).unwrap_or_default();
    if !ink.is_empty() {
        children.push_str("<m:inklist>");
        for g in ink {
            let v = nums_of(doc, Some(&g));
            let pts: Vec<[f64; 2]> = v.as_chunks::<2>().0.to_vec();
            let _ = write!(children, "<m:gesture>{}</m:gesture>", format_pairs(&pts));
        }
        children.push_str("</m:inklist>");
    }
    let vertices = nums_of(doc, d.get(b"Vertices"));
    let vpts: Vec<[f64; 2]> = vertices.as_chunks::<2>().0.to_vec();
    if !vpts.is_empty() {
        let _ = write!(children, "<m:vertices>{}</m:vertices>", format_pairs(&vpts));
    }

    let popup_rect = d
        .get(b"Popup")
        .map(|p| doc.resolve(p))
        .and_then(|p| p.as_dict().cloned())
        .map(|pd| nums_of(doc, pd.get(b"Rect")))
        .filter(|r| r.len() == 4)
        .map(|r| format!("{:.6},{:.6},{:.6},{:.6}", r[0], r[1], r[2], r[3]))
        .unwrap_or_else(|| format!("{:.6},{:.6},{:.6},{:.6}", annot.page_width, norm_rect[3] - 114.0, annot.page_width + 204.0, norm_rect[3]));
    let _ = writeln!(children, "<m:popup rect=\"{popup_rect}\"/>");

    format!(
        "<item><title>{rss_title}</title>\n\
         <link></link>\n\
         <guid>{guid}</guid>\n\
         <author>{rss_author}</author>\n\
         <description>{desc_escaped}</description>\n\
         <pubDate>{pub_date}</pubDate>\n\
         <m:{tag} {attr_str}>{children}</m:{tag}>\n\
         </item>",
        tag = annot.tag,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pdfcraft_annot::{
        Markup, Meta, NewAnnotation, NoteIcon, ReviewState, Shape, Style, TextReplacement, add_annotation, add_reply, add_text_replacement,
        delete_annotation, set_contents, set_review_state, summaries,
    };
    use pdfcraft_cos::{SaveOptions, write_full};

    use super::*;

    fn blank_pdf_with_review(js: Option<&str>) -> Document {
        let mut doc = Document::new_empty();
        let root = doc.root().unwrap();
        let pages = doc.get(root).as_dict().unwrap().reference(b"Pages").unwrap();
        let mut kids = Vec::new();
        for _ in 0..2 {
            let mut p = Dict::new();
            p.set(b"Type".to_vec(), Object::name("Page"));
            p.set(b"Parent".to_vec(), Object::Ref(pages));
            p.set(b"MediaBox".to_vec(), Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]));
            kids.push(Object::Ref(doc.add(p)));
        }
        doc.update_dict(pages, |d| {
            d.set(b"Count".to_vec(), Object::Int(kids.len() as i64));
            d.set(b"Kids".to_vec(), Object::Array(kids));
        })
        .unwrap();
        if let Some(script) = js {
            let mut action = Dict::new();
            action.set(b"S".to_vec(), Object::name("JavaScript"));
            action.set(b"JS".to_vec(), PdfString::text(script));
            let action_ref = doc.add(action);

            let mut js_tree = Dict::new();
            js_tree.set(b"Names".to_vec(), Object::Array(vec![Object::String(PdfString::text("CollabReview")), Object::Ref(action_ref)]));
            let js_tree_ref = doc.add(js_tree);

            let mut names = Dict::new();
            names.set(b"JavaScript".to_vec(), Object::Ref(js_tree_ref));
            let names_ref = doc.add(names);

            doc.update_dict(root, |d| d.set(b"Names".to_vec(), Object::Ref(names_ref))).unwrap();
        }
        Document::open(Arc::new(write_full(&doc, &SaveOptions::default()).unwrap())).unwrap()
    }

    fn fixed_time(sec: u32) -> DateTime<FixedOffset> {
        FixedOffset::east_opt(8 * 3600).unwrap().with_ymd_and_hms(2026, 12, 18, 10, 30, sec).unwrap()
    }

    #[test]
    fn discovers_smb_review_and_decodes_unc_path() {
        let js = r#"Collab.registerReview({
            id: (new String("a1b2c3d4")),
            initiator: (new String("lead@example.com")),
            source: (new String("smb://fileserver.local/reviews/.adobe/spec%20v1__a1b2c3d4/")),
            driver: (new String("urn://ns.adobe.com/Collaboration/SharedReview/SMB")),
            versionInfo: (new Number(26))
        });"#;
        let doc = blank_pdf_with_review(Some(js));
        let meta = discover_review(&doc).expect("should discover shared review");
        assert_eq!(meta.mode, ReviewMode::SharedSmb);
        assert_eq!(meta.review_id, "a1b2c3d4");
        assert_eq!(meta.initiator, "lead@example.com");
        assert_eq!(meta.version_info, "26");
        assert_eq!(meta.server_dir, r"\\fileserver.local\reviews\.adobe\spec v1__a1b2c3d4");
    }

    #[test]
    fn discovers_review_in_nested_kids_name_tree() {
        let mut doc = blank_pdf_with_review(None);
        let root = doc.root().unwrap();
        let mut action = Dict::new();
        action.set(b"S".to_vec(), Object::name("JavaScript"));
        action.set(b"JS".to_vec(), PdfString::text(r#"Collab.registerReview({id:"rid1",source:"file:///tmp/rev",initiator:"a@b.com"});"#));
        let action_ref = doc.add(action);

        let mut leaf = Dict::new();
        leaf.set(b"Names".to_vec(), Object::Array(vec![Object::String(PdfString::text("r")), Object::Ref(action_ref)]));
        let leaf_ref = doc.add(leaf);

        let mut tree = Dict::new();
        tree.set(b"Kids".to_vec(), Object::Array(vec![Object::Ref(leaf_ref)]));
        let tree_ref = doc.add(tree);

        let mut names = Dict::new();
        names.set(b"JavaScript".to_vec(), Object::Ref(tree_ref));
        let names_ref = doc.add(names);
        doc.update_dict(root, |d| d.set(b"Names".to_vec(), Object::Ref(names_ref))).unwrap();

        let meta = discover_review(&doc).expect("should walk /Kids");
        assert_eq!(meta.mode, ReviewMode::SharedFolder);
        assert_eq!(meta.review_id, "rid1");
    }

    #[test]
    fn cjk_description_xhtml_round_trips_with_decimal_entities() {
        let text = "第一行：检查时钟 100 MHz < 120 MHz & \"说明\"\n第二行：确认寄存器";
        let xhtml = build_description_xhtml(text);
        assert!(xhtml.contains("&#13;"), "newlines must use &#13;");
        assert!(xhtml.contains("&#31532;"), "CJK chars must be decimal numeric entities");
        assert!(xhtml.is_ascii(), "XHTML payload must remain pure ASCII");
        let back = parse_description_xhtml(&xhtml);
        assert_eq!(back, text);
    }

    #[test]
    fn rfc2822_and_pdf_dates_round_trip() {
        let dt = fixed_time(14);
        let rfc = format_rfc2822_review(dt);
        assert_eq!(rfc, "Fri, 18 Dec 2026 10:30:14 +08:00");
        assert_eq!(parse_rfc2822_review(&rfc), Some(dt));

        let pdf = format_pdf_date_review(dt);
        assert_eq!(pdf, "D:20261218103014+08'00'");
        assert_eq!(parse_pdf_date_review(&pdf), Some(dt));
    }

    #[test]
    fn pull_sync_links_cross_reviewer_replies_and_states_and_reflects_deletions() {
        let mut doc = blank_pdf_with_review(None);
        let alice_xml = r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments by alice@example.com</title>
<lastBuildDate>Fri, 18 Dec 2026 10:00:00 +08:00</lastBuildDate>
<m:reviewInfo xmlns:m="http://ns.adobe.com/Acrobat/RSS/Reviews/"><m:reviewID>r1</m:reviewID></m:reviewInfo>
<item><title>Highlight Annotation by Alice (alice@example.com)</title>
<guid>0-uuid-alice-1</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;&#27979;&#35797;&#25209;&#27880;&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:00:00 +08:00</pubDate>
<m:highlight color="#ffd100" coords="10,110,90,110,10,100,90,100" creationdate="D:20261218100000+08'00'" date="D:20261218100000+08'00'" flags="print" intent="Highlight" name="uuid-alice-1" opacity="0.4" page="0" rect="10,100,90,110" reftype="R" subject="Highlight" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"><m:popup rect="612,0,816,110"/></m:highlight>
</item>
</channel></rss>"##;

        let bob_xml = r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments by bob@example.com</title>
<lastBuildDate>Fri, 18 Dec 2026 10:05:00 +08:00</lastBuildDate>
<item><title>Text Annotation by Bob (bob@example.com)</title>
<guid>0-uuid-bob-reply</guid><author>Bob (bob@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Confirmed!&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:05:00 +08:00</pubDate>
<m:text color="#ffd100" creationdate="D:20261218100500+08'00'" date="D:20261218100500+08'00'" flags="print" icon="Comment" inreplyto="uuid-alice-1" intent="Text" name="uuid-bob-reply" page="0" rect="10,100,34,124" reftype="R" subject="Sticky Note" title="Bob (bob@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"><m:popup rect="612,10,816,124"/></m:text>
</item>
<item><title>Text Annotation by Bob (bob@example.com)</title>
<guid>0-uuid-bob-state</guid><author>Bob (bob@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Set Completed&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:06:00 +08:00</pubDate>
<m:text color="#ffd100" creationdate="D:20261218100600+08'00'" date="D:20261218100600+08'00'" flags="hidden,print" icon="Comment" inreplyto="uuid-alice-1" intent="Text" name="uuid-bob-state" page="0" rect="10,100,34,124" reftype="R" state="Completed" statemodel="Review" subject="Sticky Note" title="Bob (bob@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"><m:popup rect="612,10,816,124"/></m:text>
</item>
</channel></rss>"##;

        let files = vec![
            ReviewFileInput { filename: "alice.at.example.com.xml".into(), xml: alice_xml.into(), is_mine: false },
            ReviewFileInput { filename: "bob.at.example.com.xml".into(), xml: bob_xml.into(), is_mine: true },
        ];
        let rep = sync_from_review_files(&mut doc, &files, &HashSet::new()).unwrap();
        assert_eq!(rep.reviewers, 2);
        assert_eq!(rep.added, 3);
        assert_eq!(rep.removed, 0);
        let list = summaries(&doc);
        assert_eq!(list.len(), 3);
        let hl = list.iter().find(|s| s.name.as_deref() == Some("uuid-alice-1")).unwrap();
        assert_eq!(hl.contents.as_deref(), Some("测试批注"));
        let reply = list.iter().find(|s| s.name.as_deref() == Some("uuid-bob-reply")).unwrap();
        assert_eq!(reply.in_reply_to.as_deref(), Some("uuid-alice-1"));
        assert_eq!(reply.parent, Some((hl.page, hl.index)));
        let st = list.iter().find(|s| s.name.as_deref() == Some("uuid-bob-state")).unwrap();
        assert_eq!(st.state.as_deref(), Some("Completed"));
        assert_eq!(st.parent, Some((hl.page, hl.index)));

        // Pulling again with no changes reports all 3 unchanged.
        let mut synced = rep.remote_others.clone();
        synced.extend(rep.remote_mine.clone());
        let rep2 = sync_from_review_files(&mut doc, &files, &synced).unwrap();
        assert_eq!(rep2.unchanged, 3);
        assert_eq!(rep2.added, 0);

        // Removing Bob's reply on the server removes it on the next pull.
        let files_removed = vec![ReviewFileInput { filename: "alice.at.example.com.xml".into(), xml: alice_xml.into(), is_mine: false }];
        let rep3 = sync_from_review_files(&mut doc, &files_removed, &synced).unwrap();
        assert_eq!(rep3.removed, 2);
        assert_eq!(summaries(&doc).len(), 1);
    }

    #[test]
    fn publish_round_trip_preserves_headers_and_guards_other_replies() {
        let meta_info = SharedReviewMetadata {
            mode: ReviewMode::SharedSmb,
            review_id: "rev-123".into(),
            initiator: "lead@example.com".into(),
            source_uri: "smb://srv/share/doc__rev-123/".into(),
            driver: "urn://ns.adobe.com/Collaboration/SharedReview/SMB".into(),
            version_info: "26".into(),
            server_dir: r"\\srv\share\doc__rev-123".into(),
        };
        let alice = ReviewerIdentity::new("Alice", "alice@example.com");
        let mut doc = blank_pdf_with_review(None);
        let mut tracker = SyncTracker::from_document(&doc);

        // Alice adds a Highlight, a Replace Text pair, and a Note.
        let hl = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![[10.0, 210.0, 90.0, 210.0, 10.0, 200.0, 90.0, 200.0]] };
        add_annotation(
            &mut doc,
            &NewAnnotation {
                page: 0,
                shape: hl,
                style: Style::default_for(&Shape::Note { at: [0.0, 0.0], icon: NoteIcon::Comment }),
                contents: "中文高亮意见".into(),
                author: alice.review_author(),
            },
            &Meta { date: Some("D:20261218103000+08'00'".into()), id: "u-hl".into() },
        )
        .unwrap();
        add_text_replacement(
            &mut doc,
            TextReplacement {
                page: 0,
                quads: &[[20.0, 310.0, 80.0, 310.0, 20.0, 300.0, 80.0, 300.0]],
                replacement: "64 KB",
                author: &alice.review_author(),
                strike: &Style::default_for(&Shape::TextMarkup { kind: Markup::StrikeOut, quads: vec![] }),
                caret: &Style::default_for(&Shape::Caret { rect: [0.0; 4] }),
                strike_meta: &Meta { date: Some("D:20261218103000+08'00'".into()), id: "u-strike".into() },
                caret_meta: &Meta { date: Some("D:20261218103000+08'00'".into()), id: "u-caret".into() },
            },
        )
        .unwrap();

        let pending = pending_changes(&doc, &alice, &tracker);
        assert_eq!(pending.added, 3);

        // Initial publish creates Alice's XML with m: namespaces, numeric entities, and reftype="Group".
        let plan1 = plan_publish_xml(
            &doc,
            &PublishRequest {
                review: &meta_info,
                pdf_name: "spec_review.pdf",
                identity: &alice,
                existing_my_xml: None,
                other_xmls: &[],
                tracker: &tracker,
                now: fixed_time(10),
                force_delete: false,
            },
        )
        .unwrap();
        assert_eq!(plan1.target_filename, "alice.at.example.com.xml");
        assert_eq!(plan1.added.len(), 3);
        let xml1 = plan1.xml.as_deref().expect("must emit XML");
        assert!(xml1.contains(r#"<m:reviewInfo xmlns:m="http://ns.adobe.com/Acrobat/RSS/Reviews/">"#));
        assert!(xml1.contains(r#"reftype="Group""#));
        assert!(xml1.contains(r#"inreplyto="u-caret""#));
        assert!(xml1.contains("&amp;#20013;&amp;#25991;"));
        let parsed1 = parse_review_xml(xml1, "alice.at.example.com.xml", true).unwrap();
        let hl_item = parsed1.items.iter().find(|i| i.uuid == "u-hl").unwrap();
        assert_eq!(hl_item.contents, "中文高亮意见");

        tracker.remote_mine = plan1.synced_mine.clone();
        tracker.mine_fingerprints = plan1.mine_fingerprints.clone();
        tracker.synced_once = true;
        assert!(pending_changes(&doc, &alice, &tracker).is_empty());

        // Inject `<readcomments>` and `<m:deadline>` into server XML as Acrobat does, then edit `u-hl`.
        let xml_with_read = xml1.replace(
            "</m:reviewInfo>",
            "<m:deadline>2026-12-31</m:deadline></m:reviewInfo>\n<readcomments><readcommentsOnPage pagenum=\"0\"><Comment>u-hl</Comment></readcommentsOnPage></readcomments>",
        );
        let hl_idx = summaries(&doc).iter().find(|s| s.name.as_deref() == Some("u-hl")).unwrap().index;
        set_contents(&mut doc, 0, hl_idx, "更新后的中文意见", &Meta { date: Some("D:20261218103010+08'00'".into()), id: "tmp".into() }).unwrap();

        let plan2 = plan_publish_xml(
            &doc,
            &PublishRequest {
                review: &meta_info,
                pdf_name: "spec_review.pdf",
                identity: &alice,
                existing_my_xml: Some(&xml_with_read),
                other_xmls: &[],
                tracker: &tracker,
                now: fixed_time(10), // same timestamp: must strictly bump!
                force_delete: false,
            },
        )
        .unwrap();
        assert_eq!(plan2.updated, vec!["u-hl".to_string()]);
        let xml2 = plan2.xml.as_deref().expect("must emit updated XML");
        assert!(xml2.contains("<m:deadline>2026-12-31</m:deadline>"));
        assert!(xml2.contains("<readcomments>"));
        assert!(xml2.contains("10:30:12 +08:00"), "lastBuildDate must bump strictly past 10:30:10");

        // Now Alice deletes `u-hl`, while Bob has replied to `u-hl` in bob.xml!
        tracker.remote_mine = plan2.synced_mine.clone();
        tracker.mine_fingerprints = plan2.mine_fingerprints.clone();
        delete_annotation(&mut doc, 0, hl_idx).unwrap();
        let bob_reply_xml = r#"<?xml version="1.0"?><rss version="2.0"><channel>
<item><guid>0-bob-r1</guid><author>Bob (bob@example.com)</author><description>I agree</description><pubDate>Fri, 18 Dec 2026 10:35:00 +08:00</pubDate>
<m:text inreplyto="u-hl" name="bob-r1" page="0" rect="10,10,34,34" reftype="R" title="Bob (bob@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"><m:popup rect="612,0,816,34"/></m:text></item>
</channel></rss>"#;

        let blocked = plan_publish_xml(
            &doc,
            &PublishRequest {
                review: &meta_info,
                pdf_name: "spec_review.pdf",
                identity: &alice,
                existing_my_xml: Some(xml2),
                other_xmls: &[("bob.at.example.com.xml".into(), bob_reply_xml.into())],
                tracker: &tracker,
                now: fixed_time(20),
                force_delete: false,
            },
        )
        .unwrap();
        assert_eq!(blocked.blocked_deletes.len(), 1);
        assert!(blocked.deleted.is_empty());
        assert!(blocked.xml.is_none());

        // With `force_delete: true`, `u-hl` is deleted AND pruned from `<readcomments>`.
        let forced = plan_publish_xml(
            &doc,
            &PublishRequest {
                review: &meta_info,
                pdf_name: "spec_review.pdf",
                identity: &alice,
                existing_my_xml: Some(xml2),
                other_xmls: &[("bob.at.example.com.xml".into(), bob_reply_xml.into())],
                tracker: &tracker,
                now: fixed_time(20),
                force_delete: true,
            },
        )
        .unwrap();
        assert_eq!(forced.deleted, vec!["u-hl".to_string()]);
        let xml3 = forced.xml.as_deref().expect("must emit xml after forced delete");
        assert!(!xml3.contains("u-hl"));
        assert!(!xml3.contains("<readcomments>"), "empty readcomments block must be pruned");

        // Verify a fresh document pulling `xml3` + Bob's file + Alice's reply/state round-trips cleanly.
        let mut peer_doc = blank_pdf_with_review(None);
        let peer_sync = sync_from_review_files(
            &mut peer_doc,
            &[ReviewFileInput { filename: "alice.at.example.com.xml".into(), xml: xml3.into(), is_mine: false }],
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(peer_sync.added, 2);
        let peer_list = summaries(&peer_doc);
        let caret = peer_list.iter().find(|s| s.name.as_deref() == Some("u-caret")).unwrap();
        let strike = peer_list.iter().find(|s| s.name.as_deref() == Some("u-strike")).unwrap();
        assert_eq!(caret.contents.as_deref(), Some("64 KB"));
        assert!(strike.grouped);
        assert_eq!(strike.parent, Some((caret.page, caret.index)));

        // Also test replying & setting review state on peer's comment and publishing as Bob.
        let bob = ReviewerIdentity::new("Bob", "bob@example.com");
        let mut bob_tracker = SyncTracker::from_document(&peer_doc);
        bob_tracker.remote_others = peer_sync.remote_others;
        add_reply(&mut peer_doc, caret.page, caret.index, "Looks good", &bob.review_author(), &Meta { date: None, id: "bob-r2".into() }).unwrap();
        set_review_state(
            &mut peer_doc,
            caret.page,
            caret.index,
            ReviewState::Accepted,
            &bob.review_author(),
            &Meta { date: None, id: "bob-st1".into() },
        )
        .unwrap();
        let bob_plan = plan_publish_xml(
            &peer_doc,
            &PublishRequest {
                review: &meta_info,
                pdf_name: "spec_review.pdf",
                identity: &bob,
                existing_my_xml: None,
                other_xmls: &[("alice.at.example.com.xml".into(), xml3.into())],
                tracker: &bob_tracker,
                now: fixed_time(30),
                force_delete: false,
            },
        )
        .unwrap();
        assert_eq!(bob_plan.target_filename, "bob.at.example.com.xml");
        assert_eq!(bob_plan.added.len(), 2, "must ONLY publish Bob's reply & status, never Alice's comments");
        let bob_out = bob_plan.xml.unwrap();
        assert!(bob_out.contains(r#"inreplyto="u-caret""#));
        assert!(bob_out.contains(r#"state="Accepted""#));
        assert!(bob_out.contains(r#"statemodel="Review""#));
    }
}
