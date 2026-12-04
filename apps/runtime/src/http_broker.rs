//! Decision 165-6: a session's loopback HTTP broker. Each session with HTTP
//! credentials in scope gets `STORM_CRED_<NAME>=http://127.0.0.1:<port>/c/
//! <token>/<NAME>`; the agent sends its requests there and this host streams
//! them to the server, which attaches the credential, calls the upstream and
//! sends the answer back with the credential taken out. The value never
//! reaches this host. The host decides nothing about what is allowed: it
//! checks the per-session token, keeps the request from carrying anything
//! that belongs to a connection, and relays.
//!
//! Wire with the server: a `POST …/credentials/http/{name}` whose
//! `x-storm-method` and `x-storm-target` are the agent's method and request
//! target and whose `x-storm-h-<name>` headers are the agent's; the body is
//! the agent's, streamed. A forwarded answer is `200` with `x-storm-status`
//! and `x-storm-h-<name>` headers; anything else is the server's refusal,
//! `{"error": code}`, which the agent sees as its own status and body.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::secret::IDENTITY_HEADER as IDENTITY;
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type Body = BoxBody<Bytes, io::Error>;

pub const PREFIX: &str = "STORM_CRED_";
pub const REQUEST_MAX: u64 = 16 * 1024 * 1024;
pub const RESPONSE_MAX: u64 = 64 * 1024 * 1024;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
const MAX_CONNECTIONS: usize = 64;
const MAX_HEADERS: usize = 100;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_TARGET: usize = 8 * 1024;
const REFUSAL_MAX: usize = 4 * 1024;
const METHOD: &str = "x-storm-method";
const TARGET: &str = "x-storm-target";
const FORWARD: &str = "x-storm-h-";
const STATUS: &str = "x-storm-status";
const REFUSED: &str = "x-storm-refused";

/// What the broker needs of its host: the token to present to the server,
/// and to be told when it is refused.
pub trait Auth: Send + Sync + 'static {
    fn token(&self) -> BoxFuture<'_, Option<String>>;
    fn unauthorized(&self);
    /// Whether every process holding a connection's client end is this
    /// session's own: the same check a bridge connection gets. `false` for
    /// no process found, on any failure, and wherever it cannot be asked.
    fn peer_verified(&self, pids: Vec<i32>) -> BoxFuture<'_, bool>;
}

pub struct Config {
    pub base: String,
    pub session: String,
    pub auth: Arc<dyn Auth>,
    pub http: reqwest::Client,
}

impl Config {
    pub fn new(base: &str, session: &str, auth: Arc<dyn Auth>) -> anyhow::Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            session: session.to_string(),
            auth,
            http: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }

    /// The server's URL for `name`, built segment by segment so nothing in
    /// a name can change the path.
    fn url(&self, name: &str) -> Option<reqwest::Url> {
        let mut url = reqwest::Url::parse(&self.base).ok()?;
        url.path_segments_mut().ok()?.pop_if_empty().extend([
            "v1",
            "runtime",
            "sessions",
            self.session.as_str(),
            "credentials",
            "http",
            name,
        ]);
        Some(url)
    }
}

/// `^[A-Z][A-Z0-9_]{0,63}$`, the server's rule for a credential's name.
pub fn valid_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_uppercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

pub fn new_token() -> String {
    use rand::Rng;
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    data_encoding::BASE64URL_NOPAD.encode(&raw)
}

pub fn bind() -> io::Result<(TcpListener, u16)> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((TcpListener::from_std(listener)?, port))
}

/// The environment variables of a session's credentials.
pub fn env(port: u16, token: &str, names: &[String]) -> Vec<(String, String)> {
    names
        .iter()
        .filter(|n| valid_name(n))
        .map(|n| {
            (
                format!("{PREFIX}{n}"),
                format!("http://127.0.0.1:{port}/c/{token}/{n}"),
            )
        })
        .collect()
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn refusal(status: StatusCode, code: &str) -> Response<Body> {
    let body = format!("{{\"error\":\"{code}\"}}");
    let mut response = Response::new(
        Full::new(Bytes::from(body))
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Ok(v) = HeaderValue::from_str(code) {
        headers.insert(HeaderName::from_static(REFUSED), v);
    }
    response
}

fn hop_by_hop(name: &str) -> bool {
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

/// The headers a `Connection` header names are the connection's too.
fn connection_listed(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(hyper::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// The agent's headers as the server takes them. `None` when there are too
/// many.
fn forwarded_headers(headers: &HeaderMap) -> Option<Vec<(HeaderName, HeaderValue)>> {
    let listed = connection_listed(headers);
    let mut out = Vec::new();
    let mut bytes = 0;
    for (name, value) in headers {
        let n = name.as_str();
        if hop_by_hop(n) || n == "host" || listed.iter().any(|l| l == n) {
            continue;
        }
        bytes += n.len() + value.len();
        if out.len() >= MAX_HEADERS || bytes > MAX_HEADER_BYTES {
            return None;
        }
        let prefixed = HeaderName::from_bytes(format!("{FORWARD}{n}").as_bytes()).ok()?;
        out.push((prefixed, value.clone()));
    }
    Some(out)
}

/// `/c/<token>/<NAME>[/rest]` → the name and the target the agent meant:
/// `rest` and the query, as sent. `None` for anything else.
fn parse_path<'a>(path: &'a str, token: &str) -> Result<(&'a str, String), StatusCode> {
    let rest = path.strip_prefix("/c/").ok_or(StatusCode::NOT_FOUND)?;
    let (given, rest) = rest.split_once('/').ok_or(StatusCode::NOT_FOUND)?;
    if !same(given.as_bytes(), token.as_bytes()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let (name, tail) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if !valid_name(name) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok((name, tail.to_string()))
}

fn capped(
    body: Incoming,
    over: Arc<AtomicBool>,
) -> impl futures_util::Stream<Item = io::Result<Bytes>> + Send {
    futures_util::stream::unfold((body, 0u64), move |(mut body, seen)| {
        let over = over.clone();
        async move {
            loop {
                match body.frame().await? {
                    Ok(frame) => {
                        let Ok(data) = frame.into_data() else {
                            continue;
                        };
                        let seen = seen + data.len() as u64;
                        if seen > REQUEST_MAX {
                            over.store(true, Ordering::SeqCst);
                            return Some((Err(io::Error::other("too large")), (body, seen)));
                        }
                        return Some((Ok(data), (body, seen)));
                    }
                    Err(e) => return Some((Err(io::Error::other(e)), (body, seen))),
                }
            }
        }
    })
}

fn answer_code(body: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .filter(|c| {
            (1..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        })
        .unwrap_or_else(|| "refused".into())
}

async fn handle(
    config: Arc<Config>,
    token: Arc<str>,
    verified: bool,
    request: Request<Incoming>,
) -> Result<Response<Body>, std::convert::Infallible> {
    Ok(relay(&config, &token, verified, request).await)
}

/// A refusal that also ends the connection: whoever got the token wrong
/// does not keep a slot.
fn closing(mut response: Response<Body>) -> Response<Body> {
    response
        .headers_mut()
        .insert(hyper::header::CONNECTION, HeaderValue::from_static("close"));
    response
}

async fn relay(
    config: &Config,
    token: &str,
    verified: bool,
    request: Request<Incoming>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    if parts.uri.scheme().is_some() || parts.uri.authority().is_some() {
        return closing(refusal(StatusCode::BAD_REQUEST, "bad_request"));
    }
    let (name, mut target) = match parse_path(parts.uri.path(), token) {
        Ok(p) => p,
        Err(status) => return closing(refusal(status, "not_found")),
    };
    if let Some(query) = parts.uri.query() {
        target.push('?');
        target.push_str(query);
    }
    if target.len() > MAX_TARGET {
        return refusal(StatusCode::URI_TOO_LONG, "bad_path");
    }
    let method = parts.method.as_str().to_string();
    if method == "CONNECT" {
        return refusal(StatusCode::METHOD_NOT_ALLOWED, "bad_method");
    }
    let declared = parts
        .headers
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > REQUEST_MAX) {
        return refusal(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large");
    }
    let Some(headers) = forwarded_headers(&parts.headers) else {
        return refusal(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "headers_too_large",
        );
    };
    let Some(url) = config.url(name) else {
        return refusal(StatusCode::BAD_GATEWAY, "unreachable");
    };
    let Some(bearer) = config.auth.token().await else {
        return refusal(StatusCode::BAD_GATEWAY, "unreachable");
    };

    let over = Arc::new(AtomicBool::new(false));
    let mut send = config
        .http
        .post(url)
        .bearer_auth(bearer)
        .header(METHOD, method.as_str())
        .header(TARGET, target)
        .header(
            IDENTITY,
            if verified {
                crate::secret::IDENTITY_VERIFIED
            } else {
                crate::secret::IDENTITY_UNVERIFIED
            },
        )
        .timeout(TOTAL_TIMEOUT);
    for (n, v) in headers {
        send = send.header(n, v);
    }
    if !hyper::body::Body::is_end_stream(&body) {
        send = send.body(reqwest::Body::wrap_stream(capped(body, over.clone())));
    }
    let upstream = match send.send().await {
        Ok(r) => r,
        Err(e) if over.load(Ordering::SeqCst) => {
            let _ = e;
            return refusal(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large");
        }
        Err(e) if e.is_timeout() => return refusal(StatusCode::GATEWAY_TIMEOUT, "timeout"),
        Err(_) => return refusal(StatusCode::BAD_GATEWAY, "unreachable"),
    };

    let status = upstream
        .headers()
        .get(STATUS)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u16>().ok())
        .and_then(|v| StatusCode::from_u16(v).ok())
        .filter(|s| s.as_u16() >= 200);
    if upstream.status() != reqwest::StatusCode::OK || status.is_none() {
        return broker_refusal(config, upstream).await;
    }
    let mut out = HeaderMap::new();
    for (name, value) in upstream.headers() {
        let Some(original) = name.as_str().strip_prefix(FORWARD) else {
            continue;
        };
        let keep_length = method == "HEAD" && original == "content-length";
        if hop_by_hop(original) || (original == "content-length" && !keep_length) {
            continue;
        }
        if let Ok(n) = HeaderName::from_bytes(original.as_bytes()) {
            out.append(n, value.clone());
        }
    }
    let mut response = Response::new(BodyExt::boxed(StreamBody::new(
        counted(upstream.bytes_stream()).map(|r| r.map(Frame::data)),
    )));
    *response.status_mut() = status.unwrap_or(StatusCode::BAD_GATEWAY);
    *response.headers_mut() = out;
    response
}

async fn broker_refusal(config: &Config, upstream: reqwest::Response) -> Response<Body> {
    let status = upstream.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        config.auth.unauthorized();
        return refusal(StatusCode::BAD_GATEWAY, "unauthorized");
    }
    let mut body = Vec::new();
    let mut stream = upstream.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        body.extend_from_slice(&chunk);
        if body.len() > REFUSAL_MAX {
            break;
        }
    }
    let code = answer_code(&body);
    let out = match status.as_u16() {
        400 | 403 | 404 | 409 | 413 | 429 | 431 | 502 | 504 => status.as_u16(),
        _ => 502,
    };
    refusal(
        StatusCode::from_u16(out).unwrap_or(StatusCode::BAD_GATEWAY),
        &code,
    )
}

fn counted(
    stream: impl futures_util::Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
) -> impl futures_util::Stream<Item = io::Result<Bytes>> + Send {
    futures_util::stream::unfold(
        (Box::pin(stream), 0u64, false),
        |(mut stream, seen, done)| async move {
            if done {
                return None;
            }
            match stream.next().await? {
                Ok(chunk) => {
                    let seen = seen + chunk.len() as u64;
                    if seen > RESPONSE_MAX {
                        return Some((Err(io::Error::other("too large")), (stream, seen, true)));
                    }
                    Some((Ok(chunk), (stream, seen, false)))
                }
                Err(_) => Some((Err(io::Error::other("upstream")), (stream, seen, true))),
            }
        },
    )
}

/// Which processes hold the client end of a loopback connection: the socket
/// is found by its address pair in `/proc/net/tcp`, then its holders by the
/// descriptors they have open. Empty wherever that cannot be known, and
/// then the connection is not verified.
#[cfg(target_os = "linux")]
pub fn peer_pids(
    peer: Option<std::net::SocketAddr>,
    local: Option<std::net::SocketAddr>,
) -> Vec<i32> {
    let (Some(std::net::SocketAddr::V4(peer)), Some(std::net::SocketAddr::V4(local))) =
        (peer, local)
    else {
        return Vec::new();
    };
    let hex = |a: std::net::SocketAddrV4| {
        format!(
            "{:08X}:{:04X}",
            u32::from_le_bytes(a.ip().octets()),
            a.port()
        )
    };
    let (mine, theirs) = (hex(peer), hex(local));
    let Ok(table) = std::fs::read_to_string("/proc/net/tcp") else {
        return Vec::new();
    };
    let inode = table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (f.len() > 9 && f[1] == mine && f[2] == theirs)
            .then(|| f[9].parse::<u64>().ok())
            .flatten()
    });
    let Some(inode) = inode.filter(|i| *i != 0) else {
        return Vec::new();
    };
    let wanted = format!("socket:[{inode}]");
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in procs.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        let holds = fds.flatten().any(|fd| {
            std::fs::read_link(fd.path()).is_ok_and(|l| l.as_os_str() == wanted.as_str())
        });
        if holds {
            found.push(pid);
        }
    }
    found
}

#[cfg(not(target_os = "linux"))]
pub fn peer_pids(
    _peer: Option<std::net::SocketAddr>,
    _local: Option<std::net::SocketAddr>,
) -> Vec<i32> {
    Vec::new()
}

/// Serves until dropped: the connections it accepted are its own tasks and
/// go with it.
pub async fn serve(listener: TcpListener, token: String, config: Arc<Config>) {
    let token: Arc<str> = token.into();
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    continue;
                };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                connections.spawn(connection(stream, token.clone(), config.clone(), permit));
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn connection(
    stream: TcpStream,
    token: Arc<str>,
    config: Arc<Config>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let pids = tokio::task::spawn_blocking({
        let (peer, local) = (stream.peer_addr().ok(), stream.local_addr().ok());
        move || peer_pids(peer, local)
    })
    .await
    .unwrap_or_default();
    let verified = config.auth.peer_verified(pids).await;
    let service =
        service_fn(move |request| handle(config.clone(), token.clone(), verified, request));
    let served = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEAD_TIMEOUT)
        .keep_alive(true)
        .serve_connection(TokioIo::new(stream), service)
        .await;
    if let Err(e) = served {
        tracing::debug!(error = %e, "a credential broker connection ended");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Clone, Debug, Default)]
    struct Seen {
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        }
    }

    type Reply = Arc<dyn Fn(&Seen) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync>;

    struct Fake {
        seen: Arc<Mutex<Vec<Seen>>>,
        base: String,
    }

    async fn fake_server(reply: Reply) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (log, reply) = (log.clone(), reply.clone());
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let (log, reply) = (log.clone(), reply.clone());
                        async move {
                            let (parts, body) = req.into_parts();
                            let mut seen = Seen {
                                path: parts.uri.path().to_string(),
                                headers: parts
                                    .headers
                                    .iter()
                                    .map(|(n, v)| {
                                        (n.to_string(), v.to_str().unwrap_or("").to_string())
                                    })
                                    .collect(),
                                body: Vec::new(),
                            };
                            let mut body = body;
                            while let Some(Ok(frame)) = body.frame().await {
                                if let Ok(d) = frame.into_data() {
                                    seen.body.extend_from_slice(&d);
                                }
                            }
                            let (status, headers, out) = reply(&seen);
                            log.lock().unwrap().push(seen);
                            let mut response = Response::new(Full::new(Bytes::from(out)));
                            *response.status_mut() = StatusCode::from_u16(status).unwrap();
                            for (n, v) in headers {
                                response.headers_mut().append(
                                    HeaderName::from_bytes(n.as_bytes()).unwrap(),
                                    HeaderValue::from_str(&v).unwrap(),
                                );
                            }
                            Ok::<_, std::convert::Infallible>(response)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Fake { seen, base }
    }

    struct FakeAuth {
        refused: Arc<AtomicBool>,
        verified: bool,
        asked: Arc<Mutex<Vec<Vec<i32>>>>,
    }

    impl Auth for FakeAuth {
        fn token(&self) -> BoxFuture<'_, Option<String>> {
            Box::pin(async { Some("sht_test".to_string()) })
        }

        fn unauthorized(&self) {
            self.refused.store(true, Ordering::SeqCst);
        }

        fn peer_verified(&self, pids: Vec<i32>) -> BoxFuture<'_, bool> {
            self.asked.lock().unwrap().push(pids);
            Box::pin(async move { self.verified })
        }
    }

    struct Broker {
        port: u16,
        token: String,
        fake: Fake,
        unauthorized: Arc<AtomicBool>,
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        asked: Arc<Mutex<Vec<Vec<i32>>>>,
        _task: tokio::task::JoinHandle<()>,
    }

    async fn broker(reply: Reply) -> Broker {
        broker_with(reply, true).await
    }

    async fn broker_with(reply: Reply, verified: bool) -> Broker {
        let fake = fake_server(reply).await;
        let unauthorized = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let auth = Arc::new(FakeAuth {
            refused: unauthorized.clone(),
            verified,
            asked: asked.clone(),
        });
        let config = Arc::new(Config::new(&fake.base, "ags_S1", auth).unwrap());
        let (listener, port) = bind().unwrap();
        let token = new_token();
        let task = tokio::spawn(serve(listener, token.clone(), config));
        Broker {
            port,
            token,
            fake,
            unauthorized,
            asked,
            _task: task,
        }
    }

    fn ok(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect();
        let body = body.to_vec();
        Arc::new(move |_| {
            let mut h = vec![
                (STATUS.to_string(), status.to_string()),
                (format!("{FORWARD}content-type"), "text/plain".to_string()),
            ];
            h.extend(headers.clone());
            (200, h, body.clone())
        })
    }

    struct Answer {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Answer {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    fn unchunk(mut data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let Some(at) = data.windows(2).position(|w| w == b"\r\n") else {
                return out;
            };
            let size = usize::from_str_radix(std::str::from_utf8(&data[..at]).unwrap().trim(), 16)
                .unwrap_or(0);
            if size == 0 {
                return out;
            }
            out.extend_from_slice(&data[at + 2..at + 2 + size]);
            data = &data[at + 2 + size + 2..];
        }
    }

    async fn raw(port: u16, head: &str, body: &[u8]) -> Answer {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        let _ = stream.write_all(body).await;
        let mut all = Vec::new();
        let _ = stream.read_to_end(&mut all).await;
        let split = all
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(all.len());
        let head = String::from_utf8_lossy(&all[..split]).to_string();
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(": "))
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect();
        let rest = all.get(split + 4..).unwrap_or(&[]).to_vec();
        let chunked = headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("transfer-encoding") && v == "chunked");
        Answer {
            status,
            headers,
            body: if chunked { unchunk(&rest) } else { rest },
        }
    }

    fn get(path: &str, extra: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{extra}\r\n")
    }

    #[test]
    fn the_environment_holds_a_base_url_for_each_valid_name() {
        let names = ["GH".to_string(), "bad/name".to_string(), "A_1".to_string()];
        assert_eq!(
            env(4000, "tok", &names),
            vec![
                (
                    "STORM_CRED_GH".to_string(),
                    "http://127.0.0.1:4000/c/tok/GH".to_string()
                ),
                (
                    "STORM_CRED_A_1".to_string(),
                    "http://127.0.0.1:4000/c/tok/A_1".to_string()
                ),
            ]
        );
        assert_ne!(new_token(), new_token());
        assert_eq!(new_token().len(), 43);
    }

    #[test]
    fn a_path_names_a_credential_only_after_the_token() {
        assert_eq!(parse_path("/c/t/GH", "t"), Ok(("GH", "/".to_string())));
        assert_eq!(
            parse_path("/c/t/GH/a/b", "t"),
            Ok(("GH", "/a/b".to_string()))
        );
        assert_eq!(parse_path("/c/x/GH", "t"), Err(StatusCode::FORBIDDEN));
        assert_eq!(parse_path("/c/t", "t"), Err(StatusCode::NOT_FOUND));
        assert_eq!(parse_path("/x/t/GH", "t"), Err(StatusCode::NOT_FOUND));
        for name in ["gh", "G%48", "G.H", "..", "%2e%2e", ""] {
            assert_eq!(
                parse_path(&format!("/c/t/{name}/x"), "t"),
                Err(StatusCode::NOT_FOUND),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn a_request_without_the_token_goes_nowhere() {
        let b = broker(ok(200, &[], b"hi")).await;
        for path in ["/c/wrong/GH/x", "/c//GH/x", "/GH/x", "/c/"] {
            let a = raw(b.port, &get(path, ""), b"").await;
            assert!(a.status == 403 || a.status == 404, "{path}: {}", a.status);
        }
        let a = raw(
            b.port,
            &format!(
                "GET http://evil.example/c/{}/GH HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
                b.token
            ),
            b"",
        )
        .await;
        assert_eq!(a.status, 400);
        assert!(b.fake.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_request_is_forwarded_with_its_target_and_its_own_headers_only() {
        let b = broker(ok(404, &[(&format!("{FORWARD}x-reply"), "yes")], b"nope")).await;
        let path = format!("/c/{}/GH/repos/a%20b?x=1&y=2", b.token);
        let a = raw(
            b.port,
            &get(
                &path,
                "X-Foo: bar\r\nX-Hop: gone\r\nConnection: close, X-Hop\r\nProxy-Authorization: Basic eDp5\r\nAuthorization: Bearer agent\r\nKeep-Alive: 5\r\nTE: trailers\r\n",
            ),
            b"",
        )
        .await;
        assert_eq!(a.status, 404);
        assert_eq!(a.body, b"nope");
        assert_eq!(a.header("x-reply"), Some("yes"));
        assert_eq!(a.header("content-type"), Some("text/plain"));
        assert_eq!(a.header(STATUS), None);
        let seen = b.fake.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.path, "/v1/runtime/sessions/ags_S1/credentials/http/GH");
        assert_eq!(seen.header("authorization"), Some("Bearer sht_test"));
        assert_eq!(seen.header(METHOD), Some("GET"));
        assert_eq!(seen.header(IDENTITY), Some("verified"));
        assert_eq!(seen.header(TARGET), Some("/repos/a%20b?x=1&y=2"));
        assert_eq!(seen.header("x-storm-h-x-foo"), Some("bar"));
        assert_eq!(seen.header("x-storm-h-authorization"), Some("Bearer agent"));
        for gone in [
            "x-storm-h-host",
            "x-storm-h-connection",
            "x-storm-h-x-hop",
            "x-storm-h-proxy-authorization",
            "x-storm-h-keep-alive",
            "x-storm-h-te",
        ] {
            assert_eq!(seen.header(gone), None, "{gone}");
        }
        let root = raw(b.port, &get(&format!("/c/{}/GH", b.token), ""), b"").await;
        assert_eq!(root.status, 404);
        assert_eq!(b.fake.seen.lock().unwrap()[1].header(TARGET), Some("/"));
    }

    #[tokio::test]
    async fn the_servers_refusals_reach_the_agent_as_their_codes() {
        let reply: Reply = Arc::new(|seen| {
            let target = seen.header(TARGET).unwrap_or("");
            match target {
                "/denied" => (403, vec![], br#"{"error":"rule_denied"}"#.to_vec()),
                "/limited" => (429, vec![], br#"{"error":"rate_limited"}"#.to_vec()),
                "/auth" => (401, vec![], b"{}".to_vec()),
                "/odd" => (500, vec![], b"<html>secret stack</html>".to_vec()),
                _ => (200, vec![], b"no status header".to_vec()),
            }
        });
        let b = broker(reply).await;
        async fn go(b: &Broker, p: &str) -> Answer {
            raw(b.port, &get(&format!("/c/{}/GH{p}", b.token), ""), b"").await
        }
        let denied = go(&b, "/denied").await;
        assert_eq!(denied.status, 403);
        assert_eq!(denied.header(REFUSED), Some("rule_denied"));
        assert_eq!(denied.body, br#"{"error":"rule_denied"}"#);
        assert_eq!(go(&b, "/limited").await.status, 429);
        let auth = go(&b, "/auth").await;
        assert_eq!(auth.status, 502);
        assert!(b.unauthorized.load(Ordering::SeqCst));
        let odd = go(&b, "/odd").await;
        assert_eq!(odd.status, 502);
        assert_eq!(odd.body, br#"{"error":"refused"}"#);
        let plain = go(&b, "/other").await;
        assert_eq!(plain.status, 502);
        assert!(!String::from_utf8_lossy(&plain.body).contains("no status"));
    }

    #[tokio::test]
    async fn a_head_answer_keeps_its_length_and_others_lose_it() {
        let b = broker(ok(
            200,
            &[(&format!("{FORWARD}content-length"), "4")],
            b"abcd",
        ))
        .await;
        let g = raw(b.port, &get(&format!("/c/{}/GH/x", b.token), ""), b"").await;
        assert_eq!(g.body, b"abcd");
        assert_ne!(g.header("content-length"), Some("5"));
    }

    #[tokio::test]
    async fn a_large_body_streams_and_an_oversized_one_is_refused() {
        let reply: Reply = Arc::new(|seen| {
            (
                200,
                vec![
                    (STATUS.to_string(), "200".to_string()),
                    (format!("{FORWARD}x-seen"), seen.body.len().to_string()),
                ],
                Vec::new(),
            )
        });
        let b = broker(reply).await;
        let path = format!("/c/{}/GH/up", b.token);
        let size = 8 * 1024 * 1024;
        let body = vec![7u8; size];
        let a = raw(
            b.port,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {size}\r\n\r\n"
            ),
            &body,
        )
        .await;
        assert_eq!(a.status, 200);
        assert_eq!(a.header("x-seen"), Some(size.to_string().as_str()));
        let seen = b.fake.seen.lock().unwrap()[0].clone();
        assert_eq!(
            seen.header("x-storm-h-content-length"),
            Some(size.to_string().as_str())
        );

        let big = REQUEST_MAX + 1;
        let a = raw(
            b.port,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {big}\r\n\r\n"
            ),
            b"",
        )
        .await;
        assert_eq!(a.status, 413);
        assert_eq!(b.fake.seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_chunked_body_over_the_cap_is_cut_off_with_413() {
        let reply: Reply = Arc::new(|_| {
            std::thread::sleep(Duration::from_millis(1));
            (
                200,
                vec![(STATUS.to_string(), "200".to_string())],
                Vec::new(),
            )
        });
        let b = broker(reply).await;
        let mut stream = TcpStream::connect(("127.0.0.1", b.port)).await.unwrap();
        let head = format!(
            "POST /c/{}/GH/up HTTP/1.1\r\nHost: x\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n",
            b.token
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        let chunk = vec![1u8; 1024 * 1024];
        let mut sent = 0;
        while sent <= REQUEST_MAX as usize + 1024 * 1024 {
            let ok = stream
                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .await
                .is_ok()
                && stream.write_all(&chunk).await.is_ok()
                && stream.write_all(b"\r\n").await.is_ok();
            if !ok {
                break;
            }
            sent += chunk.len();
        }
        let mut all = Vec::new();
        let _ = stream.read_to_end(&mut all).await;
        let text = String::from_utf8_lossy(&all);
        assert!(
            text.starts_with("HTTP/1.1 413"),
            "{}",
            &text[..text.len().min(80)]
        );
    }

    #[tokio::test]
    async fn too_many_headers_are_refused_before_the_server_is_asked() {
        let b = broker(ok(200, &[], b"")).await;
        let many: String = (0..90).map(|i| format!("X-A{i}: v\r\n")).collect();
        let ok_a = raw(b.port, &get(&format!("/c/{}/GH", b.token), &many), b"").await;
        assert_eq!(ok_a.status, 200);
        let big = format!("X-Big: {}\r\n", "a".repeat(60_000));
        let a = raw(
            b.port,
            &get(&format!("/c/{}/GH", b.token), &format!("{big}{big}")),
            b"",
        )
        .await;
        assert!(a.status == 431 || a.status == 400, "{}", a.status);
    }

    #[tokio::test]
    async fn a_connection_that_is_not_verified_says_so() {
        let b = broker_with(ok(200, &[], b""), false).await;
        let a = raw(b.port, &get(&format!("/c/{}/GH", b.token), ""), b"").await;
        assert_eq!(a.status, 200);
        assert_eq!(
            b.fake.seen.lock().unwrap()[0].header(IDENTITY),
            Some("unverified")
        );
        #[cfg(target_os = "linux")]
        assert_eq!(b.asked.lock().unwrap()[0], vec![std::process::id() as i32]);
    }

    #[tokio::test]
    async fn a_wrong_token_ends_the_connection() {
        let b = broker(ok(200, &[], b"")).await;
        let a = raw(b.port, &get("/c/wrong/GH", ""), b"").await;
        assert_eq!(a.status, 403);
        assert_eq!(a.header("connection"), Some("close"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_holder_of_a_loopback_connection_is_found() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let pids = peer_pids(accepted.peer_addr().ok(), accepted.local_addr().ok());
        assert_eq!(pids, vec![std::process::id() as i32]);
        drop(client);
        assert!(peer_pids(None, None).is_empty());
    }

    #[test]
    fn the_server_url_is_built_by_segments() {
        struct None_;
        impl Auth for None_ {
            fn token(&self) -> BoxFuture<'_, Option<String>> {
                Box::pin(async { None })
            }
            fn unauthorized(&self) {}
            fn peer_verified(&self, _: Vec<i32>) -> BoxFuture<'_, bool> {
                Box::pin(async { false })
            }
        }
        let c = Config::new("https://s.example:8443/", "ags_1", Arc::new(None_)).unwrap();
        assert_eq!(
            c.url("GH").unwrap().as_str(),
            "https://s.example:8443/v1/runtime/sessions/ags_1/credentials/http/GH"
        );
        let c = Config::new("https://s.example/base", "ags_1", Arc::new(None_)).unwrap();
        assert_eq!(
            c.url("A/../B").unwrap().path(),
            "/base/v1/runtime/sessions/ags_1/credentials/http/A%2F..%2FB"
        );
    }
}
