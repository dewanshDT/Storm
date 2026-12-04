//! Decision 165-5: the ssh-agent that lives for one `ssh` process while the
//! server places a secret. It offers only the chosen credential's public key
//! and signs only what `ssh_sign::check` allows: a userauth request for that
//! key, bound to a host key the credential lists for this destination. The
//! socket is in a 0700 directory made for this one run, and a peer that is
//! not the server's own user is dropped.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use zeroize::Zeroizing;

use super::ssh_sign::{self, Bind};

const FAILURE: u8 = 5;
const SUCCESS: u8 = 6;
const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;
const EXTENSION: u8 = 27;
const MAX_MESSAGE: usize = 64 * 1024;

struct Key {
    pem: Zeroizing<String>,
    blob: Vec<u8>,
    lines: Vec<String>,
    owner: u32,
    signed: Arc<AtomicBool>,
}

pub struct Agent {
    task: tokio::task::JoinHandle<()>,
    /// Whether a signature was made: the login got past the server's key.
    pub signed: Arc<AtomicBool>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }

    fn u32(&mut self) -> Option<u32> {
        let (head, rest) = self.0.split_at_checked(4)?;
        self.0 = rest;
        Some(u32::from_be_bytes(head.try_into().ok()?))
    }

    fn string(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(head)
    }
}

impl Agent {
    /// Listens on `socket` (inside `dir`, which the caller made 0700).
    /// `lines` are the known_hosts lines naming the destination: a bound host
    /// key must be one of them.
    pub fn start(
        socket: &Path,
        dir: &Path,
        pem: &str,
        public_line: &str,
        lines: &[String],
    ) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let blob = public_line
            .split_whitespace()
            .nth(1)
            .and_then(|b| data_encoding::BASE64.decode(b.as_bytes()).ok())
            .ok_or_else(|| std::io::Error::other("unreadable public key"))?;
        let listener = UnixListener::bind(socket)?;
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
        let signed = Arc::new(AtomicBool::new(false));
        let key = Arc::new(Key {
            pem: Zeroizing::new(pem.to_string()),
            blob,
            lines: lines.to_vec(),
            owner: std::fs::metadata(dir)?.uid(),
            signed: signed.clone(),
        });
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let key = key.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, &key).await;
                });
            }
        });
        Ok(Self { task, signed })
    }
}

async fn serve(mut stream: UnixStream, key: &Key) -> std::io::Result<()> {
    if stream.peer_cred()?.uid() != key.owner {
        return Ok(());
    }
    let mut binds: Vec<Bind> = Vec::new();
    loop {
        let mut len = [0u8; 4];
        if stream.read_exact(&mut len).await.is_err() {
            return Ok(());
        }
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 || len > MAX_MESSAGE {
            return Ok(());
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await?;
        let answer = answer(key, &mut binds, &body);
        let mut framed = (answer.len() as u32).to_be_bytes().to_vec();
        framed.extend(&answer);
        stream.write_all(&framed).await?;
    }
}

fn answer(key: &Key, binds: &mut Vec<Bind>, body: &[u8]) -> Vec<u8> {
    let fail = vec![FAILURE];
    let mut r = Reader(body);
    match r.u8() {
        Some(REQUEST_IDENTITIES) => {
            let mut out = vec![IDENTITIES_ANSWER];
            out.extend(1u32.to_be_bytes());
            string(&mut out, &key.blob);
            string(&mut out, b"storm");
            out
        }
        Some(EXTENSION) => {
            let bind = (|| {
                (r.string()? == b"session-bind@openssh.com").then_some(())?;
                let bind = Bind {
                    hostkey: r.string()?.to_vec(),
                    session_id: r.string()?.to_vec(),
                    signature: r.string()?.to_vec(),
                    is_forwarding: r.u8()? != 0,
                };
                r.0.is_empty().then_some(bind)
            })();
            match bind {
                Some(bind) if binds.len() < ssh_sign::MAX_BINDS => {
                    binds.push(bind);
                    vec![SUCCESS]
                }
                _ => fail,
            }
        }
        Some(SIGN_REQUEST) => {
            let parsed = (|| Some((r.string()?, r.string()?, r.u32()?)))();
            let Some((blob, data, flags)) = parsed else {
                return fail;
            };
            if blob != key.blob || ssh_sign::check(binds, &key.lines, &key.blob, data).is_err() {
                return fail;
            }
            match ssh_sign::sign(&key.pem, flags, data) {
                Ok(signature) => {
                    key.signed.store(true, Ordering::SeqCst);
                    let mut out = vec![SIGN_RESPONSE];
                    string(&mut out, &signature);
                    out
                }
                Err(_) => fail,
            }
        }
        _ => fail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = include_str!("../../testdata/ssh/ed.key");
    const PUB: &str = include_str!("../../testdata/ssh/ed.pub");
    const OTHER: &str = include_str!("../../testdata/ssh/ec.key");

    async fn ask(stream: &mut UnixStream, body: &[u8]) -> Vec<u8> {
        let mut framed = (body.len() as u32).to_be_bytes().to_vec();
        framed.extend(body);
        stream.write_all(&framed).await.unwrap();
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).await.unwrap();
        let mut out = vec![0u8; u32::from_be_bytes(len) as usize];
        stream.read_exact(&mut out).await.unwrap();
        out
    }

    fn blob_of(public: &str) -> Vec<u8> {
        data_encoding::BASE64
            .decode(public.split_whitespace().nth(1).unwrap().as_bytes())
            .unwrap()
    }

    fn scratch() -> tempdir::TempDir {
        tempdir::TempDir::new("storm-place-agent").unwrap()
    }

    fn sign_body(blob: &[u8], data: &[u8]) -> Vec<u8> {
        let mut body = vec![SIGN_REQUEST];
        string(&mut body, blob);
        string(&mut body, data);
        body.extend(0u32.to_be_bytes());
        body
    }

    fn bind_body(bind: &Bind) -> Vec<u8> {
        let mut body = vec![EXTENSION];
        string(&mut body, b"session-bind@openssh.com");
        string(&mut body, &bind.hostkey);
        string(&mut body, &bind.session_id);
        string(&mut body, &bind.signature);
        body.push(0);
        body
    }

    #[tokio::test]
    async fn it_offers_one_key_and_signs_only_a_bound_userauth_for_a_listed_host_key() {
        use ssh_key::PrivateKey;
        let dir = scratch();
        let host = PrivateKey::from_openssh(OTHER).unwrap();
        let host_pub = host.public_key().to_openssh().unwrap();
        let line = format!("[127.0.0.1]:22 {host_pub}");
        let sock = dir.path().join("agent.sock");
        let agent = Agent::start(&sock, dir.path(), KEY, PUB, std::slice::from_ref(&line)).unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        let blob = blob_of(PUB);

        let ids = ask(&mut stream, &[REQUEST_IDENTITIES]).await;
        assert_eq!(ids[0], IDENTITIES_ANSWER);
        assert_eq!(u32::from_be_bytes(ids[1..5].try_into().unwrap()), 1);

        let session = b"session-id-0123456789";
        let userauth = ssh_sign::userauth_for(session, "deploy", "ssh-ed25519", &blob);
        assert_eq!(
            ask(&mut stream, &sign_body(&blob, &userauth)).await,
            [FAILURE]
        );
        assert!(!agent.signed.load(Ordering::SeqCst));

        let bind = ssh_sign::bind_for(&host, session);
        assert_eq!(ask(&mut stream, &bind_body(&bind)).await, [SUCCESS]);
        assert_eq!(
            ask(&mut stream, &sign_body(b"other key", &userauth)).await,
            [FAILURE]
        );
        assert_eq!(
            ask(&mut stream, &sign_body(&blob, b"not a userauth")).await,
            [FAILURE]
        );
        let signed = ask(&mut stream, &sign_body(&blob, &userauth)).await;
        assert_eq!(signed[0], SIGN_RESPONSE);
        assert!(agent.signed.load(Ordering::SeqCst));
        assert_eq!(ask(&mut stream, &[99]).await, [FAILURE]);
    }

    #[tokio::test]
    async fn a_host_key_the_lines_do_not_name_gets_no_signature() {
        use ssh_key::PrivateKey;
        let dir = scratch();
        let host = PrivateKey::from_openssh(OTHER).unwrap();
        let line = format!("[127.0.0.1]:22 {}", PUB.trim());
        let sock = dir.path().join("agent.sock");
        let _agent = Agent::start(&sock, dir.path(), KEY, PUB, &[line]).unwrap();
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        let blob = blob_of(PUB);
        let session = b"session-id-0123456789";
        let bind = ssh_sign::bind_for(&host, session);
        let _ = ask(&mut stream, &bind_body(&bind)).await;
        let userauth = ssh_sign::userauth_for(session, "deploy", "ssh-ed25519", &blob);
        assert_eq!(
            ask(&mut stream, &sign_body(&blob, &userauth)).await,
            [FAILURE]
        );
    }

    #[tokio::test]
    async fn the_socket_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let sock = dir.path().join("agent.sock");
        let _agent = Agent::start(&sock, dir.path(), KEY, PUB, &[]).unwrap();
        assert_eq!(
            std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
