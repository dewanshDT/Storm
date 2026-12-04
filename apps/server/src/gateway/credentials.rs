//! Decision 165, slice 165-1: the credential manager's store. The single
//! user's own secrets, ssh keys and http tokens, sealed in `gateway.db`;
//! agents *use* them and never receive a value. Only a `secret` ever reaches
//! a host (later slices), and no `get_secret` exists anywhere.
//!
//! Model, parsers, validation, sealing helpers and store methods live here;
//! who may do what is `ops/credentials.rs`'s.
//!
//! **A value never leaves this module except as a [`Secret`]**: no view,
//! error or audit detail has a field that could hold one, and every body is
//! parsed by hand so no error quotes its input.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use axum::http::StatusCode;
use rand::Rng;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::crypto::{Keyring, Sealed};
use super::provider::{Code, Secret};
use super::store::GatewayDb;

/// The AAD's second half is `user_credential:<kind>`, so a ciphertext moved
/// to a row of another kind does not open either.
pub fn seal_kind(kind: &str) -> String {
    format!("user_credential:{kind}")
}
pub const MAX_BODY_BYTES: usize = 64 * 1024;
pub const MAX_SECRET_BYTES: usize = 32 * 1024;
pub const MAX_DESCRIPTION_CHARS: usize = 500;
const MAX_KEY_BYTES: usize = 16 * 1024;
const MAX_LIST: usize = 64;
const MAX_BASE_URLS: usize = 16;
const MAX_PATH_BYTES: usize = 4096;
const GENERATE_MIN: usize = 16;
const GENERATE_MAX: usize = 128;
const METHODS: &[&str] = &["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

pub mod status {
    pub const ACTIVE: &str = "active";
    /// Its key is gone or it no longer opens: never used until it has a value again.
    pub const NEEDS_VALUE: &str = "needs_value";
}

/// `USED`, `PLACED` and `REFUSED` are the host slices' (165-3 onward).
#[allow(dead_code)]
pub mod event {
    pub const SET: &str = "credential_set";
    pub const REPLACED: &str = "credential_replaced";
    pub const REMOVED: &str = "credential_removed";
    pub const CHANGED: &str = "credential_changed";
    pub const SET_CHANGED: &str = "credential_set_changed";
    pub const USED: &str = "credential_used";
    pub const PLACED: &str = "credential_placed";
    pub const GENERATED: &str = "credential_generated";
    pub const REFUSED: &str = "credential_refused";
    pub const UNREADABLE: &str = "credential_unreadable";
}

fn bad(code: &'static str) -> Code {
    Code::bad_request(code)
}

fn body_error() -> Code {
    bad("bad_request_body")
}

pub fn unprocessable(code: &'static str) -> Code {
    Code::new(StatusCode::UNPROCESSABLE_ENTITY, code)
}

pub fn not_found() -> Code {
    Code::new(StatusCode::NOT_FOUND, "not_found")
}

pub fn name_taken() -> Code {
    Code::new(StatusCode::CONFLICT, "name_taken")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Secret,
    Ssh,
    Http,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Ssh => "ssh",
            Self::Http => "http",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "secret" => Some(Self::Secret),
            "ssh" => Some(Self::Ssh),
            "http" => Some(Self::Http),
            _ => None,
        }
    }
}

pub fn valid_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_uppercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

pub fn valid_set_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// `dev` or `staging`, or none. `prod` is refused until a later slice.
fn parse_env(v: &Value) -> Result<Option<String>, Code> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if s == "dev" || s == "staging" => Ok(Some(s.clone())),
        Value::String(s) if s == "prod" => Err(unprocessable("prod_not_available")),
        _ => Err(bad("bad_env")),
    }
}

pub fn parse_description(v: &Value) -> Result<String, Code> {
    let s = v.as_str().ok_or_else(|| bad("bad_description"))?;
    if s.chars().count() > MAX_DESCRIPTION_CHARS || s.chars().any(|c| c.is_control() && c != '\n') {
        return Err(bad("bad_description"));
    }
    Ok(s.to_string())
}

// ---- scope ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Scope {
    Global,
    Hosts { hosts: Vec<String> },
    Workspaces { workspaces: Vec<String> },
}

impl Scope {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Hosts { .. } => "hosts",
            Self::Workspaces { .. } => "workspaces",
        }
    }

    pub fn entries(&self) -> &[String] {
        match self {
            Self::Global => &[],
            Self::Hosts { hosts } => hosts,
            Self::Workspaces { workspaces } => workspaces,
        }
    }

    fn from_parts(kind: &str, entries: Vec<String>) -> Self {
        match kind {
            "hosts" => Self::Hosts { hosts: entries },
            "workspaces" => Self::Workspaces {
                workspaces: entries,
            },
            _ => Self::Global,
        }
    }

    pub fn parse(v: &Value) -> Result<Self, Code> {
        let bad_scope = || bad("bad_scope");
        let map = v.as_object().ok_or_else(bad_scope)?;
        let list = |key: &str| -> Result<Vec<String>, Code> {
            if map.len() != 2 {
                return Err(bad_scope());
            }
            let items = map
                .get(key)
                .and_then(Value::as_array)
                .ok_or_else(bad_scope)?;
            if items.is_empty() || items.len() > MAX_LIST {
                return Err(bad_scope());
            }
            items
                .iter()
                .map(|i| i.as_str().map(str::to_string).ok_or_else(bad_scope))
                .collect()
        };
        match map.get("kind").and_then(Value::as_str) {
            Some("global") if map.len() == 1 => Ok(Self::Global),
            Some("hosts") => {
                let hosts = list("hosts")?;
                if hosts
                    .iter()
                    .any(|h| h.is_empty() || h.len() > 128 || h.chars().any(char::is_control))
                {
                    return Err(bad_scope());
                }
                Ok(Self::Hosts {
                    hosts: hosts
                        .into_iter()
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect(),
                })
            }
            Some("workspaces") => {
                let paths = list("workspaces")?
                    .iter()
                    .map(|p| normalise_abs(p).ok_or_else(bad_scope))
                    .collect::<Result<BTreeSet<_>, _>>()?;
                Ok(Self::Workspaces {
                    workspaces: paths.into_iter().collect(),
                })
            }
            _ => Err(bad_scope()),
        }
    }

    /// Whether a session on `host_id` is in scope. `cwds` are the session's
    /// own working directory and its root ancestor's: a workspace scope needs
    /// every one known and lexically inside one of its paths, so a child
    /// started in another workspace gains nothing its parent lacks.
    pub fn contains(&self, host_id: &str, cwds: &[Option<&str>]) -> bool {
        match self {
            Self::Global => true,
            Self::Hosts { hosts } => hosts.iter().any(|h| h == host_id),
            Self::Workspaces { workspaces } => {
                !cwds.is_empty()
                    && cwds.iter().all(|cwd| {
                        cwd.and_then(normalise_abs)
                            .is_some_and(|c| workspaces.iter().any(|w| within(&c, w)))
                    })
            }
        }
    }
}

/// An absolute path in one canonical spelling, or `None`. The server cannot
/// touch the host's filesystem, so this is lexical: `/` or `X:` plus
/// non-empty segments joined by `/`, with no `.` or `..` part, and at most
/// one trailing separator dropped. A root alone is refused (it is `global`).
pub fn normalise_abs(path: &str) -> Option<String> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.chars().any(char::is_control) {
        return None;
    }
    let b = path.as_bytes();
    let (prefix, rest, windows) = if b[0] == b'/' {
        ("", &path[1..], false)
    } else if b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'/' || b[2] == b'\\')
    {
        (&path[..2], &path[3..], true)
    } else {
        return None;
    };
    let sep: &[char] = if windows { &['/', '\\'] } else { &['/'] };
    let rest = rest.strip_suffix(sep).unwrap_or(rest);
    if rest.is_empty() {
        return None;
    }
    let mut out = prefix.to_ascii_uppercase();
    for part in rest.split(sep) {
        if matches!(part, "" | "." | "..") {
            return None;
        }
        out.push('/');
        out.push_str(part);
    }
    Some(out)
}

fn within(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

// ---- bindings ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshBinding {
    pub allowed_hosts: Vec<String>,
}

impl SshBinding {
    pub fn parse(v: &Value) -> Result<Self, Code> {
        let bad_binding = || bad("bad_binding");
        let map = v.as_object().ok_or_else(bad_binding)?;
        if map.len() != 1 {
            return Err(bad_binding());
        }
        let lines = map
            .get("allowed_hosts")
            .and_then(Value::as_array)
            .ok_or_else(bad_binding)?;
        if lines.is_empty() || lines.len() > MAX_LIST {
            return Err(bad_binding());
        }
        let mut out = BTreeSet::new();
        for l in lines {
            out.insert(known_hosts_line(l.as_str().ok_or_else(bad_binding)?)?);
        }
        Ok(Self {
            allowed_hosts: out.into_iter().collect(),
        })
    }
}

/// One `known_hosts` line, as `patterns keytype base64`: its comment is
/// dropped. The host key is the real binding, so patterns are labels:
/// markers (`@cert-authority`, `@revoked`), wildcards and negation are
/// refused. Hashed `|1|` entries are fine.
pub fn known_hosts_line(line: &str) -> Result<String, Code> {
    let bad_binding = || bad("bad_binding");
    let line = line.trim();
    if line.is_empty() || line.len() > 4096 || line.chars().any(char::is_control) {
        return Err(bad_binding());
    }
    let mut parts = line.split_whitespace();
    let (Some(patterns), Some(ktype), Some(b64)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(bad_binding());
    };
    let is_key_type =
        |t: &str| t.starts_with("ssh-") || t.starts_with("ecdsa-") || t.starts_with("sk-");
    if patterns.starts_with('@') || is_key_type(patterns) || ktype.contains("-cert-") {
        return Err(bad_binding());
    }
    for p in patterns.split(',') {
        if p.is_empty() || p.len() > 255 || p.contains(['*', '?', '!']) {
            return Err(bad_binding());
        }
    }
    ssh_key::PublicKey::from_openssh(&format!("{ktype} {b64}")).map_err(|_| bad_binding())?;
    Ok(format!("{patterns} {ktype} {b64}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachKind {
    Bearer,
    Basic,
    Header,
    Query,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attach {
    #[serde(rename = "type")]
    pub kind: AttachKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub methods: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefixes: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpBinding {
    pub base_urls: Vec<String>,
    pub attach: Attach,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Rules>,
    /// Whether `{{cred:NAME}}` in a request to another of the session's
    /// credentials' base URLs may be replaced with this value. Off unless
    /// the owner turns it on: whatever an agent writes where the value
    /// lands (an issue, a gist, a download client's settings) it can read
    /// back from there, so an opted-in credential is readable by the agent
    /// wherever the destination echoes what it was sent.
    #[serde(default)]
    pub substitution: bool,
}

impl HttpBinding {
    /// `allow_http`: the gateway's test-only switch, as for integrations.
    pub fn parse(v: &Value, allow_http: bool) -> Result<Self, Code> {
        let bad_binding = || bad("bad_binding");
        let map = v.as_object().ok_or_else(bad_binding)?;
        if map.keys().any(|k| {
            !matches!(
                k.as_str(),
                "base_urls" | "attach" | "rules" | "substitution"
            )
        }) {
            return Err(bad_binding());
        }
        let urls = map
            .get("base_urls")
            .and_then(Value::as_array)
            .ok_or_else(bad_binding)?;
        if urls.is_empty() || urls.len() > MAX_BASE_URLS {
            return Err(bad_binding());
        }
        let mut base_urls = BTreeSet::new();
        for u in urls {
            let u = u.as_str().ok_or_else(bad_binding)?;
            if super::connections::validate_url(u, allow_http).is_err() || u.contains('?') {
                return Err(bad("bad_url"));
            }
            base_urls.insert(u.to_string());
        }
        let attach = parse_attach(map.get("attach").ok_or_else(bad_binding)?)?;
        let rules = match map.get("rules") {
            None | Some(Value::Null) => None,
            Some(r) => parse_rules(r)?,
        };
        let substitution = match map.get("substitution") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(bad_binding()),
        };
        Ok(Self {
            base_urls: base_urls.into_iter().collect(),
            attach,
            rules,
            substitution,
        })
    }
}

fn parse_attach(v: &Value) -> Result<Attach, Code> {
    let bad_binding = || bad("bad_binding");
    let map = v.as_object().ok_or_else(bad_binding)?;
    if map.keys().any(|k| !matches!(k.as_str(), "type" | "name")) {
        return Err(bad_binding());
    }
    let kind = match map.get("type").and_then(Value::as_str) {
        Some("bearer") => AttachKind::Bearer,
        Some("basic") => AttachKind::Basic,
        Some("header") => AttachKind::Header,
        Some("query") => AttachKind::Query,
        _ => return Err(bad_binding()),
    };
    let name = match map.get("name") {
        None | Some(Value::Null) => None,
        Some(n) => Some(n.as_str().ok_or_else(bad_binding)?.to_string()),
    };
    match (kind, &name) {
        (AttachKind::Bearer | AttachKind::Basic, None) => {}
        (AttachKind::Header, Some(n)) => {
            let ok = (1..=64).contains(&n.len())
                && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !super::connections::RESERVED_HEADERS.contains(&n.to_ascii_lowercase().as_str());
            if !ok {
                return Err(bad_binding());
            }
        }
        (AttachKind::Query, Some(n)) => {
            let ok = (1..=64).contains(&n.len())
                && n.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
            if !ok {
                return Err(bad_binding());
            }
        }
        _ => return Err(bad_binding()),
    }
    Ok(Attach { kind, name })
}

fn parse_rules(v: &Value) -> Result<Option<Rules>, Code> {
    let bad_binding = || bad("bad_binding");
    let map = v.as_object().ok_or_else(bad_binding)?;
    if map
        .keys()
        .any(|k| !matches!(k.as_str(), "methods" | "path_prefixes"))
    {
        return Err(bad_binding());
    }
    let strings = |key: &str| -> Result<Option<Vec<String>>, Code> {
        match map.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(a)) if !a.is_empty() && a.len() <= MAX_LIST => a
                .iter()
                .map(|i| i.as_str().map(str::to_string).ok_or_else(bad_binding))
                .collect::<Result<BTreeSet<_>, _>>()
                .map(|s| Some(s.into_iter().collect())),
            _ => Err(bad_binding()),
        }
    };
    let methods = strings("methods")?;
    if methods
        .iter()
        .flatten()
        .any(|m| !METHODS.contains(&m.as_str()))
    {
        return Err(bad_binding());
    }
    let path_prefixes = strings("path_prefixes")?;
    for p in path_prefixes.iter().flatten() {
        let ok = p.starts_with('/')
            && p.len() <= 512
            && !p
                .chars()
                .any(|c| c.is_control() || c == ' ' || c == '?' || c == '#')
            && !p.split('/').any(|s| s == "..");
        if !ok {
            return Err(bad_binding());
        }
    }
    if methods.is_none() && path_prefixes.is_none() {
        return Ok(None);
    }
    Ok(Some(Rules {
        methods,
        path_prefixes,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    None,
    Ssh(SshBinding),
    Http(HttpBinding),
}

impl Binding {
    pub fn attach(&self) -> Option<&Attach> {
        match self {
            Self::Http(h) => Some(&h.attach),
            _ => None,
        }
    }

    pub fn to_json(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Ssh(b) => serde_json::to_string(b).ok(),
            Self::Http(b) => serde_json::to_string(b).ok(),
        }
    }

    fn of_row(kind: Kind, stored: Option<&str>) -> Self {
        match (kind, stored) {
            (Kind::Ssh, Some(s)) => serde_json::from_str(s).map_or(Self::None, Self::Ssh),
            (Kind::Http, Some(s)) => serde_json::from_str(s).map_or(Self::None, Self::Http),
            _ => Self::None,
        }
    }
}

// ---- values ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charset {
    Alnum,
    Hex,
    Base64Url,
}

impl Charset {
    fn alphabet(self) -> &'static [u8] {
        match self {
            Self::Alnum => b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            Self::Hex => b"0123456789abcdef",
            Self::Base64Url => b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Generate {
    pub length: usize,
    pub charset: Charset,
}

impl Generate {
    pub fn parse(v: &Value) -> Result<Self, Code> {
        let bad_value = || bad("bad_value");
        let map = v.as_object().ok_or_else(bad_value)?;
        if map
            .keys()
            .any(|k| !matches!(k.as_str(), "length" | "charset"))
        {
            return Err(bad_value());
        }
        let length = match map.get("length") {
            None => 32,
            Some(n) => n.as_u64().ok_or_else(bad_value)? as usize,
        };
        if !(GENERATE_MIN..=GENERATE_MAX).contains(&length) {
            return Err(bad_value());
        }
        let charset = match map.get("charset").map(Value::as_str) {
            None | Some(Some("alnum")) => Charset::Alnum,
            Some(Some("hex")) => Charset::Hex,
            Some(Some("base64url")) => Charset::Base64Url,
            _ => return Err(bad_value()),
        };
        Ok(Self { length, charset })
    }
}

/// A random value from the OS-seeded CSPRNG, uniform over the charset
/// (rejection sampling, no modulo bias).
pub fn generate(spec: Generate) -> Secret {
    let alphabet = spec.charset.alphabet();
    let limit = 256 - 256 % alphabet.len();
    let mut out = String::with_capacity(spec.length);
    let mut rng = rand::rng();
    let mut buf = [0u8; 64];
    while out.len() < spec.length {
        rng.fill_bytes(&mut buf);
        for b in buf {
            if (b as usize) < limit && out.len() < spec.length {
                out.push(alphabet[b as usize % alphabet.len()] as char);
            }
        }
    }
    buf.iter_mut().for_each(|b| *b = 0);
    Secret::new(out)
}

/// What a body carries as `value` or `generate`.
#[derive(Debug)]
pub enum ValueIn {
    Text(Secret),
    Basic { username: Secret, password: Secret },
    Generate(Generate),
}

impl ValueIn {
    /// Takes `value` / `generate` out of the map, so the secret is moved,
    /// never cloned.
    fn parse(map: &mut Map<String, Value>) -> Result<Self, Code> {
        let bad_value = || bad("bad_value");
        match (map.remove("value"), map.remove("generate")) {
            (Some(_), Some(_)) | (None, None) => Err(bad_value()),
            (None, Some(g)) => Ok(Self::Generate(Generate::parse(&g)?)),
            (Some(Value::String(s)), None) => Ok(Self::Text(Secret::new(s))),
            (Some(Value::Object(mut o)), None) => {
                let mut field = |k: &str| match o.remove(k) {
                    Some(Value::String(s)) => Some(Secret::new(s)),
                    _ => None,
                };
                let (username, password) = (field("username"), field("password"));
                match (username, password, o.is_empty()) {
                    (Some(username), Some(password), true) => {
                        Ok(Self::Basic { username, password })
                    }
                    _ => Err(bad_value()),
                }
            }
            _ => Err(bad_value()),
        }
    }

    /// Validates the value for `kind` (and an http `attach`), and turns it
    /// into the bytes to seal.
    pub fn prepare(
        self,
        kind: Kind,
        attach: Option<&Attach>,
        passphrase: Option<&Secret>,
    ) -> Result<Prepared, Code> {
        let bad_value = || bad("bad_value");
        if passphrase.is_some() && kind != Kind::Ssh {
            return Err(bad_value());
        }
        match (kind, self) {
            (Kind::Secret, Self::Generate(spec)) => {
                let plain = generate(spec);
                Ok(Prepared::new(plain, None, true))
            }
            (Kind::Secret, Self::Text(s)) => {
                if s.expose().is_empty() || s.expose().len() > MAX_SECRET_BYTES {
                    return Err(bad_value());
                }
                Ok(Prepared::new(s, None, false))
            }
            (Kind::Ssh, Self::Text(s)) => {
                let key = import_ssh_key(&s, passphrase)?;
                Ok(Prepared {
                    plain: key.pem,
                    public_key: Some(key.public_key),
                    generated: false,
                })
            }
            (Kind::Http, value) => {
                let attach = attach.ok_or_else(|| bad("bad_binding"))?;
                let json = match (attach.kind, value) {
                    (AttachKind::Basic, Self::Basic { username, password }) => {
                        let ok = (1..=256).contains(&username.expose().len())
                            && !username.expose().contains(':')
                            && !username.expose().chars().any(char::is_control)
                            && (1..=1024).contains(&password.expose().len())
                            && !password.expose().chars().any(char::is_control);
                        if !ok {
                            return Err(bad_value());
                        }
                        json_secret(&BasicJson {
                            username: username.expose(),
                            password: password.expose(),
                        })?
                    }
                    (
                        AttachKind::Bearer | AttachKind::Header | AttachKind::Query,
                        Self::Text(t),
                    ) => {
                        super::connections::validate_static("Authorization", t.expose())
                            .map_err(|_| bad_value())?;
                        json_secret(&TokenJson { token: t.expose() })?
                    }
                    _ => return Err(bad_value()),
                };
                Ok(Prepared::new(json, None, false))
            }
            _ => Err(bad_value()),
        }
    }
}

#[derive(serde::Serialize)]
struct TokenJson<'a> {
    token: &'a str,
}

#[derive(serde::Serialize)]
struct BasicJson<'a> {
    username: &'a str,
    password: &'a str,
}

/// The JSON to seal, built without a `Value` or a second `String` copy: the
/// buffer is moved into the returned `Secret`, which wipes it on drop.
fn json_secret<T: Serialize>(value: &T) -> Result<Secret, Code> {
    let mut bytes =
        zeroize::Zeroizing::new(serde_json::to_vec(value).map_err(|_| bad("bad_value"))?);
    let text = String::from_utf8(std::mem::take(&mut *bytes)).map_err(|_| bad("bad_value"))?;
    Ok(Secret::new(text))
}

/// A validated value, ready to seal.
#[derive(Debug)]
pub struct Prepared {
    pub plain: Secret,
    pub public_key: Option<String>,
    pub generated: bool,
}

impl Prepared {
    fn new(plain: Secret, public_key: Option<String>, generated: bool) -> Self {
        Self {
            plain,
            public_key,
            generated,
        }
    }

    pub fn seal(&self, keys: &Keyring, id: &str, kind: Kind) -> Result<Sealed> {
        keys.seal(
            id,
            &seal_kind(kind.as_str()),
            self.plain.expose().as_bytes(),
        )
    }

    /// An ssh key's fingerprint is over its public key line, which is
    /// public; every other kind's is keyed (see [`fingerprint`]).
    pub fn fingerprint(&self, key: &FingerprintKey) -> String {
        match &self.public_key {
            Some(public) => fingerprint(key, public.as_bytes()),
            None => fingerprint(key, self.plain.expose().as_bytes()),
        }
    }
}

pub struct FingerprintKey([u8; 32]);

impl std::fmt::Debug for FingerprintKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FingerprintKey(<redacted>)")
    }
}

impl FingerprintKey {
    #[cfg(test)]
    pub fn for_test() -> Self {
        Self([7; 32])
    }
}

const FINGERPRINT_META: &str = "credential_fingerprint_key";
const FINGERPRINT_AAD_ID: &str = "credential_fingerprint";
const FINGERPRINT_AAD_KIND: &str = "fingerprint_key";

/// The first 8 hex characters of a *keyed* blake3 of the value: a short
/// unsalted hash of a low-entropy secret would let anyone who reads the
/// database confirm a guess. The key is random, sealed in `meta`.
pub fn fingerprint(key: &FingerprintKey, bytes: &[u8]) -> String {
    blake3::keyed_hash(&key.0, bytes).to_hex()[..8].to_string()
}

/// The fingerprint key: read from `meta` and opened, or made and sealed
/// there. A key that no longer opens (its data key is gone) is replaced, as
/// the values it fingerprinted are gone with it.
pub fn fingerprint_key(db: &GatewayDb, keys: &Keyring) -> Result<FingerprintKey> {
    if let Some(stored) = db.meta(FINGERPRINT_META)?
        && let Ok(sealed) = serde_json::from_str::<StoredSealed>(&stored)
        && let Ok(plain) = keys.open(FINGERPRINT_AAD_ID, FINGERPRINT_AAD_KIND, &sealed.into())
        && let Ok(bytes) = <[u8; 32]>::try_from(plain.expose())
    {
        return Ok(FingerprintKey(bytes));
    }
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let sealed = keys.seal(FINGERPRINT_AAD_ID, FINGERPRINT_AAD_KIND, &bytes)?;
    db.set_meta(
        FINGERPRINT_META,
        &serde_json::to_string(&StoredSealed::from(sealed))?,
    )?;
    Ok(FingerprintKey(bytes))
}

#[derive(Serialize, Deserialize)]
struct StoredSealed {
    key_id: String,
    nonce: String,
    ciphertext: String,
}

impl From<Sealed> for StoredSealed {
    fn from(s: Sealed) -> Self {
        Self {
            key_id: s.key_id,
            nonce: data_encoding::HEXLOWER.encode(&s.nonce),
            ciphertext: data_encoding::HEXLOWER.encode(&s.ciphertext),
        }
    }
}

impl From<StoredSealed> for Sealed {
    fn from(s: StoredSealed) -> Self {
        Self {
            key_id: s.key_id,
            nonce: data_encoding::HEXLOWER
                .decode(s.nonce.as_bytes())
                .unwrap_or_default(),
            ciphertext: data_encoding::HEXLOWER
                .decode(s.ciphertext.as_bytes())
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug)]
pub struct ImportedKey {
    pub pem: Secret,
    pub public_key: String,
}

/// Parses an OpenSSH private key (ed25519, ecdsa or rsa of at least 2048
/// bits), decrypting it with `passphrase` if it is encrypted, and returns it
/// unencrypted with its comment dropped, plus its public key.
pub fn import_ssh_key(raw: &Secret, passphrase: Option<&Secret>) -> Result<ImportedKey, Code> {
    use ssh_key::private::KeypairData;
    let bad_key = |hint: &str| bad("bad_key").with_message(hint);
    if raw.expose().len() > MAX_KEY_BYTES {
        return Err(bad_key("that is too large to be a private key"));
    }
    let mut key = ssh_key::PrivateKey::from_openssh(raw.expose().trim())
        .map_err(|_| bad_key("paste the whole OpenSSH private key file"))?;
    if key.is_encrypted() {
        let pass =
            passphrase.ok_or_else(|| bad_key("this key is encrypted: give its passphrase"))?;
        key = key
            .decrypt(pass.expose())
            .map_err(|_| bad_key("the passphrase does not open this key"))?;
    }
    match key.key_data() {
        KeypairData::Ed25519(_) | KeypairData::Ecdsa(_) => {}
        KeypairData::Rsa(rsa) => {
            let bits = rsa.public.n.as_positive_bytes().map_or(0, |b| {
                b.len() * 8 - b.first().map_or(0, |f| f.leading_zeros() as usize)
            });
            if bits < 2048 {
                return Err(Code::bad_request("weak_key")
                    .with_message("an rsa key must be at least 2048 bits"));
            }
        }
        _ => return Err(bad_key("only ed25519, ecdsa and rsa keys are supported")),
    }
    key.set_comment("");
    let mut public = key.public_key().clone();
    public.set_comment("");
    let public_key = public
        .to_openssh()
        .map_err(|_| bad_key("that key's public half could not be derived"))?;
    let mut pem = key
        .to_openssh(ssh_key::LineEnding::LF)
        .map_err(|_| bad_key("that key could not be re-encoded"))?;
    Ok(ImportedKey {
        pem: Secret::new(std::mem::take(&mut *pem)),
        public_key,
    })
}

// ---- request bodies ------------------------------------------------------------

fn object(bytes: &[u8]) -> Result<Map<String, Value>, Code> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(body_error()),
    }
}

fn only(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), Code> {
    if map.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(body_error());
    }
    Ok(())
}

fn passphrase(map: &mut Map<String, Value>) -> Result<Option<Secret>, Code> {
    match map.remove("passphrase") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(Secret::new(s))),
        _ => Err(bad("bad_value")),
    }
}

fn name_of(v: &Value) -> Result<String, Code> {
    match v.as_str() {
        Some(s) if valid_name(s) => Ok(s.to_string()),
        _ => Err(bad("bad_name")),
    }
}

#[derive(Debug)]
pub struct CreateBody {
    pub name: String,
    pub kind: Kind,
    pub description: String,
    pub env: Option<String>,
    pub scope: Scope,
    pub value: ValueIn,
    pub passphrase: Option<Secret>,
    pub binding: Binding,
}

impl CreateBody {
    pub fn parse(bytes: &[u8], allow_http: bool) -> Result<Self, Code> {
        let mut map = object(bytes)?;
        only(
            &map,
            &[
                "name",
                "kind",
                "description",
                "env",
                "scope",
                "value",
                "generate",
                "passphrase",
                "ssh",
                "http",
            ],
        )?;
        let value = ValueIn::parse(&mut map);
        let passphrase = passphrase(&mut map);
        let name = name_of(map.get("name").ok_or_else(|| bad("bad_name"))?)?;
        let kind = map
            .get("kind")
            .and_then(Value::as_str)
            .and_then(Kind::parse)
            .ok_or_else(|| bad("bad_kind"))?;
        let description = map
            .get("description")
            .map_or(Ok(String::new()), parse_description)?;
        let env = map.get("env").map_or(Ok(None), parse_env)?;
        let scope = Scope::parse(map.get("scope").ok_or_else(|| bad("bad_scope"))?)?;
        let binding = match (kind, map.get("ssh"), map.get("http")) {
            (Kind::Secret, None, None) => Binding::None,
            (Kind::Ssh, Some(b), None) => Binding::Ssh(SshBinding::parse(b)?),
            (Kind::Http, None, Some(b)) => Binding::Http(HttpBinding::parse(b, allow_http)?),
            _ => return Err(bad("bad_binding")),
        };
        let (value, passphrase) = (value?, passphrase?);
        Ok(Self {
            name,
            kind,
            description,
            env,
            scope,
            value,
            passphrase,
            binding,
        })
    }
}

/// `PUT …/{id}/value`.
#[derive(Debug)]
pub struct ValueBody {
    pub value: ValueIn,
    pub passphrase: Option<Secret>,
}

impl ValueBody {
    pub fn parse(bytes: &[u8]) -> Result<Self, Code> {
        let mut map = object(bytes)?;
        only(&map, &["value", "generate", "passphrase"])?;
        let value = ValueIn::parse(&mut map);
        let passphrase = passphrase(&mut map);
        Ok(Self {
            value: value?,
            passphrase: passphrase?,
        })
    }
}

#[derive(Debug, Default)]
pub struct PatchBody {
    pub name: Option<String>,
    pub description: Option<String>,
    pub env: Option<Option<String>>,
    pub scope: Option<Scope>,
    pub ssh: Option<SshBinding>,
    pub http: Option<HttpBinding>,
}

impl PatchBody {
    pub fn parse(bytes: &[u8], allow_http: bool) -> Result<Self, Code> {
        let map = object(bytes)?;
        only(
            &map,
            &["name", "description", "env", "scope", "ssh", "http"],
        )?;
        if map.is_empty() {
            return Err(body_error());
        }
        Ok(Self {
            name: map.get("name").map(name_of).transpose()?,
            description: map.get("description").map(parse_description).transpose()?,
            env: map.get("env").map(parse_env).transpose()?,
            scope: map.get("scope").map(Scope::parse).transpose()?,
            ssh: map.get("ssh").map(SshBinding::parse).transpose()?,
            http: map
                .get("http")
                .map(|h| HttpBinding::parse(h, allow_http))
                .transpose()?,
        })
    }
}

#[derive(Debug)]
pub struct SetBody {
    pub members: Vec<String>,
}

impl SetBody {
    pub fn parse(bytes: &[u8]) -> Result<Self, Code> {
        let map = object(bytes)?;
        only(&map, &["members"])?;
        let items = map
            .get("members")
            .and_then(Value::as_array)
            .ok_or_else(body_error)?;
        if items.len() > MAX_LIST {
            return Err(body_error());
        }
        let members = items
            .iter()
            .map(|i| i.as_str().map(str::to_string).ok_or_else(body_error))
            .collect::<Result<BTreeSet<_>, _>>()?;
        Ok(Self {
            members: members.into_iter().collect(),
        })
    }
}

// ---- rows and views ---------------------------------------------------------------

/// The stored row, still sealed.
#[derive(Debug, Clone)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub owner_user_id: String,
    pub description: String,
    pub env: Option<String>,
    pub scope_kind: String,
    pub sealed: Sealed,
    pub fingerprint: String,
    pub public_key: Option<String>,
    pub binding: Option<String>,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

impl Row {
    pub fn kind(&self) -> Option<Kind> {
        Kind::parse(&self.kind)
    }

    pub fn binding(&self) -> Binding {
        self.kind().map_or(Binding::None, |k| {
            Binding::of_row(k, self.binding.as_deref())
        })
    }

    /// `needs_value` when stored so, or when its data key is not loaded.
    pub fn effective_status(&self, keys: &Keyring) -> &'static str {
        if self.status == status::ACTIVE && keys.has_key(&self.sealed.key_id) {
            status::ACTIVE
        } else {
            status::NEEDS_VALUE
        }
    }
}

/// `GET /v1/credentials` entry. **No field holds a value.**
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct View {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub description: String,
    pub env: Option<String>,
    pub scope: Scope,
    pub fingerprint: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpBinding>,
    pub readable_by_agents: bool,
    pub sets: Vec<String>,
    /// The agent session that made it, for a credential it generated.
    pub created_by: Option<CreatedBy>,
    pub created_at: String,
    pub updated_at: String,
}

/// An agent session that made a credential (decision 165-4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreatedBy {
    pub session: String,
    pub host: String,
}

impl View {
    pub fn of(row: &Row, scope: Scope, sets: Vec<String>, keys: &Keyring) -> Self {
        let (ssh, http) = match row.binding() {
            Binding::Ssh(b) => (Some(b), None),
            Binding::Http(b) => (None, Some(b)),
            Binding::None => (None, None),
        };
        Self {
            id: row.id.clone(),
            name: row.name.clone(),
            kind: row.kind.clone(),
            description: row.description.clone(),
            env: row.env.clone(),
            scope,
            fingerprint: row.fingerprint.clone(),
            status: row.effective_status(keys),
            public_key: row.public_key.clone(),
            ssh,
            http,
            readable_by_agents: row.kind == Kind::Secret.as_str(),
            sets,
            created_by: None,
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetMember {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetView {
    pub name: String,
    pub members: Vec<SetMember>,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct SetRow {
    pub name: String,
    pub members: Vec<String>,
    pub updated_at: String,
}

/// Rows sealed under a key no loaded key has, now marked `needs_value`:
/// what the boot audit names. No value, no fingerprint of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub fingerprint: String,
}

/// At boot: an active row whose key is gone becomes `needs_value`, never a
/// refusal to start.
pub fn mark_unopenable(db: &GatewayDb, keys: &Keyring, now: &str) -> Result<Vec<Unreadable>> {
    let mut out = Vec::new();
    for row in db.user_credentials()? {
        if row.status == status::ACTIVE
            && !keys.has_key(&row.sealed.key_id)
            && db.mark_user_credential_needs_value(&row.id, now)?
        {
            out.push(Unreadable {
                id: row.id,
                name: row.name,
                kind: row.kind,
                fingerprint: row.fingerprint,
            });
        }
    }
    Ok(out)
}

// ---- what an agent is told ------------------------------------------------------------

/// A credential in scope for a session. No value, no fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InScope {
    pub name: String,
    pub kind: Kind,
    pub description: String,
    pub env: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetInScope {
    pub name: String,
    pub members: Vec<String>,
}

/// The usable credentials a session on `host_id` may use. `cwds` are the
/// session's own working directory and its root ancestor's (see
/// [`Scope::contains`]). Fails closed: a read error is an error, never an
/// empty-looking allow.
pub fn credentials_in_scope(
    db: &GatewayDb,
    host_id: &str,
    cwds: &[Option<&str>],
) -> Result<Vec<InScope>> {
    let mut out = Vec::new();
    for row in db.user_credentials()? {
        let (Some(kind), true) = (row.kind(), row.status == status::ACTIVE) else {
            continue;
        };
        if db.user_credential_scope(&row)?.contains(host_id, cwds) {
            out.push(InScope {
                name: row.name,
                kind,
                description: row.description,
                env: row.env,
            });
        }
    }
    Ok(out)
}

/// The sets with at least one member in scope, naming only those members.
pub fn sets_in_scope(db: &GatewayDb, in_scope: &[InScope]) -> Result<Vec<SetInScope>> {
    let usable: BTreeSet<&str> = in_scope
        .iter()
        .filter(|c| c.kind == Kind::Secret)
        .map(|c| c.name.as_str())
        .collect();
    let names = db.credential_names()?;
    let mut out = Vec::new();
    for set in db.credential_sets()? {
        let members: Vec<String> = set
            .members
            .iter()
            .filter_map(|id| names.get(id))
            .filter(|n| usable.contains(n.as_str()))
            .cloned()
            .collect();
        if !members.is_empty() {
            out.push(SetInScope {
                name: set.name,
                members,
            });
        }
    }
    Ok(out)
}

pub const NOT_AVAILABLE: &str = "not available on this host yet";

/// How an agent uses a credential, or that this host cannot yet.
pub fn use_hint(kind: Kind, name: &str, host_has_kind: bool) -> String {
    if !host_has_kind {
        return NOT_AVAILABLE.to_string();
    }
    match kind {
        Kind::Ssh => "ssh/scp/git as usual — SSH_AUTH_SOCK is Storm's agent (agent forwarding (-A) is not supported)".into(),
        Kind::Http => format!("$STORM_CRED_{name} is a base URL that adds the credential"),
        Kind::Secret => format!(
            "storm-runtime secret run {name} -- <cmd>; or place it on a host: storm-runtime secret place {name} --ssh user@host:/path --as VAR"
        ),
    }
}

pub fn set_use_hint(name: &str, host_has_secret: bool) -> String {
    if host_has_secret {
        format!("storm-runtime secret run --set {name} -- <cmd>")
    } else {
        NOT_AVAILABLE.to_string()
    }
}

#[derive(Debug, Serialize)]
pub struct AgentCredential {
    pub name: String,
    pub kind: &'static str,
    pub description: String,
    pub env: Option<String>,
    pub readable_by_agents: bool,
    #[serde(rename = "use")]
    pub usage: String,
}

#[derive(Debug, Serialize)]
pub struct AgentSet {
    pub name: String,
    pub members: Vec<String>,
    #[serde(rename = "use")]
    pub usage: String,
}

#[derive(Debug, Serialize)]
pub struct AgentCredentials {
    pub credentials: Vec<AgentCredential>,
    pub sets: Vec<AgentSet>,
}

// ---- store ------------------------------------------------------------------------------

const COLUMNS: &str = "id, name, kind, owner_user_id, description, env, scope_kind, key_id, \
    nonce, ciphertext, fingerprint, public_key, binding, status, created_at, updated_at";

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        owner_user_id: r.get(3)?,
        description: r.get(4)?,
        env: r.get(5)?,
        scope_kind: r.get(6)?,
        sealed: Sealed {
            key_id: r.get(7)?,
            nonce: r.get(8)?,
            ciphertext: r.get(9)?,
        },
        fingerprint: r.get(10)?,
        public_key: r.get(11)?,
        binding: r.get(12)?,
        status: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
    })
}

fn write_scope(tx: &rusqlite::Transaction<'_>, id: &str, scope: &Scope) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM user_credential_scope WHERE credential_id = ?1",
        params![id],
    )?;
    for entry in scope.entries() {
        tx.execute(
            "INSERT INTO user_credential_scope (credential_id, entry) VALUES (?1, ?2)",
            params![id, entry],
        )?;
    }
    Ok(())
}

impl GatewayDb {
    pub fn user_credential(&self, id: &str) -> Result<Option<Row>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM user_credentials WHERE id = ?1"),
                params![id],
                row_from,
            )
            .optional()?)
    }

    pub fn user_credential_by_name(&self, name: &str) -> Result<Option<Row>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM user_credentials WHERE name = ?1"),
                params![name],
                row_from,
            )
            .optional()?)
    }

    /// Every credential, by name.
    pub fn user_credentials(&self) -> Result<Vec<Row>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM user_credentials ORDER BY name"
        ))?;
        let rows = stmt.query_map([], row_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `id -> name`.
    pub fn credential_names(&self) -> Result<BTreeMap<String, String>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT id, name FROM user_credentials")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn user_credential_scope(&self, row: &Row) -> Result<Scope> {
        let mut stmt = self.conn().prepare(
            "SELECT entry FROM user_credential_scope WHERE credential_id = ?1 ORDER BY entry",
        )?;
        let entries = stmt
            .query_map(params![row.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Scope::from_parts(&row.scope_kind, entries))
    }

    pub fn insert_user_credential(&self, row: &Row, scope: &Scope) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            &format!(
                "INSERT INTO user_credentials ({COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
            ),
            params![
                row.id,
                row.name,
                row.kind,
                row.owner_user_id,
                row.description,
                row.env,
                scope.kind_str(),
                row.sealed.key_id,
                row.sealed.nonce,
                row.sealed.ciphertext,
                row.fingerprint,
                row.public_key,
                row.binding,
                row.status,
                row.created_at,
                row.updated_at,
            ],
        )?;
        write_scope(&tx, &row.id, scope)?;
        tx.commit()?;
        Ok(())
    }

    /// Writes every mutable column of `row`, and the scope when given.
    pub fn update_user_credential(&self, row: &Row, scope: Option<&Scope>) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            "UPDATE user_credentials SET name = ?2, description = ?3, env = ?4, key_id = ?5,
                 nonce = ?6, ciphertext = ?7, fingerprint = ?8, public_key = ?9, binding = ?10,
                 status = ?11, updated_at = ?12
             WHERE id = ?1",
            params![
                row.id,
                row.name,
                row.description,
                row.env,
                row.sealed.key_id,
                row.sealed.nonce,
                row.sealed.ciphertext,
                row.fingerprint,
                row.public_key,
                row.binding,
                row.status,
                row.updated_at,
            ],
        )?;
        if let Some(scope) = scope {
            tx.execute(
                "UPDATE user_credentials SET scope_kind = ?2 WHERE id = ?1",
                params![row.id, scope.kind_str()],
            )?;
            write_scope(&tx, &row.id, scope)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Deletes the credential, its scope and its set memberships; a set left
    /// empty is deleted. Returns the names of the sets it was in.
    pub fn delete_user_credential(&self, id: &str) -> Result<Option<Vec<String>>> {
        let tx = self.conn().unchecked_transaction()?;
        let gone = tx.execute("DELETE FROM user_credentials WHERE id = ?1", params![id])?;
        if gone == 0 {
            return Ok(None);
        }
        tx.execute(
            "DELETE FROM user_credential_scope WHERE credential_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM user_credential_creators WHERE credential_id = ?1",
            params![id],
        )?;
        let sets: Vec<String> = tx
            .prepare(
                "SELECT set_name FROM credential_set_members WHERE credential_id = ?1
                 ORDER BY set_name",
            )?
            .query_map(params![id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        tx.execute(
            "DELETE FROM credential_set_members WHERE credential_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM credential_sets WHERE name NOT IN
                 (SELECT set_name FROM credential_set_members)",
            [],
        )?;
        tx.commit()?;
        Ok(Some(sets))
    }

    pub fn set_credential_creator(
        &self,
        id: &str,
        session: &str,
        root_session: &str,
        host: &str,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO user_credential_creators
             (credential_id, session, root_session, host) VALUES (?1, ?2, ?3, ?4)",
            params![id, session, root_session, host],
        )?;
        Ok(())
    }

    pub fn credential_creator(&self, id: &str) -> Result<Option<CreatedBy>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT session, host FROM user_credential_creators WHERE credential_id = ?1",
                params![id],
                |r| {
                    Ok(CreatedBy {
                        session: r.get(0)?,
                        host: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// How many credentials sessions under `root_session` have made.
    pub fn created_under_root(&self, root_session: &str) -> Result<u32> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*) FROM user_credential_creators WHERE root_session = ?1",
            params![root_session],
            |r| r.get(0),
        )?)
    }

    pub fn mark_user_credential_needs_value(&self, id: &str, now: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE user_credentials SET status = ?2, updated_at = ?3
             WHERE id = ?1 AND status != ?2",
            params![id, status::NEEDS_VALUE, now],
        )? > 0)
    }

    /// A revoked host leaves every `hosts` scope. Returns the credentials it
    /// was in.
    pub fn remove_user_credential_host(&self, host_id: &str) -> Result<Vec<Row>> {
        let tx = self.conn().unchecked_transaction()?;
        let ids: Vec<String> = tx
            .prepare(
                "SELECT s.credential_id FROM user_credential_scope s
                 JOIN user_credentials c ON c.id = s.credential_id
                 WHERE c.scope_kind = 'hosts' AND s.entry = ?1",
            )?
            .query_map(params![host_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &ids {
            tx.execute(
                "DELETE FROM user_credential_scope WHERE credential_id = ?1 AND entry = ?2",
                params![id, host_id],
            )?;
        }
        tx.commit()?;
        let mut rows = Vec::new();
        for id in ids {
            rows.extend(self.user_credential(&id)?);
        }
        Ok(rows)
    }

    pub fn credential_sets(&self) -> Result<Vec<SetRow>> {
        let names: Vec<(String, String)> = self
            .conn()
            .prepare("SELECT name, updated_at FROM credential_sets ORDER BY name")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        names
            .into_iter()
            .map(|(name, updated_at)| {
                let members = self.set_members(&name)?;
                Ok(SetRow {
                    name,
                    members,
                    updated_at,
                })
            })
            .collect()
    }

    pub fn credential_set(&self, name: &str) -> Result<Option<SetRow>> {
        let updated: Option<String> = self
            .conn()
            .query_row(
                "SELECT updated_at FROM credential_sets WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()?;
        updated
            .map(|updated_at| {
                Ok(SetRow {
                    name: name.to_string(),
                    members: self.set_members(name)?,
                    updated_at,
                })
            })
            .transpose()
    }

    fn set_members(&self, name: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT m.credential_id FROM credential_set_members m
             JOIN user_credentials c ON c.id = m.credential_id
             WHERE m.set_name = ?1 ORDER BY c.name",
        )?;
        let rows = stmt.query_map(params![name], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The names of the sets `id` is in.
    pub fn sets_containing(&self, id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT set_name FROM credential_set_members WHERE credential_id = ?1
             ORDER BY set_name",
        )?;
        let rows = stmt.query_map(params![id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replaces a set's members; none deletes it. Whether the set exists after.
    pub fn put_credential_set(&self, name: &str, members: &[String], now: &str) -> Result<bool> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            "DELETE FROM credential_set_members WHERE set_name = ?1",
            params![name],
        )?;
        if members.is_empty() {
            tx.execute("DELETE FROM credential_sets WHERE name = ?1", params![name])?;
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO credential_sets (name, updated_at) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET updated_at = excluded.updated_at",
            params![name, now],
        )?;
        for id in members {
            tx.execute(
                "INSERT INTO credential_set_members (set_name, credential_id) VALUES (?1, ?2)",
                params![name, id],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn delete_credential_set(&self, name: &str) -> Result<bool> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            "DELETE FROM credential_set_members WHERE set_name = ?1",
            params![name],
        )?;
        let gone = tx.execute("DELETE FROM credential_sets WHERE name = ?1", params![name])?;
        tx.commit()?;
        Ok(gone > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ED: &str = include_str!("../../testdata/ssh/ed.key");
    const ED_PUB: &str = include_str!("../../testdata/ssh/ed.pub");
    const ED_ENC: &str = include_str!("../../testdata/ssh/ed_enc.key");
    const EC: &str = include_str!("../../testdata/ssh/ec.key");
    const RSA: &str = include_str!("../../testdata/ssh/rsa.key");
    const RSA_WEAK: &str = include_str!("../../testdata/ssh/rsa1024.key");
    const PASS: &str = "pw-canary-1";

    fn code<T: std::fmt::Debug>(r: Result<T, Code>) -> &'static str {
        r.unwrap_err().code
    }

    fn create(v: Value) -> Result<CreateBody, Code> {
        CreateBody::parse(v.to_string().as_bytes(), false)
    }

    fn secret_body() -> Value {
        json!({"name": "GH_TOKEN", "kind": "secret", "scope": {"kind": "global"}, "value": "s3cret"})
    }

    fn host_key_line() -> String {
        format!("github.com,140.82.0.0 {}", ED_PUB.trim())
    }

    #[test]
    fn names_follow_the_contract() {
        for ok in ["A", "GH_TOKEN", "A1_B2"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "gh", "1A", "_A", "A-B", "A B", &"A".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(valid_set_name("deploy-1") && !valid_set_name("Deploy") && !valid_set_name("1d"));
        assert!(!valid_set_name(&"a".repeat(65)));
    }

    #[test]
    fn a_secret_create_parses_and_every_error_has_its_code() {
        let ok = create(secret_body()).unwrap();
        assert_eq!((ok.name.as_str(), ok.kind), ("GH_TOKEN", Kind::Secret));
        assert_eq!(ok.scope, Scope::Global);

        let with = |k: &str, v: Value| {
            let mut b = secret_body();
            b[k] = v;
            create(b)
        };
        assert_eq!(code(with("name", json!("lower"))), "bad_name");
        assert_eq!(code(with("kind", json!("pgp"))), "bad_kind");
        assert_eq!(code(with("scope", json!({"kind": "some"}))), "bad_scope");
        assert_eq!(code(with("env", json!("qa"))), "bad_env");
        assert_eq!(
            code(with("description", json!("x".repeat(501)))),
            "bad_description"
        );
        assert_eq!(
            code(with("ssh", json!({"allowed_hosts": []}))),
            "bad_binding"
        );
        assert_eq!(code(with("surprise", json!(1))), "bad_request_body");
        assert_eq!(code(with("generate", json!({}))), "bad_value");
        assert_eq!(code(with("value", json!(7))), "bad_value");
        assert_eq!(code(with("passphrase", json!(""))), "bad_value");
        let prod = with("env", json!("prod")).unwrap_err();
        assert_eq!(
            (prod.code, prod.status),
            ("prod_not_available", StatusCode::UNPROCESSABLE_ENTITY)
        );
        let mut missing = secret_body();
        missing.as_object_mut().unwrap().remove("value");
        assert_eq!(code(create(missing)), "bad_value");
        assert_eq!(code(CreateBody::parse(b"[1]", false)), "bad_request_body");
        assert_eq!(code(CreateBody::parse(b"{nope", false)), "bad_request_body");
    }

    #[test]
    fn a_parse_error_never_quotes_the_body() {
        let canary = "CANARY-value-165";
        let e = create(json!({"name": "A", "kind": "secret", "value": canary, "scope": 3}))
            .unwrap_err();
        let shown = format!("{e:?} {:?}", e.message);
        assert!(!shown.contains(canary));
        let e =
            CreateBody::parse(format!("{{\"value\": \"{canary}\"").as_bytes(), false).unwrap_err();
        assert!(!format!("{e:?}").contains(canary));
    }

    #[test]
    fn scope_shapes_and_normalisation() {
        let s = |v: Value| Scope::parse(&v);
        assert_eq!(s(json!({"kind": "global"})).unwrap(), Scope::Global);
        assert_eq!(
            s(json!({"kind": "hosts", "hosts": ["b", "a", "a"]})).unwrap(),
            Scope::Hosts {
                hosts: vec!["a".into(), "b".into()]
            }
        );
        assert_eq!(
            s(json!({"kind": "workspaces", "workspaces": ["/w/app/", "/w/app", "/w/lib"]}))
                .unwrap(),
            Scope::Workspaces {
                workspaces: vec!["/w/app".into(), "/w/lib".into()]
            }
        );
        for bad in [
            json!({"kind": "global", "hosts": []}),
            json!({"kind": "hosts", "hosts": []}),
            json!({"kind": "hosts"}),
            json!({"kind": "hosts", "hosts": [1]}),
            json!({"kind": "workspaces", "workspaces": ["rel/path"]}),
            json!({"kind": "workspaces", "workspaces": ["/a/../b"]}),
            json!({"kind": "workspaces", "workspaces": ["/a//b"]}),
            json!({"kind": "workspaces", "workspaces": ["/a/./b"]}),
            json!({"kind": "workspaces", "workspaces": ["/"]}),
            json!({"kind": "workspaces", "workspaces": ["/a\u{0}b"]}),
            json!("global"),
        ] {
            assert_eq!(code(s(bad.clone())), "bad_scope", "{bad}");
        }
    }

    #[test]
    fn workspace_scope_matches_only_canonically_inside() {
        let scope = Scope::Workspaces {
            workspaces: vec!["/w/app".into(), "C:/proj".into()],
        };
        let hit = |cwd: &str| scope.contains("h", &[Some(cwd)]);
        assert!(hit("/w/app"));
        assert!(hit("/w/app/"));
        assert!(hit("/w/app/src/deep"));
        assert!(!hit("/w/application"));
        assert!(!hit("/w/app/../secret"));
        assert!(!hit("/w/app/./x"));
        assert!(!hit("/w//app"));
        assert!(!hit("/w"));
        assert!(!hit("w/app"));
        assert!(!hit(""));
        assert!(hit(r"c:\proj\src"));
        assert!(!scope.contains("h", &[None]));
        assert!(!scope.contains("h", &[]));
        assert!(!scope.contains("h", &[Some("/w/app"), None]));
        assert!(!scope.contains("h", &[Some("/w/app"), Some("/w/lib")]));
        assert!(scope.contains("h", &[Some("/w/app/a"), Some("/w/app/b")]));
        assert!(Scope::Global.contains("h", &[None]));
        let hosts = Scope::Hosts {
            hosts: vec!["h1".into()],
        };
        assert!(hosts.contains("h1", &[None]) && !hosts.contains("h2", &[Some("/w/app")]));
    }

    #[test]
    fn ssh_keys_import_with_a_public_key_and_no_comment() {
        for (pem, algo) in [
            (ED, "ssh-ed25519"),
            (EC, "ecdsa-sha2-nistp256"),
            (RSA, "ssh-rsa"),
        ] {
            let k = import_ssh_key(&Secret::new(pem.into()), None).unwrap();
            assert!(k.public_key.starts_with(algo), "{}", k.public_key);
            assert!(!k.public_key.contains('\n'));
            assert!(k.pem.expose().contains("BEGIN OPENSSH PRIVATE KEY"));
        }
        let k = import_ssh_key(&Secret::new(ED.into()), None).unwrap();
        assert_eq!(k.public_key.trim(), ED_PUB.trim());
    }

    #[test]
    fn an_encrypted_key_needs_its_passphrase_and_is_stored_unencrypted() {
        let enc = Secret::new(ED_ENC.into());
        assert_eq!(code(import_ssh_key(&enc, None)), "bad_key");
        assert_eq!(
            code(import_ssh_key(&enc, Some(&Secret::new("wrong".into())))),
            "bad_key"
        );
        let k = import_ssh_key(&enc, Some(&Secret::new(PASS.into()))).unwrap();
        let reread = ssh_key::PrivateKey::from_openssh(k.pem.expose()).unwrap();
        assert!(!reread.is_encrypted());
        assert!(k.public_key.starts_with("ssh-ed25519 "));
    }

    #[test]
    fn bad_and_weak_keys_are_refused() {
        let key = |s: &str| import_ssh_key(&Secret::new(s.into()), None);
        assert_eq!(code(key("not a key")), "bad_key");
        assert_eq!(code(key(ED_PUB)), "bad_key");
        assert_eq!(code(key(&"x".repeat(MAX_KEY_BYTES + 1))), "bad_key");
        assert_eq!(code(key(RSA_WEAK)), "weak_key");
    }

    #[test]
    fn known_hosts_lines_are_validated_and_normalised() {
        let line = known_hosts_line(&format!("{}  my comment", host_key_line())).unwrap();
        assert_eq!(line, host_key_line());
        assert!(known_hosts_line(&format!("[h.example]:2222 {}", ED_PUB.trim())).is_ok());
        assert!(known_hosts_line(&format!("|1|c2FsdA==|aGFzaA== {}", ED_PUB.trim())).is_ok());
        for bad in [
            "".to_string(),
            "github.com".to_string(),
            "github.com ssh-ed25519".to_string(),
            "github.com ssh-ed25519 AAAA".to_string(),
            format!("@cert-authority *.example {}", ED_PUB.trim()),
            ED_PUB.trim().to_string(),
            format!(
                "h.example ssh-ed25519-cert-v01@openssh.com {}",
                ED_PUB.split_whitespace().nth(1).unwrap()
            ),
            format!("* {}", ED_PUB.trim()),
            format!("*,?? {}", ED_PUB.trim()),
            format!("*.example.com {}", ED_PUB.trim()),
            format!("git?.example.com {}", ED_PUB.trim()),
            format!("host,!other {}", ED_PUB.trim()),
            format!("host\nother {}", ED_PUB.trim()),
            format!(
                "github.com ssh-rsa {}",
                ED_PUB.split_whitespace().nth(1).unwrap()
            ),
        ] {
            assert_eq!(code(known_hosts_line(&bad)), "bad_binding", "{bad}");
        }
        assert_eq!(
            code(SshBinding::parse(&json!({"allowed_hosts": []}))),
            "bad_binding"
        );
        assert_eq!(code(SshBinding::parse(&json!({}))), "bad_binding");
    }

    fn http(v: Value) -> Result<HttpBinding, Code> {
        HttpBinding::parse(&v, false)
    }

    #[test]
    fn http_bindings_validate_urls_attach_and_rules() {
        let ok = http(json!({"base_urls": ["https://api.example.com/v1"],
            "attach": {"type": "bearer"},
            "rules": {"methods": ["GET", "GET", "POST"], "path_prefixes": ["/v1/repos"]}}))
        .unwrap();
        assert_eq!(ok.rules.unwrap().methods.unwrap(), vec!["GET", "POST"]);
        assert!(
            http(json!({"base_urls": ["http://192.168.1.5:8080"], "attach": {"type": "basic"}}))
                .is_ok()
        );
        assert!(http(json!({"base_urls": ["https://a.example"], "attach": {"type": "header", "name": "X-Api-Key"}})).is_ok());
        assert!(http(json!({"base_urls": ["https://a.example"], "attach": {"type": "query", "name": "api_key"}})).is_ok());

        let url = |u: &str| http(json!({"base_urls": [u], "attach": {"type": "bearer"}}));
        for bad in [
            "http://example.com",
            "ftp://x",
            "https://u:p@x.example",
            "https://x.example#f",
            "https://x.example/p?k=v",
            "not a url",
        ] {
            assert_eq!(code(url(bad)), "bad_url", "{bad}");
        }
        let attach = |a: Value| http(json!({"base_urls": ["https://a.example"], "attach": a}));
        for bad in [
            json!({"type": "header"}),
            json!({"type": "header", "name": "Host"}),
            json!({"type": "header", "name": "bad name"}),
            json!({"type": "query"}),
            json!({"type": "query", "name": "a&b"}),
            json!({"type": "bearer", "name": "x"}),
            json!({"type": "cookie"}),
            json!("bearer"),
        ] {
            assert_eq!(code(attach(bad.clone())), "bad_binding", "{bad}");
        }
        let rules = |r: Value| {
            http(
                json!({"base_urls": ["https://a.example"], "attach": {"type": "bearer"}, "rules": r}),
            )
        };
        for bad in [
            json!({"methods": ["TRACE"]}),
            json!({"methods": []}),
            json!({"path_prefixes": ["v1"]}),
            json!({"path_prefixes": ["/a/../b"]}),
            json!({"path_prefixes": ["/a?x"]}),
            json!({"other": 1}),
        ] {
            assert_eq!(code(rules(bad.clone())), "bad_binding", "{bad}");
        }
        assert_eq!(
            http(json!({"base_urls": [], "attach": {"type": "bearer"}}))
                .unwrap_err()
                .code,
            "bad_binding"
        );
        assert!(
            HttpBinding::parse(
                &json!({"base_urls": ["http://example.com"], "attach": {"type": "bearer"}}),
                true
            )
            .is_ok()
        );
    }

    #[test]
    fn values_are_validated_against_their_kind() {
        let text = |s: &str| ValueIn::Text(Secret::new(s.into()));
        let bearer = Attach {
            kind: AttachKind::Bearer,
            name: None,
        };
        let basic = Attach {
            kind: AttachKind::Basic,
            name: None,
        };
        let basic_value = |u: &str, p: &str| ValueIn::Basic {
            username: Secret::new(u.into()),
            password: Secret::new(p.into()),
        };

        assert!(text("v").prepare(Kind::Secret, None, None).is_ok());
        assert_eq!(
            code(text("").prepare(Kind::Secret, None, None)),
            "bad_value"
        );
        assert_eq!(
            code(text(&"x".repeat(MAX_SECRET_BYTES + 1)).prepare(Kind::Secret, None, None)),
            "bad_value"
        );
        assert!(
            text(&"x".repeat(MAX_SECRET_BYTES))
                .prepare(Kind::Secret, None, None)
                .is_ok()
        );
        assert_eq!(
            code(basic_value("u", "p").prepare(Kind::Secret, None, None)),
            "bad_value"
        );
        assert_eq!(
            code(text("v").prepare(Kind::Secret, None, Some(&Secret::new("p".into())))),
            "bad_value"
        );

        let gener = || {
            ValueIn::Generate(Generate {
                length: 32,
                charset: Charset::Alnum,
            })
        };
        assert_eq!(code(gener().prepare(Kind::Ssh, None, None)), "bad_value");
        assert_eq!(
            code(gener().prepare(Kind::Http, Some(&bearer), None)),
            "bad_value"
        );

        assert!(text("tok").prepare(Kind::Http, Some(&bearer), None).is_ok());
        assert_eq!(
            code(text("a\r\nb").prepare(Kind::Http, Some(&bearer), None)),
            "bad_value"
        );
        assert_eq!(
            code(text("tok").prepare(Kind::Http, Some(&basic), None)),
            "bad_value"
        );
        assert_eq!(
            code(text("tok").prepare(Kind::Http, None, None)),
            "bad_binding"
        );
        assert!(
            basic_value("user", "pw")
                .prepare(Kind::Http, Some(&basic), None)
                .is_ok()
        );
        assert_eq!(
            code(basic_value("a:b", "pw").prepare(Kind::Http, Some(&basic), None)),
            "bad_value"
        );
        assert_eq!(
            code(basic_value("u", "").prepare(Kind::Http, Some(&basic), None)),
            "bad_value"
        );
        assert_eq!(
            code(basic_value("u", "p").prepare(Kind::Http, Some(&bearer), None)),
            "bad_value"
        );

        let ssh = text(ED).prepare(Kind::Ssh, None, None).unwrap();
        assert_eq!(
            ssh.public_key.as_deref().map(str::trim),
            Some(ED_PUB.trim())
        );
    }

    #[test]
    fn generate_respects_length_and_charset() {
        for (charset, ok) in [
            (
                Charset::Hex,
                (|c: char| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) as fn(char) -> bool,
            ),
            (Charset::Alnum, |c| c.is_ascii_alphanumeric()),
            (Charset::Base64Url, |c| {
                c.is_ascii_alphanumeric() || c == '-' || c == '_'
            }),
        ] {
            for length in [16, 32, 128] {
                let s = generate(Generate { length, charset });
                assert_eq!(s.expose().len(), length);
                assert!(s.expose().chars().all(ok), "{charset:?}");
            }
        }
        let a = generate(Generate {
            length: 32,
            charset: Charset::Alnum,
        });
        let b = generate(Generate {
            length: 32,
            charset: Charset::Alnum,
        });
        assert_ne!(a.expose(), b.expose());
        let g = |v: Value| {
            let mut b = secret_body();
            b.as_object_mut().unwrap().remove("value");
            b["generate"] = v;
            create(b)
        };
        assert!(g(json!({})).is_ok());
        assert!(g(json!({"length": 16, "charset": "hex"})).is_ok());
        for bad in [
            json!({"length": 15}),
            json!({"length": 129}),
            json!({"charset": "emoji"}),
            json!({"x": 1}),
            json!({"length": "32"}),
            json!(5),
        ] {
            assert_eq!(code(g(bad.clone())), "bad_value", "{bad}");
        }
    }

    #[test]
    fn patch_value_and_set_bodies_parse() {
        assert_eq!(code(PatchBody::parse(b"{}", false)), "bad_request_body");
        assert_eq!(
            code(PatchBody::parse(br#"{"kind":"ssh"}"#, false)),
            "bad_request_body"
        );
        assert_eq!(
            code(PatchBody::parse(br#"{"name":"lower"}"#, false)),
            "bad_name"
        );
        assert_eq!(
            code(PatchBody::parse(br#"{"env":"prod"}"#, false)),
            "prod_not_available"
        );
        let p = PatchBody::parse(br#"{"env":null,"description":"d"}"#, false).unwrap();
        assert_eq!(p.env, Some(None));
        assert_eq!(p.description.as_deref(), Some("d"));
        assert!(ValueBody::parse(br#"{"value":"x"}"#).is_ok());
        assert_eq!(
            code(ValueBody::parse(br#"{"value":"x","generate":{}}"#)),
            "bad_value"
        );
        assert_eq!(
            code(ValueBody::parse(br#"{"name":"x"}"#)),
            "bad_request_body"
        );
        assert_eq!(
            SetBody::parse(br#"{"members":["b","a","a"]}"#)
                .unwrap()
                .members,
            vec!["a", "b"]
        );
        assert_eq!(
            code(SetBody::parse(br#"{"members":[1]}"#)),
            "bad_request_body"
        );
        assert_eq!(code(SetBody::parse(br#"{}"#)), "bad_request_body");
    }

    fn db(dir: &std::path::Path) -> (GatewayDb, Keyring) {
        let db = GatewayDb::open(&dir.join("gateway.db")).unwrap();
        let loaded = crate::gateway::crypto::load_or_create(dir, None).unwrap();
        (db, loaded.keyring)
    }

    fn row(keys: &Keyring, id: &str, name: &str, kind: Kind, value: &str) -> Row {
        Row {
            id: id.into(),
            name: name.into(),
            kind: kind.as_str().into(),
            owner_user_id: "usr_a".into(),
            description: String::new(),
            env: None,
            scope_kind: "global".into(),
            sealed: keys
                .seal(id, &seal_kind(kind.as_str()), value.as_bytes())
                .unwrap(),
            fingerprint: fingerprint(&FingerprintKey::for_test(), value.as_bytes()),
            public_key: None,
            binding: None,
            status: status::ACTIVE.into(),
            created_at: "t".into(),
            updated_at: "t".into(),
        }
    }

    #[test]
    fn sealing_round_trips_and_binds_the_row_id() {
        let dir = tempdir::TempDir::new("storm-cred-seal").unwrap();
        let (_, keys) = db(dir.path());
        let kind = seal_kind("secret");
        let sealed = keys.seal("cred_a", &kind, b"CANARY-seal").unwrap();
        assert_eq!(
            keys.open("cred_a", &kind, &sealed).unwrap().expose(),
            b"CANARY-seal"
        );
        assert!(
            keys.open("cred_b", &kind, &sealed).is_err(),
            "AAD id mismatch"
        );
        assert!(
            keys.open("cred_a", "provider", &sealed).is_err(),
            "AAD kind mismatch"
        );
        assert!(
            keys.open("cred_a", &seal_kind("ssh"), &sealed).is_err(),
            "AAD credential kind mismatch"
        );
        assert!(!sealed.ciphertext.windows(11).any(|w| w == b"CANARY-seal"));
    }

    #[test]
    fn fingerprints_are_keyed_and_the_key_is_persisted_sealed() {
        let dir = tempdir::TempDir::new("storm-cred-fp").unwrap();
        let (db, keys) = db(dir.path());
        let k1 = fingerprint_key(&db, &keys).unwrap();
        let k2 = fingerprint_key(&db, &keys).unwrap();
        assert_eq!(k1.0, k2.0, "stable across reads");
        let plain = blake3::hash(b"hunter2").to_hex()[..8].to_string();
        let keyed = fingerprint(&k1, b"hunter2");
        assert_ne!(keyed, plain, "not the unsalted hash");
        assert_eq!(keyed, fingerprint(&k2, b"hunter2"));
        assert_ne!(keyed, fingerprint(&FingerprintKey::for_test(), b"hunter2"));
        let stored = db.meta(FINGERPRINT_META).unwrap().unwrap();
        assert!(!stored.contains(&data_encoding::HEXLOWER.encode(&k1.0)));
        drop(db);
        let again = GatewayDb::open(&dir.path().join("gateway.db")).unwrap();
        let reloaded = crate::gateway::crypto::load_or_create(dir.path(), None).unwrap();
        assert_eq!(
            fingerprint_key(&again, &reloaded.keyring).unwrap().0,
            k1.0,
            "survives a restart"
        );
    }

    #[test]
    fn store_round_trip_scope_and_set_cascade() {
        let dir = tempdir::TempDir::new("storm-cred-store").unwrap();
        let (db, keys) = db(dir.path());
        let a = row(&keys, "cred_a", "A_TOKEN", Kind::Secret, "va");
        let b = row(&keys, "cred_b", "B_TOKEN", Kind::Secret, "vb");
        db.insert_user_credential(&a, &Scope::Global).unwrap();
        db.insert_user_credential(
            &b,
            &Scope::Hosts {
                hosts: vec!["h1".into(), "h2".into()],
            },
        )
        .unwrap();
        assert!(
            db.insert_user_credential(
                &row(&keys, "cred_c", "A_TOKEN", Kind::Secret, "x"),
                &Scope::Global
            )
            .is_err(),
            "unique name"
        );
        assert_eq!(db.user_credentials().unwrap().len(), 2);
        let got = db.user_credential("cred_b").unwrap().unwrap();
        assert_eq!(
            db.user_credential_scope(&got).unwrap(),
            Scope::Hosts {
                hosts: vec!["h1".into(), "h2".into()]
            }
        );

        assert!(
            db.put_credential_set("deploy", &["cred_a".into(), "cred_b".into()], "t")
                .unwrap()
        );
        assert_eq!(
            db.credential_set("deploy").unwrap().unwrap().members,
            vec!["cred_a", "cred_b"]
        );
        assert_eq!(db.sets_containing("cred_a").unwrap(), vec!["deploy"]);
        assert_eq!(
            db.delete_user_credential("cred_a").unwrap(),
            Some(vec!["deploy".into()])
        );
        assert_eq!(
            db.credential_set("deploy").unwrap().unwrap().members,
            vec!["cred_b"]
        );
        assert_eq!(
            db.delete_user_credential("cred_b").unwrap(),
            Some(vec!["deploy".into()])
        );
        assert!(
            db.credential_set("deploy").unwrap().is_none(),
            "an emptied set is deleted"
        );
        assert_eq!(db.delete_user_credential("cred_b").unwrap(), None);
        assert!(!db.put_credential_set("x", &[], "t").unwrap());
        assert!(!db.delete_credential_set("x").unwrap());
    }

    #[test]
    fn in_scope_filters_by_host_and_workspace_and_hides_unusable() {
        let dir = tempdir::TempDir::new("storm-cred-scope").unwrap();
        let (db, keys) = db(dir.path());
        let add = |id: &str, name: &str, scope: Scope| {
            let mut r = row(&keys, id, name, Kind::Secret, "v");
            r.scope_kind = scope.kind_str().into();
            db.insert_user_credential(&r, &scope).unwrap();
        };
        add("c1", "GLOBAL_ONE", Scope::Global);
        add(
            "c2",
            "ON_H1",
            Scope::Hosts {
                hosts: vec!["h1".into()],
            },
        );
        add(
            "c3",
            "IN_APP",
            Scope::Workspaces {
                workspaces: vec!["/w/app".into()],
            },
        );
        add("c4", "BROKEN", Scope::Global);
        db.mark_user_credential_needs_value("c4", "t").unwrap();
        let names = |host: &str, cwd: Option<&str>| -> Vec<String> {
            credentials_in_scope(&db, host, &[cwd])
                .unwrap()
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        assert_eq!(names("h1", None), vec!["GLOBAL_ONE", "ON_H1"]);
        assert_eq!(
            names("h2", Some("/w/app/src")),
            vec!["GLOBAL_ONE", "IN_APP"]
        );
        assert_eq!(names("h2", Some("/w/application")), vec!["GLOBAL_ONE"]);
        assert_eq!(names("h2", Some("/w/app/../x")), vec!["GLOBAL_ONE"]);

        db.put_credential_set("pair", &["c2".into(), "c3".into()], "t")
            .unwrap();
        let sets = sets_in_scope(&db, &credentials_in_scope(&db, "h1", &[None]).unwrap()).unwrap();
        assert_eq!(
            sets,
            vec![SetInScope {
                name: "pair".into(),
                members: vec!["ON_H1".into()]
            }]
        );
        assert!(
            sets_in_scope(&db, &credentials_in_scope(&db, "h9", &[None]).unwrap())
                .unwrap()
                .is_empty()
        );

        let removed = db.remove_user_credential_host("h1").unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(names("h1", None), vec!["GLOBAL_ONE"]);
    }

    #[test]
    fn a_lost_key_marks_rows_needs_value_at_boot_and_on_read() {
        let dir = tempdir::TempDir::new("storm-cred-lost").unwrap();
        let state = dir.path().join("state");
        let first = crate::gateway::Gateway::open(&state, "t1").unwrap();
        let r = row(&first.keys, "cred_a", "A_TOKEN", Kind::Secret, "v");
        first
            .store
            .lock()
            .unwrap()
            .insert_user_credential(&r, &Scope::Global)
            .unwrap();
        let key = first.keys.active_key_id().to_string();
        assert!(first.credentials_unreadable.lock().unwrap().is_empty());
        drop(first);
        std::fs::remove_file(crate::gateway::crypto::key_path(&state, &key)).unwrap();
        let again =
            crate::gateway::Gateway::open(&state, "t2").expect("a lost key is not a lockout");
        let got = again
            .store
            .lock()
            .unwrap()
            .user_credential("cred_a")
            .unwrap()
            .unwrap();
        assert_eq!(got.status, status::NEEDS_VALUE);
        assert_eq!(got.effective_status(&again.keys), status::NEEDS_VALUE);
        let un = again.credentials_unreadable.lock().unwrap().clone();
        assert_eq!(un.len(), 1);
        assert_eq!(un[0].name, "A_TOKEN");
        let mut active = got.clone();
        active.status = status::ACTIVE.into();
        assert_eq!(
            active.effective_status(&again.keys),
            status::NEEDS_VALUE,
            "key gone"
        );
    }

    #[test]
    fn use_hints_are_exact_and_gated_on_the_host() {
        assert_eq!(
            use_hint(Kind::Ssh, "K", true),
            "ssh/scp/git as usual — SSH_AUTH_SOCK is Storm's agent (agent forwarding (-A) is not supported)"
        );
        assert_eq!(
            use_hint(Kind::Http, "GH", true),
            "$STORM_CRED_GH is a base URL that adds the credential"
        );
        assert_eq!(
            use_hint(Kind::Secret, "GH", true),
            "storm-runtime secret run GH -- <cmd>; or place it on a host: storm-runtime secret place GH --ssh user@host:/path --as VAR"
        );
        assert_eq!(use_hint(Kind::Secret, "GH", false), NOT_AVAILABLE);
        assert_eq!(
            set_use_hint("s", true),
            "storm-runtime secret run --set s -- <cmd>"
        );
    }
}
