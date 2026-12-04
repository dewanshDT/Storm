//! Decision 165-6: the host tier of an agent's HTTP credentials. A host's
//! per-session loopback listener hands each request here; the server checks
//! the session, the scope and the credential's rules, attaches the token,
//! calls the upstream and sends the answer back with every value it used
//! taken out. The value never leaves the server. Every refusal is a
//! `credential_refused` row (at most one a minute for the same reason), and
//! a first call to an origin a `credential_used` row. Never a value, a
//! header, a body or a query.
//!
//! Wire with the host: the request is a `POST` whose own headers are the
//! host's. The agent's method is `x-storm-method`, its target (path and
//! query as sent) `x-storm-target`, and each of its headers
//! `x-storm-h-<name>`. A forwarded answer is `200` with `x-storm-status`, its
//! headers as `x-storm-h-<name>`, and the body; anything else is the
//! broker's own refusal, `{"error": code}`.

use std::cell::RefCell;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_util::StreamExt;

use super::credentials::{detail, now, record, session_in_scope};
use super::gateway_store;
use crate::api::Shared;
use crate::auth::hosts::Host;
use crate::gateway::credentials::{
    self as cred, AttachKind, Binding, HttpBinding, Kind, Row, event, status,
};
use crate::gateway::http_broker::{self as broker, Escape, Redactor};
use crate::gateway::provider::{Code, Secret};

pub const METHOD: &str = "x-storm-method";
pub const TARGET: &str = "x-storm-target";
pub const FORWARD: &str = "x-storm-h-";
pub const STATUS: &str = "x-storm-status";
pub use crate::ops::secret_host::IDENTITY_HEADER as IDENTITY;

/// What the host forwarded, with the agent's headers unwrapped.
pub struct Inbound {
    pub method: String,
    pub target: String,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    /// The host says it knows which session a connection is from; absent
    /// or anything else is not.
    pub verified: bool,
}

impl Inbound {
    pub fn parse(headers: &HeaderMap) -> Result<Self, Code> {
        let bad = || Code::bad_request("bad_request_body");
        let text = |name: &str| -> Result<String, Code> {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .ok_or_else(bad)
        };
        let mut forwarded = Vec::new();
        let mut bytes = 0;
        for (name, value) in headers {
            let Some(original) = name.as_str().strip_prefix(FORWARD) else {
                continue;
            };
            bytes += original.len() + value.len();
            if forwarded.len() >= broker::MAX_HEADERS || bytes > broker::MAX_HEADER_BYTES {
                return Err(Code::new(
                    StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                    "headers_too_large",
                ));
            }
            let original = HeaderName::from_bytes(original.as_bytes()).map_err(|_| bad())?;
            forwarded.push((original, value.clone()));
        }
        Ok(Self {
            method: text(METHOD)?,
            target: text(TARGET)?,
            headers: forwarded,
            verified: headers.get(IDENTITY).and_then(|v| v.to_str().ok()) == Some("verified"),
        })
    }
}

/// Tells the agent manager which HTTP credentials a session has in scope,
/// for the `start` it sends: the rule forwarding applies.
pub fn wire_scope(state: &Shared) {
    let weak = std::sync::Arc::downgrade(state);
    state
        .agent
        .set_http_scope(std::sync::Arc::new(move |session, host| {
            let Some(state) = weak.upgrade() else {
                return Vec::new();
            };
            in_scope_http(&state, host, session)
                .map(|rows| rows.into_iter().map(|r| r.name).collect())
                .unwrap_or_default()
        }));
}

/// What a `start` may name, from the host's own report of its identity (a
/// request carries it as `x-storm-identity`): only a host that checks who
/// connects, or runs each session as its own identity, can is a workspace-scoped credential told
/// apart from another session's on the same host.
fn identity_ok(state: &Shared, host_id: &str) -> bool {
    state.agent.host_verified(host_id) || state.agent.host_isolated(host_id)
}

/// The active http credentials in scope for the session, by the one scope
/// check every host-side feature shares, narrowed by the host's identity.
pub(crate) fn in_scope_http(
    state: &Shared,
    host_id: &str,
    session_id: &str,
) -> anyhow::Result<Vec<Row>> {
    Ok(scoped(state, host_id, session_id, identity_ok(state, host_id))?.rows)
}

struct Scoped {
    rows: Vec<Row>,
    /// Http credentials in scope but for the host's identity.
    unverified: Vec<String>,
}

fn scoped(
    state: &Shared,
    host_id: &str,
    session_id: &str,
    trusted: bool,
) -> anyhow::Result<Scoped> {
    let caps = state.agent.host_live(host_id).capabilities;
    let (found, _) = session_in_scope(state, session_id, host_id, caps.as_ref())?;
    let mut rows = Vec::new();
    let mut unverified = Vec::new();
    for row in gateway_store(state).user_credentials()? {
        let named = found
            .iter()
            .any(|c| c.kind == Kind::Http && c.name == row.name);
        if row.kind() != Some(Kind::Http)
            || !named
            || row.effective_status(&state.gateway.keys) != status::ACTIVE
        {
            continue;
        }
        if !trusted && row.scope_kind == "workspaces" {
            unverified.push(row.name);
        } else {
            rows.push(row);
        }
    }
    Ok(Scoped { rows, unverified })
}

#[derive(serde::Deserialize)]
struct Stored {
    token: Option<Secret>,
    username: Option<Secret>,
    password: Option<Secret>,
}

enum Value {
    Token(Secret),
    Basic { username: Secret, password: Secret },
}

fn open(state: &Shared, row: &Row) -> Option<Value> {
    let plain = state
        .gateway
        .keys
        .open(&row.id, &cred::seal_kind(&row.kind), &row.sealed)
        .ok()?;
    let stored: Stored = serde_json::from_slice(plain.expose()).ok()?;
    match stored {
        Stored {
            token: Some(t),
            username: None,
            password: None,
        } => Some(Value::Token(t)),
        Stored {
            token: None,
            username: Some(username),
            password: Some(password),
        } => Some(Value::Basic { username, password }),
        _ => None,
    }
}

struct Ctx<'a> {
    state: &'a Shared,
    host: &'a Host,
    session: &'a str,
    owner: &'a str,
}

impl Ctx<'_> {
    async fn refuse(
        &self,
        row: Option<&Row>,
        name: &str,
        reason: &'static str,
        status: StatusCode,
    ) -> Code {
        let id = row.map_or("", |r| r.id.as_str());
        let first = self
            .state
            .gateway
            .http_ledger
            .lock()
            .unwrap()
            .refusal_is_new(self.session, id, reason);
        if first {
            let mut d = match row {
                Some(r) => detail(r),
                None => serde_json::json!({"name": name, "kind": "http"}),
            };
            d["session"] = self.session.into();
            d["host"] = self.host.id.clone().into();
            d["reason"] = reason.into();
            let auth_db = self.state.auth_db.lock().await;
            record(&auth_db, event::REFUSED, Some(self.owner), &now(), d);
        }
        Code::new(status, reason)
    }
}

impl Ctx<'_> {
    async fn deny(&self, row: Option<&Row>, name: &str, reason: &'static str) -> Code {
        self.refuse(row, name, reason, refusal_status(reason)).await
    }
}

fn is_authorization(name: &str) -> bool {
    name == "authorization"
}

/// What substituting `{{cred:NAME}}` into a request needs to decide. A
/// credential is replaced only when its owner opted it in, the request is
/// one its own rules allow, to a URL under one of its own base URLs.
struct Substituter<'a> {
    state: &'a Shared,
    session: &'a str,
    eligible: &'a [Row],
    origin: &'a str,
    method: &'a str,
    dest: &'a url::Url,
    used: RefCell<Vec<(String, Secret)>>,
    /// The credentials substituted, to be audited as used.
    others: RefCell<Vec<Row>>,
}

impl Substituter<'_> {
    fn value_of(&self, name: &str) -> Result<String, &'static str> {
        let denied = "substitution_denied";
        let row = self
            .eligible
            .iter()
            .find(|r| r.name == name)
            .ok_or(denied)?;
        let Binding::Http(binding) = row.binding() else {
            return Err(denied);
        };
        let relative = binding
            .base_urls
            .iter()
            .filter(|u| broker::origin(u).as_deref() == Some(self.origin))
            .find_map(|u| broker::relative_segments(u, self.dest));
        let Some(relative) = relative else {
            return Err(denied);
        };
        if !binding.substitution
            || !broker::rules_allow(binding.rules.as_ref(), self.method, &relative)
        {
            return Err(denied);
        }
        let counted = self.others.borrow().iter().any(|o| o.id == row.id);
        if !counted {
            let allowed = self
                .state
                .gateway
                .http_ledger
                .lock()
                .unwrap()
                .request_allowed(self.session, &row.id, broker::REQUESTS_PER_MINUTE);
            if !allowed {
                return Err("rate_limited");
            }
        }
        match open(self.state, row) {
            Some(Value::Token(t)) => {
                let text = t.expose().to_string();
                self.used.borrow_mut().push((name.to_string(), t));
                if !counted {
                    self.others.borrow_mut().push(row.clone());
                }
                Ok(text)
            }
            _ => Err(denied),
        }
    }
}

fn limited(body: Body, limit: u64) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> {
    futures_util::stream::unfold(
        (body.into_data_stream(), 0u64),
        move |(mut s, seen)| async move {
            let next = s.next().await?;
            Some(match next {
                Ok(chunk) => {
                    let seen = seen + chunk.len() as u64;
                    if seen > limit {
                        (Err(std::io::Error::other("too large")), (s, u64::MAX / 2))
                    } else {
                        (Ok(chunk), (s, seen))
                    }
                }
                Err(e) => (Err(std::io::Error::other(e)), (s, seen)),
            })
        },
    )
}

async fn text_body(
    body: Body,
    declared: Option<u64>,
) -> Result<Result<Vec<u8>, reqwest::Body>, Code> {
    let too_big = || Code::new(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large");
    let mut stream = Box::pin(limited(body, broker::MAX_REQUEST_BODY));
    let mut held: Vec<u8> = Vec::new();
    let mut first_rest: Option<Bytes> = None;
    if declared.is_none_or(|n| n <= broker::MAX_SUBSTITUTED_BODY as u64) {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| too_big())?;
            if held.len() + chunk.len() > broker::MAX_SUBSTITUTED_BODY {
                first_rest = Some(chunk);
                break;
            }
            held.extend_from_slice(&chunk);
        }
        if first_rest.is_none() {
            return Ok(Ok(held));
        }
    }
    let head = futures_util::stream::iter(
        std::iter::once(Bytes::from(held))
            .chain(first_rest)
            .map(Ok::<_, std::io::Error>),
    );
    Ok(Err(reqwest::Body::wrap_stream(head.chain(stream))))
}

fn refusal_status(reason: &'static str) -> StatusCode {
    match reason {
        "out_of_scope" | "unreadable" | "unusable" => StatusCode::NOT_FOUND,
        "not_running" => StatusCode::CONFLICT,
        "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
        _ => StatusCode::FORBIDDEN,
    }
}

/// `POST /v1/runtime/sessions/{id}/credentials/http/{name}`.
pub async fn forward(
    state: &Shared,
    host: &Host,
    session_id: &str,
    name: &str,
    inbound: Inbound,
    body: Body,
) -> Result<Response, Code> {
    if !cred::valid_name(name) {
        return Err(Code::bad_request("bad_name"));
    }
    let session = match state.agent.get(session_id) {
        Ok(r) if r.host_id == host.id => r,
        _ => return Err(cred::not_found()),
    };
    let ctx = Ctx {
        state,
        host,
        session: session_id,
        owner: &session.owner_user_id,
    };
    if session.status != "running" {
        return Err(ctx.deny(None, name, "not_running").await);
    }
    let named = gateway_store(state)
        .user_credential_by_name(name)
        .map_err(Code::internal)?;
    let Some(row) = named.filter(|r| r.kind() == Some(Kind::Http)) else {
        return Err(ctx.deny(None, name, "out_of_scope").await);
    };
    let scope = scoped(
        state,
        &host.id,
        session_id,
        inbound.verified && identity_ok(state, &host.id),
    )
    .map_err(Code::internal)?;
    if scope.unverified.contains(&row.name) {
        return Err(ctx.deny(Some(&row), name, "identity_unverified").await);
    }
    if !scope.rows.iter().any(|r| r.id == row.id) {
        return Err(ctx.deny(Some(&row), name, "out_of_scope").await);
    }
    let Binding::Http(HttpBinding {
        base_urls,
        attach,
        rules,
        ..
    }) = row.binding()
    else {
        return Err(Code::internal("an http credential without its binding"));
    };
    let Some(base) = base_urls.first() else {
        return Err(Code::internal("an http credential without a base URL"));
    };
    let valid =
        crate::gateway::connections::validate_url(base, state.gateway.allow_http_upstreams());
    let Some(origin) = valid.ok().and_then(|()| broker::origin(base)) else {
        return Err(ctx.deny(Some(&row), name, "bad_url").await);
    };

    let method = inbound.method.to_ascii_uppercase();
    if !broker::known_method(&method) {
        return Err(Code::bad_request("bad_method"));
    }
    let target = match broker::parse_target(&inbound.target) {
        Ok(t) => t,
        Err(code) => return Err(Code::bad_request(code)),
    };
    if !broker::rules_allow(rules.as_ref(), &method, &target.segments) {
        return Err(ctx.deny(Some(&row), name, "rule_denied").await);
    }
    let allowed = state.gateway.http_ledger.lock().unwrap().request_allowed(
        session_id,
        &row.id,
        broker::REQUESTS_PER_MINUTE,
    );
    if !allowed {
        return Err(ctx.deny(Some(&row), name, "rate_limited").await);
    }
    let Some(value) = open(state, &row) else {
        let _ = gateway_store(state).mark_user_credential_needs_value(&row.id, &now());
        return Err(ctx.deny(Some(&row), name, "unreadable").await);
    };
    let basic = matches!(value, Value::Basic { .. });
    if basic != (attach.kind == AttachKind::Basic) {
        return Err(ctx.deny(Some(&row), name, "unusable").await);
    }

    let Ok(dest) = broker::upstream_url(base, &target, None) else {
        return Err(ctx.deny(Some(&row), name, "bad_url").await);
    };
    let subs = Substituter {
        state,
        session: session_id,
        eligible: &scope.rows,
        origin: &origin,
        method: &method,
        dest: &dest,
        used: RefCell::new(Vec::new()),
        others: RefCell::new(Vec::new()),
    };
    let mut headers = reqwest::header::HeaderMap::new();
    let mut content_type: Option<String> = None;
    let mut declared: Option<u64> = None;
    let attach_header = attach.name.as_deref().map(str::to_ascii_lowercase);
    for (hname, hvalue) in &inbound.headers {
        let n = hname.as_str();
        if broker::is_hop_by_hop(n)
            || matches!(n, "host" | "accept-encoding" | "expect")
            || (is_authorization(n)
                && matches!(attach.kind, AttachKind::Bearer | AttachKind::Basic))
            || (attach.kind == AttachKind::Header && attach_header.as_deref() == Some(n))
        {
            continue;
        }
        if n == "content-length" {
            declared = hvalue.to_str().ok().and_then(|v| v.parse().ok());
            continue;
        }
        let mut hvalue = hvalue.clone();
        if let Ok(text) = hvalue.to_str()
            && text.contains("{{cred:")
        {
            let replaced = broker::substitute(text, Escape::Plain, |n| subs.value_of(n));
            match replaced {
                Ok(Some(r)) => {
                    let mut v = HeaderValue::from_str(&r)
                        .map_err(|_| Code::bad_request("bad_request_body"))?;
                    v.set_sensitive(true);
                    hvalue = v;
                }
                Ok(None) => {}
                Err(code) => return Err(ctx.deny(Some(&row), name, code).await),
            }
        }
        if n == "content-type" {
            content_type = hvalue.to_str().ok().map(str::to_string);
        }
        headers.append(hname.clone(), hvalue);
    }
    headers.insert(
        reqwest::header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    let mut query = target.query.clone();
    let mut attached: Vec<(String, Vec<u8>)> = Vec::new();
    match (&attach.kind, &value) {
        (AttachKind::Bearer, Value::Token(t)) => {
            let mut v = HeaderValue::from_str(&format!("Bearer {}", t.expose()))
                .map_err(|_| Code::internal("an unusable token"))?;
            v.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, v);
            attached.push((row.name.clone(), t.expose().as_bytes().to_vec()));
        }
        (AttachKind::Basic, Value::Basic { username, password }) => {
            let pair = format!("{}:{}", username.expose(), password.expose());
            let mut v = HeaderValue::from_str(&format!(
                "Basic {}",
                data_encoding::BASE64.encode(pair.as_bytes())
            ))
            .map_err(|_| Code::internal("an unusable login"))?;
            v.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, v);
            attached.push((row.name.clone(), password.expose().as_bytes().to_vec()));
            attached.push((row.name.clone(), pair.into_bytes()));
            if username.expose().len() >= 8 {
                attached.push((row.name.clone(), username.expose().as_bytes().to_vec()));
            }
        }
        (AttachKind::Header, Value::Token(t)) => {
            let header = attach
                .name
                .as_deref()
                .and_then(|n| HeaderName::from_bytes(n.as_bytes()).ok())
                .ok_or_else(|| Code::internal("an http credential without its header"))?;
            let mut v = HeaderValue::from_str(t.expose())
                .map_err(|_| Code::internal("an unusable token"))?;
            v.set_sensitive(true);
            headers.insert(header, v);
            attached.push((row.name.clone(), t.expose().as_bytes().to_vec()));
        }
        (AttachKind::Query, Value::Token(t)) => {
            let param = attach.name.as_deref().unwrap_or_default();
            query = Some(broker::query_with(query.as_deref(), param, t.expose()));
            attached.push((row.name.clone(), t.expose().as_bytes().to_vec()));
        }
        _ => return Err(ctx.deny(Some(&row), name, "unusable").await),
    }
    let Ok(url) = broker::upstream_url(base, &target, query.as_deref()) else {
        return Err(ctx.deny(Some(&row), name, "bad_url").await);
    };

    let has_body = !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS") || declared.is_some();
    let request_body = if has_body {
        if declared.is_some_and(|n| n > broker::MAX_REQUEST_BODY) {
            return Err(Code::new(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large"));
        }
        if broker::is_text(content_type.as_deref()) {
            match text_body(body, declared).await? {
                Ok(buffered) => {
                    let replaced = std::str::from_utf8(&buffered).ok().and_then(|text| {
                        broker::substitute(text, broker::escape_for(content_type.as_deref()), |n| {
                            subs.value_of(n)
                        })
                        .transpose()
                    });
                    match replaced {
                        Some(Err(code)) => return Err(ctx.deny(Some(&row), name, code).await),
                        Some(Ok(text)) => Some(reqwest::Body::from(text)),
                        None => Some(reqwest::Body::from(buffered)),
                    }
                }
                Err(streamed) => {
                    if let Some(n) = declared {
                        headers.insert(reqwest::header::CONTENT_LENGTH, n.into());
                    }
                    Some(streamed)
                }
            }
        } else {
            if let Some(n) = declared {
                headers.insert(reqwest::header::CONTENT_LENGTH, n.into());
            }
            Some(reqwest::Body::wrap_stream(limited(
                body,
                broker::MAX_REQUEST_BODY,
            )))
        }
    } else {
        None
    };

    let mut used_values = attached;
    used_values.extend(
        subs.used
            .borrow()
            .iter()
            .map(|(n, v)| (n.clone(), v.expose().as_bytes().to_vec())),
    );
    let first = state
        .gateway
        .http_ledger
        .lock()
        .unwrap()
        .use_is_new(session_id, &row.id, &origin);
    if first {
        let mut d = detail(&row);
        d["session"] = session_id.into();
        d["host"] = host.id.clone().into();
        d["destination"] = origin.clone().into();
        let auth_db = state.auth_db.lock().await;
        record(
            &auth_db,
            event::USED,
            Some(&session.owner_user_id),
            &now(),
            d,
        );
    }

    let others: Vec<Row> = subs.others.borrow().clone();
    for other in &others {
        let first = state
            .gateway
            .http_ledger
            .lock()
            .unwrap()
            .use_is_new(session_id, &other.id, &origin);
        if first {
            let mut d = detail(other);
            d["session"] = session_id.into();
            d["host"] = host.id.clone().into();
            d["destination"] = origin.clone().into();
            d["via"] = row.name.clone().into();
            let auth_db = state.auth_db.lock().await;
            record(
                &auth_db,
                event::USED,
                Some(&session.owner_user_id),
                &now(),
                d,
            );
        }
    }

    let reqwest_method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| Code::bad_request("bad_method"))?;
    let mut request = crate::gateway::upstream::http_client()
        .request(reqwest_method, url)
        .headers(headers)
        .timeout(broker::TOTAL_TIMEOUT);
    if let Some(b) = request_body {
        request = request.body(b);
    }
    let upstream = match request.send().await {
        Ok(r) => r,
        Err(e) => {
            let reason = if e.is_timeout() {
                "upstream_timeout"
            } else {
                "upstream_unreachable"
            };
            let code = if e.is_timeout() {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            return Err(ctx.refuse(Some(&row), name, reason, code).await);
        }
    };
    match answer(upstream, &used_values) {
        Ok(response) => Ok(response),
        Err(reason) => Err(ctx
            .refuse(Some(&row), name, reason, StatusCode::BAD_GATEWAY)
            .await),
    }
}

/// The upstream's answer for the host, every value used taken out.
///
/// Every body is redacted, whatever its type, because a value the upstream
/// repeats is readable in any of them. A body in an encoding this server
/// cannot read through is refused instead. What the upstream itself returns
/// (a `Set-Cookie`, an OAuth token it issues for the credential) is not a
/// value the broker used, and reaches the agent: it is as good as the
/// credential, for as long as it lives.
fn answer(
    upstream: reqwest::Response,
    used: &[(String, Vec<u8>)],
) -> Result<Response, &'static str> {
    let redactor = std::sync::Arc::new(Redactor::new(
        &used
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_slice()))
            .collect::<Vec<_>>(),
    ));
    let plain_encoding = upstream
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_none_or(|v| v.as_bytes().eq_ignore_ascii_case(b"identity"));
    if !plain_encoding {
        return Err("encoded_response");
    }
    let redact_body = !redactor.is_empty();
    let mut response = Response::builder().status(StatusCode::OK);
    let out = response.headers_mut().expect("a fresh builder");
    out.insert(
        HeaderName::from_static(STATUS),
        HeaderValue::from(upstream.status().as_u16()),
    );
    for (name, value) in upstream.headers() {
        let n = name.as_str();
        if broker::is_hop_by_hop(n) || (redact_body && n == "content-length") {
            continue;
        }
        let Ok(prefixed) = HeaderName::from_bytes(format!("{FORWARD}{n}").as_bytes()) else {
            continue;
        };
        let value = if redactor.is_empty() {
            value.clone()
        } else {
            match HeaderValue::from_bytes(&redactor.redact(value.as_bytes())) {
                Ok(v) => v,
                Err(_) => continue,
            }
        };
        out.append(prefixed, value);
    }
    let counted = futures_util::stream::unfold(
        (upstream.bytes_stream(), 0u64, false),
        |(mut stream, seen, done)| async move {
            if done {
                return None;
            }
            match stream.next().await? {
                Ok(chunk) => {
                    let seen = seen + chunk.len() as u64;
                    if seen > broker::MAX_RESPONSE_BODY {
                        return Some((
                            Err(std::io::Error::other("too large")),
                            (stream, seen, true),
                        ));
                    }
                    Some((Ok(chunk), (stream, seen, false)))
                }
                Err(_) => Some((Err(std::io::Error::other("upstream")), (stream, seen, true))),
            }
        },
    );
    let body: std::pin::Pin<Box<dyn futures_util::Stream<Item = std::io::Result<Bytes>> + Send>> =
        if redact_body {
            Box::pin(redacted(Box::pin(counted), redactor))
        } else {
            Box::pin(counted)
        };
    Ok(response
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

/// Chunks with the values taken out, holding back only what could be the
/// start of one.
fn redacted(
    inner: std::pin::Pin<Box<dyn futures_util::Stream<Item = std::io::Result<Bytes>> + Send>>,
    redactor: std::sync::Arc<Redactor>,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send {
    futures_util::stream::unfold(
        (inner, redactor, Vec::<u8>::new(), false),
        |(mut inner, redactor, mut carry, finished)| async move {
            if finished {
                return None;
            }
            loop {
                match inner.next().await {
                    Some(Ok(chunk)) => {
                        let out = redactor.push_chunk(&mut carry, &chunk);
                        if out.is_empty() {
                            continue;
                        }
                        return Some((Ok(Bytes::from(out)), (inner, redactor, carry, false)));
                    }
                    Some(Err(e)) => return Some((Err(e), (inner, redactor, carry, true))),
                    None => {
                        let out = redactor.finish_chunk(&mut carry);
                        return (!out.is_empty())
                            .then(|| (Ok(Bytes::from(out)), (inner, redactor, carry, true)));
                    }
                }
            }
        },
    )
}
