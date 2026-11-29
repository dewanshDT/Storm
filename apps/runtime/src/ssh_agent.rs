//! Decision 165-3: a session's own ssh-agent. It answers the ssh-agent
//! protocol subset ssh needs (identities, sign, `session-bind`) on a private
//! socket in the session's directory, and holds no private key: the keys are
//! the server's, and every signature is made there, after it has checked who
//! the connection is bound to and what is being signed.
//!
//! When this host's account already has an agent, it proxies to it: Storm's
//! keys come first, and a request for any other key goes to that agent
//! unchanged, so a person's own ssh setup keeps working.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub const SOCKET: &str = "ssh-agent.sock";
pub const MAX_MESSAGE: usize = 256 * 1024;
const MAX_BINDS: usize = 16;
const MAX_CONNECTIONS: usize = 64;
const KEYS_TTL: Duration = Duration::from_secs(5);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(60);

const FAILURE: u8 = 5;
const SUCCESS: u8 = 6;
const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;
const EXTENSION: u8 = 27;
const SESSION_BIND: &str = "session-bind@openssh.com";
const QUERY: &str = "query";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub name: String,
    pub blob: Vec<u8>,
}

/// One verified-by-the-server `session-bind@openssh.com`: what the client
/// proved about the connection it is signing for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    pub hostkey: Vec<u8>,
    pub session_id: Vec<u8>,
    pub signature: Vec<u8>,
    pub is_forwarding: bool,
}

/// Where the keys live: the server. A fake in tests.
pub trait Backend: Send + Sync + 'static {
    fn keys(&self) -> BoxFuture<'_, Result<Vec<Key>, String>>;
    /// The signature blob (`string alg, string sig`), or the refusal's code.
    fn sign<'a>(
        &'a self,
        key: &'a Key,
        data: &'a [u8],
        flags: u32,
        binds: &'a [Bind],
    ) -> BoxFuture<'a, Result<Vec<u8>, String>>;
}

pub struct Agent {
    backend: Arc<dyn Backend>,
    upstream: Option<PathBuf>,
    cache: Mutex<Option<(Instant, Vec<Key>)>>,
    slots: Arc<tokio::sync::Semaphore>,
}

impl Agent {
    pub fn new(backend: Arc<dyn Backend>, upstream: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            backend,
            upstream,
            cache: Mutex::new(None),
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS)),
        })
    }

    /// Accepts until its task is aborted, which aborts every connection too.
    pub async fn serve(self: Arc<Self>, listener: UnixListener) {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    let Ok(permit) = self.slots.clone().try_acquire_owned() else {
                        continue;
                    };
                    let agent = self.clone();
                    connections.spawn(async move {
                        agent.connection(stream).await;
                        drop(permit);
                    });
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    }

    async fn keys(&self) -> Vec<Key> {
        if let Some((at, keys)) = &*self.cache.lock().unwrap()
            && at.elapsed() < KEYS_TTL
        {
            return keys.clone();
        }
        let keys = self.backend.keys().await.unwrap_or_default();
        *self.cache.lock().unwrap() = Some((Instant::now(), keys.clone()));
        keys
    }

    /// One request at a time: only the wait for the next one is bounded, so
    /// a sign request in flight is never cut short.
    async fn connection(&self, mut stream: UnixStream) {
        let mut state = Connection::default();
        while let Ok(Some(message)) = tokio::time::timeout(IDLE, read_frame(&mut stream)).await {
            let reply = self.handle(&mut state, &message).await;
            if write_frame(&mut stream, &reply).await.is_err() {
                return;
            }
        }
    }

    async fn handle(&self, conn: &mut Connection, message: &[u8]) -> Vec<u8> {
        let Some((&kind, body)) = message.split_first() else {
            return vec![FAILURE];
        };
        match kind {
            REQUEST_IDENTITIES => self.identities(conn).await,
            SIGN_REQUEST => self.sign(conn, message, body).await,
            EXTENSION => self.extension(conn, message, body).await,
            _ => vec![FAILURE],
        }
    }

    async fn identities(&self, conn: &mut Connection) -> Vec<u8> {
        let ours = self.keys().await;
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = ours
            .iter()
            .map(|k| (k.blob.clone(), k.name.clone().into_bytes()))
            .collect();
        if let Some(reply) = self.ask_upstream(conn, &[REQUEST_IDENTITIES]).await
            && let Some(theirs) = parse_identities(&reply)
        {
            for (blob, comment) in theirs {
                if !entries.iter().any(|(b, _)| *b == blob) {
                    entries.push((blob, comment));
                }
            }
        }
        let mut out = vec![IDENTITIES_ANSWER];
        out.extend((entries.len() as u32).to_be_bytes());
        for (blob, comment) in entries {
            put_string(&mut out, &blob);
            put_string(&mut out, &comment);
        }
        out
    }

    async fn sign(&self, conn: &mut Connection, message: &[u8], body: &[u8]) -> Vec<u8> {
        let mut r = Reader(body);
        let (Some(blob), Some(data), Some(flags)) = (r.string(), r.string(), r.u32()) else {
            return vec![FAILURE];
        };
        let key = self.keys().await.into_iter().find(|k| k.blob == blob);
        let Some(key) = key else {
            return self
                .ask_upstream(conn, message)
                .await
                .filter(|r| r.first() == Some(&SIGN_RESPONSE))
                .unwrap_or_else(|| vec![FAILURE]);
        };
        match self.backend.sign(&key, data, flags, &conn.binds).await {
            Ok(signature) => {
                let mut out = vec![SIGN_RESPONSE];
                put_string(&mut out, &signature);
                out
            }
            Err(code) => {
                tracing::debug!(key = %key.name, code, "ssh signature refused");
                vec![FAILURE]
            }
        }
    }

    async fn extension(&self, conn: &mut Connection, message: &[u8], body: &[u8]) -> Vec<u8> {
        let mut r = Reader(body);
        let Some(name) = r.string().and_then(|n| std::str::from_utf8(n).ok()) else {
            return vec![FAILURE];
        };
        match name {
            QUERY => {
                let mut out = vec![SUCCESS];
                put_string(&mut out, QUERY.as_bytes());
                put_string(&mut out, SESSION_BIND.as_bytes());
                out
            }
            SESSION_BIND => {
                let (Some(hostkey), Some(session_id), Some(signature), Some(forwarding)) =
                    (r.string(), r.string(), r.string(), r.u8())
                else {
                    return vec![FAILURE];
                };
                let direct = forwarding == 0;
                if conn.binds.len() >= MAX_BINDS || !r.is_empty() || (direct && conn.direct) {
                    return vec![FAILURE];
                }
                conn.direct |= direct;
                conn.binds.push(Bind {
                    hostkey: hostkey.to_vec(),
                    session_id: session_id.to_vec(),
                    signature: signature.to_vec(),
                    is_forwarding: forwarding != 0,
                });
                conn.forwarded.push(message.to_vec());
                if conn.upstream.is_some() {
                    self.ask_upstream(conn, message).await;
                }
                vec![SUCCESS]
            }
            _ => vec![FAILURE],
        }
    }

    /// One request to the account's own agent, on this connection's own
    /// connection to it (made on first use, with this connection's binds
    /// replayed). `None`: no such agent, or it did not answer.
    async fn ask_upstream(&self, conn: &mut Connection, message: &[u8]) -> Option<Vec<u8>> {
        let path = self.upstream.as_deref()?;
        if conn.upstream.is_none() {
            let mut stream = tokio::time::timeout(UPSTREAM_TIMEOUT, UnixStream::connect(path))
                .await
                .ok()?
                .ok()?;
            for bind in &conn.forwarded {
                exchange(&mut stream, bind).await?;
            }
            conn.upstream = Some(stream);
        }
        let stream = conn.upstream.as_mut()?;
        let reply = exchange(stream, message).await;
        if reply.is_none() {
            conn.upstream = None;
        }
        reply
    }
}

#[derive(Default)]
struct Connection {
    binds: Vec<Bind>,
    /// A non-forwarding bind has been taken: another is refused.
    direct: bool,
    forwarded: Vec<Vec<u8>>,
    upstream: Option<UnixStream>,
}

async fn exchange(stream: &mut UnixStream, message: &[u8]) -> Option<Vec<u8>> {
    tokio::time::timeout(UPSTREAM_TIMEOUT, async {
        write_frame(stream, message).await.ok()?;
        read_frame(stream).await
    })
    .await
    .ok()
    .flatten()
}

async fn read_frame(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await.ok()?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_MESSAGE {
        return None;
    }
    let mut message = vec![0u8; len];
    stream.read_exact(&mut message).await.ok()?;
    Some(message)
}

async fn write_frame(stream: &mut UnixStream, message: &[u8]) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(message.len() + 4);
    out.extend((message.len() as u32).to_be_bytes());
    out.extend(message);
    stream.write_all(&out).await
}

fn parse_identities(reply: &[u8]) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
    let (&kind, body) = reply.split_first()?;
    if kind != IDENTITIES_ANSWER {
        return None;
    }
    let mut r = Reader(body);
    let n = r.u32()?;
    let mut out = Vec::new();
    for _ in 0..n.min(1024) {
        out.push((r.string()?.to_vec(), r.string()?.to_vec()));
    }
    Some(out)
}

pub fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes);
}

pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn u8(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }

    pub fn u32(&mut self) -> Option<u32> {
        let (head, rest) = self.0.split_at_checked(4)?;
        self.0 = rest;
        Some(u32::from_be_bytes(head.try_into().ok()?))
    }

    pub fn string(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(head)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The public blob of an OpenSSH public key line (`type base64 [comment]`).
pub fn blob_of_line(line: &str) -> Option<Vec<u8>> {
    let b64 = line.split_whitespace().nth(1)?;
    data_encoding::BASE64.decode(b64.as_bytes()).ok()
}

/// Binds the agent's socket: `0600` in the session's `0700` directory, or
/// `0660` for an isolated session, whose group shares it (decision 136i).
pub fn bind(dir: &Path, isolated: bool) -> std::io::Result<(UnixListener, PathBuf)> {
    crate::platform::create_private_dir(dir)?;
    let path = dir.join(SOCKET);
    let listener = if isolated {
        crate::isolation::bind_session_socket(&path)?
    } else {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        listener
    };
    listener.set_nonblocking(true)?;
    Ok((UnixListener::from_std(listener)?, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fake {
        keys: Vec<Key>,
        refuse: bool,
        seen: Mutex<Vec<(Vec<u8>, u32, usize)>>,
        fetched: Mutex<u32>,
    }

    impl Backend for Fake {
        fn keys(&self) -> BoxFuture<'_, Result<Vec<Key>, String>> {
            *self.fetched.lock().unwrap() += 1;
            Box::pin(async { Ok(self.keys.clone()) })
        }

        fn sign<'a>(
            &'a self,
            _: &'a Key,
            data: &'a [u8],
            flags: u32,
            binds: &'a [Bind],
        ) -> BoxFuture<'a, Result<Vec<u8>, String>> {
            self.seen
                .lock()
                .unwrap()
                .push((data.to_vec(), flags, binds.len()));
            Box::pin(async move {
                if self.refuse {
                    Err("no_bind".into())
                } else {
                    let mut sig = Vec::new();
                    put_string(&mut sig, b"ssh-ed25519");
                    put_string(&mut sig, b"signed");
                    Ok(sig)
                }
            })
        }
    }

    fn fake(refuse: bool) -> Arc<Fake> {
        Arc::new(Fake {
            keys: vec![Key {
                name: "DEPLOY".into(),
                blob: b"storm-key-blob".to_vec(),
            }],
            refuse,
            seen: Mutex::new(Vec::new()),
            fetched: Mutex::new(0),
        })
    }

    async fn call(stream: &mut UnixStream, message: &[u8]) -> Vec<u8> {
        write_frame(stream, message).await.unwrap();
        read_frame(stream).await.unwrap()
    }

    fn bind_message() -> Vec<u8> {
        let mut m = vec![EXTENSION];
        put_string(&mut m, SESSION_BIND.as_bytes());
        put_string(&mut m, b"hostkey");
        put_string(&mut m, b"sid");
        put_string(&mut m, b"sig");
        m.push(0);
        m
    }

    fn sign_message(blob: &[u8], flags: u32) -> Vec<u8> {
        let mut m = vec![SIGN_REQUEST];
        put_string(&mut m, blob);
        put_string(&mut m, b"data");
        m.extend(flags.to_be_bytes());
        m
    }

    fn start(agent: Arc<Agent>, dir: &Path) -> PathBuf {
        let (listener, path) = bind(dir, false).unwrap();
        tokio::spawn(agent.serve(listener));
        path
    }

    fn names(reply: &[u8]) -> Vec<Vec<u8>> {
        parse_identities(reply)
            .unwrap()
            .into_iter()
            .map(|(b, _)| b)
            .collect()
    }

    #[tokio::test]
    async fn socket_is_private_and_answers_identities() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s");
        let path = start(Agent::new(fake(false), None), &session);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&session), 0o700);
        let mut c = UnixStream::connect(&path).await.unwrap();
        let reply = call(&mut c, &[REQUEST_IDENTITIES]).await;
        assert_eq!(reply[0], IDENTITIES_ANSWER);
        assert_eq!(names(&reply), vec![b"storm-key-blob".to_vec()]);
        let (_, comment) = parse_identities(&reply).unwrap().remove(0);
        assert_eq!(comment, b"DEPLOY");
    }

    #[tokio::test]
    async fn unknown_messages_fail_and_query_lists_bind() {
        let dir = tempfile::tempdir().unwrap();
        let path = start(Agent::new(fake(false), None), dir.path());
        let mut c = UnixStream::connect(&path).await.unwrap();
        for kind in [1u8, 17, 18, 19, 20, 22, 25, 99] {
            assert_eq!(call(&mut c, &[kind]).await, vec![FAILURE], "{kind}");
        }
        let mut q = vec![EXTENSION];
        put_string(&mut q, QUERY.as_bytes());
        let reply = call(&mut c, &q).await;
        assert_eq!(reply[0], SUCCESS);
        assert!(String::from_utf8_lossy(&reply).contains(SESSION_BIND));
        let mut other = vec![EXTENSION];
        put_string(&mut other, b"nope@example.com");
        assert_eq!(call(&mut c, &other).await, vec![FAILURE]);
        assert_eq!(call(&mut c, &[SIGN_REQUEST, 0, 0]).await, vec![FAILURE]);
    }

    #[tokio::test]
    async fn binds_ride_along_per_connection() {
        let dir = tempfile::tempdir().unwrap();
        let backend = fake(false);
        let path = start(Agent::new(backend.clone(), None), dir.path());
        let mut a = UnixStream::connect(&path).await.unwrap();
        let mut b = UnixStream::connect(&path).await.unwrap();
        assert_eq!(call(&mut a, &bind_message()).await, vec![SUCCESS]);
        let reply = call(&mut a, &sign_message(b"storm-key-blob", 2)).await;
        assert_eq!(reply[0], SIGN_RESPONSE);
        let reply = call(&mut b, &sign_message(b"storm-key-blob", 4)).await;
        assert_eq!(reply[0], SIGN_RESPONSE);
        let seen = backend.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![(b"data".to_vec(), 2, 1), (b"data".to_vec(), 4, 0)]
        );
    }

    #[tokio::test]
    async fn a_second_direct_bind_is_refused_but_forwarding_binds_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = start(Agent::new(fake(false), None), dir.path());
        let mut c = UnixStream::connect(&path).await.unwrap();
        let mut forwarded = bind_message();
        *forwarded.last_mut().unwrap() = 1;
        assert_eq!(call(&mut c, &forwarded).await, vec![SUCCESS]);
        assert_eq!(call(&mut c, &bind_message()).await, vec![SUCCESS]);
        assert_eq!(call(&mut c, &bind_message()).await, vec![FAILURE]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_is_closed_and_aborting_serve_closes_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let (listener, path) = bind(dir.path(), false).unwrap();
        let task = tokio::spawn(Agent::new(fake(false), None).serve(listener));
        let mut idle = UnixStream::connect(&path).await.unwrap();
        assert_eq!(
            call(&mut idle, &[REQUEST_IDENTITIES]).await[0],
            IDENTITIES_ANSWER
        );
        tokio::time::sleep(IDLE + Duration::from_secs(1)).await;
        assert!(
            read_frame(&mut idle).await.is_none(),
            "closed after the idle wait"
        );
        let mut live = UnixStream::connect(&path).await.unwrap();
        assert_eq!(
            call(&mut live, &[REQUEST_IDENTITIES]).await[0],
            IDENTITIES_ANSWER
        );
        task.abort();
        let _ = task.await;
        assert!(
            read_frame(&mut live).await.is_none(),
            "aborted with the listener"
        );
    }

    #[tokio::test]
    async fn an_unknown_key_does_not_bypass_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let backend = fake(false);
        let path = start(Agent::new(backend.clone(), None), dir.path());
        let mut c = UnixStream::connect(&path).await.unwrap();
        for _ in 0..3 {
            assert_eq!(
                call(&mut c, &sign_message(b"unknown", 0)).await,
                vec![FAILURE]
            );
        }
        assert_eq!(*backend.fetched.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_refusal_is_a_failure_and_unknown_keys_fail_without_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let path = start(Agent::new(fake(true), None), dir.path());
        let mut c = UnixStream::connect(&path).await.unwrap();
        assert_eq!(
            call(&mut c, &sign_message(b"storm-key-blob", 0)).await,
            vec![FAILURE]
        );
        assert_eq!(
            call(&mut c, &sign_message(b"someone-elses", 0)).await,
            vec![FAILURE]
        );
    }

    #[tokio::test]
    async fn an_oversize_frame_closes_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = start(Agent::new(fake(false), None), dir.path());
        let mut c = UnixStream::connect(&path).await.unwrap();
        c.write_all(&((MAX_MESSAGE as u32 + 1).to_be_bytes()))
            .await
            .unwrap();
        assert!(read_frame(&mut c).await.is_none());
    }

    struct Upstream {
        signed: Arc<Mutex<Vec<Vec<u8>>>>,
        binds: Arc<Mutex<u32>>,
    }

    fn upstream(dir: &Path) -> (PathBuf, Upstream) {
        let path = dir.join("upstream.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let state = Upstream {
            signed: Arc::new(Mutex::new(Vec::new())),
            binds: Arc::new(Mutex::new(0)),
        };
        let (signed, binds) = (state.signed.clone(), state.binds.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                let (signed, binds) = (signed.clone(), binds.clone());
                tokio::spawn(async move {
                    while let Some(m) = read_frame(&mut s).await {
                        let reply = match m[0] {
                            REQUEST_IDENTITIES => {
                                let mut out = vec![IDENTITIES_ANSWER, 0, 0, 0, 2];
                                put_string(&mut out, b"user-key-blob");
                                put_string(&mut out, b"mine");
                                put_string(&mut out, b"storm-key-blob");
                                put_string(&mut out, b"dup");
                                out
                            }
                            SIGN_REQUEST => {
                                signed.lock().unwrap().push(m.clone());
                                let mut out = vec![SIGN_RESPONSE];
                                put_string(&mut out, b"theirs");
                                out
                            }
                            EXTENSION => {
                                *binds.lock().unwrap() += 1;
                                vec![SUCCESS]
                            }
                            _ => vec![FAILURE],
                        };
                        if write_frame(&mut s, &reply).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (path, state)
    }

    #[tokio::test]
    async fn composes_with_the_accounts_own_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (up, state) = upstream(dir.path());
        let path = start(Agent::new(fake(false), Some(up)), &dir.path().join("s"));
        let mut c = UnixStream::connect(&path).await.unwrap();
        assert_eq!(call(&mut c, &bind_message()).await, vec![SUCCESS]);
        let reply = call(&mut c, &[REQUEST_IDENTITIES]).await;
        assert_eq!(
            names(&reply),
            vec![b"storm-key-blob".to_vec(), b"user-key-blob".to_vec()]
        );
        assert_eq!(*state.binds.lock().unwrap(), 1, "the bind was replayed");
        let ask = sign_message(b"user-key-blob", 0);
        let reply = call(&mut c, &ask).await;
        assert_eq!(reply[0], SIGN_RESPONSE);
        assert_eq!(state.signed.lock().unwrap().clone(), vec![ask]);
        let ours = call(&mut c, &sign_message(b"storm-key-blob", 0)).await;
        assert_eq!(ours[0], SIGN_RESPONSE);
        assert_eq!(
            state.signed.lock().unwrap().len(),
            1,
            "Storm's key stays here"
        );
    }

    #[tokio::test]
    async fn a_dead_upstream_leaves_storms_keys() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone.sock");
        let path = start(Agent::new(fake(false), Some(gone)), &dir.path().join("s"));
        let mut c = UnixStream::connect(&path).await.unwrap();
        let reply = call(&mut c, &[REQUEST_IDENTITIES]).await;
        assert_eq!(names(&reply), vec![b"storm-key-blob".to_vec()]);
        assert_eq!(
            call(&mut c, &sign_message(b"user-key-blob", 0)).await,
            vec![FAILURE]
        );
    }

    #[test]
    fn a_public_key_line_gives_its_blob() {
        assert_eq!(
            blob_of_line("ssh-ed25519 AAAA comment"),
            Some(vec![0, 0, 0])
        );
        assert_eq!(blob_of_line("garbage"), None);
    }
}
