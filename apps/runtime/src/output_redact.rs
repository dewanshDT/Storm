//! Decision 165-4: values the host delivered to a session as secrets are
//! cut out of that session's terminal output before anything sees it (the
//! ring, the server's cache, clients, `read_output`).
//!
//! Each value is matched raw, with CRLF line ends when it has newlines, as
//! base64 (standard and URL-safe alphabets, at each of the three byte
//! alignments, so a value inside a longer base64 string is found by its
//! stable middle) and URL-encoded (upper and lower case hex, `+` for space,
//! `encodeURI` style), and replaced by `‹redacted:NAME›`. Not covered:
//! MIME-wrapped base64, values interleaved with other output or with
//! cursor movement by a full-screen program, and any other transformation
//! (hashes, `user:value` pairs). A value cut by a read boundary is held
//! back only while the output ends in a proper prefix of some pattern, and
//! flushed once the stream has been idle for [`IDLE_FLUSH`].

use std::time::{Duration, Instant};

use aho_corasick::{AhoCorasick, MatchKind};
use data_encoding::BASE64;

/// Shorter values are never redacted: they would match ordinary text.
pub const MIN_LEN: usize = 8;
/// Encoded forms are matched from this length, so a short stable middle
/// cannot match ordinary text.
const DERIVED_MIN: usize = 10;
/// How long a held-back tail waits for more output before it is released.
pub const IDLE_FLUSH: Duration = Duration::from_millis(40);

struct Pattern {
    name: String,
    bytes: Vec<u8>,
    /// KMP failure function.
    fail: Vec<usize>,
}

#[derive(Default)]
pub struct Redactor {
    patterns: Vec<Pattern>,
    matcher: Option<AhoCorasick>,
    tail: Vec<u8>,
    last_feed: Option<Instant>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Redactor({} patterns)", self.patterns.len())
    }
}

fn url_encode(value: &[u8], lower: bool, plus: bool, keep: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() * 3);
    for &b in value {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || keep.contains(&b)
        {
            out.push(b);
        } else if b == b' ' && plus {
            out.push(b'+');
        } else if lower {
            out.extend_from_slice(format!("%{b:02x}").as_bytes());
        } else {
            out.extend_from_slice(format!("%{b:02X}").as_bytes());
        }
    }
    out
}

/// What `encodeURI` leaves raw besides the unreserved set.
const URI_KEEP: &[u8] = b";,/?:@&=+$#!*'()";

/// The part of `value`'s base64 that does not depend on the bytes around it,
/// for each alignment the value may have inside a longer encoded string.
fn base64_middles(value: &[u8], url_safe: bool) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for shift in 0..3usize {
        let mut padded = vec![0u8; shift];
        padded.extend_from_slice(value);
        let encoded = if url_safe {
            data_encoding::BASE64URL_NOPAD.encode(&padded)
        } else {
            BASE64.encode(&padded).trim_end_matches('=').to_string()
        };
        let skip = [0, 2, 3][shift];
        let stable = (padded.len() / 3) * 4 + padded.len() % 3;
        if stable > skip {
            out.push(encoded.as_bytes()[skip..stable].to_vec());
        }
    }
    out
}

fn failure(p: &[u8]) -> Vec<usize> {
    let mut fail = vec![0; p.len()];
    let mut k = 0;
    for i in 1..p.len() {
        while k > 0 && p[i] != p[k] {
            k = fail[k - 1];
        }
        if p[i] == p[k] {
            k += 1;
        }
        fail[i] = k;
    }
    fail
}

fn marker(name: &str) -> Vec<u8> {
    format!("\u{2039}redacted:{name}\u{203a}").into_bytes()
}

impl Redactor {
    pub fn is_active(&self) -> bool {
        !self.patterns.is_empty()
    }

    pub fn has_tail(&self) -> bool {
        !self.tail.is_empty()
    }

    /// Starts redacting `value` (and its encoded forms) as `name`. False
    /// when it is too short to be redacted.
    pub fn add(&mut self, name: &str, value: &[u8]) -> bool {
        if value.len() < MIN_LEN {
            return false;
        }
        let mut forms: Vec<Vec<u8>> = vec![value.to_vec()];
        if value.contains(&b'\n') {
            let mut crlf = Vec::with_capacity(value.len() * 2);
            for &b in value {
                if b == b'\n' && crlf.last() != Some(&b'\r') {
                    crlf.push(b'\r');
                }
                crlf.push(b);
            }
            forms.push(crlf);
        }
        let padded = BASE64.encode(value).into_bytes();
        forms.push(padded);
        forms.extend(base64_middles(value, false));
        forms.extend(base64_middles(value, true));
        forms.push(url_encode(value, false, false, &[]));
        forms.push(url_encode(value, true, false, &[]));
        forms.push(url_encode(value, false, true, &[]));
        forms.push(url_encode(value, true, true, &[]));
        forms.push(url_encode(value, false, false, URI_KEEP));
        forms.push(url_encode(value, true, false, URI_KEEP));
        let mut changed = false;
        for (i, bytes) in forms.into_iter().enumerate() {
            let floor = if i == 0 { MIN_LEN } else { DERIVED_MIN };
            if bytes.len() < floor || self.patterns.iter().any(|p| p.bytes == bytes) {
                continue;
            }
            let fail = failure(&bytes);
            self.patterns.push(Pattern {
                name: name.to_string(),
                bytes,
                fail,
            });
            changed = true;
        }
        if changed {
            self.matcher = AhoCorasick::builder()
                .match_kind(MatchKind::Standard)
                .build(self.patterns.iter().map(|p| &p.bytes))
                .ok();
        }
        true
    }

    /// The longest suffix of `window` that is a proper prefix of a pattern.
    fn partial(&self, window: &[u8]) -> usize {
        let mut best = 0;
        for p in &self.patterns {
            let n = p.bytes.len() - 1;
            let w = &window[window.len().saturating_sub(n)..];
            let mut k = 0;
            for &b in w {
                while k > 0 && (k == p.bytes.len() || p.bytes[k] != b) {
                    k = p.fail[k - 1];
                }
                if p.bytes[k] == b {
                    k += 1;
                }
            }
            best = best.max(k.min(n));
        }
        best
    }

    /// Writes `buf` to `out` with every match replaced, and returns where
    /// the last one ended. Matches that overlap or abut one run (a longer
    /// value over a shorter) become one marker, so none of the longer one
    /// is left behind.
    fn replace(&self, buf: &[u8], out: &mut Vec<u8>) -> usize {
        let Some(matcher) = &self.matcher else {
            return 0;
        };
        let mut found: Vec<(usize, usize, usize)> = matcher
            .find_overlapping_iter(buf)
            .map(|m| (m.start(), m.end(), m.pattern().as_usize()))
            .collect();
        found.sort_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
        let mut runs: Vec<(usize, usize, usize)> = Vec::new();
        for (start, end, pattern) in found {
            match runs.last_mut() {
                Some(run) if start < run.1 => {
                    if self.patterns[pattern].bytes.len() > self.patterns[run.2].bytes.len() {
                        run.2 = pattern;
                    }
                    run.1 = run.1.max(end);
                }
                _ => runs.push((start, end, pattern)),
            }
        }
        let mut pos = 0;
        for (start, end, pattern) in runs {
            out.extend_from_slice(&buf[pos..start]);
            out.extend_from_slice(&marker(&self.patterns[pattern].name));
            pos = end;
        }
        pos
    }

    /// Text that is not a stream (a result, a transcript line): every match
    /// replaced, nothing held back.
    pub fn scrub(&self, text: &str) -> String {
        if !self.is_active() {
            return text.to_string();
        }
        let mut out = Vec::with_capacity(text.len());
        let pos = self.replace(text.as_bytes(), &mut out);
        out.extend_from_slice(&text.as_bytes()[pos..]);
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Takes output; returns what is safe to pass on now.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        if !self.is_active() {
            let mut out = std::mem::take(&mut self.tail);
            out.extend_from_slice(bytes);
            return out;
        }
        let mut buf = std::mem::take(&mut self.tail);
        buf.extend_from_slice(bytes);
        let mut out = Vec::with_capacity(buf.len());
        let pos = self.replace(&buf, &mut out);
        let hold = self.partial(&buf[pos..]);
        let split = buf.len() - hold;
        out.extend_from_slice(&buf[pos..split]);
        self.tail = buf[split..].to_vec();
        self.last_feed = Some(Instant::now());
        out
    }

    /// Releases whatever is held back.
    pub fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tail)
    }

    /// [`flush`](Self::flush), but only once the stream has been idle.
    pub fn flush_if_idle(&mut self, now: Instant) -> Vec<u8> {
        match self.last_feed {
            Some(at) if now.duration_since(at) >= IDLE_FLUSH => self.flush(),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: &[u8] = b"s3cr3t-Value/with+chars=1";

    fn redactor() -> Redactor {
        let mut r = Redactor::default();
        assert!(r.add("TOKEN", V));
        r
    }

    fn all(r: &mut Redactor, chunks: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for c in chunks {
            out.extend(r.feed(c));
        }
        out.extend(r.flush());
        out
    }

    #[test]
    fn a_value_in_one_chunk_is_replaced() {
        let mut r = redactor();
        let out = all(&mut r, &[b"key=s3cr3t-Value/with+chars=1 done"]);
        assert_eq!(out, "key=\u{2039}redacted:TOKEN\u{203a} done".as_bytes());
    }

    #[test]
    fn a_value_split_at_every_boundary_is_replaced() {
        for cut in 1..V.len() {
            let mut r = redactor();
            let (a, b) = V.split_at(cut);
            let out = all(&mut r, &[b"x ", a, b, b" y"]);
            assert_eq!(
                out,
                "x \u{2039}redacted:TOKEN\u{203a} y".as_bytes(),
                "cut {cut}"
            );
        }
    }

    #[test]
    fn a_value_split_across_many_one_byte_reads() {
        let mut r = redactor();
        let chunks: Vec<&[u8]> = V.chunks(1).collect();
        let out = all(&mut r, &chunks);
        assert_eq!(out, "\u{2039}redacted:TOKEN\u{203a}".as_bytes());
    }

    #[test]
    fn base64_and_url_forms_are_replaced() {
        let mut r = redactor();
        let b64 = BASE64.encode(V);
        let url = String::from_utf8(url_encode(V, false, false, &[])).unwrap();
        let line = format!("a {b64} b {url} c");
        let out = String::from_utf8(all(&mut r, &[line.as_bytes()])).unwrap();
        assert_eq!(
            out,
            "a \u{2039}redacted:TOKEN\u{203a} b \u{2039}redacted:TOKEN\u{203a} c"
        );
    }

    #[test]
    fn short_values_are_ignored() {
        let mut r = Redactor::default();
        assert!(!r.add("PIN", b"1234567"));
        assert!(!r.is_active());
        assert_eq!(r.feed(b"1234567"), b"1234567");
    }

    #[test]
    fn output_that_is_not_a_prefix_is_not_delayed() {
        let mut r = redactor();
        assert_eq!(r.feed(b"hello world\r\n"), b"hello world\r\n");
        assert!(!r.has_tail());
    }

    #[test]
    fn a_held_prefix_is_flushed_after_the_idle_window() {
        let mut r = redactor();
        assert_eq!(r.feed(b"ok s3cr3t"), b"ok ");
        assert!(r.has_tail());
        let now = Instant::now();
        assert!(r.flush_if_idle(now).is_empty());
        assert_eq!(r.flush_if_idle(now + IDLE_FLUSH * 2), b"s3cr3t");
        assert!(!r.has_tail());
    }

    #[test]
    fn a_false_start_is_released_with_the_next_bytes() {
        let mut r = redactor();
        assert_eq!(r.feed(b"s3cr"), b"");
        assert_eq!(r.feed(b"XYZ"), b"s3crXYZ");
    }

    #[test]
    fn two_values_keep_their_own_names() {
        let mut r = redactor();
        r.add("OTHER", b"another-secret-1");
        let out = all(&mut r, &[b"a another-secret-1 b s3cr3t-Value/with+chars=1"]);
        assert_eq!(
            out,
            "a \u{2039}redacted:OTHER\u{203a} b \u{2039}redacted:TOKEN\u{203a}".as_bytes()
        );
    }

    #[test]
    fn a_repeated_prefix_does_not_hide_the_value() {
        let mut r = redactor();
        let out = all(&mut r, &[b"s3cr3s3cr3t-Value/with+chars=1"]);
        assert_eq!(out, "s3cr3\u{2039}redacted:TOKEN\u{203a}".as_bytes());
    }

    #[test]
    fn a_value_with_newlines_is_found_with_crlf_line_ends() {
        let mut r = Redactor::default();
        r.add("KEY", b"-----BEGIN-----\nabc\ndef\n-----END-----");
        let out = all(
            &mut r,
            &[b"x -----BEGIN-----\r\nabc\r\ndef\r\n-----END----- y"],
        );
        assert_eq!(out, "x \u{2039}redacted:KEY\u{203a} y".as_bytes());
    }

    #[test]
    fn url_forms_cover_lowercase_plus_and_encode_uri() {
        let value = b"a b/c:d?e&f=g+h";
        let mut r = Redactor::default();
        r.add("U", value);
        for form in [
            url_encode(value, true, false, &[]),
            url_encode(value, false, true, &[]),
            url_encode(value, false, false, URI_KEEP),
        ] {
            let out = all(&mut r, &[&form]);
            assert_eq!(out, "\u{2039}redacted:U\u{203a}".as_bytes(), "{form:?}");
        }
    }

    #[test]
    fn a_value_inside_a_longer_base64_string_is_found_at_every_alignment() {
        let value = b"s3cr3t-Value/with+chars=1";
        for url_safe in [false, true] {
            for lead in 0..3 {
                let mut r = Redactor::default();
                r.add("B", value);
                let mut data = b"ABCDEF"[..3 + lead].to_vec();
                data.extend_from_slice(value);
                data.extend_from_slice(b"tail-bytes");
                let text = if url_safe {
                    data_encoding::BASE64URL_NOPAD.encode(&data)
                } else {
                    BASE64.encode(&data)
                };
                let out = String::from_utf8(all(&mut r, &[text.as_bytes()])).unwrap();
                assert!(out.contains("redacted:B"), "{url_safe} {lead} {out}");
            }
        }
    }

    #[test]
    fn overlapping_values_leave_nothing_of_the_longer_one() {
        let mut r = Redactor::default();
        r.add("SHORT", b"abcdefgh");
        r.add("LONG", b"abcdefghijklmnop");
        let out = all(&mut r, &[b"<abcdefghijklmnop>"]);
        assert_eq!(out, "<\u{2039}redacted:LONG\u{203a}>".as_bytes());
        let mut r = Redactor::default();
        r.add("A", b"abcdefgh12345");
        r.add("B", b"fgh12345wxyz9");
        let out = all(&mut r, &[b"<abcdefgh12345wxyz9>"]);
        assert!(!String::from_utf8(out).unwrap().contains("wxyz"));
    }

    #[test]
    fn scrub_cleans_a_whole_text() {
        let r = redactor();
        assert_eq!(
            r.scrub("said s3cr3t-Value/with+chars=1 twice"),
            "said \u{2039}redacted:TOKEN\u{203a} twice"
        );
        assert_eq!(Redactor::default().scrub("plain"), "plain");
    }
}
