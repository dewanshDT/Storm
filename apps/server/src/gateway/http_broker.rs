//! Decision 165-6: the pure half of the HTTP credential broker. What an
//! agent's request target may mean (never a way out of the credential's base
//! URL), how a `{{cred:NAME}}` placeholder is replaced, which values a
//! response must not repeat, and the limits. No I/O and no state but the
//! ledger; `ops::http_broker` does the rest.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use aho_corasick::{AhoCorasick, MatchKind};
use data_encoding::{BASE64, BASE64URL_NOPAD};

use super::credentials::{Rules, valid_name};

pub const MAX_REQUEST_BODY: u64 = 16 * 1024 * 1024;
pub const MAX_RESPONSE_BODY: u64 = 64 * 1024 * 1024;
pub const MAX_SUBSTITUTED_BODY: usize = 1024 * 1024;
pub const MAX_TARGET: usize = 8 * 1024;
pub const MAX_HEADERS: usize = 100;
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
pub const REQUESTS_PER_MINUTE: u32 = 600;
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(120);

/// A value shorter than this is not looked for in a response: it would
/// shred every response that happens to contain it.
const MIN_REDACTED: usize = 4;
const LEDGER_MAX: usize = 4096;
const EVERY: Duration = Duration::from_secs(60);
const METHODS: &[&str] = &["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

pub fn known_method(m: &str) -> bool {
    METHODS.contains(&m)
}

/// Headers that belong to one connection, never to the request.
pub fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// What an agent asked for, once it cannot mean anything but a path below
/// the base URL and a query.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub segments: Vec<String>,
    pub trailing_slash: bool,
    pub query: Option<String>,
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex(*bytes.get(i + 1)?)?;
            let lo = hex(*bytes.get(i + 2)?)?;
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn segment_ok(raw: &str) -> Option<String> {
    if raw.contains(['@', '\\']) {
        return None;
    }
    let decoded = decode(raw)?;
    let params_stripped = decoded.split(';').next().unwrap_or("");
    let bad = decoded
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\'))
        || matches!(decoded.as_str(), "." | "..")
        || matches!(params_stripped, "." | "..")
        || has_escape(&decoded);
    (!bad).then_some(decoded)
}

/// A `%` and two hex digits left after one decoding: a double encoding some
/// upstream decodes again.
fn has_escape(s: &str) -> bool {
    let b = s.as_bytes();
    b.windows(3)
        .any(|w| w[0] == b'%' && hex(w[1]).is_some() && hex(w[2]).is_some())
}

/// `raw` is the request target as the agent sent it: `/path?query`.
pub fn parse_target(raw: &str) -> Result<Target, &'static str> {
    if raw.len() > MAX_TARGET
        || !raw.starts_with('/')
        || raw.starts_with("//")
        || !raw.bytes().all(|b| (0x21..=0x7e).contains(&b))
        || raw.contains('#')
    {
        return Err("bad_path");
    }
    let (path, query) = match raw.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (raw, None),
    };
    let mut segments = Vec::new();
    for raw in path.split('/').filter(|s| !s.is_empty()) {
        segments.push(segment_ok(raw).ok_or("bad_path")?);
    }
    let trailing_slash = path.ends_with('/') && !segments.is_empty();
    Ok(Target {
        segments,
        trailing_slash,
        query: query.filter(|q| !q.is_empty()),
    })
}

/// Methods and path prefixes the credential's rules allow. A prefix matches
/// whole segments.
pub fn rules_allow(rules: Option<&Rules>, method: &str, segments: &[String]) -> bool {
    let Some(rules) = rules else {
        return true;
    };
    if let Some(methods) = &rules.methods
        && !methods.iter().any(|m| m == method)
    {
        return false;
    }
    if let Some(prefixes) = &rules.path_prefixes {
        return prefixes.iter().any(|p| {
            let wanted: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
            segments.len() >= wanted.len()
                && wanted.iter().zip(segments).all(|(w, s)| *w == s.as_str())
        });
    }
    true
}

/// The upstream URL: the base URL's path, then the agent's segments, each
/// encoded as one segment. Never a different scheme, host or port, and never
/// above the base path.
pub fn upstream_url(
    base: &str,
    target: &Target,
    query: Option<&str>,
) -> Result<url::Url, &'static str> {
    let bad = "bad_url";
    let mut url = url::Url::parse(base).map_err(|_| bad)?;
    {
        let mut path = url.path_segments_mut().map_err(|_| bad)?;
        path.pop_if_empty().extend(&target.segments);
        if target.trailing_slash || target.segments.is_empty() {
            path.push("");
        }
    }
    url.set_query(query);
    let origin_kept = url::Url::parse(base).is_ok_and(|b| {
        b.scheme() == url.scheme()
            && b.host_str() == url.host_str()
            && b.port_or_known_default() == url.port_or_known_default()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path().starts_with(b.path().trim_end_matches('/'))
    });
    origin_kept.then_some(url).ok_or(bad)
}

/// `scheme://host:port` of a base URL, the destination a credential may be
/// substituted into.
pub fn origin(base: &str) -> Option<String> {
    let url = url::Url::parse(base).ok()?;
    Some(format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str()?.to_ascii_lowercase(),
        url.port_or_known_default()?
    ))
}

/// The query with every `name` parameter the agent sent dropped (whatever
/// its case, and whether `&` or `;` separates it) and the credential's own
/// appended.
pub fn query_with(query: Option<&str>, name: &str, value: &str) -> String {
    let mut out: Vec<String> = query
        .unwrap_or("")
        .split(['&', ';'])
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or("");
            !decode(&key.replace('+', " ")).is_some_and(|k| k.eq_ignore_ascii_case(name))
        })
        .map(str::to_string)
        .collect();
    let encoded: String = url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
    out.push(format!("{name}={encoded}"));
    out.join("&")
}

/// The segments of `url` below `base`, as a rule sees them: `None` unless
/// `url` is `base` or below it, by origin and by whole path segments.
pub fn relative_segments(base: &str, url: &url::Url) -> Option<Vec<String>> {
    let base = url::Url::parse(base).ok()?;
    if base.scheme() != url.scheme()
        || base.host_str() != url.host_str()
        || base.port_or_known_default() != url.port_or_known_default()
    {
        return None;
    }
    let below: Vec<&str> = base.path().split('/').filter(|s| !s.is_empty()).collect();
    let all: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if all.len() < below.len() || all.iter().zip(&below).any(|(a, b)| a != b) {
        return None;
    }
    all[below.len()..].iter().map(|s| decode(s)).collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Escape {
    Plain,
    Json,
    Form,
}

/// Bodies a placeholder is replaced in, and a response is redacted in:
/// JSON, form posts and text. A body without a content type is text.
pub fn is_text(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else {
        return true;
    };
    let ct = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    ct.starts_with("text/")
        || ct.ends_with("+json")
        || ct.ends_with("+xml")
        || matches!(
            ct.as_str(),
            "application/json"
                | "application/x-www-form-urlencoded"
                | "application/xml"
                | "application/javascript"
                | "application/x-ndjson"
                | "application/graphql"
                | "application/yaml"
                | ""
        )
}

pub fn escape_for(content_type: Option<&str>) -> Escape {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if ct.contains("json") {
        Escape::Json
    } else if ct.contains("x-www-form-urlencoded") {
        Escape::Form
    } else {
        Escape::Plain
    }
}

fn escaped(value: &str, how: Escape) -> String {
    match how {
        Escape::Plain => value.to_string(),
        Escape::Json => {
            let quoted = serde_json::to_string(value).unwrap_or_default();
            quoted
                .strip_prefix('"')
                .and_then(|q| q.strip_suffix('"'))
                .unwrap_or("")
                .to_string()
        }
        Escape::Form => url::form_urlencoded::byte_serialize(value.as_bytes()).collect(),
    }
}

/// Replaces every `{{cred:NAME}}` for which `resolve` answers; the first
/// refusal refuses the whole text. `None` when there is no placeholder. A
/// `{{cred:` that is not followed by a valid name and `}}` stays as written.
pub fn substitute<E>(
    input: &str,
    how: Escape,
    mut resolve: impl FnMut(&str) -> Result<String, E>,
) -> Result<Option<String>, E> {
    const OPEN: &str = "{{cred:";
    if !input.contains(OPEN) {
        return Ok(None);
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut any = false;
    while let Some(at) = rest.find(OPEN) {
        out.push_str(&rest[..at]);
        let after = &rest[at + OPEN.len()..];
        let named = after
            .find("}}")
            .filter(|end| valid_name(&after[..*end]))
            .map(|end| &after[..end]);
        match named {
            Some(name) => {
                out.push_str(&escaped(&resolve(name)?, how));
                rest = &after[name.len() + 2..];
                any = true;
            }
            None => {
                out.push_str(OPEN);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Ok(any.then_some(out))
}

// ---- redaction -----------------------------------------------------------------

fn pct(value: &[u8], upper: bool, plus: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() * 3);
    for &b in value {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b),
            b' ' if plus => out.push(b'+'),
            _ => {
                let digits: &[u8; 16] = if upper {
                    b"0123456789ABCDEF"
                } else {
                    b"0123456789abcdef"
                };
                out.extend([b'%', digits[(b >> 4) as usize], digits[(b & 15) as usize]]);
            }
        }
    }
    out
}

/// The characters of `value`'s base64 that do not depend on its neighbours,
/// for each of the three byte alignments it can have inside a longer text.
fn base64_middles(value: &[u8], url_safe: bool) -> Vec<Vec<u8>> {
    (0..3usize)
        .filter_map(|shift| {
            let mut padded = vec![0u8; shift];
            padded.extend_from_slice(value);
            let encoded = if url_safe {
                BASE64URL_NOPAD.encode(&padded)
            } else {
                BASE64.encode(&padded)
            };
            let from = (shift * 8).div_ceil(6);
            let to = padded.len() * 8 / 6;
            (to > from + 5).then(|| encoded.as_bytes()[from..to].to_vec())
        })
        .collect()
}

/// The value as it is written inside a JSON string: `\/`, `\"` and `\\`
/// only, or every character that is not a letter or digit as `\uXXXX` in
/// either case of hex.
fn json_variants(value: &[u8]) -> Vec<Vec<u8>> {
    let Ok(text) = std::str::from_utf8(value) else {
        return Vec::new();
    };
    let mut short = String::new();
    let (mut lower, mut upper) = (String::new(), String::new());
    for c in text.chars() {
        match c {
            '/' => short.push_str("\\/"),
            '"' => short.push_str("\\\""),
            '\\' => short.push_str("\\\\"),
            c => short.push(c),
        }
        if c.is_ascii_alphanumeric() {
            lower.push(c);
            upper.push(c);
        } else {
            let mut units = [0u16; 2];
            for u in c.encode_utf16(&mut units) {
                lower.push_str(&format!("\\u{u:04x}"));
                upper.push_str(&format!("\\u{u:04X}"));
            }
        }
    }
    vec![short.into_bytes(), lower.into_bytes(), upper.into_bytes()]
}

/// Every way a value reaches a response: as it is, percent-encoded in either
/// case, form-encoded, or base64 (both alphabets) inside anything.
pub fn variants(value: &[u8]) -> Vec<Vec<u8>> {
    let mut all = vec![value.to_vec()];
    all.push(pct(value, true, false));
    all.push(pct(value, false, false));
    all.push(pct(value, true, true));
    all.push(pct(value, false, true));
    all.extend(base64_middles(value, false));
    all.extend(base64_middles(value, true));
    all.extend(json_variants(value));
    let mut seen = HashSet::new();
    all.retain(|v| seen.insert(v.clone()));
    all
}

/// The values one request used, to be taken out of what the upstream sends
/// back.
pub struct Redactor {
    automaton: Option<AhoCorasick>,
    needles: Vec<Vec<u8>>,
    replacements: Vec<Vec<u8>>,
}

impl Redactor {
    pub fn new(values: &[(&str, &[u8])]) -> Self {
        let mut needles = Vec::new();
        let mut replacements = Vec::new();
        for (name, value) in values {
            if value.len() < MIN_REDACTED {
                continue;
            }
            for v in variants(value) {
                needles.push(v);
                replacements.push(format!("\u{2039}redacted:{name}\u{203a}").into_bytes());
            }
        }
        let automaton = (!needles.is_empty())
            .then(|| {
                AhoCorasick::builder()
                    .match_kind(MatchKind::LeftmostLongest)
                    .build(&needles)
                    .ok()
            })
            .flatten();
        Self {
            automaton,
            needles,
            replacements,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.automaton.is_none()
    }

    pub fn redact(&self, input: &[u8]) -> Vec<u8> {
        let Some(ac) = &self.automaton else {
            return input.to_vec();
        };
        let mut out = Vec::with_capacity(input.len());
        let mut at = 0;
        for m in ac.find_iter(input) {
            out.extend_from_slice(&input[at..m.start()]);
            out.extend_from_slice(&self.replacements[m.pattern().as_usize()]);
            at = m.end();
        }
        out.extend_from_slice(&input[at..]);
        out
    }

    /// The longest tail of `buf` that begins a needle without completing it.
    fn held(&self, buf: &[u8]) -> usize {
        let mut best = 0;
        for needle in &self.needles {
            let top = needle.len().saturating_sub(1).min(buf.len());
            for k in ((best + 1)..=top).rev() {
                if buf[buf.len() - k] == needle[0] && buf.ends_with(&needle[..k]) {
                    best = k;
                    break;
                }
            }
        }
        best
    }

    /// One chunk of a stream: what is safe to send, with the tail that
    /// could be the start of a value left in `carry` for the next.
    pub fn push_chunk(&self, carry: &mut Vec<u8>, chunk: &[u8]) -> Vec<u8> {
        if self.is_empty() {
            return chunk.to_vec();
        }
        let mut buf = std::mem::take(carry);
        buf.extend_from_slice(chunk);
        let mut cut = buf.len() - self.held(&buf);
        if let Some(ac) = &self.automaton {
            for m in ac.find_iter(&buf) {
                if m.start() < cut && m.end() > cut {
                    cut = m.end();
                }
            }
        }
        let out = self.redact(&buf[..cut]);
        *carry = buf[cut..].to_vec();
        out
    }

    pub fn finish_chunk(&self, carry: &mut Vec<u8>) -> Vec<u8> {
        let tail = std::mem::take(carry);
        self.redact(&tail)
    }
}

// ---- ledger -------------------------------------------------------------------

/// What the broker has already audited, and each credential's request rate:
/// in memory, bounded.
#[derive(Default)]
pub struct Ledger {
    refused: HashMap<(String, String, &'static str), Instant>,
    used: HashSet<(String, String, String)>,
    rate: HashMap<(String, String), (Instant, u32)>,
}

impl Ledger {
    pub fn refusal_is_new(
        &mut self,
        session: &str,
        credential: &str,
        reason: &'static str,
    ) -> bool {
        let now = Instant::now();
        if self.refused.len() >= LEDGER_MAX {
            self.refused.retain(|_, at| now.duration_since(*at) < EVERY);
        }
        if self.refused.len() >= LEDGER_MAX {
            return false;
        }
        let key = (session.to_string(), credential.to_string(), reason);
        match self.refused.get(&key) {
            Some(at) if now.duration_since(*at) < EVERY => false,
            _ => {
                self.refused.insert(key, now);
                true
            }
        }
    }

    /// Counts one request; `false` once the minute's allowance is spent.
    pub fn request_allowed(&mut self, session: &str, credential: &str, limit: u32) -> bool {
        let now = Instant::now();
        if self.rate.len() >= LEDGER_MAX {
            self.rate
                .retain(|_, (from, _)| now.duration_since(*from) < EVERY);
        }
        if self.rate.len() >= LEDGER_MAX {
            return false;
        }
        let entry = self
            .rate
            .entry((session.to_string(), credential.to_string()))
            .or_insert((now, 0));
        if now.duration_since(entry.0) >= EVERY {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= limit
    }

    pub fn use_is_new(&mut self, session: &str, credential: &str, destination: &str) -> bool {
        if self.used.len() >= LEDGER_MAX {
            self.used.clear();
        }
        self.used.insert((
            session.to_string(),
            credential.to_string(),
            destination.to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(raw: &str) -> Result<Target, &'static str> {
        parse_target(raw)
    }

    fn url(base: &str, raw: &str) -> String {
        let target = parse_target(raw).unwrap();
        upstream_url(base, &target, target.query.as_deref())
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_target_cannot_climb_out_of_the_base_path() {
        for raw in [
            "/../x",
            "/a/../../x",
            "/%2e%2e/x",
            "/%2E%2e/x",
            "/a/%2e%2E/x",
            "/..;/x",
            "/.;x/y",
            "/a%2fb",
            "/a%2Fb",
            "/a%5cb",
            "/a\\b",
            "/%252e%252e/x",
            "/%2e",
            "//evil.example/x",
            "/u@evil.example/x",
            "/a%00b",
            "/a%0ab",
            "/a b",
            "/a#b",
            "x",
            "http://evil.example/x",
            "/%zz",
            "/%e9",
        ] {
            assert_eq!(t(raw), Err("bad_path"), "{raw}");
        }
        assert_eq!(
            url("https://api.example.com/v3/", "/repos/x"),
            "https://api.example.com/v3/repos/x"
        );
    }

    #[test]
    fn the_target_is_appended_to_the_base_and_keeps_its_origin() {
        assert_eq!(
            url("https://api.example.com/v3", "/repos/a%20b/c?x=1&y=%2f"),
            "https://api.example.com/v3/repos/a%20b/c?x=1&y=%2f"
        );
        assert_eq!(
            url("https://api.example.com", "/"),
            "https://api.example.com/"
        );
        assert_eq!(
            url("https://api.example.com/v3/", "/"),
            "https://api.example.com/v3/"
        );
        assert_eq!(
            url("https://api.example.com/v3", "/a//b/"),
            "https://api.example.com/v3/a/b/"
        );
        assert_eq!(
            url("http://10.0.0.5:8080/api", "/%41/x"),
            "http://10.0.0.5:8080/api/A/x"
        );
        assert_eq!(
            url("https://api.example.com/v3", "/a%25b"),
            "https://api.example.com/v3/a%25b"
        );
        let target = t("/x").unwrap();
        assert_eq!(upstream_url("not a url", &target, None), Err("bad_url"));
    }

    #[test]
    fn rules_match_whole_segments() {
        let rules = Rules {
            methods: Some(vec!["GET".into()]),
            path_prefixes: Some(vec!["/v1/repos".into(), "/health/".into()]),
        };
        let seg = |s: &str| t(s).unwrap().segments;
        assert!(rules_allow(Some(&rules), "GET", &seg("/v1/repos")));
        assert!(rules_allow(Some(&rules), "GET", &seg("/v1/repos/x/y")));
        assert!(rules_allow(Some(&rules), "GET", &seg("/health")));
        assert!(!rules_allow(Some(&rules), "GET", &seg("/v1/reposx")));
        assert!(!rules_allow(Some(&rules), "GET", &seg("/v1")));
        assert!(!rules_allow(Some(&rules), "POST", &seg("/v1/repos")));
        assert!(!rules_allow(Some(&rules), "GET", &seg("/")));
        assert!(rules_allow(None, "DELETE", &seg("/anything")));
        let any_path = Rules {
            methods: None,
            path_prefixes: Some(vec!["/".into()]),
        };
        assert!(rules_allow(Some(&any_path), "PUT", &seg("/x")));
    }

    #[test]
    fn a_query_credential_replaces_the_agents_parameter() {
        assert_eq!(
            query_with(
                Some("a=1&key=evil&b=2&ke%79=evil2&KEY=e3;Key=e4"),
                "key",
                "s e&c"
            ),
            "a=1&b=2&key=s+e%26c"
        );
        assert_eq!(query_with(None, "key", "v"), "key=v");
    }

    #[test]
    fn json_writings_of_a_value_are_found() {
        let value = b"to/ken+with\"q-0123456789";
        let r = Redactor::new(&[("T", value.as_slice())]);
        let slash = r#"{"v":"to\/ken+with\"q-0123456789"}"#;
        assert!(
            String::from_utf8(r.redact(slash.as_bytes()))
                .unwrap()
                .contains("redacted:T")
        );
        for body in [
            r"to\u002fken\u002bwith\u0022q\u002d0123456789",
            r"to\u002Fken\u002Bwith\u0022q\u002D0123456789",
        ] {
            let s = format!(r#"{{"v":"{body}"}}"#);
            let out = String::from_utf8(r.redact(s.as_bytes())).unwrap();
            assert!(out.contains("redacted:T"), "{out}");
        }
    }

    #[test]
    fn a_url_is_below_a_base_only_by_origin_and_path_segment() {
        let u = |s: &str| url::Url::parse(s).unwrap();
        let rel = |b: &str, s: &str| relative_segments(b, &u(s));
        assert_eq!(
            rel("https://a.example/v1", "https://a.example/v1"),
            Some(vec![])
        );
        assert_eq!(
            rel("https://a.example/v1/", "https://a.example/v1/x/y%20z"),
            Some(vec!["x".to_string(), "y z".to_string()])
        );
        assert_eq!(
            rel("https://a.example", "https://a.example/any"),
            Some(vec!["any".to_string()])
        );
        assert_eq!(rel("https://a.example/v1", "https://a.example/v10/x"), None);
        assert_eq!(rel("https://a.example/v1", "https://a.example/"), None);
        assert_eq!(rel("https://a.example/v1", "https://b.example/v1/x"), None);
        assert_eq!(rel("https://a.example/v1", "http://a.example/v1/x"), None);
    }

    #[test]
    fn placeholders_are_replaced_only_when_asked_to() {
        let ok = |n: &str| -> Result<String, ()> { Ok(format!("<{n}>")) };
        assert_eq!(substitute("none", Escape::Plain, ok), Ok(None));
        assert_eq!(
            substitute("a {{cred:ONE}} b {{cred:TWO_2}}!", Escape::Plain, ok),
            Ok(Some("a <ONE> b <TWO_2>!".to_string()))
        );
        assert_eq!(
            substitute("{{cred:lower}} {{cred:X", Escape::Plain, ok),
            Ok(None)
        );
        assert_eq!(
            substitute("{{cred:ONE}}", Escape::Plain, |_| Err::<String, _>("no")),
            Err("no")
        );
        let quote = |_: &str| -> Result<String, ()> { Ok("a\"b\\c d&".into()) };
        assert_eq!(
            substitute("{{cred:X}}", Escape::Json, quote),
            Ok(Some("a\\\"b\\\\c d&".to_string()))
        );
        assert_eq!(
            substitute("t={{cred:X}}", Escape::Form, quote),
            Ok(Some("t=a%22b%5Cc+d%26".to_string()))
        );
    }

    fn b64_in(prefix: &[u8], value: &[u8], suffix: &[u8], url_safe: bool) -> String {
        let all = [prefix, value, suffix].concat();
        if url_safe {
            BASE64URL_NOPAD.encode(&all)
        } else {
            BASE64.encode(&all)
        }
    }

    #[test]
    fn a_value_is_found_however_it_is_written() {
        let value = b"s3cr3t-T0ken+/value";
        let r = Redactor::new(&[("TOK", value.as_slice())]);
        let mark = "\u{2039}redacted:TOK\u{203a}";
        let one = |input: &[u8]| String::from_utf8(r.redact(input)).unwrap();
        assert_eq!(one(b"a s3cr3t-T0ken+/value b"), format!("a {mark} b"));
        assert_eq!(one(b"s3cr3t-T0ken%2B%2Fvalue"), mark);
        assert_eq!(one(b"s3cr3t-T0ken%2b%2fvalue"), mark);
        for (pre, post) in [("", ""), ("x", "y"), ("xy", "z"), ("xyz", "")] {
            for url_safe in [false, true] {
                let encoded = b64_in(pre.as_bytes(), value, post.as_bytes(), url_safe);
                let out = one(encoded.as_bytes());
                assert!(
                    out.contains("redacted:TOK"),
                    "{pre:?} {post:?} {url_safe}: {encoded} -> {out}"
                );
            }
        }
        assert_eq!(one(b"nothing here"), "nothing here");
    }

    #[test]
    fn a_basic_login_is_found_in_its_header_form() {
        let combined = b"alice:hunter2-password";
        let r = Redactor::new(&[("B", combined.as_slice())]);
        let header = format!("Basic {}", BASE64.encode(combined));
        let out = String::from_utf8(r.redact(header.as_bytes())).unwrap();
        assert!(out.contains("redacted:B"), "{out}");
        assert!(!out.contains(&BASE64.encode(combined)), "{out}");
    }

    #[test]
    fn a_value_split_across_chunks_is_still_found() {
        let value = b"abcdefghij-secret";
        let r = Redactor::new(&[("T", value.as_slice())]);
        let text = [
            b"before ".as_slice(),
            value,
            b" after, and again ",
            value,
            b".",
        ]
        .concat();
        let whole = r.redact(&text);
        for size in [1usize, 2, 3, 5, 7, 11, 64] {
            let mut carry = Vec::new();
            let mut out = Vec::new();
            for chunk in text.chunks(size) {
                out.extend(r.push_chunk(&mut carry, chunk));
            }
            out.extend(r.finish_chunk(&mut carry));
            assert_eq!(out, whole, "chunks of {size}");
        }
        assert!(!String::from_utf8(whole).unwrap().contains("secret"));
    }

    #[test]
    fn a_stream_does_not_hold_what_cannot_be_a_value() {
        let r = Redactor::new(&[("T", b"abcdefghij-secret".as_slice())]);
        let mut carry = Vec::new();
        assert_eq!(r.push_chunk(&mut carry, b"hello world"), b"hello world");
        assert_eq!(r.push_chunk(&mut carry, b"xx abc"), b"xx ");
        assert_eq!(r.finish_chunk(&mut carry), b"abc");
    }

    #[test]
    fn tiny_values_are_left_alone_and_no_values_is_a_pass_through() {
        let r = Redactor::new(&[("T", b"ab".as_slice())]);
        assert!(r.is_empty());
        assert_eq!(r.redact(b"abab"), b"abab");
        let mut carry = Vec::new();
        assert_eq!(r.push_chunk(&mut carry, b"abab"), b"abab");
    }

    #[test]
    fn text_is_json_forms_and_text() {
        for ct in [
            None,
            Some("application/json"),
            Some("Application/JSON; charset=utf-8"),
            Some("application/vnd.api+json"),
            Some("application/x-www-form-urlencoded"),
            Some("text/plain"),
            Some("text/event-stream"),
        ] {
            assert!(is_text(ct), "{ct:?}");
        }
        for ct in [
            "application/octet-stream",
            "image/png",
            "application/zip",
            "application/pdf",
        ] {
            assert!(!is_text(Some(ct)), "{ct}");
        }
    }

    #[test]
    fn the_ledger_limits_and_remembers() {
        let mut l = Ledger::default();
        for _ in 0..3 {
            assert!(l.request_allowed("s", "c", 3));
        }
        assert!(!l.request_allowed("s", "c", 3));
        assert!(l.request_allowed("s", "d", 3));
        assert!(l.refusal_is_new("s", "c", "rule_denied"));
        assert!(!l.refusal_is_new("s", "c", "rule_denied"));
        assert!(l.refusal_is_new("s", "c", "other"));
        assert!(l.use_is_new("s", "c", "https://a:443"));
        assert!(!l.use_is_new("s", "c", "https://a:443"));
        assert!(l.use_is_new("s", "c", "https://b:443"));
    }

    #[test]
    fn origins_compare_by_scheme_host_and_port() {
        assert_eq!(
            origin("https://API.example.com/v1"),
            Some("https://api.example.com:443".into())
        );
        assert_eq!(
            origin("http://10.0.0.5:8080/x"),
            Some("http://10.0.0.5:8080".into())
        );
        assert_ne!(
            origin("https://a.example.com"),
            origin("https://a.example.com:8443")
        );
    }
}
